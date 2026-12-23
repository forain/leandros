//! `cpu.weight` and `cpu.weight.nice` of cgroup v2: cgroups that compete for the CPU share it by weight.
//!
//! The run queues stay flat: there is one EEVDF queue per CPU and no queue per cgroup. What a cgroup is entitled to is
//! turned into the weight its tasks have on the queue. A cgroup counts in its parent like one task of weight
//! `cpu.weight / 100 * 1024`, next to its siblings and (in the root) next to the tasks there; its own share is divided
//! among its tasks and children by their weights. So for a cgroup `g` in `p`
//!
//!   E(g) = W(g) * E(p) / max(L(p), W(g)),   weight of a task = w * E(g) / max(L(g), w)
//!
//! with `W` the weight of the cgroup, `w` the nice weight of the task, `L` the sum of the weights that compete in a
//! cgroup, and E = L in the root, whose tasks keep their own weight. `L` counts what is runnable now, averaged over a few
//! passes: a task that blinks counts for the part of the time it wants to run.
//!
//! `pass` does this every 10 ms on whichever CPU comes first; a task that wakes up in between gets its weight from the
//! last pass. Weights are only meaningful within one queue, so a pass also swaps two waiting tasks between CPUs whose
//! queues carry very different weight (the tick balance looks at the number of tasks only).
//!
//! All of this runs only while some cgroup has another weight than 100. Until then every task has its nice weight, and
//! the cost is one load per scheduling cycle and per wake.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use crate::cgroup::{self, CgId, CG_MAX, C_CPU};
use crate::cpuq;
use crate::slot::SCHED;
use crate::MAX_CPUS;

const E_NODEV: isize = -19;
const E_RANGE: isize = -34;

/// Queue weight of a cgroup with `cpu.weight` 100 (a nice-0 task).
const DEFAULT_SHARES: u32 = 1024;
const PASS_NS: u64 = 10_000_000;
/// Fixed point of the averages.
const FP: u32 = 1024;

/// Queue weight of each cgroup, 0 = the default.
static SHARES: [AtomicU32; CG_MAX] = [const { AtomicU32::new(0) }; CG_MAX];
/// E and L of the last pass.
static ENT: [AtomicU32; CG_MAX] = [const { AtomicU32::new(0) }; CG_MAX];
static LOAD: [AtomicU32; CG_MAX] = [const { AtomicU32::new(0) }; CG_MAX];
/// Some cgroup has another weight than the default.
static ON: AtomicBool = AtomicBool::new(false);
static LAST: AtomicU64 = AtomicU64::new(0);

/// Working memory of a pass; owned by whoever set `BUSY`.
struct Work {
    /// Sum of the nice weights of the runnable tasks in the cgroup itself: now, and averaged (times `FP`).
    now: [u32; CG_MAX],
    avg: [u64; CG_MAX],
    /// Something is runnable in the subtree: now, and which part of the time (of `FP`).
    act: [bool; CG_MAX],
    act_avg: [u32; CG_MAX],
    /// L while it is added up.
    sum: [u64; CG_MAX],
    turn: usize,
}
struct WorkCell(UnsafeCell<Work>);
// SAFETY: only touched between taking and releasing `BUSY`.
unsafe impl Sync for WorkCell {}
static WORK: WorkCell = WorkCell(UnsafeCell::new(Work {
    now: [0; CG_MAX], avg: [0; CG_MAX], act: [false; CG_MAX], act_avg: [0; CG_MAX], sum: [0; CG_MAX], turn: 0,
}));
static BUSY: AtomicBool = AtomicBool::new(false);

#[inline]
pub(crate) fn on() -> bool { ON.load(Relaxed) }

fn shares(cg: CgId) -> u32 {
    match SHARES[cg as usize % CG_MAX].load(Relaxed) { 0 => DEFAULT_SHARES, w => w }
}

/// The cgroup that competes for the CPU for the tasks of `cg`: the nearest one with the cpu controller.
fn entity(mut cg: CgId) -> CgId {
    for _ in 0..=cgroup::MAX_DEPTH {
        if cg == 0 || cgroup::controllers(cg) & C_CPU != 0 { return cg; }
        cg = cgroup::parent(cg);
    }
    0
}

/// Queue weight of a task of nice weight `w` in cgroup `cg`.
pub(crate) fn effective(w: u32, cg: CgId) -> u32 {
    let w = w.max(1);
    if !on() { return w; }
    let g = entity(cg);
    if g == 0 { return w; }
    let (e, l) = (ENT[g as usize].load(Relaxed), LOAD[g as usize].load(Relaxed));
    let e = if e == 0 { shares(g) } else { e }; // no pass has seen it yet
    ((w as u64 * e as u64 / l.max(w) as u64) as u32).max(2)
}

/// A task woke up: the weight of the last pass. The caller holds the queue lock of slot `idx`.
#[inline]
pub(crate) fn on_wake(idx: usize) {
    if on() { refresh(idx); }
}

#[inline(never)]
fn refresh(idx: usize) {
    let s = &SCHED[idx];
    crate::slot::reweigh(idx, effective(s.w_base.load(Relaxed), s.m_cg.load(Relaxed)));
}

/// Once per scheduling cycle, in scheduler context with no scheduler lock held.
#[inline]
pub(crate) fn tick() {
    if on() { due(); }
}

#[inline(never)]
fn due() {
    let now = crate::monotonic_ns();
    let last = LAST.load(Relaxed);
    if now.wrapping_sub(last) < PASS_NS || LAST.compare_exchange(last, now, Relaxed, Relaxed).is_err() { return; }
    if BUSY.swap(true, Acquire) { return; }
    // SAFETY: `BUSY` is ours.
    pass(unsafe { &mut *WORK.0.get() });
    BUSY.store(false, Release);
}

fn pass(w: &mut Work) {
    // `ON` is cleared before the nice weights are put back, which waits for `BUSY`.
    if !on() { return; }
    let ncpu = crate::active_cpus();
    w.now.fill(0);
    w.act.fill(false);
    for c in 0..ncpu {
        let g = cpuq::lock(c);
        g.for_each(|i| {
            let e = entity(SCHED[i].m_cg.load(Relaxed)) as usize;
            w.now[e] = w.now[e].saturating_add(SCHED[i].w_base.load(Relaxed));
        });
    }
    let mut deepest = 0;
    for i in 0..CG_MAX {
        if !cgroup::alive(i as CgId) { w.avg[i] = 0; w.act_avg[i] = 0; continue; }
        deepest = deepest.max(cgroup::depth(i as CgId));
        if w.now[i] == 0 { continue; }
        let mut a = i as CgId;
        for _ in 0..=cgroup::MAX_DEPTH {
            w.act[a as usize] = true;
            if a == 0 { break; }
            a = cgroup::parent(a);
        }
    }
    // Averages with a half-life of about 25 ms, near that of Linux's load tracking.
    for i in 0..CG_MAX {
        w.avg[i] = (w.avg[i] * 3 + w.now[i] as u64 * FP as u64) / 4;
        w.act_avg[i] = (w.act_avg[i] * 3 + if w.act[i] { FP } else { 0 }) / 4;
        w.sum[i] = w.avg[i] / FP as u64;
    }
    // L: the tasks, and the children that compete.
    for i in 1..CG_MAX {
        let cg = i as CgId;
        if w.act_avg[i] == 0 || !cgroup::alive(cg) || cgroup::controllers(cg) & C_CPU == 0 { continue; }
        w.sum[cgroup::parent(cg) as usize] += shares(cg) as u64 * w.act_avg[i] as u64 / FP as u64;
    }
    // E, from the top down. In the root one unit of weight stays one unit.
    for d in 1..=deepest {
        for i in 1..CG_MAX {
            let cg = i as CgId;
            if cgroup::depth(cg) != d || !cgroup::alive(cg) { continue; }
            let (own, p) = (shares(cg) as u64, cgroup::parent(cg) as usize);
            let e = if p == 0 { own } else {
                own * ENT[p].load(Relaxed) as u64 / w.sum[p].max(own)
            };
            ENT[i].store((e as u32).max(2), Relaxed);
            LOAD[i].store(w.sum[i].min(u32::MAX as u64) as u32, Relaxed);
        }
    }
    let mut load = [0u64; MAX_CPUS];
    for c in 0..ncpu {
        let g = cpuq::lock(c);
        g.for_each(|i| {
            refresh(i);
            load[c] += crate::slot::weight(i) as u64;
        });
    }
    w.turn = w.turn.wrapping_add(1);
    balance(&load[..ncpu], w.turn);
}

/// Swap one waiting task between two CPUs whose weights differ by more than a quarter of their mean, if that brings
/// them closer together.
fn balance(load: &[u64], turn: usize) {
    let n = load.len();
    let mut tries = 0;
    for k in 0..n {
        let a = (k + turn) % n;
        for j in 1..n {
            let b = (a + j) % n;
            if load[a] <= load[b] || (load[a] - load[b]) * 8 <= load[a] + load[b] { continue; }
            if cpuq::NR_QUEUED[a].load(Relaxed) == 0 || cpuq::NR_QUEUED[b].load(Relaxed) == 0 { continue; }
            if cpuq::swap_weight(a, b, load[a] - load[b]) { return; }
            tries += 1;
            if tries == 8 { return; }
        }
    }
}

// ── control files ────────────────────────────────────────────────────────────

/// `cpu.weight`, 1 to 10000 (Linux: sched_weight_to_cgroup).
pub fn weight(cg: CgId) -> u32 { ((shares(cg) * 100 + 512) / 1024).clamp(1, 10000) }

/// `cpu.weight.nice`: the nice value whose weight is the nearest.
pub fn nice(cg: CgId) -> i32 {
    let w = shares(cg);
    (-20..=19).min_by_key(|&n| crate::task::nice_to_weight(n).abs_diff(w)).unwrap_or(0) as i32
}

pub fn set_weight(cg: CgId, v: u64) -> isize {
    if !(1..=10000).contains(&v) { return E_RANGE; }
    set_shares(cg, (v as u32 * 1024 + 50) / 100)
}

pub fn set_nice(cg: CgId, v: i64) -> isize {
    if !(-20..=19).contains(&v) { return E_RANGE; }
    set_shares(cg, crate::task::nice_to_weight(v as i8))
}

fn set_shares(cg: CgId, v: u32) -> isize {
    let _cfg = crate::cgcpu::CFG.lock();
    if cg == 0 || !crate::cgcpu::has_cpu(cg) { return E_NODEV; }
    SHARES[cg as usize].store(v, Relaxed);
    switch();
    0
}

/// Back to the default (see `cgcpu::reset`). Under `CFG`.
pub(crate) fn reset(cg: CgId) {
    ENT[cg as usize].store(0, Relaxed);
    LOAD[cg as usize].store(0, Relaxed);
    if SHARES[cg as usize].swap(0, Relaxed) != 0 { switch(); }
}

/// Turn the passes on or off, whichever the weights ask for. Under `CFG`.
fn switch() {
    let want = (1..CG_MAX).any(|i| shares(i as CgId) != DEFAULT_SHARES && cgroup::used(i as CgId));
    if want == on() { return; }
    ON.store(want, SeqCst);
    if want { return; }
    // Off: no pass may write a weight any more, then every task gets its own back.
    while BUSY.swap(true, Acquire) { mm::paging::tlb_service_pending(); core::hint::spin_loop(); }
    let rq = crate::RUN_QUEUE.lock();
    for i in rq.live_slots() {
        let g = cpuq::lock_slot(i);
        crate::slot::reweigh(i, SCHED[i].w_base.load(Relaxed).max(1));
        drop(g);
    }
    drop(rq);
    BUSY.store(false, Release);
}
