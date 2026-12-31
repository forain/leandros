//! SMP scheduler — context switching, task lifecycle, IPC blocking.
//!
//! Design: a single shared run queue (EEVDF policy, see runqueue.rs) served
//! by every online CPU.  Each CPU runs `scheduler_run_loop()` on its own
//! static scheduler context; tasks run until they call `yield_now()`,
//! `block_on_port_commit()`, `exit()`, or are preempted by their CPU's
//! local timer.
//!
//! SMP invariants:
//!  * `Task::on_cpu` guards against double dispatch: a task remains claimed
//!    from the moment it is picked until the owning CPU has switched back to
//!    its scheduler context (its saved registers are complete).
//!  * Preemption flags are per CPU; cross-CPU wake-ups go through
//!    `trigger_preempt` / `wake_up_an_idle_cpu`, which send architecture
//!    reschedule IPIs (x86-64 vector 0x40, AArch64 SGI 1).
//!  * APs park in `ap_entry()` until the BSP finishes kernel init and calls
//!    `run()`, preserving the pre-SMP boot ordering.
//!
//! Analogues: Linux kernel/sched/core.c (`schedule`, `switch_to`).

#![no_std]
#![feature(allocator_api)] // `Box::try_new`

extern crate alloc;

pub mod clone;
pub mod oom;
pub mod audit;
pub mod asfree;
pub mod aswalk;
pub mod wedge;
pub mod wdtcore;
pub mod wdtdev;
pub mod fdkey;
pub mod edge;
pub mod playstat;
pub mod context;
pub mod caps;
pub mod fsctx;
pub mod held;
pub mod killunwind;
pub mod coredump;
pub mod helper;
pub mod ns;
pub mod cgcpu;
pub mod cgweight;
pub mod cgroup;
pub mod pidns;
pub mod cred;
pub mod futex;
pub mod robust;
pub mod lockwatch;
pub mod prof;
pub mod idlestat;
pub mod gdwake;
pub mod wakestat;
pub mod pcsample;
pub mod sysacct;
pub mod cpusplit;
pub mod runqueue;
pub mod rt;
pub mod ring;
mod slotbits;
pub mod signal;
pub mod random;
pub mod rseq;
pub mod membarrier;
pub mod rtq;
pub mod bpfcg;
pub mod ptrace;
pub mod seccomp;
pub mod seccomp_notify;
pub mod landlock;
pub mod task;
pub mod uaccess;
// Kernel facilities for in-kernel drivers (lane kfacil, 2026-10-07): IRQ
// context queries, sleeping locks, kernel threads with arguments, a work
// queue and high-resolution timers. See artifacts/notes/lane-kfacil-2026-10-07.md.
pub mod conline;
pub mod irqctx;
pub mod spinheld;
pub mod lockdep;
pub mod kmodgen;
mod killcheck;
pub mod ksync;
pub mod kthread;
mod exepath;
pub mod workqueue;
pub mod hrtimer;
pub mod clock;
pub mod ntp;
/// Sleeping FIFO mutex with hold/wait accounting for locks held across device I/O (F2FS_MOUNTS).
pub mod iolock;
mod iospin;
pub mod percpu;
pub mod uidcount;
pub mod share;
pub mod slot;
pub mod slotid;
pub mod cpuq;
pub use percpu::{SchedStatsLine, wake_up_an_idle_cpu_sync, flush_sync_kick};

pub use clone::{fork_current, fork_current_with, ForkOpts, ChildStart, clone_thread, parent_of_caller, spawn_io_worker, io_worker_frame, leaves_io_workers, borrows_mm};
pub use signal::{check_and_deliver_signals, restore_signal_frame, sys_sigaction, sys_sigprocmask, sys_sigaltstack, has_deliverable_signal, reset_handlers_on_exec, fault_signal, force_sigsys_seccomp};
pub use futex::{futex_wait, futex_wake, futex_requeue, futex_wait_keyed, futex_wait_intr, FUTEX_INTERRUPTED, futex_wake_keyed, futex_requeue_keyed};
pub use futex::{futex_wait_bitset, futex_wake_bitset, futex_wait_requeue_pi, futex_requeue_pi, FUTEX_REQUEUED, futex_wait_multiple, WaitvEntry};
pub use futex::{futex_has_waiters, futex_pi_queued, futex_pi_leave, futex_pi_taken, futex_pi_owner_gone, owner_execs as futex_owner_execs, owner_alive as futex_owner_alive, task_exists as futex_task_exists, futex_wait_pi, futex_unlock_pi, FUTEX_HANDOFF, futex_key, FutexKey};
pub use task::{SigInfo, SI_USER, SI_KERNEL, SI_TIMER, SI_TKILL, CLD_EXITED, CLD_KILLED, CLD_DUMPED,
               CLD_TRAPPED, CLD_STOPPED, CLD_CONTINUED,
               SEGV_MAPERR, SEGV_ACCERR, BUS_ADRALN, BUS_ADRERR, ILL_ILLOPC, FPE_INTDIV, FPE_FLTINV,
               TRAP_BRKPT, TRAP_TRACE};

use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use spin::Mutex;
use task::{Pid, Task, TaskState};
use context::CpuContext;
use runqueue::RunQueue;
use ring::{Node, Nodes, Ring};

static RUN_QUEUE:       lockwatch::TrackedMutex<RunQueue> =
    lockwatch::TrackedMutex::new(lockwatch::L_RUN_QUEUE, RunQueue::new());
static NEXT_PID:        Mutex<Pid>      = Mutex::new(1);
static TIMER_TICKS:     AtomicU64       = AtomicU64::new(0);

/// Per-CPU preemption flags: set by the CPU's own timer tick or by a remote
/// CPU via `trigger_preempt`; cleared and acted on by `preempt_check` on the
/// owning CPU.
static PREEMPT_NEEDED: [crate::Pad<AtomicBool>; MAX_CPUS] = [const { crate::Pad(AtomicBool::new(false)) }; MAX_CPUS];

/// Per-CPU preemption-disable nesting depth.  Non-zero means `preempt_check`
/// must leave `PREEMPT_NEEDED` SET and return without switching: the tick is
/// deferred, not lost.
///
/// This exists so a kernel wait loop can open interrupt windows — keeping the
/// 100 Hz tick, the tick hooks, poll deadlines, `nanosleep` and the audio pump
/// alive — *without* the window becoming a context-switch point.  That
/// distinction is load-bearing: `irq_window()` alone is already a scheduling
/// point, because `timer_irq` calls `preempt_check()` which calls `yield_now()`
/// even when the IRQ landed in kernel mode.  A loop that holds a `spin::Mutex`
/// and yields parks that mutex, and every other acquirer of it spins with IRQs
/// masked in syscall context and can never be descheduled — a hard hang on a
/// 1-vCPU guest.  `virtio_gpu::submit` is the first user.
static PREEMPT_DISABLE: [crate::Pad<AtomicU32>; MAX_CPUS] = [const { crate::Pad(AtomicU32::new(0)) }; MAX_CPUS];

/// Opened by `run()` on the BSP once kernel init is complete.  APs spin on
/// this in `ap_entry()` so no task can run on a secondary CPU while the BSP
/// is still bringing up servers and drivers.
static SCHED_ONLINE: AtomicBool = AtomicBool::new(false);
/// Optional hook called with a PID just before its task slot is reclaimed.
/// Registered by the IPC layer to release ports owned by the exiting task.
static TASK_EXIT_HOOK:  AtomicPtr<()>   = AtomicPtr::new(core::ptr::null_mut());
/// Optional hook called with a PID at the very top of [`exit`], while the
/// dying task is still current, still runnable, and still owns its address
/// space. Registered by the kernel to run the same fd/pipe/socket teardown
/// the `EXIT` syscall performs — see `register_exit_teardown_hook`.
static EXIT_SETTLE_HOOK: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());
/// [`set_thread_exit_hook`].
static THREAD_EXIT_HOOK: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());
/// [`set_process_end_hook`].
static PROCESS_END_HOOK: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());
static EXIT_TEARDOWN_HOOK: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());
/// See [`register_group_settled_hook`].
static GROUP_SETTLED_HOOK: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());
/// Optional hook called with the tgid of a process that just exited as its
/// group's last thread, after it is marked zombie and outside the run-queue
/// lock. The terminal layer uses it to hang up the controlling terminal of a
/// session the process led (`sid == tgid`).
static SESSION_LEADER_EXIT_HOOK: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());
/// Gives back a thread's own descriptor table (`fdkey`), nothing else.
static OWN_TABLE_HOOK: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

// ── Exit-code log ────────────────────────────────────────────────────────────

/// How a task died, in the two pieces `wait4`/`waitid` have to report
/// separately: the value handed to `exit`/`exit_group`, and the signal that
/// terminated it (0 for a normal exit).
///
/// Both are needed because POSIX packs them into *one* `int` in a way that is
/// not a union of interchangeable values: `128 + signo` is the **shell's**
/// convention for surfacing a signal death in `$?`, not the kernel's
/// wait-status encoding. Storing only that (which is what the fatal-signal
/// path used to do) makes `WIFEXITED` read true and `WIFSIGNALED` read false
/// for every process killed by a signal — so `brush`'s job control, Rust's
/// `Command::status()`, and cosmic-term's `waitpid(WNOHANG)` reaper all see a
/// clean exit with an odd code instead of a kill.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ExitStatus {
    /// Value passed to `exit`/`exit_group`. For a signal death this is still
    /// `128 + signo`, kept for the serial exit log and `get_exit_code`; it is
    /// *not* what `wait_status()` reports in that case.
    pub code: i32,
    /// Terminating signal number, or 0 when the task exited normally.
    pub term_signal: u8,
}

impl ExitStatus {
    /// Placeholder for a report that carries no status at all — `waitid`'s
    /// WNOHANG "no state change" answer, whose `siginfo_t` is zeroed.
    pub const NONE: ExitStatus = ExitStatus { code: 0, term_signal: 0 };

    /// The POSIX packed wait status written through `wait4`'s `status` pointer.
    ///
    /// musl/Linux layout (musl's `<sys/wait.h>` macros are the consumers):
    /// a normal termination is `(code & 0xff) << 8` with the low 7 bits zero,
    /// and a signal death puts `signo` in those low 7 bits — so
    /// `WIFEXITED(s)` is `(s & 0x7f) == 0` and `WIFSIGNALED(s)` is
    /// `((s & 0x7f) + 1) >> 1 > 0`.
    ///
    /// `WCOREDUMP`'s 0x80 bit means "a core file was produced"; it is bit 7
    /// of `term_signal` too (`coredump::DUMPED`), set once the file is there.
    pub fn wait_status(&self) -> i32 {
        if self.term_signal != 0 {
            self.term_signal as i32
        } else {
            (self.code & 0xff) << 8
        }
    }

    /// `siginfo_t.si_code` for the SIGCHLD report: `CLD_EXITED` (1),
    /// `CLD_KILLED` (2) or `CLD_DUMPED` (3). A `waitid` caller that switches on `si_code` instead
    /// of decoding the packed status must reach the same verdict as
    /// `wait_status()` — the two used to disagree, `si_code` being hardcoded
    /// to CLD_EXITED.
    pub fn si_code(&self) -> i32 {
        if self.term_signal & coredump::DUMPED != 0 { 3 } else if self.term_signal != 0 { 2 } else { 1 }
    }

    /// `siginfo_t.si_status`: the exit code for a normal exit (matching
    /// `WEXITSTATUS`), the signal number for a kill (matching `WTERMSIG`).
    pub fn si_status(&self) -> i32 {
        if self.term_signal != 0 { (self.term_signal & !coredump::DUMPED) as i32 } else { self.code & 0xff }
    }
}

impl SigInfo {
    /// The SIGCHLD payload for child process `pid` (real uid `uid`) ending with
    /// `status`.
    ///
    /// Defined here rather than beside the other constructors in `task.rs`
    /// because it must be *derived from* [`ExitStatus`] and not from a second
    /// reading of the same facts — see the call site in [`exit`].
    pub fn child(pid: Pid, uid: u32, status: ExitStatus) -> SigInfo {
        SigInfo {
            si_code:   status.si_code(),
            si_pid:    pid as i32,
            si_uid:    uid,
            si_status: status.si_status(),
            si_addr:   0,
            si_value:  0,
        }
    }
}

/// Exit records that are only kept for `get_exit_code` (thread exits, process
/// exits already reported to a waiter): a ring, the oldest overwritten first.
const EXIT_RECENT_LEN: usize = 256;
/// Unconsumed process exit records — zombies whose parent has not waited yet.
/// These count against `MAX_PROCESSES` (see `zombie_records`), so the pool
/// can only fill if fork's check was bypassed; then the record spills into the
/// ring (the old behaviour) with one serial line.
const MAX_ZOMBIE_RECORDS: usize = runqueue::MAX_PROCESSES;
const _: () = assert!(MAX_ZOMBIE_RECORDS % 64 == 0);

#[derive(Clone, Copy)]
struct ExitRecord {
    pid:  Pid,
    status: ExitStatus,
    /// tgid of the parent process, resolved at exit time (the forking thread
    /// may itself die before the child is waited on).
    parent_tgid: Pid,
    pgid: Pid,
    /// Session id at exit: a zombie still anchors its group, but only for a
    /// setpgid(2) from the same session, and getsid(2) still answers for it.
    sid: Pid,
    /// Thread-group leaders only — plain threads are never waitable.
    is_process: bool,
    /// Set once a wait4/waitid caller has been handed this record (or the
    /// zombie was already reported straight off the run queue), so the same
    /// child is never reported twice.
    consumed: bool,
    /// What the waiter adds to its children totals when it collects this
    /// record (processes only; see [`ChildAcct`]).
    acct: ChildAcct,
    /// The process's exit signal: not SIGCHLD makes it a "clone child" that
    /// only `__WCLONE`/`__WALL` waits collect (see [`WaitWhat::clone`]).
    exit_signal: u8,
    /// See `Task::parent_exec_id`.
    parent_exec_id: u32,
    /// Lane waitreap: not reportable yet (the dying task's kernel stack and
    /// Task are still being freed by its CPU); `release_exit_hold` clears it.
    hold: bool,
    /// The process's start time: `/proc/<pid>` identity (`process_start_ns`) must not change when the task leaves the run queue,
    /// or its synth directory is taken for a reused pid's and retired while the zombie is still there.
    start_ns: u64,
    /// The process's own `(cpu_ns, sys_ns)`, without the children it waited for (`process_clock`).
    own_cpu: (u64, u64),
    /// See `Task::end_comm`.
    comm: Option<Comm>,
}
/// A thread name and its length.
pub type Comm = ([u8; 15], u8);

/// A process's lifetime totals as its parent's `wait` collects them: CPU time
/// of the whole group (reaped threads and its own waited-for children
/// included) and page faults. Linux adds these to the waiter's
/// `signal->cutime/cstime/cmin_flt/cmaj_flt` in `wait_task_zombie`.
#[derive(Clone, Copy, Default)]
pub struct ChildAcct {
    pub cpu_ns: u64, pub sys_ns: u64, pub minflt: u64, pub majflt: u64,
    /// Context switches, and the peak RSS in KiB (a maximum, not a sum).
    pub nvcsw: u64, pub nivcsw: u64, pub maxrss_kb: u64,
}

/// Peak RSS in KiB of process `l` (its leader): the larger of what its
/// earlier or released address spaces reached (`hwm_pages`) and the live
/// space's recorded peak. Plain read of `hiwater_rss` — the live space may be
/// changing; a waiter only asks once the process is a zombie.
fn own_maxrss_kb(l: &task::Task) -> u64 {
    let live = l.address_space.as_ref().map_or(0, |a| a.hiwater_rss as u64);
    l.hwm_pages.max(live) * 4
}

/// `tgid`'s totals as a parent's wait collects them (see [`ChildAcct`]):
/// the leader's time, its reaped threads', every thread still on the queue,
/// its waited-for children's, and the address space's fault counts.
fn group_acct(rq: &runqueue::RunQueue, tgid: Pid) -> ChildAcct {
    let mut a = ChildAcct::default();
    let Some(l) = rq.find_pid(tgid) else { return a };
    a.cpu_ns = l.dead_cpu_ns + l.c_cpu_ns;
    a.sys_ns = l.dead_sys_ns + l.c_sys_ns;
    a.minflt = l.c_minflt;
    a.majflt = l.c_majflt;
    a.nvcsw = l.dead_nvcsw + l.c_nvcsw;
    a.nivcsw = l.dead_nivcsw + l.c_nivcsw;
    a.maxrss_kb = l.c_maxrss_kb.max(own_maxrss_kb(l));
    if l.mm_borrowed {
        let (_, _, mn, mj) = l.thread_rusage();
        a.minflt += mn;
        a.majflt += mj;
    } else if let Some(as_) = l.address_space.as_ref() {
        a.minflt += as_.min_flt.load(Ordering::Relaxed);
        a.majflt += as_.maj_flt.load(Ordering::Relaxed);
    }
    for i in rq.thread_slots(tgid) {
        if let Some(t) = rq.get(i) {
            if t.tgid == tgid {
                a.cpu_ns += cpu_ns_now(t); a.sys_ns += t.sys_ns();
                let (v, iv, _, _) = t.thread_rusage();
                a.nvcsw += v; a.nivcsw += iv;
            }
        }
    }
    a
}

/// A waiter of `caller_tgid` collected a child: add its totals.
fn credit_child(rq: &mut runqueue::RunQueue, caller_tgid: Pid, a: ChildAcct) {
    if let Some(l) = rq.find_pid_mut(caller_tgid) {
        l.c_cpu_ns = l.c_cpu_ns.saturating_add(a.cpu_ns);
        l.c_sys_ns = l.c_sys_ns.saturating_add(a.sys_ns);
        l.c_minflt = l.c_minflt.saturating_add(a.minflt);
        l.c_majflt = l.c_majflt.saturating_add(a.majflt);
        l.c_nvcsw = l.c_nvcsw.saturating_add(a.nvcsw);
        l.c_nivcsw = l.c_nivcsw.saturating_add(a.nivcsw);
        l.c_maxrss_kb = l.c_maxrss_kb.max(a.maxrss_kb);
    }
}

/// Exit accounting for task `pid`, about to leave the run queue: a thread's
/// CPU time (and anything kept on it) moves to its group leader, so the
/// process totals survive the thread; a process's totals are returned for
/// its exit record.
fn exit_acct(rq: &mut runqueue::RunQueue, pid: Pid, is_process: bool) -> ChildAcct {
    let Some(t) = rq.find_pid(pid) else { return ChildAcct::default() };
    let tgid = t.tgid;
    if is_process || pid == tgid { return group_acct(rq, tgid); }
    let (v, iv, _, _) = t.thread_rusage();
    let moved = (cpu_ns_now(t) + t.dead_cpu_ns, t.sys_ns() + t.dead_sys_ns,
                 ChildAcct { cpu_ns: t.c_cpu_ns, sys_ns: t.c_sys_ns, minflt: t.c_minflt, majflt: t.c_majflt,
                             nvcsw: t.c_nvcsw, nivcsw: t.c_nivcsw, maxrss_kb: t.c_maxrss_kb },
                 (v + t.dead_nvcsw, iv + t.dead_nivcsw));
    if let Some(l) = rq.find_pid_mut(tgid) {
        l.dead_cpu_ns = l.dead_cpu_ns.saturating_add(moved.0);
        l.dead_sys_ns = l.dead_sys_ns.saturating_add(moved.1);
        l.dead_nvcsw = l.dead_nvcsw.saturating_add(moved.3.0);
        l.dead_nivcsw = l.dead_nivcsw.saturating_add(moved.3.1);
    }
    credit_child(rq, tgid, moved.2);
    ChildAcct::default()
}

/// Where a process's exit status waits for its parent once the scheduler has
/// recycled the task's slot (a zombie leaves the run queue at once here).
///
/// Until lane procmax (2026-10-12) this was ONE 256-entry ring shared by every
/// exit, threads included, so a burst of more than 256 exits before the
/// parent's wait4 (a parallel build: each rustc exits with a dozen threads)
/// overwrote unconsumed process records. The parent's wait4 then answered
/// ECHILD for a child that had exited normally, and cargo reported "could not
/// execute process `rustc`". Unconsumed process records now live in their own
/// pool and are never overwritten; only already-reported records and thread
/// exits go through the ring.
///
/// The pool is indexed by pid and by parent (`zby_pid`, `zby_parent`), so an exit, a
/// wait and a lookup of one record do not pass the other zombies.
struct ExitLog {
    zombies: [Option<ExitRecord>; MAX_ZOMBIE_RECORDS],
    /// Bit `i` set ⇔ `zombies[i].is_some()`.
    zused:   [u64; MAX_ZOMBIE_RECORDS / 64],
    /// Rings over the pool's slots, by `pid` and by `parent_tgid` (oldest
    /// exit first): kept by `insert`, `consume_zombie` and `reparent`.
    zby_pid:    Ring<ZOMBIE_HEADS>,
    zby_parent: Ring<ZOMBIE_HEADS>,
    zn_pid:     ZombieNodes,
    zn_parent:  ZombieNodes,
    recent:  [Option<ExitRecord>; EXIT_RECENT_LEN],
    ridx:    usize,
    /// A process record ever spilled into `recent` (pool full): from then on
    /// the waiters also search the ring for unconsumed records.
    spilled: bool,
}

/// Hash buckets of each index over the zombie pool.
const ZOMBIE_HEADS: usize = MAX_ZOMBIE_RECORDS / 2;
struct ZombieNodes([Node; MAX_ZOMBIE_RECORDS]);
impl Nodes for ZombieNodes {
    #[inline(always)]
    fn node(&self, i: usize) -> &Node { &self.0[i] }
}

impl ExitLog {
    const fn new() -> Self {
        Self {
            zombies: [const { None }; MAX_ZOMBIE_RECORDS],
            zused: [0; MAX_ZOMBIE_RECORDS / 64],
            zby_pid: Ring::new(),
            zby_parent: Ring::new(),
            zn_pid: ZombieNodes([const { Node::new() }; MAX_ZOMBIE_RECORDS]),
            zn_parent: ZombieNodes([const { Node::new() }; MAX_ZOMBIE_RECORDS]),
            recent: [const { None }; EXIT_RECENT_LEN],
            ridx: 0,
            spilled: false,
        }
    }

    fn push_recent(&mut self, rec: ExitRecord) {
        self.recent[self.ridx] = Some(rec);
        self.ridx = (self.ridx + 1) % EXIT_RECENT_LEN;
    }

    fn insert(&mut self, rec: ExitRecord) {
        if rec.is_process && !rec.consumed {
            for (k, w) in self.zused.iter().enumerate() {
                if *w != u64::MAX {
                    let i = k * 64 + (!*w).trailing_zeros() as usize;
                    self.zused[k] |= 1u64 << (i % 64);
                    self.zby_pid.set(&self.zn_pid, i, rec.pid);
                    self.zby_parent.set(&self.zn_parent, i, rec.parent_tgid);
                    self.zombies[i] = Some(rec);
                    ZOMBIE_RECORDS.fetch_add(1, Ordering::Relaxed);
                    percpu::pexit_bump();
                    return;
                }
            }
            if !self.spilled {
                extern "C" { fn arch_serial_putc(c: u8); }
                for &b in b"\n[SCHED] zombie record pool FULL -- unwaited exits now share the 256-entry ring\n" {
                    unsafe { arch_serial_putc(b) };
                }
            }
            self.spilled = true;
        }
        self.push_recent(rec);
        percpu::pexit_bump();
    }

    /// Indices of the occupied zombie slots.
    fn zombie_slots(&self) -> impl Iterator<Item = usize> + '_ {
        self.zused.iter().enumerate().flat_map(|(k, &w)| {
            let mut bits = w;
            core::iter::from_fn(move || {
                if bits == 0 { return None; }
                let b = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                Some(k * 64 + b)
            })
        })
    }

    /// Pool slots of the exited children of `parent_tgid`, oldest exit first;
    /// with `only`, just the slot of that pid, whoever its parent is.
    fn zombies_of(&self, parent_tgid: Pid, only: Option<Pid>) -> impl Iterator<Item = usize> + '_ {
        let mut at = match only {
            Some(pid) => self.zby_pid.find(&self.zn_pid, pid),
            None => self.zby_parent.find(&self.zn_parent, parent_tgid),
        };
        core::iter::from_fn(move || {
            let i = at?;
            at = if only.is_some() { None } else { Ring::<ZOMBIE_HEADS>::next(&self.zn_parent, i) };
            Some(i)
        })
    }

    /// The unconsumed record of process `pid` (the pool, plus the ring if a
    /// record ever spilled there).
    fn pending_of(&self, pid: Pid) -> Option<&ExitRecord> {
        if let Some(i) = self.zby_pid.find(&self.zn_pid, pid) { return self.zombies[i].as_ref(); }
        if !self.spilled { return None; }
        self.recent.iter().filter_map(|e| e.as_ref()).find(|r| r.is_process && !r.consumed && r.pid == pid)
    }

    fn pending_of_mut(&mut self, pid: Pid) -> Option<&mut ExitRecord> {
        if let Some(i) = self.zby_pid.find(&self.zn_pid, pid) { return self.zombies[i].as_mut(); }
        if !self.spilled { return None; }
        self.recent.iter_mut().filter_map(|e| e.as_mut()).find(|r| r.is_process && !r.consumed && r.pid == pid)
    }

    /// The exited children of `from` become `to`'s. True if there were any.
    fn reparent(&mut self, from: Pid, to: Pid) -> bool {
        let mut any = false;
        if from == to { return any; }
        while let Some(i) = self.zby_parent.find(&self.zn_parent, from) {
            if let Some(r) = self.zombies[i].as_mut() { r.parent_tgid = to; }
            self.zby_parent.set(&self.zn_parent, i, to);
            any = true;
        }
        if self.spilled {
            for r in self.recent.iter_mut().filter_map(|e| e.as_mut()) {
                if r.is_process && !r.consumed && r.parent_tgid == from { r.parent_tgid = to; any = true; }
            }
        }
        any
    }

    /// Hand zombie record `i` to a waiter: it leaves the pool and is kept in
    /// the ring (consumed) for `get_exit_code`.
    fn consume_zombie(&mut self, i: usize) {
        if let Some(mut rec) = self.zombies[i].take() {
            self.zused[i / 64] &= !(1u64 << (i % 64));
            self.zby_pid.set(&self.zn_pid, i, 0);
            self.zby_parent.set(&self.zn_parent, i, 0);
            ZOMBIE_RECORDS.fetch_sub(1, Ordering::Relaxed);
            rec.consumed = true;
            runqueue::TASK_GEN.fetch_add(1, Ordering::Release);
            self.push_recent(rec);
            percpu::pexit_bump();
        }
    }

    /// Does any unconsumed process record (pool, plus the ring if a record
    /// ever spilled there) satisfy `pred`? Costs the pool's population, not
    /// its capacity.
    fn any_pending(&self, mut pred: impl FnMut(&ExitRecord) -> bool) -> bool {
        for i in self.zombie_slots() {
            if let Some(r) = &self.zombies[i] { if pred(r) { return true; } }
        }
        self.spilled && self.recent.iter().filter_map(|e| e.as_ref())
            .any(|r| r.is_process && !r.consumed && pred(r))
    }

    /// Every unconsumed process record, mutably (the pool, plus the ring if a
    /// record ever spilled there).
    fn for_each_pending(&mut self, mut f: impl FnMut(&mut ExitRecord)) {
        for k in 0..self.zused.len() {
            let mut bits = self.zused[k];
            while bits != 0 {
                let i = k * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if let Some(r) = self.zombies[i].as_mut() { f(r); }
            }
        }
        if self.spilled {
            for r in self.recent.iter_mut().filter_map(|e| e.as_mut()) {
                if r.is_process && !r.consumed { f(r); }
            }
        }
    }
}

static EXIT_LOG: Mutex<ExitLog> = Mutex::new(ExitLog::new());
/// Lock-free mirror of the zombie pool's population, for fork's limit check.
static ZOMBIE_RECORDS: AtomicUsize = AtomicUsize::new(0);

/// Exited processes whose parent has not collected the status yet (and whose
/// slot the scheduler has already recycled). Like Linux zombies, they count
/// toward the process limit: a parent that never waits cannot make the pool
/// overflow, its forks fail with EAGAIN first.
pub fn zombie_records() -> usize { ZOMBIE_RECORDS.load(Ordering::Relaxed) }

/// Does the leader of `parent_tgid` discard its children's exit statuses
/// (SIGCHLD set to SIG_IGN, or SA_NOCLDWAIT)? Then, as on Linux, a child is
/// reaped at exit and its record is born consumed.
fn parent_autoreaps(rq: &runqueue::RunQueue, parent_tgid: Pid) -> bool {
    const SIGCHLD: usize = 17;
    const SA_NOCLDWAIT: u32 = 2;
    rq.find_pid(parent_tgid).map_or(false, |l| {
        let a = &l.signal_actions[SIGCHLD - 1];
        a.handler == 1 || a.flags & SA_NOCLDWAIT != 0
    })
}

/// Lane waitreap: keep `pid`'s exit record out of wait4/waitid until
/// `release_exit_hold` (RUN_QUEUE held, as `log_exit`).
fn parent_of_exit(rq: &RunQueue, ppid: Pid) -> Pid {
    rq.find_pid(ppid).map(|p| p.tgid).unwrap_or(ppid)
}

fn exit_record_held(pid: Pid) -> bool {
    EXIT_LOG.lock().pending_of(pid).map_or(false, |r| r.hold)
}

fn hold_exit_record(pid: Pid) {
    if let Some(r) = EXIT_LOG.lock().pending_of_mut(pid) { r.hold = true; }
}

/// Make `pid`'s held exit record reportable; returns its parent tgid.
fn release_exit_hold(pid: Pid) -> Option<Pid> {
    let parent = EXIT_LOG.lock().pending_of_mut(pid).map(|r| { r.hold = false; r.parent_tgid });
    percpu::pexit_bump();
    parent
}

fn log_exit(rq: &mut runqueue::RunQueue, pid: Pid, status: ExitStatus, parent_tgid: Pid, pgid: Pid,
            is_process: bool, consumed: bool) {
    log_exit_q(rq, pid, status, parent_tgid, pgid, is_process, consumed, false)
}

/// `quiet`: the report is deferred (`notice_deferred`), its release wakes the waiters.
fn log_exit_q(rq: &mut runqueue::RunQueue, pid: Pid, status: ExitStatus, parent_tgid: Pid, pgid: Pid,
            is_process: bool, consumed: bool, quiet: bool) {
    ptrace::on_death(rq, pid, pgid, status, parent_tgid);
    let acct = exit_acct(rq, pid, is_process);
    let (exit_signal, parent_exec_id, sid, start_ns) = rq.find_pid(pid).map_or((17, 0, 0, 0), |t| (t.exit_signal, t.parent_exec_id, t.sid, t.start_ns));
    // Linux do_notify_parent: only a SIGCHLD child is auto-reaped.
    let consumed = consumed || (is_process && exit_signal_for(rq, parent_tgid, exit_signal, parent_exec_id) == 17 && parent_autoreaps(rq, parent_tgid));
    let own_cpu = rq.find_pid(pid).map_or((0, 0), |t| (acct.cpu_ns.saturating_sub(t.c_cpu_ns), acct.sys_ns.saturating_sub(t.c_sys_ns)));
    let comm = rq.find_pid(pid).and_then(|t| t.end_comm);
    EXIT_LOG.lock().insert(ExitRecord { pid, status, parent_tgid, pgid, sid, is_process, consumed, acct, exit_signal, parent_exec_id, hold: false, start_ns, own_cpu, comm });
    // /proc visibility of an exited process (a zombie until waited for) follows this record: the name-resolution memo must see it.
    runqueue::TASK_GEN.fetch_add(1, core::sync::atomic::Ordering::Release);
    // A parent parked in wait4 on this child: every exit passes through here
    // on its way out of the run queue, so this is the one edge its park can
    // rely on (lock-free; the next tick pays it). The child's SIGCHLD wakes it
    // too, but only when one is sent.
    // Keyed (lane panelwake): the WAIT park and the pidfd answer name these
    // objects by bits only (never refined) or by this exact key, so the key
    // reaches every real waiter and skips pollers that merely share the bit.
    // Immediate, not deferred to the tick (lane wakeup): the run queue is held
    // here, so wake the parked waiter in this very hold. `place_woken` queues
    // it (and kicks its CPU if idle) when the guard is released; deferring this
    // to the 100 Hz tick made every fork+wait cost a full tick (9.8 ms).
    if quiet { return; }
    rq.unblock_port_keyed(POLL_WAIT_CHANNEL, poll_key(poll_class::WAIT, parent_tgid));
    if is_process { rq.unblock_port_keyed(POLL_WAIT_CHANNEL, poll_key(poll_class::PIDFD, pid)); }
}

/// What a pidfd for process `tgid` reports: `(exited, reaped)`. Exited means
/// no thread of the group is still running (Linux `thread_group_exited`);
/// reaped means a waiter has consumed the leader's exit, or the leader is gone
/// from the run queue altogether.
pub fn process_exit_state(tgid: Pid) -> (bool, bool) {
    let (exited, reaped, _) = exit_state_and_start(tgid);
    (exited, reaped)
}

/// [`process_exit_state`] of the process that started at `start_ns` ([`process_is`]): once it has been reaped the answer stays
/// `(true, true)`, whoever has the number.
pub fn process_exit_state_of(pid: Pid, start_ns: u64) -> (bool, bool) {
    let reused = PIDS_REUSED.load(Ordering::Acquire);
    let (exited, reaped, start) = exit_state_and_start(pid);
    if reused && start != start_ns { (true, true) } else { (exited, reaped) }
}

/// [`process_exit_state`], and the start time of the process that has the number (0: nobody).
fn exit_state_and_start(tgid: Pid) -> (bool, bool, u64) {
    // Lane percpu: pidfd probes (~9 k/s on the laptop desktop) answered from
    // the generation-tagged cache without RUN_QUEUE; one in 256 fast answers
    // is re-derived under the lock as a check (`pexit_miss`, must stay 0).
    let gen_then = percpu::pexit_gen();
    let fast = percpu::pexit_lookup(tgid);
    if let Some((a, false)) = fast { return a; }
    let rq = RUN_QUEUE.lock();
    let gen = percpu::pexit_gen();
    let (exited, reaped) = process_exit_state_locked(&rq, tgid);
    let start = rq.find_pid(tgid).map(|t| t.start_ns).or_else(|| exit_logged_start(tgid)).unwrap_or(0);
    let a = (exited, reaped, start);
    match fast {
        Some((f, true)) => percpu::pexit_check(f, a, gen_then, gen),
        _ => percpu::pexit_store(tgid, gen, a),
    }
    a
}

fn process_exit_state_locked(rq: &RunQueue, tgid: Pid) -> (bool, bool) {
    let leader_zombie = match rq.find_pid(tgid) {
        // The scheduler recycles a zombie's slot eagerly; until a waiter
        // consumes its exit-log record it is still a zombie to userspace.
        // Its threads may outlive it (`group_settled`).
        None if !group_settled(rq, tgid) || exit_record_held(tgid) => return (false, false),
        None => return (true, !exit_logged_unconsumed(tgid)),
        // Lane waitreap: not exited for a pidfd until wait can collect it.
        Some(t) if t.notice_deferred => return (false, false),
        Some(t) if t.eff_state() == TaskState::Zombie && t.wait_reported => return (true, true),
        Some(t) => t.eff_state() == TaskState::Zombie,
    };
    if !leader_zombie { return (false, false); }
    // The leader may exit before its threads; only scan in that case.
    (group_settled(rq, tgid), false)
}

/// Lane proclife: is thread group `tgid` completely done — may its exit be
/// reported? True when every member still on the run queue is a Zombie that
/// `exit` saw as the group's last thread (`Task::mm_released`: the fd table
/// torn down, the address space dropped). Any other member — a thread still
/// running after its leader exited, a sibling a group kill marked Zombie on
/// another CPU, a thread parked for the kill loop — still holds the group's
/// address space (and is still the process, to the parent), and
/// is gone only once its CPU has switched away from it and its slot is
/// removed. Linux's `delay_group_leader` / `thread_group_empty`.
///
/// Until 2026-10-19 `wait_scan` reported a leader the moment it was marked
/// Zombie, so a group killed by a non-leader thread was waitable while that
/// thread still ran the kill loop with the process's fds open and its
/// address space live (killmt `exit_settle`).
fn group_settled(rq: &RunQueue, tgid: Pid) -> bool {
    if as_drop_pending(tgid) { return false; }
    for i in rq.thread_slots(tgid) {
        if let Some(t) = rq.get(i) {
            if t.tgid != tgid { continue; }
            if t.state == TaskState::Zombie && t.mm_released { continue; }
            // L5.12: a leader that exited ahead of its threads is done once it
            // is off its CPU (its slot is reaped by `reap_delayed_leader`).
            if t.state == TaskState::Zombie && t.delayed_leader && slot::on_cpu(i).is_none() { continue; }
            return false;
        }
    }
    true
}

/// L5.12: remove a settled group's delayed leader slot and log the *process*
/// exit under `tgid` (status = the leader's `exit_code`/`term_signal`; a group
/// kill stamps those first, as Linux reports `group_exit_code`). RUN_QUEUE
/// held, only when `group_settled(rq, tgid)`. The caller passes the result to
/// `finish_reaped_leader` once RUN_QUEUE is released.
fn reap_delayed_leader(rq: &mut RunQueue, tgid: Pid) -> Option<alloc::boxed::Box<Task>> {
    let idx = rq.find_pid_idx(tgid)?;
    let (status, ppid, pgid, reported) = {
        let l = rq.get(idx)?;
        if !(l.state == TaskState::Zombie && l.delayed_leader) || slot::on_cpu(idx).is_some() { return None; }
        (ExitStatus { code: l.exit_code, term_signal: l.term_signal }, l.ppid, l.pgid, l.wait_reported)
    };
    let parent_tgid = rq.find_pid(ppid).map(|p| p.tgid).unwrap_or(ppid);
    // Quiet: every caller follows with its own wake / group notice.
    log_exit_q(rq, tgid, status, parent_tgid, pgid, true, reported, true);
    release_quiesce_if_owner(tgid, tgid);
    rq.remove(idx)
}

/// No locks held: what the dispatch loop does for a reaped Task (exit hook =
/// releases the reply port owned by `tgid`, free the kernel stack, drop the
/// Box and with it the leader's Arc on the address space).
fn finish_reaped_leader(t: alloc::boxed::Box<Task>, sole: bool) {
    if t.group_killed { futex::remove_waiter(t.pid); }
    let hook_ptr = TASK_EXIT_HOOK.load(Ordering::Acquire);
    if !hook_ptr.is_null() {
        let hook: fn(u32) = unsafe { core::mem::transmute(hook_ptr) };
        hook(t.pid);
    }
    clear_comm(t.pid);
    free_kstack(t.kernel_stack);
    // Like the dispatch loop's drop: the group is not done until the Box is
    // gone. Save/restore, the caller may have its own pending drop marked.
    let cpu = unsafe { cpu_id() }.min(MAX_CPUS - 1);
    let has_as = t.address_space.is_some();
    let prev = if has_as { AS_DROP_TGID[cpu].swap(t.tgid, Ordering::AcqRel) } else { 0 };
    reap_close_space(&t, sole);
    drop(t);
    if has_as { AS_DROP_TGID[cpu].store(prev, Ordering::Release); }
    percpu::pexit_bump();
}

/// No slot of `rq` holds the very address space of `t` (a removed Task).
fn removed_space_unshared(rq: &RunQueue, t: &Task) -> bool {
    let mine = match t.address_space.as_ref() {
        // Every slot that uses a space holds a reference: with ours the only one,
        // there is nobody to look for.
        Some(a) if alloc::sync::Arc::strong_count(a) == 1 => return true,
        Some(a) => alloc::sync::Arc::as_ptr(a),
        None => return false,
    };
    for i in rq.live_slots() {
        if let Some(o) = rq.get(i) {
            if o.address_space.as_ref()
                .map_or(false, |a| core::ptr::eq(alloc::sync::Arc::as_ptr(a), mine)) { return false; }
        }
    }
    true
}

/// A Task removed from the run queue whose space no slot holds any more
/// (`sole`, decided in the removing RUN_QUEUE hold): close and tear down the
/// contents before the Box is dropped, so a stray `Arc` (an observer's clone)
/// does not postpone the free past the group's report.
///
/// Why no CPU walks the tables being freed: the dispatch loop's "detach" after
/// `cpu_switch_to` loads the kernel CR3 (x86_64) or the permanent zero root
/// (aarch64, TTBR0), so this CPU is off the space, and no other CPU can load a
/// space no slot refers to. On aarch64 that counts although the kernel runs from
/// TTBR1 and touches no user address here: the hardware may walk TTBR0 on its
/// own, and what a walk of a freed table leaves behind can belong to any address.
/// What was cached before the CPUs left goes with the flush at the start of
/// `release_contents`.
fn reap_close_space(t: &Task, sole: bool) {
    if !sole { return; }
    if asfree::any_armed() && asfree::legacy_is(t.tgid) { return; } // negative control
    if let Some(a) = t.address_space.as_ref() { close_address_space(a); }
}

/// Lane proclife: per CPU, the thread group whose just-removed member's `Task`
/// (and so its `Arc` on the group's address space) that CPU's dispatch loop is
/// still dropping, or 0. Set under RUN_QUEUE in the hold that removes the
/// slot, cleared once the Box is gone.
static AS_DROP_TGID: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];

/// Is some CPU still dropping a removed member of `tgid` (`AS_DROP_TGID`)?
fn as_drop_pending(tgid: Pid) -> bool {
    AS_DROP_TGID.iter().any(|a| a.load(Ordering::Acquire) == tgid)
}

/// What a process that ended tells its parent: `(parent_tgid, status, uid, exit_signal, parent_exec_id)`.
pub(crate) type ExitNotice = (Pid, ExitStatus, u32, u8, u32);

/// Linux do_notify_parent: the exit signal was meant for the program that made the child. If the parent runs another one by now it
/// gets SIGCHLD.
fn exit_signal_for(rq: &RunQueue, parent: Pid, exit_signal: u8, parent_exec_id: u32) -> u8 {
    if exit_signal != 17 && rq.find_pid(parent).is_some_and(|p| p.exec_id != parent_exec_id) { 17 } else { exit_signal }
}

/// Lane proclife: the parent notification of a process that has just become
/// reportable (`group_settled`), or None if
/// there is nothing to report (no exit pending for `tgid`, or no parent).
/// `uid` stands in when the leader's slot is gone; an `exit_signal` of 0 sends
/// nothing. Call with RUN_QUEUE held.
fn group_exit_notice(rq: &RunQueue, tgid: Pid, uid: u32) -> Option<ExitNotice> {
    if let Some(l) = rq.find_pid(tgid) {
        if l.eff_state() != TaskState::Zombie || l.wait_reported || l.ppid == 0 { return None; }
        let parent = rq.find_pid(l.ppid).map(|p| p.tgid).unwrap_or(l.ppid);
        return Some((parent, ExitStatus { code: l.exit_code, term_signal: l.term_signal }, l.uid, l.exit_signal, l.parent_exec_id));
    }
    EXIT_LOG.lock().pending_of(tgid).map(|r| (r.parent_tgid, r.status, uid, r.exit_signal, r.parent_exec_id))
}

/// The parent recorded for `tgid`'s exit right now (None: no record).
fn exit_logged_parent(tgid: Pid) -> Option<Pid> {
    EXIT_LOG.lock().pending_of(tgid).map(|e| e.parent_tgid)
}

/// Lane waitreap: the deferred task is gone (or no drop will run): make its
/// held exit record reportable, wake the waiters and send the notice, all in
/// one RUN_QUEUE hold. The parent comes from the record; when no pending record
/// is left (auto-reaped) the logged parent, then the one captured at exit.
fn release_deferred_report(d: (Pid, Option<ExitNotice>, Pid)) {
    let (dtgid, dn, dparent) = d;
    let mut rq = RUN_QUEUE.lock();
    let parent = release_exit_hold(dtgid)
        .or_else(|| exit_logged_parent(dtgid))
        .unwrap_or(dn.map_or(dparent, |n| n.0));
    rq.unblock_port_keyed(POLL_WAIT_CHANNEL, poll_key(poll_class::WAIT, parent));
    rq.unblock_port_keyed(POLL_WAIT_CHANNEL, poll_key(poll_class::PIDFD, dtgid));
    let resumed = dn.and_then(|n| post_exit_signal(&mut rq, dtgid, (parent, n.1, n.2, n.3, n.4)));
    drop(rq);
    exit_signal_resumed(resumed);
}

/// Post the exit signal of process `tgid` to its parent: SIGCHLD unless
/// clone/clone3 asked for another, 0 for none.
///
/// Call it in the RUN_QUEUE hold that makes the exit reportable, never later:
/// wait4 takes the same lock, so whoever collects the child already has the
/// signal pending, as on Linux (`do_notify_parent` runs under the lock wait4
/// needs). It used to go out from a worker afterwards, and a parent that had
/// long collected the child, and maybe installed a SIGCHLD handler since, got
/// a signal for a child it no longer had. Never earlier either: a handler that
/// polls wait(WNOHANG) must find the child reportable.
///
/// `si_code`/`si_status` come from `ExitStatus`, as `wait4`'s packed status and
/// `waitid`'s siginfo do: all three describe the same death and must agree.
///
/// Process-directed: it goes to any thread of the parent that has not masked it
/// (tokio blocks SIGCHLD on the main thread). The result is for
/// `exit_signal_resumed`, once the lock is released.
fn post_exit_signal(rq: &mut RunQueue, tgid: Pid, n: ExitNotice) -> Option<(Pid, Pid, u32)> {
    let (parent, status, uid, exit_sig, parent_exec_id) = n;
    let exit_sig = exit_signal_for(rq, parent, exit_sig, parent_exec_id);
    if exit_sig == 0 || exit_sig > 64 { return None; }
    let (_, _, resumed) = post_signal_process(rq, parent, exit_sig as u32, SigInfo::child(tgid, uid, status));
    // signalfd / sigtimedwait readers of the parent.
    rq.unblock_port_keyed(POLL_WAIT_CHANNEL, signal_edge_key(parent));
    resumed
}

/// The exit signal was SIGCONT and resumed a stopped parent: that parent's own
/// parent is told by a worker (it takes RUN_QUEUE again). No locks held.
fn exit_signal_resumed(resumed: Option<(Pid, Pid, u32)>) {
    if let Some((tgid, ppid, uid)) = resumed {
        if let Some(wq) = workqueue::system() {
            let _ = wq.queue_fn(move || notify_continued(tgid, ppid, uid));
        }
    }
}

/// A zombie a wait has already reaped: its slot lingers in the run queue until
/// the dispatch loop removes it, but the pid is gone for every user-visible
/// lookup (kill, /proc, pidfd_open), as on Linux.
pub(crate) fn reaped_zombie(t: &Task) -> bool {
    t.state == TaskState::Zombie && t.wait_reported
}

/// pidfd_open's target check: `Ok(())` for a process that can still be named
/// (live, or a zombie no waiter has consumed), ESRCH for one that is gone,
/// EINVAL for a thread that is not a group leader.
pub fn pidfd_target_check(pid: Pid) -> Result<(), isize> {
    let rq = RUN_QUEUE.lock();
    match rq.find_pid(pid) {
        None => if exit_logged_unconsumed(pid) { Ok(()) } else { Err(-3) },
        Some(t) if t.tgid != pid => Err(-22),
        Some(t) if reaped_zombie(t) => Err(-3),
        Some(_) => Ok(()),
    }
}

/// A process exit recorded in `EXIT_LOG` that no wait has consumed yet: the
/// zombie's slot is gone but the zombie, as userspace sees it, is not. Call
/// with RUN_QUEUE held (the lock order of `wait_scan`).
fn exit_logged_unconsumed(tgid: Pid) -> bool {
    EXIT_LOG.lock().pending_of(tgid).is_some()
}

/// `(parent_tgid, pgid, sid)` of process `tgid` when it is a zombie whose
/// run-queue slot the dispatch loop already recycled: its exit record is
/// logged and no wait has consumed it. Call with RUN_QUEUE held (lock order
/// RUN_QUEUE -> EXIT_LOG, as in `log_exit`).
///
/// Lane exitorder: such a process is still a zombie to every observer. Its
/// pidfd reads ready and waitid reports it, so /proc/<pid>/stat must read Z
/// and kill(pid, 0) must succeed, as on Linux, where a task is EXIT_ZOMBIE
/// before do_notify_pidfd publishes the exit. Before this, the vfs fell back
/// to "R (running)" for a pid absent from the run queue (syscalltest
/// pidfd_wake_conmon "proc_state=R" on x86_64 KVM).
fn exit_logged_zombie(tgid: Pid) -> Option<(Pid, Pid, Pid)> {
    EXIT_LOG.lock().pending_of(tgid).map(|e| (e.parent_tgid, e.pgid, e.sid))
}

/// kill(2) target check for a process absent from the run queue: true when
/// it is an unreaped zombie (see `exit_logged_zombie`), which Linux signals
/// successfully (the signal is discarded).
pub(crate) fn absent_zombie(tgid: Pid) -> bool {
    exit_logged_zombie(tgid).is_some()
}

/// True when an exited, not yet waited-for process of group `pgid` is in
/// `EXIT_LOG` — a zombie that still anchors its group (see
/// `cred::set_pgid_checked`). Call with RUN_QUEUE held.
pub(crate) fn exit_logged_pgid(pgid: Pid, sid: Pid) -> bool {
    EXIT_LOG.lock().any_pending(|e| e.pgid == pgid && e.sid == sid)
}

/// [`exit_logged_pgid`] for a group of any session: kill(2) of a group whose
/// last members are zombies succeeds. Call with RUN_QUEUE held.
pub(crate) fn exit_logged_group(pgid: Pid) -> bool {
    EXIT_LOG.lock().any_pending(|e| e.pgid == pgid)
}

/// The session of an exited, not yet waited-for process (getsid(2) on a
/// zombie). Call with RUN_QUEUE held.
pub(crate) fn exit_logged_sid(pid: Pid) -> Option<Pid> {
    EXIT_LOG.lock().pending_of(pid).map(|e| e.sid)
}

/// The process group of an exited, not yet waited-for process (getpgid(2)
/// on a zombie). Call with RUN_QUEUE held.
pub(crate) fn exit_logged_pgid_of(pid: Pid) -> Option<Pid> {
    EXIT_LOG.lock().pending_of(pid).map(|e| e.pgid)
}

pub fn get_exit_code(pid: Pid) -> Option<i32> {
    let log = EXIT_LOG.lock();
    if let Some(r) = log.pending_of(pid) { return Some(r.status.code); }
    for entry in log.recent.iter().filter_map(|e| e.as_ref()) {
        if entry.pid == pid { return Some(entry.status.code); }
    }
    None
}

// ── Kernel stacks ─────────────────────────────────────────────────────────────

/// Buddy order of a task's kernel stack: 2^5 = 32 pages = 128 KiB.
///
/// This lives in one place because it used to live in five, as a bare `4` next
/// to a bare `PAGE_SIZE * 16` — an allocation, a top-of-stack calculation and
/// two frees that all had to agree and that nothing checked.
///
/// 128 KiB rather than the 64 KiB it was through 2026-08-09. The stack has no
/// guard page: it is buddy-allocated physical memory reached through the HHDM,
/// so the frames underneath belong to other allocations and a frame that
/// outgrows the stack overwrites them without faulting. `f2fs::mount` did
/// exactly that with a 155,880 B frame (former work-tracker item 15) — and even after
/// that was fixed the largest legitimate frame in the kernel was 33,824 B,
/// i.e. 53 % of a 64 KiB stack consumed by a single frame with the whole call
/// chain below it still to pay for. `scripts/check-stack-frames.py` enforces
/// the ceiling that keeps this headroom real.
pub const KERNEL_STACK_ORDER: usize = 5;
/// Size of a task's kernel stack in bytes. Also its alignment: the buddy
/// allocator hands out naturally-aligned blocks, which is what lets
/// [`check_kernel_stack`] find the stack base from the stack pointer alone.
pub const KERNEL_STACK_SIZE: usize = mm::buddy::PAGE_SIZE << KERNEL_STACK_ORDER;

/// Written to the lowest word of every kernel stack at allocation and verified
/// on syscall return. An overflow walks down through it on its way into the
/// neighbouring allocation, so a mismatch means this task's frames went past
/// the bottom of its stack and corrupted memory that belongs to someone else.
const STACK_CANARY: u64 = 0x5354_4143_4B5F_4F4B; // "STACK_OK"

/// Stamp the canary into the lowest word of an unguarded kernel stack (the
/// fallback path; guarded stacks get theirs from `mm::kstack::alloc`).
pub fn arm_kernel_stack(stack_base_virt: usize) {
    unsafe { (stack_base_virt as *mut u64).write(STACK_CANARY); }
}

/// Allocate a task kernel stack and return its lowest virtual address (the
/// top is `+ KERNEL_STACK_SIZE`), zeroed, canary armed. Normally a guarded
/// stack from `mm::kstack` (unmapped space below it: an overflow faults).
/// Before that region is up, or when it is exhausted, a plain buddy block
/// reached through the HHDM -- the pre-guard behaviour.
pub fn alloc_kstack() -> Option<usize> {
    if let Some(b) = mm::kstack::alloc(mm::kstack::Kind::Task) { return Some(b); }
    let phys = mm::buddy::alloc(KERNEL_STACK_ORDER)?;
    let va = mm::phys_to_virt(phys);
    unsafe { (va as *mut u8).write_bytes(0, KERNEL_STACK_SIZE); }
    arm_kernel_stack(va);
    mm::kstack::note_fallback();
    Some(va)
}

/// [`alloc_kstack`] for a thread that a program makes: it counts for the memory limit of its cgroup, which may first have to make
/// room. Call without a lock.
pub fn alloc_user_kstack() -> Option<usize> {
    let by = oom::kernel_charge(mm::memcg::STACK, KERNEL_STACK_SIZE / mm::buddy::PAGE_SIZE)?;
    let base = alloc_kstack()?;
    mm::kstack::set_payer(base, by);
    Some(base)
}

/// Release a stack from [`alloc_kstack`].
pub fn free_kstack(base_virt: usize) {
    if base_virt == 0 { return; }
    if mm::kstack::free(base_virt) { return; }
    mm::buddy::free(mm::virt_to_phys(base_virt), KERNEL_STACK_ORDER);
}

/// Verify the canary of the kernel stack this call is running on.
///
/// Cheap enough for the syscall return path: one mask and one compare. The
/// mask is what makes it cheap — a naturally-aligned stack means the base is
/// just the stack pointer with the low bits cleared, so this needs no task
/// lookup and takes no lock. Returns `false` if the stack has been overrun.
///
/// Answers `true` when not running on a task kernel stack at all. The boot
/// stack is a `.bss` static in the kernel image — linked in the top-of-address
/// -space window, not the HHDM — with neither this alignment nor this canary,
/// so masking its stack pointer would read an unrelated word and report a
/// phantom overflow. The HHDM-window test is what distinguishes the two.
#[inline]
pub fn check_kernel_stack() -> bool {
    let probe = 0u64;
    let sp = &probe as *const u64 as usize;
    let hhdm = mm::phys_to_virt(0);
    // Task stacks are buddy frames reached through the HHDM, so they sit
    // within a physical-memory-sized window above its base. 1 TiB is far more
    // RAM than this kernel supports and far less than the ~128 TiB gap to the
    // kernel image, so it separates the two without needing the real size.
    if (sp < hhdm || sp - hhdm >= (1usize << 40)) && !mm::kstack::in_region(sp) { return true; }
    let base = sp & !(KERNEL_STACK_SIZE - 1);
    unsafe { (base as *const u64).read_volatile() == STACK_CANARY }
}

/// Report a blown kernel stack and kill the task that blew it.
///
/// Reported rather than ignored because the alternative is what item 15 cost:
/// the overflow lands in unrelated memory, and the failure surfaces later as
/// something with no visible connection to the stack — a page fault on a
/// different task, a corrupt page table, a boot that works on one host and not
/// another.
pub fn report_stack_overflow(pid: u32, syscall_no: usize) {
    extern "C" {
        fn arch_serial_putc(c: u8);
        fn print_hex(n: usize);
        fn print_number(n: u32);
    }
    fn s(msg: &str) { for &b in msg.as_bytes() { unsafe { arch_serial_putc(b) } } }
    s("\n*** KERNEL STACK OVERFLOW *** pid=");
    unsafe { print_number(pid) };
    s(" syscall=");
    unsafe { print_hex(syscall_no) };
    s("\n  A frame ran past the bottom of this task's ");
    unsafe { print_hex(KERNEL_STACK_SIZE) };
    s(" B kernel stack and\n  overwrote the allocation below it. Memory is already corrupt; the\n  task is being killed so the damage stops here. Run\n  scripts/check-stack-frames.py on the kernel to find the frame.\n");
}

// ── Context switching ─────────────────────────────────────────────────────────

/// Capacity of every per-CPU table, indexed by the dense logical CPU index
/// `cpu_id()` (0 = BSP; the online CPUs are exactly `0..active_cpu_count()`).
/// The arch layer maps hardware IDs (x86 APIC IDs, Arm MPIDRs — both sparse)
/// onto it and leaves any processor beyond it parked. 64 covers every
/// desktop part; the bound is also the width of the x86 TLB-shootdown ack
/// mask (a `u64`). Per-CPU static cost is a few KiB per slot (dominated by
/// the x86 double-fault stack and the scheduler context).
pub const MAX_CPUS: usize = 64;

/// A per-CPU slot on its own cache line (lane ctxsw): the per-CPU atomics
/// written on every switch used to sit eight to sixteen to a line, so two busy
/// vCPUs bounced the line on every dispatch, wake and syscall.
#[repr(align(64))]
pub struct Pad<T>(pub T);
impl<T> core::ops::Deref for Pad<T> {
    type Target = T;
    #[inline(always)]
    fn deref(&self) -> &T { &self.0 }
}
static mut SCHEDULER_CTX: [CpuContext; MAX_CPUS] = [const { CpuContext::zeroed() }; MAX_CPUS];
static mut CURRENT_CTX:   [*mut CpuContext; MAX_CPUS] = [core::ptr::null_mut(); MAX_CPUS];
/// PID running on each CPU (0 = idle / in scheduler).  Atomic because
/// `wake_up_an_idle_cpu` reads other CPUs' slots to find an idle target.
static CURRENT_PID: [crate::Pad<AtomicU32>; MAX_CPUS] = [const { crate::Pad(AtomicU32::new(0)) }; MAX_CPUS];
/// The task that ran last on each CPU, set when it is switched out: a task that kept interrupts masked until it parked or ended
/// gets its late tick after that, when `CURRENT_PID` is 0 already.
static LAST_RAN_PID: [crate::Pad<AtomicU32>; MAX_CPUS] = [const { crate::Pad(AtomicU32::new(0)) }; MAX_CPUS];
/// TGID of the task running on each CPU (0 = idle / in scheduler), published
/// by the dispatch path alongside [`CURRENT_PID`].
///
/// Exists purely so [`current_tgid`] does not have to call [`tgid_of`], which
/// takes the global `RUN_QUEUE` lock and linear-scans up to `MAX_TASKS` (256)
/// slots. That scan sits on hot syscall paths — the epoll ownership check runs
/// it on every `epoll_wait` — so four vCPUs end up contending the one lock to
/// answer a question about themselves. Profiling a live COSMIC session put
/// `tgid_of` at 10.6% of running guest CPU.
///
/// Safe to cache because a `Task`'s `tgid` is assigned once at creation and
/// never reassigned; only the pid→tgid lookup for *another* task still needs
/// the scan. The one exception — a non-leader `execve` whose leader is
/// already gone, promoted in `take_over_leader` — re-publishes both this
/// slot and the side table in the same `RUN_QUEUE` hold. (The ordinary
/// non-leader `execve` changes the thread's *pid*, never its tgid.)
static CURRENT_TGID: [crate::Pad<AtomicU32>; MAX_CPUS] = [const { crate::Pad(AtomicU32::new(0)) }; MAX_CPUS];
/// Active pid namespace of the task running on each CPU (0 = initial). Safe to
/// cache: `Task.pidns` is immutable after creation.
pub(crate) static CURRENT_PIDNS: [crate::Pad<AtomicU16>; MAX_CPUS] = [const { crate::Pad(AtomicU16::new(0)) }; MAX_CPUS];
/// Address space of the task running on each CPU (its own `Arc`'s pointee;
/// null = none / not dispatched), published at dispatch, cleared at
/// switch-back and re-published by `replace_address_space` (execve). Lets
/// `lock_leader_address_space` serve the running task's own page faults and
/// mm syscalls without RUN_QUEUE: that site was ~296 k RUN_QUEUE holds/s
/// (8 % of a CPU held, the top site by far) while a COSMIC session starts.
///
/// Why the pointer stays valid while it is published: it points into the
/// `Arc<AddressSpace>` held by the task running on this CPU. A running task
/// is never reaped (reaping happens at its own switch-back), nothing else
/// ever drops or replaces a task's `address_space` except that task's own
/// `execve`, which updates this slot in the same RUN_QUEUE hold, and
/// syscalls / fault handlers run with IRQs masked, so the reader cannot
/// migrate between reading `cpu_id()` and using the slot.
static CURRENT_AS: [core::sync::atomic::AtomicPtr<mm::vmm::AddressSpace>; MAX_CPUS] =
    [const { core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()) }; MAX_CPUS];
/// Reply port of the task running on each CPU (`u32::MAX` = none yet),
/// published at dispatch and by [`set_current_reply_port`], so
/// [`current_reply_port`] — the first step of every synchronous server call —
/// does not take `RUN_QUEUE` and scan for its own task. Safe for the same
/// reason as [`CURRENT_TGID`]: only the task itself ever changes its
/// `reply_port`, and it does so through `set_current_reply_port`.
static CURRENT_REPLY_PORT: [crate::Pad<AtomicU32>; MAX_CPUS] = [const { crate::Pad(AtomicU32::new(u32::MAX)) }; MAX_CPUS];
/// `&Task::sig_hint` of the task running on each CPU (null = none),
/// published at dispatch and cleared at switch-back, so the signal checks on
/// every syscall return and in every `interrupted()` can test "nothing to do"
/// without RUN_QUEUE (lane sigfast). Valid while published for the same
/// reason as [`CURRENT_AS`]: it points into the running task's own boxed
/// `Task`, which is never freed or moved while it runs (reaping happens at
/// its own switch-back, after this slot is cleared; `take_over_leader`
/// exchanges pids, not boxes), and the readers run with IRQs masked.
/// `&Task::seccomp` of the task running on each CPU (null = none); same
/// lifetime argument as [`CURRENT_SIGHINT`]. exec's non-leader identity
/// exchange swaps pids, not Task boxes, so the caller keeps its own slot.
static CURRENT_SECCOMP: [core::sync::atomic::AtomicPtr<seccomp::SeccompSlot>; MAX_CPUS] =
    [const { core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()) }; MAX_CPUS];

/// Seccomp state of the running task, when (and only when) it is active.
/// Lock-free: one per-CPU load + one Acquire load (no RUN_QUEUE).
#[inline]
pub fn current_seccomp() -> Option<&'static seccomp::SeccompSlot> {
    let cpu = unsafe { cpu_id() }.min(MAX_CPUS - 1);
    let p = CURRENT_SECCOMP[cpu].load(Ordering::Relaxed);
    if p.is_null() { return None; }
    let r = unsafe { &*p };
    if r.active() { Some(r) } else { None }
}

static CURRENT_SIGHINT: [core::sync::atomic::AtomicPtr<AtomicU32>; MAX_CPUS] =
    [const { core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()) }; MAX_CPUS];

/// Task-table slot of the task running on each CPU (`usize::MAX` = none),
/// published at dispatch and cleared at switch-back: where the running task
/// bumps its own per-thread rusage counters (`SchedSlot::nvcsw..io_rd`)
/// without RUN_QUEUE. The slot array is static, so a stale index can at
/// worst miscount, never touch freed memory; readers mask IRQs so the CPU
/// index and the slot they read belong together.
static CURRENT_SLOT: [crate::Pad<AtomicUsize>; MAX_CPUS] = [const { crate::Pad(AtomicUsize::new(usize::MAX)) }; MAX_CPUS];

/// Per slot: parent tgid of a thread-group LEADER (0 = unknown / not a
/// leader). Written by `RunQueue::note_ppid` under RUN_QUEUE; read lock-free by
/// [`current_leader_ppid_fast`] so `getppid` skips the global lock (lane scwork).
pub(crate) static SLOT_PPID: mm::tasktab::TaskArray<AtomicU32, {mm::tasktab::idx::SLOT_PPID}, {runqueue::MAX_TASKS}> = mm::tasktab::TaskArray::new();

/// The running task's parent tgid, when it is a thread-group leader whose
/// mirror is set; `None` -> take the locked path.
#[inline]
pub fn current_leader_ppid_fast() -> Option<Pid> {
    let (fl, cpu) = ksync::irq_save_cpu();
    let r = slot_idx_on(cpu).map_or(0, |i| SLOT_PPID[i].load(Ordering::Relaxed));
    ksync::irq_restore_cpu(fl, cpu);
    if r != 0 { Some(r) } else { None }
}

/// [`current_slot_idx`] for a caller that already has IRQs masked.
#[inline]
pub(crate) fn current_slot_idx_irqoff() -> Option<usize> { slot_idx_on(unsafe { cpu_id() }) }

/// The same, for a caller that has the number of its CPU.
#[inline]
pub(crate) fn slot_idx_on(cpu: usize) -> Option<usize> {
    let i = if cpu < MAX_CPUS { CURRENT_SLOT[cpu].load(Ordering::Relaxed) } else { usize::MAX };
    if i < runqueue::MAX_TASKS { Some(i) } else { None }
}

/// The running task's run-queue slot index (stable across migration).
#[inline]
pub(crate) fn current_slot_idx() -> Option<usize> {
    let (fl, cpu) = ksync::irq_save_cpu();
    let i = slot_idx_on(cpu);
    ksync::irq_restore_cpu(fl, cpu);
    i
}

/// Run `f` on the running task's `SchedSlot` (nothing when there is none).
#[inline]
fn with_current_slot<R>(f: impl FnOnce(&slot::SchedSlot) -> R) -> Option<R> {
    let (fl, cpu) = ksync::irq_save_cpu();
    let r = slot_idx_on(cpu).map(|i| f(slot::slot(i)));
    ksync::irq_restore_cpu(fl, cpu);
    r
}

/// A block-device read is being issued on behalf of the running task (called
/// by `drivers::blkdev`): the page-fault path counts a file fault as major
/// only when its read reached a device, so page-cache hits stay minor.
pub fn note_block_read() {
    let _ = with_current_slot(|s| s.io_rd.fetch_add(1, Ordering::Relaxed));
}

/// Device reads the running task has issued so far (see [`note_block_read`]).
fn current_block_reads() -> u64 {
    with_current_slot(|s| s.io_rd.load(Ordering::Relaxed)).unwrap_or(0)
}

/// `monotonic_ns` at which each CPU last dispatched a task (the sync-wake
/// grace window of `percpu::flush_sync_kick_syscall` counts from it).
pub(crate) static DISPATCH_NS: [crate::Pad<AtomicU64>; MAX_CPUS] = [const { crate::Pad(AtomicU64::new(0)) }; MAX_CPUS];

/// A user task (one with an address space) is dispatched on `cpu` — the
/// caller, from task context on `cpu`, is that task inside a syscall or
/// fault, which leaves through a syscall return or a switch-out.
#[inline]
pub(crate) fn current_is_user_task(cpu: usize) -> bool {
    cpu < MAX_CPUS && !CURRENT_AS[cpu].load(Ordering::Relaxed).is_null()
}

/// Active CPU count (phase 2 queue placement / steal bounds).
#[inline]
pub(crate) fn active_cpus() -> usize {
    unsafe { arch_active_cpu_count() }.min(MAX_CPUS).max(1)
}

/// No task is dispatched on `cpu` (idle, or between two tasks).
#[inline]
pub(crate) fn cpu_is_idle(cpu: usize) -> bool {
    cpu < MAX_CPUS && CURRENT_PID[cpu].load(Ordering::Relaxed) == 0
}

/// Every SMT sibling of `cpu` is idle too (and is not the caller's CPU).
pub(crate) fn core_idle_except(cpu: usize) -> bool {
    let n = active_cpus();
    let me = unsafe { cpu_id() };
    let core = unsafe { arch_core_of(cpu) };
    (0..n).all(|j| j == cpu || unsafe { arch_core_of(j) } != core
        || (j != me && CURRENT_PID[j].load(Ordering::Relaxed) == 0))
}

/// Some CPU other than the caller's is idle (no task dispatched): the
/// hung-ready watchdog only fires when a Ready task could have run.
///
/// "Idle" = has found nothing to run for at least `IDLE_FOR_NS` (it went
/// through several empty picks and ticks), not merely "between two tasks":
/// under load every CPU passes through CURRENT_PID == 0 at each switch, and
/// that made the watchdog fire for every waiting task of a 2048-process
/// fork storm on x86 TCG (phase 1, first run).
pub(crate) fn some_other_cpu_idle() -> bool {
    const IDLE_FOR_NS: u64 = 50_000_000;
    let n = unsafe { arch_active_cpu_count() }.min(MAX_CPUS);
    let me = unsafe { cpu_id() };
    let now = monotonic_ns();
    (0..n).any(|i| {
        let since = IDLE_SINCE[i].load(Ordering::Relaxed);
        i != me && since != 0 && now.saturating_sub(since) >= IDLE_FOR_NS
    })
}

/// Per CPU: `monotonic_ns()` when it last found nothing to run after
/// running something (0 = it is running tasks). Set by the idle branch of
/// `scheduler_run_loop`, cleared at every dispatch.
static IDLE_SINCE: [crate::Pad<AtomicU64>; MAX_CPUS] = [const { crate::Pad(AtomicU64::new(0)) }; MAX_CPUS];

/// The running task's signal hint is clear: no signal work can be pending
/// for it (see `Task::sig_hint`). `false` = unknown, check under RUN_QUEUE.
#[inline]
pub fn current_sig_quiet() -> bool { sig_quiet_on(unsafe { cpu_id() }.min(MAX_CPUS - 1)) }

/// The same, for a caller that has the number of its CPU.
#[inline]
pub(crate) fn sig_quiet_on(cpu: usize) -> bool {
    let p = CURRENT_SIGHINT[cpu].load(Ordering::Relaxed);
    !p.is_null() && unsafe { (*p).load(Ordering::Acquire) } == 0
}

extern "C" {
    fn arch_set_page_table(root: usize);
    /// Detach this CPU from any task page table (x86-64: reload the boot
    /// kernel CR3, so that an exited task's freed page tables are never left
    /// live on a CPU; AArch64: TTBR0 gets the permanent zero root, see
    /// `reap_close_space`).  Called after every switch-back.
    fn arch_load_kernel_page_table();
    fn arch_set_kernel_stack(rsp: u64);
    /// x86-64: the user GS.base the next return to user mode on this CPU
    /// loads. AArch64: no-op.
    #[cfg(not(target_arch = "x86_64"))]
    fn arch_cpu_id() -> usize;
    fn arch_timer_check_alive() -> bool;
    /// Park this CPU until an interrupt (or a monitored-line write); IRQs masked on entry and exit.
    fn arch_cpu_idle(cpu: usize);
    /// x86_64: touch the target's MWAIT line after `PREEMPT_NEEDED` (no-op unless MWAIT idle is on).
    #[cfg(target_arch = "x86_64")]
    fn arch_cpuidle_kick(cpu: usize);
    /// Arm this CPU's one-shot timer for the absolute `monotonic_ns()` instant
    /// `deadline_ns` if it is sooner than whatever is armed already.
    fn arch_timer_arm_deadline(deadline_ns: u64);
    /// Monotonic nanoseconds since boot (sub-tick), for CPU-time accounting.
    fn arch_monotonic_ns() -> u64;
    /// `arch_monotonic_ns` for the system call entry only: without the barrier
    /// that keeps the counter read behind earlier instructions.
    #[cfg(target_arch = "aarch64")]
    fn arch_syscall_entry_ns() -> u64;
    /// The free-running counter behind it, read in program order.
    fn arch_clock_count() -> u64;
    /// Cumulative hypervisor steal ns of a CPU (x86 KVM; 0 elsewhere); the
    /// `_self` form is called by the CPU itself and registers it on first use.
    fn arch_steal_ns_self(cpu: usize) -> u64;
    fn arch_steal_ns(cpu: usize) -> u64;
    /// The host reports the stolen time of `cpu` (otherwise `arch_steal_ns` is always 0).
    fn arch_steal_known(cpu: usize) -> bool;
    pub fn arch_alloc_page_table_root() -> usize;
    /// Send a reschedule IPI to `cpu` (x86-64: LAPIC vector 0x40; AArch64: SGI 1).
    fn arch_send_resched_ipi(cpu: usize);
    /// Number of CPUs that have entered the scheduler (BSP + booted APs).
    fn arch_active_cpu_count() -> usize;
    /// Physical core a logical CPU belongs to (SMT topology; identity when
    /// the platform exposes no SMT).
    fn arch_core_of(cpu: usize) -> usize;
}

#[inline(always)]
pub unsafe fn cpu_id() -> usize {
    // Same as `arch_cpu_id` (GS_BASE is this CPU's PER_CPU block, index at +16),
    // inlined: this sits on every irq_save / RQ lock.
    #[cfg(all(target_arch = "x86_64", not(test)))]
    {
        let c: usize;
        core::arch::asm!("mov {}, gs:[16]", out(reg) c, options(nostack, preserves_flags, readonly));
        c
    }
    #[cfg(not(all(target_arch = "x86_64", not(test))))]
    { arch_cpu_id() }
}

/// Number of CPUs that have entered the scheduler (BSP + booted APs),
/// clamped to `MAX_CPUS` and to at least 1.
///
/// Callers outside this module (e.g. `sys_sched_getaffinity`) must not call
/// the raw `arch_active_cpu_count()` extern directly — this wrapper is the
/// safe, clamped entry point.
pub fn active_cpu_count() -> usize {
    let n = unsafe { arch_active_cpu_count() };
    n.clamp(1, MAX_CPUS)
}

/// `PREEMPT_NEEDED[cpu]` is set (the idle path re-checks it after MONITOR).
#[inline]
pub fn preempt_pending(cpu: usize) -> bool {
    cpu < MAX_CPUS && PREEMPT_NEEDED[cpu].load(Ordering::Acquire)
}

/// Mark `cpu` as needing a reschedule and, if it is a remote CPU, kick it
/// with a reschedule IPI so it acts on the flag promptly (an idle CPU is
/// sitting in `hlt`/`wfi`; a busy one preempts at the IPI return path).
#[track_caller]
pub fn trigger_preempt(cpu: usize) {
    if cpu >= MAX_CPUS { return; }
    PREEMPT_NEEDED[cpu].store(true, Ordering::Release);
    if cpu != unsafe { cpu_id() } {
        // After the flag, before the IPI (the IPI is always sent): wakes a CPU parked in MWAIT early.
        #[cfg(target_arch = "x86_64")]
        unsafe { arch_cpuidle_kick(cpu); }
        ipi_note(core::panic::Location::caller());
        unsafe { arch_send_resched_ipi(cpu); }
    } else {
        // No IPI to ourselves: the way back to user mode switches.
        rseq::resched_at_return(cpu);
    }
}

/// Resched IPIs by call site (the `#[track_caller]` chain of `trigger_preempt`
/// / `wake_up_an_idle_cpu`): `/proc/rqhold` `ipi_sites`. Which wake path pays
/// an IPI is what a VM-exit profile of a ping-pong cannot tell.
const IPI_SITES: usize = 24;
static IPI_SITE_LOC: [AtomicUsize; IPI_SITES] = [const { AtomicUsize::new(0) }; IPI_SITES];
static IPI_SITE_N: [AtomicU64; IPI_SITES] = [const { AtomicU64::new(0) }; IPI_SITES];

fn ipi_note(loc: &'static core::panic::Location<'static>) {
    let a = loc as *const _ as usize;
    for i in 0..IPI_SITES {
        let cur = IPI_SITE_LOC[i].load(Ordering::Relaxed);
        if cur == a || (cur == 0 && IPI_SITE_LOC[i].compare_exchange(0, a, Ordering::Relaxed, Ordering::Relaxed)
            .map_or_else(|c| c == a, |_| true)) {
            IPI_SITE_N[i].fetch_add(1, Ordering::Relaxed);
            return;
        }
    }
}

pub fn fmt_ipi_sites(f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    write!(f, "\n# ipi_sites")?;
    for i in 0..IPI_SITES {
        let a = IPI_SITE_LOC[i].load(Ordering::Relaxed);
        if a == 0 { break; }
        let loc = unsafe { &*(a as *const core::panic::Location<'static>) };
        write!(f, " {}:{}={}", loc.file().rsplit('/').next().unwrap_or(""), loc.line(), IPI_SITE_N[i].load(Ordering::Relaxed))?;
    }
    Ok(())
}

/// Sync wake (lane wakeup): a user task in a syscall that has just made one
/// task Ready in this RUN_QUEUE hold queues it on its own CPU, as futex wake
/// does. The waker usually blocks next (pipe ping-pong, wait/exit, signal
/// hand-off) and this CPU then picks the wakee directly: no idle-CPU kick,
/// no steal, no IPI (each IPI is two APIC exits plus the target's wake-up on a
/// VM). A waker that keeps running pays the kick deferred by
/// `wake_up_an_idle_cpu_sync` at its syscall return, as before. Call under the
/// RUN_QUEUE hold, before releasing it; task context only.
#[inline]
fn sync_flush(rq: &mut runqueue::RunQueue) {
    let me = unsafe { cpu_id() };
    if current_is_user_task(me) { prof::ctr(5); rq.flush_woken_sync(Some(me)); } else { prof::ctr(6); }
}

/// Find an idle CPU and send it a reschedule IPI.  Called whenever new work
/// becomes runnable (spawn, fork/clone, port unblock, futex wake, signal).
///
/// Lane percpu phase 4: every wake and new task is placed on a CPU's queue
/// and that CPU is kicked if it idles (`RunQueue::flush_woken`,
/// `enqueue`), so this is only the BALANCE kick now: it wakes an idle CPU
/// when some busy CPU (or this one) has queued work it could steal, and
/// does nothing otherwise — no more IPIs to CPUs that wake up to an empty
/// queue.
///
/// SMT-aware: prefers an idle CPU whose *whole core* is idle, so new work
/// lands on an unused physical core before doubling up on the hyperthread
/// sibling of a busy one — SMT siblings share execution resources, so two
/// tasks on one core run slower than two tasks on two cores.
#[track_caller]
pub fn wake_up_an_idle_cpu() {
    let n = unsafe { arch_active_cpu_count() }.min(MAX_CPUS);
    if n <= 1 { return; }
    let me = unsafe { cpu_id() };
    if !cpuq::stealable_work(me) { return; }

    let mut fallback: Option<usize> = None;
    for i in 0..n {
        if i == me { continue; }
        if CURRENT_PID[i].load(Ordering::Relaxed) != 0 { continue; }

        // Idle candidate — check whether its SMT siblings are idle too.
        let core = unsafe { arch_core_of(i) };
        let mut core_idle = true;
        for j in 0..n {
            if j == i { continue; }
            if unsafe { arch_core_of(j) } != core { continue; }
            if j == me || CURRENT_PID[j].load(Ordering::Relaxed) != 0 {
                core_idle = false;
                break;
            }
        }
        if core_idle {
            trigger_preempt(i);
            return;
        }
        if fallback.is_none() { fallback = Some(i); }
    }
    if let Some(i) = fallback {
        trigger_preempt(i);
    }
}

// ── Stop-the-world fork (CoW quiesce) ────────────────────────────────────────
//
// fork() from a multithreaded process must not let sibling threads run while
// clone_as downgrades live PTEs: a sibling holding a stale writable TLB
// entry writes straight into a frame the child now shares — no fault, no
// copy, silent cross-process corruption (observed as std's Process struct
// getting zeroed under brush/tokio). Dispatch of the forking thread's
// siblings is suspended (pick_next filter) and every mid-flight sibling is
// IPI'd off its CPU before the address-space clone begins; the final
// broadcast TLB shootdown then closes the stale-entry window before any
// sibling can run again.
static QUIESCE_TGID:   AtomicU32 = AtomicU32::new(0);
static QUIESCE_EXCEPT: AtomicU32 = AtomicU32::new(0);

/// pick_next filter: true when `pid`/`tgid` must not be dispatched right now.
pub(crate) fn quiesce_filtered(tgid: Pid, pid: Pid) -> bool {
    let q = QUIESCE_TGID.load(Ordering::Acquire);
    q != 0 && tgid == q && pid != QUIESCE_EXCEPT.load(Ordering::Acquire)
}

/// Suspend dispatch of every other thread of `tgid` and wait until none is
/// mid-flight on any CPU. Returns false (no-op) for single-threaded
/// processes. Serializes concurrent forks via CAS on the quiesce slot.
/// Call `unquiesce_thread_group` when done (only if this returned true).
pub fn quiesce_thread_group(tgid: Pid, except: Pid) -> bool {
    {
        let rq = RUN_QUEUE.lock();
        let mut has_sibling = false;
        for i in rq.thread_slots(tgid) {
            if let Some(t) = rq.get(i) {
                if t.tgid == tgid && t.pid != except { has_sibling = true; break; }
            }
        }
        if !has_sibling { return false; }
    }
    // One quiesce at a time system-wide.
    if lockdep::on() { lockdep::slot_acquire(core::ptr::addr_of!(QUIESCE_TGID) as usize, true); }
    while QUIESCE_TGID
        .compare_exchange(0, tgid, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        irq_window();
        core::hint::spin_loop();
    }
    QUIESCE_EXCEPT.store(except, Ordering::Release);
    // Lane percpu: picks run under their CPU's RQ lock only. Lock and drop
    // every one: a pick that read the filter before the store above has
    // claimed its task by the time we get the lock (so the on_cpu poll below
    // sees it), and every later pick sees the filter.
    for c in 0..active_cpus() { drop(cpuq::lock(c)); }
    // Kick every sibling off its CPU and wait for the last one to land.
    loop {
        let mut running_cpu: Option<usize> = None;
        {
            let rq = RUN_QUEUE.lock();
            for i in rq.thread_slots(tgid) {
                if let Some(t) = rq.get(i) {
                    if t.tgid == tgid && t.pid != except {
                        if let Some(c) = t.on_cpu() { running_cpu = Some(c); break; }
                    }
                }
            }
        }
        match running_cpu {
            None => break,
            Some(c) => {
                trigger_preempt(c);
                irq_window();
                core::hint::spin_loop();
            }
        }
    }
    true
}

/// Release the dispatch suspension taken by `quiesce_thread_group`.
pub fn unquiesce_thread_group() {
    QUIESCE_EXCEPT.store(0, Ordering::Release);
    QUIESCE_TGID.store(0, Ordering::Release);
    // The filtered siblings stayed queued on their CPUs, which may have gone
    // idle meanwhile.
    cpuq::kick_idle_with_work();
}

/// A task being reaped while it owns the fork quiesce (it was killed by a
/// sibling's `exit_group` in the middle of its own fork) must release it,
/// or no process on the machine ever forks again — the CAS in
/// `quiesce_thread_group` would spin on a slot whose owner no longer exists.
fn release_quiesce_if_owner(tgid: Pid, pid: Pid) {
    if QUIESCE_TGID.load(Ordering::Acquire) == tgid
        && QUIESCE_EXCEPT.load(Ordering::Acquire) == pid
    {
        unquiesce_thread_group();
    }
}

static PID1_RESERVED: AtomicBool = AtomicBool::new(true);

/// A kernel thread's pid: as [`alloc_pid`], but never pid 1 while it is still
/// unclaimed (the first non-kthread task gets it).
fn alloc_kthread_pid() -> Pid {
    {
        let mut g = NEXT_PID.lock();
        if *g == 1 && PID1_RESERVED.load(Ordering::Acquire) { *g = 2; }
    }
    alloc_pid_inner(false).unwrap_or(0)
}

pub fn alloc_pid() -> Pid { alloc_pid_inner(true).unwrap_or(0) }

/// Fork's allocator: None (EAGAIN) once every pid below `pid_max` is in use.
pub fn try_alloc_pid() -> Option<Pid> { alloc_pid_inner(true) }

/// Linux RESERVED_PIDS: a wrapped allocation restarts here.
pub const RESERVED_PIDS: Pid = 300;
/// Linux's default (and ceiling) `pid_max`.
pub const PID_MAX: Pid = 4_194_304;
static PID_MAX_RT: AtomicU32 = AtomicU32::new(PID_MAX);
/// Runtime `kernel.pid_max` (exclusive upper bound of every pid).
pub fn pid_max() -> Pid { PID_MAX_RT.load(Ordering::Relaxed) }
/// Linux's lower bound: `max(RESERVED_PIDS + 1, 8 * cpus)`.
pub fn pid_max_min() -> Pid { core::cmp::max(RESERVED_PIDS + 1, 8 * (active_cpu_count().max(1) as Pid)) }
/// Write `kernel.pid_max`: EINVAL outside [`pid_max_min`, 4194304].
pub fn set_pid_max(v: u64) -> Result<(), isize> {
    if v < pid_max_min() as u64 || v > PID_MAX as u64 { return Err(-22); }
    PID_MAX_RT.store(v as Pid, Ordering::Relaxed);
    Ok(())
}

/// In-use bitmap, allocated at the first wrap only (before it pids are
/// monotonic and nothing can collide). A bit is set for every pid, pgid, sid
/// or zombie that exists when the map is rebuilt and for every pid handed out
/// since; stale bits only make the allocator conservative until the next wrap
/// rebuilds the map from the live state.
struct PidMap { bits: alloc::vec::Vec<u64> }
static PIDMAP: Mutex<PidMap> = Mutex::new(PidMap { bits: alloc::vec::Vec::new() });
static PID_WRAPPED: AtomicBool = AtomicBool::new(false);
/// The last few allocations: a pid is handed out before its task is enqueued,
/// so a rebuild in that window must not see it as free.
const PID_RECENT: usize = 32;
static RECENT: [AtomicU32; PID_RECENT] = [const { AtomicU32::new(0) }; PID_RECENT];
static RECENT_SEQ: AtomicU32 = AtomicU32::new(0);

fn pidmap_set(m: &mut PidMap, pid: Pid) {
    let w = (pid / 64) as usize;
    if w < m.bits.len() { m.bits[w] |= 1u64 << (pid % 64); }
}
fn pidmap_test(m: &PidMap, pid: Pid) -> bool {
    let w = (pid / 64) as usize;
    w >= m.bits.len() || m.bits[w] >> (pid % 64) & 1 != 0
}

/// Rebuild the map from live tasks (pid, tgid, pgid, sid), unreaped zombies,
/// pending set_tid claims and the recent allocations. Caller holds NEXT_PID
/// and PID_SETS, in that order (the `reserve_pid` order).
fn pidmap_rebuild(sets: &mut PidSets, max: Pid) {
    let mut bits = alloc::vec::Vec::new();
    let words = (max as usize + 63) / 64;
    if bits.try_reserve_exact(words).is_err() { return; }
    bits.resize(words, 0u64);
    let mut m = PidMap { bits };
    for p in 0..RESERVED_PIDS.min(max) { pidmap_set(&mut m, p); }
    pidmap_set(&mut m, 0);
    {
        let rq = RUN_QUEUE.lock();
        for i in rq.live_slots() {
            if let Some(t) = rq.get(i) {
                pidmap_set(&mut m, t.pid); pidmap_set(&mut m, t.tgid);
                pidmap_set(&mut m, t.pgid); pidmap_set(&mut m, t.sid);
            }
        }
        EXIT_LOG.lock().for_each_pending(|r| {
            pidmap_set(&mut m, r.pid); pidmap_set(&mut m, r.pgid); pidmap_set(&mut m, r.sid);
        });
    }
    // Claims ahead of the counter are live tasks (in the map now) or stale.
    sets.ahead.clear();
    PID_AHEAD.store(false, Ordering::Relaxed);
    for &p in sets.inflight.iter() { pidmap_set(&mut m, p); }
    for r in RECENT.iter() { pidmap_set(&mut m, r.load(Ordering::Relaxed)); }
    *PIDMAP.lock() = m;
}

fn alloc_pid_inner(may_take_one: bool) -> Option<Pid> {
    let mut pid_guard = NEXT_PID.lock();
    // Pid 1 is /bin/init's: a kernel thread spawned before it (btusb, the boot
    // canary) must not take it (`alloc_kthread_pid`).
    if may_take_one && PID1_RESERVED.swap(false, Ordering::AcqRel) && *pid_guard >= 2 { return Some(1); }
    let max = pid_max();
    let mut rebuilt = false;
    loop {
        let mut pid = *pid_guard;
        if pid >= max || PID_WRAPPED.load(Ordering::Relaxed) && pid < RESERVED_PIDS {
            // Wrap: restart at RESERVED_PIDS over a freshly built map. A second
            // wrap inside one call means the whole range is in use.
            if rebuilt { return None; }
            let mut sets = PID_SETS.lock();
            pidmap_rebuild(&mut sets, max);
            drop(sets);
            PIDS_REUSED.store(true, Ordering::Release);
            PID_WRAPPED.store(true, Ordering::Relaxed);
            rebuilt = true;
            pid = RESERVED_PIDS;
            *pid_guard = pid;
        }
        *pid_guard = pid + 1;
        if PID_WRAPPED.load(Ordering::Relaxed) {
            let mut m = PIDMAP.lock();
            if m.bits.is_empty() { return None; }
            if (pid / 64) as usize >= m.bits.len() {
                // pid_max was raised after the map was built: rebuild at its size.
                drop(m);
                if rebuilt { return None; }
                let mut sets = PID_SETS.lock();
                pidmap_rebuild(&mut sets, max);
                drop(sets);
                rebuilt = true;
                *pid_guard = pid;
                continue;
            }
            if pidmap_test(&m, pid) {
                // Skip a full word of in-use pids at once.
                let w = (pid / 64) as usize;
                if m.bits[w] == !0u64 { *pid_guard = (w as Pid + 1) * 64; }
                continue;
            }
            if pid_held(pid) { continue; }
            pidmap_set(&mut m, pid);
        }
        // A pid clone3's set_tid chose ahead of the counter is skipped.
        if PID_AHEAD.load(Ordering::Relaxed) && PID_SETS.lock().ahead.remove(&pid) {
            PID_AHEAD.store(!PID_SETS.lock().ahead.is_empty(), Ordering::Relaxed);
            continue;
        }
        let n = RECENT_SEQ.fetch_add(1, Ordering::Relaxed) as usize % PID_RECENT;
        RECENT[n].store(pid, Ordering::Relaxed);
        return Some(pid);
    }
}

/// clone3 `set_tid` bookkeeping: pids chosen at or above the counter (which
/// `alloc_pid` must skip) and pids chosen but not yet on the run queue (so
/// two racing requests cannot both take one).
struct PidSets {
    ahead: alloc::collections::BTreeSet<Pid>,
    inflight: alloc::vec::Vec<Pid>,
}
static PID_SETS: Mutex<PidSets> = Mutex::new(PidSets {
    ahead: alloc::collections::BTreeSet::new(), inflight: alloc::vec::Vec::new() });
static PID_AHEAD: AtomicBool = AtomicBool::new(false);

/// clone3 `set_tid`: claim `want` as the next child's pid. EINVAL outside
/// 1..=PID_MAX, EEXIST when a live task, process group, session or unreaped
/// zombie uses it (Linux: the pid number is still allocated). The caller
/// must `release_reserved_pid` once the child is enqueued or the clone failed.
pub fn reserve_pid(want: Pid) -> Result<(), isize> {
    if want == 0 || want >= pid_max() { return Err(-22); }
    let next = NEXT_PID.lock();
    let mut sets = PID_SETS.lock();
    if sets.inflight.contains(&want) || sets.ahead.contains(&want) { return Err(-17); }
    {
        let rq = RUN_QUEUE.lock();
        for i in rq.live_slots() {
            if let Some(t) = rq.get(i) {
                if t.pid == want || t.tgid == want || t.pgid == want || t.sid == want { return Err(-17); }
            }
        }
        if EXIT_LOG.lock().pending_of(want).is_some() { return Err(-17); }
    }
    if want < *next { PIDS_REUSED.store(true, Ordering::Release); }
    if pid_held(want) { return Err(-17); }
    let wrapped = PID_WRAPPED.load(Ordering::Relaxed);
    if wrapped { let mut m = PIDMAP.lock(); pidmap_set(&mut m, want); }
    if want >= *next && !wrapped {
        sets.ahead.insert(want);
        PID_AHEAD.store(true, Ordering::Relaxed);
    }
    sets.inflight.push(want);
    Ok(())
}

/// The child that `reserve_pid(pid)` was for is on the run queue (or was
/// never created).
pub fn release_reserved_pid(pid: Pid) {
    PID_SETS.lock().inflight.retain(|&p| p != pid);
}

/// A fresh filesystem-context group id (see `Task::fs_id`).
pub(crate) fn new_fs_id() -> u32 {
    static NEXT_FS_ID: AtomicU32 = AtomicU32::new(1);
    NEXT_FS_ID.fetch_add(1, Ordering::Relaxed).max(1)
}

/// Live (non-zombie) threads of thread group `tgid`.
pub fn thread_count(tgid: Pid) -> usize {
    let rq = RUN_QUEUE.lock();
    rq.thread_slots(tgid).filter_map(|i| rq.get(i))
        .filter(|t| t.tgid == tgid && t.state != TaskState::Zombie).count()
}

/// unshare(CLONE_FS): the calling thread leaves its filesystem-context group,
/// keeping the current values as its own.
pub fn unshare_fs() {
    let pid = current_pid();
    if let Some(t) = RUN_QUEUE.lock().find_pid_mut(pid) { t.fs_id = 0; }
}

/// Does a live task other than `pid` share its filesystem context (Linux
/// `fs->users`)? With `outside`, only tasks of other thread groups count: the
/// threads of one process always share it.
pub(crate) fn fs_shared_locked(rq: &runqueue::RunQueue, pid: Pid, outside: bool) -> bool {
    let (fid, tgid) = match rq.find_pid(pid) { Some(t) => (t.fs_id, t.tgid), None => return false };
    fid != 0 && rq.live_slots().filter_map(|i| rq.get(i))
        .any(|o| o.fs_id == fid && o.pid != pid && o.state != TaskState::Zombie && !(outside && o.tgid == tgid))
}

/// Does a process other than the caller's share its cwd, root and umask
/// (CLONE_FS)? Exec grants no set-ID ids then (Linux LSM_UNSAFE_SHARE).
pub fn fs_shared_outside_group() -> bool {
    fs_shared_locked(&RUN_QUEUE.lock(), current_pid(), true)
}

/// The tasks that see a cwd/root/umask change made by `pid`: itself and,
/// with a filesystem-context group, every live member (CLONE_FS).
fn for_fs_group(rq: &mut runqueue::RunQueue, pid: Pid, mut f: impl FnMut(&mut task::Task)) -> bool {
    let fs_id = match rq.find_pid(pid) { Some(t) => t.fs_id, None => return false };
    if fs_id == 0 {
        if let Some(t) = rq.find_pid_mut(pid) { f(t); }
        return true;
    }
    for i in rq.live_slots() {
        if let Some(t) = rq.get_mut(i) {
            if t.fs_id == fs_id && t.state != TaskState::Zombie { f(t); }
        }
    }
    true
}

/// The highest pid handed out so far (`/proc/loadavg`'s last field), so a
/// userspace scan of `/proc/<pid>/` knows where to stop.
pub fn last_pid() -> Pid {
    NEXT_PID.lock().saturating_sub(1)
}

/// The userspace init process — the reaper every orphan is handed to. 0 until
/// `kernel::init` has spawned it; nothing is reparented before then.
static INIT_PID: AtomicU32 = AtomicU32::new(0);

pub fn set_init_pid(pid: Pid) { INIT_PID.store(pid, Ordering::Release); }
pub fn init_pid() -> Pid { INIT_PID.load(Ordering::Acquire) }

/// POSIX orphan reparenting: every child process of the dying thread group
/// `dead_tgid` becomes a child of init, so init's `wait4(-1)` reaps it when
/// it exits and — the reason this matters here — init can *see* it while it
/// lives. Until 2026-09-18 an orphan kept its dead parent's pid: its exit
/// record then named a parent that would never wait, and a supervisor had no
/// way to tell a stray from a dead subtree apart from anything else. That is
/// how every `cosmic-greeter` outlived its compositor, spinning on a broken
/// Wayland socket at ~180 MiB apiece, and what looked like a kernel leak per
/// compositor death.
///
/// Parentage is matched the way `wait_scan` matches it — through the parent
/// thread's group — and only process leaders are moved; a thread's `ppid`
/// names the sibling that created it and is not parentage at all. Must run
/// while the dying group's threads are still on the run queue (before the
/// group kill reaps them), or a child forked by a non-leader thread cannot be
/// resolved to the group any more.
///
/// The move also decides the orphaned-process-group rule for the children's
/// groups (see `signal::kill_orphaned_pgrps`): once a child's `ppid` names
/// init, nothing can tell any more that the dying process was what anchored
/// that child's group, so the child half of the rule is evaluated here, from
/// the moved set, and the dying process's own group is left to `exit`. Before
/// 2026-09-26 the whole rule ran after this move and its child scan matched
/// `ppid == exiting` — which by then was never true — so a stopped job whose
/// shell died (jobtest's TOSTOP writer, left behind on both arches) stayed
/// stopped for ever instead of getting SIGHUP + SIGCONT.
/// Set once any process has called PR_SET_CHILD_SUBREAPER (exit then walks
/// the ancestors; before that it never pays for the search).
static SUBREAPERS: AtomicBool = AtomicBool::new(false);

/// prctl(PR_SET_CHILD_SUBREAPER, v): process-wide, so every thread of the
/// caller's group carries it.
pub fn set_child_subreaper(on: bool) {
    let tgid = tgid_of(current_pid());
    let mut rq = RUN_QUEUE.lock();
    for i in rq.thread_slots(tgid) {
        if let Some(t) = rq.get_mut(i) { if t.tgid == tgid { t.child_subreaper = on; } }
    }
    if on { SUBREAPERS.store(true, Ordering::Relaxed); }
}
pub fn child_subreaper() -> bool {
    RUN_QUEUE.lock().find_pid(current_pid()).map(|t| t.child_subreaper).unwrap_or(false)
}

/// personality(2): `want` 0xffffffff only queries. Returns the previous word.
pub fn personality(want: u32) -> u32 {
    let mut rq = RUN_QUEUE.lock();
    match rq.find_pid_mut(current_pid()) {
        Some(t) => { let old = t.persona; if want != 0xffff_ffff { t.persona = want; } old }
        None => 0,
    }
}

/// /proc/<pid>/oom_score_adj.
pub fn oom_score_adj_of(pid: Pid) -> Option<i32> { RUN_QUEUE.lock().find_pid(pid).map(|t| t.oom_score_adj) }

/// Write /proc/<pid>/oom_score_adj on every thread of `pid`'s group. Lowering
/// the value needs CAP_SYS_RESOURCE (Linux oom_score_adj_min rule). ESRCH when `pid` is not the task that started at `start` any more.
pub fn set_oom_score_adj(caller: Pid, pid: Pid, start: u64, v: i32) -> isize {
    if !(-1000..=1000).contains(&v) { return -22; }
    let cap = RUN_QUEUE.lock().find_pid(caller).map_or(false, |t| t.userns.id() == 0 && t.caps[0] >> 24 & 1 != 0); // CAP_SYS_RESOURCE in the initial userns (Linux capable())
    let mut rq = RUN_QUEUE.lock();
    let tgid = match rq.find_pid(pid).filter(|t| t.start_ns == start) { Some(t) => { if v < t.oom_score_adj && !cap { return -13; } t.tgid } None => return -3 };
    for i in rq.thread_slots(tgid) {
        if let Some(t) = rq.get_mut(i) { if t.tgid == tgid { t.oom_score_adj = v; } }
    }
    0
}

fn reparent_children(dead_tgid: Pid) {
    let init = if pidns::USED.load(core::sync::atomic::Ordering::Relaxed) {
        pidns::on_process_exit(dead_tgid);
        pidns::reaper_for(dead_tgid)
    } else {
        init_pid()
    };
    // PR_SET_CHILD_SUBREAPER: the nearest subreaper ancestor in the dying
    // process's pid namespace beats the namespace's init.
    let init = if SUBREAPERS.load(Ordering::Relaxed) { pidns::subreaper_for(dead_tgid, init) } else { init };
    if init == 0 || init == dead_tgid { return; }
    let mut cands = [0 as Pid; signal::ORPHAN_MAX_GROUPS];
    let mut nc = 0usize;
    // Children found are moved in batches of `BATCH` per RUN_QUEUE hold: a
    // moved child leaves this process's ring for init's, and the stack cost
    // stays 256 B where a `[Pid; MAX_TASKS]` buffer was 16 KiB at 4096 tasks.
    // Nearly every exit has no children at all: an empty ring.
    const BATCH: usize = 64;
    let mut first = true;
    loop {
        let mut batch = [0 as Pid; BATCH];
        let mut n = 0usize;
        let mut more = false;
        let mut rq = RUN_QUEUE.lock();
        let (my_pgid, my_sid) = rq.find_pid(dead_tgid).map(|t| (t.pgid, t.sid)).unwrap_or((0, 0));
        for i in rq.child_slots(dead_tgid) {
            let pid = match rq.get(i) { Some(t) => t.pid, None => continue };
            if pid == dead_tgid { continue; }
            if n < BATCH { batch[n] = pid; n += 1; } else { more = true; break; }
        }
        if first {
            // Children that already exited but were never waited for: init
            // collects those too, as it does on Linux (their records would
            // otherwise hold zombie-pool slots for ever).
            first = false;
            let handed = EXIT_LOG.lock().reparent(dead_tgid, init);
            if handed { wake_poll_key_soon(poll_key(poll_class::WAIT, init)); }
        }
        let mut pdeath = [(0 as Pid, 0u64, 0u8, 0 as ns::NsId); BATCH];
        let mut npd = 0usize;
        for &pid in &batch[..n] {
            if let Some(i) = rq.find_pid_idx(pid) {
                rq.get_mut(i).unwrap().ppid = init;
                rq.note_ppid(i);
                let t = rq.get_mut(i).unwrap();
                // Linux reparent_leader: an orphan reports to init with
                // SIGCHLD whatever exit signal it was cloned with.
                t.exit_signal = 17;
                // A child in the dying process's session but another group:
                // that group may just have lost its last outside anchor.
                if my_sid != 0 && t.sid == my_sid && t.pgid != 0 && t.pgid != my_pgid
                    && t.state != TaskState::Zombie
                    && !cands[..nc].contains(&t.pgid) && nc < cands.len()
                {
                    cands[nc] = t.pgid;
                    nc += 1;
                }
            }
        }
        // PR_SET_PDEATHSIG (Linux forget_original_parent): every thread of
        // a moved child that set it gets one process-directed signal.
        let sender = cred::Dying::of(&rq, dead_tgid);
        collect_pdeath(&rq, sender.as_ref(), &batch[..n], &mut pdeath, &mut npd);
        drop(rq);
        // PR_SET_PDEATHSIG: the parent died (Linux forget_original_parent).
        for &(pid, start, sig, tn) in &pdeath[..npd] {
            if let Some(s) = &sender { let _ = deliver_signal_to(pid, start, sig as u32, s.info(tn)); }
        }
        if !more { break; }
    }
    if nc != 0 { signal::hup_orphaned_stopped_pgrps(&cands[..nc]); }
}

/// A non-leader thread `pid` of `tgid` is exiting while its process lives
/// on: the children it forked become children of the process (their `ppid`
/// names the leader, so `wait`, `getppid` and a later `reparent_children`
/// still resolve them once this thread's pid is gone), and each that asked
/// for PR_SET_PDEATHSIG gets its signal — Linux sends it when the creating
/// *thread* exits, not only the process.
pub(crate) fn thread_children_on_exit(pid: Pid, tgid: Pid, last: bool) {
    const BATCH: usize = 32;
    // The last thread of the process: `reparent_children` hands the
    // children over (and signals them) next.
    if last && pid == tgid { return; }
    loop {
        let mut kids = [0 as Pid; BATCH];
        let mut nk = 0usize;
        let mut more = false;
        let mut pdeath = [(0 as Pid, 0u64, 0u8, 0 as ns::NsId); BATCH];
        let mut npd = 0usize;
        let sender;
        {
            let mut rq = RUN_QUEUE.lock();
            sender = cred::Dying::of(&rq, pid);
            // Linux find_alive_thread: the leader if it is still running,
            // else the first live thread of the group.
            let mut new_parent = tgid;
            if !last {
                let leader_ok = rq.find_pid(tgid)
                    .map_or(false, |l| l.pid != pid && l.state != TaskState::Zombie && !l.exiting);
                if !leader_ok {
                    let mut found = 0 as Pid;
                    for i in rq.thread_slots(tgid) {
                        if let Some(t) = rq.get(i) {
                            if t.tgid == tgid && t.pid != pid && !t.exiting && t.state != TaskState::Zombie {
                                found = t.pid;
                                break;
                            }
                        }
                    }
                    if found == 0 { return; }
                    new_parent = found;
                }
            }
            // A leader is named by the children it forked itself and by
            // those that were handed to it.
            for i in if pid == tgid { rq.child_slots(tgid) } else { rq.forked_slots(pid) } {
                if let Some(t) = rq.get_mut(i) {
                    if t.ppid != pid || t.tgid == tgid { continue; }
                    if nk == BATCH { more = true; break; }
                    t.ppid = new_parent;
                    kids[nk] = t.pid; nk += 1;
                } else { continue; }
                rq.note_ppid(i);
            }
            // The whole-process case: `reparent_children` delivers (once).
            if !last { collect_pdeath(&rq, sender.as_ref(), &kids[..nk], &mut pdeath, &mut npd); }
        }
        for &(child, start, sig, tn) in &pdeath[..npd] {
            if let Some(s) = &sender { let _ = deliver_signal_to(child, start, sig as u32, s.info(tn)); }
        }
        if !more { break; }
    }
}

/// The calling thread `me` of `tgid` has claimed the group for its execve: the children of all other threads become its own, and
/// each that asked for PR_SET_PDEATHSIG gets its signal, as when those threads exit one by one (Linux `de_thread`). None of
/// them can fork any more (`group_exiting_locked`). Done before the kill: a member that is removed has no say in it.
fn exec_takes_children(me: Pid, tgid: Pid) {
    const BATCH: usize = 32;
    loop {
        // The children of one thread at a time: the signal comes from that one.
        let (mut kids, mut nk, mut from) = ([0 as Pid; BATCH], 0usize, 0 as Pid);
        let mut pdeath = [(0 as Pid, 0u64, 0u8, 0 as ns::NsId); BATCH];
        let mut npd = 0usize;
        let sender;
        {
            let mut rq = RUN_QUEUE.lock();
            for i in rq.child_slots(tgid) {
                let Some(t) = rq.get_mut(i) else { continue };
                if t.ppid == me || t.tgid == tgid || (from != 0 && t.ppid != from) { continue; }
                if nk == BATCH { break; }
                from = t.ppid;
                t.ppid = me;
                kids[nk] = t.pid; nk += 1;
                rq.note_ppid(i);
            }
            if nk == 0 { return; }
            sender = cred::Dying::of(&rq, from);
            collect_pdeath(&rq, sender.as_ref(), &kids[..nk], &mut pdeath, &mut npd);
        }
        for &(child, start, sig, tn) in &pdeath[..npd] {
            if let Some(s) = &sender { let _ = deliver_signal_to(child, start, sig as u32, s.info(tn)); }
        }
    }
}

/// Every live thread of the processes in `kids` that set PR_SET_PDEATHSIG
/// contributes `(tgid, its start time, sig, its pid namespace)`; Linux sends one
/// process-directed signal per such thread, if the dying parent may send it.
fn collect_pdeath<const N: usize>(rq: &RunQueue, from: Option<&cred::Dying>, kids: &[Pid],
                                  out: &mut [(Pid, u64, u8, ns::NsId); N], n: &mut usize) {
    let Some(from) = from else { return };
    if kids.is_empty() { return; }
    for &kid in kids {
        for i in rq.thread_slots(kid) {
            if let Some(t) = rq.get(i) {
                if t.pdeath_signal != 0 && t.state != TaskState::Zombie && *n < N {
                    let l = rq.find_pid(t.tgid).unwrap_or(t);
                    if !from.may(l, t.pdeath_signal as u32) { continue; }
                    out[*n] = (t.tgid, l.start_ns, t.pdeath_signal, l.pidns.id()); *n += 1;
                }
            }
        }
    }
}

/// PR_SET_PDEATHSIG / PR_GET_PDEATHSIG for the calling process.
pub fn set_pdeath_signal(sig: u8) {
    let pid = current_pid();
    if let Some(t) = RUN_QUEUE.lock().find_pid_mut(pid) { t.pdeath_signal = sig; }
}
pub fn pdeath_signal() -> u8 {
    let pid = current_pid();
    RUN_QUEUE.lock().find_pid(pid).map_or(0, |t| t.pdeath_signal)
}

pub fn current_pid() -> Pid {
    CURRENT_PID[unsafe { cpu_id() }].load(Ordering::Relaxed)
}

pub fn current_ppid() -> Pid {
    let pid = current_pid();
    RUN_QUEUE.lock().find_pid(pid).map(|t| t.ppid).unwrap_or(0)
}

/// The recorded parent of task `pid` (a thread id), if the task is live.
pub fn task_ppid(pid: Pid) -> Option<Pid> {
    RUN_QUEUE.lock().find_pid(pid).map(|t| t.ppid)
}

pub fn current_pgid() -> Pid {
    let pid = current_pid();
    RUN_QUEUE.lock().find_pid(pid).map(|t| t.pgid).unwrap_or(0)
}

pub fn current_sid() -> Pid {
    let pid = current_pid();
    RUN_QUEUE.lock().find_pid(pid).map(|t| t.sid).unwrap_or(0)
}

/// The process-group id of `pid`, or `None` if no such task is live.
///
/// `None` is the caller's cue to report ESRCH: `getpgid(2)` must distinguish
/// "that process is in group 0" from "that process does not exist", which a
/// bare `unwrap_or(0)` cannot.
pub fn pgid_of(pid: Pid) -> Option<Pid> {
    let rq = RUN_QUEUE.lock();
    match rq.find_pid(pid) {
        Some(t) => Some(t.pgid),
        None => exit_logged_pgid_of(pid), // an unreaped zombie still has a group
    }
}

/// `(sid, pgid)` of the calling *process* in one run-queue acquisition — the
/// pair every terminal job-control check needs ("is this my controlling
/// terminal, and am I its foreground group?").
///
/// Read from the thread-group leader, not the calling thread. `setsid`/
/// `setpgid` update the calling task only, so a worker thread of a threaded
/// shell (brush's tokio runtime) can carry a stale `pgid` from before the
/// shell moved itself into its own group; judging it by that would let its
/// own terminal stop it with SIGTTIN. Process groups and sessions are
/// process attributes, and the leader is where every other consumer
/// (`kill_pgrp`, wait4's pgid match) reads them.
pub fn current_sid_pgid() -> (Pid, Pid) {
    let pid = current_pid();
    let rq = RUN_QUEUE.lock();
    let tgid = match rq.find_pid(pid) { Some(t) => t.tgid, None => return (0, 0) };
    rq.find_pid(tgid).map(|l| (l.sid, l.pgid)).unwrap_or((0, 0))
}

/// True when some live process (leader) of group `pgid` belongs to session
/// `sid` — the `tcsetpgrp(3)` precondition (EPERM otherwise): a terminal's
/// foreground group must be a group of the session it controls.
pub fn pgrp_in_session(pgid: Pid, sid: Pid) -> bool {
    if pgid == 0 { return false; }
    let rq = RUN_QUEUE.lock();
    for i in rq.pgrp_slots(pgid) {
        if let Some(t) = rq.get(i) {
            if t.pid == t.tgid && t.pgid == pgid && t.sid == sid
                && t.state != TaskState::Zombie {
                return true;
            }
        }
    }
    false
}

/// Whether `proc_stat_of(pid)` would answer (a live task, or a zombie `wait` has not reaped): the liveness test of a /proc lookup,
/// without computing the state letter and the parent.
pub fn proc_exists(pid: Pid) -> bool {
    let rq = RUN_QUEUE.lock();
    match rq.find_pid(pid) {
        Some(t) => !reaped_zombie(t),
        None => { drop(rq); exit_logged_zombie(pid).is_some() }
    }
}

/// `(ppid, pgid, sid, state)` of process `pid` for `/proc/<pid>/stat`, with
/// the state as its procps letter: `R` runnable, `S` sleeping on a wait
/// channel, `T` job-control stopped, `Z` zombie. A stop is reported from the
/// leader's `stop_signal` as well as the `Stopped` task state, so a threaded
/// process whose leader happens to be mid-park still reads `T`.
pub fn proc_stat_of(pid: Pid) -> Option<(Pid, Pid, Pid, u8)> {
    let rq = RUN_QUEUE.lock();
    let t = match rq.find_pid(pid) {
        Some(t) => t,
        None => return exit_logged_zombie(pid).map(|(pp, pg, sid)| (pp, pg, sid, b'Z')),
    };
    if reaped_zombie(t) { return None; }
    let leader = rq.find_pid(t.tgid);
    let leader_stopped = leader.map(|l| l.stop_signal != 0).unwrap_or(false);
    let letter = match t.eff_state() {
        TaskState::Zombie  => b'Z',
        _ if ptrace::trapped(t) => b't',
        TaskState::Stopped => b'T',
        _ if leader_stopped => b'T',
        TaskState::Blocked => b'S',
        TaskState::Ready | TaskState::Running => b'R',
    };
    // The parent *process*, as Linux reports it for every thread of a group
    // (a CLONE_THREAD child shares the leader's real_parent): a thread's own
    // `ppid` names the thread that created it, and a process forked from a
    // non-main thread records that thread, so go through the leader and name
    // the parent by its tgid (getppid(2) does the same).
    let ppid = leader.map_or(t.ppid, |l| l.ppid);
    let ppid = rq.find_pid(ppid).map_or(ppid, |p| p.tgid);
    Some((ppid, t.pgid, t.sid, letter))
}

// ── Per-process memory figures (/proc/<pid>/status, statm, smaps) ──────────

/// Run `f` on `pid`'s address space with its `busy` flag held, and return
/// its result plus the number of live threads in the group.
///
/// Unlike `with_address_space`, this is for looking at ANOTHER process,
/// which may exit and be reaped meanwhile: the `Arc` is cloned under the
/// run-queue lock, so the address space outlives the read whatever its
/// owner does; `busy` then orders the read against that owner's faults and
/// mm syscalls. `f` must not block (the usual `busy` rule).
fn with_process_as<R>(pid: Pid, f: impl FnOnce(&mm::vmm::AddressSpace) -> R) -> Option<(R, u32)> { with_process_as_n(pid, true, f) }
/// `count` false: the thread count (a walk over all tasks) is not needed and reads 0; for callers that come back many times.
fn with_process_as_n<R>(pid: Pid, count: bool, f: impl FnOnce(&mm::vmm::AddressSpace) -> R) -> Option<(R, u32)> {
    let (as_weak, threads) = {
        let rq = RUN_QUEUE.lock();
        let t = rq.find_pid(pid)?;
        let tgid = t.tgid;
        let a = match t.address_space.as_ref() {
            Some(a) => a.clone(),
            None => rq.find_pid(tgid)?.address_space.as_ref()?.clone(),
        };
        let mut n = 0u32;
        if count {
            for i in rq.thread_slots(tgid) {
                if let Some(x) = rq.get(i) {
                    if x.tgid == tgid && x.state != TaskState::Zombie { n += 1; }
                }
            }
        }
        (alloc::sync::Arc::downgrade(&a), n)
    };
    // Only a Weak is kept across the waits: a strong ref held while parked
    // would delay the owner's address-space free past its wait4.
    let as_arc = acquire_foreign_as(&as_weak, pid)?;
    // Marked held like `lock_leader_address_space` does, so `can_sleep()` is
    // false inside `f` and nothing under it parks with the flag set.
    lockwatch::note_hold(lockwatch::L_AS_BUSY, true);
    let r = f(&as_arc);
    lockwatch::note_hold(lockwatch::L_AS_BUSY, false);
    as_arc.lock_epoch.fetch_add(1, Ordering::Relaxed);
    as_arc.busy.store(false, Ordering::Release);
    drop(as_arc);
    Some((r, threads))
}

/// How long an observer of another process (`/proc/<pid>/smaps`, `status`,
/// `cmdline`, ...) spins on that process's `busy` flag before it parks
/// between attempts instead.
const FOREIGN_AS_SPIN_NS: u64 = 50_000;
/// How long it keeps trying in all before it gives up (the read then fails
/// or omits the memory figures). A holder is supposed to be done in
/// microseconds; seconds mean it is stuck, and a stuck process must not take
/// every reader of its `/proc` files down with it.
const FOREIGN_AS_GIVE_UP_NS: u64 = 2_000_000_000;
/// Observer waits that parked at least once / that gave up (diagnostics).
pub static FOREIGN_AS_PARKED: AtomicU64 = AtomicU64::new(0);
pub static FOREIGN_AS_GAVE_UP: AtomicU64 = AtomicU64::new(0);

/// Take the `busy` flag of an address space the caller does not belong to,
/// for an observer that can do without it.
///
/// The flag is a spin flag, and this kernel runs syscalls with IRQs masked:
/// an observer that spins on it for as long as the holder keeps it pins its
/// own CPU with no tick, no IPI service but TLB flushes, and nothing else
/// can run there. Until 2026-10-19 that was unbounded, and one
/// `/proc/<pid>/smaps` read of a wedged process could take a CPU (and the
/// sshd session that ran the reader) with it. Now the observer spins only
/// briefly, then parks a millisecond at a time, gives up when it is being
/// killed, and gives up for good after [`FOREIGN_AS_GIVE_UP_NS`]. Where it
/// may not sleep (a spin lock held, scheduler context) it keeps the old spin.
fn acquire_foreign_as(w: &alloc::sync::Weak<mm::vmm::AddressSpace>, pid: Pid) -> Option<alloc::sync::Arc<mm::vmm::AddressSpace>> {
    // One attempt: upgrade, take `busy`; the strong ref is dropped on failure.
    // A space whose owner exited is `closed` (its contents are gone or going,
    // see `close_address_space`): that is final, not a retry.
    let dead = core::cell::Cell::new(false);
    let try_take = || {
        let a = w.upgrade()?;
        if a.closed.load(Ordering::Acquire) { dead.set(true); return None; }
        if a.busy.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            // `closed` is set under `busy`: re-check now that we hold it.
            if a.closed.load(Ordering::Acquire) {
                a.busy.store(false, Ordering::Release);
                dead.set(true);
                return None;
            }
            Some(a)
        } else { None }
    };
    if let Some(a) = try_take() { return Some(a); }
    if dead.get() || w.strong_count() == 0 { return None; }
    let t0 = monotonic_ns();
    let mut parked = false;
    loop {
        // The holder may be waiting for this CPU's TLB flush acknowledgement.
        mm::paging::tlb_service_pending();
        core::hint::spin_loop();
        if let Some(a) = try_take() { return Some(a); }
        if dead.get() || w.strong_count() == 0 { return None; }
        let waited = monotonic_ns().saturating_sub(t0);
        if waited < FOREIGN_AS_SPIN_NS || !irqctx::can_sleep() { continue; }
        if waited >= FOREIGN_AS_GIVE_UP_NS || signal::fatal_signal_pending() {
            FOREIGN_AS_GAVE_UP.fetch_add(1, Ordering::Relaxed);
            irqctx::raw_log("[AS] observer gave up on the address space of pid ");
            irqctx::raw_dec(pid as u64);
            irqctx::raw_log(" (busy flag held too long)\n");
            return None;
        }
        if !parked { parked = true; FOREIGN_AS_PARKED.fetch_add(1, Ordering::Relaxed); }
        kthread::msleep(1);
    }
}

/// Memory totals and live thread count of process `pid` (`None`: no such
/// task, or it has no address space — a kernel task or a reaped zombie).
pub fn proc_mem_of(pid: Pid) -> Option<(mm::vmm::MemCounters, u32)> {
    with_process_as(pid, |a| a.mem_counters())
}

/// Page-table pages of process `pid`, counted with interrupts let in between the parts (0: no address space).
pub fn proc_page_tables(pid: Pid) -> usize {
    let (mut n, mut at) = (0, 0);
    while at != usize::MAX {
        let Some(((some, next), _)) = with_process_as_n(pid, false, |a| a.page_table_pages(at)) else { break };
        n += some;
        at = next;
        if at != usize::MAX { irq_window(); }
    }
    n
}

/// The words of `/proc/<pid>/pagemap` for the pages from `va` on (see [`mm::vmm::AddressSpace::pagemap`]); false: no address space.
/// Lets interrupts in after each call, so callers pass a few hundred words at most.
pub fn proc_pagemap(pid: Pid, va: usize, pfn: bool, out: &mut [u64]) -> bool {
    let ok = with_process_as_n(pid, false, |a| a.pagemap(va, pfn, out)).is_some();
    irq_window();
    ok
}

/// `/proc/<pid>/maps`, `smaps`, `smaps_rollup`: one `emit` per VMA from `cur` on, in address order.
///
/// Chunked: the target's AS lock is dropped (and an IRQ window opened) every
/// few thousand pages, so a huge address space neither stalls its own faults
/// nor holds this CPU IRQs-masked for the whole walk. `pages == false`
/// (`maps`) skips per-page counting altogether.
///
/// `Ok(true)`: `cur` is at the end. `Ok(false)`: `emit` asked to stop (it returned false), call again to go on.
/// `Err(())`: the process or its address space is gone.
pub fn proc_vma_census(pid: Pid, pages: bool, cur: &mut mm::vmm::CensusCursor, ahead: &mut mm::vmm::VmaAhead,
                       emit: &mut dyn FnMut(&mm::vmm::VmaStat) -> bool) -> Result<bool, ()> {
    const CENSUS_CHUNK_PAGES: usize = 4096;
    let mut stop = false;
    loop {
        match with_process_as_n(pid, false, |a| a.vma_census_from(cur, ahead, CENSUS_CHUNK_PAGES, pages, &mut |v| { stop = !emit(v); !stop })) {
            Some((true, _)) => return Ok(true),
            Some((false, _)) => { irq_window(); if stop { return Ok(false); } }
            None => return Err(()),
        }
    }
}

/// A file (`file_cap`) or tmpfs object (`vmo`) lost the bytes `[from, to)`
/// (truncate, hole punch): drop those pages from every address space that
/// maps them ([`mm::vmm::AddressSpace::zap_backing`]), so the next touch
/// faults and, past end of file, raises SIGBUS. There is no reverse map, so
/// every process is visited; callers only come here when the object is
/// known to be mapped. Must be called with no VFS/filesystem lock held (each
/// address space's `busy` is taken). Returns the pages dropped.
pub fn zap_backing_all(file_cap: usize, vmo: u64, from: u64, to: u64) -> usize {
    // Before any address space is visited: a fault that read the old bytes
    // unlocked and installs after we pass its address space must see this.
    mm::vmm::backing_shrink_begin();
    aswalk::for_each(aswalk::Kind::Zap, |a| a.zap_backing(file_cap, vmo, from, to))
}

/// [`zap_backing_all`] for shared anonymous object `id`, whose pages for these bytes were just given back.
pub fn zap_shm_all(id: u64, from: u64, to: u64) -> usize {
    mm::vmm::backing_shrink_begin();
    aswalk::for_each(aswalk::Kind::Zap, |a| a.zap_shm(id, from, to))
}

/// Does any process have a file with a page-cache key in `[lo, hi]` mapped shared and writable (or so that mprotect may make it
/// writable)? A mount that goes read-only asks for its files. Also true when it cannot be told, because forks come without
/// a break. Same locking rules as [`zap_backing_all`].
pub fn shared_writable_in(lo: u64, hi: u64) -> bool { aswalk::any(|a| a.maps_maywrite_in(lo, hi)).unwrap_or(true) }
/// The same for shared-memory objects that `f` accepts (files of the built-in tmpfs).
pub fn shared_writable_vmo(f: &dyn Fn(u64) -> bool) -> bool { aswalk::any(|a| a.maps_maywrite_vmo(f)).unwrap_or(true) }

/// [`zap_backing_all`] for every file mapping of page-cache key `key`, whichever cap it has (a file mapped by way of several mounts).
pub fn zap_backing_key_all(key: u64, from: u64, to: u64) -> usize {
    mm::vmm::backing_shrink_begin();
    aswalk::for_each(aswalk::Kind::Zap, |a| a.zap_backing_key(key, from, to))
}

/// Shared mappings of the files `caps` (sorted) in any process that are or can become writable
/// ([`mm::vmm::AddressSpace::shared_may_write`]). Same locking rules as [`zap_backing_all`].
pub fn shared_may_write_all(caps: &[usize]) -> usize {
    if caps.is_empty() { return 0; }
    aswalk::for_each(aswalk::Kind::Protect, |a| a.shared_may_write(caps))
}

/// Does a process map a built-in memory file that was opened through mount `via` ([`mm::vmm::AddressSpace::mapped_via`])? Same
/// locking rules as [`shared_may_write_all`].
pub fn mapped_via(via: u64, write: bool) -> bool {
    mm::vmm::ANY_VIA.load(Ordering::SeqCst) && aswalk::for_each(aswalk::Kind::Protect, |a| a.mapped_via(via, write)) > 0
}
/// Does a process map a built-in memory file opened through a mount that `f` accepts?
pub fn mapped_via_any(f: &dyn Fn(u64) -> bool) -> bool {
    mm::vmm::ANY_VIA.load(Ordering::SeqCst) && aswalk::for_each(aswalk::Kind::Protect, |a| a.mapped_via_any(f)) > 0
}

/// Drop the resident pages of every file mapping of page-cache key `key` whose file bytes start in
/// `[from, to)` ([`mm::vmm::AddressSpace::zap_cached_key`]): the cache invalidated them, so a mapping
/// must not keep a detached frame. Same locking rules as [`zap_backing_all`].
pub fn zap_cached_key_all(key: u64, from: u64, to: u64) -> usize {
    mm::vmm::backing_shrink_begin();
    aswalk::for_each(aswalk::Kind::Zap, |a| a.zap_cached_key(key, from, to))
}

/// Write-back is about to copy the page-cache pages `pgoffs` (sorted) of file
/// `key`: write-protect them in every address space that maps them writable
/// ([`mm::vmm::AddressSpace::wrprotect_cached`]), so a store after the copy
/// faults and marks the page dirty again. There is no reverse map, so every
/// process is visited ([`aswalk`], also for the child of a fork that is not in
/// the run queue yet); callers only come here for pages a mapping holds. Must
/// be called with no filesystem lock and no address-space lock held. Needs no
/// memory. Returns the PTEs write-protected.
pub fn wrprotect_cache_all(key: u64, pgoffs: &[u64]) -> usize {
    if pgoffs.is_empty() { return 0; }
    aswalk::for_each(aswalk::Kind::Protect, |a| a.wrprotect_cached(key, pgoffs))
}

/// Pids of every process (thread-group leader, zombies included) that is
/// `>= from`, ascending, into `out`; returns how many were written. The
/// `/proc` directory listing.
pub fn process_pids_from(from: Pid, out: &mut [Pid]) -> usize {
    let mut n = 0usize;
    {
        let rq = RUN_QUEUE.lock();
        for i in rq.live_slots() {
            if let Some(t) = rq.get(i) {
                if t.pid == t.tgid && t.pid >= from && t.pid != 0 && !reaped_zombie(t) {
                    if n < out.len() { out[n] = t.pid; n += 1; }
                }
            }
        }
    }
    // Exited, not yet waited-for processes that already left the run queue are zombies, which
    // /proc lists (state Z) until the parent reaps them.
    {
        let mut zs = [0 as Pid; 64];
        let mut nz = 0usize;
        EXIT_LOG.lock().any_pending(|e| {
            if e.is_process && !e.consumed && e.pid >= from && e.pid != 0 && nz < zs.len() { zs[nz] = e.pid; nz += 1; }
            false
        });
        for &z in &zs[..nz] {
            if n < out.len() && !out[..n].contains(&z) { out[n] = z; n += 1; }
        }
    }
    out[..n].sort_unstable();
    n
}

/// Task ids of thread group `tgid` that are `>= from`, sorted: the
/// `/proc/<pid>/task` listing. Every live (not yet reaped) task counts.
pub fn thread_ids_from(tgid: Pid, from: Pid, out: &mut [Pid]) -> usize {
    let mut n = 0usize;
    {
        let rq = RUN_QUEUE.lock();
        for i in rq.thread_slots(tgid) {
            if let Some(t) = rq.get(i) {
                if t.tgid == tgid && t.pid >= from && t.pid != 0 && n < out.len() {
                    out[n] = t.pid; n += 1;
                }
            }
        }
    }
    out[..n].sort_unstable();
    n
}

/// [`is_kernel_task`], but not for a process that is exiting and has given up its address space.
pub fn is_kernel_only(pid: Pid) -> bool {
    let rq = RUN_QUEUE.lock();
    rq.find_pid(pid).is_some_and(|t| t.kthread || (!t.exiting && t.address_space.is_none()
        && rq.find_pid(t.tgid).map_or(true, |l| l.address_space.is_none())))
}

/// True for a kernel task: no address space of its own nor its leader's.
pub fn is_kernel_task(pid: Pid) -> bool {
    let rq = RUN_QUEUE.lock();
    match rq.find_pid(pid) {
        Some(t) => t.address_space.is_none()
            && rq.find_pid(t.tgid).map_or(true, |l| l.address_space.is_none()),
        None => false,
    }
}

/// The thread-group id of `pid`, or `pid` itself if it's not a live task
/// (matches every task's own fallback of being its own tgid at creation).
// ── pid → tgid side table ────────────────────────────────────────────────────
//
// `tgid_of` used to be `RUN_QUEUE.lock().find_pid(pid)`: the global scheduler
// spinlock plus a linear scan of all `MAX_TASKS` slots, to answer a question
// about one task. It is on the hot syscall path — profiling a live COSMIC
// session put it at **10.3% of running guest CPU**, rising to **21.7%** once GPU
// acceleration raised the syscall rate — and the lock it takes is the one every
// CPU needs to schedule, so the cost was contention as much as scanning.
//
// This is the same shape as the tgid-keyed exe-path table (`0aefc36`): a fixed
// open-addressed table, written only under the RUN_QUEUE lock (so writes are
// already serialised by the scheduler) and read lock-free.
//
// Sizing: four slots per task (`4 × runqueue::MAX_TASKS`), so the table never
// exceeds a quarter load and linear probes stay short. pids are allocated
// sequentially from 1, so `pid & (SLOTS-1)` distributes perfectly — the
// pathological clustering open addressing is usually warned about needs a
// clumped key space, and this one is a counter.
const PID_TGID_SLOTS: usize = 4 * runqueue::MAX_TASKS;
const _: () = assert!(PID_TGID_SLOTS.is_power_of_two());
/// Packed `(pid << 32) | tgid`. `0` = empty (pid 0 is never allocated).
///
/// Removal closes the hole by BACKWARD SHIFT (lane procmax, 2026-10-12). It
/// used to leave a tombstone, and tombstones were only ever recycled by an
/// insert that probed onto them: pids are sequential, so after one pass of
/// the pid counter over the table nearly every slot was a tombstone or live,
/// and every lookup of a pid not in the table (a dead pid, the common
/// `tgid_of` miss) walked all 4096 slots before giving up. With backward
/// shift there are no tombstones and a miss stops at the first empty slot.
///
/// Lock-free readers stay safe: an entry is moved by storing it at the hole
/// first and clearing its old slot second, so a reader can at worst miss an
/// entry that is mid-move — and a miss is never wrong, `tgid_of` falls back
/// to the run queue. A reader never sees a pid paired with a wrong tgid,
/// because the pair is one atomic word.
static PID_TGID: [AtomicU64; PID_TGID_SLOTS] =
    [const { AtomicU64::new(0) }; PID_TGID_SLOTS];
/// Odd while `pid_tgid_remove` is moving entries; bumped twice per removal.
static PID_TGID_SEQ: AtomicU64 = AtomicU64::new(0);
/// An insert found the table full: misses must be confirmed under the lock.
static PID_TGID_OVERFLOW: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

#[inline]
fn pid_tgid_slot(pid: Pid) -> usize { (pid as usize) & (PID_TGID_SLOTS - 1) }

/// Publish `pid → tgid`. Call sites hold the RUN_QUEUE lock.
pub(crate) fn pid_tgid_insert(pid: Pid, tgid: Pid) {
    if pid == 0 { return; }
    let want = ((pid as u64) << 32) | tgid as u64;
    let start = pid_tgid_slot(pid);
    for i in 0..PID_TGID_SLOTS {
        let s = (start + i) & (PID_TGID_SLOTS - 1);
        let cur = PID_TGID[s].load(Ordering::Relaxed);
        // Free, or already ours (a re-registration).
        if cur == 0 || (cur >> 32) as u32 == pid {
            PID_TGID[s].store(want, Ordering::Release);
            return;
        }
    }
    // Full: leave the table alone. `tgid_of` then falls back to the scan, which
    // is slow but correct — never wrong. The table is no longer authoritative
    // for misses, for the rest of this boot.
    PID_TGID_OVERFLOW.store(true, Ordering::Release);
}

/// Retire `pid`. Call sites hold the RUN_QUEUE lock.
pub(crate) fn pid_tgid_remove(pid: Pid) {
    if pid == 0 { return; }
    const MASK: usize = PID_TGID_SLOTS - 1;
    let start = pid_tgid_slot(pid);
    let mut hole = None;
    for i in 0..PID_TGID_SLOTS {
        let s = (start + i) & MASK;
        let cur = PID_TGID[s].load(Ordering::Relaxed);
        if cur == 0 { return; }                       // end of chain, not present
        if (cur >> 32) as u32 == pid { hole = Some(s); break; }
    }
    let Some(mut hole) = hole else { return };
    // Seqcount around the backward shift (single writer: callers hold
    // RUN_QUEUE): a lock-free `tgid_of` miss that overlaps it re-checks
    // under the lock instead of trusting the miss.
    PID_TGID_SEQ.fetch_add(1, Ordering::Relaxed);
    core::sync::atomic::fence(Ordering::Release);
    let mut j = hole;
    loop {
        j = (j + 1) & MASK;
        let e = PID_TGID[j].load(Ordering::Relaxed);
        if e == 0 { break; }
        let home = pid_tgid_slot((e >> 32) as u32);
        // `e` may move into the hole unless its home lies cyclically in
        // (hole, j]. Copy first, then let the next step (or the final store)
        // clear `j`: a concurrent reader can only miss, never mis-read.
        if (j.wrapping_sub(home) & MASK) >= (j.wrapping_sub(hole) & MASK) {
            PID_TGID[hole].store(e, Ordering::Release);
            hole = j;
        }
    }
    PID_TGID[hole].store(0, Ordering::Release);
    PID_TGID_SEQ.fetch_add(1, Ordering::Release);
}

/// O(1) average lookup, no locks.
fn pid_tgid_get(pid: Pid) -> Option<Pid> {
    let start = pid_tgid_slot(pid);
    for i in 0..PID_TGID_SLOTS {
        let s = (start + i) & (PID_TGID_SLOTS - 1);
        let cur = PID_TGID[s].load(Ordering::Acquire);
        if cur == 0 { return None; }                  // end of chain
        if (cur >> 32) as u32 == pid {
            return Some(cur as u32);
        }
    }
    None
}

/// The thread-group id of `pid`, or `pid` itself if no such task is live.
///
/// The fallback is not cosmetic — callers depend on it. See the `owner_tgid`
/// note in `sys_epoll_ctl`: resolving a *dead* thread's tgid this way is what
/// made an epoll fd fail EBADF for its surviving siblings, so anything relying
/// on `tgid_of` for a possibly-exited pid gets the same answer it always did.
#[track_caller]
/// Generation of the task table (see `runqueue::TASK_GEN`).
pub fn task_gen() -> u64 { runqueue::TASK_GEN.load(core::sync::atomic::Ordering::Acquire) }
pub fn tgid_of(pid: Pid) -> Pid {
    // pid 0 is never allocated, so no task has it: the scan below would
    // always answer `pid`.
    if pid == 0 { return 0; }
    // Lane taskshot: a miss used to take TASKS every time (26-29k/s on the
    // idle laptop desktop, 96 % of all TASKS acquisitions). The table is
    // authoritative unless an insert overflowed it or a removal's backward
    // shift overlapped this lookup (the only way a live entry is briefly
    // absent): with neither, a miss means "no such live task" and the answer
    // is `pid`, exactly what the scan would return.
    let seq = PID_TGID_SEQ.load(Ordering::Acquire);
    if let Some(t) = pid_tgid_get(pid) { return t; }
    core::sync::atomic::fence(Ordering::Acquire);
    if seq & 1 == 0 && PID_TGID_SEQ.load(Ordering::Relaxed) == seq
        && !PID_TGID_OVERFLOW.load(Ordering::Relaxed) {
        return pid;
    }
    // Fall back to the authoritative scan rather than guessing.
    RUN_QUEUE.lock().find_pid(pid).map(|t| t.tgid).unwrap_or(pid)
}

#[track_caller]
pub fn current_tgid() -> Pid {
    // Fast path: the dispatch path published this CPU's tgid, so answering
    // "what thread group am I in" costs an atomic load instead of the global
    // RUN_QUEUE lock plus a 256-slot scan. See [`CURRENT_TGID`].
    let cached = CURRENT_TGID[unsafe { cpu_id() }].load(Ordering::Relaxed);
    if cached != 0 { return cached; }
    // 0 means "no task on this CPU" — the scheduler context itself, or a call
    // made before the first dispatch. Fall back rather than report tgid 0.
    tgid_of(current_pid())
}

/// The thread group this CPU runs, without a lock; 0 in the scheduler's own context.
pub fn cached_tgid() -> Pid { CURRENT_TGID[unsafe { cpu_id() }].load(Ordering::Relaxed) }

pub fn ticks() -> u64 {
    TIMER_TICKS.load(Ordering::Relaxed)
}

/// CLOCK_MONOTONIC in nanoseconds: the architecture's free-running counter
/// (CNTVCT_EL0 / TSC) against the boot epoch at the rate adjtimex gave the
/// clock (`clock.rs`), sub-tick, never decreasing.
///
/// This is THE monotonic source for every timed wait in the kernel. Every
/// `poll_deadline`, `NEXT_POLL_DEADLINE`, timerfd deadline and futex timeout
/// is an absolute reading of this clock, and `service_poll_deadlines` compares
/// them against it on each tick. Deadlines used to be tick counts: a relative
/// timeout was floored to whole ticks (so any wait under 10 ms became 0 and
/// returned at once) and a deadline of "tick N" was released at tick N's edge
/// — up to 10 ms before the requested interval had elapsed on the clock
/// userspace measures with. A deadline in nanoseconds keeps the POSIX "at
/// least this long" guarantee; the 100 Hz tick still bounds how *late* a wake
/// can be (≤ one tick), not how early.
#[inline]
pub fn monotonic_ns() -> u64 {
    unsafe { arch_monotonic_ns() }
}

pub use clock::clock_mult_shift;
fn clock_cpu() -> u32 { unsafe { cpu_id() as u32 } }

/// CLOCK_MONOTONIC_RAW: the counter against the boot epoch at its own rate,
/// whatever rate `set_clock_rate` gave the other clocks.
pub fn monotonic_raw_ns() -> u64 {
    clock::CLOCK.raw_now(|| unsafe { arch_clock_count() }).unwrap_or_else(monotonic_ns)
}

/// Publication hook of the kernel's vDSO data page. It runs the change it is
/// given while its readers wait and shows the state after it, so that no reading
/// through one way is behind an earlier one through the other.
type ClockPublish = fn(&mut dyn FnMut());
static CLOCK_PUBLISH: AtomicUsize = AtomicUsize::new(0);
pub fn register_clock_publish(f: ClockPublish) { CLOCK_PUBLISH.store(f as usize, Ordering::Release); }
fn clock_publish_with(change: &mut dyn FnMut()) {
    let f = CLOCK_PUBLISH.load(Ordering::Acquire);
    if f != 0 { let f: ClockPublish = unsafe { core::mem::transmute(f) }; f(change); } else { change(); }
}
/// Refresh the vDSO data page. Also from the timer interrupt.
pub fn clock_publish() { clock_publish_with(&mut || {}) }

/// Let every clock but CLOCK_MONOTONIC_RAW gain `rate` (ns << 32 per second;
/// lose, below 0) against the counter from now on. Deadlines stay as they are:
/// a CPU whose one-shot timer was armed for the old rate arms it again when it
/// fires early, and its 100 Hz tick bounds how late it can be.
pub fn set_clock_rate(rate: i64) {
    static WRITER: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    clock_publish_with(&mut || {
        let irq = ksync::irq_save();
        while WRITER.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() { core::hint::spin_loop(); }
        clock::CLOCK.set_rate(|| unsafe { arch_clock_count() }, rate);
        WRITER.store(false, Ordering::Release);
        ksync::irq_restore(irq);
    });
}

/// Monotonic microseconds from the architectural counter (generic-timer count on aarch64, the
/// TSC-derived clock on x86_64). Formerly `drivers::snd::monotonic_us`.
pub fn monotonic_us() -> u64 {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        let cnt: u64;
        let frq: u64;
        core::arch::asm!("mrs {}, cntvct_el0", out(reg) cnt, options(nomem, nostack));
        core::arch::asm!("mrs {}, cntfrq_el0", out(reg) frq, options(nomem, nostack));
        ((cnt as u128 * 1_000_000) / frq.max(1) as u128) as u64
    }
    #[cfg(target_arch = "x86_64")]
    { monotonic_ns() / 1000 }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    { 0 }
}

/// `CLOCK_REALTIME - CLOCK_MONOTONIC`, in nanoseconds (signed: a wall clock
/// stepped backwards below the boot instant is representable). 0 until
/// `set_realtime_offset_ns` runs at boot (from the board's battery clock) or
/// `clock_settime`/`settimeofday` steps the wall clock, so on a board with no
/// RTC the realtime epoch is the boot instant.
static REALTIME_OFFSET_NS: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(0);

/// CLOCK_REALTIME in nanoseconds since the Unix epoch: the ONE wall clock.
/// `clock_gettime(CLOCK_REALTIME)`, `gettimeofday`, `time` and every
/// CLOCK_REALTIME deadline (timerfd, clock_nanosleep, FUTEX_CLOCK_REALTIME)
/// derive from this, so they can never drift apart — they used to be two
/// clocks (`ticks × 10 ms` vs the counter), up to 10 ms apart.
#[inline]
pub fn realtime_ns() -> u64 {
    let off = REALTIME_OFFSET_NS.load(Ordering::Relaxed);
    (monotonic_ns() as i64).saturating_add(off).max(0) as u64
}

pub fn realtime_offset_ns() -> i64 { REALTIME_OFFSET_NS.load(Ordering::Relaxed) }

/// Step the wall clock so that CLOCK_REALTIME reads `realtime_ns` NOW.
pub fn set_realtime_ns(realtime_ns: u64) {
    set_realtime_offset_ns((realtime_ns as i64).saturating_sub(monotonic_ns() as i64));
}

/// Step the wall clock to another offset from CLOCK_MONOTONIC.
pub fn set_realtime_offset_ns(off: i64) {
    let old = REALTIME_OFFSET_NS.swap(off, Ordering::Relaxed);
    if !clock_was_set() {
        let end = (monotonic_ns() as i64).saturating_add(old).max(1);
        if EARLY_END_NS.compare_exchange(0, end, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            EARLY_SHIFT_NS.store(off.saturating_sub(old), Ordering::Relaxed);
            CLOCK_SET.store(true, Ordering::Release);
        }
    }
    clock_publish();
}

/// What CLOCK_REALTIME read when it was set for the first time (0 = not yet), and how far that moved it.
static EARLY_END_NS: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(0);
static EARLY_SHIFT_NS: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(0);
static CLOCK_SET: AtomicBool = AtomicBool::new(false);

/// Has the wall clock been set since boot (battery clock, network time, `date -s`)?
pub fn clock_was_set() -> bool { CLOCK_SET.load(Ordering::Acquire) }

/// The wall-clock time of a stamp the kernel took itself with [`realtime_ns`]: one from before the clock was first set counts
/// from 1970 and is moved by what that first setting moved the clock. Any other stamp comes back as it is.
pub fn early_stamp(t: i64) -> i64 {
    if clock_was_set() && t < EARLY_END_NS.load(Ordering::Relaxed) { t.saturating_add(EARLY_SHIFT_NS.load(Ordering::Relaxed)) } else { t }
}

/// Convert an absolute CLOCK_REALTIME instant into the monotonic reading the
/// wait machinery compares against (saturating at 0 = already due).
#[inline]
pub fn realtime_to_monotonic_ns(realtime_ns: u64) -> u64 {
    let off = REALTIME_OFFSET_NS.load(Ordering::Relaxed);
    (realtime_ns as i64).saturating_sub(off).max(0) as u64
}

/// CLOCK_TAI - CLOCK_REALTIME in ns: the seconds adjtimex was told (ADJ_TAI), and the leap seconds since.
static TAI_OFFSET_NS: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(0);

pub fn tai_offset_ns() -> i64 { TAI_OFFSET_NS.load(Ordering::Relaxed) }

/// CLOCK_TAI: `realtime_ns` plus the seconds between TAI and UTC.
pub fn tai_ns() -> u64 {
    (monotonic_ns() as i64).saturating_add(realtime_offset_ns()).saturating_add(tai_offset_ns()).max(0) as u64
}

/// [`realtime_to_monotonic_ns`] for an instant of CLOCK_TAI.
pub fn tai_to_monotonic_ns(ns: u64) -> u64 {
    (ns.min(i64::MAX as u64) as i64).saturating_sub(tai_offset_ns()).saturating_sub(realtime_offset_ns()).max(0) as u64
}

/// Step CLOCK_REALTIME to the offset `real` from CLOCK_MONOTONIC, and CLOCK_TAI to `tai` from CLOCK_REALTIME.
pub fn set_clock_offsets(real: i64, tai: i64) {
    TAI_OFFSET_NS.store(tai, Ordering::Relaxed);
    set_realtime_offset_ns(real);
}

/// How long the machine has been asleep (S3) since boot. CLOCK_BOOTTIME counts
/// it, CLOCK_MONOTONIC does not.
static SLEPT_NS: AtomicU64 = AtomicU64::new(0);

pub fn slept_ns() -> u64 { SLEPT_NS.load(Ordering::Relaxed) }

/// CLOCK_BOOTTIME: `monotonic_ns` plus the time asleep.
#[inline]
pub fn boottime_ns() -> u64 { monotonic_ns().saturating_add(slept_ns()) }

/// The monotonic reading at the CLOCK_BOOTTIME instant `ns` if the machine does
/// not sleep any more (0 = already due).
#[inline]
pub fn boottime_to_monotonic_ns(ns: u64) -> u64 { ns.saturating_sub(slept_ns()) }

/// The machine was asleep for `ns` while the monotonic clock stood still: move
/// CLOCK_BOOTTIME and CLOCK_REALTIME on. Only the clocks: whoever waits for one
/// of them is moved by the kernel's `clock_slept_waiters`. Any context.
pub fn clock_slept(ns: u64) {
    SLEPT_NS.fetch_add(ns, Ordering::Relaxed);
    REALTIME_OFFSET_NS.fetch_add(ns as i64, Ordering::Relaxed);
    clock_publish();
}

/// The wall-clock second the machine was booted (`btime` of /proc/stat).
pub fn boot_epoch_secs() -> u64 {
    REALTIME_OFFSET_NS.load(Ordering::Relaxed).saturating_sub(slept_ns() as i64).max(0) as u64 / 1_000_000_000
}

/// Set in `Task::rt_wait` when the instant is one of CLOCK_BOOTTIME.
const WAIT_BOOTTIME: u64 = 1 << 63;
/// Set in `Task::rt_wait` when it is one of CLOCK_TAI.
const WAIT_TAI: u64 = 1 << 62;

/// `Task::rt_wait` for the CLOCK_REALTIME instant `ns`; one after the year 2116 is taken as that.
pub(crate) fn wait_realtime(ns: u64) -> u64 { ns.clamp(1, WAIT_TAI - 1) }

/// The monotonic deadline of a `Task::rt_wait` instant.
fn wait_to_monotonic_ns(at: u64) -> u64 {
    if at & WAIT_BOOTTIME != 0 { boottime_to_monotonic_ns(at & !WAIT_BOOTTIME) }
    else if at & WAIT_TAI != 0 { tai_to_monotonic_ns(at & !WAIT_TAI) }
    else { realtime_to_monotonic_ns(at) }
}

/// Nanosecond clock source registered by the kernel at boot, used to stamp
/// filesystem inode times (UTIME_NOW etc.) so `stat` agrees with what
/// `clock_gettime(CLOCK_REALTIME)` hands userspace. The kernel wires this to
/// [`realtime_ns`] (`kernel::syscall::clock_ns_for_sched`) — this indirection
/// exists only so `servers/vfs` and `servers/f2fs`, which sit on the other
/// side of the syscall boundary, can read the same wall clock without
/// depending on `sched` directly. Falls back to the 10 ms tick until
/// registered.
static CLOCK_NS: AtomicUsize = AtomicUsize::new(0);

pub fn register_clock_ns(f: fn() -> u64) {
    CLOCK_NS.store(f as usize, Ordering::Release);
}

/// CLOCK_REALTIME in nanoseconds, as seen by filesystem timestamp callers.
pub fn clock_ns() -> u64 {
    let f = CLOCK_NS.load(Ordering::Acquire);
    if f != 0 {
        let f: fn() -> u64 = unsafe { core::mem::transmute(f) };
        f()
    } else {
        ticks() * 10_000_000
    }
}

/// `(sec, nsec)` of [`clock_ns`] — the shape a `struct timespec` wants.
pub fn clock_ts() -> (i64, i64) {
    let ns = clock_ns();
    ((ns / 1_000_000_000) as i64, (ns % 1_000_000_000) as i64)
}

/// Deliver `signo` to the single *thread* `pid`, carrying `info` as its
/// `siginfo_t` payload.
///
/// `info` is not optional and has no default on purpose: every producer has to
/// answer "where did this signal come from?", because the pre-`SigInfo`
/// behaviour — a zeroed payload — is indistinguishable from a genuine
/// `SI_USER` `kill()` and silently misreports every other origin.
pub fn deliver_signal(pid: Pid, signo: u32, info: task::SigInfo) -> isize { deliver_thread_when(pid, signo, info, |_| 0) }

/// `deliver_signal` to thread `tid` of process `tgid`, if it is still the one that started at `start_ns` ([`thread_start`]).
pub fn deliver_signal_thread(tgid: Pid, tid: Pid, start_ns: u64, signo: u32, info: task::SigInfo) -> isize {
    deliver_thread_when(tid, signo, info, |rq| if same_thread(rq, tgid, tid, start_ns) { 0 } else { -3 })
}

/// When thread `tid` of process `tgid` started: with the number it names the thread for good. None: no such thread.
pub fn thread_start(tgid: Pid, tid: Pid) -> Option<u64> {
    RUN_QUEUE.lock().find_pid(tid).filter(|t| t.tgid == tgid).map(|t| t.start_ns)
}
fn same_thread(rq: &RunQueue, tgid: Pid, tid: Pid, start_ns: u64) -> bool {
    rq.find_pid(tid).is_some_and(|t| t.tgid == tgid && t.start_ns == start_ns)
}

/// `deliver_signal`, if `ok` answers 0 in the same hold of RUN_QUEUE; else its errno. A number that was looked up in an earlier hold may
/// belong to somebody else by now.
pub(crate) fn deliver_thread_when(pid: Pid, signo: u32, info: task::SigInfo, ok: impl FnOnce(&RunQueue) -> isize) -> isize {
    let killed;
    // Looked up in this hold: a thread inside `exit()` can be gone right after it, and its number then names no process. The
    // others, marked as dying by `begin_fatal`, would sleep on for ever.
    let tgid;
    let (ret, woke, resumed) = {
        let mut rq = RUN_QUEUE.lock();
        let e = ok(&rq);
        if e != 0 { return e; }
        tgid = rq.find_pid(pid).map_or(pid, |t| t.tgid);
        let mut r = post_signal_thread(&mut rq, pid, signo, info);
        if signo == signal::SIGKILL { r.1 |= coredump::wake_dumper(&mut rq, pid); }
        if r.1 { sync_flush(&mut rq); }
        killed = r.0 == 0 && begin_fatal(&mut rq, pid, signo, true);
        r
    };
    if woke { wake_up_an_idle_cpu_sync(); }
    if let Some((tgid, ppid, uid)) = resumed { notify_continued(tgid, ppid, uid); }
    if killed {
        if asfree::any_armed() { killcheck::sender_gap(tgid, pid); }
        wake_group(tgid, Wake::Sender);
    }
    // A signalfd registered in this tgid may be parked in epoll_wait, and a
    // sibling may sit in sigtimedwait/sigsuspend; the new pending bit is a
    // readiness edge for them (RUN_QUEUE is released above). Tagged, not a
    // broadcast — see `signal_wake_tag`.
    wake_poll_key(signal_edge_key(tgid));
    ret
}

/// `signo` has been queued for thread `pid` (`directed`) or for its process. If its action ends the process, that happens now
/// (Linux `complete_signal`), not once some thread gets to its return to user mode; it may be waiting for a disk. A signal that
/// Linux dumps core for is left to the thread that takes it. False: nothing to do; for instance, every thread is in `exit()`
/// already and the process ends with the status it has. The caller wakes the threads (`wake_group`) after the hold. Under
/// RUN_QUEUE.
fn begin_fatal(rq: &mut runqueue::RunQueue, pid: Pid, signo: u32, directed: bool) -> bool {
    if !killunwind::on() || !signal::default_terminates(signo) { return false; }
    let kill = signo == signal::SIGKILL;
    let bit = 1u64 << (signo - 1);
    let Some(tgid) = rq.find_pid(pid).filter(|t| !t.kthread).map(|t| t.tgid) else { return false };
    let Some(l) = rq.find_pid(tgid) else { return false };
    if tgid == 1 { return false; }
    // It ends already. While a core file is written the others still sleep, one perhaps with a lock that the writer waits for.
    if l.group_dying != 0 { return kill && l.core_by != 0; }
    // Its tracer sees any other signal first.
    if !kill && ptrace::enabled() && rq.thread_slots(tgid).any(|i| rq.get(i).map_or(false, |t| t.tgid == tgid && ptrace::linked(t))) { return false; }
    if !kill && (signal::SIG_COREDUMP & bit != 0 || l.signal_actions[(signo - 1) as usize].handler != 0 || pidns::is_ns_init(l)) {
        return false;
    }
    let takes = |t: &Task| can_take_signal(t) && (kill || t.signal_mask & bit == 0);
    // SIGKILL ends the process wherever it was sent.
    let taker = if directed && !kill { rq.find_pid(pid).filter(|t| takes(t)).map(|t| t.pid) }
        else { rq.thread_slots(tgid).find_map(|i| rq.get(i).filter(|t| takes(t)).map(|t| t.pid)) };
    let Some(taker) = taker else { return false };
    matches!(claim_group_exit_locked(rq, taker, Some((128 + signo as i32, signo))), GroupExitClaim::Owner { .. })
}

/// [`begin_fatal`] and the wake of the threads ([`wake_group`]) in one hold of RUN_QUEUE, for a sender that cannot give it up in
/// between: an interrupt, or a walk over the table. `woke`: a thread was made ready; the caller wakes a CPU after the hold.
fn begin_fatal_held(rq: &mut runqueue::RunQueue, pid: Pid, signo: u32, directed: bool) -> bool {
    let mut woke = signo == signal::SIGKILL && coredump::wake_dumper(rq, pid);
    if !begin_fatal(rq, pid, signo, directed) { return woke; }
    let tgid = rq.find_pid(pid).map_or(pid, |t| t.tgid);
    let mut n = 0;
    for i in rq.thread_slots(tgid) {
        // Also the current task: an interrupt can find it marked Blocked and still on its way off the CPU.
        let Some(t) = rq.get_mut(i) else { continue };
        if t.tgid != tgid { continue; }
        match wake_dying(t, i) { Some(DyingWake::Ready) => n += 1, Some(DyingWake::Kick(c)) => trigger_preempt(c), _ => {} }
    }
    if n > 0 { killunwind::note_woken(n); woke = true; }
    woke
}

/// What a signal posted to thread group `tgid` wakes on the poll channel: the
/// group's signalfd tag (`poll_tag(SIGNALFD, tgid)`, what a signalfd probe
/// reports and what `sigsuspend`/`sigtimedwait` park with). The thread a
/// signal is queued on is made Ready directly by the post itself. Until lane
/// deskbusy2 every post was a BROADCAST that woke all ~600 parked pollers of
/// the laptop desktop (~180 per post, ~2 000/s during video: Firefox's
/// processes signal each other) to re-probe and re-park.
#[inline]
pub fn signal_wake_tag(tgid: Pid) -> u64 { poll_tag(poll_class::SIGNALFD, tgid) }
/// The exact key of `signal_wake_tag` (lane panelwake): signal posts wake it
/// keyed, so a parked poller whose mask shares the bit only through some
/// other keyed interest is not woken on every SIGCHLD. Its consumers (a
/// signalfd's poll answer, keyed; sigwait parks, bits only) all still match.
pub fn signal_wake_key(tgid: Pid) -> u64 { poll_key(poll_class::SIGNALFD, tgid) }
/// Edge counters of the signalfds. Several processes share one: an edge that was another's is at most a report of a signal that
/// is still not read.
static SIGNAL_EDGES: [edge::EdgeSeq; 64] = [const { edge::EdgeSeq::new(0) }; 64];
/// A signal for `tgid` is pending, or one of its signalfds has another mask: counts the edge and gives the key to wake.
pub fn signal_edge_key(tgid: Pid) -> u64 {
    SIGNAL_EDGES[tgid as usize % SIGNAL_EDGES.len()].bump();
    signal_wake_key(tgid)
}
/// The pending signals of the caller that are in `mask`, and the edge counter for the poll answer of a signalfd.
pub fn signalfd_probe(mask: u64) -> (u64, u64) {
    SIGNAL_EDGES[current_tgid() as usize % SIGNAL_EDGES.len()].probe(|| (pending_signals() | shared_pending_signals()) & mask)
}

/// `deliver_signal` for IRQ context (a POSIX-timer SIGEV_THREAD_ID expiry
/// targeting a specific thread): bounded `try_lock_spin`, `None` when
/// RUN_QUEUE stayed contended (the caller retries) — the single-thread
/// counterpart of [`try_deliver_signal_process`], for exactly the same
/// reason (never take a full lock from IRQ context). SIGCONT is refused
/// (`None`): its parent notification needs task context, as for the process
/// variant. `Some(1)` = an instance was already pending on this thread, so
/// this one coalesced into it (a POSIX timer counts that as an overrun).
pub fn try_deliver_signal(tgid: Pid, pid: Pid, start_ns: u64, signo: u32, info: task::SigInfo) -> Option<isize> {
    if signo == 0 || signo > 64 { return Some(-22); }
    if signo == signal::SIGCONT { return None; }
    let bit = 1u64 << (signo - 1);
    let mut rq = RUN_QUEUE.try_lock_spin(TICK_LOCK_WAIT_NS)?;
    if !same_thread(&rq, tgid, pid, start_ns) { return Some(-3); }
    let already = if rtq::is_rt(signo) {
        rt_timer_pending(&rq, pid, false, signo, &info)
    } else {
        rq.find_pid(pid).map_or(false, |t| t.signal_pending & bit != 0)
    };
    let (ret, mut woke, _) = post_signal_thread(&mut rq, pid, signo, info);
    if ret == 0 { woke |= begin_fatal_held(&mut rq, pid, signo, true); }
    let ret = if ret == 0 && already { 1 } else { ret };
    let woken = rq.unblock_port_keyed(POLL_WAIT_CHANNEL, signal_edge_key(tgid));
    drop(rq);
    wakestat::note(core::panic::Location::caller(), false, woken, 0);
    if woke || woken > 0 { wake_up_an_idle_cpu(); }
    Some(ret)
}

/// KVM: hook that kicks a CPU out of guest mode (set by the drv-kvm glue to an
/// SGI sender; 0 = none, the default and every non-KVM build).
static KVM_KICK_HOOK: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Mark the calling thread as inside (`task::VCPU_IN_GUEST`) or outside the
/// guest for [`post_signal_thread`]'s kick. Lock-free: the task is reached through
/// this CPU's `CURRENT_SIGHINT` pointer (`&task.sig_hint`). The caller runs with
/// IRQs masked, so it cannot migrate between the mode store and guest entry.
pub fn set_current_vcpu_mode(mode: u8) {
    let cpu = unsafe { cpu_id() }.min(MAX_CPUS - 1);
    let p = CURRENT_SIGHINT[cpu].load(Ordering::Relaxed);
    if p.is_null() { return; }
    let t = unsafe { (p as *const u8).sub(core::mem::offset_of!(task::Task, sig_hint)) as *const task::Task };
    unsafe { (*t).vcpu_mode.store(mode, Ordering::SeqCst); }
}

/// Install the guest-mode kick used by `post_signal_thread` (lane kvm-run).
pub fn set_kvm_kick_hook(f: fn(usize)) {
    KVM_KICK_HOOK.store(f as usize, core::sync::atomic::Ordering::Release);
}

#[inline]
fn kvm_kick_cpu(cpu: usize) {
    let p = KVM_KICK_HOOK.load(core::sync::atomic::Ordering::Acquire);
    if p != 0 {
        let f: fn(usize) = unsafe { core::mem::transmute::<usize, fn(usize)>(p) };
        f(cpu);
    }
}

/// The thread in slot `i` has just got signal `signo`: if it runs in user mode on another CPU, interrupt it there, so
/// that it takes the signal now and not at its next tick (Linux `kick_process`). The interrupt alone does it: its
/// return to user mode looks at the hint. RUN_QUEUE is held and the hint is set.
///
/// Inside a system call the thread looks by itself on its way out, so no interrupt is sent. That way out has no barrier
/// between the end of the call and the look at the hint (it is the fast path): a signal that arrives within the few ns
/// in which the CPU may swap the two waits for the tick, as all did before.
#[track_caller]
fn kick_user_mode(rq: &runqueue::RunQueue, i: usize, signo: u32) {
    let Some(t) = rq.get(i) else { return };
    let Some(cpu) = t.on_cpu() else { return };
    if cpu >= MAX_CPUS || cpu == unsafe { cpu_id() } || t.blocked_signals() & (1u64 << (signo - 1)) != 0 { return; }
    // The hint before the look at the call.
    core::sync::atomic::fence(Ordering::SeqCst);
    if CUR_SYSCALL[cpu].load(Ordering::Relaxed) != NO_SYSCALL { return; }
    // A signal that is thrown away changes nothing in user mode.
    if group_discards(rq, t.tgid, signo) && !ptrace::linked(t) { return; }
    ipi_note(core::panic::Location::caller());
    unsafe { arch_send_resched_ipi(cpu); }
}

/// The RUN_QUEUE-held half of `deliver_signal`/`try_deliver_signal`: returns
/// `(ret, woke, resumed)` for the caller to act on after unlocking. Split out
/// exactly as `post_signal_process` is split from `deliver_signal_process`,
/// so the IRQ-safe try-lock variant can share the same logic.
fn post_signal_thread(rq: &mut runqueue::RunQueue, pid: Pid, signo: u32, info: task::SigInfo)
    -> (isize, bool, Option<(Pid, Pid, u32)>)
{
    let mut woke = false;
    let mut resumed = None;
    let pid = sigkill_target(rq, pid, signo);
    if signo > 0 && signo <= 64 {
        if let Some(tgid) = rq.find_pid(pid).map(|t| t.tgid) {
            let (made_ready, r) = on_signal_generated(rq, tgid, signo);
            resumed = r;
            woke |= made_ready;
        }
    }
    // A real-time signal already pending on the thread queues another
    // instance behind it (see `rtq`); a POSIX timer's never does — it counts
    // an overrun instead. Above the limit of the receiving user EAGAIN for
    // the senders that carry their own siginfo (sigqueue, tgkill), while a
    // kill(2) makes the signal pending without a payload, as Linux does.
    let mut info = info;
    if signo > 0 && signo <= 64 && rtq::is_rt(signo) {
        let already = rq.find_pid(pid).map_or(false, |t| t.signal_pending & (1 << (signo - 1)) != 0);
        if info.is_timer() {
            if already && !rt_timer_pending(rq, pid, false, signo, &info) { rq.rtq.push_timer(pid, false, signo, info); }
        } else if let Some(payer) = sigq_payer(rq, pid) {
            let room = if already { rq.rtq.push(pid, false, signo, info, payer) } else { rq.rtq.fits(payer) };
            if !room {
                if info.si_code != task::SI_USER { return (-11, woke, resumed); } // EAGAIN
                info = task::SigInfo::NONE;
            }
        }
    }
    let ret = if let Some(t) = rq.find_pid_mut(pid) {
        if signo > 0 && signo <= 64 {
            // First-writer-wins: POSIX keeps exactly one pending instance
            // of a standard signal and discards later ones, so a second
            // arrival must not repaint the payload of the instance already
            // queued — the handler is only going to run once, for the
            // first one. (An RT signal's later instances were queued above.)
            if t.signal_pending & (1 << (signo - 1)) == 0 {
                t.signal_info[(signo - 1) as usize] = info;
            }
            t.signal_pending |= 1 << (signo - 1);
            t.sig_kick();
            // KVM: a vCPU thread inside the guest only notices the signal when
            // it exits; kick its CPU (no-op SGI) so KVM_RUN returns EINTR.
            // Dekker with the vCPU side: sig_hint store -> fence -> vcpu_mode load here,
            // vcpu_mode store -> fence -> signal check there. Only when KVM hooked in.
            if KVM_KICK_HOOK.load(core::sync::atomic::Ordering::Relaxed) != 0 {
                core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            }
            if t.vcpu_mode.load(core::sync::atomic::Ordering::Acquire) == task::VCPU_IN_GUEST {
                if let Some(cpu) = t.on_cpu() { kvm_kick_cpu(cpu); }
            }
            if t.state == TaskState::Blocked {
                t.set_state(TaskState::Ready);
                woke = true;
            }
            0
        } else {
            -22 // EINVAL
        }
    } else {
        -3 // ESRCH
    };
    if ret == 0 { if let Some(i) = rq.find_pid_idx(pid) { kick_user_mode(rq, i, signo); } }
    (ret, woke, resumed)
}

/// Where a SIGKILL aimed at thread `pid` must land (lane proclife): on the
/// thread that owns its group's teardown, if there is one. Every other thread
/// of such a group is about to be reaped by that owner, pending set and all;
/// a SIGKILL parked on one of them was simply lost when the owner is a
/// non-leader `execve`, and the exec'd image ran on. The owner (or the image
/// it becomes) takes it on its way back to user space. SIGKILL ends the whole
/// process wherever it is sent, so no thread-directed meaning is lost.
///
/// Lane killexec2: a signal whose action is a default kill (SIG_DFL
/// terminate/core, unblocked) aimed at a thread the owner has *already*
/// marked dead (`group_killed`) is redirected the same way. That thread never
/// returns to user space, and the de-thread's hand-on
/// (`kill_next_group_member`) read its pending set when it marked it,
/// so the signal was dropped while tgkill() reported success. Linux's
/// complete_signal group-exits on it at send time.
fn sigkill_target(rq: &runqueue::RunQueue, pid: Pid, signo: u32) -> Pid {
    let Some(t) = rq.find_pid(pid) else { return pid };
    let tgid = t.tgid;
    if signo != signal::SIGKILL {
        let fatal = signo >= 1 && signo <= 64 && t.group_killed
            && t.signal_mask & (1u64 << (signo - 1)) == 0
            && signal::default_terminates(signo)
            && rq.find_pid(tgid).map_or(false, |l| l.signal_actions[(signo - 1) as usize].handler == 0);
        if !fatal { return pid; }
    }
    // A thread inside `exit` never returns to user mode, so it would never act
    // on the SIGKILL, and its siblings would live on: another thread takes it.
    // (Linux marks the whole group at send time for `kill`; a `tgkill` at an
    // exiting thread it lets go. Here kernel senders name threads too, so both
    // end the process.)
    let gone = signo == signal::SIGKILL && !can_take_signal(t);
    match rq.find_pid(tgid).map(|l| l.group_exit_owner) {
        Some(o) if o != 0 && o != pid && rq.find_pid(o).is_some() => o,
        _ if gone => pick_signal_thread(rq, tgid, 1 << (signo - 1))
            .and_then(|i| rq.get(i)).filter(|t| can_take_signal(t))
            .map_or(pid, |t| t.pid),
        _ => pid,
    }
}

/// False once a thread is inside `exit` (or dead): it takes no signal any more
/// (Linux `wants_signal`: not `PF_EXITING`).
fn can_take_signal(t: &task::Task) -> bool {
    !t.exiting && t.state != TaskState::Zombie
}

/// The slot of the thread of `tgid` that signal `bit` should wake: a sleeping
/// one with it unmasked, else any with it unmasked. A thread already inside
/// `exit` only when there is no other: the whole group is leaving then.
/// SIGKILL and SIGSTOP are queued on this one thread only: the running thread
/// takes them itself if it is of the group. Its `kill` would return otherwise,
/// and until the sleeper got a CPU it ran on, up to an `exit` of its own
/// (`kill -KILL $$; exit 1` in a shell of several threads ended with code 1).
fn pick_signal_thread(rq: &runqueue::RunQueue, tgid: Pid, bit: u64) -> Option<usize> {
    let unblockable = signal::UNBLOCKABLE & bit != 0;
    if unblockable {
        let me = rq.find_pid_idx(current_pid());
        let takes = |t: &task::Task| t.tgid == tgid && can_take_signal(t) && !t.group_killed;
        if let Some(i) = me.filter(|&i| rq.get(i).is_some_and(takes)) { return Some(i); }
    }
    let mut chosen = None;
    let mut best = 0u8;
    for i in rq.thread_slots(tgid) {
        let Some(t) = rq.get(i) else { continue };
        if t.tgid != tgid || t.state == TaskState::Zombie || !(unblockable || t.signal_mask & bit == 0) {
            continue;
        }
        let rank = if t.exiting { 1 } else if t.state != TaskState::Blocked { 2 } else { 3 };
        if rank > best {
            chosen = Some(i);
            best = rank;
            if rank == 3 { break; }
        }
    }
    chosen
}

/// Does the group throw `signo` away when it is delivered (SIG_IGN, or SIG_DFL
/// of a signal ignored by default)?
fn group_discards(rq: &runqueue::RunQueue, tgid: Pid, signo: u32) -> bool {
    let bit = 1u64 << (signo - 1);
    signal::UNBLOCKABLE & bit == 0 && rq.find_pid(tgid).map_or(false, |l| {
        let h = l.signal_actions[(signo - 1) as usize].handler;
        h == 1 || (h == 0 && signal::SIGDFL_IGNORE & bit != 0 && signo != signal::SIGCONT)
    })
}

/// Thread `pid` has just been marked `exiting` and its group lives on: pass on
/// the signals it was meant to take. Returns what `post_signal_thread` does,
/// without the error.
///
/// - Its own SIGKILL and SIGSTOP (`post_signal_process` queues them on one
///   thread, for the whole process) and any other unmasked signal that ends
///   the process are posted to another thread. The rest of its own signals die
///   with it.
/// - A process-level signal stays on the leader, but `pid` may be the only
///   thread that was woken for it: wake another (Linux
///   `retarget_shared_pending`).
fn hand_on_signals(rq: &mut runqueue::RunQueue, pid: Pid, tgid: Pid) -> (bool, Option<(Pid, Pid, u32)>) {
    let mut woke = false;
    let mut resumed = None;
    let Some((own, mask)) = rq.find_pid(pid).map(|t| (t.signal_pending, t.signal_mask)) else {
        return (false, None);
    };
    let shared = rq.find_pid(tgid).map_or(0, |l| l.shared_signal_pending);
    let mut bits = own & (signal::UNBLOCKABLE | !mask);
    while bits != 0 {
        let bit = bits & bits.wrapping_neg();
        bits &= !bit;
        let signo = bit.trailing_zeros() + 1;
        let fatal = signal::default_terminates(signo)
            && rq.find_pid(tgid).map_or(false, |l| l.signal_actions[(signo - 1) as usize].handler == 0);
        if signal::UNBLOCKABLE & bit == 0 && !fatal { continue; }
        let Some(to) = pick_signal_thread(rq, tgid, bit).and_then(|i| rq.get(i))
            .filter(|t| can_take_signal(t)).map(|t| t.pid) else { continue };
        let Some(t) = rq.find_pid_mut(pid) else { break };
        let info = t.signal_info[(signo - 1) as usize];
        t.signal_pending &= !bit;
        let (_, w, r) = post_signal_thread(rq, to, signo, info);
        woke |= w;
        resumed = resumed.or(r);
    }
    let mut bits = shared & !mask;
    while bits != 0 {
        let bit = bits & bits.wrapping_neg();
        bits &= !bit;
        if group_discards(rq, tgid, bit.trailing_zeros() + 1) { continue; }
        let Some(i) = pick_signal_thread(rq, tgid, bit) else { continue };
        if let Some(t) = rq.get_mut(i) {
            if !can_take_signal(t) { continue; }
            t.sig_kick();
            if t.state == TaskState::Blocked {
                t.set_state(TaskState::Ready);
                woke = true;
            }
        }
    }
    (woke, resumed)
}

/// Job-control side effects of *generating* `signo` for thread group `tgid`,
/// applied under the RUN_QUEUE lock before the signal is queued.
///
/// * SIGCONT and SIGKILL make every `Stopped` thread of the group `Ready`
///   again and withdraw any outstanding stop request (`stop_pending`), so a
///   stopped process can be resumed or killed. SIGCONT additionally
///   discards pending stop signals (POSIX) and, if the group *was* stopped,
///   arms the `WIFCONTINUED` report and asks the caller to notify the
///   parent — returned as `Some((tgid, ppid, uid))` because the SIGCHLD has
///   to be sent after this lock is released.
/// * A stop signal discards a pending SIGCONT (the mirror rule).
///
/// The continue is performed at *send* time, not when the signal is
/// dequeued: a stopped thread never returns to user space, so it could never
/// dequeue the very signal that is supposed to wake it.
///
/// Returns `(made_ready, resumed)`: `made_ready` is true when at least one
/// `Stopped` thread became `Ready` (SIGCONT *or* SIGKILL), so the caller
/// kicks an idle CPU — the thread it goes on to target is no longer
/// `Blocked`, so the ordinary wake path would not.
fn on_signal_generated(rq: &mut runqueue::RunQueue, tgid: Pid, signo: u32)
    -> (bool, Option<(Pid, Pid, u32)>)
{
    let bit = 1u64 << (signo - 1);
    if signo == signal::SIGCONT || signo == signal::SIGKILL {
        let mut made_ready = false;
        for i in rq.thread_slots(tgid) {
            if let Some(t) = rq.get_mut(i) {
                if t.tgid != tgid { continue; }
                // The cgroup freezer outlives SIGCONT; only SIGKILL breaks it.
                if t.frozen && signo == signal::SIGCONT { continue; }
                if signo == signal::SIGKILL { ptrace::kill_stop(t); }
                t.stop_pending = false;
                t.frozen = false;
                if signo == signal::SIGCONT {
                    t.signal_pending &= !signal::SIGDFL_STOP;
                    if ptrace::on_sigcont(t, &mut made_ready) { continue; }
                }
                if t.state == TaskState::Stopped {
                    t.set_state(TaskState::Ready);
                    signal::clear_block_fields(t);
                    made_ready = true;
                }
            }
        }
        let mut resumed = None;
        if let Some(l) = rq.find_pid_mut(tgid) {
            if signo == signal::SIGCONT { l.shared_signal_pending &= !signal::SIGDFL_STOP; }
            if l.stop_signal != 0 {
                l.stop_signal   = 0;
                l.stop_reported = false;
                if signo == signal::SIGCONT {
                    l.cont_pending = true;
                    resumed = Some((tgid, l.ppid, l.uid));
                }
            }
        }
        return (made_ready, resumed);
    }
    if signal::SIGDFL_STOP & bit != 0 {
        let cont = 1u64 << (signal::SIGCONT - 1);
        for i in rq.thread_slots(tgid) {
            if let Some(t) = rq.get_mut(i) {
                if t.tgid == tgid { t.signal_pending &= !cont; }
            }
        }
        if let Some(l) = rq.find_pid_mut(tgid) { l.shared_signal_pending &= !cont; }
    }
    (false, None)
}

/// cgroup freezer: stop every thread of `tgid` (no parent notification, no
/// wait4 report). Threads on another CPU park at their switch-back.
pub fn freeze_group(tgid: Pid) {
    let mut kick: [Option<usize>; MAX_CPUS] = [None; MAX_CPUS];
    {
        let mut rq = RUN_QUEUE.lock();
        if rq.group_dying(tgid) { return; }
        let mut n = 0;
        for i in rq.thread_slots(tgid) {
            let park = match rq.get_mut(i) {
                Some(t) => {
                    if t.tgid != tgid || t.state == TaskState::Zombie { continue; }
                    t.frozen = true;
                    t.stop_pending = true;
                    slot::mark_sb_slow(t.slot);
                    t.sig_kick();
                    // A sleeping-lock holder parks at its switch-back once it has let go.
                    !ksync::pinned(t) && matches!(t.state, TaskState::Ready | TaskState::Blocked)
                }
                None => false,
            };
            if !park { continue; }
            match rq.try_park(i, TaskState::Stopped) {
                Ok(()) => { if let Some(t) = rq.get_mut(i) { signal::stopped_or_on(t); } }
                Err(cpu) => { if n < kick.len() { kick[n] = Some(cpu); n += 1; } }
            }
        }
    }
    for cpu in kick.iter().flatten() { trigger_preempt(*cpu); }
}

/// Undo `freeze_group`. Threads that were also job-control stopped stay so.
pub fn thaw_group(tgid: Pid) {
    let mut rq = RUN_QUEUE.lock();
    let job_stopped = rq.find_pid(tgid).map_or(false, |l| l.stop_signal != 0);
    for i in rq.thread_slots(tgid) {
        if let Some(t) = rq.get_mut(i) {
            if t.tgid != tgid || !t.frozen { continue; }
            t.frozen = false;
            // A traced thread takes the group's stop at its return to user mode, not here.
            let traced = ptrace::linked(t);
            if job_stopped && !traced { continue; }
            if !job_stopped { t.stop_pending = false; }
            if t.state == TaskState::Stopped && !ptrace::trapped(t) {
                t.set_state(TaskState::Ready);
                signal::clear_block_fields(t);
            }
        }
    }
    drop(rq);
    wake_up_an_idle_cpu();
}

/// True once every live thread of `tgid` is parked (or none are left).
pub fn group_all_stopped(tgid: Pid) -> bool {
    let rq = RUN_QUEUE.lock();
    for i in rq.thread_slots(tgid) {
        if let Some(t) = rq.get(i) {
            if t.tgid == tgid && t.state != TaskState::Zombie && t.state != TaskState::Stopped { return false; }
        }
    }
    true
}

/// SIGCHLD/CLD_CONTINUED to the parent of a just-resumed process. No locks
/// held.
fn notify_continued(tgid: Pid, ppid: Pid, uid: u32) {
    signal::notify_parent_state_change(tgid, ppid, uid,
        SigInfo::child_state(task::CLD_CONTINUED, tgid, uid, signal::SIGCONT));
}

/// Deliver a *process-directed* signal (child-exit SIGCHLD, kill(pid), killpg)
/// to thread group `tgid`.
///
/// POSIX (signal(7)): a process-directed signal is delivered to *any one*
/// thread in the group that does not currently block it. Our per-thread
/// `signal_pending`/`signal_mask` model, plus a naive "always target the tgid
/// leader" delivery, breaks this: tokio/mio block SIGCHLD on the runtime's
/// main thread (the leader) and handle it on another thread, so a SIGCHLD
/// pinned onto the leader is never deliverable — `check_and_deliver_signals`
/// skips it (masked), the reaping handler never runs, and `child.wait().await`
/// hangs forever. Here we instead pick a thread that has the signal unmasked,
/// preferring one already Blocked (so the delivery also wakes it); only if
/// every thread blocks it do we fall back to the leader, leaving it pending
/// until some thread unblocks it — again exactly POSIX.
pub fn deliver_signal_process(tgid: Pid, signo: u32, info: task::SigInfo) -> isize { deliver_process_when(tgid, signo, info, |_| 0) }

/// `deliver_signal_process`, if `tgid` is still the process that started at `start_ns` ([`process_start_ns`]); else ESRCH.
pub fn deliver_signal_to(tgid: Pid, start_ns: u64, signo: u32, info: task::SigInfo) -> isize {
    deliver_process_when(tgid, signo, info, |rq| if same_process(rq, tgid, start_ns) { 0 } else { -3 })
}

fn same_process(rq: &RunQueue, tgid: Pid, start_ns: u64) -> bool {
    rq.find_pid(tgid).map(|t| t.start_ns).or_else(|| exit_logged_start(tgid)) == Some(start_ns)
}

/// A process as something keeps it that sends a signal later: its number, when it started, and the program it ran.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ProcRef { tgid: Pid, start_ns: u64, exec_id: u32 }

impl ProcRef {
    pub fn current() -> Option<ProcRef> {
        let rq = RUN_QUEUE.lock();
        let t = rq.find_pid(current_pid())?;
        let start_ns = rq.find_pid(t.tgid).map(|l| l.start_ns).or_else(|| exit_logged_start(t.tgid))?;
        Some(ProcRef { tgid: t.tgid, start_ns, exec_id: t.exec_id })
    }
    pub fn tgid(&self) -> Pid { self.tgid }
    /// The same process, whatever program it runs now.
    pub fn same_process(&self, o: &ProcRef) -> bool { self.tgid == o.tgid && self.start_ns == o.start_ns }
    /// The signal, if the process is still there and runs the same program (Linux `notify_self_exec_id`). `info` names the caller,
    /// who is shown as the receiver's pid namespace sees it.
    pub fn signal(&self, signo: u32, mut info: task::SigInfo) -> isize {
        let (tn, sn) = (pidns::pidns_of(self.tgid), pidns::pidns_of(current_pid()));
        info.si_pid = pidns::view(tn, info.si_pid as Pid, sn) as i32;
        deliver_process_when(self.tgid, signo, info, |rq| {
            let runs = |t: &Task| t.tgid == self.tgid && t.exec_id == self.exec_id;
            let ok = same_process(rq, self.tgid, self.start_ns) && match rq.find_pid(self.tgid) {
                Some(l) => runs(l),
                None => rq.live_slots().any(|i| rq.get(i).is_some_and(|t| runs(t))),
            };
            if ok { 0 } else { -3 }
        })
    }
}

/// See [`deliver_thread_when`].
pub(crate) fn deliver_process_when(tgid: Pid, signo: u32, info: task::SigInfo, ok: impl FnOnce(&RunQueue) -> isize) -> isize {
    if signo == 0 || signo > 64 { return -22; }
    let killed;
    let (ret, woke, resumed) = {
        let mut rq = RUN_QUEUE.lock();
        let e = ok(&rq);
        if e != 0 { return e; }
        let mut r = post_signal_process(&mut rq, tgid, signo, info);
        if signo == signal::SIGKILL { r.1 |= coredump::wake_dumper(&mut rq, tgid); }
        if r.1 { sync_flush(&mut rq); }
        killed = r.0 == 0 && begin_fatal(&mut rq, tgid, signo, false);
        r
    };
    if woke { wake_up_an_idle_cpu_sync(); }
    if let Some((tgid, ppid, uid)) = resumed { notify_continued(tgid, ppid, uid); }
    if killed { wake_group(tgid, Wake::Sender); }
    // Wake any signalfd poller / sigwaiter in the target tgid (RUN_QUEUE
    // released above). Tagged, see `signal_wake_tag`.
    wake_poll_key(signal_edge_key(tgid));
    ret
}

/// `deliver_signal_process` for IRQ context (a POSIX-timer / itimer expiry
/// serviced from the timer interrupt): bounded `try_lock_spin`, `None` when
/// RUN_QUEUE stayed contended (nothing was posted — the caller retries). The
/// poll-channel broadcast rides the same lock hold, which is what releases a
/// thread parked in pause/sigsuspend/sigtimedwait/nanosleep/poll. SIGCONT is
/// refused (`None`): its parent notification needs task context.
///
/// `Some(1)` = an instance was already pending somewhere in the group, so this
/// one coalesced into it (a POSIX timer counts that as an overrun).
pub fn try_deliver_signal_process(tgid: Pid, signo: u32, info: task::SigInfo) -> Option<isize> {
    if signo == 0 || signo > 64 { return Some(-22); }
    if signo == signal::SIGCONT { return None; }
    let bit = 1u64 << (signo - 1);
    let mut rq = RUN_QUEUE.try_lock_spin(TICK_LOCK_WAIT_NS)?;
    // An RT timer signal coalesces only with the process-level instance
    // (`post_signal_process`); a standard one with any pending instance.
    let already = if rtq::is_rt(signo) {
        rt_timer_pending(&rq, tgid, true, signo, &info)
    } else {
        rq.thread_slots(tgid).any(|i| rq.get(i).map_or(false, |t|
            t.tgid == tgid && (t.signal_pending | t.shared_signal_pending) & bit != 0))
    };
    let (ret, mut woke, _) = post_signal_process(&mut rq, tgid, signo, info);
    if ret == 0 { woke |= begin_fatal_held(&mut rq, tgid, signo, false); }
    let ret = if ret == 0 && already { 1 } else { ret };
    let woken = rq.unblock_port_keyed(POLL_WAIT_CHANNEL, signal_edge_key(tgid));
    drop(rq);
    wakestat::note(core::panic::Location::caller(), false, woken, 0);
    if woke || woken > 0 { wake_up_an_idle_cpu(); }
    Some(ret)
}

/// The RUN_QUEUE-held half of `deliver_signal_process`: returns
/// `(ret, woke, resumed)` for the caller to act on after unlocking.
fn post_signal_process(rq: &mut runqueue::RunQueue, tgid: Pid, signo: u32, info: task::SigInfo)
    -> (isize, bool, Option<(Pid, Pid, u32)>)
{
    let bit = 1u64 << (signo - 1);
    let idx = (signo - 1) as usize;
    let mut woke = false;
    // SIGKILL and SIGSTOP cannot be blocked, so the "does this thread have it
    // unmasked?" test must not gate their delivery. `sys_sigprocmask` already
    // refuses to set these bits, but a stale mask (or a future path that sets
    // `signal_mask` directly) must not be able to strand them on the shared
    // pending set: for these two, any live thread in the group is a valid
    // target. Belt and braces on the one pair of signals that must never fail.
    let unblockable = signal::UNBLOCKABLE & bit != 0;
    let resumed;
    let mut chosen;
    let ret = {
        // SIGCONT/SIGKILL: resume a stopped group first, so the thread chosen
        // below is runnable and can actually take the signal.
        let (made_ready, r) = on_signal_generated(rq, tgid, signo);
        resumed = r;
        woke |= made_ready;
        // Prefer a Blocked thread with the signal unmasked; otherwise any
        // unmasked thread; otherwise the leader. A thread inside `exit` last.
        chosen = pick_signal_thread(rq, tgid, bit);
        // The signal is queued at the PROCESS level — on the leader's
        // `shared_signal_pending` — whichever thread is chosen, as Linux keeps
        // it on `signal->shared_pending` and only picks a thread to wake
        // (`complete_signal`). Any thread may then take it: the chosen one on
        // its way back to user space (`check_and_deliver_signals` claims the
        // parked bits it has unmasked), or another thread's signalfd read /
        // sigtimedwait (`accept_pending_signal` consumes the shared bit).
        // Delivering it straight into the chosen thread's private set made it
        // invisible to every other thread: a signalfd read on thread B saw
        // nothing while the SIGCHLD sat on thread A, and if A then blocked it
        // the signal was stranded there.
        //
        // The payload rides on the leader's own slot, which is the same array
        // the leader's *thread-local* pending signals use. That is safe because
        // the 0 → 1 test spans both bitmasks: if the leader already has this
        // signal pending in either sense, this arrival is a duplicate of an
        // already-pending standard signal and POSIX discards it, payload
        // included. `check_and_deliver_signals` copies the slot to whichever
        // thread claims the bit.
        //
        // SIGKILL/SIGSTOP keep going straight to the chosen thread: they must
        // never wait on a claim that a stale mask could refuse (see
        // `unblockable` above).
        if signo == signal::SIGKILL {
            if let Some(c) = chosen.and_then(|i| rq.get(i)).map(|t| t.pid) {
                let o = sigkill_target(rq, c, signo);
                if o != c { chosen = rq.find_pid_idx(o).or(chosen); }
            }
        }
        let parked_on = if unblockable && chosen.is_some() { None } else { rq.find_pid_idx(tgid) };
        match parked_on {
            Some(li) => {
                if rtq::is_rt(signo) {
                    // Process-level RT instances all queue in the pool (see
                    // `rtq`), so neither the leader's private instance nor an
                    // earlier process-level one is coalesced with this one.
                    // A timer's coalesces with its own pending instance.
                    let coalesce = rt_timer_pending(rq, tgid, true, signo, &info);
                    if info.is_timer() {
                        if !coalesce { rq.rtq.push_timer(tgid, true, signo, info); }
                    } else if !sigq_payer(rq, tgid).map_or(false, |p| rq.rtq.push(tgid, true, signo, info, p))
                        && info.si_code != task::SI_USER {
                        return (-11, woke, resumed); // EAGAIN; a kill goes through without its payload
                    }
                    if let Some(l) = rq.get_mut(li) { l.shared_signal_pending |= bit; }
                } else if let Some(l) = rq.get_mut(li) {
                    if (l.signal_pending | l.shared_signal_pending) & bit == 0 {
                        l.signal_info[idx] = info;
                    }
                    l.shared_signal_pending |= bit;
                }
                // Every thread with it unmasked now has signal work (the
                // sigfast predicate reads the leader's parked set): kick them
                // all. Threads that mask it are kicked too, harmlessly — one
                // created meanwhile, or whose mask changes by another path,
                // must look.
                rq.sig_kick_group(tgid);
                // Wake the chosen thread if it is asleep, so the signal
                // interrupts its wait. With none chosen (every thread masks
                // it, e.g. std's fork() blocks all signals) nothing is woken:
                // the unblock is itself a syscall whose return runs the claim.
                //
                // Not for a signal the group discards (SIG_IGN, or SIG_DFL of
                // a default-ignore signal such as SIGCHLD): it can interrupt
                // nothing (`has_deliverable_signal`), so the wake only made
                // the sleeper re-probe and park again — one useless epoll
                // wake per child exit for every parent without a SIGCHLD
                // handler (lane panelwake). Linux drops such a signal at
                // generation (`sig_ignored`). It stays queued here and is
                // discarded on the next return to user space, as before;
                // sigwait / signalfd consumers mask it and are woken by
                // the signal key instead.
                let discarded = group_discards(rq, tgid, signo)
                    && !chosen.and_then(|i| rq.get(i)).map_or(false, ptrace::linked);
                if let Some(slot) = chosen.filter(|_| !discarded) {
                    if let Some(t) = rq.get_mut(slot) {
                        if t.state == TaskState::Blocked {
                            t.set_state(TaskState::Ready);
                            woke = true;
                        }
                    }
                }
                0
            }
            // SIGKILL/SIGSTOP, or no leader slot left (the group is going
            // away): the chosen thread's own set.
            None => match chosen.and_then(|slot| rq.get_mut(slot)) {
                Some(t) => {
                    if t.signal_pending & bit == 0 { t.signal_info[idx] = info; }
                    t.signal_pending |= bit;
                    t.sig_kick();
                    if t.state == TaskState::Blocked {
                        t.set_state(TaskState::Ready);
                        woke = true;
                    }
                    0
                }
                None => -3, // ESRCH
            },
        }
    };
    if ret == 0 { if let Some(i) = chosen { kick_user_mode(rq, i, signo); } }
    (ret, woke, resumed)
}

/// Mark a CLONE_VFORK child as done borrowing the parent's address space
/// (called at successful execve and at exit) — releases the parent from its
/// vfork suspension loop in `clone_thread`.
pub fn vfork_complete(pid: Pid) {
    let mut rq = RUN_QUEUE.lock();
    let was = match rq.find_pid_mut(pid) {
        Some(t) => core::mem::replace(&mut t.vfork_pending, false),
        None => false,
    };
    let woken = if was { rq.unblock_port(VFORK_WAIT_CHANNEL) } else { 0 };
    drop(rq);
    if woken > 0 { wake_up_an_idle_cpu(); }
}

/// Wait-channel a CLONE_VFORK parent parks on while its child borrows the
/// address space (`clone.rs`). Released by `vfork_complete` (the child's
/// successful execve) and by the child's exit paths; like `POLL_WAIT_CHANNEL`
/// it is outside the real port-id range. Before 2026-09-16 the parent
/// yield-spun instead, one full CPU for every spawn's exec window.
pub const VFORK_WAIT_CHANNEL: u32 = 0xFFFF_FF02;

/// True when `pid` is a thread-group leader that has exited while other
/// threads of its group still run (a delayed zombie). Linux then has no
/// `files`/`mm` for it: `/proc/<pid>/fd` lists nothing and `exe` is ENOENT.
pub fn leaderless(pid: Pid) -> bool {
    let rq = RUN_QUEUE.lock();
    rq.find_pid(pid).map_or(false, |t| t.tgid == pid && t.state == TaskState::Zombie && t.delayed_leader)
}

/// kill(0-probe): 0 if `pid` names a live task, else -ESRCH.
pub fn exists_probe(pid: Pid) -> isize {
    if RUN_QUEUE.lock().find_pid(pid).is_some() { 0 } else { -3 }
}

/// Deliver `signo` to every *process* (thread-group leader) in process group
/// `pgid` — kill(-pgid) / killpg semantics. One delivery per process; the
/// per-thread routing happens at handler-delivery time via the shared
/// TGID action table.
pub fn kill_pgrp(pgid: Pid, signo: u32, info: task::SigInfo) -> isize { kill_pgrp_of(pgid, None, signo, info) }

/// `kill_pgrp` for a terminal's foreground group: only members of the terminal's session `sid`. The group may be gone, and its number
/// the one of a group elsewhere.
pub fn kill_pgrp_in(pgid: Pid, sid: Pid, signo: u32, info: task::SigInfo) -> isize { kill_pgrp_of(pgid, Some(sid), signo, info) }

fn kill_pgrp_of(pgid: Pid, sid: Option<Pid>, signo: u32, info: task::SigInfo) -> isize {
    let member = |t: &Task| t.pgid == pgid && t.pid == t.tgid && sid.map_or(true, |s| t.sid == s);
    // Collect targets first: deliver_signal takes the RUN_QUEUE lock itself. ^C on the serial line comes here from an interrupt, and
    // the interrupted code may hold the locks of the page allocator: no heap, so the members are taken 64 at a time, the next
    // batch being the 64 lowest pids above the last one sent. A group of any size is signalled in the caller, before it returns.
    // Process-directed (killpg): route to an unmasked thread per process.
    let send = |pid: Pid| { let _ = deliver_process_when(pid, signo, info, |rq| if rq.find_pid(pid).is_some_and(member) { 0 } else { -3 }); };
    let mut few = [0 as Pid; 64];
    let mut after: Option<Pid> = None;
    let mut any = false;
    loop {
        let mut n = 0;
        {
            let rq = RUN_QUEUE.lock();
            for i in rq.pgrp_slots(pgid) {
                let Some(t) = rq.get(i).filter(|t| member(t)) else { continue };
                let pid = t.pid;
                if after.is_some_and(|a| pid <= a) { continue; }
                // Insert into the sorted batch; the highest one falls out when it is full.
                let at = few[..n].partition_point(|&p| p < pid);
                if at >= few.len() { continue; }
                let end = n.min(few.len() - 1);
                few.copy_within(at..end, at + 1);
                few[at] = pid;
                if n < few.len() { n += 1; }
            }
        }
        if n == 0 { break; }
        any = true;
        if signo == 0 { return 0; } // existence probe only
        few[..n].iter().for_each(|&pid| send(pid));
        if n < few.len() { break; }
        after = Some(few[n - 1]);
    }
    if any { 0 } else { -3 } // ESRCH — no such process group
}

/// kill(-1, sig) — see [`cred::kill_all_checked`], which owns the
/// permission rule shared with kill(pid) and kill(-pgrp).
pub fn kill_all(signo: u32, info: task::SigInfo) -> isize {
    cred::kill_all_checked(signo, info)
}

/// Process-level pending signals parked on the caller's thread-group leader
/// (see `Task::shared_signal_pending`) — sigpending(2) must report these too.
pub fn shared_pending_signals() -> u64 {
    let pid = current_pid();
    let rq = RUN_QUEUE.lock();
    let tgid = match rq.find_pid(pid) { Some(t) => t.tgid, None => return 0 };
    rq.find_pid(tgid).map(|l| l.shared_signal_pending).unwrap_or(0)
}

/// Park `sigsuspend(2)`'s — or an interrupted ppoll/pselect6's — caller mask
/// for the delivery pass on this syscall's return (see `Task::saved_sigmask`).
pub fn stash_sigsuspend_mask(old_mask: u64) {
    let pid = current_pid();
    if let Some(t) = RUN_QUEUE.lock().find_pid_mut(pid) {
        t.saved_sigmask = Some(old_mask);
        t.sig_kick();
    }
}

/// Store the calling thread's `restart_block` (see `Task::restart_block`).
pub fn set_restart_block(block: [u64; 8]) {
    let pid = current_pid();
    if let Some(t) = RUN_QUEUE.lock().find_pid_mut(pid) {
        t.restart_block = block;
    }
}

/// Take (and clear) the calling thread's `restart_block`; `[0] == 0` means
/// there is nothing to resume.
pub fn take_restart_block() -> [u64; 8] {
    let pid = current_pid();
    match RUN_QUEUE.lock().find_pid_mut(pid) {
        Some(t) => core::mem::replace(&mut t.restart_block, [0; 8]),
        None => [0; 8],
    }
}

pub fn pending_signals() -> u64 {
    let pid = current_pid();
    RUN_QUEUE.lock().find_pid(pid).map(|t| t.signal_pending).unwrap_or(0)
}

/// Accept the pending instance of `signo` for the calling task the way
/// `signalfd`'s `read()` and `sigtimedwait(2)` do — consume the pending bit
/// *at whichever level it is parked* and hand back the payload it carried.
///
/// This replaced a `clear_pending_signal` that returned nothing and cleared
/// only the thread-local bit. Returning the [`task::SigInfo`] is the point,
/// but the level matters just as much: the signalfd read path reports
/// `pending_signals() | shared_pending_signals()`, so a process-directed
/// signal parked on the leader — which is exactly where a child-exit SIGCHLD
/// lands in a single-threaded process that has blocked it, i.e. the ordinary
/// signalfd case — was reported again on every read, forever, because the
/// shared half was never cleared. Two functions answering "consume this
/// signal" is how that happened; there is now one.
///
/// Never SIGKILL or SIGSTOP: nothing but their default action may consume them
/// (callers drop both from the set they wait for, see [`acceptable_signals`]).
pub fn accept_pending_signal(signo: u32) -> task::SigInfo {
    if signo != 0 && signo <= 64 && acceptable_signals(1u64 << (signo - 1)) == 0 { return task::SigInfo::NONE; }
    finish_dequeued(accept_pending_signal_locked(signo))
}

fn accept_pending_signal_locked(signo: u32) -> task::SigInfo {
    if signo == 0 || signo > 64 { return task::SigInfo::NONE; }
    let bit = 1u64 << (signo - 1);
    let idx = (signo - 1) as usize;
    let pid = current_pid();
    let mut rq = RUN_QUEUE.lock();
    let tgid = match rq.find_pid(pid) { Some(t) => t.tgid, None => return task::SigInfo::NONE };

    // Prefer the thread's own slot; fall back to the leader's parked one. When
    // the caller *is* the leader these are the same slot, which is why the
    // "which level" question only has to be answered for the bits, not the
    // payload.
    let mine = rq.find_pid(pid).map(|t| t.signal_pending & bit != 0).unwrap_or(false);
    if rtq::is_rt(signo) {
        // One instance per call, at one level (see `rtq`): the thread's own
        // queue first, then the process-level one.
        return if mine { rt_take_private(&mut rq, pid, signo) } else { rt_take_shared(&mut rq, tgid, signo) };
    }
    let info = if mine {
        rq.find_pid(pid).map(|t| t.signal_info[idx]).unwrap_or(task::SigInfo::NONE)
    } else {
        rq.find_pid(tgid).map(|l| l.signal_info[idx]).unwrap_or(task::SigInfo::NONE)
    };

    if let Some(i) = rq.find_pid_idx(pid) {
        if let Some(t) = rq.get_mut(i) { t.signal_pending &= !bit; }
    }
    if let Some(i) = rq.find_pid_idx(tgid) {
        if let Some(l) = rq.get_mut(i) { l.shared_signal_pending &= !bit; }
    }
    info
}

/// Whether POSIX timer `info`'s own instance of RT signal `signo` (an
/// SI_TIMER with the same timer id) is still pending for `(owner, shared)` —
/// in the queue, or (thread-private) in the slot. A timer keeps at most one
/// pending signal (Linux re-uses its preallocated sigqueue); a repeat expiry
/// is an overrun, never a second instance. Always false for other senders.
fn rt_timer_pending(rq: &runqueue::RunQueue, owner: Pid, shared: bool, signo: u32,
                    info: &task::SigInfo) -> bool {
    if !info.is_timer() { return false; }
    let bit = 1u64 << (signo - 1);
    let in_slot = !shared && rq.find_pid(owner).map_or(false, |t| {
        let s = t.signal_info[(signo - 1) as usize];
        t.signal_pending & bit != 0 && s.is_timer() && s.si_pid == info.si_pid
    });
    in_slot || rq.rtq.has_timer(owner, shared, signo, info.si_pid)
}

/// Bits of the real-time signals (`rtq::SIGRTMIN..=SIGRTMAX`).
#[inline]
pub(crate) const fn rtq_mask() -> u64 { !0u64 << (rtq::SIGRTMIN - 1) }

/// Consume the thread-private pending instance of RT signal `signo` on `pid`
/// (its `signal_info` slot), refilling the slot from the queue: the bit
/// stays set while another instance is queued behind it.
pub(crate) fn rt_take_private(rq: &mut runqueue::RunQueue, pid: Pid, signo: u32) -> task::SigInfo {
    let bit = 1u64 << (signo - 1);
    let idx = (signo - 1) as usize;
    let next = rq.rtq.pop(pid, false, signo);
    match rq.find_pid_mut(pid) {
        Some(t) => {
            let info = t.signal_info[idx];
            match next {
                Some(n) => { t.signal_info[idx] = n; t.signal_pending |= bit; }
                None => t.signal_pending &= !bit,
            }
            info
        }
        None => task::SigInfo::NONE,
    }
}

/// Consume the oldest process-level pending instance of RT signal `signo`
/// for group `tgid` from the queue (nothing there: a kill that found no
/// room, see `rtq`), keeping the leader's shared bit while more remain.
pub(crate) fn rt_take_shared(rq: &mut runqueue::RunQueue, tgid: Pid, signo: u32) -> task::SigInfo {
    let bit = 1u64 << (signo - 1);
    let popped = rq.rtq.pop(tgid, true, signo);
    if !rq.rtq.has(tgid, true, signo) {
        if let Some(l) = rq.find_pid_mut(tgid) { l.shared_signal_pending &= !bit; }
    }
    popped.unwrap_or(task::SigInfo::NONE)
}

/// Whom an instance queued for `pid` is charged to: its real user, with the RLIMIT_SIGPENDING of its process.
fn sigq_payer(rq: &runqueue::RunQueue, pid: Pid) -> Option<rtq::Payer> {
    let t = rq.find_pid(pid)?;
    let limit = rq.find_pid(t.tgid).map_or(0, |l| l.rlimits[task::RLIMIT_SIGPENDING][0]);
    Some((t.userns.id(), t.uid, limit))
}

/// Queue an instance that was just taken from another place of the queue: no limit of the process applies.
fn rt_requeue(rq: &mut runqueue::RunQueue, pid: Pid, signo: u32, info: task::SigInfo) {
    if info.is_timer() { rq.rtq.push_timer(pid, false, signo, info); }
    else if let Some(payer) = sigq_payer(rq, pid) { rq.rtq.push_back(pid, false, signo, info, payer); }
}

/// `/proc/<pid>/status` SigQ: what is charged to the real user of `pid`, and its limit.
pub fn sigq_of(pid: Pid) -> Option<(u32, u64)> {
    let rq = RUN_QUEUE.lock();
    let (ns, uid, limit) = sigq_payer(&rq, pid)?;
    Some((rq.rtq.charged(ns, uid), limit))
}

/// Room in the signal queue for a new POSIX timer of the calling process, for [`sigq_timer_gone`]. `None`: at the limit (EAGAIN).
pub fn sigq_timer_new() -> Option<u16> {
    let mut rq = RUN_QUEUE.lock();
    let payer = sigq_payer(&rq, current_pid())?;
    rq.rtq.reserve(payer) // bounded: a slot, not a list
}

/// Timer `timerid` of process `tgid` is gone: give its room back and drop the signal it may still have in the queue. `target`: the
/// thread it signals and when that started, `(0, 0)` for the process.
pub fn sigq_timer_gone(tgid: Pid, target: (Pid, u64), signo: u32, timerid: i32, token: u16) {
    let mut rq = RUN_QUEUE.lock();
    if rtq::is_rt(signo) {
        if target.0 != 0 {
            if same_thread(&rq, tgid, target.0, target.1) { rq.rtq.drop_timer(target.0, false, signo, timerid); }
        } else if rq.rtq.has_timer(tgid, true, signo, timerid) {
            rq.rtq.drop_timer(tgid, true, signo, timerid);
            if !rq.rtq.has(tgid, true, signo) {
                if let Some(l) = rq.find_pid_mut(tgid) { l.shared_signal_pending &= !(1u64 << (signo - 1)); }
            }
        }
    }
    rq.rtq.unreserve(token);
}

/// execve, once the caller is the only thread: signals of the old program's timers that are still pending go with the timers (Linux
/// `flush_itimer_signals`).
pub fn drop_timer_signals() {
    let pid = current_pid();
    let mut rq = RUN_QUEUE.lock();
    for signo in 1..=64u32 {
        let bit = 1u64 << (signo - 1);
        let rt = rtq::is_rt(signo);
        loop {
            let Some(t) = rq.find_pid_mut(pid) else { return };
            let set = if rt { t.signal_pending } else { t.signal_pending | t.shared_signal_pending };
            if set & bit == 0 || !t.signal_info[(signo - 1) as usize].is_timer() { break; }
            if rt { rt_take_private(&mut rq, pid, signo); continue; }
            t.signal_pending &= !bit;
            t.shared_signal_pending &= !bit;
        }
    }
}

/// Give thread `pid` one more private pending instance of RT signal
/// `signo`: into its slot when none is pending, else queued behind it.
pub(crate) fn rt_give_private(rq: &mut runqueue::RunQueue, pid: Pid, signo: u32, info: task::SigInfo) {
    let bit = 1u64 << (signo - 1);
    let pending = rq.find_pid(pid).map_or(false, |t| t.signal_pending & bit != 0);
    if pending {
        rt_requeue(rq, pid, signo, info);
    } else if let Some(t) = rq.find_pid_mut(pid) {
        t.signal_info[(signo - 1) as usize] = info;
        t.signal_pending |= bit;
    }
    if let Some(t) = rq.find_pid(pid) { t.sig_kick(); }
}

/// The signals of `set` that sigtimedwait(2) or a signalfd may take: all but SIGKILL and SIGSTOP.
pub fn acceptable_signals(set: u64) -> u64 { set & !signal::UNBLOCKABLE }

/// Install `new_mask` as the running thread's signal mask (see `Task::set_signal_mask`); returns the old one.
pub fn replace_signal_mask(new_mask: u64) -> u64 {
    let pid = current_pid();
    if let Some(t) = RUN_QUEUE.lock().find_pid_mut(pid) {
        let old = t.signal_mask;
        t.set_signal_mask(new_mask);
        t.sig_kick(); // an unblock can make a pending signal deliverable
        old
    } else { 0 }
}

pub fn current_reply_port() -> u32 {
    let id = unsafe { cpu_id() }.min(MAX_CPUS - 1);
    if CURRENT_PID[id].load(Ordering::Relaxed) == 0 { return u32::MAX; }
    CURRENT_REPLY_PORT[id].load(Ordering::Relaxed)
}

pub fn set_current_reply_port(port: u32) {
    let pid = current_pid();
    if let Some(t) = RUN_QUEUE.lock().find_pid_mut(pid) {
        t.reply_port = port;
        slot::publish(t);
    }
    let id = unsafe { cpu_id() }.min(MAX_CPUS - 1);
    CURRENT_REPLY_PORT[id].store(port, Ordering::Relaxed);
}

/// Copy the calling task's cwd (host-absolute) into `buf`, truncated to
/// `max_len`. Returns the full length (which may exceed `max_len`: callers
/// that care compare), or -1 if there is no current task. Prefer
/// [`current_cwd_arc`], which has no length limit.
pub fn current_cwd(buf: *mut u8, max_len: usize) -> isize {
    match current_cwd_arc() {
        Some(c) => {
            let len = c.len().min(max_len);
            unsafe { core::ptr::copy_nonoverlapping(c.as_ptr(), buf, len); }
            c.len() as isize
        }
        None => -1,
    }
}

/// The calling task's cwd, host-absolute ("/" when never changed). `None`
/// only when there is no current task.
pub fn current_cwd_arc() -> Option<alloc::sync::Arc<[u8]>> {
    cwd_arc_of(current_pid())
}

/// `pid`'s cwd, host-absolute ("/" when never changed); `None` for no such
/// task. Cheap: a refcount bump under the run-queue lock.
pub fn cwd_arc_of(pid: Pid) -> Option<alloc::sync::Arc<[u8]>> {
    if fsctx::is_current(pid) { if let Some(c) = fsctx::with_current(|d| d.cwd_arc()) { return Some(c); } }
    let cwd = {
        let rq = RUN_QUEUE.lock();
        rq.find_pid(pid)?.cwd.clone()
    };
    Some(cwd.unwrap_or_else(|| alloc::sync::Arc::from(&b"/"[..])))
}

/// Counts every mount made: the ids of the mounts in mount namespaces, and for all when they were made, against cwds and roots.
static MOUNT_IDS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1000);
/// `n` new mount ids; the first one.
pub fn mount_ids(n: usize) -> u64 { MOUNT_IDS.fetch_add(n as u64, Ordering::SeqCst) }
/// The id the next mount gets.
fn mount_ids_next() -> u64 { MOUNT_IDS.load(Ordering::SeqCst) }

/// Has a task of mount namespace `mntns` its cwd or its root (a chroot keeps a mount alive like a cwd does) in the mount at `prefix`?
/// They are kept as paths. One that was set before the mount was made lies below it, not in it: `made` is the mount's count plus one,
/// or 0 when that is not known (then the path alone counts). An exited task waiting to be reaped holds no cwd or root (Linux drops
/// its `fs_struct` in `do_exit`).
pub fn cwd_or_root_in(prefix: &[u8], mntns: ns::NsId, made: u64) -> bool { cwd_or_root_holder(prefix, mntns, made).is_some() }

/// The first task that makes [`cwd_or_root_in`] true, and whether by its root (else its cwd).
pub fn cwd_or_root_holder(prefix: &[u8], mntns: ns::NsId, made: u64) -> Option<(Pid, bool)> {
    let within = |p: &Option<alloc::sync::Arc<[u8]>>, at: u64| at >= made
        && p.as_ref().map_or(false, |c| c.starts_with(prefix) && (c.len() == prefix.len() || c[prefix.len()] == b'/'));
    let rq = RUN_QUEUE.lock();
    let r = rq.iter_tasks().filter(|t| t.state != TaskState::Zombie && t.mntns.id() == mntns)
        .find_map(|t| if within(&t.cwd, t.fs_at.0) { Some((t.pid, false)) } else if within(&t.root, t.fs_at.1) { Some((t.pid, true)) } else { None });
    r
}

/// The calling task's `(root, cwd, mntns)` under ONE run-queue lock: a path
/// operation in a mount namespace needs all three consistently, and every
/// extra RUN_QUEUE acquisition costs on the path-lookup hot path.
pub fn current_fs_ctx() -> (Option<alloc::sync::Arc<[u8]>>, alloc::sync::Arc<[u8]>, ns::NsId) {
    if let Some(r) = fsctx::with_current(|d| (d.root.clone(), d.cwd_arc(), d.mntns)) { return r; }
    let pid = current_pid();
    let (root, cwd, m) = {
        let rq = RUN_QUEUE.lock();
        match rq.find_pid(pid) {
            Some(t) => (t.root.clone(), t.cwd.clone(), t.mntns.id()),
            None => (None, None, 0),
        }
    };
    (root, cwd.unwrap_or_else(|| alloc::sync::Arc::from(&b"/"[..])), m)
}

/// Borrowed view of the caller's `(chroot root, cwd, mount namespace)`: no `Arc` clone, no run-queue lock. `f` runs
/// with the per-task cell locked and interrupts off, so it must be short and must not block or allocate.
/// `None`: no published cell (use [`current_fs_ctx`]).
#[inline]
pub fn with_fs_borrowed<R>(f: impl FnOnce(Option<&[u8]>, &[u8], ns::NsId) -> R) -> Option<R> {
    fsctx::with_current(|d| {
        let cwd: &[u8] = match &d.cwd { Some(c) => &c[..], None => b"/" };
        f(d.root.as_deref(), cwd, d.mntns)
    })
}

/// Mount namespace of the calling task, but only while any non-initial one
/// exists (otherwise 0 without taking the run-queue lock).
#[inline]
pub fn current_mntns() -> ns::NsId {
    if !ns::mnt_active() { return 0; }
    if let Some(m) = fsctx::with_current(|d| d.mntns) { return m; }
    ns::mntns_of(current_pid())
}

/// True while the VFS marked the current call of the calling task as resolved (every path of a task in a non-initial mount
/// namespace; in the initial one only paths below a directory of another namespace): filesystems must never follow a
/// symlink on their own (D1, mntiso-strict).
pub fn strict_links() -> bool { fsctx::strict() }


/// Tasks inside the kernel's own exec open (a cheap "anyone at all" gate for the per-task flag).
pub static EXEC_OPEN_N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Mark the calling task as inside a kernel exec open (state 1) whose descriptor goes into the private table `key`.
pub fn exec_open_enter(key: u32) {
    let pid = current_pid();
    let mut rq = RUN_QUEUE.lock();
    if let Some(t) = rq.find_pid_mut(pid) {
        if t.exec_open == 0 { EXEC_OPEN_N.fetch_add(1, Ordering::Release); }
        t.exec_open = 1;
        t.exec_open_key = key;
    }
}
/// The private descriptor table of the calling task's exec open; None outside one.
pub fn exec_open_key() -> Option<u32> {
    if EXEC_OPEN_N.load(Ordering::Acquire) == 0 { return None; }
    let pid = current_pid();
    let mut rq = RUN_QUEUE.lock();
    rq.find_pid_mut(pid).filter(|t| t.exec_open != 0).map(|t| t.exec_open_key)
}
/// Leave the exec open; the state bits (2: a filesystem consulted the flag, so its answer, a refusal included, is
/// final; 4: it found the file unreadable for the caller), 0 when no exec open was active.
pub fn exec_open_leave() -> u8 {
    let pid = current_pid();
    let mut rq = RUN_QUEUE.lock();
    match rq.find_pid_mut(pid) {
        Some(t) if t.exec_open != 0 => {
            let st = t.exec_open;
            t.exec_open = 0;
            EXEC_OPEN_N.fetch_sub(1, Ordering::Release);
            st
        }
        _ => 0,
    }
}
/// The calling task is in a kernel exec open. `honour`: the caller applies exec semantics (records it).
pub fn exec_open_query(honour: bool) -> bool {
    if EXEC_OPEN_N.load(Ordering::Acquire) == 0 { return false; }
    let pid = current_pid();
    let mut rq = RUN_QUEUE.lock();
    match rq.find_pid_mut(pid) {
        Some(t) if t.exec_open != 0 => { if honour { t.exec_open |= 2; } true }
        _ => false,
    }
}

/// The filesystem that applied the exec open found the file unreadable for the caller (Linux `would_dump`: the new
/// image is not dumpable, so neither ptrace nor /proc/<pid>/mem of another process can read an execute-only binary).
pub fn exec_open_unreadable() {
    if EXEC_OPEN_N.load(Ordering::Acquire) == 0 { return; }
    let pid = current_pid();
    let mut rq = RUN_QUEUE.lock();
    if let Some(t) = rq.find_pid_mut(pid) { if t.exec_open != 0 { t.exec_open |= 4; } }
}

/// Set the strict flag of the calling task; returns the previous value.
pub fn set_strict_links(v: bool) -> bool { fsctx::set_strict(v) }

/// Copy `pid`'s chroot root (host-absolute) into `buf`, truncated to
/// `max_len`. Returns its full length, or 0 when the task is not chrooted —
/// the caller's cue to skip all root handling. `-1` if there is no such task.
pub fn root_of(pid: Pid, buf: *mut u8, max_len: usize) -> isize {
    if fsctx::is_current(pid) {
        let r = fsctx::with_current(|d| match &d.root {
            Some(r) => {
                let len = r.len().min(max_len);
                unsafe { core::ptr::copy_nonoverlapping(r.as_ptr(), buf, len); }
                r.len() as isize
            }
            None => 0,
        });
        if let Some(r) = r { return r; }
    }
    let rq = RUN_QUEUE.lock();
    match rq.find_pid(pid) {
        Some(t) => match &t.root {
            Some(r) => {
                let len = r.len().min(max_len);
                unsafe { core::ptr::copy_nonoverlapping(r.as_ptr(), buf, len); }
                r.len() as isize
            }
            None => 0,
        },
        None => -1,
    }
}

/// `pid`'s chroot root, host-absolute; `None` when it is not chrooted (or
/// does not exist).
pub fn root_arc_of(pid: Pid) -> Option<alloc::sync::Arc<[u8]>> {
    if !ANY_ROOT.load(Ordering::Acquire) { return None; } // see `current_root_arc`
    if fsctx::is_current(pid) { if let Some(r) = fsctx::with_current(|d| d.root.clone()) { return r; } }
    RUN_QUEUE.lock().find_pid(pid)?.root.clone()
}

/// Root of the calling task — the common case, used by kernel path resolution.
pub fn current_root(buf: *mut u8, max_len: usize) -> isize {
    root_of(current_pid(), buf, max_len)
}

/// [`root_arc_of`] for the calling task.
pub fn current_root_arc() -> Option<alloc::sync::Arc<[u8]>> {
    // No task was ever chrooted since boot: no run-queue hold (a root is only ever created by
    // `set_root`; clone copies one and `rebase_fs_paths` maps an existing one).
    if !ANY_ROOT.load(Ordering::Acquire) { return None; }
    root_arc_of(current_pid())
}

/// The calling task is chrooted (root longer than "/"), without cloning the root `Arc`.
pub fn current_rooted() -> bool {
    if !ANY_ROOT.load(Ordering::Acquire) { return false; }
    match fsctx::with_current(|d| d.root.as_ref().map_or(false, |r| r.len() > 1)) {
        Some(b) => b,
        None => current_root_arc().map_or(false, |r| r.len() > 1),
    }
}

/// Sticky: set by the first `set_root` with a real root, never cleared.
static ANY_ROOT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Rewrite the root and cwd of every task in mount namespace `mntns` through
/// `map` (an absolute-path to absolute-path function), as pivot_root and a renamed directory require.
/// The run-queue lock is held only to snapshot and to swap pointers: every
/// allocation (the snapshot vector, the mapped paths) happens outside it, and
/// a task whose paths changed in between is left alone.
pub fn rebase_fs_paths(mntns: ns::NsId, map: &dyn Fn(&[u8]) -> alloc::vec::Vec<u8>) {
    type P = Option<alloc::sync::Arc<[u8]>>;
    let mut snap: alloc::vec::Vec<(Pid, P, P)> = alloc::vec::Vec::new();
    loop {
        let need = {
            let rq = RUN_QUEUE.lock();
            rq.live_slots().into_iter().filter(|&i| rq.get(i).map_or(false, |t| t.mntns.id() == mntns)).count()
        };
        snap.clear();
        if snap.try_reserve(need + 8).is_err() { return; }
        let mut full = true;
        {
            let rq = RUN_QUEUE.lock();
            for i in rq.live_slots() {
                if let Some(t) = rq.get(i) {
                    if t.mntns.id() != mntns || t.state == TaskState::Zombie { continue; }
                    if snap.len() == snap.capacity() { full = false; break; }
                    snap.push((t.pid, t.root.clone(), t.cwd.clone()));
                }
            }
        }
        if full { break; }
    }
    let root_of = |p: &P| -> P {
        let np = match p { Some(a) => map(a), None => return None };
        if p.as_deref() == Some(&np[..]) { return p.clone(); }
        if np.len() <= 1 { None } else { Some(alloc::sync::Arc::from(&np[..])) }
    };
    let cwd_of = |p: &P| -> P {
        let np = match p { Some(a) => map(a), None => map(b"/") };
        if p.as_deref() == Some(&np[..]) { return p.clone(); }
        if np.len() <= 1 { None } else { Some(alloc::sync::Arc::from(&np[..])) }
    };
    let mut news: alloc::vec::Vec<(P, P)> = alloc::vec::Vec::new();
    if news.try_reserve(snap.len()).is_err() { return; }
    for (_, r, c) in snap.iter() { news.push((root_of(r), cwd_of(c))); }
    let mut old: alloc::vec::Vec<P> = alloc::vec::Vec::new();
    if old.try_reserve(snap.len() * 2).is_err() { return; }
    {
        let mut rq = RUN_QUEUE.lock();
        for ((pid, r0, c0), (rn, cn)) in snap.iter().zip(news.iter()) {
            if let Some(t) = rq.find_pid_mut(*pid) {
                let same = |a: &P, b: &P| match (a, b) { (None, None) => true, (Some(x), Some(y)) => alloc::sync::Arc::ptr_eq(x, y), _ => false };
                for (p, was) in [(rn, r0), (cn, c0)] { if let Some(p) = p.as_ref().filter(|_| !same(p, was)) { fs_name_note(p); } }
                if same(&t.root, r0) { old.push(core::mem::replace(&mut t.root, rn.clone())); }
                if same(&t.cwd, c0) { old.push(core::mem::replace(&mut t.cwd, cn.clone())); }
                fsctx::publish(t);
            }
        }
    }
    if let Some(hook) = FS_MOVED.get() {
        for ((_, r0, c0), (rn, cn)) in snap.iter().zip(news.iter()) {
            for (o, n) in [(r0, rn), (c0, cn)] {
                if let (Some(o), Some(n)) = (o, n) { if !alloc::sync::Arc::ptr_eq(o, n) { hook(o, n); } }
            }
        }
    }
    drop(old);
}

/// Told by [`rebase_fs_paths`] which stored path took the place of which, while both are still referenced.
static FS_MOVED: spin::Once<fn(&alloc::sync::Arc<[u8]>, &alloc::sync::Arc<[u8]>)> = spin::Once::new();
/// Set where the paths have a directory each that is held open (`vfs.cwdref=1`); only then the functions below have anything to do.
pub fn set_fs_moved_hook(f: fn(&alloc::sync::Arc<[u8]>, &alloc::sync::Arc<[u8]>)) { let _ = void_root(); FS_MOVED.call_once(|| f); }
/// The root of a task that is over: an empty directory.
fn void_root() -> alloc::sync::Arc<[u8]> {
    static VOID: spin::Once<alloc::sync::Arc<[u8]>> = spin::Once::new();
    VOID.call_once(|| alloc::sync::Arc::from(&b"/.leandros-void"[..])).clone()
}
/// Path objects of its own for a task that moves into another mount namespace: what is held for the old ones is on a mount there.
pub(crate) fn own_fs_path(p: Option<alloc::sync::Arc<[u8]>>) -> Option<alloc::sync::Arc<[u8]>> {
    if FS_MOVED.get().is_none() { return p; }
    p.map(|p| alloc::sync::Arc::from(&p[..]))
}
type FsPaths = (Option<alloc::sync::Arc<[u8]>>, Option<alloc::sync::Arc<[u8]>>);
fn take_fs_paths(t: &mut task::Task, void: &alloc::sync::Arc<[u8]>) -> FsPaths {
    // It stays below a root, should anything still look one up for it.
    let root = if t.root.is_some() { t.root.replace(void.clone()) } else { None };
    let old = (t.cwd.take(), root);
    fsctx::publish(t);
    old
}
/// Task `pid` is over: it is in no directory any more.
pub fn fs_paths_leave(pid: Pid) {
    let void = void_root();
    let old = RUN_QUEUE.lock().find_pid_mut(pid).map(|t| take_fs_paths(t, &void));
    drop(old); // free outside RUN_QUEUE
}
/// The same for every task that has exited and was not waited for yet.
pub fn fs_paths_drop_zombies() {
    let void = void_root();
    loop {
        let old = {
            let mut rq = RUN_QUEUE.lock();
            let at = rq.live_slots().into_iter().find(|&i| rq.get(i).is_some_and(|t| t.state == TaskState::Zombie
                && (t.cwd.is_some() || t.root.as_ref().is_some_and(|r| !alloc::sync::Arc::ptr_eq(r, &void)))));
            at.and_then(|i| rq.get_mut(i)).map(|t| take_fs_paths(t, &void))
        };
        if old.is_none() { return; }
    }
}

/// Establish `path` (host-absolute) as the calling task's chroot root. A root
/// of "/" (or empty) is the same as not being chrooted.
pub fn set_root(path: &[u8]) -> bool { set_root_arc(alloc::sync::Arc::from(path)) }
/// [`set_root`] with the very path object that is to be stored.
pub fn set_root_arc(path: alloc::sync::Arc<[u8]>) -> bool {
    let new = if path.len() <= 1 { None } else { Some(path) };
    let pid = current_pid();
    let mut old: alloc::vec::Vec<Option<alloc::sync::Arc<[u8]>>> = alloc::vec::Vec::new();
    if new.is_some() { ANY_ROOT.store(true, Ordering::Release); }
    let ok = {
        let mut rq = RUN_QUEUE.lock();
        let at = mount_ids_next();
        if let Some(p) = &new { fs_name_note(p); }
        for_fs_group(&mut rq, pid, |t| { old.push(core::mem::replace(&mut t.root, new.clone())); t.fs_at.1 = at; fsctx::publish(t); })
    };
    drop(old); // free outside RUN_QUEUE
    ok
}

/// Which tasks a nice query/update applies to — the `which`/`who` pair of
/// `getpriority(2)`/`setpriority(2)`, already resolved against the caller.
///
/// Resolving "who == 0 means me" in the kernel keeps the PRIO_* constants out
/// of the scheduler, which has no business knowing the syscall ABI.
#[derive(Clone, Copy)]
pub enum NiceTarget {
    Process(Pid),
    Pgrp(Pid),
    User(u32),
}

impl NiceTarget {
    pub fn matches(&self, t: &task::Task) -> bool {
        // Only tasks visible in the caller's pid namespace (Linux skips pid_vnr == 0).
        if !pidns::is_ancestor_or_eq(pidns::cur(), t.pidns.id()) { return false; }
        match *self {
            NiceTarget::Process(pid) => t.pid  == pid,
            NiceTarget::Pgrp(pgid)   => t.pgid == pgid,
            NiceTarget::User(uid)    => t.uid  == uid,
        }
    }
}

/// Lowest nice value (i.e. most favourable priority) among the matching tasks,
/// or `None` when nothing matches — the caller's cue to report ESRCH.
///
/// "Lowest wins" is what `getpriority(2)` specifies for the group and user
/// forms; for `Process` there is at most one match, so it degenerates.
pub fn get_nice_for(target: NiceTarget) -> Option<i8> {
    let rq = RUN_QUEUE.lock();
    rq.live_slots()
        .filter_map(|i| rq.get(i))
        .filter(|t| target.matches(t))
        .map(|t| t.priority)
        .min()
}

/// Apply `nice` to every matching task. Returns false when nothing matched.
///
/// Re-placing each task is the part that is easy to miss: `weight` feeds
/// `slice_vt`, and a task's deadline is only recomputed when the current one
/// expires (`charge_vruntime`). Without `place` a renice would sit inert for up
/// to a full slice, which reads as "the weight table is wrong" rather than
/// "the change has not landed yet".
///
/// Placement uses the queue's current `min_vruntime`, exactly as wake-up does,
/// so renicing cannot be abused to mint a fresh lag credit.
pub fn set_nice_for(target: NiceTarget, nice: i8) -> bool {
    let nice = nice.clamp(-20, 19);
    let mut rq = RUN_QUEUE.lock();
    let mut found = false;
    for i in rq.live_slots() {
        let is_match = rq.get(i).map(|t| target.matches(t)).unwrap_or(false);
        if !is_match { continue; }
        if let Some(t) = rq.get_mut(i) {
            t.priority = nice;
            t.weight   = t.sched.weight(nice);
            found = true;
        }
        rq.place_home(i);
    }
    found
}

/// Make `path` (host-absolute, normalised) the calling task's cwd.
pub fn set_cwd(path: &[u8]) -> bool { set_cwd_arc(alloc::sync::Arc::from(path)) }
/// [`set_cwd`] with the very path object that is to be stored.
pub fn set_cwd_arc(path: alloc::sync::Arc<[u8]>) -> bool {
    let new = if path.len() <= 1 { None } else { Some(path) };
    let pid = current_pid();
    let mut old: alloc::vec::Vec<Option<alloc::sync::Arc<[u8]>>> = alloc::vec::Vec::new();
    let ok = {
        let mut rq = RUN_QUEUE.lock();
        // CLONE_FS: the threads of a process (and any CLONE_FS child) share
        // one working directory.
        let at = mount_ids_next();
        if let Some(p) = &new { fs_name_note(p); }
        for_fs_group(&mut rq, pid, |t| { old.push(core::mem::replace(&mut t.cwd, new.clone())); t.fs_at.0 = at; fsctx::publish(t); })
    };
    drop(old); // free outside RUN_QUEUE
    ok
}

/// The names in the working and root directories of the tasks by their hashes, one bit each. In use is the one of the two filters that the
/// lowest bit of `FS_NAMES_SEQ` says; the other one is filled when the names of tasks that are gone have made it useless.
static FS_NAMES: [[AtomicU64; 64]; 2] = [const { [const { AtomicU64::new(0) }; 64] }; 2];
static FS_NAMES_SEQ: AtomicUsize = AtomicUsize::new(0);
fn fs_name_bit(name: &[u8]) -> (usize, u64) {
    let h = name.iter().fold(0x811c_9dc5u32, |h, &b| (h ^ b as u32).wrapping_mul(0x0100_0193));
    let h = h ^ h >> 13;
    ((h >> 6) as usize % 64, 1 << (h % 64))
}
fn fs_name_set(to: &[AtomicU64; 64], path: &[u8]) {
    for n in path.split(|&c| c == b'/').filter(|n| !n.is_empty()) {
        let (i, b) = fs_name_bit(n);
        if to[i].load(Ordering::Relaxed) & b == 0 { to[i].fetch_or(b, Ordering::SeqCst); }
    }
}
/// Before the path is stored, so that a rename that misses it here comes before it. With `RUN_QUEUE` locked until it is stored.
pub(crate) fn fs_name_note(path: &[u8]) { fs_name_set(&FS_NAMES[FS_NAMES_SEQ.load(Ordering::SeqCst) & 1], path) }
/// Can a directory called `name` be, or lie above, the working or root directory of a task? False: certainly not.
#[inline]
pub fn fs_name_may(name: &[u8]) -> bool {
    let (i, b) = fs_name_bit(name);
    loop {
        let s = FS_NAMES_SEQ.load(Ordering::SeqCst);
        let r = FS_NAMES[s & 1][i].load(Ordering::SeqCst) & b != 0;
        if FS_NAMES_SEQ.load(Ordering::SeqCst) == s { return r; }
    }
}
/// Fill the filter anew from the directories that the tasks have.
fn fs_names_anew() {
    let rq = RUN_QUEUE.lock();
    let s = FS_NAMES_SEQ.load(Ordering::SeqCst) + 1;
    let to = &FS_NAMES[s & 1];
    for w in to { w.store(0, Ordering::SeqCst); }
    for t in rq.iter_tasks().filter(|t| t.state != TaskState::Zombie) {
        for p in [&t.cwd, &t.root].into_iter().flatten() { fs_name_set(to, p); }
    }
    FS_NAMES_SEQ.store(s, Ordering::SeqCst);
    drop(rq);
}

/// The working and root directories (paths of the task's mount namespace) that have `name` in them, each once. None: no memory.
pub fn fs_paths_with(name: &[u8]) -> Option<alloc::vec::Vec<(ns::NsId, alloc::sync::Arc<[u8]>)>> {
    let has = |p: &[u8]| p.split(|&c| c == b'/').any(|n| n == name);
    let mut v: alloc::vec::Vec<(ns::NsId, alloc::sync::Arc<[u8]>)> = alloc::vec::Vec::new();
    loop {
        let mut want = 0;
        {
            let rq = RUN_QUEUE.lock();
            for t in rq.iter_tasks().filter(|t| t.state != TaskState::Zombie) {
                for p in [&t.cwd, &t.root].into_iter().flatten().filter(|p| has(p)) {
                    want += 1;
                    if v.len() < v.capacity() { v.push((t.mntns.id(), p.clone())); }
                }
            }
        }
        if want <= v.len() { break; }
        v = alloc::vec::Vec::new();
        v.try_reserve(want + want / 8 + 8).ok()?;
    }
    // Threads and children have most of them in common.
    v.sort_unstable_by(|a, b| (a.0, &a.1[..]).cmp(&(b.0, &b.1[..])));
    v.dedup_by(|a, b| a.0 == b.0 && a.1[..] == b.1[..]);
    if v.is_empty() {
        static IN_VAIN: AtomicUsize = AtomicUsize::new(0);
        if IN_VAIN.fetch_add(1, Ordering::Relaxed) % 16 == 15 { fs_names_anew(); }
    }
    Some(v)
}

/// Set the working directory back to `to` if it still is `from`: another thread may have changed it meanwhile.
pub fn restore_cwd(from: &[u8], to: &alloc::sync::Arc<[u8]>) {
    let new = if to.len() <= 1 { None } else { Some(to.clone()) };
    let pid = current_pid();
    let mut old: alloc::vec::Vec<Option<alloc::sync::Arc<[u8]>>> = alloc::vec::Vec::new();
    {
        let mut rq = RUN_QUEUE.lock();
        if rq.find_pid(pid).map_or(false, |t| t.cwd.as_deref().unwrap_or(b"/") == from) {
            fs_name_note(to);
            for_fs_group(&mut rq, pid, |t| { old.push(core::mem::replace(&mut t.cwd, new.clone())); fsctx::publish(t); });
        }
    }
    drop(old); // free outside RUN_QUEUE
}

/// Returns the current thread's configured alternate signal stack as
/// `(ss_sp, ss_size, ss_flags)`. `ss_flags` is 0 (enabled) or `SS_DISABLE`
/// (2) — never `SS_ONSTACK`, which callers derive from the live user SP.
pub fn current_altstack() -> (usize, usize, u32) {
    let pid = current_pid();
    RUN_QUEUE.lock().find_pid(pid)
        .map(|t| (t.altstack_sp, t.altstack_size, t.altstack_flags))
        .unwrap_or((0, 0, 2)) // SS_DISABLE
}

/// Sets the current thread's alternate signal stack.
pub fn set_current_altstack(sp: usize, size: usize, flags: u32) {
    let pid = current_pid();
    if let Some(t) = RUN_QUEUE.lock().find_pid_mut(pid) {
        t.altstack_sp    = sp;
        t.altstack_size  = size;
        t.altstack_flags = flags;
    }
}

/// setpgid(2) core: move `pid` into process group `pgid`. Returns false if no
/// such process exists (ESRCH).
///
/// An exited-but-not-yet-waited-for child counts as existing, as it does on
/// Linux, where the zombie's task_struct lives until it is reaped. This
/// kernel takes a zombie off the run queue the moment it dies and keeps only
/// its `EXIT_LOG` record, so the group has to be rewritten there: the
/// job-control idiom `fork(); setpgid(child, child); waitpid(-child, ..)` is
/// otherwise a race the parent loses whenever the child exits first (ESRCH
/// from setpgid, or ECHILD from the wait because the record still carries
/// the old group). Lock order is RUN_QUEUE then EXIT_LOG, as in `wait_scan`.
/// setpgid on a child that has already exited but is not yet reaped: only the
/// exit record remains (see `cred::set_pgid_checked`).
pub(crate) fn set_pgid_exited_child(pid: Pid, pgid: Pid, parent_tgid: Pid) -> bool {
    match EXIT_LOG.lock().pending_of_mut(pid) {
        Some(rec) if rec.parent_tgid == parent_tgid => { rec.pgid = pgid; true }
        _ => false,
    }
}

pub fn set_pgid(pid: Pid, pgid: Pid) -> bool {
    let mut rq = RUN_QUEUE.lock();
    if let Some(i) = rq.find_pid_idx(pid) {
        rq.set_pgid(i, pgid);
        return true;
    }
    EXIT_LOG.lock().pending_of_mut(pid).map(|rec| rec.pgid = pgid).is_some()
}

pub fn euid_of(pid: Pid) -> u32 {
    RUN_QUEUE.lock().find_pid(pid).map(|t| t.euid).unwrap_or(0)
}

/// True when `pid` is root of the *host*: euid 0 in the initial user
/// namespace. Root of a child user namespace is not (it holds capabilities
/// only over that namespace). Unknown pids are not root. One RUN_QUEUE hold.
pub fn host_root_of(pid: Pid) -> bool {
    RUN_QUEUE.lock().find_pid(pid).map(|t| t.euid == 0 && t.userns.id() == 0).unwrap_or(false)
}

pub fn host_root() -> bool { host_root_of(current_pid()) }

pub fn egid_of(pid: Pid) -> u32 {
    RUN_QUEUE.lock().find_pid(pid).map(|t| t.egid).unwrap_or(0)
}

/// The REAL (not effective) uid/gid — what `access(2)`/`faccessat(2)` without
/// `AT_EACCESS` must check against. Same fail-open-to-root default for an
/// unknown pid as `euid_of`/`egid_of`.
pub fn ruid_of(pid: Pid) -> u32 {
    RUN_QUEUE.lock().find_pid(pid).map(|t| t.uid).unwrap_or(0)
}

pub fn rgid_of(pid: Pid) -> u32 {
    RUN_QUEUE.lock().find_pid(pid).map(|t| t.gid).unwrap_or(0)
}

/// Supplementary groups of `pid`, copied into `out`; returns the count.
/// An unknown pid (the boot-time mount path) has none.
pub fn groups_of(pid: Pid, out: &mut [u32; task::NGROUPS_MAX]) -> usize {
    let rq = RUN_QUEUE.lock();
    match rq.find_pid(pid) {
        Some(t) => {
            let n = (t.ngroups as usize).min(task::NGROUPS_MAX);
            out[..n].copy_from_slice(&t.groups[..n]);
            n
        }
        None => 0,
    }
}

/// setgroups(2): replace the calling thread's supplementary group list.
/// Privileged only (CAP_SETGID ≙ euid 0) — returns false (⇒ EPERM) otherwise.
/// `groups.len()` must not exceed `NGROUPS_MAX` (the caller maps that to EINVAL).
pub fn set_current_groups(groups: &[u32]) -> bool {
    let pid = current_pid();
    let mut rq = RUN_QUEUE.lock();
    if let Some(t) = rq.find_pid_mut(pid) {
        if !setid_priv(t, true) { return false; }
        if groups.iter().any(|&g| !ns::from_k(1, t.userns.id(), g).is_some()) { return false; }
        let n = groups.len().min(task::NGROUPS_MAX);
        t.groups[..n].copy_from_slice(&groups[..n]);
        t.ngroups = n as u8;
        fsctx::publish(t);
        cred::bump_gen();
        return true;
    }
    false
}

pub fn current_uid()  -> u32 { RUN_QUEUE.lock().find_pid(current_pid()).map(|t| t.uid).unwrap_or(0) }
pub fn current_euid() -> u32 { euid_of(current_pid()) }
pub fn current_suid() -> u32 { RUN_QUEUE.lock().find_pid(current_pid()).map(|t| t.suid).unwrap_or(0) }
pub fn current_gid()  -> u32 { RUN_QUEUE.lock().find_pid(current_pid()).map(|t| t.gid).unwrap_or(0) }
pub fn current_egid() -> u32 { egid_of(current_pid()) }
pub fn current_sgid() -> u32 { RUN_QUEUE.lock().find_pid(current_pid()).map(|t| t.sgid).unwrap_or(0) }

/// `prctl(PR_SET_NO_NEW_PRIVS, 1)` on the calling thread (one-way).
pub fn set_no_new_privs() {
    let pid = current_pid();
    if let Some(t) = RUN_QUEUE.lock().find_pid_mut(pid) { t.no_new_privs = true; }
}

/// `prctl(PR_GET_NO_NEW_PRIVS)` of the calling thread.
pub fn no_new_privs() -> bool {
    RUN_QUEUE.lock().find_pid(current_pid()).map(|t| t.no_new_privs).unwrap_or(false)
}

/// The credential step of execve (Linux `bprm_fill_uid` + `commit_creds`):
/// a set-user-ID / set-group-ID binary makes its owner / group the effective
/// id (`None` keeps the current one), and the saved and filesystem ids then
/// follow the effective ones, setuid binary or not. Called past execve's
/// point of no return, on the only thread left in the group.
///
/// Dumpable (Linux `begin_new_exec`): an image that runs with ids its
/// invoker does not hold (`secure`, i.e. AT_SECURE) is not dumpable; any
/// other exec makes the process dumpable again.
pub fn exec_commit_ids(euid: Option<u32>, egid: Option<u32>, secure: bool) {
    let pid = current_pid();
    let mut rq = RUN_QUEUE.lock();
    let mut changed;
    let tgid = match rq.find_pid_mut(pid) {
        Some(t) => {
            changed = euid.is_some_and(|u| u != t.euid) || egid.is_some_and(|g| g != t.egid);
            if let Some(u) = euid { t.euid = u; }
            if let Some(g) = egid { t.egid = g; }
            t.suid = t.euid;
            t.exec_id = EXEC_IDS.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            caps::on_exec(t, euid.is_some() || egid.is_some());
            // The credentials are decided: a tracer is judged by them from here on.
            t.exec_guard = false;
            t.sgid = t.egid;
            t.fsuid = t.euid;
            t.fsgid = t.egid;
            if t.mm_userns.id() != t.userns.id() { t.mm_userns = t.userns.clone(); }
            fsctx::publish(t);
            t.tgid
        }
        None => return,
    };
    let dumpable = !secure;
    for_each_thread_mut(&mut rq, tgid, |t| { if t.dumpable != dumpable { changed = true; } t.dumpable = dumpable; });
    if changed { cred::bump_gen(); }
    drop(rq);
    helper::note_exec(tgid);
}

/// See `Task::exec_id`.
static EXEC_IDS: AtomicU32 = AtomicU32::new(0);

/// Run `f` on every live task of thread group `tgid` (RUN_QUEUE held).
fn for_each_thread_mut(rq: &mut runqueue::RunQueue, tgid: Pid, mut f: impl FnMut(&mut task::Task)) {
    for i in rq.thread_slots(tgid) {
        if let Some(t) = rq.get_mut(i) { if t.tgid == tgid { f(t); } }
    }
}

/// The ids whose change makes a process non-dumpable (Linux `commit_creds`):
/// effective and filesystem uid/gid.
fn dump_ids(t: &task::Task) -> [u32; 4] { [t.euid, t.egid, t.fsuid, t.fsgid] }

/// Tail of every set*id change on the calling task (`before` = its
/// `dump_ids` before the change): Linux `commit_creds` drops dumpable for
/// the whole process, and the thread's parent-death signal, when an effective
/// or filesystem id moved.
pub(crate) fn commit_id_change(rq: &mut runqueue::RunQueue, pid: Pid, before: [u32; 4]) {
    let (tgid, after) = match rq.find_pid(pid) { Some(t) => { fsctx::publish(t); (t.tgid, dump_ids(t)) }, None => return };
    if after != before {
        for_each_thread_mut(rq, tgid, |t| t.dumpable = false);
        if let Some(t) = rq.find_pid_mut(pid) { t.pdeath_signal = 0; }
    }
    cred::bump_gen();
}

/// `prctl(PR_GET_DUMPABLE)` of the calling process.
pub fn dumpable() -> bool {
    RUN_QUEUE.lock().find_pid(current_pid()).map(|t| t.dumpable).unwrap_or(true)
}

/// `prctl(PR_SET_DUMPABLE, v)` on the calling process (every thread).
pub fn set_dumpable(v: bool) {
    let mut rq = RUN_QUEUE.lock();
    let tgid = match rq.find_pid(current_pid()) { Some(t) => t.tgid, None => return };
    for_each_thread_mut(&mut rq, tgid, |t| t.dumpable = v);
    cred::bump_gen();
}

/// May `t` change uids (`gid == false`, CAP_SETUID) or gids (CAP_SETGID)
/// freely? Initial namespace: euid 0 (as before). In a user namespace the
/// capability held there decides; targets are limited to mapped ids by the
/// syscall layer (`ns::arg_id`, which translates to kernel ids), so privilege never reaches unmapped ids.
pub(crate) fn setid_priv(t: &task::Task, gid: bool) -> bool {
    t.caps[0] >> (if gid { 6 } else { 7 }) & 1 != 0
}

/// setresuid(2) semantics. Each argument u32::MAX (-1) means "leave unchanged".
/// A privileged caller (euid==0 on entry) may set each id to any value; an
/// unprivileged caller may set each id only to one of its current real,
/// effective or saved uid. All-or-nothing: any EPERM leaves every id intact.
/// The filesystem uid follows the effective one. Returns false (⇒ EPERM) on
/// violation.
pub fn set_current_resuid(ruid: u32, euid: u32, suid: u32) -> bool {
    let pid = current_pid();
    let mut rq = RUN_QUEUE.lock();
    let before = match rq.find_pid_mut(pid) {
        Some(t) => {
            let (cur_r, cur_e, cur_s) = (t.uid, t.euid, t.suid);
            let priv_ = setid_priv(t, false);
            let allowed = |v: u32| v == cur_r || v == cur_e || v == cur_s;
            if !priv_ {
                if ruid != u32::MAX && !allowed(ruid) { return false; }
                if euid != u32::MAX && !allowed(euid) { return false; }
                if suid != u32::MAX && !allowed(suid) { return false; }
            }
            let before = dump_ids(t);
            let old_uids = (t.uid, t.euid, t.suid);
            if ruid != u32::MAX { uidcount::moved(t.uid, ruid); t.uid = ruid; }
            if euid != u32::MAX { t.euid = euid; }
            if suid != u32::MAX { t.suid = suid; }
            t.fsuid = t.euid;
            caps::on_uid_change(t, old_uids);
            before
        }
        None => return false,
    };
    commit_id_change(&mut rq, pid, before);
    true
}

/// setresgid(2) semantics — mirrors [`set_current_resuid`] for the group identity.
pub fn set_current_resgid(rgid: u32, egid: u32, sgid: u32) -> bool {
    let pid = current_pid();
    let mut rq = RUN_QUEUE.lock();
    let before = match rq.find_pid_mut(pid) {
        Some(t) => {
            let (cur_r, cur_e, cur_s) = (t.gid, t.egid, t.sgid);
            let priv_ = setid_priv(t, true);
            let allowed = |v: u32| v == cur_r || v == cur_e || v == cur_s;
            if !priv_ {
                if rgid != u32::MAX && !allowed(rgid) { return false; }
                if egid != u32::MAX && !allowed(egid) { return false; }
                if sgid != u32::MAX && !allowed(sgid) { return false; }
            }
            let before = dump_ids(t);
            if rgid != u32::MAX { t.gid  = rgid; }
            if egid != u32::MAX { t.egid = egid; }
            if sgid != u32::MAX { t.sgid = sgid; }
            t.fsgid = t.egid;
            before
        }
        None => return false,
    };
    commit_id_change(&mut rq, pid, before);
    true
}

/// setuid(2) semantics: a privileged (euid==0) caller sets real, effective and
/// saved uid; an unprivileged caller may set only its effective uid, and only
/// to its current real or saved uid. Returns false (⇒ EPERM) on violation.
pub fn set_current_uid(new_uid: u32) -> bool {
    if RUN_QUEUE.lock().find_pid(current_pid()).map(|t| setid_priv(t, false)).unwrap_or(false) {
        return set_current_resuid(new_uid, new_uid, new_uid);
    }
    let pid = current_pid();
    let mut rq = RUN_QUEUE.lock();
    let before = match rq.find_pid_mut(pid) {
        Some(t) if new_uid == t.uid || new_uid == t.suid => {
            let before = dump_ids(t);
            let old_uids = (t.uid, t.euid, t.suid);
            t.euid = new_uid;
            t.fsuid = new_uid;
            caps::on_uid_change(t, old_uids);
            before
        }
        _ => return false,
    };
    commit_id_change(&mut rq, pid, before);
    true
}

/// setgid(2) semantics — mirrors [`set_current_uid`] for the group identity.
pub fn set_current_gid(new_gid: u32) -> bool {
    if RUN_QUEUE.lock().find_pid(current_pid()).map(|t| setid_priv(t, true)).unwrap_or(false) {
        return set_current_resgid(new_gid, new_gid, new_gid);
    }
    let pid = current_pid();
    let mut rq = RUN_QUEUE.lock();
    let before = match rq.find_pid_mut(pid) {
        Some(t) if new_gid == t.gid || new_gid == t.sgid => {
            let before = dump_ids(t);
            t.egid = new_gid;
            t.fsgid = new_gid;
            before
        }
        _ => return false,
    };
    commit_id_change(&mut rq, pid, before);
    true
}

/// setfsuid(2) / setfsgid(2) (`gid == true`): always answers the previous
/// filesystem id. The new one is taken when it is the caller's real,
/// effective, saved or current filesystem id, or the caller is privileged
/// (CAP_SETFSUID / CAP_SETGID ≙ euid 0); otherwise — and for -1, the query
/// form — nothing changes, as on Linux.
pub fn set_current_fsid(id: u32, gid: bool) -> u32 {
    let pid = current_pid();
    let mut rq = RUN_QUEUE.lock();
    let (old, before) = match rq.find_pid_mut(pid) {
        Some(t) => {
            let before = dump_ids(t);
            let (r, e, s, f) = if gid { (t.gid, t.egid, t.sgid, t.fsgid) }
                               else   { (t.uid, t.euid, t.suid, t.fsuid) };
            let kind = if gid { 1 } else { 0 };
            let ok_ns = ns::from_k(kind, t.userns.id(), id).is_some();
            if id != u32::MAX && ok_ns && (id == r || id == e || id == s || id == f || setid_priv(t, gid)) {
                if gid { t.fsgid = id; } else { t.fsuid = id; caps::on_fsuid_change(t, f); }
            }
            (f, before)
        }
        None => return 0,
    };
    commit_id_change(&mut rq, pid, before);
    old
}

/// Filesystem uid of `pid` — the identity file permission checks and new
/// files' owners use. Same fail-open-to-root default as `euid_of`.
pub fn fsuid_of(pid: Pid) -> u32 {
    RUN_QUEUE.lock().find_pid(pid).map(|t| t.fsuid).unwrap_or(0)
}

/// Filesystem gid of `pid` (see [`fsuid_of`]).
pub fn fsgid_of(pid: Pid) -> u32 {
    RUN_QUEUE.lock().find_pid(pid).map(|t| t.fsgid).unwrap_or(0)
}

/// Both filesystem ids of `pid` under one lock.
pub fn fsids_of(pid: Pid) -> (u32, u32) {
    RUN_QUEUE.lock().find_pid(pid).map(|t| (t.fsuid, t.fsgid)).unwrap_or((0, 0))
}

/// Everything a permission gate needs about a task's credentials, read under
/// ONE run-queue hold (was four to six separate acquisitions per path call).
#[derive(Clone, Copy)]
pub struct CredSnap {
    pub fsuid: u32, pub fsgid: u32, pub ruid: u32, pub rgid: u32, pub euid: u32,
    pub ngroups: u8, pub groups: [u32; task::NGROUPS_MAX],
    pub userns: ns::NsId, pub caps: [u64; 6],
}

/// [`CredSnap`] of `pid`; `None` for an unknown pid (the boot-time mount path).
pub fn cred_snap_of(pid: Pid) -> Option<CredSnap> {
    if fsctx::is_current(pid) { if let Some(c) = fsctx::with_current(|d| d.cred) { return Some(c); } }
    let rq = RUN_QUEUE.lock();
    rq.find_pid(pid).map(cred_of_task)
}

/// Real, effective and saved uids and gids of `pid`; `None` for an unknown pid.
pub fn res_ids_of(pid: Pid) -> Option<([u32; 3], [u32; 3])> {
    RUN_QUEUE.lock().find_pid(pid).map(|t| ([t.uid, t.euid, t.suid], [t.gid, t.egid, t.sgid]))
}

/// The [`CredSnap`] of a task (RUN_QUEUE held).
pub(crate) fn cred_of_task(t: &task::Task) -> CredSnap {
    CredSnap {
        fsuid: t.fsuid, fsgid: t.fsgid, ruid: t.uid, rgid: t.gid, euid: t.euid,
        ngroups: (t.ngroups as usize).min(task::NGROUPS_MAX) as u8,
        groups: t.groups, userns: t.userns.id(), caps: t.caps,
    }
}

/// setsid(2): make the calling process the leader of a new session and of a
/// new process group, both numbered by its process id (tgid, also when a
/// non-main thread calls it), with no controlling terminal (a terminal is
/// tied to its session id). EPERM (-1) when a process group with that id
/// already exists — the caller leads one (a shell's job, `setpgid(0, 0)`),
/// or an unreaped member of one is still waiting — as Linux refuses it:
/// the new session would otherwise share a group id with processes left
/// in the old one.
pub fn setsid() -> isize {
    let pid = current_pid();
    let mut rq = RUN_QUEUE.lock();
    let tgid = match rq.find_pid(pid) { Some(t) => t.tgid, None => return -3 };
    for i in rq.pgrp_slots(tgid) {
        if let Some(t) = rq.get(i) {
            if t.pgid == tgid && t.state != TaskState::Zombie { return -1; }
        }
    }
    if EXIT_LOG.lock().any_pending(|e| e.pgid == tgid) { return -1; }
    for i in rq.thread_slots(tgid) {
        if let Some(t) = rq.get_mut(i) {
            if t.tgid == tgid { t.sid = tgid; t.pgid = tgid; }
        }
        rq.relink(i);
    }
    tgid as isize
}

/// Soft limit of process (or thread) `pid` for `RLIMIT_*` resource `res`
/// (unlimited for an unknown pid). Takes RUN_QUEUE: not for callers that
/// hold a filesystem lock taken after it elsewhere — read it first.
pub fn rlimit_of(pid: Pid, res: usize) -> u64 {
    let rq = RUN_QUEUE.lock();
    let tgid = rq.find_pid(pid).map_or(pid, |t| t.tgid);
    rq.find_pid(tgid).map_or(task::RLIM_INFINITY, |l| l.rlimits[res][0])
}

/// Some process was given a finite RLIMIT_FSIZE (never cleared). The default is no limit.
pub static FSIZE_RLIMIT_SET: AtomicBool = AtomicBool::new(false);
/// [`rlimit_of`] for `RLIMIT_FSIZE`: no lock until some process was given such a limit.
#[inline]
pub fn fsize_limit_of(pid: Pid) -> u64 {
    if !FSIZE_RLIMIT_SET.load(Ordering::Relaxed) { return task::RLIM_INFINITY; }
    rlimit_of(pid, task::RLIMIT_FSIZE)
}

/// RLIMIT_FSIZE check of a write or size change of a regular file by `pid`
/// reaching `[pos, pos + len)`: `Ok(len')` with the length cut at the limit
/// (a write straddling it is short, as Linux's generic_write_checks), or
/// `Err(-27)` (EFBIG) when `pos` is at or past the limit — and then the
/// thread is sent SIGXFSZ first, as on Linux. `limit` is a value read
/// earlier with [`rlimit_of`] (`RLIMIT_FSIZE`).
pub fn fsize_check(pid: Pid, limit: u64, pos: u64, len: usize) -> Result<usize, isize> {
    if limit == task::RLIM_INFINITY { return Ok(len); }
    if pos >= limit {
        const SIGXFSZ: u32 = 25;
        let _ = deliver_signal(pid, SIGXFSZ, task::SigInfo::KERNEL);
        return Err(-27);
    }
    Ok(len.min((limit - pos).min(usize::MAX as u64) as usize))
}

/// Some process was given a finite RLIMIT_CPU (never cleared): until then
/// [`cpu_rlimit_check`] costs one relaxed load per return to user space.
pub static CPU_RLIMIT_SET: AtomicBool = AtomicBool::new(false);
/// `TIMER_TICKS` at this CPU's last RLIMIT_CPU check (one check per tick).
static CPU_RLIMIT_TICK: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(u64::MAX) }; MAX_CPUS];

/// RLIMIT_CPU, on the way back to user space: once the process has used
/// its soft limit of CPU seconds it gets SIGXCPU, and the soft limit moves
/// up one second (while below the hard one), so SIGXCPU repeats each
/// further second; at the hard limit, SIGKILL. Linux's
/// `check_process_timers` rules. At most once per tick per CPU.
pub fn cpu_rlimit_check() {
    if !CPU_RLIMIT_SET.load(Ordering::Relaxed) { return; }
    let id = unsafe { cpu_id() }.min(MAX_CPUS - 1);
    let now = TIMER_TICKS.load(Ordering::Relaxed);
    if CPU_RLIMIT_TICK[id].swap(now, Ordering::Relaxed) == now { return; }
    let pid = current_pid();
    let sig = {
        let mut rq = RUN_QUEUE.lock();
        let Some(tgid) = rq.find_pid(pid).map(|t| t.tgid) else { return };
        let Some([soft, hard]) = rq.find_pid(tgid).map(|l| l.rlimits[task::RLIMIT_CPU]) else { return };
        if soft == task::RLIM_INFINITY && hard == task::RLIM_INFINITY { return; }
        let mut used = rq.find_pid(tgid).map_or(0, |l| l.dead_cpu_ns);
        for i in rq.thread_slots(tgid) {
            if let Some(t) = rq.get(i) {
                if t.tgid == tgid { used = used.saturating_add(t.cpu_ns()); }
            }
        }
        let secs = used / 1_000_000_000;
        if hard != task::RLIM_INFINITY && secs >= hard {
            Some((tgid, 9u32)) // SIGKILL
        } else if soft != task::RLIM_INFINITY && secs >= soft {
            if soft < hard {
                if let Some(l) = rq.find_pid_mut(tgid) { l.rlimits[task::RLIMIT_CPU][0] = soft + 1; }
            }
            Some((tgid, 24u32)) // SIGXCPU
        } else { None }
    };
    if let Some((tgid, s)) = sig { let _ = deliver_signal_process(tgid, s, task::SigInfo::KERNEL); }
}

/// The calling process's soft limit for `RLIMIT_*` resource `res`.
pub fn current_rlimit(res: usize) -> u64 {
    let pid = current_pid();
    let rq = RUN_QUEUE.lock();
    let tgid = rq.find_pid(pid).map_or(pid, |t| t.tgid);
    rq.find_pid(tgid).map_or(task::RLIM_INFINITY, |l| l.rlimits[res][0])
}

/// Three-phase blocking on an IPC port, closing the check-then-block
/// lost-wake race:
///
///   1. `block_on_port_prepare(port)` — publish intent: mark the current
///      task Blocked-on-`port` while it is still executing.
///   2. Caller re-checks the message queue.  A sender that enqueues after
///      the caller's last (empty) look at the queue now already sees the
///      task Blocked, so its `unblock_port()` flips it back to Ready and
///      the wake cannot be lost.  If the re-check finds a message, call
///      `block_on_port_cancel()` and consume it instead of sleeping.
///   3. `block_on_port_commit()` — actually yield.  If a wake raced in
///      between, the task is already Ready and the scheduler simply
///      re-dispatches it.
///
/// Publishing Blocked while still executing is safe: syscalls run with
/// IRQs masked, and the `on_cpu` claim prevents any other CPU from
/// dispatching this task until it really enters the scheduler.
pub fn block_on_port_prepare(port: u32) {
    let pid = current_pid();
    RUN_QUEUE.lock().block_on_port(pid, port);
}

/// Undo `block_on_port_prepare` — the queue re-check found a message (or
/// the port is gone), so the task keeps running instead of sleeping.
pub fn block_on_port_cancel() {
    let pid = current_pid();
    if let Some(t) = RUN_QUEUE.lock().find_pid_mut(pid) {
        // Lane percpu: a running task is Ready (its run guard says it runs).
        t.set_state(TaskState::Ready);
        t.blocked_on    = None;
        t.poll_deadline = u64::MAX;
        t.poll_mask     = POLL_TAG_ALL; // hygiene: never leave a narrow mask behind
    }
}

/// Complete a prepared block by yielding to the scheduler.
pub fn block_on_port_commit() {
    yield_now("block_on_port");
}

// ── Global poll/epoll wait-channel (K2 event-loop blocking) ─────────────────
//
// poll/ppoll/select/epoll_wait share one wait-channel instead of per-object
// waitqueues: the workload is a few dozen tasks, so a global wake that each
// blocked poller re-probes against is cheaper than the register/deregister
// bookkeeping a per-fd model needs, and it reuses the proven three-phase
// `block_on_port` protocol verbatim. The sentinel is outside the real port-id
// range (port IDs stay below 0xFFF0_0000, see `ipc::port`), so `unblock_port` from a
// genuine IPC never touches pollers and `wake_poll` never touches IPC waiters.
pub const POLL_WAIT_CHANNEL: u32 = 0xFFFF_FF01;

// ── Targeted poll wakes (hash-bitmask filtering) ────────────────────────────
//
// `wake_poll` is a system-wide herd: every task parked on the single
// `POLL_WAIT_CHANNEL` is made Ready and re-probes its whole interest set. To
// wake only the pollers that care about the object that just changed, each
// parked poller records a `poll_mask: u64` — the OR of a one-bit hash tag per
// interest it holds — and each producer wakes with the SAME tag for the object
// it changed; `unblock_port_tagged` skips any task whose `poll_mask & tag == 0`.
//
// SAFETY RULE, because a lost wake is a hang: `POLL_TAG_ALL` (all ones) is the
// broadcast. Every producer that is not converted, and every consumer interest
// that cannot be hashed, MUST fall back to `POLL_TAG_ALL` — never to a narrower
// value. A broadcast wake (`tag == POLL_TAG_ALL`) reaches every non-zero mask,
// and a broadcast mask (`poll_mask == POLL_TAG_ALL`) is reached by every wake,
// so a forgotten site degrades to today's herd, never to a missed wake.
pub const POLL_TAG_ALL: u64 = u64::MAX;

/// The mask of a park that waits only for its deadline or a signal (nanosleep,
/// sigsuspend, sigtimedwait): no object tag reaches it, only the broadcast
/// (`POLL_TAG_ALL`, which every signal delivery issues) and the deadline tick.
/// Such parks used to register `POLL_TAG_ALL` themselves, so every targeted
/// wake in the system (each socket write, eventfd, epoll_ctl) woke every
/// sleeping thread to re-check its clock: ~55 wakes/s for one `sleep 60` on
/// the idle greeter, the same for init's getty-loop sleep.
pub const POLL_MASK_TIMED_ONLY: u64 = 0;

/// Poll-object classes. The class disambiguates index spaces that would
/// otherwise collide (pipe ring 3 vs eventfd slot 3) before hashing.
pub mod poll_class {
    pub const PIPE:    u32 = 1;
    pub const PTY:     u32 = 2;
    pub const EVENTFD: u32 = 3;
    pub const TIMERFD: u32 = 4;
    pub const UNIX:    u32 = 5;
    pub const INET:    u32 = 6;
    pub const CONSOLE: u32 = 7;
    pub const DEVVT:   u32 = 8;
    pub const DRM:     u32 = 9;
    pub const EVDEV:   u32 = 10;
    /// A parent parked in wait4/waitid, indexed by its tgid.
    pub const WAIT:    u32 = 11;
    /// inotify fds: nothing produces their events, so nothing wakes this tag.
    pub const INOTIFY: u32 = 12;
    /// An epoll instance itself, indexed by its slot: what `epoll_ctl` wakes.
    pub const EPOLL:   u32 = 13;
    /// A connected AF_UNIX end became readable (data or fds queued for it),
    /// indexed `conn * 2 + side` (side 0 = end A, 1 = end B).
    pub const UNIX_RD: u32 = 14;
    /// A connected AF_UNIX end gained write space (its peer drained), same
    /// index. Data edges wake only these, so a reader parked for POLLIN is
    /// not woken by its peer draining what it sent, nor by its own sends.
    pub const UNIX_WR: u32 = 15;
    /// A pidfd's process exited, indexed by its tgid (see `exit`).
    pub const PIDFD:   u32 = 16;
    /// A `/dev/netctl` open's event queue became readable, indexed by its
    /// VFS open id (servers/net/src/netctl).
    pub const NETCTL:  u32 = 17;
    /// GPU fence / syncobj waiters (DRM_IOCTL_SYNCOBJ_*WAIT, the backends'
    /// `wait_fences`, v3d BO waits): one object, index 0 — see
    /// `POLL_TAG_SYNCOBJ`.
    pub const SYNCOBJ: u32 = 18;
    /// FUSE: index 0 = pollers of FUSE files (NOTIFY_POLL wakes them), index 1 = FUSE's own request/POLL-reply traffic.
    pub const FUSE: u32 = 31;
    /// A signalfd, indexed by the polling thread group. No producer wakes it
    /// by tag: every signal post (`deliver_signal*`, `try_deliver_signal*`)
    /// issues a BROADCAST poll wake, which reaches every non-zero mask, so a
    /// narrow tag loses nothing — it only stops the signalfd holder (every
    /// PipeWire/SPA loop) from being woken by every other wake in the system.
    pub const SIGNALFD: u32 = 19;
    /// A TCP listener, indexed by its listener id (servers/net `listen::wake_key`,
    /// one key per listener across all its stacks). Its poll answer names the
    /// key and the net daemon wakes it whenever a queued connection becomes
    /// ready for accept(), and when the listener goes away.
    pub const LISTEN: u32 = 20;
    /// NFS client events (calls in flight, session slots, recovery): index = the event's number.
    pub const NFS: u32 = 41;
    /// A socket's state, indexed by its open file description (servers/net
    /// `sock_state_key`): what a socket with no smoltcp object yet (unbound,
    /// bound but not listening, an ICMP socket before its first send) is
    /// polled and parked under. Every change of a socket's state (bind,
    /// connect, listen, the first sendto, shutdown, close) wakes it, together
    /// with the keys the old state was polled under.
    pub const SOCKSTATE: u32 = 21;
    /// Waiters for an advisory lock (F_SETLKW, blocking flock), indexed by a
    /// hash of the lock domain (servers/vfs `lock_wake_tag`); every release
    /// of a lock record on that domain wakes it.
    pub const FLOCK:  u32 = 22;
    /// Vnodes whose readiness never changes (regular files, /dev/null, block
    /// devices, /dev/pipewire): servers/vfs `static_poll_tag`. No producer.
    pub const STATIC: u32 = 23;
    /// A pipe's WRITE end (space freed, last reader gone), indexed by ring;
    /// `PIPE` is the read end (data, EOF). Separate so a drain never wakes
    /// the reader and a write never wakes a parked writer.
    pub const PIPE_WR: u32 = 24;
    /// The raw HCI node /dev/hci0 (drivers/src/bt/hcidev): a packet queued
    /// for the reader, TX room, or the controller died.
    pub const BT: u32 = 25;
    /// A POSIX message queue (mq_open), indexed by its slot.
    pub const MQ: u32 = 27;
    /// A V4L2 capture node (kernel/src/v4l2.rs), index 0.
    pub const VIDEO: u32 = 26;
    /// A bound AF_UNIX datagram socket's inbox, indexed by its `sock_id`
    /// (servers/net `unixdg::rd_key`): a datagram was queued.
    pub const UNIX_DG: u32 = 28;
    /// Same inbox, write side (`unixdg::wr_key`): the receiver drained a
    /// datagram or went away, so a sender parked on a full inbox re-probes.
    pub const UNIX_DGW: u32 = 29;
    /// A datagram sender's own wmem budget (`unixdg::snd_key`, indexed by its
    /// ofd): a datagram it queued in some inbox was consumed or dropped.
    pub const UNIX_DGS: u32 = 30;
    /// A synthetic-fs attribute (sysfs), indexed by its inode number: `Synth::notify` (sysfs_notify) wakes it.
    pub const SYSFS: u32 = 32;
    /// A module-served character device with keyed polls (`kapi_chrdev_wake`), indexed by the VFS open id.
    pub const CHRDEV: u32 = 33;
    /// A thread that waits in semop, msgsnd or msgrcv, indexed by its tid.
    pub const SYSVIPC: u32 = 34;
    /// The killer of a thread group, indexed by its tgid: a member has left its system call (`killunwind`).
    pub const GROUP_EXIT: u32 = 35;
    /// A seccomp listener descriptor, indexed by the listener's id.
    pub const SECCOMP: u32 = 36;
    /// A thread that waits for a listener's answer, or for a descriptor it passes to one, indexed by its tid.
    pub const SECCOMP_THREAD: u32 = 37;
    /// The kernel log (/dev/kmsg, /proc/kmsg, syslog(2)), index 0: a line was finished while somebody waited.
    pub const KMSG: u32 = 39;
    /// A context of Linux AIO, indexed by its number: an event came, or the context is gone.
    pub const AIO: u32 = 40;
    /// An io_uring, indexed by its number: a completion came.
    pub const URING: u32 = 42;
    /// A worker of a process ([`crate::spawn_io_worker`]), indexed by the pool's number and its place there: there is work.
    pub const IO_WORKER: u32 = 43;
}

/// Bumped by every producer whose object's poll tag itself changes (a
/// socket's state moving from "unbound" to "has a smoltcp socket": its key
/// becomes another one), before it wakes the old tag's keys. A poller that
/// probed tags, then parked, re-checks this after publishing Blocked: a
/// change in between means its mask may name only the old keys, whose wake
/// it already missed, so it re-probes instead of parking (the poll/select and
/// blocking-I/O paths; epoll's listener ring covers the same window).
static POLL_RETAG_GEN: AtomicU64 = AtomicU64::new(0);

/// See `POLL_RETAG_GEN`. Call with no lock held that a poll path takes, after
/// the new state is published and before waking the old keys.
pub fn poll_retag() { POLL_RETAG_GEN.fetch_add(1, Ordering::SeqCst); }

/// See `POLL_RETAG_GEN`.
pub fn poll_retag_gen() -> u64 { POLL_RETAG_GEN.load(Ordering::SeqCst) }

/// The tag every syncobj / GPU-fence waiter parks with and every fence
/// retirement, GPU completion interrupt and syncobj install/signal wakes. One
/// tag for all of them: a waiter re-probes its own fences, and the point is
/// only that a GPU completion stops waking the ~600 unrelated pollers.
pub const POLL_TAG_SYNCOBJ: u64 = poll_tag(poll_class::SYNCOBJ, 0);
/// The exact key of `POLL_TAG_SYNCOBJ` (same bit). GPU completion wakes are
/// keyed (`try_wake_poll_exclusive_key`): syncobj waiters park with the bare
/// bit (no fingerprints, so never refined — always reached), while a poller
/// that merely shares the bit through its own keyed or foreign interests is
/// skipped. The bit-only version woke ~14 tasks per GPU interrupt on the
/// laptop during video, nearly all of them bloom collisions (lane deskbusy2).
pub const POLL_KEY_SYNCOBJ: u64 = poll_key(poll_class::SYNCOBJ, 0);

/// Console input that is not an evdev event: the kernel's synthetic-input
/// ring (a cursor-position reply, the tail of a multi-byte key). Its pushers
/// wake its key (`POLL_KEY_CONSOLE_IN`); a blocking console-stdin read parks on it together with the
/// keyboard node's evdev key (see the kernel's `console_read_park`).
pub const POLL_TAG_CONSOLE_IN: u64 = poll_tag(poll_class::CONSOLE, 0);
/// The exact key of `POLL_TAG_CONSOLE_IN` (same bit). `PENDING_INPUT` pushes
/// wake it keyed and every console-input park names it as a key, so the
/// console readers' bits are refined: a pipe / AF_UNIX / eventfd key that
/// merely shares the bloom bit no longer wakes an idle `login` prompt (lane
/// gettywake: ~450 stray wakes/s per getty on the laptop, from the pipe and
/// unix-socket reads of pop-launcher and the WebExtensions process).
pub const POLL_KEY_CONSOLE_IN: u64 = poll_key(poll_class::CONSOLE, 0);

/// The active VT changed (or a switch handshake ended): what `VT_WAITACTIVE`
/// parks on and what a `/dev/tty0`-style DevVt probe answers. Woken by
/// servers/tty `vt` on every switch completion, abandoned or acknowledged
/// handshake, and deferred switch request.
pub const POLL_TAG_VT_SWITCH: u64 = poll_tag(poll_class::DEVVT, 0);

/// Hash a `(class, index)` object identity into a single-bit tag. A collision
/// only makes an extra poller wake (harmless — it re-probes and re-parks); it
/// can never suppress a needed wake. splitmix64 finalizer for good bit spread
/// across the 64 buckets; `const fn` so IRQ/tick producers can call it.
#[inline]
pub const fn poll_tag(class: u32, index: u32) -> u64 {
    poll_key_bit(poll_key(class, index))
}

/// The exact identity of a poll object `(class, index)`: the full 64-bit
/// splitmix64 finalizer whose low 6 bits pick `poll_tag`'s bit. Carried by
/// keyed wakes (`wake_poll_key`) and keyed probe answers (`PollTag::keys`) so a
/// parked poller whose bloom mask happens to share the bit, but which never
/// named the object, is not woken. See `PollSet`.
#[inline]
pub const fn poll_key(class: u32, index: u32) -> u64 {
    let mut x = ((class as u64) << 32) | (index as u64);
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    x ^= x >> 33;
    x
}

/// The bloom bit of a `poll_key` (== `poll_tag` of the same object).
#[inline]
pub const fn poll_key_bit(key: u64) -> u64 { 1u64 << (key & 63) }

/// The fingerprint a parked task stores per keyed interest: 16 bits
/// independent of the bloom bit. A fingerprint collision only adds a wake
/// (odds `nfp / 65536` per refined candidate).
#[inline]
pub const fn poll_key_fp(key: u64) -> u16 { (key >> 32) as u16 }

// ── Exact keys on top of the bloom mask ─────────────────────────────────────
//
// WHY. A 64-bit bloom mask saturates: a tokio reactor watching N AF_UNIX
// sockets registers EPOLLIN|EPOLLOUT, i.e. three tags per socket (state, RD,
// WR). busd with ~40 clients sets ~55 of 64 bits, so ~85 % of every AF_UNIX
// send/recv anywhere in the system woke it to re-probe ~40 interests and park
// again. On the laptop, YouTube in Firefox (whose processes talk over AF_UNIX
// all the time) made busd, cosmic-panel, cosmic-session and
// cosmic-settings-daemon burn ~125 % of a CPU this way; /proc/wakestat showed
// 8-14 tasks woken per AF_UNIX send/recv that should wake at most one.
//
// HOW. Producers of the hottest objects (connected AF_UNIX data edges, pipes,
// eventfds) wake with the object's full `poll_key` (`wake_poll_key`); the probes
// of those objects answer with the same keys (`PollTag::keys`); a poller that
// parks with a `PollSet` records, besides the bloom mask, which bits are
// explained ONLY by keyed interests (`poll_kbits`) and the fingerprints of those
// keys. A keyed wake whose bit is in `poll_kbits` is delivered only on a
// fingerprint match.
//
// SAFETY (a lost wake is a hang): a bit is put in `kbits` only if EVERY
// interest that contributed it did so with a key; any untagged / bit-only
// contribution, overflow of `POLL_FP_MAX`, `widen_poll_masks`, or a legacy
// `block_on_poll_prepare_masked` park leaves the bit unrefined. Bit-only wakes
// (`wake_poll_tagged`) ignore the refinement entirely. So a keyed wake can only
// be filtered for a task none of whose interests names that object — provided
// a producer's key and the probe's key for the same object come from the same
// `poll_key(class, index)`, which is why the servers derive both from one
// helper per object kind.

/// data[33] of a VFS_POLL / NET_POLL reply whose data[34] key count and
/// data[40..64] keys are valid (see the kernel's `reply_poll_tag`).
pub const POLL_REPLY_KEYS: u8 = 0x4b;

/// data[33] of a VFS_POLL / NET_POLL reply (instead of `POLL_REPLY_KEYS`) whose
/// object is never the target of a keyed wake — see `PollTag::foreign`.
pub const POLL_REPLY_FOREIGN: u8 = 0x4c;

/// Write `keys` (<= 3) into a poll reply message's data (see `POLL_REPLY_KEYS`).
pub fn poll_reply_put_keys(data: &mut [u8], keys: &[u64]) {
    let n = keys.len().min(3);
    data[33] = POLL_REPLY_KEYS;
    data[34] = n as u8;
    for (i, k) in keys[..n].iter().enumerate() {
        data[40 + i * 8..48 + i * 8].copy_from_slice(&k.to_le_bytes());
    }
}

/// Fingerprints a parked task can hold; beyond this, keyed bits stay unrefined.
/// A connected AF_UNIX interest takes three (state, RD, WR), so 512 covers a
/// reactor with ~170 sockets; busd on the desktop holds ~45 (135 keys), which
/// overflowed the first cut's 128 and left it unrefined. 1 KiB per task.
pub const POLL_FP_MAX: usize = 512;

/// Fingerprints (the first ones, index-aligned) that also keep the full
/// 64-bit key. A 16-bit fingerprint alone lets a key sharing the bloom bit
/// and the fingerprint wake a parked task falsely (lane wakecatch); narrow
/// parks fit here, wide ones past this index stay fingerprint-only.
pub const POLL_FK_MAX: usize = 16;

/// Does `key` match one of the parked interests `fps` (full keys `fks` for
/// the first `POLL_FK_MAX`)? A hit beyond the full-key range is accepted on
/// the fingerprint (only ever an extra wake).
#[inline]
pub fn fp_has_key(fps: &[u16], fks: &[u64; POLL_FK_MAX], key: u64) -> bool {
    let fp = poll_key_fp(key);
    for (i, &f) in fps.iter().enumerate() {
        if f == fp && (i >= POLL_FK_MAX || fks[i] == key) { return true; }
    }
    false
}

/// The targeted-wake answer of one probe: the bloom `bits` it contributes and,
/// optionally, up to three exact object keys explaining (some of) those bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PollTag {
    pub bits: u64,
    pub n:    u8,
    pub keys: [u64; 3],
    /// The instance (the kernel's `EpollInstance::id`) when this answer is a nested epoll instance's (its `bits`
    /// then OR its interests' bits, keyless): the park collector expands it
    /// into the inner interests' own tags instead (see the kernel's
    /// `epoll_collect`). 0 = not an epoll fd. `keys[0]` is then, with `n` 0,
    /// no key but a number made of the tags of its interests: a source whose
    /// key changes without an epoll_ctl (connect() of a socket) changes the
    /// answer, although its bits may be in `bits` already.
    pub nested: u64,
    /// The object's readiness is never published by a keyed wake
    /// (`wake_poll_key`): only bit-only wakes (`wake_poll_tagged`, the
    /// timerfd/deadline tick, broadcasts) reach it. Its bits then need no
    /// key to be refined — see `PollSet::add`. Set only by probes that know
    /// their object's class (timerfd, signalfd, pty, pidfd, inotify, device
    /// servers, AF_UNIX listeners, an epoll instance's own tag).
    pub foreign: bool,
}

impl PollTag {
    /// Broadcast: no per-object identity.
    pub const ALL: PollTag = PollTag { bits: POLL_TAG_ALL, n: 0, keys: [0; 3], nested: 0, foreign: false };
    /// Contributes nothing (a dead registration).
    pub const NONE: PollTag = PollTag { bits: 0, n: 0, keys: [0; 3], nested: 0, foreign: false };
    /// Bloom bits only (no keys).
    pub const fn bits(bits: u64) -> PollTag { PollTag { bits, n: 0, keys: [0; 3], nested: 0, foreign: false } }
    /// Bloom bits of an object no keyed wake ever targets (see `foreign`).
    pub const fn foreign(bits: u64) -> PollTag { PollTag { bits, n: 0, keys: [0; 3], nested: 0, foreign: true } }
    /// Exact keys; `bits` is their bloom bits OR any extra unkeyed `bits`.
    pub fn keyed(keys: &[u64], extra_bits: u64) -> PollTag {
        let mut t = PollTag::bits(extra_bits);
        for &k in keys.iter().take(3) {
            t.keys[t.n as usize] = k;
            t.n += 1;
            t.bits |= poll_key_bit(k);
        }
        t
    }
}

/// An interest set being collected for a park: the bloom mask, the bits that
/// some interest contributed WITHOUT a key (never refined), and the keyed
/// interests' fingerprints. Lives on the parking thread's kernel stack.
pub struct PollSet {
    mask:    u64,
    unkeyed: u64,
    nfp:     usize,
    fps:     [u16; POLL_FP_MAX],
    fks:     [u64; POLL_FK_MAX],
    /// Interests added with / without keys (diagnostics, `gdwake::note_park`).
    n_keyed:   u16,
    n_unkeyed: u16,
    /// EPOLLEXCLUSIVE (lane epollabi): exact keys of exclusive registrations
    /// (`add_excl`), and the keys every other interest carried (`veto`): a
    /// key is wake-one for the park only if no non-exclusive interest names
    /// it. `xoff`: an interest this set cannot see into (broadcast, nested,
    /// a full veto list) was added, so nothing is exclusive.
    xkeys: [u64; POLL_XKEYS],
    nx:    u8,
    veto:  [u64; POLL_VETO],
    nv:    u8,
    xoff:  bool,
}

/// Exclusive keys one park holds (`Task::poll_xkeys`); more are not exclusive.
pub const POLL_XKEYS: usize = 4;
/// Non-exclusive keys a `PollSet` remembers to veto exclusive ones.
const POLL_VETO: usize = 32;

impl PollSet {
    pub const fn new() -> PollSet {
        PollSet { mask: 0, unkeyed: 0, nfp: 0, fps: [0; POLL_FP_MAX], fks: [0; POLL_FK_MAX], n_keyed: 0, n_unkeyed: 0,
                  xkeys: [0; POLL_XKEYS], nx: 0, veto: [0; POLL_VETO], nv: 0, xoff: false }
    }
    /// Add one interest's probe answer.
    pub fn add(&mut self, t: &PollTag) {
        if !self.xoff {
            if t.bits == POLL_TAG_ALL || t.nested != 0 { self.xoff = true; }
            for &k in &t.keys[..(t.n as usize).min(3)] {
                if self.veto[..self.nv as usize].contains(&k) { continue; }
                if (self.nv as usize) < POLL_VETO { self.veto[self.nv as usize] = k; self.nv += 1; }
                else { self.xoff = true; }
            }
        }
        self.add_inner(t);
    }
    /// Add an EPOLLEXCLUSIVE registration's answer: `add`, except that its
    /// exact keys become wake-one for this park (`exclusive_keys`).
    pub fn add_excl(&mut self, t: &PollTag) {
        if t.bits == POLL_TAG_ALL || t.nested != 0 { self.add(t); return; }
        for &k in &t.keys[..(t.n as usize).min(3)] {
            if t.bits & poll_key_bit(k) == 0 || self.xkeys[..self.nx as usize].contains(&k) { continue; }
            if (self.nx as usize) < POLL_XKEYS { self.xkeys[self.nx as usize] = k; self.nx += 1; }
        }
        self.add_inner(t);
    }
    /// The keys whose wake this parker may sit out once another exclusive
    /// parker took it (`RunQueue::unblock_port_tagged_inner`).
    pub fn exclusive_keys(&self) -> ([u64; POLL_XKEYS], u8) {
        let mut out = [0u64; POLL_XKEYS];
        let mut n = 0u8;
        if self.xoff { return (out, 0); }
        for &k in &self.xkeys[..self.nx as usize] {
            if self.veto[..self.nv as usize].contains(&k) { continue; }
            out[n as usize] = k;
            n += 1;
        }
        (out, n)
    }
    fn add_inner(&mut self, t: &PollTag) {
        if t.foreign && t.n == 0 && t.nested == 0 && t.bits != POLL_TAG_ALL {
            self.add_foreign_bits(t.bits);
            return;
        }
        self.mask |= t.bits;
        let mut keyed = 0u64;
        for &k in &t.keys[..(t.n as usize).min(3)] {
            let b = poll_key_bit(k);
            if t.bits & b == 0 { continue; } // inconsistent answer: ignore the key
            if self.nfp < POLL_FP_MAX {
                self.fps[self.nfp] = poll_key_fp(k);
                if self.nfp < POLL_FK_MAX { self.fks[self.nfp] = k; }
                self.nfp += 1;
                keyed |= b;
            }
        }
        self.unkeyed |= t.bits & !keyed;
        if keyed != 0 { self.n_keyed = self.n_keyed.saturating_add(1); }
        if t.bits & !keyed != 0 { self.n_unkeyed = self.n_unkeyed.saturating_add(1); }
    }
    /// Add bloom bits with no key (an epoll instance's own tag, a nested set).
    /// An object only ever woken by its exact key (`wake_poll_key`) and no
    /// probe answer carries (an epoll instance's own key): its bit plus its
    /// fingerprint, unkeyed only when the fingerprint table is full.
    pub fn add_key(&mut self, k: u64) {
        let b = poll_key_bit(k);
        if self.nfp >= POLL_FP_MAX { self.add_bits(b); return; }
        if !fp_has_key(&self.fps[..self.nfp], &self.fks, k) {
            self.fps[self.nfp] = poll_key_fp(k);
            if self.nfp < POLL_FK_MAX { self.fks[self.nfp] = k; }
            self.nfp += 1;
        }
        self.mask |= b;
        self.n_keyed = self.n_keyed.saturating_add(1);
    }
    pub fn add_bits(&mut self, bits: u64) {
        if bits == POLL_TAG_ALL { self.xoff = true; }
        self.mask |= bits;
        self.unkeyed |= bits;
        self.n_unkeyed = self.n_unkeyed.saturating_add(1);
    }
    /// Add the bits of an object no keyed wake targets (`PollTag::foreign`):
    /// they join the mask but not `unkeyed`, so a KEYED wake that lands on one
    /// of them is still filtered by fingerprint. Sound because keyed wakes are
    /// only ever issued for pipes, eventfds and connected AF_UNIX data edges,
    /// whose probes always carry their keys — a foreign object can only be
    /// signalled by a bit-only wake, and those ignore the refinement. Before
    /// lane deskbusy2 every such bit poisoned refinement: a typical iced/tokio
    /// thread (an eventfd + its epoll's own tag + a timerfd) had 2 unkeyed bits
    /// of ~3, so ~3 % of all AF_UNIX/pipe/eventfd wakes in the system woke it.
    pub fn add_foreign_bits(&mut self, bits: u64) {
        if bits == POLL_TAG_ALL { self.add_bits(bits); return; }
        self.mask |= bits;
        self.n_unkeyed = self.n_unkeyed.saturating_add(1);
    }
    /// `(keyed interests, unkeyed interests)` added so far.
    pub fn counts(&self) -> (u16, u16) { (self.n_keyed, self.n_unkeyed) }
    pub fn mask(&self) -> u64 { self.mask }
    /// The bits only keyed interests explain (see `Task::poll_kbits`).
    pub fn kbits(&self) -> u64 { self.mask & !self.unkeyed }
    pub fn fps(&self) -> &[u16] { &self.fps[..self.nfp] }
    pub fn fks(&self) -> &[u64] { &self.fks[..self.nfp.min(POLL_FK_MAX)] }
}

/// Phase 1: publish Blocked-on-poll intent while still executing. No deadline
/// (an infinite / edge-only waiter). A timed waiter uses
/// `block_on_poll_prepare_until` instead so its deadline rides the SAME
/// RUN_QUEUE hold — no extra lock on the block path, and the deadline lives in
/// the task, not a clobber-prone global.
pub fn block_on_poll_prepare() { block_on_poll_prepare_until(u64::MAX) }

/// Phase 1 for a timed waiter: publish Blocked-on-poll AND the absolute
/// `monotonic_ns()` wake deadline atomically (one RUN_QUEUE hold), then fold the deadline into
/// the global `NEXT_POLL_DEADLINE` hint (lock-free) so the tick's fast path can
/// skip the run-queue scan while nothing is due. The task field is the
/// authority; the hint is only an optimisation the tick recomputes exactly.
///
/// This variant registers a `POLL_TAG_ALL` (broadcast) mask, so it is woken by
/// any wake_poll. Generic timed parks that are not epoll/poll/select interest
/// sets (wait4, the net daemon's 100 Hz cadence, nanosleep, drm retire waits)
/// use it as-is. The real poll/epoll/select park sites use
/// `block_on_poll_prepare_masked` to register a narrow mask.
pub fn block_on_poll_prepare_until(deadline: u64) {
    block_on_poll_prepare_masked(deadline, POLL_TAG_ALL)
}

/// Phase 1 with an explicit interest-set `mask` (see `poll_tag`). Written in
/// the SAME RUN_QUEUE critical section that publishes Blocked + `blocked_on ==
/// POLL_WAIT_CHANNEL`, and read only under that lock with both still true, so a
/// stale mask is unreachable rather than defended against: every state
/// transition out of Blocked clears `blocked_on`, and the next park rewrites
/// the mask.
pub fn block_on_poll_prepare_masked(deadline: u64, mask: u64) {
    let pid = current_pid();
    RUN_QUEUE.lock().block_on_port_until(pid, POLL_WAIT_CHANNEL, deadline, mask);
    if deadline != u64::MAX {
        register_poll_deadline(deadline);
    }
}
/// `block_on_poll_prepare_masked` until the CLOCK_REALTIME instant `rt_ns`:
/// the task is registered as a wall-clock waiter (`Task::rt_wait`), so a
/// clock step re-translates its deadline (`realtime_waiters_clock_was_set`).
/// The waiter calls [`realtime_wait_done`] once its park is over.
pub fn block_on_poll_prepare_realtime(rt_ns: u64, mask: u64) {
    prepare_until(wait_realtime(rt_ns), mask);
}

/// The same until the CLOCK_TAI instant `ns`, which also moves with the seconds between TAI and UTC.
pub fn block_on_poll_prepare_tai(ns: u64, mask: u64) {
    prepare_until(ns.min(WAIT_TAI - 1) | WAIT_TAI, mask);
}

/// The same until the CLOCK_BOOTTIME instant `ns`, which a sleep of the machine
/// brings nearer.
pub fn block_on_poll_prepare_boottime(ns: u64, mask: u64) {
    prepare_until(ns.min(!WAIT_BOOTTIME) | WAIT_BOOTTIME, mask);
}

fn prepare_until(at: u64, mask: u64) {
    let pid = current_pid();
    let deadline = wait_to_monotonic_ns(at).max(1);
    {
        let mut rq = RUN_QUEUE.lock();
        rq.block_on_port_until(pid, POLL_WAIT_CHANNEL, deadline, mask);
        if let Some(t) = rq.find_pid_mut(pid) { t.rt_wait = at; }
    }
    register_poll_deadline(deadline);
}

/// The calling task is no longer waiting for a wall-clock or boot-time instant.
pub fn realtime_wait_done() {
    let pid = current_pid();
    if let Some(t) = RUN_QUEUE.lock().find_pid_mut(pid) { t.rt_wait = 0; }
}

/// The wall clock was stepped (`clock_settime`/`settimeofday`) or the machine
/// was asleep: move every parked wall-clock and boot-time waiter's deadline to its instant's new monotonic
/// reading, and arm the earliest. A waiter whose instant has now passed is
/// released by the deadline service; one whose instant moved later simply
/// stays parked longer (Linux re-programs absolute CLOCK_REALTIME hrtimers
/// the same way in `clock_was_set`).
pub fn realtime_waiters_clock_was_set() {
    let min = RUN_QUEUE.lock().retarget_rt_waiters(wait_to_monotonic_ns);
    if min != u64::MAX {
        NEXT_POLL_DEADLINE.fetch_min(min, Ordering::Relaxed);
        register_poll_deadline(min);
    }
}

/// Phase 1 with a collected `PollSet` (bloom mask plus exact keys). A set
/// with no bits at all parks broadcast, like `block_on_poll_prepare_masked`'s
/// callers do with a zero mask, so it is never immune to every wake.
pub fn block_on_poll_prepare_set(deadline: u64, set: &PollSet) {
    let pid = current_pid();
    if gdwake::enabled() {
        let (k, u) = set.counts();
        gdwake::note_park(pid, current_tgid(), set.mask(), set.kbits(), k, u);
    }
    if set.mask() == 0 {
        RUN_QUEUE.lock().block_on_port_until(pid, POLL_WAIT_CHANNEL, deadline, POLL_TAG_ALL);
    } else {
        let (xk, nx) = set.exclusive_keys();
        RUN_QUEUE.lock().block_on_port_until_keyed(pid, POLL_WAIT_CHANNEL, deadline,
            set.mask(), set.kbits(), set.fps(), set.fks(), &xk[..nx as usize]);
    }
    if deadline != u64::MAX {
        register_poll_deadline(deadline);
    }
}
/// Phase 1 for ONE object's probe answer (a blocked read/write on that fd):
/// `block_on_poll_prepare_set` with a one-interest set, without the
/// `PollSet`'s fingerprint array on the stack. A keyed or foreign answer
/// refines its bit exactly as poll() on the same fd would, so a keyed wake of
/// an unrelated object whose key shares the bit (an AF_UNIX/pipe round trip
/// elsewhere) no longer wakes the parked reader. A broadcast / empty /
/// nested answer parks unrefined, like `block_on_poll_prepare_masked`.
pub fn block_on_poll_prepare_tag(deadline: u64, t: &PollTag) {
    if t.bits == 0 || t.bits == POLL_TAG_ALL || t.nested != 0 || !(t.foreign || t.n > 0) {
        block_on_poll_prepare_masked(deadline, if t.bits == 0 { POLL_TAG_ALL } else { t.bits });
        return;
    }
    let mut fps = [0u16; 3];
    let mut fks = [0u64; 3];
    let mut nfp = 0;
    let mut keyed = 0u64;
    for &k in &t.keys[..(t.n as usize).min(3)] {
        let b = poll_key_bit(k);
        if t.bits & b == 0 { continue; }
        fps[nfp] = poll_key_fp(k);
        fks[nfp] = k;
        nfp += 1;
        keyed |= b;
    }
    // Same rule as `PollSet::add`: a foreign keyless answer refines all its
    // bits; otherwise only the bits its keys explain.
    let kbits = if t.foreign && t.n == 0 { t.bits } else { keyed };
    let pid = current_pid();
    if kbits == 0 {
        RUN_QUEUE.lock().block_on_port_until(pid, POLL_WAIT_CHANNEL, deadline, t.bits);
    } else {
        RUN_QUEUE.lock().block_on_port_until_keyed(pid, POLL_WAIT_CHANNEL, deadline,
            t.bits, kbits, &fps[..nfp], &fks[..nfp], &[]);
    }
    if deadline != u64::MAX {
        register_poll_deadline(deadline);
    }
}
/// Undo a prepared poll-block (the re-probe found readiness or a signal).
pub fn block_on_poll_cancel() {
    let pid = current_pid();
    let mut rq = RUN_QUEUE.lock();
    if let Some(t) = rq.find_pid_mut(pid) {
        // Lane percpu: a running task is Ready (its run guard says it runs).
        t.set_state(TaskState::Ready);
        t.blocked_on    = None;
        t.poll_deadline = u64::MAX;
        t.poll_mask     = POLL_TAG_ALL; // hygiene: never leave a narrow mask behind
        // Lane percpu4: the Ready transition (this one, or a waker's that
        // beat the cancel) handed the ring to the slot mailbox; a cancelled
        // park reads no mailbox, so put the wakes back into the ring, where
        // the next park or take finds them (same hold: no waker in between).
        if t.slot != slot::NO_SLOT {
            if let Some((id, r)) = slot::listen_mail_take(t.slot as usize) {
                if t.listen.on && id == t.listen.id {
                    for &k in r.keys() { t.listen.ring.push_key(k); }
                    t.listen.ring.push_tags(r.tags);
                    t.listen.ring.flags |= r.flags;
                }
            }
        }
    }
}
/// Phase 3: yield; woken by `wake_poll`, a signal, or the deadline tick.
pub fn block_on_poll_commit()  { block_on_port_commit() }

// ── epoll ready list: poll-wake listeners (lane epollready) ─────────────────
//
// WHY. A woken epoll_wait used to re-probe EVERY interest (a VFS_POLL or
// NET_POLL round trip each) and, finding nothing, re-probe them all again
// between prepare and commit before parking: ~2N probes per wake. On the
// laptop desktop during video that was the bulk of busd/cosmic-comp/panel
// system time (cosmic-comp 613 µs per epoll_pwait over ~41 interests).
//
// HOW. A thread in epoll_wait (and, between calls, a thread whose last
// epoll_wait left a valid snapshot) is a LISTENER: the wake scans record
// every poll wake that matches its interest filter — the same bloom mask /
// keyed-bit / fingerprint filter a parked poller uses — in a small per-task
// ring (`WakeRing`), whether the thread is parked, running, or blocked
// elsewhere. epoll_wait then re-probes only the interests the recorded wakes
// can concern (exact keys, or the bits of bit-only wakes); an empty ring after
// a real sleep (a wake path that does not record: signals, stop/continue)
// means "reason unknown" and re-probes everything.
//
// THE INVARIANT (a lost wake is a hang): from `poll_listen_begin` until
// `poll_listen_end` (or until a non-listener poll park replaces the filter
// — `block_on_port_until_keyed` ends listening), every `wake_poll*`,
// deadline-tick timerfd expiry and deferred wake whose filter matches is in
// the ring, or the ring's `tags` carries its bits (key overflow). Readers
// take the ring under RUN_QUEUE and `poll_listen_park` parks only if the
// ring is empty in the SAME hold, so a wake can never fall between "looked"
// and "slept".
//
// The filter covers the interests the thread has probed. One added after
// that (epoll_ctl) is covered by the next pass's diff of the interest list
// (EPOLL_CTL_GEN is bumped before the ADD's `widen_poll_masks`, and a parking
// listener re-checks it after parking); `widen_poll_masks` widens a PARKED
// listener's park mask only, never the filter itself (see
// `RunQueue::widen_port_masks` for why).

/// Exact keys a `WakeRing` holds before folding further keys into its bits.
pub const WAKE_RING_KEYS: usize = 8;
/// `WakeRing::flags`: the task's own poll deadline woke it.
pub const WAKE_DEADLINE: u8 = 1;

/// The wakes a listener has received since it last looked.
#[derive(Clone, Copy)]
pub struct WakeRing {
    pub keys:  [u64; WAKE_RING_KEYS],
    pub n:     u8,
    /// OR of bit-only wake tags (and of overflowed keys' bits), already
    /// narrowed to the listener's mask. `POLL_TAG_ALL` = everything.
    pub tags:  u64,
    pub flags: u8,
}

/// Copy up to `POLL_XKEYS` exclusive keys into a park/listener slot.
#[inline]
pub(crate) fn put_xkeys(dst: &mut [u64; POLL_XKEYS], n: &mut u8, src: &[u64]) {
    let m = src.len().min(POLL_XKEYS);
    dst[..m].copy_from_slice(&src[..m]);
    *n = m as u8;
}

impl WakeRing {
    pub const EMPTY: WakeRing = WakeRing { keys: [0; WAKE_RING_KEYS], n: 0, tags: 0, flags: 0 };
    pub fn is_empty(&self) -> bool { self.n == 0 && self.tags == 0 && self.flags == 0 }
    pub fn keys(&self) -> &[u64] { &self.keys[..self.n as usize] }
    pub fn push_key(&mut self, k: u64) {
        if self.keys().contains(&k) { return; }
        if (self.n as usize) < WAKE_RING_KEYS { self.keys[self.n as usize] = k; self.n += 1; }
        else { self.tags |= poll_key_bit(k); }
    }
    pub fn push_tags(&mut self, t: u64) { self.tags |= t; }
}

/// Per-task listener state (`Task::listen`). The filter is `mask` / `kbits`
/// plus `Task::poll_fps[..nfp]` (shared with the park filter: a listener's
/// park installs exactly this filter, and any other keyed poll park ends the
/// listener before it overwrites `poll_fps`). `RunQueue::ls_mask` mirrors
/// `mask` for the scans' prefilter.
#[derive(Clone, Copy)]
pub struct PollListen {
    pub on:    bool,
    /// Bumped by every `poll_listen_begin`: a snapshot taken under another id
    /// (or after `poll_listen_end`) is stale.
    pub id:    u32,
    pub mask:  u64,
    pub kbits: u64,
    pub nfp:   u16,
    pub ring:  WakeRing,
    /// EPOLLEXCLUSIVE keys of the filter (see `PollSet::exclusive_keys`):
    /// copied into the park by `listen_park`.
    pub xkeys: [u64; POLL_XKEYS],
    pub nx:    u8,
    /// Set by `listen_park` (lane percpu4): the current Blocked state is a
    /// listener park, whose wake hands the ring to the slot mailbox. Any
    /// other park (nanosleep, futex, a non-listener poll park) leaves the
    /// ring where it is: nothing would read the mailbox after it.
    pub parked: bool,
}

impl PollListen {
    pub const OFF: PollListen = PollListen { on: false, id: 0, mask: 0, kbits: 0, nfp: 0, ring: WakeRing::EMPTY,
                                             xkeys: [0; POLL_XKEYS], nx: 0, parked: false };
}

/// What `poll_listen_park` did.
pub enum ListenPark {
    /// Wakes were waiting: not parked; here they are (the ring is now empty).
    Taken(WakeRing),
    /// Parked (Blocked on the poll channel): commit or cancel as usual.
    Parked,
    /// Not listening (any more) under that id: the caller must fall back.
    Off,
}

/// Start listening with `set`'s filter (`None` = everything: used while the
/// first probe pass of a call has no filter yet). Clears the ring. Returns the
/// new listener id.
pub fn poll_listen_begin(set: Option<&PollSet>) -> u32 {
    let pid = current_pid();
    let mut rq = RUN_QUEUE.lock();
    match set {
        Some(s) => { let (xk, nx) = s.exclusive_keys();
                     rq.listen_begin(pid, s.mask(), s.kbits(), s.fps(), s.fks(), &xk[..nx as usize]) }
        None    => rq.listen_begin(pid, POLL_TAG_ALL, 0, &[], &[], &[]),
    }
}

/// Bumped by every poll-channel wake scan (tagged, keyed, timerfd expiry;
/// not mask widening, see `widen_port_masks`), always under RUN_QUEUE. A poll() reads it (lock-free)
/// before its first pass; `poll_listen_begin_since` compares it under the
/// lock, so a wake that ran between the pass and the listener install is
/// always seen as a moved epoch (the waker changed the state before it took
/// RUN_QUEUE, the pass either saw that state or read the epoch before the
/// bump).
static POLL_WAKE_EPOCH: AtomicU64 = AtomicU64::new(0);
pub(crate) fn bump_poll_wake_epoch() { POLL_WAKE_EPOCH.fetch_add(1, Ordering::SeqCst); }
/// See `POLL_WAKE_EPOCH`.
pub fn poll_wake_epoch() -> u64 { POLL_WAKE_EPOCH.load(Ordering::SeqCst) }

/// `poll_listen_begin(Some(set))` that also says whether any poll-channel
/// wake ran since `epoch` was read (one RUN_QUEUE hold). `(id, false)`: none
/// did, so a pass that probed after reading `epoch` and computed `set` saw
/// every state a wake could have announced, and the listener covers the rest.
pub fn poll_listen_begin_since(set: &PollSet, epoch: u64) -> (u32, bool) {
    let pid = current_pid();
    let mut rq = RUN_QUEUE.lock();
    let moved = POLL_WAKE_EPOCH.load(Ordering::SeqCst) != epoch;
    let (xk, nx) = set.exclusive_keys();
    (rq.listen_begin(pid, set.mask(), set.kbits(), set.fps(), set.fks(), &xk[..nx as usize]), moved)
}

/// Replace the listener's filter with `set`'s (same id) and take the ring.
/// `None` when not listening under `id`.
pub fn poll_listen_update(id: u32, set: &PollSet) -> Option<WakeRing> {
    let pid = current_pid();
    let (xk, nx) = set.exclusive_keys();
    RUN_QUEUE.lock().listen_update(pid, id, set.mask(), set.kbits(), set.fps(), set.fks(), &xk[..nx as usize])
}

/// Take the ring (`None` when not listening under `id`).
pub fn poll_listen_take(id: u32) -> Option<WakeRing> {
    let pid = current_pid();
    RUN_QUEUE.lock().listen_take(pid, id)
}

/// After a `ListenPark::Parked` park was committed or cancelled: the wakes
/// the listener had received when it was made Ready, read from the task's
/// slot mailbox without RUN_QUEUE (lane percpu4; this was a
/// `poll_listen_take` hold, ~9.5k/s during video playback). Empty when the
/// mailbox holds nothing for listener `id` (the wake recorded no reason, or
/// came from a path that does not hand the ring over): the caller then
/// re-probes everything, which `poll_listen_update` revalidates. Wakes that
/// arrive after the hand-over stay in the ring for the next park's hold.
pub fn poll_listen_woken(id: u32) -> WakeRing {
    let fl = ksync::irq_save();
    let cpu = unsafe { cpu_id() };
    let i = if cpu < MAX_CPUS { CURRENT_SLOT[cpu].load(Ordering::Relaxed) } else { usize::MAX };
    let r = if i < runqueue::MAX_TASKS { slot::listen_mail_take(i) } else { None };
    ksync::irq_restore(fl);
    match r { Some((mid, ring)) if mid == id => ring, _ => WakeRing::EMPTY }
}

/// Park on the poll channel with the listener's filter, unless wakes are
/// already waiting (then take them instead) — one RUN_QUEUE hold.
pub fn poll_listen_park(id: u32, deadline: u64) -> ListenPark {
    let pid = current_pid();
    let r = RUN_QUEUE.lock().listen_park(pid, id, deadline);
    if matches!(r, ListenPark::Parked) && deadline != u64::MAX {
        register_poll_deadline(deadline);
    }
    r
}

/// Stop listening (the snapshot it served is gone or stale).
pub fn poll_listen_end() {
    let pid = current_pid();
    RUN_QUEUE.lock().listen_end(pid);
}

/// Entry of an epoll_wait: take the thread's epoll snapshot (`Task::ep_cache`)
/// and, when listening, its id and ring — one RUN_QUEUE hold.
pub fn poll_listen_enter() -> (Option<alloc::boxed::Box<dyn core::any::Any + Send>>, Option<(u32, WakeRing)>) {
    let pid = current_pid();
    let c = ep_cache_swap_current(None);
    let mut rq = RUN_QUEUE.lock();
    let l = match rq.find_pid_mut(pid) {
        Some(t) if t.listen.on => {
            let r = t.listen.ring;
            t.listen.ring = WakeRing::EMPTY;
            Some((t.listen.id, r))
        }
        _ => None,
    };
    (c, l)
}

/// The running task's epoll snapshot, swapped without RUN_QUEUE (lane
/// percpu2): it lives in the task's `SchedSlot` and only the task itself
/// touches it (see `SchedSlot::ep_cache`). With no current slot (cannot
/// happen in task context) `c` is handed back.
fn ep_cache_swap_current(c: Option<alloc::boxed::Box<dyn core::any::Any + Send>>)
    -> Option<alloc::boxed::Box<dyn core::any::Any + Send>> {
    let fl = ksync::irq_save();
    let cpu = unsafe { cpu_id() };
    let i = if cpu < MAX_CPUS { CURRENT_SLOT[cpu].load(Ordering::Relaxed) } else { usize::MAX };
    let r = if i < runqueue::MAX_TASKS { slot::ep_cache_swap(i, c) } else { c };
    ksync::irq_restore(fl);
    r
}

/// The running task's scheduler slot and that slot's generation (bumped
/// each time the slot is freed): the owner tag an epoll wait snapshot
/// carries, so one that turns up in another thread's slot is caught
/// (lane piepollsrc). `(usize::MAX, 0)` without a current slot.
pub fn current_slot_tag() -> (usize, u32) {
    with_current_slot(|s| s.gen.load(Ordering::Relaxed)).map_or((usize::MAX, 0), |g| {
        let fl = ksync::irq_save();
        let cpu = unsafe { cpu_id() };
        let i = if cpu < MAX_CPUS { CURRENT_SLOT[cpu].load(Ordering::Relaxed) } else { usize::MAX };
        ksync::irq_restore(fl);
        (i, g)
    })
}

/// Store the thread's epoll snapshot back (see `poll_listen_enter`).
pub fn poll_listen_store(c: Option<alloc::boxed::Box<dyn core::any::Any + Send>>) {
    drop(ep_cache_swap_current(c)); // freed with IRQs enabled again
}

/// Park the thread's epoll snapshot in its slot for the duration of a sleep:
/// a thread killed while blocked is reaped without unwinding its kernel
/// stack, so a snapshot held only in a local would leak (lane leakres); the
/// reap moves it into the Task box (`slot::on_remove`), which frees it.
pub fn ep_cache_put(c: alloc::boxed::Box<dyn core::any::Any + Send>) {
    drop(ep_cache_swap_current(Some(c)));
}

/// Take back what `ep_cache_put` stored.
pub fn ep_cache_get() -> Option<alloc::boxed::Box<dyn core::any::Any + Send>> {
    ep_cache_swap_current(None)
}

/// Something a call has registered elsewhere and must give back: `undo(a, b)` runs when this is dropped. In the thread's
/// scheduler slot ([`task_kept_swap`]) that happens also when the thread is killed in the call and never returns. `undo`
/// runs where dead tasks are freed: it does not sleep and takes no scheduler lock (wake with `request_poll_wake_key`).
pub struct TaskKept { undo: fn(u64, u64), a: u64, b: u64 }
impl TaskKept {
    pub fn new(undo: fn(u64, u64), a: u64, b: u64) -> TaskKept { TaskKept { undo, a, b } }
    /// It has been given back.
    pub fn forget(self) { core::mem::forget(self) }
}
impl Drop for TaskKept { fn drop(&mut self) { (self.undo)(self.a, self.b) } }
/// The running thread's note about the open it is in: an address on its stack, 0 when there is none. Takes no lock.
pub fn open_note() -> usize { with_current_slot(|s| s.open_note.load(Ordering::Relaxed)).unwrap_or(0) }
/// Another note; the one before comes back, to be put there again. (A thread that is killed takes its note with it.)
pub fn open_note_swap(p: usize) -> usize { with_current_slot(|s| s.open_note.swap(p, Ordering::Relaxed)).unwrap_or(0) }
/// Put `k` into the running thread's scheduler slot; what was there comes back. Takes no lock.
pub fn task_kept_swap(k: Option<TaskKept>) -> Option<TaskKept> {
    let fl = ksync::irq_save();
    let cpu = unsafe { cpu_id() };
    let i = if cpu < MAX_CPUS { CURRENT_SLOT[cpu].load(Ordering::Relaxed) } else { usize::MAX };
    let r = if i < runqueue::MAX_TASKS { slot::kept_swap(i, k) } else { if let Some(k) = k { k.forget(); } None };
    ksync::irq_restore(fl);
    r
}

/// Wake every task blocked on the poll wait-channel. Callers (edge publishers
/// in net/vfs, the deadline tick, signal delivery) MUST hold no server lock —
/// this takes RUN_QUEUE. Task context only (blocking lock); IRQ context uses
/// `try_wake_poll`.
#[track_caller]
pub fn wake_poll() { wake_poll_tagged(POLL_TAG_ALL); }

/// Wake every poll-channel waiter whose `poll_mask` intersects `tag`. A
/// producer passes the `poll_tag(class, index)` of the object it changed; an
/// unconvertible producer passes `POLL_TAG_ALL` (== `wake_poll`). Same lock /
/// context contract as `wake_poll`.
#[track_caller]
pub fn wake_poll_tagged(tag: u64) {
    let woken = {
        let mut rq = RUN_QUEUE.lock();
        gdwake::set_site(core::panic::Location::caller());
        rq.defer_flush = true;
        let w = rq.unblock_port_tagged(POLL_WAIT_CHANNEL, tag);
        rq.defer_flush = false;
        if w == 1 { sync_flush(&mut rq); } else if w > 1 { rq.flush_woken(); }
        (w, wakestat::LAST_ALLMASK.load(Ordering::Relaxed))
    };
    let (woken, allmask) = woken;
    wakestat::note(core::panic::Location::caller(), tag != POLL_TAG_ALL, woken, allmask as usize);
    if idlestat::enabled() {
        idlestat::note_wake(core::panic::Location::caller(), tag == POLL_TAG_ALL, woken);
    }
    if woken == 1 { wake_up_an_idle_cpu_sync(); } else if woken > 1 { wake_up_an_idle_cpu(); }
}

/// Keyed `wake_poll_tagged`: wake the pollers whose interest set names the
/// object `key` (`poll_key(class, index)`), skipping those whose bloom mask only
/// collides with its bit (see `PollSet`). Same lock / context contract.
#[track_caller]
pub fn wake_poll_key(key: u64) {
    prof::stamp(13);
    let woken = {
        let mut rq = RUN_QUEUE.lock();
        prof::stamp(14);
        gdwake::set_site(core::panic::Location::caller());
        rq.defer_flush = true;
        let w = rq.unblock_port_keyed(POLL_WAIT_CHANNEL, key);
        rq.defer_flush = false;
        prof::ctr(if w == 0 { 9 } else if w == 1 { 10 } else { 11 });
        if w == 1 { sync_flush(&mut rq); } else if w > 1 { rq.flush_woken(); }
        prof::stamp(15);
        (w, wakestat::LAST_ALLMASK.load(Ordering::Relaxed))
    };
    let (woken, allmask) = woken;
    wakestat::note(core::panic::Location::caller(), true, woken, allmask as usize);
    prof::stamp(20);
    if idlestat::enabled() {
        idlestat::note_wake(core::panic::Location::caller(), false, woken);
    }
    if woken == 1 { wake_up_an_idle_cpu_sync(); } else if woken > 1 { wake_up_an_idle_cpu(); }
    prof::stamp(16);
}

/// Wake the pollers of `key` right now when RUN_QUEUE is free (bounded
/// try-lock), and only fall back to the tick-paid `request_poll_wake_key` when
/// it is contended. For wake sites that run with no lock held but must not
/// block: a waiter must see its event at once, not at the next 100 Hz tick.
#[track_caller]
pub fn wake_poll_key_soon(key: u64) {
    if !try_wake_poll_key(key) { request_poll_wake_key(key); }
}

/// Non-blocking `wake_poll_key` for IRQ / tick context; false = RUN_QUEUE was
/// contended (the caller defers with `request_poll_wake_tagged(poll_key_bit)`).
#[track_caller]
pub fn try_wake_poll_key(key: u64) -> bool {
    match RUN_QUEUE.try_lock_spin(TICK_LOCK_WAIT_NS) {
        Some(mut rq) => {
            lockwatch::note_wake_try(true);
            gdwake::set_site(core::panic::Location::caller());
            let woken = rq.unblock_port_keyed(POLL_WAIT_CHANNEL, key);
            let allmask = wakestat::LAST_ALLMASK.load(Ordering::Relaxed);
            drop(rq);
            wakestat::note(core::panic::Location::caller(), true, woken, allmask as usize);
            if woken > 0 { wake_up_an_idle_cpu(); }
            true
        }
        None => { lockwatch::note_wake_try(false); false }
    }
}

/// OR `add` into the interest mask of every task parked on the poll channel
/// whose mask intersects `match_tag`, without waking it. `sys_epoll_ctl` uses
/// it when it (re-)arms an interest that is not ready: the instance's parked
/// waiters (tag `poll_tag(EPOLL, slot)`) computed their masks without the new
/// fd, and must be reachable by that fd's own later wake. Widening a mask can
/// only add wakes, never lose one. Task context (takes RUN_QUEUE).
pub fn widen_poll_masks(match_key: u64, add: u64) {
    if add == 0 { return; }
    RUN_QUEUE.lock().widen_port_masks(POLL_WAIT_CHANNEL, match_key, add);
}

/// A `wake_poll` that has been asked for but not yet paid for, as an OR of the
/// tags requested since the last service. `0` = nothing pending. See
/// `request_poll_wake`.
static POLL_WAKE_PENDING: AtomicU64 = AtomicU64::new(0);

/// Ask for a poll-channel wake to happen "soon" (within one 100 Hz tick)
/// instead of right now, and COALESCE every such request in that window into
/// a single wake.
///
/// `wake_poll` is a system-wide thundering herd, and a deliberately blunt one:
/// there is exactly one `POLL_WAIT_CHANNEL`, so it takes RUN_QUEUE, linear-
/// scans all `MAX_TASKS` slots and makes EVERY parked poller in the system
/// Ready at `min_vruntime` (so the herd also preempts the caller), and each
/// woken poller then re-probes its whole interest set through the global
/// `FD_TABLES` / `PIPE_RINGS` locks. Paying that once per `write(2)` is
/// affordable for a few large writes and ruinous for thousands of tiny ones.
///
/// Callers that publish a readiness *level* change (a pipe going empty ->
/// readable, or full -> writable) must still use `wake_poll`: a poller parked
/// with that level false has no other way to learn it flipped. Callers that
/// only advanced an object's edge `seq` without changing its level use this
/// instead. That case is not merely an optimisation — an `EPOLLET` interest
/// whose `last_seq` already equals the object's `seq` can be parked with data
/// still queued, and only a later `seq` change makes it fire again — so the
/// request must never be dropped, merely deferred. `service_deferred_poll_wake`
/// on the poll-deadline tick pays it, bounding the delay at one tick (~10 ms)
/// while collapsing an unbounded burst of writes into <= 100 herds per second.
pub fn request_poll_wake() { request_poll_wake_tagged(POLL_TAG_ALL); }

/// `request_poll_wake` carrying the tag of the object whose edge `seq` moved.
/// `fetch_or` merges every deferred request in the window into one tag mask, so
/// a request landing while a wake is already in flight is merged rather than
/// stranded.
pub fn request_poll_wake_tagged(tag: u64) {
    POLL_WAKE_PENDING.fetch_or(tag, Ordering::Release);
}

/// Deferred keyed wakes (lane deskbusy2): `request_poll_wake_key` parks the
/// exact key here so the tick pays it as a keyed wake. A bit-only deferral of
/// a keyed object woke every poller sharing its bloom bit — with RUN_QUEUE
/// contended, IRQ-context try-wakes (eventfd sync files, the net daemon kick,
/// GPU completions) deferred so often that the deferred-wake service was the
/// top source of spurious wakes on the laptop (~2 600/s during video).
///
/// 256, not the first cut's 32 (lane gettywake): every pipe read that does not
/// free a full pipe defers its key here, so a process cycling through more
/// than 32 pipes in one tick overflowed the table, and the overflow went out
/// as one bit-only wake per tick over nearly all 64 bits, waking every narrow
/// parker in the system (the console getties among them) ~100 times a second.
/// The service pays the keys in batches under one RUN_QUEUE hold each.
const DEFERRED_KEYS: usize = 256;
/// Keys paid per RUN_QUEUE hold by `service_deferred_poll_wake`.
const DEFERRED_BATCH: usize = 32;
static DEFERRED_KEY: [AtomicU64; DEFERRED_KEYS] = [const { AtomicU64::new(0) }; DEFERRED_KEYS];

/// (non-zero deferred key slots, pending bit-only poll wake mask), for /proc/pollfds.
pub fn deferred_wake_state() -> (usize, u64) {
    let n = DEFERRED_KEY.iter().filter(|k| k.load(Ordering::Relaxed) != 0).count();
    (n, POLL_WAKE_PENDING.load(Ordering::Relaxed))
}

/// `request_poll_wake_tagged(poll_key_bit(key))`, kept exact when there is
/// room (a full table falls back to the bit, which over-wakes, never loses).
pub fn request_poll_wake_key(key: u64) {
    // 0 marks a free slot: a (vanishingly unlikely) zero key goes by bit.
    if key == 0 { request_poll_wake_tagged(poll_key_bit(0)); return; }
    let k = key;
    let start = (k >> 6) as usize % DEFERRED_KEYS;
    for j in 0..DEFERRED_KEYS {
        let slot = &DEFERRED_KEY[(start + j) % DEFERRED_KEYS];
        match slot.compare_exchange(0, k, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return,
            Err(cur) if cur == k => return, // already pending
            Err(_) => {}
        }
    }
    request_poll_wake_tagged(poll_key_bit(k));
}

/// Pay any outstanding `request_poll_wake`. Tick / IRQ context only: this uses
/// `try_wake_poll`, which honors the tick hook's try-lock-only contract.
///
/// The swap happens BEFORE the wake, never after: a request published while
/// the wake is already in flight would otherwise be cleared by a store that
/// ran after it, and that request's `seq` bump would be stranded until some
/// unrelated edge happened along. Taking the flag first means such a request
/// re-arms the flag and is paid by the next tick. A contended `try_wake_poll`
/// re-arms it too, so contention costs <= 10 ms and never a lost edge.
pub fn service_deferred_poll_wake() {
    // Keyed deferrals, up to DEFERRED_BATCH per RUN_QUEUE hold. A slot is
    // swapped empty only under the hold that pays it, so a contended lock
    // leaves the remaining keys in place for the next tick: nothing is lost.
    let mut next = 0usize;
    'outer: while next < DEFERRED_KEYS {
        // Skip empty slots without taking the lock.
        while next < DEFERRED_KEYS && DEFERRED_KEY[next].load(Ordering::Relaxed) == 0 { next += 1; }
        if next >= DEFERRED_KEYS { break; }
        let mut rq = match RUN_QUEUE.try_lock_spin(TICK_LOCK_WAIT_NS) {
            Some(rq) => rq,
            None => { lockwatch::note_wake_try(false); break 'outer; }
        };
        lockwatch::note_wake_try(true);
        gdwake::set_site(core::panic::Location::caller());
        let (mut woken, mut allmask, mut paid) = (0usize, 0usize, 0usize);
        while next < DEFERRED_KEYS && paid < DEFERRED_BATCH {
            let slot = &DEFERRED_KEY[next];
            next += 1;
            if slot.load(Ordering::Relaxed) == 0 { continue; }
            let k = slot.swap(0, Ordering::AcqRel);
            if k == 0 { continue; }
            woken += rq.unblock_port_keyed(POLL_WAIT_CHANNEL, k);
            allmask += wakestat::LAST_ALLMASK.load(Ordering::Relaxed) as usize;
            paid += 1;
        }
        drop(rq);
        wakestat::note(core::panic::Location::caller(), true, woken, allmask);
        if woken > 0 { wake_up_an_idle_cpu(); }
    }
    let tag = POLL_WAKE_PENDING.swap(0, Ordering::AcqRel);
    if tag == 0 { return; }
    let ok = try_wake_poll_tagged(tag);
    lockwatch::note_tick_try(lockwatch::L_RUN_QUEUE, ok);
    if !ok {
        // Contended try_lock: re-arm (OR back) so the next tick pays it.
        POLL_WAKE_PENDING.fetch_or(tag, Ordering::Release);
    }
}

/// Non-blocking `wake_poll` for IRQ / tick context: honors the tick hook's
/// no-indefinite-wait contract (bounded `try_lock_spin`). Returns false (wake
/// deferred) if RUN_QUEUE stays held on another CPU past the bound; the next
/// tick retries.
#[track_caller]
pub fn try_wake_poll() -> bool { try_wake_poll_tagged(POLL_TAG_ALL) }

/// How long an IRQ-context poll wake may wait for `RUN_QUEUE` before deferring
/// to the next tick. Holds are sub-microsecond; 50 µs covers all but host
/// vCPU preemption of the holder, and is bounded, so no deadlock-freedom is
/// lost (see `lockwatch::TrackedMutex::try_lock_spin`).
const TICK_LOCK_WAIT_NS: u64 = 50_000;

/// Non-blocking `wake_poll_tagged` for IRQ / tick context.
#[track_caller]
pub fn try_wake_poll_tagged(tag: u64) -> bool {
    match RUN_QUEUE.try_lock_spin(TICK_LOCK_WAIT_NS) {
        Some(mut rq) => {
            lockwatch::note_wake_try(true);
            gdwake::set_site(core::panic::Location::caller());
            let woken = rq.unblock_port_tagged(POLL_WAIT_CHANNEL, tag);
            let allmask = wakestat::LAST_ALLMASK.load(Ordering::Relaxed);
            drop(rq);
            wakestat::note(core::panic::Location::caller(), tag != POLL_TAG_ALL, woken, allmask as usize);
            if idlestat::enabled() {
                idlestat::note_wake(core::panic::Location::caller(), tag == POLL_TAG_ALL, woken);
            }
            if woken > 0 { wake_up_an_idle_cpu(); }
            true
        }
        None => { lockwatch::note_wake_try(false); false }
    }
}

/// Non-blocking EXCLUSIVE tagged wake: like `try_wake_poll_tagged`, but a
/// task parked with the broadcast mask (`POLL_TAG_ALL`) is NOT woken — only
/// tasks whose own mask names `tag`.
///
/// WHEN THIS IS SOUND (and it is not, in general — see the safety rule above
/// `POLL_TAG_ALL`). A broadcast-mask park means "my interest set holds
/// something I could not name, wake me for anything", and that is only a
/// promise worth keeping for tags whose producer might be what that unnamed
/// thing waits on. `POLL_TAG_SYNCOBJ` is not such a tag: the only parks that
/// wait on syncobj / GPU-fence state are the syncobj WAIT ioctls,
/// `wait_fences` and the v3d BO wait, and they all park with exactly
/// `POLL_TAG_SYNCOBJ`; nothing pollable has its readiness published by a
/// syncobj wake (a sync file is an eventfd signalled with its own EVENTFD tag,
/// DRM events use the open's DRM tag). Without this, every GPU submit and
/// retirement still woke every broadcast-mask poller in the system.
///
/// A contended RUN_QUEUE returns false; the caller defers with
/// `request_poll_wake_tagged` (which is paid non-exclusively: harmless).
#[track_caller]
pub fn try_wake_poll_exclusive(tag: u64) -> bool {
    match RUN_QUEUE.try_lock_spin(TICK_LOCK_WAIT_NS) {
        Some(mut rq) => {
            lockwatch::note_wake_try(true);
            gdwake::set_site(core::panic::Location::caller());
            let woken = rq.unblock_port_exclusive(POLL_WAIT_CHANNEL, tag);
            drop(rq);
            wakestat::note(core::panic::Location::caller(), true, woken, 0);
            if woken > 0 { wake_up_an_idle_cpu(); }
            true
        }
        None => { lockwatch::note_wake_try(false); false }
    }
}

/// `try_wake_poll_exclusive` as a keyed wake (`POLL_KEY_SYNCOBJ`): also skips
/// tasks whose bit is explained only by other objects' keys or foreign tags.
#[track_caller]
pub fn try_wake_poll_exclusive_key(key: u64) -> bool {
    match RUN_QUEUE.try_lock_spin(TICK_LOCK_WAIT_NS) {
        Some(mut rq) => {
            lockwatch::note_wake_try(true);
            gdwake::set_site(core::panic::Location::caller());
            let woken = rq.unblock_port_exclusive_keyed(POLL_WAIT_CHANNEL, key);
            drop(rq);
            wakestat::note(core::panic::Location::caller(), true, woken, 0);
            if woken > 0 { wake_up_an_idle_cpu(); }
            true
        }
        None => { lockwatch::note_wake_try(false); false }
    }
}

/// Poll-deadline tick service (IRQ/tick context): wake every poll-channel
/// waiter whose per-task deadline is due, or whose interest mask names a
/// timerfd that expired on this pass (`timerfd_tags`),
/// then republish `NEXT_POLL_DEADLINE` to the EXACT earliest remaining deadline.
///
/// This replaces the old wake-then-`store(u64::MAX)` reset. That reset raced
/// `register_poll_deadline`'s lock-free `fetch_min`: a deadline published in the
/// window between the wake and the store was wiped to `u64::MAX`, stranding the
/// waiter (nanosleep / finite epoll_wait have no edge source) until an unrelated
/// deadline coincidentally fired the tick — seconds late, or forever (M7). The
/// per-task deadline is now the authority: the wake and the exact recompute run
/// under ONE RUN_QUEUE hold, so a woken task can only re-register (again
/// lock-free, but its authoritative value is its own task field, set under this
/// same lock next time it parks) after the recompute — nothing to clobber.
///
/// `now` is a `monotonic_ns()` reading; every deadline is one too.
///
/// Bounded wait (`try_lock_spin`, ≤ `TICK_LOCK_WAIT_NS`) for the tick's
/// contract; a tick that still finds the lock held leaves the hint and retries
/// next tick (≤10 ms defer, within the timeout granularity).
pub fn service_poll_deadlines(now: u64, timerfd_tags: u64) -> bool {
    service_poll_deadlines_keyed(now, timerfd_tags, &WakeKeys::new())
}

/// The exact keys of the timerfds that expired on one deadline-tick pass
/// (see `service_poll_deadlines_keyed`). Past `WAKE_KEYS_MAX` it marks
/// itself overflowed and the pass wakes by bit, as before.
pub struct WakeKeys {
    keys: [u64; WAKE_KEYS_MAX],
    n: usize,
    overflow: bool,
    /// Keys past `WAKE_KEYS_MAX` when `spilling` (netd): heap, never in a tick.
    spill: alloc::vec::Vec<u64>,
    spilling: bool,
}
const WAKE_KEYS_MAX: usize = 16;

impl WakeKeys {
    pub const fn new() -> Self { WakeKeys { keys: [0; WAKE_KEYS_MAX], n: 0, overflow: false, spill: alloc::vec::Vec::new(), spilling: false } }
    /// A set that spills to the heap instead of overflowing into a wake by
    /// bloom bit (lane bitsonly). Only for callers that may allocate.
    pub const fn spilling() -> Self { let mut w = Self::new(); w.spilling = true; w }
    pub fn push(&mut self, k: u64) {
        if self.n < WAKE_KEYS_MAX { self.keys[self.n] = k; self.n += 1; }
        else if self.spilling { self.spill.push(k); }
        else { self.overflow = true; }
    }
    /// Every pushed key beyond `exact()`'s array (spilling sets only).
    pub fn spilled(&self) -> &[u64] { &self.spill }
    /// The keys, if they are the complete set (else `None`: wake by bit).
    pub fn exact(&self) -> Option<&[u64]> {
        if self.overflow || self.n == 0 { None } else { Some(&self.keys[..self.n]) }
    }
}

/// `service_poll_deadlines` whose timerfd expiry wake is keyed: a poller whose
/// timerfd bits are explained only by keyed/foreign interests is woken only
/// if it holds one of `keys`' fingerprints (lane deskbusy2: ~270 expiries/s
/// on the laptop desktop woke every poller sharing one of their bits).
pub fn service_poll_deadlines_keyed(now: u64, timerfd_tags: u64, keys: &WakeKeys) -> bool {
    match RUN_QUEUE.try_lock_spin(TICK_LOCK_WAIT_NS) {
        Some(mut rq) => {
            lockwatch::note_tick_try(lockwatch::L_RUN_QUEUE, true);
            let (new_min, woken) =
                rq.wake_due_poll_deadlines_keyed(POLL_WAIT_CHANNEL, now, timerfd_tags, keys.exact());
            NEXT_POLL_DEADLINE.store(new_min, Ordering::Relaxed); // exact, under the lock
            drop(rq);
            if woken > 0 {
                wakestat::note(core::panic::Location::caller(), timerfd_tags != POLL_TAG_ALL, woken, 0);
            }
            if idlestat::enabled() && woken > 0 {
                idlestat::note_wake(core::panic::Location::caller(), timerfd_tags == POLL_TAG_ALL, woken);
            }
            if woken > 0 { wake_up_an_idle_cpu(); }
            true
        }
        None => { lockwatch::note_tick_try(lockwatch::L_RUN_QUEUE, false); false }
    }
}

/// Earliest absolute `monotonic_ns()` instant at which a timed poll/select/
/// epoll_wait waiter wants to be re-woken (u64::MAX = no timed waiter). This is a lock-free HINT that
/// lets `poll_deadline_tick` skip the run-queue scan while nothing is due; the
/// authoritative deadlines live in each `Task::poll_deadline`, and the tick
/// recomputes this hint exactly under RUN_QUEUE in `service_poll_deadlines`. A
/// waiter folds its deadline in via `block_on_poll_prepare_until` (or
/// `register_poll_deadline` for a timerfd publish).
pub static NEXT_POLL_DEADLINE: AtomicU64 = AtomicU64::new(u64::MAX);

/// Publish a wake deadline into the lock-free hint (monotone-minimum). Used by
/// the timerfd arm path — a timerfd is not a parked task, so it has no
/// `Task::poll_deadline`; the hint (and `vfs::earliest_timerfd_deadline`, which
/// the tick also consults) carry it. Parked timed waiters use
/// `block_on_poll_prepare_until` instead, which records the deadline in the task
/// AND folds it into this hint.
pub fn register_poll_deadline(deadline: u64) {
    NEXT_POLL_DEADLINE.fetch_min(deadline, Ordering::Relaxed);
    // Arm this CPU's one-shot timer so the deadline is serviced when it falls
    // due, not at the next 100 Hz tick edge after it (up to 10 ms late: with
    // never-early absolute deadlines, a back-to-back `poll(10 ms)` loop re-arms
    // just past a tick edge and used to overshoot by a whole tick every time).
    // Cheap and idempotent: the arch keeps the earliest armed instant per CPU
    // and only reprograms the compare value when this one is sooner.
    if deadline != u64::MAX {
        unsafe { arch_timer_arm_deadline(deadline); }
    }
}

/// The deadline service run from a CPU's one-shot timer interrupt (see
/// `timer_deadline_irq`); 0 until the kernel registers it.
static DEADLINE_HOOK: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Register the poll-deadline service for one-shot timer interrupts. `f(now)`
/// wakes every due timed waiter (same try-lock-only IRQ contract as a tick
/// hook) and returns the next pending deadline (`u64::MAX` = none).
pub fn register_deadline_hook(f: fn(u64) -> u64) {
    DEADLINE_HOOK.store(f as usize, Ordering::Release);
}

/// Called by the arch timer IRQ on ANY CPU whose one-shot deadline (armed by
/// `register_poll_deadline`) has come due. Services the due deadlines and
/// returns the next pending one so the arch can re-arm for it; `u64::MAX` when
/// nothing is pending or no hook is registered (the 100 Hz tick remains the
/// fallback either way).
pub fn timer_deadline_irq() -> u64 {
    let now = monotonic_ns();
    // High-resolution timers share the per-CPU one-shot: service them first,
    // then fold their next expiry into what the arch re-arms for.
    let next_hr = hrtimer::service(now).min(cgcpu::deadline_irq(unsafe { cpu_id() }, now));
    let hook = DEADLINE_HOOK.load(Ordering::Acquire);
    if hook == 0 { return next_hr; }
    let f: fn(u64) -> u64 = unsafe { core::mem::transmute(hook) };
    f(now).min(next_hr)
}

// ── Task census (zink-lane instrumentation, IRQ-safe, try_lock only) ────────
#[derive(Clone, Copy)]
pub struct TaskCensusRow {
    pub pid: Pid,
    pub tgid: Pid,
    /// 0 Ready, 1 Running, 2 Blocked, 3 Zombie, 4 Stopped.
    pub state: u8,
    pub blocked_on: u32,
    pub poll_deadline: u64,
    pub blocked_futex: usize,
    pub on_cpu: u8,
    /// User PC/SP from the trap frame at the top of the kernel stack (valid
    /// for a task parked inside a syscall), and the current value of the
    /// futex word it is parked on (`u64::MAX` = unreadable).
    pub urip: u64,
    pub ursp: u64,
    pub futex_val: u64,
}
impl TaskCensusRow {
    pub const fn empty() -> Self {
        Self { pid: 0, tgid: 0, state: 0, blocked_on: 0, poll_deadline: 0, blocked_futex: 0, on_cpu: 0xFF,
               urip: 0, ursp: 0, futex_val: u64::MAX }
    }
}
/// Snapshot every live (non-zombie) task. Returns `usize::MAX` when RUN_QUEUE
/// is contended (sample missed), else the number of rows written.
pub fn task_rows(out: &mut [TaskCensusRow]) -> usize {
    let rq = match RUN_QUEUE.try_lock() { Some(r) => r, None => return usize::MAX };
    let mut n = 0;
    for i in rq.live_slots() {
        if n >= out.len() { break; }
        if let Some(t) = rq.get(i) {
            if matches!(t.state, task::TaskState::Zombie) { continue; }
            out[n] = TaskCensusRow {
                pid: t.pid,
                tgid: t.tgid,
                state: match t.state {
                    // Lane percpu: Running is never stored; a running task
                    // is Ready with a run-guard claim.
                    task::TaskState::Ready => if t.on_cpu().is_some() { 1 } else { 0 },
                    task::TaskState::Running => 1,
                    task::TaskState::Blocked => 2, task::TaskState::Zombie => 3,
                    task::TaskState::Stopped => 4,
                },
                blocked_on: t.blocked_on.unwrap_or(0xFFFF_FFFF),
                poll_deadline: t.poll_deadline,
                blocked_futex: t.blocked_futex,
                on_cpu: t.on_cpu().map(|c| c as u8).unwrap_or(0xFF),
                urip: 0, ursp: 0, futex_val: u64::MAX,
            };
            // Trap frame: the syscall entry stub switches to the kernel stack
            // top and pushes [ss, rsp, rflags, cs, rip] then the GPRs, so the
            // UserFrame sits at top - ON_STACK. Only meaningful for a parked task.
            if matches!(t.state, task::TaskState::Blocked) && t.on_cpu().is_none() && t.kernel_stack != 0 {
                let top = t.kernel_stack + KERNEL_STACK_SIZE;
                let f = unsafe { &*((top - context::UserFrame::ON_STACK) as *const context::UserFrame) };
                #[cfg(target_arch = "x86_64")]
                { out[n].urip = f.rip; out[n].ursp = f.rsp; }
                #[cfg(target_arch = "aarch64")]
                { out[n].urip = f.elr_el1; out[n].ursp = f.sp_el0; }
                if t.blocked_futex != 0 {
                    if let Some(leader) = rq.find_pid(t.tgid) {
                        if let Some(as_) = leader.address_space.as_ref() {
                            if let Some(v) = AsPeek::new(as_).and_then(|a| a.u32_at(t.blocked_futex)) { out[n].futex_val = v as u64; }
                        }
                    }
                }
            }
            n += 1;
        }
    }
    n
}

/// Poor man's backtrace for every parked thread of `tgid`: scan up to `words`
/// u64s above the saved user SP and report those that land inside an
/// executable VMA of the group's address space, plus every VMA once.
/// Reads through the VMA table and the direct map; never faults. False: a lock is taken, try again later.
pub fn dump_group_stacks(tgid: Pid, words: usize) -> bool {
    let rq = match RUN_QUEUE.try_lock() { Some(r) => r, None => return false };
    let leader = match rq.find_pid(tgid) { Some(t) => t, None => return true };
    let as_ = match leader.address_space.as_ref() { Some(a) => a, None => return true };
    let Some(as_) = AsPeek::new(as_) else { return false };
    for r in as_.regions.iter().filter_map(|r| r.as_ref()) {
        mm::gap2::s("[VMAP] "); mm::gap2::h(r.start); mm::gap2::s("-"); mm::gap2::h(r.end);
        mm::gap2::kv(" prot=", r.prot as usize); mm::gap2::kv(" cap=", r.file_cap);
        mm::gap2::kv(" foff=", r.file_off as usize); mm::gap2::kv(" lazy=", r.lazy as usize);
        mm::gap2::nl();
    }
    for i in rq.thread_slots(tgid) {
        let t = match rq.get(i) { Some(t) => t, None => continue };
        if t.tgid != tgid || !matches!(t.state, task::TaskState::Blocked) || t.on_cpu().is_some() || t.kernel_stack == 0 { continue; }
        let top = t.kernel_stack + KERNEL_STACK_SIZE;
        let f = unsafe { &*((top - context::UserFrame::ON_STACK) as *const context::UserFrame) };
        #[cfg(target_arch = "x86_64")]
        let (rip, sp) = (f.rip as usize, f.rsp as usize);
        #[cfg(target_arch = "aarch64")]
        let (rip, sp) = (f.elr_el1 as usize, f.sp_el0 as usize);
        mm::gap2::s("[BT] pid="); mm::gap2::h(t.pid as usize);
        mm::gap2::kv(" rip=", rip); mm::gap2::kv(" sp=", sp); mm::gap2::s(" :");
        let mut n = 0usize;
        let mut va = sp & !7;
        while n < words {
            let Some(w) = as_.word_at(va) else { break };
            if w >= 0x1000 && as_.find(w).map(|r| r.prot & 0x4 != 0).unwrap_or(false) {
                mm::gap2::s(" "); mm::gap2::h(w);
            }
            va += 8; n += 1;
        }
        mm::gap2::nl();
    }
    true
}

/// Which tgid the `[SCSTAT]` per-syscall census follows (0 = none). Set by
/// `sys_execve` when the image path ends in `cosmic-comp`.
pub static SC_FOCUS_TGID: AtomicU32 = AtomicU32::new(0);
/// Second `[SCSTAT]` focus: the tgid whose image ends in `cosmic-greeter-login`.
pub static SC_FOCUS2_TGID: AtomicU32 = AtomicU32::new(0);

// ── Per-process executable path (/proc/self/exe) ────────────────────────────
//
// A tgid-keyed side table rather than a `Task` field, so fork/clone's raw-copy
// task layout is untouched. `sys_execve` sets it on success; a process leader's
// exit clears it; fork inherits the parent's until the child execs; unset falls
// back to "/bin/init" (correct for the boot-loaded PID1, which never execs).
//
// A map of heap paths, so memory follows the live processes and the lengths
// of their paths: until lane fdgaps it was a static array of 264-byte entries
// sized by MAX_PROCESSES (536 KiB of .bss at 2048 processes).

/// [`exec_text_set`]: the program.
pub const EXEC_PROGRAM: usize = 0;
/// [`exec_text_set`]: the ELF interpreter, held only while it loads.
pub const EXEC_INTERP: usize = 1;
/// Keep `text` in the calling thread's `Task` during its exec, in place of what was there. An exec can end at any point
/// without running the drops of its locals (another thread ends the process, or execs first); the `Task` is always freed.
pub fn exec_text_set(which: usize, text: Option<ExeText>) {
    let pid = current_pid();
    let old = RUN_QUEUE.lock().find_pid_mut(pid).map(|t| core::mem::replace(&mut t.exec_text[which], text));
    drop(old); // after the lock
}

/// The address space an exec is filling, and its reference to a file that no mapping in there holds yet.
pub struct ExecImage { pub space: Option<alloc::boxed::Box<mm::vmm::AddressSpace>>, pub file: Option<TaskKept> }
impl ExecImage { pub const NONE: ExecImage = ExecImage { space: None, file: None }; }
/// Keep `image` in the calling thread's `Task`; what was there comes back. For the parts of an exec that may wait: a thread
/// that dies there never drops its locals, and the image and the files it maps would stay for good. While the image is
/// changed it is with the exec, in a `ksync::must_finish` section, so that nobody frees one that is half changed.
pub fn exec_image_swap(mut image: ExecImage) -> ExecImage {
    let pid = current_pid();
    if let Some(t) = RUN_QUEUE.lock().find_pid_mut(pid) { core::mem::swap(&mut t.exec_image, &mut image); }
    image
}

/// [`exec_kept_swap`]: the private descriptor table with the file the exec loads.
pub const EXEC_TABLE: usize = 0;
/// [`exec_kept_swap`]: the memory file that is to be the program.
pub const EXEC_PIN: usize = 1;
/// Keep `k` in the calling thread's `Task` during its exec, as [`exec_text_set`]; what was there comes back.
pub fn exec_kept_swap(which: usize, mut k: Option<TaskKept>) -> Option<TaskKept> {
    let pid = current_pid();
    if let Some(t) = RUN_QUEUE.lock().find_pid_mut(pid) { core::mem::swap(&mut t.exec_kept[which], &mut k); }
    k
}

// Per-process facts by tgid or tid, behind a spin lock each.
use mm::hmap::ByPid;
use exepath::{ExePaths, ExeRec, EXE_PATH_MAX};
pub use exepath::{ExeMnt, ExeText, EXE_TEXT_FILES};
/// Diagnostics read this with `try_lock` from IRQ context. Path buffers are
/// built before the lock is taken and replaced or removed ones are freed
/// after it is dropped; nothing is allocated under it.
static EXE_PATHS: Mutex<ExePaths> = Mutex::new(ExePaths::new());

/// Record `tgid`'s executable path (bytes truncated to EXE_PATH_MAX). Replaces
/// any existing entry for the tgid.
pub fn set_exe_path(tgid: Pid, bytes: &[u8]) { set_exe_path_as(tgid, bytes, None, None, false) }

/// [`set_exe_path`] for the caller's exec of a program from the mount `mnt`, which is the file `id` (st_dev, st_ino). The
/// process takes over the hold on its file ([`exec_text_set`]).
pub fn set_exe_path_of(tgid: Pid, bytes: &[u8], mnt: Option<ExeMnt>, id: Option<(u64, u64)>) { set_exe_path_as(tgid, bytes, mnt, id, true) }

fn set_exe_path_as(tgid: Pid, bytes: &[u8], mnt: Option<ExeMnt>, id: Option<(u64, u64)>, exec: bool) {
    if tgid == 0 { return; }
    bump_exec_seq(tgid);
    clear_comm(tgid); // exec resets the thread name to the new image's basename
    let n = bytes.len().min(EXE_PATH_MAX);
    let mut rec = mm::hmap::Node::new(tgid, ExeRec { path: bytes[..n].into(), now: None, moved: 0, mnt, id, _text: None });
    // Last, so that nothing sleeps while only this frame has it.
    rec.val._text = if exec { RUN_QUEUE.lock().find_pid_mut(current_pid()).and_then(|t| t.exec_text[EXEC_PROGRAM].take()) } else { None };
    let old = EXE_PATHS.lock().map.insert(rec);
    drop(old);
}

/// The path the program of `tgid` has now ([`exe_path`] is the one it was run by), the mount it was run from, its
/// (st_dev, st_ino), and whether it was moved or removed since: `/proc/<pid>/exe` names it on that mount. All are of the
/// same program, whatever the process executes meanwhile.
pub fn exe_path_of(tgid: Pid, out: &mut [u8]) -> Option<(usize, Option<ExeMnt>, Option<(u64, u64)>, bool)> {
    let t = EXE_PATHS.lock();
    let e = t.map.get(tgid).filter(|_| tgid != 0)?;
    let p = e.now.as_ref().unwrap_or(&e.path);
    let n = p.len().min(out.len());
    out[..n].copy_from_slice(&p[..n]);
    Some((n, e.mnt, e.id, e.now.is_some()))
}

/// The file or directory `old` got the name `new` (`exchange`: and the other way round), or was removed (None). Programs
/// that run from there follow. Process context, no locks held. Out of memory: the old name stays.
pub fn exe_moved(old: &[u8], new: Option<&[u8]>, exchange: bool) {
    exepath::moved(&EXE_PATHS, old, new, exchange, irq_window);
}

/// Copy `tgid`'s executable path into `out`; returns its length, or None if
/// unset (caller falls back to "/bin/init").
pub fn exe_path(tgid: Pid, out: &mut [u8]) -> Option<usize> {
    let t = EXE_PATHS.lock();
    let e = t.get(tgid)?;
    let n = e.len().min(out.len());
    out[..n].copy_from_slice(&e[..n]);
    Some(n)
}

/// The last component of `tgid`'s executable path into `out` (truncated to
/// `out.len()`); its length, or None if unset. Taken from the whole stored
/// path (up to PATH_MAX), so a deep path does not lose its basename the way a
/// copy of the path's first bytes into a small buffer did.
pub fn exe_basename(tgid: Pid, out: &mut [u8]) -> Option<usize> {
    let t = EXE_PATHS.lock();
    let e = t.get(tgid)?;
    // A kernel task's "[name]" is returned whole (see `comm_of`).
    let base = if e.first() == Some(&b'[') { &e[..] }
               else { e.rsplit(|&b| b == b'/').next().unwrap_or(e) };
    let n = base.len().min(out.len());
    out[..n].copy_from_slice(&base[..n]);
    Some(n)
}

/// `exe_path` for diagnostics that must not wait (hung-task detector):
/// try-locks the table, gives up (None) when it is busy.
pub fn exe_path_try(tgid: Pid, out: &mut [u8]) -> Option<usize> {
    let t = EXE_PATHS.try_lock()?;
    let e = t.get(tgid)?;
    let n = e.len().min(out.len());
    out[..n].copy_from_slice(&e[..n]);
    Some(n)
}

/// Processes with a recorded executable path (diagnostics; 0 when busy).
pub fn exe_path_count() -> usize {
    EXE_PATHS.try_lock().map_or(0, |t| t.map.len())
}

/// A task as the hung-task detector reports it.
pub struct TaskBrief {
    pub tgid: Pid,
    /// R running/ready, S blocked, T stopped, Z zombie, ? run queue busy.
    pub state: u8,
    pub on_cpu: Option<usize>,
    pub blocked_on: Option<u32>,
    /// Sleeping locks held or queued for.
    pub klocks: u32,
}

/// Snapshot of `pid` without waiting on the run queue for long (a bounded
/// number of try-locks). None: no such task. A busy run queue yields state '?'.
pub fn task_brief(pid: Pid) -> Option<TaskBrief> {
    for _ in 0..1000 {
        if let Some(rq) = RUN_QUEUE.try_lock() {
            let t = rq.find_pid(pid)?;
            let state = match t.eff_state() {
                TaskState::Zombie => b'Z',
                TaskState::Stopped => b'T',
                TaskState::Blocked => b'S',
                TaskState::Ready | TaskState::Running => b'R',
            };
            return Some(TaskBrief { tgid: t.tgid, state, on_cpu: t.on_cpu(), blocked_on: t.blocked_on, klocks: ksync::klocks_held(t) });
        }
        core::hint::spin_loop();
    }
    Some(TaskBrief { tgid: pid, state: b'?', on_cpu: None, blocked_on: None, klocks: 0 })
}

// ── Thread names (/proc/<tid>/comm, prctl PR_SET_NAME/PR_GET_NAME) ──────────
//
// A tid-keyed side table of explicitly set names (15 bytes + length). Unset
// means "basename of the thread group's executable", the Linux default after
// exec. Cleared on exec (`set_exe_path`) and task exit.
static COMMS: Mutex<ByPid<([u8; 15], u8)>> = Mutex::new(ByPid::new());

/// Set thread `tid`'s name (truncated to 15 bytes, stops at NUL).
pub fn set_comm(tid: Pid, name: &[u8]) {
    let name = name.split(|&b| b == 0).next().unwrap_or(&[]);
    let n = name.len().min(15);
    let mut b = [0u8; 15];
    b[..n].copy_from_slice(&name[..n]);
    mm::hmap::put(&COMMS, tid, (b, n as u8));
}

pub fn clear_comm(tid: Pid) {
    COMMS.lock().remove(tid);
}

/// Test knob `mm.pagein_eio=<comm>`: every file page-in of a thread named
/// `<comm>` fails as a device read error would (guard for SIGBUS on page-in
/// I/O errors, lane/blkdead). Empty = off.
static PAGEIN_EIO: Mutex<([u8; 15], usize)> = Mutex::new(([0; 15], 0));
static PAGEIN_EIO_ON: AtomicBool = AtomicBool::new(false);

pub fn set_pagein_eio(comm: &str) {
    let n = comm.len().min(15);
    if n == 0 { return; }
    let mut g = PAGEIN_EIO.lock();
    g.0[..n].copy_from_slice(&comm.as_bytes()[..n]);
    g.1 = n;
    PAGEIN_EIO_ON.store(true, Ordering::Release);
}

/// Debug knob `sched.errtrace=<comm>`: syscalls of tasks named `<comm>` that
/// return a negative errno, and their exits, are logged. Off by default; one
/// relaxed load when off.
static ERRTRACE: Mutex<([u8; 15], usize)> = Mutex::new(([0; 15], 0));
static ERRTRACE_ON: AtomicBool = AtomicBool::new(false);

pub fn set_errtrace(comm: &str) {
    let n = comm.len().min(15);
    if n == 0 { return; }
    let mut g = ERRTRACE.lock();
    g.0[..n].copy_from_slice(&comm.as_bytes()[..n]);
    g.1 = n;
    ERRTRACE_ON.store(true, Ordering::Release);
}

#[inline(always)]
pub fn errtrace_enabled() -> bool { ERRTRACE_ON.load(Ordering::Relaxed) }

/// True when `tid`'s comm starts with the `sched.errtrace` name (prefix, so
/// crun's re-exec'd `crun.XXXXXX` is traced).
pub fn errtrace_match(tid: Pid) -> bool {
    if !errtrace_enabled() { return false; }
    let (want, n) = *ERRTRACE.lock();
    if n == 1 && want[0] == b'*' { return true; }   // sched.errtrace=*: every task
    let mut c = [0u8; 15];
    let m = comm_of(tid, &mut c);
    m >= n && c[..n] == want[..n]
}

fn errtrace_exit(pid: Pid, code: i32, signo: u32, kind: &str) {
    if errtrace_enabled() && errtrace_match(pid) {
        let mut c = [0u8; 15];
        let m = comm_of(pid, &mut c);
        klog_line(format_args!("\n[ERRTRACE] exit({}) pid={} comm={} code={} sig={}\n",
            kind, pid, core::str::from_utf8(&c[..m]).unwrap_or("?"), code, signo));
    }
}

fn pagein_eio_injected(tid: Pid) -> bool {
    if !PAGEIN_EIO_ON.load(Ordering::Acquire) { return false; }
    let (want, n) = *PAGEIN_EIO.lock();
    let mut c = [0u8; 15];
    let m = comm_of(tid, &mut c);
    m == n && c[..m] == want[..n]
}

/// Diagnostic for a user task the kernel is about to kill for an unhandled
/// page fault at `addr` (pc `pc`): which task, and which VMA covers the
/// address plus its neighbours. Two console/kmsg lines; at most 64 per boot.
/// Takes the address-space lock like a fault does; skipped if the task has none.
pub fn log_user_fault_kill(addr: usize, pc: usize) {
    static LOGGED: AtomicU32 = AtomicU32::new(0);
    if LOGGED.fetch_add(1, Ordering::Relaxed) >= 64 { return; }
    fn vma_str(v: Option<mm::vmm::VmaBrief>) -> alloc::string::String {
        use mm::vmm::{PROT_READ, PROT_WRITE, PROT_EXEC, MAP_SHARED, MAP_ANONYMOUS};
        match v {
            None => alloc::string::String::from("none"),
            Some(v) => alloc::format!("{:#x}-{:#x} {}{}{}{} {}", v.start, v.end,
                if v.prot & PROT_READ != 0 { 'r' } else { '-' },
                if v.prot & PROT_WRITE != 0 { 'w' } else { '-' },
                if v.prot & PROT_EXEC != 0 { 'x' } else { '-' },
                if v.map_flags & MAP_SHARED != 0 { 's' } else { 'p' },
                if v.map_flags & MAP_ANONYMOUS != 0 || v.file_cap == 0 { "anon".into() }
                else { alloc::format!("file(cap={:#x},off={:#x})", v.file_cap, v.file_off) }),
        }
    }
    let tid = current_pid();
    let tgid = current_tgid();
    let mut c = [0u8; 15];
    let m = comm_of(tid, &mut c);
    let nb = with_address_space(tgid, |as_| as_.fault_neighbours(addr)).unwrap_or([None; 3]);
    let text = alloc::format!("[FAULTVMA] pid={} tid={} comm={} addr={:#x} pc={:#x} vma={}\n[FAULTVMA] prev={} next={}\n",
        tgid, tid, core::str::from_utf8(&c[..m]).unwrap_or("?"), addr, pc, vma_str(nb[0]),
        vma_str(nb[1]), vma_str(nb[2]));
    // The kernel log (dmesg); the log hook echoes it to the serial console.
    klog_line(format_args!("{}", text));
}

/// Thread `tid`'s name into `out` (<= 15 bytes); returns the length.
pub fn comm_of(tid: Pid, out: &mut [u8; 15]) -> usize {
    let set = COMMS.lock().get(tid).copied();
    if let Some((b, n)) = set {
        *out = b;
        return n as usize;
    }
    // The basename, from the whole path (`exe_basename`). Kernel tasks
    // record "[name]", which has no '/'.
    let mut exe = [0u8; 256];
    let tgid = tgid_of(tid);
    let n = exe_basename(tgid, &mut exe).unwrap_or(0);
    if n == 0 {
        if let Some((b, n)) = ended_comm(tid) { *out = b; return n as usize; }
    }
    let path: &[u8] = if n > 0 {
        &exe[..n]
    } else if tgid == 1 || !is_kernel_task(tid) {
        b"/bin/init" // the boot-loaded PID 1 never execs
    } else {
        b"kthread" // an unnamed kernel task (named ones call set_comm)
    };
    // `kthread::spawn` records "[name]" as the exe path; comm is the name.
    // (Some callers pass a name already in brackets: "[[netctl]]".)
    let mut path = path;
    while let Some(inner) = path.strip_prefix(b"[").and_then(|p| p.strip_suffix(b"]")) { path = inner; }
    let base = path.rsplit(|&b| b == b'/').next().unwrap_or(path);
    let m = base.len().min(15);
    out[..m].copy_from_slice(&base[..m]);
    m
}

/// The name a process that has ended had, until its parent has waited for it.
fn ended_comm(tid: Pid) -> Option<Comm> {
    let rq = RUN_QUEUE.lock();
    match rq.find_pid(tid) {
        Some(t) => t.end_comm,
        None => EXIT_LOG.lock().pending_of(tid).and_then(|e| e.comm),
    }
}

/// A leader that never ran `exit` itself is gone: drop its names ([`clear_exe_path`]) but keep the last one for `/proc` in its
/// exit record. No locks held.
fn end_names(tgid: Pid) {
    if EXE_PATHS.lock().map.contains(tgid) {
        let mut b = [0u8; 15];
        let n = comm_of(tgid, &mut b) as u8;
        let _rq = RUN_QUEUE.lock(); // before EXIT_LOG
        if let Some(e) = EXIT_LOG.lock().pending_of_mut(tgid) { e.comm = Some((b, n)); }
    }
    clear_exe_path(tgid);
}

// ── argv / envp areas (/proc/<pid>/cmdline, /proc/<pid>/environ) ────────────
//
// `sys_execve` records where it laid the argv and envp strings out on the new
// user stack (Linux's mm->arg_start..arg_end, env_start..env_end); procfs
// reads them back through the target's address space, so a setproctitle-style
// rewrite of argv in place shows up. tgid-keyed like EXE_PATHS: inherited by
// fork, cleared at leader exit, replaced by the next exec.
#[derive(Clone, Copy)]
pub struct ArgArea { pub arg_start: usize, pub arg_end: usize, pub env_start: usize, pub env_end: usize }
static ARG_AREAS: Mutex<ByPid<ArgArea>> = Mutex::new(ByPid::new());

pub fn set_arg_area(tgid: Pid, a: ArgArea) {
    if tgid == 0 { return; }
    mm::hmap::put(&ARG_AREAS, tgid, a);
}

/// Read `pid`'s argv (or, with `environ`, envp) strings as procfs shows them.
/// `None`: a kernel task or no such task
/// (an empty file, as on Linux). Linux's setproctitle
/// rule: when the argv area no longer ends in NUL, the title runs on into the
/// env area up to its first NUL.
///
/// One piece: the text from byte `off` on, at most up to the next `out.capacity()` bytes (the caller's allocation; `out` is
/// overwritten). `Some(Some(more))`: `more` says whether text may follow the piece. `Some(None)`: a user process with no recorded
/// area (the boot-loaded PID 1 never exec'd).
pub fn read_proc_args(pid: Pid, environ: bool, off: usize, out: &mut alloc::vec::Vec<u8>) -> Option<Option<bool>> {
    out.clear();
    let area = ARG_AREAS.lock().get(tgid_of(pid)).copied();
    let area = match area {
        Some(a) => a,
        None => return if is_kernel_task(pid) || proc_stat_of(pid).is_none() { None } else { Some(None) },
    };
    // Linux `get_mm_cmdline`: an empty or inverted argv area reads empty, and
    // the title may only run on past arg_end when the env area starts right
    // there (prctl(PR_SET_MM) can move either one anywhere).
    if !environ && area.arg_start >= area.arg_end { return Some(Some(false)); }
    let env_follows = area.env_start == area.arg_end && area.env_end >= area.env_start;
    let (lo, mut hi) = if environ { (area.env_start, area.env_end) }
                       else { (area.arg_start, if env_follows { area.env_end } else { area.arg_end }) };
    let cap = out.capacity();
    let got = with_process_as_n(pid, false, |a| {
        // setproctitle: when the argv area no longer ends in a NUL, the title may run past arg_end; it ends at a NUL.
        let mut title = false;
        if !environ {
            let mut last = [1u8];
            title = a.read_user_buf(area.arg_end - 1, &mut last) && last[0] != 0;
            if !title { hi = area.arg_end; }
        }
        let want = hi.saturating_sub(lo).saturating_sub(off).min(cap);
        out.resize(want, 0); // within the capacity: no allocation under the address-space `busy` flag
        let mut done = 0usize;
        while done < want {
            let va = lo + off + done;
            let chunk = (mm::buddy::PAGE_SIZE - va % mm::buddy::PAGE_SIZE).min(want - done);
            if !a.read_user_buf(va, &mut out[done..done + chunk]) { break; }
            done += chunk;
        }
        out.truncate(done);
        let mut more = done == want && done > 0 && lo + off + done < hi;
        if title { if let Some(i) = out.iter().position(|&b| b == 0) { out.truncate(i + 1); more = false; } }
        more
    });
    got.map(|(more, _)| Some(more))
}

/// The auxiliary vector of `pid`, from where `execve` put it on the stack, up to and with its end mark; `out` is overwritten and has
/// room for 512 bytes. False: no address space, or a program that was never exec'd.
pub fn read_proc_auxv(pid: Pid, out: &mut alloc::vec::Vec<u8>) -> bool {
    out.clear();
    if out.capacity() < 512 { return false; }
    let found = with_process_as_n(pid, false, |a| {
        if a.auxv == 0 { return false; }
        // By word pairs: what follows the end mark may be past the top of the stack.
        while out.len() < 512 {
            let mut e = [0u8; 16];
            for (i, w) in e.chunks_exact_mut(8).enumerate() {
                if !a.read_user_buf(a.auxv + out.len() + i * 8, w) { return false; }
            }
            out.extend_from_slice(&e); // within the capacity
            if e[..8] == [0; 8] { return true; }
        }
        false
    });
    let ok = matches!(found, Some((true, _)));
    if !ok { out.clear(); }
    ok
}

/// Which field of the argv/envp area `prctl(PR_SET_MM, ...)` sets.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MmArgField { ArgStart, ArgEnd, EnvStart, EnvEnd }

/// `prctl(PR_SET_MM, PR_SET_MM_{ARG,ENV}_{START,END}, addr)` on the calling
/// process, with Linux's `prctl_set_mm` rules: CAP_SYS_RESOURCE (here: euid
/// 0) or EPERM; `addr` below `mmap_min_addr` (4096) or outside user space is
/// EINVAL; the area must stay ordered (start <= end, the other bounds as
/// they are now) or EINVAL; and some VMA must end above `addr` (Linux
/// `find_vma`) or EFAULT. The new bounds are what /proc/<pid>/cmdline and
/// environ read from.
pub fn set_mm_arg_field(field: MmArgField, addr: usize) -> isize {
    const MMAP_MIN_ADDR: usize = 4096;
    const TASK_SIZE: usize = 0x0000_8000_0000_0000;
    if !caps::host_capable(caps::CAP_SYS_RESOURCE) { return -1; } // EPERM
    if addr >= TASK_SIZE || addr < MMAP_MIN_ADDR { return -22; }
    let tgid = current_tgid();
    let mut a = ARG_AREAS.lock().get(tgid).copied()
        .unwrap_or(ArgArea { arg_start: 0, arg_end: 0, env_start: 0, env_end: 0 });
    match field {
        MmArgField::ArgStart => a.arg_start = addr,
        MmArgField::ArgEnd => a.arg_end = addr,
        MmArgField::EnvStart => a.env_start = addr,
        MmArgField::EnvEnd => a.env_end = addr,
    }
    if a.arg_start > a.arg_end || a.env_start > a.env_end { return -22; }
    let mapped = with_current_address_space(|as_| {
        as_.regions.iter().filter_map(|r| r.as_ref()).any(|r| r.end > addr)
    }).unwrap_or(false);
    if !mapped { return -14; } // EFAULT
    mm::hmap::put(&ARG_AREAS, tgid, a);
    0
}

/// Per-process-group generation: a fresh value at fork (new group) and at every execve. `/proc/<pid>/{environ,maps,..}` handles
/// keep it with their open-time permission decision, so a read after the target exec'd (its mm was replaced) sees nothing.
/// Heap map keyed by tgid like `EXE_PATHS`; never read under another lock.
/// The flag: an execve is changing what the process is, see [`exec_change_begin`].
static EXEC_SEQ: Mutex<ByPid<(u32, bool)>> = Mutex::new(ByPid::new());
static EXEC_CTR: AtomicU32 = AtomicU32::new(0);
/// Those who wait in [`exec_seq_settled`].
static EXEC_WQ: ksync::KWaitQueue = ksync::KWaitQueue::new();
fn next_exec_seq() -> u32 { EXEC_CTR.fetch_add(1, Ordering::Relaxed).wrapping_add(1) }
pub fn bump_exec_seq(tgid: Pid) {
    let v = next_exec_seq();
    let new = match EXEC_SEQ.lock().get_mut(tgid) { Some(e) => { e.0 = v; false } None => true };
    if new { mm::hmap::put(&EXEC_SEQ, tgid, (v, false)); }
}
/// From here to the switch to the new address space the parts of `tgid` belong to two images: its ids and the dumpable flag are
/// the new ones, its program and memory not yet. A question for the rights to look into it waits (Linux holds exec_update_lock).
/// Nothing in between may fail, or wait for another process.
pub fn exec_change_begin(tgid: Pid) { let v = next_exec_seq(); mm::hmap::put(&EXEC_SEQ, tgid, (v, true)); }
fn exec_change_end(tgid: Pid) {
    let v = next_exec_seq();
    mm::hmap::put(&EXEC_SEQ, tgid, (v, false));
    EXEC_WQ.wake_all();
}
/// The exec generation of group `tgid` (0 = none recorded).
pub fn exec_seq(tgid: Pid) -> u32 { EXEC_SEQ.lock().get(tgid).map_or(0, |e| e.0) }
/// The generation to take before a check of the rights to look into `tgid`: never one of the middle of an execve, whose end is
/// waited for. None when the caller is being killed, or after two seconds.
pub fn exec_seq_settled(tgid: Pid) -> Option<u32> {
    let look = || match EXEC_SEQ.lock().get(tgid) { Some(&(_, true)) => None, Some(&(v, false)) => Some(v), None => Some(0) };
    let mut r = look();
    if r.is_none() {
        EXEC_WQ.wait_event_killable_deadline(|| { r = look(); r.is_some() }, monotonic_ns().saturating_add(2_000_000_000));
    }
    r
}

/// What `read` finds out about thread `tid` after `check` (0 or an errno) allowed it, both of one image of its process: an execve
/// in between, and both are done again. Err: the errno of `check`, or EINTR for a caller that is being killed.
pub fn of_one_image<T>(tid: Pid, check: impl Fn() -> isize, mut read: impl FnMut() -> T) -> Result<T, isize> {
    let tgid = tgid_of(tid);
    loop {
        let seq = exec_seq_settled(tgid).ok_or(-4isize)?;
        let r = check();
        if r != 0 { return Err(r); }
        let v = read();
        if exec_seq(tgid) == seq { return Ok(v); }
        if signal::fatal_signal_pending() { return Err(-4); }
    }
}

/// Release `tgid`'s executable-path slot (process leader exit).
pub fn clear_exe_path(tgid: Pid) {
    if tgid == 0 { return; }
    EXEC_SEQ.lock().remove(tgid);
    ARG_AREAS.lock().remove(tgid);
    let old = EXE_PATHS.lock().map.take(tgid);
    drop(old); // freed outside the lock
}

/// Child (a new tgid) inherits the parent's exe path until it execs.
pub fn inherit_exe_path(parent_tgid: Pid, child_tgid: Pid) {
    if child_tgid == 0 { return; }
    bump_exec_seq(child_tgid);
    let c = COMMS.lock().get(parent_tgid).copied();
    if let Some(c) = c { mm::hmap::put(&COMMS, child_tgid, c); }
    let a = ARG_AREAS.lock().get(parent_tgid).copied();
    if let Some(a) = a { mm::hmap::put(&ARG_AREAS, child_tgid, a); }
    exepath::inherit(&EXE_PATHS, parent_tgid, child_tgid, || ());
}

pub fn umask(mask: u32) -> u32 {
    if mask == u32::MAX { if let Some(u) = fsctx::with_current(|d| d.umask) { return u; } }
    let pid = current_pid();
    let mut rq = RUN_QUEUE.lock();
    let Some(old) = rq.find_pid(pid).map(|t| t.umask) else { return 0 };
    // CLONE_FS: shared by the threads of a process (and CLONE_FS children).
    if mask != u32::MAX { for_fs_group(&mut rq, pid, |t| { t.umask = mask & 0o777; fsctx::publish(t); }); }
    old
}

pub fn heap_end() -> usize {
    let pid = current_pid();
    RUN_QUEUE.lock().find_pid(pid).map(|t| t.heap_end).unwrap_or(0)
}

pub fn init() {}

/// Block until child `pid` terminates, then reap it and return
/// `(reaped_pid, exit_code)`.
///
/// Returns the pid alongside the code because POSIX `waitpid()` must report
/// *which* child was reaped (its return value), not just the status. The
/// zombie may already have been auto-reaped into `EXIT_LOG` by the scheduler
/// before we get here, so both the live-zombie and the logged paths are
/// handled — in either case the pid is the one we were asked to wait on.
///
/// NB: a `pid` of `u32::MAX` (POSIX `-1`, "any child") is not resolved here —
/// `find_pid_idx`/`get_exit_code` can't match it — so it yields `None`
/// (ECHILD). Waiting for an unspecified child is a separate feature.
/// Child selector for `wait_try` — mirrors wait4(2)'s pid argument.
#[derive(Clone, Copy)]
pub enum WaitSel {
    Pid(Pid),
    Any,
    Pgid(Pid),
}

/// One non-blocking wait attempt's outcome.
pub enum WaitTry {
    /// A matching child terminated: (pid, status). The child is marked
    /// reaped and will not be reported again. Callers encode the status with
    /// [`ExitStatus::wait_status`] (wait4) or [`ExitStatus::si_code`] /
    /// [`ExitStatus::si_status`] (waitid) — never by hand.
    /// The third field is the child's totals as the wait collected them
    /// (wait4's `rusage`; zero for a non-consuming peek).
    Reaped(Pid, ExitStatus, ChildAcct),
    /// A thread the caller's process traces has stopped for it: (tid, code), the
    /// code being bits 8 and up of the wait status. Reported whatever the flags.
    Trapped(Pid, u32),
    /// A matching child is stopped by job control: (pid, stop signal). Only
    /// reported when [`WaitWhat::stopped`] is set; consumed once per stop.
    Stopped(Pid, u32),
    /// A matching stopped child was resumed by SIGCONT. Only reported when
    /// [`WaitWhat::continued`] is set; consumed once per continue.
    Continued(Pid),
    /// Matching children exist but none has a reportable state change.
    StillRunning,
    /// The caller has no matching children at all — wait4 returns ECHILD.
    NoChildren,
}

/// Which child state changes a wait call is interested in — wait4's
/// `WUNTRACED`/`WCONTINUED` and waitid's `WEXITED`/`WSTOPPED`/`WCONTINUED`.
#[derive(Clone, Copy)]
pub struct WaitWhat {
    pub exited:    bool,
    pub stopped:   bool,
    pub continued: bool,
    /// Which children by exit signal (Linux `eligible_child`): `WAIT_NORMAL`
    /// those that report with SIGCHLD, `WAIT_CLONE` (`__WCLONE`) the others,
    /// `WAIT_ALL` (`__WALL`) both.
    pub clone:     u8,
}

pub const WAIT_NORMAL: u8 = 0;
pub const WAIT_CLONE:  u8 = 1;
pub const WAIT_ALL:    u8 = 2;

impl WaitWhat {
    /// Terminations only — what every wait call before job control asked for.
    pub const EXITED: WaitWhat = WaitWhat { exited: true, stopped: false, continued: false, clone: WAIT_NORMAL };

    /// A child with exit signal `sig` is one this wait looks at.
    #[inline]
    fn eligible(&self, sig: u8) -> bool {
        match self.clone { WAIT_ALL => true, WAIT_CLONE => sig != 17, _ => sig == 17 }
    }
}

/// Non-consuming variant of `wait_try`: reports whether a matching child
/// exists / has a reportable state change without consuming the report.
/// Used by the blocking paths' re-check and by waitid() calls that don't
/// include WEXITED (stopped/continued-only waits must leave exit statuses
/// for a later wait4 to collect).
pub fn wait_peek(sel: WaitSel, caller_tgid: Pid, what: WaitWhat) -> WaitTry {
    wait_scan(sel, caller_tgid, false, what)
}

/// Single non-blocking scan for a terminated child of `caller_tgid`.
///
/// Children forked from *any* thread of the caller count (their `ppid` is
/// the forking thread's pid, so parentage is matched through the parent's
/// tgid). Zombies still occupying a run-queue slot are reported in place —
/// marking `wait_reported` — because only the owning CPU's scheduler loop
/// may physically reap the slot (see `wait_pid`'s comment); the eventual
/// `EXIT_LOG` record is then born consumed. This closes the
/// SIGCHLD→wait4(WNOHANG) race: the child is waitable the moment it is a
/// zombie, not only once the scheduler has recycled its slot.
pub fn wait_try(sel: WaitSel, caller_tgid: Pid, what: WaitWhat) -> WaitTry {
    wait_scan(sel, caller_tgid, true, what)
}

/// A wait that finds no child is repeated once in this many times over the whole
/// task table, to check the child ring (`W4_FALLBACK` counts these; a child
/// that only the walk finds is reported on the console).
const W4_VERIFY_EVERY: u64 = 64;

fn wait_scan(sel: WaitSel, caller_tgid: Pid, consume: bool, what: WaitWhat) -> WaitTry {
    playstat::W4_CALLS.fetch_add(1, Ordering::Relaxed);
    let mut rq = RUN_QUEUE.lock();
    let r = wait_scan_inner(&mut rq, sel, caller_tgid, consume, what, true);
    if !matches!(r, WaitTry::NoChildren) { return r; }
    static NONE: AtomicU64 = AtomicU64::new(0);
    if NONE.fetch_add(1, Ordering::Relaxed) % W4_VERIFY_EVERY != 0 { return r; }
    playstat::W4_FALLBACK.fetch_add(1, Ordering::Relaxed);
    // In the same hold: another thread of the caller may fork, or a child be handed
    // to it, as soon as the lock is free, and that is no wrong ring.
    let full = wait_scan_inner(&mut rq, sel, caller_tgid, consume, what, false);
    drop(rq);
    if !matches!(full, WaitTry::NoChildren) {
        runqueue::LINK_BAD.fetch_add(1, Ordering::Relaxed);
        klog_line(format_args!("[SCHED] wait: a child of {} was not in its ring\n", caller_tgid));
    }
    full
}

/// The slots `wait_scan` looks at for live children: one for a given pid, else the
/// caller's child ring, or the whole table to check that ring.
enum WaitSlots { One(Option<usize>), Ring(runqueue::RingWalk), All(runqueue::LiveSlots) }

impl Iterator for WaitSlots {
    type Item = usize;
    fn next(&mut self) -> Option<usize> {
        match self {
            WaitSlots::One(i) => i.take(),
            WaitSlots::Ring(r) => r.next(),
            WaitSlots::All(l) => l.next(),
        }
    }
}

/// One scan in the caller's RUN_QUEUE hold.
fn wait_scan_inner(rq: &mut RunQueue, sel: WaitSel, caller_tgid: Pid, consume: bool, what: WaitWhat,
                   by_index: bool) -> WaitTry {
    let matches = |pid: Pid, pgid: Pid| -> bool {
        match sel {
            WaitSel::Pid(p)  => pid == p,
            WaitSel::Any     => true,
            WaitSel::Pgid(g) => pgid == g,
        }
    };

    let (tracee, mut found_live) = ptrace::wait_scan(rq, caller_tgid, matches, what.exited, consume);
    if let Some(r) = tracee { return r; }

    // Both phases run under one RUN_QUEUE hold, taking EXIT_LOG inside it —
    // the same lock order as the scheduler's zombie reap (which logs the
    // exit and removes the slot under RUN_QUEUE). Scanning the two under
    // separate lock acquisitions had a TOCTOU: a child reaped between the
    // exit-log read and the queue read appeared in neither, and a blocking
    // wait4 spuriously returned ECHILD for a child that just exited.
    // Phase 1: already-recycled children in the exit log. First, because it
    // is where nearly every exit is by the time the parent looks, and it costs
    // the exited children only, not the running ones. A wait without WEXITED
    // looks for those of them that still have a running thread.
    {
        let mut log = EXIT_LOG.lock();
        let mut hit = None;
        for i in log.zombies_of(caller_tgid, match sel { WaitSel::Pid(p) => Some(p), _ => None }) {
            if let Some(e) = &log.zombies[i] {
                if e.parent_tgid == caller_tgid && matches(e.pid, e.pgid) && what.eligible(e.exit_signal) {
                    // Leader recycled, a thread still on its way out.
                    if e.hold || !group_settled(rq, e.pid) { found_live = true; continue; }
                    if !what.exited { continue; }
                    hit = Some((i, e.pid, e.status, e.acct));
                    break;
                }
            }
        }
        if let Some((i, pid, status, acct)) = hit {
            if consume {
                log.consume_zombie(i);
                drop(log);
                credit_child(rq, caller_tgid, acct);
            }
            return WaitTry::Reaped(pid, status, acct);
        }
        if log.spilled {
            for entry in log.recent.iter_mut().filter_map(|e| e.as_mut()) {
                if entry.consumed || !entry.is_process { continue; }
                if entry.parent_tgid != caller_tgid || !what.eligible(entry.exit_signal) { continue; }
                if matches(entry.pid, entry.pgid) {
                    if entry.hold || !group_settled(rq, entry.pid) { found_live = true; continue; }
                    if !what.exited { continue; }
                    let (pid, status, acct) = (entry.pid, entry.status, entry.acct);
                    if consume {
                        entry.consumed = true;
                        runqueue::TASK_GEN.fetch_add(1, core::sync::atomic::Ordering::Release);
                        percpu::pexit_bump();
                        drop(log);
                        credit_child(rq, caller_tgid, acct);
                    }
                    return WaitTry::Reaped(pid, status, acct);
                }
            }
        }
    }

    // Phase 2: live (or zombie-but-unrecycled) children on the run queue.
    let mut zombie: Option<(usize, Pid, ExitStatus)> = None;
    let mut stopped: Option<(usize, Pid, u32)> = None;
    let mut continued: Option<(usize, Pid)> = None;
    let mut derefs = 0u64;
    let slots = match sel {
        _ if !by_index => WaitSlots::All(rq.live_slots()),
        WaitSel::Pid(p) => WaitSlots::One(rq.find_pid_idx(p)),
        _ => WaitSlots::Ring(rq.child_slots(caller_tgid)),
    };
    for i in slots {
        derefs += 1;
        let (pid, tgid, ppid, pgid, state, status, reported, stop_sig, stop_reported, cont_pending, exit_sig) =
            match rq.get(i) {
                Some(t) => (t.pid, t.tgid, t.ppid, t.pgid, t.eff_state(),
                            ExitStatus { code: t.exit_code, term_signal: t.term_signal },
                            t.wait_reported, t.stop_signal, t.stop_reported, t.cont_pending,
                            t.exit_signal),
                None => continue,
            };
        if pid != tgid { continue; } // threads are not waitable children
        if !what.eligible(exit_sig) { continue; }
        let parent_tgid = rq.find_pid(ppid).map(|p| p.tgid).unwrap_or(ppid);
        if parent_tgid != caller_tgid || !matches(pid, pgid) { continue; }
        // A delayed-zombie leader (its threads still run) is a live child:
        // Linux wait_consider_task reports stop/continue through it.
        let mut unsettled = state != TaskState::Zombie;
        // Lane waitreap: a finished zombie whose CPU has not yet freed its stack.
        let deferred = state == TaskState::Zombie && rq.get(i).map_or(false, |t| t.notice_deferred);
        if deferred { found_live = true; unsettled = true; }
        else if state == TaskState::Zombie {
            // `group_settled` walks the threads of the group: skip it once its
            // answer can no longer change the result (lane playcost3).
            let moot = zombie.is_some() && found_live && !what.stopped && !what.continued;
            if !reported && !moot {
                // A zombie leader whose threads are not all done yet is still
                // a running child to the parent (`group_settled`).
                if !group_settled(rq, pid) { found_live = true; unsettled = true; }
                else if zombie.is_none() { zombie = Some((i, pid, status)); }
            }
            // Reported zombies are logically reaped already — skip.
        } else {
            found_live = true;
        }
        if unsettled {
            // Job-control reports live on the leader: a stop not yet handed
            // to a waiter, or a resume not yet collected with WCONTINUED.
            // Whoever traces its child hears of the stops of its threads instead.
            if what.stopped && stop_sig != 0 && !stop_reported && stopped.is_none()
                && !rq.get(i).map_or(false, |t| ptrace::traced_by(rq, t, caller_tgid))
            {
                stopped = Some((i, pid, stop_sig as u32));
            }
            if what.continued && cont_pending && continued.is_none() {
                continued = Some((i, pid));
            }
        }
    }
    playstat::W4_SLOTS.fetch_add(derefs, Ordering::Relaxed);
    if what.exited {
        if let Some((i, pid, status)) = zombie {
            let mut a = ChildAcct::default();
            if consume {
                if let Some(t) = rq.get_mut(i) { t.wait_reported = true; runqueue::TASK_GEN.fetch_add(1, core::sync::atomic::Ordering::Release); }
                percpu::pexit_bump();
                a = group_acct(rq, pid);
                credit_child(rq, caller_tgid, a);
            }
            return WaitTry::Reaped(pid, status, a);
        }
    }
    // Without WEXITED an exited child does not count, wherever its record is: it
    // can neither stop nor continue any more. With no other child that is ECHILD
    // (Linux `wait_task_zombie`).
    if let Some((i, pid, sig)) = stopped {
        if consume {
            if let Some(t) = rq.get_mut(i) { t.stop_reported = true; }
        }
        return WaitTry::Stopped(pid, sig);
    }
    if let Some((i, pid)) = continued {
        if consume {
            if let Some(t) = rq.get_mut(i) { t.cont_pending = false; }
        }
        return WaitTry::Continued(pid);
    }

    if found_live { WaitTry::StillRunning } else { WaitTry::NoChildren }
}

/// CPU nanoseconds consumed by one task (`Task::cpu_ns`), 0 if unknown.
pub fn thread_cpu_ns(pid: Pid) -> u64 { thread_cpu_ns_when(pid, |_| true) }

/// [`thread_cpu_ns`] of thread `tid` of process `tgid`, 0 once it is gone ([`thread_start`]).
pub fn thread_cpu_ns_of(tgid: Pid, tid: Pid, start_ns: u64) -> u64 {
    thread_cpu_ns_when(tid, |t| t.tgid == tgid && t.start_ns == start_ns)
}

fn thread_cpu_ns_when(pid: Pid, ok: impl FnOnce(&Task) -> bool) -> u64 {
    // cpu_ns_live runs under the RUN_QUEUE guard: its high-water update must
    // not land after `on_insert` reset the slot for a new thread.
    let rq = RUN_QUEUE.lock();
    let slot = match rq.find_pid(pid) {
        Some(t) if t.slot != slot::NO_SLOT && ok(t) => t.slot as usize,
        _ => return 0,
    };
    // Includes the dispatch in flight, like CLOCK_THREAD_CPUTIME_ID.
    slot::cpu_ns_live(slot, unsafe { arch_monotonic_ns() }, |c| unsafe { arch_steal_ns(c) })
}

/// Cumulative hypervisor steal time of `cpu` in ns (0 without KVM steal time).
pub fn cpu_steal_ns(cpu: usize) -> u64 { unsafe { arch_steal_ns(cpu) } }

/// CPU nanoseconds of `t` up to now, the stretch it is running included (`slot::cpu_ns_live`). `t` comes from the run
/// queue, whose guard the caller holds: the slot must not get another task meanwhile.
fn cpu_ns_now(t: &Task) -> u64 {
    if t.slot == slot::NO_SLOT { return 0; }
    slot::cpu_ns_live(t.slot as usize, unsafe { arch_monotonic_ns() }, |c| unsafe { arch_steal_ns(c) })
}

/// CPU nanoseconds of thread group `tgid` up to now, its reaped threads' included.
fn group_cpu_now(rq: &runqueue::RunQueue, tgid: Pid) -> u64 {
    let mut c = rq.find_pid(tgid).map_or(0, |l| l.dead_cpu_ns);
    for i in rq.thread_slots(tgid) {
        if let Some(t) = rq.get(i) {
            if t.tgid == tgid { c = c.saturating_add(cpu_ns_now(t)); }
        }
    }
    c
}

/// `(cpu_ns, sys_ns)` of every live task of a thread group, summed, up to each one's last switch: the split into
/// user and system time is known only then (`sys_ns` is the in-syscall part, `sysacct`). For the time up to now see
/// `process_cpu_ns`.
pub fn process_cpu_sys_ns(tgid: Pid) -> (u64, u64) { group_cpu_sys(&RUN_QUEUE.lock(), tgid) }

/// The CPU time of a pid that may name no process: None then, and for a thread that is not a group's leader. All of it
/// up to now, or (`user`) that spent in user mode, up to the last switch of each thread.
/// A zombie nobody has waited for keeps its times, as on Linux.
pub fn process_clock(tgid: Pid, user: bool) -> Option<u64> {
    let user_of = |(c, s): (u64, u64)| c.saturating_sub(s);
    let rq = RUN_QUEUE.lock();
    if let Some(t) = rq.find_pid(tgid) {
        if t.tgid != tgid { return None; }
        return Some(if user { user_of(group_cpu_sys(&rq, tgid)) } else { group_cpu_now(&rq, tgid) });
    }
    drop(rq);
    let hit = EXIT_LOG.lock().pending_of(tgid).map(|e| e.own_cpu);
    hit.map(|t| if user { user_of(t) } else { t.0 })
}

/// CPU nanoseconds of thread `tid` if it is one of group `tgid`: all of them up to now, like `thread_cpu_ns`, or
/// (`user`) those spent in user mode, up to its last switch.
pub fn thread_clock(tid: Pid, tgid: Pid, user: bool) -> Option<u64> {
    let rq = RUN_QUEUE.lock();
    let t = rq.find_pid(tid).filter(|t| t.tgid == tgid && t.slot != slot::NO_SLOT)?;
    if user { return Some(t.cpu_ns().saturating_sub(t.sys_ns())); }
    Some(cpu_ns_now(t))
}

/// Who is behind a pid whose CPU time a timer measures.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ClockTask {
    /// A thread or process that can still run, and when it started: a later one with the same pid started at another time.
    Runs(u64),
    /// A process that has ended and was not waited for yet.
    Ended,
    Gone,
}

/// Process `id`, or with a `group` other than 0 thread `id` of that group.
pub fn clock_task(id: Pid, group: Pid) -> ClockTask {
    {
        let rq = RUN_QUEUE.lock();
        if let Some(t) = rq.find_pid(id) {
            return if t.tgid == if group != 0 { group } else { id } { ClockTask::Runs(t.start_ns) } else { ClockTask::Gone };
        }
    }
    if group == 0 && process_start_ns(id).is_some() { ClockTask::Ended } else { ClockTask::Gone }
}

fn group_cpu_sys(rq: &runqueue::RunQueue, tgid: Pid) -> (u64, u64) {
    // Threads already reaped are kept on the leader (`exit_acct`).
    let (mut c, mut s) = rq.find_pid(tgid).map_or((0, 0), |l| (l.dead_cpu_ns, l.dead_sys_ns));
    for i in rq.thread_slots(tgid) {
        if let Some(t) = rq.get(i) {
            if t.tgid == tgid { c = c.saturating_add(t.cpu_ns()); s = s.saturating_add(t.sys_ns()); }
        }
    }
    (c, s)
}

/// Totals of the children `tgid` has waited for (`cutime`/`cstime`/
/// `cminflt`/`cmajflt`; see [`ChildAcct`]).
pub fn process_child_acct(tgid: Pid) -> ChildAcct {
    RUN_QUEUE.lock().find_pid(tgid).map_or(ChildAcct::default(), |l| ChildAcct {
        cpu_ns: l.c_cpu_ns, sys_ns: l.c_sys_ns, minflt: l.c_minflt, majflt: l.c_majflt,
        nvcsw: l.c_nvcsw, nivcsw: l.c_nivcsw, maxrss_kb: l.c_maxrss_kb })
}

/// Context switches of thread group `tgid`: its live threads' plus its
/// reaped threads' (`getrusage(RUSAGE_SELF)` ru_nvcsw / ru_nivcsw).
pub fn process_csw(tgid: Pid) -> (u64, u64) {
    let rq = RUN_QUEUE.lock();
    let (mut v, mut iv) = rq.find_pid(tgid).map_or((0, 0), |l| (l.dead_nvcsw, l.dead_nivcsw));
    for i in rq.thread_slots(tgid) {
        if let Some(t) = rq.get(i) {
            if t.tgid == tgid { let r = t.thread_rusage(); v += r.0; iv += r.1; }
        }
    }
    (v, iv)
}

/// One thread's own `(nvcsw, nivcsw, minflt, majflt)` (RUSAGE_THREAD,
/// `/proc/<pid>/task/<tid>/stat`).
pub fn thread_rusage(pid: Pid) -> Option<(u64, u64, u64, u64)> {
    RUN_QUEUE.lock().find_pid(pid).map(|t| t.thread_rusage())
}

/// Peak RSS of process `tgid` in KiB (`ru_maxrss` of RUSAGE_SELF/THREAD):
/// its earlier images' and the live space's peak (`VmHWM`).
pub fn process_maxrss_kb(tgid: Pid) -> u64 {
    let old = RUN_QUEUE.lock().find_pid(tgid).map_or(0, |l| l.hwm_pages);
    let live = proc_mem_of(tgid).map_or(0, |(c, _)| c.hwm as u64);
    old.max(live) * 4
}

/// `(minflt, majflt)` of `pid`'s address space (no walk, no `busy`).
pub fn process_faults(pid: Pid) -> (u64, u64) {
    let rq = RUN_QUEUE.lock();
    let Some(t) = rq.find_pid(pid) else { return (0, 0) };
    if t.mm_borrowed {
        let (_, _, mn, mj) = t.thread_rusage();
        return (mn, mj);
    }
    let a = t.address_space.as_ref().or_else(|| rq.find_pid(t.tgid).and_then(|l| l.address_space.as_ref()));
    a.map_or((0, 0), |a| (a.min_flt.load(Ordering::Relaxed), a.maj_flt.load(Ordering::Relaxed)))
}

/// Context switches (voluntary + involuntary) of thread `pid`, taking the run
/// queue with a try-lock only (the starved-task detector must not wait on the
/// lock whose starvation it looks for). None: busy or no such thread.
pub fn thread_csw_try(pid: Pid) -> Option<u64> {
    let rq = RUN_QUEUE.try_lock()?;
    let t = rq.find_pid(pid)?;
    let r = t.thread_rusage();
    Some(r.0.saturating_add(r.1))
}

/// `monotonic_ns()` when task `pid` (a thread id) was created.
pub fn task_start_ns(pid: Pid) -> Option<u64> {
    RUN_QUEUE.lock().find_pid(pid).map(|t| t.start_ns)
}

/// Every live task's `(pid, tgid, cpu_ns, sys_ns)`, appended to `out` up to
/// its spare capacity (reserve first: nothing is allocated under the lock).
pub fn task_times(out: &mut alloc::vec::Vec<(Pid, Pid, u64, u64)>) {
    let rq = RUN_QUEUE.lock();
    for i in rq.live_slots() {
        if out.len() == out.capacity() { break; }
        if let Some(t) = rq.get(i) { out.push((t.pid, t.tgid, t.cpu_ns(), t.sys_ns())); }
    }
}

/// One `/proc/sysstat` `w` line: where a live task waits.
#[derive(Clone, Copy)]
pub struct TaskWait {
    pub pid: Pid,
    pub tgid: Pid,
    /// `R` ready, `C` on a CPU, `S` blocked, `T` stopped, `Z` zombie.
    pub state: u8,
    /// The syscall it was switched out in (`NO_SYSCALL`: none, or on a CPU).
    pub sc: u32,
    /// Wall-clock ns since that syscall's entry (0 without one).
    pub in_sc_ns: u64,
    /// The IPC port it is blocked on (0: none).
    pub port: u32,
    /// Parked on the poll listener.
    pub listen: bool,
    pub poll_mask: u64,
    /// `Task::poll_wakes`: poll-channel wake scans that made it Ready.
    pub poll_wakes: u32,
    /// Futex word address a parked futex waiter sleeps on (0: not a futex wait).
    pub fut: usize,
    /// Current u32 at `fut`, or `u64::MAX` when it cannot be read.
    pub fval: u64,
    /// User PC / SP from the parked task's trap frame (futex waiters only).
    pub urip: u64,
    pub ursp: u64,
}

/// Where every live task waits, for `/proc/sysstat`'s `w` lines; appended to
/// `out` up to its spare capacity (reserve first: nothing is allocated under
/// the lock).
pub fn task_waits(out: &mut alloc::vec::Vec<TaskWait>) {
    let now = monotonic_ns();
    let rq = RUN_QUEUE.lock();
    for i in rq.live_slots() {
        if out.len() == out.capacity() { break; }
        if let Some(t) = rq.get(i) {
            let state = match t.eff_state() {
                TaskState::Zombie => b'Z', TaskState::Stopped => b'T', TaskState::Blocked => b'S',
                TaskState::Ready => b'R', TaskState::Running => b'C',
            };
            let in_sc_ns = if t.sc_saved_nr() != NO_SYSCALL && t.sc_saved_t0() != 0 {
                now.saturating_sub(t.sc_saved_t0())
            } else { 0 };
            // Futex waiters (lane futwhy): the word, its value, the user PC/SP.
            // Only a try of the address space's lock and a trap frame read: no
            // fault, nothing that blocks. A busy space leaves the value out.
            let (mut fut, mut fval, mut urip, mut ursp) = (0usize, u64::MAX, 0u64, 0u64);
            if matches!(t.state, TaskState::Blocked) && t.on_cpu().is_none()
                && t.blocked_futex != 0 && t.kernel_stack != 0 {
                fut = t.blocked_futex;
                let top = t.kernel_stack + KERNEL_STACK_SIZE;
                let f = unsafe { &*((top - context::UserFrame::ON_STACK) as *const context::UserFrame) };
                #[cfg(target_arch = "x86_64")]
                { urip = f.rip; ursp = f.rsp; }
                #[cfg(target_arch = "aarch64")]
                { urip = f.elr_el1; ursp = f.sp_el0; }
                let v = rq.find_pid(t.tgid)
                    .and_then(|l| l.address_space.as_ref())
                    .and_then(|a| AsPeek::new(a)?.u32_at(fut));
                if let Some(v) = v { fval = v as u64; }
            }
            out.push(TaskWait { pid: t.pid, tgid: t.tgid, state, sc: t.sc_saved_nr(), in_sc_ns,
                port: t.blocked_on.unwrap_or(0), listen: t.listen.on, poll_mask: t.poll_mask,
                poll_wakes: t.poll_wakes, fut, fval, urip, ursp });
        }
    }
}

/// `(cpu_ns, sys_ns)` of one task, zeros if unknown.
pub fn thread_cpu_sys_ns(pid: Pid) -> (u64, u64) {
    RUN_QUEUE.lock().find_pid(pid).map(|t| (t.cpu_ns(), t.sys_ns())).unwrap_or((0, 0))
}

/// CPU nanoseconds consumed by a thread group up to now, the stretches its
/// threads are running included, as `thread_cpu_ns` counts them for one.
pub fn process_cpu_ns(tgid: Pid) -> u64 {
    // Reaped threads count too (`dead_cpu_ns`, kept on the leader), as
    // Linux's CLOCK_PROCESS_CPUTIME_ID and `times(2)` count them.
    group_cpu_now(&RUN_QUEUE.lock(), tgid)
}

/// When process `tgid` was created, in `monotonic_ns()` nanoseconds: its
/// thread-group leader's `start_ns` (Linux `task->group_leader->start_time`).
/// None when no task of that pid exists.
pub fn process_start_ns(tgid: Pid) -> Option<u64> {
    let rq = RUN_QUEUE.lock();
    if let Some(t) = rq.find_pid(tgid) { return Some(t.start_ns); }
    drop(rq);
    exit_logged_start(tgid)
}

/// An exited, unreaped process (a zombie) keeps the identity it had.
fn exit_logged_start(tgid: Pid) -> Option<u64> {
    EXIT_LOG.lock().pending_of(tgid).map(|e| e.start_ns).filter(|&s| s != 0)
}

/// Is `pid` still the process that started at `start_ns` ([`process_start_ns`])? A pid number may be given out again once its
/// process has been reaped; the pair is never the same twice. A zombie nobody has waited for is still the process.
pub fn process_is(pid: Pid, start_ns: u64) -> bool {
    !PIDS_REUSED.load(Ordering::Acquire) || start_ns != 0 && exit_state_and_start(pid).2 == start_ns
}

/// Set before a pid number can be handed out a second time. Until then a number alone names one process.
static PIDS_REUSED: AtomicBool = AtomicBool::new(false);

/// Pid numbers that a [`ProcessHold`] keeps from being handed out.
static PID_HOLDS: Mutex<alloc::vec::Vec<Pid>> = Mutex::new(alloc::vec::Vec::new());
/// Also a number that a descriptor table is still entered under: its thread was removed without its exit teardown and the table is
/// not given back yet (`drop_tables_left`). A new thread of that number would get the table.
fn pid_held(pid: Pid) -> bool { fdkey::any() && fdkey::override_of(pid).is_some() || PID_HOLDS.lock().contains(&pid) }

/// While it exists, a pid number means the process it was taken for, or nobody: the process may die and be reaped, but its number is
/// not given to another one. For the short time in which a system call works on a process by number; never across a wait for
/// user space or for the process itself.
pub struct ProcessHold(Pid);

impl ProcessHold {
    /// ESRCH when `pid` is no longer the process started at `start_ns`, ENOMEM without memory.
    pub fn take(pid: Pid, start_ns: u64) -> Result<ProcessHold, isize> {
        // Held to the end even when the caller's group is killed meanwhile: `drop` must run.
        ksync::must_finish_begin();
        {
            let mut h = PID_HOLDS.lock();
            if h.try_reserve(1).is_err() { drop(h); ksync::must_finish_end(); return Err(-12); }
            h.push(pid);
        }
        let hold = ProcessHold(pid);
        // Looked at after the number is held: from here on nobody else can get it.
        if process_is(pid, start_ns) { Ok(hold) } else { Err(-3) }
    }
    pub fn pid(&self) -> Pid { self.0 }
}

impl Drop for ProcessHold {
    fn drop(&mut self) {
        {
            let mut h = PID_HOLDS.lock();
            if let Some(i) = h.iter().position(|&p| p == self.0) { h.swap_remove(i); }
        }
        ksync::must_finish_end();
    }
}

/// The calling task's blocked-signal mask.
pub fn current_sigmask() -> u64 {
    let pid = current_pid();
    RUN_QUEUE.lock().find_pid(pid).map(|t| t.signal_mask).unwrap_or(0)
}

pub fn wait_pid(pid: Pid) -> Option<(Pid, i32)> {
    loop {
        {
            let rq = RUN_QUEUE.lock();
            if rq.find_pid_idx(pid).is_none() {
                drop(rq);
                if let Some(code) = get_exit_code(pid) { return Some((pid, code)); }
                return None;
            }
            // Task still occupies a slot.  Even if it is already a Zombie we
            // must NOT reap it here: on SMP its owning CPU may still be inside
            // cpu_switch_to, actively saving registers into the Task and
            // running on the kernel stack / page tables we would free.  The
            // owning CPU's scheduler loop is the single reaper — it removes
            // the slot and records the exit code in EXIT_LOG, which the
            // `find_pid_idx == None` branch above then picks up.
        }
        
        irq_window();

        yield_now("wait_pid");
    }
}

/// Briefly open an interrupt window so pended IRQs (local timer tick,
/// reschedule IPI) get delivered, then mask again.  Every kernel-context
/// wait loop must call this each iteration: syscalls run with IRQs
/// masked, so a task that yield-polls in kernel mode otherwise keeps its
/// CPU IF=0 indefinitely.  CPU 0 is the global timekeeper (TIMER_TICKS)
/// and input drain, so starving it freezes nanosleep/poll deadlines and
/// stdin system-wide.
///
/// x86-64: the window must be `sti; pause; cli`, NOT `sti; nop; cli`.
/// Under QEMU TCG the `sti` interrupt shadow suppresses exactly one
/// delivery check (at the TB boundary sti forces), and a plain `nop`
/// then runs on in chained translated code with no further check before
/// `cli` closes the window — a pended interrupt is essentially never
/// taken, and the global tick freezes for seconds whenever CPU 0 hosts
/// only kernel-mode pollers (observed as doom/shell multi-second
/// stalls; LAPIC dump showed vector 32 stuck in IRR with IF=0).
/// `pause` exits the TCG execution loop *after* the shadow is consumed,
/// creating a real delivery point; on hardware it is the standard
/// spin-wait hint.  AArch64 has no interrupt shadow — the DAIF write
/// itself ends the translation block and the next entry delivers.
#[inline(always)]
#[track_caller]
pub fn irq_window() {
    if lockdep::on() { lockdep::window(); }
    unsafe {
        #[cfg(target_arch = "x86_64")]
        core::arch::asm!("sti; pause; cli");
        #[cfg(target_arch = "aarch64")]
        core::arch::asm!("msr daifclr, #2; nop; msr daifset, #2");
    }
    // A CPU that keeps opening windows and never ticks has a dead local
    // timer, not a busy one; the arch hook re-arms it (one counter read
    // otherwise). Silent-wedge hardening, 2026-09-15.
    unsafe { arch_timer_check_alive(); }
}

/// `sched_yield(2)`: mark the running task's dispatch as ending in a yield (the tick
/// balance then treats it as light, `slot::SchedSlot::yl`) and give up the CPU.
pub fn sched_yield_hint() {
    if let Some(i) = current_slot_idx() { slot::slot(i).yl.store(2, Ordering::Relaxed); rt::to_end(i); }
    yield_now("syscall_yield");
}

/// May the running task wait for memory in the middle of a kernel allocation? `can_sleep()`, plus what that
/// cannot see: `spin::RwLock` guards and `Once` initialisers, and a task past its own exit (Zombie but not
/// by a sibling's group kill), which would never be scheduled again.
fn kalloc_can_wait() -> bool {
    irqctx::can_sleep() && spinheld::rw_held() == 0
        && RUN_QUEUE.lock().find_pid(current_pid()).map_or(false, |t| t.state != TaskState::Zombie || t.group_killed)
}

/// Reason `kalloc_can_wait` is false for a task past its own exit.
pub const KALLOC_PAST_EXIT: &str = "task past its exit";

/// Why the running task may not wait for memory in a kernel allocation (`None`: it may). Same tests as `kalloc_can_wait`.
pub fn kalloc_wait_forbidden_reason() -> Option<&'static str> {
    if let Some(r) = irqctx::sleep_forbidden_reason() { return Some(r); }
    if spinheld::rw_held() != 0 { return Some("inside a spin::RwLock guard"); }
    if !RUN_QUEUE.lock().find_pid(current_pid()).map_or(false, |t| t.state != TaskState::Zombie || t.group_killed) { return Some(KALLOC_PAST_EXIT); }
    None
}

/// Hooks for `mm::slab`'s allocation slow path (lane kallocpol): sleepable-context retry loop with the OOM killer.
static KALLOC_SLOW_HOOKS: mm::slab::SlowHooks = mm::slab::SlowHooks {
    can_wait: kalloc_can_wait,
    task_id: || current_pid() as usize,
    on_oom: |order, frag| oom::on_kalloc_oom(order, frag),
    // A timed sleep, not a yield: a SCHED_FIFO task yielding to itself would starve the victim. If the
    // caller had already marked itself Blocked for a wait of its own, this sleep replaces that park and the
    // caller's yield returns at once, a spurious wake every wait loop re-checks.
    pause: || kthread::sleep_ns(1_000_000),
    // Counted like a sleeping lock: a task whose group is killed meanwhile still finishes the allocation.
    hold: |on| if on { ksync::must_finish_begin() } else { ksync::must_finish_end() },
    now_ns: || unsafe { arch_monotonic_ns() },
    may_dip: kalloc_may_dip,
    dying: killunwind::dying,
};

static MEMCG_HOOKS: mm::memcg::Hooks = mm::memcg::Hooks {
    current: cgroup::current,
    dying: killunwind::dying,
    refused: |cg, pages| { let _ = with_current_slot(|s| s.mem_refused.store(cg as u32 | (pages as u32) << 16, Ordering::Relaxed)); },
};
/// `memcg=1`: memory accounting and limits per cgroup.
pub fn memcg_init() -> bool { mm::memcg::init(&MEMCG_HOOKS) }

/// May the running task take the last part of the memory reserve without waiting? Kernel threads: writing back and freeing
/// what others wait for is their work. Tasks being killed: they give their memory back when they reach their end.
fn kalloc_may_dip() -> bool {
    RUN_QUEUE.lock().find_pid(current_pid()).map_or(false, |t| t.kthread) || killunwind::dying()
}

pub fn yield_now(reason: &str) {
    let id = unsafe { cpu_id() };
    unsafe {
        if let Some(ctx_ptr) = CURRENT_CTX[id].as_mut() {
            // A plain spin::Mutex held across a switch: report it, and carry
            // the count with the task (see `spinheld`).
            let held = spinheld::switch_out(reason);
            if ksync::irq_save_depth() != 0 { ksync::irq_depth_leak("yield_now"); }
            let kg = kmodgen::switch_out();
            prof::stamp(4);
            context::cpu_switch_to_sched(
                ctx_ptr,
                core::ptr::addr_of!(SCHEDULER_CTX[id]),
            );
            prof::stamp(12);
            kmodgen::switch_in(kg);
            spinheld::switch_in(held);
        }
    }
}

// ── CPU-time timers (ITIMER_VIRTUAL/ITIMER_PROF, CPU-clock POSIX timers) ────
//
// A CPU-time clock only advances while one of its group's threads runs, so
// its timers are checked on that group's own returns to user space (the
// syscall return and the tick's preemption return both run
// `check_and_deliver_signals`). The timer owner (the tty server's timer
// table) counts the armed ones per group; without any, a return pays one
// relaxed load.
/// Armed timers of the groups whose tgid falls into each bucket: a group that
/// shares one with another is checked for nothing now and then, never missed.
const CPU_TIMER_BUCKETS: usize = 1024;
static CPU_TIMER_ARMED: [AtomicU32; CPU_TIMER_BUCKETS] = [const { AtomicU32::new(0) }; CPU_TIMER_BUCKETS];
/// Armed timers in all.
static CPU_TIMER_N: AtomicU32 = AtomicU32::new(0);
/// The group each CPU checked last, and when (`monotonic_ns`): the rate limit.
static CPU_TIMER_LAST: [Pad<(AtomicU32, AtomicU64)>; MAX_CPUS] = [const { Pad((AtomicU32::new(0), AtomicU64::new(0))) }; MAX_CPUS];
static CPU_TIMER_HOOK: AtomicUsize = AtomicUsize::new(0);
/// Checks closer together than this are skipped: CPU time is accounted at
/// dispatch granularity (a tick at most) anyway.
const CPU_TIMER_PERIOD_NS: u64 = 1_000_000;

/// POSIX-timer dequeue notification (`f(tgid, timerid) -> overrun`), run with
/// no locks held whenever an SI_TIMER signal is dequeued; its result is the
/// dequeued siginfo's `si_overrun`. Registered by the timer owner.
static TIMER_DEQUEUE_HOOK: AtomicUsize = AtomicUsize::new(0);

pub fn register_timer_dequeue_hook(f: fn(Pid, i32) -> i32) {
    TIMER_DEQUEUE_HOOK.store(f as usize, Ordering::Release);
}

/// Fill in a just-dequeued signal's late-bound fields: an SI_TIMER one gets
/// its timer's overrun count, latched at this dequeue (Linux reports the
/// overruns up to the dequeue, not up to the expiry that queued it). No
/// locks held.
pub fn finish_dequeued(mut info: task::SigInfo) -> task::SigInfo {
    if info.is_timer() {
        let h = TIMER_DEQUEUE_HOOK.load(Ordering::Acquire);
        if h != 0 {
            let f: fn(Pid, i32) -> i32 = unsafe { core::mem::transmute(h) };
            info.si_uid = f(current_tgid(), info.si_pid) as u32;
        }
    }
    info
}

/// Register the CPU-timer service (`f(tid)` fires the due CPU-clock timers of
/// `tid`'s thread group, task context).
pub fn register_cpu_timer_hook(f: fn(Pid)) {
    CPU_TIMER_HOOK.store(f as usize, Ordering::Release);
}

/// A timer on the CPU time of thread group `tgid` was armed, or disarmed. The
/// caller reports every change of every timer, once.
pub fn cpu_timers_note(tgid: Pid, armed: bool) {
    let b = &CPU_TIMER_ARMED[tgid as usize % CPU_TIMER_BUCKETS];
    if armed {
        b.fetch_add(1, Ordering::AcqRel);
        CPU_TIMER_N.fetch_add(1, Ordering::Release);
    } else {
        b.fetch_sub(1, Ordering::AcqRel);
        CPU_TIMER_N.fetch_sub(1, Ordering::Release);
    }
}

/// On the way back to user space: run the CPU-timer service if the current
/// thread's group has a CPU-clock timer armed.
#[inline]
pub fn cpu_timer_check() {
    if !cpu_timers_armed() { return; }
    cpu_timer_check_slow();
}

#[inline]
pub(crate) fn cpu_timers_armed() -> bool { CPU_TIMER_N.load(Ordering::Relaxed) != 0 }

#[inline(never)]
fn cpu_timer_check_slow() {
    let pid = current_pid();
    if pid == 0 { return; }
    let tgid = current_tgid();
    if CPU_TIMER_ARMED[tgid as usize % CPU_TIMER_BUCKETS].load(Ordering::Relaxed) == 0 { return; }
    let now = monotonic_ns();
    let (last_tgid, last) = &CPU_TIMER_LAST[unsafe { cpu_id() }.min(MAX_CPUS - 1)].0;
    if last_tgid.load(Ordering::Relaxed) == tgid && now.saturating_sub(last.load(Ordering::Relaxed)) < CPU_TIMER_PERIOD_NS { return; }
    last_tgid.store(tgid, Ordering::Relaxed);
    last.store(now, Ordering::Relaxed);
    let h = CPU_TIMER_HOOK.load(Ordering::Acquire);
    if h != 0 {
        let f: fn(Pid) = unsafe { core::mem::transmute(h) };
        f(pid);
    }
}

// ── Load averages (/proc/loadavg, sysinfo) ─────────────────────────────────
//
// Linux's exponentially-damped 1/5/15-minute averages of the number of
// runnable tasks, sampled every 5 s in FSHIFT-11 fixed point (`calc_load`)
// by the first CPU whose tick finds the time come: a CPU 0 that stands still
// (a virtual CPU the host does not run) must not put the sample off. The sample is lock-free: each CPU's queue length plus
// whether it is running a task (`cpuq::NR_QUEUED` / `cpuq::CURR`).
const FSHIFT: u32 = 11;
const FIXED_1: u64 = 1 << FSHIFT;
const LOAD_EXP: [u64; 3] = [1884, 2014, 2037]; // 1/exp(5s/1min), 5min, 15min
const LOAD_FREQ_NS: u64 = 5_000_000_000;
/// When the next sample is due (`monotonic_ns`).
static LOAD_NEXT_NS: AtomicU64 = AtomicU64::new(LOAD_FREQ_NS);
static AVENRUN: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static NR_RUNNING_SAMPLE: AtomicU32 = AtomicU32::new(0);

/// Runnable tasks right now: queued on a CPU or running on one.
pub fn nr_running() -> u32 {
    let mut n = 0u32;
    for c in 0..MAX_CPUS {
        n += cpuq::NR_QUEUED[c].load(Ordering::Relaxed)
            + (cpuq::CURR[c].load(Ordering::Relaxed) != 0) as u32;
    }
    n
}

/// Every CPU's tick: take the sample if it is due and no other CPU has.
fn calc_load_check() {
    let due = LOAD_NEXT_NS.load(Ordering::Relaxed);
    let now = monotonic_ns();
    if now < due { return; }
    // Late by whole periods: one sample, as nothing is known of the others.
    let next = (now / LOAD_FREQ_NS + 1) * LOAD_FREQ_NS;
    if LOAD_NEXT_NS.compare_exchange(due, next, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        calc_load_tick();
    }
}

fn calc_load_tick() {
    let active = (nr_running() as u64) * FIXED_1;
    NR_RUNNING_SAMPLE.store(active as u32 >> FSHIFT, Ordering::Relaxed);
    for (i, a) in AVENRUN.iter().enumerate() {
        let old = a.load(Ordering::Relaxed);
        let e = LOAD_EXP[i];
        let mut new = old * e + active * (FIXED_1 - e);
        if active >= old { new += FIXED_1 - 1; } // Linux rounds up while rising
        a.store(new / FIXED_1, Ordering::Relaxed);
    }
}

/// The 1/5/15-minute load averages, fixed point with `FSHIFT` (11) bits.
pub fn loadavg() -> [u64; 3] {
    [AVENRUN[0].load(Ordering::Relaxed), AVENRUN[1].load(Ordering::Relaxed),
     AVENRUN[2].load(Ordering::Relaxed)]
}

/// A `loadavg()` value as `sysinfo(2)`'s `loads[]` (SI_LOAD_SHIFT = 16).
pub const fn loadavg_si(v: u64) -> u64 { v << (16 - FSHIFT) }

/// A `loadavg()` value as /proc/loadavg prints it: (integer, hundredths),
/// rounded to the nearest hundredth as Linux's `LOAD_INT`/`LOAD_FRAC` with
/// the `FIXED_1/200` offset.
pub const fn loadavg_parts(v: u64) -> (u64, u64) {
    let v = v + FIXED_1 / 200;
    (v >> FSHIFT, ((v & (FIXED_1 - 1)) * 100) >> FSHIFT)
}

/// Live tasks (threads) in the system: /proc/loadavg's "R/T" total.
pub fn task_count() -> usize { RUN_QUEUE.lock().len() }

/// Up to 4 optional 100 Hz hooks run from the BSP timer IRQ (see
/// register_tick_hook). Audio owns one slot (its queue pump is load-bearing for
/// MAME sound latency — never regress it); K2 registers the poll-deadline hook.
const MAX_TICK_HOOKS: usize = 4;
static TICK_HOOKS: [core::sync::atomic::AtomicUsize; MAX_TICK_HOOKS] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; MAX_TICK_HOOKS];

/// Register a function to run on every BSP timer tick, in IRQ context.
/// The hook must be non-blocking (try_lock only, no sleeps) and fast.
/// Used by the audio server (queue pump) and the K2 poll-deadline waker.
/// Silently ignored past MAX_TICK_HOOKS registrations.
pub fn register_tick_hook(f: fn()) {
    for h in TICK_HOOKS.iter() {
        if h.compare_exchange(0, f as usize, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            return;
        }
    }
}

// ── Per-CPU tick watchdog ────────────────────────────────────────────────────
//
// The kernel runs with IRQs masked from syscall entry to exit, and every
// `spin::Mutex` in it is therefore an IRQ-off spinlock. A CPU that deadlocks
// on one, or loops forever in kernel mode, stops taking its own timer IRQ and
// produces no output at all; the machine either limps (a stuck AP) or freezes
// (a stuck BSP: TIMER_TICKS, tick hooks and every deadline stop). Both were
// observed as a silent whole-guest wedge with nothing on serial (2026-09-15,
// snd validation). Each CPU counts its own local ticks here; every
// `WD_SCAN_TICKS` of its own ticks it looks at every other online CPU's
// counter, and a counter that has not moved for `WD_STALL_SCANS` scans is
// reported once, then every `WD_REPEAT_SCANS`, on the raw UART (no lock, no
// allocation — this runs in IRQ context on whatever CPU is still alive).
// A CPU parked in `wfi`/`hlt` still ticks (the idle loop unmasks IRQs), so a
// frozen counter means "IRQs masked for seconds" or "this CPU's timer died",
// never "idle". Cost: one relaxed add per tick and a ≤8-slot scan twice a
// second.
static LOCAL_TICKS: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
/// `WD_SEEN[observer][target]`: the target's `LOCAL_TICKS` value at the
/// observer's last scan; `WD_AGE[observer][target]`: scans it has been
/// unchanged. Only the observer writes its own row.
static WD_SEEN: [[AtomicU32; MAX_CPUS]; MAX_CPUS] =
    [const { [const { AtomicU32::new(0) }; MAX_CPUS] }; MAX_CPUS];
static WD_AGE: [[AtomicU32; MAX_CPUS]; MAX_CPUS] =
    [const { [const { AtomicU32::new(0) }; MAX_CPUS] }; MAX_CPUS];
/// cpu0 only: the target's `irqctx::irq_count` at the last scan, and the scans it has been unchanged while cpu0 kicked it.
static WD_IRQ_SEEN: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
static WD_IRQ_AGE: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
const WD_SCAN_TICKS: u32 = 50;   // scan every 0.5 s of the observer's ticks
const WD_STALL_SCANS: u32 = 4;   // report after 2 s without a tick
const WD_REPEAT_SCANS: u32 = 20; // then every 10 s while it lasts
/// Syscall number being serviced on each CPU, `NO_SYSCALL` outside one.
/// Published by the dispatcher so the watchdog can name what a stuck CPU was
/// doing; two relaxed stores per syscall.
pub const NO_SYSCALL: u32 = u32::MAX;
static CUR_SYSCALL: [crate::Pad<AtomicU32>; MAX_CPUS] = [const { crate::Pad(AtomicU32::new(NO_SYSCALL)) }; MAX_CPUS];
/// Syscall number `cpu` is servicing (`NO_SYSCALL` outside one). For lockwatch.
pub fn syscall_on_cpu(cpu: usize) -> u32 { CUR_SYSCALL[cpu.min(MAX_CPUS - 1)].load(Ordering::Relaxed) }
/// PID running on `cpu` (0 = idle / in scheduler). For lockwatch.
/// True when task `pid` is currently running on a CPU other than the caller's.
pub(crate) fn pid_running_elsewhere(pid: u32) -> bool {
    if pid == 0 { return false; }
    let me = unsafe { cpu_id() } as usize;
    (0..MAX_CPUS).any(|c| c != me && CURRENT_PID[c].load(Ordering::Relaxed) == pid)
}
pub(crate) fn pid_on_cpu(cpu: usize) -> u32 { CURRENT_PID[cpu.min(MAX_CPUS - 1)].load(Ordering::Relaxed) }

/// Per-pid last syscall, `(pid << 32) | (nr << 1) | in_syscall`, indexed by
/// `pid & 1023` (pids are a sequential counter). The Ctrl-T dump prints it
/// for every task: a Running/Ready task that is "in" the same syscall on
/// every dump is a kernel-side yield-spin (the idle-CPU floor of 2026-09-16
/// was three of those), one that is "out" is a userland busy loop. One
/// relaxed store on entry and exit; the pid load is a per-CPU atomic.
static LAST_SYSCALL: [AtomicU64; 1024] = [const { AtomicU64::new(0) }; 1024];
/// Per-pid address of the user frame of the syscall in progress (same index
/// as `LAST_SYSCALL`): it lives on the task's kernel stack, so a blocked task's
/// `/proc/<pid>/syscall` reads its arguments, sp and pc from it.
static LAST_SYSCALL_FRAME: [AtomicUsize; 1024] = [const { AtomicUsize::new(0) }; 1024];

#[inline]
pub fn note_syscall_enter(number: usize, frame_ptr: usize) {
    let id = unsafe { cpu_id() }.min(MAX_CPUS - 1);
    CUR_SYSCALL[id].store(number as u32, Ordering::Relaxed);
    let pid = CURRENT_PID[id].load(Ordering::Relaxed);
    LAST_SYSCALL_FRAME[(pid as usize) & 1023].store(frame_ptr, Ordering::Relaxed);
    LAST_SYSCALL[(pid as usize) & 1023]
        .store(((pid as u64) << 32) | ((number as u64) << 1) | 1, Ordering::Relaxed);
    sysacct::enter(id);
}
/// `/proc/syscall_trace_pid`: the thread group whose path-taking syscalls are
/// logged (`[SCTRACE]`, console + klog) by `syscall::dispatch`; 0 = off.
pub static SCTRACE_TGID: AtomicU32 = AtomicU32::new(0);

/// What `/proc/<tid>/{wchan,syscall}` need of a task: `None` = no such task.
/// `blocked` is false for a running/ready task (Linux prints "0" / "running").
struct WaitView { blocked: bool, stopped: bool, blocked_on: Option<u32>, futex: bool,
                  nr: Option<u32>, frame: usize }

fn wait_view(tid: Pid) -> Option<WaitView> {
    for _ in 0..1000 {
        if let Some(rq) = RUN_QUEUE.try_lock() {
            let t = rq.find_pid(tid)?;
            let st = t.eff_state();
            let slot = LAST_SYSCALL[(tid as usize) & 1023].load(Ordering::Relaxed);
            let in_sc = (slot >> 32) as u32 == tid && slot & 1 != 0;
            return Some(WaitView {
                blocked: st == TaskState::Blocked,
                stopped: st == TaskState::Stopped,
                blocked_on: t.blocked_on,
                futex: t.blocked_futex != 0,
                nr: if in_sc { Some(((slot >> 1) & 0xffff) as u32) } else { None },
                frame: if in_sc { LAST_SYSCALL_FRAME[(tid as usize) & 1023].load(Ordering::Relaxed) } else { 0 },
            });
        }
        core::hint::spin_loop();
    }
    None
}

#[cfg(target_arch = "x86_64")]
mod scnr { pub const READ: [u32; 3] = [0, 19, 17]; pub const WRITE: [u32; 3] = [1, 20, 18];
    pub const POLL: [u32; 3] = [7, 23, 271]; pub const EPOLL: [u32; 3] = [232, 281, 441];
    pub const SLEEP: [u32; 2] = [35, 230]; pub const FUTEX: u32 = 202; pub const WAIT: [u32; 2] = [61, 247];
    pub const ACCEPT: [u32; 2] = [43, 288]; pub const RECV: [u32; 2] = [45, 47]; pub const SEND: [u32; 2] = [44, 46];
    pub const CONNECT: u32 = 42; pub const SIGWAIT: [u32; 3] = [34, 130, 128]; pub const FLOCK: u32 = 73;
    pub const PSELECT: u32 = 270; }
#[cfg(target_arch = "aarch64")]
mod scnr { pub const READ: [u32; 3] = [63, 65, 67]; pub const WRITE: [u32; 3] = [64, 66, 68];
    pub const POLL: [u32; 3] = [73, 72, 72]; pub const EPOLL: [u32; 3] = [22, 441, 441];
    pub const SLEEP: [u32; 2] = [101, 115]; pub const FUTEX: u32 = 98; pub const WAIT: [u32; 2] = [260, 95];
    pub const ACCEPT: [u32; 2] = [202, 242]; pub const RECV: [u32; 2] = [207, 212]; pub const SEND: [u32; 2] = [206, 211];
    pub const CONNECT: u32 = 203; pub const SIGWAIT: [u32; 3] = [133, 137, 133]; pub const FLOCK: u32 = 32;
    pub const PSELECT: u32 = 72; }

/// `/proc/<tid>/wchan`: Linux semantics (the kernel function a blocked task
/// sleeps in, "0" when it is running or runnable). LeandrOS has no kernel
/// symbolization at the sleep site, so the name is a stable one per wait kind:
/// the Linux function that waits for that kind of event, chosen from the wait
/// primitive (futex / poll channel / port) refined by the blocking syscall.
pub fn proc_wchan(tid: Pid) -> Option<&'static str> {
    let v = wait_view(tid)?;
    if v.stopped { return Some("do_signal_stop"); }
    if !v.blocked { return Some("0"); }
    let n = v.nr.unwrap_or(u32::MAX);
    let is = |l: &[u32]| l.contains(&n);
    Some(if v.futex || n == scnr::FUTEX { "futex_wait_queue" }
        else if is(&scnr::EPOLL) { "do_epoll_wait" }
        else if is(&scnr::SLEEP) { "hrtimer_nanosleep" }
        else if is(&scnr::POLL) || n == scnr::PSELECT { "do_sys_poll" }
        else if is(&scnr::WAIT) { "do_wait" }
        else if is(&scnr::SIGWAIT) { "do_sigtimedwait" }
        else if is(&scnr::ACCEPT) { "inet_csk_accept" }
        else if is(&scnr::RECV) { "sock_recvmsg" }
        else if is(&scnr::SEND) { "sock_sendmsg" }
        else if n == scnr::CONNECT { "inet_stream_connect" }
        else if n == scnr::FLOCK { "flock_lock_inode_wait" }
        else if is(&scnr::READ) { "vfs_read" }
        else if is(&scnr::WRITE) { "vfs_write" }
        else if v.blocked_on == Some(POLL_WAIT_CHANNEL) { "do_sys_poll" }
        else if v.blocked_on == Some(KWAIT_CHANNEL) { "kwait_event" }
        else if v.blocked_on.is_some() { "ipc_wait_reply" }
        else { "schedule" })
}

/// `/proc/<tid>/syscall`: "running" for a running/runnable task, "nr a0..a5
/// sp pc" (decimal nr, 0x-hex rest) for one blocked in a syscall, and
/// "-1 sp pc" for one blocked outside a syscall (sp/pc are unknown there and
/// print as 0x0, a page-in or fault wait has no syscall frame).
pub fn proc_syscall(tid: Pid) -> Option<alloc::string::String> {
    use core::fmt::Write;
    let v = wait_view(tid)?;
    let mut s = alloc::string::String::new();
    if !v.blocked && !v.stopped { s.push_str("running\n"); return Some(s); }
    match v.nr {
        Some(nr) if v.frame != 0 => {
            let f = unsafe { core::ptr::read_volatile(v.frame as *const context::UserFrame) };
            #[cfg(target_arch = "x86_64")]
            let (a, sp, pc) = ([f.rdi, f.rsi, f.rdx, f.r10, f.r8, f.r9], f.rsp, f.rip);
            #[cfg(target_arch = "aarch64")]
            let (a, sp, pc) = ([f.x[0], f.x[1], f.x[2], f.x[3], f.x[4], f.x[5]], f.sp_el0, f.elr_el1);
            let _ = write!(s, "{}", nr);
            for x in a { let _ = write!(s, " {:#x}", x); }
            let _ = write!(s, " {:#x} {:#x}\n", sp, pc);
        }
        _ => s.push_str("-1 0x0 0x0\n"),
    }
    Some(s)
}

/// Tag the current syscall with a 12-bit census sub-key (lane rddsys: the
/// ioctl request), carried in bits 16..28 of the per-CPU syscall number so it
/// follows the task across switches with `sc_saved`. The syscall's time is
/// then also recorded under pseudo nr `sysacct::NR_SUB_BASE | sub`.
#[inline]
pub fn note_syscall_subkey(sub: u32) {
    let id = unsafe { cpu_id() }.min(MAX_CPUS - 1);
    let nr = CUR_SYSCALL[id].load(Ordering::Relaxed);
    if nr != NO_SYSCALL && sub & 0xfff != 0 {
        CUR_SYSCALL[id].store((nr & 0xffff) | ((sub & 0xfff) << 16), Ordering::Relaxed);
    }
}
/// Syscall exit; `ret` is the value going back to user space (the census
/// counts returns of 0 per syscall, see `sysacct`).
#[inline]
pub fn note_syscall_exit(ret: isize) {
    let id = unsafe { cpu_id() }.min(MAX_CPUS - 1);
    // Only this CPU writes its entry, and not from an interrupt: no locked instruction needed.
    let nr = CUR_SYSCALL[id].load(Ordering::Relaxed);
    if nr != NO_SYSCALL {
        CUR_SYSCALL[id].store(NO_SYSCALL, Ordering::Relaxed);
        sysacct::exit(id, CURRENT_TGID[id].load(Ordering::Relaxed), nr, ret);
    }
    let pid = CURRENT_PID[id].load(Ordering::Relaxed);
    let slot = &LAST_SYSCALL[(pid as usize) & 1023];
    let v = slot.load(Ordering::Relaxed);
    if (v >> 32) as u32 == pid { slot.store(v & !1, Ordering::Relaxed); }
}

/// Largest `elapsed` (in 10 ms ticks) a busy CPU's timer interrupt reported
/// since the last [`take_late_tick_max`]: the longest IRQ-masked stretch.
static LATE_TICK_MAX: AtomicU64 = AtomicU64::new(0);

/// Read and reset [`LATE_TICK_MAX`], in milliseconds (`/proc/sysstat`).
pub fn take_late_tick_max_ms() -> u64 { LATE_TICK_MAX.swap(0, Ordering::Relaxed) * 10 }

/// Longest single address-space hold taken by munmap since the last read, in
/// microseconds (`/proc/sysstat` `as_hold_max_us`).
static AS_HOLD_MAX_US: AtomicU64 = AtomicU64::new(0);
pub fn note_as_hold_ns(ns: u64) { AS_HOLD_MAX_US.fetch_max(ns / 1000, Ordering::Relaxed); }
pub fn take_as_hold_max_us() -> u64 { AS_HOLD_MAX_US.swap(0, Ordering::Relaxed) }

/// Local tick count of `cpu` (for tests and the monitor: a live CPU's count
/// advances at the tick rate).
pub fn local_ticks(cpu: usize) -> u32 {
    LOCAL_TICKS[cpu.min(MAX_CPUS - 1)].load(Ordering::Relaxed)
}

/// Set by reboot(2) (kernel/src/power.rs) once the machine is being halted,
/// powered off or reset: the CPU doing it masks its interrupts for good, so
/// the stall watchdog must stop reporting it as wedged.
static SYSTEM_DOWN: AtomicBool = AtomicBool::new(false);
pub fn mark_system_down() { SYSTEM_DOWN.store(true, Ordering::Release); }
pub fn system_down() -> bool { SYSTEM_DOWN.load(Ordering::Acquire) }

// ── NMI stall probe (x86_64) ─────────────────────────────────────────────────
//
// A CPU with IRQs masked cannot be asked anything, except through an NMI.
// When the watchdog reports a stalled CPU it sends it one (`arch_send_nmi`;
// a no-op on AArch64); the NMI handler (arch idt.rs `exc_nmi`) records the
// interrupted RIP, RSP, RFLAGS, CS and up to eight frame-pointer return
// addresses here, and the observer prints them under the `[WDOG]` line:
//   [WDOG]   cpu2 NMI sample: kernel RIP=0x... RSP=0x... IF=0 bt: 0x... 0x...
// which names the code that holds the CPU deaf (resolve with
// `llvm-addr2line -fe <kernel ELF>` or `nm -n`). Lane nvstall, 2026-10-09.
static NMI_REQ: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
static NMI_SEQ: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// rip, rsp, rflags, cs, n_bt, bt[0..8]
static NMI_DATA: [[AtomicU64; 13]; MAX_CPUS] = [const { [const { AtomicU64::new(0) }; 13] }; MAX_CPUS];

/// NMI handler: was this NMI the watchdog's probe for `cpu`? (Consumes it.)
pub fn nmi_probe_take(cpu: usize) -> bool {
    NMI_REQ[cpu.min(MAX_CPUS - 1)].swap(false, Ordering::AcqRel)
}

/// NMI handler: publish where `cpu` was. Atomics only.
pub fn nmi_probe_record(cpu: usize, rip: u64, rsp: u64, rflags: u64, cs: u64, bt: &[u64]) {
    let c = cpu.min(MAX_CPUS - 1);
    let d = &NMI_DATA[c];
    d[0].store(rip, Ordering::Relaxed);
    d[1].store(rsp, Ordering::Relaxed);
    d[2].store(rflags, Ordering::Relaxed);
    d[3].store(cs, Ordering::Relaxed);
    let n = bt.len().min(8);
    d[4].store(n as u64, Ordering::Relaxed);
    for i in 0..n { d[5 + i].store(bt[i], Ordering::Relaxed); }
    NMI_SEQ[c].fetch_add(1, Ordering::Release);
}

/// Ask stalled `cpu` for an NMI sample and print it (watchdog context, raw
/// UART). Waits at most ~2 ms for the sample.
fn nmi_probe(cpu: usize) {
    extern "C" {
        fn arch_send_nmi(cpu: usize) -> bool;
        fn arch_serial_putc(c: u8);
        fn print_number(n: u32);
        fn print_hex(n: usize);
    }
    fn s(msg: &str) { wdog_kl(msg.as_bytes()); for &b in msg.as_bytes() { unsafe { arch_serial_putc(b) } } }
    fn pn(v: u32) { wdog_kl_num(v as u64, 10); unsafe { print_number(v) } }
    fn ph(v: usize) { wdog_kl_num(v as u64, 16); unsafe { print_hex(v) } }
    let seq0 = NMI_SEQ[cpu].load(Ordering::Acquire);
    NMI_REQ[cpu].store(true, Ordering::Release);
    if !unsafe { arch_send_nmi(cpu) } {
        NMI_REQ[cpu].store(false, Ordering::Release);
        return;
    }
    let t0 = monotonic_ns();
    while NMI_SEQ[cpu].load(Ordering::Acquire) == seq0 {
        if monotonic_ns().wrapping_sub(t0) > 2_000_000 {
            NMI_REQ[cpu].store(false, Ordering::Release);
            s("[WDOG]   cpu"); pn(cpu as u32); s(" NMI sample: no answer in 2 ms\n");
            return;
        }
        core::hint::spin_loop();
    }
    let d = &NMI_DATA[cpu];
    let cs = d[3].load(Ordering::Relaxed);
    s("[WDOG]   cpu"); pn(cpu as u32);
    s(if cs & 3 == 0 { " NMI sample: kernel RIP=" } else { " NMI sample: USER RIP=" });
    ph(d[0].load(Ordering::Relaxed) as usize);
    s(" RSP="); ph(d[1].load(Ordering::Relaxed) as usize);
    s(if d[2].load(Ordering::Relaxed) & (1 << 9) != 0 { " IF=1" } else { " IF=0" });
    let n = d[4].load(Ordering::Relaxed).min(8) as usize;
    if n != 0 {
        s(" bt:");
        for i in 0..n { s(" "); ph(d[5 + i].load(Ordering::Relaxed) as usize); }
    }
    s("\n");
}

/// `wdog.selftest=1` (kernel command line): cpu1 stalls once, IRQs masked,
/// at its 3000th local tick (~30 s after boot) until the watchdog has
/// reported it (at most 20 s; the watchdog counts the observers' timer
/// interrupts, which run slower than real time under TCG), so the boot log
/// shows what a real stall report looks like — the `[WDOG]` line and, on
/// x86_64, an NMI sample whose RIP is in `wdog_selftest_stall`. 0 = off.
static WDOG_SELFTEST_TICK: AtomicU32 = AtomicU32::new(0);
static WDOG_SELFTEST_SEEN: AtomicBool = AtomicBool::new(false);
static WDOG_SELFTEST_FOREVER: AtomicBool = AtomicBool::new(false);
pub fn wdog_selftest_arm() { WDOG_SELFTEST_TICK.store(3000, Ordering::Relaxed); }
/// `wdog.selftest=2`: cpu1 stalls with IRQs masked and is never released, to
/// prove the hardware-watchdog stall -> reset path on real boards.
pub fn wdog_selftest_arm_forever() {
    WDOG_SELFTEST_FOREVER.store(true, Ordering::Relaxed);
    wdog_selftest_arm();
}

#[inline(never)]
fn wdog_selftest_stall() {
    extern "C" { fn arch_serial_putc(c: u8); }
    if WDOG_SELFTEST_FOREVER.load(Ordering::Relaxed) {
        for &b in b"\n[WDOG] selftest: cpu1 stalls with IRQs masked FOREVER (wdog.selftest=2); expect a hardware-watchdog reset\n" {
            unsafe { arch_serial_putc(b) }
        }
        // The tick may have interrupted the idle loop: the CPU stays flagged idle then, and `wdog_irq_age_secs` must tell.
        loop { core::hint::spin_loop(); }
    }
    for &b in b"\n[WDOG] selftest: cpu1 stalls with IRQs masked until reported (wdog.selftest=1)\n" {
        unsafe { arch_serial_putc(b) }
    }
    let t0 = monotonic_ns();
    while !WDOG_SELFTEST_SEEN.load(Ordering::Acquire) && monotonic_ns().wrapping_sub(t0) < 20_000_000_000 {
        core::hint::spin_loop();
    }
}

/// Hardware-watchdog policy hook (rpi5 PM watchdog, lane piwdt): run by
/// cpu0's `watchdog_scan` every 0.5 s, in IRQ context, before the
/// system-down check (shutdown with a live cpu0 keeps feeding). It decides
/// from [`wdog_tick_age_secs`] / [`cpu_idle`] whether to feed; it must take no
/// blocking lock. 0 = none registered (every other board).
static HW_WDOG_HOOK: AtomicUsize = AtomicUsize::new(0);
pub fn set_hw_watchdog_hook(f: fn()) { HW_WDOG_HOOK.store(f as usize, Ordering::Release); }
/// Seconds since `cpu` last took a timer tick, as cpu0's watchdog scans saw
/// it (0.5 s resolution; 0 for cpu0 itself and out-of-range ids).
pub fn wdog_tick_age_secs(cpu: usize) -> u32 {
    if cpu == 0 || cpu >= MAX_CPUS { return 0; }
    WD_AGE[0][cpu].load(Ordering::Relaxed).saturating_mul(WD_SCAN_TICKS) / 100
}
/// Seconds for which `cpu` took no interrupt at all although cpu0 kicked it twice a second (`watchdog_scan` does that to a CPU
/// without ticks for 2 s). An idle CPU whose timer sleeps answers the kick; one that hangs with interrupts masked, in an
/// interrupt handler above the idle loop for example, does not.
pub fn wdog_irq_age_secs(cpu: usize) -> u32 {
    if cpu == 0 || cpu >= MAX_CPUS { return 0; }
    WD_IRQ_AGE[cpu].load(Ordering::Relaxed).saturating_mul(WD_SCAN_TICKS) / 100
}
/// True while `cpu` is in its idle loop, or in an interrupt it took there.
pub fn cpu_idle(cpu: usize) -> bool {
    cpu < MAX_CPUS && IDLE_SINCE[cpu].load(Ordering::Relaxed) != 0
}
/// `wdog.klog=1` (kernel command line): the `[WDOG]` stall report and the NMI sample also go to
/// the persistent klog, flushed (polled, try-lock) once per stall episode, so a hang on a box
/// with no serial port still leaves the report on the stick.
static WDOG_KLOG: AtomicBool = AtomicBool::new(false);
pub fn wdog_klog_enable() { WDOG_KLOG.store(true, Ordering::Relaxed); }

fn wdog_kl(b: &[u8]) {
    extern "C" { fn klog_write_only(s: *const u8, len: usize); }
    if WDOG_KLOG.load(Ordering::Relaxed) { unsafe { klog_write_only(b.as_ptr(), b.len()) } }
}
fn wdog_kl_num(mut v: u64, base: u64) {
    if !WDOG_KLOG.load(Ordering::Relaxed) { return; }
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop { i -= 1; buf[i] = b"0123456789abcdef"[(v % base) as usize]; v /= base; if v == 0 { break; } }
    if base == 16 { wdog_kl(b"0x"); }
    wdog_kl(&buf[i..]);
}

/// The watchdog has reported the CPU, which has not ticked since.
static WD_TOLD: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];

/// A CPU that the watchdog had reported ticks again: how long it was silent, and what the first interrupt found it doing. A loop
/// that keeps interrupts masked is found where it opens them, the same place each time; a CPU that the host had paused, anywhere.
fn watchdog_over(id: usize, t: wedge::LateTick) {
    extern "C" { fn arch_serial_putc(c: u8); }
    let put = |b: u8| if wedge::enabled() { wedge::raw_str(core::str::from_utf8(&[b]).unwrap_or("?")) } else { unsafe { arch_serial_putc(b) } };
    let s = |m: &str| { wdog_kl(m.as_bytes()); for &b in m.as_bytes() { put(b) } };
    let n = |v: u64| { wdog_kl_num(v, 10); wedge::fmt_dec(v, &mut |b| put(b)) };
    s("\n[WDOG] cpu"); n(id as u64); s(" ticks again after "); n(t.gap_ms); s(" ms: pid="); n(t.pid as u64);
    if t.idle { s(" (idle)"); }
    if t.pc != 0 { s(" interrupted at "); wdog_kl_num(t.pc, 16); wedge::fmt_hex(t.pc, &mut |b| put(b)); }   // aarch64 keeps it
    if let Some(ms) = t.stolen_ms { s(", taken by the host for "); n(ms); s(" ms"); }
    if let Some(ms) = t.due_ms { s(", timer due for "); n(ms); s(" ms"); }
    if let Some(ms) = t.ran_ms { s(", executed for "); n(ms); s(" ms"); }
    if t.idle_ms > 0 { s(", idle for "); n(t.idle_ms); s(" ms"); }
    if let Some(ms) = t.open_ms { s(", waited with interrupts open for "); n(ms); s(" ms"); }
    if let Some(h) = t.by_host() { s(if h { ", host 1" } else { ", host 0" }); }
    s("\n");
}

fn watchdog_scan(me: usize) {
    if me == 0 {
        let h = HW_WDOG_HOOK.load(Ordering::Acquire);
        if h != 0 { let f: fn() = unsafe { core::mem::transmute(h) }; f(); }
    }
    if SYSTEM_DOWN.load(Ordering::Acquire) { return; }
    extern "C" {
        fn arch_serial_putc(c: u8);
        fn print_number(n: u32);
        fn print_hex(n: usize);
    }
    // With wedge diagnostics on (rpi5), straight to the UART: the console
    // stage and its OUTBOX lock may be exactly what the stalled CPU holds.
    fn s(msg: &str) { wdog_kl(msg.as_bytes()); if wedge::enabled() { wedge::raw_str(msg) } else { for &b in msg.as_bytes() { unsafe { arch_serial_putc(b) } } } }
    fn pn(v: u32) { wdog_kl_num(v as u64, 10); if wedge::enabled() { wedge::raw_dec(v as u64) } else { unsafe { print_number(v) } } }
    fn ph(v: usize) { wdog_kl_num(v as u64, 16); if wedge::enabled() { wedge::raw_hex(v as u64) } else { unsafe { print_hex(v) } } }
    wedge::scan_slots();
    let n = active_cpu_count();
    // Pass 1: age every other CPU's counter as seen from here.
    for j in 0..n {
        if j == me { continue; }
        let cur = LOCAL_TICKS[j].load(Ordering::Relaxed);
        if cur != WD_SEEN[me][j].load(Ordering::Relaxed) {
            WD_SEEN[me][j].store(cur, Ordering::Relaxed);
            WD_AGE[me][j].store(0, Ordering::Relaxed);
        } else {
            let age = WD_AGE[me][j].load(Ordering::Relaxed).wrapping_add(1);
            WD_AGE[me][j].store(age, Ordering::Relaxed);
        }
        if me == 0 {
            let irqs = irqctx::irq_count(j);
            let kicked = WD_AGE[0][j].load(Ordering::Relaxed) > WD_STALL_SCANS;
            let same = irqs == WD_IRQ_SEEN[j].load(Ordering::Relaxed);
            WD_IRQ_SEEN[j].store(irqs, Ordering::Relaxed);
            WD_IRQ_AGE[j].store(if same && kicked { WD_IRQ_AGE[j].load(Ordering::Relaxed).saturating_add(1) } else { 0 }, Ordering::Relaxed);
        }
    }
    // Pass 2: report. Only the lowest-numbered CPU that saw everything below
    // it tick in this scan speaks, so a stall is one line per period rather
    // than one per surviving CPU; if every lower CPU is stalled too, this
    // one reports them all.
    for k in 0..me {
        if WD_AGE[me][k].load(Ordering::Relaxed) == 0 { return; }
    }
    for j in 0..n {
        if j == me { continue; }
        let age = WD_AGE[me][j].load(Ordering::Relaxed);
        if age < WD_STALL_SCANS { continue; }
        // Kick the silent CPU with a reschedule IPI on every scan. If it is
        // parked in `wfi` with a dead local timer (the HVF case: nothing else
        // ever wakes an idle CPU), the IPI runs its idle loop once, and the
        // `irq_window` there re-arms the timer via `arch_timer_check_alive`.
        // If it is spinning with IRQs masked the IPI just stays pending.
        unsafe { arch_send_resched_ipi(j); }
        if (age - WD_STALL_SCANS) % WD_REPEAT_SCANS != 0 { continue; }
        WD_TOLD[j].store(true, Ordering::Relaxed);
        s("\n[WDOG] cpu"); pn(j as u32);
        s(" took no timer tick for ~"); pn(age * WD_SCAN_TICKS / 100);
        s(" s (IRQs masked or timer dead): pid="); pn(CURRENT_PID[j].load(Ordering::Relaxed));
        // Name the process if the path table is free (try_lock: this is IRQ
        // context on a CPU that may itself be the one holding it).
        let tgid = CURRENT_TGID[j].load(Ordering::Relaxed);
        if let Some(t) = EXE_PATHS.try_lock() {
            if let Some(e) = t.get(tgid) {
                s(" ("); if let Ok(t) = core::str::from_utf8(e) { s(t) } s(")");
            }
        }
        let sc = CUR_SYSCALL[j].load(Ordering::Relaxed);
        if sc == NO_SYSCALL { s(" not in a syscall"); } else { s(" last syscall "); ph(sc as usize); }
        s(" preempt_disable="); pn(PREEMPT_DISABLE[j].load(Ordering::Relaxed));
        let want = lockwatch::wanted_by(j);
        if want != 0 {
            s(" spinning for "); s(lockwatch::name(want));
            match lockwatch::holder(want) {
                Some(h) => { s(" held by cpu"); pn(h as u32); }
                None => s(" (free now)"),
            }
        }
        wedge::wdog_extra(j);
        s(" local_ticks="); pn(WD_SEEN[me][j].load(Ordering::Relaxed));
        s(" (seen from cpu"); pn(me as u32); s(")\n");
        // Every tracked lock this CPU holds: the other half of a deadlock.
        for id in 1..lockwatch::N_LOCKS as u8 {
            if lockwatch::held_by(id, j) {
                s("[WDOG]   cpu"); pn(j as u32); s(" holds "); s(lockwatch::name(id)); s("\n");
            }
        }
        // Where exactly it is (x86_64: an NMI gets through masked IRQs).
        nmi_probe(j);
        if WDOG_KLOG.load(Ordering::Relaxed) {
            extern "C" { fn klog_flush_stall(); }
            unsafe { klog_flush_stall() }
        }
        if j == 1 { WDOG_SELFTEST_SEEN.store(true, Ordering::Release); }
    }
}

/// Emit the periodic `[TLBSTAT]` line. Off by default: raw UART writes from
/// the timer IRQ interleave with the serial console and break harnesses that
/// expect the shell prompt at the end of output.
const TLBSTAT_PRINT: bool = false;

/// `[TLBSTAT]` period: 10 s of 100 Hz ticks.
const TLBSTAT_PERIOD_TICKS: u64 = 1000;

/// Print the TLB-shootdown / CoW-promotion counters of `mm::paging::tlbstat`
/// as deltas over the last period, when there was real activity. BSP timer IRQ
/// only; raw UART, no locks.
fn tlbstat_tick(now: u64) {
    use mm::paging::tlbstat as ts;
    use core::sync::atomic::AtomicU64;
    extern "C" { fn arch_serial_putc(c: u8); }
    fn s(msg: &str) { for &b in msg.as_bytes() { unsafe { arch_serial_putc(b) } } }
    fn n(mut v: u64) {
        let mut buf = [0u8; 20]; let mut i = 0;
        if v == 0 { s("0"); return; }
        while v > 0 { buf[i] = b'0' + (v % 10) as u8; v /= 10; i += 1; }
        for j in (0..i).rev() { unsafe { arch_serial_putc(buf[j]) } }
    }
    const K: usize = 11;
    static PREV: [AtomicU64; K] = [const { AtomicU64::new(0) }; K];
    let cur: [&AtomicU64; K] = [&ts::FLUSHES, &ts::REMOTE_FLUSHES, &ts::IPIS, &ts::WAIT_NS,
        &ts::TIMEOUTS, &ts::SERVICED, &ts::COW_COPY, &ts::COW_COPY_NS, &ts::COW_REUSE,
        &ts::EXEC_PRE, &ts::EXEC_PRE_NS];
    let mut d = [0u64; K];
    for i in 0..K {
        let c = cur[i].load(Ordering::Relaxed);
        d[i] = c.wrapping_sub(PREV[i].swap(c, Ordering::Relaxed));
    }
    // Quiet on an idle system (a desktop still does a few flushes per
    // period): only periods with an exec, an ack timeout or a burst of CoW
    // copies are printed.
    if d[9] == 0 && d[4] == 0 && d[6] < 64 { return; }
    s("[TLBSTAT] t="); n(now / 100);
    s(" flush="); n(d[0]); s(" remote="); n(d[1]); s(" ipi="); n(d[2]);
    s(" wait_us="); n(d[3] / 1000); s(" wait_max_us="); n(ts::WAIT_MAX_NS.swap(0, Ordering::Relaxed) / 1000);
    s(" timeout="); n(d[4]); s(" serviced="); n(d[5]);
    s(" cow_copy="); n(d[6]); s(" cow_us="); n(d[7] / 1000);
    s(" cow_max_us="); n(ts::COW_COPY_MAX_NS.swap(0, Ordering::Relaxed) / 1000);
    s(" cow_reuse="); n(d[8]);
    s(" exec="); n(d[9]); s(" exec_pre_us="); n(d[10] / 1000);
    s(" exec_pre_max_us="); n(ts::EXEC_PRE_MAX_NS.swap(0, Ordering::Relaxed) / 1000);
    s("\n");
}

/// The other CPUs serve the timed waits when the BSP has not ticked for this long (two periods).
const BSP_LATE_NS: u64 = 20_000_000;

/// The local timer interrupt on this CPU.
///
/// `elapsed` is how many 10 ms ticks of real time the arch timer found had
/// passed since the last one it accounted — 1 for a tick that arrived on
/// time, more when the interrupt was late by whole intervals (a long
/// IRQ-masked stretch, a stalled vCPU, a lost timer edge re-armed by
/// `arch_timer_check_alive`), 0 for a spurious interrupt. `TIMER_TICKS`
/// advances by that amount, so it stays a count of real time and every
/// tick-based deadline in the kernel expires when it should, while the tick
/// hooks run once per interrupt: a catch-up is a jump, never a storm.
pub fn timer_tick_irq(elapsed: u64) {
    let id = unsafe { cpu_id() };
    // A tick late by whole intervals on a CPU that was not idle means it ran
    // that long with IRQs masked (an idle CPU's timer may legitimately sleep).
    if elapsed > 1 && id < MAX_CPUS && IDLE_SINCE[id].load(Ordering::Relaxed) == 0 {
        LATE_TICK_MAX.fetch_max(elapsed, Ordering::Relaxed);
    }
    let cpu = id.min(MAX_CPUS - 1);
    let (idle, now) = (cpu_idle(cpu), CURRENT_PID[cpu].load(Ordering::Relaxed));
    let pid = if now == 0 && !idle { LAST_RAN_PID[cpu].load(Ordering::Relaxed) } else { now };
    let stolen = unsafe { arch_steal_known(cpu) }.then(|| cpu_steal_ns(cpu));
    let late = wedge::tick_note(cpu, monotonic_ns(), pid, idle, stolen, cpu_idle_ns(cpu));
    if WD_TOLD[cpu].load(Ordering::Relaxed) {
        WD_TOLD[cpu].store(false, Ordering::Relaxed);
        if let Some(l) = late { watchdog_over(cpu, l); }
    }
    // The watchdog counts INTERRUPTS taken (is this CPU alive?), not time.
    let mine = LOCAL_TICKS[id.min(MAX_CPUS - 1)].fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    if mine % WD_SCAN_TICKS == 0 && id < MAX_CPUS {
        watchdog_scan(id);
    }
    softlockup_tick(id);
    if id == 1 && mine == WDOG_SELFTEST_TICK.load(Ordering::Relaxed) {
        wdog_selftest_stall();
    }
    calc_load_check();
    // Every CPU has its own local timer; only the BSP advances global time so
    // TIMER_TICKS keeps its 100 Hz meaning regardless of CPU count.
    if id == 0 {
        let before = TIMER_TICKS.fetch_add(elapsed, Ordering::Relaxed);
        if TLBSTAT_PRINT
            && before / TLBSTAT_PERIOD_TICKS != (before + elapsed) / TLBSTAT_PERIOD_TICKS
        {
            tlbstat_tick(before + elapsed);
        }
        for h in TICK_HOOKS.iter() {
            let hook = h.load(Ordering::Acquire);
            if hook != 0 {
                let f: fn() = unsafe { core::mem::transmute(hook) };
                f();
            }
        }
    } else if wedge::tick_age_ns(0, monotonic_ns()) > BSP_LATE_NS {
        // A timed wait is released by the one-shot timer of a CPU, and the BSP's tick is what catches a deadline that no CPU
        // with open interrupts is armed for: a CPU that found the pass taken (`percpu::deadline_service_enter`) leaves the
        // next deadline to the one that ran it. If that is the BSP and it now runs with interrupts masked (or its virtual
        // CPU does not run), every sleeper on every CPU would wait for it. So the others look instead.
        let next = timer_deadline_irq();
        if next != u64::MAX { unsafe { arch_timer_arm_deadline(next); } }
    }
    // Sync-wake kicks a waker on this CPU deferred (lane percpu): the tick
    // bounds the deferral even for a waker that neither blocks nor returns.
    percpu::flush_sync_kick();
    // Lane percpu: this CPU's next pick runs the tick balance.
    // Still due from the last tick: no pick happened here in between.
    if cpuq::BALANCE_DUE[id.min(MAX_CPUS - 1)].swap(true, Ordering::Relaxed) { cpuq::tick_without_pick(id.min(MAX_CPUS - 1)); }
    // ksync wakes an IRQ could not deliver, and hrtimers whose one-shot
    // interrupt was armed on a CPU that has not taken it yet (fallback: at
    // most one tick late). Each is one relaxed load when idle.
    service_deferred_kwakes();
    hrtimer::service(monotonic_ns());
    PREEMPT_NEEDED[id.min(MAX_CPUS - 1)].store(true, Ordering::Relaxed);
}

/// Suppress preemption on this CPU until the matching `preempt_enable*`.
///
/// Ticks still fire and tick hooks still run; only the context switch is
/// deferred.  Nests.  See [`PREEMPT_DISABLE`] for why the two are separable.
///
/// INVARIANT this creates, and the reason it is spelled out here: a section
/// that pairs `preempt_disable` with `irq_window` runs the **tick hooks on
/// this CPU with whatever locks that section holds**.  `virtio_gpu::submit`
/// holds `VIRTIO_GPU`, so every registered tick hook must stay `try_lock`-only
/// (a time-bounded `try_lock_spin` counts: it can stall, never deadlock)
/// and must never touch `VIRTIO_GPU` or the framebuffer console (`fb_flush`,
/// `println!`, `serial_print*`).  Hooks that need to log must use
/// `pci::serial_debug`, which writes the UART directly and takes no lock.
/// All four current hooks satisfy this — `drm_tick`, `poll_deadline_tick`,
/// `pipewire::tick_pump`, and the audio pump — and a new one that does not
/// would deadlock on a non-reentrant `spin::Mutex` against its own CPU.
#[inline]
pub fn preempt_disable() {
    let id = unsafe { cpu_id() }.min(MAX_CPUS - 1);
    if PREEMPT_DISABLE[id].fetch_add(1, Ordering::Relaxed) == 0 {
        PREEMPT_SECTION_SEQ[id].fetch_add(1, Ordering::Relaxed);
    }
}

/// Start a fresh preempt section for the soft-lockup detector. Only for a CPU
/// that halts waiting on a device (`park_until_irq`): it is idle, not locked up.
#[inline]
pub fn softlockup_touch() {
    let id = unsafe { cpu_id() }.min(MAX_CPUS - 1);
    PREEMPT_SECTION_SEQ[id].fetch_add(1, Ordering::Relaxed);
}

// ── Soft-lockup detector (lane usbladder, L8.2) ─────────────────────────────
//
// The tick watchdog above only sees a CPU that takes no timer interrupt. A CPU
// that spins inside ONE `preempt_disable` section and opens `irq_window`s
// (the USB mass-storage poll loop in a context that may not sleep) keeps
// ticking, so it looked alive while it held the CPU for the whole retry
// ladder. Each CPU therefore also counts, in its own tick, how many
// consecutive ticks found it inside the same preempt-disabled section
// (`PREEMPT_SECTION_SEQ` changes on every outermost `preempt_disable`), and
// reports after `SOFTLOCKUP_TICKS`, then every `SOFTLOCKUP_REPEAT_TICKS`.
static PREEMPT_SECTION_SEQ: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
static SOFTLOCKUP_SEEN_SEQ: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
static SOFTLOCKUP_STREAK: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
const SOFTLOCKUP_TICKS: u32 = 300;          // 3 s of 100 Hz ticks
const SOFTLOCKUP_REPEAT_TICKS: u32 = 1000;  // then every 10 s
fn softlockup_tick(id: usize) {
    let id = id.min(MAX_CPUS - 1);
    if PREEMPT_DISABLE[id].load(Ordering::Relaxed) == 0 {
        SOFTLOCKUP_STREAK[id].store(0, Ordering::Relaxed);
        return;
    }
    let seq = PREEMPT_SECTION_SEQ[id].load(Ordering::Relaxed);
    if SOFTLOCKUP_SEEN_SEQ[id].swap(seq, Ordering::Relaxed) != seq {
        SOFTLOCKUP_STREAK[id].store(0, Ordering::Relaxed);
        return;
    }
    let n = SOFTLOCKUP_STREAK[id].fetch_add(1, Ordering::Relaxed) + 1;
    if n < SOFTLOCKUP_TICKS || (n - SOFTLOCKUP_TICKS) % SOFTLOCKUP_REPEAT_TICKS != 0 { return; }
    if SYSTEM_DOWN.load(Ordering::Acquire) { return; }
    extern "C" { fn arch_serial_putc(c: u8); fn print_number(n: u32); fn print_hex(n: usize); }
    // Same sinks as the stall report: serial, plus the klog (flushed below) under `wdog.klog=1`.
    fn s(msg: &str) { wdog_kl(msg.as_bytes()); for &b in msg.as_bytes() { unsafe { arch_serial_putc(b) } } }
    fn pn(v: u32) { wdog_kl_num(v as u64, 10); unsafe { print_number(v) } }
    fn ph(v: usize) { wdog_kl_num(v as u64, 16); unsafe { print_hex(v) } }
    s("\n[WDOG] cpu"); pn(id as u32);
    s(" soft lockup: one preempt-disabled section for ~"); pn(n / 100);
    s(" s (ticks taken, no task switch): pid="); pn(CURRENT_PID[id].load(Ordering::Relaxed));
    let tgid = CURRENT_TGID[id].load(Ordering::Relaxed);
    if let Some(t) = EXE_PATHS.try_lock() {
        if let Some(e) = t.get(tgid) { s(" ("); wdog_kl(e); for &b in e { unsafe { arch_serial_putc(b) } } s(")"); }
    }
    let sc = CUR_SYSCALL[id].load(Ordering::Relaxed);
    if sc == NO_SYSCALL { s(" not in a syscall"); } else { s(" last syscall "); ph(sc as usize); }
    s("\n");
    if WDOG_KLOG.load(Ordering::Relaxed) {
        extern "C" { fn klog_flush_stall(); }
        unsafe { klog_flush_stall() }
    }
}

/// True while this CPU is inside a `preempt_disable` section (so an
/// `irq_window` here takes the tick but cannot switch tasks).
#[inline]
pub fn preempt_disabled() -> bool {
    let id = unsafe { cpu_id() }.min(MAX_CPUS - 1);
    PREEMPT_DISABLE[id].load(Ordering::Relaxed) != 0
}

/// Undo one `preempt_disable` and honour any tick that arrived meanwhile.
///
/// Only safe where a context switch is safe — i.e. no `spin::Mutex` is held.
/// A section that holds one wants [`preempt_enable_no_resched`].
#[inline]
pub fn preempt_enable() {
    let id = unsafe { cpu_id() }.min(MAX_CPUS - 1);
    PREEMPT_DISABLE[id].fetch_sub(1, Ordering::Relaxed);
    preempt_check();
}

/// Undo one `preempt_disable` WITHOUT resched-ing here.
///
/// For sections whose caller still holds a lock when the section ends — the
/// `virtio_gpu::submit` case, where `VIRTIO_GPU` is held by the caller, so
/// switching on the way out would be the very yield-under-the-mutex this
/// mechanism exists to avoid.  Nothing is lost: `PREEMPT_NEEDED` was left set,
/// so the next `preempt_check` — the next timer IRQ, ≤10 ms away, or the
/// syscall return path — performs the switch at a point where no lock is held.
#[inline]
pub fn preempt_enable_no_resched() {
    let id = unsafe { cpu_id() }.min(MAX_CPUS - 1);
    PREEMPT_DISABLE[id].fetch_sub(1, Ordering::Relaxed);
}

/// True if IRQs are masked on this CPU right now.
///
/// Lets a wait loop tell "I was entered from a syscall, IRQs are off, opening
/// a window is the whole point" from "I was entered with IRQs already on".
/// `irq_window()` ends by MASKING, so calling it in the latter case would hand
/// the caller back a CPU with interrupts off — a silent state change for the
/// boot paths (`kms::detect_and_configure`, the early console) that reach the
/// same code.
#[inline(always)]
pub fn irqs_masked() -> bool {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        let rflags: usize;
        core::arch::asm!("pushfq; pop {}", out(reg) rflags, options(nomem, preserves_flags));
        rflags & (1 << 9) == 0 // IF
    }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        let daif: usize;
        core::arch::asm!("mrs {}, daif", out(reg) daif, options(nomem, nostack, preserves_flags));
        daif & (1 << 7) != 0 // I
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    { true }
}

pub fn preempt_check() {
    if preempt_try() { return; }
    // Put off: the way back to user mode asks again, not only the next tick.
    let id = unsafe { cpu_id() }.min(MAX_CPUS - 1);
    if PREEMPT_NEEDED[id].load(Ordering::Relaxed) { rseq::resched_at_return(id); }
}

/// [`preempt_check`] without a second try: `false` = no switch is allowed here.
pub(crate) fn preempt_try() -> bool {
    let id = unsafe { cpu_id() };
    // Hot path is one relaxed load. When preemption is disabled the flag is
    // deliberately LEFT SET rather than swapped out: the tick is deferred to
    // the next check, never dropped.
    if PREEMPT_DISABLE[id.min(MAX_CPUS - 1)].load(Ordering::Relaxed) != 0 {
        return false;
    }
    // Holding a plain spin::Mutex disables preemption, as a spinlock does on
    // Linux; the tick is deferred the same way.
    if spinheld::held() != 0 { return false; }
    if PREEMPT_NEEDED[id.min(MAX_CPUS - 1)].swap(false, Ordering::Relaxed) {
        yield_now("preempt");
    }
    true
}

/// `preempt_check` for a vCPU thread about to enter its guest: that is its way out of the kernel, so a cgroup that has
/// used up its `cpu.max` stops it here.
pub fn preempt_check_vcpu() {
    preempt_check();
    cgcpu::throttle_resume();
}

/// Acquire exclusive access to the address space of `pid`'s thread-group
/// leader and return a raw pointer to it, with the run-queue lock
/// RELEASED.  Pair with `unlock_address_space`.
///
/// Servicing a fault or mutating mappings allocates, copies whole 4 KiB
/// pages, and can wait on TLB-shootdown acknowledgements.  Doing that
/// while holding RUN_QUEUE stalls every other CPU's scheduler loop and
/// convoys with the shootdown wait itself: a target CPU spinning on
/// RUN_QUEUE with IRQs masked can never take the shootdown IPI (see the
/// timeout note in arch/x86_64/src/paging.rs).  The per-address-space
/// `busy` flag keeps AddressSpace access exclusive without pinning the
/// scheduler.
///
/// Why handing out a raw pointer is sound:
///  * Every caller acts on behalf of a *running* member of the group, and
///    a leader must outlive its threads — each running thread's CR3/TTBR0
///    points into the leader's page tables, so a reaped leader would
///    already mean freed page tables in live use.
///  * Holders never yield or block while the flag is set (syscalls and
///    fault handlers run with IRQs masked, and no holder sleeps), so hold
///    times are bounded and spinning on `busy` cannot deadlock.
///  * `replace_address_space` (execve) waits for `busy` to clear before
///    dropping the displaced address space.
///
/// This does not re-check `closed`, and need not: `closed` is only set by
/// `close_address_space`, which runs once no slot holds the space (the
/// sole-user decision is taken under RUN_QUEUE). Both lookups here reach the
/// space through a slot of the calling group (the CPU fast path through
/// `CURRENT_AS`, cleared by the exit before the close; the slow path through
/// the member's own `address_space` field, read under RUN_QUEUE), so a caller
/// that finds a space this way is a live member and the space cannot have been
/// closed. A foreign observer holding only a `Weak` goes through
/// `acquire_foreign_as`, which does check `closed` under `busy`.
pub(crate) fn lock_leader_address_space(pid: Pid) -> Option<*mut mm::vmm::AddressSpace> {
    // Fast path: the running task's own address space (page faults, its own
    // mm syscalls — nearly every call), via the per-CPU slot, no RUN_QUEUE.
    // See `CURRENT_AS` for why the pointer is live here.
    let t0 = lockwatch::as_clock();
    let cpu = unsafe { cpu_id() };
    let tp0 = if prof::on() { unsafe { arch_monotonic_ns() } } else { 0 };
    if pid != 0 && CURRENT_PID[cpu].load(Ordering::Relaxed) == pid {
        let p = CURRENT_AS[cpu].load(Ordering::Acquire);
        if !p.is_null() {
            let as_ = unsafe { &*p };
            let mut spins: u32 = 0;
            loop {
                if as_.busy.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
                    lockwatch::note_wait(0);
                    lockwatch::note_hold(lockwatch::L_AS_BUSY, true);
                    lockwatch::note_as_acquired(t0, spins != 0);
                    if prof::on() {
                        let now = unsafe { arch_monotonic_ns() };
                        prof::asc(0, 1);
                        if spins != 0 { prof::asc(1, 1); prof::asc(2, now.saturating_sub(tp0)); }
                        prof::AS_T0[cpu.min(MAX_CPUS - 1)].store(now, Ordering::Relaxed);
                    }
                    return Some(p);
                }
                spins = spins.wrapping_add(1);
                if spins == 1 { lockwatch::note_wait(lockwatch::L_AS_BUSY); }
                // The holder may be waiting for this CPU's TLB flush (it
                // shares this address space, and IRQs are masked here).
                mm::paging::tlb_service_pending();
                core::hint::spin_loop();
            }
        }
    }
    let mut spins: u32 = 0;
    loop {
        {
            let mut rq = RUN_QUEUE.lock();
            // Every thread of a group holds the same `Arc` (see clone_thread),
            // so a thread's own reference is preferred: it stays valid
            // while the group is being torn down and the leader's slot may
            // already be gone. The leader lookup covers tasks created before
            // that (the leader itself, kernel-spawned tasks) and is the same
            // object anyway.
            let (tgid, own) = match rq.find_pid(pid) {
                Some(t) => (t.tgid, t.address_space.is_some()),
                None => { lockwatch::note_wait(0); return None; }
            };
            let holder = if own { rq.find_pid_mut(pid) } else { rq.find_pid_mut(tgid) };
            let leader = match holder { Some(l) => l, None => { lockwatch::note_wait(0); return None; } };
            let as_ = match leader.address_space.as_ref() { Some(a) => a, None => { lockwatch::note_wait(0); return None; } };
            if as_
                .busy
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                lockwatch::note_wait(0);
                lockwatch::note_hold(lockwatch::L_AS_BUSY, true);
                lockwatch::note_as_acquired(t0, spins != 0);
                // `as_` is a shared `&Arc<AddressSpace>` now (see
                // `Task::address_space`'s doc comment for why it's an `Arc`,
                // not a `Box`) — the cast to `*mut` is the same "exclusivity
                // comes from `busy`, not from the reference type" contract
                // this function already documents; nothing else observes
                // this pointer while `busy` is held.
                return Some(&**as_ as *const mm::vmm::AddressSpace as *mut mm::vmm::AddressSpace);
            }
        }
        // Another CPU holds the address space (fault, mm syscall, or fork
        // clone of the same process).  Retry with the run-queue lock
        // dropped so schedulers stay unblocked while we wait.
        spins = spins.wrapping_add(1);
        if spins == 1 { lockwatch::note_wait(lockwatch::L_AS_BUSY); }
        mm::paging::tlb_service_pending();
        core::hint::spin_loop();
    }
}

/// Release exclusive access taken by `lock_leader_address_space`.
pub(crate) unsafe fn unlock_address_space(as_ptr: *mut mm::vmm::AddressSpace) {
    if prof::on() {
        let c = cpu_id().min(MAX_CPUS - 1);
        let t = prof::AS_T0[c].load(Ordering::Relaxed);
        if t != 0 { prof::asc(3, arch_monotonic_ns().saturating_sub(t)); }
    }
    lockwatch::note_hold(lockwatch::L_AS_BUSY, false);
    lockwatch::note_as_released();
    (*as_ptr).lock_epoch.fetch_add(1, Ordering::Relaxed);
    (*as_ptr).busy.store(false, Ordering::Release);
}

pub fn handle_page_fault(addr: usize, is_write: bool) -> bool {
    if prof::on() {
        let t0 = unsafe { arch_monotonic_ns() };
        let kern = CUR_SYSCALL[unsafe { cpu_id() }.min(MAX_CPUS - 1)].load(Ordering::Relaxed) != NO_SYSCALL;
        let r = handle_page_fault_inner(addr, is_write);
        let dt = unsafe { arch_monotonic_ns() }.saturating_sub(t0);
        prof::fault(if kern { prof::F_KERN } else { prof::F_USER }, dt);
        if !r { prof::fault(prof::F_FAIL, dt); }
        return r;
    }
    handle_page_fault_inner(addr, is_write)
}

fn handle_page_fault_inner(addr: usize, is_write: bool) -> bool {
    // Faults taken from user mode (not inside a syscall) are charged as user
    // time; the census row `sysacct::NR_UFAULT` makes their cost visible.
    let id = unsafe { cpu_id() }.min(MAX_CPUS - 1);
    if CUR_SYSCALL[id].load(Ordering::Relaxed) != NO_SYSCALL {
        return page_fault(addr, is_write, false).is_ok();
    }
    let tgid = CURRENT_TGID[id].load(Ordering::Relaxed);
    let t0 = unsafe { arch_monotonic_ns() };
    let mut pages = 1;
    let r = page_fault_pages(addr, is_write, false, &mut pages).is_ok();
    sysacct::note_ns_n(tgid, sysacct::NR_UFAULT, unsafe { arch_monotonic_ns() }.saturating_sub(t0), pages);
    r
}

/// Fault in one page of the current process for a kernel access about to
/// happen (syscall-layer prefault), through the same path as a real fault —
/// so a file-backed page is read with the address space unlocked. Silent
/// on failure: the caller's own access reports the bad pointer.
pub fn prefault_user_page(addr: usize) -> bool {
    page_fault(addr, false, true).is_ok()
}

/// Why a page fault could not be served.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NoPage {
    /// The access is not allowed, or there is nothing to read the page from (the end of a file, a read error).
    Access,
    /// No memory for the page and nothing that can be ended for it, or this task is being killed.
    Memory,
}

/// [`prefault_user_page`] for an access the caller repeats only a few times (a hypervisor's pin): like a real access it
/// faults until the page is there and, for `write`, private. So without memory it waits, or the OOM policy decides.
/// False: the access is not allowed, nothing can be killed, or this task is being killed. May sleep: no spin lock held.
pub fn prefault_user_page_for(addr: usize, write: bool) -> bool { prefault_user_page_why(addr, write).is_ok() }

/// [`prefault_user_page_for`] of all pages of `len` bytes at `addr` (at least one byte), with the reason of a failure.
pub fn prefault_user_range_why(addr: usize, len: usize, write: bool) -> Result<(), NoPage> {
    let last = addr.checked_add(len.max(1) - 1).ok_or(NoPage::Access)?;
    let mut at = addr;
    loop {
        prefault_user_page_why(at, write)?;
        at = (at | (mm::buddy::PAGE_SIZE - 1)).wrapping_add(1);
        if at == 0 || at > last { return Ok(()); }
    }
}

fn prefault_user_page_why(addr: usize, write: bool) -> Result<(), NoPage> {
    loop {
        // Looked at before the first fault: a mapping whose pages were all put in when it was made (a private one of a file
        // that is not read page by page) takes no fault at all. `None`: the address space is going away.
        match with_current_address_space_mut(|a| a.user_prefix(addr, 1, write) == 1 && a.page_ready(addr, write)) {
            Some(false) => {}
            r => return r.map(|_| ()).ok_or(NoPage::Access),
        }
        if signal::fatal_signal_pending() { return Err(NoPage::Memory); }
        page_fault(addr, write, true)?;
    }
}

/// Pin the 2 MiB of the current address space from `va` on as one physical block ([`mm::vmm::AddressSpace::pin_user_block`],
/// which says for which memory) and run `f` on its address with the address space still locked. Memory that was not touched
/// yet gets a new block, unless free memory is short. `None`: there is no block, and nothing is pinned.
pub fn pin_user_block_with(va: usize, f: impl FnOnce(usize) -> u8) -> Option<u8> {
    use mm::vmm::{UserBlock, BLOCK_ORDER};
    let mut f = Some(f);
    let mut fresh = None;
    // The first round finds out whether memory is needed. It is taken and cleared with nothing locked.
    for _ in 0..2 {
        let r = with_current_address_space_mut(|a| match a.pin_user_block(va, &mut fresh) {
            UserBlock::Pinned(pa) => Ok(f.take().map(|f| f(pa))),
            other => Err(other),
        });
        match r {
            Some(Ok(r)) => { free_block(fresh); return r; }
            Some(Err(UserBlock::Untouched)) if fresh.is_none() => {}
            _ => break,
        }
        if mm::buddy::below_reserve(1 << BLOCK_ORDER) { break; }
        fresh = mm::memcg::alloc(BLOCK_ORDER, || mm::buddy::try_alloc_nodrain(BLOCK_ORDER));
        let Some(pa) = fresh else { break };
        unsafe { (mm::phys_to_virt(pa) as *mut u8).write_bytes(0, mm::buddy::PAGE_SIZE << BLOCK_ORDER); }
    }
    free_block(fresh);
    None
}
/// A block of [`pin_user_block_with`] that was not used.
fn free_block(b: Option<usize>) {
    if let Some(pa) = b { mm::buddy::free(pa, mm::vmm::BLOCK_ORDER); }
}

/// Pin `out.len()` consecutive user pages starting at the page-aligned `ptr` of the current
/// process for device DMA: each frame gets an extra `pageref` reference (it survives munmap and
/// exit until [`unpin_user_pages`]) and its physical address is stored in `out`. `write` means the
/// device will write into the pages: they must be private (copy-on-write broken) and in an
/// anonymous or tmpfs mapping. On failure nothing stays pinned and the caller falls back to the
/// bounce path (or reports the bad pointer through its own access).
pub fn pin_user_pages(ptr: usize, write: bool, out: &mut [u64]) -> bool {
    let ps = mm::buddy::PAGE_SIZE;
    if ptr & (ps - 1) != 0 || out.is_empty() { return false; }
    let mut done = 0usize;
    let mut retries = 0usize;
    while done < out.len() {
        let r = with_current_address_space_mut(|as_| {
            while done < out.len() {
                let va = ptr + done * ps;
                if write && !as_.vma_dma_ok(va) { return Err(None); }
                match as_.pin_user_page_dma(va, write) {
                    Some(p) => { out[done] = p as u64; done += 1; }
                    None => return Err(Some(va)),
                }
            }
            Ok(())
        });
        match r {
            Some(Ok(())) => return true,
            Some(Err(Some(va))) if retries < 4 => {
                // An absent file page: fault it in with the address space unlocked, then resume.
                retries += 1;
                let _ = prefault_user_page(va);
            }
            _ => { unpin_user_pages(&out[..done]); return false; }
        }
    }
    true
}

/// Drop the references taken by [`pin_user_pages`].
pub fn unpin_user_pages(pages: &[u64]) {
    for &p in pages { mm::vmm::unpin_user_page(p as usize); }
}

/// Make `[ptr, ptr+len)` of the current process safe for a kernel access:
/// every page present, and (unless `read_only`) no page still shared
/// copy-on-write. File-backed pages are read with the address space
/// UNLOCKED, through the real fault path: `prefault_range` stops at each
/// absent file page, the lock is dropped, the page is faulted in, and the
/// walk resumes after it. So no prefault ever holds `busy` across file I/O.
/// A page that cannot be populated (past EOF, bad address) is skipped and
/// left to the caller's own access to report.
pub fn prefault_current_range(ptr: usize, len: usize, read_only: bool) {
    if ptr == 0 || len == 0 { return; }
    let end = match ptr.checked_add(len) { Some(e) => e, None => return };
    let mut from = ptr;
    while from < end {
        let pid = current_pid();
        let next = with_address_space_mut(pid, |as_| {
            if read_only { as_.prefault_range_ro(from, end - from) }
            else { as_.prefault_range(from, end - from) }
        }).flatten();
        match next {
            None => return,
            Some(va) => {
                let _ = prefault_user_page(va);
                // The filesystem's sleeping page_mkwrite now, not inside the caller's copy.
                if !read_only && with_address_space_mut(pid, |as_| as_.wants_mkwrite(va)) == Some(true) { let _ = page_fault(va, true, true); }
                from = (va & !(mm::buddy::PAGE_SIZE - 1)) + mm::buddy::PAGE_SIZE;
            }
        }
    }
}

fn page_fault(addr: usize, is_write: bool, quiet: bool) -> Result<(), NoPage> { page_fault_pages(addr, is_write, quiet, &mut 1) }

/// `pages`: set to the number of pages a fault handled without I/O mapped. Read under the address-space lock: once that
/// is dropped, another fault on this CPU may have replaced `mm::vmm::fault_extra`.
fn page_fault_pages(addr: usize, is_write: bool, quiet: bool, pages: &mut u64) -> Result<(), NoPage> {
    fn print_str(s: &str) {
        extern "C" { fn arch_serial_putc(c: u8); }
        for &b in s.as_bytes() {
            unsafe { arch_serial_putc(b); }
        }
    }

    let pt0 = if prof::on() { unsafe { arch_monotonic_ns() } } else { 0 };
    let mut pk = prof::F_ANON;
    let pid = current_pid();
    FAULT_SIGBUS[unsafe { cpu_id() } % MAX_CPUS].store(false, Ordering::Relaxed);
    if pid == 0 { return Err(NoPage::Access); }
    // This fault's own, read before anything sleeps.
    let fault_pc = FAULT_PC[unsafe { cpu_id() } % MAX_CPUS].load(Ordering::Relaxed);

    // Service the fault under the per-address-space lock, not RUN_QUEUE:
    // the fault path allocates and may copy a full page, easily tens of
    // microseconds during fork/CoW storms, and pinning the scheduler lock
    // for that long stalls every other CPU (and convoys with shootdown
    // waits — see lock_leader_address_space).
    let as_ptr = match lock_leader_address_space(pid) {
        Some(p) => p,
        None => {
            // A thread that `exit_group` has already marked Zombie (its
            // reschedule IPI is in flight) must not be told to die again —
            // that would enter the group kill a second time and spin for
            // the first killer to leave its CPU while the first killer
            // spins for this one: the CPU wedge behind `[PF] no address
            // space for faulting task` + `[WDOG]`. Yield instead: the
            // scheduler's post-dispatch check reaps a Zombie the moment it
            // is off the CPU, so this never returns.
            let dying = RUN_QUEUE.lock().find_pid(pid)
                .map_or(false, |t| t.state == TaskState::Zombie);
            if dying {
                yield_now("page fault on a dying thread");
                loop { core::hint::spin_loop(); }
            }
            print_str("[PF] no address space for faulting task\n");
            return Err(NoPage::Access);
        }
    };
    // A file-backed page is read with the address space UNLOCKED: the read
    // is milliseconds of filesystem/device work, and holding `busy` across
    // it stalls every sibling thread's faults and mm syscalls (runqlock saw
    // one 1.5 s hold at session start). The file is pinned by an extra
    // reference for the duration; `install_file_fault` re-validates the VMA
    // after relocking, so a concurrent munmap/MAP_FIXED/mprotect costs at
    // most a retried access.
    let plan = unsafe { (*as_ptr).plan_user_page_fault(addr, is_write) };
    // A kill lets the thread finish the read or the wait below, as it does inside a system call.
    let _mark = (!matches!(plan, mm::vmm::FaultPlan::Done(_))).then(killunwind::FaultMark::new);
    let outcome = match plan {
        mm::vmm::FaultPlan::Done(f) => {
            // minflt: counted under `busy`, so the address space is ours.
            if matches!(f, mm::vmm::Fault::Handled) {
                let n = 1 + mm::vmm::fault_extra() as u64;
                *pages = n;
                let _ = with_current_slot(|s| {
                    if !s.mm_borrowed.load(Ordering::Relaxed) { unsafe { (*as_ptr).min_flt.fetch_add(n, Ordering::Relaxed); } }
                    s.minflt.fetch_add(n, Ordering::Relaxed)
                });
            }
            if pt0 != 0 { prof::asc(4, unsafe { arch_monotonic_ns() }.saturating_sub(prof::AS_T0[unsafe { cpu_id() }.min(MAX_CPUS - 1)].load(Ordering::Relaxed))); }
            unsafe { unlock_address_space(as_ptr); }
            f
        }
        mm::vmm::FaultPlan::Read(mut p) => {
            pk = prof::F_FILE;
            mm::vmm::file_retain(p.cap);
            unsafe { unlock_address_space(as_ptr); }
            let inject = pagein_eio_injected(pid);
            // A shared mapping of a memory-backed file needs its pages in the cache, not a copy of them.
            let mut filled = if inject { None } else { mm::vmm::file_fill(&p) };
            // No memory for even one page: the OOM policy below decides (it never aborts the kernel).
            if let Some(mut bounce) = if filled.is_some() { Some(alloc::vec::Vec::new()) } else { p.bounce() } {
            // Major only if the read reached a device: a page-cache hit (or
            // a memory-backed file) is a minor fault, as on Linux.
            let mut attempt = 0u32;
            let mut held: Option<mm::pagecache::Hold> = None;
            let f = loop {
            let io0 = current_block_reads();
            let got = if p.len == 0 { 0 } else if inject {
                -5 // EIO, injected (mm.pagein_eio=<comm>)
            } else if let Some(n) = filled.take() { n } else {
                if bounce.is_empty() {
                    match p.bounce() { Some(b) => bounce = b, None => break mm::vmm::Fault::Oom }
                }
                mm::vmm::file_read(p.cap, p.pos, bounce.as_mut_ptr(), p.len)
            };
            let major = current_block_reads() != io0;
            let (f, miss) = match lock_leader_address_space(pid) {
                Some(a) => {
                    let f = unsafe { (*a).install_file_fault(&p, &bounce, got) };
                    if matches!(f, mm::vmm::Fault::Handled) {
                        if major {
                            let _ = with_current_slot(|s| {
                                if !s.mm_borrowed.load(Ordering::Relaxed) { unsafe { (*a).maj_flt.fetch_add(1, Ordering::Relaxed); } }
                                s.majflt.fetch_add(1, Ordering::Relaxed)
                            });
                        } else {
                            let _ = with_current_slot(|s| {
                                if !s.mm_borrowed.load(Ordering::Relaxed) { unsafe { (*a).min_flt.fetch_add(1, Ordering::Relaxed); } }
                                s.minflt.fetch_add(1, Ordering::Relaxed)
                            });
                        }
                    }
                    let miss = unsafe { (*a).nocache_miss };
                    unsafe { unlock_address_space(a); }
                    (f, miss)
                }
                // Exiting meanwhile: retrying the access lands in the dying
                // path above.
                None => (mm::vmm::Fault::Handled, false),
            };
            // A shared page that is not in the page cache after the read: someone dropped the clean pages, so read it again and
            // hold it from now on until it is mapped.
            if !miss { break f; }
            if held.is_none() { held = mm::pagecache::hold(p.key, p.pos / mm::buddy::PAGE_SIZE as u64); }
            attempt += 1;
            // Or there is no memory to cache it with: that is for the OOM policy below, and the access is tried again after it.
            if attempt >= 3 && (mm::buddy::below_reserve(64)
                || (mm::memcg::on() && with_current_slot(|s| s.mem_refused.load(Ordering::Relaxed)).unwrap_or(0) != 0)) { break mm::vmm::Fault::Oom; }
            // Held, and never in the cache: the file system bypasses it, which is SIGBUS. Else it was invalidated each time (the
            // file changes on its server), or there was no hold to be had: the access is tried again, after any signal.
            if attempt >= 200 {
                break if held.as_ref().map_or(true, mm::pagecache::hold_seen) { mm::vmm::Fault::Handled } else { mm::vmm::Fault::Bus };
            }
            // A file in memory gets its page only this way, and memory may be back.
            if !inject { filled = mm::vmm::file_fill(&p); }
            yield_now("nocache_retry");
            };
            if let Some(h) = held { mm::pagecache::unhold(h); }
            drop(bounce);
            mm::vmm::file_release(p.cap);
            f
            } else {
                mm::vmm::file_release(p.cap);
                mm::vmm::Fault::Oom
            }
        }
        mm::vmm::FaultPlan::Mkwrite(p) => {
            // The file system's page_mkwrite may sleep (block allocation, ENOSPC): never with the address space locked.
            pk = prof::F_FILE;
            mm::vmm::file_retain(p.cap);
            unsafe { unlock_address_space(as_ptr); }
            let ok = mm::vmm::file_mkwrite_sleep(p.cap, p.pgoff);
            let f = if !ok { mm::vmm::Fault::Bus } else {
                match lock_leader_address_space(pid) {
                    Some(a) => {
                        let f = unsafe { (*a).finish_mkwrite(addr, &p) };
                        if matches!(f, mm::vmm::Fault::Handled) {
                            let _ = with_current_slot(|s| {
                                if !s.mm_borrowed.load(Ordering::Relaxed) { unsafe { (*a).min_flt.fetch_add(1, Ordering::Relaxed); } }
                                s.minflt.fetch_add(1, Ordering::Relaxed)
                            });
                        }
                        unsafe { unlock_address_space(a); }
                        f
                    }
                    None => mm::vmm::Fault::Handled,
                }
            };
            mm::vmm::file_release(p.cap);
            f
        }
        mm::vmm::FaultPlan::Vmo(mut p) => {
            pk = prof::F_VMO;
            unsafe { unlock_address_space(as_ptr); }
            let mut frames = [0usize; mm::vmm::VMO_FAULT_AROUND];
            let win_off = p.off - (p.page_va - p.win_va) as u64;
            let (mut n, mut nomem) = mm::vmm::vmo_pages(p.vmo, win_off, &mut frames[..p.win_n.min(mm::vmm::VMO_FAULT_AROUND)]);
            if n < p.win_n && p.page_va > p.win_va && n <= (p.page_va - p.win_va) / mm::buddy::PAGE_SIZE {
                // The batch ended before the page itself, at a hole that got no page: that says nothing about this one.
                for &f in &frames[..n] { mm::pageref::unref_or_free(f, 0); }
                p.win_va = p.page_va;
                p.win_n = 1;
                (n, nomem) = mm::vmm::vmo_pages(p.vmo, p.off, &mut frames[..1]);
            }
            let frames = &frames[..n];
            // No memory for the page itself: the OOM policy below, as for any other page. (The object's end and a full
            // tmpfs are SIGBUS.)
            if nomem && n <= (p.page_va - p.win_va) / mm::buddy::PAGE_SIZE {
                for &f in frames { mm::pageref::unref_or_free(f, 0); }
                mm::vmm::Fault::Oom
            } else { match lock_leader_address_space(pid) {
                Some(a) => {
                    let f = unsafe { (*a).install_vmo_fault(&p, frames) };
                    if matches!(f, mm::vmm::Fault::Handled) {
                        let _ = with_current_slot(|s| {
                            if !s.mm_borrowed.load(Ordering::Relaxed) { unsafe { (*a).min_flt.fetch_add(1, Ordering::Relaxed); } }
                            s.minflt.fetch_add(1, Ordering::Relaxed)
                        });
                    }
                    unsafe { unlock_address_space(a); }
                    f
                }
                None => {
                    for &f in frames { mm::pageref::unref_or_free(f, 0); }
                    mm::vmm::Fault::Handled
                }
            } }
        }
    };
    if pt0 != 0 { prof::fault(pk, unsafe { arch_monotonic_ns() }.saturating_sub(pt0)); }
    match outcome {
        mm::vmm::Fault::Handled => Ok(()),
        mm::vmm::Fault::Bus => {
            FAULT_SIGBUS[unsafe { cpu_id() } % MAX_CPUS].store(true, Ordering::Relaxed);
            Err(NoPage::Access)
        }
        mm::vmm::Fault::Oom => {
            // No frame for a user page: OOM policy (sched/src/oom.rs), then retry
            // the access. Nothing left to kill: pid 1 waits for memory to come
            // back; anyone else dies of the fault, as before.
            // A failed kernel-heap allocation (a multi-page PageVec directory or
            // written bitmap: one buddy block of order > 0) is also Fault::Oom,
            // but frames are not short, so the OOM policy says "retry" at once and
            // the same fault would come back forever. Bound that: the same task at
            // the same page failing again with frames available is retried a few
            // times, then fails like an OOM with nothing to kill.
            let over = if mm::memcg::on() { with_current_slot(|s| s.mem_refused.swap(0, Ordering::Relaxed)).unwrap_or(0) } else { 0 };
            // A killed thread that copies to or from user memory in the kernel gives the copy up (EFAULT) rather than wait for
            // the memory its own end sets free.
            if killunwind::on() && (quiet || uaccess::fixup(fault_pc).is_some()) && killunwind::leaving() { return Err(NoPage::Memory); }
            // A page the limit refused: that cgroup's own OOM killer.
            if over != 0 {
                if oom::on_memcg_oom(over as u16, (over >> 16) as usize) { return Ok(()); }
            } else if !mm::buddy::below_reserve(64) {
                mm::spare::refill();
                if oom_heap_retry(pid, addr) { yield_now("oom: heap retry"); return Ok(()); }
            } else if oom::on_fault_oom() { return Ok(()); }
            if current_tgid() == 1 { yield_now("oom: init waits"); return Ok(()); }
            if !quiet { report_segv(pid, addr, is_write); }
            Err(NoPage::Memory)
        }
        mm::vmm::Fault::Segv => {
            // A fault inside a fault-tolerant uaccess copy is an expected
            // EFAULT the arch handler resumes from, not a crash: say nothing
            // (it used to print "[PF] SEGV ... (kernel)" for every
            // errtrace probe of a non-pointer argument).
            let pc = FAULT_PC[unsafe { cpu_id() } % MAX_CPUS].load(Ordering::Relaxed);
            if !quiet && uaccess::fixup(pc).is_none() { report_segv(pid, addr, is_write); }
            Err(NoPage::Access)
        }
    }
}

/// Per-CPU streak of Fault::Oom with frames available: (tid, page, count, last ns).
static OOM_HEAP_STREAK: [[core::sync::atomic::AtomicU64; 4]; MAX_CPUS] =
    [const { [const { core::sync::atomic::AtomicU64::new(0) }; 4] }; MAX_CPUS];
/// Retries of one (task, page) heap-OOM fault before it fails.
const OOM_HEAP_RETRIES: u64 = 16;

/// May the heap-OOM fault of `pid` at `addr` be retried? False after
/// [`OOM_HEAP_RETRIES`] consecutive ones (within 1 s of each other) on this CPU.
fn oom_heap_retry(pid: Pid, addr: usize) -> bool {
    let s = &OOM_HEAP_STREAK[unsafe { cpu_id() } % MAX_CPUS];
    let now = unsafe { arch_monotonic_ns() };
    let (tid, page) = (pid as u64, (addr & !0xfff) as u64);
    let same = s[0].load(Ordering::Relaxed) == tid && s[1].load(Ordering::Relaxed) == page
        && now.saturating_sub(s[3].load(Ordering::Relaxed)) < 1_000_000_000;
    let n = if same { s[2].load(Ordering::Relaxed) + 1 } else { 1 };
    s[0].store(tid, Ordering::Relaxed); s[1].store(page, Ordering::Relaxed);
    s[2].store(n, Ordering::Relaxed); s[3].store(now, Ordering::Relaxed);
    n <= OOM_HEAP_RETRIES
}

/// The faulting PC, recorded by the arch fault handler just before it calls
/// `handle_page_fault`, so a refused fault can name the instruction.
static FAULT_PC: [core::sync::atomic::AtomicUsize; MAX_CPUS] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; MAX_CPUS];

/// Record the PC of the fault this CPU is about to resolve (user or kernel).
pub fn note_fault_pc(pc: usize) {
    FAULT_PC[unsafe { cpu_id() } % MAX_CPUS].store(pc, Ordering::Relaxed);
}

/// One line for a page fault the address space refused: which process, the
/// address and access, the PC (a kernel PC means a user pointer met inside a
/// syscall — the caller gets EFAULT or the task dies, see the arch handler),
/// and the VMA it hit or the ones either side of it. Until 2026-10-01 this
/// was a bare "returned false" that named nothing.
fn report_segv(pid: Pid, addr: usize, is_write: bool) {
    fn ps(s: &str) {
        extern "C" { fn arch_serial_putc(c: u8); }
        for &b in s.as_bytes() { unsafe { arch_serial_putc(b); } }
    }
    fn ph(n: usize) {
        let d = b"0123456789abcdef";
        let mut started = false;
        ps("0x");
        for i in (0..16).rev() {
            let c = d[(n >> (i * 4)) & 0xF];
            if c != b'0' || started || i == 0 { started = true; ps(unsafe { core::str::from_utf8_unchecked(&[c]) }); }
        }
    }
    fn pn(n: usize) {
        let mut buf = [0u8; 20]; let mut i = 0; let mut v = n;
        if v == 0 { ps("0"); return; }
        while v > 0 { buf[i] = b'0' + (v % 10) as u8; v /= 10; i += 1; }
        buf[..i].reverse();
        ps(unsafe { core::str::from_utf8_unchecked(&buf[..i]) });
    }
    fn pr(r: &mm::vmm::VmaRegion) {
        ph(r.start); ps("-"); ph(r.end);
        ps(" prot="); ph(r.prot as usize);
        ps(if r.lazy { " lazy" } else { " eager" });
        if r.cow { ps(" cow"); }
        if mm::vmm::is_file_backed(r.file_cap) { ps(" file+"); ph(r.file_off as usize); }
    }
    let pc = FAULT_PC[unsafe { cpu_id() } % MAX_CPUS].load(Ordering::Relaxed);
    let (tgid, state, owner, nthreads) = {
        let rq = RUN_QUEUE.lock();
        let (tgid, state) = rq.find_pid(pid).map(|t| (t.tgid, t.state as u32)).unwrap_or((pid, 9));
        let owner = rq.find_pid(tgid).map(|l| l.group_exit_owner).unwrap_or(u32::MAX as Pid);
        let mut n = 0usize;
        for i in rq.thread_slots(tgid) {
            if let Some(t) = rq.get(i) { if t.tgid == tgid { n += 1; } }
        }
        (tgid, state, owner, n)
    };
    ps("[PF] SEGV pid="); pn(pid as usize);
    ps(" tgid="); pn(tgid as usize);
    ps(" st="); pn(state as usize);
    ps(" thr="); pn(nthreads);
    ps(" exit_owner="); pn(owner as usize);
    // What the leader (main thread) last entered: an exiting process's main
    // thread sits in exit_group (0xe7 x86 / 0x5e arm) or in its atexit work.
    let l = LAST_SYSCALL[(tgid as usize) & 1023].load(Ordering::Relaxed);
    if (l >> 32) as u32 == tgid as u32 {
        ps(" leader_last="); ph(((l >> 1) & 0x7FFF_FFFF) as usize);
        ps(if l & 1 != 0 { "/in" } else { "/out" });
    }
    if let Some(t) = EXE_PATHS.try_lock() {
        if let Some(e) = t.get(tgid) {
            ps(" ("); ps(core::str::from_utf8(e).unwrap_or("?")); ps(")");
        }
    }
    ps(" addr="); ph(addr);
    ps(if is_write { " W" } else { " R" });
    ps(" pc="); ph(pc);
    ps(if pc >= 0xffff_0000_0000_0000 { " (kernel)" } else { " (user)" });
    if let Some(a) = lock_leader_address_space(pid) {
        let as_ = unsafe { &*a };
        let mut below: Option<&mm::vmm::VmaRegion> = None;
        let mut above: Option<&mm::vmm::VmaRegion> = None;
        let mut hit: Option<&mm::vmm::VmaRegion> = None;
        let mut n = 0usize;
        for r in as_.regions.iter().filter_map(|r| r.as_ref()) {
            n += 1;
            if addr >= r.start && addr < r.end { hit = Some(r); }
            else if r.end <= addr { if below.map_or(true, |b| r.end > b.end) { below = Some(r); } }
            else if above.map_or(true, |b| r.start < b.start) { above = Some(r); }
        }
        ps(" nvma="); pn(n);
        if pc < 0xffff_0000_0000_0000 {
            if let Some(r) = as_.regions.iter().filter_map(|r| r.as_ref()).find(|r| pc >= r.start && pc < r.end) {
                ps(" pc_in["); pr(r); ps("]");
            }
        }
        if let Some(r) = hit {
            ps(" in["); pr(r);
            let idx = ((addr & !(mm::buddy::PAGE_SIZE - 1)) - r.start) / mm::buddy::PAGE_SIZE;
            ps(" page="); ph(r.lazy_pages.get(idx).copied().unwrap_or(0));
            ps("]");
        } else {
            ps(" below["); if let Some(r) = below { pr(r); } ps("]");
            ps(" above["); if let Some(r) = above { pr(r); } ps("]");
        }
        unsafe { unlock_address_space(a); }
    } else {
        ps(" no-as");
    }
    ps("\n");
}

/// Set by `handle_page_fault` when the fault it refused was a file page past
/// end of file (SIGBUS, not SIGSEGV); consumed by the arch fault handler on
/// the same CPU, which runs straight on without rescheduling.
static FAULT_SIGBUS: [core::sync::atomic::AtomicBool; MAX_CPUS] =
    [const { core::sync::atomic::AtomicBool::new(false) }; MAX_CPUS];

/// True (once) if the page fault this CPU just failed to resolve was a
/// file-mapping access past end of file — deliver SIGBUS/BUS_ADRERR.
pub fn take_fault_sigbus() -> bool {
    FAULT_SIGBUS[unsafe { cpu_id() } % MAX_CPUS].swap(false, Ordering::Relaxed)
}

/// Number printers for the Ctrl-T dumps: raw UART only. The kernel's
/// print_number/print_hex go through serial_write_byte, which mirrors every
/// byte into the VT screen buffer under the VT lock — and the dumps run in
/// IRQ context holding RUN_QUEUE (and, for the buddy census, FREE_LISTS), so
/// a CPU holding the VT lock while waiting on either deadlocks with the dump
/// (observed: the census wedged all four CPUs at its first digit).
mod dump_raw {
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    extern "C" { fn arch_serial_putc_dump(c: u8); }
    /// Capture buffer for `dump_tasks`: the task rows are formatted into it
    /// while RUN_QUEUE is held and written to the (slow) UART only after the
    /// lock and IF are back, so a dump no longer freezes a one-CPU guest for
    /// the tens of ms the UART takes. Static (no allocation in IRQ context);
    /// the RUN_QUEUE holder is the only writer while CAP_ON is set. On
    /// overflow the buffer is flushed and the rest prints directly.
    const CAP_SIZE: usize = 96 * 1024;
    static mut CAP_BUF: [u8; CAP_SIZE] = [0; CAP_SIZE];
    static CAP_LEN: AtomicUsize = AtomicUsize::new(0);
    static CAP_ON: AtomicBool = AtomicBool::new(false);
    pub fn putc(c: u8) {
        if CAP_ON.load(Ordering::Acquire) {
            let n = CAP_LEN.load(Ordering::Relaxed);
            if n < CAP_SIZE {
                unsafe { (&raw mut CAP_BUF as *mut u8).add(n).write(c); }
                CAP_LEN.store(n + 1, Ordering::Relaxed);
                return;
            }
            flush();
            CAP_ON.store(false, Ordering::Release);
        }
        unsafe { arch_serial_putc_dump(c); }
    }
    /// Start capturing (caller holds RUN_QUEUE).
    pub fn capture_begin() { CAP_LEN.store(0, Ordering::Relaxed); CAP_ON.store(true, Ordering::Release); }
    /// Stop capturing and write what was captured to the UART.
    pub fn capture_end() {
        CAP_ON.store(false, Ordering::Release);
        flush();
    }
    fn flush() {
        let n = CAP_LEN.swap(0, Ordering::Relaxed);
        for i in 0..n { unsafe { arch_serial_putc_dump((&raw const CAP_BUF as *const u8).add(i).read()); } }
    }
    pub fn ph(n: usize) {
        let d = b"0123456789ABCDEF";
        for i in (0..16).rev() { putc(d[(n >> (i * 4)) & 0xF]); }
    }
    pub fn pn(n: u32) {
        if n == 0 { putc(b'0'); return; }
        let mut buf = [0u8; 10]; let mut i = 0; let mut v = n;
        while v > 0 { buf[i] = b'0' + (v % 10) as u8; v /= 10; i += 1; }
        for j in (0..i).rev() { putc(buf[j]); }
    }
}

/// Diagnostic: dump every task in the run queue to the serial console — the
/// kernel's equivalent of SysRq-t. Wired to Ctrl-T (0x14) on the serial line
/// by `tty_server::console_intercept_byte`, so a wedged userspace can be
/// asked where its threads are parked without a rebuild: `state`, the CPU it
/// is on, the IPC port it is blocked on (`POLL_WAIT_CHANNEL` for
/// poll/epoll/select/nanosleep), its poll deadline and the futex address it
/// is waiting on. Runs from IRQ context, so the run-queue lock is only tried:
/// the interrupted context may be holding it, and a spin here would be the
/// deadlock the dump exists to diagnose.
/// Ctrl-T (x86_64): return addresses of cosmic-term threads parked in
/// epoll_pwait/futex, for offline symbolisation (diagnostic, off by default).
#[cfg(target_arch = "x86_64")]
const DUMP_X86_RET: bool = false;

pub fn dump_tasks() {
    fn print_str(s: &str) {
        for &b in s.as_bytes() { dump_raw::putc(b); }
    }
    use dump_raw::{ph, pn};
    pcsample::request_drain();
    lockwatch::dump_profile();
    let rq = match RUN_QUEUE.try_lock() {
        Some(rq) => rq,
        None => { print_str("[TASKS] run queue busy, try again\n"); return; }
    };
    dump_raw::capture_begin();
    print_str("[TASKS] tick="); pn(ticks() as u32);
    print_str(" len="); pn(rq.len() as u32);
    print_str(" quiesce_tgid="); pn(QUIESCE_TGID.load(Ordering::Relaxed));
    print_str("\n[TASKS] buddy free_pages="); pn(mm::buddy::free_pages() as u32);
    print_str(" refused_frees="); pn(mm::buddy::bad_frees() as u32);
    print_str(" blocks/order:");
    // Collected first, printed after: the census holds FREE_LISTS.
    let mut census = [0usize; mm::buddy::MAX_ORDER];
    let ok = mm::buddy::free_list_census(&mut |o, n| census[o] = n);
    if ok {
        for (o, &n) in census.iter().enumerate() {
            print_str(" "); pn(o as u32); print_str(":");
            if n == usize::MAX { print_str("CYCLE"); } else { pn(n as u32); }
        }
    } else { print_str(" (busy)"); }
    print_str("\n");
    for i in rq.live_slots() {
        let t = match rq.get(i) { Some(t) => t, None => continue };
        print_str("[TASKS] pid="); pn(t.pid);
        print_str(" tgid="); pn(t.tgid);
        print_str(" ppid="); pn(t.ppid);
        print_str(match t.state {
            TaskState::Ready => " Ready",
            TaskState::Running => " Running",
            TaskState::Blocked => " Blocked",
            TaskState::Zombie => " Zombie",
            TaskState::Stopped => " Stopped",
        });
        if let Some(c) = t.on_cpu() { print_str(" cpu="); pn(c as u32); }
        if let Some(port) = t.blocked_on {
            if port == POLL_WAIT_CHANNEL {
                print_str(" on=poll dl_ms=");
                if t.poll_deadline == u64::MAX { print_str("inf"); } else { pn((t.poll_deadline / 1_000_000) as u32); }
            } else {
                print_str(" on=port:"); pn(port);
            }
        }
        if t.blocked_futex != 0 {
            print_str(" futex="); ph(t.blocked_futex);
            // The word's current value — for a musl lock that is the holder's
            // tid, which is what turns "blocked on a futex" into "blocked on
            // THAT thread". Read through the leader's VMA tables (no fault
            // possible), never through the user mapping.
            let leader_as = rq.find_pid(t.tgid).and_then(|l| l.address_space.as_ref());
            if let Some(v) = leader_as.and_then(|a| AsPeek::new(a)?.u32_at(t.blocked_futex)) { print_str("="); ph(v as usize); }
            // A timed waiter's deadline, in ms of CLOCK_MONOTONIC: against
            // `tick=` × 10 at the top of the dump this shows a wait that will
            // outlive its caller's intent (the FUTEX_WAIT_BITSET absolute/
            // relative confusion made every std timed wait last uptime +
            // timeout).
            if t.poll_deadline != u64::MAX { print_str(" dl_ms="); pn((t.poll_deadline / 1_000_000) as u32); }
        }
        if t.vfork_pending { print_str(" vfork_pending"); }
        // Last syscall entered by this pid and whether it is still inside it.
        let l = LAST_SYSCALL[(t.pid as usize) & 1023].load(Ordering::Relaxed);
        if (l >> 32) as u32 == t.pid {
            print_str(" last=0x"); ph(((l >> 1) & 0x7FFF_FFFF) as usize);
            print_str(if l & 1 != 0 { " in" } else { " out" });
        }
        // The group leader's executable, when the path table is free.
        if let Some(tbl) = EXE_PATHS.try_lock() {
            if let Some(e) = tbl.get(t.tgid) {
                print_str(" (");
                for &b in e { print_str(core::str::from_utf8(&[b]).unwrap_or("?")); }
                print_str(")");
            }
        }
        // Where in userspace the task stopped: the EL0 frame the exception
        // stub saved at the top of its kernel stack (`sub sp, sp, #288` below
        // `tpidr_el1`). For a Blocked task that is the syscall it parked in;
        // for a Running/Ready one it is its most recent EL0 exception — a
        // syscall, a fault or the tick — so a task spinning in a fault or
        // syscall loop shows that loop (printed as `last=`, since the task
        // may since have moved on). aarch64 only.
        // x86_64: the same frame lives at top - UserFrame::ON_STACK (see task_rows).
        // For a Running task it is its most recent kernel entry (syscall or
        // IRQ) — enough to place a userland busy loop.
        #[cfg(target_arch = "x86_64")]
        if t.kernel_stack != 0 && t.state != TaskState::Zombie && rq.find_pid(t.tgid).map_or(false, |l| l.address_space.is_some()) {
            let top = t.kernel_stack + KERNEL_STACK_SIZE;
            let f = unsafe { &*((top - context::UserFrame::ON_STACK) as *const context::UserFrame) };
            print_str(if t.state == TaskState::Blocked { " pc=" } else { " last pc=" }); ph(f.rip as usize);
            print_str(" sp="); ph(f.rsp as usize);
            print_str(" rax="); ph(f.rax as usize);
            print_str(" rdi="); ph(f.rdi as usize);
            // Diagnostic (termsegv): return addresses in executable file
            // mappings for a task parked in epoll_pwait (0x119) or futex
            // (0xca), as `addr@vma_start+file_off`, to symbolise offline.
            let is_term = DUMP_X86_RET && EXE_PATHS.try_lock().map_or(false, |tb| tb.get(t.tgid).map_or(false, |e|
                e.ends_with(b"cosmic-term")));
            if DUMP_X86_RET && is_term && t.state == TaskState::Blocked && (f.rax == 0x119 || f.rax == 0xca) {
                if let Some(a) = rq.find_pid(t.tgid).and_then(|l| l.address_space.as_ref()).and_then(|a| AsPeek::new(a)) {
                    print_str("\n[TASKS]   ret:");
                    let mut shown = 0;
                    for i in 0..2048usize {
                        let va = f.rsp as usize + i * 8;
                        let Some(v) = a.word_at(va) else { break };
                        if let Some(r) = a.find(v) {
                            if r.prot & mm::vmm::PROT_EXEC != 0 && mm::vmm::is_file_backed(r.file_cap) {
                                print_str(" "); ph(v); print_str("@"); ph(r.start);
                                print_str("+"); ph(r.file_off as usize);
                                shown += 1;
                                if shown >= 32 { break; }
                            }
                        }
                    }
                }
            }
        }
        #[cfg(target_arch = "aarch64")]
        if t.kernel_stack != 0 && t.state != TaskState::Zombie && rq.find_pid(t.tgid).map_or(false, |l| l.address_space.is_some()) {
            let frame = t.kernel_stack + KERNEL_STACK_SIZE - context::UserFrame::ON_STACK;
            let f = unsafe { &*(frame as *const crate::context::UserFrame) };
            print_str(if t.state == TaskState::Blocked { " pc=" } else { " last pc=" }); ph(f.elr_el1 as usize);
            print_str(" lr="); ph(f.x[30] as usize);
            print_str(" sp="); ph(f.sp_el0 as usize);
            print_str(" x8="); ph(f.x[8] as usize);
            print_str(" x0="); ph(f.x[0] as usize);
            // For a task parked on a futex (a lock-contention wedge, the case
            // this dump exists for), also spill a slice of the user stack so a
            // deadlock can be walked back to its callers offline. Read through
            // the leader's VMA tables, so a missing page reads as nothing
            // rather than faulting. Values that look like text/stack addresses
            // only, to keep the noise down.
            if t.blocked_futex != 0 {
                let leader_as = rq.find_pid(t.tgid).and_then(|l| l.address_space.as_ref()).and_then(|a| AsPeek::new(a));
                print_str("\n[TASKS]   stack:");
                for i in 0..48usize {
                    let va = f.sp_el0 as usize + i * 8;
                    if let Some(v) = leader_as.as_ref().and_then(|a| a.word_at(va)) {
                        if v >= 0x10000 && v < 0x0000_8000_0000_0000 { print_str(" "); ph(v); }
                    }
                }
            }
            // A task parked in ppoll with no deadline: its pollfd array
            // (fd:events) and the return addresses on its stack that land in
            // executable file mappings, as `addr@vma_start+file_off`, so the
            // caller can be symbolised offline against the library it came
            // from. The wait with no wake is then named by fd and by frame.
            if t.state == TaskState::Blocked && f.x[8] == 0x49 && t.poll_deadline == u64::MAX {
                if let Some(a) = rq.find_pid(t.tgid).and_then(|l| l.address_space.as_ref()).and_then(|a| AsPeek::new(a)) {
                    print_str("\n[TASKS]   pollfds n="); pn(f.x[1] as u32); print_str(":");
                    for i in 0..(f.x[1] as usize).min(16) {
                        let mut pf = [0u8; 8];
                        if !a.read_user_buf(f.x[0] as usize + i * 8, &mut pf) { break; }
                        print_str(" "); pn(i32::from_le_bytes([pf[0], pf[1], pf[2], pf[3]]) as u32);
                        print_str(":"); ph(u16::from_le_bytes([pf[4], pf[5]]) as usize);
                    }
                    print_str("\n[TASKS]   ret:");
                    let mut shown = 0;
                    for i in 0..1024usize {
                        let va = f.sp_el0 as usize + i * 8;
                        let Some(v) = a.word_at(va) else { break };
                        if let Some(r) = a.find(v) {
                            if r.prot & mm::vmm::PROT_EXEC != 0 && mm::vmm::is_file_backed(r.file_cap) {
                                print_str(" "); ph(v); print_str("@"); ph(r.start);
                                print_str("+"); ph(r.file_off as usize);
                                shown += 1;
                                if shown >= 24 { break; }
                            }
                        }
                    }
                }
            }
        }
        print_str("\n");
    }
    drop(rq);
    dump_raw::capture_end();
    // Subsystem dumps (the net server's socket tables) run after the run
    // queue is released: they take their own locks, by try_lock only.
    for h in DUMP_HOOKS.iter() {
        let f = h.load(Ordering::Acquire);
        if f != 0 {
            let f: fn() = unsafe { core::mem::transmute(f) };
            f();
        }
    }
}

/// Up to 4 subsystem hooks appended to the Ctrl-T task dump. Same contract as
/// a tick hook: IRQ context, try_lock only, no allocation.
const MAX_DUMP_HOOKS: usize = 8;
static DUMP_HOOKS: [core::sync::atomic::AtomicUsize; MAX_DUMP_HOOKS] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; MAX_DUMP_HOOKS];

/// Register a function to run at the end of every `dump_tasks`. Silently
/// ignored past MAX_DUMP_HOOKS registrations.
pub fn register_dump_hook(f: fn()) {
    for h in DUMP_HOOKS.iter() {
        if h.compare_exchange(0, f as usize, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            return;
        }
    }
}

/// Diagnostic: print the faulting task's identity — its pid, tgid, its own
/// saved page-table root, and the *leader* it resolves to (pid + AS root +
/// region count + VA span). Reveals whether a worker thread's fault is being
/// serviced against the correct thread-group address space.
pub fn dump_task_ident() {
    fn print_str(s: &str) {
        extern "C" { fn arch_serial_putc(c: u8); }
        for &b in s.as_bytes() { unsafe { arch_serial_putc(b); } }
    }
    use dump_raw::{ph, pn};
    let pid = current_pid();
    let rq = RUN_QUEUE.lock();
    let (tgid, own_pt) = match rq.find_pid(pid) {
        Some(t) => (t.tgid, t.page_table),
        None => { drop(rq); print_str("[IDENT] no task\n"); return; }
    };
    print_str("[IDENT] pid="); pn(pid);
    print_str(" tgid="); pn(tgid);
    print_str(" own_pt="); ph(own_pt);
    if let Some(leader) = rq.find_pid(tgid) {
        print_str(" leader_pt="); ph(leader.page_table);
        if let Some(as_) = leader.address_space.as_ref() {
            print_str(" as_root="); ph(as_.root());
            let mut count = 0usize; let mut lo = usize::MAX; let mut hi = 0usize;
            for r in as_.regions.iter().filter_map(|r| r.as_ref()) {
                count += 1;
                if r.start < lo { lo = r.start; }
                if r.end   > hi { hi = r.end; }
            }
            print_str(" regions="); pn(count as u32);
            print_str(" lo="); ph(lo);
            print_str(" hi="); ph(hi);
        } else {
            print_str(" leader_as=NONE");
        }
    } else {
        print_str(" leader=NOTFOUND");
    }
    print_str("\n");
    drop(rq);
}

/// Diagnostic (gated by caller): dump the faulting task's file-backed and
/// executable VMAs so an EL0 fault address can be mapped to its module base +
/// file offset (identifying which .so a runtime PC lives in). Prints metadata
/// only (kernel Vec), never touches user memory, under the per-AS `busy` lock.
pub fn dump_user_vma(fault_addr: usize) {
    fn print_str(s: &str) {
        extern "C" { fn arch_serial_putc(c: u8); }
        for &b in s.as_bytes() { unsafe { arch_serial_putc(b); } }
    }
    extern "C" { fn print_hex(n: usize); }
    let pid = current_pid();
    if pid == 0 { return; }
    let as_ptr = match lock_leader_address_space(pid) {
        Some(p) => p,
        None => { print_str("[VMA] no address space\n"); return; }
    };
    unsafe {
        for r in (*as_ptr).regions.iter().filter_map(|r| r.as_ref()) {
            let is_exec = r.prot & 0x4 != 0;
            let file_backed = r.file_cap != 0 && r.file_cap != usize::MAX;
            // Only the interesting regions: executable and/or file-backed, plus
            // whichever region contains the fault address.
            let contains = fault_addr >= r.start && fault_addr < r.end;
            if !(is_exec || file_backed || contains) { continue; }
            print_str(if contains { "[VMA]* " } else { "[VMA]  " });
            print_str("start="); print_hex(r.start);
            print_str(" end=");  print_hex(r.end);
            print_str(" prot="); print_hex(r.prot as usize);
            print_str(" cap=");  print_hex(r.file_cap);
            print_str(" foff="); print_hex(r.file_off as usize);
            print_str(" flen="); print_hex(r.file_len as usize);
            print_str("\n");
        }
    }
    unsafe { unlock_address_space(as_ptr); }
    print_str("[VMA] end\n");
}

pub fn ap_entry() -> ! {
    // Park until the BSP finishes kernel init and calls run().  This keeps
    // the pre-SMP guarantee that no task executes before all servers and
    // drivers are registered.
    while !SCHED_ONLINE.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    scheduler_run_loop()
}

// ── Kernel wait channel (ksync) ──────────────────────────────────────────────
//
// `ksync`'s sleeping primitives park a task on this sentinel channel and wake
// it by pid (`kwake`), not by channel broadcast: each wait queue keeps its own
// waiter list. Same three-phase protocol as `block_on_port_*`: publish
// Blocked (prepare), register with the queue and re-check the condition, then
// yield (commit) — a wake landing anywhere after prepare flips the task back
// to Ready, so the commit returns at once and nothing is lost. Callers keep
// IRQs masked from prepare to commit (ksync does), so no preemption can split
// the sequence. Timed parks are released by the poll-deadline service
// (`wake_due_poll_deadlines` treats this channel like the poll channel).

/// Sentinel `blocked_on` value of a task parked by `ksync`.
pub const KWAIT_CHANNEL: u32 = 0xFFFF_FF03;

/// Phase 1 of a ksync park: mark the current task Blocked on
/// [`KWAIT_CHANNEL`] with an absolute `monotonic_ns()` deadline
/// (`u64::MAX` = none). IRQs must be masked by the caller.
pub(crate) fn kwait_prepare(deadline: u64) {
    let pid = current_pid();
    RUN_QUEUE.lock().block_on_port_until(pid, KWAIT_CHANNEL, deadline, 0);
    if deadline != u64::MAX {
        register_poll_deadline(deadline);
    }
}

/// Undo [`kwait_prepare`] (the re-check found the condition true).
pub(crate) fn kwait_cancel() { block_on_port_cancel() }

/// Phase 3: yield. Returns when woken, at the deadline, or on a signal.
pub(crate) fn kwait_commit() { yield_now("kwait") }

/// Pids whose wake could not be delivered at once (RUN_QUEUE contended past
/// the bound in IRQ context); paid by the next tick on any CPU.
const KWAKE_DEFER_SLOTS: usize = 64;
static KWAKE_DEFERRED: [AtomicU32; KWAKE_DEFER_SLOTS] = [const { AtomicU32::new(0) }; KWAKE_DEFER_SLOTS];
/// Set when anything is in `KWAKE_DEFERRED`, or when it overflowed (then the
/// service wakes every kwait task: spurious wakes are harmless).
static KWAKE_PENDING: AtomicBool = AtomicBool::new(false);
static KWAKE_OVERFLOW: AtomicBool = AtomicBool::new(false);

/// Make `pid` runnable if it is parked on [`KWAIT_CHANNEL`]. Callable from
/// any context, IRQ handlers included: RUN_QUEUE is only try-locked (bounded
/// spin); a contended wake is recorded and paid by the next tick (<= 10 ms).
pub fn kwake(pid: Pid) {
    if pid == 0 { return; }
    KWAKE_STATS[0].fetch_add(1, Ordering::Relaxed);
    match RUN_QUEUE.try_lock_spin(TICK_LOCK_WAIT_NS) {
        Some(mut rq) => {
            let woke = rq.wake_kwaiter(pid);
            drop(rq);
            if woke {
                KWAKE_STATS[1].fetch_add(1, Ordering::Relaxed);
                if KWAKE_LOCAL.load(Ordering::Relaxed) && cpuq::only_mine_waits(unsafe { cpu_id() }) {
                    KWAKE_KEPT.fetch_add(1, Ordering::Relaxed);
                } else {
                    wake_up_an_idle_cpu();
                }
            }
        }
        None => { KWAKE_STATS[2].fetch_add(1, Ordering::Relaxed); kwake_defer(pid) }
    }
}

/// kwake counters: calls, woke a parked task, deferred, deferred paid.
static KWAKE_STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// `sched.kwakelocal=1` (default off): an interrupt that wakes a task onto its own idle CPU does not also kick another idle
/// CPU to steal it. With `nvme.irqaff=1` that is every completion of a disk at queue depth 1.
pub(crate) static KWAKE_LOCAL: AtomicBool = AtomicBool::new(false);
static KWAKE_KEPT: AtomicU64 = AtomicU64::new(0);
/// Kicks that `sched.kwakelocal=1` left out.
pub fn kwake_kept() -> u64 { KWAKE_KEPT.load(Ordering::Relaxed) }

/// `(calls, woke, deferred, deferred_woke)` since boot.
pub fn kwake_stats() -> (u64, u64, u64, u64) {
    (KWAKE_STATS[0].load(Ordering::Relaxed), KWAKE_STATS[1].load(Ordering::Relaxed),
     KWAKE_STATS[2].load(Ordering::Relaxed), KWAKE_STATS[3].load(Ordering::Relaxed))
}

fn kwake_defer(pid: Pid) {
    for s in KWAKE_DEFERRED.iter() {
        if s.compare_exchange(0, pid, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
            KWAKE_PENDING.store(true, Ordering::Release);
            return;
        }
    }
    KWAKE_OVERFLOW.store(true, Ordering::Release);
    KWAKE_PENDING.store(true, Ordering::Release);
}

/// Pay deferred `kwake`s. Tick context (try-lock only).
fn service_deferred_kwakes() {
    if !KWAKE_PENDING.swap(false, Ordering::AcqRel) { return; }
    let mut rq = match RUN_QUEUE.try_lock_spin(TICK_LOCK_WAIT_NS) {
        Some(rq) => rq,
        None => { KWAKE_PENDING.store(true, Ordering::Release); return; }
    };
    let mut woken = 0usize;
    if KWAKE_OVERFLOW.swap(false, Ordering::AcqRel) {
        woken += rq.wake_all_kwaiters();
    }
    for s in KWAKE_DEFERRED.iter() {
        let pid = s.swap(0, Ordering::AcqRel);
        if pid != 0 && rq.wake_kwaiter(pid) { woken += 1; KWAKE_STATS[3].fetch_add(1, Ordering::Relaxed); }
    }
    drop(rq);
    if woken > 0 { wake_up_an_idle_cpu(); }
}

pub fn unblock_port(port: u32) {
    let woken = RUN_QUEUE.lock().unblock_port(port);
    if woken > 0 { wake_up_an_idle_cpu(); }
}

/// Live tasks, and the fixed table size they are competing for.
///
/// A LeandrOS thread is a task, so this counts threads, not processes: it is
/// the number that binds against `runqueue::MAX_TASKS`. `fork`/`clone` return
/// EAGAIN when the two are equal, however much physical memory is free.
pub fn task_census() -> (usize, usize) {
    let rq = RUN_QUEUE.lock();
    (rq.len(), rq.capacity())
}

/// Admission check for `fork`/`clone`, run before anything is allocated:
/// `-11` (EAGAIN, as Linux answers a fork over a limit) when
///
/// * the task table is full (`runqueue::MAX_TASKS`);
/// * a new process would exceed `runqueue::MAX_PROCESSES` — live leaders plus
///   unwaited zombie records, which count like Linux zombies do;
/// * the caller's RLIMIT_NPROC is exceeded: tasks (threads included, as on
///   Linux) whose real uid is the caller's. Root is exempt, as Linux exempts
///   CAP_SYS_ADMIN/CAP_SYS_RESOURCE. This walk is O(live tasks) and runs only
///   for a finite limit and a non-root caller.
///
/// The process and task limits are checked again under the enqueue hold
/// (`admit_locked`), which is what makes them exact; this early pass only
/// spares a doomed fork its stack and address-space copy.
pub fn fork_admission(new_process: bool, into: Option<cgroup::StartIn>) -> isize {
    // Memory first: a fork/thread that cannot be paid for from outside the
    // reserve is ENOMEM, not a panic in a later kernel allocation. Room for the
    // kernel stack, page tables and the first heap objects of a few forks racing.
    if mm::buddy::refuse_for_memory(KERNEL_STACK_SIZE / mm::buddy::PAGE_SIZE * 8) { return -12; }
    let pid = current_pid();
    // Grow the task-table window before the slot is needed, outside RUN_QUEUE
    // (a grow allocates and maps pages). One compare on the fast path.
    let rq = lock_rq_room(TASKTAB_HEADROOM);
    if admit_locked(&rq, new_process) != 0 { return -11; }
    let Some(me) = rq.find_pid(pid) else { return 0 };
    if cgroup::fork_check(into.map_or(me.cgroup, |s| s.dst.slot())) != 0 { return -11; }
    if me.userns.id() == 0 && (me.caps[0] >> 21 & 1 != 0 || me.caps[0] >> 24 & 1 != 0) { return 0; }
    let uid = me.uid;
    let limit = rq.find_pid(me.tgid).map_or(task::RLIM_INFINITY, |l| l.rlimits[task::RLIMIT_NPROC][0]);
    if limit == task::RLIM_INFINITY { return 0; }
    // Lane wakescan: the per-uid count (`uidcount`) replaces the O(live)
    // walk; one answer in `VERIFY_EVERY` is re-derived and compared.
    let fast = uidcount::count(uid);
    let n = match fast {
        Some(c) if uidcount::FAST.fetch_add(1, Ordering::Relaxed) % uidcount::VERIFY_EVERY != 0 => c,
        _ => {
            uidcount::WALKED.fetch_add(1, Ordering::Relaxed);
            let mut n = 0u64;
            for i in rq.live_slots() {
                if let Some(t) = rq.get(i) {
                    if t.uid == uid && t.state != TaskState::Zombie { n += 1; }
                }
            }
            if fast.map_or(false, |c| c != n) { uidcount::MISS.fetch_add(1, Ordering::Relaxed); }
            n
        }
    };
    if n >= limit { -11 } else { 0 }
}

/// The exact task/process limit test, under the RUN_QUEUE hold that enqueues
/// the child. 0 = admit, -11 = EAGAIN. Unwaited zombie records only change
/// under RUN_QUEUE (`log_exit` and `wait_scan` both hold it), so the sum is
/// stable here.
pub fn admit_locked(rq: &runqueue::RunQueue, new_process: bool) -> isize {
    if rq.len() >= runqueue::MAX_TASKS { return -11; }
    // The window holds no slot beyond `cap()`: a lost grow race or a failed
    // grow (no RAM) is EAGAIN, like Linux under memory pressure.
    if rq.len() >= mm::tasktab::cap() { return -11; }
    if new_process && rq.process_count() + zombie_records() >= runqueue::MAX_PROCESSES { return -11; }
    0
}

/// Live processes: thread-group leaders in the table (a counter the run
/// queue maintains, so O(1)).
pub fn process_count() -> usize {
    RUN_QUEUE.lock().process_count()
}

/// Free slots `fork_admission` keeps mapped ahead of the live count.
const TASKTAB_HEADROOM: usize = 64;

/// Register the per-slot arrays that live in `mm::tasktab` and map the first
/// chunk. Once, after `mm::kva::init` and before the first task is created.
pub fn tasktab_init() -> bool {
    slot::SCHED.register();
    fsctx::tasktab_register();
    held::tasktab_register();
    SLOT_PPID.register();
    runqueue::LINKS.register();
    signal::tasktab_register();
    cpuq::LAST_PULL.register();
    let ok = mm::tasktab::init();
    if ok { fsctx::assert_zero_is_none(); }
    ok
}

/// RUN_QUEUE, with `room` more slots mapped than tasks live (up to MAX_TASKS),
/// unless growing the window failed. The enqueue holds take it with 1:
/// more forks than `TASKTAB_HEADROOM` can be between `fork_admission` and their
/// enqueue, and the last of them must grow the window, not answer EAGAIN.
#[track_caller]
pub(crate) fn lock_rq_room(room: usize) -> lockwatch::TrackedGuard<'static, runqueue::RunQueue> {
    loop {
        let rq = RUN_QUEUE.lock();
        let need = (rq.len() + room).min(runqueue::MAX_TASKS);
        if need <= mm::tasktab::cap() { return rq; }
        drop(rq);
        if !mm::tasktab::ensure((need + TASKTAB_HEADROOM).min(runqueue::MAX_TASKS)) { return RUN_QUEUE.lock(); }
    }
}

pub fn spawn(entry: fn() -> !, _flags: usize) -> Option<Pid> {
    let pid = alloc_pid();

    let stack_base = alloc_kstack()?;
    let stack_size = KERNEL_STACK_SIZE;

    let task = Task::new_kernel(pid, entry as usize, stack_base, stack_size, 0);
    let ok = lock_rq_room(1).enqueue(task);
    if ok {
        wake_up_an_idle_cpu();
        Some(pid)
    } else {
        free_kstack(stack_base);
        None
    }
}

/// Spawn a kernel task that runs `func(arg)`; `func` must not return (end
/// with [`kthread_exit`]). The building block of `kthread::spawn`.
pub fn spawn_with_arg(func: extern "C" fn(usize) -> !, arg: usize) -> Option<Pid> {
    spawn_with_arg_named(func, arg, b"")
}

/// As [`spawn_with_arg`], with the thread's exe-path name set before it can
/// run (a closure that returns at once must not race the name). The task is a
/// kernel thread: session 0, process group 0, no exit record on return.
pub fn spawn_with_arg_named(func: extern "C" fn(usize) -> !, arg: usize, name: &[u8]) -> Option<Pid> {
    kthread_start(kthread_task(func, arg, name)?)
}

/// The task of [`spawn_with_arg_named`], not running yet: for a caller that has to note its pid first. Call without a lock.
pub(crate) fn kthread_task(func: extern "C" fn(usize) -> !, arg: usize, name: &[u8]) -> Option<alloc::boxed::Box<Task>> {
    let pid = alloc_kthread_pid();
    let stack_base = alloc_kstack()?;
    let Some(mut task) = Task::try_new_kernel(pid, 0, stack_base, KERNEL_STACK_SIZE, 0) else { free_kstack(stack_base); return None };
    task.ctx = CpuContext::new_task_with_arg(func as usize, arg,
        stack_base + KERNEL_STACK_SIZE);
    task.kthread = true;
    task.sid = 0;
    task.pgid = 0;
    if !name.is_empty() { set_exe_path(pid, name); }
    Some(task)
}

/// Lets a task of [`kthread_task`] run. None: no slot for it; it is freed.
pub(crate) fn kthread_start(task: alloc::boxed::Box<Task>) -> Option<Pid> {
    let (pid, stack_base) = (task.pid, task.kernel_stack);
    let ok = lock_rq_room(1).enqueue(task);
    if ok {
        wake_up_an_idle_cpu();
        Some(pid)
    } else {
        clear_exe_path(pid);
        free_kstack(stack_base);
        None
    }
}

/// End the calling kernel thread. It is not a process: no fd teardown, no
/// session/pgrp hooks, no exit record, no parent notice. The task becomes a
/// born-reaped zombie and the dispatch loop frees its slot and stack.
pub fn kthread_exit() -> ! {
    let pid = current_pid();
    clear_comm(pid);
    clear_exe_path(pid);
    {
        let mut rq = RUN_QUEUE.lock();
        if let Some(t) = rq.find_pid_mut(pid) {
            t.exiting = true;
            t.exit_code = 0;
            t.wait_reported = true;
            runqueue::TASK_GEN.fetch_add(1, core::sync::atomic::Ordering::Release);
            t.set_state(TaskState::Zombie);
        }
    }
    yield_now("kthread_exit");
    loop { core::hint::spin_loop(); }
}

pub fn spawn_user_with_address_space(entry_point: usize, sp: usize, as_: mm::vmm::AddressSpace) -> Option<Pid> {
    extern "C" { 
        fn serial_print(s: *const u8, len: usize); 
        fn print_hex(n: usize);
        fn print_number(n: u32);
    }
    unsafe {
        let msg = b"[SCHED] spawn_user: entry=";
        serial_print(msg.as_ptr(), msg.len());
        print_hex(entry_point);
        let msg2 = b" sp=";
        serial_print(msg2.as_ptr(), msg2.len());
        print_hex(sp);
        serial_print(b"\n".as_ptr(), 1);
    }

    let pid = alloc_pid();

    unsafe {
        let msg = b"[SCHED] Allocating kernel stack...\n";
        serial_print(msg.as_ptr(), msg.len());
    }
    let stack_phys = alloc_kstack()?;
    let stack_size = KERNEL_STACK_SIZE;
    let page_table = as_.page_table_root;

    unsafe {
        let msg = b"[SCHED] Creating task struct for PID ";
        serial_print(msg.as_ptr(), msg.len());
        print_number(pid);
        serial_print(b"\n".as_ptr(), 1);
    }

    let mut task = Task::new_userspace(pid, entry_point, sp, stack_phys, stack_size, page_table);
    task.kernel_stack = stack_phys;
    as_.owner_tgid.store(pid as usize, Ordering::Relaxed);
    task.address_space = Some(alloc::sync::Arc::new(as_));

    let ok = lock_rq_room(1).enqueue(task);
    if ok {
        wake_up_an_idle_cpu();
        Some(pid)
    } else {
        free_kstack(stack_phys);
        None
    }
}

pub fn run() -> ! {
    // Every CPU's id is valid from here on: per-CPU page lists may be used.
    mm::buddy::pcp_enable();
    mm::slab::mag_enable();
    mm::slab::set_slow_hooks(&KALLOC_SLOW_HOOKS);
    // Release any parked APs — kernel init is complete.
    SCHED_ONLINE.store(true, Ordering::Release);
    scheduler_run_loop()
}

/// Period of [`percpu_check`] in ticks (0 = off); see `set_percpu_check_ticks`.
static PERCPU_CHECK_TICKS: AtomicU64 = AtomicU64::new(100);

/// Boot knob `sched.check=N`: run the full scheduler consistency checker
/// every N ticks (0 = never). Called once from kernel init.
pub fn set_percpu_check_ticks(n: u64) { PERCPU_CHECK_TICKS.store(n, Ordering::Relaxed); }

/// Lane percpu: once per check period (on whichever CPU gets here first), the full
/// checker under TASKS and every run-queue lock in index order — see
/// `RunQueue::check_all` (rqmiss, rq_bad, gen_miss, mirror and state
/// mirrors, hung-ready watchdog, park-hint repair). Scheduler context, with
/// no scheduler lock held. A healed miss is placed when TASKS is released.
///
/// Lane taskshot: the checker is a consistency net (every miss counter has
/// been 0 in every gate since lane percpu), and one pass holds TASKS for its
/// whole scan (~144 us on the laptop desktop, 72 % of all TASKS hold time at
/// once per tick). It now runs every `PERCPU_CHECK_TICKS` ticks: default 100
/// (once a second, the hung-ready watchdog's own resolution; a healed miss
/// waits at most that long), `sched.check=N` on the kernel cmdline sets N
/// (1 = every tick, as before), `sched.check=0` turns it off.
fn percpu_check() {
    cgweight::tick();
    static LAST: AtomicU64 = AtomicU64::new(0);
    let period = PERCPU_CHECK_TICKS.load(Ordering::Relaxed);
    if period == 0 { return; }
    let now = ticks();
    let last = LAST.load(Ordering::Relaxed);
    if now.wrapping_sub(last) < period
        || LAST.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err() {
        return;
    }
    // A large table goes in slices: with every scheduler lock held for the whole
    // of it, all CPUs would wait for milliseconds.
    let mut at = Some(0);
    while let Some(from) = at {
        if from != 0 { irq_window(); }
        let mut rq = RUN_QUEUE.lock();
        let mut guards: [Option<cpuq::RqGuard>; MAX_CPUS] = [const { None }; MAX_CPUS];
        cpuq::lock_all(&mut guards);
        at = rq.check_all(&guards, from);
        drop(guards);
        drop(rq);
    }
}

fn scheduler_run_loop() -> ! {
    extern "C" { 
        fn serial_print(s: *const u8, len: usize); 
        fn print_number(n: u32);
    }
    unsafe {
        let msg = b"[SCHED] scheduler_run_loop started...\n";
        serial_print(msg.as_ptr(), msg.len());
    }
    let id = unsafe { cpu_id() };
    unsafe {
        let msg = b"[SCHED] CPU ID: ";
        serial_print(msg.as_ptr(), msg.len());
        print_number(id as u32);
        serial_print(b"\n".as_ptr(), 1);
    }
    // Lane sigfast2 / percpu: the switch-back hold of the previous cycle,
    // carried into this cycle's pick so one context switch takes a lock once,
    // not twice. Since lane percpu phase 3 it is this CPU's run-queue lock
    // RQ[id], not RUN_QUEUE: pick, dispatch and the fast switch-back read
    // only the slot side array (`slot::SCHED`) and this CPU's queue. Merging
    // is safe because it only removes interleavings: "switch-back; pick" with
    // no other CPU's hold in between was always a possible schedule.
    let mut held: Option<cpuq::RqGuard> = None;
    // Lane percpu sync wake: the switched-out task deferred one idle-CPU kick
    // and blocked, so this CPU's pick is expected to take the wakee. If that
    // pick leaves other candidates waiting, the kick is paid after all.
    let mut sync_dropped = false;
    loop {
        // Deliver any pended IRQs (timer tick, resched IPI) once per
        // scheduling cycle.  This is the systemic guarantee that a CPU
        // hosting only kernel-context wait loops still takes its local
        // timer: every yield passes through here, whereas per-loop
        // irq_window() calls depend on each wait site remembering to open
        // one (several — init's poll loops, VFS lock waits — did not).
        // Safe here: this is the scheduler context, not an IRQ handler, and
        // a tick arriving in the window only sets PREEMPT_NEEDED (its
        // preempt_check sees CURRENT_CTX == null and returns).
        // With a carried hold the window already opened just before the
        // switch-back (below), never under the lock.
        if held.is_none() {
            irq_window();
            percpu_check();
        }

        // Pick and claim (the run guard) under RQ[id] only, reading the
        // dispatch mirror: no other CPU can dispatch the task between pick
        // and claim (it is off every queue once picked).
        let picked = {
            let mut q = match held.take() { Some(g) => g, None => cpuq::lock(id) };
            prof::stamp(9);
            let pick = cpuq::pick_next(&mut q, id);
            prof::stamp(10);
            if sync_dropped {
                sync_dropped = false;
                if pick.is_some() && q.last_pick_cands > 1 { wake_up_an_idle_cpu(); }
            }
            match pick {
                Some(idx) => {
                    slot::claim(idx, id);
                    let s = slot::slot(idx);
                    let sc_saved = (s.sc_nr.swap(NO_SYSCALL, Ordering::Relaxed), s.sc_ns.load(Ordering::Relaxed),
                                    s.sc_t0.load(Ordering::Relaxed));
                    Some((idx, slot::dispatch_values(idx), sc_saved))
                }
                None => None,
            }
        };

        if let Some((idx, d, sc_saved)) = picked {
            let (ctx_ptr, dispatched_pid, tgid, reply_port) = (d.ctx as *const CpuContext, d.pid, d.tgid, d.reply);
            let kernel_stack_top_virt = d.kst + KERNEL_STACK_SIZE;
            let page_table = d.pt;
            let as_ptr = d.as_ptr as *mut mm::vmm::AddressSpace;
            let limited = cgcpu::limited(d.cg);
            rseq::on_dispatch(id, &rseq::RseqReg { addr: d.rseq_addr, len: 0, sig: d.rseq_sig }, limited);
            if d.rseq_addr != 0 { rseq::cid_acquire(id, tgid); }
            CURRENT_SIGHINT[id].store(d.sighint as *mut AtomicU32, Ordering::Relaxed);
            CURRENT_SECCOMP[id].store(d.seccomp as *mut seccomp::SeccompSlot, Ordering::Relaxed);
            CURRENT_SLOT[id].store(idx, Ordering::Relaxed);
            IDLE_SINCE[id].store(0, Ordering::Relaxed);
            let dispatched_ns = unsafe { arch_monotonic_ns() };
            DISPATCH_NS[id].store(dispatched_ns, Ordering::Relaxed);
            let steal0 = unsafe { arch_steal_ns_self(id) };
            slot::mark_dispatch(idx, dispatched_ns, steal0, id);
            if limited { cgcpu::on_dispatch(d.cg, id, dispatched_ns); }
            // Reopen the syscall the task was switched out in (if any): the
            // per-CPU syscall number follows the task, so the watchdog, the
            // PC sampler and the syscall-time census name the right one.
            CUR_SYSCALL[id].store(sc_saved.0, Ordering::Relaxed);
            sysacct::on_dispatch(id, sc_saved.0, sc_saved.1, sc_saved.2, dispatched_ns);
            if idlestat::enabled() {
                let l = LAST_SYSCALL[(dispatched_pid as usize) & 1023].load(Ordering::Relaxed);
                let sc = if (l >> 32) as u32 == dispatched_pid && l & 1 != 0 {
                    ((l >> 1) & 0x7FFF_FFFF) as u32
                } else { u32::MAX };
                idlestat::on_dispatch(dispatched_pid, tgid, sc);
            }
            let pid;

            unsafe {
                CURRENT_CTX[id] = ctx_ptr as *mut CpuContext;
                CURRENT_PID[id].store(dispatched_pid, Ordering::Relaxed);
                CURRENT_TGID[id].store(tgid, Ordering::Relaxed);
                CURRENT_PIDNS[id].store(d.pidns as u16, Ordering::Relaxed);
                CURRENT_REPLY_PORT[id].store(reply_port, Ordering::Relaxed);
                CURRENT_AS[id].store(as_ptr, Ordering::Release);

                arch_set_kernel_stack(kernel_stack_top_virt as u64);
                if page_table != 0 {
                    arch_set_page_table(page_table);
                }

                prof::stamp(11);
                context::cpu_switch_from_sched(
                    core::ptr::addr_of_mut!(SCHEDULER_CTX[id]),
                    ctx_ptr,
                );
                prof::stamp(5);

                // When we return here, we are in the scheduler context.
                // The task's pid is re-read from the per-CPU slot rather
                // than the copy taken at dispatch: a non-leader execve
                // exchanges the running thread's pid for the leader's
                // (`take_over_leader`) and publishes the new one there, and
                // the identity check below must follow it or the task would
                // never have its on_cpu claim released.
                pid = CURRENT_PID[id].load(Ordering::Relaxed);
                CURRENT_CTX[id] = core::ptr::null_mut();
                CURRENT_PID[id].store(0, Ordering::Relaxed);
                LAST_RAN_PID[id].store(pid, Ordering::Relaxed);
                CURRENT_TGID[id].store(0, Ordering::Relaxed);
                CURRENT_PIDNS[id].store(0, Ordering::Relaxed);
                CURRENT_AS[id].store(core::ptr::null_mut(), Ordering::Release);
                CURRENT_SIGHINT[id].store(core::ptr::null_mut(), Ordering::Relaxed);
                CURRENT_SECCOMP[id].store(core::ptr::null_mut(), Ordering::Relaxed);
                CURRENT_SLOT[id].store(usize::MAX, Ordering::Relaxed);
                rseq::cid_release(id);

                // Detach from the task's page table before it can be freed:
                // if this task exits (reaped below) or exits later on another
                // CPU, its tables are released and reused — a CPU still
                // holding them in CR3/TTBR0 faults on its next TLB miss.
                // aarch64: its hardware may also walk them on its own (see
                // `reap_close_space`). Always, before
                // an interrupt is taken and before the run guard is released: no
                // "the next task has the same root" shortcut here.
                arch_load_kernel_page_table();
                prof::stamp(6);
            }

            // This cycle's IRQ window (see the top of the loop), opened
            // before the switch-back hold because that hold may be carried
            // straight into the next pick. The task still holds its run
            // guard here, as it does for the whole stretch from
            // cpu_switch_to's return to the release: an IRQ on this CPU sees
            // it exactly as another CPU always could.
            irq_window();
            percpu_check();

            // Charge CPU time (the run guard owns the slot's accounting).
            let out_ns = unsafe { arch_monotonic_ns() };
            // Steal (the vCPU was runnable but not running) is not the task's
            // time: Linux takes it out of the rq clock too.
            let stolen = unsafe { arch_steal_ns_self(id) }.saturating_sub(steal0);
            let wall_ns = out_ns.saturating_sub(dispatched_ns);
            let run_ns = wall_ns.saturating_sub(stolen);
            let cur_sc = CUR_SYSCALL[id].swap(NO_SYSCALL, Ordering::Relaxed);
            let (sys, nr, acc, t0) = sysacct::on_switch_back(id, cur_sc, out_ns);
            let (user, sys) = cpusplit::ran(wall_ns, stolen, sys);
            slot::account(idx, run_ns, sys, nr, acc, t0);
            count_cpu(id, if page_table == 0 { (0, run_ns) } else { (user, sys) });
            // Charged to the cgroup the task was in when it was dispatched.
            if limited { cgcpu::charge(d.cg, id, run_ns, out_ns); }
            {
                // ru_nvcsw / ru_nivcsw (Linux: a switch-out still runnable,
                // sched_yield included, is involuntary).
                let s = slot::slot(idx);
                let st = s.state.load(Ordering::Acquire);
                if st == slot::state_code(TaskState::Ready) {
                    s.nivcsw.fetch_add(1, Ordering::Relaxed);
                } else if st == slot::state_code(TaskState::Blocked) || st == slot::state_code(TaskState::Stopped) {
                    s.nvcsw.fetch_add(1, Ordering::Relaxed);
                }
            }
            let owed = percpu::take_sync_kicks(id);

            // Fast switch-back, RQ[id] only (lane percpu phase 3b): the task
            // is Ready, Blocked or Stopped by its own hand and nobody asked
            // for the slow path (`sb_slow`: a stop request, a group kill, a
            // non-owner state change while it ran). Release the run guard,
            // requeue it here if Ready, carry the lock into the next pick.
            // The state is read under RQ[id], which every waker of a
            // running task also takes, so a wake is never lost: it either
            // happened before (we requeue it) or sees the guard released
            // (and queues it itself).
            let s = slot::slot(idx);
            let mut q = cpuq::lock(id);
            prof::stamp(7);
            slot::charge(idx, run_ns);
            let st = s.state.load(Ordering::Acquire);
            let ready = st == slot::state_code(TaskState::Ready);
            let fast = s.sb_slow.load(Ordering::Relaxed) == 0
                && s.m_pid.load(Ordering::Relaxed) == pid
                && (ready || st == slot::state_code(TaskState::Blocked) || st == slot::state_code(TaskState::Stopped));
            if fast {
                slot::release(idx, id);
                cpuq::switch_back(&mut q, id, idx, ready, out_ns);
                slot::SB_FAST.fetch_add(1, Ordering::Relaxed);
                // Deferred sync-wake kicks: a waker still runnable keeps this
                // CPU busy, so pay them; one that blocked (or died) leaves
                // the CPU to its single wakee.
                if owed > 1 || (owed == 1 && ready) {
                    wake_up_an_idle_cpu();
                } else if owed == 1 {
                    sync_dropped = true;
                    percpu::bump(&percpu::SYNC_DROP);
                }
                prof::stamp(8);
                held = Some(q);
                continue;
            }
            drop(q);
            slot::SB_SLOW.fetch_add(1, Ordering::Relaxed);
            // A single-stepping thread asks for this path: the next one on this CPU must not step.
            #[cfg(target_arch = "aarch64")]
            ptrace::step_unload();

            // Slow switch-back, under TASKS: resolve the task's final state
            // (deferred stop, group kill, exit), release the run guard and
            // — if the task exited — take its slot out of the table, all in
            // one TASKS hold: once the guard is released other CPUs may
            // dispatch or (for zombies) observe the slot. The guard is
            // released under RQ[id] (taken inside TASKS), as on the fast
            // path; the slot is then removed after RQ[id] is dropped (TASKS
            // still held: nothing can touch an off-CPU Zombie meanwhile).
            let mut late_notice: Option<(Pid, ExitNotice)> = None;
            let mut late_leader: Option<alloc::boxed::Box<Task>> = None;
            let mut zombie_sole = false;
            let mut leader_sole = false;
            // Lane lateleader: this pass marked `AS_DROP_TGID[id]` (and so must
            // clear it under RUN_QUEUE and look at the group again), and what
            // the group-settle recheck needs: (tgid, pid, uid, parent, zdone).
            let mut drop_marked = false;
            let mut recheck: Option<(Pid, Pid, u32, Pid, bool)> = None;
            // (parent tgid, tgid) whose wait/pidfd waiters must look again.
            let mut wake: Option<(Pid, Pid)> = None;
            // Lane waitreap: (uid, parent tgid) of a finished task whose exit is
            // reported only once its stack is freed and its Task dropped.
            let mut reap_deferred: Option<(Pid, Option<ExitNotice>, Pid)> = None;
            let zombie = {
                let mut rq = RUN_QUEUE.lock();
                let mut runnable = false;
                let teardown = rq.get(idx).filter(|t| t.stop_pending && ptrace::linked(t))
                    .and_then(|t| rq.find_pid(t.tgid)).map_or(false, |l| l.group_exit_owner != 0 && l.group_exit_owner != pid);
                let zinfo = match rq.get_mut(idx) {
                    Some(t) if t.pid == pid => {
                        // A sibling took SIGSTOP while this thread was on
                        // the CPU (see signal::do_signal_stop): now that
                        // its registers are saved, park it. Ready or
                        // Blocked alike — a Blocked thread resumes as a
                        // spurious wake on SIGCONT and re-parks itself.
                        //
                        // Lane loginhang: not while it holds (or is queued
                        // for) a sleeping lock — a stopped holder would stall
                        // every task that needs the lock (the filesystem!)
                        // until SIGCONT. The flag stays set; the stop happens
                        // at a later switch-out or at the signal check on the
                        // way back to user space.
                        // Nor a traced one, which stops on its way back to user
                        // mode, unless it is frozen or an execve asks for it.
                        let pinned = ksync::pinned(t);
                        if t.stop_pending && !pinned
                            && (t.frozen || teardown || !ptrace::linked(t))
                            && matches!(t.state, TaskState::Ready | TaskState::Blocked)
                        {
                            t.set_state(TaskState::Stopped);
                            signal::clear_block_fields(t);
                        }
                        // A sibling's group kill marked this thread Zombie
                        // while it ran, and it has since taken a sleeping
                        // lock (or queued for one) and parked: reaping it now
                        // would leak the lock. Let it run on (a spurious wake
                        // for whatever wait it parked in); it parks for good
                        // at its return to user space and the killer's next
                        // round reaps it (`GroupKillStep::Deferred`).
                        // The same for one that entered a system call after
                        // the killer looked, when it is to leave it by itself.
                        if t.state == TaskState::Zombie && t.group_killed {
                            if pinned || killunwind::must_unwind_switched(t) {
                                t.set_state(TaskState::Ready);
                                percpu::pexit_bump();
                            } else {
                                killunwind::note_reaped(t, TaskState::Ready);
                            }
                        }
                        if t.state == TaskState::Zombie && t.group_killed { killcheck::note_reap(t); }
                        if !t.stop_pending && !t.group_killed {
                            s.sb_slow.store(0, Ordering::Relaxed);
                        }
                        runnable = t.state == TaskState::Ready;
                        if t.state == TaskState::Zombie {
                            Some((t.pid,
                                  ExitStatus { code: t.exit_code, term_signal: t.term_signal },
                                  t.ppid, t.pgid, t.pid == t.tgid, t.wait_reported,
                                  t.mm_released, t.uid, t.address_space.is_some(), t.delayed_leader, t.notice_deferred))
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                {
                    let mut q = cpuq::lock(id);
                    if s.on_cpu.load(Ordering::Relaxed) == id as u32 + 1 { slot::release(idx, id); }
                    cpuq::switch_back(&mut q, id, idx, runnable, out_ns);
                }
                // Deferred sync-wake kicks (see the fast path).
                if owed > 1 || (owed == 1 && runnable) {
                    wake_up_an_idle_cpu();
                } else if owed == 1 {
                    sync_dropped = true;
                    percpu::bump(&percpu::SYNC_DROP);
                }
                // L5.12: a delayed leader stays parked as a Zombie (not removed,
                // not logged) until its group settles.
                let zinfo = match zinfo {
                    Some(z) if z.9 && !group_settled(&rq, z.0) => None,
                    z => z,
                };
                if let Some((zpid, status, ppid, pgid, is_proc, reported, zdone, zuid, has_as, _zdelayed, zdeferred)) = zinfo {
                    reap_deferred = if zdeferred {
                        let dn = rq.get(idx).and_then(|t| t.deferred_notice);
                        Some((rq.get(idx).map(|t| t.tgid).unwrap_or(zpid), dn, parent_of_exit(&rq, ppid)))
                    } else { None };
                    // Log the exit code BEFORE the slot disappears:
                    // a parent polling wait_pid/wait_try on another CPU must
                    // always find the pid either in the queue or in
                    // EXIT_LOG — a gap between remove() and a later
                    // log_exit() makes waitpid return ECHILD.
                    let parent_tgid = rq.find_pid(ppid).map(|p| p.tgid).unwrap_or(ppid);
                    let is_kthread = rq.get(idx).map_or(false, |t| t.kthread);
                    if !is_kthread {
                        log_exit_q(&mut rq, zpid, status, parent_tgid, pgid, is_proc, reported, zdeferred && is_proc);
                        if zdeferred && is_proc { hold_exit_record(zpid); }
                    }
                    let ztgid = rq.get(idx).map(|t| t.tgid).unwrap_or(zpid);
                    release_quiesce_if_owner(ztgid, zpid);
                    // Lane proclife: the Box (and with it this thread's
                    // reference to the group's address space) is dropped
                    // below, after RUN_QUEUE is released. Until then the
                    // group is not done (`group_settled`), and its last
                    // thread's `exit` waits for the drop before it frees the
                    // space itself (`release_exiting_address_space`).
                    if has_as { AS_DROP_TGID[id].store(ztgid, Ordering::Release); drop_marked = true; }
                    let removed = rq.remove(idx);
                    // The last unfinished member of an exited group left
                    // here (two threads exiting at once after their leader,
                    // neither of them last when it looked): this CPU tells
                    // the parent, once the drop below is done.
                    //
                    // Lane lateleader: with this member's own drop pending
                    // (`has_as`) the group cannot be settled here (its mark
                    // is set), and nothing else would look again: the
                    // recheck after the drop does. Without a drop pending the
                    // group may be settled now; a leader reaped here that
                    // still holds the space is marked in this same hold.
                    if has_as {
                        recheck = Some((ztgid, zpid, zuid, parent_tgid, zdone));
                    } else if !zdone && group_settled(&rq, ztgid) {
                        // Defensive: unreachable for user tasks (see the
                        // invariants at the `has_as` / drop_marked sites
                        // above); only kernel threads reach it, where it
                        // does nothing. Logged once if it ever fires.
                        asfree::LL_SETTLE_REAPS.fetch_add(1, Ordering::Relaxed);
                        {
                            static SETTLE_LOGGED: AtomicBool = AtomicBool::new(false);
                            if !SETTLE_LOGGED.swap(true, Ordering::Relaxed) {
                                klog_line(format_args!("[sched] settle-at-removal reached tgid={}\n", ztgid));
                            }
                        }
                        if zpid != ztgid { late_leader = reap_delayed_leader(&mut rq, ztgid); }
                        // Defensive: the leader's drop below
                        // (`finish_reaped_leader`) marks and restores the flag
                        // itself; this keeps it set until the pass ends so the
                        // group cannot settle early on another CPU.
                        if late_leader.as_ref().map_or(false, |l| l.address_space.is_some()) {
                            AS_DROP_TGID[id].store(ztgid, Ordering::Release);
                            drop_marked = true;
                        }
                        late_notice = group_exit_notice(&rq, ztgid, zuid).map(|n| (ztgid, n));
                        wake = Some((parent_tgid, ztgid));
                    }
                    // Last holder of its space? Decided here, with every
                    // removal of this pass done (see `reap_close_space`).
                    // The leader's Box, if it shares it, does the closing.
                    if let Some(r) = removed.as_ref() { zombie_sole = removed_space_unshared(&rq, r); }
                    if let Some(l) = late_leader.as_ref() {
                        leader_sole = removed_space_unshared(&rq, l);
                        if leader_sole && removed.as_ref().map_or(false, |r| match (r.address_space.as_ref(), l.address_space.as_ref()) {
                            (Some(x), Some(y)) => alloc::sync::Arc::ptr_eq(x, y), _ => false }) { zombie_sole = false; }
                    }
                    removed
                } else {
                    None
                }
            };

            if let Some(l) = late_leader.take() { finish_reaped_leader(l, leader_sole); }
            if let Some(t) = zombie {
                // Killed on its way into a futex wait: still in the table.
                if t.group_killed { futex::remove_waiter(t.pid); } else { futex::owner_died(t.pid); }
                if asfree::any_armed() { asfree::drop_delay(t.tgid); }
                // This CPU ran the task to its death and holds the only
                // reference now — safe to run the exit hook and free its
                // kernel stack.  Dropping the Box releases the address space.
                let hook_ptr = TASK_EXIT_HOOK.load(Ordering::Acquire);
                if !hook_ptr.is_null() {
                    let hook: fn(u32) = unsafe { core::mem::transmute(hook_ptr) };
                    hook(t.pid);
                }
                // A leader reaped here never ran `exit` itself when a sibling's
                // group kill took it off-CPU: release its /proc/self/exe slot,
                // or its path leaks (and a reused tgid would inherit a stale name).
                if t.pid == t.tgid { end_names(t.pid); sysacct::free_tgid(t.pid); }
        clear_comm(t.pid);
                free_kstack(t.kernel_stack);
                reap_close_space(&t, zombie_sole);
                drop(t);
                // Lane lateleader: the drop is done. Clear the mark under
                // RUN_QUEUE, as the settle check reads it there, and look at
                // the group again: this may have been the member whose
                // pending drop kept the group from settling, while the
                // others (a delayed leader parked off-CPU) are already done
                // and will not look again.
                if recheck.is_some() {
                    let mut relead: Option<alloc::boxed::Box<Task>> = None;
                    let mut relead_sole = false;
                    let mut resumed = None;
                    {
                        let mut rq = RUN_QUEUE.lock();
                        AS_DROP_TGID[id].store(0, Ordering::Release);
                        if let Some((ztgid, zpid, zuid, zparent, zdone)) = recheck {
                            let lead_ok = match rq.find_pid(ztgid) {
                                None => true,
                                Some(l) => l.state == TaskState::Zombie && l.delayed_leader,
                            };
                            if !zdone && lead_ok && group_settled(&rq, ztgid) {
                                if zpid != ztgid { relead = reap_delayed_leader(&mut rq, ztgid); }
                                if relead.is_some() || zpid == ztgid {
                                    asfree::LL_RECHECK_REAPS.fetch_add(1, Ordering::Relaxed);
                                }
                                if let Some(l) = relead.as_ref() {
                                    relead_sole = removed_space_unshared(&rq, l);
                                    if l.address_space.is_some() {
                                        AS_DROP_TGID[id].store(ztgid, Ordering::Release);
                                    }
                                }
                                late_notice = group_exit_notice(&rq, ztgid, zuid).map(|n| (ztgid, n));
                                // Reportable from this hold on, unless the
                                // leader's drop below marked the group again.
                                if AS_DROP_TGID[id].load(Ordering::Relaxed) == 0 {
                                    resumed = late_notice.take().and_then(|(g, n)| post_exit_signal(&mut rq, g, n));
                                }
                                wake = Some((zparent, ztgid));
                            } else if zdone {
                                wake = Some((zparent, ztgid));
                            }
                        }
                    }
                    if let Some(l) = relead.take() {
                        finish_reaped_leader(l, relead_sole);
                        let mut rq = RUN_QUEUE.lock();
                        AS_DROP_TGID[id].store(0, Ordering::Release);
                        if let Some((g, n)) = late_notice.take() { resumed = post_exit_signal(&mut rq, g, n); }
                    }
                    exit_signal_resumed(resumed);
                    // `group_settled` (a pidfd's "exited") may have changed.
                    percpu::pexit_bump();
                } else if drop_marked {
                    // Only a late leader reaped in this pass's own hold set
                    // the mark (no recheck needed): clear it, as before.
                    AS_DROP_TGID[id].store(0, Ordering::Release);
                    percpu::pexit_bump();
                }
                // Lane waitreap: the task is gone, its stack freed and any
                // lateleader mark cleared; only now may wait4/SIGCHLD see it.
                if let Some(d) = reap_deferred.take() { release_deferred_report(d); }
                if let Some((parent, tgid)) = wake.take() {
                    // The parent may have changed since it was captured
                    // (reparenting): the exit record has the current one.
                    let parent = exit_logged_parent(tgid).unwrap_or(parent);
                    // Also when there is no notice (the parent ignores
                    // SIGCHLD, the exit was auto-reaped): its wait4 must
                    // look again.
                    wake_poll_key_soon(poll_key(poll_class::WAIT, parent));
                    wake_poll_key_soon(poll_key(poll_class::PIDFD, tgid));
                }
                // Only the settle-at-removal case above leaves one (kernel
                // threads, which have no notice).
                if let Some((tgid, n)) = late_notice.take() {
                    let resumed = post_exit_signal(&mut RUN_QUEUE.lock(), tgid, n);
                    exit_signal_resumed(resumed);
                }
            } else if drop_marked {
                // `rq.remove` returned nothing: no drop will run, so the mark
                // set for it must not stay (it would hold the group open).
                let _rq = RUN_QUEUE.lock();
                AS_DROP_TGID[id].store(0, Ordering::Release);
                klog_line(format_args!("[sched] AS_DROP mark cleared without a removed task (cpu {})\n", id));
            }
            // `rq.remove` returned nothing (defensive): still release the held
            // record, or the zombie would never be reportable.
            if let Some(d) = reap_deferred.take() { release_deferred_report(d); }
        } else {
            // Always-on per-CPU idle time (/proc/stat idle jiffies).
            let t_idle = unsafe { arch_monotonic_ns() };
            if IDLE_SINCE[id].load(Ordering::Relaxed) == 0 {
                IDLE_SINCE[id].store(monotonic_ns().max(1), Ordering::Relaxed);
            }
            // x86_64: HLT by default, POLL/MWAIT by knob (arch cpuidle);
            // aarch64: wfi. Entered and left with IRQs masked.
            let idle_acc = &CPU_IDLE_NS[id.min(MAX_CPUS - 1)];
            let before = idle_acc.load(Ordering::Relaxed);
            let steal0 = unsafe { arch_steal_ns_self(id) };
            idle_acc.store(cpusplit::nap_begin(before, t_idle, steal0), Ordering::Relaxed);
            unsafe { arch_cpu_idle(id); }
            // Woken from idle (any interrupt): cheap dead-local-tick check (one
            // rdtsc on the live path, see timer::check_alive).
            #[cfg(target_arch = "x86_64")]
            unsafe { arch_timer_check_alive(); }
            let idle_ns = unsafe { arch_monotonic_ns() }.saturating_sub(t_idle);
            // The CPU waited for the host to run it again after the wake-up: that is stolen time, not idle time.
            let stolen = unsafe { arch_steal_ns_self(id) }.saturating_sub(steal0);
            idle_acc.store(before + idle_ns.saturating_sub(stolen), Ordering::Relaxed);
            if idlestat::enabled() {
                idlestat::on_idle(id, idle_ns);
            }
        }
    }
}

/// Nanoseconds each CPU has spent parked in the idle instruction (hlt/wfi), stolen time not included. Written by that CPU only.
/// While it is parked: what `cpusplit::nap_begin` made of it, so that one load tells a reader the sum with the running nap in it.
static CPU_IDLE_NS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Nanoseconds each CPU ran user code, and system calls and tasks without a user address space. Written by that CPU at switch-back.
static CPU_RAN_NS: [Pad<[AtomicU64; 2]>; MAX_CPUS] = [const { Pad([const { AtomicU64::new(0) }; 2]) }; MAX_CPUS];

/// Only `cpu` itself, at switch-back after `slot::account`: no locked instructions needed. Release: who sees these sees that
/// the dispatch is over (`run_t0`) too, and does not count it twice.
#[inline]
fn count_cpu(cpu: usize, (user, sys): (u64, u64)) {
    let [u, s] = &CPU_RAN_NS[cpu].0;
    u.store(u.load(Ordering::Relaxed) + user, Ordering::Release);
    s.store(s.load(Ordering::Relaxed) + sys, Ordering::Release);
}

/// Cumulative `(user, kernel)` nanoseconds of `cpu` (/proc/stat), the dispatch that is on included. Read without a lock while the
/// CPU goes on, so a look can be off by a system call that ends just then; the next one is right again.
pub fn cpu_ran_ns(cpu: usize) -> (u64, u64) {
    let cpu = cpu.min(MAX_CPUS - 1);
    loop {
        let [u, s] = [0, 1].map(|i| CPU_RAN_NS[cpu].0[i].load(Ordering::Acquire));
        let i = CURRENT_SLOT[cpu].load(Ordering::Relaxed);
        if i >= runqueue::MAX_TASKS { return (u, s); }
        let slot = &slot::SCHED[i];
        let t0 = slot.run.run_t0.load(Ordering::Acquire);
        if t0 == 0 || slot.run.run_cpu.load(Ordering::Relaxed) as usize != cpu { return (u, s); }
        let steal0 = slot.run.run_steal0.load(Ordering::Relaxed);
        let kernel_task = slot.m_pt.load(Ordering::Relaxed) == 0;
        let now = monotonic_ns();
        let sys = sysacct::running_ns(cpu, now);
        let stolen = cpu_steal_ns(cpu).saturating_sub(steal0);
        core::sync::atomic::fence(Ordering::Acquire);
        if slot.run.run_t0.load(Ordering::Relaxed) != t0 { continue; }
        let (du, ds) = cpusplit::ran(now.saturating_sub(t0), stolen, sys);
        return if kernel_task { (u, s + du + ds) } else { (u + du, s + ds) };
    }
}

/// Cumulative idle nanoseconds of `cpu` (feeds /proc/stat), a nap that is not over included. It can fall a little: that the
/// end of a nap was stolen shows only when the CPU runs again.
pub fn cpu_idle_ns(cpu: usize) -> u64 {
    let acc = &CPU_IDLE_NS[cpu.min(MAX_CPUS - 1)];
    let mut v = acc.load(Ordering::Acquire);
    loop {
        if v & cpusplit::NAPPING == 0 { return v; }
        let now = monotonic_ns();
        let steal = cpu_steal_ns(cpu);
        // The nap must still be on after the clock was read, or time after its end would count.
        core::sync::atomic::fence(Ordering::SeqCst);
        let w = acc.load(Ordering::Acquire);
        if w == v { return cpusplit::nap_sum(v, now, steal); }
        v = w;
    }
}

/// Run the registered fd/pipe/socket teardown for `pid`, if one is installed.
///
/// Factored out of [`exit`] so the group-kill paths can run it for every
/// sibling they reap: `kill_next_group_member` stops a thread without that
/// thread ever entering its own `exit`, so nothing else would release its fds.
fn run_exit_teardown(pid: Pid) {
    let hook_ptr = EXIT_TEARDOWN_HOOK.load(Ordering::Acquire);
    if !hook_ptr.is_null() {
        let hook: fn(u32) = unsafe { core::mem::transmute(hook_ptr) };
        hook(pid);
    }
}

/// Run the registered hook for group `tgid`, whose other members are all gone. [`run_exit_teardown`] misses a member that
/// was on a CPU when it was killed: that CPU's dispatch loop reaps it, where nothing may sleep.
fn run_group_settled(tgid: Pid) {
    let hook_ptr = GROUP_SETTLED_HOOK.load(Ordering::Acquire);
    if !hook_ptr.is_null() {
        let hook: fn(u32) = unsafe { core::mem::transmute(hook_ptr) };
        hook(tgid);
    }
}

/// Terminate the *whole* thread group, then the caller — Linux `exit_group(2)`
/// semantics.
///
/// [`exit`] kills only the calling thread. That is the right primitive for a
/// thread returning from its start routine and the wrong one for anything that
/// is meant to end a *process*. A fatal signal (`SIG_DFL` terminate) used to
/// call `exit` directly, so when it landed on a non-leader thread it reaped
/// just that thread and left the process running.
///
/// That was not a rare corner: `deliver_signal_process` deliberately prefers a
/// *blocked* thread as the delivery target (so the signal also wakes it), and
/// in a tokio program the blocked thread is almost always a worker parked in
/// epoll rather than the leader. The result was that `kill -9` on a threaded
/// process succeeded or did nothing depending on which thread happened to be
/// parked at that instant.
///
/// The loop-then-`exit` ordering is required rather than stylistic — see
/// [`kill_next_group_member`]: every sibling must have actually *stopped*
/// before the leader's shared `AddressSpace` may be dropped.
pub fn exit_group(code: i32) -> ! {
    exit_group_as(code, 0)
}

/// [`exit_group`] recording the fatal signal `signo` (0 = a plain exit).
///
/// The signal is stamped on the group only by the thread that wins the claim
/// (lane proclife): a thread that loses it is not the one ending the process,
/// and its stamp used to relabel the owner's death — an `exit_group(42)` raced
/// by a SIGKILL dequeued on a sibling reported "killed by 9" with code 42, and
/// an `execve` owner's new image later died "of" a signal it never got.
fn exit_group_as(code: i32, signo: u32) -> ! {
    let pid = current_pid();
    errtrace_exit(pid, code, signo, "group");
    coredump::release();
    let tgid = match claim_group_exit(pid, Some((code, signo))) {
        GroupExitClaim::Owner { tgid } => tgid,
        GroupExitClaim::AlreadyDying => {
            forward_exit_to_owner(pid, code, signo);
            exit_dying_thread(code)
        }
    };
    if RUN_QUEUE.lock().group_dying(tgid) {
        // Linux: the threads are woken, each runs its own exit, and nobody waits. The last one does the process's part.
        reparent_children(tgid);
        wake_group(tgid, Wake::Exit);
        exit(code)
    }
    if signo != 0 && signo <= 64 {
        let mut rq = RUN_QUEUE.lock();
        for i in rq.thread_slots(tgid) {
            if let Some(t) = rq.get_mut(i) {
                if t.tgid == tgid { t.term_signal = signo as u8 | t.term_signal & coredump::DUMPED; }
            }
        }
    }
    // Before the group kill, while every thread that may have forked a child
    // is still resolvable to this group (see `reparent_children`).
    reparent_children(tgid);
    run_group_kill(code);
    // `exit` does the rest for the group's last thread, which this caller now
    // is: the process fd table, sockets, epoll sets, VT and evdev grabs
    // (keyed by the tgid — a leader reaped above never ran its own `exit`),
    // and the parent's SIGCHLD, sent once the group is reportable.
    exit(code)
}

/// A thread lost the group-exit claim to `owner` while it was itself ending
/// the process. If the owner is a non-leader `execve` (it lives on), the
/// process must still die: record the exit on the owner, which acts on it
/// once its takeover is done (`dethread_current_group`), instead of the exec
/// completing as if nothing happened. A dying owner never looks at it.
fn forward_exit_to_owner(pid: Pid, code: i32, signo: u32) {
    let mut rq = RUN_QUEUE.lock();
    forward_exit_to_owner_locked(&mut rq, pid, code, signo)
}

fn forward_exit_to_owner_locked(rq: &mut runqueue::RunQueue, pid: Pid, code: i32, signo: u32) {
    let tgid = match rq.find_pid(pid) { Some(t) => t.tgid, None => return };
    let owner = rq.find_pid(tgid).map(|l| l.group_exit_owner).unwrap_or(0);
    if owner == 0 || owner == pid || rq.group_dying(tgid) { return; }
    if let Some(o) = rq.find_pid_mut(owner) {
        if o.forced_exit == 0 {
            o.forced_exit = (1u32 << 31) | ((signo & 0xff) << 8) | (code as u32 & 0xff);
        }
    }
}

/// Result of [`claim_group_exit`].
enum GroupExitClaim {
    /// The caller runs the kill loop (or the takeover of a non-leader exec).
    Owner { tgid: Pid },
    /// Another thread is already tearing the group down (or the leader is
    /// already gone). The caller must not run the kill loop.
    AlreadyDying,
}

/// Make the calling thread the one and only thread that runs the group kill
/// loop for its thread group.
///
/// Why one: a thread that finds itself in `exit_group` while a sibling is
/// already running the loop — because that sibling marked it Zombie and its
/// page tables are on the way out, so it faulted; or because two threads
/// took fatal signals at once — would mark the sibling Zombie in turn and
/// spin (IRQs masked) for it to leave its CPU, while the sibling spins for
/// it. Each CPU takes no timer tick from then on; that is the `[WDOG]` wedge
/// behind `kill -9` of a multithreaded process. The second thread must
/// instead just stop, and let the owner's loop find it gone.
///
/// `end`: exit code and signal if the process ends, None for an `execve`.
fn claim_group_exit(pid: Pid, end: Option<(i32, u32)>) -> GroupExitClaim {
    let mut rq = RUN_QUEUE.lock();
    claim_group_exit_locked(&mut rq, pid, end)
}

/// Lane killexec2: called by `check_and_deliver_signals` in the same RUN_QUEUE
/// hold that dequeues a signal whose action is a default kill. Without it, the
/// dequeue and `exit_group_signal`'s own claim were two lock holds apart: an
/// `execve` de-thread claiming the group in between marked this thread Zombie,
/// its resched IPI preempted it inside the gap, and its dispatch loop reaped it
/// with the signal already off its pending set and not yet forwarded. The
/// exec'd image then ran on, killed by nothing (killmt exec_kill on x86_64 TCG,
/// "child not reaped"). Claiming here closes the gap: either this thread owns
/// the group exit (an exec racing it loses its claim and dies), or the owner
/// is a non-leader exec and the kill is recorded on it before the lock drops.
pub(crate) fn claim_fatal_signal_locked(rq: &mut runqueue::RunQueue, pid: Pid, signo: u32) {
    // A process that something else has killed already leaves no core file.
    let first = rq.find_pid(pid).map_or(false, |t| !rq.group_dying(t.tgid));
    match claim_group_exit_locked(rq, pid, Some((128 + signo as i32, signo))) {
        GroupExitClaim::AlreadyDying => forward_exit_to_owner_locked(rq, pid, 128 + signo as i32, signo),
        GroupExitClaim::Owner { .. } => if first { coredump::claimed(rq, pid, signo) },
    }
}

/// Lane exitexec: true when `pid`'s thread group is being torn down by
/// another thread (a group exit or a non-leader `execve` owns it), or `pid`
/// itself was already marked for reaping. `clone`/`fork` check it in the
/// RUN_QUEUE hold that enqueues the child, the same lock the owner's claim
/// takes, so a child is either visible to the owner's kill loop or never
/// created. Without it, a leader inside `clone(CLONE_THREAD)` while a sibling
/// exec'd was only parked by `take_over_leader` (the phase after the sibling
/// kill loop) and finished its clone first: the new thread outlived the
/// de-thread, ran on in the old image beside the new one, and the process
/// could no longer be reaped (killmt exec_exit "child not reaped", 2 tasks
/// left). Linux: copy_process fails with -ERESTARTNOINTR on a pending fatal
/// signal, which de_thread's zap sends every other thread.
pub(crate) fn group_exiting_locked(rq: &runqueue::RunQueue, pid: Pid) -> bool {
    let me = match rq.find_pid(pid) { Some(t) => t, None => return true };
    if me.group_killed || rq.group_dying(me.tgid) { return true; }
    let owner = rq.find_pid(me.tgid).map_or(0, |l| l.group_exit_owner);
    owner != 0 && owner != pid
}

fn claim_group_exit_locked(rq: &mut runqueue::RunQueue, pid: Pid, end: Option<(i32, u32)>) -> GroupExitClaim {
    let tgid = match rq.find_pid(pid) { Some(t) => t.tgid, None => return GroupExitClaim::AlreadyDying };
    let leader = match rq.find_pid_mut(tgid) { Some(l) => l, None => return GroupExitClaim::AlreadyDying };
    let mark = end.filter(|_| killunwind::on() && leader.group_dying == 0);
    let other = leader.group_exit_owner != 0 && leader.group_exit_owner != pid;
    // With the option on, a kill or an exit wins against an `execve` that waits for its siblings: its loop sees the mark.
    if other && mark.is_none() { return GroupExitClaim::AlreadyDying; }
    // An `execve` in a process that was killed already.
    if end.is_none() && leader.group_dying != 0 { return GroupExitClaim::AlreadyDying; }
    if !other { leader.group_exit_owner = pid; }
    if let Some((code, signo)) = mark {
        // From here every thread that returns to user mode ends itself (`signal::deliver_pending_signals`); published in the
        // hold that makes the claim, or a sibling could park for an owner that waits for nobody.
        leader.group_dying = monotonic_ns().max(1);
        leader.group_exit_code = code;
        // Also for a leader that has ended before its threads.
        leader.exit_code = code;
        if (1..=64).contains(&signo) {
            for i in rq.thread_slots(tgid) {
                if let Some(t) = rq.get_mut(i) { t.term_signal = signo as u8; }
            }
        }
    }
    // Every other thread must now see the owner on its way back to user
    // space (and park for the kill loop): wake its signal check.
    rq.sig_kick_group(tgid);
    // A stop request from a sibling must not park the owner mid-teardown.
    if let Some(me) = rq.find_pid_mut(pid) { me.stop_pending = false; }
    GroupExitClaim::Owner { tgid }
}

/// Reap every other member of the calling thread's group (see
/// [`kill_next_group_member`]). Waiting for a member that is mid-flight on
/// another CPU keeps an IRQ window open: the kick is a reschedule IPI, and
/// the other CPU may in turn be waiting on *this* CPU for a TLB-shootdown
/// acknowledgement — a bare IRQ-off spin here would deadlock the pair.
fn run_group_kill(code: i32) {
    let tgid = tgid_of(current_pid());
    let mut deferred = DeferWait::new();
    let any = run_group_kill_except(code, 0, &mut deferred);
    deferred.done();
    // An `execve` that lost: the others end themselves (`killunwind`) and still use what they have.
    if RUN_QUEUE.lock().group_dying(tgid) { return; }
    if any { run_group_settled(tgid); }
    // After the holds: a socket that a dead thread still held would stay open.
    drop_tables_left(tgid);
}

/// The loop of [`run_group_kill`]; it leaves the member `skip` alone (0 = none). Was there any other member?
fn run_group_kill_except(code: i32, skip: Pid, deferred: &mut DeferWait) -> bool {
    let mut any = false;
    loop {
        match kill_next_group_member(code, skip) {
            GroupKillStep::Done        => break,
            GroupKillStep::Reaped(pid) => { run_exit_teardown(pid); irq_window(); }
            GroupKillStep::Kicking     => { irq_window(); core::hint::spin_loop(); }
            GroupKillStep::Deferred(t) => deferred.wait(t),
        }
        any = true;
    }
    any
}

/// The caller ended all other threads of group `tgid`. One that was running
/// was removed by its CPU's dispatch loop, which can close nothing: if it had
/// a descriptor table of its own (`unshare(CLONE_FILES)`), that table and its
/// files are still there. The caller, in task context, gives them back.
fn drop_tables_left(tgid: Pid) {
    // A pass takes the thread's entry out, so this ends; the bound is only
    // for a kernel without the hook.
    for _ in 0..=fdkey::SLOTS {
        let Some(tid) = fdkey::left_by(tgid, current_pid()) else { break };
        // Only the table: the task is gone, its number may be another's.
        run_own_table_hook(tid);
    }
}

fn run_own_table_hook(tid: Pid) {
    let hook_ptr = OWN_TABLE_HOOK.load(Ordering::Acquire);
    if !hook_ptr.is_null() {
        let hook: fn(u32) = unsafe { core::mem::transmute(hook_ptr) };
        hook(tid);
    }
}

/// Pacing for a group kill (or exec) that is waiting for a sibling to leave
/// the kernel (`GroupKillStep::Deferred`, lane loginhang): the sibling holds a
/// sleeping lock (or is queued for one) and may need a device command or a
/// queue of filesystem requests — up to seconds on a slow USB stick — to get
/// out, so the caller sleeps 1 ms per round instead of spinning, and says
/// once every 5 s whom it is waiting for.
///
/// With `killunwind` every member inside a system call is waited for, and they are woken again now and then: a wait that
/// looks for the kill only before it goes to sleep misses the first time.
struct DeferWait { start: u64, since: u64, last_report: u64, next_wake: u64, wake_gap: u64 }

impl DeferWait {
    fn new() -> Self { DeferWait { start: monotonic_ns(), since: 0, last_report: 0, next_wake: 0, wake_gap: 1_000_000 } }

    /// The group kill is over.
    fn done(&self) { killunwind::note_kill(monotonic_ns().saturating_sub(self.start), self.since != 0); }

    fn wait(&mut self, target: Pid) {
        let now = monotonic_ns();
        if self.since == 0 { self.since = now; self.last_report = now; wake_deferred_siblings(); }
        if killunwind::on() && now >= self.next_wake {
            wake_group(current_tgid(), Wake::Exec);
            self.next_wake = now.saturating_add(self.wake_gap);
            self.wake_gap = (self.wake_gap * 2).min(128_000_000);
        }
        if now.saturating_sub(self.last_report) >= 5_000_000_000 {
            self.last_report = now;
            irqctx::raw_log("[EXIT] pid "); irqctx::raw_dec(current_pid() as u64);
            irqctx::raw_log(": waiting "); irqctx::raw_dec(now.saturating_sub(self.since) / 1_000_000);
            irqctx::raw_log(" ms for thread "); irqctx::raw_dec(target as u64);
            irqctx::raw_log(" to leave the kernel (");
            let (locks, node, call) = RUN_QUEUE.lock().find_pid(target)
                .map_or((0, false, None), |t| (ksync::klocks_held(t), ksync::wait_node_linked(t), killunwind::syscall_of(t)));
            irqctx::raw_dec(locks as u64);
            irqctx::raw_log(" sleeping lock(s) held/queued");
            if node { irqctx::raw_log(", asleep on a semaphore or wait queue"); }
            if let Some(nr) = call { irqctx::raw_log(", system call "); irqctx::raw_dec(nr as u64); }
            irqctx::raw_log(")\n");
        }
        let deadline = now.saturating_add(1_000_000);
        if irqctx::can_sleep() {
            // A member that has left its system call says so (`park_for_group_exit`).
            if killunwind::on() {
                block_on_poll_prepare_tag(deadline, &PollTag::keyed(&[poll_key(poll_class::GROUP_EXIT, current_tgid())], 0));
            } else {
                block_on_poll_prepare_masked(deadline, POLL_MASK_TIMED_ONLY);
            }
            if monotonic_ns() >= deadline { block_on_poll_cancel(); } else { block_on_poll_commit(); }
        } else {
            while monotonic_ns() < deadline { irq_window(); core::hint::spin_loop(); }
        }
    }
}

/// Wake the threads of the caller's group that sleep while they hold (or queue for) a sleeping lock, once, after
/// `group_exit_owner` is set: a wait that a kill ends (`KRawMutex::lock_killable`, a FUSE request) checks again and
/// gives up; every other wait finds its condition false and sleeps again. One that goes to sleep later checks after its
/// prepare, so it is not missed.
fn wake_deferred_siblings() {
    let me = current_pid();
    let mut woke = false;
    {
        let mut rq = RUN_QUEUE.lock();
        let Some(tgid) = rq.find_pid(me).map(|t| t.tgid) else { return };
        for i in rq.thread_slots(tgid) {
            if let Some(t) = rq.get_mut(i) {
                if t.tgid == tgid && t.pid != me && t.state == TaskState::Blocked && ksync::pinned(t) {
                    t.set_state(TaskState::Ready);
                    woke = true;
                }
            }
        }
    }
    if woke { wake_up_an_idle_cpu(); }
}

/// Members [`wake_group`] looks at in one RUN_QUEUE hold.
const WAKE_SLICE: usize = 256;

/// Who calls [`wake_group`].
#[derive(Clone, Copy, PartialEq)]
enum Wake {
    /// The sender of a fatal signal. It may hold a spinlock that an interrupt handler takes: no interrupt windows.
    Sender,
    /// The thread that ends the process.
    Exit,
    /// An `execve` that waits: only those inside the kernel, its loop takes the others where they are. Comes back until all are
    /// out, so that one missed here is woken the next time.
    Exec,
}

/// What became of a thread that is to leave the kernel. `Nothing`: it runs already, or its tracer looks at its end.
enum DyingWake { Nothing, Ready, Kick(usize) }

/// Thread `t` of a dying process, in slot `i`: once for each, whoever calls and however often; None: it was done before, or is
/// in `exit()`. Under RUN_QUEUE.
fn wake_dying(t: &mut Task, i: usize) -> Option<DyingWake> {
    if t.exiting || t.state == TaskState::Zombie || slot::slot(i).kill_woken.swap(true, Ordering::Relaxed) { return None; }
    Some(if ptrace::in_dying_stop(t) { DyingWake::Nothing } else { wake_off(t) })
}

/// A stop or a freeze does not hold a dying thread (Linux: SIGKILL wakes both).
fn wake_off(t: &mut Task) -> DyingWake {
    ptrace::kill_stop(t);
    t.stop_pending = false;
    t.frozen = false;
    match t.state {
        TaskState::Stopped => { t.set_state(TaskState::Ready); signal::clear_block_fields(t); DyingWake::Ready }
        TaskState::Blocked => { t.set_state(TaskState::Ready); DyingWake::Ready }
        _ => t.on_cpu().filter(|&c| c < MAX_CPUS).map_or(DyingWake::Nothing, DyingWake::Kick),
    }
}

/// Make the other threads of `tgid` run, so that they leave their system calls (`killunwind`): a sleeping or stopped one is made
/// ready, the CPU of a running one is kicked (it may be in user mode or in a KVM guest). `WAKE_SLICE` of them in one hold.
fn wake_group(tgid: Pid, who: Wake) {
    let me = current_pid();
    // Where the next slice starts: a thread not looked at yet. It is still asleep as a rule, so the list is walked once.
    let mut from: Option<(usize, Pid)> = None;
    loop {
        let (mut seen, mut woken) = (0usize, 0usize);
        let mut more = false;
        let mut kick = [false; MAX_CPUS];
        {
            let mut rq = RUN_QUEUE.lock();
            let resume = from.take().map(|(i, pid)| (i, rq.get(i).map_or(false, |t| t.pid == pid && t.tgid == tgid)));
            let walk = match resume {
                Some((i, true)) => rq.thread_slots_from(i),
                // It has left. An `execve` comes back anyway; the others start again, and the marks skip those done.
                Some((_, false)) if who == Wake::Exec => return,
                _ => rq.thread_slots(tgid),
            };
            for i in walk {
                let Some(t) = rq.get_mut(i) else { continue };
                if seen == WAKE_SLICE { more = true; from = Some((i, t.pid)); break; }
                if t.pid == me || t.state == TaskState::Zombie { continue; }
                let wake = if who == Wake::Exec {
                    seen += 1;
                    if !killunwind::must_unwind(t) { continue; }
                    wake_off(t)
                } else {
                    let Some(w) = wake_dying(t, i) else { continue };
                    seen += 1;
                    w
                };
                match wake { DyingWake::Ready => woken += 1, DyingWake::Kick(c) => kick[c] = true, DyingWake::Nothing => {} }
            }
        }
        if woken > 0 { killunwind::note_woken(woken); wake_up_an_idle_cpu(); }
        for (c, &k) in kick.iter().enumerate() { if k { trigger_preempt(c); } }
        if !more { return; }
        if who == Wake::Sender { mm::paging::tlb_service_pending(); } else { irq_window(); }
    }
}

/// Terminate the calling thread because its group is already being torn
/// down by another thread (see [`claim_group_exit`]). Parks the thread off
/// the CPU; the owner's loop reaps it (or takes over its pid). No fd teardown, no
/// `clear_child_tid`, no SIGCHLD: those are process-level and the owner
/// does them exactly once.
fn exit_dying_thread(code: i32) -> ! {
    let tgid = current_tgid();
    if RUN_QUEUE.lock().group_dying(tgid) {
        // Whoever marked the group may not have woken the others: a fatal signal is marked where it is dequeued, and if an
        // `execve` owned the group by then, the caller's own claim comes here. Threads woken before are not woken again.
        wake_group(tgid, Wake::Exit);
        exit(code)
    }
    {
        let mut rq = RUN_QUEUE.lock();
        if let Some(t) = rq.find_pid_mut(current_pid()) {
            // The group-exit owner walks it (see `robust`).
            robust::stash(t.tgid, t.pid, core::mem::take(&mut t.robust_list));
        }
    }
    // Lane proclife: park for the owner's loop instead of turning Zombie on
    // our own. The owner reaps a parked thread in place — or, for the leader
    // of a non-leader `execve`, takes over its pid (`take_over_leader`). A
    // leader that made itself a Zombie here was reaped by its CPU as a
    // *process* exit: the parent saw the process die mid-exec, and the
    // exec'd image went on under the exec'ing thread's own pid.
    signal::park_for_group_exit()
}

/// Terminate the whole thread group *because of a fatal signal*, recording
/// `signo` so `wait4`/`waitid` can report `WIFSIGNALED`/`WTERMSIG`.
///
/// Every default-action kill must come through here rather than
/// `exit_group(128 + signo)`. `128 + signo` is the shell's way of showing a
/// signal death in `$?`; the kernel's wait status has its own encoding (see
/// [`ExitStatus::wait_status`]), and passing the shell convention off as an
/// exit code makes `WIFEXITED` true for a killed process. The `128 + signo`
/// code is still stored, because the serial exit log and `get_exit_code`
/// have always shown it and it is unambiguous alongside `term_signal`.
///
/// The stamping pass runs *before* the group kill: `kill_next_group_member`
/// can reap and log a sibling immediately, and once logged its `ExitRecord`
/// is immutable, so a signal recorded afterwards would be lost for exactly
/// the members that died first.
pub fn exit_group_signal(signo: u32) -> ! {
    coredump::before_exit(signo);
    exit_group_as(128 + signo as i32, signo)
}

/// [`exit_group_signal`] without a core file: in the middle of kernel code that cannot go on (it may hold sleeping locks), or
/// after an exception entry that saved no `UserFrame`.
pub fn exit_group_signal_in_kernel(signo: u32) -> ! { exit_group_as(128 + signo as i32, signo) }

/// POSIX `execve` thread-group teardown ("de-thread"): terminate **every other
/// thread** in the calling thread's group, then make the caller the sole
/// surviving thread and its own group leader.
///
/// When any thread `execve`s, the entire old program image is replaced, so all
/// sibling threads — which are executing code and standing on stacks that
/// belong to the image about to vanish — must cease to exist (POSIX
/// "all threads other than the calling thread are terminated"). LeandrOS
/// previously skipped this: [`sys_execve`] called `replace_address_space`
/// directly, giving the *caller* a fresh address space while leaving every
/// sibling running on the now-orphaned old one. A COSMIC component that spawned
/// a worker thread and then re-exec'd (leader `execve` with `others > 0`) left
/// that worker running cosmic-comp code on a stale address space; the worker's
/// next page fault resolved against the *leader's new* AS
/// (`lock_leader_address_space` → tgid → leader), never found its stack, and
/// was killed — and if the orphan owned the old AS, its teardown freed the page
/// tables under any still-running sibling (an external-abort-on-table-walk).
///
/// Reuses [`kill_next_group_member`]'s loop, so the same "every sibling has
/// actually *stopped* before its address space may change" ordering guarantee
/// applies. The caller keeps its own kernel stack and continues into
/// `replace_address_space`.
///
/// **A non-leader caller takes over the leader's pid** (Linux `de_thread`:
/// the exec'ing thread becomes the group leader and inherits its tid, so the
/// process keeps its pid across the exec). This is what keeps every
/// per-process table valid: fd tables, sockets, epoll instances, the exe
/// path, POSIX timers, the tty/VT tables, signal dispositions and the
/// `pid → tgid` side table are all keyed by the tgid, and the tgid never
/// changes. The alternative — promoting the caller to a *new* single-thread
/// group under its own pid — is what this used to do, and it went wrong in
/// three ways at once: the kill loop reaped the old leader as a *process*
/// (its whole fd table torn down, the parent handed a spurious exit), the
/// side table and this CPU's cached tgid still said "old leader" until the
/// next dispatch, and once they caught up the new image found an empty fd
/// table under its new key. See [`take_over_leader`] for the exchange.
///
/// False: the process is dying instead, by a sibling that was faster. The
/// caller gives back what it holds and returns from its system call; the
/// thread ends there ([`exec_lost`]).
#[must_use]
pub fn dethread_current_group() -> bool {
    let pid = current_pid();
    // An execve racing a fatal signal on a sibling: the process is dying,
    // so the exec never happens — this thread dies with the rest.
    let tgid = match claim_group_exit(pid, None) {
        GroupExitClaim::Owner { tgid } => tgid,
        GroupExitClaim::AlreadyDying => return false,
    };
    if thread_count(tgid) > 1 { exec_takes_children(pid, tgid); }
    prof::stamp(51);
    if pid == tgid {
        run_group_kill(0);
        prof::stamp(52);
        {
            let mut rq = RUN_QUEUE.lock();
            if let Some(t) = rq.find_pid_mut(pid) {
                // Killed while it waited (`killunwind`).
                if t.group_dying != 0 { return false; }
                // The caller lives on as a single-thread group and is not exiting.
                t.group_exit_owner = 0;
            }
        }
        return !forced_exit_pending();
    }
    // Non-leader: every *other* sibling first, the leader last — its Task
    // carries the process-level state the caller inherits in the exchange,
    // and it must still be there when that happens.
    let mut deferred = DeferWait::new();
    run_group_kill_except(0, tgid, &mut deferred);
    loop {
        match take_over_leader(pid, tgid) {
            GroupKillStep::Done        => break,
            GroupKillStep::Reaped(old) => { run_exit_teardown(old); break; }
            GroupKillStep::Kicking     => { irq_window(); core::hint::spin_loop(); }
            GroupKillStep::Deferred(t) => deferred.wait(t),
        }
    }
    deferred.done();
    // Killed while it waited (`killunwind`), or right after: threads that end themselves still use what they have.
    if RUN_QUEUE.lock().group_dying(current_tgid()) { return false; }
    run_group_settled(tgid);
    drop_tables_left(tgid);
    !forced_exit_pending()
}

/// Did a sibling end the process while this thread owned the group for its exec (`forward_exit_to_owner`)?
fn forced_exit_pending() -> bool {
    RUN_QUEUE.lock().find_pid(current_pid()).map_or(false, |t| t.forced_exit != 0)
}

/// End of an exec that [`dethread_current_group`] refused, once the exec has
/// let go of everything: the process dies now, with the status of the sibling
/// that ended it, instead of the exec completing — Linux's `de_thread` failing
/// on `signal_group_exit`. The caller is the group's only thread and its
/// leader here, and still on the old image; or its group is another thread's
/// to end, and it parks for that one.
pub fn exec_lost() -> ! {
    exit_if_forced();
    exit_dying_thread(0)
}

fn exit_if_forced() {
    let f = {
        let mut rq = RUN_QUEUE.lock();
        rq.find_pid_mut(current_pid()).map_or(0, |t| core::mem::replace(&mut t.forced_exit, 0))
    };
    if f == 0 { return; }
    let (signo, code) = ((f >> 8) & 0xff, (f & 0xff) as i32);
    if signo != 0 { exit_group_signal(signo) } else { exit_group(code) }
}

/// The pid exchange behind a non-leader `execve` (see
/// [`dethread_current_group`]): the calling thread `pid` becomes the thread
/// whose pid is `tgid`, and the old leader's `Task` — already off every CPU —
/// retires under the caller's old pid, exactly as a plain thread exit would.
///
/// Returns `Kicking` while the leader is still on another CPU (its registers
/// are live there; the caller spins as for any other sibling), `Reaped(old)`
/// once the exchange is done and the old leader's Task has been reaped under
/// the caller's old pid `old`, or `Done` if the leader was already gone (a
/// `pthread_exit` from `main` racing the exec) — then the caller simply
/// becomes a fresh single-thread group under its own pid, and the cached
/// tgid and the side table are re-keyed with it.
///
/// What the caller inherits from the leader's slot is exactly the state this
/// kernel keeps *leader-only*: `ppid`/`pgid`/`sid` (`setpgid` writes the
/// leader), the credentials, the signal disposition table (`sigaction` and
/// `reset_handlers_on_exec` write the leader), the process-level pending set
/// with its payloads, the job-control stop/continue bookkeeping, and the
/// leader's reply port (its owner in the port table is `tgid`, which is now
/// the caller). The leader's own thread-pending signals are merged in too:
/// after the exchange the caller *is* that tid, and a SIGKILL that was on
/// its way to the leader must still end the process. Per-thread state — the
/// signal mask, cwd, umask, altstack, TLS, the kernel stack — stays the
/// caller's own. Children the caller forked carry its *thread* pid as
/// `ppid` (`fork_current` records the forking thread), so they are
/// re-parented to `tgid` or `wait4` would never find them again.
///
/// The exchange happens under one `RUN_QUEUE` hold together with the
/// leader's removal, so no lookup can observe two tasks with the same pid.
/// `CURRENT_PID` for this CPU is updated in the same hold — the dispatch
/// loop's switch-back identity check reads it (not a copy taken at
/// dispatch) for exactly this reason.
fn take_over_leader(pid: Pid, tgid: Pid) -> GroupKillStep {
    let cpu = unsafe { cpu_id() };
    let mut rq = RUN_QUEUE.lock();
    // The process was killed: the `execve` is off (`dethread_current_group` looks again).
    if rq.group_dying(tgid) { return GroupKillStep::Done; }
    let me_idx = match rq.find_pid_idx(pid) { Some(i) => i, None => return GroupKillStep::Done };
    let lidx = match rq.find_pid_idx(tgid) {
        Some(i) => i,
        None => {
            // Leader already reaped: promote in place. The tgid changes, so
            // the two caches that mirror it must follow (this is the "never
            // reassigned" assumption `CURRENT_TGID` documents — this is the
            // one exception, and it is re-published here).
            if let Some(me) = rq.get_mut(me_idx) {
                me.tgid = pid;
                runqueue::TASK_GEN.fetch_add(1, core::sync::atomic::Ordering::Release);
                // A thread's exit_signal is 0; as the new leader it reports
                // to the parent with SIGCHLD (Linux de_thread).
                me.exit_signal = 17;
                slot::publish(me);
                me.group_exit_owner = 0;
                me.sig_kick();
            }
            rq.note_ppid(me_idx);
            // The process goes on under a new tgid: its children, running
            // and exited, go with it, whichever thread forked them.
            for i in rq.child_slots(tgid) {
                // The caller itself: a thread's `ppid` is the thread that created
                // it. As its own child it would keep wait(-1) from ECHILD.
                if i == me_idx { continue; }
                if let Some(t) = rq.get_mut(i) { t.ppid = pid; }
                rq.note_ppid(i);
            }
            EXIT_LOG.lock().reparent(tgid, pid);
            rq.note_leader_promoted();
            pid_tgid_insert(pid, pid);
            CURRENT_TGID[cpu].store(pid, Ordering::Relaxed);
            return GroupKillStep::Done;
        }
    };

    // Lane loginhang: a leader inside kernel code holding (or queued for) a
    // sleeping lock is not taken over in place (see `GroupKillStep::Deferred`).
    if let Some(l) = rq.get(lidx) {
        // Nor one in its own `exit()`, as in `kill_next_group_member`: it ends as a Zombie, with every step done. (`exiting` is
        // set under this lock, so this holds below too.)
        if l.exiting && l.state != TaskState::Zombie { return GroupKillStep::Deferred(l.pid); }
        if ksync::pinned(l) { return GroupKillStep::Deferred(l.pid); }
        // Nor one inside a system call that it is to leave by itself.
        if killunwind::must_unwind(l) { return GroupKillStep::Deferred(l.pid); }
    }
    let was = rq.get(lidx).map_or(TaskState::Zombie, |l| l.state);
    let had_vfork = {
        // Off-CPU (Ready, Blocked or parked Stopped): nothing executes on
        // its stack. Zombie from here on, in the same hold that removes it
        // (lane percpu: decided and set under its queue lock, so no pick
        // can dispatch it in between).
        let parked = rq.try_park(lidx, TaskState::Zombie);
        let leader = rq.get_mut(lidx).unwrap();
        if let Err(lcpu) = parked {
            // Its registers are live on another CPU. It is NOT marked Zombie
            // the way `kill_next_group_member` does: that CPU's switch-back
            // reaps a Zombie on the spot, and with `pid == tgid` it would log
            // a *process* exit (the parent's wait4 would see the process die
            // while it is in fact exec'ing) and free the very slot this
            // exchange needs. Ask it to park instead — `stop_pending` is the
            // one flag the switch-back honours from another CPU — and come
            // back once it is off the CPU.
            leader.stop_pending = true;
            slot::mark_sb_slow(leader.slot);
            leader.sig_kick();
            drop(rq);
            trigger_preempt(lcpu);
            return GroupKillStep::Kicking;
        }
        // As in `kill_next_group_member`: it may have run since the look above.
        if was != TaskState::Zombie && (ksync::pinned(leader) || killunwind::must_unwind(leader)) {
            leader.set_state(TaskState::Ready);
            return GroupKillStep::Deferred(tgid);
        }
        killcheck::note_reap(leader);
        killunwind::note_reaped(leader, was);
        leader.exit_code = 0;
        core::mem::replace(&mut leader.vfork_pending, false)
    };
    if had_vfork { rq.unblock_port(VFORK_WAIT_CHANNEL); }

    ptrace::before_takeover(&mut rq, pid, tgid);
    // Copy out what the caller inherits, then exchange the pids.
    let (ppid, pgid, sid, creds, actions, shared_pending, pending, info, stop, reply_port, wait_reported) = {
        let l = rq.get(lidx).unwrap();
        (l.ppid, l.pgid, l.sid,
         (l.uid, l.gid, l.euid, l.egid, l.suid, l.sgid, (l.no_new_privs, l.fsuid, l.fsgid, l.dumpable)),
         l.signal_actions, l.shared_signal_pending, l.signal_pending, l.signal_info,
         (l.stop_signal, l.stop_reported, l.cont_pending),
         l.reply_port, l.wait_reported)
    };
    let rlimits = rq.get(lidx).unwrap().rlimits; // per process: lives on the leader
    let start_ns = rq.get(lidx).unwrap().start_ns; // so does the start time: it is the same process (Linux de_thread)
    let ptracer = rq.get(lidx).unwrap().ptracer;
    // The old leader never runs its own exit: the caller walks its robust
    // list (owner TID `tgid`) before the address space is replaced.
    robust::stash(tgid, tgid, core::mem::take(&mut rq.get_mut(lidx).unwrap().robust_list));
    let old_pid = pid;
    // Queued RT signals: the caller's private queue follows its pid change,
    // and the leader's (keyed `tgid`) becomes the caller's with the bits.
    rq.rtq.rekey(old_pid, tgid);
    {
        // A private RT signal pending on both: the leader's slot instance
        // queues behind the caller's own instead of being dropped.
        let mine = rq.get(me_idx).map_or(0, |m| m.signal_pending);
        let mut both = pending & mine & rtq_mask();
        while both != 0 {
            let b = both.trailing_zeros();
            both &= both - 1;
            rt_requeue(&mut rq, tgid, b + 1, info[b as usize]);
        }
    }
    {
        let me = rq.get_mut(me_idx).unwrap();
        me.rlimits = rlimits;
        me.start_ns = start_ns;
        me.ptracer = ptracer;
        me.pid  = tgid;
        me.ppid = ppid; me.pgid = pgid; me.sid = sid;
        // The thread's exit_signal was 0: as the leader it reports with
        // SIGCHLD, whatever the old leader's was (Linux de_thread).
        me.exit_signal = 17;
        (me.uid, me.gid, me.euid, me.egid, me.suid, me.sgid, (me.no_new_privs, me.fsuid, me.fsgid, me.dumpable)) = creds;
        cred::bump_gen();
        me.signal_actions = actions;
        // Only the payload slots whose bits are actually taken over move,
        // never the whole array (see `Task::signal_info`).
        me.shared_signal_pending |= shared_pending;
        let new_bits = pending & !me.signal_pending;
        me.signal_pending |= pending;
        // Process-level RT instances are queued, not in the slot (see
        // `rtq`): only a newly taken private bit brings its slot along.
        for bit in 0..64 {
            if ((shared_pending & !rtq_mask()) | new_bits) & (1u64 << bit) != 0 {
                me.signal_info[bit] = info[bit];
            }
        }
        (me.stop_signal, me.stop_reported, me.cont_pending) = stop;
        me.stop_pending = false;
        me.wait_reported = wait_reported;
        percpu::pexit_bump();
        me.group_exit_owner = 0;
        // Pending sets were merged in: re-evaluate on the way out.
        me.sig_kick();
        // The caller's own reply port is owned by `old_pid` in the port
        // table and is released with it below; the leader's is owned by
        // `tgid` — the caller's pid from here on.
        me.reply_port = reply_port;
        slot::publish(me);
    }
    {
        let leader = rq.get_mut(lidx).unwrap();
        leader.pid = old_pid;
        percpu::pexit_bump();
        slot::publish(leader);
    }
    // Keep the run queue's pid → slot hint current (a stale hint is only
    // slower, never wrong — see `RunQueue::pid_index`).
    rq.reindex(me_idx);
    rq.note_ppid(me_idx);
    rq.note_ppid(lidx);
    rq.reindex(lidx);
    // Children forked by this thread name its old tid as parent: `rq.remove`
    // below, which retires that tid, makes them name the process.
    // A descriptor table of its own follows its task: the caller keeps its
    // table for the new image, the leader's is closed with the leader.
    fdkey::exchange(old_pid, tgid);
    CURRENT_PID[cpu].store(tgid, Ordering::Relaxed);
    // `me.reply_port` was just overwritten with the leader's (above): the
    // per-CPU cache `current_reply_port()`/IPC reply path reads is keyed by
    // CPU, not by pid, so it must follow the exchange here too — the same
    // pairing `set_current_reply_port` keeps. Leaving the pre-exec value
    // cached would silently reply on the old thread's port after exec.
    CURRENT_REPLY_PORT[cpu].store(reply_port, Ordering::Relaxed);

    // Reap the old leader's Task under the caller's old pid: a *thread*
    // exit — no process exit record, no fd teardown for `tgid`, no SIGCHLD.
    // `remove` retires `old_pid` from the pid→tgid side table; the
    // `tgid → tgid` entry the leader registered at creation is the caller's
    // now and stays.
    let parent_tgid = rq.find_pid(ppid).map(|p| p.tgid).unwrap_or(ppid);
    log_exit(&mut rq, old_pid, ExitStatus { code: 0, term_signal: 0 }, parent_tgid, pgid, false, false);
    release_quiesce_if_owner(tgid, tgid);
    let reaped = rq.remove(lidx);
    drop(rq);

    // The leader may have been parked in futex_wait: that registration is
    // keyed by `tgid`, which now names the (running) caller, and a stale
    // slot would swallow a future wake for the new image.
    futex::remove_waiter(tgid);
    // The caller's own old number names nobody any more.
    futex::owner_died(old_pid);

    if let Some(t) = reaped {
        let hook_ptr = TASK_EXIT_HOOK.load(Ordering::Acquire);
        if !hook_ptr.is_null() {
            let hook: fn(u32) = unsafe { core::mem::transmute(hook_ptr) };
            hook(t.pid);   // == old_pid: releases the caller's old reply port
        }
        free_kstack(t.kernel_stack);
    }
    GroupKillStep::Reaped(old_pid)
}

pub fn exit(code: i32) -> ! {
    let pid = current_pid();
    errtrace_exit(pid, code, 0, "thread");
    // A kernel thread is not a process: defensive diversion.
    if RUN_QUEUE.lock().find_pid(pid).map_or(false, |t| t.kthread) { kthread_exit(); }
    let leaves = THREAD_EXIT_HOOK.load(Ordering::Acquire);
    if !leaves.is_null() {
        // SAFETY: only `set_thread_exit_hook` stores here.
        let hook: fn() = unsafe { core::mem::transmute(leaves) };
        hook();
    }

    // Release this task's fds *before* it becomes a zombie.
    //
    // The `EXIT`/`EXIT_GROUP` syscalls already call `vfs_close_all_current()`
    // on the way in, but they are not the only way a task dies: a default-
    // action signal (`SIG_DFL` terminate), a failed signal-frame write, and a
    // corrupt `rt_sigreturn` frame all call straight into here from
    // `sched::signal`. Those paths used to skip fd teardown entirely, so a
    // process killed by a signal while holding a pipe's write end left the
    // ring's writer count above zero forever — the reader at the other end
    // then blocked permanently instead of seeing EOF, which is the shell-wedge
    // signature, and the ring slot leaked from a pool of only MAX_PIPES = 16.
    // Ctrl-C'ing enough pipelines would exhaust it.
    //
    // Running it here rather than from the reap hook is deliberate: this is
    // still the dying task's own context, with its address space live and no
    // scheduler lock held, so a blocking IPC call into the VFS is as safe as
    // it is from the `EXIT` syscall. The reap hook has none of those
    // properties. Re-running teardown for a task that came through `EXIT` is
    // harmless — the second pass finds an empty fd table and does nothing.
    //
    // Lane proclife: the fd table, sockets and epoll sets belong to the
    // *process* (keyed by the tgid), so they go with its last thread, not
    // with the leader: a leader's pthread_exit tore them down under siblings
    // still using them. `exiting` is set under the lock that decides, so of
    // two threads exiting at once exactly one finds itself last.
    //
    // A thread whose group another thread is tearing down (a group kill, a
    // non-leader execve: `group_exit_owner`) leaves its death to that owner
    // and parks for its loop. Turning itself into a Zombie here made a
    // leader's exit during an exec takeover a *process* exit: the parent was
    // told the process died, and the exec'd image lost its pid.
    let (tgid, last, code, dying_ns, woke, resumed) = {
        let mut rq = RUN_QUEUE.lock();
        let tgid = rq.find_pid(pid).map(|t| t.tgid).unwrap_or(pid);
        // A sibling writes the process's core file, with the registers of this thread.
        while coredump::holds(&rq, tgid, pid) {
            drop(rq);
            coredump::wait_while_held(tgid);
            rq = RUN_QUEUE.lock();
        }
        // The process ends as a whole and nobody loops over its threads: go on, with its exit code.
        let (dying, code) = rq.find_pid(tgid).filter(|l| l.group_dying != 0).map_or((0, code), |l| (l.group_dying, l.group_exit_code));
        let owner = rq.find_pid(tgid).map(|l| l.group_exit_owner).unwrap_or(0);
        if owner != 0 && owner != pid && dying == 0 {
            drop(rq);
            signal::park_for_group_exit();
        }
        if let Some(t) = rq.find_pid_mut(pid) { t.exiting = true; }
        ptrace::on_exit(&mut rq, pid);
        let mut last = true;
        for i in rq.thread_slots(tgid) {
            if let Some(t) = rq.get(i) {
                if t.tgid == tgid && t.pid != pid && !t.exiting && t.state != TaskState::Zombie {
                    last = false;
                    break;
                }
            }
        }
        // From here on nobody picks this thread for a signal; what it was
        // already picked for goes to a thread that stays. In a dying group every
        // thread has been told already.
        let (woke, resumed) = if last || dying != 0 { (false, None) } else { hand_on_signals(&mut rq, pid, tgid) };
        if woke { sync_flush(&mut rq); }
        (tgid, last, code, dying, woke, resumed)
    };
    if woke { wake_up_an_idle_cpu_sync(); }
    if let Some((tgid, ppid, uid)) = resumed { notify_continued(tgid, ppid, uid); }
    if last || dying_ns != 0 {
        let ends = PROCESS_END_HOOK.load(Ordering::Acquire);
        if !ends.is_null() {
            // SAFETY: only `set_process_end_hook` stores here.
            let hook: fn() = unsafe { core::mem::transmute(ends) };
            hook();
        }
    }
    if pid != tgid { run_exit_teardown(pid); }
    if last {
        // An execve that a kill beat had some threads removed by their CPUs already, and left the rest to the kill:
        // nobody but the last thread gives back the tables of those. (No socket holds: they left no system call behind.)
        drop_tables_left(tgid);
        run_exit_teardown(tgid);
    }
    // A leader that leaves before its threads: the process's resources stay, a
    // descriptor table of its own goes with it as any thread's.
    else if pid == tgid && fdkey::any() { run_own_table_hook(pid); }

    // `exithold` knob (lane grpkilltest): park here, so that a group kill finds
    // this thread inside exit() before every step below.
    if asfree::any_armed() { asfree::exit_hold(pid, tgid); }

    // A non-leader thread's children move to its process, and get their
    // PR_SET_PDEATHSIG (the leader's go through `reparent_children`).
    thread_children_on_exit(pid, tgid, last);

    // Robust futexes this thread (or a sibling the group kill reaped) still
    // holds: mark them FUTEX_OWNER_DIED and wake a waiter, before the
    // clear_child_tid wake, as Linux's mm_release does.
    robust::release_current();
    seccomp::release_current();
    landlock::release_current();

    let clear_addr = {
        let rq = RUN_QUEUE.lock();
        // Only if somebody else still uses the memory, as Linux's mm_release: the word of a lone process in shared
        // memory keeps its value.
        rq.find_pid(pid).filter(|t| t.address_space.as_ref().map_or(true, |a| alloc::sync::Arc::strong_count(a) > 1))
            .map(|t| t.clear_child_tid).unwrap_or(0)
    };
    if clear_addr != 0 {
        let zero = 0u32;
        let clear = || with_current_address_space_mut(|as_| {
            as_.write_user_buf(clear_addr, &zero.to_ne_bytes())
        }).unwrap_or(false);
        // Not at once: the page is absent, or a clean page of a file that its filesystem prepares first. Both sleep, so
        // they are done with the address space unlocked.
        // Still not there (no memory, or gone again): a store that faults and waits like the thread's own. What fails then is
        // an address that cannot be stored to; as on Linux that is ignored and a waiter is woken all the same.
        let _ = clear() || { uaccess::prefault(clear_addr, 4, false); clear() } || uaccess::write_user::<u32>(clear_addr, 0);
        futex_wake(clear_addr, 1);
    }

    // Last use of user memory is above: release the address space now, before
    // the task turns Zombie and becomes waitable (Linux: `exit_mm` precedes
    // `exit_notify`).
    release_exiting_address_space(pid);
    // What the closed files and the freed mappings left to finish (Linux: `exit_task_work`, also before `exit_notify`).
    let settle = EXIT_SETTLE_HOOK.load(Ordering::Acquire);
    if !settle.is_null() {
        let hook: fn() = unsafe { core::mem::transmute(settle) };
        hook();
    }
    if asfree::any_armed() { asfree::exit_race(pid, tgid); }
    // The init of a pid namespace is the last to leave it (Linux: `zap_pid_ns_processes`). Its files are closed and its tracees
    // let go: the others wait for nothing of it.
    if last && pidns::USED.load(Ordering::Relaxed) { pidns::wait_empty(tgid); }

    // The process keeps its name while it is a zombie; the tables of the names are cleaned below.
    let end_comm = last.then(|| { let mut b = [0u8; 15]; let n = comm_of(tgid, &mut b) as u8; (b, n) });

    // Exit code and signal of the process, for the kernel's helpers.
    let mut ends = None;
    let reaped_leader = {
        let mut rq = RUN_QUEUE.lock();
        // The process can have been ended as a whole since the look above.
        let code = if killunwind::ever_on() { rq.find_pid(tgid).filter(|l| l.group_dying != 0).map_or(code, |l| l.group_exit_code) } else { code };
        if end_comm.is_some() { if let Some(l) = rq.find_pid_mut(tgid) { l.end_comm = end_comm; } }
        let (uid, had_vfork) = match rq.find_pid_mut(pid) {
            Some(t) => {
                t.set_state(TaskState::Zombie);
                t.zombie_marked = true;
                t.exit_code = code;
                // L5.12: a leader leaving ahead of live threads (it was not the
                // address space's last user) stays as the process's slot.
                if pid == tgid && !t.mm_released && !t.group_killed {
                    t.delayed_leader = true;
                    // What /proc says of it changes ([`leaderless`]).
                    runqueue::TASK_GEN.fetch_add(1, Ordering::Release);
                }
                let had_vfork = core::mem::replace(&mut t.vfork_pending, false); // release a vfork-suspended parent
                (t.uid, had_vfork)
            }
            None => (0, false),
        };
        if had_vfork { rq.unblock_port(VFORK_WAIT_CHANNEL); }
        if last && helper::any() { ends = Some(rq.find_pid(tgid).map_or((code, 0), |l| (l.exit_code, l.term_signal as u32))); }
        // Lane proclife: the process is reported when its last thread is
        // done — this one (`mm_released`, set above for the group's last
        // thread), or a sibling's CPU removing the last other member (the
        // dispatch loop's reap).
        let me_done = rq.find_pid(pid).map_or(false, |t| t.mm_released);
        if me_done && group_settled(&rq, tgid) {
            // The group's last thread after a delayed leader: retire the
            // leader's slot now, logging the process exit under tgid.
            // The notice is built here, while the leader's slot (or its
            // record in the pool) still names the parent: the autoreap/ring
            // records the dispatch loop sees later carry no pending notice.
            // (A delayed leader's `eff_state` reads as live, so its notice
            // comes from the removed Box below.)
            let mut dn = if pid == tgid { group_exit_notice(&rq, tgid, uid) } else { None };
            let l = if pid != tgid { reap_delayed_leader(&mut rq, tgid) } else { None };
            match l.as_ref() {
                Some(lb) => {
                    if !lb.wait_reported && lb.ppid != 0 {
                        dn = Some((parent_of_exit(&rq, lb.ppid),
                                   ExitStatus { code: lb.exit_code, term_signal: lb.term_signal },
                                   lb.uid, lb.exit_signal, lb.parent_exec_id));
                    }
                }
                None => if pid != tgid { dn = group_exit_notice(&rq, tgid, uid); },
            }
            // Lane waitreap (Linux: the parent is told after the task is
            // gone): this CPU's dispatch loop reports the process once it has
            // freed this task's kernel stack. Until then the exit is not
            // reportable (`notice_deferred`, or the held record).
            if let Some(t) = rq.find_pid_mut(pid) { t.notice_deferred = true; t.deferred_notice = dn; }
            if l.is_some() { hold_exit_record(tgid); }
            l
        } else { None }
    };
    // Task context with no pending drop of its own: the leader's space was
    // taken by `release_exiting_address_space` above (`finish_reaped_leader`
    // marks `AS_DROP_TGID` only for a Box that still holds one).
    if let Some(l) = reaped_leader {
        asfree::LL_EXIT_REAPS.fetch_add(1, Ordering::Relaxed);
        debug_assert!(l.address_space.is_none());
        finish_reaped_leader(l, false);
    }
    // Release the /proc/self/exe side-table slot when the process leader dies.
    if last { clear_exe_path(tgid); sysacct::free_tgid(tgid); }
    if last && dying_ns != 0 { killunwind::note_kill(monotonic_ns().saturating_sub(dying_ns), false); }
    // A leader that leaves before its threads still names the process.
    if last || pid != tgid { clear_comm(pid); }
    // Hand this process's children to init. `exit_group` already did this
    // with the whole group live; a second pass finds nothing and is harmless.
    if last { reparent_children(tgid); }
    if let Some((code, signal)) = ends { helper::note_end(tgid, code, signal); }
    // A process leaving can orphan a stopped job: POSIX says that job gets
    // SIGHUP + SIGCONT rather than staying stopped with no shell left to
    // continue it. Must run after the zombie marking above so the scan does
    // not count the exiting process as a live anchor.
    if last { signal::kill_orphaned_pgrps(tgid); }
    // A session leader's exit hangs up its controlling terminal: the
    // foreground group gets SIGHUP + SIGCONT and the terminal loses its
    // session (POSIX, Linux `disassociate_ctty`).
    if last {
        let hook_ptr = SESSION_LEADER_EXIT_HOOK.load(Ordering::Acquire);
        if !hook_ptr.is_null() {
            let hook: fn(u32) = unsafe { core::mem::transmute(hook_ptr) };
            hook(tgid);
        }
    }
    // POSIX: the parent gets SIGCHLD when a child *process* terminates.
    // Threads (pid != tgid) don't signal, and the signal goes to the parent's
    // thread-group leader since the signal-action table is TGID-shared.
    // Ignored by default (SIGCHLD is in the default-ignore set), but it wakes
    // a parent blocked in read/epoll_wait with EINTR — which is exactly how
    // tokio's child-reaping learns the child is gone.
    // The dispatch loop sends it once this task is gone (`post_exit_signal`).
    //
    // A pidfd poller waits for the whole group to be gone. The leader is the
    // common last thread out and gets the immediate wake; any other thread's
    // exit may be the last one too (the leader can pthread_exit first), and
    // that rarer case is paid by the next tick. `log_exit` backs both.
    let pidfd_key = poll_key(poll_class::PIDFD, tgid);
    if pid == tgid { wake_poll_key(pidfd_key); } else { request_poll_wake_key(pidfd_key); }
    // A sleeping lock above may have parked this task Blocked and woken it
    // Ready: re-assert Zombie so the dispatch loop reaps it at this switch-out.
    if let Some(t) = RUN_QUEUE.lock().find_pid_mut(pid) {
        if t.state != TaskState::Zombie { t.set_state(TaskState::Zombie); }
    }
    // A leader that leaves before its threads isn't reaped for long. As a zombie for good: a waiter that is woken here and still
    // sees a live owner goes back to sleep, and nobody would tell it again.
    futex::owner_died(pid);
    if asfree::any_armed() { asfree::leader_delay(pid, tgid); }
    yield_now("exit");
    loop { core::hint::spin_loop(); }
}

/// Free a dying process's address space from `exit` itself, before the task
/// is marked Zombie.
///
/// `wait_scan` reports a Zombie the moment it is marked, but the reaping
/// CPU's scheduler loop only drops the `Task` — and with it the address
/// space — after it has switched away from it. A parent's `wait4` therefore
/// returned while the child's whole footprint (an eager copy of every
/// writable page of the forker, its page tables, its user stack) was still
/// allocated, and `sysinfo`/`MemFree` read right after the wait counted a
/// dead child as live memory: memtest's `lost_kib_per_death` ≈ 470–500 and
/// killmt's `exec_worker` "121 KiB/exec" were exactly that one in-flight
/// child, not leaked pages (the buddy census before/after the same runs
/// differs by 0–4 pages).
///
/// Only the sole owner releases early: the caller must be the last task of
/// its thread group — the leader with every sibling gone, or the thread
/// that ran a group kill after the leader was reaped (siblings resolve their
/// faults through the leader's `address_space`, see
/// `lock_leader_address_space`, so a leader with live threads must keep
/// it) — and the Arc must have no other holder (a `CLONE_VM`/vfork sharer
/// keeps it alive). Anything else keeps the old behaviour: the reaper drops
/// it.
///
/// For `CLONE_VM` sharers in different thread groups (a vfork child and its
/// parent) the last user of the space does the free, so it can come after one
/// group's `wait4` (the vfork child's exit leaves it to the parent, whose own
/// exit or exec frees it): `wait4` of a group that was not the last user of
/// its space does not promise a teardown.
///
/// The `Task` keeps running kernel code after this, so its root is detached
/// first (in the same RUN_QUEUE hold `page_table` is cleared, so a
/// re-dispatch after a preemption never loads the freed root), and the drop
/// waits out any in-flight `busy` holder exactly as `replace_address_space`
/// does.
fn release_exiting_address_space(pid: Pid) {
    // Lane memexact negative control (`legacy <pid>` in /proc/leandros_asfree):
    // the old Arc-count rule for this pid. One relaxed load when unarmed.
    let legacy = asfree::any_armed() && asfree::legacy_is(pid);
    let taken = 'retry: loop {
        let mut rq = RUN_QUEUE.lock();
        let tgid = match rq.find_pid(pid) { Some(t) => t.tgid, None => return };
        for i in rq.thread_slots(tgid) {
            if let Some(t) = rq.get(i) {
                // L5.12: a delayed leader (exited ahead of us) uses nothing.
                if t.tgid == tgid && t.pid != pid
                    && !(t.state == TaskState::Zombie && t.delayed_leader) { return; }
            }
        }
        // L5.12: drop the delayed leader's Arc, so ours is the group's last
        // and the space is freed before the group is reported. Only while it
        // is off-CPU: on its CPU, TTBR0/CR3 may still point at this space,
        // which must not be freed under it. Then wait it out (IRQs open, no
        // lock held) and look again: its switch-back is all that is left.
        if pid != tgid {
            if let Some(li) = rq.find_pid_idx(tgid) {
                let lead_has_as = rq.get(li).map_or(false, |l|
                    l.state == TaskState::Zombie && l.delayed_leader && l.address_space.is_some());
                if lead_has_as {
                    if slot::on_cpu(li).is_some() {
                        drop(rq);
                        irq_window();
                        core::hint::spin_loop();
                        continue 'retry;
                    }
                    if let Some(l) = rq.get_mut(li) {
                        l.page_table = 0;
                        drop(l.address_space.take()); // not the last ref: we hold one
                        slot::publish(l);
                    }
                }
            }
        }
        let t = match rq.find_pid_mut(pid) { Some(t) => t, None => return };
        // The group's last thread: once it is a Zombie, the group may be
        // reported (`group_settled`). Set before the drop below, which runs
        // before `exit` marks the Zombie, so a waiter never sees it early.
        t.mm_released = true;
        percpu::pexit_bump();
        // A sibling's Task can be out of the run queue with its Arc not yet
        // dropped (its CPU drops the Box after releasing RUN_QUEUE): wait it
        // out, so its drop is not racing the close. Never long: the drop is
        // all that is left of that dispatch-loop pass.
        if as_drop_pending(tgid) {
            drop(rq);
            while as_drop_pending(tgid) {
                // The dropper may be waiting for this CPU's TLB flush.
                mm::paging::tlb_service_pending();
                irq_window();
                core::hint::spin_loop();
            }
            rq = RUN_QUEUE.lock();
        }
        // Sole user = no OTHER slot holds this very space (a CLONE_VM/vfork
        // sharer in another group does). The Arc COUNT is not the test: an
        // observer's transient clone (`task_as`, `with_process_as`, a debug
        // hold) raises it without using the space, and a count-based exit
        // then left the teardown to whoever dropped last, after wait4.
        let mine = match rq.find_pid(pid).and_then(|t| t.address_space.as_ref()) {
            Some(a) => alloc::sync::Arc::as_ptr(a),
            None => return,
        };
        let refs = rq.find_pid(pid).and_then(|t| t.address_space.as_ref()).map_or(0, alloc::sync::Arc::strong_count);
        if legacy {
            if refs != 1 { return; }
        } else if refs != 1 {
            // (With ours the only reference no other slot can hold it.)
            for i in rq.live_slots() {
                if let Some(o) = rq.get(i) {
                    if o.pid != pid && o.address_space.as_ref()
                        .map_or(false, |a| core::ptr::eq(alloc::sync::Arc::as_ptr(a), mine)) { return; }
                }
            }
        }
        let t = match rq.find_pid_mut(pid) { Some(t) => t, None => return };
        t.page_table = 0;
        let taken = t.address_space.take();
        // Its fault counts outlive it, for the parent's wait (`group_acct`).
        if let Some(a) = taken.as_ref() {
            t.c_minflt += a.min_flt.load(Ordering::Relaxed);
            t.c_majflt += a.maj_flt.load(Ordering::Relaxed);
        }
        slot::publish(t);
        unsafe {
            // x86_64: back onto the kernel CR3. aarch64: onto the zero root, and
            // the second line does nothing more (other CPUs: `reap_close_space`).
            arch_load_kernel_page_table();
            arch_set_page_table(0);
            // This CPU's fast-path pointer must not keep naming the space
            // about to be closed (`lock_leader_address_space` would hand it
            // out). Users of it: the fast path above (own task only),
            // `current_is_user_task` (a scheduling hint), and
            // `with_foreign_task_as` (compares addresses only).
            let cpu = cpu_id();
            if core::ptr::eq(CURRENT_AS[cpu].load(Ordering::Relaxed), mine) {
                CURRENT_AS[cpu].store(core::ptr::null_mut(), Ordering::Release);
            }
        }
        break taken;
    };
    if let Some(old) = taken {
        if legacy {
            if old.busy.load(Ordering::Acquire) {
                lockwatch::note_wait(lockwatch::L_AS_BUSY);
                while old.busy.load(Ordering::Acquire) { mm::paging::tlb_service_pending(); core::hint::spin_loop(); }
                lockwatch::note_wait(0);
            }
            let hwm = old.mem_counters().hwm as u64;
            if let Some(t) = RUN_QUEUE.lock().find_pid_mut(pid) { t.hwm_pages = t.hwm_pages.max(hwm); }
            drop(old);
            return;
        }
        let probe = if asfree::any_armed() { asfree::exit_before_close(pid, &old) } else { None };
        let hwm = close_address_space(&old);
        if probe.is_some() { asfree::exit_after_close(pid, probe); }
        if let Some(t) = RUN_QUEUE.lock().find_pid_mut(pid) { t.hwm_pages = t.hwm_pages.max(hwm as u64); }
        drop(old);
    }
}

/// Close and tear down the CONTENTS of an address space whose owner is
/// gone: no slot holds it and no CPU has it loaded (the caller took it out of
/// its slot under RUN_QUEUE). Returns its peak RSS in pages. The caller holds
/// an `Arc` but need not hold the only one.
///
/// Soundness: every taker of the space other than its owner goes through
/// `busy` (`acquire_foreign_as`, `lock_leader_address_space`), and a taker
/// that wins `busy` after this function has set `closed` releases it and
/// uses nothing. `closed` is set under `busy` and released with it, so a
/// taker either held `busy` before (and this waits for it) or sees `closed`
/// after. From then on any other `Arc` is a dead reference: it is dropped,
/// never dereferenced for contents, and `release_contents` makes the final
/// `Drop` a no-op. Never call with RUN_QUEUE held (this spins on `busy`).
fn close_address_space(old: &alloc::sync::Arc<mm::vmm::AddressSpace>) -> usize {
    if old.busy.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
        if asfree::any_armed() { asfree::note_closer_wait(old); }
        lockwatch::note_wait(lockwatch::L_AS_BUSY);
        // The holder may be waiting for this CPU's TLB flush acknowledgement.
        // Where sleeping is allowed (never under RUN_QUEUE or a spin lock:
        // this function is not called there), a starved or slow holder must
        // not pin this CPU with IRQs masked: after ~50 us of spinning open an
        // IRQ window and honour a pending tick, as `acquire_foreign_as` does.
        let t0 = monotonic_ns();
        while old.busy.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            mm::paging::tlb_service_pending();
            core::hint::spin_loop();
            if irqctx::can_sleep() && monotonic_ns().saturating_sub(t0) >= FOREIGN_AS_SPIN_NS {
                irq_window();
                preempt_check();
            }
        }
        lockwatch::note_wait(0);
    }
    // Its peak RSS outlives it (wait4's ru_maxrss).
    let hwm = old.mem_counters().hwm;
    old.closed.store(true, Ordering::Release);
    old.lock_epoch.fetch_add(1, Ordering::Relaxed);
    old.busy.store(false, Ordering::Release);
    // Nobody may touch the contents now: the teardown is ours alone, whatever
    // the strong count. (Same "exclusive because of `busy`/`closed`, not
    // because of the reference type" contract as `lock_leader_address_space`.)
    unsafe { (*(alloc::sync::Arc::as_ptr(old) as *mut mm::vmm::AddressSpace)).release_contents(); }
    hwm
}

/// Outcome of one `kill_next_group_member` step.
pub enum GroupKillStep {
    /// No other thread-group member remains — only the caller is left.
    Done,
    /// `pid` was off-CPU and has been fully reaped (removed from the run
    /// queue, kernel stack freed, exit hook run). The caller should still
    /// release any kernel-side resources it owns that the reap hook doesn't
    /// know about (e.g. VFS fds — see `vfs_close_all_for` in syscall.rs).
    Reaped(Pid),
    /// A member is mid-flight on another CPU — it has been marked to die
    /// and that CPU kicked with a reschedule IPI. Call again after a short
    /// spin; its own dispatch loop will reap it once it stops running.
    Kicking,
    /// Every remaining member is inside kernel code holding (or queued for) a
    /// sleeping lock, or asleep on a semaphore or wait queue
    /// (`ksync::pinned`): `F2FS_MOUNTS`, a USB disk lock, an RM mutex. Reaping it in place would leave that lock owned by a dead
    /// pid (or its wait node linked from a freed kernel stack) for ever. It is
    /// left running; it finishes its kernel work, and parks at its return to
    /// user space (`signal::deliver_pending_signals` sees the group dying),
    /// where the next call reaps it. Call again after a short sleep.
    Deferred(Pid),
}

/// Terminate one other member of the calling task's thread group.
///
/// Linux's `exit_group(2)` kills every thread in the process, not just the
/// caller. Before this existed, `EXIT_GROUP` only called [`exit`] for the
/// calling task, so e.g. a Rust `std::thread` worker that outlived `main()`
/// (a common pattern — `bottom`'s data-collection threads do exactly this)
/// kept running after the thread-group leader was reaped.
///
/// Every thread holds a reference to the shared `AddressSpace` (see
/// `Task::address_space` and `clone_thread`), so a sibling that is still
/// mid-execution on another CPU keeps its page tables alive until its own
/// CPU has reaped it. That was not always so: only the leader used to hold
/// one, and a kill loop run by a non-leader thread — whichever thread the
/// fatal signal landed on — reaped the leader while siblings still ran on
/// its tables. Their next TLB miss was "no address space for faulting
/// task", each entered its own kill loop, and the loops waited on each
/// other with IRQs off (`[WDOG]` on every CPU involved).
///
/// Only the group's designated owner may call this (see `claim_group_exit`
/// / [`exit_group`]), in a loop until it returns `Done`, *then* `exit` for
/// the caller — that ordering guarantees every sibling has actually stopped
/// running (not merely been asked to) before the last reference drops.
///
/// The member `skip` is left alone (0 = none): a non-leader `execve` reaps
/// every sibling *except* the leader, whose slot it takes over afterwards
/// (see [`take_over_leader`]). With `sched.killunwind=1` only an `execve`
/// comes here, and a member inside a system call is not reaped but waited for
/// (`Deferred`) until it has left it.
fn kill_next_group_member(exit_code: i32, skip: Pid) -> GroupKillStep {
    let pid = current_pid();
    let mut rq = RUN_QUEUE.lock();
    let tgid = match rq.find_pid(pid) {
        Some(t) => t.tgid,
        None => return GroupKillStep::Done,
    };
    // Every member ends itself (`killunwind`); an `execve` that waits here has lost.
    if rq.group_dying(tgid) { return GroupKillStep::Done; }

    // Lane loginhang: a member holding (or queued for) a sleeping kernel lock
    // is skipped (`Deferred`) — see `GroupKillStep::Deferred`. A Ready member
    // can be picked by another CPU until it is marked Zombie (a pick does not
    // take the run queue), so an off-CPU one is looked at again after the
    // mark; an on-CPU member that takes a lock after being marked is caught by
    // the dispatch loop's reap (`group_killed`).
    //
    // The leader goes last: reaping it tears down the process's fd table
    // (`run_exit_teardown(tgid)`), and a deferred sibling finishing an `open`
    // afterwards would find no table to install into, leaking the file
    // system's open-file slot (killmt fs_io: the f2fs pool of 256 ran dry after
    // ~100 kills).
    let mut target: Option<usize> = None;
    let mut leader: Option<usize> = None;
    let mut deferred: Pid = 0;
    for i in rq.thread_slots(tgid) {
        if let Some(t) = rq.get(i) {
            if t.tgid == tgid && t.pid != pid && t.pid != skip {
                // Lane groupkillexit: a member already inside `exit` (and not yet a
                // Zombie) finishes its own exit: reaping it here would skip its
                // clear_child_tid write + futex wake, thread_children_on_exit and
                // the exit notifications, which waiters outside the group (a
                // shared-memory TID word) depend on. It cannot return to user
                // mode, so waiting for it (`Deferred`) is safe. A Zombie one (a
                // delayed leader, or a member past its steps) is reaped as before.
                if ksync::pinned(t) || (t.exiting && t.state != TaskState::Zombie) {
                    if deferred == 0 { deferred = t.pid; }
                    continue;
                }
                if killunwind::must_unwind(t) {
                    if deferred == 0 { deferred = t.pid; }
                    continue;
                }
                if t.pid == tgid { leader = Some(i); continue; }
                target = Some(i);
                break;
            }
        }
    }
    let idx = match (target, leader) {
        (Some(i), _) => i,
        (None, _) if deferred != 0 => return GroupKillStep::Deferred(deferred),
        (None, Some(l)) => l,
        (None, None) => return GroupKillStep::Done,
    };

    if asfree::any_armed() { killcheck::kill_gap(tgid); }
    let (tpid, on_cpu, tppid, tpgid, t_is_proc, t_reported, t_term_signal, had_vfork, unmasked_pending) = {
        let t = rq.get_mut(idx).unwrap();
        let unmasked_pending = t.signal_pending & !t.blocked_signals();
        let was = t.state;
        t.set_state(TaskState::Zombie);
        if t.on_cpu().is_none() {
            // Nobody can pick it any more. It may have run since the look above, taken a lock or entered a system call, and
            // been switched out. One that was a Zombie has ended and must not run again.
            if was != TaskState::Zombie && (ksync::pinned(t) || killunwind::must_unwind(t)) {
                t.set_state(TaskState::Ready);
                return GroupKillStep::Deferred(t.pid);
            }
            killcheck::note_reap(t);
            killunwind::note_reaped(t, was);
        }
        t.group_killed = true;
        t.exit_code = exit_code;
        // It never runs its own exit: the survivor walks its robust list.
        robust::stash(t.tgid, t.pid, core::mem::take(&mut t.robust_list));
        let had_vfork = core::mem::replace(&mut t.vfork_pending, false); // release a vfork-suspended parent
        // `term_signal` is NOT set here: `exit_group_signal` stamps it on
        // every member of the group before this loop starts, so a member
        // reaped through this path already carries it.
        (t.pid, t.on_cpu(), t.ppid, t.pgid, t.pid == t.tgid, t.wait_reported, t.term_signal, had_vfork, unmasked_pending)
    };
    if had_vfork { rq.unblock_port(VFORK_WAIT_CHANNEL); }
    // Lane killexec: a SIGKILL already sent to this member (a process-directed
    // kill() picks a Blocked thread and queues it on that thread's own set)
    // dies with it unless it is handed on. For an `execve` de-thread the
    // caller lives on, so the kill must still end the process — Linux's
    // complete_signal turns any SIGKILL into a group exit at send time, and
    // de_thread then fails. Without this the exec'd image ran on unkillable
    // by that kill (killmt proclife exec_kill: "child not reaped").
    // Lane fatalsig: the same holds for any other pending, unblocked signal
    // whose action is fatal (SIG_DFL terminate/core): Linux's complete_signal
    // group-exits at send time. Handled, ignored, stop and default-ignore
    // signals stay dropped with the thread they were directed at.
    let fatal_sig = {
        let mut found = 0u32;
        if unmasked_pending & (1u64 << (signal::SIGKILL - 1)) != 0 {
            found = signal::SIGKILL;
        } else if unmasked_pending != 0 {
            for sig in 1..=64u32 {
                if unmasked_pending & (1u64 << (sig - 1)) == 0 { continue; }
                if signal::default_terminates(sig)
                    && rq.find_pid(tgid).map_or(false, |l| l.signal_actions[(sig - 1) as usize].handler == 0)
                {
                    found = sig;
                    break;
                }
            }
        }
        found
    };
    if fatal_sig != 0 {
        if let Some(me) = rq.find_pid_mut(pid) {
            if me.forced_exit == 0 {
                me.forced_exit = (1u32 << 31) | (fatal_sig << 8) | ((128 + fatal_sig) & 0xff);
            }
        }
    }

    if let Some(cpu) = on_cpu {
        // Still running on another core — cannot touch its kernel stack or
        // the shared address space yet. Its own dispatch loop reaps it
        // (scheduler_run_loop's post-`cpu_switch_to` check) the moment it
        // actually stops, which the resched IPI hastens.
        drop(rq);
        trigger_preempt(cpu);
        return GroupKillStep::Kicking;
    }

    // Ready/Blocked and not on any CPU: nothing is executing its code, so
    // it's safe to reap right now — mirrors scheduler_run_loop's own
    // post-dispatch reap exactly (log, remove, hook, free kernel stack).
    let parent_tgid = rq.find_pid(tppid).map(|p| p.tgid).unwrap_or(tppid);
    log_exit(&mut rq, tpid, ExitStatus { code: exit_code, term_signal: t_term_signal },
             parent_tgid, tpgid, t_is_proc, t_reported);
    release_quiesce_if_owner(tgid, tpid);
    let reaped = rq.remove(idx);
    drop(rq);

    futex::remove_waiter(tpid);

    if let Some(t) = reaped {
        let hook_ptr = TASK_EXIT_HOOK.load(Ordering::Acquire);
        if !hook_ptr.is_null() {
            let hook: fn(u32) = unsafe { core::mem::transmute(hook_ptr) };
            hook(t.pid);
        }
        // A leader reaped here never ran `exit` itself when a sibling's
        // group kill took it off-CPU: release its /proc/self/exe slot,
        // or its path leaks (and a reused tgid would inherit a stale name).
        if t.pid == t.tgid { end_names(t.pid); sysacct::free_tgid(t.pid); }
        clear_comm(t.pid);
        free_kstack(t.kernel_stack);
    }
    GroupKillStep::Reaped(tpid)
}

pub fn set_clear_child_tid(tidptr: usize) {
    let pid = current_pid();
    if let Some(t) = RUN_QUEUE.lock().find_pid_mut(pid) {
        t.clear_child_tid = tidptr;
    }
}

/// `stay`: the caller's section around `new_as`. It ends when the new space is the task's and the old one is freed.
pub fn replace_address_space(
    stay: ksync::MustFinish,
    new_as: mm::vmm::AddressSpace,
    pt_root: usize,
    heap_start: usize,
    entry: usize,
    user_sp: usize
) -> ! {
    let pid = current_pid();
    let (old_as, old_sole) = {
        let mut rq = RUN_QUEUE.lock();
        // A space another process also holds (a vfork / CLONE_VM child execing
        // out of its parent's memory): its counters are the parent's, not ours.
        let borrowed = match rq.find_pid(pid) {
            Some(me) => match me.address_space.as_ref() {
                Some(a) => {
                    let (p, my_tgid) = (alloc::sync::Arc::as_ptr(a), me.tgid);
                    // Every holder of a space is an Arc clone in some task: one
                    // strong reference is this task's own, nobody to scan for.
                    let mut shared = false;
                    if alloc::sync::Arc::strong_count(a) > 1 { for i in rq.live_slots() {
                        if let Some(o) = rq.get(i) {
                            if o.tgid != my_tgid && o.address_space.as_ref()
                                .map_or(false, |x| alloc::sync::Arc::as_ptr(x) == p)
                            { shared = true; break; }
                        }
                    } }
                    shared
                }
                None => false,
            },
            None => false,
        };
        let displaced = if let Some(t) = rq.find_pid_mut(pid) {
            // Page-fault counts belong to the process, not the image: carry
            // them across exec (Linux keeps them in the task) -- but a borrowed
            // space's counts are the lender's, so the vfork child starts at 0.
            if let Some(old) = t.address_space.as_ref().filter(|_| !borrowed) {
                new_as.min_flt.store(old.min_flt.load(Ordering::Relaxed), Ordering::Relaxed);
                new_as.maj_flt.store(old.maj_flt.load(Ordering::Relaxed), Ordering::Relaxed);
            } else if t.mm_borrowed {
                // A vfork child's pre-exec faults were charged to itself.
                let (_, _, mn, mj) = t.thread_rusage();
                new_as.min_flt.store(mn, Ordering::Relaxed);
                new_as.maj_flt.store(mj, Ordering::Relaxed);
            }
            t.mm_borrowed = false;
            new_as.owner_tgid.store(t.tgid as usize, Ordering::Relaxed);
            // Off the old root before the slot gives it up: from then on the last
            // task that shares it (CLONE_VM) can free it on another CPU, and this
            // one loads the new root only below. Nothing in between uses user
            // memory; a switch away and back loads the new root from the slot.
            unsafe { arch_load_kernel_page_table(); }
            let displaced = t.address_space.replace(alloc::sync::Arc::new(new_as));
            // Re-publish before the displaced one can be dropped (below).
            let cur = t.address_space.as_ref()
                .map_or(core::ptr::null_mut(), |a| alloc::sync::Arc::as_ptr(a) as *mut mm::vmm::AddressSpace);
            CURRENT_AS[unsafe { cpu_id() }].store(cur, Ordering::Release);
            t.page_table    = pt_root;
            t.heap_start    = heap_start;
            t.heap_end      = heap_start;
            // The new program starts with a TLS base of 0 (Linux `start_thread`). The
            // register is what counts: the next switch away from this task saves it
            // over the copy in ctx. exec_return zeroes tpidr_el0 on aarch64;
            // on x86-64 the FS and GS bases are cleared here.
            slot::publish(t);
            #[cfg(target_arch = "aarch64")]
            { t.ctx.tpidr_el0 = 0; }
            #[cfg(target_arch = "x86_64")]
            { t.ctx.fs_base = 0; t.ctx.gs_base = 0; context::set_current_gs_base(0); unsafe { core::arch::asm!("wrfsbase {}", in(reg) 0u64, options(nomem, nostack, preserves_flags)); } }
            // The TID-clear address belongs to the old image (Linux drops it
            // in `mm_release` on exec). Left in place, `exit` would write a
            // zero into whatever the new image put at that address; the new
            // image's libc registers its own with set_tid_address.
            t.clear_child_tid = 0;
            t.robust_list = 0;
            displaced
        } else {
            None
        };
        // The displaced image is torn down by this exec when no slot holds it
        // (a vfork/CLONE_VM lender's, or a not-yet-reaped sibling's, is
        // someone else's to free). Decided by a scan, not the Arc count: an
        // observer's transient clone must not postpone the free.
        let sole = match displaced.as_ref() {
            Some(d) => {
                let mine = alloc::sync::Arc::as_ptr(d);
                // The displaced Arc is the only strong reference: no slot holds it.
                alloc::sync::Arc::strong_count(d) == 1 || !rq.live_slots().any(|i| rq.get(i).map_or(false, |o| o.address_space.as_ref()
                    .map_or(false, |x| core::ptr::eq(alloc::sync::Arc::as_ptr(x), mine))))
            }
            None => false,
        };
        (displaced, sole)
    };
    // The process is the new image in all its parts.
    exec_change_end(current_tgid());
    if asfree::any_armed() { asfree::exec_hold(current_tgid(), old_as.as_ref().map_or(0, |a| a.page_table_root)); }

    unsafe {
        // Switch to the new root BEFORE dropping the old address space:
        // its Drop frees the old page tables, and this CPU must not be
        // executing on a freed root even briefly.
        prof::stamp(53);
        arch_set_page_table(pt_root);

        // Drop the displaced address space outside the run-queue lock —
        // its Drop frees every backing page and broadcasts a TLB shootdown
        // whose ack wait must not pin the scheduler lock.  Wait for any
        // in-flight holder of its busy flag (a fault on another CPU by a
        // thread of the pre-exec image) to finish first.
        if let Some(old) = old_as {
            if old_sole {
                // ru_maxrss spans execve (Linux `setmax_mm_hiwater_rss`): keep
                // the old image's peak. The close waits out any in-flight
                // `busy` holder (a fault on another CPU by a thread of the
                // pre-exec image, or an observer) and tears the contents
                // down whatever the Arc count.
                let hwm = close_address_space(&old) as u64;
                if let Some(t) = RUN_QUEUE.lock().find_pid_mut(pid) { t.hwm_pages = t.hwm_pages.max(hwm); }
            } else if old.busy.load(Ordering::Acquire) {
                lockwatch::note_wait(lockwatch::L_AS_BUSY);
                while old.busy.load(Ordering::Acquire) {
                    mm::paging::tlb_service_pending();
                    core::hint::spin_loop();
                }
                lockwatch::note_wait(0);
            }
            drop(old);
        }
        drop(stay);
        prof::stamp(54);

        // A non-canonical ELF entry would #GP the iretq in ring 0.
        #[cfg(target_arch = "x86_64")]
        if entry as u64 >= (1u64 << 47) { exit_group_signal(11); }
        ptrace::exec_return(entry, user_sp);
    }
}

pub fn spawn_user(_entry_va: usize, _stack_va: usize, _priority: i8) -> Option<Pid> {
    None
}

// The with_*_address_space accessors all funnel through
// lock_leader_address_space so the closure runs WITHOUT the run-queue
// lock held (see that function's doc for why).  The `busy` flag is
// exclusive, so the shared (&) variants serialize against the mutable
// ones as well.  Closures must not yield, block, or take the run-queue
// lock-and-wait on another address space.

pub fn with_address_space<F, R>(pid: Pid, f: F) -> Option<R>
where F: FnOnce(&mm::vmm::AddressSpace) -> R {
    let as_ptr = lock_leader_address_space(pid)?;
    let r = f(unsafe { &*as_ptr });
    unsafe { unlock_address_space(as_ptr); }
    Some(r)
}

pub fn with_address_space_mut<F, R>(pid: Pid, f: F) -> Option<R>
where F: FnOnce(&mut mm::vmm::AddressSpace) -> R {
    let as_ptr = lock_leader_address_space(pid)?;
    let r = f(unsafe { &mut *as_ptr });
    unsafe { unlock_address_space(as_ptr); }
    Some(r)
}

// ── Copies to and from a named task's user memory ─────────────────────────
//
// Device servers (evdev, DRM) are handed a pid with each request and copy
// through it. They used to do it with `with_task_address_space`: load that
// task's root into CR3/TTBR0 with IRQs masked and run a raw
// `copy_nonoverlapping`. In practice the pid is always the caller's own
// process (servers run synchronously in the caller's context), so the
// switch was a reload of the same root, and what actually went wrong was the
// raw copy: a pointer no fault can make valid (PROT_NONE, read-only,
// unmapped) killed the caller with SIGSEGV instead of failing with EFAULT,
// because the fault was outside the fault-tolerant copy. For a pid that
// really was another process the old code would have been worse: a
// not-present page faults through `handle_page_fault`, which services the
// CURRENT task's address space, not the one whose root is loaded.
//
// Now: the caller's own address space goes through `uaccess` (faults
// resolved as usual, file pages included; bad pointers answer EFAULT).
// Another process's goes through its page tables via the HHDM under its
// `busy` flag, with no root switch: present pages only (no fault is taken
// on its behalf), and the VMA's protection is honoured.

/// The address space task `pid` runs in (its own `Arc`, or its leader's).
fn task_as(pid: Pid) -> Option<alloc::sync::Arc<mm::vmm::AddressSpace>> {
    let rq = RUN_QUEUE.lock();
    let t = rq.find_pid(pid)?;
    match t.address_space.as_ref() {
        Some(a) => Some(a.clone()),
        None => Some(rq.find_pid(t.tgid)?.address_space.as_ref()?.clone()),
    }
}

/// Copies to another process's address space (diagnostics: expected 0).
pub static FOREIGN_TASK_COPIES: AtomicU64 = AtomicU64::new(0);

/// Run `f` on `pid`'s address space when it is not the caller's: `None`
/// when `pid` has none, `Some(Err(()))` when it is the caller's own (use
/// `uaccess`), `Some(Ok(r))` otherwise.
fn with_foreign_task_as<R>(pid: Pid, f: impl FnOnce(&mut mm::vmm::AddressSpace) -> R) -> Option<Result<R, ()>> {
    let w = alloc::sync::Arc::downgrade(&task_as(pid)?);
    with_foreign_as(&w, pid, f)
}

/// [`with_foreign_task_as`] on the address space `w`, found before; `pid` is for the log.
fn with_foreign_as<R>(w: &alloc::sync::Weak<mm::vmm::AddressSpace>, pid: Pid, f: impl FnOnce(&mut mm::vmm::AddressSpace) -> R) -> Option<Result<R, ()>> {
    let cur = CURRENT_AS[unsafe { cpu_id() }].load(Ordering::Acquire);
    if core::ptr::eq(cur, w.as_ptr()) { return Some(Err(())); }
    FOREIGN_TASK_COPIES.fetch_add(1, Ordering::Relaxed);
    let a = acquire_foreign_as(w, pid)?;
    lockwatch::note_hold(lockwatch::L_AS_BUSY, true);
    // Exclusive under `busy`, as `lock_leader_address_space` hands it out.
    let p = alloc::sync::Arc::as_ptr(&a) as *mut mm::vmm::AddressSpace;
    let r = f(unsafe { &mut *p });
    lockwatch::note_hold(lockwatch::L_AS_BUSY, false);
    a.lock_epoch.fetch_add(1, Ordering::Relaxed);
    a.busy.store(false, Ordering::Release);
    drop(a);
    Some(Ok(r))
}

/// Every page of `[va, va+len)` is in a VMA of `a` that allows the access.
fn foreign_range_ok(a: &mm::vmm::AddressSpace, va: usize, len: usize, write: bool) -> bool {
    if !uaccess::user_range_ok(va, len) || va == 0 { return false; }
    let mut p = va & !(mm::buddy::PAGE_SIZE - 1);
    while p < va + len {
        match a.find(p) {
            Some(r) if r.prot & if write { 2 } else { 1 } != 0 => {}
            _ => return false,
        }
        p += mm::buddy::PAGE_SIZE;
    }
    true
}

/// A look into an address space for the diagnostic listings, which hold RUN_QUEUE or run in an interrupt and so may not
/// wait: None if the space is locked this moment or torn down. Without the lock the VMA table, and the frames that it
/// names, can go away under the reader.
struct AsPeek<'a>(&'a mm::vmm::AddressSpace);
impl<'a> AsPeek<'a> {
    fn new(a: &'a mm::vmm::AddressSpace) -> Option<AsPeek<'a>> {
        if a.busy.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() { return None; }
        let g = AsPeek(a);
        if a.closed.load(Ordering::Acquire) { None } else { Some(g) }
    }
    fn u32_at(&self, va: usize) -> Option<u32> {
        let mut b = [0u8; 4];
        if self.0.read_user_buf(va, &mut b) { Some(u32::from_ne_bytes(b)) } else { None }
    }
    fn word_at(&self, va: usize) -> Option<usize> {
        let mut b = [0u8; 8];
        if self.0.read_user_buf(va, &mut b) { Some(usize::from_ne_bytes(b)) } else { None }
    }
}
impl core::ops::Deref for AsPeek<'_> {
    type Target = mm::vmm::AddressSpace;
    fn deref(&self) -> &mm::vmm::AddressSpace { self.0 }
}
impl Drop for AsPeek<'_> {
    fn drop(&mut self) {
        self.0.lock_epoch.fetch_add(1, Ordering::Relaxed);
        self.0.busy.store(false, Ordering::Release);
    }
}

/// Copy `src` to user address `dst` of process `pid`. False = EFAULT.
pub fn copy_to_task(pid: Pid, dst: usize, src: &[u8]) -> bool {
    if src.is_empty() { return true; }
    match with_foreign_task_as(pid, |a| foreign_range_ok(a, dst, src.len(), true) && a.write_user_buf(dst, src)) {
        None => false,
        Some(Ok(ok)) => ok,
        Some(Err(())) => unsafe { uaccess::copy_to_user(dst, src.as_ptr(), src.len()) == 0 },
    }
}

/// Copy user address `src` of process `pid` into `dst`. False = EFAULT.
pub fn copy_from_task(pid: Pid, src: usize, dst: &mut [u8]) -> bool {
    if dst.is_empty() { return true; }
    let n = dst.len();
    match with_foreign_task_as(pid, |a| foreign_range_ok(a, src, n, false) && a.read_user_buf(src, dst)) {
        None => false,
        Some(Ok(ok)) => ok,
        Some(Err(())) => unsafe { uaccess::copy_from_user(dst.as_mut_ptr(), src, n) == 0 },
    }
}

/// A stopped task's memory, for its debugger: a page that is not there yet is brought in as the task's own access would
/// (sleeps). Others may share the memory and run: every step looks at the mapping again.
pub(crate) struct TraceeMem { space: alloc::sync::Weak<mm::vmm::AddressSpace>, pid: Pid }

enum MemStep { Done(bool), Again, Plan(mm::vmm::FaultPlan) }

impl MemStep {
    /// Under the address space's `busy`: the file of a plan that is carried out without it stays open meanwhile.
    fn plan(p: mm::vmm::FaultPlan) -> MemStep {
        use mm::vmm::{Fault, FaultPlan};
        match &p {
            FaultPlan::Done(Fault::Handled) => return MemStep::Again,
            FaultPlan::Done(_) => return MemStep::Done(false),
            FaultPlan::Read(f) => mm::vmm::file_retain(f.cap),
            FaultPlan::Mkwrite(f) => mm::vmm::file_retain(f.cap),
            FaultPlan::Vmo(_) => {}
        }
        MemStep::Plan(p)
    }
}

/// Under the address space's `busy`: the file that [`fetch_hidden`] reads stays open until then.
fn hold_hidden(l: &mm::vmm::HiddenLoad) {
    if let mm::vmm::HiddenLoad::File { cap, .. } = l { mm::vmm::file_retain(*cap); }
}

/// The page that `load_no_access` did not find in memory. Sleeps: with the address space unlocked, after [`hold_hidden`].
fn fetch_hidden(l: mm::vmm::HiddenLoad) -> Option<alloc::vec::Vec<u8>> {
    use mm::vmm::HiddenLoad;
    let mut page = alloc::vec::Vec::new();
    let room = page.try_reserve_exact(mm::buddy::PAGE_SIZE).is_ok();
    if room { page.resize(mm::buddy::PAGE_SIZE, 0u8); }
    let ok = match l {
        HiddenLoad::File { cap, pos, len, eof } => {
            let got = if !room { -12 } else if len == 0 { 0 } else { mm::vmm::file_read(cap, pos, page.as_mut_ptr(), len) };
            mm::vmm::file_release(cap);
            got >= 0 && (got != 0 || !eof)
        }
        HiddenLoad::Vmo { vmo, off } => {
            let mut frame = [0usize; 1];
            if !room || mm::vmm::vmo_pages(vmo, off, &mut frame).0 == 0 { return None; }
            // SAFETY: the reference just taken holds the frame.
            unsafe { core::ptr::copy_nonoverlapping(mm::phys_to_virt(frame[0]) as *const u8, page.as_mut_ptr(), mm::buddy::PAGE_SIZE); }
            mm::pageref::unref_or_free(frame[0], 0);
            true
        }
        _ => false,
    };
    ok.then_some(page)
}

/// The memory of a process for somebody who need not trace it: /proc/<pid>/mem, process_vm_readv and process_vm_writev. It is
/// the memory the process had when the right to it was checked. After an execve or an exit it is gone, and whoever holds
/// this gets nothing of the next program or of a process that takes over the pid. It keeps no page of it alive.
pub struct ProcMem(TraceeMem);

impl ProcMem {
    /// For `caller`, both thread ids. Decided as for ptrace, in the lock hold and of the program image that the memory
    /// belongs to. None: the task has no memory (a kernel thread, a zombie). Err: ESRCH, EPERM, EINTR.
    pub fn open(caller: Pid, target: Pid, mode: cred::PtraceMode) -> Result<Option<ProcMem>, isize> {
        of_one_image(target, || 0, || {
            let rq = RUN_QUEUE.lock();
            let (Some(c), Some(t)) = (rq.find_pid(caller), rq.find_pid(target)) else { return Err(-3) };
            // Without ptrace(2) there is no way into another process here either.
            if t.tgid != c.tgid && !ptrace::enabled() { return Err(-1); }
            if !cred::may_access(&rq, c, t, mode) { return Err(-1); }
            Ok(TraceeMem::of(&rq, t).map(ProcMem))
        })?
    }

    /// Bytes within one page. `force`: also where the mapping forbids it to the process itself (a debugger's access).
    pub fn read(&self, src: usize, dst: &mut [u8], force: bool) -> bool { self.0.read_as(src, dst, force) }

    /// As [`read`](Self::read). A forced write changes the process's own copy of a private page, never the file behind it.
    pub fn write(&self, dst: usize, src: &[u8], force: bool) -> bool { self.0.write_as(dst, src, force) }

    /// The process has exited or executed another program: why an access failed.
    pub fn gone(&self) -> bool { self.0.with(|_| ()).is_none() }
}

impl TraceeMem {
    /// The memory `t` runs in. Under RUN_QUEUE, in the hold that decided that the caller may have it: an execve that comes
    /// later gives the task other memory, not the caller.
    pub(crate) fn of(rq: &RunQueue, t: &Task) -> Option<TraceeMem> {
        let a = t.address_space.as_ref().or_else(|| rq.find_pid(t.tgid)?.address_space.as_ref())?;
        Some(TraceeMem { space: alloc::sync::Arc::downgrade(a), pid: t.pid })
    }

    /// `f` on the memory, locked: the caller's own if the task runs in that (its vfork child). None: it is gone.
    fn with<R>(&self, f: impl FnOnce(&mut mm::vmm::AddressSpace) -> R) -> Option<R> {
        let cur = CURRENT_AS[unsafe { cpu_id() }].load(Ordering::Acquire);
        if core::ptr::eq(cur, self.space.as_ptr()) { return with_current_address_space_mut(f); }
        with_foreign_as(&self.space, self.pid, f)?.ok()
    }

    /// Bytes within one page, whatever the rights of the mapping are: Linux reads with FOLL_FORCE.
    pub(crate) fn read(&self, src: usize, dst: &mut [u8]) -> bool { self.read_as(src, dst, true) }

    /// Without `force` only what the task itself could read.
    fn read_as(&self, src: usize, dst: &mut [u8], force: bool) -> bool {
        use mm::vmm::HiddenLoad;
        if dst.is_empty() { return true; }
        let n = dst.len();
        let mut hidden = None;
        let ok = self.each(src, |a| {
            if !uaccess::user_range_ok(src, n) || src == 0 || a.find(src).is_none() { return MemStep::Done(false); }
            if !force && !foreign_range_ok(a, src, n, false) { return MemStep::Done(false); }
            match a.load_no_access(src, dst) {
                None => {}
                Some(HiddenLoad::Done) => return MemStep::Done(true),
                Some(HiddenLoad::Refused) => return MemStep::Done(false),
                Some(l) => { hold_hidden(&l); hidden = Some(l); return MemStep::Done(false); }
            }
            // A mapped device is not for reading by others (Linux: no access to VM_IO and VM_PFNMAP).
            if let Some(p) = a.virt_to_phys(src) {
                return MemStep::Done(mm::buddy::is_ram(p, n) && a.read_user_buf(src, dst));
            }
            MemStep::plan(a.plan_user_page_fault(src, false))
        });
        let Some(l) = hidden else { return ok };
        let at = src % mm::buddy::PAGE_SIZE;
        fetch_hidden(l).map(|page| dst.copy_from_slice(&page[at..at + n])).is_some()
    }

    /// Bytes within one page, also into code (see `debug_store`).
    pub(crate) fn write(&self, dst: usize, src: &[u8]) -> bool { self.write_as(dst, src, true) }

    /// Without `force` only what the task itself could write.
    fn write_as(&self, dst: usize, src: &[u8], force: bool) -> bool {
        use mm::vmm::DebugStore;
        if src.is_empty() { return true; }
        let mut page: Option<(mm::vmm::HiddenFrom, alloc::vec::Vec<u8>)> = None;
        // As in `each`: the mapping can change under the fetch only so often.
        for _ in 0..16 {
            let mut want = None;
            let ok = self.each(dst, |a| {
                if !uaccess::user_range_ok(dst, src.len()) || dst == 0 { return MemStep::Done(false); }
                if !force && !foreign_range_ok(a, dst, src.len(), true) { return MemStep::Done(false); }
                match a.debug_store(dst, src, page.as_ref().map(|(f, b)| (f, &b[..]))) {
                    DebugStore::Done => MemStep::Done(true),
                    DebugStore::Refused => MemStep::Done(false),
                    DebugStore::Fault(p) => MemStep::plan(p),
                    DebugStore::Fetch(f) => { hold_hidden(&f.load); want = Some(f); MemStep::Done(false) }
                }
            });
            let Some(f) = want else { return ok };
            let Some(b) = fetch_hidden(f.load) else { return false };
            page = Some((f, b));
        }
        false
    }

    /// `step` until it is done, each time after bringing in the page it asked for.
    fn each(&self, va: usize, mut step: impl FnMut(&mut mm::vmm::AddressSpace) -> MemStep) -> bool {
        // Each round ends the access or brings the page in; it can be taken away again only so often.
        for _ in 0..16 {
            match self.with(&mut step) {
                None => return false,
                Some(MemStep::Done(ok)) => return ok,
                Some(MemStep::Again) => {}
                Some(MemStep::Plan(p)) => if !self.bring_in(va, p) { return false; },
            }
        }
        false
    }

    fn bring_in(&self, va: usize, plan: mm::vmm::FaultPlan) -> bool {
        use mm::vmm::{Fault, FaultPlan};
        match plan {
            FaultPlan::Done(f) => f == Fault::Handled,
            FaultPlan::Read(mut p) => {
                let cap = p.cap;
                // A shared mapping of a memory-backed file gets its pages into the cache, not a copy of them.
                let filled = mm::vmm::file_fill(&p);
                let ok = if filled.is_some() { Some(alloc::vec::Vec::new()) } else { p.bounce() }.map_or(false, |mut b| {
                    let got = match filled {
                        Some(n) => n,
                        None if p.len == 0 => 0,
                        None => mm::vmm::file_read(p.cap, p.pos, b.as_mut_ptr(), p.len),
                    };
                    self.with(|a| a.install_file_fault(&p, &b, got)) == Some(Fault::Handled)
                });
                mm::vmm::file_release(cap);
                ok
            }
            FaultPlan::Mkwrite(p) => {
                let ok = mm::vmm::file_mkwrite_sleep(p.cap, p.pgoff)
                    && self.with(|a| a.finish_mkwrite(va, &p)) == Some(Fault::Handled);
                mm::vmm::file_release(p.cap);
                ok
            }
            FaultPlan::Vmo(mut p) => {
                let mut frames = [0usize; mm::vmm::VMO_FAULT_AROUND];
                // Only the page itself: nobody runs through the ones around it.
                p.win_va = p.page_va;
                p.win_n = 1;
                let (k, _) = mm::vmm::vmo_pages(p.vmo, p.off, &mut frames[..1]);
                let frames = &frames[..k];
                match self.with(|a| a.install_vmo_fault(&p, frames)) {
                    Some(f) => f == Fault::Handled,
                    _ => { for &f in frames { mm::pageref::unref_or_free(f, 0); } false }
                }
            }
        }
    }
}

/// Zero `len` bytes at user address `dst` of process `pid`. False = EFAULT.
pub fn zero_task(pid: Pid, dst: usize, len: usize) -> bool {
    const Z: [u8; 256] = [0; 256];
    let mut done = 0;
    while done < len {
        let n = (len - done).min(Z.len());
        if !copy_to_task(pid, dst + done, &Z[..n]) { return false; }
        done += n;
    }
    true
}

pub fn with_current_address_space<F, R>(f: F) -> Option<R>
where F: FnOnce(&mm::vmm::AddressSpace) -> R {
    with_address_space(current_pid(), f)
}

pub fn with_current_address_space_mut<F, R>(f: F) -> Option<R>
where F: FnOnce(&mut mm::vmm::AddressSpace) -> R {
    with_address_space_mut(current_pid(), f)
}

pub fn register_session_leader_exit_hook(hook: fn(u32)) {
    SESSION_LEADER_EXIT_HOOK.store(hook as *mut (), Ordering::Release);
}

/// `hook(tid)` closes the descriptor table that only `tid` has, if any.
pub fn register_own_table_hook(hook: fn(u32)) {
    OWN_TABLE_HOOK.store(hook as *mut (), Ordering::Release);
}

pub fn register_task_exit_hook(hook: fn(u32)) {
    TASK_EXIT_HOOK.store(hook as *mut (), Ordering::Release);
}

/// Register the fd/pipe/socket teardown that [`exit`] must run for *every*
/// dying task, however it came to die.
///
/// Distinct from [`register_task_exit_hook`], which fires from the scheduler's
/// reap path — that runs under the run-queue lock, on some other CPU's
/// dispatch loop, with the dead task's address space already gone. It is the
/// right place to free a kernel stack and release IPC ports, and the wrong
/// place to make a blocking IPC call into the VFS. This hook instead runs in
/// the dying task's own context, before it becomes a zombie, which is exactly
/// the context the `EXIT` syscall already calls `vfs_close_all_current()` from.
pub fn register_exit_teardown_hook(hook: fn(u32)) {
    EXIT_TEARDOWN_HOOK.store(hook as *mut (), Ordering::Release);
}

/// Register what [`exit`] runs in the dying task once its descriptors are closed and its address space is gone, before anybody is
/// told of the exit. It may sleep.
pub fn register_exit_settle_hook(hook: fn()) {
    EXIT_SETTLE_HOOK.store(hook as *mut (), Ordering::Release);
}

/// Runs in every thread of a process at the start of its [`exit`], where it may sleep.
pub fn set_thread_exit_hook(hook: fn()) { THREAD_EXIT_HOOK.store(hook as *mut (), Ordering::Release); }

/// Runs in [`exit`] of the last thread of a process, and with `killunwind` of every thread of one that is killed or has called
/// exit_group: memory and descriptors are still there, no signal ends a wait any more, and no thread is in a system call that the
/// last one could miss. It may sleep.
pub fn set_process_end_hook(hook: fn()) { PROCESS_END_HOOK.store(hook as *mut (), Ordering::Release); }

/// Register what a thread group's killer (exit_group, a fatal signal, execve) runs once every other thread of the group is
/// gone: `hook(tgid)` releases what those threads held by themselves and could not give back. It runs in the killer's
/// context and may sleep.
pub fn register_group_settled_hook(hook: fn(u32)) {
    GROUP_SETTLED_HOOK.store(hook as *mut (), Ordering::Release);
}

/// Write the current task's executable path to the raw UART as ` (<path>)`
/// (nothing when unknown or the path table is busy). For diagnostics such as
/// `iolock`'s `[LOCKHOLD]`: unlike `CUR_SYSCALL`, which is per CPU and stale
/// once a task has slept and resumed on another CPU, the current tgid is exact.
pub fn print_current_exe() {
    extern "C" { fn arch_serial_putc(c: u8); }
    let cpu = unsafe { cpu_id() }.min(MAX_CPUS - 1);
    let tgid = CURRENT_TGID[cpu].load(Ordering::Relaxed);
    if let Some(t) = EXE_PATHS.try_lock() {
        if let Some(e) = t.get(tgid) {
            unsafe {
                arch_serial_putc(b' '); arch_serial_putc(b'(');
                for &b in e { arch_serial_putc(b) }
                arch_serial_putc(b')');
            }
        }
    }
}

/// State of the NVIDIA (OpenRM) bring-up, for `/proc/nvrm_state`: userspace
/// (gpu-env, init) must not decide "no GPU" while the card is still booting
/// GSP. Written by drivers/nvidia, read by the VFS. Lives here only because
/// both already depend on this crate.
pub mod nvrm_state {
    use core::sync::atomic::{AtomicU8, Ordering};
    pub const ABSENT: u8 = 0;
    pub const PROBING: u8 = 1;
    pub const READY: u8 = 2;
    pub const FAILED: u8 = 3;
    static STATE: AtomicU8 = AtomicU8::new(ABSENT);
    pub fn get() -> u8 { STATE.load(Ordering::Acquire) }
    pub fn set(s: u8) { STATE.store(s, Ordering::Release) }
    /// PROBING -> `to`, only if still probing (a later READY is not undone).
    pub fn finish_probing(to: u8) {
        let _ = STATE.compare_exchange(PROBING, to, Ordering::AcqRel, Ordering::Acquire);
    }
    pub fn name(s: u8) -> &'static str {
        match s { PROBING => "probing", READY => "ready", FAILED => "failed", _ => "absent" }
    }
}

/// Pi tryboot deadline state, written by `kernel/src/tryboot.rs`, read by
/// `/proc/tryboot` (vfs). `DEADLINE_S` 0 = no trial boot.
pub mod tryboot_state {
    use core::sync::atomic::{AtomicBool, AtomicU64};
    pub static ACTIVE: AtomicBool = AtomicBool::new(false);
    pub static CONFIRMED: AtomicBool = AtomicBool::new(false);
    pub static DEADLINE_S: AtomicU64 = AtomicU64::new(0);
    /// Lease end (monotonic ns) of a commit in progress; 0 = not held.
    pub static HOLD_UNTIL: AtomicU64 = AtomicU64::new(0);
    pub static HOLDS: AtomicU64 = AtomicU64::new(0);
    /// Hardware backstop (lane piwdt): the second after which an unconfirmed
    /// trial stops the tick-fed hardware watchdog, so it resets even when the
    /// `tryboot` kthread is starved. 0 = no backstop.
    pub static BACKSTOP_S: AtomicU64 = AtomicU64::new(0);

    /// The tick hook's test: has an armed, unconfirmed trial run past its
    /// backstop (honouring a commit's `HOLD_UNTIL` lease)? Lock-free.
    pub fn backstop_expired(now_ns: u64) -> bool {
        use core::sync::atomic::Ordering::Acquire;
        let b = BACKSTOP_S.load(Acquire);
        backstop_due(ACTIVE.load(Acquire), CONFIRMED.load(Acquire), b, HOLD_UNTIL.load(Acquire), now_ns)
    }
    pub use crate::wdtcore::{backstop_due, BACKSTOP_GRACE_S};
}

// ── Kernel log hook ──────────────────────────────────────────────────────────
/// Registered by the kernel: writes one already-formatted line to the console
/// and kernel log. The sched crate has no log facility of its own.
static LOG_HOOK: AtomicUsize = AtomicUsize::new(0);

pub fn register_log_hook(f: fn(&[u8])) {
    LOG_HOOK.store(f as usize, Ordering::Release);
}

/// Format and emit one line through the registered hook (dropped if none).
pub(crate) fn klog_line(args: core::fmt::Arguments) {
    let h = LOG_HOOK.load(Ordering::Acquire);
    if h == 0 { return; }
    let f: fn(&[u8]) = unsafe { core::mem::transmute(h) };
    let s = alloc::fmt::format(args);
    f(s.as_bytes());
}


/// A filesystem server met an absolute symlink whose target lies in a tree the
/// VFS serves itself (/run, /tmp, /dev, /proc): the volume walk cannot follow
/// it. The server answers `LINK_REDIRECT_ERR` after parking the fully spliced
/// absolute path here (keyed by the calling task); the VFS then re-dispatches
/// the operation on that path (Linux: `/var/run -> /run`).
pub const LINK_REDIRECT_ERR: i32 = -4101;
static LINK_REDIRECT: spin::Mutex<alloc::vec::Vec<(u32, alloc::vec::Vec<u8>, alloc::vec::Vec<u8>, u32)>> =
    spin::Mutex::new(alloc::vec::Vec::new());

/// `walked` is the path the server was resolving (a create's parent, say),
/// `to` where its symlink resolution led; the caller appends whatever tail of
/// its own path `walked` did not cover. `links`: how many the whole walk has
/// followed up to there.
pub fn link_redirect_set(walked: &[u8], to: &[u8], links: u32) {
    let me = current_pid();
    let entry = (me, walked.to_vec(), to.to_vec(), links); // bounded: PATH_MAX each; copied before the spin lock
    let mut t = LINK_REDIRECT.lock();
    t.retain(|e| e.0 != me);
    t.push(entry);
}

/// (walked, to, links) of this task's pending redirect.
pub fn link_redirect_take() -> Option<(alloc::vec::Vec<u8>, alloc::vec::Vec<u8>, u32)> {
    let me = current_pid();
    let mut t = LINK_REDIRECT.lock();
    let i = t.iter().position(|e| e.0 == me)?;
    let e = t.swap_remove(i);
    Some((e.1, e.2, e.3))
}
