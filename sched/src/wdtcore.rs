//! /dev/watchdog state machine (Linux watchdog uapi semantics, drivers/watchdog/
//! watchdog_dev.c + softdog.c). Pure: no kernel dependencies, the caller passes
//! a millisecond clock, so `sched/wdtcore-tests` runs it verbatim on the host.
//!
//! Model. Before the first open the kernel feeds the hardware itself (Linux:
//! the core's keepalive worker for a watchdog that is already running). Once
//! userspace opens the device it owns the feeding: the deadline is
//! `last ping + timeout`, and past it the kernel stops feeding (hardware PM
//! watchdog) or restarts (softdog). A close preceded by the magic character
//! 'V' disarms (the kernel feeds again); any other close leaves the deadline
//! running ("Unexpected close, not stopping watchdog!"), so a feeder that
//! dies is followed by a reset unless a new one takes over in time.

pub const DEFAULT_TIMEOUT_S: u32 = 60;
pub const MIN_TIMEOUT_S: u32 = 1;
pub const MAX_TIMEOUT_S: u32 = 65535;

pub const WDIOF_CARDRESET: i32 = 0x0020;
pub const WDIOF_SETTIMEOUT: u32 = 0x0080;
pub const WDIOF_MAGICCLOSE: u32 = 0x0100;
pub const WDIOF_KEEPALIVEPING: u32 = 0x8000;
pub const WDIOS_DISABLECARD: i32 = 0x0001;
pub const WDIOS_ENABLECARD: i32 = 0x0002;

/// `_IOC` numbers (asm-generic: dir 2 bits at 30, size 14 at 16, type 'W', nr).
const fn ioc(dir: u32, nr: u32, size: u32) -> u32 { (dir << 30) | (size << 16) | ((b'W' as u32) << 8) | nr }
pub const WDIOC_GETSUPPORT: u32 = ioc(2, 0, 40);
pub const WDIOC_GETSTATUS: u32 = ioc(2, 1, 4);
pub const WDIOC_GETBOOTSTATUS: u32 = ioc(2, 2, 4);
pub const WDIOC_SETOPTIONS: u32 = ioc(2, 4, 4);
pub const WDIOC_KEEPALIVE: u32 = ioc(2, 5, 4);
pub const WDIOC_SETTIMEOUT: u32 = ioc(3, 6, 4);
pub const WDIOC_GETTIMEOUT: u32 = ioc(2, 7, 4);
pub const WDIOC_GETTIMELEFT: u32 = ioc(2, 10, 4);

pub const EBUSY: i32 = 16;
pub const EINVAL: i32 = 22;

/// `struct watchdog_info`: u32 options, u32 firmware_version, u8 identity[32].
pub fn support(identity: &[u8]) -> [u8; 40] {
    let mut b = [0u8; 40];
    let opts = WDIOF_SETTIMEOUT | WDIOF_MAGICCLOSE | WDIOF_KEEPALIVEPING;
    b[0..4].copy_from_slice(&opts.to_le_bytes());
    let n = identity.len().min(31);
    b[8..8 + n].copy_from_slice(&identity[..n]);
    b
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Release { Stopped, Unclean }

#[derive(Clone, Copy, Debug)]
pub struct Dog {
    pub timeout_s: u32,
    held: bool,
    armed: bool,
    expect_close: bool,
    deadline_ms: u64,
}

impl Dog {
    pub const fn new() -> Self {
        Dog { timeout_s: DEFAULT_TIMEOUT_S, held: false, armed: false, expect_close: false, deadline_ms: 0 }
    }
    pub fn is_held(&self) -> bool { self.held }
    /// Userspace owns the feeding (open, or closed without the magic char).
    pub fn is_armed(&self) -> bool { self.armed }
    pub fn deadline_ms(&self) -> u64 { self.deadline_ms }

    pub fn ping(&mut self, now_ms: u64) {
        self.deadline_ms = now_ms.saturating_add(self.timeout_s as u64 * 1000);
    }
    /// open(2): one opener at a time (EBUSY), the watchdog starts.
    pub fn open(&mut self, now_ms: u64) -> Result<(), i32> {
        if self.held { return Err(EBUSY); }
        self.held = true;
        self.armed = true;
        self.expect_close = false;
        self.ping(now_ms);
        Ok(())
    }
    /// write(2): any data is a keepalive; a 'V' in it arms the magic close
    /// (a later write without one clears it, as softdog's `expect_close`).
    pub fn write(&mut self, data: &[u8], now_ms: u64) {
        if data.is_empty() { return; }
        self.expect_close = data.contains(&b'V');
        self.ping(now_ms);
    }
    /// Last close of the description.
    pub fn release(&mut self, now_ms: u64) -> Release {
        self.held = false;
        if self.expect_close {
            self.armed = false;
            self.expect_close = false;
            Release::Stopped
        } else {
            self.ping(now_ms);
            Release::Unclean
        }
    }
    /// WDIOC_SETTIMEOUT: EINVAL outside the range; pings, like Linux.
    pub fn set_timeout(&mut self, v: i32, now_ms: u64) -> Result<u32, i32> {
        if v < MIN_TIMEOUT_S as i32 || v as u32 > MAX_TIMEOUT_S { return Err(EINVAL); }
        self.timeout_s = v as u32;
        self.ping(now_ms);
        Ok(self.timeout_s)
    }
    /// WDIOS_DISABLECARD / ENABLECARD (WDIOC_SETOPTIONS).
    pub fn options(&mut self, v: i32, now_ms: u64) -> Result<(), i32> {
        if v & WDIOS_DISABLECARD != 0 { self.armed = false; return Ok(()); }
        if v & WDIOS_ENABLECARD != 0 { self.armed = true; self.ping(now_ms); return Ok(()); }
        Err(EINVAL)
    }
    pub fn expired(&self, now_ms: u64) -> bool { self.armed && now_ms >= self.deadline_ms }
    /// The kernel may keep feeding the hardware: userspace does not own it,
    /// or still within its timeout.
    pub fn kernel_may_feed(&self, now_ms: u64) -> bool { !self.expired(now_ms) }
    pub fn time_left_s(&self, now_ms: u64) -> u32 {
        if !self.armed { return self.timeout_s; }
        (self.deadline_ms.saturating_sub(now_ms) / 1000) as u32
    }
}

/// How long a reboot or power-off may take before the watchdog ends it.
pub const SHUTDOWN_GRACE_MS: u64 = 300_000;
/// The same once the softdog itself has asked for the restart.
pub const FIRED_GRACE_MS: u64 = 60_000;

/// May the watchdog be fed? `shutdown_ms` (0 = no shutdown running) replaces
/// userspace's own deadline: the feeder is stopped by an orderly shutdown (magic
/// close, `armed` false) and may still ping during `reboot -f`, and neither may
/// keep a shutdown that hangs alive.
pub const fn may_feed(armed: bool, deadline_ms: u64, shutdown_ms: u64, now_ms: u64) -> bool {
    if shutdown_ms != 0 { return now_ms < shutdown_ms; }
    !(armed && now_ms >= deadline_ms)
}

/// Grace past the tryboot kthread's deadline before the backstop trips.
pub const BACKSTOP_GRACE_S: u64 = 60;

/// Tryboot backstop (the Pi 5 tick hook's test): has an armed, unconfirmed
/// trial run past `backstop_s`, honouring a commit's `hold_until_ns` lease?
pub const fn backstop_due(active: bool, confirmed: bool, backstop_s: u64, hold_until_ns: u64, now_ns: u64) -> bool {
    active && !confirmed && backstop_s != 0
        && now_ns >= backstop_s.saturating_mul(1_000_000_000)
        && now_ns >= hold_until_ns.saturating_add(BACKSTOP_GRACE_S * 1_000_000_000)
}
