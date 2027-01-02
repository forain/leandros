//! PS/2 keyboard driver for x86-64 (i8042 controller, scancode set 1 via
//! the controller's translation).
//!
//! # Presence
//!
//! Nothing is read from the controller until [`init`] has decided there is
//! one, the way Linux's i8042 driver decides:
//!
//! 1. ACPI FADT `IAPC_BOOT_ARCH` bit 1 ("8042") clear on a revision >= 2
//!    FADT: no controller; the ports are not touched at all.
//! 2. Status port reads `0xFF`: nothing decodes the ports.
//! 3. Flush: at most 16 stale bytes; a controller whose output buffer never
//!    empties is broken or absent.
//! 4. Read the command byte (0x20) and run the controller self-test (0xAA,
//!    expecting 0x55), each with a timeout; then restore the command byte
//!    with the keyboard IRQ and translation on and the AUX IRQ off (there is
//!    no PS/2 mouse driver), and enable the keyboard port.
//!
//! Real PCs without a PS/2 controller often *emulate* one in SMM for USB
//! keyboards ("USB legacy support") until the OS takes the xHCI controller
//! over, after which the emulation is gone and the ports float. [`recheck`]
//! runs after the xHCI BIOS handoff and drops the controller (and masks
//! IRQ 1) if it vanished. The IRQ handler independently ignores everything
//! it cannot trust: a status of `0xFF`, an empty output buffer, bytes flagged with a parity/timeout error, and the controller's
//! protocol bytes (ACK, resend, overrun, echo, self-test codes).
//!
//! # LEDs
//!
//! [`led_tick`] (timer tick of the boot CPU, which also takes IRQ 1) compares the lock LEDs wanted now with those the
//! keyboard shows and sends command 0xED with the new ones (`kbd_led.rs`). Only the tick writes to the keyboard; the
//! IRQ path notes the answers. Code that polls the data port itself first takes it with [`aux_take`].
//!
//! This is the only code that turns i8042 bytes into input, so with no
//! controller no PS/2 key event can ever be produced.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use evdev_server;
use super::kbd_led::{self, KbdLed};

static mut EXTENDED: bool = false;

/// The controller passed [`init`]'s checks and IRQ 1 bytes are trusted.
static PRESENT: AtomicBool = AtomicBool::new(false);
/// IRQs that found status 0xFF (controller vanished).
static BAD_STATUS: AtomicU32 = AtomicU32::new(0);
/// Bytes still to swallow from a Pause/Break sequence (E1 1D 45 E1 9D C5).
static SKIP: AtomicU8 = AtomicU8::new(0);
/// The PS/2 mouse probe owns the data port (polled, task context): the IRQ
/// handler must not read it. Keyboard bytes the probe reads meanwhile are
/// held ([`hold_key`]) and replayed when it finishes ([`replay_held`]).
static AUX_BUSY: AtomicBool = AtomicBool::new(false);
/// No new LED command may start ([`aux_take`], and from suspend to resume).
static LED_HOLD: AtomicBool = AtomicBool::new(false);
/// An LED command is under way, so an ACK or resend byte is its answer.
static LED_BUSY: AtomicBool = AtomicBool::new(false);
/// The keyboard may have lost its LED state, or a command was cut off: send again.
static LED_RESET: AtomicBool = AtomicBool::new(false);
/// The last answer of the keyboard, 0 = none since the last write.
static LED_REPLY: AtomicU8 = AtomicU8::new(0);
/// For `/proc/kbdled`: bytes written, ACKs, resend requests, answers with an error flag, other bytes during a command.
static LED_STAT: [AtomicU32; 5] = [const { AtomicU32::new(0) }; 5];
/// The last bytes written and answers, `tick << 24 | kind << 16 | status << 8 | byte`; no key codes.
static LED_TRACE: [AtomicU64; 32] = [const { AtomicU64::new(0) }; 32];
static LED_TRACE_N: AtomicU32 = AtomicU32::new(0);
/// Written by [`led_tick`]: timeouts, given up, wanted LEDs (0xED order).
static LED_SEEN: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];
static LED_NOW: AtomicU64 = AtomicU64::new(0);
/// Only [`led_tick`] touches it (boot CPU, timer interrupt).
static mut LED: KbdLed = KbdLed::new();
/// Keyboard bytes read by the polled AUX probe (only while `AUX_BUSY`, one
/// task, so plain atomics suffice). 64 bytes = 32 make/break pairs: a
/// second of fast typing.
const HELD_MAX: usize = 64;
static HELD: [AtomicU8; HELD_MAX] = [const { AtomicU8::new(0) }; HELD_MAX];
static HELD_N: AtomicU8 = AtomicU8::new(0);
/// Keyboard bytes the probe had to drop because the hold buffer was full.
pub(crate) static HELD_LOST: AtomicU32 = AtomicU32::new(0);
/// The controller is in active multiplexing mode (set by `psmouse::init`):
/// AUX status bits 6-7 name the source port AUX0..AUX3 instead of
/// timeout/parity, and bit 2 flags a MUX error.
pub(crate) static MUX: AtomicBool = AtomicBool::new(false);
/// Port of the last multiplexed byte (Linux's `last_str`), for MUX errors
/// that carry real data.
static MUX_LAST: AtomicU8 = AtomicU8::new(0);

pub(crate) const DATA: u16 = 0x60;
pub(crate) const STATUS: u16 = 0x64;
pub(crate) const ST_OBF: u8 = 0x01;
const ST_IBF: u8 = 0x02;
pub(crate) const ST_AUX: u8 = 0x20;
pub(crate) const ST_TIMEOUT: u8 = 0x40;
pub(crate) const ST_PARITY: u8 = 0x80;
pub(crate) const ST_MUXERR: u8 = 0x04;

/// Polls of the status port before a controller wait gives up (about
/// 100 ms on hardware, where each port read is ~1 us).
pub(crate) const WAIT_POLLS: u32 = 100_000;

extern "C" {
    fn serial_print(s: *const u8, len: usize);
}

fn log(s: &str) {
    unsafe { serial_print(s.as_ptr(), s.len()) };
}

static UNMAPPED_WIN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static UNMAPPED_N: AtomicU32 = AtomicU32::new(0);

/// Log a set-1 scancode that has no evdev mapping ("kbd: unmapped sc e0 6f dn"),
/// at most 10 lines per second (100 ticks), so a held or unknown key cannot flood the log.
fn log_unmapped(ext: bool, code: u8, up: bool) {
    let now = super::timer::ticks();
    if now.wrapping_sub(UNMAPPED_WIN.load(Ordering::Relaxed)) >= 100 {
        UNMAPPED_WIN.store(now, Ordering::Relaxed);
        UNMAPPED_N.store(0, Ordering::Relaxed);
    }
    if UNMAPPED_N.fetch_add(1, Ordering::Relaxed) >= 10 { return; }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut b = *b"kbd: unmapped sc    xx dn\n";
    if ext { b[17] = b'e'; b[18] = b'0'; }
    b[20] = HEX[(code >> 4) as usize];
    b[21] = HEX[(code & 15) as usize];
    if up { b[23] = b'u'; b[24] = b'p'; }
    if let Ok(t) = core::str::from_utf8(&b) { log(t); }
}

/// One line per IRQ 1 routing, like PSMOUSE's IRQ 12 line: laptop bring-up
/// needs to see which GSI the keyboard IRQ landed on after MADT overrides.
pub fn log_irq1_route() {
    let mut b = [0u8; 10];
    let mut i = b.len();
    let mut v = super::ioapic::isa_route(1).0 as u32;
    loop { i -= 1; b[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
    log("[I8042] IRQ 1 -> GSI ");
    log(core::str::from_utf8(&b[i..]).unwrap_or("?"));
    log(" -> vector 33\n");
}

/// Whether the PS/2 controller is in use.
pub fn present() -> bool { PRESENT.load(Ordering::Acquire) }

#[cfg(target_arch = "x86_64")]
pub(crate) unsafe fn outb(port: u16, val: u8) {
    core::arch::asm!("out dx, al", in("dx") port, in("al") val, options(nomem, nostack));
}

#[cfg(not(target_arch = "x86_64"))]
pub(crate) unsafe fn outb(_port: u16, _val: u8) {}

#[cfg(target_arch = "x86_64")]
pub(crate) unsafe fn inb(port: u16) -> u8 {
    let val: u8;
    core::arch::asm!(
        "in al, dx",
        out("al") val,
        in("dx") port,
        options(nomem, nostack)
    );
    val
}

#[cfg(not(target_arch = "x86_64"))]
pub(crate) unsafe fn inb(_port: u16) -> u8 { 0xFF }

pub(crate) unsafe fn wait_write() -> bool {
    for _ in 0..WAIT_POLLS {
        let st = inb(STATUS);
        if st == 0xFF { return false; }
        if st & ST_IBF == 0 { return true; }
        core::hint::spin_loop();
    }
    false
}

pub(crate) unsafe fn wait_read() -> Option<u8> {
    for _ in 0..WAIT_POLLS {
        let st = inb(STATUS);
        if st == 0xFF { return None; }
        if st & ST_OBF != 0 { return Some(inb(DATA)); }
        core::hint::spin_loop();
    }
    None
}

pub(crate) unsafe fn command(cmd: u8) -> bool {
    if !wait_write() { return false; }
    outb(STATUS, cmd);
    true
}

/// A keyboard (non-AUX) byte read by the polled AUX probe: keep it for
/// [`replay_held`] instead of dropping a keystroke. Error-flagged bytes are
/// garbage and dropped, as in [`on_irq`].
pub(crate) fn hold_key(st: u8, byte: u8) {
    if st & (ST_TIMEOUT | ST_PARITY) != 0 { return; }
    let n = HELD_N.load(Ordering::Relaxed) as usize;
    if n >= HELD_MAX { HELD_LOST.fetch_add(1, Ordering::Relaxed); return; }
    HELD[n].store(byte, Ordering::Relaxed);
    HELD_N.store(n as u8 + 1, Ordering::Relaxed);
}

/// Feed the bytes [`hold_key`] kept to the keyboard path, in order; returns
/// how many. Call after `AUX_BUSY` is cleared (task context).
pub(crate) fn replay_held() -> usize {
    let n = HELD_N.swap(0, Ordering::Relaxed) as usize;
    for b in &HELD[..n] { handle_scancode(b.load(Ordering::Relaxed)); }
    n
}

/// [`flush`] for the AUX probe: drains stale output, but keyboard bytes are
/// held ([`hold_key`]) rather than dropped.
pub(crate) unsafe fn flush_keep_keys() -> bool {
    for _ in 0..16 {
        let st = inb(STATUS);
        if st == 0xFF { return false; }
        if st & ST_OBF == 0 { return true; }
        let b = inb(DATA);
        if st & ST_AUX == 0 { hold_key(st, b); }
    }
    inb(STATUS) & ST_OBF == 0
}

/// Take the data port for polled use: the IRQ handler leaves it alone, and no LED command is under way, whose ACK would
/// be read as an answer to something else. Waits up to about 50 ms for one to finish. Task context.
pub(crate) fn aux_take() {
    LED_HOLD.store(true, Ordering::SeqCst);
    for _ in 0..WAIT_POLLS / 2 {
        if !LED_BUSY.load(Ordering::SeqCst) || unsafe { inb(STATUS) } == 0xFF { break; }
        core::hint::spin_loop();
    }
    AUX_BUSY.store(true, Ordering::SeqCst);
}

/// End of [`aux_take`]; the LEDs are sent again, as the command may have reset the keyboard.
pub(crate) fn aux_release() {
    AUX_BUSY.store(false, Ordering::SeqCst);
    LED_RESET.store(true, Ordering::SeqCst);
    LED_HOLD.store(false, Ordering::SeqCst);
}

/// Timer-tick hook (boot CPU, IRQ context): bring the keyboard's LEDs in line with `hid`, the lock LEDs in HID bit
/// order. Writes at most one byte and waits for nothing.
pub(crate) fn led_tick(now: u64, hid: u8) {
    if !present() || AUX_BUSY.load(Ordering::SeqCst) { return; }
    let led = unsafe { &mut *core::ptr::addr_of_mut!(LED) };
    if LED_RESET.swap(false, Ordering::SeqCst) {
        let (t, g) = (led.timeouts, led.gave_up);
        *led = KbdLed::new();
        (led.timeouts, led.gave_up) = (t, g);
        LED_BUSY.store(false, Ordering::SeqCst);
    }
    let want = kbd_led::from_hid(hid);
    if led.settled(want) { return; }
    if led.idle() {
        // BUSY first, then HOLD; `aux_take` does it the other way round, so one of the two sees the other.
        LED_BUSY.store(true, Ordering::SeqCst);
        if LED_HOLD.load(Ordering::SeqCst) { LED_BUSY.store(false, Ordering::SeqCst); return; }
        LED_REPLY.store(0, Ordering::Relaxed);
    }
    let st = unsafe { inb(STATUS) };
    let reply = match LED_REPLY.swap(0, Ordering::Relaxed) { 0 => None, b => Some(b) };
    LED_NOW.store(now, Ordering::Relaxed);
    LED_SEEN[2].store(want as u32, Ordering::Relaxed);
    if let Some(b) = led.step(now, want, reply, st != 0xFF && st & ST_IBF == 0) {
        led_trace(0, b'W', st, b);
        unsafe { outb(DATA, b) };
    }
    LED_SEEN[0].store(led.timeouts, Ordering::Relaxed);
    LED_SEEN[1].store(led.gave_up, Ordering::Relaxed);
    if led.idle() { LED_BUSY.store(false, Ordering::SeqCst); }
}

fn led_trace(stat: usize, kind: u8, st: u8, byte: u8) {
    LED_STAT[stat].fetch_add(1, Ordering::Relaxed);
    let v = LED_NOW.load(Ordering::Relaxed) << 24 | (kind as u64) << 16 | (st as u64) << 8 | byte as u64;
    LED_TRACE[LED_TRACE_N.fetch_add(1, Ordering::Relaxed) as usize % LED_TRACE.len()].store(v, Ordering::Relaxed);
}

/// The keyboard's answer to an LED command: kept for [`led_tick`]. An answer flagged as late is still an answer
/// (Linux atkbd takes it too); one with a parity error is not, and the command is sent again after the timeout.
fn led_answer(st: u8, byte: u8) {
    if !LED_BUSY.load(Ordering::Relaxed) { return; }
    let err = st & (ST_TIMEOUT | ST_PARITY) != 0;
    if err { LED_STAT[3].fetch_add(1, Ordering::Relaxed); }
    match byte {
        kbd_led::ACK => led_trace(1, b'A', st, byte),
        kbd_led::RESEND => led_trace(2, b'R', st, byte),
        _ => { LED_STAT[4].fetch_add(1, Ordering::Relaxed); return; }
    }
    if st & ST_PARITY == 0 { LED_REPLY.store(byte, Ordering::Relaxed); }
}

/// `/proc/kbdled`: how the keyboard answers the LED commands.
pub fn led_proc_text() -> Option<alloc::string::String> {
    use core::fmt::Write;
    let (r, n) = (Ordering::Relaxed, LED_TRACE_N.load(Ordering::Relaxed));
    let mut s = alloc::string::String::new();
    let _ = writeln!(s, "present {} aux_busy {} hold {} busy {}", present() as u8, AUX_BUSY.load(r) as u8,
        LED_HOLD.load(r) as u8, LED_BUSY.load(r) as u8);
    for (name, v) in ["written", "ack", "resend", "error_flagged", "other"].iter().zip(&LED_STAT)
        .chain(["timeouts", "gave_up", "wanted"].iter().zip(&LED_SEEN)) { let _ = writeln!(s, "{name} {}", v.load(r)); }
    for i in n.saturating_sub(LED_TRACE.len() as u32)..n {
        let v = LED_TRACE[i as usize % LED_TRACE.len()].load(r);
        let _ = writeln!(s, "{} {} status {:#04x} byte {:#04x}", v >> 24, (v >> 16) as u8 as char, (v >> 8) as u8, v as u8);
    }
    Some(s)
}

/// Drain stale output. False if it never empties (a stuck/absent device).
pub(crate) unsafe fn flush() -> bool {
    for _ in 0..16 {
        let st = inb(STATUS);
        if st == 0xFF { return false; }
        if st & ST_OBF == 0 { return true; }
        let _ = inb(DATA);
    }
    inb(STATUS) & ST_OBF == 0
}

/// Probe the controller. `acpi_8042`: the FADT's IAPC_BOOT_ARCH "8042" bit,
/// when the FADT is revision 2 or later (None = no usable FADT).
pub fn init(acpi_8042: Option<bool>) {
    // A clear FADT bit is only a note: vendors (HP) clear it on machines
    // that have an i8042. Like Linux, probe anyway; the status port reading
    // 0xFF means no controller.
    let fadt_absent = acpi_8042 == Some(false);
    if fadt_absent {
        log("[I8042] FADT says no 8042 (ignored, as Linux); ");
    }
    match unsafe { probe() } {
        Ok(()) => {
            PRESENT.store(true, Ordering::Release);
            evdev_server::note_ps2_keyboard();
            if fadt_absent { log("probe: present, self-test 0x55, kbd port ok\n"); }
            else { log("[I8042] PS/2 controller present (self-test 0x55, kbd port ok)\n"); }
        }
        Err(why) => {
            if !fadt_absent { log("[I8042] "); }
            log("no PS/2 controller: ");
            log(why);
            log("\n");
            mask_irq();
        }
    }
}

/// `i8042.off=1`: never touch ports 0x60/0x64 (bisect knob for firmware
/// whose USB legacy emulation traps them). `recheck` still probes later,
/// after the xHCI BIOS handoff.
pub fn init_disabled() {
    log("[I8042] i8042.off=1: PS/2 controller not probed at boot\n");
    mask_irq();
}

unsafe fn probe() -> Result<(), &'static str> {
    if inb(STATUS) == 0xFF { return Err("status port reads 0xFF"); }
    if !flush() { return Err("output buffer never empties"); }
    if !command(0x20) { return Err("timeout writing a command"); }
    let ctr = wait_read().ok_or("no reply to READ COMMAND BYTE")?;
    if !command(0xAA) { return Err("timeout writing the self-test command"); }
    match wait_read() {
        Some(0x55) => {}
        Some(_) => return Err("self-test failed"),
        None => return Err("no reply to the self-test"),
    }
    // Keyboard IRQ + translation on, keyboard clock enabled; AUX IRQ off
    // and AUX clock OFF until `psmouse::init` has set the pointing device
    // up: with the clock on and nobody reading, a touchpad's bytes sit in the
    // shared output buffer and block every keystroke behind them.
    let new_ctr = (ctr | 0x01 | 0x40 | 0x20) & !(0x02 | 0x10);
    if !command(0x60) || !wait_write() { return Err("timeout writing the command byte"); }
    outb(DATA, new_ctr);
    if !command(0xA7) { return Err("timeout disabling the AUX port"); }
    if !command(0xAE) { return Err("timeout enabling the keyboard port"); }
    let _ = flush();
    Ok(())
}

/// Re-validate after something that can make an emulated controller go away
/// (the xHCI BIOS handoff). Logs and disables the driver if it is gone.
pub fn recheck(when: &str) {
    if !present() {
        // Not found earlier (floating ports, or a failed probe): the real
        // controller may only be reachable now that USB legacy emulation is
        // off. Probing is bounded and safe on absent hardware.
        if unsafe { probe() }.is_ok() {
            LED_RESET.store(true, Ordering::SeqCst);
            PRESENT.store(true, Ordering::Release);
            evdev_server::note_ps2_keyboard();
            unsafe { super::ioapic::set_isa_irq(1, super::cpus::bsp_apic_id().min(0xFF) as u8, 33) };
            log_irq1_route();
            log("[I8042] PS/2 controller found ");
            log(when);
            log(" (self-test 0x55, kbd port ok)\n");
        }
        return;
    }
    let st = unsafe { inb(STATUS) };
    if st == 0xFF {
        PRESENT.store(false, Ordering::Release);
        mask_irq();
        log("[I8042] PS/2 controller gone ");
        log(when);
        log(" (it was the firmware's USB legacy emulation); PS/2 input disabled\n");
    }
}

fn mask_irq() {
    unsafe { super::ioapic::mask_isa_irq(1, 33) };
}

/// Called from the i8042 IRQ handler (vector 33, which serves both IRQ 1
/// and, once the PS/2 mouse is up, IRQ 12): drains the output buffer and
/// routes each byte by the status register's AUX bit.
pub fn on_irq() {
    if !present() || AUX_BUSY.load(Ordering::Acquire) { return; }
    unsafe {
        for _ in 0..16 {
            let st = inb(STATUS);
            if st == 0xFF {
                // The ports float: whatever raised the IRQ, no byte here is real.
                if BAD_STATUS.fetch_add(1, Ordering::Relaxed) >= 8 {
                    PRESENT.store(false, Ordering::Release);
                    mask_irq();
                }
                return;
            }
            if st & ST_OBF == 0 { return; }
            let byte = inb(DATA);
            if st & ST_AUX != 0 && MUX.load(Ordering::Relaxed) {
                // As Linux i8042_interrupt: on MUXERR, 0xFC-0xFF are a
                // timeout/parity report of the port in bits 6-7; any other
                // byte is data from the port that last spoke.
                let mut port = (st >> 6) & 3;
                let mut err = false;
                if st & ST_MUXERR != 0 {
                    if byte >= 0xFC { err = true; } else { port = MUX_LAST.load(Ordering::Relaxed); }
                }
                MUX_LAST.store(port, Ordering::Relaxed);
                drivers::psmouse::on_byte(port as usize, byte, err);
                continue;
            }
            let err = st & (ST_TIMEOUT | ST_PARITY) != 0;
            if st & ST_AUX != 0 {
                // Mouse/touchpad bytes are not keystrokes.
                drivers::psmouse::on_byte(drivers::psmouse::LEGACY, byte, err);
                continue;
            }
            led_answer(st, byte);
            // Error-flagged bytes are garbage.
            if err { continue; }
            handle_scancode(byte);
        }
    }
}

fn handle_scancode(scancode: u8) {
    // Controller/keyboard protocol bytes, never key codes in set 1: overrun
    // (00/FF), self-test failure (FC/FD), echo (EE), ACK (FA), resend (FE).
    // (AA is also LShift-up and is kept.)
    if matches!(scancode, 0x00 | 0xFF | 0xEE | 0xFA | 0xFC | 0xFD | 0xFE) { return; }
    let skip = SKIP.load(Ordering::Relaxed);
    if skip > 0 { SKIP.store(skip - 1, Ordering::Relaxed); return; }
    if scancode == 0xE1 {
        // Pause/Break: E1 1D 45 E1 9D C5, no release; not mapped.
        SKIP.store(5, Ordering::Relaxed);
        return;
    }
    if scancode == 0xE0 {
        unsafe { EXTENDED = true; }
        return;
    }

    let is_up = (scancode & 0x80) != 0;
    let code = scancode & 0x7F;
    let is_ext = unsafe { EXTENDED };
    unsafe { EXTENDED = false; }

    let ev_code = if is_ext {
        match code {
            0x1C => 96,  // KEY_KPENTER
            0x1D => 97,  // KEY_RIGHTCTRL
            0x12 => 224, // KEY_BRIGHTNESSDOWN (HP EliteBook 840 G5)
            0x17 => 225, // KEY_BRIGHTNESSUP (HP EliteBook 840 G5)
            0x20 => 113, // KEY_MUTE
            0x2E => 114, // KEY_VOLUMEDOWN
            0x30 => 115, // KEY_VOLUMEUP
            0x35 => 98,  // KEY_KPSLASH
            0x38 => 100, // KEY_RIGHTALT
            0x47 => 102, // KEY_HOME
            0x48 => 103, // KEY_UP
            0x49 => 104, // KEY_PAGEUP
            0x4B => 105, // KEY_LEFT
            0x4D => 106, // KEY_RIGHT
            0x4F => 107, // KEY_END
            0x50 => 108, // KEY_DOWN
            0x51 => 109, // KEY_PAGEDOWN
            0x52 => 110, // KEY_INSERT
            0x53 => 111, // KEY_DELETE
            0x37 => 99,  // KEY_SYSRQ (Print Screen)
            0x46 => 119, // KEY_PAUSE (Ctrl+Pause)
            0x5B => 125, // KEY_LEFTMETA
            0x5C => 126, // KEY_RIGHTMETA
            0x5D => 127, // KEY_COMPOSE (Menu)
            0x10 => 165, // KEY_PREVIOUSSONG
            0x19 => 163, // KEY_NEXTSONG
            0x22 => 164, // KEY_PLAYPAUSE
            0x24 => 166, // KEY_STOPCD
            _ => 0,
        }
    } else {
        match code {
            0x01 => 1,   // KEY_ESC
            0x02 => 2,   // KEY_1
            0x03 => 3,   // KEY_2
            0x04 => 4,   // KEY_3
            0x05 => 5,   // KEY_4
            0x06 => 6,   // KEY_5
            0x07 => 7,   // KEY_6
            0x08 => 8,   // KEY_7
            0x09 => 9,   // KEY_8
            0x0A => 10,  // KEY_9
            0x0B => 11,  // KEY_0
            0x0C => 12,  // KEY_MINUS
            0x0D => 13,  // KEY_EQUAL
            0x0E => 14,  // KEY_BACKSPACE
            0x0F => 15,  // KEY_TAB
            0x10 => 16,  // KEY_Q
            0x11 => 17,  // KEY_W
            0x12 => 18,  // KEY_E
            0x13 => 19,  // KEY_R
            0x14 => 20,  // KEY_T
            0x15 => 21,  // KEY_Y
            0x16 => 22,  // KEY_U
            0x17 => 23,  // KEY_I
            0x18 => 24,  // KEY_O
            0x19 => 25,  // KEY_P
            0x1A => 26,  // KEY_LEFTBRACE
            0x1B => 27,  // KEY_RIGHTBRACE
            0x1C => 28,  // KEY_ENTER
            0x1D => 29,  // KEY_LEFTCTRL
            0x1E => 30,  // KEY_A
            0x1F => 31,  // KEY_S
            0x20 => 32,  // KEY_D
            0x21 => 33,  // KEY_F
            0x22 => 34,  // KEY_G
            0x23 => 35,  // KEY_H
            0x24 => 36,  // KEY_J
            0x25 => 37,  // KEY_K
            0x26 => 38,  // KEY_L
            0x27 => 39,  // KEY_SEMICOLON
            0x28 => 40,  // KEY_APOSTROPHE
            0x29 => 41,  // KEY_GRAVE
            0x2A => 42,  // KEY_LEFTSHIFT
            0x2B => 43,  // KEY_BACKSLASH
            0x2C => 44,  // KEY_Z
            0x2D => 45,  // KEY_X
            0x2E => 46,  // KEY_C
            0x2F => 47,  // KEY_V
            0x30 => 48,  // KEY_B
            0x31 => 49,  // KEY_N
            0x32 => 50,  // KEY_M
            0x33 => 51,  // KEY_COMMA
            0x34 => 52,  // KEY_DOT
            0x35 => 53,  // KEY_SLASH
            0x36 => 54,  // KEY_RIGHTSHIFT
            0x37 => 55,  // KEY_KPASTERISK
            0x38 => 56,  // KEY_LEFTALT
            0x39 => 57,  // KEY_SPACE
            0x3A => 58,  // KEY_CAPSLOCK
            0x3B => 59,  // KEY_F1
            0x3C => 60,  // KEY_F2
            0x3D => 61,  // KEY_F3
            0x3E => 62,  // KEY_F4
            0x3F => 63,  // KEY_F5
            0x40 => 64,  // KEY_F6
            0x41 => 65,  // KEY_F7
            0x42 => 66,  // KEY_F8
            0x43 => 67,  // KEY_F9
            0x44 => 68,  // KEY_F10
            0x45..=0x53 => code as u16, // KEY_NUMLOCK, KEY_SCROLLLOCK, keypad KEY_KP7..KEY_KPDOT
            0x56 => 86,  // KEY_102ND
            0x57 => 87,  // KEY_F11
            0x58 => 88,  // KEY_F12
            _ => 0,
        }
    };

    if ev_code == 0 {
        log_unmapped(is_ext, code, is_up);
    }
    if ev_code != 0 {
        evdev_server::push_event(0, 1 /* EV_KEY */, ev_code, if is_up { 0 } else { 1 });
        evdev_server::push_event(0, 0 /* EV_SYN */, 0, 0);
        // PS/2 IRQ, not the tick — flush here so coalescing costs this path no
        // latency either. No-op unless the burst mode is compiled in.
        evdev_server::flush_pending_wake();
    }
}

/// Saved controller configuration byte across a system-sleep cycle.
static PM_CTR: AtomicU32 = AtomicU32::new(0);

/// System-sleep suspend hook (kernel pm): disable the keyboard and AUX ports
/// so no byte arrives while the devices are quiesced; the devices themselves
/// keep their state (no reset), as on a Linux freeze. The polled reads run
/// with the port taken ([`aux_take`]) so the IRQ handler leaves the output
/// buffer alone. LED commands stay held until [`pm_resume`].
/// Ok(None): no controller; Ok(Some(ctr)): ports disabled.
pub fn pm_suspend() -> Result<Option<u8>, &'static str> {
    if !present() { return Ok(None); }
    aux_take();
    let r = unsafe {
        if !command(0xAD) { Err("timeout disabling the keyboard port") } else {
            for _ in 0..32 { if inb(STATUS) & 1 == 0 { break; } let _ = inb(DATA); }
            let mut ctr = None;
            if command(0x20) {
                for _ in 0..4 {
                    match wait_read() {
                        // A late AUX byte (status bit 5) is not the answer.
                        Some(b) => { if inb(STATUS) & 0x20 == 0 || ctr.is_none() { ctr = Some(b); break; } }
                        None => break,
                    }
                }
            }
            match ctr {
                None => { let _ = command(0xAE); Err("no answer to READ CTR") }
                Some(c) => {
                    PM_CTR.store(c as u32 | 0x100, Ordering::SeqCst);
                    if !command(0xA7) { let _ = command(0xAE); Err("timeout disabling the AUX port") } else {
                        for _ in 0..32 { if inb(STATUS) & 1 == 0 { break; } let _ = inb(DATA); }
                        Ok(c)
                    }
                }
            }
        }
    };
    if r.is_ok() { AUX_BUSY.store(false, Ordering::SeqCst); } else { aux_release(); }
    r.map(Some)
}

/// System-sleep resume hook: re-enable the keyboard port, and the AUX port
/// when the saved configuration byte had its clock enabled (bit 5 clear).
/// Ok(None): nothing saved; Ok(Some(aux)): ports enabled (AUX too when `aux`).
pub fn pm_resume() -> Result<Option<bool>, &'static str> {
    let saved = PM_CTR.swap(0, Ordering::SeqCst);
    if saved & 0x100 == 0 { return Ok(None); }
    let aux = saved & 0x20 == 0;
    let ok = unsafe { command(0xAE) && (!aux || command(0xA8)) };
    aux_release();
    if !ok { return Err("timeout re-enabling the ports"); }
    Ok(Some(aux))
}
