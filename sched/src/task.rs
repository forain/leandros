//! Task (process/thread) descriptor â analogous to Linux `task_struct`.

extern crate alloc;

use crate::context::CpuContext;
use mm::vmm::AddressSpace;

pub type Pid = u32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    Ready,
    Running,
    Blocked,  // Waiting on an IPC port or futex.
    /// Job-control stop (SIGSTOP/SIGTSTP/SIGTTIN/SIGTTOU default action).
    /// Not runnable, not woken by any wait channel; only SIGCONT (â Ready)
    /// or SIGKILL (â Ready, then Zombie) move a task out of this state. A
    /// task that was `Blocked` when it was stopped resumes as a spurious
    /// wake: every blocking primitive re-checks its condition after a
    /// yield, so it simply re-parks. See `sched::signal::do_signal_stop`.
    Stopped,
    Zombie,
}

// ââ EEVDF scheduling parameters ââââââââââââââââââââââââââââââââââââââââââââââ
//
// The run queue picks tasks with an Earliest-Eligible-Virtual-Deadline-First
// policy (see runqueue.rs).  Each task carries a `weight` derived from its
// nice value (`priority`), a `vruntime` that advances by
// `ticks Ã VT_PER_TICK Ã NICE0_WEIGHT / weight` while it runs, and a
// `vdeadline` renewed to
// `vruntime + BASE_SLICE_TICKS Ã VT_PER_TICK Ã NICE0_WEIGHT / weight`
// whenever it expires.

/// Weight of a nice-0 task; vruntime is scaled so a nice-0 task accrues
/// `VT_PER_TICK` units of virtual time per timer tick it runs.
pub const NICE0_WEIGHT: u64 = 1024;

/// Nominal slice, in 100 Hz timer ticks, granted per deadline period.
pub const BASE_SLICE_TICKS: u64 = 4;

/// Virtual-time units per 100 Hz timer tick.
///
/// Sub-tick granularity exists for yield-pollers: a dispatch almost always
/// starts and ends inside one 10 ms tick (`delta_ticks == 0`), so with the
/// old 1-unit-per-tick scale the `.max(1)` minimum charge billed a full
/// tick of virtual time per microsecond-scale dispatch.  A task polling in
/// a kernel wait loop (nanosleep, ppoll, stdin read) inflated its vruntime
/// ~1000Ã faster than its real CPU use, went ineligible, and stalled for
/// however long the runnable set needed to advance the eligibility average
/// past the inflation â visible as starvation-style pauses whenever
/// runnable tasks exceeded the CPU count.  At 1024 units per tick the
/// minimum charge is ~10 Âµs of virtual time, the actual order of magnitude
/// of one dispatch, while a full tick still costs 1024 units â pollers and
/// CPU-bound tasks are now billed on the same scale.
pub const VT_PER_TICK: u64 = 1024;

/// Linux's `sched_prio_to_weight[]` â index by `nice + 20`.  Each step of one
/// nice level changes the CPU share by ~1.25Ã.
const NICE_TO_WEIGHT: [u32; 40] = [
    88761, 71755, 56483, 46273, 36291,
    29154, 23254, 18705, 14949, 11916,
     9548,  7620,  6100,  4904,  3906,
     3121,  2501,  1991,  1586,  1277,
     1024,   820,   655,   526,   423,
      335,   272,   215,   172,   137,
      110,    87,    70,    56,    45,
       36,    29,    23,    18,    15,
];

/// Map a nice value (clamped to â20..19) to a load weight.
pub fn nice_to_weight(nice: i8) -> u32 {
    let idx = (nice.clamp(-20, 19) + 20) as usize;
    NICE_TO_WEIGHT[idx]
}

/// Per-signal disposition. `sys_sigaction` (`sched/src/signal.rs`) reads/
/// writes this directly via `core::ptr::read`/`write` against whatever the
/// caller passed as `struct sigaction*`, so the field order here must match
/// the real POSIX/musl/Linux layout byte-for-byte, not just by name.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct SigAction {
    /// Handler address: 0 = SIG_DFL, 1 = SIG_IGN, else a user-space fn ptr.
    pub handler:  usize,

    /// `sa_flags`.
    pub flags:    u32,

    /// `sa_restorer` â user-space trampoline that calls `sys_rt_sigreturn`.
    /// 0 = use the kernel's built-in trampoline page. aarch64 delivery
    /// ignores this field (the kernel always returns through
    /// `SIGRET_TRAMPOLINE_VA`, matching Linux-aarch64), but it is preserved
    /// byte-for-byte so `sigaction(oldact)` round-trips musl's struct.
    pub restorer: usize,

    /// Signal mask to apply during handler execution.
    pub mask:     u64,
}

pub const DEFAULT_SIGACTION: SigAction =
    SigAction { handler: 0, flags: 0, restorer: 0, mask: 0 };

impl SigAction {
    pub fn get_flags(&self) -> u32 {
        self.flags
    }

    pub fn get_restorer(&self) -> usize {
        self.restorer
    }
}

// ââ siginfo `si_code` values (Linux/POSIX, architecture-independent) âââââââââ
//
// The negative ones are not a mistake: Linux reserves `si_code <= 0` for
// user-generated signals and `> 0` for kernel-generated ones, and a handler
// that tests `si_code > 0` to decide whether the rest of the struct came from
// the kernel depends on the sign.

/// `kill(2)`/`killpg(2)` â sent by a user process. Value 0, which is also what
/// a zeroed siginfo reads as; that ambiguity is exactly why "SIGCHLD reports
/// `SI_USER`" was the pre-`SigInfo` symptom.
pub const SI_USER:   i32 = 0;
/// Sent by the kernel itself (VT switch's SIGUSR1/SIGUSR2, and anything else
/// with no originating process).
pub const SI_KERNEL: i32 = 0x80;
/// SIGSYS `si_code` for a seccomp trap.
pub const SYS_SECCOMP: i32 = 1;
/// POSIX timer expiry (`timer_settime`).
pub const SI_TIMER:  i32 = -2;
/// `tkill(2)`/`tgkill(2)` â thread-directed, which `raise()` and
/// `pthread_kill()` both resolve to.
pub const SI_TKILL:  i32 = -6;

/// SIGCHLD: the child called `_exit`; `si_status` is its exit code.
pub const CLD_EXITED: i32 = 1;
/// SIGCHLD: the child was killed by a signal; `si_status` is that signal.
pub const CLD_KILLED: i32 = 2;
/// SIGCHLD: killed *and* it dumped core. Unreachable here on purpose â this
/// kernel has no core-dump path, and `ExitStatus::wait_status` deliberately
/// never sets `WCOREDUMP`'s 0x80 bit either. Named so the two stay consistent
/// if that ever changes.
pub const CLD_DUMPED: i32 = 3;
/// SIGCHLD: a traced thread has stopped for its tracer; `si_status` is the signal or the event.
pub const CLD_TRAPPED: i32 = 4;
/// SIGCHLD: the child was stopped by a signal; `si_status` is that signal.
pub const CLD_STOPPED: i32 = 5;
/// SIGCHLD: a stopped child was resumed by SIGCONT; `si_status` is SIGCONT.
pub const CLD_CONTINUED: i32 = 6;

// `si_code` values for the synchronous fault signals (Linux/POSIX).
/// SIGSEGV: address not mapped to an object.
pub const SEGV_MAPERR: i32 = 1;
/// SIGSEGV: invalid permissions for the mapped object.
pub const SEGV_ACCERR: i32 = 2;
/// SIGBUS: invalid address alignment.
pub const BUS_ADRALN:  i32 = 1;
/// SIGBUS: nonexistent physical address (external abort).
pub const BUS_ADRERR:  i32 = 2;
/// SIGILL: illegal opcode.
pub const ILL_ILLOPC:  i32 = 1;
/// SIGFPE: integer divide by zero.
pub const FPE_INTDIV:  i32 = 1;
/// SIGFPE: invalid floating-point operation (the generic FP fault code).
pub const FPE_FLTINV:  i32 = 7;
/// SIGTRAP: process breakpoint.
pub const TRAP_BRKPT:  i32 = 1;
/// SIGTRAP: process trace trap (single-step / debug exception).
pub const TRAP_TRACE:  i32 = 2;

/// Signals a CPU fault generates synchronously. `check_and_deliver_signals`
/// dequeues these ahead of anything else pending (as Linux's
/// `dequeue_synchronous_signal` does), so the handler for the fault runs
/// before, say, a queued SIGCHLD â otherwise that handler would return to
/// the faulting instruction, re-fault, and only then see SIGSEGV. Bit N =
/// signal N+1: SIGILL 4, SIGTRAP 5, SIGBUS 7, SIGFPE 8, SIGSEGV 11.
pub const SYNCHRONOUS_MASK: u64 =
    (1u64 << 3) | (1u64 << 4) | (1u64 << 6) | (1u64 << 7) | (1u64 << 10);

/// The `siginfo_t` payload for the one pending instance of one signal.
///
/// Deliberately **not** a queue. POSIX only guarantees a single pending
/// instance of a standard signal (1..31), which is precisely what the
/// `signal_pending` bitmask already models â one bit, therefore one payload.
/// Real-time queueing (`SIGRTMIN..`, `sigqueue`) is unused by anything this
/// kernel runs, and a multi-entry queue would multiply the per-signal cost by
/// its depth inside `Task`, which `Task::new_kernel` materialises as a literal
/// on the 128 KiB kernel stack (see `scripts/check-stack-frames.py`).
///
/// The five fields are the ones a handler and `signalfd` actually read.
/// `si_addr` is only meaningful for the synchronous fault signals
/// (`SYNCHRONOUS_MASK`), whose `siginfo_t._sifields._sigfault` overlays the
/// `si_pid`/`si_uid` slot of the `_kill` member â `write_siginfo` picks the
/// member by signal class.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct SigInfo {
    /// `SI_*` / `CLD_*` / `SEGV_*` â¦ â where the signal came from.
    pub si_code:   i32,
    /// Sending process (`SI_USER`/`SI_TKILL`) or exiting child (SIGCHLD).
    pub si_pid:    i32,
    /// Real uid of the sender / of the exiting child.
    pub si_uid:    u32,
    /// SIGCHLD only: exit code (`CLD_EXITED`) or signal number (`CLD_KILLED`,
    /// `CLD_STOPPED`, `CLD_CONTINUED`).
    pub si_status: i32,
    /// Fault signals only: the faulting address (data address for a memory
    /// fault, PC for SIGILL/SIGFPE/SIGTRAP).
    pub si_addr:   usize,
    /// POSIX timer only: the `sigevent.sigev_value` the timer was armed with
    /// (`siginfo_t._sifields._timer._sigval`). For `SI_TIMER` this overlays
    /// the `_kill`/`_sigchld` member's `si_status` slot and beyond â see
    /// `write_siginfo`'s `SI_TIMER` branch, which picks this member instead.
    pub si_value:  u64,
}

impl SigInfo {
    /// No payload â `si_code == SI_USER` with everything zero, which is byte
    /// for byte what delivery shipped before per-signal siginfo existed.
    pub const NONE: SigInfo =
        SigInfo { si_code: SI_USER, si_pid: 0, si_uid: 0, si_status: 0, si_addr: 0, si_value: 0 };

    /// Generated inside the kernel with no originating process.
    pub const KERNEL: SigInfo =
        SigInfo { si_code: SI_KERNEL, si_pid: 0, si_uid: 0, si_status: 0, si_addr: 0, si_value: 0 };

    /// A POSIX timer fired, with no `sigev_value`/timer-id/overrun payload â
    /// kept for callers with no `PosixTimer` in hand; `check_timers` and
    /// `service_timers_irq` build the real per-timer payload via `timer`.
    pub const TIMER: SigInfo =
        SigInfo { si_code: SI_TIMER, si_pid: 0, si_uid: 0, si_status: 0, si_addr: 1, si_value: 0 };

    /// `kill(2)` / `killpg(2)` from process `pid` running as `uid`.
    pub const fn user(pid: Pid, uid: u32) -> SigInfo {
        SigInfo { si_code: SI_USER, si_pid: pid as i32, si_uid: uid, si_status: 0, si_addr: 0, si_value: 0 }
    }

    /// `tkill(2)` / `tgkill(2)` from process `pid` running as `uid`.
    pub const fn tkill(pid: Pid, uid: u32) -> SigInfo {
        SigInfo { si_code: SI_TKILL, si_pid: pid as i32, si_uid: uid, si_status: 0, si_addr: 0, si_value: 0 }
    }

    /// A synchronous CPU fault at `addr` (SEGV_MAPERR, BUS_ADRALN, â¦).
    pub const fn fault(code: i32, addr: usize) -> SigInfo {
        SigInfo { si_code: code, si_pid: 0, si_uid: 0, si_status: 0, si_addr: addr, si_value: 0 }
    }

    /// SIGCHLD for a child process `pid` (real uid `uid`) that was stopped by
    /// `sig` (`CLD_STOPPED`) or resumed (`CLD_CONTINUED`, `sig == SIGCONT`).
    pub const fn child_state(code: i32, pid: Pid, uid: u32, sig: u32) -> SigInfo {
        SigInfo { si_code: code, si_pid: pid as i32, si_uid: uid, si_status: sig as i32, si_addr: 0, si_value: 0 }
    }

    /// SIGSYS from a seccomp `SECCOMP_RET_TRAP` (Linux `force_sig_seccomp`):
    /// `siginfo_t._sifields._sigsys`. Packed into the existing slots so the
    /// per-signal payload does not grow: `si_pid` = `si_errno`
    /// (SECCOMP_RET_DATA), `si_uid` = `si_arch`, `si_status` = `si_syscall`,
    /// `si_value` = `si_call_addr`. `write_siginfo` unpacks it for `SYS_SECCOMP`.
    pub const fn sigsys(errno: u32, arch: u32, syscall: i32, call_addr: u64) -> SigInfo {
        SigInfo { si_code: SYS_SECCOMP, si_pid: errno as i32, si_uid: arch, si_status: syscall,
                  si_addr: 0, si_value: call_addr }
    }

    /// A POSIX timer (`timer_create(2)`) expiry: `timerid` is the `timer_t`
    /// handle (`slot + 1`, matching what `timer_create` handed userspace),
    /// `overrun` the extra-expirations count so far, `value` the timer's
    /// `sigevent.sigev_value` â Linux's `siginfo_t._sifields._timer`
    /// (`si_tid`/`si_overrun`/`si_value` in the SI_TIMER case).
    pub const fn timer(timerid: i32, overrun: i32, value: u64) -> SigInfo {
        SigInfo { si_code: SI_TIMER, si_pid: timerid, si_uid: overrun as u32, si_status: 0,
                  si_addr: 1, si_value: value }
    }

    /// Really from a timer: `rt_sigqueueinfo` may carry the same `si_code`, but never `si_addr`, which is not shown to user space here.
    pub const fn is_timer(&self) -> bool { self.si_code == SI_TIMER && self.si_addr == 1 }
}

/// Number of `RLIMIT_*` resources (Linux `RLIM_NLIMITS`).
pub const RLIM_NLIMITS: usize = 16;
pub const RLIM_INFINITY: u64 = u64::MAX;
pub const RLIMIT_CPU: usize = 0;
pub const RLIMIT_FSIZE: usize = 1;
pub const RLIMIT_DATA: usize = 2;
pub const RLIMIT_STACK: usize = 3;
pub const RLIMIT_CORE: usize = 4;
pub const RLIMIT_AS: usize = 9;
pub const RLIMIT_NPROC: usize = 6;
pub const RLIMIT_NOFILE: usize = 7;
pub const RLIMIT_MEMLOCK: usize = 8;
pub const RLIMIT_SIGPENDING: usize = 11;
pub const RLIMIT_MSGQUEUE: usize = 12;
pub const RLIMIT_NICE: usize = 13;
pub const RLIMIT_RTPRIO: usize = 14;
/// `/proc/sys/fs/nr_open`: the ceiling RLIMIT_NOFILE's hard limit may be
/// raised to, by anyone (Linux's default, 1 << 20).
pub const NR_OPEN: u64 = 1 << 20;
/// RLIMIT_NOFILE a process starts with: Linux's soft 1024 (select()'s
/// FD_SETSIZE) and systemd's hard 512 Ki. The VFS fd tables enforce the soft
/// limit (`vfs::set_fd_limit` mirrors every change).
pub const NOFILE_DEFAULT_CUR: u64 = 1024;
pub const NOFILE_DEFAULT_MAX: u64 = 524_288;
/// Boot-time limits. Everything is unlimited â what getrlimit reported before
/// limits were stored â except the two that gate privilege: RLIMIT_NICE and
/// RLIMIT_RTPRIO are 0, as on Linux, so an unprivileged task can neither
/// lower its nice value nor take a real-time policy unless root raises them.
/// RLIMIT_NPROC reports the real ceiling, `MAX_PROCESSES` (half the task
/// table, as Linux defaults it to half of `threads-max`), and is enforced for
/// non-root callers by `fork_admission`.
/// RLIMIT_SIGPENDING is a quarter of the real-time signal queue (see `rtq`).
/// RLIMIT_MSGQUEUE is Linux's default, for the message queues a user has made.
/// RLIMIT_NOFILE starts at soft 1024 / hard 524288 and is enforced by the fd tables.
/// RLIMIT_CORE is soft 0, as on Linux: a core file only for who asks for it.
pub const RLIMIT_DEFAULTS: [[u64; 2]; RLIM_NLIMITS] = {
    let mut l = [[RLIM_INFINITY, RLIM_INFINITY]; RLIM_NLIMITS];
    l[RLIMIT_CORE] = [0, RLIM_INFINITY];
    l[RLIMIT_NPROC] = [crate::runqueue::MAX_PROCESSES as u64, crate::runqueue::MAX_PROCESSES as u64];
    l[RLIMIT_SIGPENDING] = [crate::rtq::PER_USER, crate::rtq::PER_USER];
    l[RLIMIT_MSGQUEUE] = [819_200, 819_200];
    l[RLIMIT_NICE] = [0, 0];
    l[RLIMIT_RTPRIO] = [0, 0];
    l[RLIMIT_NOFILE] = [NOFILE_DEFAULT_CUR, NOFILE_DEFAULT_MAX];
    l
};

/// Most supplementary groups a task may hold; mirrors `xattr::NGROUPS_MAX`.
pub const NGROUPS_MAX: usize = 32;

/// [`Task::vcpu_mode`] values.
pub const VCPU_OUTSIDE: u8 = 0;
pub const VCPU_IN_GUEST: u8 = 1;

#[repr(C)]
pub struct Task {
    pub pid:          Pid,
    pub state:        TaskState,
    pub priority:     i8,
    /// sched_setscheduler(2) (`rt`).
    pub sched:        crate::rt::Policy,
    // Lane percpu: the run guard (`on_cpu`), the EEVDF entity (vruntime,
    // vdeadline), the CPU-time counters (`cpu_ns`, `sys_ns`) and the saved
    // syscall clock live in `crate::slot::SCHED[self.slot]`, where the
    // per-CPU scheduler reads and writes them without TASKS; see the
    // accessors `on_cpu()`, `cpu_ns()`, `sys_ns()`.
    /// EEVDF load weight, derived from `priority` via [`nice_to_weight`]
    /// (copied into the slot at insert and on renice).
    pub weight:       u32,
    /// CPU time of this group's threads that have already been reaped
    /// (`cpu_ns`, `sys_ns`), kept on the leader so the process totals do not
    /// drop when a thread exits (Linux `signal->utime/stime`).
    pub dead_cpu_ns:  u64,
    pub dead_sys_ns:  u64,
    /// Totals of the children this process has waited for (their CPU time,
    /// their own reaped children's included, and their page faults), kept on
    /// the leader: `/proc/<pid>/stat` cutime/cstime/cminflt/cmajflt,
    /// `times(2)` and `getrusage(RUSAGE_CHILDREN)` (Linux `signal->cutime`...).
    pub c_cpu_ns:     u64,
    pub c_sys_ns:     u64,
    pub c_minflt:     u64,
    pub c_majflt:     u64,
    /// Context switches of this group's reaped threads (kept on the leader,
    /// like `dead_cpu_ns`) and of the waited-for children; the children's
    /// largest peak RSS in KiB (`ru_maxrss` of RUSAGE_CHILDREN).
    pub dead_nvcsw:   u64,
    pub dead_nivcsw:  u64,
    pub c_nvcsw:      u64,
    pub c_nivcsw:     u64,
    pub c_maxrss_kb:  u64,
    /// Peak resident pages of address spaces this process no longer has (the
    /// image before an execve, the space released at exit): `ru_maxrss`
    /// survives both, as Linux's `signal->maxrss` does.
    pub hwm_pages:    u64,
    /// The signal the parent gets when this process exits (clone's CSIGNAL
    /// byte, clone3's `exit_signal`): SIGCHLD normally, 0 for none. A
    /// non-SIGCHLD child is a "clone child" that only `__WCLONE`/`__WALL`
    /// waits see.
    pub exit_signal:  u8,
    /// Which program the process runs: a new number at every execve, the parent's after a fork (Linux `self_exec_id`).
    pub exec_id:      u32,
    /// The parent's `exec_id` when it made this process: `exit_signal` was meant for that program, another one gets SIGCHLD.
    pub parent_exec_id: u32,
    /// sched_setaffinity(2) mask, CPU i = bit i; 0 = every CPU (never set).
    /// Stored and reported only: placement does not consult it yet.
    pub affinity:     u64,
    /// PR_SET_PDEATHSIG: sent to this process when the thread that created
    /// it exits. 0 = none; never inherited.
    pub pdeath_signal: u8,
    /// Filesystem-context sharing group (cwd, root, umask): tasks created
    /// with CLONE_FS share one id and see each other's chdir/chroot/umask;
    /// 0 = shared with nobody. `unshare(CLONE_FS)` gives a task a fresh id.
    pub fs_id:        u32,
    /// `monotonic_ns()` when this task was created (fork, clone, spawn); kept
    /// across execve. /proc/<pid>/stat's `starttime` (field 22) is the
    /// thread-group leader's, in clock ticks since boot -- the process
    /// identity sudo's credential cache keys on, with the pid.
    pub start_ns:     u64,
    /// `sigsuspend(2)`'s caller mask, held here â not put back into
    /// `signal_mask` â while the temporary mask stays in force across the
    /// syscall return, so the signal that ended the wait is still unblocked
    /// when `check_and_deliver_signals` runs. The frame builder writes it as
    /// the handler frame's `uc_sigmask` (so `rt_sigreturn` restores it), or
    /// the no-signal path restores it directly. Linux: `restore_saved_sigmask`.
    pub saved_sigmask: Option<u64>,
    /// Linux `restart_block`: what `restart_syscall(2)` resumes after a timed
    /// wait returned -ERESTART_RESTARTBLOCK and no handler ran (a stop and
    /// continue, a signal a sibling took). `[0]` is the kernel's kind tag
    /// (0 = nothing to resume), the rest its arguments â for every current
    /// kind including the ABSOLUTE deadline, so the resumed wait ends when the
    /// original would have instead of re-arming the full relative interval.
    pub restart_block: [u64; 8],
    /// Saved CPU register state.
    pub ctx:          CpuContext,
    /// Root page table physical address (0 = use kernel tables).
    pub page_table:   usize,
    /// Physical address of the bottom of this task's kernel stack allocation.
    pub kernel_stack: usize,
    /// IPC port this task is sleeping on (Some when state == Blocked on IPC).
    pub blocked_on:   Option<u32>,
    /// Absolute `monotonic_ns()` instant at which a timed poll/select/
    /// epoll_wait/nanosleep waiter (blocked_on == POLL_WAIT_CHANNEL) must be
    /// woken; `u64::MAX` = no deadline
    /// (an infinite/edge-only waiter). Set atomically with `state`/`blocked_on`
    /// when the task parks and cleared on wake, so the 100 Hz poll-deadline tick
    /// can find the true earliest deadline by scanning the run queue â a
    /// per-task deadline, not a single global that a concurrent register/reset
    /// could clobber (M7 lost-wake).
    pub poll_deadline: u64,
    /// Non-zero while this task is parked until a CLOCK_REALTIME instant
    /// (FUTEX_WAIT_BITSET|FUTEX_CLOCK_REALTIME, clock_nanosleep(CLOCK_REALTIME,
    /// TIMER_ABSTIME)), or one of CLOCK_TAI or CLOCK_BOOTTIME (`crate::WAIT_TAI`,
    /// `crate::WAIT_BOOTTIME`): that instant, in ns of its clock. A clock step
    /// re-translates `poll_deadline` from it (`realtime_waiters_clock_was_set`).
    /// Set and cleared by the waiter itself, under RUN_QUEUE, around its park.
    pub rt_wait: u64,
    /// Interest-set tag mask for a task parked in poll/epoll_wait/select (see
    /// `poll_tag` / `wake_poll_tagged`). Valid ONLY while `state == Blocked` and
    /// `blocked_on == Some(POLL_WAIT_CHANNEL)`; written in the same RUN_QUEUE
    /// hold that publishes those two, and reset to `POLL_TAG_ALL` on wake and in
    /// `block_on_port_cancel`. `POLL_TAG_ALL` = "wake me for anything".
    pub poll_mask:     u64,
    /// Exact-key refinement of `poll_mask` (see `crate::PollSet`): the bits of
    /// `poll_mask` that only exact-keyed interests contributed. A keyed wake
    /// (`wake_poll_key`) whose bit falls in `poll_kbits` reaches this task only
    /// if the key's fingerprint is in `poll_fps[..poll_nfp]`. 0 = no
    /// refinement (pure bloom). Valid under the same rule as `poll_mask`:
    /// rewritten by every poll-channel park (`block_on_port_until*`).
    pub poll_kbits:    u64,
    pub poll_nfp:      u16,
    pub poll_fps:      [u16; crate::POLL_FP_MAX],
    /// Full keys of the first `POLL_FK_MAX` fingerprints (index-aligned with
    /// `poll_fps`): a fingerprint hit in that range must match the full key.
    pub poll_fks:      [u64; crate::POLL_FK_MAX],
    /// EPOLLEXCLUSIVE (lane epollabi): exact keys for which this park is
    /// wake-one — a keyed wake on one of them that already woke another
    /// such parker leaves this one parked. Valid under `poll_mask`'s rule;
    /// every poll-channel park rewrites `poll_nx`.
    pub poll_xkeys:    [u64; crate::POLL_XKEYS],
    pub poll_nx:       u8,
    /// Times a poll-channel scan (`unblock_port_tagged_inner`) made this task
    /// Ready, since it was created; `/proc/sysstat` `w` lines, last column.
    /// What `evtest2 herd` reads to prove an input event on one device does
    /// not wake a waiter parked on another.
    pub poll_wakes:    u32,
    /// Futex user-space address this task is waiting on (0 = none).
    pub blocked_futex: usize,
    /// Per-process virtual address space (None for kernel tasks).
    ///
    /// `Arc`, not `Box`: a vfork-style child (`clone(CLONE_VM)` without
    /// `CLONE_THREAD` â e.g. `posix_spawn`/`Command::spawn`'s fast path)
    /// genuinely shares its parent's address space rather than owning a
    /// copy, and unlike a `CLONE_THREAD` sibling it has its own `tgid`
    /// (see `clone_thread`), so it can't rely on tgidâleader resolution
    /// to find the parent's â it must hold its own reference to the same
    /// object. The space is freed only when the last `Arc` (parent or
    /// vfork child) drops.
    pub address_space: Option<alloc::sync::Arc<AddressSpace>>,
    /// Exit status set by `exit()`.  Valid only when `state == Zombie`.
    pub exit_code:    i32,
    /// Signal that terminated this task, or 0 if it exited normally. Stamped
    /// on every member of the thread group by `exit_group_signal` before the
    /// group kill runs; read back by `wait_scan` and the reap paths so
    /// `wait4` can report `WIFSIGNALED`/`WTERMSIG` instead of a normal exit
    /// with the shell's `128 + signo` code. Valid only when `state == Zombie`.
    /// With bit 7 set it left a core file (`coredump::DUMPED`).
    pub term_signal:  u8,
    /// On the leader: the thread that writes the process's core file now, or 0 (`coredump`).
    pub core_by:      Pid,
    /// Dedicated reply port for sys_call.  Allocated at spawn; freed on exit.
    /// `u32::MAX` = not yet allocated.
    pub reply_port:   u32,

    // ââ POSIX process identity ââââââââââââââââââââââââââââââââââââââââââââââââ
    pub ppid: Pid,   // parent PID
    pub tgid: Pid,   // thread group leader PID (== pid for single-threaded tasks)
    pub pgid: Pid,   // process group ID
    pub sid:  Pid,   // session ID

    // ââ POSIX credentials âââââââââââââââââââââââââââââââââââââââââââââââââââââ
    pub uid:  u32,
    pub gid:  u32,
    pub euid: u32,
    /// Capability sets [effective, permitted, inheritable, bounding, ambient]
    /// (bits 0..40) and, in slot 5, the securebits word (see `caps`).
    pub caps: [u64; 6],
    /// `prctl(PR_SET_CHILD_SUBREAPER)`: orphaned descendants reparent to
    /// this process rather than to init. Per process (kept on every thread),
    /// not inherited by fork.
    pub child_subreaper: bool,
    /// /proc/<pid>/oom_score_adj (-1000..=1000), inherited by fork.
    pub oom_score_adj: i32,
    /// personality(2) word, inherited by fork and kept across execve.
    pub persona: u32,
    /// Login uid and session id, `/proc/<pid>/{loginuid,sessionid}`: see [`crate::audit`].
    pub audit: (u32, u32),
    /// User namespace (0 = initial); one counted reference.
    pub userns: crate::ns::NsRef,
    /// Linux `mm->user_ns`: the user namespace of the task at exec (mm creation). Copied across
    /// fork/clone; unshare(CLONE_NEWUSER) and setns do not change it. One counted reference.
    pub mm_userns: crate::ns::NsRef,
    /// Active pid namespace (0 = initial); immutable after creation. One counted reference.
    pub pidns: crate::ns::NsRef,
    /// pid_for_children: the namespace this task's children are placed in.
    pub pidns_child: crate::ns::NsRef,
    /// Network / IPC namespace ids (0 = initial); inherited by clone.
    pub netns: crate::ns::NsRef,
    pub ipcns: crate::ns::NsRef,
    /// Mount namespace (0 = initial: the global path space).
    pub mntns: crate::ns::NsRef,
    pub utsns: crate::ns::NsRef,
    /// cgroup namespace (0 = initial) and the cgroup this thread belongs to.
    pub cgns: crate::ns::NsRef,
    pub cgroup: crate::cgroup::CgId,
    /// Kills of cgroups there had been when it came into `cgroup` (see `cgroup::killed`).
    pub cgroup_since: u64,
    pub egid: u32,
    pub suid: u32,
    pub sgid: u32,
    /// Filesystem ids (Linux fsuid/fsgid): what every file permission check
    /// and the owner of a new file use. They follow the effective ids on
    /// every set*id call and at execve; only setfsuid/setfsgid set them apart.
    pub fsuid: u32,
    pub fsgid: u32,
    /// Linux `get_dumpable(mm)`: false after the process changed its
    /// effective/filesystem ids, or exec'd a set-ID image; the ptrace-attach
    /// check (pidfd_getfd) then needs root. Kept on every thread of the group.
    pub dumpable: bool,
    /// Supplementary groups (`setgroups(2)`), `groups[..ngroups]`. Copied at
    /// clone like the ids above; consulted by every filesystem permission
    /// check through `xattr::Cred::in_group`.
    pub ngroups: u8,
    pub groups: [u32; NGROUPS_MAX],
    /// `prctl(PR_SET_NO_NEW_PRIVS)`: execve may never grant privileges
    /// (set-user-ID / set-group-ID bits are ignored). One-way, inherited by
    /// clone/fork and kept across execve, as on Linux.
    pub no_new_privs: bool,
    /// seccomp filter chain head (lane seccore); inherited at clone/fork under
    /// the child-insert RUN_QUEUE hold, kept across execve.
    pub seccomp: crate::seccomp::SeccompSlot,
    /// The newest Landlock layer; inherited and kept like the filters. Changed under RUN_QUEUE, by the thread itself.
    pub landlock: Option<alloc::sync::Arc<crate::landlock::Domain>>,
    /// This thread as a tracee, and as a tracer (`ptrace.rs`). All under RUN_QUEUE.
    pub ptrace: Option<alloc::boxed::Box<crate::ptrace::Link>>,
    /// It traces, or traced, somebody.
    pub tracer_used: bool,
    pub dead_tracees: crate::ptrace::DeadList,
    /// Its execve is deciding about credentials: nobody attaches to the process meanwhile (`ptrace::ExecGuard`).
    pub exec_guard: bool,
    /// Leader only: `prctl(PR_SET_PTRACER)`, a process id, 0 = none, u32::MAX = anybody.
    pub ptracer: Pid,
    /// Resource limits (`getrlimit`/`setrlimit`/`prlimit64`), `[cur, max]`
    /// per `RLIMIT_*`. Per process: read and written on the thread-group
    /// leader only, copied to a forked child, kept across execve.
    pub rlimits: [[u64; 2]; RLIM_NLIMITS],

    // ââ Signal state ââââââââââââââââââââââââââââââââââââââââââââââââââââââââââ
    /// Bitmask of pending signals (bit N = signal N+1 is pending).
    pub signal_pending: u64,
    /// Bitmask of blocked (masked) signals. Written through `set_signal_mask` only.
    pub signal_mask:    u64,
    /// Process-level pending signals (bit N = signal N+1), meaningful only on
    /// the thread-group leader. A process-directed signal (child-exit SIGCHLD,
    /// kill(pid), killpg) that no thread can take *right now* â because every
    /// thread currently masks it, e.g. during std's fork() all-signals-block
    /// window â is parked here instead of on one thread, and claimed by
    /// whichever thread next returns to user space with the signal unmasked
    /// (see check_and_deliver_signals). Without this, such a signal pinned on
    /// the (masked) leader would be lost forever and the waiter would hang.
    pub shared_signal_pending: u64,
    /// Per-signal disposition table (reduced for testing).
    pub signal_actions: [SigAction; 64],
    /// Payload for the pending instance of each signal â one slot per signal
    /// number, indexed `signo - 1`, exactly parallel to the `signal_pending`
    /// bitmask above.
    ///
    /// A slot is only meaningful while the matching bit is set in
    /// `signal_pending` or (on the thread-group leader) `shared_signal_pending`;
    /// it is written on the 0 â 1 transition of that bit and left alone
    /// afterwards, so a second instance of an already-pending standard signal
    /// is discarded payload and all â which is what POSIX says happens to the
    /// signal itself. Never memcpy the whole array between tasks: the
    /// `shared_signal_pending` hand-off in `check_and_deliver_signals` copies
    /// **only the slots whose bits it actually claims**, because copying the
    /// rest would hand one signal another signal's payload.
    pub signal_info: [SigInfo; 64],

    // ââ Thread state ââââââââââââââââââââââââââââââââââââââââââââââââââââââââââ
    /// User-space address of the thread's TID word (for `set_tid_address`).
    /// Written to 0 and futex-woken on thread exit so `pthread_join` works.
    pub clear_child_tid: usize,
    /// `set_robust_list(2)` head of this thread (0 = none). Walked at thread
    /// exit and exec (`crate::robust`); not inherited by fork or clone.
    pub robust_list: usize,
    /// rseq(2) registration of this thread (`rseq::RseqReg::NONE` = none).
    pub rseq: crate::rseq::RseqReg,

    // ââ Heap bookmarks (for sys_brk) âââââââââââââââââââââââââââââââââââââââââ
    pub heap_start: usize,
    pub heap_end:   usize,

    // ââ Architecture-specific TLS register âââââââââââââââââââââââââââââââââââ
    // FS.base and GS.base (x86-64) and TPIDR_EL0 (AArch64) have no field here: user mode writes them without a system call, so
    // only the register (`context::current_tls_base`, `current_gs_base`) or, for a task that is switched out, its `ctx` knows
    // the value.

    // ââ Filesystem state ââââââââââââââââââââââââââââââââââââââââââââââââââââââ
    /// Current working directory, host-absolute and normalised; `None` is
    /// "/". Heap-held (shared, immutable â `set_cwd` swaps in a new one) so a
    /// cwd can be as long as the path walker allows (PATH_MAX and beyond under
    /// a chroot), where the old inline `[u8; 128]` silently truncated it.
    pub cwd:     Option<alloc::sync::Arc<[u8]>>,
    /// chroot root, host-absolute. `None` means "not chrooted" (the
    /// filesystem root is "/"), which is the state of every task until an
    /// explicit `chroot(2)`. Storing it host-absolute lets the non-chrooted
    /// path skip every root-related step and behave exactly as before.
    pub root:     Option<alloc::sync::Arc<[u8]>>,
    /// `crate::mount_ids_next` when `cwd` and when `root` was set: they cannot lie in a mount made later, whatever their path says.
    pub fs_at:    (u64, u64),
    /// Kernel exec open in progress on this task: 0 none, else 1 (active) | 2 (a filesystem consulted it) | 4 (that
    /// filesystem found the file unreadable for the caller: the image must not be dumpable, Linux `would_dump`).
    pub exec_open: u8,
    /// The private descriptor table that open installs its descriptor in.
    pub exec_open_key: u32,
    /// File-creation mask (POSIX umask).
    pub umask:   u32,

    // ââ Alternate signal stack (sigaltstack) ââââââââââââââââââââââââââââââââââ
    /// User-space base of the alternate signal stack; 0 if none configured.
    pub altstack_sp:    usize,
    /// Size in bytes of the alternate signal stack.
    pub altstack_size:  usize,
    /// `SS_DISABLE` (2) if no stack is configured (the default), else 0.
    /// `SS_ONSTACK` is never stored here â it's derived from the live user
    /// SP at query time, matching Linux's `on_sig_stack()`.
    pub altstack_flags: u32,

    // ââ Wait bookkeeping ââââââââââââââââââââââââââââââââââââââââââââââââââââââ
    /// Set when a wait4/waitid caller was handed this task's exit status
    /// while it was still a zombie on the run queue, so the exit-log record
    /// created at slot recycling is born consumed (no double reporting).
    pub wait_reported: bool,
    /// `exit` passed its Zombie transition. Its tail takes sleeping locks, and a
    /// park overwrites `state` with Blocked; this flag keeps the task a zombie to
    /// /proc, wait and pidfd meanwhile (`eff_state`).
    pub zombie_marked: bool,

    /// CLONE_VFORK: true from creation until this child execve()s or exits.
    /// The parent's clone() call spins on this flag â vfork semantics require
    /// the parent suspended while the child borrows its address space (musl's
    /// posix_spawn runs the child on a buffer inside the parent's stack
    /// frame; an unsuspended parent races it and both corrupt each other).
    pub vfork_pending: bool,
    /// Runs on another process's address space (vfork-style child until it
    /// execs); its page faults are charged to itself (slot counters).
    pub mm_borrowed: bool,

    // ââ Job control (SIGSTOP / SIGCONT) âââââââââââââââââââââââââââââââââââââââ
    /// This thread must park in `TaskState::Stopped` at its next scheduler
    /// pass or signal check. Set on every member of the group by
    /// `do_signal_stop`; cleared on every member by SIGCONT and SIGKILL. A
    /// thread that is on a CPU when the stop begins cannot be moved to
    /// `Stopped` from another CPU (its registers are still live), so the
    /// flag carries the request to the point where it stops running.
    pub stop_pending: bool,
    /// Held by the cgroup freezer (`cgroup.freeze`): like `stop_pending`, but
    /// invisible to the parent and not undone by SIGCONT; SIGKILL still wins.
    pub frozen: bool,
    /// Thread-group leader only: the signal that stopped the group, or 0
    /// while it is running. `wait4(WUNTRACED)` reports it as `WSTOPSIG`.
    pub stop_signal: u8,
    /// Leader only: the name of the process once its last thread has ended (`/proc/<pid>/comm`, `Name:` of a zombie).
    pub end_comm: Option<crate::Comm>,
    /// Leader only: the current stop has been reported to a waiter (so the
    /// same stop is never reported twice).
    pub stop_reported: bool,
    /// Leader only: the group was resumed by SIGCONT and no waiter has yet
    /// collected the `WIFCONTINUED` / `CLD_CONTINUED` report.
    pub cont_pending: bool,

    // ââ Thread-group teardown âââââââââââââââââââââââââââââââââââââââââââââââââ
    /// Leader only: pid of the thread running `exit_group`'s kill loop for
    /// this group, or 0 while the group is alive. Exactly one thread may run
    /// that loop â two threads each marking the other Zombie and each
    /// spinning for the other to leave its CPU is a deadlock with IRQs off
    /// (see `sched::claim_group_exit`). A leader that is gone means the same
    /// thing as a foreign owner: the group is dying, just exit.
    pub group_exit_owner: Pid,
    /// Leader only: `monotonic_ns` when the group began to end with every thread running its own exit (`killunwind`), 0 while it
    /// lives, is exec'ing or is ended by the owner's loop.
    pub group_dying: u64,
    /// The process's exit code, valid while `group_dying` is set.
    pub group_exit_code: i32,
    /// Marked Zombie by a sibling's group kill while it was on a CPU (lane
    /// loginhang). The dispatch loop reaps such a thread when it switches out
    /// â unless it has meanwhile taken a sleeping kernel lock, in which case
    /// it is made runnable again to finish (see `GroupKillStep::Deferred`).
    pub group_killed: bool,
    /// Lane proclife: this task has passed the last point where it uses or
    /// holds its thread group's memory and fds — it is a Zombie that
    /// `exit` saw as the last thread of its group (its address space dropped,
    /// or held only by a non-thread `CLONE_VM` sharer). A group whose leader
    /// has exited is reported to `wait` only once every member still in the
    /// run queue is such a task (`group_settled`).
    pub mm_released: bool,
    /// Lane waitreap: this Zombie finished the group (`exit` saw it settled) but
    /// its parent is told only after the dispatch loop has freed its kernel
    /// stack and dropped the Task, so wait4/SIGCHLD never precede the release.
    pub notice_deferred: bool,
    /// The parent notice built by `exit` for the deferred report (parent, status, uid, exit signal).
    pub deferred_notice: Option<crate::ExitNotice>,
    /// L5.12: this group leader exited (`pthread_exit`) while other threads
    /// were still alive. It stays a Zombie in the run queue, so the
    /// process-level state it carries (pid == tgid, reply port, creds,
    /// sigactions, rlimits, ppid/pgid/sid, shared pending signals) survives,
    /// until the group settles (Linux `delay_group_leader`).
    pub delayed_leader: bool,
    /// Lane proclife: a sibling ended the process (`exit_group`, a fatal
    /// signal) while this task owned the group for a non-leader `execve`
    /// (`claim_group_exit`). Encoded `1 << 31 | signo << 8 | code & 0xff`;
    /// `dethread_current_group` exits the process with it instead of
    /// completing the exec. 0 = none.
    pub forced_exit: u32,
    /// Lane proclife: this task has entered `exit` (decided under RUN_QUEUE,
    /// so of two threads exiting at once exactly one sees itself last and
    /// tears the process fd table down).
    pub exiting: bool,
    /// It is on its way to `exit` or in it ([`crate::leaves_io_workers`]).
    pub leaving: bool,
    /// Made by [`crate::spawn_io_worker`]: it runs in the kernel only.
    pub io_worker: bool,
    /// Kernel thread (spawned by `spawn_with_arg`): never a process; on return it
    /// is born reaped and leaves no exit record (see `kthread_exit`).
    pub kthread: bool,

    // ââ Signal fast path (lane sigfast) âââââââââââââââââââââââââââââââââââââââ
    /// "This thread may have signal work": non-zero whenever
    /// [`crate::signal::sig_work_locked`] could be true for it â a pending
    /// unmasked signal (own or the leader's process-level set), a stop
    /// request, a parked sigsuspend/ppoll mask, or a foreign group-exit
    /// owner. Lets the syscall-return check and `has_deliverable_signal`
    /// skip RUN_QUEUE entirely in the common nothing-to-do case (they were
    /// ~150 k of the laptop desktop's 195 k RUN_QUEUE acquisitions/s).
    ///
    /// Protocol (see `signal.rs`, "Signal fast path"): every writer that can
    /// make that predicate true stores 1 (Release) under RUN_QUEUE, in the
    /// same hold as its write ([`Task::sig_kick`]); it is cleared only under
    /// RUN_QUEUE, in a hold that has just evaluated the whole predicate
    /// false. So at every RUN_QUEUE release `predicate â hint != 0`; a stale
    /// 1 only costs one locked check. Starts at 1.
    pub sig_hint: core::sync::atomic::AtomicU32,

    /// KVM vCPU thread state (lane kvm-run): `VCPU_OUTSIDE` normally, `VCPU_IN_GUEST`
    /// while this thread executes guest code at EL1/EL0. A signal posted to an
    /// InGuest thread on another CPU sends it the KVM kick SGI so the guest
    /// exits and KVM_RUN returns EINTR.
    pub vcpu_mode: core::sync::atomic::AtomicU8,

    // ââ epoll ready list (lane epollready) âââââââââââââââââââââââââââââââââââ
    /// The poll-wake listener of an epoll_wait caller (see `crate::PollListen`):
    /// which wakes reached this thread's epoll interest set since its last
    /// look, so epoll_wait re-probes only the interests they name.
    pub listen: crate::PollListen,
    /// The epoll syscall layer's per-thread interest snapshot (opaque here;
    /// `kernel/src/syscall.rs` `EpCache`). Dropped with the task.
    pub ep_cache: Option<alloc::boxed::Box<dyn core::any::Any + Send>>,
    /// What the thread died with (`crate::task_kept_swap`), from its scheduler slot. Dropped with the task.
    pub kept: Option<crate::TaskKept>,
    /// The files an exec of this thread keeps from being written to while it loads them (`crate::exec_text_set`). Here
    /// because a thread that dies in its exec does not unwind; dropped with the task.
    pub exec_text: [Option<crate::ExeText>; 2],
    /// What an exec of this thread has built so far, while it waits for something (`crate::exec_image_swap`). Here for the same
    /// reason; dropped with the task.
    pub exec_image: crate::ExecImage,
    /// Other things it holds outside the process (`crate::exec_kept_swap`): for the same reason; dropped with the task.
    pub exec_kept: [Option<crate::TaskKept>; 2],
    /// What a task killed inside a file-system call had borrowed (`fsctx::borrow_cred`), put here when it leaves its slot so
    /// that the reaper drops it outside every lock. Nothing reads it.
    pub borrowed_cred: Option<alloc::sync::Arc<xattr::Cred>>,

    // ââ lane percpu ââââââââââââââââââââââââââââââââââââââââââââââââââââââââââ
    /// Slot index in the run-queue table (`crate::slot::NO_SLOT` until
    /// enqueued); indexes `crate::slot::SCHED`.
    pub slot: u16,
    /// `crate::slot::TASK_MAGIC` while alive, `TASK_POISON` once dropped:
    /// the dispatch and switch-back panic on anything else (use-after-reap).
    pub magic: u32,
}

impl Drop for Task {
    fn drop(&mut self) {
        // Poison: a stale pointer to a reaped task reads a dead magic.
        unsafe { core::ptr::write_volatile(&mut self.magic, crate::slot::TASK_POISON); }
    }
}

impl Task {
    /// State as user space sees it: a task whose `exit` already marked it
    /// Zombie stays one while a late sleeping lock has it parked Blocked.
    #[inline]
    pub fn eff_state(&self) -> TaskState {
        if self.zombie_marked { TaskState::Zombie } else { self.state }
    }

    /// The ONLY writer of `state` (lane percpu): keeps the `SchedSlot`
    /// mirror and the pidfd-readiness generation in step with it.
    ///
    /// Call under TASKS. A transition out of Ready by anyone but the task's
    /// owner (itself, or its switch-back) takes the task's queue lock (rule
    /// R4, see `slot::note_state`), so the caller must not hold an RQ lock.
    pub fn set_state(&mut self, new: TaskState) {
        let old = self.state;
        if old == TaskState::Zombie && new == TaskState::Blocked { crate::percpu::bump(&crate::percpu::ZOMB_BLOCKED); }
        // A new park is no listener park until `listen_park` says so.
        if new == TaskState::Blocked { self.listen.parked = false; }
        // Lane percpu4: a parked listener made Ready gets its ring handed
        // over in the slot mailbox, before the state is published, so the
        // woken owner needs no TASKS hold to read it (`poll_listen_woken`).
        // Later wakes land in the ring again; the next `listen_park` takes
        // them in its own hold, so none is lost.
        if old == TaskState::Blocked && new != TaskState::Blocked && self.listen.parked {
            self.listen.parked = false;
            if new == TaskState::Ready && self.listen.on && self.slot != crate::slot::NO_SLOT {
                let r = core::mem::replace(&mut self.listen.ring, crate::WakeRing::EMPTY);
                crate::slot::listen_mail_put(self.slot as usize, self.listen.id, &r);
            }
        }
        self.state = new;
        if old == TaskState::Zombie || new == TaskState::Zombie {
            crate::percpu::pexit_bump();
            if old != new && self.slot != crate::slot::NO_SLOT {
                if new == TaskState::Zombie { crate::uidcount::dec(self.uid) } else { crate::uidcount::inc(self.uid) }
            }
        }
        crate::slot::note_state(self.slot, old, new);
    }

    /// `set_state` for a caller that holds this task's queue lock and does
    /// the dequeue itself (`RunQueue::try_park`). Never â Ready.
    #[inline]
    pub(crate) fn set_state_held(&mut self, new: TaskState) {
        debug_assert!(new != TaskState::Ready);
        let old = self.state;
        if old == TaskState::Zombie && new == TaskState::Blocked { crate::percpu::bump(&crate::percpu::ZOMB_BLOCKED); }
        if new == TaskState::Blocked || old == TaskState::Blocked { self.listen.parked = false; }
        self.state = new;
        if old == TaskState::Zombie || new == TaskState::Zombie {
            crate::percpu::pexit_bump();
            if old != new && self.slot != crate::slot::NO_SLOT {
                if new == TaskState::Zombie { crate::uidcount::dec(self.uid) } else { crate::uidcount::inc(self.uid) }
            }
        }
        crate::slot::note_state_held(self.slot, new);
    }

    /// Mark this thread as possibly having signal work (see `sig_hint`).
    /// Call under RUN_QUEUE, in the hold that made the work appear.
    /// Every new writer of signal state (pending/mask/stop/saved mask/group
    /// exit) must call this; runtests fails a run when /proc/rqhold `miss` > 0.
    #[inline]
    pub fn sig_kick(&self) {
        self.sig_hint.store(1, core::sync::atomic::Ordering::Release);
    }

    /// The only way to store a signal mask that comes from user space, a saved frame or another task: SIGKILL and SIGSTOP
    /// are dropped (Linux `set_current_blocked`). The caller then calls [`Self::sig_kick`]: an unblock can make a
    /// pending signal deliverable.
    #[inline]
    pub fn set_signal_mask(&mut self, mask: u64) { self.signal_mask = mask & !crate::signal::UNBLOCKABLE; }

    /// The signals delivery must hold back. Without SIGKILL and SIGSTOP whatever `signal_mask` says, so that a store that
    /// goes around `set_signal_mask` cannot hold those two back either.
    #[inline]
    pub fn blocked_signals(&self) -> u64 { self.signal_mask & !crate::signal::UNBLOCKABLE }

    /// Virtual-time length of one slice for a task of `weight`.
    pub fn slice_vt(weight: u32) -> u64 {
        (BASE_SLICE_TICKS * VT_PER_TICK * NICE0_WEIGHT / weight as u64).max(1)
    }

    /// CPU running this task (its run-guard claim), `None` = off-CPU.
    /// Stable under TASKS only for a task that cannot be dispatched (not
    /// Ready) or whose switch-back must take TASKS (`sb_slow`); otherwise a
    /// snapshot.
    #[inline]
    pub fn on_cpu(&self) -> Option<usize> {
        if self.slot == crate::slot::NO_SLOT { return None; }
        crate::slot::on_cpu(self.slot as usize)
    }

    /// Nanoseconds this task has spent on a CPU (user + kernel, undivided),
    /// charged at every switch-back with the dispatch clock. Backs
    /// CLOCK_THREAD_CPUTIME_ID / CLOCK_PROCESS_CPUTIME_ID and getrusage's
    /// ru_utime.
    #[inline]
    pub fn cpu_ns(&self) -> u64 {
        if self.slot == crate::slot::NO_SLOT { return 0; }
        crate::slot::SCHED[self.slot as usize].cpu_ns.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// The part of `cpu_ns` spent inside system calls (on-CPU, kernel
    /// side); /proc/<pid>/stat reports it as stime.
    #[inline]
    pub fn sys_ns(&self) -> u64 {
        if self.slot == crate::slot::NO_SLOT { return 0; }
        crate::slot::SCHED[self.slot as usize].sys_ns.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// This thread's own `(nvcsw, nivcsw, minflt, majflt)` (see `SchedSlot`).
    pub fn thread_rusage(&self) -> (u64, u64, u64, u64) {
        if self.slot == crate::slot::NO_SLOT { return (0, 0, 0, 0); }
        let s = &crate::slot::SCHED[self.slot as usize];
        let r = core::sync::atomic::Ordering::Relaxed;
        (s.nvcsw.load(r), s.nivcsw.load(r), s.minflt.load(r), s.majflt.load(r))
    }

    /// The syscall this task was switched out in (`NO_SYSCALL` = none) and
    /// `monotonic_ns()` at its entry (see `sysacct`); snapshots.
    #[inline]
    pub fn sc_saved_nr(&self) -> u32 {
        if self.slot == crate::slot::NO_SLOT { return crate::NO_SYSCALL; }
        crate::slot::SCHED[self.slot as usize].sc_nr.load(core::sync::atomic::Ordering::Relaxed)
    }
    #[inline]
    pub fn sc_saved_t0(&self) -> u64 {
        if self.slot == crate::slot::NO_SLOT { return 0; }
        crate::slot::SCHED[self.slot as usize].sc_t0.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Create a kernel-mode task that starts at `entry`.
    pub fn new_kernel(
        pid:        Pid,
        entry:      usize,
        stack_base: usize,
        stack_size: usize,
        page_table: usize,
    ) -> alloc::boxed::Box<Self> {
        alloc::boxed::Box::new(Self::kernel_task(pid, entry, stack_base, stack_size, page_table))
    }

    /// [`Task::new_kernel`] that says None when there is no memory: a `Task` is above the sizes the heap serves from its caches.
    pub fn try_new_kernel(pid: Pid, entry: usize, stack_base: usize, stack_size: usize, page_table: usize) -> Option<alloc::boxed::Box<Self>> {
        let b = alloc::boxed::Box::<Self>::try_new_uninit().ok()?;
        Some(alloc::boxed::Box::write(b, Self::kernel_task(pid, entry, stack_base, stack_size, page_table)))
    }

    #[inline(always)]
    fn kernel_task(pid: Pid, entry: usize, stack_base: usize, stack_size: usize, page_table: usize) -> Self {
        let temp_task = Task {
            pid,
            state: TaskState::Ready,
            priority: 0,
            sched: crate::rt::Policy::NORMAL,
            weight: nice_to_weight(0),
            dead_cpu_ns: 0,
            dead_sys_ns: 0,
            c_cpu_ns: 0,
            c_sys_ns: 0,
            c_minflt: 0,
            c_majflt: 0,
            dead_nvcsw: 0,
            dead_nivcsw: 0,
            c_nvcsw: 0,
            c_nivcsw: 0,
            c_maxrss_kb: 0,
            hwm_pages: 0,
            exit_signal: 17, // SIGCHLD
            exec_id: 0,
            parent_exec_id: 0,
            affinity: 0,
            pdeath_signal: 0,
            fs_id: 0,
            start_ns: crate::boottime_ns(),
            saved_sigmask: None,
            restart_block: [0; 8],
            ctx: if entry == 0 {
                CpuContext::zeroed()
            } else {
                 CpuContext::new_task(entry, stack_base + stack_size)
            },
            page_table,
            kernel_stack: stack_base,
            blocked_on: None,
            poll_deadline: u64::MAX,
            rt_wait: 0,
            poll_mask:     crate::POLL_TAG_ALL,
            poll_kbits:    0,
            poll_wakes:    0,
            poll_nfp:      0,
            poll_fps:      [0; crate::POLL_FP_MAX],
            poll_fks:      [0; crate::POLL_FK_MAX],
            poll_xkeys:    [0; crate::POLL_XKEYS],
            poll_nx:       0,
            blocked_futex: 0,
            address_space: None,
            exit_code: 0,
            term_signal: 0,
            core_by: 0,
            reply_port: u32::MAX,
            ppid: 0,
            tgid: pid,
            pgid: pid,
            sid: pid,
            uid: 0,
            gid: 0,
            euid: 0,
            caps: crate::caps::ROOT_CAPS,
            userns: crate::ns::NsRef::INIT,
            mm_userns: crate::ns::NsRef::INIT,
            pidns: crate::ns::NsRef::INIT,
            pidns_child: crate::ns::NsRef::INIT,
            netns: crate::ns::NsRef::INIT,
            ipcns: crate::ns::NsRef::INIT,
            mntns: crate::ns::NsRef::INIT,
            utsns: crate::ns::NsRef::INIT,
            cgns: crate::ns::NsRef::INIT,
            cgroup: 0,
            cgroup_since: 0,
            egid: 0,
            suid: 0,
            sgid: 0,
            fsuid: 0,
            fsgid: 0,
            dumpable: true,
            ngroups: 0,
            groups: [0; NGROUPS_MAX],
            no_new_privs: false,
            child_subreaper: false,
            oom_score_adj: 0,
            persona: 0,
            audit: crate::audit::NONE,
            rlimits: RLIMIT_DEFAULTS,
            signal_pending: 0,
            signal_mask: 0,
            shared_signal_pending: 0,
            signal_actions: [DEFAULT_SIGACTION; 64],
            signal_info: [SigInfo::NONE; 64],
            clear_child_tid: 0,
            robust_list: 0,
            rseq: crate::rseq::RseqReg::NONE,
            heap_start: 0,
            heap_end: 0,
            cwd: None,  // "/"
            root: None, // not chrooted
            fs_at: (0, 0),
            exec_open: 0,
            exec_open_key: 0,
            umask: 0o022,
            altstack_sp: 0,
            altstack_size: 0,
            altstack_flags: 2, // SS_DISABLE
            wait_reported: false,
            zombie_marked: false,
            vfork_pending: false,
            mm_borrowed: false,
            stop_pending: false,
            frozen: false,
            stop_signal: 0,
            end_comm: None,
            stop_reported: false,
            cont_pending: false,
            group_exit_owner: 0,
            group_dying: 0,
            group_exit_code: 0,
            group_killed: false,
            mm_released: false,
            notice_deferred: false,
            deferred_notice: None,
            delayed_leader: false,
            forced_exit: 0,
            exiting: false,
            leaving: false,
            io_worker: false,
            kthread: false,
            sig_hint: core::sync::atomic::AtomicU32::new(1),
            vcpu_mode: core::sync::atomic::AtomicU8::new(VCPU_OUTSIDE),
            seccomp: crate::seccomp::SeccompSlot::new(),
            landlock: None,
            ptrace: None, tracer_used: false, dead_tracees: Default::default(), exec_guard: false, ptracer: 0,
            listen: crate::PollListen::OFF,
            ep_cache: None,
            kept: None,
            exec_text: [None, None],
            exec_image: crate::ExecImage::NONE,
            exec_kept: [None, None],
            borrowed_cred: None,
            slot: crate::slot::NO_SLOT,
            magic: crate::slot::TASK_MAGIC,
        };

        temp_task
    }


    /// Create a kernel-mode task directly in the provided memory location.
    /// This avoids large struct moves that can cause stack overflows.
    pub unsafe fn new_kernel_inplace(
        dest: *mut Self,
        pid: Pid,
        entry: usize,
        stack_base: usize,
        stack_size: usize,
        page_table: usize,
    ) {
        extern "C" { fn arch_serial_putc(b: u8); }
        let msg1 = b"Task::new_kernel_inplace: starting\r\n";
        for &b in msg1 { arch_serial_putc(b); }

        let stack_top = stack_base + stack_size;

        let msg2 = b"Task::new_kernel_inplace: about to write pid to addr=";
        for &b in msg2 { arch_serial_putc(b); }

        // Print the destination address
        let dest_addr = dest as usize;
        for i in (0..8).rev() {
            let digit = ((dest_addr >> (i * 4)) & 0xF) as u8;
            let c = if digit < 10 { b'0' + digit } else { b'a' + digit - 10 };
            arch_serial_putc(c);
        }
        arch_serial_putc(b'\r');
        arch_serial_putc(b'\n');

        // Test if we can even read from this address
        let test_msg = b"Task::new_kernel_inplace: testing read access\r\n";
        for &b in test_msg { arch_serial_putc(b); }

        let _test_byte = unsafe { core::ptr::read_volatile(dest as *const u8) };

        let success_msg = b"Task::new_kernel_inplace: read succeeded, about to write pid\r\n";
        for &b in success_msg { arch_serial_putc(b); }

        // Try a simple byte write first
        let test_write_msg = b"Task::new_kernel_inplace: testing simple byte write\r\n";
        for &b in test_write_msg { arch_serial_putc(b); }

        core::ptr::write_volatile(dest as *mut u8, 0xAB);

        let byte_write_ok = b"Task::new_kernel_inplace: byte write succeeded\r\n";
        for &b in byte_write_ok { arch_serial_putc(b); }

        // Check field offset and try writing to exact position
        let offset_msg = b"Task::new_kernel_inplace: checking pid field offset\r\n";
        for &b in offset_msg { arch_serial_putc(b); }

        let pid_offset = core::mem::offset_of!(Task, pid);
        let pid_addr = (dest as usize) + pid_offset;

        let addr_msg = b"PID field at offset=";
        for &b in addr_msg { arch_serial_putc(b); }
        for i in (0..4).rev() {
            let digit = ((pid_offset >> (i * 4)) & 0xF) as u8;
            let c = if digit < 10 { b'0' + digit } else { b'a' + digit - 10 };
            arch_serial_putc(c);
        }
        arch_serial_putc(b' ');
        for i in (0..8).rev() {
            let digit = ((pid_addr >> (i * 4)) & 0xF) as u8;
            let c = if digit < 10 { b'0' + digit } else { b'a' + digit - 10 };
            arch_serial_putc(c);
        }
        arch_serial_putc(b'\r');
        arch_serial_putc(b'\n');

        // Debug memory attributes for the allocated address
        let debug_msg = b"Task::new_kernel_inplace: calling memory debug\r\n";
        for &b in debug_msg { arch_serial_putc(b); }

        // DISABLED: This was causing race conditions in the page table walking code
        // extern "C" {
        //     fn debug_memory_attributes_aarch64(addr: usize);
        // }
        // debug_memory_attributes_aarch64(dest as usize);

        // Initialize critical fields
        let init_msg = b"Task::new_kernel_inplace: initializing fields\r\n";
        for &b in init_msg { arch_serial_putc(b); }

        // Test different approaches to field access
        let test_approaches_msg = b"Task::new_kernel_inplace: testing different access patterns\r\n";
        for &b in test_approaches_msg { arch_serial_putc(b); }

        // Approach 1: Try direct field assignment via volatile operations
        let approach1_msg = b"Approach 1: Direct volatile write\r\n";
        for &b in approach1_msg { arch_serial_putc(b); }

        let pid_ptr = (dest as usize + core::mem::offset_of!(Task, pid)) as *mut Pid;
        core::ptr::write_volatile(pid_ptr, pid);

        let success1_msg = b"Approach 1: PID write succeeded\r\n";
        for &b in success1_msg { arch_serial_putc(b); }

        // Try reading it back
        let read_pid = core::ptr::read_volatile(pid_ptr);
        if read_pid == pid {
            let verify_msg = b"Approach 1: PID verification succeeded\r\n";
            for &b in verify_msg { arch_serial_putc(b); }
        } else {
            let verify_fail_msg = b"Approach 1: PID verification FAILED\r\n";
            for &b in verify_fail_msg { arch_serial_putc(b); }
        }

        // Continue with other critical fields using the same approach
        let state_ptr = (dest as usize + core::mem::offset_of!(Task, state)) as *mut TaskState;
        core::ptr::write_volatile(state_ptr, TaskState::Ready);

        let priority_ptr = (dest as usize + core::mem::offset_of!(Task, priority)) as *mut i8;
        core::ptr::write_volatile(priority_ptr, 0);
        core::ptr::write((dest as usize + core::mem::offset_of!(Task, sched)) as *mut crate::rt::Policy, crate::rt::Policy::NORMAL);

        let weight_ptr = (dest as usize + core::mem::offset_of!(Task, weight)) as *mut u32;
        core::ptr::write_volatile(weight_ptr, nice_to_weight(0));


        // Create the CPU context
        let ctx_msg = b"Task::new_kernel_inplace: creating CpuContext\r\n";
        for &b in ctx_msg { arch_serial_putc(b); }

        // Create context step by step to debug the FP/SIMD issue
        let debug_ctx_msg = b"Task::new_kernel_inplace: creating context step by step\r\n";
        for &b in debug_ctx_msg { arch_serial_putc(b); }

        let ctx_ptr = (dest as usize + core::mem::offset_of!(Task, ctx)) as *mut CpuContext;

        // Initialize the context fields directly to avoid any potential FP/SIMD issues
        unsafe {
            // Zero the entire context first
            core::ptr::write_bytes(ctx_ptr as *mut u8, 0, core::mem::size_of::<CpuContext>());

            let step1_msg = b"Step 1: Zeroed context\r\n";
            for &b in step1_msg { arch_serial_putc(b); }

            // Set up the basic registers without touching FP/SIMD
            let gregs_ptr = ctx_ptr as *mut [u64; 12];
            let mut gregs = [0u64; 12];
            gregs[11] = entry as u64;  // x30 (lr) = entry point
            core::ptr::write_volatile(gregs_ptr, gregs);

            let step2_msg = b"Step 2: Set general purpose registers\r\n";
            for &b in step2_msg { arch_serial_putc(b); }

            // Set stack pointer
            #[cfg(target_arch = "aarch64")]
            let sp_ptr = (ctx_ptr as usize + core::mem::offset_of!(CpuContext, sp)) as *mut u64;
            #[cfg(not(target_arch = "aarch64"))]
            let sp_ptr = (ctx_ptr as usize + core::mem::offset_of!(CpuContext, rsp)) as *mut u64;
            core::ptr::write_volatile(sp_ptr, stack_top as u64);

            let step3_msg = b"Step 3: Set stack pointer\r\n";
            for &b in step3_msg { arch_serial_putc(b); }

            let complete_msg = b"Task::new_kernel_inplace: context creation complete\r\n";
            for &b in complete_msg { arch_serial_putc(b); }
        }

        // Convert all remaining field writes to direct volatile operations
        let page_table_ptr = (dest as usize + core::mem::offset_of!(Task, page_table)) as *mut usize;
        core::ptr::write_volatile(page_table_ptr, page_table);

        let kernel_stack_ptr = (dest as usize + core::mem::offset_of!(Task, kernel_stack)) as *mut usize;
        core::ptr::write_volatile(kernel_stack_ptr, stack_base);

        let blocked_on_ptr = (dest as usize + core::mem::offset_of!(Task, blocked_on)) as *mut Option<u32>;
        core::ptr::write_volatile(blocked_on_ptr, None);

        let blocked_futex_ptr = (dest as usize + core::mem::offset_of!(Task, blocked_futex)) as *mut usize;
        core::ptr::write_volatile(blocked_futex_ptr, 0);

        let address_space_ptr = (dest as usize + core::mem::offset_of!(Task, address_space)) as *mut Option<AddressSpace>;
        core::ptr::write_volatile(address_space_ptr, None);

        let exit_code_ptr = (dest as usize + core::mem::offset_of!(Task, exit_code)) as *mut i32;
        core::ptr::write_volatile(exit_code_ptr, 0);

        let term_signal_ptr = (dest as usize + core::mem::offset_of!(Task, term_signal)) as *mut u8;
        core::ptr::write_volatile(term_signal_ptr, 0);
        core::ptr::write_volatile((dest as usize + core::mem::offset_of!(Task, core_by)) as *mut Pid, 0);

        let reply_port_ptr = (dest as usize + core::mem::offset_of!(Task, reply_port)) as *mut u32;
        core::ptr::write_volatile(reply_port_ptr, u32::MAX);

        let ppid_ptr = (dest as usize + core::mem::offset_of!(Task, ppid)) as *mut Pid;
        core::ptr::write_volatile(ppid_ptr, 0);

        let tgid_ptr = (dest as usize + core::mem::offset_of!(Task, tgid)) as *mut Pid;
        core::ptr::write_volatile(tgid_ptr, pid);

        let pgid_ptr = (dest as usize + core::mem::offset_of!(Task, pgid)) as *mut Pid;
        core::ptr::write_volatile(pgid_ptr, pid);

        let sid_ptr = (dest as usize + core::mem::offset_of!(Task, sid)) as *mut Pid;
        core::ptr::write_volatile(sid_ptr, pid);

        let uid_ptr = (dest as usize + core::mem::offset_of!(Task, uid)) as *mut u32;
        core::ptr::write_volatile(uid_ptr, 0);

        let gid_ptr = (dest as usize + core::mem::offset_of!(Task, gid)) as *mut u32;
        core::ptr::write_volatile(gid_ptr, 0);

        let euid_ptr = (dest as usize + core::mem::offset_of!(Task, euid)) as *mut u32;
        core::ptr::write_volatile(euid_ptr, 0);

        let egid_ptr = (dest as usize + core::mem::offset_of!(Task, egid)) as *mut u32;
        core::ptr::write_volatile(egid_ptr, 0);

        let signal_pending_ptr = (dest as usize + core::mem::offset_of!(Task, signal_pending)) as *mut u64;
        core::ptr::write_volatile(signal_pending_ptr, 0);

        let signal_mask_ptr = (dest as usize + core::mem::offset_of!(Task, signal_mask)) as *mut u64;
        core::ptr::write_volatile(signal_mask_ptr, 0);

        let shared_sp_ptr = (dest as usize + core::mem::offset_of!(Task, shared_signal_pending)) as *mut u64;
        core::ptr::write_volatile(shared_sp_ptr, 0);

        let clear_child_tid_ptr = (dest as usize + core::mem::offset_of!(Task, clear_child_tid)) as *mut usize;
        core::ptr::write_volatile(clear_child_tid_ptr, 0);

        let robust_ptr = (dest as usize + core::mem::offset_of!(Task, robust_list)) as *mut usize;
        core::ptr::write_volatile(robust_ptr, 0);

        let heap_start_ptr = (dest as usize + core::mem::offset_of!(Task, heap_start)) as *mut usize;
        core::ptr::write_volatile(heap_start_ptr, 0);

        let heap_end_ptr = (dest as usize + core::mem::offset_of!(Task, heap_end)) as *mut usize;
        core::ptr::write_volatile(heap_end_ptr, 0);

        let umask_ptr = (dest as usize + core::mem::offset_of!(Task, umask)) as *mut u32;
        core::ptr::write_volatile(umask_ptr, 0o022);

        let altstack_sp_ptr = (dest as usize + core::mem::offset_of!(Task, altstack_sp)) as *mut usize;
        core::ptr::write_volatile(altstack_sp_ptr, 0);

        let altstack_size_ptr = (dest as usize + core::mem::offset_of!(Task, altstack_size)) as *mut usize;
        core::ptr::write_volatile(altstack_size_ptr, 0);

        let altstack_flags_ptr = (dest as usize + core::mem::offset_of!(Task, altstack_flags)) as *mut u32;
        core::ptr::write_volatile(altstack_flags_ptr, 2); // SS_DISABLE

        // Initialize signal_actions array with DEFAULT_SIGACTION
        let signal_actions_ptr = (dest as usize + core::mem::offset_of!(Task, signal_actions)) as *mut [SigAction; 64];
        for i in 0..64 {
            let action_ptr = (signal_actions_ptr as usize + i * core::mem::size_of::<SigAction>()) as *mut SigAction;
            core::ptr::write_volatile(action_ptr, DEFAULT_SIGACTION);
        }

        // Initialize signal_info array with SigInfo::NONE, slot by slot for the
        // same reason signal_actions is done this way: this constructor exists
        // precisely to avoid materialising a whole-Task literal.
        let signal_info_ptr = (dest as usize + core::mem::offset_of!(Task, signal_info)) as *mut SigInfo;
        for i in 0..64 {
            let info_ptr = (signal_info_ptr as usize + i * core::mem::size_of::<SigInfo>()) as *mut SigInfo;
            core::ptr::write_volatile(info_ptr, SigInfo::NONE);
        }

        // cwd "/" and not chrooted. `dest` may be uninitialised memory, so
        // write the `None`s without dropping whatever bytes are there.
        let cwd_ptr = (dest as usize + core::mem::offset_of!(Task, cwd))
            as *mut Option<alloc::sync::Arc<[u8]>>;
        core::ptr::write(cwd_ptr, None);
        let root_ptr = (dest as usize + core::mem::offset_of!(Task, root))
            as *mut Option<alloc::sync::Arc<[u8]>>;
        core::ptr::write(root_ptr, None);

        // Job-control state: a kernel task is never stopped.
        let stop_pending_ptr = (dest as usize + core::mem::offset_of!(Task, stop_pending)) as *mut bool;
        core::ptr::write_volatile(stop_pending_ptr, false);
        let frozen_ptr = (dest as usize + core::mem::offset_of!(Task, frozen)) as *mut bool;
        core::ptr::write_volatile(frozen_ptr, false);
        let stop_signal_ptr = (dest as usize + core::mem::offset_of!(Task, stop_signal)) as *mut u8;
        core::ptr::write_volatile(stop_signal_ptr, 0);
        let stop_reported_ptr = (dest as usize + core::mem::offset_of!(Task, stop_reported)) as *mut bool;
        core::ptr::write_volatile(stop_reported_ptr, false);
        let cont_pending_ptr = (dest as usize + core::mem::offset_of!(Task, cont_pending)) as *mut bool;
        core::ptr::write_volatile(cont_pending_ptr, false);
        let group_exit_owner_ptr = (dest as usize + core::mem::offset_of!(Task, group_exit_owner)) as *mut Pid;
        core::ptr::write_volatile(group_exit_owner_ptr, 0);
        core::ptr::write_volatile((dest as usize + core::mem::offset_of!(Task, group_dying)) as *mut u64, 0);
        core::ptr::write_volatile((dest as usize + core::mem::offset_of!(Task, group_exit_code)) as *mut i32, 0);
        let group_killed_ptr = (dest as usize + core::mem::offset_of!(Task, group_killed)) as *mut bool;
        core::ptr::write_volatile(group_killed_ptr, false);
        let mm_released_ptr = (dest as usize + core::mem::offset_of!(Task, mm_released)) as *mut bool;
        core::ptr::write_volatile(mm_released_ptr, false);
        let notice_deferred_ptr = (dest as usize + core::mem::offset_of!(Task, notice_deferred)) as *mut bool;
        core::ptr::write_volatile(notice_deferred_ptr, false);
        let deferred_notice_ptr = (dest as usize + core::mem::offset_of!(Task, deferred_notice)) as *mut Option<crate::ExitNotice>;
        core::ptr::write(deferred_notice_ptr, None);
        let forced_exit_ptr = (dest as usize + core::mem::offset_of!(Task, forced_exit)) as *mut u32;
        core::ptr::write_volatile(forced_exit_ptr, 0);
        let exiting_ptr = (dest as usize + core::mem::offset_of!(Task, exiting)) as *mut bool;
        core::ptr::write_volatile(exiting_ptr, false);
        let sig_hint_ptr = (dest as usize + core::mem::offset_of!(Task, sig_hint))
            as *mut core::sync::atomic::AtomicU32;
        core::ptr::write(sig_hint_ptr, core::sync::atomic::AtomicU32::new(1));
        let vcpu_mode_ptr = (dest as usize + core::mem::offset_of!(Task, vcpu_mode))
            as *mut core::sync::atomic::AtomicU8;
        core::ptr::write(vcpu_mode_ptr, core::sync::atomic::AtomicU8::new(VCPU_OUTSIDE));
        let seccomp_ptr = (dest as usize + core::mem::offset_of!(Task, seccomp))
            as *mut crate::seccomp::SeccompSlot;
        core::ptr::write(seccomp_ptr, crate::seccomp::SeccompSlot::new());
        core::ptr::write((dest as usize + core::mem::offset_of!(Task, landlock)) as *mut Option<alloc::sync::Arc<crate::landlock::Domain>>, None);
        core::ptr::write((dest as usize + core::mem::offset_of!(Task, ptrace)) as *mut Option<alloc::boxed::Box<crate::ptrace::Link>>, None);
        core::ptr::write((dest as usize + core::mem::offset_of!(Task, tracer_used)) as *mut bool, false);
        core::ptr::write((dest as usize + core::mem::offset_of!(Task, dead_tracees)) as *mut crate::ptrace::DeadList, Default::default());
        core::ptr::write((dest as usize + core::mem::offset_of!(Task, exec_guard)) as *mut bool, false);
        core::ptr::write((dest as usize + core::mem::offset_of!(Task, ptracer)) as *mut Pid, 0);
        let listen_ptr = (dest as usize + core::mem::offset_of!(Task, listen)) as *mut crate::PollListen;
        core::ptr::write_volatile(listen_ptr, crate::PollListen::OFF);
        let ep_cache_ptr = (dest as usize + core::mem::offset_of!(Task, ep_cache))
            as *mut Option<alloc::boxed::Box<dyn core::any::Any + Send>>;
        core::ptr::write(ep_cache_ptr, None);
        core::ptr::write((dest as usize + core::mem::offset_of!(Task, kept)) as *mut Option<crate::TaskKept>, None);
        let exec_text_ptr = (dest as usize + core::mem::offset_of!(Task, exec_text)) as *mut [Option<crate::ExeText>; 2];
        core::ptr::write(exec_text_ptr, [None, None]);
        core::ptr::write((dest as usize + core::mem::offset_of!(Task, exec_image)) as *mut crate::ExecImage, crate::ExecImage::NONE);
        core::ptr::write((dest as usize + core::mem::offset_of!(Task, exec_kept)) as *mut [Option<crate::TaskKept>; 2], [None, None]);
        core::ptr::write((dest as usize + core::mem::offset_of!(Task, borrowed_cred)) as *mut Option<alloc::sync::Arc<xattr::Cred>>, None);

        let msg2 = b"Task::new_kernel_inplace: completed\r\n";
        for &b in msg2 { arch_serial_putc(b); }
    }

    /// Create a userspace task that transitions directly to userspace
    pub fn new_userspace(
        pid: Pid,
        user_entry: usize,
        user_sp: usize,
        kernel_stack_base: usize,
        kernel_stack_size: usize,
        page_table: usize,
    ) -> alloc::boxed::Box<Self> {
        extern "C" { fn arch_serial_putc(b: u8); }
        let debug_msg = b"Task::new_userspace: creating userspace task\r\n";
        for &b in debug_msg { unsafe { arch_serial_putc(b); } }

        let kernel_stack_virt = kernel_stack_base;

        let task = Task {
            pid,
            state: TaskState::Ready,
            priority: 0,
            sched: crate::rt::Policy::NORMAL,
            weight: nice_to_weight(0),
            dead_cpu_ns: 0,
            dead_sys_ns: 0,
            c_cpu_ns: 0,
            c_sys_ns: 0,
            c_minflt: 0,
            c_majflt: 0,
            dead_nvcsw: 0,
            dead_nivcsw: 0,
            c_nvcsw: 0,
            c_nivcsw: 0,
            c_maxrss_kb: 0,
            hwm_pages: 0,
            exit_signal: 17, // SIGCHLD
            exec_id: 0,
            parent_exec_id: 0,
            affinity: 0,
            pdeath_signal: 0,
            fs_id: 0,
            start_ns: crate::boottime_ns(),
            saved_sigmask: None,
            restart_block: [0; 8],
            ctx: crate::context::CpuContext::new_user_task_with_pt(user_entry, user_sp, kernel_stack_virt + kernel_stack_size, page_table),
            page_table,

            kernel_stack: kernel_stack_base,
            blocked_on: None,
            poll_deadline: u64::MAX,
            rt_wait: 0,
            poll_mask:     crate::POLL_TAG_ALL,
            poll_kbits:    0,
            poll_wakes:    0,
            poll_nfp:      0,
            poll_fps:      [0; crate::POLL_FP_MAX],
            poll_fks:      [0; crate::POLL_FK_MAX],
            poll_xkeys:    [0; crate::POLL_XKEYS],
            poll_nx:       0,
            blocked_futex: 0,
            address_space: None,
            exit_code: 0,
            term_signal: 0,
            core_by: 0,
            reply_port: u32::MAX,
            ppid: 0,
            tgid: pid,
            pgid: pid,
            sid: pid,
            uid: 0,
            gid: 0,
            euid: 0,
            caps: crate::caps::ROOT_CAPS,
            userns: crate::ns::NsRef::INIT,
            mm_userns: crate::ns::NsRef::INIT,
            pidns: crate::ns::NsRef::INIT,
            pidns_child: crate::ns::NsRef::INIT,
            netns: crate::ns::NsRef::INIT,
            ipcns: crate::ns::NsRef::INIT,
            mntns: crate::ns::NsRef::INIT,
            utsns: crate::ns::NsRef::INIT,
            cgns: crate::ns::NsRef::INIT,
            cgroup: 0,
            cgroup_since: 0,
            egid: 0,
            suid: 0,
            sgid: 0,
            fsuid: 0,
            fsgid: 0,
            dumpable: true,
            ngroups: 0,
            groups: [0; NGROUPS_MAX],
            no_new_privs: false,
            child_subreaper: false,
            oom_score_adj: 0,
            persona: 0,
            audit: crate::audit::NONE,
            rlimits: RLIMIT_DEFAULTS,
            signal_pending: 0,
            signal_mask: 0,
            shared_signal_pending: 0,
            signal_actions: [DEFAULT_SIGACTION; 64],
            signal_info: [SigInfo::NONE; 64],
            clear_child_tid: 0,
            robust_list: 0,
            rseq: crate::rseq::RseqReg::NONE,
            heap_start: 0,
            heap_end: 0,
            cwd: None,  // "/"
            root: None, // not chrooted
            fs_at: (0, 0),
            exec_open: 0,
            exec_open_key: 0,
            umask: 0o022,
            altstack_sp: 0,
            altstack_size: 0,
            altstack_flags: 2, // SS_DISABLE
            wait_reported: false,
            zombie_marked: false,
            vfork_pending: false,
            mm_borrowed: false,
            stop_pending: false,
            frozen: false,
            stop_signal: 0,
            end_comm: None,
            stop_reported: false,
            cont_pending: false,
            group_exit_owner: 0,
            group_dying: 0,
            group_exit_code: 0,
            group_killed: false,
            mm_released: false,
            notice_deferred: false,
            deferred_notice: None,
            delayed_leader: false,
            forced_exit: 0,
            exiting: false,
            leaving: false,
            io_worker: false,
            kthread: false,
            sig_hint: core::sync::atomic::AtomicU32::new(1),
            vcpu_mode: core::sync::atomic::AtomicU8::new(VCPU_OUTSIDE),
            seccomp: crate::seccomp::SeccompSlot::new(),
            landlock: None,
            ptrace: None, tracer_used: false, dead_tracees: Default::default(), exec_guard: false, ptracer: 0,
            listen: crate::PollListen::OFF,
            ep_cache: None,
            kept: None,
            exec_text: [None, None],
            exec_image: crate::ExecImage::NONE,
            exec_kept: [None, None],
            borrowed_cred: None,
            slot: crate::slot::NO_SLOT,
            magic: crate::slot::TASK_MAGIC,
        };

        let success_msg = b"Task::new_userspace: userspace task created successfully\r\n";
        for &b in success_msg { unsafe { arch_serial_putc(b); } }

        alloc::boxed::Box::new(task)
    }

    /// Create a minimal test task using unsafe initialization to avoid stack issues.
    /// This proves the scheduler core functionality works.
    pub fn new_minimal_test(pid: Pid, entry: usize, stack_base: usize, stack_size: usize) -> Self {
        extern "C" { fn arch_serial_putc(b: u8); }
        let msg1 = b"Task::new_minimal_test: using unsafe init\r\n";
        for &b in msg1 { unsafe { arch_serial_putc(b); } }

        // Debug: print new Task struct size
        let task_size = core::mem::size_of::<Task>();
        let msg_debug = b"Task size now: ";
        for &b in msg_debug { unsafe { arch_serial_putc(b); } }
        let n = task_size;
        for i in (0..8).rev() {
            let digit = ((n >> (i * 4)) & 0xF) as u8;
            let c = if digit < 10 { b'0' + digit } else { b'a' + digit - 10 };
            unsafe { arch_serial_putc(c); }
        }
        let msg_end = b"\r\n";
        for &b in msg_end { unsafe { arch_serial_putc(b); } }

        let _stack_top = stack_base + stack_size;

        // Use the buddy allocator approach since it was working correctly
        // when the memory regions were fixed
        unsafe {
            let task_size = core::mem::size_of::<Task>();
            let page_size = mm::buddy::PAGE_SIZE;

            let order = {
                let mut o = 0;
                let mut size = page_size;
                while size < task_size {
                    size *= 2;
                    o += 1;
                }
                o
            };

            // Through the HHDM. This used to cast the physical address itself
            // to a pointer, which worked only because Limine identity-maps the
            // first 4 GiB on x86-64 â a frame above that (any guest over 2.75
            // GiB has RAM at physical 4 GiB) faulted the moment the low RAM
            // was gone.
            let phys = match mm::buddy::alloc(order) {
                Some(addr) => addr,
                None => panic!("Failed to allocate Task struct"),
            };
            let ptr = mm::phys_to_virt(phys) as *mut Task;

            // Zero the memory
            core::ptr::write_bytes(ptr as *mut u8, 0, task_size);

            // Initialize in-place
            Self::new_kernel_inplace(ptr, pid, entry, stack_base, stack_size, 0);

            // Copy to stack and free buddy allocation to return a proper Task
            let task_ref = &*ptr;
            let task = core::ptr::read(task_ref);
            mm::buddy::free(phys, order);

            task
        }
    }
}
