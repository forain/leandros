//! Lane percpu phase 3: per-CPU run queues, each under its own lock `RQ[c]`.
//!
//! RUN_QUEUE stays the global TASKS lock (task table, pid index, wait/park
//! registry, signals, process tree). `RQ[c]` owns only CPU `c`'s ready set
//! and dispatch state, so a context switch — switch-back, pick, dispatch —
//! takes `RQ[me]` alone (the switch-back hold is carried into the pick) and
//! no TASKS hold at all unless the switched-out task needs one (`sb_slow`,
//! Zombie). See the lane notes for the rules R1–R6; in short:
//!
//! - Lock order: FUTEX_TABLE → TASKS → `RQ[i]`. A CPU never waits for a
//!   second RQ lock while holding one, except the tick checker, which takes
//!   them all in index order; balance and steal use `try_lock`. An RQ holder
//!   never takes TASKS (asserted in `lockwatch`), allocates, or opens an IRQ
//!   window, so IRQ-context TASKS holders may spin on an RQ lock.
//! - Ready ↔ running only on the owning CPU under `RQ[cpu]` (dispatch claims
//!   `on_cpu`, the switch-back releases it and requeues a Ready task).
//! - A wake (TASKS) marks the slot in `slot::WOKEN`; `RunQueue::flush_woken`
//!   places it — under TASKS + `RQ[target]` — at the latest when the TASKS
//!   guard is released (`lockwatch`). A task still on a CPU is left to its
//!   switch-back, which sees the Ready state under the same `RQ[cpu]`.
//! - Others moving a task out of Ready hold TASKS + `RQ[cpu]`
//!   (`slot::note_state`): off-CPU → dequeued, on-CPU → `sb_slow`.
//! - Virtual time is charged in real ns and is comparable across queues
//!   (the tick balance compares `VT`), but a task's position is only
//!   meaningful against ITS queue: when it changes queue (`rebase`) it keeps
//!   its lag against the old queue's own reference, clamped to one slice of
//!   its weight (`slice_vt`), and is re-anchored on the new queue's
//!   reference (`place_floor`: the queue's real minimum when it has tasks,
//!   `GVT - LAG_MAX` only when it is empty). A stale or lagging queue so
//!   cannot hand out a large head start. A sleeper's credit is the one it
//!   had when it left its queue (`wake_ref`); woken on its home queue it has
//!   none, and its lead is clamped like that of a move (`place_wake`).
//!   `GVT` (the largest queue minimum) bounds how far behind any placement
//!   may start.

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use crate::runqueue::MAX_TASKS;
use crate::slot::{self, SCHED};
use crate::task::TaskState;
use crate::MAX_CPUS;

const OCC_WORDS: usize = MAX_TASKS / 64;
/// Words of the summary bitmap (bit `w` of word `w / 64` <=> `queued[w] != 0`).
const SUM_WORDS: usize = (OCC_WORDS + 63) / 64;

/// The tick balance moves a task when another queue lags ours by this much
/// virtual time (2 ticks of nice-0 CPU).
const VT_PULL_THRESH: u64 = 2 * crate::task::VT_PER_TICK;
/// An EMPTY queue's placement reference trails `GVT` by at most this (a
/// non-empty queue is never pegged to `GVT - LAG_MAX`: its real tasks may
/// trail GVT by far more, e.g. two hogs pinned to one CPU against one on
/// another, and a newcomer pegged above them would never be eligible).
/// One nice-0 slice (`BASE_SLICE_TICKS` = 4 ticks, as Linux bounds
/// `place_entity` lag to about a slice). It was 32 ticks (320 ms): a task imported from a lagging
/// queue then ran ahead of every incumbent for up to 320 ms (lane starvefix).
const LAG_MAX: u64 = 4 * crate::task::VT_PER_TICK;

extern "C" { fn arch_monotonic_ns() -> u64; }

#[inline(always)]
fn now() -> u64 { unsafe { arch_monotonic_ns() } }

#[inline(always)]
fn me() -> usize { crate::ksync::me() }

/// One CPU's ready set: the queued slots (bitmap), their count, the
/// queue's monotonic minimum vruntime, and the slot running there (+1).
pub struct CpuQueue {
    queued: [u64; OCC_WORDS],
    /// Bit `w` set ⇔ `queued[w] != 0`: scans visit only non-empty words.
    summary: [u64; SUM_WORDS],
    /// Queued slots that were light when queued (`SchedSlot::yl == 1`), and their count.
    light: [u64; OCC_WORDS],
    pub nlight: u32,
    /// Queued slots with a real-time priority (`SchedSlot::rt`), and their count.
    rt: [u64; OCC_WORDS],
    pub nrt: u32,
    pub nr: u32,
    pub min_vr: u64,
    pub curr: u32,
    /// Candidates the last pick saw (sync wake pays a dropped kick when
    /// others were waiting).
    pub last_pick_cands: u32,
}

impl CpuQueue {
    const fn new() -> Self { Self { queued: [0; OCC_WORDS], summary: [0; SUM_WORDS], light: [0; OCC_WORDS], nlight: 0, rt: [0; OCC_WORDS], nrt: 0, nr: 0, min_vr: 0, curr: 0, last_pick_cands: 0 } }

    #[inline]
    pub fn is_queued(&self, idx: usize) -> bool { self.queued[idx / 64] & (1u64 << (idx % 64)) != 0 }

    /// `f` for every waiting slot.
    fn waiting(&self, mut f: impl FnMut(usize)) {
        for sx in 0..SUM_WORDS {
            let mut sw = self.summary[sx];
            while sw != 0 {
                let w = sx * 64 + sw.trailing_zeros() as usize;
                sw &= sw - 1;
                let mut bits = self.queued[w];
                while bits != 0 {
                    f(w * 64 + bits.trailing_zeros() as usize);
                    bits &= bits - 1;
                }
            }
        }
    }

    /// `f` for every waiting slot with a real-time priority.
    pub(crate) fn waiting_rt(&self, mut f: impl FnMut(usize)) {
        let mut left = self.nrt;
        for w in 0..OCC_WORDS {
            if left == 0 { break; }
            let mut bits = self.rt[w];
            while bits != 0 {
                f(w * 64 + bits.trailing_zeros() as usize);
                bits &= bits - 1;
                left = left.saturating_sub(1);
            }
        }
    }

    /// `f` for every waiting slot and the running one.
    pub(crate) fn for_each(&self, mut f: impl FnMut(usize)) {
        self.waiting(&mut f);
        if self.curr != 0 { f(self.curr as usize - 1); }
    }
}

#[repr(C, align(64))]
pub struct RqLock {
    /// cpu + 1 of the holder, 0 = free.
    owner: AtomicU32,
    q: UnsafeCell<CpuQueue>,
}

unsafe impl Sync for RqLock {}

impl RqLock {
    const fn new() -> Self { Self { owner: AtomicU32::new(0), q: UnsafeCell::new(CpuQueue::new()) } }
}

pub static RQ: [RqLock; MAX_CPUS] = [const { RqLock::new() }; MAX_CPUS];

/// Lock-free peeks (written under `RQ[c]`): queue length, the slot running
/// there (+1), the queue's monotonic minimum vruntime and its current
/// minimum (`VT`, non-monotonic: what the tick balance compares).
pub static NR_QUEUED: [crate::Pad<AtomicU32>; MAX_CPUS] = [const { crate::Pad(AtomicU32::new(0)) }; MAX_CPUS];
/// Queued tasks that are yield-light (not counted as load by the tick balance).
pub static NR_LIGHT: [crate::Pad<AtomicU32>; MAX_CPUS] = [const { crate::Pad(AtomicU32::new(0)) }; MAX_CPUS];
pub static CURR: [crate::Pad<AtomicU32>; MAX_CPUS] = [const { crate::Pad(AtomicU32::new(0)) }; MAX_CPUS];
pub static MIN_VR: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
pub static VT: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Largest queue minimum seen (monotonic): the leading edge of virtual time.
pub static GVT: AtomicU64 = AtomicU64::new(0);
/// Set by each CPU's tick: its next pick runs the balance.
pub static BALANCE_DUE: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
/// Ticks in a row that found no pick since the tick before, and the CPUs (one bit each) where that has
/// lasted `HELD_TICKS` with tasks queued: something there runs with preemption off, for example the
/// holder of a disk lock whose device does not answer. Only sections that still take the timer tick are
/// seen: a CPU that keeps interrupts masked throughout counts nothing here and is not marked.
static NO_PICK_TICKS: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
static HELD_CPUS: AtomicU64 = AtomicU64::new(0);
const HELD_TICKS: u32 = 2;
const _: () = assert!(MAX_CPUS <= 64); // HELD_CPUS has one bit per CPU
/// Tasks taken off the queue of a held CPU.
pub static HELD_PULLS: AtomicU64 = AtomicU64::new(0);
/// Picks of a task that had waited for longer than its round (`RqGuard::overdue`).
pub static OVERDUE: AtomicU64 = AtomicU64::new(0);
/// RQ locks each CPU holds (lock-order assertions).
/// (Lives in the per-CPU `ksync::IRQ_CPU` line next to the irq_save depth.)
/// Mask IRQs and count one more RQ lock held on the calling CPU (returned; the
/// CPU id is read only after the mask, so a migrating IRQ cannot make it stale).
/// The IRQ state is saved by the shared per-CPU `ksync::irq_save` depth, so the
/// drop order of RQ guards and of IRQ-saving locks taken inside them is
/// irrelevant to when IRQs come back on (an RQ lock is taken from IRQ context by
/// the wake path, so every holder masks IRQs). A guard forgotten on a parked CPU
/// (kexec exec_aarch64) leaves the depth raised and IRQs masked, which is what
/// that CPU wants.
///
/// An RQ taken IRQs-on must be dropped after any IRQ-saving lock taken inside it.
#[inline(always)]
#[track_caller]
fn rq_enter() -> (usize, usize) {
    let (f, cpu) = crate::ksync::irq_save_cpu();
    let h = &crate::ksync::IRQ_CPU[cpu].0.rq_held;
    h.store(h.load(Ordering::Relaxed).wrapping_add(1), Ordering::Relaxed);
    (cpu, f)
}

/// Undo `rq_enter` after a failed try-lock.
#[inline(always)]
#[track_caller]
fn rq_abort(cpu: usize, f: usize) {
    let h = &crate::ksync::IRQ_CPU[cpu].0.rq_held;
    h.store(h.load(Ordering::Relaxed).wrapping_sub(1), Ordering::Relaxed);
    crate::ksync::irq_restore_cpu(f, cpu);
}

pub static STEALS: AtomicU64 = AtomicU64::new(0);
pub static CNT_PULLS: AtomicU64 = AtomicU64::new(0);
pub static VT_PULLS: AtomicU64 = AtomicU64::new(0);
/// Starvation diagnostics (lane starvefix), reset on every `/proc/rqhold`
/// read: the largest credit (destination reference minus task vruntime)
/// a migration imported, how many imports exceeded 4 ticks, and the longest
/// ready-to-picked wait (ns).
pub static MIG_CREDIT_MAX: AtomicU64 = AtomicU64::new(0);
pub static MIG_CREDIT_BIG: AtomicU64 = AtomicU64::new(0);
pub static READY_WAIT_MAX_NS: AtomicU64 = AtomicU64::new(0);
/// Anti-churn (lane starvefix2): tick of the last balance pull of each slot;
/// the tick balance does not pull the same task again within `PULL_HOLD_TICKS`.
pub(crate) static LAST_PULL: mm::tasktab::TaskArray<AtomicU64, {mm::tasktab::idx::LAST_PULL}, MAX_TASKS> = mm::tasktab::TaskArray::new();
const PULL_HOLD_TICKS: u64 = 4;

pub static TRY_FAIL: AtomicU64 = AtomicU64::new(0);
/// Tasks pulled off a queue whose CPU their affinity excludes.
pub static STRAND_SETS: AtomicU64 = AtomicU64::new(0);
/// Tasks swapped between two CPUs to even out the weight of cgroups (`swap_weight`).
static WEIGHT_SWAPS: AtomicU64 = AtomicU64::new(0);
pub static STRAND_PULLS: AtomicU64 = AtomicU64::new(0);
/// Queue `c` may hold a task its affinity excludes (set by the switch-back
/// fallback under `RQ[c]`; cleared only by a scan holding `RQ[c]`).
static MISPLACED: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
/// Summary of `MISPLACED` (one relaxed load on the hot paths).
static ANY_MISPLACED: AtomicBool = AtomicBool::new(false);
/// Cmdline `sched.strandinj=1`: the switch-back fallback's try_locks fail.
pub static STRAND_INJ: AtomicBool = AtomicBool::new(false);
/// Cmdline `sched.strandpull=0`: disable the strand pulls (to show the bug).
pub static STRAND_OFF: AtomicBool = AtomicBool::new(false);

/// RQ locks the calling CPU holds.
#[inline]
pub fn held_here() -> u32 { crate::ksync::IRQ_CPU[me()].0.rq_held.load(Ordering::Relaxed) }

/// A held `RQ[c]`.
pub struct RqGuard { c: usize, t0: u64, cpu: usize, f: usize }

impl Deref for RqGuard {
    type Target = CpuQueue;
    #[inline]
    fn deref(&self) -> &CpuQueue { unsafe { &*RQ[self.c].q.get() } }
}

impl DerefMut for RqGuard {
    #[inline]
    fn deref_mut(&mut self) -> &mut CpuQueue { unsafe { &mut *RQ[self.c].q.get() } }
}

impl Drop for RqGuard {
    #[inline]
    fn drop(&mut self) {
        crate::lockwatch::row_note_hold(crate::lockwatch::row_rq(self.c), now().saturating_sub(self.t0));
        let cpu = self.cpu;
        let h = &crate::ksync::IRQ_CPU[cpu].0.rq_held;
        h.store(h.load(Ordering::Relaxed).wrapping_sub(1), Ordering::Relaxed);
        if crate::lockdep::on() { crate::lockdep::release(&RQ[self.c].owner as *const _ as usize); }
        RQ[self.c].owner.store(0, Ordering::Release);
        crate::ksync::irq_restore_cpu(self.f, cpu);
    }
}

/// Lock `RQ[c]`. Spins servicing TLB shootdowns, like the TASKS spin.
#[inline]
#[track_caller]
pub fn lock(c: usize) -> RqGuard {
    let (cpu, f) = rq_enter();
    let mine = cpu as u32 + 1;
    let l = &RQ[c];
    if crate::lockdep::on() { crate::lockdep::acquire_irqsafe(&l.owner as *const _ as usize, true); }
    if l.owner.compare_exchange(0, mine, Ordering::Acquire, Ordering::Relaxed).is_err() {
        if l.owner.load(Ordering::Relaxed) == mine {
            panic!("[SCHED] RQ{} locked twice by cpu {}", c, cpu);
        }
        crate::lockwatch::note_wait(crate::lockwatch::L_RQ);
        let w0 = now();
        loop {
            if l.owner.load(Ordering::Relaxed) == 0
                && l.owner.compare_exchange_weak(0, mine, Ordering::Acquire, Ordering::Relaxed).is_ok()
            {
                break;
            }
            mm::paging::tlb_service_pending();
            core::hint::spin_loop();
        }
        crate::lockwatch::note_wait(0);
        crate::lockwatch::row_note_spin(crate::lockwatch::row_rq(c), now().saturating_sub(w0));
    }
    RqGuard { c, t0: now(), cpu, f }
}

#[inline]
#[track_caller]
pub fn try_lock(c: usize) -> Option<RqGuard> {
    let (cpu, f) = rq_enter();
    if RQ[c].owner.compare_exchange(0, cpu as u32 + 1, Ordering::Acquire, Ordering::Relaxed).is_err() {
        rq_abort(cpu, f);
        return None;
    }
    if crate::lockdep::on() { crate::lockdep::acquire_irqsafe(&RQ[c].owner as *const _ as usize, false); }
    Some(RqGuard { c, t0: now(), cpu, f })
}

/// Lock the queue slot `idx` belongs to (`SCHED[idx].cpu`, rechecked under
/// the lock: it changes only under the old queue's lock or, for an
/// unqueued off-CPU task, under TASKS).
#[track_caller]
pub fn lock_slot(idx: usize) -> RqGuard {
    loop {
        let c = (SCHED[idx].cpu.load(Ordering::Acquire) as usize).min(MAX_CPUS - 1);
        let g = lock(c);
        if SCHED[idx].cpu.load(Ordering::Acquire) as usize == c { return g; }
    }
}

/// Every active CPU's queue, locked in index order (the tick checker).
#[track_caller]
pub fn lock_all(out: &mut [Option<RqGuard>; MAX_CPUS]) {
    for c in 0..crate::active_cpus() { out[c] = Some(lock(c)); }
}

/// An empty queue's `min_vr` floored to trail the leading edge by at most `LAG_MAX`.
#[inline]
fn floor_empty(min_vr: u64) -> u64 { min_vr.max(GVT.load(Ordering::Relaxed).saturating_sub(LAG_MAX)) }

#[inline]
fn pickable(i: usize) -> bool {
    let s = &SCHED[i];
    s.state.load(Ordering::Acquire) == slot::state_code(TaskState::Ready)
        && s.on_cpu.load(Ordering::Relaxed) == 0
        && s.q_gen.load(Ordering::Relaxed) == s.gen.load(Ordering::Relaxed)
}

/// May CPU `c` run the queued slot `i` now?
pub(crate) fn may_run(i: usize, c: usize) -> bool { pickable(i) && !filtered(i) && slot::allowed(i, c) }

/// Slot `i` has been Ready for longer than `j`.
#[inline]
fn waits_longer(i: usize, j: usize) -> bool {
    SCHED[i].ready_since.load(Ordering::Relaxed) < SCHED[j].ready_since.load(Ordering::Relaxed)
}

#[inline]
fn filtered(i: usize) -> bool {
    let s = &SCHED[i];
    crate::quiesce_filtered(s.m_tgid.load(Ordering::Relaxed), s.m_pid.load(Ordering::Relaxed))
}

impl RqGuard {
    #[inline]
    pub fn cpu(&self) -> usize { self.c }

    /// Queue slot `idx` here (no-op if it is queued already).
    pub fn insert(&mut self, idx: usize) {
        let s = &SCHED[idx];
        // Empty -> non-empty: store the GVT lift so later placements and
        // the next eevdf see it, not the stale min_vr.
        // Never lift above the inserted task itself (switch_back requeues the
        // CPU's only task with curr already cleared).
        if self.nr == 0 && self.curr == 0 {
            self.min_vr = self.min_vr.max(floor_empty(self.min_vr).min(s.vr.load(Ordering::Relaxed)));
        }
        let r = s.on_rq.load(Ordering::Relaxed);
        if r != 0 {
            if r as usize != self.c + 1 { slot::RQ_BAD.fetch_add(1, Ordering::Relaxed); }
            return;
        }
        let c = self.c;
        let q = &mut **self;
        q.queued[idx / 64] |= 1u64 << (idx % 64);
        q.summary[idx / 4096] |= 1u64 << ((idx / 64) % 64);
        q.nr += 1;
        NR_QUEUED[c].store(q.nr, Ordering::Relaxed);
        if s.yl.load(Ordering::Relaxed) == 1 {
            q.light[idx / 64] |= 1u64 << (idx % 64);
            q.nlight += 1;
            NR_LIGHT[c].store(q.nlight, Ordering::Relaxed);
        }
        if s.rt.load(Ordering::Relaxed) != 0 {
            q.rt[idx / 64] |= 1u64 << (idx % 64);
            q.nrt += 1;
            crate::rt::joins(idx);
        }
        s.cpu.store(c as u32, Ordering::Release);
        s.q_gen.store(s.gen.load(Ordering::Relaxed), Ordering::Relaxed);
        s.on_rq.store(c as u32 + 1, Ordering::Relaxed);
    }

    /// Take slot `idx` off this queue (it must be here, if anywhere).
    pub fn remove(&mut self, idx: usize) -> bool {
        let s = &SCHED[idx];
        let r = s.on_rq.load(Ordering::Relaxed);
        if r == 0 { return false; }
        if r as usize != self.c + 1 { slot::RQ_BAD.fetch_add(1, Ordering::Relaxed); return false; }
        let c = self.c;
        let q = &mut **self;
        let b = 1u64 << (idx % 64);
        if q.queued[idx / 64] & b != 0 {
            q.queued[idx / 64] &= !b;
            if q.queued[idx / 64] == 0 { q.summary[idx / 4096] &= !(1u64 << ((idx / 64) % 64)); }
            q.nr -= 1;
            NR_QUEUED[c].store(q.nr, Ordering::Relaxed);
            if q.light[idx / 64] & b != 0 {
                q.light[idx / 64] &= !b;
                q.nlight -= 1;
                NR_LIGHT[c].store(q.nlight, Ordering::Relaxed);
            }
            if q.nrt != 0 && q.rt[idx / 64] & b != 0 { q.rt[idx / 64] &= !b; q.nrt -= 1; }
        } else {
            slot::RQ_BAD.fetch_add(1, Ordering::Relaxed);
        }
        s.on_rq.store(0, Ordering::Relaxed);
        true
    }

    /// Placement floor for a task joining this queue.
    #[inline]
    pub fn place_floor(&self) -> u64 {
        if self.nr == 0 && self.curr == 0 { floor_empty(self.min_vr) } else { self.min_vr }
    }

    /// The queue's own reference for the lag of a task leaving it (never
    /// GVT-based: the task's vruntime is relative to this queue).
    #[inline]
    pub fn own_ref(&self) -> u64 { self.min_vr }

    /// Slot `idx` leaves Ready (sleep, stop) with this queue as its home.
    #[inline]
    pub fn note_leave(&self, idx: usize) { SCHED[idx].leave_ref.store(self.min_vr, Ordering::Relaxed); }

    /// The reference for the lag of a sleeper woken onto another queue; `self`
    /// is its home queue. Credit is what it had when it went to sleep (Linux
    /// saves the lag at dequeue): measured now, all that its home queue ran in
    /// the meantime would count as credit, a slice of it at every wake, and tasks
    /// that wake each other across CPUs would stay ahead of a task waiting
    /// on the destination for as long as they keep doing it. A lead does
    /// shrink while the task sleeps.
    #[inline]
    pub fn wake_ref(&self, idx: usize) -> u64 {
        let v = slot::vr(idx);
        let left = SCHED[idx].leave_ref.load(Ordering::Relaxed);
        if left > v { left } else { self.min_vr.min(v) }
    }

    /// EEVDF over this queue: the eligible candidate with the earliest
    /// virtual deadline. Drops stale entries; skips quiesce-filtered tasks
    /// (they stay queued). Advances `min_vr` (monotonic, floored) and
    /// publishes `VT`. Returns (slot, candidates).
    fn eevdf(&mut self) -> (Option<usize>, u32) {
        let c = self.c;
        let mut n = 0u32;
        let mut sum_w: u64 = 0;
        let mut sum_wv: u128 = 0;
        let mut vmin = u64::MAX;
        let mut only = 0usize;
        for sx in 0..SUM_WORDS {
        let mut sw = self.summary[sx];
        while sw != 0 {
            let w = sx * 64 + sw.trailing_zeros() as usize;
            sw &= sw - 1;
            let mut bits = self.queued[w];
            while bits != 0 {
                let i = w * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if !pickable(i) {
                    // Every way out of Ready dequeues (R4/R5), so none of
                    // these should happen: a queued slot that was freed and
                    // reused (gen), is running somewhere (a double queue),
                    // or is no longer Ready (stale).
                    let s = &SCHED[i];
                    if s.q_gen.load(Ordering::Relaxed) != s.gen.load(Ordering::Relaxed) {
                        slot::GEN_MISS.fetch_add(1, Ordering::Relaxed);
                    } else if s.on_cpu.load(Ordering::Relaxed) != 0 {
                        slot::RQ_BAD.fetch_add(1, Ordering::Relaxed);
                    } else {
                        slot::STALE.fetch_add(1, Ordering::Relaxed);
                    }
                    self.remove(i);
                    continue;
                }
                let v = slot::vr(i);
                if v < vmin { vmin = v; }
                if filtered(i) || !slot::allowed(i, c) { continue; }
                let wt = slot::weight(i) as u64;
                sum_w += wt;
                sum_wv += wt as u128 * v as u128;
                n += 1;
                only = i;
            }
        }
        }
        if self.curr != 0 {
            let v = slot::vr(self.curr as usize - 1);
            if v < vmin { vmin = v; }
        }
        if vmin != u64::MAX {
            VT[c].store(vmin, Ordering::Relaxed);
            if vmin > self.min_vr { self.min_vr = vmin; }
        }
        if vmin == u64::MAX {
            let m = floor_empty(self.min_vr);
            if m != self.min_vr { self.min_vr = m; }
        }
        MIN_VR[c].store(self.min_vr, Ordering::Relaxed);
        GVT.fetch_max(self.min_vr, Ordering::Relaxed);
        if sum_w == 0 { return (None, 0); }
        if n == 1 { return (Some(only), 1); }
        let mut best: Option<(usize, u64)> = None;
        let mut fallback: Option<(usize, u64)> = None;
        for sx in 0..SUM_WORDS {
        let mut sw = self.summary[sx];
        while sw != 0 {
            let w = sx * 64 + sw.trailing_zeros() as usize;
            sw &= sw - 1;
            let mut bits = self.queued[w];
            while bits != 0 {
                let i = w * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if filtered(i) || !slot::allowed(i, c) { continue; }
                let v = slot::vr(i);
                let d = slot::vd(i);
                let eligible = (v as u128) * (sum_w as u128) <= sum_wv;
                // Equal deadlines (tasks placed on the same floor): who waits
                // longest, not the lowest slot, which a new thread never has.
                if eligible && best.map_or(true, |(j, b)| d < b || (d == b && waits_longer(i, j))) { best = Some((i, d)); }
                if fallback.map_or(true, |(_, b)| v < b) { fallback = Some((i, v)); }
            }
        }
        }
        (best.or(fallback).map(|(i, _)| i), n)
    }

    /// A queued task that has waited for more than its round: the time in which every
    /// task here gets one slice, stretched by its weight. EEVDF alone does not
    /// bound the wait: tasks that arrive from other queues are placed on the
    /// queue's minimum, which does not move while one of them is always there, so
    /// a task a little above it never becomes the earliest.
    fn overdue(&self) -> Option<usize> {
        if self.nr < 2 { return None; }
        let t = now();
        let mut sum_w = 0u64;
        let mut worst: Option<(usize, u64)> = None;
        for sx in 0..SUM_WORDS {
        let mut sw = self.summary[sx];
        while sw != 0 {
            let w = sx * 64 + sw.trailing_zeros() as usize;
            sw &= sw - 1;
            let mut bits = self.queued[w];
            while bits != 0 {
                let i = w * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if !pickable(i) || filtered(i) || !slot::allowed(i, self.c) { continue; }
                let wt = slot::weight(i) as u64;
                sum_w += wt;
                let since = SCHED[i].ready_since.load(Ordering::Relaxed);
                if since == 0 { continue; }
                let score = t.saturating_sub(since).saturating_mul(wt);
                if worst.map_or(true, |(_, b)| score > b) { worst = Some((i, score)); }
            }
        }
        }
        const SLICE_NS: u64 = crate::task::BASE_SLICE_TICKS * slot::NS_PER_TICK;
        worst.filter(|&(_, score)| score > SLICE_NS.saturating_mul(sum_w)).map(|(i, _)| i)
    }

    /// The pickable, unfiltered queued task with the lowest vruntime.
    fn most_lagging(&self, dst: usize) -> Option<usize> { self.most_lagging_f(dst, false) }

    /// As `most_lagging`; `bal` skips tasks pulled by a tick balance within
    /// `PULL_HOLD_TICKS` (so the count and VT pulls cannot bounce a task).
    fn most_lagging_f(&self, dst: usize, bal: bool) -> Option<usize> {
        let tk = crate::ticks();
        let mut pick: Option<(usize, u64)> = None;
        for sx in 0..SUM_WORDS {
        let mut sw = self.summary[sx];
        while sw != 0 {
            let w = sx * 64 + sw.trailing_zeros() as usize;
            sw &= sw - 1;
            let mut bits = self.queued[w];
            while bits != 0 {
                let i = w * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if !pickable(i) || filtered(i) || !slot::allowed(i, dst) { continue; }
                if bal && tk.wrapping_sub(LAST_PULL[i].load(Ordering::Relaxed)) < PULL_HOLD_TICKS { continue; }
                // A balance pull moves load: a yield-light task carries none.
                if bal && self.light[w] & (1u64 << (i % 64)) != 0 { continue; }
                let v = slot::vr(i);
                if pick.map_or(true, |(_, b)| v < b) { pick = Some((i, v)); }
            }
        }
        }
        pick.map(|(i, _)| i)
    }
}

/// Re-anchor slot `idx`'s vruntime from the queue reference `src_ref` to
/// `dst_ref`, keeping its lag `v - src_ref` clamped to `[-slice, slice]` of its weight
/// (invariant: after a queue change a task leads/trails the destination's
/// reference by at most one slice, whatever the two queues' absolute
/// positions were). It gets a fresh deadline from the new position.
fn rebase(idx: usize, src_ref: u64, dst_ref: u64) {
    let s = &SCHED[idx];
    let v = s.vr.load(Ordering::Relaxed);
    // One slice of the task's own weight (a heavy task's virtual slice is
    // short, so a fixed virtual bound would be a multi-second real burst).
    let lim = crate::task::Task::slice_vt(slot::weight(idx));
    let nv = if v >= src_ref { dst_ref.saturating_add((v - src_ref).min(lim)) }
             else { dst_ref.saturating_sub((src_ref - v).min(lim)) };
    note_credit(idx, dst_ref.saturating_sub(nv));
    s.vr.store(nv, Ordering::Relaxed);
    s.vd.store(nv + crate::task::Task::slice_vt(slot::weight(idx)), Ordering::Relaxed);
}

/// Rebase for a task leaving the queue of `src_ref` for `dst`.
#[inline]
pub(crate) fn rebase_to(idx: usize, src_ref: u64, dst: &RqGuard) { rebase(idx, src_ref, dst.place_floor()); }

/// Place a sleeper woken on its home queue `q`: no credit, and a lead of at most one slice, as after
/// a move (`rebase`). More than that comes from a stretch without a switch (a tick ends every other run
/// of a task that is ahead), and with it the sleeper would wait until `overdue` picks it.
#[inline]
pub(crate) fn place_wake(idx: usize, q: &RqGuard) {
    let floor = q.place_floor();
    let most = floor.saturating_add(crate::task::Task::slice_vt(slot::weight(idx)));
    SCHED[idx].vr.fetch_min(most, Ordering::Relaxed);
    slot::place(idx, floor);
}

/// Move queued slot `idx` from `src` to `dst`, keeping its (clamped) lag
/// against `src` (`rebase`).
fn migrate(src: &mut RqGuard, dst: &mut RqGuard, idx: usize) {
    let sr = src.own_ref();
    src.remove(idx);
    rebase_to(idx, sr, dst);
    dst.insert(idx);
}

#[inline]
fn note_credit(idx: usize, c: u64) {
    MIG_CREDIT_MAX.fetch_max(c, Ordering::Relaxed);
    if c > 4 * crate::task::VT_PER_TICK * crate::task::NICE0_WEIGHT / (slot::weight(idx) as u64).max(1) { MIG_CREDIT_BIG.fetch_add(1, Ordering::Relaxed); }
}

/// Pull every task queued on a CPU its affinity excludes (stranded by the
/// switch-back fallback) that may run here. Returns true if any moved.
/// `try_lock` only; a queue we could not lock keeps its flag.
#[cold]
#[inline(never)]
fn strand_pull(g: &mut RqGuard, me: usize) -> bool {
    let n = crate::active_cpus();
    let mut moved = false;
    if STRAND_OFF.load(Ordering::Relaxed) { return false; }
    ANY_MISPLACED.store(false, Ordering::SeqCst);
    for c in 0..n {
        if !MISPLACED[c].load(Ordering::SeqCst) { continue; }
        if c == me { continue; } // our own queue: another CPU scans it
        let Some(mut v) = try_lock(c) else { TRY_FAIL.fetch_add(1, Ordering::Relaxed); continue; };
        MISPLACED[c].store(false, Ordering::SeqCst);
        let mut left = false;
        for w in 0..v.queued.len() {
            let mut bits = v.queued[w];
            while bits != 0 {
                let i = w * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if !pickable(i) { continue; }
                if slot::allowed(i, c) { continue; }
                if slot::allowed(i, me) && !filtered(i) {
                    migrate(&mut v, g, i);
                    LAST_PULL[i].store(crate::ticks(), Ordering::Relaxed);
                    STRAND_PULLS.fetch_add(1, Ordering::Relaxed);
                    moved = true;
                } else { left = true; }
            }
        }
        if left { MISPLACED[c].store(true, Ordering::SeqCst); }
    }
    if (0..n).any(|c| MISPLACED[c].load(Ordering::SeqCst)) { ANY_MISPLACED.store(true, Ordering::SeqCst); }
    moved
}

/// CPU `a` carries `diff` more weight than `b`: swap a waiting task of each so that the difference gets as small as
/// possible (`cgweight`). The number of tasks stays, so the count balance does not undo it. False if no swap helps or a
/// queue is busy, or a CPU cannot switch (`is_held`): what came there would wait for the tick that takes it away again.
pub(crate) fn swap_weight(a: usize, b: usize, diff: u64) -> bool {
    if is_held(a) || is_held(b) { return false; }
    let mut qa = lock(a);
    let Some(mut qb) = try_lock(b) else { TRY_FAIL.fetch_add(1, Ordering::Relaxed); return false };
    let tk = crate::ticks();
    let free = |i: usize, dst: usize| pickable(i) && !filtered(i) && slot::allowed(i, dst)
        && SCHED[i].yl.load(Ordering::Relaxed) != 1
        && tk.wrapping_sub(LAST_PULL[i].load(Ordering::Relaxed)) >= PULL_HOLD_TICKS;
    // A few candidates of each side are enough: equal cgroups have equal weights.
    let (mut xs, mut ys, mut nx, mut ny) = ([0usize; 16], [0usize; 16], 0, 0);
    qa.waiting(|i| if nx < xs.len() && free(i, b) { xs[nx] = i; nx += 1; });
    qb.waiting(|i| if ny < ys.len() && free(i, a) { ys[ny] = i; ny += 1; });
    let mut best: Option<(usize, usize, u64)> = None;
    for &x in &xs[..nx] {
        for &y in &ys[..ny] {
            let (wx, wy) = (slot::weight(x) as u64, slot::weight(y) as u64);
            // Afterwards the difference is |diff - 2 * (wx - wy)|; it must shrink by a quarter at least.
            if wx <= wy { continue; }
            let after = diff.abs_diff(2 * (wx - wy));
            if after * 4 <= diff * 3 && best.map_or(true, |(_, _, b)| after < b) { best = Some((x, y, after)); }
        }
    }
    let Some((x, y, _)) = best else { return false };
    migrate(&mut qa, &mut qb, x);
    migrate(&mut qb, &mut qa, y);
    for i in [x, y] { LAST_PULL[i].store(tk, Ordering::Relaxed); }
    WEIGHT_SWAPS.fetch_add(1, Ordering::Relaxed);
    true
}

/// CPU `c` cannot switch at the moment (`HELD_CPUS`): a task queued there would wait. A hint, no lock.
#[inline]
pub fn is_held(c: usize) -> bool { HELD_CPUS.load(Ordering::Relaxed) & (1 << c) != 0 }

/// Timer tick of CPU `me` with no pick since the tick before (atomics only: interrupt context).
#[cold]
pub fn tick_without_pick(me: usize) {
    let n = NO_PICK_TICKS[me].load(Ordering::Relaxed).saturating_add(1);
    NO_PICK_TICKS[me].store(n, Ordering::Relaxed);
    if n >= HELD_TICKS && NR_QUEUED[me].load(Ordering::Relaxed) != 0 && HELD_CPUS.load(Ordering::Relaxed) & (1 << me) == 0 {
        HELD_CPUS.fetch_or(1 << me, Ordering::Relaxed);
    }
}

/// Take one task off the queue of a CPU that cannot switch (`HELD_CPUS`). Its queued tasks would wait
/// until the section there ends, seconds with a stuck disk, and the tick balance does not see it: a
/// queue as long as ours is no reason to pull. One task per tick, so the CPUs share them.
#[cold]
#[inline(never)]
fn held_pull(g: &mut RqGuard, me: usize) {
    let mut held = HELD_CPUS.load(Ordering::Relaxed) & !(1 << me);
    while held != 0 {
        let c = held.trailing_zeros() as usize;
        held &= held - 1;
        if NR_QUEUED[c].load(Ordering::Relaxed) == 0 { continue; }
        let Some(mut v) = try_lock(c) else { TRY_FAIL.fetch_add(1, Ordering::Relaxed); continue; };
        if let Some(i) = v.most_lagging(me) {
            migrate(&mut v, g, i);
            LAST_PULL[i].store(crate::ticks(), Ordering::Relaxed);
            HELD_PULLS.fetch_add(1, Ordering::Relaxed);
            return;
        }
    }
}

/// 1 if CPU `c` is running a task that is not yield-light, else 0.
#[inline]
fn curr_heavy(c: usize) -> u32 {
    let k = CURR[c].load(Ordering::Relaxed);
    (k != 0 && SCHED[k as usize - 1].yl.load(Ordering::Relaxed) != 1) as u32
}

/// Tick balance (once per tick per CPU, at its first pick after the tick):
/// - count: some CPU's load (queued + running) is ≥ 2 above our queue
///   length (our previous task is already requeued) → take its most
///   lagging task;
/// - virtual time (only from a queue strictly more loaded than ours; levels
///   of equally loaded queues are per-queue references and never converge):
///   some queue's current minimum vruntime trails ours by
///   more than `VT_PULL_THRESH` → its tasks are getting less CPU than ours:
///   take its most lagging task, which then catches up here;
/// - held: a CPU that cannot switch for two ticks and more (`HELD_CPUS`) gives
///   its queued tasks away, whatever the queue lengths.
fn tick_balance(g: &mut RqGuard, me: usize) {
    let n = crate::active_cpus();
    if n <= 1 { return; }
    if ANY_MISPLACED.load(Ordering::Relaxed) { strand_pull(g, me); }
    if HELD_CPUS.load(Ordering::Relaxed) & !(1 << me) != 0 { held_pull(g, me); }
    // Load counts tasks that use CPU: yield-light ones (a `sched_yield` spinner
    // runs for microseconds) are left out, else a queue of one compute task plus
    // a few yielders looks as loaded as one of three compute tasks and the
    // spinners behind it get a CPU each at the others' expense.
    let my_nr = g.nr - g.nlight;
    let my_load = my_nr + curr_heavy(me);
    let my_vt = match g.most_lagging(me) { Some(i) => slot::vr(i), None => return };
    let mut cnt: Option<(usize, u32)> = None;
    let mut lag: Option<(usize, u64)> = None;
    for c in 0..n {
        if c == me { continue; }
        let nr = NR_QUEUED[c].load(Ordering::Relaxed).saturating_sub(NR_LIGHT[c].load(Ordering::Relaxed));
        if nr == 0 { continue; }
        let load = nr + curr_heavy(c);
        if load >= my_nr + 2 && cnt.map_or(true, |(_, b)| load > b) { cnt = Some((c, load)); }
        let vt = VT[c].load(Ordering::Relaxed);
        if load > my_load && my_vt > vt.saturating_add(VT_PULL_THRESH) && lag.map_or(true, |(_, b)| my_vt - vt > b) {
            lag = Some((c, my_vt - vt));
        }
    }
    if let Some((c, _)) = cnt {
        match try_lock(c) {
            Some(mut v) => if let Some(i) = v.most_lagging_f(me, true) {
                migrate(&mut v, g, i);
                LAST_PULL[i].store(crate::ticks(), Ordering::Relaxed);
                CNT_PULLS.fetch_add(1, Ordering::Relaxed);
                return;
            },
            None => { TRY_FAIL.fetch_add(1, Ordering::Relaxed); }
        }
    }
    if let Some((c, _)) = lag {
        match try_lock(c) {
            Some(mut v) => if let Some(i) = v.most_lagging_f(me, true) {
                if my_vt > slot::vr(i).saturating_add(VT_PULL_THRESH) {
                    migrate(&mut v, g, i);
                    LAST_PULL[i].store(crate::ticks(), Ordering::Relaxed);
                    VT_PULLS.fetch_add(1, Ordering::Relaxed);
                }
            },
            None => { TRY_FAIL.fetch_add(1, Ordering::Relaxed); }
        }
    }
}

/// New-idle steal: our queue has nothing to run; take the most lagging
/// task of the busiest queue (then any other). `try_lock` only — a few
/// rounds while some queue has work, so a briefly held victim lock does
/// not send this CPU idle.
fn newidle_steal(g: &mut RqGuard, me: usize) -> bool {
    let n = crate::active_cpus();
    if ANY_MISPLACED.load(Ordering::Relaxed) && strand_pull(g, me) { return true; }
    for _round in 0..8 {
        let mut any = false;
        let mut order = [0u8; MAX_CPUS];
        let mut k = 0usize;
        // Busiest first, then the rest in index order.
        let mut best: Option<(usize, u32)> = None;
        for c in 0..n {
            if c == me { continue; }
            let nr = NR_QUEUED[c].load(Ordering::Relaxed);
            if nr == 0 { continue; }
            any = true;
            if best.map_or(true, |(_, b)| nr > b) { best = Some((c, nr)); }
        }
        if !any { return false; }
        if let Some((b, _)) = best { order[k] = b as u8; k += 1; }
        for c in 0..n {
            if c == me || Some(c) == best.map(|x| x.0) || NR_QUEUED[c].load(Ordering::Relaxed) == 0 { continue; }
            order[k] = c as u8; k += 1;
        }
        for j in 0..k {
            let c = order[j] as usize;
            match try_lock(c) {
                Some(mut v) => if let Some(i) = v.most_lagging(me) {
                    migrate(&mut v, g, i);
                    STEALS.fetch_add(1, Ordering::Relaxed);
                    return true;
                },
                None => { TRY_FAIL.fetch_add(1, Ordering::Relaxed); }
            }
        }
        for _ in 0..64 { core::hint::spin_loop(); }
    }
    false
}

/// Pick the next task for CPU `me` and take it off the queue (the caller
/// claims it). Order: the tick balance if a tick passed, a real-time task (`rt`), a task that has
/// waited too long (`overdue`), EEVDF over our
/// queue, else a new-idle steal.
pub fn pick_next(g: &mut RqGuard, me: usize) -> Option<usize> {
    let t0 = crate::lockwatch::pick_clock();
    let mut overdue = None;
    if BALANCE_DUE[me].load(Ordering::Relaxed) {
        BALANCE_DUE[me].store(false, Ordering::Relaxed);
        // Written by this CPU only; the shared mask is touched just when our bit is set.
        if NO_PICK_TICKS[me].load(Ordering::Relaxed) != 0 {
            NO_PICK_TICKS[me].store(0, Ordering::Relaxed);
            if HELD_CPUS.load(Ordering::Relaxed) & (1 << me) != 0 { HELD_CPUS.fetch_and(!(1 << me), Ordering::Relaxed); }
        }
        tick_balance(g, me);
        overdue = g.overdue();
    }
    let rt = if g.nrt != 0 { crate::rt::pick(g, me) } else { None };
    let (pick0, n) = if rt.is_some() { (rt, g.nr) } else { g.eevdf() };
    let mut pick = pick0;
    if overdue.is_some() && rt.is_none() { pick = overdue; OVERDUE.fetch_add(1, Ordering::Relaxed); }
    g.last_pick_cands = n;
    if pick.is_none() && newidle_steal(g, me) {
        pick = g.eevdf().0;
    }
    if let Some(i) = pick {
        let rs = SCHED[i].ready_since.load(Ordering::Relaxed);
        if rs != 0 { READY_WAIT_MAX_NS.fetch_max(now().saturating_sub(rs), Ordering::Relaxed); }
        g.remove(i);
        g.curr = i as u32 + 1;
        CURR[me].store(i as u32 + 1, Ordering::Relaxed);
    }
    crate::lockwatch::note_pick(false, n, crate::lockwatch::pick_clock().wrapping_sub(t0));
    pick
}

/// Cold path of `switch_back`: the task's affinity excludes this CPU.
#[cold]
#[inline(never)]
fn switch_back_foreign(g: &mut RqGuard, me: usize, idx: usize) {
    // Affinity excludes this CPU: hand the task to an allowed one
    // (try_lock only). Failing that it stays queued here, unpicked by
    // us, and the allowed CPUs steal it (they are kicked).
    let n = crate::active_cpus();
    for c in 0..n {
        if c == me || !slot::allowed(idx, c) { continue; }
        if STRAND_INJ.load(Ordering::Relaxed) { continue; }
        if let Some(mut d) = try_lock(c) {
            rebase_to(idx, g.own_ref(), &d);
            d.insert(idx);
            drop(d);
            if crate::cpu_is_idle(c) { crate::trigger_preempt(c); }
            return;
        }
    }
    STRAND_SETS.fetch_add(1, Ordering::Relaxed);
    MISPLACED[me].store(true, Ordering::SeqCst);
    ANY_MISPLACED.store(true, Ordering::SeqCst);
    g.insert(idx);
    for c in 0..n { if c != me && slot::allowed(idx, c) && crate::cpu_is_idle(c) { crate::trigger_preempt(c); } }
    return;
}

/// Switch-back of slot `idx` on CPU `me` (after its run guard is
/// released): no longer current here; queued here if `requeue` (it is
/// Ready), waiting since `now_ns` (the hung-ready watchdog's clock: a
/// running task stays Ready, so no state transition restarts it).
#[inline]
pub fn switch_back(g: &mut RqGuard, me: usize, idx: usize, requeue: bool, now_ns: u64) {
    if g.curr == idx as u32 + 1 {
        g.curr = 0;
        CURR[me].store(0, Ordering::Relaxed);
    }
    if requeue {
        SCHED[idx].ready_since.store(now_ns, Ordering::Relaxed);
        if SCHED[idx].rt.load(Ordering::Relaxed) != 0 { crate::rt::preempted(idx, BALANCE_DUE[me].load(Ordering::Relaxed)); }
        if !slot::allowed(idx, me) {
            switch_back_foreign(g, me, idx);
            return;
        }
        g.insert(idx);
    } else {
        g.note_leave(idx);
    }
}

/// Kick every idle CPU whose queue holds work (after a quiesce ends: its
/// filtered tasks stayed queued while their CPUs went idle).
pub fn kick_idle_with_work() {
    for c in 0..crate::active_cpus() {
        if NR_QUEUED[c].load(Ordering::Relaxed) != 0 && crate::cpu_is_idle(c) {
            crate::trigger_preempt(c);
        }
    }
}

/// Some CPU that is busy (or is the caller's) has queued work another CPU
/// could steal.
pub fn stealable_work(me: usize) -> bool {
    if ANY_MISPLACED.load(Ordering::Relaxed) { return true; }
    (0..crate::active_cpus()).any(|c| NR_QUEUED[c].load(Ordering::Relaxed) != 0
        && (c == me || !crate::cpu_is_idle(c)))
}

/// The only queued task is one on the queue of `me`, and `me` is idle: it runs the task itself when it leaves the interrupt.
/// A snapshot, as in `stealable_work`: a wrong answer costs the task a wait until the next steal or tick.
pub fn only_mine_waits(me: usize) -> bool {
    !ANY_MISPLACED.load(Ordering::Relaxed) && crate::cpu_is_idle(me)
        && (0..crate::active_cpus()).all(|c| NR_QUEUED[c].load(Ordering::Relaxed) == (c == me) as u32)
}

pub fn fmt_stats(f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    let l = |c: &AtomicU64| c.load(Ordering::Relaxed);
    write!(f, " weight_swaps {}", l(&WEIGHT_SWAPS))?;
    crate::rt::fmt_stats(f)?;
    write!(f, " steals {} cnt_pulls {} vt_pulls {} try_fail {} strand_pulls {} strand_sets {} any_misplaced {} held_pulls {} overdue {}",
        l(&STEALS), l(&CNT_PULLS), l(&VT_PULLS), l(&TRY_FAIL), l(&STRAND_PULLS), l(&STRAND_SETS), ANY_MISPLACED.load(Ordering::Relaxed) as u8, l(&HELD_PULLS), l(&OVERDUE))?;
    write!(f, "\n# cq gvt {} credit_max {} credit_big {} ready_wait_max_ms {}", GVT.load(Ordering::Relaxed),
        MIG_CREDIT_MAX.swap(0, Ordering::Relaxed), MIG_CREDIT_BIG.swap(0, Ordering::Relaxed),
        READY_WAIT_MAX_NS.swap(0, Ordering::Relaxed) / 1_000_000)?;
    for c in 0..crate::active_cpus().min(8) {
        write!(f, " cpu{}:nr={},vt={},min={}", c, NR_QUEUED[c].load(Ordering::Relaxed),
            VT[c].load(Ordering::Relaxed), MIN_VR[c].load(Ordering::Relaxed))?;
    }
    Ok(())
}
