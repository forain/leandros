//! Run queue — fixed-size array of task slots with EEVDF selection.
//!
//! Selection policy: Earliest Eligible Virtual Deadline First (EEVDF), the
//! same family as Linux ≥ 6.6's default scheduler.
//!
//!  * Every runnable task has a `vruntime` (weighted virtual runtime) and a
//!    `vdeadline` (`vruntime + slice/weight` at last renewal).
//!  * A task is **eligible** when its `vruntime` is at or below the weighted
//!    average vruntime of the runnable set — i.e. it has received no more
//!    than its fair share of CPU so far.
//!  * `pick_next` returns the eligible task with the earliest virtual
//!    deadline.
//!
//! SMP (lane percpu): this table is the TASKS side, guarded by the
//! `RUN_QUEUE` mutex in lib.rs; the ready sets, the EEVDF pick and the
//! dispatch state are per CPU, in `cpuq.rs` and `slot.rs`.

use super::task::{Pid, Task, TaskState};
use core::sync::atomic::Ordering;
/// Every thread in the system. 256 -> 512 (lane multiterm, 2026-09-27): a GPU
/// COSMIC session runs ~200 threads with an empty desktop and each
/// cosmic-term adds ~19 (more while it starts), so the table filled at the
/// third terminal ("[SCHED] task table FULL") and its thread spawn failed.
/// 512 -> 1024 (lane procpool, 2026-09-27): on x86_64/KVM Venus a cosmic-term
/// runs ~18 threads over a ~220-thread session, so 512 filled at 16 terminals.
/// 4096 -> 32768 (lane taskmax, 2026-12-06): a 32-core farm host (parallel builds,
/// 10 concurrent QEMU guests, podman); see orch/designs/farmhost.md.
/// 1024 -> 4096 (lane procmax, 2026-10-12): an in-guest parallel `cargo build`
/// (cargo, its jobserver, N rustc with their own thread pools) on top of the
/// desktop. Raising it is cheap only because nothing walks `0..MAX_TASKS` any
/// more: scans go through the occupancy bitmap (`live_slots`), lookups through
/// the authoritative pid index, `min_vruntime` through the runnable hint set,
/// and futex wakes through per-address buckets — so costs follow the live
/// (or runnable) task count, not this constant.
pub const MAX_TASKS: usize = 32768;

/// Processes (thread groups), as opposed to threads. The per-process tables in
/// the servers and the kernel (vfs fd tables, net socket tables, tty termios and
/// timers, stdio flags, exe paths, the zombie exit-record pool) are sized to
/// this. `fork_admission` enforces it — live leaders plus unwaited zombie
/// records, EAGAIN beyond — and the vfs fd-table pool backs it up. It is
/// below MAX_TASKS because a process costs ~20 KiB of fd table in .bss while a
/// thread costs a pointer here, and a desktop runs ~18 threads per process.
/// 512 -> 2048 with MAX_TASKS (lane procmax).
pub const MAX_PROCESSES: usize = 16384;
const _: () = assert!(MAX_PROCESSES <= MAX_TASKS);

use alloc::boxed::Box;

/// Words in the slot-occupancy bitmap.
const OCC_WORDS: usize = MAX_TASKS / 64;
/// A row of the wake index: a slot bitmap that knows its non-zero words.
type WxRow = crate::slotbits::SlotBits<OCC_WORDS, { OCC_WORDS / 64 }>;
const DL_CAP: usize = 2 * MAX_TASKS;
// Slot indices are stored as u16 in `pick_next`'s candidate buffer.
const _: () = assert!(MAX_TASKS <= 1 << 16 && MAX_TASKS % 64 == 0);
/// pid → slot index table: open addressing, linear probing, four slots per
/// task so the load factor never exceeds 1/4.
const PID_INDEX_SLOTS: usize = 4 * MAX_TASKS;
const _: () = assert!(PID_INDEX_SLOTS.is_power_of_two());
const PID_INDEX_MASK: usize = PID_INDEX_SLOTS - 1;

/// Iterator over the occupied slot indices of a [`RunQueue`], in slot order,
/// from a snapshot of the occupancy bitmap taken by [`RunQueue::live_slots`].
///
/// It owns its snapshot (512 B at 4096 slots), so the loop body may take
/// `&mut RunQueue`: a slot emptied during the walk just reads `None` from
/// `get`, as it always did, and a task enqueued during the walk is not
/// visited. Cost is one word test per 64 slots plus one step per live task,
/// where `for i in 0..MAX_TASKS` paid one `Option` test per slot.
pub struct LiveSlots {
    bits: [u64; OCC_WORDS],
    w:    usize,
    cur:  u64,
}

/// 256-bit bloom of a fingerprint set (see `RunQueue::fpb`): bit `fp & 255`
/// (key bits 32..40, independent of the key's bloom-mask bit 0..6).
#[inline]
fn fp_bloom(fps: &[u16]) -> [u64; 4] {
    let mut b = [0u64; 4];
    for &f in fps { let x = (f & 255) as usize; b[x >> 6] |= 1u64 << (x & 63); }
    b
}

#[inline]
fn fp_bloom_has(b: &[u64; 4], fp: u16) -> bool {
    let x = (fp & 255) as usize;
    b[x >> 6] & (1u64 << (x & 63)) != 0
}

/// Wake-scan index mode (`sched.wakeidx`, see `RunQueue::wx_row`): 0 = full
/// scan, 1 = indexed (default), 2 = full scan counting the index's misses.
pub static WAKE_IDX: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(1);
/// A tag wake with more bits than this scans the old way.
const WX_MAX_BITS: u32 = 8;

/// Must a wake scan be able to find `t`? Blocked on a port or wait channel,
/// or Blocked in a futex wait with a deadline (the tick releases it).
#[inline]
fn wake_scannable(t: &Task) -> bool {
    t.state == TaskState::Blocked
        && (t.blocked_on.is_some() || (t.blocked_futex != 0 && t.poll_deadline != u64::MAX))
}

impl Iterator for LiveSlots {
    type Item = usize;
    #[inline]
    fn next(&mut self) -> Option<usize> {
        loop {
            if self.cur != 0 {
                let b = self.cur.trailing_zeros() as usize;
                self.cur &= self.cur - 1;
                return Some(self.w * 64 + b);
            }
            self.w += 1;
            if self.w >= OCC_WORDS { return None; }
            self.cur = self.bits[self.w];
        }
    }
}

/// The rings a task is in (see `crate::ring`): the slots with a given key are
/// reached without a walk over the table.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RingKind {
    /// Every task, keyed by tgid.
    Thread = 0,
    /// Thread-group leaders, keyed by the tgid of the parent process (`ppid`
    /// resolved through the pid index).
    Child = 1,
    /// Thread-group leaders, keyed by their process group. A plain thread's own
    /// `pgid` is not authoritative (see `current_sid_pgid`).
    Pgrp = 2,
    /// Thread-group leaders whose `ppid` is a thread other than its group's leader,
    /// keyed by that `ppid` (Linux keeps `children` per thread): what an exiting
    /// thread hands over, without a look at the other children of the process.
    Forked = 3,
}
const RINGS: usize = 4;
/// Hash buckets per ring kind.
const RING_HEADS: usize = MAX_TASKS / 2;
const _: () = assert!(MAX_TASKS <= crate::ring::MAX_SLOTS);

/// Links of every slot, in the task-table window; grows with the slots in use.
/// Written only under RUN_QUEUE.
pub(crate) static LINKS: mm::tasktab::TaskArray<[crate::ring::Node; RINGS], {mm::tasktab::idx::LINKS}, MAX_TASKS> = mm::tasktab::TaskArray::new();

struct RingNodes(RingKind);
impl crate::ring::Nodes for RingNodes {
    #[inline(always)]
    fn node(&self, i: usize) -> &crate::ring::Node { &LINKS[i][self.0 as usize] }
}

/// Members of one ring in the order they joined it. Like [`LiveSlots`] it does not
/// borrow the queue: the loop body may change tasks, and move or remove the
/// member it was handed. It must not remove another one, nor outlive the
/// RUN_QUEUE hold.
pub struct RingWalk { kind: RingKind, at: Option<usize> }

impl Iterator for RingWalk {
    type Item = usize;
    #[inline]
    fn next(&mut self) -> Option<usize> {
        let i = self.at?;
        self.at = crate::ring::Ring::<RING_HEADS>::next(&RingNodes(self.kind), i);
        Some(i)
    }
}

/// Ring keys the checker found wrong and repaired (`link_bad`, must stay 0).
pub static LINK_BAD: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Slots one hold of [`RunQueue::check_all`] looks at, at most.
const CHECK_SLICE: usize = 1024;

pub struct RunQueue {
    /// Private on purpose: every `&mut Task` must come from a method that
    /// maintains `maybe_ready` (`get_mut`, `find_pid_mut`, or a loop in this
    /// file that sets the bit itself).
    tasks: [Option<Box<Task>>; MAX_TASKS],
    len:       usize,
    /// Tasks with `pid == tgid` (see `process_count`).
    nproc:     usize,
    /// Bit `i` set ⇔ `tasks[i].is_some()`. Maintained by `enqueue`/`remove`
    /// (the only writers of `tasks`), so scans skip empty slots.
    occupied:  [u64; OCC_WORDS],
    /// The full words of `occupied` (noted at its two writes, in `enqueue` and
    /// `remove`): `free_slot` read every full word before the first free slot.
    occ_full: crate::slotbits::FullWords<{ OCC_WORDS / 64 }>,
    /// Wake-scan candidate set: a SUPERSET of the tasks parked where a wake
    /// scan must find them — on a port or wait channel (`blocked_on`, whose
    /// only writer is `block_on_port_until`, which sets the bit) or in a timed
    /// futex wait (`note_timed_wait`). The port wakes, `widen_port_masks` and
    /// the deadline tick walk this set instead of every task, so they cost the
    /// parked pollers, not the threads parked in untimed futex waits (most of
    /// a parallel build's thousands). A bit is cleared lazily by those walks
    /// when its task is no longer parked, and repaired by `pick_next`'s
    /// once-per-tick full scan, which counts a repair as a hint miss.
    parked: [u64; OCC_WORDS],
    /// Summary of `parked | listening` (lane ctxsw): bit `w % 64` of word
    /// `w / 64` is set whenever word `w` of either may hold a bit. Set at
    /// every site that sets one, cleared lazily by the wake scan when it finds
    /// both words empty (a word the wake index rules out keeps a stale bit
    /// until a scan does visit it), so a wake looks at the few busy words
    /// instead of all `OCC_WORDS` (512 at 32768 tasks).
    pw_sum: [u64; OCC_WORDS / 64],
    /// Set by a waker that places the wake itself (`sync_flush`): the unblock
    /// scan then leaves the woken task to the caller's `flush_woken_sync`,
    /// so a single-wakee hand-off lands on the waker's CPU, not on an idle
    /// one behind an IPI (lane ctxsw: the scan's own `flush_woken()` ran first
    /// and made the sync hand-off a no-op).
    pub defer_flush: bool,
    /// Park mirror (lane deskbusy2): the `blocked_on` port, `poll_mask` and
    /// `poll_deadline` each slot's task registered at its LAST park
    /// (`block_on_port_until*`, `widen_port_masks`, `note_timed_wait` — the
    /// only writers of those fields that leave a task parked), packed
    /// densely so the wake and deadline scans filter the ~600 parked tasks
    /// of a desktop without dereferencing each boxed `Task` (a cache miss
    /// apiece, under RUN_QUEUE, thousands of scans a second). The mirror
    /// may be stale only towards "still parked" (wakes do not clear it), so
    /// it only ever skips a slot whose task cannot match; every candidate
    /// is still checked against the task itself.
    pk_port: [u32; MAX_TASKS],
    pk_mask: [u64; MAX_TASKS],
    pk_deadline: [u64; MAX_TASKS],
    /// Deadline index (lane playcost3): a binary min-heap of
    /// `(pk_deadline, slot)` pushed by every finite `pk_deadline` write, so
    /// the poll-deadline service pops only what is due instead of walking
    /// every parked slot (was ~2000 passes/s x 9 us under RUN_QUEUE on the
    /// laptop during playback). Entries go stale lazily (a woken or
    /// re-parked task leaves its old entry); a popped entry counts only if
    /// the slot is still parked with that exact mirror deadline. Overflow
    /// compacts; if still full, `dl_ok` drops and the next pass falls back
    /// to the full scan and rebuilds the heap from the park mirror.
    dl_hd: [u64; DL_CAP],
    dl_hi: [u16; DL_CAP],
    dl_n: usize,
    dl_ok: bool,
    /// Per occupancy word: a superset of the `pk_mask` of its parked slots
    /// (OR-ed at every `pk_mask` write, recomputed exactly when a timerfd
    /// pass walks the word), so a timerfd expiry walks only the words that
    /// can hold a poller interested in it.
    wd_mask: [u64; OCC_WORDS],
    /// Poll-wake listeners (lane epollready, see `crate::PollListen`): bit
    /// `i` set while `tasks[i].listen.on`, and `ls_mask[i]` mirrors its filter
    /// mask. The wake scans walk `parked | listening`, so a listener's wakes
    /// are recorded while it runs, too. Cleared by `listen_end`, by the keyed
    /// poll park that replaces the filter, and with the slot.
    listening: [u64; OCC_WORDS],
    ls_mask: [u64; MAX_TASKS],
    /// Wake index (lane wakescan). A poll-channel wake scan used to visit
    /// every parked/listening slot and dereference every Task whose mirror
    /// mask had the wake's bit — on the laptop desktop ~600 parked tasks, with
    /// busy reactors' masks covering most of the 64 bits, so a refined keyed
    /// wake that ends up waking one task still paid ~11 µs (a ~380 ns cache
    /// miss per candidate) under RUN_QUEUE.
    ///
    /// `wx_row[b]` holds the slots whose indexed mask (`wx_mask`, see
    /// `row_mask`: the poll-channel park mirror OR the listener filter) has
    /// bit `b`; `wx_all` the slots whose indexed mask is `POLL_TAG_ALL`. A
    /// tagged or keyed wake visits only `wx_all | wx_row[bits of tag]`, and a
    /// keyed wake then skips, without a dereference, every candidate whose
    /// matching bit is refined (`pk_kb` / `ls_kb`, mirrors of
    /// `Task::poll_kbits` / `PollListen::kbits`) and whose fingerprint bloom
    /// (`fpb`, 256 bits over `Task::poll_fps`) lacks the key's fingerprint.
    ///
    /// SAFETY (a lost wake is a hang): every write of `pk_port`, `pk_mask`,
    /// `ls_mask` or a `listening` bit is followed by `wx_sync`, so the rows
    /// are exactly `row_mask` of every slot, a superset of what the full
    /// scan's mirror prefilter accepts. `pk_kb` / `ls_kb` are written next to
    /// the Task fields they mirror (equal), and `fpb` is rebuilt from every
    /// array copied into `poll_fps` (a superset). So the index only drops a
    /// slot the full scan would drop too. `sched.wakeidx=0` scans the old way;
    /// `sched.wakeidx=2` scans the old way and counts every slot the index
    /// would have wrongly dropped (`# wakeidx ... miss`, must stay 0).
    /// Each row has a summary of its non-zero words: a narrow wake skips the
    /// words with no candidate (`cand_words`) without reading the rows there.
    wx_row: [WxRow; 64],
    wx_all: WxRow,
    wx_mask: [u64; MAX_TASKS],
    pk_kb: [u64; MAX_TASKS],
    ls_kb: [u64; MAX_TASKS],
    fpb: [[u64; 4]; MAX_TASKS],
    /// Keyed-wake index (lane playcost4). `wx_row[b]` alone still made a
    /// keyed wake visit every slot indexed under the key's bloom bit, ~1 in
    /// 64 bits shared by every busy reactor's mask, and drop most of them by
    /// the mirrors - ~5 scattered mirror loads per slot under RUN_QUEUE (unix
    /// send/recv wakes on the laptop: ~2000/s each at 4-6 us). A keyed wake
    /// now visits only `wx_all | ux_row[b] | (wx_row[b] & kx_row[fp & 255])`:
    /// `ux_row[b]` = slots under bit `b` that some unrefined interest
    /// explains (`wx_um`, see `unref_mask`), `kx_row[h]` = slots with
    /// refined bits whose fingerprint bloom has bit `h` (`kx_bl` = the bloom
    /// indexed). Maintained by `wx_sync` with the rows; a superset of the
    /// mirror check (`pm_ok` / `lm_ok`), so it drops nothing the full scan
    /// wakes (`sched.wakeidx=2` counts misses). Bitmaps: no overflow.
    ux_row: [WxRow; 64],
    wx_um: [u64; MAX_TASKS],
    kx_row: [WxRow; 256],
    kx_bl: [[u64; 4]; MAX_TASKS],
    /// pid → slot index, packed `(pid << 32) | idx`, `0` = empty.
    ///
    /// Every pid lookup (`find_pid*`) used to be a linear scan of all 256
    /// slots under RUN_QUEUE, dereferencing each live `Task` — ~1 µs per
    /// lookup with ~120 tasks on a COSMIC desktop, and several lookups per
    /// hold (`has_deliverable_signal` does two).
    ///
    /// AUTHORITATIVE since lane procmax (2026-10-12): every task with a
    /// non-zero pid is indexed (`enqueue`), unindexed on `remove`, and the
    /// one in-place pid change (`take_over_leader`'s exchange) calls
    /// `reindex` for both slots. So a lookup that reaches an empty entry is a
    /// definite miss and no longer falls back to a scan of the whole table —
    /// a dead-pid lookup (kill(pid, 0), tgid_of of an exited thread) used to
    /// walk every slot. Linear probing with backward-shift deletion: no
    /// tombstones, so chains never grow with pid churn. A hit is still
    /// verified against `tasks[idx].pid`; a mismatch (a broken invariant)
    /// falls back to the scan rather than answer wrong.
    pid_index: [u64; PID_INDEX_SLOTS],
    /// Heads of the rings, by `RingKind` (nodes: `LINKS`).
    rings: [crate::ring::Ring<RING_HEADS>; RINGS],
    /// Queued real-time signal instances beyond each task's one pending
    /// slot (see `crate::rtq`). Guarded by RUN_QUEUE with the bits it
    /// complements.
    pub rtq: crate::rtq::RtQueue,
}

/// Bumped whenever a task enters or leaves the task table (or a thread is promoted to group leader): a cache of a
/// thread listing (`/proc/<pid>/task`) is valid while it is unchanged.
pub static TASK_GEN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

impl RunQueue {
    pub const fn new() -> Self {
        Self {
            tasks: [const { None }; MAX_TASKS],
            len: 0,
            nproc: 0,
            occupied: [0; OCC_WORDS],
            occ_full: crate::slotbits::FullWords::NONE,
            parked: [0; OCC_WORDS],
            pw_sum: [0; OCC_WORDS / 64],
            defer_flush: false,
            pk_port: [u32::MAX; MAX_TASKS],
            pk_mask: [0; MAX_TASKS],
            pk_deadline: [u64::MAX; MAX_TASKS],
            dl_hd: [0; DL_CAP],
            dl_hi: [0; DL_CAP],
            dl_n: 0,
            dl_ok: true,
            wd_mask: [0; OCC_WORDS],
            listening: [0; OCC_WORDS],
            ls_mask: [0; MAX_TASKS],
            wx_row: [WxRow::EMPTY; 64],
            wx_all: WxRow::EMPTY,
            wx_mask: [0; MAX_TASKS],
            pk_kb: [0; MAX_TASKS],
            ls_kb: [0; MAX_TASKS],
            fpb: [[0; 4]; MAX_TASKS],
            ux_row: [WxRow::EMPTY; 64],
            wx_um: [0; MAX_TASKS],
            kx_row: [WxRow::EMPTY; 256],
            kx_bl: [[0; 4]; MAX_TASKS],
            pid_index: [0; PID_INDEX_SLOTS],
            rings: [const { crate::ring::Ring::new() }; RINGS],
            rtq: crate::rtq::RtQueue::new(),
        }
    }

    /// Snapshot iterator over the occupied slots — the replacement for every
    /// `for i in 0..MAX_TASKS { rq.get(i) ... }` walk. See [`LiveSlots`].
    #[inline]
    pub fn live_slots(&self) -> LiveSlots {
        LiveSlots { bits: self.occupied, w: 0, cur: self.occupied[0] }
    }

    #[inline]
    fn walk(&self, kind: RingKind, key: Pid) -> RingWalk {
        RingWalk { kind, at: self.rings[kind as usize].find(&RingNodes(kind), key) }
    }

    /// Slots of the threads of group `tgid` (zombies still in the table included).
    #[inline]
    pub fn thread_slots(&self, tgid: Pid) -> RingWalk { self.walk(RingKind::Thread, tgid) }

    /// The rest of a [`Self::thread_slots`] walk, from slot `i` on, which must
    /// hold a thread of the group.
    #[inline]
    pub fn thread_slots_from(&self, i: usize) -> RingWalk { RingWalk { kind: RingKind::Thread, at: Some(i) } }

    /// Slots of the child processes of `tgid`, oldest first, whichever of its
    /// threads forked them.
    #[inline]
    pub fn child_slots(&self, tgid: Pid) -> RingWalk { self.walk(RingKind::Child, tgid) }

    /// Slots of the child processes that thread `pid`, not a group leader, forked.
    #[inline]
    pub fn forked_slots(&self, pid: Pid) -> RingWalk { self.walk(RingKind::Forked, pid) }

    /// Slots of the processes (leaders) in process group `pgid`.
    #[inline]
    pub fn pgrp_slots(&self, pgid: Pid) -> RingWalk { self.walk(RingKind::Pgrp, Self::pgrp_key(pgid)) }

    /// Key 0 means "in no ring", but init and what it starts before anybody calls
    /// setpgid share group 0, which kill(0) must still reach.
    #[inline]
    fn pgrp_key(pgid: Pid) -> Pid { if pgid == 0 { Pid::MAX } else { pgid } }

    /// The ring keys slot `i` must have, by `RingKind`: a function of its task.
    fn ring_keys(&self, i: usize) -> [Pid; RINGS] {
        let Some(t) = self.tasks[i].as_deref() else { return [0; RINGS] };
        if t.pid != t.tgid { return [t.tgid, 0, 0, 0]; }
        // No parent (init, kernel threads): do not look pid 0 up, it is not
        // indexed and costs a walk over the table.
        let parent = if t.ppid == 0 { 0 } else { self.find_pid(t.ppid).map_or(t.ppid, |p| p.tgid) };
        [t.tgid, parent, Self::pgrp_key(t.pgid), if parent == t.ppid { 0 } else { t.ppid }]
    }

    /// Bring slot `i` into the rings its task belongs to. REQUIRED after every
    /// write of `pid`, `tgid`, `ppid` or `pgid` of a task in the table.
    pub fn relink(&mut self, i: usize) {
        let keys = self.ring_keys(i);
        self.set_rings(i, keys);
    }

    #[inline]
    fn set_rings(&mut self, i: usize, keys: [Pid; RINGS]) {
        for (r, kind) in [RingKind::Thread, RingKind::Child, RingKind::Pgrp, RingKind::Forked].into_iter().enumerate() {
            self.rings[r].set(&RingNodes(kind), i, keys[r]);
        }
    }

    /// Move process `i` (a leader's slot) into process group `pgid`.
    pub fn set_pgid(&mut self, i: usize, pgid: Pid) {
        if let Some(t) = self.tasks[i].as_deref_mut() { t.pgid = pgid; }
        self.relink(i);
    }

    /// Thread `pid` of `tgid` is leaving the table: the children it forked name
    /// it as `ppid`; from here on they name the process.
    fn adopt_children_of(&mut self, pid: Pid, tgid: Pid) {
        for i in self.forked_slots(pid) {
            if let Some(t) = self.tasks[i].as_deref_mut() { t.ppid = tgid; }
            self.note_ppid(i);
        }
    }

    /// Snapshot iterator over the `parked` candidate set (see the field).
    #[inline]
    fn parked_slots(&self) -> LiveSlots {
        let mut bits = [0u64; OCC_WORDS];
        for w in 0..OCC_WORDS { bits[w] = self.parked[w] & self.occupied[w]; }
        LiveSlots { bits, w: 0, cur: bits[0] }
    }

    #[inline]
    fn index_home(pid: Pid) -> usize { (pid as usize) & PID_INDEX_MASK }

    /// Index `tasks[idx]` under `pid` (pid 0 is never indexed). Replaces an
    /// existing entry for the pid. Cannot fail: entries never outnumber tasks
    /// and the table has four slots per task.
    fn index_insert(&mut self, pid: Pid, idx: usize) {
        if pid == 0 { return; }
        let want = ((pid as u64) << 32) | idx as u64;
        let mut s = Self::index_home(pid);
        for _ in 0..PID_INDEX_SLOTS {
            let e = self.pid_index[s];
            if e == 0 || (e >> 32) as u32 == pid {
                self.pid_index[s] = want;
                return;
            }
            s = (s + 1) & PID_INDEX_MASK;
        }
    }

    /// Drop `pid`'s entry, if any, closing the hole by backward shift so no
    /// probe chain is ever broken and no tombstone is ever left behind.
    fn index_remove(&mut self, pid: Pid) {
        if pid == 0 { return; }
        let mut s = Self::index_home(pid);
        let mut found = None;
        for _ in 0..PID_INDEX_SLOTS {
            let e = self.pid_index[s];
            if e == 0 { break; }
            if (e >> 32) as u32 == pid { found = Some(s); break; }
            s = (s + 1) & PID_INDEX_MASK;
        }
        let Some(mut hole) = found else { return };
        let mut j = hole;
        loop {
            j = (j + 1) & PID_INDEX_MASK;
            let e = self.pid_index[j];
            if e == 0 { break; }
            let home = Self::index_home((e >> 32) as u32);
            // `e` may move into the hole unless its home lies cyclically in
            // (hole, j] — moving it in front of its home would hide it.
            if (j.wrapping_sub(home) & PID_INDEX_MASK) >= (j.wrapping_sub(hole) & PID_INDEX_MASK) {
                self.pid_index[hole] = e;
                hole = j;
            }
        }
        self.pid_index[hole] = 0;
    }

    /// Slot the index names for `pid` (unverified); `None` = definite miss.
    #[inline]
    fn index_lookup(&self, pid: Pid) -> Option<usize> {
        let mut s = Self::index_home(pid);
        for _ in 0..PID_INDEX_SLOTS {
            let e = self.pid_index[s];
            if e == 0 { return None; }
            if (e >> 32) as u32 == pid { return Some((e & 0xFFFF_FFFF) as usize); }
            s = (s + 1) & PID_INDEX_MASK;
        }
        None
    }

    /// Re-index the task in slot `idx` after its pid was changed in place
    /// (`take_over_leader`'s pid exchange). REQUIRED for both slots of the
    /// exchange, since the index is authoritative.
    pub fn reindex(&mut self, idx: usize) {
        if let Some(pid) = self.tasks[idx].as_ref().map(|t| t.pid) {
            self.index_insert(pid, idx);
        }
    }

    /// Scan fallback for `find_pid*`: pid 0 (never indexed), and a hit that
    /// failed verification (a broken index invariant).
    #[inline(never)]
    fn scan_pid(&self, pid: Pid) -> Option<usize> {
        self.live_slots().find(|&i| self.tasks[i].as_ref().map_or(false, |t| t.pid == pid))
    }

    /// Get the number of tasks currently in the run queue.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Occupied slots as a fraction of the table. `enqueue` fails — and both
    /// `fork()` and `clone()` then return ENOMEM — the moment this reaches
    /// `MAX_TASKS`, with plenty of physical memory still free, so a plain
    /// "out of memory" from userspace can mean this and nothing about RAM.
    pub fn capacity(&self) -> usize {
        MAX_TASKS
    }

    /// First free slot, from the occupancy bitmap.
    #[inline]
    fn free_slot(&self) -> Option<usize> {
        let mut from = 0;
        while let Some(w) = self.occ_full.next(from) {
            from = w + 1;
            let mut free = !self.occupied[w];
            while free != 0 {
                let i = w * 64 + free.trailing_zeros() as usize;
                // A slot beyond the mapped window cannot be used (the grow
                // lost a race or failed): the caller sees "full".
                if i >= mm::tasktab::cap() { return None; }
                // One whose last task was killed in a call waits for the
                // killer to let go of what that call held.
                if crate::held::slot_free(i) { return Some(i); }
                free &= free - 1;
            }
        }
        None
    }

    /// Insert a task into the first free slot. Returns false if the queue is full.
    ///
    /// The task is EEVDF-placed relative to the current runnable set.
    pub fn enqueue(&mut self, mut task: Box<Task>) -> bool {
        let Some(i) = self.free_slot() else { return false };
        // Lane percpu: a new task starts on the least-loaded CPU's queue.
        let target = Self::least_loaded(task.affinity);
        // Publish pid → tgid before the task becomes reachable, so no
        // CPU can pick it up and then miss in the side table. Safe to
        // do under this lock: the table is only ever written from here
        // and from `remove`, both of which hold it.
        crate::pid_tgid_insert(task.pid, task.tgid);
        TASK_GEN.fetch_add(1, core::sync::atomic::Ordering::Release);
        let pid = task.pid;
        if task.pid == task.tgid { self.nproc += 1; }
        // A task created inside a frozen cgroup is born frozen (Linux
        // cgroup_post_fork -> cgroup_freeze_task).
        {
            task.cgroup = crate::cgroup::adopt(task.cgroup);
            if crate::cgroup::freeze_effective(task.cgroup) && task.state != TaskState::Zombie {
                task.frozen = true;
                task.stop_pending = true;
            }
        }
        crate::held::slot_used(i);
        crate::slot::on_insert(i, &mut task);
        crate::slot::SCHED[i].aff.store(task.affinity, Ordering::Relaxed);
        if task.state != TaskState::Zombie { crate::uidcount::inc(task.uid); }
        crate::cgroup::charge(task.cgroup);
        self.tasks[i] = Some(task);
        crate::signal::clear_restart(i);
        self.note_ppid(i);
        self.pk_port[i] = u32::MAX;
        self.pk_mask[i] = 0;
        self.pk_deadline[i] = u64::MAX;
        self.listening[i / 64] &= !(1u64 << (i % 64));
        self.ls_mask[i] = 0;
        self.pk_kb[i] = 0;
        self.ls_kb[i] = 0;
        self.wx_sync(i);
        self.occupied[i / 64] |= 1u64 << (i % 64);
        self.occ_full.note(i / 64, self.occupied[i / 64]);
        crate::slot::SCHED[i].cpu.store(target as u32, Ordering::Relaxed);
        if crate::cpuq::held_here() != 0 { panic!("[SCHED] enqueue under an RQ lock"); }
        {
            let mut g = crate::cpuq::lock(target);
            crate::slot::place(i, g.place_floor());
            g.note_leave(i);
            if crate::slot::state_of(i) == crate::slot::state_code(TaskState::Ready) { g.insert(i); }
        }
        if target != unsafe { crate::cpu_id() } && crate::cpu_is_idle(target) {
            crate::trigger_preempt(target);
        }
        self.index_insert(pid, i);
        self.len += 1;
        crate::percpu::pexit_bump();
        true
    }

    /// Thread-group leaders in the table: live processes plus zombie leaders
    /// whose slot is not recycled yet. Maintained by `enqueue`/`remove` and
    /// `note_leader_promoted`, so the fork limit check is O(1).
    pub fn process_count(&self) -> usize { self.nproc }

    /// `take_over_leader` promoted a thread to leader in place (its leader
    /// was already gone): one more task now has `pid == tgid`.
    pub fn note_leader_promoted(&mut self) { self.nproc += 1; }

    // ── Lane percpu: the TASKS side of the per-CPU queues (see cpuq.rs) ─────
    //
    // Invariants (checked once per tick by `check_all` under TASKS and every
    // RQ lock, counted in `/proc/rqhold`, all must stay 0):
    //   Q1  a slot is in at most one CpuQueue, and `SCHED[i].on_rq` names it
    //       (`rq_bad`);
    //   Q2  every Ready task with no run-guard claim is queued (`rqmiss`;
    //       healed by re-marking it woken) — no wake is pending placement
    //       while TASKS is free (`woken_late`);
    //   Q3  a queued slot's `q_gen` equals its `SCHED[i].gen` (`gen_miss`).

    /// CPU to queue a woken task on: its home CPU if that is idle with an
    /// empty queue; else an idle CPU with an empty queue, preferring one
    /// whose whole core is idle (SMT, as `wake_up_an_idle_cpu`); else home,
    /// or the least loaded CPU while home cannot switch (`cpuq::is_held`).
    /// Lock-free peeks.
    fn select_cpu(home: usize, aff: u64) -> usize {
        let n = crate::active_cpus();
        let ok = |c: usize| crate::slot::mask_allows(aff, c);
        let home = if home < n && ok(home) { home } else { (0..n).find(|&c| ok(c)).unwrap_or(0) };
        let idle = |c: usize| crate::cpu_is_idle(c)
            && crate::cpuq::NR_QUEUED[c].load(Ordering::Relaxed) == 0;
        if idle(home) { return home; }
        let mut fallback = None;
        for c in 0..n {
            if !idle(c) || !ok(c) { continue; }
            if crate::core_idle_except(c) { return c; }
            if fallback.is_none() { fallback = Some(c); }
        }
        fallback.unwrap_or_else(|| if crate::cpuq::is_held(home) { Self::least_loaded(aff) } else { home })
    }

    /// Least-loaded CPU (queued + running) for a new task; ties → lowest.
    /// A CPU that cannot switch (`cpuq::is_held`) is taken only when no other
    /// is allowed: the others empty its queue, so it looks the least loaded.
    fn least_loaded(aff: u64) -> usize {
        let n = crate::active_cpus();
        let mut best = ((true, u32::MAX), 0usize);
        for c in 0..n {
            if !crate::slot::mask_allows(aff, c) { continue; }
            let load = crate::cpuq::NR_QUEUED[c].load(Ordering::Relaxed)
                + (crate::cpuq::CURR[c].load(Ordering::Relaxed) != 0) as u32;
            let key = (crate::cpuq::is_held(c), load);
            if key < best.0 { best = (key, c); }
        }
        best.1
    }

    /// A woken (Ready) task gets its queue (rule R3), under TASKS + the
    /// queue's lock. A task still on a CPU (it was woken between its park
    /// and its switch-back) or already queued is only re-placed: its
    /// switch-back queues it. Otherwise it goes to `prefer` (sync wake) or
    /// `select_cpu`; an idle target other than this CPU is noted in `kicks`.
    fn place_woken(&mut self, idx: usize, prefer: Option<usize>, kicks: &mut u64) {
        match self.tasks[idx].as_deref() {
            Some(t) if t.state == TaskState::Ready => {}
            _ => return,
        }
        let s = &crate::slot::SCHED[idx];
        crate::prof::stamp(24);
        let mut g = crate::cpuq::lock_slot(idx);
        crate::prof::stamp(25);
        crate::cgweight::on_wake(idx);
        if s.on_cpu.load(Ordering::Acquire) != 0 || s.on_rq.load(Ordering::Relaxed) != 0 {
            crate::prof::ctr(3);
            crate::slot::place(idx, g.place_floor());
            return;
        }
        // Ready, off-CPU, unqueued: nothing but a TASKS holder (us) can
        // touch it now, so the home lock may go before the target's.
        let home = g.cpu();
        let aff = s.aff.load(Ordering::Relaxed);
        let target = match prefer {
            Some(c) if c < crate::active_cpus() && crate::slot::mask_allows(aff, c) && !crate::cpuq::is_held(c) => c,
            _ => Self::select_cpu(home, aff),
        };
        let prio = s.rt.load(Ordering::Relaxed);
        let target = if prio == 0 { target } else { crate::rt::to_end(idx); crate::rt::cpu_for(target, aff, prio) };
        let src_ref = g.wake_ref(idx);
        if target != home {
            drop(g);
            g = crate::cpuq::lock(target);
            // Another queue: the (slice-clamped) lag against the home queue
            // is KEPT, the credit it went to sleep with included (cpuq
            // `rebase`, `wake_ref`); no lift to the destination floor, which
            // would erase it. Same queue: a
            // sleeper is lifted to the queue minimum (credit erased), and
            // its lead has the same limit (`place_wake`).
            crate::cpuq::rebase_to(idx, src_ref, &g);
        } else {
            crate::cpuq::place_wake(idx, &g);
        }
        crate::prof::stamp(26);
        g.insert(idx);
        crate::prof::stamp(27);
        drop(g);
        crate::prof::stamp(28);
        crate::prof::ctr(if prefer.is_some() { if target == unsafe { crate::cpu_id() } { 0 } else { 1 } } else { 2 });
        if target != unsafe { crate::cpu_id() } && crate::cpu_is_idle(target) {
            crate::prof::ctr(4);
            *kicks |= 1u64 << target;
        } else if prio != 0 && crate::rt::runs_below(target, prio) {
            *kicks |= 1u64 << target;
        }
    }

    /// Queue every task made Ready since the last drain (see
    /// `slot::drain_woken`), then kick the idle CPUs that got work (lane
    /// percpu phase 4: the wake's own target, not "some idle CPU").
    /// `sync`: the waker's CPU, for a single-wakee hand-off whose waker is
    /// expected to block (sync wake). Runs at the latest when the TASKS
    /// guard is released (`lockwatch`), so every wake is placed in the hold
    /// that made it.
    pub fn flush_woken_sync(&mut self, sync: Option<usize>) {
        if !crate::slot::woken_any() { return; }
        if crate::cpuq::held_here() != 0 { panic!("[SCHED] wake placement under an RQ lock"); }
        let mut kicks = 0u64;
        loop {
            let mut list = [0u16; 32];
            let mut n = 0usize;
            let mut more = false;
            crate::slot::drain_woken(|i| {
                if n < list.len() { list[n] = i as u16; n += 1; } else { more = true; crate::slot::requeue_woken(i); }
            });
            let prefer = if n == 1 && !more { sync } else { None };
            for k in 0..n { self.place_woken(list[k] as usize, prefer, &mut kicks); }
            if !more { break; }
        }
        while kicks != 0 {
            let c = kicks.trailing_zeros() as usize;
            kicks &= kicks - 1;
            crate::trigger_preempt(c);
        }
    }

    #[inline]
    pub fn flush_woken(&mut self) { self.flush_woken_sync(None); }

    /// sched_setaffinity changed slot `idx`'s mask (TASKS held): refresh the
    /// mirror, move it off a queue it may no longer be on, and make a
    /// running one reschedule so its switch-back migrates it.
    pub fn set_affinity(&mut self, idx: usize, m: u64) {
        if let Some(t) = self.tasks[idx].as_deref_mut() { t.affinity = m; }
        self.reaffine(idx);
    }

    fn reaffine(&mut self, idx: usize) {
        let Some(a) = self.tasks[idx].as_deref().map(|t| t.affinity) else { return };
        let s = &crate::slot::SCHED[idx];
        s.aff.store(a, Ordering::Relaxed);
        let mut g = crate::cpuq::lock_slot(idx);
        let run = s.on_cpu.load(Ordering::Acquire);
        if run != 0 {
            drop(g);
            let c = run as usize - 1;
            if !crate::slot::mask_allows(a, c) { crate::trigger_preempt(c); }
            return;
        }
        if s.on_rq.load(Ordering::Relaxed) == 0 || crate::slot::mask_allows(a, g.cpu()) { return; }
        let home = g.cpu();
        g.remove(idx);
        let target = Self::select_cpu(home, a);
        let src_ref = g.own_ref();
        drop(g);
        let mut d = crate::cpuq::lock(target);
        // Credit kept (slice-clamped), as in `place_woken` across queues.
        crate::cpuq::rebase_to(idx, src_ref, &d);
        d.insert(idx);
        drop(d);
        if crate::cpu_is_idle(target) { crate::trigger_preempt(target); }
    }

    /// Re-place a task (renice) against its own queue, with its new weight.
    pub fn place_home(&mut self, idx: usize) {
        let Some(w) = self.tasks[idx].as_deref().map(|t| t.weight) else { return };
        let g = crate::cpuq::lock_slot(idx);
        let s = &crate::slot::SCHED[idx];
        s.w_base.store(w.max(1), Ordering::Relaxed);
        s.weight.store(crate::cgweight::effective(w, s.m_cg.load(Ordering::Relaxed)), Ordering::Relaxed);
        crate::slot::place(idx, g.place_floor());
    }

    /// Task `idx` has another policy (`Task::sched`, TASKS held): its queue learns of it, and its CPU picks again.
    pub fn repolicy(&mut self, idx: usize) {
        let Some((p, w)) = self.tasks[idx].as_deref().map(|t| (t.sched, t.weight)) else { return };
        let s = &crate::slot::SCHED[idx];
        let mut g = crate::cpuq::lock_slot(idx);
        let was = s.rt.load(Ordering::Relaxed);
        let (rt, rr) = p.slot();
        // Nothing that the queue knows of has changed: the task keeps its place, or the call would be a way to a better one.
        if rt == was && (rr != 0) == (s.rr.load(Ordering::Relaxed) != 0) && w.max(1) == s.w_base.load(Ordering::Relaxed) { return; }
        let queued = g.remove(idx);
        s.rt.store(rt, Ordering::Relaxed);
        s.rr.store(rr, Ordering::Relaxed);
        s.rt_seq.store(0, Ordering::Relaxed);
        s.w_base.store(w.max(1), Ordering::Relaxed);
        s.weight.store(crate::cgweight::effective(w, s.m_cg.load(Ordering::Relaxed)), Ordering::Relaxed);
        // Back in the fair class: the time it had before the others is not held against it.
        if was != 0 && rt == 0 { s.vr.store(g.place_floor(), Ordering::Relaxed); }
        crate::slot::place(idx, g.place_floor());
        if queued { g.insert(idx); }
        let (c, runs) = (g.cpu(), s.on_cpu.load(Ordering::Acquire));
        drop(g);
        if runs != 0 { if was > rt { crate::trigger_preempt(runs as usize - 1); } }
        else if queued && rt != 0 && crate::rt::runs_below(c, rt) { crate::trigger_preempt(c); }
    }

    /// Rule R4 for a caller that must know the outcome: under TASKS and the
    /// task's queue lock, if `idx` is on a CPU return that CPU; else set its
    /// state to `new` and dequeue it (it cannot be dispatched again until a
    /// TASKS holder makes it Ready).
    pub fn try_park(&mut self, idx: usize, new: TaskState) -> Result<(), usize> {
        if crate::cpuq::held_here() != 0 { panic!("[SCHED] try_park under an RQ lock"); }
        let mut g = crate::cpuq::lock_slot(idx);
        if let Some(c) = crate::slot::on_cpu(idx) { return Err(c); }
        if let Some(t) = self.tasks[idx].as_deref_mut() { t.set_state_held(new); }
        g.remove(idx);
        g.note_leave(idx);
        Ok(())
    }

    /// Once-per-tick checker over every live task (see Q1–Q3 above), under
    /// TASKS and every queue lock (`guards`), plus the old full-scan duties:
    /// park-hint repair and the slot checks (state and dispatch mirrors,
    /// hung-ready watchdog).
    ///
    /// Looks at up to `CHECK_SLICE` tasks from bitmap word `from` on and returns
    /// the word to go on with, `None` at the end: the caller lets go of
    /// the locks between two slices. The queue lengths are compared only when one
    /// slice covered the whole table, as they change between two holds.
    pub fn check_all(&mut self, guards: &[Option<crate::cpuq::RqGuard>; crate::MAX_CPUS], from: usize) -> Option<usize> {
        let mut seen = 0usize;
        let mut next = None;
        let scan_ns = crate::monotonic_ns();
        let idle_cpu = crate::some_other_cpu_idle();
        let mut queued_total = [0u32; crate::MAX_CPUS];
        for w in from..OCC_WORDS {
            let mut bits = self.occupied[w];
            if seen + bits.count_ones() as usize > CHECK_SLICE { next = Some(w); break; }
            seen += bits.count_ones() as usize;
            while bits != 0 {
                let i = w * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let bit = 1u64 << (i % 64);
                let keys = self.ring_keys(i);
                if (0..RINGS).any(|r| LINKS[i][r].key() != keys[r]) {
                    LINK_BAD.fetch_add(1, Ordering::Relaxed);
                    self.set_rings(i, keys);
                }
                let t = match &self.tasks[i] { Some(t) => t, None => continue };
                crate::slot::scan_check(i, t, scan_ns, idle_cpu, super::quiesce_filtered(t.tgid, t.pid));
                if self.parked[w] & bit == 0 && wake_scannable(t) {
                    self.parked[w] |= bit; self.pw_sum[w / 64] |= 1u64 << (w % 64);
                    crate::lockwatch::note_ready_hint_miss();
                }
                let s = &crate::slot::SCHED[i];
                let r = s.on_rq.load(Ordering::Relaxed);
                if r != 0 {
                    let c = (r - 1) as usize;
                    match guards.get(c).and_then(|g| g.as_ref()) {
                        Some(g) if g.is_queued(i) => {
                            queued_total[c] += 1;
                            if s.q_gen.load(Ordering::Relaxed) != s.gen.load(Ordering::Relaxed) {
                                crate::slot::GEN_MISS.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        _ => { crate::slot::RQ_BAD.fetch_add(1, Ordering::Relaxed); }
                    }
                } else if t.state == TaskState::Ready && s.on_cpu.load(Ordering::Relaxed) == 0 {
                    if crate::slot::woken_pending(i) {
                        crate::slot::WOKEN_LATE.fetch_add(1, Ordering::Relaxed);
                    } else {
                        crate::slot::RQMISS.fetch_add(1, Ordering::Relaxed);
                        crate::slot::RQMISS_PID.store(t.pid, Ordering::Relaxed);
                        // Heal: placed when the caller releases TASKS.
                        crate::slot::mark_woken(i);
                    }
                }
            }
        }
        if from != 0 || next.is_some() { return next; }
        for c in 0..crate::MAX_CPUS {
            if let Some(g) = guards[c].as_ref() {
                if queued_total[c] != g.nr { crate::slot::RQ_BAD.fetch_add(1, Ordering::Relaxed); }
            }
        }
        None
    }

    pub fn get_mut(&mut self, idx: usize) -> Option<&mut Task> {
        self.tasks[idx].as_mut().map(|boxed_task| boxed_task.as_mut())
    }

    pub fn get(&self, idx: usize) -> Option<&Task> {
        self.tasks[idx].as_ref().map(|boxed_task| boxed_task.as_ref())
    }

    /// `Task::sig_kick` on every thread of group `tgid`: for writers of
    /// leader-held state every thread's signal check reads (the
    /// process-level pending set, `group_exit_owner`). `&self`: the hint is
    /// atomic and no scheduling state changes.
    pub fn sig_kick_group(&self, tgid: Pid) {
        for i in self.thread_slots(tgid) {
            if let Some(t) = self.tasks[i].as_deref() { t.sig_kick(); }
        }
    }

    pub fn iter_tasks(&self) -> impl Iterator<Item = &Task> { self.tasks.iter().filter_map(|t| t.as_deref()) }

    pub fn find_pid(&self, pid: Pid) -> Option<&Task> {
        let idx = self.find_pid_idx(pid)?;
        self.tasks[idx].as_deref()
    }

    /// The task in slot `idx` if it is `pid` (a slot found by `find_pid_idx`
    /// in this same hold).
    #[inline]
    pub fn task_at_mut(&mut self, idx: usize, pid: Pid) -> Option<&mut Task> {
        self.tasks.get_mut(idx)?.as_deref_mut().filter(|t| t.pid == pid)
    }

    pub fn find_pid_mut(&mut self, pid: Pid) -> Option<&mut Task> {
        let idx = self.find_pid_idx(pid)?;
        self.tasks[idx].as_deref_mut()
    }

    /// Slot of `pid`, from the authoritative pid index (each hit verified
    /// against the slot); pid 0, never indexed, is scanned for.
    #[inline]
    pub fn find_pid_idx(&self, pid: Pid) -> Option<usize> {
        if pid == 0 { return self.scan_pid(pid); }
        match self.index_lookup(pid) {
            Some(i) if self.tasks[i].as_ref().map_or(false, |t| t.pid == pid) => Some(i),
            Some(_) => self.scan_pid(pid),
            None => None,
        }
    }

    /// Is thread group `tgid` ending with every thread running its own exit (`killunwind`)?
    #[inline]
    pub fn group_dying(&self, tgid: Pid) -> bool { self.find_pid(tgid).map_or(false, |l| l.group_dying != 0) }

    /// The task in `idx` has just been marked Blocked on `port` by itself. If its process was killed after the wait looked for a
    /// kill, the wake of the kill came too early: this sleep returns at once, as `schedule()` does on Linux for a sleeper with a
    /// signal. Until the task has been told of the kill (`killunwind::note_looked`), and at most `KILL_WAKES` times, or a wait
    /// that never looks would spin. The sleeping locks are left out: they look after their prepare step, or not at all.
    fn end_wait_if_dying(&mut self, idx: usize, port: u32) {
        const KILL_WAKES: u8 = 16;
        if !crate::killunwind::ever_on() || port == crate::KWAIT_CHANNEL { return; }
        let Some(t) = self.get(idx) else { return };
        if t.exiting || t.sig_hint.load(Ordering::Relaxed) == 0 || !self.group_dying(t.tgid) { return; }
        // Writing the core file: only a SIGKILL ends its waits (`coredump`).
        if self.find_pid(t.tgid).is_some_and(|l| crate::coredump::is_dumper(l, t.pid)) && !crate::coredump::interrupted(self, t.tgid) { return; }
        let seen = &crate::slot::SCHED[idx].kill_seen;
        let n = seen.load(Ordering::Relaxed);
        if n >= KILL_WAKES { return; }
        seen.store(n + 1, Ordering::Relaxed);
        if let Some(t) = self.get_mut(idx) { t.set_state(TaskState::Ready); }
    }

    /// Block the task with `pid`, recording the port it is waiting on.
    pub fn block_on_port(&mut self, pid: Pid, port: u32) {
        // IPC/generic waiters are woken by an untagged `unblock_port`; register
        // the broadcast mask so a tagged poll-wake also always reaches them.
        self.block_on_port_until(pid, port, u64::MAX, crate::POLL_TAG_ALL);
    }

    /// Block the task with `pid` on `port`, recording its wake deadline
    /// (absolute `monotonic_ns()`; `u64::MAX` = none) and its poll interest-set `mask`
    /// (see `poll_tag`; `POLL_TAG_ALL` = broadcast). All three are set
    /// atomically with `state`/`blocked_on` under the one RUN_QUEUE hold so the
    /// poll-deadline tick and `unblock_port_tagged` see a consistent snapshot,
    /// and so no window exists in which `blocked_on == POLL_WAIT_CHANNEL` is
    /// visible with a stale `poll_mask`.
    pub fn block_on_port_until(&mut self, pid: Pid, port: u32, deadline: u64, mask: u64) {
        let Some(idx) = self.find_pid_idx(pid) else { return };
        { self.parked[idx / 64] |= 1u64 << (idx % 64); self.pw_sum[idx / 4096] |= 1u64 << ((idx / 64) % 64); }
        self.pk_port[idx] = port;
        self.pk_mask[idx] = mask;
        self.pk_deadline[idx] = deadline;
        self.wd_mask[idx / 64] |= mask;
        self.dl_note(idx, deadline);
        self.pk_kb[idx] = 0;
        self.wx_sync(idx);
        if let Some(task) = self.get_mut(idx) {
            task.set_state(TaskState::Blocked);
            task.blocked_on    = Some(port);
            task.poll_deadline = deadline;
            task.poll_mask     = mask;
            task.poll_kbits    = 0;
            task.poll_nfp      = 0;
            task.poll_nx       = 0;
        }
        self.end_wait_if_dying(idx, port);
    }

    /// `block_on_port_until` with the exact-key refinement of `mask` (see
    /// `crate::PollSet`): `kbits` are the bits only keyed interests explain,
    /// `fps` their fingerprints. More fingerprints than fit leave every keyed
    /// bit unrefined (safe: refinement only ever removes wakes).
    pub fn block_on_port_until_keyed(&mut self, pid: Pid, port: u32, deadline: u64,
                                     mask: u64, kbits: u64, fps: &[u16], fks: &[u64], xk: &[u64]) {
        let Some(idx) = self.find_pid_idx(pid) else { return };
        // This park overwrites `poll_fps`, which a listener's filter shares:
        // a poll()/select()/other-instance park ends the listener.
        self.listening[idx / 64] &= !(1u64 << (idx % 64));
        { self.parked[idx / 64] |= 1u64 << (idx % 64); self.pw_sum[idx / 4096] |= 1u64 << ((idx / 64) % 64); }
        self.pk_port[idx] = port;
        self.pk_mask[idx] = mask;
        self.pk_deadline[idx] = deadline;
        self.wd_mask[idx / 64] |= mask;
        self.dl_note(idx, deadline);
        if let Some(task) = self.get_mut(idx) {
            task.listen.on     = false;
            task.listen.ring   = crate::WakeRing::EMPTY;
            task.set_state(TaskState::Blocked);
            task.blocked_on    = Some(port);
            task.poll_deadline = deadline;
            task.poll_mask     = mask;
            crate::put_xkeys(&mut task.poll_xkeys, &mut task.poll_nx, xk);
            if fps.len() <= crate::POLL_FP_MAX && kbits != 0 {
                task.poll_fps[..fps.len()].copy_from_slice(fps);
                task.poll_fks[..fks.len()].copy_from_slice(fks);
                task.poll_nfp   = fps.len() as u16;
                task.poll_kbits = kbits & mask;
            } else {
                task.poll_kbits = 0;
                task.poll_nfp   = 0;
            }
        }
        if fps.len() <= crate::POLL_FP_MAX && kbits != 0 {
            self.fpb[idx] = fp_bloom(fps);
            self.pk_kb[idx] = kbits & mask;
        } else {
            self.pk_kb[idx] = 0;
        }
        self.wx_sync(idx);
        self.end_wait_if_dying(idx, port);
    }

    /// Start listening (see `crate::poll_listen_begin`); returns the new id.
    pub fn listen_begin(&mut self, pid: Pid, mask: u64, kbits: u64, fps: &[u16], fks: &[u64], xk: &[u64]) -> u32 {
        let Some(idx) = self.find_pid_idx(pid) else { return 0 };
        let mask = if mask == 0 { crate::POLL_TAG_ALL } else { mask };
        { self.listening[idx / 64] |= 1u64 << (idx % 64); self.pw_sum[idx / 4096] |= 1u64 << ((idx / 64) % 64); }
        self.ls_mask[idx] = mask;
        self.ls_install_mirror(idx, mask, kbits, fps);
        match self.tasks[idx].as_deref_mut() {
            Some(t) => {
                Self::listen_install(t, mask, kbits, fps, fks, xk);
                t.listen.on   = true;
                t.listen.id   = t.listen.id.wrapping_add(1);
                t.listen.ring = crate::WakeRing::EMPTY;
                t.listen.id
            }
            None => 0,
        }
    }

    /// The wake-index side of `listen_install` (same condition), then
    /// `wx_sync`.
    fn ls_install_mirror(&mut self, idx: usize, mask: u64, kbits: u64, fps: &[u16]) {
        if fps.len() <= crate::POLL_FP_MAX && kbits != 0 {
            self.fpb[idx] = fp_bloom(fps);
            self.ls_kb[idx] = kbits & mask;
        } else {
            self.ls_kb[idx] = 0;
        }
        self.wx_sync(idx);
    }

    /// The mask slot `i` is indexed under (see `wx_row`): its park mirror
    /// when that names the poll channel, OR its listener filter.
    #[inline]
    fn row_mask(&self, i: usize) -> u64 {
        let p = if self.pk_port[i] == crate::POLL_WAIT_CHANNEL { self.pk_mask[i] } else { 0 };
        let l = if self.listening[i / 64] & (1u64 << (i % 64)) != 0 { self.ls_mask[i] } else { 0 };
        if p == crate::POLL_TAG_ALL || l == crate::POLL_TAG_ALL { crate::POLL_TAG_ALL } else { p | l }
    }

    /// Bring slot `i`'s wake-index rows in line with `row_mask(i)`. Costs the
    /// bits that changed: nothing for a re-park with the same filter.
    fn wx_sync(&mut self, i: usize) {
        let new = self.row_mask(i);
        let old = self.wx_mask[i];
        let (w, b) = (i / 64, 1u64 << (i % 64));
        if new != old {
            self.wx_mask[i] = new;
            let oa = old == crate::POLL_TAG_ALL;
            let na = new == crate::POLL_TAG_ALL;
            if oa != na {
                if na { self.wx_all.set(w, b) } else { self.wx_all.clear(w, b) }
            }
            let ob = if oa { 0 } else { old };
            let nb = if na { 0 } else { new };
            let mut clr = ob & !nb;
            while clr != 0 { let k = clr.trailing_zeros() as usize; clr &= clr - 1; self.wx_row[k].clear(w, b) }
            let mut set = nb & !ob;
            while set != 0 { let k = set.trailing_zeros() as usize; set &= set - 1; self.wx_row[k].set(w, b) }
        }
        // Keyed-wake index (see `ux_row`). A broadcast slot is in `wx_all`.
        let un = if new == crate::POLL_TAG_ALL { 0 } else { self.unref_mask(i) };
        let ou = self.wx_um[i];
        if un != ou {
            self.wx_um[i] = un;
            let mut d = un ^ ou;
            while d != 0 {
                let k = d.trailing_zeros() as usize; d &= d - 1;
                if un & (1u64 << k) != 0 { self.ux_row[k].set(w, b) } else { self.ux_row[k].clear(w, b) }
            }
        }
        let kb = if new != crate::POLL_TAG_ALL && new & !un != 0 { self.fpb[i] } else { [0; 4] };
        if kb != self.kx_bl[i] {
            for j in 0..4 {
                let mut d = kb[j] ^ self.kx_bl[i][j];
                while d != 0 {
                    let k = d.trailing_zeros() as usize; d &= d - 1;
                    if kb[j] & (1u64 << k) != 0 { self.kx_row[j * 64 + k].set(w, b) } else { self.kx_row[j * 64 + k].clear(w, b) }
                }
            }
            self.kx_bl[i] = kb;
        }
    }

    /// The bits of `row_mask(i)` some UNREFINED interest explains: a keyed
    /// wake on one of them reaches slot `i` whatever the key (the park part
    /// outside `pk_kb`, the listener part outside `ls_kb`).
    #[inline]
    fn unref_mask(&self, i: usize) -> u64 {
        let p = if self.pk_port[i] == crate::POLL_WAIT_CHANNEL { self.pk_mask[i] } else { 0 };
        let l = if self.listening[i / 64] & (1u64 << (i % 64)) != 0 { self.ls_mask[i] } else { 0 };
        (p & !self.pk_kb[i]) | (l & !self.ls_kb[i])
    }

    /// Keyed-wake candidates of occupancy word `w` for a key with bloom bit
    /// index `k` and fingerprint `fp` (see `ux_row`).
    #[inline]
    fn kx_cand(&self, w: usize, k: usize, fp: u16) -> u64 {
        self.wx_all.word(w) | self.ux_row[k].word(w) | (self.wx_row[k].word(w) & self.kx_row[(fp & 255) as usize].word(w))
    }

    /// The occupancy words `sw * 64 ..` that can hold a candidate of a narrow
    /// wake (`tag`, or the keyed index `kidx`): what the wake walk computes per
    /// word, on the summaries. A word left out has no candidate; one kept may
    /// have none.
    #[inline]
    fn cand_words(&self, sw: usize, tag: u64, kidx: Option<(usize, u16)>) -> u64 {
        let mut c = self.wx_all.sum(sw);
        if let Some((k, fp)) = kidx {
            return c | self.ux_row[k].sum(sw) | (self.wx_row[k].sum(sw) & self.kx_row[(fp & 255) as usize].sum(sw));
        }
        let mut t = tag;
        while t != 0 { let k = t.trailing_zeros() as usize; t &= t - 1; c |= self.wx_row[k].sum(sw); }
        c
    }

    fn listen_install(t: &mut Task, mask: u64, kbits: u64, fps: &[u16], fks: &[u64], xk: &[u64]) {
        t.listen.mask = mask;
        crate::put_xkeys(&mut t.listen.xkeys, &mut t.listen.nx, xk);
        if fps.len() <= crate::POLL_FP_MAX && kbits != 0 {
            t.poll_fps[..fps.len()].copy_from_slice(fps);
            t.poll_fks[..fks.len()].copy_from_slice(fks);
            t.listen.nfp   = fps.len() as u16;
            t.listen.kbits = kbits & mask;
        } else {
            t.listen.nfp   = 0;
            t.listen.kbits = 0;
        }
    }

    fn listener(&self, pid: Pid, id: u32) -> Option<usize> {
        let idx = self.find_pid_idx(pid)?;
        let t = self.tasks[idx].as_deref()?;
        if t.listen.on && t.listen.id == id && self.listening[idx / 64] & (1u64 << (idx % 64)) != 0 {
            Some(idx)
        } else { None }
    }

    /// See `crate::poll_listen_update`.
    pub fn listen_update(&mut self, pid: Pid, id: u32, mask: u64, kbits: u64, fps: &[u16], fks: &[u64], xk: &[u64])
        -> Option<crate::WakeRing>
    {
        let idx = self.listener(pid, id)?;
        let mask = if mask == 0 { crate::POLL_TAG_ALL } else { mask };
        self.ls_mask[idx] = mask;
        self.ls_install_mirror(idx, mask, kbits, fps);
        let t = self.tasks[idx].as_deref_mut()?;
        Self::listen_install(t, mask, kbits, fps, fks, xk);
        Some(core::mem::replace(&mut t.listen.ring, crate::WakeRing::EMPTY))
    }

    /// See `crate::poll_listen_take`.
    pub fn listen_take(&mut self, pid: Pid, id: u32) -> Option<crate::WakeRing> {
        let idx = self.listener(pid, id)?;
        let t = self.tasks[idx].as_deref_mut()?;
        Some(core::mem::replace(&mut t.listen.ring, crate::WakeRing::EMPTY))
    }

    /// See `crate::poll_listen_park`: park with the listener's filter iff its
    /// ring is empty, in this one hold.
    pub fn listen_park(&mut self, pid: Pid, id: u32, deadline: u64) -> crate::ListenPark {
        let Some(idx) = self.listener(pid, id) else { return crate::ListenPark::Off };
        let port = crate::POLL_WAIT_CHANNEL;
        let mask = self.ls_mask[idx];
        {
            let Some(t) = self.tasks[idx].as_deref_mut() else { return crate::ListenPark::Off };
            if !t.listen.ring.is_empty() {
                return crate::ListenPark::Taken(core::mem::replace(&mut t.listen.ring, crate::WakeRing::EMPTY));
            }
        }
        // No mailbox survives into this park (lane percpu4): the owner runs,
        // so no Blocked -> Ready writer can race this clear.
        crate::slot::listen_mail_clear(idx);
        { self.parked[idx / 64] |= 1u64 << (idx % 64); self.pw_sum[idx / 4096] |= 1u64 << ((idx / 64) % 64); }
        self.pk_port[idx] = port;
        self.pk_mask[idx] = mask;
        self.pk_deadline[idx] = deadline;
        self.wd_mask[idx / 64] |= mask;
        self.dl_note(idx, deadline);
        self.pk_kb[idx] = self.ls_kb[idx];
        self.wx_sync(idx);
        if let Some(t) = self.get_mut(idx) {
            t.set_state(TaskState::Blocked);
            t.blocked_on    = Some(port);
            t.poll_deadline = deadline;
            t.poll_mask     = mask;
            t.poll_kbits    = t.listen.kbits;
            t.poll_nfp      = t.listen.nfp;
            t.poll_xkeys    = t.listen.xkeys;
            t.poll_nx       = t.listen.nx;
            t.listen.parked = true;
        }
        self.end_wait_if_dying(idx, port);
        crate::ListenPark::Parked
    }

    /// See `crate::poll_listen_end`.
    pub fn listen_end(&mut self, pid: Pid) {
        let Some(idx) = self.find_pid_idx(pid) else { return };
        self.listening[idx / 64] &= !(1u64 << (idx % 64));
        self.wx_sync(idx);
        if let Some(t) = self.tasks[idx].as_deref_mut() {
            t.listen.on   = false;
            t.listen.ring = crate::WakeRing::EMPTY;
        }
    }

    /// Does a wake (`tag`; for a keyed wake `tag == poll_key_bit(key)`) pass
    /// `t`'s listener filter? The park filter's rule (see
    /// `unblock_port_tagged_inner`), on the listener's own mask and kbits.
    #[inline]
    fn listen_match(t: &Task, tag: u64, exclusive: bool, key: Option<u64>) -> bool {
        let l = &t.listen;
        if !l.on || (l.mask & tag == 0 && tag != crate::POLL_TAG_ALL) { return false; }
        if exclusive && l.mask == crate::POLL_TAG_ALL { return false; }
        match key {
            Some(k) if l.kbits & tag != 0 => {
                crate::fp_has_key(&t.poll_fps[..l.nfp as usize], &t.poll_fks, k)
            }
            _ => true,
        }
    }

    /// Record a wake that passed `listen_match` in `t`'s ring.
    #[inline]
    fn listen_record(t: &mut Task, tag: u64, key: Option<u64>) {
        match key {
            Some(k) => t.listen.ring.push_key(k),
            None => {
                let m = if tag == crate::POLL_TAG_ALL { tag } else { tag & t.listen.mask };
                t.listen.ring.push_tags(m);
            }
        }
    }

    /// Record the timerfd expiries of one deadline pass that `t`'s listener
    /// filter matches: their exact keys when the pass has them all, else
    /// their bits.
    fn listen_record_tfd(t: &mut Task, timerfd_tags: u64, keys: Option<&[u64]>) {
        if !t.listen.on { return; }
        let hit = t.listen.mask & timerfd_tags;
        if hit == 0 { return; }
        match keys {
            Some(ks) => {
                for &k in ks {
                    let b = crate::poll_key_bit(k);
                    if b & hit == 0 { continue; }
                    if b & t.listen.kbits != 0
                        && !crate::fp_has_key(&t.poll_fps[..t.listen.nfp as usize], &t.poll_fks, k) { continue; }
                    t.listen.ring.push_key(k);
                }
            }
            None => t.listen.ring.push_tags(if timerfd_tags == crate::POLL_TAG_ALL { timerfd_tags } else { hit }),
        }
    }

    /// `pid` parked in a timed futex wait (`poll_deadline` set, not on a
    /// port): the deadline tick must find it. See `parked`.
    pub fn note_timed_wait(&mut self, pid: Pid) {
        if let Some(idx) = self.find_pid_idx(pid) { self.note_timed_wait_idx(idx); }
    }

    /// [`note_timed_wait`](Self::note_timed_wait) for a slot the caller
    /// already looked up (futex commit, lane playcost6).
    pub fn note_timed_wait_idx(&mut self, idx: usize) {
        {
            { self.parked[idx / 64] |= 1u64 << (idx % 64); self.pw_sum[idx / 4096] |= 1u64 << ((idx / 64) % 64); }
            self.wd_mask[idx / 64] |= self.pk_mask[idx];
            if let Some(t) = self.tasks[idx].as_deref() {
                let d = t.poll_deadline;
                self.pk_deadline[idx] = d;
                self.dl_note(idx, d);
            }
        }
    }

    /// Wake all tasks blocked on `port`.  Returns the number woken so the
    /// caller can kick an idle CPU when work became available.
    pub fn unblock_port(&mut self, port: u32) -> usize {
        // Broadcast: `POLL_TAG_ALL` intersects every non-zero `poll_mask`, and
        // an IPC waiter's mask is `POLL_TAG_ALL`, so this is exactly the old
        // wake-everyone behaviour.
        self.unblock_port_tagged(port, crate::POLL_TAG_ALL)
    }

    /// Wake tasks blocked on `port` whose `poll_mask` intersects `tag`. IPC
    /// waiters carry `poll_mask == POLL_TAG_ALL` and so are matched by any
    /// non-zero tag; a poll waiter carries the OR of its interests' tags. On
    /// wake the mask is reset to `POLL_TAG_ALL` so a future non-poll block
    /// (which does not go through `block_on_port_until` — e.g. nothing) can
    /// never inherit a stale narrow value; the read here is under the same lock
    /// that the write in `block_on_port_until` took, with `blocked_on` and
    /// `Blocked` both still true, so the value is always the one this park set.
    pub fn unblock_port_tagged(&mut self, port: u32, tag: u64) -> usize {
        self.unblock_port_tagged_inner(port, tag, false, None)
    }

    /// Keyed wake (see `crate::wake_poll_key`): like `unblock_port_tagged`
    /// with `poll_key_bit(key)`, except that a task whose `poll_kbits` holds
    /// that bit is woken only if one of its fingerprints is the key's.
    pub fn unblock_port_keyed(&mut self, port: u32, key: u64) -> usize {
        self.unblock_port_tagged_inner(port, crate::poll_key_bit(key), false, Some(key))
    }

    /// `unblock_port_tagged` that does NOT reach broadcast-mask
    /// (`POLL_TAG_ALL`) waiters: only tasks whose own narrow mask names `tag`.
    /// Sound only for a tag no broadcast-mask park can be waiting on — see
    /// `crate::try_wake_poll_exclusive`.
    pub fn unblock_port_exclusive(&mut self, port: u32, tag: u64) -> usize {
        self.unblock_port_tagged_inner(port, tag, true, None)
    }

    /// `unblock_port_exclusive` with the keyed refinement of `unblock_port_keyed`.
    pub fn unblock_port_exclusive_keyed(&mut self, port: u32, key: u64) -> usize {
        self.unblock_port_tagged_inner(port, crate::poll_key_bit(key), true, Some(key))
    }

    fn unblock_port_tagged_inner(&mut self, port: u32, tag: u64, exclusive: bool,
                                 key: Option<u64>) -> usize {
        let mut woken = 0;
        let mut allmask = 0u32;
        let poll_port = port == crate::POLL_WAIT_CHANNEL;
        if poll_port { crate::bump_poll_wake_epoch(); }
        // EPOLLEXCLUSIVE: a parker that holds `key` only through exclusive
        // registrations is woken only if no such parker was woken yet by
        // this wake (Linux: the first exclusive entry ends the walk).
        let mut excl_taken = false;
        // Wake index (see `wx_row`): a narrow wake on the poll channel visits
        // only the slots indexed under one of its bits or under the
        // broadcast mask; a keyed one then drops refined fingerprint misses
        // by the mirrors, without a Task dereference.
        let mode = WAKE_IDX.load(Ordering::Relaxed);
        let narrow = poll_port && tag != crate::POLL_TAG_ALL && tag.count_ones() <= WX_MAX_BITS;
        let use_idx = narrow && mode == 1;
        let verify = narrow && mode == 2;
        let kfp = key.map(crate::poll_key_fp);
        // Keyed: one bloom bit (`poll_key_bit`), the narrower keyed index.
        let kidx = match kfp { Some(fp) if narrow && tag.count_ones() == 1 => Some((tag.trailing_zeros() as usize, fp)), _ => None };
        let (mut visited, mut derefs, mut mskip, mut misses) = (0u32, 0u32, 0u32, 0u32);
        for sw in 0..OCC_WORDS / 64 {
         let mut sm = self.pw_sum[sw];
         if sm == 0 { continue; }
         // Skip the words without a candidate; the check mode walks them and
         // counts what the summaries would have lost.
         // One busy word is looked at sooner than ruled out.
         let near = if verify || (use_idx && sm & (sm - 1) != 0) { self.cand_words(sw, tag, kidx) } else { !0 };
         if use_idx { sm &= near; }
         while sm != 0 {
          let w = sw * 64 + sm.trailing_zeros() as usize;
          sm &= sm - 1;
          let lwords = if poll_port { self.listening[w] } else { 0 };
          let mut bits = (self.parked[w] | lwords) & self.occupied[w];
          if bits == 0 {
              if self.parked[w] | self.listening[w] == 0 { self.pw_sum[sw] &= !(1u64 << (w % 64)); }
              continue;
          }
          let cand = if !(use_idx || verify) { !0 } else if near & (1u64 << (w % 64)) == 0 { 0 } else if let Some((k, fp)) = kidx {
              self.kx_cand(w, k, fp)
          } else {
              let mut c = self.wx_all.word(w);
              let mut t = tag;
              while t != 0 { let k = t.trailing_zeros() as usize; t &= t - 1; c |= self.wx_row[k].word(w); }
              c
          };
          if use_idx { bits &= cand; }
          while bits != 0 {
            let i = w * 64 + bits.trailing_zeros() as usize;
            bits &= bits - 1;
            visited += 1;
            let b = 1u64 << (i % 64);
            // Park-mirror prefilter: a task parked on `port` registered it
            // (and its mask, or a superset after widening) here.
            let pm = self.parked[w] & b != 0 && self.pk_port[i] == port
                && (self.pk_mask[i] & tag != 0 || tag == crate::POLL_TAG_ALL);
            let lm = lwords & b != 0
                && (self.ls_mask[i] & tag != 0 || tag == crate::POLL_TAG_ALL);
            if !pm && !lm { continue; }
            // Mirror refinement of a keyed wake: a refined bit whose
            // fingerprint bloom lacks the key cannot match (see `fpb`).
            let (pm_ok, lm_ok) = match kfp {
                Some(fp) if narrow => {
                    let bh = fp_bloom_has(&self.fpb[i], fp);
                    (pm && (self.pk_kb[i] & tag == 0 || bh) && cand & b != 0,
                     lm && (self.ls_kb[i] & tag == 0 || bh) && cand & b != 0)
                }
                _ => (pm && cand & b != 0, lm && cand & b != 0),
            };
            let (pm, lm) = if use_idx {
                if pm && !pm_ok { mskip += 1; }
                (pm_ok, lm_ok)
            } else { (pm, lm) };
            if !pm && !lm { continue; }
            derefs += 1;
            if let Some(task) = self.tasks[i].as_deref_mut() {
                // A listener records the wake whatever its state (parked
                // here, running, or blocked elsewhere): see `PollListen`.
                if lm && Self::listen_match(task, tag, exclusive, key) {
                    if verify && !lm_ok { misses += 1; }
                    Self::listen_record(task, tag, key);
                }
                if !pm { continue; }
                if !wake_scannable(task) { self.parked[w] &= !b; continue; }
                if task.blocked_on == Some(port) && task.state == TaskState::Blocked
                    && ((task.poll_mask & tag) != 0 || tag == crate::POLL_TAG_ALL)
                    && !(exclusive && task.poll_mask == crate::POLL_TAG_ALL)
                    && match key {
                        // Keyed wake on a bit only keyed interests explain:
                        // deliver on a fingerprint match only.
                        Some(k) if task.poll_kbits & tag != 0 => {
                            let hit = crate::fp_has_key(&task.poll_fps[..task.poll_nfp as usize], &task.poll_fks, k);
                            let c = if hit { &crate::wakestat::KEY_FP_HIT } else { &crate::wakestat::KEY_SKIPPED };
                            c.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                            hit
                        }
                        Some(_) => {
                            crate::wakestat::KEY_UNREFINED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                            true
                        }
                        None => true,
                    } {
                    if verify && !pm_ok { misses += 1; }
                    if let Some(k) = key {
                        if task.poll_nx != 0 && task.poll_xkeys[..task.poll_nx as usize].contains(&k) {
                            if excl_taken {
                                crate::wakestat::EXCL_SKIPPED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                                continue;
                            }
                            excl_taken = true;
                        }
                    }
                    if task.poll_mask == crate::POLL_TAG_ALL { allmask += 1; }
                    if crate::gdwake::log_enabled() && task.poll_mask.count_ones() <= 2 && task.poll_mask != crate::POLL_TAG_ALL {
                        let kind = match key {
                            Some(_) if task.poll_kbits & tag != 0 => "key-fp",
                            Some(_) => "key-unrefined",
                            None => "bits",
                        };
                        crate::gdwake::log_wake(task.pid as u32, task.tgid as u32,
                            task.poll_mask, tag, key, kind, crate::current_pid() as u32);
                    }
                    if crate::gdwake::enabled() {
                        crate::gdwake::mark(task.pid, crate::gdwake::SITE.load(core::sync::atomic::Ordering::Relaxed));
                    }
                    task.set_state(TaskState::Ready);
                    task.blocked_on    = None;
                    task.poll_deadline = u64::MAX;
                    task.poll_mask     = crate::POLL_TAG_ALL;
                    task.poll_wakes    = task.poll_wakes.wrapping_add(1);
                    woken += 1;
                }
            }
          }
         }
        }
        crate::prof::stamp(18);
        if poll_port && tag != crate::POLL_TAG_ALL {
            crate::wakestat::note_scan(use_idx, visited, derefs, woken as u32, mskip, misses);
        }
        if poll_port && key.is_some() {
            use crate::playstat as ps;
            ps::KW_CALLS.fetch_add(1, Ordering::Relaxed);
            ps::KW_SLOTS.fetch_add(visited as u64, Ordering::Relaxed);
            ps::KW_DEREF.fetch_add(derefs as u64, Ordering::Relaxed);
            if !(use_idx && kidx.is_some()) { ps::KW_FULL.fetch_add(1, Ordering::Relaxed); }
        }
        if crate::gdwake::enabled() {
            crate::gdwake::SITE.store(crate::gdwake::UNATTRIBUTED, core::sync::atomic::Ordering::Relaxed);
        }
        crate::wakestat::LAST_ALLMASK.store(allmask, core::sync::atomic::Ordering::Relaxed);
        if woken > 0 && !self.defer_flush { self.flush_woken(); }
        crate::prof::stamp(19);
        woken
    }

    /// Wake `pid` if it is parked on the kernel wait channel
    /// (`crate::KWAIT_CHANNEL`, used by `ksync`). Returns true if it was
    /// made Ready. A task that is not parked there (still running between
    /// prepare and commit is impossible: prepare publishes Blocked first) is
    /// left alone; its waiter loop re-checks its condition anyway.
    pub fn wake_kwaiter(&mut self, pid: Pid) -> bool {
        match self.find_pid_mut(pid) {
            Some(task) if task.state == TaskState::Blocked
                && task.blocked_on == Some(crate::KWAIT_CHANNEL) => {
                task.set_state(TaskState::Ready);
                task.blocked_on    = None;
                task.poll_deadline = u64::MAX;
                task.poll_mask     = crate::POLL_TAG_ALL;
                self.flush_woken();
                true
            }
            _ => false,
        }
    }

    /// Wake every task parked on the kernel wait channel (the fallback when a
    /// deferred-wake record overflowed: spurious wakes are harmless, every
    /// `ksync` waiter loops on its condition).
    pub fn wake_all_kwaiters(&mut self) -> usize {
        let mut woken = 0;
        for i in self.parked_slots() {
            if let Some(task) = self.tasks[i].as_deref_mut() {
                if task.state == TaskState::Blocked && task.blocked_on == Some(crate::KWAIT_CHANNEL) {
                    task.set_state(TaskState::Ready);
                    task.blocked_on    = None;
                    task.poll_deadline = u64::MAX;
                    task.poll_mask     = crate::POLL_TAG_ALL;
                    woken += 1;
                }
            }
        }
        if woken > 0 { self.flush_woken(); }
        woken
    }

    /// See `crate::widen_poll_masks`: OR `add` into the `poll_mask` of every
    /// task Blocked on `port` whose mask intersects `match_tag`.
    ///
    /// A poll-wake LISTENER's filter (`ls_mask`, `Task::listen`) is NOT
    /// widened. A park mask is rebuilt from scratch at every park, so a
    /// widening lasts one sleep; a listener's filter is rebuilt only when one
    /// of its answers changes, so a widening stuck to it for good. `match_tag`
    /// is an instance's self tag, a bloom bit the filters of unrelated
    /// instances share, and musl's poll() is an epoll instance with an ADD
    /// per fd per call: every ADD of a broadcast-tagged fd anywhere turned
    /// such listeners into `POLL_TAG_ALL` listeners, woken by every wake in
    /// the system and re-probing everything each time (desktop A/B
    /// 2026-10-17: idle COSMIC clients at 0.1-1 s of kernel CPU per 12 s,
    /// ~10x the woken count of the legacy loop).
    /// Nothing is lost without it: the instance's own listeners re-read the
    /// interest list at every pass (the ADD bumped `EPOLL_CTL_GEN` before
    /// this, which a parking listener re-checks after parking), and a parked
    /// one is widened below like any parked task, with `add` noted in its
    /// ring so the wake the widening lets through re-probes only what it can
    /// concern (the new interest is unprobed, so it always is).
    pub fn widen_port_masks(&mut self, port: u32, match_key: u64, add: u64) {
        let match_tag = crate::poll_key_bit(match_key);
        let fp = crate::poll_key_fp(match_key);
        // No wake epoch bump: widening concerns parkers holding an epoll
        // instance's tag, and a poll() set holding an epoll fd re-checks
        // EPOLL_CTL_GEN instead (every widening follows an epoll_ctl).
        // Keyed index (lane playcost4, see `ux_row`): on the poll channel
        // visit only the parkers that can hold the instance's key; elsewhere
        // (and with `sched.wakeidx` != 1) the parked set.
        let use_idx = port == crate::POLL_WAIT_CHANNEL && WAKE_IDX.load(Ordering::Relaxed) == 1;
        let mk = match_tag.trailing_zeros() as usize;
        let mut visited = 0u64;
        for w in 0..OCC_WORDS {
          let mut bits = self.parked[w] & self.occupied[w];
          if bits == 0 { continue; }
          if use_idx { bits &= self.kx_cand(w, mk, fp); }
          while bits != 0 {
            let i = w * 64 + bits.trailing_zeros() as usize;
            bits &= bits - 1;
            visited += 1;
            // Park-mirror prefilter (lane playcost): the invariant the wake
            // walk already relies on (`unblock_port_tagged_inner`) - a task
            // parked on `port` registered `pk_port`/`pk_mask` (a superset of
            // its mask) at park time, and every path that changes its mask
            // out of band also takes it off the port. Skips the Task
            // dereference (a cache miss each) for parkers that cannot hold
            // the instance's bit: widening walked every parked Firefox
            // thread under TASKS, ~15 us per epoll_ctl on the laptop.
            if self.pk_port[i] != port || self.pk_mask[i] & match_tag == 0
                || (self.pk_kb[i] & match_tag != 0 && !fp_bloom_has(&self.fpb[i], fp)) {
                crate::playstat::WIDEN_SKIP.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            crate::playstat::WIDEN_DEREF.fetch_add(1, Ordering::Relaxed);
            if let Some(task) = self.tasks[i].as_deref_mut() {
                // The parker must watch the instance itself, not only share
                // its bit: a refined bit needs the key's fingerprint.
                if task.blocked_on == Some(port) && task.state == TaskState::Blocked
                    && (task.poll_mask & match_tag) != 0
                    && (task.poll_kbits & match_tag == 0
                        || crate::fp_has_key(&task.poll_fps[..task.poll_nfp as usize], &task.poll_fks, match_key)) {
                    task.poll_mask |= add;
                    self.pk_mask[i] |= add;
                    self.wd_mask[i / 64] |= add;
                    // The added interest's key is unknown here: its bits must
                    // not be refined.
                    task.poll_kbits &= !add;
                    if port == crate::POLL_WAIT_CHANNEL && task.listen.on {
                        task.listen.ring.push_tags(add);
                    }
                } else { continue; }
            } else { continue; }
            self.pk_kb[i] &= !add;
            self.wx_sync(i);
          }
        }
        crate::playstat::WIDEN_CALLS.fetch_add(1, Ordering::Relaxed);
        crate::playstat::WIDEN_SLOTS.fetch_add(visited, Ordering::Relaxed);
        if !use_idx { crate::playstat::WIDEN_FULL.fetch_add(1, Ordering::Relaxed); }
    }

    /// Poll-deadline tick service: wake every task on `port` whose
    /// `poll_deadline` is due (`<= now`), and every poller whose interest mask
    /// names a timerfd that expired on this pass (`timerfd_tags`, an OR of
    /// `poll_tag(TIMERFD, slot)`; a broadcast-mask waiter always matches).
    /// This used to wake EVERY parked poller on any timerfd expiry: on the
    /// idle COSMIC desktop that was ~100 threads re-probing their epoll sets
    /// at each of the ~6.6 expiries a second — most of the guest's wakeups.
    /// Returns
    /// `(earliest_remaining_deadline, woken)` so the caller can republish the
    /// exact next deadline (no single-global clobber) and kick an idle CPU.
    /// The whole scan runs under one RUN_QUEUE hold, so a woken task can only
    /// re-register its next deadline after this returns — the recomputed
    /// minimum can never be stale-clobbered by a concurrent register.
    pub fn wake_due_poll_deadlines(&mut self, port: u32, now: u64, timerfd_tags: u64)
        -> (u64, usize)
    {
        self.wake_due_poll_deadlines_keyed(port, now, timerfd_tags, None)
    }

    /// `wake_due_poll_deadlines` with the expired timerfds' exact keys
    /// (`Some` = complete): a poller whose matching bits are all refined
    /// (`poll_kbits`) is woken by the expiry only on a fingerprint match.
    pub fn wake_due_poll_deadlines_keyed(&mut self, port: u32, now: u64, timerfd_tags: u64,
                                         keys: Option<&[u64]>) -> (u64, usize)
    {
        let mut new_min = u64::MAX;
        let mut woken = 0;
        let mut slots = 0u64;
        let (mut stale, mut repush) = (0u64, 0u64);
        if timerfd_tags != 0 && port == crate::POLL_WAIT_CHANNEL {
            crate::bump_poll_wake_epoch();
        }
        let indexed = self.dl_ok;
        // Due deadlines come off the index: O(due + stale) per pass.
        if indexed {
            while self.dl_n > 0 && self.dl_hd[0] <= now {
                let (d, i) = (self.dl_hd[0], self.dl_hi[0] as usize);
                self.dl_pop();
                slots += 1;
                if self.parked[i / 64] & (1u64 << (i % 64)) == 0 || self.pk_deadline[i] != d { stale += 1; continue; }
                if let Some(rem) = self.dl_visit(i, port, now, timerfd_tags, keys, &mut woken) {
                    repush += 1;
                    self.pk_deadline[i] = rem;
                    self.dl_note(i, rem);
                }
            }
        }
        let heap_slots = slots;
        // Timerfd expiries (and the unindexed fallback) walk the parked set,
        // indexed passes only the words whose mask summary can match.
        // Timerfd candidates from the wake index (lane playcost5): the
        // per-word `wd_mask` summary matched nearly every word once a few
        // dozen reactors' masks covered the 64 bits, so each expiry walked
        // the whole parked + listening set (~67 slots per pass in
        // futextest `deadline_short_waiters`). The rows hold exactly
        // `row_mask` (park mirror on the poll channel | listener filter),
        // a superset of every slot this walk can wake or record; parks on
        // other channels never match a timerfd tag. `sched.wakeidx=2` walks
        // everything and counts slots the index would have missed.
        let tmode = WAKE_IDX.load(Ordering::Relaxed);
        let tnarrow = indexed && timerfd_tags != 0 && timerfd_tags != crate::POLL_TAG_ALL
            && port == crate::POLL_WAIT_CHANNEL;
        let (tidx, tverify) = (tnarrow && tmode == 1, tnarrow && tmode == 2);
        // Bits explained by an exact key use its keyed candidates; the rest
        // (or all bits, without exact keys) the plain bit rows.
        let mut kcover = 0u64;
        if let Some(ks) = keys {
            for &k in ks { kcover |= crate::poll_key_bit(k) & timerfd_tags; }
        }
        let mut tmiss = 0u64;
        if !indexed || timerfd_tags != 0 {
          for w in 0..OCC_WORDS {
            let lwords = if timerfd_tags != 0 && port == crate::POLL_WAIT_CHANNEL { self.listening[w] } else { 0 };
            if indexed && !tnarrow && lwords == 0 && self.wd_mask[w] & timerfd_tags == 0 { continue; }
            let mut bits = (self.parked[w] | lwords) & self.occupied[w];
            if bits == 0 { continue; }
            let cand = if !(tidx || tverify) { !0u64 } else {
                let mut c = self.wx_all.word(w);
                let mut t = timerfd_tags & !kcover;
                while t != 0 { let k = t.trailing_zeros() as usize; t &= t - 1; c |= self.wx_row[k].word(w); }
                if let Some(ks) = keys {
                    for &k in ks {
                        let b = crate::poll_key_bit(k);
                        if b & timerfd_tags != 0 {
                            c |= self.kx_cand(w, b.trailing_zeros() as usize, crate::poll_key_fp(k));
                        }
                    }
                }
                c
            };
            if tidx { bits &= cand; }
            let mut wm = 0u64;
            while bits != 0 {
                let i = w * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                slots += 1;
                let inc = cand & (1u64 << (i % 64)) != 0;
                // A listener records the expiries its filter matches, whatever
                // its state (see `PollListen`).
                if lwords & (1u64 << (i % 64)) != 0 && self.ls_mask[i] & timerfd_tags != 0 {
                    if let Some(t) = self.tasks[i].as_deref_mut() {
                        if tverify && !inc && t.listen.on {
                            let before = t.listen.ring;
                            Self::listen_record_tfd(t, timerfd_tags, keys);
                            let a = &t.listen.ring;
                            if a.n != before.n || a.tags != before.tags || a.keys != before.keys { tmiss += 1; }
                        } else {
                            Self::listen_record_tfd(t, timerfd_tags, keys);
                        }
                    }
                }
                if self.parked[w] & (1u64 << (i % 64)) == 0 { continue; }
                // Park-mirror prefilter: not due and no expired timerfd in its
                // registered mask ⇒ only its deadline matters, and the mirror
                // holds it (a stale mirror deadline is only ever EARLIER-or-equal
                // in effect: it re-wakes the scan, which then looks at the task).
                let pd = self.pk_deadline[i];
                if pd > now && (self.pk_mask[i] & timerfd_tags == 0
                    || (self.pk_port[i] != port && self.pk_port[i] != crate::KWAIT_CHANNEL)) {
                    if pd < new_min { new_min = pd; }
                    wm |= self.pk_mask[i];
                    continue;
                }
                let wb = woken;
                let rem = self.dl_visit(i, port, now, timerfd_tags, keys, &mut woken);
                if tverify && !inc && woken != wb && pd > now { tmiss += 1; }
                if self.parked[w] & (1u64 << (i % 64)) != 0 { wm |= self.pk_mask[i]; }
                if let Some(rem) = rem {
                    if rem < new_min { new_min = rem; }
                    if indexed && self.pk_deadline[i] != rem {
                        self.pk_deadline[i] = rem;
                        self.dl_note(i, rem);
                    }
                }
            }
            // An index-narrowed walk saw only part of the word: keep the
            // old summary OR'd in (a superset is safe for the skip test).
            self.wd_mask[w] = if tidx { self.wd_mask[w] | wm } else { wm };
          }
        }
        if woken > 0 { self.flush_woken(); }
        if indexed && self.dl_ok {
            // Drop superseded tops (a slot re-parked since, or unparked) so
            // the published hint is the earliest live mirror deadline, as the
            // full scan computed it: stale entries must not add passes.
            while self.dl_n > 0 {
                let (d, i) = (self.dl_hd[0], self.dl_hi[0] as usize);
                if self.parked[i / 64] & (1u64 << (i % 64)) != 0 && self.pk_deadline[i] == d { break; }
                self.dl_pop();
                crate::playstat::DL_DROP.fetch_add(1, Ordering::Relaxed);
            }
            new_min = if self.dl_n > 0 { self.dl_hd[0] } else { u64::MAX };
        } else {
            crate::playstat::DL_FULL.fetch_add(1, Ordering::Relaxed);
            if !indexed { self.dl_rebuild(); }
        }
        crate::playstat::DL_PASS.fetch_add(1, Ordering::Relaxed);
        crate::playstat::DL_SLOTS.fetch_add(slots, Ordering::Relaxed);
        if indexed {
            use crate::playstat as ps;
            ps::DL_DUE.fetch_add(heap_slots - stale - repush, Ordering::Relaxed);
            ps::DL_STALE.fetch_add(stale, Ordering::Relaxed);
            ps::DL_REPUSH.fetch_add(repush, Ordering::Relaxed);
            if tmiss != 0 { ps::DL_TFDMISS.fetch_add(tmiss, Ordering::Relaxed); }
            if timerfd_tags != 0 {
                ps::DL_TFDPASS.fetch_add(1, Ordering::Relaxed);
                ps::DL_TFDSLOTS.fetch_add(slots - heap_slots, Ordering::Relaxed);
            }
        }
        (new_min, woken)
    }

    /// One deadline-service candidate (see `wake_due_poll_deadlines_keyed`):
    /// wakes the task in slot `i` if its deadline is due or an expired
    /// timerfd matches its interests. Returns its remaining finite deadline
    /// when it stays parked (`None` if woken, not a timed waiter, or gone).
    fn dl_visit(&mut self, i: usize, port: u32, now: u64, timerfd_tags: u64,
                keys: Option<&[u64]>, woken: &mut usize) -> Option<u64> {
        let task = self.tasks[i].as_deref_mut()?;
        if !wake_scannable(task) { self.parked[i / 64] &= !(1u64 << (i % 64)); return None; }
        // Timed `ksync` waiters (KWAIT_CHANNEL) are released at their
        // deadline exactly like poll waiters; their mask is 0, so no
        // timerfd tag ever matches them.
        let is_poll  = task.blocked_on == Some(port)
            || task.blocked_on == Some(crate::KWAIT_CHANNEL);
        // Timed futex waiters (see sched::futex_wait) register a
        // `poll_deadline` and must be released at timeout too — they are
        // Blocked on `blocked_futex`, not the poll channel. A timerfd
        // expiry is a poll-channel concept and never wakes futex waiters.
        let is_futex = task.blocked_futex != 0;
        if !is_poll && !is_futex { return None; }
        let tfd_hit = is_poll && {
            let hit = task.poll_mask & timerfd_tags;
            hit != 0 && match keys {
                Some(ks) if hit & !task.poll_kbits == 0 => {
                    let fps = &task.poll_fps[..task.poll_nfp as usize];
                    ks.iter().any(|&k| crate::poll_key_bit(k) & hit != 0
                        && crate::fp_has_key(fps, &task.poll_fks, k))
                }
                _ => true,
            }
        };
        if tfd_hit || task.poll_deadline <= now {
            if crate::idlestat::enabled() {
                crate::idlestat::note_deadline_wake(
                    task.poll_deadline <= now,
                    is_poll && task.poll_mask == crate::POLL_TAG_ALL);
            }
            if crate::gdwake::enabled() {
                crate::gdwake::mark(task.pid, if task.poll_deadline <= now {
                    crate::gdwake::DL_OWN } else { crate::gdwake::DL_TFD });
            }
            if is_poll && task.listen.on && task.poll_deadline <= now {
                task.listen.ring.flags |= crate::WAKE_DEADLINE;
            }
            task.set_state(TaskState::Ready);
            if is_poll  { task.blocked_on = None; task.poll_mask = crate::POLL_TAG_ALL; }
            if is_futex { task.blocked_futex = 0;    }
            task.poll_deadline = u64::MAX;
            *woken += 1;
            None
        } else if task.poll_deadline != u64::MAX {
            Some(task.poll_deadline)
        } else {
            None
        }
    }

    /// Refresh slot `i`'s parent-tgid mirror (`SLOT_PPID`, 0 for a thread)
    /// and its rings from its task.
    pub fn note_ppid(&mut self, i: usize) {
        if self.tasks[i].is_none() { return; }
        let keys = self.ring_keys(i);
        self.set_rings(i, keys);
        crate::SLOT_PPID[i].store(keys[RingKind::Child as usize], core::sync::atomic::Ordering::Relaxed);
    }

    /// Push `(d, slot)` onto the deadline index (no-op for `u64::MAX` or
    /// while the index is off). A full heap is compacted; still full turns
    /// the index off until the next pass rebuilds it.
    fn dl_note(&mut self, i: usize, d: u64) {
        if d == u64::MAX || !self.dl_ok { return; }
        if self.dl_n == DL_CAP {
            self.dl_compact();
            if self.dl_n == DL_CAP { self.dl_ok = false; return; }
        }
        let mut k = self.dl_n;
        self.dl_n += 1;
        while k > 0 {
            let p = (k - 1) / 2;
            if self.dl_hd[p] <= d { break; }
            self.dl_hd[k] = self.dl_hd[p];
            self.dl_hi[k] = self.dl_hi[p];
            k = p;
        }
        self.dl_hd[k] = d;
        self.dl_hi[k] = i as u16;
    }

    fn dl_sift_down(&mut self, mut k: usize) {
        let n = self.dl_n;
        let (d, i) = (self.dl_hd[k], self.dl_hi[k]);
        loop {
            let mut c = 2 * k + 1;
            if c >= n { break; }
            if c + 1 < n && self.dl_hd[c + 1] < self.dl_hd[c] { c += 1; }
            if self.dl_hd[c] >= d { break; }
            self.dl_hd[k] = self.dl_hd[c];
            self.dl_hi[k] = self.dl_hi[c];
            k = c;
        }
        self.dl_hd[k] = d;
        self.dl_hi[k] = i;
    }

    fn dl_pop(&mut self) {
        self.dl_n -= 1;
        let n = self.dl_n;
        if n > 0 {
            self.dl_hd[0] = self.dl_hd[n];
            self.dl_hi[0] = self.dl_hi[n];
            self.dl_sift_down(0);
        }
    }

    /// Drop the entries that no longer describe a parked slot's mirror
    /// deadline, then re-heapify.
    fn dl_compact(&mut self) {
        let mut j = 0;
        for k in 0..self.dl_n {
            let (d, i) = (self.dl_hd[k], self.dl_hi[k] as usize);
            if self.parked[i / 64] & (1u64 << (i % 64)) != 0 && self.pk_deadline[i] == d {
                self.dl_hd[j] = d;
                self.dl_hi[j] = i as u16;
                j += 1;
            }
        }
        self.dl_n = j;
        let mut k = j / 2;
        while k > 0 { k -= 1; self.dl_sift_down(k); }
    }

    /// Re-seed the deadline index from the park mirror (after a fallback
    /// full scan, which has just refreshed it).
    fn dl_rebuild(&mut self) {
        self.dl_n = 0;
        self.dl_ok = true;
        for w in 0..OCC_WORDS {
            let mut bits = self.parked[w] & self.occupied[w];
            while bits != 0 {
                let i = w * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let d = self.pk_deadline[i];
                if d != u64::MAX { self.dl_note(i, d); }
            }
        }
    }

    /// The wall clock was stepped: every parked task waiting for a
    /// CLOCK_REALTIME instant (`Task::rt_wait`) gets its monotonic deadline
    /// re-translated by `to_mono`, in the task and in the park mirror.
    /// Returns the earliest new deadline (`u64::MAX` = none) for the caller
    /// to arm; a deadline now in the past is released by that pass.
    pub fn retarget_rt_waiters(&mut self, to_mono: impl Fn(u64) -> u64) -> u64 {
        let mut min = u64::MAX;
        for w in 0..OCC_WORDS {
            let mut bits = self.parked[w] & self.occupied[w];
            while bits != 0 {
                let i = w * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if let Some(t) = self.tasks[i].as_deref_mut() {
                    if t.rt_wait == 0 || t.state != TaskState::Blocked || t.poll_deadline == u64::MAX {
                        continue;
                    }
                    let d = to_mono(t.rt_wait).max(1);
                    t.poll_deadline = d;
                    self.pk_deadline[i] = d;
                    self.dl_note(i, d);
                    min = min.min(d);
                }
            }
        }
        min
    }

    /// Mark a task as Zombie (terminal; will not be scheduled again).
    pub fn mark_zombie(&mut self, pid: Pid) {
        if let Some(task) = self.find_pid_mut(pid) {
            task.set_state(TaskState::Zombie);
        }
    }

    /// Remove the task at `idx` from the run queue and return it so the caller
    /// can free its resources.  Decrements the task count.
    pub fn remove(&mut self, idx: usize) -> Option<Box<Task>> {
        let mut t = self.tasks[idx].take();
        if let Some(task) = t.as_mut() {
            // R5: freed under TASKS + its queue lock, off-CPU (on_remove
            // panics otherwise), dequeued, gen bumped.
            if crate::cpuq::held_here() != 0 { panic!("[SCHED] remove under an RQ lock"); }
            let mut g = crate::cpuq::lock_slot(idx);
            g.remove(idx);
            crate::slot::clear_woken(idx);
            if task.state != TaskState::Zombie { crate::uidcount::dec(task.uid); }
            if task.exec_open != 0 { crate::EXEC_OPEN_N.fetch_sub(1, Ordering::Release); }
            let (u, s) = crate::slot::cg_time(idx, task.cpu_ns(), task.sys_ns(), false);
            crate::cgroup::uncharge(task.cgroup, u, s);
            crate::slot::on_remove(idx, task);
            drop(g);
        }
        if let Some(task) = t.as_ref() {
            TASK_GEN.fetch_add(1, core::sync::atomic::Ordering::Release);
            self.len = self.len.saturating_sub(1);
            if task.pid == task.tgid { self.nproc = self.nproc.saturating_sub(1); }
            self.occupied[idx / 64] &= !(1u64 << (idx % 64));
            self.occ_full.note(idx / 64, self.occupied[idx / 64]);
            self.parked[idx / 64] &= !(1u64 << (idx % 64));
            self.listening[idx / 64] &= !(1u64 << (idx % 64));
            self.pk_port[idx] = u32::MAX;
            self.wx_sync(idx);
            self.set_rings(idx, [0; RINGS]);
            if task.pid != task.tgid { self.adopt_children_of(task.pid, task.tgid); }
            self.index_remove(task.pid);
            // Its queued RT signals die with it: nothing can dequeue them,
            // and the pid may be handed out again.
            self.rtq.purge(task.pid);
            // Retire the side-table entry with the slot. Leaving it would hand
            // a later caller the tgid of a task that no longer exists, where
            // `tgid_of`'s contract is to fall back to the pid itself.
            crate::pid_tgid_remove(task.pid);
            crate::percpu::pexit_bump();
        }
        t
    }
}
