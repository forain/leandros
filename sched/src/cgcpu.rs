//! The cpu controller of cgroup v2: `cpu.max` and `cpu.max.burst`.
//!
//! LIMIT. The tasks of a cgroup and everything below it may use `quota` of CPU time in each `period`; then they wait
//! for the next one. A `Bw` per limited cgroup holds the pool of the period. A CPU takes slices of a few ms from the
//! pool and counts the run time of the tasks down in its own copy, so the switch-back of a limited task touches shared
//! memory only when a slice is used up. Whatever was used beyond the pool stays in it as a debt that the next periods
//! pay, so the average is exact although a CPU looks only when it switches tasks.
//!
//! There is no refill timer: whoever finds the period over starts the next one (`Pool::refill`), and a stopped task
//! sleeps until the instant at which its cgroup can run again. A cgroup that does nothing costs nothing.
//!
//! STOP. Only on the way back to user space (`throttle_resume`, from `check_and_deliver_signals` and before a vCPU enters its
//! guest): there a task holds no kernel lock. A task in the kernel runs on until it gets there, and a kernel thread
//! never does. The pick path of the scheduler does not know about limits.
//!
//! COST without a limit: the switch-back and the dispatch each load `TOP[cgroup of the task]` (0 = no limit on the way
//! to the root). System calls pay nothing: the check runs only on the first return to user space after a dispatch, on
//! the flag `rseq` already tests there.
//!
//! Locks: `CFG` (writes to the control files) after the cgroup tree and before RUN_QUEUE; `Bw::pool` is a leaf that is
//! also taken with IRQs masked in the scheduler.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicI64, AtomicPtr, AtomicU16, AtomicU64, Ordering::*};
use crate::cgroup::{self, CgId, CG_MAX, MAX_DEPTH};
use crate::ksync::KSpinLock;
use crate::slot::SCHED;
use crate::{Pad, MAX_CPUS};
use spin::Mutex;

const E_NOMEM: isize = -12;
const E_NODEV: isize = -19;
const E_INVAL: isize = -22;

/// "max" in `cpu.max`.
pub const NO_QUOTA: u64 = u64::MAX;
pub const DEFAULT_PERIOD_US: u64 = 100_000;
/// Linux: periods from 1 ms to 1 s, a quota of at least 1 ms and below 2^44 us.
const MIN_US: u64 = 1_000;
const MAX_PERIOD_US: u64 = 1_000_000;
const MAX_QUOTA_US: u64 = (1 << 44) - 1;
/// What a CPU takes from the pool at once (Linux: sched_cfs_bandwidth_slice_us), at most a quarter of the quota.
const SLICE_NS: u64 = 5_000_000;
/// A limited task's CPU looks at the budget again no sooner than this (a one-shot interrupt).
const MIN_LOOK_NS: u64 = 250_000;
/// The scheduler tick looks at the budget anyway.
const TICK_NS: u64 = 10_000_000;

struct Pool {
    /// ns; `NO_QUOTA` = not limited.
    quota: u64,
    period: u64,
    burst: u64,
    /// Left in this period; negative = used in advance.
    left: i64,
    /// `left` when the period began (the full quota before the first one, see `apply`).
    start: i64,
    /// End of this period (`monotonic_ns`), 0 = none began yet.
    end: u64,
    /// Something ran since the period began.
    used: bool,
    /// Since when tasks are stopped, 0 = none is.
    since: u64,
    periods: u64,
    throttled: u64,
    throttled_ns: u64,
    bursts: u64,
    burst_ns: u64,
}

/// The limit of one cgroup. Made at the first write of a limit and kept for the next cgroup with this number, so a CPU
/// that still charges a task which has just moved away never finds freed memory.
struct Bw {
    pool: KSpinLock<Pool>,
    /// `Pool::left`, to look without the lock.
    avail: AtomicI64,
    /// What each CPU has left of its slice. Only that CPU writes it, with IRQs masked.
    local: Vec<Pad<AtomicI64>>,
}

static BW: [AtomicPtr<Bw>; CG_MAX] = [const { AtomicPtr::new(core::ptr::null_mut()) }; CG_MAX];
/// The nearest cgroup with a quota from here up to the root, this one included; 0 = none (the root has no limit).
static TOP: [AtomicU16; CG_MAX] = [const { AtomicU16::new(0) }; CG_MAX];
/// Writes to the control files, here and in `cgweight`.
pub(crate) static CFG: Mutex<()> = Mutex::new(());
/// When the limited task on each CPU will have used up its budget (`u64::MAX` = no look needed before the tick).
static LOOK_AT: [Pad<AtomicU64>; MAX_CPUS] = [const { Pad(AtomicU64::new(u64::MAX)) }; MAX_CPUS];

fn bw(cg: CgId) -> Option<&'static Bw> {
    // SAFETY: a published `Bw` is never freed.
    unsafe { BW[cg as usize % CG_MAX].load(Acquire).as_ref() }
}

impl Pool {
    /// Start the period `now` lies in, if the present one is over.
    fn refill(&mut self, now: u64) {
        if self.end == 0 {
            self.end = now.saturating_add(self.period);
            return;
        }
        if now < self.end { return; }
        let n = 1 + (now - self.end) / self.period;
        if self.used || self.since != 0 {
            // Periods that only paid a debt count too: the tasks were stopped all the while.
            let active = if self.left < 0 { n.min(1 + self.left.unsigned_abs() / self.quota) } else { 1 };
            self.periods += active;
            if self.since != 0 { self.throttled += active; }
            let over = self.start.saturating_sub(self.left.max(0)).max(0) as u64;
            let over = over.saturating_sub(self.quota).min(self.burst);
            if over > 0 { self.bursts += 1; self.burst_ns += over; }
            if self.since != 0 && self.left as i128 + active as i128 * self.quota as i128 > 0 {
                let resume = self.end + (active - 1) * self.period;
                self.throttled_ns += resume.saturating_sub(self.since);
                self.since = 0;
            }
        }
        let cap = (self.quota + self.burst) as i128;
        self.left = (self.left as i128 + n as i128 * self.quota as i128).min(cap) as i64;
        self.start = self.left;
        self.used = false;
        self.end += n * self.period;
    }
}

impl Bw {
    /// One new `Bw`, in a vector (which can say that there is no memory).
    fn new() -> Option<Vec<Bw>> {
        let n = crate::active_cpus().max(1);
        let mut local = Vec::new();
        local.try_reserve_exact(n).ok()?;
        for _ in 0..n { local.push(Pad(AtomicI64::new(0))); }
        let mut v = Vec::new();
        v.try_reserve_exact(1).ok()?;
        v.push(Bw {
            pool: KSpinLock::new(Pool {
                quota: NO_QUOTA, period: DEFAULT_PERIOD_US * 1000, burst: 0, left: 0, start: 0, end: 0, used: false,
                since: 0, periods: 0, throttled: 0, throttled_ns: 0, bursts: 0, burst_ns: 0,
            }),
            avail: AtomicI64::new(0),
            local,
        });
        Some(v)
    }

    /// A task ran `ns` on `cpu`. The caller is that CPU, with IRQs masked.
    fn charge(&self, cpu: usize, ns: u64, now: u64) {
        let have = self.local.get(cpu).map_or(0, |l| l.load(Relaxed));
        let rem = have - ns.min(1 << 60) as i64;
        if rem > 0 { self.local[cpu].store(rem, Relaxed); return; }
        let mut p = self.pool.lock();
        let mut next = 0;
        if p.quota != NO_QUOTA {
            // What was used beyond the slice first: at the end of a period it uses up what that one had left, which
            // the refill would throw away.
            p.left = p.left.saturating_add(rem);
            p.used = true;
            p.refill(now);
            if self.local.get(cpu).is_some() { next = p.left.min(SLICE_NS.min(p.quota / 4) as i64).max(0); }
            p.left -= next;
            self.avail.store(p.left, Relaxed);
        }
        drop(p);
        if let Some(l) = self.local.get(cpu) { l.store(next, Relaxed); }
    }

    /// Until when the cgroup's tasks may not run on `cpu`; 0 = they may.
    fn stopped_until(&self, cpu: usize, now: u64) -> u64 {
        if self.budget(cpu) > 0 { return 0; }
        let mut p = self.pool.lock();
        if p.quota == NO_QUOTA { return 0; }
        p.refill(now);
        self.avail.store(p.left, Relaxed);
        if p.left > 0 { return 0; }
        if p.since == 0 { p.since = now.max(1); }
        p.end.saturating_add((p.left.unsigned_abs() / p.quota).saturating_mul(p.period))
    }

    /// What `cpu` could use up from here, at most.
    #[inline]
    fn budget(&self, cpu: usize) -> i64 {
        self.local.get(cpu).map_or(0, |l| l.load(Relaxed)).saturating_add(self.avail.load(Relaxed).max(0))
    }
}

// ── scheduler hooks ──────────────────────────────────────────────────────────

/// Has `cg` a limit on its way to the root?
#[inline]
pub(crate) fn limited(cg: CgId) -> bool { TOP[cg as usize % CG_MAX].load(Relaxed) != 0 }

/// Every limit that applies to `cg`, from the inside out. The bound keeps a walk finite that races with rmdir and
/// mkdir (a task that is just moving away).
#[inline]
fn limits(cg: CgId) -> impl Iterator<Item = &'static Bw> {
    let mut c = TOP[cg as usize % CG_MAX].load(Relaxed);
    let mut n = 0;
    core::iter::from_fn(move || {
        if c == 0 || n > MAX_DEPTH { return None; }
        let b = bw(c);
        c = TOP[cgroup::parent(c) as usize % CG_MAX].load(Relaxed);
        n += 1;
        b
    })
}

/// Switch-back on `cpu` of a task of the limited cgroup `cg` that ran `ns`.
#[inline(never)]
pub(crate) fn charge(cg: CgId, cpu: usize, ns: u64, now: u64) {
    LOOK_AT[cpu.min(MAX_CPUS - 1)].store(u64::MAX, Relaxed);
    for b in limits(cg) { b.charge(cpu, ns, now); }
}

/// Dispatch on `cpu` of a task of the limited cgroup `cg`: if the budget may run out before the next tick, have the
/// one-shot timer look then.
#[inline(never)]
pub(crate) fn on_dispatch(cg: CgId, cpu: usize, now: u64) {
    let Some(left) = limits(cg).map(|b| b.budget(cpu)).min() else { return };
    // Nothing left: the task is on its way out of the kernel, where it stops by itself.
    if left <= 0 || left as u64 >= TICK_NS { return; }
    let at = now + (left as u64).max(MIN_LOOK_NS);
    LOOK_AT[cpu.min(MAX_CPUS - 1)].store(at, Relaxed);
    // SAFETY: programs this CPU's own timer.
    unsafe { crate::arch_timer_arm_deadline(at); }
}

/// The one-shot timer interrupt on `cpu`: is the budget of the running task used up (then it is preempted and
/// charged)? Returns when to look again.
#[inline]
pub(crate) fn deadline_irq(cpu: usize, now: u64) -> u64 {
    let l = &LOOK_AT[cpu.min(MAX_CPUS - 1)];
    let at = l.load(Relaxed);
    if at > now { return at; }
    l.store(u64::MAX, Relaxed);
    crate::PREEMPT_NEEDED[cpu.min(MAX_CPUS - 1)].store(true, Relaxed);
    u64::MAX
}

/// Until when the running task may not go back to user space, 0 = it may.
fn stopped_until(slot: usize) -> u64 {
    let cg = SCHED[slot].m_cg.load(Relaxed);
    if !limited(cg) { return 0; }
    let fl = crate::ksync::irq_save();
    // SAFETY: reads the number of this CPU; IRQs are masked, so it stays right for the slice below.
    let cpu = unsafe { crate::cpu_id() };
    let now = crate::monotonic_ns();
    let until = limits(cg).map(|b| b.stopped_until(cpu, now)).max().unwrap_or(0);
    crate::ksync::irq_restore(fl);
    until
}

/// The calling task is about to go back to user space (or into its guest), with no lock held: wait while a cgroup on
/// its way to the root has used up its quota. A task that is to die goes on, to do so; one with a handler to run waits.
#[cold]
fn throttle(slot: usize) {
    let s = &SCHED[slot];
    loop {
        let until = stopped_until(slot);
        if until == 0 { return; }
        s.thr.store(1, Relaxed);
        crate::block_on_poll_prepare_masked(until, crate::POLL_MASK_TIMED_ONLY);
        // Look again now that a wake can be seen: a changed limit, a move to another cgroup (`wake`), a kill.
        let die = crate::signal::ending_signal_pending();
        if die || stopped_until(slot) == 0 { crate::block_on_poll_cancel(); } else { crate::block_on_poll_commit(); }
        s.thr.store(0, Relaxed);
        if die { return; }
    }
}

/// The calling task was dispatched since it last went back to user space: `throttle`, if a limit applies to it.
#[inline]
pub(crate) fn throttle_resume() {
    let Some(slot) = crate::current_slot_idx() else { return };
    if limited(SCHED[slot].m_cg.load(Relaxed)) { throttle(slot); }
}

/// Let the task in slot `i` look again, if it waits in `throttle`. The caller holds RUN_QUEUE.
pub(crate) fn wake(i: usize, t: &mut crate::task::Task) {
    if SCHED[i].thr.load(Relaxed) != 0 && t.state == crate::task::TaskState::Blocked {
        t.set_state(crate::task::TaskState::Ready);
        crate::signal::clear_block_fields(t);
    }
}

// ── control files ────────────────────────────────────────────────────────────

/// Recompute `TOP` of every cgroup. Under `CFG`.
fn update_top() {
    let mut has = [false; CG_MAX];
    for i in 1..CG_MAX { has[i] = cgroup::used(i as CgId) && limit(i as CgId).0 != NO_QUOTA; }
    for i in 1..CG_MAX {
        let mut c = if cgroup::used(i as CgId) { i as CgId } else { 0 };
        while c != 0 && !has[c as usize] { c = cgroup::parent(c); }
        TOP[i].store(c, Release);
    }
}

/// `(quota, period, burst)` in us of `cg`.
pub fn limit(cg: CgId) -> (u64, u64, u64) {
    let Some(b) = bw(cg) else { return (NO_QUOTA, DEFAULT_PERIOD_US, 0) };
    let p = b.pool.lock();
    (if p.quota == NO_QUOTA { NO_QUOTA } else { p.quota / 1000 }, p.period / 1000, p.burst / 1000)
}

/// `cg` is there and has the cpu controller. Under `CFG`.
pub(crate) fn has_cpu(cg: CgId) -> bool { cgroup::alive(cg) && cgroup::controllers(cg) & cgroup::C_CPU != 0 }

/// Set the limit of `cg` (us; `None` keeps the value). The new quota is there at once.
pub fn set_limit(cg: CgId, quota: Option<u64>, period: Option<u64>, burst: Option<u64>) -> isize {
    if cg == 0 { return E_INVAL; }
    let fresh = if bw(cg).is_none() { match Bw::new() { Some(b) => Some(b), None => return E_NOMEM } } else { None };
    let cfg = CFG.lock();
    // Whoever takes the controller away does that first and then resets the limit under `CFG`: nothing set here outlives it.
    if !has_cpu(cg) { return E_NODEV; }
    let old = limit(cg);
    let (q, per, bu) = (quota.unwrap_or(old.0), period.unwrap_or(old.1), burst.unwrap_or(old.2));
    if per < MIN_US || per > MAX_PERIOD_US || bu > MAX_QUOTA_US { return E_INVAL; }
    if q != NO_QUOTA && (q < MIN_US || q > MAX_QUOTA_US || bu > q || q + bu > MAX_QUOTA_US) { return E_INVAL; }
    let b = match (bw(cg), fresh) {
        (Some(b), _) => b,
        (None, Some(n)) => { let n: &'static Bw = &n.leak()[0]; BW[cg as usize].store(n as *const Bw as *mut Bw, Release); n }
        (None, None) => return E_NOMEM,
    };
    apply(b, q, per, bu, false);
    update_top();
    drop(cfg);
    wake_below(cg);
    0
}

fn apply(b: &Bw, q: u64, per: u64, bu: u64, clear: bool) {
    let mut p = b.pool.lock();
    if p.since != 0 { p.throttled_ns += crate::monotonic_ns().saturating_sub(p.since); p.since = 0; }
    p.quota = if q == NO_QUOTA { NO_QUOTA } else { q * 1000 };
    p.period = per * 1000;
    p.burst = bu * 1000;
    p.end = 0;
    p.used = false;
    p.left = if q == NO_QUOTA { 0 } else { p.quota as i64 };
    p.start = p.left;
    b.avail.store(p.left, Relaxed);
    if clear { p.periods = 0; p.throttled = 0; p.throttled_ns = 0; p.bursts = 0; p.burst_ns = 0; }
}

/// Tasks below `cg` that wait for a period look again.
fn wake_below(cg: CgId) {
    let mut rq = crate::RUN_QUEUE.lock();
    for i in rq.live_slots() {
        if let Some(t) = rq.get_mut(i) { if cgroup::in_subtree(t.cgroup, cg) { wake(i, t); } }
    }
}

/// `cg` is new or gone, or its parent took the cpu controller away: back to the defaults. Under the tree lock.
pub(crate) fn reset(cg: CgId) {
    let cfg = CFG.lock();
    let was = limit(cg).0 != NO_QUOTA;
    if let Some(b) = bw(cg) { apply(b, NO_QUOTA, DEFAULT_PERIOD_US, 0, true); }
    crate::cgweight::reset(cg);
    if was { update_top(); } else { TOP[cg as usize].store(TOP[cgroup::parent(cg) as usize].load(Acquire), Release); }
    drop(cfg);
    if was { wake_below(cg); }
}

/// `nr_periods`, `nr_throttled`, `throttled_usec`, `nr_bursts`, `burst_usec` of `cpu.stat`.
pub fn stat(cg: CgId) -> [u64; 5] {
    let Some(b) = bw(cg) else { return [0; 5] };
    let mut p = b.pool.lock();
    let now = crate::monotonic_ns();
    if p.quota != NO_QUOTA && p.end != 0 { p.refill(now); b.avail.store(p.left, Relaxed); }
    let open = if p.since != 0 { now.saturating_sub(p.since) } else { 0 };
    [p.periods, p.throttled, (p.throttled_ns + open) / 1000, p.bursts, p.burst_ns / 1000]
}
