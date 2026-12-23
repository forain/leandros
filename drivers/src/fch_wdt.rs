//! AMD FCH hardware watchdog (Linux `sp5100_tco`, EFCH-MMIO layout of Zen
//! parts; lane fchwdt). Register sequence in `fch_wdt_logic`.
//!
//! Knobs: `wdt.fch=<secs>` (0 = off; absent: on at 60 s only when
//! `trial.deadline` is given), `trial.deadline=<min>` (an unconfirmed trial
//! stops feeding past the deadline, so the machine resets into Linux; a
//! `tryboot-commit` confirm disarms it, `tryboot_state::HOLD_UNTIL` defers it).
//!
//! `wdt.fch.hang=<s>` is the window-test hang (cpu0 `cli; hlt` after that many seconds).
//!
//! The probe reads PCI 00:14.0 (the FCH SMBus function, where Linux finds it)
//! and is inert on anything else: QEMU and Intel boards print one line.
//! Fed from `sched::set_hw_watchdog_hook` (every 0.5 s on cpu0, IRQ context),
//! the same place the Pi 5 PM watchdog is fed. A panic stops feeding.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use leandros_lib::mmio::{MmioRd, MmioWr};

use crate::fch_wdt_logic as l;
use crate::pci::{pci_read_config_32, serial_debug, serial_line};

pub const IDENTITY: &[u8] = b"AMD FCH TCO Watchdog";

static WDT_VA: AtomicUsize = AtomicUsize::new(0);
static TRIAL_MIN: AtomicU32 = AtomicU32::new(0);
static PANICKED: AtomicBool = AtomicBool::new(false);
static FED: AtomicBool = AtomicBool::new(false);
static ARMED: AtomicBool = AtomicBool::new(false);
/// `wdt.fch.hang=<s>` (window test only): cpu0 does `cli; hlt` from the feed hook
/// that many seconds after boot; the hardware must reset the machine. 0 = off.
static HANG_AT_S: AtomicU32 = AtomicU32::new(0);

/// Registration seam for the /dev/watchdog framework (lane piwdt:
/// `sched::wdtdev::set_hw`). Until it is merged nothing implements this.
pub trait HwWatchdogRegistry {
    fn set_hw(&self, identity: &'static [u8]);
}

/// Register the armed watchdog with the framework. No-op when not armed.
pub fn register_with(r: &dyn HwWatchdogRegistry) {
    if ARMED.load(Ordering::Acquire) { r.set_hw(IDENTITY); }
}

pub fn armed() -> bool { ARMED.load(Ordering::Acquire) }

struct Pm(usize);
impl l::Pm8 for Pm {
    fn r8(&mut self, idx: usize) -> u8 { unsafe { ((self.0 + idx) as *const u8).mmio_read() } }
    fn w8(&mut self, idx: usize, v: u8) { unsafe { ((self.0 + idx) as *mut u8).mmio_write(v) } }
}
struct Win(usize);
impl l::Wdt32 for Win {
    fn r(&mut self, off: usize) -> u32 { unsafe { ((self.0 + off) as *const u32).mmio_read() } }
    fn w(&mut self, off: usize, v: u32) { unsafe { ((self.0 + off) as *mut u32).mmio_write(v) } }
}

fn map(phys: u64, len: usize) -> Option<usize> {
    mm::kva::ioremap(phys, len, mm::kva::CacheMode::Uncached)
}

/// A panic or fatal stop: stop feeding, the hardware resets after its timeout.
pub fn panic_begin() { PANICKED.store(true, Ordering::Release); }

/// The panic policy says stay (`panic=0`): the timer must not reset the machine either.
pub fn panic_stay() {
    let va = WDT_VA.swap(0, Ordering::AcqRel);
    if va != 0 { l::stop(&mut Win(va)); }
}

fn feed_hook() {
    use sched::tryboot_state::{CONFIRMED, HOLD_UNTIL};
    let va = WDT_VA.load(Ordering::Acquire);
    if va == 0 { return; }
    let h = HANG_AT_S.load(Ordering::Relaxed);
    if h != 0 && sched::monotonic_ns() >= h as u64 * 1_000_000_000 {
        serial_debug("[WDT] fch: wdt.fch.hang: cpu0 cli; hlt now\n");
        loop { unsafe { core::arch::asm!("cli; hlt", options(nomem, nostack)) } }
    }
    let ok = l::may_feed(PANICKED.load(Ordering::Acquire), TRIAL_MIN.load(Ordering::Relaxed),
                         CONFIRMED.load(Ordering::Acquire), sched::monotonic_ns(), HOLD_UNTIL.load(Ordering::Acquire));
    if ok {
        l::ping(&mut Win(va));
        FED.store(true, Ordering::Relaxed);
    } else if FED.swap(false, Ordering::Relaxed) {
        serial_debug(if PANICKED.load(Ordering::Acquire) { "[WDT] fch: kernel fatal: feeding stopped, hardware reset follows\n" }
                     else { "[WDT] fch: trial not confirmed past trial.deadline: feeding stopped, hardware reset follows\n" });
        extern "C" { fn klog_flush_stall(); }
        unsafe { klog_flush_stall() }
    }
}

/// Probe and arm. Runs once, early in the init task (mm is up, no timers needed).
pub fn init(cmdline: &str) {
    let cfg = l::parse(cmdline);
    if cfg.timeout_s == 0 { return; }
    let id = unsafe { pci_read_config_32(0, 0x14, 0, 0x00) };
    let rev = unsafe { pci_read_config_32(0, 0x14, 0, 0x08) } as u8;
    let (ven, dev) = (id as u16, (id >> 16) as u16);
    if !l::is_efch_mmio(ven, dev, rev) {
        serial_line(format_args!("[WDT] fch: no EFCH watchdog (00:14.0 {:04x}:{:04x} rev {:02x})", ven, dev, rev));
        return;
    }
    let Some(pm_va) = map(l::EFCH_PM_ACPI_MMIO_PM_ADDR, l::EFCH_PM_ACPI_MMIO_PM_SIZE) else {
        serial_debug("[WDT] fch: PM window map failed\n");
        return;
    };
    let mut pm = Pm(pm_va);
    let (main, alt) = match l::pm_prepare(&mut pm) {
        Ok(v) => v,
        Err(_) => { serial_debug("[WDT] fch: failed to enable the timer\n"); mm::kva::iounmap(pm_va); return; }
    };
    let base = match map(main, l::SP5100_WDT_MEM_MAP_SIZE) {
        Some(v) => v,
        None if alt != 0 => match map(alt, l::SP5100_WDT_MEM_MAP_SIZE) { Some(v) => v, None => { mm::kva::iounmap(pm_va); return } },
        None => { mm::kva::iounmap(pm_va); return }
    };
    let r = l::arm(&mut pm, &mut Win(base), cfg.timeout_s);
    mm::kva::iounmap(pm_va);
    match r {
        Ok(fired) => {
            let hang = cmdline.split_ascii_whitespace().find_map(|t| t.strip_prefix("wdt.fch.hang=")).and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
            HANG_AT_S.store(hang, Ordering::Relaxed);
            TRIAL_MIN.store(cfg.trial_deadline_min, Ordering::Relaxed);
            WDT_VA.store(base, Ordering::Release);
            ARMED.store(true, Ordering::Release);
            sched::set_hw_watchdog_hook(feed_hook);
            if cfg.trial_deadline_min > 0 {
                serial_line(format_args!("[WDT] fch armed {} s, fed from the timer tick; trial deadline {} min", cfg.timeout_s, cfg.trial_deadline_min));
            } else {
                serial_line(format_args!("[WDT] fch armed {} s, fed from the timer tick", cfg.timeout_s));
            }
            if fired { serial_debug("[WDT] fch: previous reset was the watchdog (card reset)\n"); }
        }
        Err(_) => serial_debug("[WDT] fch: hardware disabled\n"),
    }
}
