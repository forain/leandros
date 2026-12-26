//! A sleeping, FIFO mutex with hold/wait accounting, for locks held across
//! slow synchronous device I/O (`F2FS_MOUNTS`). Lane fsio, 2026-10-09.
//!
//! HISTORY. lane nvstall (boot6 -> boot7) replaced `F2FS_MOUNTS`' IRQ-off
//! `spin::Mutex` with a fair ticket spinlock whose waiters opened interrupt
//! windows. That cured the deaf CPUs (`[WDOG] took no timer tick`) but not
//! the real cost: on the PC's USB 2.0 stick a holder can keep the lock for
//! seconds (boot7: 40458 contended waits, avg 16 ms, max hold 18.9 s), and
//! every waiter kept its CPU spinning with preemption disabled for all of it.
//! With three of four CPUs parked in that spin, nothing else could run: the
//! COSMIC session took minutes and even VT2's shell echoed ~1 s late.
//!
//! WHAT. Waiters now SLEEP (`ksync::KRawMutex`: FIFO hand-off, the waiter is
//! parked in the scheduler, its CPU runs other tasks). The holder may sleep
//! too (the USB poll loop parks between polls once a command has run longer
//! than a short spin budget), so the lock is never held by a spinning CPU for
//! long. A caller that may not sleep (boot, IRQ, holding a spinlock or with
//! preemption disabled) degrades to the old behaviour: spin with interrupt
//! windows, and `ksync` logs `[KSYNC] sleep in atomic context` once for that
//! call site — the debug assertion for "page fault / syscall path holds a
//! spinlock across filesystem I/O".
//!
//! The holder is NOT published to `lockwatch` as a held lock: lockwatch's
//! holder slots are per CPU (a sleeping holder migrates), and a tracked
//! holder forbids sleeping (`irqctx::sleep_forbidden_reason`), which would
//! turn every nested sleep (USB disk lock, poll-loop park) back into a spin.
//!
//! DIAGNOSTICS (printed only after the lock is released — printing on this
//! kernel can cost milliseconds per line at 115200 baud on a real UART, and
//! lane nvstall's `[LOCKWAIT]` line was written while the reporter already
//! owned the lock, extending the very hold it reported):
//!   * `[LOCKWAIT] <name>: ...` for a wait >= `LONG_WAIT_NS` (1/s at most);
//!   * `[LOCKHOLD] <name>: ...` for a hold >= `LONG_HOLD_NS` (1/s at most),
//!     naming the holder's syscall (or fault/kernel) — what held it so long;
//!   * counters for a periodic summary (`stats`, `take_window`).

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::ksync::KRawMutex;

/// A wait this long is reported as `[LOCKWAIT]`.
pub const LONG_WAIT_NS: u64 = 500_000_000;
/// A hold this long is reported as `[LOCKHOLD]`.
pub const LONG_HOLD_NS: u64 = 500_000_000;

pub struct IoMutex<T> {
    raw: KRawMutex,
    name: &'static str,
    /// Holder's pid and the `monotonic_ns` it took the lock at (diagnostics).
    holder_pid: AtomicU32,
    hold_since: AtomicU64,
    /// Since boot.
    acquires: AtomicU64,
    waits: AtomicU64,
    wait_ns: AtomicU64,
    wait_max_ns: AtomicU64,
    hold_max_ns: AtomicU64,
    /// Threads in the adaptive-spin phase of `lock`, and consecutive releases that left the lock
    /// free for them instead of handing it to a sleeper (starvation bound `MAX_STEALS`).
    spinners: AtomicU32,
    /// Adaptive spinning enabled (`IoMutex::new_spinning`); off for every other mutex.
    spin: bool,
    steals: AtomicU32,
    /// Since the last `take_window` (periodic summary).
    win_acquires: AtomicU64,
    win_waits: AtomicU64,
    win_wait_ns: AtomicU64,
    win_wait_max_ns: AtomicU64,
    win_hold_ns: AtomicU64,
    win_hold_max_ns: AtomicU64,
    data: UnsafeCell<T>,
}

unsafe impl<T: Send> Sync for IoMutex<T> {}
unsafe impl<T: Send> Send for IoMutex<T> {}

pub struct IoGuard<'a, T> {
    m: &'a IoMutex<T>,
    /// How long this acquisition waited (0 = uncontended).
    waited: u64,
}

/// `(waits, total wait ns, max wait ns, max hold ns)` since boot.
pub type IoLockStats = (u64, u64, u64, u64);

/// One summary window: acquisitions, contended waits, total wait, max wait,
/// total hold, max hold (ns).
#[derive(Clone, Copy, Default)]
pub struct IoLockWindow {
    pub acquires: u64,
    pub waits: u64,
    pub wait_ns: u64,
    pub wait_max_ns: u64,
    pub hold_ns: u64,
    pub hold_max_ns: u64,
}

static LAST_WAIT_REPORT_NS: AtomicU64 = AtomicU64::new(0);
static LAST_HOLD_REPORT_NS: AtomicU64 = AtomicU64::new(0);
static SUPPRESSED_WAIT: AtomicU32 = AtomicU32::new(0);
static SUPPRESSED_HOLD: AtomicU32 = AtomicU32::new(0);

/// How long a caller that cannot sleep spins for the lock before giving up.
pub const NOSLEEP_LOCK_TIMEOUT_NS: u64 = 20_000_000_000;
/// Adaptive spinning: a sleepable waiter spins this long while the owner runs on another CPU
/// before it queues and sleeps.
pub const SPIN_NS: u64 = 25_000;
/// After this many consecutive releases that favoured a spinner over the queued sleepers, the
/// next release hands the lock to the head sleeper (bounded unfairness).
pub const MAX_STEALS: u32 = 8;

impl<T> IoMutex<T> {
    /// `_id` is kept for source compatibility with the lockwatch-tracked
    /// spinning version; a sleeping lock is deliberately not tracked there.
    pub const fn new(_id: u8, name: &'static str, value: T) -> Self {
        Self {
            raw: KRawMutex::new(),
            name,
            holder_pid: AtomicU32::new(0),
            hold_since: AtomicU64::new(0),
            acquires: AtomicU64::new(0),
            waits: AtomicU64::new(0),
            wait_ns: AtomicU64::new(0),
            wait_max_ns: AtomicU64::new(0),
            hold_max_ns: AtomicU64::new(0),
            spinners: AtomicU32::new(0),
            spin: false,
            steals: AtomicU32::new(0),
            win_acquires: AtomicU64::new(0),
            win_waits: AtomicU64::new(0),
            win_wait_ns: AtomicU64::new(0),
            win_wait_max_ns: AtomicU64::new(0),
            win_hold_ns: AtomicU64::new(0),
            win_hold_max_ns: AtomicU64::new(0),
            data: UnsafeCell::new(value),
        }
    }

    /// [`Self::new`] with adaptive spinning (and owner-steal on release) on: only for a hot
    /// lock whose owner runs briefly on another CPU (F2FS_MOUNTS).
    pub const fn new_spinning(id: u8, name: &'static str, value: T) -> Self {
        let mut m = Self::new(id, name, value);
        m.spin = true;
        m
    }

    #[inline]
    #[track_caller]
    pub fn lock(&self) -> IoGuard<'_, T> {
        loop { if let Some(g) = self.lock_inner() { return g; } }
    }

    /// Like `lock`, but a caller that may not sleep gives up after
    /// `NOSLEEP_LOCK_TIMEOUT_NS` (logged) instead of spinning forever: `None`.
    #[track_caller]
    pub fn lock_bounded(&self) -> Option<IoGuard<'_, T>> { self.lock_inner() }

    #[track_caller]
    fn lock_inner(&self) -> Option<IoGuard<'_, T>> {
        let mut waited = 0u64;
        if !self.raw.try_lock() && !(self.spin && (self.reclaim() || self.spin_acquire())) {
            let t0 = crate::monotonic_ns();
            // Queued even when the caller cannot sleep (a polling `lock()` is starved by the
            // hand-off to queued sleepers). A spinner is a RUNNING CPU: let it overtake sleeping
            // waiters a bounded number of times, so the grant does not sit on a Ready-but-
            // CPU-less task while a CPU spins on a spinlock the spinner's holder needs.
            let sleeps = crate::irqctx::might_sleep_lenient();
            let class = if sleeps { crate::ksync::LockClass::Fifo }
                        else { crate::ksync::LockClass::Prio { max_bypass: 16 } };
            let deadline = if sleeps { u64::MAX } else { crate::ksync::deadline_after(NOSLEEP_LOCK_TIMEOUT_NS) };
            if !self.raw.lock_class(class, deadline) {
                crate::irqctx::raw_log("[IOLOCK] non-sleeping wait for ");
                crate::irqctx::raw_log(self.name);
                crate::irqctx::raw_log(" timed out (owner pid ");
                crate::irqctx::raw_dec(self.owner_pid() as u64);
                crate::irqctx::raw_log(")\n");
                return None;
            }
            waited = crate::monotonic_ns().saturating_sub(t0).max(1);
            self.waits.fetch_add(1, Ordering::Relaxed);
            self.wait_ns.fetch_add(waited, Ordering::Relaxed);
            self.wait_max_ns.fetch_max(waited, Ordering::Relaxed);
            self.win_waits.fetch_add(1, Ordering::Relaxed);
            self.win_wait_ns.fetch_add(waited, Ordering::Relaxed);
            self.win_wait_max_ns.fetch_max(waited, Ordering::Relaxed);
        }
        self.acquires.fetch_add(1, Ordering::Relaxed);
        self.win_acquires.fetch_add(1, Ordering::Relaxed);
        self.hold_since.store(crate::monotonic_ns(), Ordering::Relaxed);
        self.holder_pid.store(crate::current_pid(), Ordering::Relaxed);
        Some(IoGuard { m: self, waited })
    }

    /// Adaptive spin (sleepable callers only): while the owner is running on another CPU, poll for up to `SPIN_NS`; a release
    /// then leaves the lock free for us (`unlock_steal`) rather than waking a sleeper. True = lock taken. The steps, and why
    /// no sleeper is left behind on a free lock, are in [`iospin`](crate::iospin).
    fn spin_acquire(&self) -> bool {
        if crate::irqctx::sleep_forbidden_reason().is_some() { return false; }
        let o = self.raw.owner_raw();
        if o == 0 || !crate::pid_running_elsewhere(o - 1) { return false; }
        crate::iospin::spin(self, SPIN_NS)
    }

    /// Take back a lock handed to a sleeper that has not run yet (bounded by `MAX_STEALS` in a row).
    fn reclaim(&self) -> bool {
        if self.steals.load(Ordering::Relaxed) >= MAX_STEALS { return false; }
        if !self.raw.reclaim_handoff() { return false; }
        self.steals.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Take the lock only if it is free right now (any context).
    #[track_caller]
    pub fn try_lock(&self) -> Option<IoGuard<'_, T>> {
        if !self.raw.try_lock() { return None; }
        self.note_acquired()
    }

    /// `try_lock` that also never waits for the mutex's internal spinlock (panic path).
    pub fn try_lock_nowait(&self) -> Option<IoGuard<'_, T>> {
        if !self.raw.try_lock_nowait() { return None; }
        self.note_acquired()
    }

    fn note_acquired(&self) -> Option<IoGuard<'_, T>> {
        self.acquires.fetch_add(1, Ordering::Relaxed);
        self.win_acquires.fetch_add(1, Ordering::Relaxed);
        self.hold_since.store(crate::monotonic_ns(), Ordering::Relaxed);
        self.holder_pid.store(crate::current_pid(), Ordering::Relaxed);
        Some(IoGuard { m: self, waited: 0 })
    }

    /// Counters for summaries and tests (since boot).
    pub fn stats(&self) -> IoLockStats {
        (self.waits.load(Ordering::Relaxed), self.wait_ns.load(Ordering::Relaxed),
         self.wait_max_ns.load(Ordering::Relaxed), self.hold_max_ns.load(Ordering::Relaxed))
    }

    /// Counters since the previous call (for a periodic summary line).
    pub fn take_window(&self) -> IoLockWindow {
        IoLockWindow {
            acquires: self.win_acquires.swap(0, Ordering::Relaxed),
            waits: self.win_waits.swap(0, Ordering::Relaxed),
            wait_ns: self.win_wait_ns.swap(0, Ordering::Relaxed),
            wait_max_ns: self.win_wait_max_ns.swap(0, Ordering::Relaxed),
            hold_ns: self.win_hold_ns.swap(0, Ordering::Relaxed),
            hold_max_ns: self.win_hold_max_ns.swap(0, Ordering::Relaxed),
        }
    }

    pub fn is_locked(&self) -> bool { self.raw.is_locked() }

    /// `(waiters, oldest waiter pid, how long it has waited ns)` (hung-task
    /// reports; never takes the lock itself).
    pub fn waiters(&self) -> (usize, u32, u64) {
        let (n, pid, t0) = self.raw.waiters_snapshot();
        let age = if n == 0 { 0 } else { crate::monotonic_ns().saturating_sub(t0) };
        (n, pid, age)
    }

    /// Owner pid as the mutex itself records it (0 = free). Unlike
    /// `holder_pid` this is set on a FIFO hand-off before the new owner runs.
    pub fn owner_pid(&self) -> u32 { self.raw.owner_raw().saturating_sub(1) }

    /// Holder pid and how long it has held the lock (0, 0 when free).
    pub fn holder(&self) -> (u32, u64) {
        if !self.is_locked() { return (0, 0); }
        (self.holder_pid.load(Ordering::Relaxed),
         crate::monotonic_ns().saturating_sub(self.hold_since.load(Ordering::Relaxed)))
    }
}

/// The lock of a kernel module (`kapi_iolock_*`), which cannot hold a guard of this crate.
impl IoMutex<()> {
    /// Keep the lock after the guard is gone; what comes back goes to [`Self::unlock_raw`].
    pub fn into_raw(g: IoGuard<'_, ()>) -> u64 { let w = g.waited; core::mem::forget(g); w }
    /// # Safety
    /// The caller holds the lock, through one [`Self::into_raw`].
    pub unsafe fn unlock_raw(&self, waited: u64) { drop(IoGuard { m: self, waited }) }
}

impl<T> crate::iospin::Spin for IoMutex<T> {
    #[inline(always)]
    fn preempt_disable(&self) { crate::preempt_disable(); }
    #[inline(always)]
    fn preempt_enable(&self) { crate::preempt_enable(); }
    #[inline(always)]
    fn count_in(&self) { self.spinners.fetch_add(1, Ordering::AcqRel); }
    #[inline(always)]
    fn count_out(&self) { self.spinners.fetch_sub(1, Ordering::AcqRel); }
    #[inline(always)]
    fn owner(&self) -> u32 { self.raw.owner_raw() }
    #[inline(always)]
    fn running_elsewhere(&self, owner: u32) -> bool { crate::pid_running_elsewhere(owner - 1) }
    #[inline(always)]
    fn try_lock(&self) -> bool { self.raw.try_lock() }
    #[inline(always)]
    fn pass_on(&self) { self.raw.pass_on(); }
    #[inline(always)]
    fn now(&self) -> u64 { crate::monotonic_ns() }
}

extern "C" { fn arch_serial_putc(c: u8); }
fn s(m: &str) { for &b in m.as_bytes() { unsafe { arch_serial_putc(b) } } }
fn n(v: u64) {
    if v == 0 { unsafe { arch_serial_putc(b'0') }; return; }
    let mut buf = [0u8; 20]; let mut i = 0; let mut x = v;
    while x > 0 { buf[i] = b'0' + (x % 10) as u8; x /= 10; i += 1; }
    while i > 0 { i -= 1; unsafe { arch_serial_putc(buf[i]) } }
}

fn rate_ok(last: &AtomicU64, suppressed: &AtomicU32, now: u64) -> Option<u32> {
    let l = last.load(Ordering::Relaxed);
    if l != 0 && now.saturating_sub(l) < 1_000_000_000 {
        suppressed.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    if last.compare_exchange(l, now, Ordering::Relaxed, Ordering::Relaxed).is_err() {
        suppressed.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    Some(suppressed.swap(0, Ordering::Relaxed))
}

/// ` pid N (<exe>)` of the current task (a kernel thread has no exe).
fn who() {
    s(" pid "); n(crate::current_pid() as u64);
    crate::print_current_exe();
}

impl<'a, T> Drop for IoGuard<'a, T> {
    #[inline]
    fn drop(&mut self) {
        let m = self.m;
        let now = crate::monotonic_ns();
        let held = now.saturating_sub(m.hold_since.load(Ordering::Relaxed));
        m.hold_max_ns.fetch_max(held, Ordering::Relaxed);
        m.win_hold_ns.fetch_add(held, Ordering::Relaxed);
        m.win_hold_max_ns.fetch_max(held, Ordering::Relaxed);
        m.raw.unlock_steal(&m.spinners, &m.steals, MAX_STEALS);
        // Reports go out with the lock released (see the module comment).
        if held >= LONG_HOLD_NS {
            if let Some(sup) = rate_ok(&LAST_HOLD_REPORT_NS, &SUPPRESSED_HOLD, now) {
                s("\n[LOCKHOLD] "); s(m.name); s(":"); who();
                s(" held it "); n(held / 1_000_000); s(" ms (I/O under the lock); max hold ms ");
                n(m.hold_max_ns.load(Ordering::Relaxed) / 1_000_000);
                if sup != 0 { s(" ("); n(sup as u64); s(" similar suppressed)"); }
                s("\n");
            }
        }
        if self.waited >= LONG_WAIT_NS {
            if let Some(sup) = rate_ok(&LAST_WAIT_REPORT_NS, &SUPPRESSED_WAIT, now) {
                let waits = m.waits.load(Ordering::Relaxed);
                s("\n[LOCKWAIT] "); s(m.name); s(":"); who();
                s(" slept "); n(self.waited / 1_000_000); s(" ms for it; waits "); n(waits);
                s(", avg wait us "); n(m.wait_ns.load(Ordering::Relaxed) / waits.max(1) / 1000);
                s(", max hold ms "); n(m.hold_max_ns.load(Ordering::Relaxed) / 1_000_000);
                if sup != 0 { s(" ("); n(sup as u64); s(" similar suppressed)"); }
                s("\n");
            }
        }
    }
}

impl<'a, T> Deref for IoGuard<'a, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T { unsafe { &*self.m.data.get() } }
}

impl<'a, T> DerefMut for IoGuard<'a, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.m.data.get() } }
}
