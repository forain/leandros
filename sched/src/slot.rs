//! Lane percpu: `SchedSlot`, the scheduling state of every task slot, kept
//! OUTSIDE the boxed `Task` in a static side array.
//!
//! Why outside: pick, dispatch and the switch-back fast path run under the
//! per-CPU run-queue lock `RQ[c]` (`cpuq.rs`), not under RUN_QUEUE (TASKS),
//! so they must not form a `&mut Task` while another CPU holds TASKS and may
//! hold one too (aliasing UB across lock domains). Everything they need
//! lives here as atomics.
//!
//! Ownership (who may write what; reads are lock-free unless noted):
//! - `state`: mirror of `Task::state` (`TaskState as u8 + 1`, 0 = empty
//!   slot). Only `Task::set_state` writes it (see `note_state`): a wake
//!   (→ Ready) under TASKS; any other transition by the task's OWNER (the
//!   CPU holding its run guard: the task itself, or its switch-back) under
//!   TASKS; by anyone else under TASKS + `RQ[cpu]` (rule R4).
//!   `TaskState::Running` is never stored any more: "running" is
//!   `on_cpu != 0`, and a running task is `Ready` (or whatever it set
//!   itself to before switching out).
//! - `on_cpu`: the RUN GUARD, `cpu + 1` while dispatched, 0 otherwise.
//!   Claimed (CAS 0 → cpu+1, failure panics: double run) at dispatch and
//!   released at switch-back, both under `RQ[cpu]`.
//! - `cpu`, `on_rq`, `q_gen`, `vr`, `vd`: under `RQ[cpu]` (`cpu` of an
//!   unqueued, off-CPU task is also changed by wake placement, which holds
//!   TASKS and the target queue).
//! - `weight`: `Task::weight` for the queues, scaled by the cgroup's share
//!   (`cgweight`; usually not at all); written under `RQ[cpu]` or before the
//!   task is inserted. `w_base` is the unscaled one.
//! - `sb_slow`: "the switch-back must take TASKS" (stop_pending,
//!   group_killed, or a non-owner moved the task out of Ready while it ran);
//!   set under TASKS, cleared by the slow switch-back under TASKS.
//! - `cpu_ns`, `sys_ns`, `sc_*`: written by the run-guard owner only.
//! - `gen`: bumped every time the slot is freed (under TASKS + `RQ[cpu]`).
//!   Queue entries carry the gen they saw (`q_gen`); a mismatch is a
//!   use-after-reap (`gen_miss`). Freed tasks are also poisoned
//!   (`Task::magic`).
//! - The dispatch mirror (`m_*`): every value the dispatch reads from the
//!   task, re-published by `publish` next to every write of its source field
//!   (write-site table in the lane notes). Published only for the running
//!   task itself or for a task that cannot be dispatched (a Zombie), so a
//!   dispatch never sees a half-written mirror. The tick checker compares
//!   it with the task (`mirror_miss`, must stay 0).
//!
//! All counters are printed by `fmt_stats` into `/proc/rqhold`.

use core::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use crate::runqueue::MAX_TASKS;
use crate::task::{Task, TaskState};

/// The dispatch in flight: `monotonic_ns()` at its start (0 = not on a CPU),
/// the CPU's cumulative steal ns then, and the CPU. Written by the run-guard
/// owner; `thread_cpu_ns` reads them (with `cpu_ns`, seqlock style) to include
/// the running stretch, as CLOCK_THREAD_CPUTIME_ID does. `hw` is the largest
/// value `thread_cpu_ns` has returned for the slot (a reader can see a stale
/// steal figure and compute a smaller one; the clock must not go backwards).
#[repr(C, align(64))]
pub struct RunAcct {
    pub run_t0: AtomicU64,
    pub run_steal0: AtomicU64,
    pub run_cpu: AtomicU32,
    pub hw: AtomicU64,
}

#[repr(C, align(64))]
pub struct SchedSlot {
    // ── line 1: queue / pick state ──
    pub state: AtomicU8,
    pub sb_slow: AtomicU8,
    /// Yield class for the balancer: 0 normal, 1 light (its last dispatch ended in
    /// `sched_yield` within `YL_MAX_RUN_NS`: a yield-spinner uses almost no CPU, so the tick balance does not
    /// count it as load), 2 = a `sched_yield` is in progress (becomes 1 at switch-out).
    /// Written only by the running task / its switch-out, never while queued.
    pub yl: AtomicU8,
    /// Real-time priority, 0 = the fair class (`rt`). Written under `RQ[cpu]` while the task is not queued.
    pub rt: AtomicU8,
    pub on_cpu: AtomicU32,
    /// Home CPU: whose queue the task is on / joins when it becomes Ready.
    pub cpu: AtomicU32,
    /// `cpu + 1` of the CpuQueue holding the task, 0 = none.
    pub on_rq: AtomicU32,
    pub gen: AtomicU32,
    /// `gen` when the slot was queued.
    pub q_gen: AtomicU32,
    pub weight: AtomicU32,
    pub m_pid: AtomicU32,
    pub m_tgid: AtomicU32,
    /// Active pid namespace id (fits the padding before `vr`).
    pub m_pidns: AtomicU32,
    /// EEVDF virtual runtime / deadline (NICE0 tick units, see task.rs).
    pub vr: AtomicU64,
    pub vd: AtomicU64,
    /// The home queue's reference (`min_vr`) when the task last left Ready: its
    /// credit on another queue at the next wake is measured against this one
    /// (`RqGuard::wake_ref`), so sleeping earns none.
    pub leave_ref: AtomicU64,
    // ── line 2: dispatch mirror ──
    pub m_ctx: AtomicUsize,
    pub m_kst: AtomicUsize,
    pub m_pt: AtomicUsize,
    pub m_as: AtomicUsize,
    pub m_sighint: AtomicUsize,
    pub m_seccomp: AtomicUsize,
    pub m_rseq_addr: AtomicUsize,
    pub m_rseq_sig: AtomicU32,
    pub m_reply: AtomicU32,
    // ── line 3: accounting ──
    pub ready_since: AtomicU64,
    /// Nanoseconds on a CPU (see the old `Task::cpu_ns`), and the part
    /// spent in system calls.
    pub cpu_ns: AtomicU64,
    pub sys_ns: AtomicU64,
    /// The syscall the task was switched out in and its on-CPU ns so far.
    pub sc_ns: AtomicU64,
    /// `monotonic_ns()` at that syscall's entry (lane procfix `sc_saved_t0`).
    pub sc_t0: AtomicU64,
    pub sc_nr: AtomicU32,
    /// `Task::cgroup`. The one mirrored field that also changes while the task runs (a move, under TASKS): the
    /// dispatch in flight stays charged to the cgroup it began in.
    pub m_cg: AtomicU16,
    /// The task waits for the next period of its cgroup's `cpu.max` (`cgcpu::throttle`; written by the task).
    pub thr: AtomicU8,
    /// `cpu_ns` and `sys_ns` when the task joined its cgroup: that part was charged to the cgroup it left
    /// (`cg_time`). Written under TASKS.
    pub cg_cpu0: AtomicU64,
    pub cg_sys0: AtomicU64,
    /// When the hung-ready watchdog last reported the task (`scan_check`).
    pub hung_said: AtomicU64,
    /// Dispatch-in-flight state, on its own cache line (see `RunAcct`).
    pub run: RunAcct,
    // ── line 4: per-thread rusage (lane procfs) ──
    /// Voluntary / involuntary context switches: switch-backs that found the
    /// task Blocked or Stopped / still Ready (`ru_nvcsw`, `ru_nivcsw`).
    pub nvcsw: AtomicU64,
    pub nivcsw: AtomicU64,
    /// This thread's page faults without / with device I/O (`task/<tid>/stat`
    /// minflt/majflt, `RUSAGE_THREAD`); the process totals stay on the
    /// address space.
    pub minflt: AtomicU64,
    pub majflt: AtomicU64,
    /// The task runs on another process's address space (vfork child before
    /// exec): its faults are its own, not the lender's `min_flt`/`maj_flt`.
    pub mm_borrowed: core::sync::atomic::AtomicBool,
    /// A `ksync` wait list names a node on this task's kernel stack (`ksync::NodeOnStack`). Written by the task alone.
    pub wait_node: core::sync::atomic::AtomicBool,
    /// `Task::weight`; `weight` is this one scaled by the task's cgroup (`cgweight`), usually the same. Written under
    /// `RQ[cpu]`.
    pub w_base: AtomicU32,
    /// Sleeping locks the task holds or is queued for, and its `must_finish_begin` sections (`ksync::klocks_held`).
    pub klocks: AtomicU32,
    /// Of `klocks`, the sections that nobody waits for (`ksync::must_finish_alone_begin`).
    pub klocks_alone: AtomicU32,
    /// The task is in the part of a page fault that may sleep with something in hand (`killunwind::FaultMark`). Written by the
    /// task alone.
    pub in_fault: core::sync::atomic::AtomicBool,
    /// Sleeps of the task that returned at once since its group began to end, `u8::MAX` once it has been told of the kill
    /// (`RunQueue::end_wait_if_dying`). Under TASKS.
    pub kill_seen: AtomicU8,
    /// `wake_group` has woken the task for the end of its group. Under TASKS.
    pub kill_woken: core::sync::atomic::AtomicBool,
    /// Block-device reads this thread issued (`note_block_read`): what tells
    /// a major fault from a page-cache hit.
    pub io_rd: AtomicU64,
    /// The cgroup whose memory limit refused this thread a page (`mm::memcg`), until the fault has dealt with it; 0 = none.
    pub mem_refused: AtomicU32,
    /// sched_setaffinity mask mirror (CPU i = bit i; 0 = every CPU).
    pub aff: AtomicU64,
    /// Order among real-time tasks of one priority; 0 = gets one when it is queued (`rt::joins`).
    pub rt_seq: AtomicU64,
    /// SCHED_RR: ticks left of its turn; 0 for the others.
    pub rr: AtomicU8,
    /// The thread's epoll snapshot (lane percpu2; was `Task::ep_cache`
    /// under TASKS: ~11k TASKS holds/s during video playback). OWNER-ONLY:
    /// read and written only by the task itself while it holds the run
    /// guard (`ep_cache_swap`, IRQs masked), and moved out by `on_remove`,
    /// which runs only after the guard was released (AcqRel CAS in
    /// `release`, Acquire load in `on_remove`), so the two never overlap.
    ep_cache: core::cell::UnsafeCell<Option<alloc::boxed::Box<dyn core::any::Any + Send>>>,
    /// What the running call must give back (`crate::task_kept_swap`). Owner-only and moved out like `ep_cache`.
    kept: core::cell::UnsafeCell<Option<crate::TaskKept>>,
    /// The task has a Landlock domain (`Task::landlock`). Set with the slot and by the task alone.
    pub land: core::sync::atomic::AtomicBool,
    /// The task's `landlock::Watch`, on its kernel stack; 0: none. Written and read by the task alone.
    pub land_watch: AtomicUsize,
    /// What the VFS wants to know again when the open it handed to a file system asks back (`crate::open_note_swap`); 0: nothing.
    /// Written and read by the task alone.
    pub open_note: AtomicUsize,
    /// Listener wake mailbox (lane percpu4): the wakes a parked epoll/poll
    /// listener had received when it was made Ready, moved out of
    /// `Task::listen.ring` by `Task::set_state` (Blocked -> Ready of a
    /// listener park, under TASKS) so the woken owner reads them without a
    /// TASKS hold (`poll_listen_woken`). `lm_full` (Release by the writer,
    /// Acquire by the owner) guards `lm`. One writer per park: only the
    /// Blocked -> Ready transition writes, and the owner cannot park again
    /// before it has read; `listen_park` clears it under TASKS while the
    /// owner runs, so a mailbox is never carried across parks. Plain data
    /// (no allocation): an exiting thread leaves nothing to free, and
    /// `on_insert` clears it for the slot's next task.
    lm_full: AtomicU8,
    lm: core::cell::UnsafeCell<(u32, crate::WakeRing)>,
}

// SAFETY: every field but `ep_cache`, `kept` and `lm` is atomic; `ep_cache` and `kept` are
// owner-only (see its doc), so no two CPUs ever access it at the same time;
// `lm` is published through `lm_full` (see its doc).
unsafe impl Sync for SchedSlot {}

impl SchedSlot {
}

/// All zero: lands in .bss (`on_insert` sets the non-zero defaults).
const _: () = assert!(core::mem::offset_of!(SchedSlot, nvcsw) % 64 == 0);

/// Per-slot scheduler state, in the task-table window (`mm::tasktab`); grows with the slots in use.
pub static SCHED: mm::tasktab::TaskArray<SchedSlot, {mm::tasktab::idx::SCHED}, MAX_TASKS> = mm::tasktab::TaskArray::new();

/// `Task::slot` of a task not (yet) in the table.
pub const NO_SLOT: u16 = u16::MAX;
/// `Task::magic` of a live task; `TASK_POISON` once its box is dropped.
pub const TASK_MAGIC: u32 = 0x5441_534B; // "TASK"
pub const TASK_POISON: u32 = 0xDEAD_7A5C;

pub static MIRROR_MISS: AtomicU64 = AtomicU64::new(0);
pub static MIRROR_MISS_FIELD: AtomicU32 = AtomicU32::new(0);
pub static STATE_MISS: AtomicU64 = AtomicU64::new(0);
pub static HUNG_READY: AtomicU64 = AtomicU64::new(0);
pub static HUNG_READY_PID: AtomicU32 = AtomicU32::new(0);
pub static DISPATCHES: AtomicU64 = AtomicU64::new(0);
/// Switch-backs that took the fast path (RQ[me] only) / the slow one (TASKS).
pub static SB_FAST: AtomicU64 = AtomicU64::new(0);
pub static SB_SLOW: AtomicU64 = AtomicU64::new(0);
/// Non-owner transitions out of Ready that dequeued / flagged a running task.
pub static R4_DEQ: AtomicU64 = AtomicU64::new(0);
pub static R4_RUNNING: AtomicU64 = AtomicU64::new(0);
static R4_LAST: AtomicUsize = AtomicUsize::new(0);
static R4_LAST_ST: AtomicU32 = AtomicU32::new(0);

#[inline]
pub fn state_code(s: TaskState) -> u8 { s as u8 + 1 }

#[inline]
pub fn slot(idx: usize) -> &'static SchedSlot { &SCHED[idx] }

#[inline]
fn my_cpu() -> u32 { unsafe { crate::cpu_id() as u32 } }

/// Slot `idx` is claimed by the calling CPU: the caller is the task itself
/// (in a syscall, fault or kernel wait) or its switch-back on this CPU.
#[inline]
pub(crate) fn owned_here(idx: usize) -> bool {
    SCHED[idx].on_cpu.load(Ordering::Relaxed) == my_cpu() + 1
}

/// `on_cpu` as an option (None = off-CPU).
#[inline]
pub fn on_cpu(idx: usize) -> Option<usize> {
    match SCHED[idx].on_cpu.load(Ordering::Acquire) { 0 => None, c => Some(c as usize - 1) }
}

#[inline]
pub(crate) fn state_of(idx: usize) -> u8 { SCHED[idx].state.load(Ordering::Acquire) }

/// Mirror a `Task::state` change (called by `Task::set_state` only, after
/// the task's own field is written).
///
/// - → Ready from anything but Ready: the wake owes the task a queue
///   placement (`WOKEN`, drained by `RunQueue::flush_woken` — at the latest
///   when the TASKS guard is released). Not for the owner: the switch-back
///   queues it.
/// - → anything else by a non-owner (R4): under `RQ[cpu]`, so a pick cannot
///   dispatch it in between and the switch-back fast path sees the state:
///   an off-CPU task is dequeued (it can never be dispatched again until a
///   TASKS holder makes it Ready), a running one gets `sb_slow`.
#[track_caller]
pub(crate) fn note_state(idx: u16, old: TaskState, new: TaskState) {
    if idx == NO_SLOT { return; }
    let i = idx as usize;
    let s = &SCHED[i];
    if new == TaskState::Ready {
        s.state.store(state_code(new), Ordering::Release);
        if old != TaskState::Ready {
            s.ready_since.store(crate::monotonic_ns(), Ordering::Relaxed);
            if !owned_here(i) { mark_woken(i); }
        }
        return;
    }
    if owned_here(i) {
        s.state.store(state_code(new), Ordering::Release);
        return;
    }
    if crate::cpuq::held_here() != 0 {
        panic!("[SCHED] slot {} -> {:?} by a non-owner holding an RQ lock", i, new);
    }
    let mut g = crate::cpuq::lock_slot(i);
    s.state.store(state_code(new), Ordering::Release);
    if s.on_cpu.load(Ordering::Acquire) != 0 {
        s.sb_slow.store(1, Ordering::Relaxed);
        R4_RUNNING.fetch_add(1, Ordering::Relaxed);
        R4_LAST.store(core::panic::Location::caller() as *const _ as usize, Ordering::Relaxed);
        R4_LAST_ST.store(((old as u32) << 8) | new as u32, Ordering::Relaxed);
    } else if s.on_rq.load(Ordering::Relaxed) != 0 {
        g.remove(i);
        g.note_leave(i);
        R4_DEQ.fetch_add(1, Ordering::Relaxed);
    }
    drop(g);
}

/// The caller holds `RQ[cpu]` of `idx` (see `RunQueue::try_park`): store
/// the state without the R4 dance (the caller dequeues).
pub(crate) fn note_state_held(idx: u16, new: TaskState) {
    if idx == NO_SLOT { return; }
    SCHED[idx as usize].state.store(state_code(new), Ordering::Release);
}

/// The switch-back must take TASKS (see `sb_slow`).
#[inline]
pub(crate) fn mark_sb_slow(idx: u16) {
    if idx != NO_SLOT { SCHED[idx as usize].sb_slow.store(1, Ordering::Relaxed); }
}

// ── Wakes awaiting queue placement ──────────────────────────────────────────

const WOKEN_WORDS: usize = MAX_TASKS / 64;
/// Bit `i`: slot `i` was made Ready and is not yet placed on a CpuQueue.
/// Written and drained under RUN_QUEUE only (atomics because `Task::set_state`
/// reaches it through `&mut Task`, without the `RunQueue`).
static WOKEN: [AtomicU64; WOKEN_WORDS] = [const { AtomicU64::new(0) }; WOKEN_WORDS];
/// Which `WOKEN` words may hold a bit (bit `w % 64` of word `w / 64`), see `drain_woken`.
static WOKEN_SUM: [AtomicU64; WOKEN_WORDS / 64] = [const { AtomicU64::new(0) }; WOKEN_WORDS / 64];
static WOKEN_ANY: AtomicU32 = AtomicU32::new(0);

#[inline]
pub(crate) fn mark_woken(i: usize) {
    WOKEN[i / 64].fetch_or(1u64 << (i % 64), Ordering::Relaxed);
    WOKEN_SUM[i / 4096].fetch_or(1u64 << ((i / 64) % 64), Ordering::Relaxed);
    WOKEN_ANY.store(1, Ordering::Relaxed);
}

#[inline]
pub(crate) fn woken_any() -> bool { WOKEN_ANY.load(Ordering::Relaxed) != 0 }

/// Take every pending wake (call under RUN_QUEUE): `f(slot)` for each.
#[inline]
pub(crate) fn drain_woken(mut f: impl FnMut(usize)) {
    if WOKEN_ANY.load(Ordering::Relaxed) == 0 { return; }
    WOKEN_ANY.store(0, Ordering::Relaxed);
    // Summary words (lane ctxsw): visit only the WOKEN words marked since the
    // last drain, not all 512. A mark sets WOKEN then WOKEN_SUM, so a bit
    // either is seen now or leaves its summary bit for the next drain.
    for sw in 0..WOKEN_WORDS / 64 {
        let mut sm = WOKEN_SUM[sw].swap(0, Ordering::Relaxed);
        while sm != 0 {
            let w = sw * 64 + sm.trailing_zeros() as usize;
            sm &= sm - 1;
            if WOKEN[w].load(Ordering::Relaxed) == 0 { continue; }
            let mut bits = WOKEN[w].swap(0, Ordering::Relaxed);
            while bits != 0 {
                let b = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                f(w * 64 + b);
            }
        }
    }
}

/// Put a drained wake back (the drain's batch was full).
#[inline]
pub(crate) fn requeue_woken(i: usize) { mark_woken(i); }

/// Is a wake of slot `i` pending placement?
#[inline]
pub(crate) fn woken_pending(i: usize) -> bool {
    WOKEN[i / 64].load(Ordering::Relaxed) & (1u64 << (i % 64)) != 0
}

/// Forget a pending wake of a slot being freed.
#[inline]
pub(crate) fn clear_woken(i: usize) {
    WOKEN[i / 64].fetch_and(!(1u64 << (i % 64)), Ordering::Relaxed);
}

// Queue counters (see `cpuq.rs` and `RunQueue::check_all`).
pub static RQMISS: AtomicU64 = AtomicU64::new(0);
pub static RQMISS_PID: AtomicU32 = AtomicU32::new(0);
pub static WOKEN_LATE: AtomicU64 = AtomicU64::new(0);
pub static RQ_BAD: AtomicU64 = AtomicU64::new(0);
pub static STALE: AtomicU64 = AtomicU64::new(0);
pub static GEN_MISS: AtomicU64 = AtomicU64::new(0);

// ── EEVDF entity (caller holds RQ[cpu], or the task is unqueued and off-CPU
//    under TASKS) ─────────────────────────────────────────────────────────

/// Nanoseconds per 100 Hz tick: vruntime is charged `VT_PER_TICK` per tick
/// of real CPU time (nice 0), measured in ns.
pub(crate) const NS_PER_TICK: u64 = 10_000_000;

#[inline]
pub(crate) fn vr(idx: usize) -> u64 { SCHED[idx].vr.load(Ordering::Relaxed) }
#[inline]
pub(crate) fn vd(idx: usize) -> u64 { SCHED[idx].vd.load(Ordering::Relaxed) }
#[inline]
pub(crate) fn weight(idx: usize) -> u32 { SCHED[idx].weight.load(Ordering::Relaxed).max(1) }

/// Clamp `vruntime` up to `min_vr` (lag limiting) and grant a fresh deadline.
#[inline]
pub(crate) fn place(idx: usize, min_vr: u64) {
    let s = &SCHED[idx];
    let v = s.vr.load(Ordering::Relaxed).max(min_vr);
    s.vr.store(v, Ordering::Relaxed);
    s.vd.store(v + Task::slice_vt(weight(idx)), Ordering::Relaxed);
}

/// Give slot `idx` the queue weight `w`: what is left of its slice stays the same in real time.
/// The caller holds `RQ[cpu]`.
pub(crate) fn reweigh(idx: usize, w: u32) {
    let s = &SCHED[idx];
    let old = weight(idx);
    if old == w { return; }
    let v = s.vr.load(Ordering::Relaxed);
    let left = s.vd.load(Ordering::Relaxed).saturating_sub(v);
    s.vd.store(v.saturating_add((left as u128 * old as u128 / w.max(1) as u128) as u64), Ordering::Relaxed);
    s.weight.store(w.max(1), Ordering::Relaxed);
}

/// Charge a dispatch that ran `run_ns`. A minimum of one unit (~10 µs) per
/// dispatch (see `VT_PER_TICK`). Charged in ns, not ticks (lane percpu):
/// with per-CPU queues the virtual time is compared ACROSS CPUs by the tick
/// balance, so it must follow real CPU time, and a tick-granular charge
/// billed a dispatch that started mid-tick a whole tick or nothing.
#[inline]
pub(crate) fn charge(idx: usize, run_ns: u64) {
    let s = &SCHED[idx];
    let w = weight(idx) as u64;
    let c = (run_ns.min(1u64 << 40) as u128 * (crate::task::VT_PER_TICK * crate::task::NICE0_WEIGHT) as u128
        / (NS_PER_TICK as u128 * w as u128)) as u64;
    let v = s.vr.load(Ordering::Relaxed) + c.max(1);
    s.vr.store(v, Ordering::Relaxed);
    if v >= s.vd.load(Ordering::Relaxed) {
        s.vd.store(v + Task::slice_vt(w as u32), Ordering::Relaxed);
    }
    if s.rt.load(Ordering::Relaxed) != 0 { crate::rt::note_run(my_cpu() as usize, run_ns); }
}

// ── Run-guard owner accounting ──────────────────────────────────────────────

/// Longest dispatch that still counts as yield-light (1 ms: a tenth of a tick, a
/// fortieth of a nice-0 slice; a `sched_yield` spinner's dispatch is microseconds).
pub(crate) const YL_MAX_RUN_NS: u64 = 1_000_000;

/// Switch-back accounting of a dispatch that ran `run_ns`, `sys` of it in
/// syscalls; the syscall it was switched out in (`nr`, `acc` ns so far).
#[inline]
pub(crate) fn account(idx: usize, run_ns: u64, sys: u64, nr: u32, acc: u64, t0: u64) {
    let s = &SCHED[idx];
    let c = s.cpu_ns.load(Ordering::Relaxed) + run_ns;
    // run_t0 first, and cpu_ns with Release: a reader (`cpu_ns_live`) that had
    // the old run_t0 and sees the new cpu_ns finds run_t0 changed when it reads
    // it again, and retries. The other way round it would count this stretch
    // twice. In between it misses the stretch, and `hw` keeps the clock from
    // going back.
    s.run.run_t0.store(0, Ordering::Relaxed);
    s.cpu_ns.store(c, Ordering::Release);
    s.sys_ns.store((s.sys_ns.load(Ordering::Relaxed) + sys).min(c), Ordering::Relaxed);
    s.sc_nr.store(nr, Ordering::Relaxed);
    s.sc_ns.store(acc, Ordering::Relaxed);
    s.sc_t0.store(t0, Ordering::Relaxed);
    // The dispatch is over: light iff it ended in sched_yield after a short run
    // (see `yl`). A task that computes most of a slice and then yields is load:
    // classing it light would hide it from the tick balance for good.
    s.yl.store((s.yl.load(Ordering::Relaxed) >= 2 && run_ns < YL_MAX_RUN_NS) as u8, Ordering::Relaxed);
}

/// `(user_ns, sys_ns)` slot `idx` has used in its present cgroup, from its totals `cpu` and `sys`. `leave`: it moves to
/// another one now, which starts at zero. The caller holds TASKS.
pub(crate) fn cg_time(idx: usize, cpu: u64, sys: u64, leave: bool) -> (u64, u64) {
    let s = &SCHED[idx];
    let c = cpu.saturating_sub(s.cg_cpu0.load(Ordering::Relaxed));
    let y = sys.saturating_sub(s.cg_sys0.load(Ordering::Relaxed)).min(c);
    if leave {
        s.cg_cpu0.store(cpu, Ordering::Relaxed);
        s.cg_sys0.store(sys, Ordering::Relaxed);
    }
    (c - y, y)
}

// ── Dispatch mirror ─────────────────────────────────────────────────────────

/// The dispatch values derived from `t`, in mirror order.
#[inline]
fn values(t: &Task) -> [u64; 9] {
    let as_ptr = t.address_space.as_ref()
        .map_or(0usize, |a| alloc::sync::Arc::as_ptr(a) as usize);
    [
        &t.ctx as *const _ as u64,
        t.kernel_stack as u64,
        t.page_table as u64,
        as_ptr as u64,
        ((t.rseq.addr as u64) ^ ((t.rseq.sig as u64) << 48)),
        &t.sig_hint as *const _ as u64,
        t.reply_port as u64,
        t.pid as u64,
        t.tgid as u64 | (t.cgroup as u64) << 32,
    ]
}

#[inline]
fn mirror(idx: usize) -> [u64; 9] {
    let s = &SCHED[idx];
    [
        s.m_ctx.load(Ordering::Relaxed) as u64,
        s.m_kst.load(Ordering::Relaxed) as u64,
        s.m_pt.load(Ordering::Relaxed) as u64,
        s.m_as.load(Ordering::Relaxed) as u64,
        (s.m_rseq_addr.load(Ordering::Relaxed) as u64) ^ ((s.m_rseq_sig.load(Ordering::Relaxed) as u64) << 48),
        s.m_sighint.load(Ordering::Relaxed) as u64,
        s.m_reply.load(Ordering::Relaxed) as u64,
        s.m_pid.load(Ordering::Relaxed) as u64,
        s.m_tgid.load(Ordering::Relaxed) as u64 | (s.m_cg.load(Ordering::Relaxed) as u64) << 32,
    ]
}

/// Re-publish the whole dispatch mirror of `t` (a no-op for a task not in
/// the table). Called next to every write of a mirrored field.
pub fn publish(t: &Task) {
    if t.slot == NO_SLOT { return; }
    let s = &SCHED[t.slot as usize];
    let as_ptr = t.address_space.as_ref()
        .map_or(0usize, |a| alloc::sync::Arc::as_ptr(a) as usize);
    s.m_ctx.store(&t.ctx as *const _ as usize, Ordering::Relaxed);
    s.m_kst.store(t.kernel_stack, Ordering::Relaxed);
    s.m_pt.store(t.page_table, Ordering::Relaxed);
    s.m_as.store(as_ptr, Ordering::Relaxed);
    s.m_rseq_addr.store(t.rseq.addr, Ordering::Relaxed);
    s.m_rseq_sig.store(t.rseq.sig, Ordering::Relaxed);
    s.m_sighint.store(&t.sig_hint as *const _ as usize, Ordering::Relaxed);
    s.m_seccomp.store(&t.seccomp as *const _ as usize, Ordering::Relaxed);
    s.m_reply.store(t.reply_port, Ordering::Relaxed);
    s.m_pid.store(t.pid, Ordering::Relaxed);
    s.mm_borrowed.store(t.mm_borrowed, Ordering::Relaxed);
    s.m_pidns.store(t.pidns.id() as u32, Ordering::Relaxed);
    s.m_cg.store(t.cgroup, Ordering::Relaxed);
    s.m_tgid.store(t.tgid, Ordering::Release);
}

/// Tick-checker comparison: the mirror must equal what the task says. A
/// mismatch is a write site that forgot `publish`: counted (first field
/// index kept), healed.
pub fn check_mirror(idx: usize, t: &Task) {
    let v = values(t);
    let m = mirror(idx);
    if v != m {
        let f = (0..9).find(|&i| v[i] != m[i]).unwrap_or(0);
        MIRROR_MISS.fetch_add(1, Ordering::Relaxed);
        MIRROR_MISS_FIELD.store(f as u32 + 1, Ordering::Relaxed);
        publish(t);
    }
}

/// What a dispatch needs, read from the mirror.
pub(crate) struct Dispatch {
    pub ctx: usize,
    pub kst: usize,
    pub pt: usize,
    pub as_ptr: usize,
    pub sighint: usize,
    pub seccomp: usize,
    pub rseq_addr: usize,
    pub rseq_sig: u32,
    pub reply: u32,
    pub pid: u32,
    pub tgid: u32,
    pub pidns: u32,
    pub cg: u16,
}

#[inline]
pub(crate) fn dispatch_values(idx: usize) -> Dispatch {
    let s = &SCHED[idx];
    let tgid = s.m_tgid.load(Ordering::Acquire);
    Dispatch {
        ctx: s.m_ctx.load(Ordering::Relaxed), kst: s.m_kst.load(Ordering::Relaxed),
        pt: s.m_pt.load(Ordering::Relaxed), as_ptr: s.m_as.load(Ordering::Relaxed),
        sighint: s.m_sighint.load(Ordering::Relaxed), seccomp: s.m_seccomp.load(Ordering::Relaxed),
        rseq_addr: s.m_rseq_addr.load(Ordering::Relaxed), rseq_sig: s.m_rseq_sig.load(Ordering::Relaxed),
        reply: s.m_reply.load(Ordering::Relaxed), pid: s.m_pid.load(Ordering::Relaxed), tgid,
        pidns: s.m_pidns.load(Ordering::Relaxed), cg: s.m_cg.load(Ordering::Relaxed),
    }
}

/// `Task::magic` of the task in slot `idx`, through the mirror's context
/// pointer (the box never moves; the caller's queue/claim keeps it alive).
#[inline]
fn magic_of(idx: usize) -> u32 {
    let ctx = SCHED[idx].m_ctx.load(Ordering::Relaxed);
    if ctx == 0 { return 0; }
    let t = (ctx - core::mem::offset_of!(Task, ctx)) as *const Task;
    unsafe { core::ptr::read_volatile(core::ptr::addr_of!((*t).magic)) }
}

/// A task joins the table at `idx`.
pub(crate) fn on_insert(idx: usize, t: &mut Task) {
    t.slot = idx as u16;
    let s = &SCHED[idx];
    s.on_cpu.store(0, Ordering::Relaxed);
    s.on_rq.store(0, Ordering::Relaxed);
    crate::cpuq::LAST_PULL[idx].store(0, Ordering::Relaxed);
    s.sb_slow.store(0, Ordering::Relaxed);
    s.yl.store(0, Ordering::Relaxed);
    s.wait_node.store(false, Ordering::Relaxed);
    s.klocks.store(0, Ordering::Relaxed);
    s.klocks_alone.store(0, Ordering::Relaxed);
    s.w_base.store(t.weight.max(1), Ordering::Relaxed);
    s.weight.store(crate::cgweight::effective(t.weight, t.cgroup), Ordering::Relaxed);
    s.in_fault.store(false, Ordering::Relaxed);
    s.kill_seen.store(0, Ordering::Relaxed);
    s.kill_woken.store(false, Ordering::Relaxed);
    s.land.store(t.landlock.is_some(), Ordering::Relaxed);
    s.land_watch.store(0, Ordering::Relaxed);
    s.open_note.store(0, Ordering::Relaxed);
    s.vr.store(0, Ordering::Relaxed);
    s.vd.store(0, Ordering::Relaxed);
    let (rt, rr) = t.sched.slot();
    s.rt.store(rt, Ordering::Relaxed);
    s.rr.store(rr, Ordering::Relaxed);
    s.rt_seq.store(0, Ordering::Relaxed);
    s.cpu_ns.store(0, Ordering::Relaxed);
    s.run.hw.store(0, Ordering::Relaxed);
    s.run.run_t0.store(0, Ordering::Release);
    s.sys_ns.store(0, Ordering::Relaxed);
    s.sc_ns.store(0, Ordering::Relaxed);
    s.sc_t0.store(0, Ordering::Relaxed);
    s.sc_nr.store(crate::NO_SYSCALL, Ordering::Relaxed);
    s.thr.store(0, Ordering::Relaxed);
    s.cg_cpu0.store(0, Ordering::Relaxed);
    s.cg_sys0.store(0, Ordering::Relaxed);
    for c in [&s.nvcsw, &s.nivcsw, &s.minflt, &s.majflt, &s.io_rd] { c.store(0, Ordering::Relaxed); }
    s.mem_refused.store(0, Ordering::Relaxed);
    s.lm_full.store(0, Ordering::Relaxed);
    s.state.store(state_code(t.state), Ordering::Release);
    s.ready_since.store(crate::monotonic_ns(), Ordering::Relaxed);
    publish(t);
    crate::fsctx::publish(t);
    // (Its creator may have gone to another directory since it took the paths.)
    for p in [&t.cwd, &t.root].into_iter().flatten() { crate::fs_name_note(p); }
}

/// The task at `idx` leaves the table (its box goes to the reaper); the
/// caller holds TASKS and `RQ[cpu]`. The run guard must be clear: a slot
/// freed while its task is still claimed by a CPU is a use-after-reap in
/// the making.
pub(crate) fn on_remove(idx: usize, t: &mut Task) {
    let s = &SCHED[idx];
    let oc = s.on_cpu.load(Ordering::Acquire);
    if oc != 0 {
        panic!("[SCHED] slot {} (pid {}) freed while claimed by cpu {}", idx, t.pid, oc - 1);
    }
    s.gen.fetch_add(1, Ordering::Release);
    if let Some(c) = crate::fsctx::on_remove(idx) { t.borrowed_cred = Some(c); }
    s.state.store(0, Ordering::Release);
    // The epoll snapshot goes with the box (dropped by the reaper outside
    // every lock); the slot is clean for its next task.
    // SAFETY: the run guard is clear (checked above), so the owner is gone.
    let c = unsafe { (*s.ep_cache.get()).take() };
    if c.is_some() { t.ep_cache = c; }
    // SAFETY: as above.
    t.kept = unsafe { (*s.kept.get()).take() };
    t.slot = NO_SLOT;
}

/// Deliver a woken listener's ring (listener `id`) into slot `idx`'s
/// mailbox. Caller: `Task::set_state` on the Blocked -> Ready transition of
/// a listener park, under TASKS. A mailbox still full for the same listener
/// is merged into (never overwritten: whatever it holds was not read yet).
pub(crate) fn listen_mail_put(idx: usize, id: u32, r: &crate::WakeRing) {
    if idx >= MAX_TASKS { return; }
    let s = &SCHED[idx];
    // SAFETY: see `SchedSlot::lm_full`: the owner is not reading (it is
    // still parked, or re-checking before it reads) and writers hold TASKS.
    let m = unsafe { &mut *s.lm.get() };
    if s.lm_full.load(Ordering::Acquire) != 0 && m.0 == id {
        for &k in r.keys() { m.1.push_key(k); }
        m.1.push_tags(r.tags);
        m.1.flags |= r.flags;
    } else {
        *m = (id, *r);
    }
    s.lm_full.store(1, Ordering::Release);
}

/// Take slot `idx`'s mailbox (`None` = empty). Caller: the task itself,
/// after its listener park was committed or cancelled.
pub(crate) fn listen_mail_take(idx: usize) -> Option<(u32, crate::WakeRing)> {
    let s = &SCHED[idx];
    if s.lm_full.load(Ordering::Acquire) == 0 { return None; }
    // SAFETY: full and the owner is past its park: no writer until it parks again.
    let m = unsafe { *s.lm.get() };
    s.lm_full.store(0, Ordering::Release);
    Some(m)
}

/// Empty slot `idx`'s mailbox (`listen_park`, under TASKS, owner running).
pub(crate) fn listen_mail_clear(idx: usize) {
    if idx < MAX_TASKS { SCHED[idx].lm_full.store(0, Ordering::Release); }
}

/// Replace the running task's epoll snapshot in slot `idx` with `c`,
/// returning the old one. Caller: the task itself, holding the run guard of
/// `idx`, IRQs masked (`with_current_slot`).
pub(crate) fn ep_cache_swap(idx: usize, c: Option<alloc::boxed::Box<dyn core::any::Any + Send>>)
    -> Option<alloc::boxed::Box<dyn core::any::Any + Send>> {
    // SAFETY: owner-only field, see `SchedSlot::ep_cache`.
    unsafe { core::mem::replace(&mut *SCHED[idx].ep_cache.get(), c) }
}

/// [`ep_cache_swap`] for `SchedSlot::kept`.
pub(crate) fn kept_swap(idx: usize, k: Option<crate::TaskKept>) -> Option<crate::TaskKept> {
    // SAFETY: owner-only field, see `SchedSlot::ep_cache`.
    unsafe { core::mem::replace(&mut *SCHED[idx].kept.get(), k) }
}

/// Dispatch claims the run guard of `idx` for `cpu` (under `RQ[cpu]`).
/// Panics on a double run or a poisoned task.
#[inline]
pub(crate) fn claim(idx: usize, cpu: usize) {
    let m = magic_of(idx);
    if m != TASK_MAGIC {
        panic!("[SCHED] dispatch of slot {} (pid {}): task poisoned/corrupt (magic {:#x})",
               idx, SCHED[idx].m_pid.load(Ordering::Relaxed), m);
    }
    if let Err(other) = SCHED[idx].on_cpu.compare_exchange(0, cpu as u32 + 1, Ordering::AcqRel, Ordering::Acquire) {
        panic!("[SCHED] double run: slot {} (pid {}) dispatched on cpu {} while claimed by cpu {}",
               idx, SCHED[idx].m_pid.load(Ordering::Relaxed), cpu, other.wrapping_sub(1));
    }
    DISPATCHES.fetch_add(1, Ordering::Relaxed);
}

/// Switch-back releases the run guard of `idx`, which `cpu` must hold
/// (under `RQ[cpu]`).
#[inline]
pub(crate) fn release(idx: usize, cpu: usize) {
    let m = magic_of(idx);
    if m != TASK_MAGIC {
        panic!("[SCHED] switch-back of slot {} (pid {}): task poisoned/corrupt (magic {:#x})",
               idx, SCHED[idx].m_pid.load(Ordering::Relaxed), m);
    }
    if let Err(other) = SCHED[idx].on_cpu.compare_exchange(cpu as u32 + 1, 0, Ordering::AcqRel, Ordering::Acquire) {
        panic!("[SCHED] switch-back: slot {} (pid {}) run guard held by {} not cpu {}",
               idx, SCHED[idx].m_pid.load(Ordering::Relaxed), other.wrapping_sub(1), cpu);
    }
}

/// Tick-checker check of one live task (under TASKS and every RQ): the
/// state mirror agrees, and a Ready task off-CPU has not waited over a
/// second while `idle_cpu` is set.
pub(crate) fn scan_check(idx: usize, t: &Task, now_ns: u64, idle_cpu: bool, filtered: bool) {
    let s = &SCHED[idx];
    if s.state.load(Ordering::Relaxed) != state_code(t.state) {
        STATE_MISS.fetch_add(1, Ordering::Relaxed);
        s.state.store(state_code(t.state), Ordering::Release);
    }
    check_mirror(idx, t);
    crate::fsctx::check(idx, t);
    if t.state == TaskState::Ready && s.on_cpu.load(Ordering::Relaxed) == 0 && idle_cpu && !filtered {
        let since = s.ready_since.load(Ordering::Relaxed);
        // Reported once per second per task. `ready_since` stays as it is: the pick reads it (`RqGuard::overdue`).
        if now_ns.saturating_sub(since.max(s.hung_said.load(Ordering::Relaxed))) > 1_000_000_000 {
            HUNG_READY.fetch_add(1, Ordering::Relaxed);
            HUNG_READY_PID.store(t.pid, Ordering::Relaxed);
            crate::cpuq::READY_WAIT_MAX_NS.fetch_max(now_ns.saturating_sub(since), Ordering::Relaxed);
            s.hung_said.store(now_ns, Ordering::Relaxed);
            // At most one console line a second in all: this runs under
            // every scheduler lock and a serial line is slow (TCG).
            static LAST_PRINT: AtomicU64 = AtomicU64::new(0);
            let last = LAST_PRINT.load(Ordering::Relaxed);
            if last != 0 && now_ns.saturating_sub(last) < 1_000_000_000 { return; }
            LAST_PRINT.store(now_ns.max(1), Ordering::Relaxed);
            extern "C" { fn serial_print(s: *const u8, len: usize); fn print_number(n: u32); }
            unsafe {
                let m = b"[SCHED] hung-ready: pid ";
                serial_print(m.as_ptr(), m.len());
                print_number(t.pid);
                let m2 = b" Ready >1 s with a CPU idle\n";
                let qc = s.cpu.load(Ordering::Relaxed) as usize;
                if !allowed(idx, qc) {
                    let m3 = b" (stranded on cpu";
                    serial_print(m3.as_ptr(), m3.len());
                    print_number(qc as u32);
                    let m4 = b")";
                    serial_print(m4.as_ptr(), m4.len());
                }
                serial_print(m2.as_ptr(), m2.len());
            }
        }
    }
}

pub fn fmt_stats(f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    let l = |c: &AtomicU64| c.load(Ordering::Relaxed);
    write!(f, " dispatches {} mirror_miss {} mirror_field {} state_miss {} hung_ready {} hung_pid {} rqmiss {} rqmiss_pid {} woken_late {} rq_bad {} gen_miss {} link_bad {} stale {} sb_fast {} sb_slow {} r4_deq {} r4_running {}",
        l(&DISPATCHES), l(&MIRROR_MISS), MIRROR_MISS_FIELD.load(Ordering::Relaxed),
        l(&STATE_MISS), l(&HUNG_READY), HUNG_READY_PID.load(Ordering::Relaxed),
        l(&RQMISS), RQMISS_PID.load(Ordering::Relaxed), l(&WOKEN_LATE), l(&RQ_BAD), l(&GEN_MISS),
        l(&crate::runqueue::LINK_BAD), l(&STALE), l(&SB_FAST), l(&SB_SLOW), l(&R4_DEQ), l(&R4_RUNNING))?;
    write!(f, " fsctx_miss {}", crate::fsctx::MISS.load(Ordering::Relaxed))?;
    let l4 = R4_LAST.load(Ordering::Relaxed);
    if l4 != 0 {
        let loc = unsafe { &*(l4 as *const core::panic::Location<'static>) };
        write!(f, " r4_last {}:{} st {:#x}", loc.file(), loc.line(), R4_LAST_ST.load(Ordering::Relaxed))?;
    }
    crate::cpuq::fmt_stats(f)
}

/// May slot `idx` run on CPU `c` (its sched_setaffinity mask)?
#[inline]
pub(crate) fn allowed(idx: usize, c: usize) -> bool {
    let a = SCHED[idx].aff.load(Ordering::Relaxed);
    a == 0 || c >= 64 || a & (1u64 << c) != 0
}

/// First CPU of `aff` below `n` (0 = any: `None`).
pub(crate) fn mask_allows(aff: u64, c: usize) -> bool { aff == 0 || c >= 64 || aff & (1u64 << c) != 0 }

/// The dispatch start of slot `idx` (see `RunAcct`).
#[inline]
pub(crate) fn mark_dispatch(idx: usize, t0: u64, steal0: u64, cpu: usize) {
    let s = &SCHED[idx];
    s.run.run_steal0.store(steal0, Ordering::Relaxed);
    s.run.run_cpu.store(cpu as u32, Ordering::Relaxed);
    s.run.run_t0.store(t0, Ordering::Release);
}

/// Consistent `(cpu_ns, in-flight dispatch ns)` of slot `idx`, in-flight
/// being the time since the current dispatch began minus steal. Retries when
/// the dispatch ended while reading, so the sum never counts a stretch twice.
pub(crate) fn cpu_ns_live(idx: usize, now: u64, steal_now: impl Fn(usize) -> u64) -> u64 {
    let s = &SCHED[idx];
    for _ in 0..64 {
        let t0 = s.run.run_t0.load(Ordering::Acquire);
        let c = s.cpu_ns.load(Ordering::Relaxed);
        if t0 == 0 { 
            core::sync::atomic::fence(Ordering::Acquire);
            if s.run.run_t0.load(Ordering::Relaxed) == 0 && s.cpu_ns.load(Ordering::Relaxed) == c {
                return s.run.hw.fetch_max(c, Ordering::Relaxed).max(c);
            }
            continue;
        }
        let st0 = s.run.run_steal0.load(Ordering::Relaxed);
        let cpu = s.run.run_cpu.load(Ordering::Relaxed) as usize;
        let stolen = steal_now(cpu).saturating_sub(st0);
        core::sync::atomic::fence(Ordering::Acquire);
        if s.run.run_t0.load(Ordering::Relaxed) == t0 {
            let v = c + now.saturating_sub(t0).saturating_sub(stolen);
            return s.run.hw.fetch_max(v, Ordering::Relaxed).max(v);
        }
    }
    let c = s.cpu_ns.load(Ordering::Relaxed);
    s.run.hw.fetch_max(c, Ordering::Relaxed).max(c)
}
