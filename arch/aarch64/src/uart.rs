//! PL011 UART driver for AArch64.

#[allow(unused_imports)]
use leandros_lib::mmio::{MmioRd, MmioWr};

// ── Board-specific constants ──────────────────────────────────────────────────

/// MMIO base address of the PL011.
#[cfg(not(any(feature = "rpi5", feature = "raspi4b")))]
pub const BASE: usize = 0x0900_0000;       // QEMU virt

/// RPi 5 / BCM2712 `uart10` — the PL011 behind the board's dedicated 3-pin
/// JST-SH debug connector, and the node the vendored
/// `target/rpi5-uefi/bcm2712-rpi-5-b.dtb` aliases as `console`. The DTB spells
/// it `serial@7d001000` under the `soc` bus, whose
/// `ranges = <0x7c000000 0x10 0x7c000000 0x4000000>` translates that to CPU
/// physical 0x10_7D001000.
///
/// Explicitly *not* the UART on GPIO 14/15: on the Pi 5 that one lives inside
/// the RP1 southbridge (`/axi/pcie@120000/rp1/serial@30000`, the DTB's
/// `serial0`) and is unreachable without PCIe enumeration and RP1 bring-up. A
/// serial cable on the 40-pin header sees nothing from this driver.
#[cfg(feature = "rpi5")]
pub const BASE: usize = 0x107D_0010_00;

/// QEMU -M raspi4b PL011 (BCM2711 peripheral base 0xFE000000 + UART0 offset
/// 0x201000). Verified live via QMP `info mtree` — see drivers/src/sdhci.rs's
/// top-of-file comment for the rest of the raspi4b address set.
#[cfg(feature = "raspi4b")]
pub const BASE: usize = 0xFE20_1000;

/// Integer baud-rate divisor.
#[cfg(not(any(feature = "rpi5", feature = "raspi4b")))]
const IBRD_VAL: u32 = 13;

// QEMU's raspi4b pl011 model clocks UART0 at 48MHz, giving a 115200-baud
// divisor of 48_000_000 / (16 * 115200) = 26 + 1/24.
#[cfg(feature = "raspi4b")]
const IBRD_VAL: u32 = 26;

// There is deliberately no rpi5 arm here: that path inherits whatever the
// firmware programmed rather than computing its own divisor. See `reinit`.
//
// The DTB is not a usable source for it. `uart10`'s "uartclk" input is the
// `clk_uart` fixed-clock, `clock-frequency = <0x8ca000>` = 9,216,000 Hz, which
// would put the 115200 divisor at exactly 5 — but programming 5 produced
// garbage on real hardware (markers arriving as 0x9E 0xC1 instead of "AB..."),
// while the firmware's own output through the same UART is clean. So the DTB
// node describes what Linux is told to assume, not what the firmware actually
// clocks the port at, and the honest thing is to not second-guess a working
// configuration we can simply keep.

/// Fractional baud-rate divisor.
#[cfg(not(any(feature = "rpi5", feature = "raspi4b")))]
const FBRD_VAL: u32 = 1;

#[cfg(feature = "raspi4b")]
const FBRD_VAL: u32 = 3;



// ── Register offsets ──────────────────────────────────────────────────────────
const DR:   usize = 0x000;
const FR:   usize = 0x018;
const IBRD: usize = 0x024;
const FBRD: usize = 0x028;
const LCRH: usize = 0x02C;
const CR:   usize = 0x030;
const IMSC: usize = 0x038;
const ICR:  usize = 0x044;
const RSR:  usize = 0x004; // RSR on read, ECR on write
const IFLS: usize = 0x034;
/// LCRH.FEN: enable the 32-entry FIFOs. Without it the PL011 holds ONE byte.
#[cfg(feature = "rpi5")]
const LCRH_FEN: u32 = 1 << 4;
/// DR error bits that travel with each received byte.
const DR_OE: u32 = 1 << 11;
const DR_ERR: u32 = 0xF << 8; // OE | BE | PE | FE

// ── Flag register bits ────────────────────────────────────────────────────────
const FR_RXFE: u32 = 1 << 4;
const FR_TXFF: u32 = 1 << 5;

// ── Runtime UART base ─────────────────────────────────────────────────────────
static mut UART_BASE_ADDR: usize = BASE;

// ── Register helpers ──────────────────────────────────────────────────────────

/// Early-boot addressing (set by `early::setup` on the Limine path, reset by
/// `set_base`/`reinit` once `arch_aarch64::init` maps the HHDM alias).
pub const EARLY_LEGACY: u8 = 0;
/// The physical address translates (bootloader map or `early` hook): use it.
pub const EARLY_IDENT: u8 = 1;
/// Nothing maps the UART yet: drop output instead of faulting.
pub const EARLY_SILENT: u8 = 2;
static EARLY_MODE: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(EARLY_LEGACY);

pub fn set_early_mode(m: u8) { EARLY_MODE.store(m, core::sync::atomic::Ordering::Relaxed); }

/// Effective register base, or None when the UART is not reachable yet.
#[inline(always)]
unsafe fn reg_base() -> Option<usize> {
    let mut base = UART_BASE_ADDR;
    match EARLY_MODE.load(core::sync::atomic::Ordering::Relaxed) {
        EARLY_IDENT => return Some(base),
        EARLY_SILENT => return None,
        _ => {}
    }
    // If MMU is enabled (TTBR1_EL1 is not 0), use the HHDM address
    let ttbr1: u64;
    core::arch::asm!("mrs {}, ttbr1_el1", out(reg) ttbr1);
    if ttbr1 != 0 && base < 0xFFFF_0000_0000_0000 {
        extern "C" { fn mm_get_hhdm_offset() -> u64; }
        let hhdm = mm_get_hhdm_offset() as usize;
        if hhdm != 0 {
            base += hhdm;
        }
    }
    Some(base)
}

// ── Platform console selection (ACPI SPCR) ───────────────────────────────────
//
// The driver below speaks PL011. A 16550-compatible MMIO console (AWS Graviton
// publishes one through SPCR) is served by translating the few PL011 accesses
// the driver makes (`DR`, `FR`, `IMSC`; everything else is a no-op) onto the
// 16550 registers, with the register shift / access width SPCR names.
static PHYS_BASE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(BASE);
static KIND_16550: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static REG_SHIFT: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
static ACCESS_BYTES: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(1);

/// Physical base of the console UART (the compile-time default until an ACPI
/// boot overrides it with SPCR's).
#[inline] pub fn phys_base() -> usize { PHYS_BASE.load(core::sync::atomic::Ordering::Relaxed) }

/// Select the console UART discovered through SPCR. Must run before
/// `arch::init` maps it. `ns16550` selects the 16550 backend.
pub unsafe fn set_platform(phys: usize, ns16550: bool, reg_shift: u8, access_bytes: u8) {
    use core::sync::atomic::Ordering::Relaxed;
    PHYS_BASE.store(phys, Relaxed);
    KIND_16550.store(ns16550, Relaxed);
    REG_SHIFT.store(reg_shift, Relaxed);
    ACCESS_BYTES.store(access_bytes, Relaxed);
    UART_BASE_ADDR = phys;
}

#[inline(always)]
unsafe fn ns_rd(b: usize, idx: usize) -> u32 {
    use core::sync::atomic::Ordering::Relaxed;
    let a = b + (idx << REG_SHIFT.load(Relaxed));
    match ACCESS_BYTES.load(Relaxed) {
        4 => leandros_lib::mmio::read(a as *const u32),
        2 => leandros_lib::mmio::read(a as *const u16) as u32,
        _ => leandros_lib::mmio::read(a as *const u8) as u32,
    }
}

#[inline(always)]
unsafe fn ns_wr(b: usize, idx: usize, v: u32) {
    use core::sync::atomic::Ordering::Relaxed;
    let a = b + (idx << REG_SHIFT.load(Relaxed));
    match ACCESS_BYTES.load(Relaxed) {
        4 => leandros_lib::mmio::write(a as *mut u32, v),
        2 => leandros_lib::mmio::write(a as *mut u16, v as u16),
        _ => leandros_lib::mmio::write(a as *mut u8, v as u8),
    }
}

#[inline(always)]
unsafe fn rd(off: usize) -> u32 {
    match reg_base() {
        Some(b) if KIND_16550.load(core::sync::atomic::Ordering::Relaxed) => match off {
            DR => ns_rd(b, boot::acpi_a64::NS_RBR),
            FR => boot::acpi_a64::fr_from_lsr(ns_rd(b, boot::acpi_a64::NS_LSR)),
            _ => 0,
        },
        Some(b) => ((b + off) as *const u32).mmio_read(),
        None => 0,
    }
}

#[inline(always)]
unsafe fn wr(off: usize, val: u32) {
    match reg_base() {
        Some(b) if KIND_16550.load(core::sync::atomic::Ordering::Relaxed) => match off {
            DR => ns_wr(b, boot::acpi_a64::NS_RBR, val & 0xFF),
            IMSC => ns_wr(b, boot::acpi_a64::NS_IER, (val != 0) as u32),
            _ => {}
        },
        Some(b) => ((b + off) as *mut u32).mmio_write(val),
        None => {}
    }
}


unsafe fn leave_early() {
    if EARLY_MODE.swap(EARLY_LEGACY, core::sync::atomic::Ordering::Relaxed) != EARLY_LEGACY {
        crate::early::teardown();
    }
}

// ── Initialise ────────────────────────────────────────────────────────────────

pub unsafe fn init() {
    // Default initialization — doesn't touch registers if MMU might be on
}

/// Force set the UART base (e.g. to a virtual address).
pub unsafe fn set_base(base: usize) {
    UART_BASE_ADDR = base;
    leave_early();
}

/// The baud programming `reinit` ended up installing, recorded so `arch::init`
/// can report it. On rpi5 these are read back from the live port rather than
/// chosen, and are the only direct evidence of what the firmware clocks
/// `uart10` at.
pub static mut UART_IBRD_SEEN: u32 = 0;
pub static mut UART_FBRD_SEEN: u32 = 0;

pub unsafe fn reinit(base: usize) {
    UART_BASE_ADDR = base;
    leave_early();

    // Keep the firmware's divisor and line control on real hardware. It has
    // demonstrably got 115200 right — its whole boot log arrives clean through
    // this port — and we have no trustworthy figure for BCM2712's UARTCLK to
    // recompute one from. Overwriting it with a divisor derived from the DTB's
    // clk_uart turned every marker into noise.
    #[cfg(feature = "rpi5")]
    let (ibrd, fbrd, lcrh) = (rd(IBRD), rd(FBRD), rd(LCRH) | LCRH_FEN);
    #[cfg(not(feature = "rpi5"))]
    let (ibrd, fbrd, lcrh) = (IBRD_VAL, FBRD_VAL, (0b11 << 5) | (1 << 4));

    UART_IBRD_SEEN = ibrd;
    UART_FBRD_SEEN = fbrd;

    wr(CR,   0);
    wr(IBRD, ibrd);
    wr(FBRD, fbrd);
    wr(LCRH, lcrh);
    // RX interrupt at 1/8 full (4 bytes), TX at 1/8; leftovers below the
    // trigger raise the receive-timeout interrupt (RTIM) instead. A low RX
    // trigger leaves 28 of the 32 FIFO slots as headroom for IRQ latency
    // (~2.4 ms at 115200; the kernel runs syscalls with IRQs masked).
    // Explicit, because on the Pi the firmware owns the port before us.
    wr(IFLS, (0b000 << 3) | 0b000);
    wr(RSR, 0); // clear latched errors
    wr(CR,   (1 << 0) | (1 << 8) | (1 << 9));

    // Enable RX interrupt (bit 4) and RT interrupt (bit 6)
    wr(IMSC, (1 << 4) | (1 << 6));
}

/// Unmask (`true`) or mask the RX + RX-timeout interrupts — serial input flow
/// control, see `evdev_server::serial_rx_drain`. Touches the device only on a
/// change, so the per-tick call costs no MMIO exit in the common case.
pub unsafe fn set_rx_irq(on: bool) {
    use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
    static RX_MASKED: AtomicBool = AtomicBool::new(false);
    if UART_BASE_ADDR == 0 || RX_MASKED.load(Relaxed) != on { return; }
    RX_MASKED.store(!on, Relaxed);
    wr(IMSC, if on { (1 << 4) | (1 << 6) } else { 0 });
}

/// Diagnostic snapshot of the console PL011's interrupt state:
/// `(IMSC, RIS, MIS, FR, CR)`; zeros before the port is mapped.
pub fn irq_regs() -> (u32, u32, u32, u32, u32) {
    unsafe {
        if UART_BASE_ADDR == 0 { return (0, 0, 0, 0, 0); }
        (rd(IMSC), rd(0x03C), rd(0x040), rd(FR), rd(CR))
    }
}

/// Raw `UARTIMSC` write, for `gic::probe_uart_line` only (it restores the
/// value it read from `irq_regs`, so the RX-mask bookkeeping stays valid).
pub unsafe fn write_imsc(v: u32) {
    if UART_BASE_ADDR == 0 { return; }
    wr(IMSC, v);
}

/// True when the RX FIFO holds at least one byte (FR.RXFE clear).
pub fn rx_pending() -> bool {
    unsafe { UART_BASE_ADDR != 0 && rd(FR) & FR_RXFE == 0 }
}

pub unsafe fn clear_irq() {
    if UART_BASE_ADDR == 0 { return; }
    wr(ICR, (1 << 4) | (1 << 6));
}

/// How long `putc` will wait for the PL011 TX FIFO before giving the byte up,
/// in CNTVCT ticks. Derived from CNTFRQ_EL0 so it is a real ~10 ms regardless of
/// the counter's rate, with a fixed fallback if firmware left CNTFRQ zero.
#[inline(always)]
unsafe fn tx_wait_ticks() -> u64 {
    let f: u64;
    core::arch::asm!("mrs {}, cntfrq_el0", out(reg) f, options(nomem, nostack));
    if f == 0 { 100_000 } else { f / 100 }
}

#[inline(always)]
unsafe fn cntvct_raw() -> u64 {
    let v: u64;
    core::arch::asm!("mrs {}, cntvct_el0", out(reg) v, options(nomem, nostack));
    v
}

/// Latched when a `putc` wait expires; cleared by the first later probe that
/// finds the FIFO with room. See `arch_x86_64::putc` for why both exist.
static TX_WEDGED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// `putc_patient`'s own latch (see `arch_x86_64::USER_TX_WEDGED`).
static USER_TX_WEDGED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Bytes of a user `write(2)` to the console dropped (subset of `UART_TX_DROPPED`).
pub static USER_TX_DROPPED: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// Console bytes dropped because the PL011 TX FIFO never drained in time. The
/// x86_64 counterpart is `arch_x86_64::UART_TX_DROPPED`.
pub static UART_TX_DROPPED: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

pub unsafe fn putc(c: u8) {
    let _ = putc_within(c, tx_wait_ticks(), &TX_WEDGED);
}

/// `putc` for process-context console output (a user `write(2)` to the
/// console): 20x the wait (200 ms) and its own latch. A slow host reader is
/// back-pressure a tty writer should wait out, not output to discard; see
/// `arch_x86_64::putc_patient` for the measured loss this prevents (there the
/// socket chardev buffers only ~278 one-byte writes on a Linux host).
pub unsafe fn putc_patient(c: u8) {
    if !putc_within(c, tx_wait_ticks().saturating_mul(20), &USER_TX_WEDGED) {
        USER_TX_DROPPED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
}

unsafe fn putc_within(c: u8, wait_ticks: u64, wedged: &core::sync::atomic::AtomicBool) -> bool {
    use core::sync::atomic::Ordering::Relaxed;
    // Basic check: if UART_BASE_ADDR is physical and MMU is on, we might fault.
    if UART_BASE_ADDR == 0 { return true; }

    // Deadline + wedge latch, for the same reason as the x86_64 16550 path (see
    // arch/x86_64/src/lib.rs::putc): `putc` runs in IRQ context, and a host
    // chardev back end that stops accepting bytes leaves TXFF asserted
    // indefinitely. Waiting for it without a deadline freezes the tick, the
    // scheduler and the virtio-input drain on this CPU; dropping the byte does
    // not. Console output may be lost, an interrupt handler may not be stalled.
    if wedged.load(Relaxed) {
        if rd(FR) & FR_TXFF != 0 {
            UART_TX_DROPPED.fetch_add(1, Relaxed);
            return false;
        }
        wedged.store(false, Relaxed);
    } else {
        let deadline = cntvct_raw().wrapping_add(wait_ticks);
        loop {
            let fr = rd(FR);
            if fr & FR_TXFF == 0 { break; }
            // Waiting out the TX FIFO (~87 us a byte at 115200) usually runs
            // with IRQs masked (syscalls do), long enough for a pasted line
            // to overrun the 32-byte RX FIFO. Keep RX moving meanwhile.
            if fr & FR_RXFE == 0 { rx_rescue(); }
            gap_mark();
            if cntvct_raw().wrapping_sub(deadline) < (1u64 << 63) {
                wedged.store(true, Relaxed);
                UART_TX_DROPPED.fetch_add(1, Relaxed);
                return false;
            }
            core::hint::spin_loop();
        }
    }
    wr(DR, c as u32);
    true
}

/// Software extension of the RX FIFO. `rx_rescue` (TX wait loop, any CPU,
/// any IRQ state) moves hardware bytes in; `getc` takes them out first, so
/// byte order is kept. Both hold `RX_LOCK` for a few MMIO reads at most.
const RX_RING_LEN: usize = 1024;
static mut RX_RING: [u8; RX_RING_LEN] = [0; RX_RING_LEN];
static mut RX_HEAD: usize = 0; // next pop
static mut RX_TAIL: usize = 0; // next push
static RX_LOCK: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Take `RX_LOCK` with IRQs masked (returns the saved DAIF): `uart_irq` ->
/// `getc` spins on it, so the holder must not be interruptible on its CPU.
#[inline(always)]
fn rx_try_lock() -> Option<u64> {
    use core::sync::atomic::Ordering::*;
    let daif: u64;
    unsafe { core::arch::asm!("mrs {}, daif", "msr daifset, #2", out(reg) daif, options(nomem, nostack)); }
    if RX_LOCK.compare_exchange(false, true, Acquire, Relaxed).is_ok() { return Some(daif); }
    unsafe { core::arch::asm!("msr daif, {}", in(reg) daif, options(nomem, nostack)); }
    None
}
#[inline(always)]
fn rx_unlock(daif: u64) {
    RX_LOCK.store(false, core::sync::atomic::Ordering::Release);
    unsafe { core::arch::asm!("msr daif, {}", in(reg) daif, options(nomem, nostack)); }
}

/// Read one byte from the hardware FIFO (caller saw RXFE clear), counting
/// overrun / framing errors.
/// Optional `fn(byte, is_break, now_ms)` run on every byte read from the
/// hardware FIFO, under RX_LOCK with IRQs masked, on whichever CPU drains it
/// (rpi5 serial reset sequence, lane piwdt). Must take no lock. 0 = none.
pub static RX_BYTE_HOOK: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
const DR_BE: u32 = 1 << 10;

unsafe fn rx_hw_byte() -> u8 {
    use core::sync::atomic::Ordering::Relaxed;
    let d = rd(DR);
    let h = RX_BYTE_HOOK.load(Relaxed);
    if h != 0 {
        let f: fn(u8, bool, u64) = core::mem::transmute(h);
        f((d & 0xFF) as u8, d & DR_BE != 0, ticks_to_us(cntvct_raw()) / 1000);
    }
    if d & DR_ERR != 0 {
        if d & DR_OE != 0 { UART_RX_OVERRUNS.fetch_add(1, Relaxed); }
        else { UART_RX_ERRORS.fetch_add(1, Relaxed); }
        wr(RSR, 0);
    }
    (d & 0xFF) as u8
}

/// Move the RX FIFO into `RX_RING` and pend the UART interrupt so the normal
/// drain (`uart_irq` -> `getc`) delivers the bytes as soon as IRQs open.
unsafe fn rx_rescue() {
    use core::sync::atomic::Ordering::Relaxed;
    let Some(daif) = rx_try_lock() else { return };
    let mut n = 0u64;
    while RX_TAIL.wrapping_sub(RX_HEAD) < RX_RING_LEN && rd(FR) & FR_RXFE == 0 {
        RX_RING[RX_TAIL % RX_RING_LEN] = rx_hw_byte();
        RX_TAIL = RX_TAIL.wrapping_add(1);
        n += 1;
    }
    rx_unlock(daif);
    if n != 0 {
        UART_RX_RESCUED.fetch_add(n, Relaxed);
        super::gic::pend_uart_irq();
    }
}

/// Service the RX FIFO from inside a long IRQ-masked section (console write,
/// framebuffer scroll/blit): one FR read, and `rx_rescue` when bytes wait.
/// Also a service point for the `txgap` measurement.
pub fn rx_poll() {
    unsafe {
        if UART_BASE_ADDR == 0 { return; }
        gap_mark();
        if rd(FR) & FR_RXFE == 0 { rx_rescue(); }
    }
}

/// `txgap`: the longest stretch of a console write (`tx_window_begin` ..
/// `tx_window_end`) that went without an RX service point (`rx_poll`, or a
/// TX-wait iteration, which also samples RX). Console writes run with IRQs
/// masked, so this is the IRQ-off window the console output path imposes on
/// RX; it must stay well under one RX FIFO (32 bytes = ~2.8 ms at 115200).
/// CNTVCT ticks; 0 = no window open.
///
/// Only the CPU that opened the window counts (`TXGAP_CPU`). Others come through `gap_mark` too, for a line of their own
/// or while they draw on the screen; their cycle counters are not in step with this one's, and one reading of each once
/// gave a gap of 2^64 cycles.
static TXGAP_LAST: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static TXGAP_CPU: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(usize::MAX);
static TXGAP_MAX_TICKS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Longest cpu0 timer-interrupt lateness (the tick fired this long after its
/// grid point): an upper bound on any IRQ-masked section on the CPU the RX
/// interrupt targets, console or not. CNTVCT ticks; see `timer::on_tick`.
pub static IRQ_LATE_MAX_TICKS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

#[inline(always)]
fn gap_mark() {
    use core::sync::atomic::Ordering::Relaxed;
    let last = TXGAP_LAST.load(core::sync::atomic::Ordering::Acquire);
    if last == 0 || TXGAP_CPU.load(Relaxed) != unsafe { crate::smp::arch_cpu_id() } { return; }
    let now = unsafe { cntvct_raw() };
    TXGAP_MAX_TICKS.fetch_max(now.wrapping_sub(last), Relaxed);
    if GAPCYC_ON.load(Relaxed) {
        let c = unsafe { ccnt() };
        GAPCYC_MAX.fetch_max(c.wrapping_sub(GAPCYC_LAST.swap(c, Relaxed)), Relaxed);
    }
    TXGAP_LAST.store(now, Relaxed);
}

pub fn tx_window_begin() {
    use core::sync::atomic::Ordering::Relaxed;
    if GAPCYC_ON.load(Relaxed) { unsafe { gapcyc_window(); } }
    TXGAP_CPU.store(unsafe { crate::smp::arch_cpu_id() }, Relaxed);
    // Last: until here no other CPU may take the window for its own.
    TXGAP_LAST.store(unsafe { cntvct_raw() } | 1, core::sync::atomic::Ordering::Release);
    let late = GAP_TEST_US.load(Relaxed);
    if late != 0 && GAP_TEST_US.swap(0, Relaxed) != 0 { unsafe { spin_us(late); } }
}

// `uart.gapcyc=1` (uartgaptest): the same gap in CPU cycles. In a KVM guest the
// wall-clock gap also holds the time the host did not run this vCPU, or spent
// emulating its UART. KVM's cycle counter stands still then, so this one holds
// the kernel's own work only: a late host and a late kernel are told apart. Off
// by default, because every access to the counter traps to the hypervisor.
static GAPCYC_ON: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static GAPCYC_LAST: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static GAPCYC_MAX: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Cycles per millisecond, the highest seen (`gapcyc_calibrate`).
static GAPCYC_PER_MS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// `uart.gaptest=<us>`: the next console write spins this long, once. A kernel
/// that is late on purpose, to prove that the measurement sees it.
static GAP_TEST_US: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

unsafe fn ccnt() -> u64 {
    let v: u64;
    core::arch::asm!("isb", "mrs {}, pmccntr_el0", out(reg) v, options(nomem, nostack));
    v
}

unsafe fn spin_us(us: u64) {
    let f: u64;
    core::arch::asm!("mrs {}, cntfrq_el0", out(reg) f, options(nomem, nostack));
    let (t0, n) = (cntvct_raw(), us * f / 1_000_000);
    while cntvct_raw().wrapping_sub(t0) < n { core::hint::spin_loop(); }
}

/// Start this CPU's cycle counter if it stands still.
unsafe fn ccnt_start() {
    // PMCNTENSET has no defined reset value (KVM starts with many bits set), so
    // look at the main switch, PMCR.E, which starts at 0.
    let en: u64;
    core::arch::asm!("mrs {}, pmcr_el0", out(reg) en, options(nomem, nostack));
    if en & 1 == 0 {
        core::arch::asm!(
            "msr pmccfiltr_el0, xzr", // count EL1 and EL0
            "mrs {t}, pmcr_el0",
            "orr {t}, {t}, #0x40",    // LC (64 bit)
            "orr {t}, {t}, #1",       // E
            "msr pmcr_el0, {t}",
            "msr pmcntenset_el0, {b}",
            "isb", t = out(reg) _, b = in(reg) 1u64 << 31, options(nomem, nostack));
    }
}

/// Open a window. It runs with interrupts masked, so it stays on this CPU.
unsafe fn gapcyc_window() {
    ccnt_start();
    GAPCYC_LAST.store(ccnt(), core::sync::atomic::Ordering::Relaxed);
}

fn has_ccnt() -> bool {
    let d: u64;
    unsafe { core::arch::asm!("mrs {}, id_aa64dfr0_el1", out(reg) d, options(nomem, nostack)); }
    !matches!((d >> 8) & 0xf, 0 | 0xf)
}

/// `uart.gapcyc=1`; false when the CPU has no cycle counter.
pub fn gapcyc_enable(test_us: u64) -> bool {
    if !has_ccnt() { return false; }
    GAP_TEST_US.store(test_us.min(20_000), core::sync::atomic::Ordering::Relaxed);
    GAPCYC_ON.store(true, core::sync::atomic::Ordering::Release);
    true
}

/// Cycles per millisecond: the best of 20 short spins. The host can only take
/// cycles away from a spin, so the highest rate is the CPU's own clock.
fn gapcyc_calibrate() -> u64 {
    use core::sync::atomic::Ordering::Relaxed;
    for _ in 0..20 {
        unsafe {
            let daif: u64;
            core::arch::asm!("mrs {}, daif", "msr daifset, #2", out(reg) daif, options(nomem, nostack));
            ccnt_start();
            let c = ccnt();
            spin_us(100);
            GAPCYC_PER_MS.fetch_max(ccnt().wrapping_sub(c) * 10, Relaxed);
            core::arch::asm!("msr daif, {}", in(reg) daif, options(nomem, nostack));
        }
    }
    GAPCYC_PER_MS.load(Relaxed)
}

// `sched.tickcyc=1`: the cycles between two timer ticks of a CPU, for the record of late ticks. Off by default: under KVM each
// read of the counter traps to the hypervisor.
static TICKCYC_ON: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// The counter at the CPU's last tick, 0 = none yet. Only the CPU itself uses its own.
static TICKCYC_LAST: [core::sync::atomic::AtomicU64; sched::MAX_CPUS] = [const { core::sync::atomic::AtomicU64::new(0) }; sched::MAX_CPUS];

/// `sched.tickcyc=1`: cycles per ms, or None when the CPU has no cycle counter.
pub fn tickcyc_enable() -> Option<u64> {
    if !has_ccnt() { return None; }
    let r = gapcyc_calibrate();
    if r == 0 { return None; }
    TICKCYC_ON.store(true, core::sync::atomic::Ordering::Release);
    Some(r)
}

/// At a timer tick of `cpu`, on it with IRQs masked: how long it executed since its tick before, None = not measured.
pub fn tick_cycles_ms(cpu: usize) -> Option<u64> {
    use core::sync::atomic::Ordering::Relaxed;
    if !TICKCYC_ON.load(core::sync::atomic::Ordering::Acquire) { return None; }
    let last = TICKCYC_LAST.get(cpu)?;
    let c = unsafe { ccnt_start(); ccnt() }.max(1);
    let before = last.swap(c, Relaxed);
    (before != 0).then(|| c.saturating_sub(before) / GAPCYC_PER_MS.load(Relaxed).max(1))
}

/// `[pmcr_el0, pmcntenset_el0, cycles per ms]` of this CPU, for the test's report.
pub fn gapcyc_diag() -> [u64; 3] {
    let r = gapcyc_calibrate();
    let (a, b): (u64, u64);
    unsafe { core::arch::asm!("mrs {}, pmcr_el0", "mrs {}, pmcntenset_el0", out(reg) a, out(reg) b, options(nomem, nostack)); }
    [a, b, r]
}

/// The longest gap in microseconds of this CPU's own work; 0 = not measured.
pub fn gapcyc_us() -> u64 {
    if !GAPCYC_ON.load(core::sync::atomic::Ordering::Relaxed) { return 0; }
    let max = GAPCYC_MAX.load(core::sync::atomic::Ordering::Relaxed);
    match gapcyc_calibrate() { 0 => 0, r => (max as u128 * 1000 / r as u128) as u64 }
}

pub fn tx_window_end() {
    gap_mark();
    TXGAP_LAST.store(0, core::sync::atomic::Ordering::Relaxed);
}

/// CNTVCT ticks -> microseconds.
pub fn ticks_to_us(t: u64) -> u64 {
    let f: u64;
    unsafe { core::arch::asm!("mrs {}, cntfrq_el0", out(reg) f, options(nomem, nostack)); }
    if f == 0 { 0 } else { (t as u128 * 1_000_000 / f as u128) as u64 }
}

/// `(txgap_max_us, irq_late_max_us)` for the `[uart]` line and /proc/kiostat.
pub fn irqoff_stats_us() -> (u64, u64) {
    use core::sync::atomic::Ordering::Relaxed;
    (ticks_to_us(TXGAP_MAX_TICKS.load(Relaxed)), ticks_to_us(IRQ_LATE_MAX_TICKS.load(Relaxed)))
}

/// Interrupts taken by the console UART (`exception::uart_irq`).
pub static UART_RX_IRQS: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
/// Bytes the cpu0 tick fallback drained, i.e. bytes the RX IRQ did not take.
pub static UART_RX_TICK_BYTES: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
/// Bytes moved out of the RX FIFO while a console write waited for TX room.
pub static UART_RX_RESCUED: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// Blocking putc for the explicit, human-triggered Ctrl-T task dump — see
/// `arch_x86_64::putc_dump` for why this exists as a separate path from the
/// sticky-`TX_WEDGED` `putc` above (shared reasoning, PL011 FR_TXFF in place
/// of 16550 LSR.THRE).
pub unsafe fn putc_dump(c: u8) {
    use core::sync::atomic::Ordering::Relaxed;
    if UART_BASE_ADDR == 0 { return; }
    let deadline = cntvct_raw().wrapping_add(tx_wait_ticks());
    while rd(FR) & FR_TXFF != 0 {
        if cntvct_raw().wrapping_sub(deadline) < (1u64 << 63) {
            UART_TX_DROPPED.fetch_add(1, Relaxed);
            return;
        }
        core::hint::spin_loop();
    }
    wr(DR, c as u32);
}

/// True while some CPU holds the RX lock (kexec straggler diagnostics).
pub fn rx_lock_held() -> bool { RX_LOCK.load(core::sync::atomic::Ordering::Relaxed) }

/// kexec.test_straggler guard: take the RX lock and never release it.
pub fn test_leak_rx_lock() { RX_LOCK.store(true, core::sync::atomic::Ordering::Release); }

pub unsafe fn getc() -> Option<u8> {
    if UART_BASE_ADDR == 0 { return None; }
    // Short hold on the other side (a few MMIO reads); spin for it so a
    // rescued byte is never overtaken by a later hardware byte.
    // Bounded (~10 ms), and a kexec stop request parks this CPU even though
    // its IRQs are masked here (the park IPI could never land otherwise).
    let t0 = unsafe { cntvct_raw() };
    let limit = crate::timer::freq() / 100;
    let daif = loop {
        if let Some(d) = rx_try_lock() { break d; }
        if crate::exception::IRQ_DIVERT.load(core::sync::atomic::Ordering::Acquire) != 0 {
            crate::exception::divert();
        }
        if unsafe { cntvct_raw() }.wrapping_sub(t0) > limit { return None; }
        core::hint::spin_loop();
    };
    let r = if RX_HEAD != RX_TAIL {
        let b = RX_RING[RX_HEAD % RX_RING_LEN];
        RX_HEAD = RX_HEAD.wrapping_add(1);
        Some(b)
    } else if rd(FR) & FR_RXFE != 0 {
        None
    } else {
        Some(rx_hw_byte())
    };
    rx_unlock(daif);
    r
}

/// Receive overruns: the RX FIFO was full when a byte arrived, so at least
/// one byte was lost (flagged on the next byte read). Nonzero means the RX
/// drain is too slow — see the `[uart]` line in kernel/src/iostat.rs.
pub static UART_RX_OVERRUNS: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
/// Bytes read and dropped while the console reader was throttled for over
/// 1 s (rpi5 only: the serial reset matcher must still see them).
pub static UART_RX_DISCARDED: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
/// Framing / parity / break errors on received bytes.
pub static UART_RX_ERRORS: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

pub unsafe fn has_data() -> bool {
    if UART_BASE_ADDR == 0 { return true; }
    core::ptr::read_volatile(&raw const RX_HEAD) != core::ptr::read_volatile(&raw const RX_TAIL)
        || rd(FR) & FR_RXFE == 0
}

extern "C" {
    /// Kernel console byte: before line staging is on it goes straight to
    /// the UART (and klog); afterwards it is appended to this CPU's stage and
    /// leaves with its whole line, so pieces from different CPUs never splice.
    fn arch_serial_putc(c: u8);
}

/// Post-boot safe console print: every byte goes through the kernel's
/// line-atomic staging (`arch_serial_putc`); early boot output (staging off)
/// still reaches the UART byte by byte.
pub fn serial_print_str(s: &str) {
    for &b in s.as_bytes() {
        unsafe { arch_serial_putc(b); }
    }
}

pub fn print_hex(mut n: usize) {
    let mut buf = [0u8; 16];
    let mut i = 16;
    if n == 0 {
        serial_print_str("0000000000000000");
        return;
    }
    while n > 0 {
        i -= 1;
        buf[i] = b"0123456789abcdef"[(n & 0xF) as usize];
        n >>= 4;
    }
    // Pad with zeros to 16 chars
    while i > 0 {
        i -= 1;
        buf[i] = b'0';
    }
    for &c in &buf {
        unsafe { arch_serial_putc(c); }
    }
}
