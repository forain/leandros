//! Core dumps, the scheduler's part: when one is made, the other threads held still meanwhile, their registers.
//! The file itself is written by the kernel crate (`syscall/coredump.rs`), through [`set_hook`].
//!
//! A dump is made by the thread that a fatal signal hit, in [`before_exit`], after it has claimed the end of its process and
//! before it does anything about it. The hold that makes the claim also names it as the dumper ([`claimed`], `Task::core_by`): with
//! `sched.killunwind=1` the others would end themselves from there on. From the claim on no other thread of the process gets back to user mode (it parks, see
//! `signal::deliver_pending_signals`, or with `sched.killunwind=1` waits at the head of `exit`), so once none of them is on a CPU the memory stands still, and the registers of each
//! are in the frame at the top of its kernel stack.
//!
//! A process that shares the memory without being a thread of this one (`CLONE_VM` alone, `vfork`) is not stopped, as on today's
//! Linux: the file may then show memory at slightly different times.
//!
//! The process counts as killed meanwhile, but the dumping thread has to wait for a disk and for locks as if it were not:
//! for it only a SIGKILL counts ([`interrupted`]).

use alloc::vec::Vec;
use core::sync::atomic::{AtomicPtr, Ordering};
use spin::Mutex;

use crate::context::UserFrame;
use crate::runqueue::RunQueue;
use crate::task::{Pid, SigInfo, Task, TaskState, RLIMIT_CORE};
use crate::{signal, KERNEL_STACK_SIZE, MAX_CPUS, RUN_QUEUE};

/// Set in `Task::term_signal`: the end by that signal left a core file (`WCOREDUMP`).
pub(crate) const DUMPED: u8 = 0x80;
/// Below this limit Linux makes no file (`min_coredump`).
const MIN_LIMIT: u64 = 4096;
/// How long the other threads may take to leave their CPUs. After that the file is written all the same: a thread that still
/// runs then is left out ([`thread_state`]) and may change memory meanwhile.
const QUIESCE_NS: u64 = 2_000_000_000;

#[cfg(target_arch = "x86_64")]
pub const NREGS: usize = 27;
#[cfg(target_arch = "aarch64")]
pub const NREGS: usize = 34;
#[cfg(target_arch = "x86_64")]
pub const FPREGS: usize = 512;
#[cfg(target_arch = "aarch64")]
pub const FPREGS: usize = 528;

/// One thread, as the notes of a core file want it.
pub struct ThreadState {
    pub pid: Pid,
    /// `user_regs_struct` (x86_64) or `user_pt_regs` (aarch64).
    pub regs: [u64; NREGS],
    /// `user_fpregs_struct` or `user_fpsimd_state`.
    pub fp: [u8; FPREGS],
    pub tls: u64,
    pub sigpend: u64,
    pub sighold: u64,
    pub user_ns: u64,
    pub sys_ns: u64,
}

/// `write(signo, info, limit)` writes the file; true if there is one.
pub type Hook = fn(u32, SigInfo, u64) -> bool;
static HOOK: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());
pub fn set_hook(f: Hook) { HOOK.store(f as *mut (), Ordering::Release); }

// ── /proc/sys/kernel/core_pattern ────────────────────────────────────────────

/// Linux's CORENAME_MAX_SIZE.
pub const PATTERN_MAX: usize = 128;
static PATTERN: Mutex<([u8; PATTERN_MAX], usize)> = Mutex::new({
    let mut p = [0u8; PATTERN_MAX];
    p[0] = b'c'; p[1] = b'o'; p[2] = b'r'; p[3] = b'e';
    (p, 4)
});
pub fn pattern() -> ([u8; PATTERN_MAX], usize) { *PATTERN.lock() }
/// EINVAL for a pipe to a program: that does not exist here, and a pattern that is taken but makes no file would hide it.
pub fn set_pattern(p: &[u8]) -> isize {
    let n = p.iter().position(|&c| c == 0 || c == b'\n').unwrap_or(p.len());
    let p = &p[..n];
    if p.first() == Some(&b'|') || n >= PATTERN_MAX { return -22; }
    let mut t = PATTERN.lock();
    t.0[..n].copy_from_slice(p);
    t.1 = n;
    0
}

// ── The dump ─────────────────────────────────────────────────────────────────

/// Under RUN_QUEUE: does `pid`, a thread of the process led by `leader`, write a core file now?
#[inline]
pub(crate) fn is_dumper(leader: &Task, pid: Pid) -> bool { leader.core_by == pid && pid != 0 }

/// Under RUN_QUEUE: does a SIGKILL end the dump of process `tgid`? It may have been queued on any thread.
#[cold]
pub(crate) fn interrupted(rq: &RunQueue, tgid: Pid) -> bool {
    let kill = 1u64 << (signal::SIGKILL - 1);
    rq.find_pid(tgid).map_or(true, |l| l.shared_signal_pending & kill != 0)
        || rq.thread_slots(tgid).any(|i| rq.get(i).is_some_and(|t| t.tgid == tgid && t.signal_pending & kill != 0))
}

/// Under RUN_QUEUE: does `pid`, which ends itself with its process (`killunwind`), have to stay until the core file has its
/// registers (Linux `coredump_task_exit`)?
#[inline]
pub(crate) fn holds(rq: &RunQueue, tgid: Pid, pid: Pid) -> bool {
    rq.find_pid(tgid).is_some_and(|l| l.core_by != 0 && l.core_by != pid && l.group_dying != 0
        // Not for a writer that has left in some other way.
        && rq.find_pid(l.core_by).is_some_and(|w| w.tgid == tgid && !w.exiting))
}

/// Sleep while [`holds`] is true for the calling thread.
#[cold]
pub(crate) fn wait_while_held(tgid: Pid) {
    let me = crate::current_pid();
    let tag = crate::PollTag::keyed(&[crate::poll_key(crate::poll_class::GROUP_EXIT, tgid)], 0);
    while holds(&RUN_QUEUE.lock(), tgid, me) {
        // The end of the dump wakes it.
        crate::block_on_poll_prepare_tag(crate::monotonic_ns().saturating_add(1_000_000_000), &tag);
        if holds(&RUN_QUEUE.lock(), tgid, me) { crate::block_on_poll_commit(); } else { crate::block_on_poll_cancel(); }
    }
}

/// Under RUN_QUEUE: may `pid` leave a core file when `signo` ends its process?
fn wanted(rq: &RunQueue, pid: Pid, signo: u32) -> bool {
    if signo == 0 || signo > 64 || signal::SIG_COREDUMP & 1 << (signo - 1) == 0 || HOOK.load(Ordering::Relaxed).is_null() { return false; }
    let Some(t) = rq.find_pid(pid) else { return false };
    let Some(l) = rq.find_pid(t.tgid) else { return false };
    // What the process may not show to its own user does not go into a file of that user (Linux: suid_dumpable = 0).
    !(t.kthread || t.exiting || t.address_space.is_none() && l.address_space.is_none())
        && l.dumpable && l.rlimits[RLIMIT_CORE][0] >= MIN_LIMIT
}

/// `pid` has just claimed the end of its process because of `signo`, in this hold of RUN_QUEUE. If a core file may come, the
/// others stay from here on, until [`before_exit`] or [`release`].
pub(crate) fn claimed(rq: &mut RunQueue, pid: Pid, signo: u32) {
    if !wanted(rq, pid, signo) { return; }
    let Some(tgid) = rq.find_pid(pid).map(|t| t.tgid) else { return };
    if let Some(l) = rq.find_pid_mut(tgid) { l.core_by = pid; }
}

/// Under RUN_QUEUE: a SIGKILL has been queued for `pid` or its process. If a core file is being written there, its writer has to
/// look for the kill; the signal itself may have gone to another thread. True: it was asleep.
pub(crate) fn wake_dumper(rq: &mut RunQueue, pid: Pid) -> bool {
    let Some(tgid) = rq.find_pid(pid).map(|t| t.tgid) else { return false };
    let by = rq.find_pid(tgid).map_or(0, |l| l.core_by);
    if by == 0 { return false; }
    let Some(t) = rq.find_pid_mut(by).filter(|t| t.state == TaskState::Blocked) else { return false };
    t.set_state(TaskState::Ready);
    true
}

/// The calling thread writes no core file (any more): the others may go. `done`: there is a file, by `signo`.
fn finish(done: Option<u32>) {
    let pid = crate::current_pid();
    let tgid = {
        let mut rq = RUN_QUEUE.lock();
        let Some(tgid) = rq.find_pid(pid).map(|t| t.tgid) else { return };
        if !rq.find_pid(tgid).is_some_and(|l| is_dumper(l, pid)) { return; }
        if let Some(signo) = done {
            for i in rq.thread_slots(tgid) {
                if let Some(t) = rq.get_mut(i) { if t.tgid == tgid { t.term_signal = signo as u8 | DUMPED; } }
            }
        }
        if let Some(l) = rq.find_pid_mut(tgid) { l.core_by = 0; }
        tgid
    };
    if crate::killunwind::ever_on() { crate::wake_poll_key(crate::poll_key(crate::poll_class::GROUP_EXIT, tgid)); }
}

/// The calling thread ends its process now; nobody waits for a core file of it any more.
pub(crate) fn release() { finish(None) }

/// The current thread is about to end its process because of `signo`: write a core file first, if that signal, the process and
/// its RLIMIT_CORE ask for one.
pub(crate) fn before_exit(signo: u32) {
    if signo == 0 || signo > 64 || signal::SIG_COREDUMP & 1 << (signo - 1) == 0 { return; }
    let hook = HOOK.load(Ordering::Acquire);
    // Not from an interrupt stack or under a spin lock.
    if hook.is_null() || !crate::irqctx::can_sleep() { return; }
    let pid = crate::current_pid();
    if pid == 0 { return; }
    // The file is made without a Landlock check, so a confined thread leaves none.
    if crate::landlock::confined() { return; }
    let (tgid, limit, info) = {
        let mut rq = RUN_QUEUE.lock();
        let Some(tgid) = rq.find_pid(pid).map(|t| t.tgid) else { return };
        // Claimed already as a rule, with the signal. Another thread's end of the process or `execve` makes no core file.
        if !rq.find_pid(tgid).is_some_and(|l| is_dumper(l, pid)) {
            if !wanted(&rq, pid, signo) { return; }
            crate::claim_fatal_signal_locked(&mut rq, pid, signo);
        }
        let Some(l) = rq.find_pid(tgid).filter(|l| is_dumper(l, pid)) else { return };
        let limit = l.rlimits[RLIMIT_CORE][0];
        let Some(t) = rq.find_pid(pid) else { return };
        (tgid, limit, t.signal_info[signo as usize - 1])
    };
    quiesce(tgid, pid);
    // SAFETY: only `set_hook` stores there.
    let write: Hook = unsafe { core::mem::transmute(hook) };
    let done = !signal::fatal_signal_pending() && write(signo, info, limit);
    finish(done.then_some(signo));
}

/// Until no other thread of `tgid` can run user code: each is asleep in the kernel, parked or gone.
fn quiesce(tgid: Pid, me: Pid) {
    let end = crate::monotonic_ns().saturating_add(QUIESCE_NS);
    loop {
        let (mut busy, mut kick) = (false, [false; MAX_CPUS]);
        {
            let rq = RUN_QUEUE.lock();
            for i in rq.thread_slots(tgid) {
                let Some(t) = rq.get(i) else { continue };
                if t.tgid != tgid || t.pid == me { continue; }
                t.sig_kick();
                let cpu = t.on_cpu();
                if let Some(c) = cpu { if c < MAX_CPUS { kick[c] = true; } }
                busy |= cpu.is_some() || matches!(t.state, TaskState::Ready | TaskState::Running);
            }
        }
        for c in 0..MAX_CPUS { if kick[c] { crate::trigger_preempt(c); } }
        // In any case once: the sleep also stores this thread's own registers.
        crate::kthread::msleep(1);
        if !busy || crate::monotonic_ns() >= end || signal::fatal_signal_pending() { return; }
    }
}

/// The threads of the current process, the current one first. None without memory. Only while its core file is written.
pub fn threads() -> Option<Vec<Pid>> {
    let (me, tgid) = (crate::current_pid(), crate::current_tgid());
    let mut v = Vec::new();
    loop {
        let n = crate::thread_count(tgid) as usize + 8;
        v.try_reserve(n).ok()?;
        v.clear();
        v.push(me);
        let rq = RUN_QUEUE.lock();
        let mut fits = true;
        for i in rq.thread_slots(tgid) {
            let Some(t) = rq.get(i) else { continue };
            if t.tgid != tgid || t.pid == me || t.state == TaskState::Zombie || t.kernel_stack == 0 { continue; }
            if v.len() == v.capacity() { fits = false; break; }
            v.push(t.pid);
        }
        if fits { return Some(v); }
    }
}

/// Until when [`thread_state`] waits, for all threads of one file.
pub fn state_deadline() -> u64 { crate::monotonic_ns().saturating_add(QUIESCE_NS) }

/// Registers of `pid`, one of [`threads`]. One that is on a CPU just now, because a wait in the kernel ended, is waited for until
/// `end`. None: it has gone or still runs.
pub fn thread_state(pid: Pid, end: u64) -> Option<ThreadState> {
    let me = crate::current_pid();
    let tgid = crate::current_tgid();
    let rq = loop {
        let rq = RUN_QUEUE.lock();
        let t = rq.find_pid(pid).filter(|t| t.tgid == tgid && t.kernel_stack != 0 && t.state != TaskState::Zombie)?;
        if pid == me || t.on_cpu().is_none() { break rq; }
        drop(rq);
        if crate::monotonic_ns() >= end || signal::fatal_signal_pending() { return None; }
        crate::kthread::msleep(1);
    };
    let t = rq.find_pid(pid)?;
    // Both entry stubs build the frame there, for a system call as for a fault or an interrupt.
    let f = unsafe { &*((t.kernel_stack + KERNEL_STACK_SIZE - UserFrame::ON_STACK) as *const UserFrame) };
    let nr = if pid == me { crate::NO_SYSCALL } else { t.sc_saved_nr() };
    #[cfg(target_arch = "x86_64")]
    let regs = {
        // Inside a call Linux shows its number as orig_rax and -ENOSYS as the result so far, else -1.
        let (orig, rax) = if nr == crate::NO_SYSCALL { (u64::MAX, f.rax) } else { (nr as u64, -38i64 as u64) };
        [f.r15, f.r14, f.r13, f.r12, f.rbp, f.rbx, f.r11, f.r10, f.r9, f.r8, rax, f.rcx, f.rdx, f.rsi, f.rdi, orig, f.rip,
         0x33, f.rflags, f.rsp, 0x2b, t.ctx.fs_base, t.ctx.gs_base, 0, 0, 0, 0]
    };
    #[cfg(target_arch = "aarch64")]
    let regs = {
        let _ = nr;
        let mut r = [0u64; NREGS];
        r[..31].copy_from_slice(&f.x);
        r[31] = f.sp_el0;
        r[32] = f.elr_el1;
        r[33] = f.spsr_el1;
        r
    };
    #[cfg(target_arch = "x86_64")]
    let (fp, tls) = (t.ctx.fpu, t.ctx.fs_base);
    #[cfg(target_arch = "aarch64")]
    let (fp, tls) = {
        let mut b = [0u8; FPREGS];
        b[..512].copy_from_slice(&t.ctx.vregs);
        b[512..516].copy_from_slice(&(t.ctx.fpsr as u32).to_ne_bytes());
        b[516..520].copy_from_slice(&(t.ctx.fpcr as u32).to_ne_bytes());
        (b, t.ctx.tpidr_el0)
    };
    let (cpu, sys) = (t.cpu_ns(), t.sys_ns());
    Some(ThreadState { pid, regs, fp, tls, sigpend: t.signal_pending, sighold: t.signal_mask, user_ns: cpu.saturating_sub(sys), sys_ns: sys })
}
