//! /dev/watchdog (lane piwdt): the kernel side of the Linux watchdog uapi.
//! The state machine is `wdtcore`; this wraps it in a lock, publishes the
//! facts the feeders need as atomics (the Pi 5 PM-watchdog tick hook runs in
//! IRQ context and takes no lock), and logs the transitions.
//!
//! Backends: the Pi 5 PM watchdog (`drivers::rpi_misc`) and the AMD FCH one
//! (`drivers::fch_wdt`, `wdt.fch=`) register themselves with [`set_hw`]; their
//! tick hooks feed the hardware only while [`kernel_may_feed`].
//! Everywhere else (QEMU x86_64 / aarch64, or `wdt.off=1` on the Pi) the device
//! is a softdog: the `softdog` kthread (kernel/src/softdog.rs) restarts the
//! machine when [`soft_expired`].

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use spin::Mutex;
use crate::wdtcore::{self, Dog, Release};

static DOG: Mutex<Dog> = Mutex::new(Dog::new());
/// Mirrors of the dog's `armed` / `deadline` for the lock-free feeder hook.
static ARMED: AtomicBool = AtomicBool::new(false);
static DEADLINE_MS: AtomicU64 = AtomicU64::new(0);
/// A shutdown must be over by this time (ms); 0 = none running. Set once.
static SHUTDOWN_MS: AtomicU64 = AtomicU64::new(0);
/// `wdt.user=0`: no device (open fails ENODEV), the kernel always feeds.
static DISABLED: AtomicBool = AtomicBool::new(false);
/// A hardware watchdog backs the device (else: softdog).
static HW: AtomicBool = AtomicBool::new(false);
static HW_NAME: Mutex<&'static [u8]> = Mutex::new(b"Software Watchdog");

fn now_ms() -> u64 { crate::monotonic_ns() / 1_000_000 }

fn publish(d: &Dog) {
    DEADLINE_MS.store(d.deadline_ms(), Ordering::Release);
    ARMED.store(d.is_armed(), Ordering::Release);
}

/// Boot configuration (`wdt.user=0` disables the device).
pub fn configure(user_enabled: bool) { DISABLED.store(!user_enabled, Ordering::Release); }
pub fn user_enabled() -> bool { !DISABLED.load(Ordering::Acquire) }
/// A hardware watchdog (named `identity`) feeds from the tick hook.
pub fn set_hw(identity: &'static [u8]) {
    *HW_NAME.lock() = identity;
    HW.store(true, Ordering::Release);
}
/// The hardware did not come back after a suspend: the softdog takes over.
pub fn clear_hw() {
    HW.store(false, Ordering::Release);
    *HW_NAME.lock() = b"Software Watchdog";
}
/// The hardware says that it caused the last reset (WDIOF_CARDRESET).
static CARD_RESET: AtomicBool = AtomicBool::new(false);
pub fn set_card_reset() { CARD_RESET.store(true, Ordering::Release); }
/// WDIOC_GETBOOTSTATUS.
pub fn boot_status() -> i32 { if CARD_RESET.load(Ordering::Acquire) { wdtcore::WDIOF_CARDRESET } else { 0 } }
pub fn has_hw() -> bool { HW.load(Ordering::Acquire) }
pub fn identity() -> &'static [u8] { *HW_NAME.lock() }

/// open(2) of /dev/watchdog: Err(errno).
pub fn open() -> Result<(), i32> {
    if DISABLED.load(Ordering::Acquire) { return Err(19); } // ENODEV
    let mut d = DOG.lock();
    d.open(now_ms())?;
    publish(&d);
    let t = d.timeout_s;
    drop(d);
    crate::klog_line(format_args!("[WDT] /dev/watchdog opened: userspace feeds, timeout {} s ({})\n",
        t, if has_hw() { "hardware" } else { "softdog" }));
    Ok(())
}

pub fn write(data: &[u8]) {
    let mut d = DOG.lock();
    d.write(data, now_ms());
    publish(&d);
}

pub fn keepalive() {
    let mut d = DOG.lock();
    d.ping(now_ms());
    publish(&d);
}

pub fn set_timeout(v: i32) -> Result<u32, i32> {
    let mut d = DOG.lock();
    let r = d.set_timeout(v, now_ms());
    publish(&d);
    r
}
pub fn get_timeout() -> u32 { DOG.lock().timeout_s }
pub fn time_left() -> u32 { DOG.lock().time_left_s(now_ms()) }
pub fn options(v: i32) -> Result<(), i32> {
    let mut d = DOG.lock();
    let r = d.options(v, now_ms());
    publish(&d);
    r
}

/// The last descriptor on /dev/watchdog went away.
pub fn release() {
    let mut d = DOG.lock();
    let r = d.release(now_ms());
    publish(&d);
    let t = d.timeout_s;
    drop(d);
    match r {
        Release::Stopped => crate::klog_line(format_args!("[WDT] /dev/watchdog closed (magic close): kernel feeding resumes\n")),
        Release::Unclean => crate::klog_line(format_args!(
            "[WDT] /dev/watchdog closed WITHOUT the magic close: not stopping, reset in {} s unless reopened and fed\n", t)),
    }
}

fn bound_shutdown(ms: u64) {
    let _ = SHUTDOWN_MS.compare_exchange(0, (now_ms() + ms).max(1), Ordering::AcqRel, Ordering::Acquire);
}

/// Shutdown / restart begins: from here the machine has 5 minutes for the slow
/// sync + quiesce path, whatever the feeder does. With a hardware watchdog this
/// holds even if userspace never opened the device or has closed it (init stops
/// the feeder before it calls reboot(2)); a softdog acts only if it was armed.
pub fn shutdown_grace() {
    if has_hw() || ARMED.load(Ordering::Acquire) { bound_shutdown(wdtcore::SHUTDOWN_GRACE_MS); }
}
/// The softdog asked for a restart: one minute, then it resets without a sync.
pub fn softdog_fired() { bound_shutdown(wdtcore::FIRED_GRACE_MS); }

/// False once userspace owns the watchdog and has missed its timeout, or a
/// shutdown has used up its time: the hardware feeder must stop. Lock-free,
/// safe from the timer IRQ.
pub fn kernel_may_feed() -> bool {
    wdtcore::may_feed(ARMED.load(Ordering::Acquire), DEADLINE_MS.load(Ordering::Acquire),
                      SHUTDOWN_MS.load(Ordering::Acquire), now_ms())
}
/// A shutdown is running against its deadline (`kernel_may_feed` false = it is late).
pub fn shutdown_bounded() -> bool { SHUTDOWN_MS.load(Ordering::Acquire) != 0 }
/// Userspace owns the watchdog (opened, not magic-closed).
pub fn user_armed() -> bool { ARMED.load(Ordering::Acquire) }
/// Softdog expiry (no hardware backend): the kthread restarts the machine.
pub fn soft_expired() -> bool { !has_hw() && !kernel_may_feed() }
pub fn deadline_secs_left() -> u64 { DEADLINE_MS.load(Ordering::Acquire).saturating_sub(now_ms()) / 1000 }

pub use wdtcore::{support, WDIOC_GETBOOTSTATUS, WDIOC_GETSTATUS, WDIOC_GETSUPPORT, WDIOC_GETTIMELEFT, WDIOC_GETTIMEOUT,
                  WDIOC_KEEPALIVE, WDIOC_SETOPTIONS, WDIOC_SETTIMEOUT};
