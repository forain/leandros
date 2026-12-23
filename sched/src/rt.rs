//! Scheduling policies: SCHED_FIFO, RR, BATCH and IDLE beside the fair class (sched(7)).
//!
//! What a thread was given is always kept, inherited and reported ([`Policy`]). It has an effect with `sched.rt=1` only
//! (default 0):
//!
//! - FIFO and RR threads carry their priority in `SchedSlot::rt`. They wait on the CPU's ordinary queue, marked in
//!   `CpuQueue::rt`, so waking, moving and counting them needs nothing new; a pick on a queue that has marked ones takes the
//!   highest priority first and among equals who came first (`rt_seq`). A thread that is preempted keeps its place, one that
//!   wakes, yields or (RR) has used its 100 ms goes to the end.
//! - A thread that wakes goes to an idle CPU, else to its own if that runs something of less priority, else to the CPU that
//!   runs the least, which is then told to pick again.
//! - Of each second at most 950 ms per CPU go before the fair threads (Linux: `sched_rt_runtime_us`). For the rest the pick
//!   is the fair one, where such a thread, having run so much, comes last.
//! - IDLE is the fair class with the smallest weight. BATCH is OTHER.
//!
//! With the option off no thread has a priority in its slot, and a pick differs by one test of a counter that is zero.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use crate::slot::SCHED;
use crate::{cpuq, slot, MAX_CPUS};

pub const SCHED_OTHER: u8 = 0;
pub const SCHED_FIFO: u8 = 1;
pub const SCHED_RR: u8 = 2;
pub const SCHED_BATCH: u8 = 3;
pub const SCHED_IDLE: u8 = 5;

/// Linux WEIGHT_IDLEPRIO.
const IDLE_WEIGHT: u32 = 3;
pub const PERIOD_NS: u64 = 1_000_000_000;
pub const RUNTIME_NS: u64 = 950_000_000;
/// Linux RR_TIMESLICE, 100 ms, in ticks.
const RR_TICKS: u8 = 10;
pub const RR_SLICE_NS: u64 = RR_TICKS as u64 * slot::NS_PER_TICK;

/// What sched_rr_get_interval(2) says of a fair thread.
pub const FAIR_SLICE_NS: u64 = crate::task::BASE_SLICE_TICKS * slot::NS_PER_TICK;

static ON: AtomicBool = AtomicBool::new(false);
pub fn on() -> bool { ON.load(Relaxed) }
/// At boot, before there is a thread with a policy.
pub fn set_on(v: bool) { ON.store(v, Relaxed) }

/// Policy, real-time priority (0: none) and SCHED_RESET_ON_FORK of a thread. All zero: SCHED_OTHER.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Policy { pub policy: u8, pub prio: u8, pub reset: bool }

impl Policy {
    pub const NORMAL: Policy = Policy { policy: SCHED_OTHER, prio: 0, reset: false };
    pub fn is_rt(self) -> bool { self.prio != 0 }

    /// Policy and nice value of a thread or process that one with these makes.
    pub fn child(self, nice: i8) -> (Policy, i8) {
        if !self.reset { return (self, nice); }
        (Policy::NORMAL, if self.is_rt() { 0 } else { nice.max(0) })
    }

    /// The weight of such a thread in the fair class. Real-time ones have the ordinary one: it counts while they are held back.
    pub fn weight(self, nice: i8) -> u32 {
        if on() && self.policy == SCHED_IDLE { return IDLE_WEIGHT; }
        crate::task::nice_to_weight(if on() && self.is_rt() { 0 } else { nice })
    }

    /// `(SchedSlot::rt, SchedSlot::rr)`.
    pub(crate) fn slot(self) -> (u8, u8) {
        if !on() { return (0, 0); }
        (self.prio, if self.policy == SCHED_RR { RR_TICKS } else { 0 })
    }
}

// ── The queue's side: all under `RQ[cpu]` ────────────────────────────────────

static SEQ: AtomicU64 = AtomicU64::new(0);
/// Start of the CPU's current period and what real-time threads have used of it. Written by that CPU only.
static PERIOD_T0: [crate::Pad<AtomicU64>; MAX_CPUS] = [const { crate::Pad(AtomicU64::new(0)) }; MAX_CPUS];
static USED_NS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Picks that passed a real-time thread over because of the limit.
static HELD_BACK: AtomicU64 = AtomicU64::new(0);
static PICKS: AtomicU64 = AtomicU64::new(0);

/// Real-time slot `idx` joins a queue: at the end unless it has kept its place.
#[cold]
pub(crate) fn joins(idx: usize) {
    let s = &SCHED[idx];
    if s.rt_seq.load(Relaxed) == 0 { s.rt_seq.store(SEQ.fetch_add(1, Relaxed) + 1, Relaxed); }
}

/// Slot `idx` goes to the end of its priority when it is queued next.
#[inline]
pub(crate) fn to_end(idx: usize) { if SCHED[idx].rt.load(Relaxed) != 0 { SCHED[idx].rt_seq.store(0, Relaxed); } }

/// Real-time slot `idx` stops running, still Ready; `ticked`: a tick has come since the last pick.
#[cold]
pub(crate) fn preempted(idx: usize, ticked: bool) {
    let s = &SCHED[idx];
    let left = s.rr.load(Relaxed);
    if left == 0 || !ticked { return; }
    if left > 1 { s.rr.store(left - 1, Relaxed); return; }
    s.rr.store(RR_TICKS, Relaxed);
    s.rt_seq.store(0, Relaxed);
}

/// A real-time thread ran `ns` on this CPU.
#[cold]
pub(crate) fn note_run(cpu: usize, ns: u64) { USED_NS[cpu].fetch_add(ns, Relaxed); }

/// The real-time thread that CPU `me` runs next. None: only fair ones may, or there is none it can take.
#[cold]
#[inline(never)]
pub(crate) fn pick(q: &cpuq::CpuQueue, me: usize) -> Option<usize> {
    let now = crate::monotonic_ns();
    if now.saturating_sub(PERIOD_T0[me].load(Relaxed)) >= PERIOD_NS {
        PERIOD_T0[me].store(now, Relaxed);
        USED_NS[me].store(0, Relaxed);
    }
    if USED_NS[me].load(Relaxed) >= RUNTIME_NS && q.nr > q.nrt { HELD_BACK.fetch_add(1, Relaxed); return None; }
    let mut best: Option<(usize, u8, u64)> = None;
    q.waiting_rt(|i| {
        if !cpuq::may_run(i, me) { return; }
        let (p, seq) = (SCHED[i].rt.load(Relaxed), SCHED[i].rt_seq.load(Relaxed));
        if best.map_or(true, |(_, bp, bs)| p > bp || p == bp && seq < bs) { best = Some((i, p, seq)); }
    });
    if best.is_some() { PICKS.fetch_add(1, Relaxed); }
    best.map(|b| b.0)
}

// ── The waker's side ─────────────────────────────────────────────────────────

/// Priority of what CPU `c` runs, None when it runs nothing. A hint, no lock.
fn running(c: usize) -> Option<u8> {
    match cpuq::CURR[c].load(Relaxed) { 0 => None, k => Some(SCHED[k as usize - 1].rt.load(Relaxed)) }
}

/// Does CPU `c` run something that priority `p` goes before?
pub(crate) fn runs_below(c: usize, p: u8) -> bool { running(c).is_some_and(|r| r < p) }

/// Where a waking thread of priority `p` goes; `c`: where a fair one would.
#[cold]
pub(crate) fn cpu_for(c: usize, aff: u64, p: u8) -> usize {
    if running(c).map_or(true, |r| r < p) { return c; }
    (0..crate::active_cpus())
        .filter(|&o| slot::mask_allows(aff, o) && !cpuq::is_held(o))
        .min_by_key(|&o| running(o).map_or(0, |r| r as u16 + 1))
        .filter(|&o| running(o).map_or(true, |r| r < p))
        .unwrap_or(c)
}

pub(crate) fn fmt_stats(f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    write!(f, " rt {} rt_picks {} rt_held_back {}", on() as u8, PICKS.load(Relaxed), HELD_BACK.load(Relaxed))
}
