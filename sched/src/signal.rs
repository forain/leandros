//! Signal delivery and user-space signal-frame management.
//!
//! # Delivery flow (AArch64)
//!
//! 1. `check_and_deliver_signals(frame_ptr)` is called from the exception
//!    handler after every `syscall_dispatch` return, before `eret`.
//!
//! 2. For each pending, unmasked signal the delivery engine:
//!    a. Checks the per-task `signal_actions` table.
//!    b. SIG_DFL → terminate or ignore (depending on the signal).
//!    c. SIG_IGN → skip.
//!    d. User handler → build an `rt_sigframe` on the user stack, redirect
//!       ELR_EL1 to the handler, set x0/x1/x2/x30 per AArch64 signal ABI.
//!
//! 3. The signal handler executes in user space and eventually calls the
//!    restorer (`sa_restorer`), which issues `svc #0` with syscall number 139
//!    (`rt_sigreturn`).
//!
//! 4. `restore_signal_frame(frame_ptr)` reads back the saved registers from
//!    the `rt_sigframe` on the user stack and restores the pre-signal context.
//!
//! # x86-64
//!
//! The x86-64 SYSCALL entry builds a full `UserFrame` on the kernel stack
//! and passes it through to `syscall_dispatch` exactly like AArch64. The
//! frame layout mirrors the Linux/glibc `rt_sigframe` (`pretcode` + SysV
//! `ucontext`/`mcontext`), matching the struct layouts in musl's
//! `src/header/signal/linux.rs` so a signal handler reading `ucontext_t`
//! fields sees what it expects.


use core::sync::atomic::{AtomicU64, Ordering};

// ── SA_* flag bits (Linux values, same on AArch64 and x86-64) ────────────────
// SA_RESTORER only gates x86-64 frame construction; aarch64 always uses the
// kernel trampoline, so the const is unreferenced there.
#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
const SA_RESTORER:  u32 = 0x04000000;
const SA_NODEFER:   u32 = 0x40000000;
const SA_RESETHAND: u32 = 0x80000000;
const SA_RESTART:   u32 = 0x10000000;
const SA_ONSTACK:   u32 = 0x08000000;

// ── sigaltstack() ss_flags bits (Linux values; musl's
// `header::signal::linux` is the source of truth, not generic Linux docs —
// it previously diverged here: an earlier draft of this stub used 4). ──────
const SS_ONSTACK:  u32 = 1;
const SS_DISABLE:  u32 = 2;
const MINSIGSTKSZ: usize = 2048;

/// User VA of the kernel-provided sigreturn trampoline page, mapped by
/// sys_execve into every exec'd address space (fork/threads inherit it).
///
/// Linux aarch64 has no SA_RESTORER convention — libcs (musl in particular)
/// install handlers *without* a restorer and rely on the kernel pointing the
/// handler's return address at a vDSO `rt_sigreturn` trampoline. musl
/// happens to always pass SA_RESTORER, which is why this gap stayed hidden
/// until the first musl binary (brush) took a signal: its handler returned
/// through LR = 0 and the process died at PC 0.
pub const SIGRET_TRAMPOLINE_VA: usize = 0x0000_7fff_ff00_0000;

// Signals whose SIG_DFL action is "ignore" (bit N = signal N+1 is default-ignore).
//   SIGCHLD = 17  (bit 16)
//   SIGCONT = 18  (bit 17) — its default action is "resume if stopped", which
//                 `deliver_signal*` performs at send time; by the time the
//                 signal itself is dequeued there is nothing left to do.
//   SIGURG  = 23  (bit 22)
//   SIGWINCH = 28 (bit 27)
pub(crate) const SIGDFL_IGNORE: u64 = (1u64 << 16) | (1u64 << 17) | (1u64 << 22) | (1u64 << 27);

/// Signals whose SIG_DFL action is "stop the process": SIGSTOP 19, SIGTSTP 20,
/// SIGTTIN 21, SIGTTOU 22 (bits 18..=21).
pub(crate) const SIGDFL_STOP: u64 = (1u64 << 18) | (1u64 << 19) | (1u64 << 20) | (1u64 << 21);

/// True when `sig` (1..=64) with SIG_DFL terminates the process.
pub(crate) fn default_terminates(sig: u32) -> bool {
    if sig == 0 || sig > 64 { return false; }
    let bit = 1u64 << (sig - 1);
    bit & (SIGDFL_IGNORE | SIGDFL_STOP) == 0
}

/// Linux `SIG_KERNEL_COREDUMP_MASK`: QUIT ILL TRAP ABRT BUS FPE SEGV XCPU XFSZ SYS.
pub(crate) const SIG_COREDUMP: u64 = 1 << 2 | 1 << 3 | 1 << 4 | 1 << 5 | 1 << 6 | 1 << 7 | 1 << 10 | 1 << 23 | 1 << 24 | 1 << 30;

// Signal numbers used for default-terminate calculation.
const SIGBUS:  u32 = 7;
const SIGSEGV: u32 = 11;
const SIGCHLD: u32 = 17;

pub(crate) const SIGKILL: u32 = 9;
pub(crate) const SIGCONT: u32 = 18;
pub(crate) const SIGSTOP: u32 = 19;

/// `sa_flags` bit on the parent's SIGCHLD action: do not send SIGCHLD when a
/// child stops or continues (Linux value).
const SA_NOCLDSTOP: u32 = 0x0000_0001;

/// The two signals POSIX makes undeniable: they can never be blocked, caught,
/// or ignored.
///
/// Enforcing this is not pedantry. `sigprocmask` used to apply the caller's set
/// verbatim, and musl (and Rust's `std`) block the *entire* signal set around
/// `fork`/`posix_spawn` — so a process could, and routinely did, end up with
/// SIGKILL masked on every thread. `deliver_signal_process` then found no
/// eligible thread, parked the bit on the leader's `shared_signal_pending`, and
/// returned success. `kill -9` reported that it had worked while the target
/// went on running.
pub(crate) const UNBLOCKABLE: u64 = (1u64 << (SIGKILL - 1)) | (1u64 << (SIGSTOP - 1));

/// True when the calling task has a pending, unmasked signal that would
/// actually be *delivered* (a user handler runs, or the default action
/// terminates) rather than discarded (SIG_IGN, or SIG_DFL for a
/// default-ignore signal like SIGCHLD).
///
/// Blocking syscalls use this as their EINTR condition: POSIX requires that
/// ignored signals do NOT interrupt a blocked syscall, so a bare
/// `pending & !mask` test would make every child exit spuriously EINTR a
/// parent that never installed a SIGCHLD handler.
pub fn has_deliverable_signal() -> bool {
    let pid = super::current_pid();
    if pid == 0 { return false; }
    // Lane sigfast: a clear hint proves there is no pending unmasked signal
    // at all (see "Signal fast path" below), so nothing can be deliverable.
    if super::current_sig_quiet() {
        sigfast_note(SF_INTR_FAST);
        return false;
    }
    sigfast_note(SF_INTR_SLOW);
    let rq = super::RUN_QUEUE.lock();
    if !sig_work_locked(&rq, pid) {
        // Nothing at all: clear the hint for this thread's next checks — an
        // epoll_wait that never returns to user space (busd) would otherwise
        // keep taking this lock on every re-probe after one masked arrival.
        if let Some(t) = rq.find_pid(pid) { t.sig_hint.store(0, Ordering::Relaxed); }
        return false;
    }
    has_deliverable_signal_locked(&rq, pid)
}

/// The calling thread must leave the kernel soon although no signal may be
/// posted to it: its group is being stopped, or another thread is ending the
/// process. `signal_pending()` is true for both on Linux. A long syscall that
/// holds a `ksync::must_finish_begin` section polls this, since a group kill
/// or stop waits for it.
pub fn stop_or_exit_pending() -> bool {
    let pid = super::current_pid();
    if pid == 0 || super::current_sig_quiet() { return false; }
    let rq = super::RUN_QUEUE.lock();
    let Some(t) = rq.find_pid(pid) else { return false };
    if super::killunwind::past_signals(t) { return false; }
    t.stop_pending || rq.find_pid(t.tgid).map_or(false, |l| l.group_exit_owner != 0 && l.group_exit_owner != pid)
}

// ── Signal fast path (lane sigfast) ──────────────────────────────────────────
//
// The laptop desktop took RUN_QUEUE ~150 k times a second just to learn that
// a thread had no signal to handle: twice on every syscall return (the
// process-level claim and the delivery loop) and once per `interrupted()`.
// `Task::sig_hint` answers that question without the lock.
//
// Predicate `sig_work_locked(T)` — exactly what makes the return-to-user
// check (`deliver_pending_signals`) do anything, and a superset of
// `has_deliverable_signal_locked`:
//   T.stop_pending || T.saved_sigmask.is_some()
//   || T.signal_pending & !T.signal_mask != 0
//   || leader.shared_signal_pending & !T.signal_mask != 0
//   || leader.group_exit_owner not in {0, T.pid}   (all of it `group_exiting_locked`)
//   || leader.group_dying != 0   (every thread, the owner too: `killunwind`)
//   || T is traced and has to trap, or on aarch64 to be single-stepped
// Dispositions are deliberately not part of it (a pending SIG_IGN'd signal
// still has to be dequeued), so `sigaction` needs no hint update.
//
// Invariant, at every RUN_QUEUE release: predicate(T) => T.sig_hint != 0.
//  * Every write that can turn the predicate true runs under RUN_QUEUE and
//    stores the hint (`Task::sig_kick`, Release) in the same hold: posting a
//    signal (thread- or process-directed, IRQ try-lock variants, faults),
//    parking one on the leader (kicks the whole group), any signal-mask
//    store (sigprocmask, rt_sigreturn, `replace_signal_mask`, the sigsuspend
//    restore), stashing a sigsuspend/ppoll/pselect mask, a stop request
//    (`do_signal_stop`, `take_over_leader`), a group-exit claim (kicks the
//    whole group), the pid exchange of a non-leader exec. New tasks start at
//    1. Writes that can only make it false (dequeue, SIGCONT's withdrawals,
//    `accept_pending_signal`) need nothing.
//  * The hint is cleared only under RUN_QUEUE, in a hold that has just
//    evaluated the whole predicate false (here and at the end of
//    `deliver_pending_signals`). A writer cannot interleave with that hold,
//    so a later write re-sets it.
// So a reader that sees 0 sees a state no older than its last
// synchronisation with the writer: any signal ordered before the check
// (the sender's RUN_QUEUE release before our dispatch's acquire, a pipe or
// futex hand-off, program order for a self-signal) is visible, exactly as
// with the lock; one racing the check is caught at the next check, as
// before. Parking primitives that must not sleep through a signal still test
// `has_deliverable_signal_locked` inside the hold that parks (futex), and a
// post makes a Blocked target Ready under the lock — unchanged.
//
// Safety net: one in `SF_VERIFY_EVERY` fast syscall returns re-checks under
// the lock; a predicate found true while the hint reads 0 under that hold
// would be a missing writer kick — counted (`/proc/rqhold`'s `# sigfast`
// line, `miss`), logged once, healed.

/// Whole-predicate check (see above). Under RUN_QUEUE.
pub(crate) fn sig_work_locked(rq: &super::runqueue::RunQueue, pid: super::task::Pid) -> bool {
    let t = match rq.find_pid(pid) { Some(t) => t, None => return false };
    if t.stop_pending || t.saved_sigmask.is_some() || super::ptrace::trap_due(t) || super::ptrace::arm_due(t) { return true; }
    let blocked = t.blocked_signals();
    if t.signal_pending & !blocked != 0 { return true; }
    match rq.find_pid(t.tgid) {
        Some(l) => {
            (l.shared_signal_pending & !blocked) != 0
                || (l.group_exit_owner != 0 && l.group_exit_owner != pid)
                // The process ends as a whole: its owner too, which need not be the thread that has the signal.
                || l.group_dying != 0
        }
        None => false,
    }
}

const SF_RET_FAST: usize = 0;
const SF_RET_SLOW: usize = 1;
const SF_INTR_FAST: usize = 2;
const SF_INTR_SLOW: usize = 3;
const SF_VERIFY_EVERY: u64 = 1024;

#[repr(align(64))]
struct SigFastCpu([AtomicU64; 4]);
static SIGFAST: [SigFastCpu; super::MAX_CPUS] =
    [const { SigFastCpu([const { AtomicU64::new(0) }; 4]) }; super::MAX_CPUS];
static SIGFAST_MISS: AtomicU64 = AtomicU64::new(0);

/// Count one fast/slow outcome on this CPU; returns the new count.
#[inline]
fn sigfast_note(k: usize) -> u64 {
    let cpu = unsafe { super::cpu_id() }.min(super::MAX_CPUS - 1);
    let c = &SIGFAST[cpu].0[k];
    let n = c.load(Ordering::Relaxed) + 1;
    c.store(n, Ordering::Relaxed); // per-CPU, IRQs masked: no RMW needed
    n
}

/// `(ret_fast, ret_slow, intr_fast, intr_slow, miss)` summed over CPUs:
/// syscall returns and `has_deliverable_signal` calls that skipped / took
/// RUN_QUEUE, and verified hint misses (must stay 0).
pub fn sigfast_stats() -> (u64, u64, u64, u64, u64) {
    let mut v = [0u64; 4];
    for c in SIGFAST.iter() {
        for k in 0..4 { v[k] += c.0[k].load(Ordering::Relaxed); }
    }
    (v[0], v[1], v[2], v[3], SIGFAST_MISS.load(Ordering::Relaxed))
}

/// The sampled safety-net check: under RUN_QUEUE, is there signal work while
/// the hint says none? Heals the hint; true = proceed with the slow path.
#[cold]
fn sigfast_verify(pid: super::task::Pid) -> bool {
    let rq = super::RUN_QUEUE.lock();
    if !sig_work_locked(&rq, pid) { return false; }
    let t = match rq.find_pid(pid) { Some(t) => t, None => return false };
    if t.sig_hint.load(Ordering::Relaxed) == 0 {
        t.sig_kick();
        if SIGFAST_MISS.fetch_add(1, Ordering::Relaxed) == 0 {
            SIGFAST_MISS_PID.store(pid, Ordering::Relaxed);
        }
    }
    true
}

/// First pid a verified miss was seen on (0 = none).
pub static SIGFAST_MISS_PID: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Same predicate as [`has_deliverable_signal`], but evaluated against a
/// run-queue borrow the caller already holds.
///
/// Splitting the test and the act-on-it into two separate acquisitions of
/// `RUN_QUEUE` is not good enough for a caller that *parks* on the answer:
/// `deliver_signal` sets `signal_pending` under this same lock and only
/// performs a `Blocked → Ready` wake, so a signal landing in the gap does
/// nothing (the task is still `Running`) and is then stranded on a task that
/// has just gone to sleep. `futex::futex_wait` therefore tests this inside
/// the very critical section that marks the task `Blocked`.
pub(crate) fn has_deliverable_signal_locked(
    rq: &super::runqueue::RunQueue,
    pid: super::task::Pid,
) -> bool {
    let t = match rq.find_pid(pid) { Some(t) => t, None => return false };
    if super::killunwind::past_signals(t) { return false; }
    if super::killunwind::ever_on() && rq.group_dying(t.tgid) {
        if rq.find_pid(t.tgid).is_some_and(|l| super::coredump::is_dumper(l, t.pid)) { return super::coredump::interrupted(&rq, t.tgid); }
        super::killunwind::note_looked(t);
        return true;
    }
    // Another thread is ending the process (or runs execve) and waits for this one to leave the kernel: Linux's
    // zap_other_threads sends each thread a SIGKILL. Without it a FUSE read that holds the position lock of a shared
    // file waited on for a daemon that never answers, and the process could not die.
    if super::group_exiting_locked(rq, pid) { return true; }
    // Include signals parked at the *process* level by `deliver_signal_process`
    // (its "every thread masked it" path stores them on the leader's
    // `shared_signal_pending`). This thread may be the one that has the signal
    // unmasked, in which case `check_and_deliver_signals` claims it on the next
    // return to user space — so it is genuinely deliverable and must not be
    // slept through.
    let shared = rq.find_pid(t.tgid).map(|l| l.shared_signal_pending).unwrap_or(0);
    let mut unmasked = (t.signal_pending | shared) & !t.blocked_signals();
    // A tracer sees every signal before its action is looked at, and stops of its own.
    if super::ptrace::linked(t) { return unmasked != 0 || super::ptrace::trap_due(t); }
    if unmasked == 0 { return false; }
    let leader = rq.find_pid(t.tgid);
    while unmasked != 0 {
        let bit = unmasked.trailing_zeros();
        let action = leader
            .map(|l| l.signal_actions[bit as usize])
            .unwrap_or(crate::task::DEFAULT_SIGACTION);
        match action.handler {
            0 => {
                if SIGDFL_IGNORE & (1u64 << bit) == 0 { return true; } // terminates
            }
            1 => {} // SIG_IGN — discarded, keep scanning
            _ => return true, // user handler
        }
        unmasked &= !(1u64 << bit);
    }
    false
}

/// True when the frame's user RIP is canonical (lower half). `iretq`/`sysretq`
/// to a non-canonical RIP raise #GP in ring 0 (Intel): the kernel would hang.
#[cfg(target_arch = "x86_64")]
pub fn user_rip_ok(frame_ptr: usize) -> bool {
    if frame_ptr == 0 { return true; }
    let f = unsafe { &*(frame_ptr as *const crate::context::UserFrame) };
    f.rip < (1u64 << 47)
}

/// Linux `force_sig(SIGSEGV)` for a non-canonical return RIP: queue SIGSEGV
/// (si_addr = the bad RIP) and deliver it; if it is fatal, or the handler
/// address itself is non-canonical, kill the group.
#[cfg(target_arch = "x86_64")]
pub fn force_noncanonical_sigsegv(frame_ptr: usize) {
    const SIGSEGV: u32 = 11;
    let bad = unsafe { (*(frame_ptr as *const crate::context::UserFrame)).rip };
    if !fault_signal(SIGSEGV, crate::task::SEGV_MAPERR, bad as usize) {
        super::exit_group_signal(SIGSEGV);
    }
    deliver_pending_signals(frame_ptr, &mut None);
    if !user_rip_ok(frame_ptr) { super::exit_group_signal(SIGSEGV); }
}

/// Called by `fork_ret_to_user`, the first return of a new task (a child copies its parent's frame) and of a new image:
/// what is due on any return to user mode is due here too (rseq's CPU number, signals, a trace stop, a switch).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn user_rip_fixup(frame_ptr: usize) {
    check_and_deliver_signals(frame_ptr);
    if !user_rip_ok(frame_ptr) { force_noncanonical_sigsegv(frame_ptr); }
}

/// Check for pending signals on the currently-running task and deliver the
/// first pending, unmasked signal.
///
/// Must be called at every return-to-user-space path with a valid `frame_ptr`.
/// `frame_ptr` is 0 only for trap paths that don't save a full `UserFrame`
/// (none currently call this function with 0; both architectures' EL0/
/// SYSCALL return paths pass the real frame).
///
/// `frame_ptr` — kernel virtual address of the `UserFrame` on the kernel stack,
/// which was saved by the trap entry stub (AArch64 EL0 exception handler or
/// x86-64 `syscall_entry`).
#[no_mangle]
pub extern "C" fn check_and_deliver_signals(frame_ptr: usize) {
    if nothing_due(frame_ptr) { return; }
    super::lockdep::syscall_exit();
    // A restartable syscall interrupted by a signal returned EINTR and left
    // its (nr, a0) here. Linux's -ERESTARTSYS rule: re-execute it when the
    // handler has SA_RESTART or when no handler runs at all (the signal was
    // claimed elsewhere, or a stop/continue); otherwise EINTR stands.
    let mut restart = take_syscall_restart();
    // RLIMIT_CPU (one relaxed load unless some process set one).
    super::cpu_rlimit_check();
    // rseq(2): refresh cpu_id / abort an interrupted critical section if this
    // thread was off the CPU. One relaxed load unless it was (see rseq.rs).
    // First, so a SIGSEGV it raises is delivered by the loop just below.
    // A cgroup that has used up its cpu.max stops the thread before that: it
    // may go on on another CPU.
    if super::rseq::resume_pending() {
        // A real-time task this thread woke on its own CPU runs before it, and a tick put off in the
        // kernel (a spinlock was held) switches now.
        if super::rseq::take_resched() { super::preempt_try(); }
        super::cgcpu::throttle_resume();
        super::rseq::notify_resume(frame_ptr);
    }
    // CPU-time timers come due only while this group runs: fire them here,
    // ahead of the delivery loop that will hand their signal over.
    super::cpu_timer_check();
    deliver_pending_signals(frame_ptr, &mut restart);
    if let Some(r) = restart { rewind_syscall(frame_ptr, r); }
    loop {
        // x86-64: a non-canonical user RIP (forged sigcontext, a handler or
        // rseq abort address) must never reach iretq/sysretq: it #GPs in
        // ring 0. The last step, after everything that can change the frame.
        #[cfg(target_arch = "x86_64")]
        if !user_rip_ok(frame_ptr) { force_noncanonical_sigsegv(frame_ptr); }
        // The delivery loop can park a stopped thread and resume it on another
        // CPU; the dispatch re-armed the flag, so honour it before user space.
        if !super::rseq::resume_pending() { break; }
        if super::rseq::take_resched() { super::preempt_try(); }
        super::cgcpu::throttle_resume();
        super::rseq::notify_resume(frame_ptr);
        deliver_pending_signals(frame_ptr, &mut None);
    }
}

/// The usual way back to user space: every check of [`check_and_deliver_signals`] in one place, with one look at the CPU number
/// and only loads. Interrupts are masked. `false`: something is or may be due, or it is the turn of the sampled check under
/// the lock; the full path then finds out what (and does the counting for this return).
#[inline(always)]
fn nothing_due(frame_ptr: usize) -> bool {
    use core::sync::atomic::Ordering::Relaxed;
    let cpu = unsafe { super::cpu_id() };
    if frame_ptr == 0 || cpu >= super::MAX_CPUS { return false; }
    if super::lockdep::on() || super::CPU_RLIMIT_SET.load(Relaxed) || super::cpu_timers_armed() { return false; }
    if super::rseq::resume_pending_on(cpu) || super::percpu::sync_kick_owed(cpu) || !super::sig_quiet_on(cpu) { return false; }
    if super::current_slot_idx_irqoff().map_or(true, |i| RESTART_NR[i].load(Relaxed) != 0) { return false; }
    #[cfg(target_arch = "x86_64")]
    if !user_rip_ok(frame_ptr) { return false; }
    let c = &SIGFAST[cpu].0[SF_RET_FAST];
    let n = c.load(Relaxed) + 1;
    if n % SF_VERIFY_EVERY == 0 { return false; }
    c.store(n, Relaxed);
    true
}

// ── Syscall restart (SA_RESTART) ─────────────────────────────────────────────

/// Per-TASK `(nr + 1, a0)` of the syscall that just returned -ERESTARTSYS,
/// indexed by the task's run-queue slot (lane scwork, irqsys review M4): set by
/// the dispatcher, consumed by the `check_and_deliver_signals` call that
/// follows for the same task. Per task rather than per CPU so that a
/// reschedule (and migration) between the two cannot hand the record to
/// another task or lose it.
static RESTART_NR: mm::tasktab::TaskArray<core::sync::atomic::AtomicU64, {mm::tasktab::idx::RESTART_NR}, {super::runqueue::MAX_TASKS}> = mm::tasktab::TaskArray::new();
static RESTART_A0: mm::tasktab::TaskArray<core::sync::atomic::AtomicU64, {mm::tasktab::idx::RESTART_A0}, {super::runqueue::MAX_TASKS}> = mm::tasktab::TaskArray::new();
pub(crate) fn tasktab_register() { RESTART_NR.register(); RESTART_A0.register(); }

/// A new task in slot `i` starts with no pending restart.
pub(crate) fn clear_restart(i: usize) {
    RESTART_NR[i].store(0, core::sync::atomic::Ordering::Relaxed);
}

/// Record that the syscall being returned from on this CPU may be restarted
/// (the dispatcher reports EINTR to the frame; see
/// [`check_and_deliver_signals`]).
pub fn note_syscall_restart(nr: usize, a0: usize, sa_restart_ok: bool) {
    use core::sync::atomic::Ordering::Relaxed;
    let Some(i) = super::current_slot_idx() else { return };
    RESTART_A0[i].store(a0 as u64, Relaxed);
    let nohand = if sa_restart_ok { 0 } else { RESTART_NOHAND };
    RESTART_NR[i].store((nr as u64 + 1) | nohand, Relaxed);
}

/// Set in the `RESTART_NR` record for -ERESTARTNOHAND: restart only if no
/// handler runs, whatever SA_RESTART says. Kept in the (restart-number) tuple
/// as bit 63 of `nr`, stripped again before the rewind.
pub(crate) const RESTART_NOHAND: u64 = 1 << 63;

fn take_syscall_restart() -> Option<(u64, u64)> {
    use core::sync::atomic::Ordering::Relaxed;
    let i = super::current_slot_idx()?;
    // Only the task itself uses its entry while it runs: no locked instruction on the way out of every system call.
    let nr = RESTART_NR[i].load(Relaxed);
    if nr == 0 { return None; }
    RESTART_NR[i].store(0, Relaxed);
    Some(((nr & !RESTART_NOHAND) - 1 | (nr & RESTART_NOHAND), RESTART_A0[i].load(Relaxed)))
}

/// Point the user frame back at the syscall instruction with its original
/// number/first argument, so returning to user space re-executes it.
fn rewind_syscall(frame_ptr: usize, (nr, a0): (u64, u64)) {
    if frame_ptr == 0 { return; }
    let nr = nr & !RESTART_NOHAND;
    let f = unsafe { &mut *(frame_ptr as *mut crate::context::UserFrame) };
    #[cfg(target_arch = "x86_64")]
    { let _ = a0; f.rax = nr; f.rip -= 2; f.rcx = f.rip; } // `syscall` is 0F 05
    // x8 is rewritten too: it is the same number for a plain restart, and
    // `restart_syscall` for -ERESTART_RESTARTBLOCK (Linux does the same).
    #[cfg(target_arch = "aarch64")]
    { f.x[8] = nr; f.x[0] = a0; f.elr_el1 -= 4; }           // `svc #0`
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    { let _ = (f, nr, a0); }
}

/// Park the calling thread until its group's kill loop reaps it (see
/// `deliver_pending_signals`). Woken by every broadcast (signals) and once a
/// second; it just parks again.
pub(crate) fn park_for_group_exit() -> ! {
    // Nothing on this stack is in use any more: the killer need not wait (`killunwind`).
    super::note_syscall_exit(0);
    if super::killunwind::on() { super::wake_poll_key(super::poll_key(super::poll_class::GROUP_EXIT, super::current_tgid())); }
    loop {
        // The process was killed while this thread waited for an `execve` to take it.
        if super::RUN_QUEUE.lock().group_dying(super::current_tgid()) {
            super::exit(0);
        }
        let deadline = super::monotonic_ns().saturating_add(1_000_000_000);
        super::block_on_poll_prepare_masked(deadline, super::POLL_MASK_TIMED_ONLY);
        super::block_on_poll_commit();
    }
}

/// The caller comes out of a trace stop. If its process ended meanwhile it does not go back to user mode, as at the head of
/// [`deliver_pending_signals`].
fn leave_if_dying(frame_ptr: usize, pid: super::task::Pid) {
    let (dying, owner) = {
        let rq = super::RUN_QUEUE.lock();
        let Some(tgid) = rq.find_pid(pid).map(|t| t.tgid) else { return };
        (rq.group_dying(tgid), rq.find_pid(tgid).map_or(0, |l| l.group_exit_owner))
    };
    if dying {
        super::ptrace::dying_event(frame_ptr);
        super::exit(0);
    }
    if owner != 0 && owner != pid { park_for_group_exit(); }
}

fn deliver_pending_signals(frame_ptr: usize, restart: &mut Option<(u64, u64)>) {
    while deliver_round(frame_ptr, restart) {}
}

/// One round of it. `true`: look again, the shared signals of the process included.
fn deliver_round(frame_ptr: usize, restart: &mut Option<(u64, u64)>) -> bool {
    // Lane percpu sync wake: a wake this syscall deferred is paid on the way
    // out to user space (the task did not block, so this CPU stays busy).
    super::percpu::flush_sync_kick_syscall();
    if frame_ptr == 0 { return false; }

    let pid = super::current_pid();
    if pid == 0 { return false; } // kernel idle task has no signals

    // Lane sigfast: the common case — nothing pending, no stop, no parked
    // mask, no group exit — decided from the hint alone (see "Signal fast
    // path"), with a sampled locked re-check as a safety net.
    if super::current_sig_quiet() {
        let n = sigfast_note(SF_RET_FAST);
        if n % SF_VERIFY_EVERY != 0 || !sigfast_verify(pid) { return false; }
    } else {
        sigfast_note(SF_RET_SLOW);
    }

    // Claim any process-level pending signals (parked by deliver_signal_process
    // when every thread masked them) that THIS thread now has unmasked, moving
    // them into our own pending set so the delivery loop below handles them.
    // This is how a process-directed SIGCHLD parked during a fork's
    // all-signals-block window reaches the reactor thread once it re-unblocks.
    {
        let mut rq = super::RUN_QUEUE.lock();
        let (tgid, mask) = match rq.find_pid(pid) { Some(t) => (t.tgid, t.blocked_signals()), None => return false };
        // Lane loginhang: another thread is tearing this group down (exit_group
        // or a non-leader exec) and deferred this one while it was inside the
        // kernel holding a sleeping lock (`GroupKillStep::Deferred`). It has
        // left that code now: park for good, off-CPU, so the owner's next
        // round reaps it (or takes over its pid). Never return to user space.
        let owner = rq.find_pid(tgid).map(|l| l.group_exit_owner).unwrap_or(0);
        if rq.group_dying(tgid) {
            // Every thread ends by itself (`killunwind`), with the code and the signal of the group.
            drop(rq);
            super::ptrace::dying_event(frame_ptr);
            super::exit(0);
        }
        if owner != 0 && owner != pid {
            drop(rq);
            park_for_group_exit();
        }
        let claimable = rq.find_pid(tgid).map(|l| l.shared_signal_pending & !mask).unwrap_or(0);
        if claimable != 0 {
            // The `SigInfo` payload has to travel with the bit, one slot at a
            // time, and ONLY for the bits actually being claimed.
            //
            // This is the single place where getting it wrong would be worse
            // than shipping nothing: `claimable` is a *subset* of the leader's
            // parked signals (the ones this thread has unmasked), so a
            // whole-array copy would also overwrite the claiming thread's own
            // payloads for signals it never claimed — a SIGCHLD delivered
            // carrying, say, a SIGUSR1's `SI_USER`/`si_pid`. The loop below
            // therefore walks the set bits of `claimable` and touches exactly
            // those indices.
            //
            // Per-slot it keeps the same first-writer-wins rule the producers
            // use: if this thread already had that signal pending, the parked
            // process-level instance is a duplicate of an already-pending
            // standard signal, so its payload is discarded with it.
            let mut c = claimable;
            let mut keep = 0u64; // RT bits with more process-level instances queued
            while c != 0 {
                let b = c.trailing_zeros() as usize;
                c &= !(1u64 << b);
                if super::rtq::is_rt(b as u32 + 1) {
                    // One queued process-level instance moves to this thread
                    // (see `rtq`); the rest stay claimable by any thread.
                    let sig = b as u32 + 1;
                    let info = super::rt_take_shared(&mut rq, tgid, sig);
                    if rq.find_pid(tgid).map_or(false, |l| l.shared_signal_pending & (1u64 << b) != 0) {
                        keep |= 1u64 << b;
                    }
                    super::rt_give_private(&mut rq, pid, sig, info);
                    continue;
                }
                let parked = rq.find_pid(tgid)
                    .map(|l| l.signal_info[b])
                    .unwrap_or(crate::task::SigInfo::NONE);
                if let Some(ti) = rq.find_pid_idx(pid) {
                    if let Some(t) = rq.get_mut(ti) {
                        if t.signal_pending & (1u64 << b) == 0 {
                            t.signal_info[b] = parked;
                        }
                        t.signal_pending |= 1u64 << b;
                        t.sig_kick();
                    }
                }
            }
            if let Some(li) = rq.find_pid_idx(tgid) {
                if let Some(l) = rq.get_mut(li) { l.shared_signal_pending &= !(claimable & !keep); }
            }
        }
    }

    // One `RUN_QUEUE` acquisition per iteration decides between three
    // outcomes: nothing to do (return), park this thread because a sibling
    // stopped the group, or deliver one signal.
    enum Step {
        Park,
        Trap,
        Deliver(u32, crate::task::SigAction, u64, crate::task::SigInfo),
    }

    loop {
        // Sample the pending+mask state under the queue lock, then release it
        // before any further work (signal frame writing might block elsewhere).
        let step = {
            let mut rq = super::RUN_QUEUE.lock();
            let idx = match rq.find_pid_idx(pid) { Some(i) => i, None => return false };
            let park = match rq.get(idx) {
                // A traced thread stops for its tracer instead, but the cgroup freezer holds it too.
                Some(t) => t.stop_pending && t.state != crate::task::TaskState::Zombie && (t.frozen || !super::ptrace::linked(t)),
                None => return false,
            };
            if !park && rq.get(idx).map_or(false, super::ptrace::trap_due) {
                Step::Trap
            } else if park {
                // Another thread of this group took a stop signal and asked
                // every sibling to park (see `do_signal_stop`). Honour it
                // here, on the way back to user space, rather than waiting
                // for the next preemption to route through the scheduler's
                // post-dispatch check. Same critical section as the sample,
                // so the common no-signal path still costs one lock.
                if let Some(t) = rq.get_mut(idx) {
                    t.set_state(crate::task::TaskState::Stopped);
                    clear_block_fields(t);
                }
                Step::Park
            } else {
                // A mask parked by `sigsuspend` (see `Task::saved_sigmask`) is
                // what the handler frame restores; with nothing deliverable under
                // the temporary mask it goes straight back.
                let saved = rq.get(idx).and_then(|t| t.saved_sigmask);
                let unmasked = match rq.get(idx) {
                    Some(t) => t.signal_pending & !t.blocked_signals(),
                    None => return false,
                };
                if unmasked == 0 {
                    if let Some(m) = saved {
                        // No handler ran, so the call starts again, as on
                        // Linux before it puts the mask back. The restored mask
                        // may unblock something: look again, now.
                        if let Some(t) = rq.get_mut(idx) { t.set_signal_mask(m); t.saved_sigmask = None; t.sig_kick(); }
                        drop(rq);
                        if let Some(r) = restart.take() { rewind_syscall(frame_ptr, r); }
                        return true;
                    } else if rq.get(idx).map_or(false, super::ptrace::arm_due) {
                        drop(rq);
                        super::ptrace::step_arm();
                    } else if !sig_work_locked(&rq, pid) {
                        // Nothing left, in this very hold: where a syscall
                        // return clears the hint (see "Signal fast path").
                        if let Some(t) = rq.get(idx) { t.sig_hint.store(0, Ordering::Relaxed); }
                    }
                    return false;
                }
                let step = match rq.get(idx) {
                    Some(t) => {
                        // A synchronous fault signal (SIGSEGV et al.) is delivered
                        // ahead of anything else pending: its handler must run
                        // before the faulting instruction is retried.
                        let sync = unmasked & crate::task::SYNCHRONOUS_MASK;
                        let pick = if sync != 0 { sync } else { unmasked };
                        let bit  = pick.trailing_zeros() as u32;
                        let sig  = bit + 1;
                        let mask = saved.unwrap_or(t.signal_mask);
                        // Signal disposition is shared across the thread group: read
                        // from the TGID leader so all threads see installed handlers.
                        //
                        // SIGKILL/SIGSTOP ignore that table entirely: POSIX says
                        // they can be neither caught nor ignored, so a handler
                        // registered for them (which `sys_sigaction` now rejects,
                        // but an already-installed one could predate that) must not
                        // be able to divert them.
                        let action = if UNBLOCKABLE & (1u64 << bit) != 0 {
                            crate::task::DEFAULT_SIGACTION
                        } else {
                            rq.find_pid(t.tgid)
                                .map(|leader| leader.signal_actions[bit as usize])
                                .unwrap_or(crate::task::DEFAULT_SIGACTION)
                        };
                        // Read the payload in the same critical section that picks
                        // the signal, indexed by the same `bit` — the two can never
                        // be sampled from different signals.
                        let info = t.signal_info[bit as usize];
                        Step::Deliver(sig, action, mask, info)
                    }
                    None => return false,
                };
                // `saved` is NOT consumed here: an ignored signal or a stop
                // (the `continue` paths below) runs no handler, and the saved
                // mask must still come back — through the `unmasked == 0`
                // branch above on the next pass — rather than leave the
                // temporary sigsuspend/ppoll/pselect6 mask installed for good.
                // Only a handler frame takes it over (see below).
                step
            }
        };

        let (mut sig, mut action, old_mask, mut info) = match step {
            Step::Trap => {
                super::ptrace::trap(frame_ptr, restart);
                leave_if_dying(frame_ptr, pid);
                continue;
            }
            Step::Deliver(sig, action, mask, info) => (sig, action, mask, super::finish_dequeued(info)),
            Step::Park => {
                // Resumed by SIGCONT/SIGKILL, which cleared `stop_pending`
                // before making us Ready; loop again so anything that arrived
                // while stopped is delivered on this same return to user
                // space. A stop that raced in between simply parks us again.
                super::yield_now("stopped");
                continue;
            }
        };

        // Dequeue: clear the pending bit under the lock.
        //
        // The signal mask and SA_RESETHAND are deliberately NOT touched here.
        // They belong to *running a handler*, and this loop reaches all three
        // dispositions. Applying them unconditionally left every ignored signal
        // permanently blocked: SIG_IGN and default-ignore both `continue` below
        // without ever building a sigframe, so nothing ever ran the
        // `rt_sigreturn` that restores the pre-handler mask. One ignored
        // SIGUSR2 and the process could never receive SIGUSR2 again — and the
        // common case was worse, because SIGCHLD is in `SIGDFL_IGNORE`: a
        // program that had not (yet) installed a SIGCHLD handler had SIGCHLD
        // silently added to its mask by its first child exit, so a handler
        // installed afterwards was never called and `sigprocmask` reported a
        // block the program never asked for. Linux applies the blocked set in
        // `handle_signal()`, on the caught path only, for exactly this reason.
        {
            let mut rq = super::RUN_QUEUE.lock();
            if super::rtq::is_rt(sig) {
                // The slot held the instance sampled above; the next queued
                // one (if any) takes its place and keeps the bit set.
                let _ = super::rt_take_private(&mut rq, pid, sig);
            } else if let Some(idx) = rq.find_pid_idx(pid) {
                if let Some(t) = rq.get_mut(idx) {
                    t.signal_pending &= !(1u64 << (sig - 1));
                }
            }
            // The report of a step whose tracer is gone.
            let step = sig == 5 && rq.find_pid_mut(pid).map_or(false, super::ptrace::take_step_signal);
            if step && !rq.find_pid(pid).map_or(false, super::ptrace::linked) { continue; }
            // The tracer decides first. The kill is claimed after its answer; a thread that leaves meanwhile finds that out
            // in the stop, and a sibling's SIGKILL ends it.
            if sig != SIGKILL && rq.find_pid(pid).map_or(false, super::ptrace::linked) {
                drop(rq);
                sig = super::ptrace::signal_stop(frame_ptr, sig, step, &mut info, restart);
                if sig == 0 {
                    leave_if_dying(frame_ptr, pid);
                    continue;
                }
                rq = super::RUN_QUEUE.lock();
                let bit = 1u64 << (sig - 1);
                if UNBLOCKABLE & bit == 0 && rq.find_pid(pid).map_or(0, |t| t.signal_mask) & bit != 0 {
                    // Another signal than the one that was due, and it is blocked: it waits like any other.
                    let _ = super::post_signal_thread(&mut rq, pid, sig, info);
                    continue;
                }
                // The action as it is now: the stop may have been long.
                action = if UNBLOCKABLE & bit != 0 { crate::task::DEFAULT_SIGACTION } else {
                    rq.find_pid(pid).and_then(|t| rq.find_pid(t.tgid))
                        .map_or(crate::task::DEFAULT_SIGACTION, |l| l.signal_actions[(sig - 1) as usize])
                };
            }
            // The tracer may want to look at a thread that a signal ends.
            if sig != SIGKILL && action.handler == 0 && (SIGDFL_IGNORE | SIGDFL_STOP) & (1u64 << (sig - 1)) == 0
                && rq.find_pid(pid).map_or(false, |t| super::ptrace::linked(t) && !super::pidns::is_ns_init(t))
            {
                drop(rq);
                super::ptrace::exit_event(frame_ptr, sig as u64);
                rq = super::RUN_QUEUE.lock();
            }
            // A default kill: take the group exit in this same hold (see
            // `claim_fatal_signal_locked`), so the signal is never off the
            // pending set while unclaimed.
            let b = 1u64 << (sig - 1);
            // Linux get_signal(): SIGNAL_UNKILLABLE (a pid-namespace init) with
            // SIG_DFL gets no signal but SIGKILL/SIGSTOP (sig_kernel_only); a
            // signal queued while blocked is dropped here once unblocked.
            if action.handler == 0 && !matches!(sig, 9 | 19)
                && rq.find_pid(pid).map_or(false, |t| super::pidns::is_ns_init(t))
            {
                continue;
            }
            if action.handler == 0 && (SIGDFL_IGNORE | SIGDFL_STOP) & b == 0 {
                // For the core file: a tracer may have changed it.
                if let Some(t) = rq.find_pid_mut(pid) { t.signal_info[(sig - 1) as usize] = info; }
                super::claim_fatal_signal_locked(&mut *rq, pid, sig);
            }
        }

        match action.handler {
            0 => {
                // SIG_DFL
                if SIGDFL_IGNORE & (1u64 << (sig - 1)) != 0 {
                    continue; // check next pending signal
                }
                // Default action "stop": park the whole thread group in
                // `TaskState::Stopped` until SIGCONT (or SIGKILL). Returns once
                // the group has been continued; loop again so a SIGCONT
                // handler, or anything that arrived while stopped, is
                // delivered on this same return to user space.
                if SIGDFL_STOP & (1u64 << (sig - 1)) != 0 {
                    do_signal_stop(pid, sig);
                    continue;
                }
                // Default action: terminate — the whole thread group, not just
                // this thread. A fatal signal ends a *process*; `exit` alone
                // would reap only the thread that happened to take delivery,
                // and `deliver_signal_process` prefers a blocked thread (an
                // epoll-parked tokio worker, typically) over the leader. That
                // is what made `kill -9` on a threaded process a coin flip.
                //
                // `exit_group_signal`, not `exit_group(128 + sig)`: the latter
                // reports the death as a *normal exit* with a strange code, so
                // every WIFSIGNALED/WTERMSIG consumer (brush's job control,
                // Rust's Command::status, cosmic-term's SIGCHLD reaper) misses
                // that the process was killed at all.
                super::exit_group_signal(sig);
            }
            1 => {
                // SIG_IGN — skip, check next.
                continue;
            }
            handler => {
                // A handler is going to run: now apply its blocked set (the
                // signal itself unless SA_NODEFER, and `sa_mask` always) and the
                // one-shot SA_RESETHAND. `old_mask`, sampled before any of
                // this, is what goes into the frame's `uc_sigmask` and what
                // `rt_sigreturn` puts back.
                let more;
                {
                    let mut rq = super::RUN_QUEUE.lock();
                    let tgid = rq.find_pid(pid).map(|t| t.tgid).unwrap_or(0);
                    // The frame's `uc_sigmask` (`old_mask`) now carries any
                    // saved sigsuspend/ppoll/pselect6 mask; rt_sigreturn puts
                    // it back. The handler itself runs under the temporary
                    // mask plus its own blocked set, as on Linux.
                    if let Some(t) = rq.find_pid_mut(pid) { t.saved_sigmask = None; }
                    let own = if action.get_flags() & SA_NODEFER == 0 { 1u64 << (sig - 1) } else { 0 };
                    if let Some(t) = rq.find_pid_mut(pid) { t.set_signal_mask(t.signal_mask | own | action.mask); }
                    // SA_RESETHAND: revert to SIG_DFL on the shared (TGID
                    // leader) table.
                    if action.get_flags() & SA_RESETHAND != 0 && tgid != 0 {
                        if let Some(idx) = rq.find_pid_idx(tgid) {
                            if let Some(leader) = rq.get_mut(idx) {
                                leader.signal_actions[(sig - 1) as usize].handler = 0;
                            }
                        }
                    }
                    more = sig_work_locked(&rq, pid);
                }

                // aarch64: always return through the kernel-provided
                // rt_sigreturn trampoline, ignoring any userspace
                // sa_restorer. This mirrors the Linux-aarch64 kernel, which
                // has no SA_RESTORER — the restorer field still round-trips
                // through `sigaction(oldact)`, it is just not used to build
                // the frame. Mapped by execve; a pre-exec task without the
                // page simply must not return from its handler, as before.
                #[cfg(target_arch = "aarch64")]
                let restorer = SIGRET_TRAMPOLINE_VA;
                // x86_64: honor the userspace-supplied sa_restorer when
                // SA_RESTORER is set (musl always sets it), else 0.
                #[cfg(not(target_arch = "aarch64"))]
                let restorer = if action.get_flags() & SA_RESTORER != 0 {
                    action.get_restorer()
                } else {
                    0
                };

                // Settle an interrupted restartable syscall BEFORE the frame
                // snapshots the registers: SA_RESTART re-executes it after
                // the handler returns, otherwise it reports EINTR.
                if let Some(r) = restart.take() {
                    if action.get_flags() & SA_RESTART != 0 && r.0 & RESTART_NOHAND == 0 {
                        rewind_syscall(frame_ptr, r);
                    }
                }

                // rseq(2): a handler interrupting a critical section aborts
                // it — the frame must capture abort_ip, not the interrupted
                // PC, so the handler's return resumes at the abort handler.
                super::rseq::on_signal_deliver(frame_ptr);

                // The handler does not run in single steps, nor does its frame say so.
                let stepping = super::ptrace::step_into_handler(frame_ptr);

                if !arch_prepare_signal_frame(frame_ptr, sig, handler, restorer, old_mask, action.get_flags(), info) {
                    // Frame write failed (stack fault) — deliver SIGSEGV.
                    super::exit_group_signal(SIGSEGV);
                }

                if stepping {
                    // The step ends at the handler's first instruction.
                    super::ptrace::step_stop(frame_ptr);
                    leave_if_dying(frame_ptr, pid);
                    continue;
                }

                // Another signal that this handler's mask leaves open: its frame goes on top, so that its handler runs first
                // (Linux takes all that are due before it returns). One that comes from here on interrupts the handler.
                return more;
            }
        }
    }
}

// ── Job control: stopping and resuming a thread group ────────────────────────

/// `t` was just parked as Stopped. If it ran on another CPU since the caller looked at it and took a sleeping lock, it runs
/// on: `stop_pending` parks it once it has let go. Under RUN_QUEUE.
pub(crate) fn stopped_or_on(t: &mut crate::task::Task) {
    if crate::ksync::pinned(t) { t.set_state(crate::task::TaskState::Ready); } else { clear_block_fields(t); }
}

/// Reset the wait-channel bookkeeping of a task that is being taken out of
/// `Blocked` by something other than the channel it was parked on (a stop or
/// a continue). Leaves nothing that a later `unblock_port`/deadline scan could
/// mistake for a live registration.
pub(crate) fn clear_block_fields(t: &mut crate::task::Task) {
    t.blocked_on    = None;
    t.poll_deadline = u64::MAX;
    t.poll_mask     = super::POLL_TAG_ALL;
    t.blocked_futex = 0;
}

/// Default action of SIGSTOP/SIGTSTP/SIGTTIN/SIGTTOU, run by the thread that
/// dequeued the signal: stop every thread of the group, tell the parent, and
/// park until SIGCONT (or SIGKILL) resumes the group.
///
/// Threads that are `Ready` or `Blocked` (not on any CPU) are moved to
/// `Stopped` right here. A thread mid-flight on another CPU cannot be — its
/// registers are still live there — so it gets `stop_pending` plus a
/// reschedule IPI, and parks itself either in `check_and_deliver_signals` on its
/// next return to user space or in the scheduler's post-dispatch check the
/// moment it stops running (see `scheduler_run_loop`). Only the pick-side
/// state matters for correctness: `pick_next` dispatches `Ready` tasks only.
///
/// A thread parked while `Blocked` loses any channel wake that arrives during
/// the stop (`unblock_port*`/`futex_wake`/the deadline tick all require
/// `Blocked`). That is deliberate: SIGCONT makes it `Ready`, it returns from
/// its yield as a spurious wake, and every blocking primitive re-checks its
/// condition and re-parks. The alternative — leaving it `Blocked` and having
/// every wake path consult a stop flag — spreads job control over a dozen
/// wake sites.
fn do_signal_stop(pid: super::task::Pid, sig: u32) {
    let mut kick: [Option<usize>; super::MAX_CPUS] = [None; super::MAX_CPUS];
    let mut parked = false;
    let (ppid, uid, tgid) = {
        let mut rq = super::RUN_QUEUE.lock();
        let (tgid, ppid, uid) = match rq.find_pid(pid) {
            Some(t) => (t.tgid, t.ppid, t.uid),
            None => return,
        };
        // A stop does not hold a process that is ending.
        if rq.group_dying(tgid) { return; }
        // A non-leader thread's ppid names the sibling that created it; the
        // parent to notify is the leader's.
        let ppid = rq.find_pid(tgid).map_or(ppid, |l| l.ppid);
        // Leader bookkeeping for wait4/waitid. A fresh stop supersedes any
        // continue that was still unreported; a stop while already stopped
        // (SIGTSTP after SIGSTOP) is not a new state change.
        if let Some(l) = rq.find_pid_mut(tgid) {
            if l.stop_signal == 0 {
                l.stop_signal   = sig as u8;
                l.stop_reported = false;
            }
            l.cont_pending = false;
        }
        let mut n = 0;
        for i in rq.thread_slots(tgid) {
            let park = match rq.get_mut(i) {
                Some(t) => {
                    if t.tgid != tgid || t.state == crate::task::TaskState::Zombie { continue; }
                    // POSIX: a stop signal discards a pending SIGCONT.
                    t.signal_pending &= !(1u64 << (SIGCONT - 1));
                    t.stop_pending = true;
                    crate::slot::mark_sb_slow(t.slot);
                    t.sig_kick();
                    if super::ptrace::linked(t) && !t.frozen {
                        // It stops on its way back to user mode, where its tracer hears of it. This thread is on that way.
                        if t.state == crate::task::TaskState::Blocked { t.set_state(crate::task::TaskState::Ready); }
                        else if let Some(cpu) = t.on_cpu().filter(|_| t.pid != pid) {
                            if n < kick.len() { kick[n] = Some(cpu); n += 1; }
                        }
                        false
                    } else if t.pid == pid {
                        t.set_state(crate::task::TaskState::Stopped);
                        clear_block_fields(t);
                        parked = true;
                        false
                    } else {
                        // One holding a sleeping kernel lock runs on until it has let
                        // go; its switch-back (`stop_pending`, no longer pinned) parks it.
                        !crate::ksync::pinned(t)
                            && matches!(t.state, crate::task::TaskState::Ready | crate::task::TaskState::Blocked)
                    }
                }
                None => false,
            };
            if !park { continue; }
            // Lane percpu (R4): on-CPU or not is decided under the task's
            // queue lock, together with the stop: a running sibling is
            // kicked and its switch-back (sb_slow) parks it.
            match rq.try_park(i, crate::task::TaskState::Stopped) {
                Ok(()) => { if let Some(t) = rq.get_mut(i) { stopped_or_on(t); } }
                Err(cpu) => { if n < kick.len() { kick[n] = Some(cpu); n += 1; } }
            }
        }
        (ppid, uid, tgid)
    };
    for cpu in kick.iter().flatten() {
        super::trigger_preempt(*cpu);
    }
    // Tell the parent (SIGCHLD/CLD_STOPPED) unless it opted out with
    // SA_NOCLDSTOP. `deliver_signal_process` also wakes the poll channel, so a
    // parent blocked in wait4(WUNTRACED) re-scans and sees the stop.
    notify_parent_state_change(tgid, ppid, uid,
        crate::task::SigInfo::child_state(crate::task::CLD_STOPPED, tgid, uid, sig));
    if parked { super::yield_now("stopped"); }
}

// ── Terminal job control: SIGTTIN/SIGTTOU from inside a syscall ──────────────

/// SIGHUP, for the orphaned-process-group rule.
const SIGHUP: u32 = 1;

/// Is `sig` ignored by the calling process — `SIG_IGN`, or blocked on the
/// calling thread? This is Linux's `is_ignored()` in `n_tty`/`tty_io`, the
/// test that decides whether a background read/write/`tcsetpgrp` raises the
/// job-control signal or is answered without one (EIO for a read, silent
/// success for the other two).
pub fn signal_ignored_or_blocked(sig: u32) -> bool {
    if sig == 0 || sig > 64 { return true; }
    let pid = super::current_pid();
    if pid == 0 { return true; }
    let bit = 1u64 << (sig - 1);
    let rq = super::RUN_QUEUE.lock();
    let (tgid, mask) = match rq.find_pid(pid) {
        Some(t) => (t.tgid, t.signal_mask),
        None => return true,
    };
    if mask & bit != 0 { return true; }
    rq.find_pid(tgid)
        .map(|l| l.signal_actions[(sig - 1) as usize].handler == 1)
        .unwrap_or(true)
}

/// The terminal just sent `sig` (SIGTTIN/SIGTTOU) to the calling process's
/// own group from inside a read/write/ioctl, and the syscall cannot complete
/// until the group is continued in the foreground. Linux returns
/// `-ERESTARTSYS` and re-executes the syscall after `SIGCONT`; this kernel
/// has no restart mechanism, so the stop runs *here*, inside the syscall,
/// and the caller loops back to re-check the foreground group once
/// `do_signal_stop` returns.
///
/// Returns `true` when the default action ran (the caller retries) and
/// `false` when the process catches the signal — then the handler must run
/// on the way back to user space and the syscall reports `EINTR`, which is
/// what Linux does without `SA_RESTART`.
///
/// `kill_pgrp` may have parked the bit on a sibling thread of a threaded
/// process; it is claimed from whichever thread holds it so the stop is not
/// taken twice — once here and once on that thread's next return to user
/// space. If the bit is already gone (a sibling dequeued it first and
/// stopped the group, leaving this thread `stop_pending`), park directly.
pub fn stop_now_if_pending(sig: u32) -> bool {
    if sig == 0 || sig > 64 || SIGDFL_STOP & (1u64 << (sig - 1)) == 0 { return false; }
    let pid = super::current_pid();
    if pid == 0 { return false; }
    let bit = 1u64 << (sig - 1);
    let park_only = {
        let mut rq = super::RUN_QUEUE.lock();
        // A traced thread stops at the return to user mode, and its tracer has a say in it.
        let tgid = match rq.find_pid(pid) { Some(t) if !super::ptrace::linked(t) => t.tgid, _ => return false };
        let handler = rq.find_pid(tgid)
            .map(|l| l.signal_actions[(sig - 1) as usize].handler)
            .unwrap_or(0);
        if handler != 0 { return false; } // caught (or SIG_IGN, never sent): EINTR path
        let mut found = false;
        for i in rq.thread_slots(tgid) {
            if let Some(t) = rq.get_mut(i) {
                if t.tgid != tgid { continue; }
                if t.signal_pending & bit != 0 {
                    t.signal_pending &= !bit;
                    found = true;
                }
            }
        }
        if let Some(l) = rq.find_pid_mut(tgid) {
            if l.shared_signal_pending & bit != 0 {
                l.shared_signal_pending &= !bit;
                found = true;
            }
        }
        if found {
            false
        } else {
            match rq.find_pid_mut(pid) {
                Some(t) if t.stop_pending => {
                    t.set_state(crate::task::TaskState::Stopped);
                    clear_block_fields(t);
                    true
                }
                _ => return true, // already continued: nothing to wait for
            }
        }
    };
    if park_only {
        super::yield_now("stopped");
    } else {
        do_signal_stop(pid, sig);
    }
    true
}

/// POSIX orphaned process group: every member's parent is either in the
/// group itself or in another session (a dead parent counts as gone). A
/// background job in such a group can never be continued by a shell, so the
/// terminal answers its reads with EIO instead of stopping it forever.
///
/// Evaluated against a run-queue borrow: `kill_orphaned_pgrps` scans several
/// groups under one acquisition.
fn pgrp_orphaned_locked(rq: &super::runqueue::RunQueue, pgid: super::task::Pid) -> bool {
    for i in rq.pgrp_slots(pgid) {
        if let Some(t) = rq.get(i) {
            if t.pgid != pgid || t.pid != t.tgid
                || t.state == crate::task::TaskState::Zombie { continue; }
            // The parent's group/session are read from ITS leader: a child
            // forked by a worker thread has that thread as `ppid`, and only
            // leaders carry authoritative `pgid`/`sid` (see current_sid_pgid).
            let parent = rq.find_pid(t.ppid)
                .and_then(|p| if p.pid == p.tgid { Some(p) } else { rq.find_pid(p.tgid) });
            if let Some(p) = parent {
                if p.state != crate::task::TaskState::Zombie
                    && p.pgid != pgid && p.sid == t.sid {
                    return false;
                }
            }
        }
    }
    true
}

pub fn pgrp_is_orphaned(pgid: super::task::Pid) -> bool {
    if pgid == 0 { return true; }
    let rq = super::RUN_QUEUE.lock();
    pgrp_orphaned_locked(&rq, pgid)
}

/// Any live process of `pgid` with a job-control stop on record. Leaders
/// only: `stop_signal` lives there, and a non-leader thread's `pgid` may be
/// stale (see `current_sid_pgid`).
fn pgrp_has_stopped_locked(rq: &super::runqueue::RunQueue, pgid: super::task::Pid) -> bool {
    for i in rq.pgrp_slots(pgid) {
        if let Some(t) = rq.get(i) {
            if t.pgid != pgid || t.pid != t.tgid
                || t.state == crate::task::TaskState::Zombie { continue; }
            if t.state == crate::task::TaskState::Stopped || t.stop_signal != 0 {
                return true;
            }
        }
    }
    false
}

/// The orphaned-process-group rule (POSIX 2.2.2.52, Linux
/// `kill_orphaned_pgrp`): when `exiting` leaves, any process group it was
/// anchoring — its own, or a child's group in the same session — that has
/// just become orphaned *and* has stopped members gets SIGHUP followed by
/// SIGCONT. Without it a job stopped under a shell that then died stays
/// stopped for ever, with nothing left that could ever `fg` it.
///
/// Called from `exit` once the leader is already a zombie, so the scan
/// naturally ignores it. Runs with no locks held: the signals go out after
/// the run-queue scan.
pub(crate) fn kill_orphaned_pgrps(exiting: super::task::Pid) {
    const MAX_GROUPS: usize = ORPHAN_MAX_GROUPS;
    let mut doomed = [0 as super::task::Pid; MAX_GROUPS];
    let mut n = 0usize;
    {
        let rq = super::RUN_QUEUE.lock();
        let (my_pgid, my_sid, my_ppid) = match rq.find_pid(exiting) {
            Some(t) => (t.pgid, t.sid, t.ppid),
            None => return,
        };
        // Its own group loses an anchor only if this process was one: its parent
        // sits in another group of the same session (Linux kill_orphaned_pgrp).
        let anchored = rq.find_pid(my_ppid).and_then(|p| rq.find_pid(p.tgid))
            .map_or(false, |p| p.pgid != my_pgid && p.sid == my_sid);
        let mut cands = [0 as super::task::Pid; MAX_GROUPS];
        let mut nc = 0usize;
        if my_pgid != 0 && anchored { cands[nc] = my_pgid; nc += 1; }
        for i in rq.child_slots(exiting) {
            if let Some(t) = rq.get(i) {
                if t.pid != t.tgid || t.state == crate::task::TaskState::Zombie
                    || t.sid != my_sid || t.pgid == 0 || t.pgid == my_pgid { continue; }
                // A child of the exiting process, in its session, in another
                // group: the exiting process was what kept that group anchored.
                if cands[..nc].contains(&t.pgid) { continue; }
                if nc < MAX_GROUPS { cands[nc] = t.pgid; nc += 1; }
            }
        }
        // The orphan test first: it ends at the first member that is still
        // anchored, where the search for a stopped one goes through them all.
        for &g in &cands[..nc] {
            if pgrp_orphaned_locked(&rq, g) && pgrp_has_stopped_locked(&rq, g) {
                doomed[n] = g; n += 1;
            }
        }
    }
    for &g in &doomed[..n] {
        let _ = super::kill_pgrp(g, SIGHUP, crate::task::SigInfo::KERNEL);
        let _ = super::kill_pgrp(g, SIGCONT, crate::task::SigInfo::KERNEL);
    }
}

/// Bound on the groups one exit can orphan that the rule tracks.
pub(crate) const ORPHAN_MAX_GROUPS: usize = 16;

/// The child half of the orphaned-process-group rule, for `reparent_children`:
/// each of `cands` (groups of children the dying process just handed to init)
/// that is now orphaned and has a stopped member gets SIGHUP then SIGCONT.
/// Runs with no locks held; takes the run queue for the scan only.
pub(crate) fn hup_orphaned_stopped_pgrps(cands: &[super::task::Pid]) {
    let mut doomed = [0 as super::task::Pid; ORPHAN_MAX_GROUPS];
    let mut n = 0usize;
    {
        let rq = super::RUN_QUEUE.lock();
        for &g in cands {
            if n < doomed.len() && pgrp_orphaned_locked(&rq, g) && pgrp_has_stopped_locked(&rq, g) {
                doomed[n] = g; n += 1;
            }
        }
    }
    for &g in &doomed[..n] {
        let _ = super::kill_pgrp(g, SIGHUP, crate::task::SigInfo::KERNEL);
        let _ = super::kill_pgrp(g, SIGCONT, crate::task::SigInfo::KERNEL);
    }
}

/// A SIGKILL is on its way to the calling process: pending on any of its
/// threads or on the group, or the group is already being torn down.
///
/// Linux's `fatal_signal_pending()`. A syscall that parks and retries in a
/// loop inside the kernel — the terminal job-control stop, which this kernel
/// runs in place because it has no syscall restart — must give up when this
/// is true, or it never reaches the return to user space where the kill is
/// acted on: SIGKILL resumes the stopped thread, the retry re-raises SIGTTOU
/// and it stops again, for ever.
pub fn fatal_signal_pending() -> bool { fatal_pending(true) }

/// [`fatal_signal_pending`]; `told` = the caller ends its wait on the answer (`killunwind::note_looked`).
pub(crate) fn fatal_pending(told: bool) -> bool {
    let pid = super::current_pid();
    if pid == 0 { return false; }
    let bit = 1u64 << (SIGKILL - 1);
    let rq = super::RUN_QUEUE.lock();
    let tgid = match rq.find_pid(pid) {
        Some(t) => {
            if super::killunwind::past_signals(t) { return false; }
            if rq.find_pid(t.tgid).is_some_and(|l| super::coredump::is_dumper(l, pid)) { return super::coredump::interrupted(&rq, t.tgid); }
            if super::killunwind::ever_on() && rq.group_dying(t.tgid) {
                if told { super::killunwind::note_looked(t); }
                return true;
            }
            t.tgid
        }
        None => return false,
    };
    if let Some(l) = rq.find_pid(tgid) {
        if l.shared_signal_pending & bit != 0 || l.group_exit_owner != 0 { return true; }
    } else {
        return true; // leader gone: the group is dying
    }
    for i in rq.thread_slots(tgid) {
        if let Some(t) = rq.get(i) {
            if t.tgid == tgid && t.signal_pending & bit != 0 { return true; }
        }
    }
    false
}

/// The calling process ends as soon as this thread is back in user space: [`fatal_signal_pending`], or a signal it can take now
/// whose action is the default one and ends the process (Linux's `complete_signal` makes a SIGKILL of that at once, so its
/// `fatal_signal_pending` is true for a Ctrl-C too), or another thread runs execve.
///
/// With `sched.killunwind=1` also inside the `exit()` of a process, where no signal is seen any more: whoever waits for a server
/// that may never answer must not keep the process for ever.
pub fn ending_signal_pending() -> bool {
    if super::killunwind::process_leaves() { return true; }
    if !has_deliverable_signal() { return fatal_signal_pending(); }
    if fatal_signal_pending() { return true; }
    let pid = super::current_pid();
    let rq = super::RUN_QUEUE.lock();
    let Some(t) = rq.find_pid(pid) else { return true };
    let Some(l) = rq.find_pid(t.tgid) else { return true };
    if super::coredump::is_dumper(l, pid) { return false; }
    if super::group_exiting_locked(&rq, pid) { return true; }
    if super::pidns::is_ns_init(t) { return false; } // a default action doesn't end it
    let set = (t.signal_pending | l.shared_signal_pending) & !t.signal_mask;
    (1..=64u32).any(|s| set & (1u64 << (s - 1)) != 0 && l.signal_actions[s as usize - 1].handler == 0 && default_terminates(s))
}

/// [`fatal_signal_pending`] for loops that ask often: without any signal work it takes no lock. A SIGKILL sent to
/// another thread alone (tkill) shows once that thread has acted on it.
pub fn fatal_signal_pending_fast() -> bool { !super::current_sig_quiet() && fatal_signal_pending() }

/// SIGCHLD to the parent of process `tgid` for a stop/continue, honouring
/// the parent's SA_NOCLDSTOP. Runs with no locks held.
pub(crate) fn notify_parent_state_change(tgid: super::task::Pid, ppid: super::task::Pid,
                                         _uid: u32, info: crate::task::SigInfo) {
    if tgid == 0 || ppid == 0 { return; }
    let parent_tgid = super::tgid_of(ppid);
    // A parent parked in wait4/waitid(WUNTRACED/WCONTINUED) sleeps on its
    // WAIT-class tag, which only exits used to wake: without this the stop
    // report waited out the 1 s park backstop.
    super::wake_poll_key_soon(super::poll_key(super::poll_class::WAIT, parent_tgid));
    let suppressed = {
        let rq = super::RUN_QUEUE.lock();
        rq.find_pid(parent_tgid)
            .map(|p| p.signal_actions[(SIGCHLD - 1) as usize].get_flags() & SA_NOCLDSTOP != 0)
            .unwrap_or(true)
    };
    if suppressed {
        // Still wake a parent parked in wait4/waitid: the state change is
        // reportable even when the signal is not wanted.
        super::wake_poll();
        return;
    }
    let _ = super::deliver_signal_process(parent_tgid, SIGCHLD, info);
}

// ── Synchronous faults ───────────────────────────────────────────────────────

/// Route a user-mode CPU fault to the task's signal handler, if one can run.
///
/// Returns `true` when `sig` has been queued on the calling thread carrying
/// `SigInfo::fault(si_code, addr)`; the arch fault stub then falls through to
/// `check_and_deliver_signals`, which builds the signal frame and redirects
/// the return-to-user to the handler. Returns `false` when the fault must
/// kill the process — SIG_DFL, SIG_IGN, or the signal blocked — mirroring
/// Linux's `force_sig_fault`: an ignored or blocked synchronous signal is
/// not deferred, because the faulting instruction would just fault again.
/// The caller prints its diagnostics and calls `exit_group_signal`.
///
/// The blocked check is also the re-entrancy guard. A handler runs with its
/// own signal masked (unless SA_NODEFER), so a handler that faults *again*
/// arrives here with the bit set and is killed instead of recursing.
///
/// The payload overwrites any earlier pending instance of the same signal:
/// a fault's `si_addr` is what the handler is about to inspect, and a stale
/// `kill(2)` payload for the same number would misdirect it.
///
/// A SIGBUS of a process that is about to end is dropped: the read of the page may have failed only because the signal that ends
/// the process stopped the wait for it, and that signal is the one to report (Linux's `fault_signal_pending`).
pub fn fault_signal(sig: u32, si_code: i32, addr: usize) -> bool {
    if sig == 0 || sig > 64 { return false; }
    let pid = super::current_pid();
    if pid == 0 { return false; }
    if sig == SIGBUS && ending_signal_pending() { return true; }
    let bit = 1u64 << (sig - 1);
    let mut rq = super::RUN_QUEUE.lock();
    let (tgid, mask) = match rq.find_pid(pid) {
        Some(t) => (t.tgid, t.signal_mask),
        None => return false,
    };
    let handler = rq.find_pid(tgid)
        .map(|l| l.signal_actions[(sig - 1) as usize].handler)
        .unwrap_or(0);
    let forced = handler <= 1 || mask & bit != 0;
    if forced && force_traced(&mut rq, pid, sig, handler, crate::task::SigInfo::fault(si_code, addr)) { return true; }
    if forced {
        // Lane faultclaim: the fault is fatal. Claim the group exit in the
        // hold that decided it, as `check_and_deliver_signals` does for a
        // dequeued kill: before, the claim came in the caller's
        // `exit_group_signal`, a later hold. Either the fault now owns the
        // exit (a racing execve loses its claim and dies), or a non-leader
        // exec already owns it and gets the fault's signal as its
        // forced_exit (the exec fails, the group dies by it). The caller's
        // `exit_group_signal` re-claims as owner, or forwards again (a no-op)
        // and parks.
        super::claim_fatal_signal_locked(&mut *rq, pid, sig);
        // For the core file.
        if let Some(t) = rq.find_pid_mut(pid) { t.signal_info[(sig - 1) as usize] = crate::task::SigInfo::fault(si_code, addr); }
        return false;
    }
    if let Some(t) = rq.find_pid_mut(pid) {
        t.signal_info[(sig - 1) as usize] = crate::task::SigInfo::fault(si_code, addr);
        t.signal_pending |= bit;
        t.sig_kick();
    }
    true
}

/// A forced signal no handler can take, on the calling thread `pid`: a tracer sees it before it kills (Linux `force_sig_info`:
/// the default action, unblocked, queued like any other). False: not traced.
fn force_traced(rq: &mut super::runqueue::RunQueue, pid: super::task::Pid, sig: u32, handler: usize, info: crate::task::SigInfo) -> bool {
    let bit = 1u64 << (sig - 1);
    let Some(t) = rq.find_pid_mut(pid).filter(|t| super::ptrace::linked(t)) else { return false };
    t.set_signal_mask(t.signal_mask & !bit);
    t.signal_info[(sig - 1) as usize] = info;
    t.signal_pending |= bit;
    t.sig_kick();
    let tgid = t.tgid;
    if handler != 0 {
        if let Some(l) = rq.find_pid_mut(tgid) { l.signal_actions[(sig - 1) as usize].handler = 0; }
    }
    true
}

/// SIGTRAP for a step of the traced calling thread `pid`, with whatever action it has (Linux `force_sig_fault`).
pub(crate) fn trap_traced(rq: &mut super::runqueue::RunQueue, pid: super::task::Pid, info: crate::task::SigInfo) {
    const SIGTRAP: u32 = 5;
    let bit = 1u64 << (SIGTRAP - 1);
    let Some((tgid, mask)) = rq.find_pid(pid).map(|t| (t.tgid, t.signal_mask)) else { return };
    let handler = rq.find_pid(tgid).map_or(0, |l| l.signal_actions[(SIGTRAP - 1) as usize].handler);
    if handler <= 1 || mask & bit != 0 { force_traced(rq, pid, SIGTRAP, handler, info); return; }
    let Some(t) = rq.find_pid_mut(pid) else { return };
    t.signal_info[(SIGTRAP - 1) as usize] = info;
    t.signal_pending |= bit;
    t.sig_kick();
}

/// Seccomp `SECCOMP_RET_TRAP`: force SIGSYS onto the CURRENT thread with
/// Linux's siginfo (`si_errno` = `errno_data`, `si_code` = SYS_SECCOMP,
/// `si_call_addr`, `si_syscall`, `si_arch`). Like `force_sig_info`, a blocked
/// SIGSYS or one with SIG_DFL/SIG_IGN is fatal: the group dies by SIGSYS.
/// Returns true when a handler will run (signal queued; the delivery pass on
/// the way back to user mode runs it), false when the group was claimed to
/// die — the caller should then `exit_group_signal(31)`.
pub fn force_sigsys_seccomp(syscall_nr: i32, arch: u32, call_addr: u64, errno_data: u32) -> bool {
    const SIGSYS: u32 = 31;
    let pid = super::current_pid();
    if pid == 0 { return false; }
    let bit = 1u64 << (SIGSYS - 1);
    let mut rq = super::RUN_QUEUE.lock();
    let (tgid, mask) = match rq.find_pid(pid) {
        Some(t) => (t.tgid, t.signal_mask),
        None => return false,
    };
    let handler = rq.find_pid(tgid)
        .map(|l| l.signal_actions[(SIGSYS - 1) as usize].handler)
        .unwrap_or(0);
    let forced = handler <= 1 || mask & bit != 0;
    let info = crate::task::SigInfo::sigsys(errno_data, arch, syscall_nr, call_addr);
    if forced && force_traced(&mut rq, pid, SIGSYS, handler, info) { return true; }
    if forced {
        // For the core file.
        if let Some(t) = rq.find_pid_mut(pid) { t.signal_info[(SIGSYS - 1) as usize] = info; }
        super::claim_fatal_signal_locked(&mut *rq, pid, SIGSYS);
        return false;
    }
    if let Some(t) = rq.find_pid_mut(pid) {
        t.signal_info[(SIGSYS - 1) as usize] = info;
        t.signal_pending |= bit;
        t.sig_kick();
    }
    true
}

/// A seccomp filter ends the calling thread's process by SIGSYS, whatever its action for that is: the reason goes where the core
/// file takes it from (Linux `force_sig_seccomp`). The caller exits next.
pub(crate) fn note_sigsys_kill(syscall_nr: i32, arch: u32, call_addr: u64, errno_data: u32) {
    const SIGSYS: usize = 31;
    let mut rq = super::RUN_QUEUE.lock();
    if let Some(t) = rq.find_pid_mut(super::current_pid()) {
        t.signal_info[SIGSYS - 1] = crate::task::SigInfo::sigsys(errno_data, arch, syscall_nr, call_addr);
    }
}

/// Restore user context from the saved signal frame on the user stack.
///
/// Called from `sys_rt_sigreturn` (syscall 139 / 15) with `frame_ptr` pointing
/// to the `UserFrame` saved on the kernel stack at the time of the sigreturn
/// syscall.  Reads back the saved GPRs and signal mask from the `rt_sigframe`
/// that was written by `check_and_deliver_signals` earlier.
pub fn restore_signal_frame(frame_ptr: usize) {
    if frame_ptr == 0 { return; }
    let pid = super::current_pid();
    if pid == 0 { return; }
    arch_restore_signal_frame(frame_ptr, pid);
}

pub fn sys_sigaction(signum: u32, act_ptr: usize, oldact_ptr: usize) -> isize {
    if signum == 0 || signum > 64 { return -22; }
    let pid = super::current_pid();
    let idx = (signum - 1) as usize;
    let is_unblockable = UNBLOCKABLE & (1u64 << idx) != 0;

    // Read the incoming action from user memory BEFORE taking RUN_QUEUE — a
    // fault on act_ptr under the lock self-deadlocks the scheduler (see the
    // detailed note in sys_sigprocmask). SIGKILL/SIGSTOP can't be installed, so
    // their act is never dereferenced, matching the original "return EINVAL
    // without reading act" behavior.
    // Copied through the fault-tolerant uaccess path: a bad `act` is EFAULT,
    // not a kernel-mode fault that kills the caller.
    let new = if act_ptr != 0 && !is_unblockable {
        match crate::uaccess::read_user::<crate::task::SigAction>(act_ptr) {
            Some(a) => Some(a),
            None => return -14, // EFAULT
        }
    } else {
        None
    };

    // Signal actions belong to the thread group — always read/write through leader.
    let old;
    let mut ret = 0isize;
    {
        let mut rq = super::RUN_QUEUE.lock();
        let tgid = match rq.find_pid(pid) {
            Some(t) => t.tgid,
            None    => return -3,
        };
        let leader = match rq.find_pid_mut(tgid) {
            Some(l) => l,
            None    => return -3,
        };
        old = leader.signal_actions[idx];
        if act_ptr != 0 {
            // Installing a disposition for SIGKILL/SIGSTOP is EINVAL — they can
            // be neither caught nor ignored. Reported *after* `oldact` is
            // filled, matching Linux: querying the current (always SIG_DFL)
            // action is legal, only changing it is not.
            if is_unblockable {
                ret = -22;
            } else if let Some(mut new) = new {
                new.mask &= !UNBLOCKABLE; // as Linux: reported back without them
                leader.signal_actions[idx] = new;
            }
        }
    }
    // oldact is written outside the lock (fault-safe) and reports the pre-call
    // action even on EINVAL, preserving the original ordering.
    if oldact_ptr != 0 && !crate::uaccess::write_user(oldact_ptr, old) {
        return -14; // EFAULT
    }
    ret
}

/// POSIX `execve`: signal dispositions that were being *caught* (a real handler
/// function) revert to `SIG_DFL` in the new process image; `SIG_IGN` and
/// `SIG_DFL` are preserved, and the signal mask / pending set are left untouched.
///
/// Runs at successful exec, before `replace_address_space` hands control to the
/// new image. Skipping it leaves a stale handler installed across the exec —
/// and because a program can exec *itself* (LeandrOS ships `/bin/sh` as a
/// hardlink to the same fixed-base ET_EXEC), the handler can reappear at the
/// identical address in the new image. A fresh `signal_hook_registry` then reads
/// that stale handler back as the "previous handler" via `sigaction(oldact)`,
/// stores it as its own `prev`, and chains to it on the next signal — calling
/// itself, unboundedly, until the stack faults (the COSMIC launcher's
/// `exec /bin/sh dbus-run-session …` + SIGCHLD reproduced this exactly).
///
/// Dispositions belong to the thread-group leader, so this takes the tgid.
pub fn reset_handlers_on_exec(tgid: super::task::Pid) {
    let cur = super::current_pid();
    let mut rq = super::RUN_QUEUE.lock();
    if let Some(leader) = rq.find_pid_mut(tgid) {
        for act in leader.signal_actions.iter_mut() {
            // handler encoding: 0 = SIG_DFL, 1 = SIG_IGN, >= 2 = caught fn ptr.
            // Only caught handlers revert; SIG_IGN and SIG_DFL are preserved.
            if act.handler >= 2 {
                *act = crate::task::DEFAULT_SIGACTION;
            }
        }
    }
    // The alternate signal stack does not survive execve either: it names
    // memory in the address space being thrown away. Keeping it meant the
    // new image's first SA_ONSTACK signal built its frame at a stale address
    // — Firefox, exec'd by the brush script /bin/firefox, inherited brush's
    // Rust-std alt stack; its SIGILL handler could not be entered and the
    // process died with a bare SIGSEGV. Reset the exec'ing thread and the
    // leader (the thread that survives the exec).
    for pid in [cur, tgid] {
        if let Some(t) = rq.find_pid_mut(pid) {
            t.altstack_sp    = 0;
            t.altstack_size  = 0;
            t.altstack_flags = SS_DISABLE;
            // rseq(2) does not survive execve either, for the same reason.
            crate::rseq::clear_on_exec(t);
        }
    }
    crate::rseq::forget_current();
}

pub fn sys_sigprocmask(how: usize, set_ptr: usize, oldset_ptr: usize) -> isize {
    const SIG_BLOCK:   usize = 0;
    const SIG_UNBLOCK: usize = 1;
    const SIG_SETMASK: usize = 2;

    let pid = super::current_pid();

    // Touch user memory OUTSIDE the RUN_QUEUE lock. A page fault on set_ptr or
    // oldset_ptr re-enters the scheduler via handle_page_fault ->
    // lock_leader_address_space, which re-acquires RUN_QUEUE. Dereferencing a
    // user pointer while already holding RUN_QUEUE therefore self-deadlocks the
    // faulting CPU, and every other CPU that then needs the run queue piles up
    // behind it with interrupts masked — the whole machine (and the global
    // timer tick) freezes. tokio's multi-thread runtime bootstrap hit this
    // reliably on x86-64: its signal-driver setup calls rt_sigprocmask with a
    // mask pointer whose page wasn't yet resident, faulting under the lock.
    let set = if set_ptr != 0 {
        match crate::uaccess::read_user::<u64>(set_ptr) {
            Some(v) => Some(v),
            None => return -14, // EFAULT
        }
    } else {
        None
    };

    let old_mask;
    let mut ret = 0isize;
    {
        let mut rq = super::RUN_QUEUE.lock();
        let t = match rq.find_pid_mut(pid) {
            Some(t) => t,
            None    => return -3, // ESRCH
        };
        old_mask = t.signal_mask;
        if let Some(set) = set {
            // `set_signal_mask` silently drops SIGKILL/SIGSTOP, exactly as
            // Linux's `sigprocmask` does — the call still succeeds, those two
            // bits just never take.
            match how {
                SIG_BLOCK   => t.set_signal_mask(old_mask | set),
                SIG_UNBLOCK => t.set_signal_mask(old_mask & !set),
                SIG_SETMASK => t.set_signal_mask(set),
                _           => ret = -22, // EINVAL — mask left unchanged
            }
            // An unblock can make a pending (or leader-parked) signal
            // deliverable; this call's own return must then claim it.
            t.sig_kick();
        }
    }
    // oldset is reported with the pre-call mask even on EINVAL, matching the
    // original ordering (Linux fills oldset before validating `how`).
    if oldset_ptr != 0 && !crate::uaccess::write_user(oldset_ptr, old_mask) {
        return -14; // EFAULT
    }
    ret
}

/// sys_sigaltstack(ss, oss) — set/get the calling thread's alternate signal
/// stack (per-thread state, like `signal_mask`, not shared across the
/// thread group the way `signal_actions` is).
///
/// `frame_ptr` supplies the live user SP so we can tell whether the thread
/// is currently executing on its alt-stack — needed both to report
/// `SS_ONSTACK` in `oss` and to reject (`EPERM`) an attempt to change an
/// alt-stack that's actively in use, matching Linux's `do_sigaltstack()`.
pub fn sys_sigaltstack(ss_ptr: usize, oss_ptr: usize, frame_ptr: usize) -> isize {
    let (cur_sp, cur_size, cur_flags) = super::current_altstack();
    let user_sp = arch_current_user_sp(frame_ptr);
    let active = cur_flags & SS_DISABLE == 0 && on_altstack(user_sp, cur_sp, cur_size);

    // `stack_t` { void *ss_sp; int ss_flags; size_t ss_size; } = 24 bytes.
    // Both sides go through the fault-tolerant uaccess copy (EFAULT, not a
    // kill), and `ss` is read before `oss` is written, as Linux does, so
    // `sigaltstack(&s, &s)` swaps rather than reading back its own output.
    let ss = if ss_ptr != 0 {
        let mut b = [0u8; 24];
        if unsafe { crate::uaccess::copy_from_user(b.as_mut_ptr(), ss_ptr, 24) } != 0 { return -14; }
        Some(b)
    } else {
        None
    };

    if oss_ptr != 0 {
        let report_flags = if active { SS_ONSTACK } else { cur_flags };
        let mut b = [0u8; 24];
        b[0..8].copy_from_slice(&(cur_sp as u64).to_ne_bytes());
        b[8..12].copy_from_slice(&report_flags.to_ne_bytes());
        b[16..24].copy_from_slice(&(cur_size as u64).to_ne_bytes());
        if unsafe { crate::uaccess::copy_to_user(oss_ptr, b.as_ptr(), 24) } != 0 { return -14; }
    }

    if let Some(b) = ss {
        if active { return -1; } // EPERM — alt-stack is in use
        let new_sp    = u64::from_ne_bytes(b[0..8].try_into().unwrap()) as usize;
        let new_flags = u32::from_ne_bytes(b[8..12].try_into().unwrap());
        let new_size  = u64::from_ne_bytes(b[16..24].try_into().unwrap()) as usize;

        if new_flags & !SS_DISABLE != 0 { return -22; } // EINVAL — unknown flag bits
        if new_flags & SS_DISABLE != 0 {
            super::set_current_altstack(0, 0, SS_DISABLE);
        } else {
            if new_size < MINSIGSTKSZ { return -12; } // ENOMEM — too small
            super::set_current_altstack(new_sp, new_size, 0);
        }
    }
    0
}

// ── Arch dispatch ─────────────────────────────────────────────────────────────

/// True if `sp` falls within `[alt_sp, alt_sp + alt_size)`. Mirrors Linux's
/// `on_sig_stack()`; used both to compute `SS_ONSTACK` for `sigaltstack()`
/// and to decide whether `SA_ONSTACK` delivery should reuse the current SP
/// instead of restarting at the top of the alt-stack (nested-signal case).
fn on_altstack(sp: usize, alt_sp: usize, alt_size: usize) -> bool {
    alt_size != 0 && sp.wrapping_sub(alt_sp) < alt_size
}

/// Computes the base stack pointer signal delivery should build the frame
/// below: the alt-stack's top, if `SA_ONSTACK` is set on the handler, a
/// usable (non-disabled, non-empty) alt-stack is configured, and the thread
/// isn't already executing on it. The "already on it" check keeps a nested
/// signal delivered onto an active alt-stack growing that same stack
/// downward instead of restarting at its top — matching Linux's
/// `get_sigframe()`. Otherwise, just the thread's current user SP.
fn sigframe_base_sp(old_sp: usize, action_flags: u32) -> usize {
    if action_flags & SA_ONSTACK == 0 { return old_sp; }
    let (alt_sp, alt_size, alt_flags) = super::current_altstack();
    if alt_flags & SS_DISABLE == 0 && alt_size != 0 && !on_altstack(old_sp, alt_sp, alt_size) {
        alt_sp + alt_size
    } else {
        old_sp
    }
}

/// Reads the live user stack pointer out of the `UserFrame` at `frame_ptr`,
/// or 0 if there is no frame (matches `current_altstack()`'s disabled
/// default, which never reports `SS_ONSTACK` either way).
fn arch_current_user_sp(frame_ptr: usize) -> usize {
    if frame_ptr == 0 { return 0; }
    let user_frame = unsafe { &*(frame_ptr as *const crate::context::UserFrame) };
    #[cfg(target_arch = "aarch64")]
    return user_frame.sp_el0 as usize;
    #[cfg(target_arch = "x86_64")]
    return user_frame.rsp as usize;
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    { let _ = user_frame; 0 }
}

fn arch_prepare_signal_frame(
    frame_ptr:    usize,
    sig:          u32,
    handler:      usize,
    restorer:     usize,
    old_mask:     u64,
    action_flags: u32,
    info:         crate::task::SigInfo,
) -> bool {
    #[cfg(target_arch = "aarch64")]
    return aarch64::prepare(frame_ptr, sig, handler, restorer, old_mask, action_flags, info);

    #[cfg(target_arch = "x86_64")]
    return x86_64::prepare(frame_ptr, sig, handler, restorer, old_mask, action_flags, info);

    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    { let _ = (frame_ptr, sig, handler, restorer, old_mask, action_flags, info); false }
}

/// Store the signal frame `buf` at `sp` on the user's stack; false when the memory there is not writable.
fn write_frame(sp: usize, buf: &[u8]) -> bool {
    super::prefault_current_range(sp, buf.len(), false);
    if super::with_address_space_mut(super::current_pid(), |a| a.write_user_buf(sp, buf)).unwrap_or(false) { return true; }
    // Or there was no memory for a page of the stack. The program's own store would wait for the OOM killer then, and so does this.
    super::uaccess::write_bytes(sp, buf)
}

/// The `siginfo_t` field offsets both architectures share.
///
/// LP64 Linux uses one `siginfo_t` layout for x86-64 and AArch64 alike — a
/// three-`int` header (`si_signo`, `si_errno`, `si_code`) followed by the
/// `_sifields` union at 16, whose `_kill` and `_sigchld` members start with
/// `si_pid` then `si_uid`, and whose `_sigchld` continues with `si_status`.
/// musl's `header::signal::linux` mirrors it, so a handler taking
/// `siginfo_t *` reads exactly these offsets on both.
mod si_off {
    pub const SIGNO:  usize = 0;
    pub const CODE:   usize = 8;
    pub const PID:    usize = 16;
    pub const UID:    usize = 20;
    pub const STATUS: usize = 24;
    /// `_sifields._sigfault.si_addr` — the union's first word, overlaying
    /// `si_pid`/`si_uid`.
    pub const ADDR:   usize = 16;
    /// `_sifields._timer._sigval` (`sigev_value`, 8 bytes) — SI_TIMER only.
    /// Overlays `_kill`'s `si_status` slot and the padding after it, the same
    /// way `_timer`'s `_tid`/`_overrun` (4 bytes apiece) overlay `si_pid`/
    /// `si_uid` at PID/UID above.
    pub const VALUE:  usize = 24;
}

/// Serialise the carried `siginfo_t` fields into a zeroed frame buffer at
/// `base` (the start of the frame's siginfo region).
///
/// Shared by both architectures so the offsets cannot drift between them —
/// they are the same offsets, and one function is the cheapest way to keep
/// saying so. The `_sifields` member is chosen by signal class: a
/// kernel-generated (`si_code > 0`) SIGSEGV/SIGBUS/SIGILL/SIGFPE/SIGTRAP
/// carries `_sigfault` (`si_addr`), everything else `_kill`/`_sigchld` — or,
/// for a POSIX timer expiry (`SI_TIMER`), `_timer` (`si_tid`/`si_overrun`/
/// `si_value`, carried in `info.si_pid`/`si_uid`/`si_value` respectively).
pub fn write_siginfo(buf: &mut [u8], base: usize, sig: u32, info: crate::task::SigInfo) {
    let put = |buf: &mut [u8], off: usize, v: [u8; 4]| {
        buf[base + off..base + off + 4].copy_from_slice(&v);
    };
    put(buf, si_off::SIGNO,  sig.to_le_bytes());
    put(buf, si_off::CODE,   info.si_code.to_le_bytes());
    let is_fault = sig >= 1 && sig <= 64
        && crate::task::SYNCHRONOUS_MASK & (1u64 << (sig - 1)) != 0
        && info.si_code > 0;
    if is_fault {
        buf[base + si_off::ADDR..base + si_off::ADDR + 8]
            .copy_from_slice(&(info.si_addr as u64).to_le_bytes());
    } else if sig == 31 && info.si_code == crate::task::SYS_SECCOMP {
        // SIGSYS/SYS_SECCOMP: si_errno at +4, then _sigsys = call_addr (+16),
        // syscall (+24), arch (+28).
        put(buf, 4, info.si_pid.to_le_bytes());
        buf[base + si_off::ADDR..base + si_off::ADDR + 8]
            .copy_from_slice(&info.si_value.to_le_bytes());
        put(buf, si_off::STATUS, info.si_status.to_le_bytes());
        put(buf, 28, info.si_uid.to_le_bytes());
    } else if info.si_code == crate::task::SI_TIMER {
        put(buf, si_off::PID, info.si_pid.to_le_bytes());          // si_tid
        put(buf, si_off::UID, info.si_uid.to_le_bytes());          // si_overrun
        buf[base + si_off::VALUE..base + si_off::VALUE + 8]
            .copy_from_slice(&info.si_value.to_le_bytes());        // si_value
    } else if info.si_code == -1 || info.si_code == -3 {
        // SI_QUEUE (rt_sigqueueinfo / sigqueue) and SI_MESGQ (mq_notify):
        // `_rt` = pid, uid, sigval.
        put(buf, si_off::PID, info.si_pid.to_le_bytes());
        put(buf, si_off::UID, crate::ns::view_id(0, info.si_uid).to_le_bytes());
        buf[base + si_off::VALUE..base + si_off::VALUE + 8]
            .copy_from_slice(&info.si_value.to_le_bytes());
    } else {
        put(buf, si_off::PID,    info.si_pid.to_le_bytes());
        put(buf, si_off::UID,    crate::ns::view_id(0, info.si_uid).to_le_bytes());
        put(buf, si_off::STATUS, info.si_status.to_le_bytes());
    }
}

/// The other way round: signal number and payload of a `siginfo_t` (PTRACE_SETSIGINFO).
pub(crate) fn read_siginfo(b: &[u8; 128]) -> (u32, crate::task::SigInfo) {
    let int = |o: usize| i32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    let long = |o: usize| int(o) as u32 as u64 | (int(o + 4) as u32 as u64) << 32;
    let (sig, code) = (int(si_off::SIGNO) as u32, int(si_off::CODE));
    let mut i = crate::task::SigInfo { si_code: code, ..crate::task::SigInfo::NONE };
    if (1..=64).contains(&sig) && crate::task::SYNCHRONOUS_MASK & (1u64 << (sig - 1)) != 0 && code > 0 {
        i.si_addr = long(si_off::ADDR) as usize;
    } else if sig == 31 && code == crate::task::SYS_SECCOMP {
        i.si_pid = int(4);
        i.si_value = long(si_off::ADDR);
        i.si_status = int(si_off::STATUS);
        i.si_uid = int(28) as u32;
    } else {
        i.si_pid = int(si_off::PID);
        i.si_uid = int(si_off::UID) as u32;
        if code != crate::task::SI_TIMER { i.si_uid = crate::ns::arg_id(0, i.si_uid).unwrap_or(65534); }
        if matches!(code, crate::task::SI_TIMER | -1 | -3) { i.si_value = long(si_off::VALUE); } else { i.si_status = int(si_off::STATUS); }
    }
    (sig, i)
}

fn arch_restore_signal_frame(frame_ptr: usize, pid: u32) {
    #[cfg(target_arch = "aarch64")]
    aarch64::restore(frame_ptr, pid);

    #[cfg(target_arch = "x86_64")]
    x86_64::restore(frame_ptr, pid);

    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    { let _ = (frame_ptr, pid); }
}

// ── AArch64 rt_sigframe layout ────────────────────────────────────────────────
#[cfg(target_arch = "aarch64")]
mod aarch64 {
    use crate::context::UserFrame;

    // Offsets within rt_sigframe (from the start of the frame).
    //
    // [  0 ..  128)  siginfo (128 bytes)
    // [128 ..  136)  uc.uc_flags
    // [136 ..  144)  uc.uc_link
    // [144 ..  168)  uc.uc_stack (stack_t: void*, int, pad4, size_t = 24 bytes)
    // [168 ..  176)  uc.uc_sigmask (sigset_t = u64)
    // [176 ..  296)  uc.__unused[120]  (pad to 128-byte sigmask area)
    // [296 ..  304)  padding (uc_mcontext is aligned(16))
    // [304 ..  312)  uc.uc_mcontext.fault_address
    // [312 ..  560)  uc.uc_mcontext.regs[31]  (31 × 8 bytes = 248 bytes)
    // [560 ..  568)  uc.uc_mcontext.sp
    // [568 ..  576)  uc.uc_mcontext.pc
    // [576 ..  584)  uc.uc_mcontext.pstate
    // [592 .. 4688)  uc.uc_mcontext.__reserved[4096] (aligned(16))
    //                  → fpsimd_context (magic FPSIMD_MAGIC, size 528:
    //                    fpsr u32, fpcr u32, vregs[32] u128), then the
    //                    null _aarch64_ctx terminator (8 zero bytes)
    //
    // The FP/SIMD record is not optional. A handler is ordinary compiled code
    // and uses q0-q31 freely (Rust and memcpy move structs through q
    // registers), and nothing else preserves the interrupted code's vector
    // state across it: Linux saves it here and restores it in rt_sigreturn.
    // Without it every handled signal (SIGCHLD, a timer signal, a tokio or
    // signal-hook handler) could silently rewrite the interrupted thread's
    // vector registers: a value or a struct copy that was live in q0-q31 at
    // the moment of delivery came back as whatever the handler left there.

    const SIGINFO_SIZE:       usize = 128;
    const UC_OFFSET:          usize = SIGINFO_SIZE;              // 128
    const SIGMASK_OFFSET:     usize = UC_OFFSET + 8 + 8 + 24;   // 168
    // Linux declares `uc_mcontext` aligned(16): it follows the 128-byte
    // sigmask area at the next 16-byte boundary (296 -> 304). musl/glibc
    // handlers (seccomp SIGSYS, Firefox/chromium) index regs[] from there.
    const MCONTEXT_OFFSET:    usize = (SIGMASK_OFFSET + 128 + 15) & !15; // 304
    const REGS_OFFSET:        usize = MCONTEXT_OFFSET + 8;       // 312
    const SP_OFFSET:          usize = REGS_OFFSET + 31 * 8;      // 560
    const PC_OFFSET:          usize = SP_OFFSET + 8;             // 568
    const PSTATE_OFFSET:      usize = PC_OFFSET + 8;             // 576
    const RESERVED_OFFSET:    usize = (PSTATE_OFFSET + 8 + 15) & !15; // 592 (aligned(16))
    pub const SIGFRAME_SIZE:  usize = RESERVED_OFFSET + 4096;    // 4688

    /// `struct fpsimd_context` (arch/arm64/include/uapi/asm/sigcontext.h).
    const FPSIMD_MAGIC: u32 = 0x4650_8001;
    const FPSIMD_SIZE:  usize = 528;

    #[repr(C, align(16))]
    struct FpBuf([u8; 528]);

    extern "C" {
        /// q0-q31 at +0, fpsr at +512, fpcr at +516 (sched/src/context.rs).
        fn fpsimd_save_live(buf: *mut u8);
        fn fpsimd_load_live(buf: *const u8);
    }

    // Offsets within siginfo: see `super::si_off`, shared with x86-64.
    const SI_OFFSET: usize = 0;

    /// Allowed user-restorable PSTATE bits on sigreturn: the N/Z/C/V
    /// condition flags only. Everything else — the M[4:0] exception-level
    /// field, DAIF interrupt masks, SS/IL and the rest — is forced to the
    /// same baseline a freshly created thread starts with (`spsr_el1 == 0`:
    /// EL0t, AArch64 state, interrupts unmasked; see `sched/src/context.rs`).
    /// Mirrors the x86-64 `SAFE_RFLAGS_MASK` in `mod x86_64` below: a
    /// forged value on the user-writable signal stack must not be able to
    /// request a return to EL1 via M[3:0], which an unmasked restore would
    /// allow.
    const SPSR_NZCV_MASK: u64 = 0xF000_0000;

    /// Write an AArch64 `rt_sigframe` onto the user stack and redirect the
    /// kernel's `UserFrame` to invoke `handler(sig, &siginfo, &uc)`.
    ///
    /// Builds the frame in a kernel buffer and writes it page-by-page via the
    /// TGID leader's address space, which handles HHDM translation and lazy VMAs.
    pub fn prepare(
        frame_ptr:    usize,
        sig:          u32,
        handler:      usize,
        restorer:     usize,
        old_mask:     u64,
        action_flags: u32,
        info:         crate::task::SigInfo,
    ) -> bool {
        let user_frame = unsafe { &mut *(frame_ptr as *mut UserFrame) };

        // Compute new SP below the current user SP, 16-byte aligned.
        let old_sp = user_frame.sp_el0 as usize;
        let base_sp = super::sigframe_base_sp(old_sp, action_flags);
        let new_sp = match base_sp.checked_sub(SIGFRAME_SIZE) {
            Some(p) => p & !15usize,
            None    => return false,
        };
        if new_sp == 0 || new_sp >= 0x0000_8000_0000_0000 { return false; }

        // Build the signal frame in a kernel buffer (zeroed — the null
        // _aarch64_ctx terminator at RESERVED_OFFSET falls in naturally).
        let mut buf = [0u8; SIGFRAME_SIZE]; // on the stack: a signal must not need heap memory

        // siginfo: si_signo/si_code/si_pid/si_uid/si_status.
        super::write_siginfo(&mut buf, SI_OFFSET, sig, info);

        // uc_sigmask (restored on sigreturn).
        buf[SIGMASK_OFFSET..SIGMASK_OFFSET + 8]
            .copy_from_slice(&old_mask.to_le_bytes());

        // uc_mcontext: save current user register state.
        for i in 0..31 {
            buf[REGS_OFFSET + i * 8..REGS_OFFSET + i * 8 + 8]
                .copy_from_slice(&user_frame.x[i].to_le_bytes());
        }
        buf[SP_OFFSET..SP_OFFSET + 8]
            .copy_from_slice(&user_frame.sp_el0.to_le_bytes());
        buf[PC_OFFSET..PC_OFFSET + 8]
            .copy_from_slice(&user_frame.elr_el1.to_le_bytes());
        buf[PSTATE_OFFSET..PSTATE_OFFSET + 8]
            .copy_from_slice(&user_frame.spsr_el1.to_le_bytes());

        // uc_mcontext.__reserved: the interrupted thread's FP/SIMD state as an
        // fpsimd_context record (the live registers are the user's: the
        // kernel is softfloat, and a switch away and back restores them).
        {
            let mut fp = FpBuf([0u8; 528]);
            unsafe { fpsimd_save_live(fp.0.as_mut_ptr()); }
            let o = RESERVED_OFFSET;
            buf[o..o + 4].copy_from_slice(&FPSIMD_MAGIC.to_le_bytes());
            buf[o + 4..o + 8].copy_from_slice(&(FPSIMD_SIZE as u32).to_le_bytes());
            buf[o + 8..o + 12].copy_from_slice(&fp.0[512..516]);   // fpsr
            buf[o + 12..o + 16].copy_from_slice(&fp.0[516..520]);  // fpcr
            buf[o + 16..o + 16 + 512].copy_from_slice(&fp.0[..512]);
            // The terminating null _aarch64_ctx at o + 528 is already zero.
        }

        // Prefault any lazy stack pages and write via TGID leader's address
        // space.  write_user_buf translates each page through the HHDM and
        // handles non-contiguous physical pages, so no physical-contiguity
        // assumption is needed.  Goes through the per-address-space lock
        // (with_address_space_mut) so it serializes with faults and mm
        // syscalls on other CPUs without pinning the run-queue lock.
        if !super::write_frame(new_sp, &buf) { return false; }

        // Redirect UserFrame to the signal handler.
        // AArch64 signal calling convention (matches Linux):
        //   x0 = signum,  x1 = &siginfo (new_sp),  x2 = &ucontext (new_sp + UC_OFFSET)
        //   x30 = restorer,  ELR_EL1 = handler,  SP_EL0 = new_sp
        user_frame.x[0]    = sig as u64;
        user_frame.x[1]    = new_sp as u64;
        user_frame.x[2]    = (new_sp + UC_OFFSET) as u64;
        user_frame.x[30]   = restorer as u64;
        user_frame.elr_el1 = handler as u64;
        user_frame.sp_el0  = new_sp as u64;

        true
    }

    /// Restore user context from the saved `rt_sigframe` on the user stack.
    ///
    /// Called during `rt_sigreturn`: reads back GPRs, SP, PC, PSTATE, and the
    /// signal mask from the frame placed on the user stack at delivery time.
    pub fn restore(frame_ptr: usize, pid: u32) {
        let user_frame = unsafe { &mut *(frame_ptr as *mut UserFrame) };

        // On rt_sigreturn the user SP points at the sigframe set at delivery.
        let sigframe_virt = user_frame.sp_el0 as usize;

        let mut buf = [0u8; SIGFRAME_SIZE]; // on the stack: a signal must not need heap memory

        if !super::super::uaccess::read_bytes(sigframe_virt, &mut buf) { super::super::exit_group_signal(super::SIGSEGV); }

        // Restore GPRs from uc_mcontext.
        for i in 0..31 {
            user_frame.x[i] = u64::from_le_bytes(
                buf[REGS_OFFSET + i * 8..REGS_OFFSET + i * 8 + 8].try_into().unwrap()
            );
        }
        user_frame.sp_el0   = u64::from_le_bytes(buf[SP_OFFSET..SP_OFFSET+8].try_into().unwrap());
        user_frame.elr_el1  = u64::from_le_bytes(buf[PC_OFFSET..PC_OFFSET+8].try_into().unwrap());
        // spsr_el1 is NOT restored verbatim from user-writable memory (see
        // SPSR_NZCV_MASK above) — only condition flags pass through.
        let saved_pstate = u64::from_le_bytes(buf[PSTATE_OFFSET..PSTATE_OFFSET+8].try_into().unwrap());
        user_frame.spsr_el1 = saved_pstate & SPSR_NZCV_MASK;

        // FP/SIMD state from the fpsimd_context record written at delivery,
        // straight into the live registers: nothing between here and the
        // eret touches them, and a context switch in between saves exactly
        // these values. A frame without the record (a handler that rewrote
        // __reserved) leaves the handler's registers in place.
        {
            let o = RESERVED_OFFSET;
            let magic = u32::from_le_bytes(buf[o..o + 4].try_into().unwrap());
            let size  = u32::from_le_bytes(buf[o + 4..o + 8].try_into().unwrap()) as usize;
            if magic == FPSIMD_MAGIC && size == FPSIMD_SIZE {
                let mut fp = FpBuf([0u8; 528]);
                fp.0[..512].copy_from_slice(&buf[o + 16..o + 16 + 512]);
                fp.0[512..516].copy_from_slice(&buf[o + 8..o + 12]);
                fp.0[516..520].copy_from_slice(&buf[o + 12..o + 16]);
                unsafe { fpsimd_load_live(fp.0.as_ptr()); }
            }
        }

        // Restore the pre-handler signal mask from uc_sigmask.
        let saved_mask =
            u64::from_le_bytes(buf[SIGMASK_OFFSET..SIGMASK_OFFSET+8].try_into().unwrap());
        {
            let mut rq = super::super::RUN_QUEUE.lock();
            if let Some(idx) = rq.find_pid_idx(pid) {
                if let Some(t) = rq.get_mut(idx) {
                    t.set_signal_mask(saved_mask);
                    t.sig_kick();
                }
            }
        }
    }
}

// ── x86-64 rt_sigframe layout ─────────────────────────────────────────────────
#[cfg(target_arch = "x86_64")]
mod x86_64 {
    use crate::context::UserFrame;

    // Offsets within our kernel-internal `rt_sigframe` (from the start of the
    // frame). This is not exposed to user code as a named type — only the
    // `siginfo_t`/`ucontext_t` sub-regions are, via pointers handed to the
    // handler in rsi/rdx — but it is laid out to match the field offsets of
    // musl's `ucontext`/`mcontext`/`siginfo` (src/header/signal/linux.rs),
    // which mirror the real Linux/glibc x86-64 ABI.
    //
    // [  0 ..   8)  pretcode                  (popped by the handler's `ret`)
    // [  8 ..  16)  uc.uc_flags
    // [ 16 ..  24)  uc.uc_link
    // [ 24 ..  48)  uc.uc_stack                (stack_t: sp, flags, pad, size)
    // [ 48 .. 232)  uc.uc_mcontext.gregs[23]    (REG_R8 .. REG_CR2, 8 bytes each)
    // [232 .. 240)  uc.uc_mcontext.fpregs       (-> the FXSAVE area below)
    // [240 .. 304)  uc.uc_mcontext.__private    (8 * 8, zeroed)
    // [304 .. 312)  uc.uc_sigmask
    // [312 .. 824)  uc.__private                (512 bytes, zeroed)
    // [824 .. 952)  info (the full 128-byte siginfo_t: si_signo, si_errno,
    //                      si_code, then the _sifields union from +16 —
    //                      si_pid, si_uid, si_status for _kill/_sigchld)

    const PRETCODE_OFFSET:  usize = 0;
    const UC_OFFSET:        usize = PRETCODE_OFFSET + 8;   // 8
    const STACK_OFFSET:     usize = UC_OFFSET + 16;         // 24
    const MCONTEXT_OFFSET:  usize = STACK_OFFSET + 24;      // 48
    const GREGS_OFFSET:     usize = MCONTEXT_OFFSET;        // 48
    const SIGMASK_OFFSET:   usize = MCONTEXT_OFFSET + 256;  // 304
    const INFO_OFFSET:      usize = UC_OFFSET + 816;        // 824
    // The full `siginfo_t` is 128 bytes on LP64 Linux. The frame used to
    // reserve only the leading 48 — enough for every field the kernel wrote
    // (si_status ends at 28) but not for a handler that copies `*info` by
    // value, which would take the tail out of whatever user stack happened to
    // sit above the frame. Reserving all 128 costs 80 bytes of user stack per
    // delivery and makes the region an actual siginfo_t.
    // [952 .. 968)  pad, so the area below is 16-byte aligned in user memory
    //               (the frame base is ≡ 8 mod 16, see prepare())
    // [968 ..1480)  FXSAVE area (x87/MMX/SSE state of the interrupted code);
    //               uc_mcontext.fpregs points at it, as on Linux.
    // Saved and restored for the same reason as the AArch64 fpsimd_context:
    // a handler uses xmm registers freely and nothing else preserves the
    // interrupted code's copies across it.
    const FPREGS_PTR_OFFSET: usize = MCONTEXT_OFFSET + 184; // 232
    const FPSTATE_OFFSET:    usize = 968;
    // [1480..1736) upper YMM halves (AVX), see CpuContext::ymmh
    const YMMH_OFFSET:       usize = FPSTATE_OFFSET + 512;  // 1480
    pub const SIGFRAME_SIZE: usize = YMMH_OFFSET + 256;     // 1736

    /// A 512-byte FXSAVE area. fxsave64/fxrstor64 #GP on an address that is
    /// not 16-byte aligned, and the kernel stack's alignment is not something
    /// to rely on (an `align(16)` local is only as aligned as the rsp the trap
    /// entry handed to Rust), so the area is carved out of a larger buffer at
    /// a runtime-aligned offset instead.
    struct FxArea { raw: [u8; 512 + 16] }
    impl FxArea {
        fn new() -> Self { FxArea { raw: [0u8; 512 + 16] } }
        fn off(&self) -> usize { (16 - (self.raw.as_ptr() as usize & 15)) & 15 }
        fn bytes(&self) -> &[u8] { let o = self.off(); &self.raw[o..o + 512] }
        fn bytes_mut(&mut self) -> &mut [u8] { let o = self.off(); &mut self.raw[o..o + 512] }
    }

    extern "C" {
        /// fxsave64 / fxrstor64 of the live state (sched/src/context.rs).
        fn fpu_save_live(area: *mut u8);
        fn fpu_load_live(area: *const u8);
        fn ymmh_save_live(buf: *mut u8);
        fn ymmh_load_live(buf: *const u8);
    }

    // gregs[] indices — Linux REG_* enum order for x86-64.
    const REG_R8: usize = 0; const REG_R9: usize = 1; const REG_R10: usize = 2; const REG_R11: usize = 3;
    const REG_R12: usize = 4; const REG_R13: usize = 5; const REG_R14: usize = 6; const REG_R15: usize = 7;
    const REG_RDI: usize = 8; const REG_RSI: usize = 9; const REG_RBP: usize = 10; const REG_RBX: usize = 11;
    const REG_RDX: usize = 12; const REG_RAX: usize = 13; const REG_RCX: usize = 14; const REG_RSP: usize = 15;
    const REG_RIP: usize = 16; const REG_EFL: usize = 17; const REG_CSGSFS: usize = 18;

    fn greg_off(i: usize) -> usize { GREGS_OFFSET + i * 8 }

    /// Allowed user-restorable RFLAGS bits on sigreturn: CF/PF/AF/ZF/SF/TF/DF/OF
    /// plus RF and AC. IOPL, NT, IF and the system flags are deliberately
    /// excluded — a forged value on the user-writable signal stack must not be
    /// able to disable interrupts or escalate I/O privilege.
    const SAFE_RFLAGS_MASK: u64 = 0x0_0004_0DD5;
    const RFLAGS_FIXED: u64 = 0x202; // reserved bit 1 + IF

    /// Flip to `true` to trace every x86-64 signal-frame construction over the
    /// serial console. Prints, per delivery: the signal number, the user rsp
    /// the frame is built below, the frame base, the rsp→frame gap (must be
    /// ≥ 128 + SIGFRAME_SIZE once the red zone is reserved), and the rax being
    /// captured into uc_mcontext.gregs — which is the interrupted syscall's
    /// *result*, and must never be the syscall number. Left in, and left off:
    /// this is the evidence path for both the red-zone reservation and the
    /// return-value publication in arch/x86_64/src/syscall.rs step 7b.
    const SIGFRAME_TRACE: bool = false;

    fn trace_frame(sig: u32, old_sp: usize, frame: usize, rax: u64) {
        extern "C" { fn arch_serial_putc(c: u8); }
        fn put(s: &str) { for &b in s.as_bytes() { unsafe { arch_serial_putc(b); } } }
        fn hex(mut v: u64) {
            put("0x");
            if v == 0 { put("0"); return; }
            let mut d = [0u8; 16];
            let mut n = 0;
            while v > 0 { d[n] = b"0123456789abcdef"[(v & 0xf) as usize]; n += 1; v >>= 4; }
            for i in (0..n).rev() { unsafe { arch_serial_putc(d[i]); } }
        }
        put("[SIGFRAME] sig="); hex(sig as u64);
        put(" rsp=");           hex(old_sp as u64);
        put(" frame=");         hex(frame as u64);
        put(" gap=");           hex(old_sp.saturating_sub(frame) as u64);
        put(" saved_rax=");     hex(rax);
        put("\n");
    }

    /// Write an x86-64 `rt_sigframe` onto the user stack and redirect the
    /// kernel's `UserFrame` to invoke `handler(sig, &siginfo, &ucontext)`.
    ///
    /// Builds the frame in a kernel buffer and writes it page-by-page via the
    /// TGID leader's address space, mirroring the AArch64 `prepare()` above.
    pub fn prepare(
        frame_ptr:    usize,
        sig:          u32,
        handler:      usize,
        restorer:     usize,
        old_mask:     u64,
        action_flags: u32,
        info:         crate::task::SigInfo,
    ) -> bool {
        let user_frame = unsafe { &mut *(frame_ptr as *mut UserFrame) };

        // Compute new SP below the current user SP. The handler is entered
        // as if `call handler` had just executed (rsp points at pretcode),
        // so rsp % 16 must equal 8, not 0.
        //
        // RED ZONE: the x86-64 System V ABI reserves the 128 bytes below rsp
        // for the interrupted function's own use — leaf functions keep live
        // locals and spills there without adjusting rsp, so that memory is not
        // dead, it is in use. Building the signal frame at rsp therefore
        // overwrites up to 128 bytes of live user data every time a signal is
        // delivered outside an alt-stack. Linux's `get_sigframe()` subtracts
        // the red zone for exactly this reason; we did not, which is why
        // x86-64 saw intermittent user-mode faults through corrupted pointers
        // in signal-heavy workloads (a shell reaping a pipeline takes a
        // SIGCHLD per member) while AArch64 — which has no red zone — never
        // did. `SA_ONSTACK` delivery onto a *fresh* alt-stack needs no such
        // reservation, but sigframe_base_sp() also returns the current rsp for
        // the nested-signal case, so subtract unconditionally: 128 wasted
        // bytes on an alt-stack is harmless, skipping them is not.
        const RED_ZONE: usize = 128;
        let old_sp = user_frame.rsp as usize;
        let base_sp = match super::sigframe_base_sp(old_sp, action_flags).checked_sub(RED_ZONE) {
            Some(p) => p,
            None    => return false,
        };
        let aligned = match base_sp.checked_sub(SIGFRAME_SIZE) {
            Some(p) => p & !15usize,
            None    => return false,
        };
        if aligned < 16 { return false; }
        let new_sp = aligned - 8;
        if new_sp >= 0x0000_8000_0000_0000 { return false; }

        let mut buf = [0u8; SIGFRAME_SIZE]; // on the stack: a signal must not need heap memory

        // pretcode — popped by the handler's implicit `ret`.
        buf[PRETCODE_OFFSET..PRETCODE_OFFSET + 8]
            .copy_from_slice(&(restorer as u64).to_le_bytes());

        // siginfo: si_signo/si_code/si_pid/si_uid/si_status.
        super::write_siginfo(&mut buf, INFO_OFFSET, sig, info);

        // uc_sigmask (restored on sigreturn).
        buf[SIGMASK_OFFSET..SIGMASK_OFFSET + 8]
            .copy_from_slice(&old_mask.to_le_bytes());

        // uc_mcontext.gregs: save current user register state.
        let wreg = |buf: &mut [u8], i: usize, v: u64| {
            let o = greg_off(i);
            buf[o..o + 8].copy_from_slice(&v.to_le_bytes());
        };
        wreg(&mut buf, REG_R8,  user_frame.r8);
        wreg(&mut buf, REG_R9,  user_frame.r9);
        wreg(&mut buf, REG_R10, user_frame.r10);
        wreg(&mut buf, REG_R11, user_frame.r11);
        wreg(&mut buf, REG_R12, user_frame.r12);
        wreg(&mut buf, REG_R13, user_frame.r13);
        wreg(&mut buf, REG_R14, user_frame.r14);
        wreg(&mut buf, REG_R15, user_frame.r15);
        wreg(&mut buf, REG_RDI, user_frame.rdi);
        wreg(&mut buf, REG_RSI, user_frame.rsi);
        wreg(&mut buf, REG_RBP, user_frame.rbp);
        wreg(&mut buf, REG_RBX, user_frame.rbx);
        wreg(&mut buf, REG_RDX, user_frame.rdx);
        wreg(&mut buf, REG_RAX, user_frame.rax);
        wreg(&mut buf, REG_RCX, user_frame.rcx);
        wreg(&mut buf, REG_RSP, user_frame.rsp);
        wreg(&mut buf, REG_RIP, user_frame.rip);
        wreg(&mut buf, REG_EFL, user_frame.rflags);
        wreg(&mut buf, REG_CSGSFS, user_frame.cs);

        // x87/SSE state of the interrupted code (the kernel is soft-float,
        // so the live FPU state is the user thread's).
        {
            let mut fx = FxArea::new();
            unsafe { fpu_save_live(fx.bytes_mut().as_mut_ptr()); }
            buf[FPSTATE_OFFSET..FPSTATE_OFFSET + 512].copy_from_slice(fx.bytes());
            unsafe { ymmh_save_live(buf[YMMH_OFFSET..YMMH_OFFSET + 256].as_mut_ptr()); }
            buf[FPREGS_PTR_OFFSET..FPREGS_PTR_OFFSET + 8]
                .copy_from_slice(&((new_sp + FPSTATE_OFFSET) as u64).to_le_bytes());
        }

        // Prefault any lazy stack pages and write via TGID leader's address
        // space, exactly as the AArch64 path does — under the
        // per-address-space lock (see that path's comment).
        if !super::write_frame(new_sp, &buf) { return false; }

        if SIGFRAME_TRACE { trace_frame(sig, old_sp, new_sp, user_frame.rax); }

        // Redirect UserFrame to the signal handler.
        // x86-64 signal calling convention (matches Linux):
        //   rdi = signum, rsi = &siginfo, rdx = &ucontext,
        //   rip = handler, rsp = new_sp (-> [rsp] = pretcode = restorer).
        // cs/ss are left untouched — never take a ring level from user data.
        user_frame.rdi    = sig as u64;
        user_frame.rsi    = (new_sp + INFO_OFFSET) as u64;
        user_frame.rdx    = (new_sp + UC_OFFSET) as u64;
        user_frame.rip    = handler as u64;
        user_frame.rsp    = new_sp as u64;
        // rax = 0 on handler entry, exactly as Linux's setup_rt_frame does:
        // in the variadic ABI al carries the number of vector registers used,
        // so a handler declared without a prototype reads it. The real rax was
        // captured into uc_mcontext.gregs above and comes back on sigreturn.
        user_frame.rax    = 0;
        // DF, RF and TF of the interrupted code are not the handler's (Linux `handle_signal`).
        user_frame.rflags &= !0x1_0500;

        true
    }

    /// Restore user context from the saved `rt_sigframe` on the user stack.
    ///
    /// Called during `rt_sigreturn`. `__restore_rt`'s `mov rax,15; syscall`
    /// runs after the handler's `ret` already popped `pretcode`, so the user
    /// rsp captured in the `UserFrame` is 8 bytes above the frame base.
    pub fn restore(frame_ptr: usize, pid: u32) {
        let user_frame = unsafe { &mut *(frame_ptr as *mut UserFrame) };

        let sigframe_virt = (user_frame.rsp as usize).wrapping_sub(8);

        let mut buf = [0u8; SIGFRAME_SIZE]; // on the stack: a signal must not need heap memory

        if !super::super::uaccess::read_bytes(sigframe_virt, &mut buf) { super::super::exit_group_signal(super::SIGSEGV); }

        let rreg = |buf: &[u8], i: usize| -> u64 {
            let o = greg_off(i);
            u64::from_le_bytes(buf[o..o + 8].try_into().unwrap())
        };
        user_frame.r8  = rreg(&buf, REG_R8);
        user_frame.r9  = rreg(&buf, REG_R9);
        user_frame.r10 = rreg(&buf, REG_R10);
        user_frame.r11 = rreg(&buf, REG_R11);
        user_frame.r12 = rreg(&buf, REG_R12);
        user_frame.r13 = rreg(&buf, REG_R13);
        user_frame.r14 = rreg(&buf, REG_R14);
        user_frame.r15 = rreg(&buf, REG_R15);
        user_frame.rdi = rreg(&buf, REG_RDI);
        user_frame.rsi = rreg(&buf, REG_RSI);
        user_frame.rbp = rreg(&buf, REG_RBP);
        user_frame.rbx = rreg(&buf, REG_RBX);
        user_frame.rdx = rreg(&buf, REG_RDX);
        user_frame.rax = rreg(&buf, REG_RAX);
        user_frame.rcx = rreg(&buf, REG_RCX);
        user_frame.rsp = rreg(&buf, REG_RSP);
        user_frame.rip = rreg(&buf, REG_RIP);
        // cs/ss are NOT restored from user-writable memory (see prepare()).
        let saved_efl = rreg(&buf, REG_EFL);
        user_frame.rflags = (saved_efl & SAFE_RFLAGS_MASK) | RFLAGS_FIXED;

        // x87/SSE state from the FXSAVE area written at delivery, straight
        // into the live FPU (nothing before the return to user touches it; a
        // context switch in between saves exactly this). A NULL fpregs means
        // the handler asked for no FP restore. MXCSR comes from user-writable
        // memory and a reserved bit set there would #GP the fxrstor64 in the
        // kernel, so it is masked with the CPU's own MXCSR_MASK first.
        let fpregs = u64::from_le_bytes(
            buf[FPREGS_PTR_OFFSET..FPREGS_PTR_OFFSET + 8].try_into().unwrap());
        if fpregs != 0 {
            let mut live = FxArea::new();
            unsafe { fpu_save_live(live.bytes_mut().as_mut_ptr()); }
            let mut mask = u32::from_le_bytes(live.bytes()[28..32].try_into().unwrap());
            if mask == 0 { mask = 0xFFBF; }
            let mut fx = FxArea::new();
            fx.bytes_mut().copy_from_slice(&buf[FPSTATE_OFFSET..FPSTATE_OFFSET + 512]);
            let mxcsr = u32::from_le_bytes(fx.bytes()[24..28].try_into().unwrap()) & mask;
            fx.bytes_mut()[24..28].copy_from_slice(&mxcsr.to_le_bytes());
            unsafe { fpu_load_live(fx.bytes().as_ptr()); }
            unsafe { ymmh_load_live(buf[YMMH_OFFSET..YMMH_OFFSET + 256].as_ptr()); }
        }

        // Restore the pre-handler signal mask from uc_sigmask.
        let saved_mask =
            u64::from_le_bytes(buf[SIGMASK_OFFSET..SIGMASK_OFFSET+8].try_into().unwrap());
        {
            let mut rq = super::super::RUN_QUEUE.lock();
            if let Some(idx) = rq.find_pid_idx(pid) {
                if let Some(t) = rq.get_mut(idx) {
                    t.set_signal_mask(saved_mask);
                    t.sig_kick();
                }
            }
        }
    }
}
