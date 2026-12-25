//! ptrace(2): one thread watches another and may change its registers and memory. What strace and gdb need. Reference: Linux `kernel/ptrace.c`, `kernel/signal.c`, `security/yama/yama_lsm.c`.
//!
//! The tracee side is `Task::ptrace`, one box that names the tracer *thread*. All of it is read and written under RUN_QUEUE;
//! user memory is copied with no lock held. A trace stop is `TaskState::Stopped` with [`Link::stopped`] set: SIGCONT and the
//! cgroup thaw leave such a thread alone, SIGKILL and a group kill end the stop. The tracer looks at a tracee only when it is
//! stopped *and* off its CPU: only then its saved registers are complete.
//!
//! Off unless the command line has `yama.ptrace_scope=<0-3>`: without it ptrace(2) answers ENOSYS and nobody is ever linked.

use core::sync::atomic::{AtomicU8, Ordering};
use alloc::boxed::Box;

use super::runqueue::RunQueue;
use super::task::{Pid, SigInfo, Task, TaskState};
use super::{WaitTry, RUN_QUEUE};
use crate::context::UserFrame;
use crate::signal::{SIGKILL, SIGSTOP};
#[cfg(target_arch = "x86_64")]
use crate::signal::RESTART_NOHAND;

const EPERM: isize = -1;
const ESRCH: isize = -3;
const EINTR: isize = -4;
const EIO: isize = -5;
const ENOMEM: isize = -12;
const EFAULT: isize = -14;
const EINVAL: isize = -22;
const ENOSPC: isize = -28;
const ENOSYS: isize = -38;

/// The kernel's own answers of an interrupted system call (`syscall_dispatch`), as a tracer sees them.
#[cfg(target_arch = "x86_64")]
const ERESTARTSYS: isize = -512;
#[cfg(target_arch = "x86_64")]
const ERESTARTNOHAND: isize = -514;
#[cfg(target_arch = "x86_64")]
const ERESTART_RESTARTBLOCK: isize = -516;
#[cfg(target_arch = "x86_64")]
const RESTART_SYSCALL: u64 = 219;

const SIGTRAP: u32 = 5;
const CAP_SYS_PTRACE: u32 = 19;

// ── Switch ───────────────────────────────────────────────────────────────────

/// `yama.ptrace_scope` + 1; 0 = ptrace(2) does not exist.
static SCOPE: AtomicU8 = AtomicU8::new(0);

/// Read `yama.ptrace_scope=` from the command line, before the first user process. The last one counts.
pub fn init(cmdline: &str) {
    for w in cmdline.split_whitespace() {
        let Some(v) = w.strip_prefix("yama.ptrace_scope=") else { continue };
        if let Ok(n @ 0..=3) = v.parse::<u8>() { SCOPE.store(n + 1, Ordering::Release); }
    }
}

#[inline]
pub fn enabled() -> bool { SCOPE.load(Ordering::Relaxed) != 0 }

// ── State ────────────────────────────────────────────────────────────────────

/// `SeccompSlot::trace` bits.
pub const TRACED: u32 = 1;
pub const SYSCALLS: u32 = 2;
/// The tracer asked for one instruction (PTRACE_SINGLESTEP). [`Link::step`] says whether the CPU is asked for it.
pub const STEP: u32 = 4;

const O_TRACESYSGOOD: u32 = 1;
const O_TRACEFORK: u32 = 1 << EV_FORK;
const O_TRACEVFORK: u32 = 1 << EV_VFORK;
const O_TRACECLONE: u32 = 1 << EV_CLONE;
const O_TRACEEXEC: u32 = 1 << EV_EXEC;
const O_TRACEVFORKDONE: u32 = 1 << EV_VFORK_DONE;
const O_TRACEEXIT: u32 = 1 << EV_EXIT;
const O_EXITKILL: u32 = 1 << 20;
const O_ALL: u32 = O_TRACESYSGOOD | O_TRACEFORK | O_TRACEVFORK | O_TRACECLONE | O_TRACEEXEC | O_TRACEVFORKDONE | O_TRACEEXIT
    | O_EXITKILL;

/// Events, `PTRACE_EVENT_*`. The option of an event is `1 << event`.
const EV_FORK: u32 = 1;
const EV_VFORK: u32 = 2;
const EV_CLONE: u32 = 3;
const EV_EXEC: u32 = 4;
const EV_VFORK_DONE: u32 = 5;
const EV_EXIT: u32 = 6;
const EV_STOP: u32 = 128;

/// Where a stop is: outside of a system call, at its entry, somewhere inside (an event), at its exit.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase { None, Entry, Inside, Exit }

/// The system call number shown where there is no call.
const NO_CALL: u64 = u64::MAX;

/// What the tracer was allowed to do when it attached (Linux `ptracer_cred`): a later change of its credentials gives it nothing.
#[derive(Clone)]
struct TracerCred { ns: crate::ns::NsRef, euid: u32, caps: u64 }

impl TracerCred {
    fn of(t: &Task) -> Self { TracerCred { ns: t.userns.clone(), euid: t.euid, caps: t.caps[0] } }
    fn capable(&self, ns: crate::ns::NsId) -> bool {
        crate::caps::capable_snap(self.ns.id(), self.euid, self.caps, ns, CAP_SYS_PTRACE)
    }
}

/// The tracee's half of a trace relation. Kept after the end of the relation (`tracer` = 0) until the next one or the task's end:
/// the thread may still be on its way out of a stop.
pub struct Link {
    tracer: Pid,
    seized: bool,
    options: u32,
    cred: Option<TracerCred>,
    /// In a trace stop. Cleared by whoever ends it, together with the state change.
    stopped: bool,
    /// That stop is the last word of a thread whose process ends ([`dying_event`]).
    dying: bool,
    /// The stop was ended by a kill.
    killed: bool,
    /// The tracer has been told of this stop by wait.
    reported: bool,
    /// PTRACE_LISTEN: stopped, but not at the tracer's disposal.
    listening: bool,
    /// Trap (EVENT_STOP) at the next return to user mode: INTERRUPT, SIGCONT, a seized new child.
    trap: bool,
    /// Bits 8..16 of the wait status and, above them, the event.
    code: u32,
    msg: u64,
    info: Option<(u32, SigInfo)>,
    phase: Phase,
    /// The system call number (Linux `orig_rax`, `syscallno`), which the tracer may change.
    nr: u64,
    /// x86_64: rax as shown before the call has a result; the result, if the tracer cancels the call.
    ret: u64,
    frame: usize,
    /// The CPU is asked to trap after the next instruction: x86_64 TF in the saved frame; aarch64 SPSR.SS there, and
    /// MDSCR_EL1.SS while the thread is in user mode.
    step: bool,
    /// The SIGTRAP pending on the thread reports a step. It is for a tracer only.
    step_sig: bool,
    resume_sig: u32,
    /// A running execve: the caller's thread id before it (a non-leader gets its leader's) and the number of the call.
    exec: (Pid, u32),
    /// After the tracee's death, in the tracer's `dead_tracees`.
    dead: (Pid, Pid, super::ExitStatus),
    next: Option<Box<Link>>,
}

impl Link {
    fn try_new() -> Option<Box<Link>> {
        let mut v = alloc::vec::Vec::new();
        v.try_reserve_exact(1).ok()?;
        v.push(Link {
            tracer: 0, seized: false, options: 0, cred: None, stopped: false, dying: false, killed: false, reported: false, listening: false,
            trap: false, code: 0, msg: 0, info: None, phase: Phase::None, nr: NO_CALL, ret: 0, frame: 0,
            step: false, step_sig: false, resume_sig: 0, exec: (0, 0),
            dead: (0, 0, super::ExitStatus { code: 0, term_signal: 0 }), next: None,
        });
        let b: Box<[Link]> = v.into_boxed_slice();
        // SAFETY: a boxed slice of one element has the layout of the boxed element.
        Some(unsafe { Box::from_raw(Box::into_raw(b) as *mut Link) })
    }
}

/// Dead tracees nobody waited for yet. Dropped one by one: the default drop would recurse once per entry.
#[derive(Default)]
pub struct DeadList(Option<Box<Link>>);
impl Drop for DeadList {
    fn drop(&mut self) {
        let mut at = self.0.take();
        while let Some(mut l) = at { at = l.next.take(); }
    }
}

/// Is `t` traced by someone?
#[inline]
pub(crate) fn linked(t: &Task) -> bool { t.ptrace.as_ref().map_or(false, |l| l.tracer != 0) }

/// Is `t` in a trace stop?
#[inline]
pub(crate) fn trapped(t: &Task) -> bool { t.ptrace.as_ref().map_or(false, |l| l.stopped) }

/// Is `t` in the stop of [`dying_event`]? What ends its process leaves it there, only its tracer or a new SIGKILL lets it go.
#[inline]
pub(crate) fn in_dying_stop(t: &Task) -> bool { t.ptrace.as_ref().map_or(false, |l| l.stopped && l.dying) }

/// Must `t` go to the return to user mode to trap there?
#[inline]
pub(crate) fn trap_due(t: &Task) -> bool {
    t.ptrace.as_ref().map_or(false, |l| l.tracer != 0 && (l.trap || t.stop_pending && !t.frozen))
}

/// The calling thread is traced. No lock.
#[inline]
pub fn current_traced() -> bool { super::current_seccomp().map_or(false, |s| s.trace() & TRACED != 0) }

fn link_to(t: &mut Task, tracer: Pid) -> Option<&mut Link> {
    t.ptrace.as_deref_mut().filter(|l| l.tracer == tracer)
}

/// Process id of `pid`'s tracer (`TracerPid` in /proc), 0 = none.
pub fn tracer_of(pid: Pid) -> Pid {
    if !enabled() { return 0; }
    let rq = RUN_QUEUE.lock();
    let tracer = rq.find_pid(pid).and_then(|t| t.ptrace.as_ref()).map_or(0, |l| l.tracer);
    rq.find_pid(tracer).map_or(0, |t| t.tgid)
}

// ── Who may trace whom ───────────────────────────────────────────────────────

/// Is `child` the process `parent` or one of its descendants (Yama `task_is_descendant`)?
fn descends(rq: &RunQueue, parent: Pid, child: Pid) -> bool {
    let Some(parent) = rq.find_pid(parent).map(|t| t.tgid) else { return false };
    let mut at = child;
    // A bound for a ring in the parent links, which would be a bug elsewhere.
    for _ in 0..super::runqueue::MAX_TASKS {
        let Some(tgid) = rq.find_pid(at).map(|t| t.tgid) else { return false };
        if tgid == parent { return true; }
        let up = rq.find_pid(tgid).map_or(0, |l| l.ppid);
        if up == 0 || up == at { return false; }
        at = up;
    }
    false
}

/// May `c` attach to `t`? 0 or an errno. In the RUN_QUEUE hold that makes the link.
fn may_attach(rq: &RunQueue, c: &Task, t: &Task) -> isize {
    if t.tgid == c.tgid || t.kthread || linked(t) || t.exiting || t.eff_state() == TaskState::Zombie { return EPERM; }
    if crate::cred::may_access(rq, c, t, crate::cred::PtraceMode::AttachReal) { 0 } else { EPERM }
}

/// Yama's rule for everything that attaches to another process or takes something out of it (Linux PTRACE_MODE_ATTACH). Without
/// ptrace(2) there is no scope.
pub(crate) fn scope_allows(rq: &RunQueue, c: &Task, t: &Task) -> bool {
    let capable = || TracerCred::of(c).capable(t.userns.id());
    match SCOPE.load(Ordering::Relaxed) {
        0 | 1 => true,
        2 => descends(rq, c.pid, t.pid) || named_tracer(rq, c, t) || capable(),
        3 => capable(),
        _ => false,
    }
}

/// `prctl(PR_SET_PTRACER)` of the target's process: this process or one of its descendants may attach.
fn named_tracer(rq: &RunQueue, c: &Task, t: &Task) -> bool {
    match rq.find_pid(t.tgid).map_or(0, |l| l.ptracer) {
        0 => false,
        u32::MAX => true,
        p => descends(rq, p, c.pid),
    }
}

/// prctl(PR_SET_PTRACER, `who`): 0 takes it back, -1 = anybody (the ids are still checked).
pub fn set_ptracer(who: usize) -> isize {
    if !enabled() { return EINVAL; }
    let who = match who {
        0 => 0,
        usize::MAX => u32::MAX,
        p => match u32::try_from(p).ok().and_then(|p| crate::pidns::from_cur(p).ok()) { Some(p) => p, None => return EINVAL },
    };
    let mut rq = RUN_QUEUE.lock();
    let who = match who { 0 | u32::MAX => who, p => match rq.find_pid(p) { Some(t) => t.tgid, None => return EINVAL } };
    let tgid = rq.find_pid(super::current_pid()).map_or(0, |t| t.tgid);
    if let Some(l) = rq.find_pid_mut(tgid) { l.ptracer = who; }
    0
}

// ── Link and unlink ──────────────────────────────────────────────────────────

/// Make the link, `spare` is used if the task has no box yet; whatever is left of it is given back, to be dropped after the lock.
fn link(rq: &mut RunQueue, pid: Pid, tracer: Pid, seized: bool, options: u32, spare: Box<Link>) -> Option<Box<Link>> {
    let Some(cred) = rq.find_pid(tracer).map(TracerCred::of) else { return Some(spare) };
    let Some(t) = rq.find_pid_mut(pid) else { return Some(spare) };
    let left = if t.ptrace.is_some() { Some(spare) } else { t.ptrace = Some(spare); None };
    fill(t, tracer, seized, options, cred);
    if let Some(c) = rq.find_pid_mut(tracer) { c.tracer_used = true; }
    left
}

fn fill(t: &mut Task, tracer: Pid, seized: bool, options: u32, cred: TracerCred) {
    if let Some(l) = t.ptrace.as_deref_mut() {
        l.tracer = tracer;
        l.seized = seized;
        l.options = options;
        l.cred = Some(cred);
        l.trap = false;
        t.seccomp.set_trace(TRACED);
    }
}

/// End a stop: `t` runs again. Under RUN_QUEUE; the caller wakes a CPU afterwards.
fn resume(t: &mut Task, sig: u32) {
    let Some(l) = t.ptrace.as_deref_mut().filter(|l| l.stopped) else { return };
    l.stopped = false;
    l.listening = false;
    l.resume_sig = sig;
    if t.state == TaskState::Stopped {
        t.set_state(TaskState::Ready);
        crate::signal::clear_block_fields(t);
    }
}

/// SIGKILL or the end of the group: out of the stop, to die.
pub(crate) fn kill_stop(t: &mut Task) {
    if let Some(l) = t.ptrace.as_deref_mut().filter(|l| l.stopped) {
        l.stopped = false;
        l.listening = false;
        l.killed = true;
    }
}

/// The relation ends and the thread lives on. `sig` as for a resume. A group stop still in effect takes it back in.
fn unlink(rq: &mut RunQueue, idx: usize, sig: u32) {
    let group_stopped = rq.get(idx).and_then(|t| rq.find_pid(t.tgid)).map_or(false, |l| l.stop_signal != 0);
    let Some(t) = rq.get_mut(idx) else { return };
    resume(t, sig);
    if let Some(l) = t.ptrace.as_deref_mut() {
        l.tracer = 0;
        l.cred = None;
        l.trap = false;
    }
    t.seccomp.set_trace(0);
    if group_stopped {
        t.stop_pending = true;
        crate::slot::mark_sb_slow(t.slot);
        t.sig_kick();
    }
}

/// The tracer thread `tracer` is gone: its tracees run on by themselves, or are killed if it asked for that. Under RUN_QUEUE.
fn tracer_gone(rq: &mut RunQueue, tracer: Pid) {
    if let Some(t) = rq.find_pid_mut(tracer) {
        t.tracer_used = false;
        drop(core::mem::take(&mut t.dead_tracees));
    }
    for i in rq.live_slots() {
        let Some((tgid, kill)) = rq.get(i).and_then(|t| {
            t.ptrace.as_ref().filter(|l| l.tracer == tracer).map(|l| (t.tgid, l.options & O_EXITKILL != 0))
        }) else { continue };
        unlink(rq, i, 0);
        if kill {
            let _ = super::post_signal_process(rq, tgid, SIGKILL, SigInfo::KERNEL);
            super::begin_fatal_held(rq, tgid, SIGKILL, false);
        }
    }
}

/// A thread enters `exit`: it traces nobody any more (its slot may stay for long as the leader of a living group).
pub(crate) fn on_exit(rq: &mut RunQueue, pid: Pid) {
    if enabled() && rq.find_pid(pid).map_or(false, |t| t.tracer_used) { tracer_gone(rq, pid); }
}

/// Every end of a thread comes by here (`log_exit`), its slot still in the table: tell its tracer, let its tracees go.
pub(crate) fn on_death(rq: &mut RunQueue, pid: Pid, pgid: Pid, status: super::ExitStatus, parent_tgid: Pid) {
    if !enabled() { return; }
    on_exit(rq, pid);
    let Some((link, tgid, uid)) = rq.find_pid_mut(pid).and_then(|t| Some((t.ptrace.take()?, t.tgid, t.uid))) else { return };
    let Some(tracer_tgid) = rq.find_pid(link.tracer).filter(|_| link.tracer != 0).map(|c| c.tgid) else { return };
    // A process whose parent traces it: the ordinary report is the one report.
    if pid == tgid && parent_tgid == tracer_tgid { return; }
    let mut link = link;
    link.dead = (pid, pgid, status);
    link.info = None;
    link.cred = None;
    let Some(c) = rq.find_pid_mut(link.tracer) else { return };
    link.next = c.dead_tracees.0.take();
    c.dead_tracees.0 = Some(link);
    rq.unblock_port_keyed(super::POLL_WAIT_CHANNEL, super::poll_key(super::poll_class::WAIT, tracer_tgid));
    let info = SigInfo { si_code: status.si_code(), si_pid: pid as i32, si_uid: uid, si_status: status.si_status(), si_addr: 0, si_value: 0 };
    let _ = super::post_signal_process(rq, tracer_tgid, 17, info);
    super::request_poll_wake_key(super::signal_edge_key(tracer_tgid));
}

/// A non-leader thread `old` runs execve and is about to take the place and the pid of its leader `tgid`. As if the leader had
/// died, except that its tracer hears nothing (Linux `release_task(leader)`); the caller's tracees follow its new pid.
pub(crate) fn before_takeover(rq: &mut RunQueue, old: Pid, tgid: Pid) {
    if !enabled() { return; }
    on_exit(rq, tgid);
    if let Some(l) = rq.find_pid_mut(tgid) { l.ptrace = None; }
    if !rq.find_pid(old).map_or(false, |t| t.tracer_used) { return; }
    for i in rq.live_slots() {
        if let Some(l) = rq.get_mut(i).and_then(|t| link_to(t, old)) { l.tracer = tgid; }
    }
}

// ── The tracee's side: stops ─────────────────────────────────────────────────

/// `dying`: the end of the process does not refuse the stop, it is the reason for it.
struct Stop { dying: bool, code: u32, msg: u64, info: Option<(u32, SigInfo)>, phase: Phase, nr: u64, frame: usize }

/// How a stop ended, and what the tracer left behind.
#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
struct Left { end: End, nr: u64, ret: u64, info: Option<(u32, SigInfo)> }

enum End {
    /// The tracer let it run on, with this signal (0 = none).
    Go(u32),
    /// SIGKILL is on its way to the process.
    Killed,
    /// Another thread ends the process or runs execve; there was no stop.
    Leaving,
    /// It is not traced; there was no stop.
    Untraced,
}

/// SIGKILL is pending on a thread of the group, or on the group.
fn kill_pending(rq: &RunQueue, tgid: Pid) -> bool {
    let bit = 1u64 << (SIGKILL - 1);
    rq.find_pid(tgid).map_or(true, |l| l.shared_signal_pending & bit != 0)
        || rq.thread_slots(tgid).any(|i| rq.get(i).map_or(false, |t| t.tgid == tgid && t.signal_pending & bit != 0))
}

/// Stop the calling thread for its tracer until that, or a kill, lets it go.
fn stop(s: Stop) -> Left {
    let me = super::current_pid();
    let (code, nr) = (s.code, s.nr);
    let none = |end| Left { end, nr, ret: ENOSYS as u64, info: None };
    let (tracer, uid) = {
        let mut rq = RUN_QUEUE.lock();
        let Some(tgid) = rq.find_pid(me).filter(|t| linked(t)).map(|t| t.tgid) else { return none(End::Untraced) };
        // Decided in the hold that parks: a kill from now on finds the stop and ends it.
        let no = if s.dying { None } else if kill_pending(&rq, tgid) || rq.group_dying(tgid) { Some(End::Killed) }
            else if super::group_exiting_locked(&rq, me) { Some(End::Leaving) } else { None };
        let Some(t) = rq.find_pid_mut(me) else { return none(End::Killed) };
        let uid = t.uid;
        step_off(t, s.frame);
        let Some(l) = t.ptrace.as_deref_mut() else { return none(End::Untraced) };
        if let Some(no) = no {
            // Nothing may ask for the same stop again on the way out.
            l.trap = false;
            return none(no);
        }
        l.code = s.code;
        l.msg = s.msg;
        l.info = s.info;
        l.phase = s.phase;
        l.nr = s.nr;
        l.ret = ENOSYS as u64;
        l.frame = s.frame;
        l.reported = false;
        l.listening = false;
        l.killed = false;
        l.resume_sig = 0;
        l.stopped = true;
        l.dying = s.dying;
        let tracer = l.tracer;
        // A freeze would hold it after its tracer has let it go.
        if s.dying { t.frozen = false; t.stop_pending = false; }
        t.set_state(TaskState::Stopped);
        crate::signal::clear_block_fields(t);
        (tracer, uid)
    };
    crate::signal::notify_parent_state_change(me, tracer, uid, SigInfo::child_state(super::task::CLD_TRAPPED, me, uid, code & 0x7f));
    loop {
        super::yield_now("ptrace");
        let mut rq = RUN_QUEUE.lock();
        let Some(t) = rq.find_pid_mut(me) else { return none(End::Killed) };
        let frozen = t.frozen && t.stop_pending;
        let Some(l) = t.ptrace.as_deref_mut() else { return none(End::Untraced) };
        if l.stopped || frozen && !l.killed {
            // Woken by something else, or let go while the cgroup is frozen: the thaw makes it runnable.
            t.set_state(TaskState::Stopped);
            crate::signal::clear_block_fields(t);
            continue;
        }
        l.phase = Phase::None;
        l.frame = 0;
        let end = if core::mem::take(&mut l.killed) { End::Killed } else { End::Go(core::mem::take(&mut l.resume_sig)) };
        return Left { end, nr: core::mem::replace(&mut l.nr, NO_CALL), ret: l.ret, info: l.info.take() };
    }
}

/// [`stop`] on the way to user mode, outside of a system call. If that way ends an interrupted call that would be repeated, the
/// tracer sees the repetition as Linux shows it, and what it leaves in the registers decides: a debugger that calls a function
/// in the program puts the registers aside and back.
fn stop_outside(s: Stop, restart: &mut Option<(u64, u64)>) -> Left {
    let frame = s.frame;
    if frame == 0 { return stop(s); }
    // SAFETY: the caller's own frame; nobody else holds a reference while it runs.
    let (nr, pc) = show_restart(unsafe { &mut *(frame as *mut UserFrame) }, *restart);
    let left = stop(Stop { nr, ..s });
    *restart = left_restart(unsafe { &mut *(frame as *mut UserFrame) }, left.nr, pc, *restart);
    left
}

/// x86_64: the number stays in orig_rax and rax holds the kernel's error. Returns orig_rax.
#[cfg(target_arch = "x86_64")]
fn show_restart(f: &mut UserFrame, restart: Option<(u64, u64)>) -> (u64, u64) {
    let Some((r, _)) = restart else { return (NO_CALL, 0) };
    let nr = r & !RESTART_NOHAND;
    let (nr, err) = if nr == RESTART_SYSCALL { (last_call(), ERESTART_RESTARTBLOCK) }
        else if r & RESTART_NOHAND != 0 { (nr, ERESTARTNOHAND) } else { (nr, ERESTARTSYS) };
    f.rax = err as u64;
    (nr, 0)
}

#[cfg(target_arch = "x86_64")]
fn left_restart(f: &mut UserFrame, nr: u64, _pc: u64, _was: Option<(u64, u64)>) -> Option<(u64, u64)> {
    if nr as i32 == -1 { return None; }
    let nr = nr as u32 as u64;
    let r = match f.rax as i64 as isize {
        ERESTARTSYS => nr,
        ERESTARTNOHAND => nr | RESTART_NOHAND,
        ERESTART_RESTARTBLOCK => RESTART_SYSCALL | RESTART_NOHAND,
        _ => return None,
    };
    f.rax = EINTR as u64;
    Some((r, 0))
}

/// aarch64: the program counter is on the `svc` again and x0 holds the first argument. Returns that address.
#[cfg(target_arch = "aarch64")]
fn show_restart(f: &mut UserFrame, restart: Option<(u64, u64)>) -> (u64, u64) {
    let Some((_, a0)) = restart else { return (NO_CALL, 0) };
    f.elr_el1 = f.elr_el1.wrapping_sub(4);
    f.x[0] = a0;
    (NO_CALL, f.elr_el1)
}

#[cfg(target_arch = "aarch64")]
fn left_restart(f: &mut UserFrame, _nr: u64, pc: u64, was: Option<(u64, u64)>) -> Option<(u64, u64)> {
    let (r, _) = was?;
    if f.elr_el1 != pc { return None; }
    f.elr_el1 = pc.wrapping_add(4);
    let a0 = core::mem::replace(&mut f.x[0], EINTR as u64);
    Some((r, a0))
}

/// The number of the calling thread's latest system call.
fn last_call() -> u64 {
    super::LAST_SYSCALL[(super::current_pid() as usize) & 1023].load(Ordering::Relaxed) >> 1 & 0xffff
}

/// The caller has a trap or a group stop to report ([`trap_due`]), on its way to user mode.
pub(crate) fn trap(frame: usize, restart: &mut Option<(u64, u64)>) {
    let me = super::current_pid();
    let (code, sig) = {
        let mut rq = RUN_QUEUE.lock();
        let Some(tgid) = rq.find_pid(me).map(|t| t.tgid) else { return };
        let group = rq.find_pid(tgid).map_or(0, |l| l.stop_signal as u32);
        let Some(t) = rq.find_pid_mut(me) else { return };
        // The stop is taken here once; a thread that its tracer lets go runs on although its group is stopped, as on Linux.
        t.stop_pending = false;
        let Some(l) = t.ptrace.as_deref_mut().filter(|l| l.tracer != 0) else { return };
        l.trap = false;
        let sig = if group != 0 { group } else { SIGTRAP };
        if l.seized { (sig | EV_STOP << 8, sig) } else if group != 0 { (sig, 0) } else { return }
    };
    let info = (sig != 0).then(|| (sig, SigInfo { si_code: code as i32, ..own_info() }));
    stop_outside(Stop { dying: false, code, msg: 0, info, phase: Phase::None, nr: NO_CALL, frame }, restart);
}

fn own_info() -> SigInfo { SigInfo::user(super::current_pid(), super::current_uid()) }

/// `sig` has been dequeued and is about to act: the tracer may take it, change it or let it through. Returns the signal that
/// acts (0 = none), `info` then belongs to it. `step`: it reports a step ([`take_step_signal`]), and without a tracer nothing acts.
pub(crate) fn signal_stop(frame: usize, sig: u32, step: bool, info: &mut SigInfo, restart: &mut Option<(u64, u64)>) -> u32 {
    let left = stop_outside(Stop { dying: false, code: sig, msg: 0, info: Some((sig, *info)), phase: Phase::None, nr: NO_CALL, frame }, restart);
    match left.end {
        // Leaving: a signal that ends the process still has to be handed to the thread that owns its end.
        End::Untraced | End::Leaving => if step { 0 } else { sig },
        End::Killed => 0,
        End::Go(n) => {
            if n != 0 {
                *info = match left.info { Some((s, i)) if s == n => i, _ => own_info() };
            }
            n
        }
    }
}

fn frame_set_ret(frame: usize, ret: isize) {
    if frame == 0 { return; }
    let f = unsafe { &mut *(frame as *mut UserFrame) };
    #[cfg(target_arch = "x86_64")]
    { f.rax = ret as u64; }
    #[cfg(target_arch = "aarch64")]
    { f.x[0] = ret as u64; }
}

fn frame_ret(frame: usize) -> isize {
    let f = unsafe { &*(frame as *const UserFrame) };
    #[cfg(target_arch = "x86_64")]
    { f.rax as isize }
    #[cfg(target_arch = "aarch64")]
    { f.x[0] as isize }
}

fn syscall_stop(frame: usize, nr: u64, phase: Phase) -> Left {
    let me = super::current_pid();
    let good = {
        let rq = RUN_QUEUE.lock();
        rq.find_pid(me).and_then(|t| t.ptrace.as_ref()).map_or(0, |l| if l.options & O_TRACESYSGOOD != 0 { 0x80 } else { 0 })
    };
    let code = SIGTRAP | good;
    let info = Some((SIGTRAP, SigInfo { si_code: code as i32, ..own_info() }));
    let msg = if phase == Phase::Entry { 1 } else { 2 };
    let left = stop(Stop { dying: false, code, msg, info, phase, nr, frame });
    if let End::Go(sig @ 1..) = left.end { let _ = super::deliver_signal(me, sig, SigInfo::KERNEL); }
    left
}

/// What becomes of a system call after its tracer has seen it.
pub enum Entry {
    /// Make call `.0`, with the arguments that are in the frame now.
    Call(usize),
    /// Make none; this is the result.
    Skip(isize),
    /// The thread is to die, the call must not run.
    Die,
}

/// A system call begins and the tracer wants to know.
pub fn syscall_enter(frame: usize, nr: usize) -> Entry {
    let shown = nr as i32 as i64 as u64;
    let left = syscall_stop(frame, shown, Phase::Entry);
    if matches!(left.end, End::Killed | End::Leaving) { return Entry::Die; }
    if left.nr as i32 == -1 {
        #[cfg(target_arch = "x86_64")]
        return Entry::Skip(left.ret as isize);
        // x0 as the tracer left it, unless the program itself asked for call -1.
        #[cfg(target_arch = "aarch64")]
        return Entry::Skip(if shown == left.nr { ENOSYS } else { frame_ret(frame) });
    }
    Entry::Call(if left.nr == shown { nr } else { left.nr as u32 as usize })
}

/// Arguments and program counter of the system call `frame` belongs to.
pub fn call_args(frame: usize) -> ([usize; 6], u64) {
    let f = unsafe { &*(frame as *const UserFrame) };
    #[cfg(target_arch = "x86_64")]
    let (a, pc) = ([f.rdi, f.rsi, f.rdx, f.r10, f.r8, f.r9], f.rip);
    #[cfg(target_arch = "aarch64")]
    let (a, pc) = ([f.x[0], f.x[1], f.x[2], f.x[3], f.x[4], f.x[5]], f.elr_el1);
    (a.map(|v| v as usize), pc)
}

/// The system call of a thread that steps begins: it is one instruction, and [`syscall_exit`] reports it. The CPU must not
/// be asked meanwhile, a child would get a copy of the frame.
pub fn step_pause(frame: usize) {
    if super::current_seccomp().map_or(true, |s| s.trace() & STEP == 0) { return; }
    if let Some(t) = RUN_QUEUE.lock().find_pid_mut(super::current_pid()) { step_off(t, frame); }
}

/// A system call ends with `ret`, before a restart is decided. Returns the result, which the tracer may have changed, and
/// whether a restart is still to be looked at (`nr` = [`usize::MAX`]: never).
pub fn syscall_exit(frame: usize, nr: usize, ret: isize) -> (isize, bool) {
    let again = nr != usize::MAX;
    let mode = super::current_seccomp().map_or(0, |s| s.trace());
    if mode & SYSCALLS != 0 {
        frame_set_ret(frame, ret);
        let left = syscall_stop(frame, if again { nr as i32 as i64 as u64 } else { NO_CALL }, Phase::Exit);
        return (frame_ret(frame), again && left.nr as i32 != -1);
    }
    if mode & STEP != 0 {
        let me = super::current_pid();
        let mut rq = RUN_QUEUE.lock();
        if let Some(t) = rq.find_pid_mut(me) { step_off(t, frame); }
        if rq.find_pid(me).map_or(false, linked) { step_signal(&mut rq, me, step_call_info(frame)); }
    }
    (ret, again)
}

/// SIGTRAP's payload after a stepped system call.
#[cfg(target_arch = "x86_64")]
fn step_call_info(frame: usize) -> SigInfo { SigInfo::fault(super::TRAP_BRKPT, call_args(frame).1 as usize) }
#[cfg(target_arch = "aarch64")]
fn step_call_info(_frame: usize) -> SigInfo { SigInfo { si_code: super::SI_USER, ..SigInfo::NONE } }

fn event(frame: usize, ev: u32, msg: u64) { event_at(frame, ev, msg, Phase::Inside, last_call(), false); }

fn event_at(frame: usize, ev: u32, msg: u64, phase: Phase, nr: u64, dying: bool) {
    let me = super::current_pid();
    let wanted = RUN_QUEUE.lock().find_pid(me).and_then(|t| t.ptrace.as_ref()).map_or(false, |l| l.tracer != 0 && l.options >> ev & 1 != 0);
    if !wanted { return; }
    let code = SIGTRAP | ev << 8;
    let info = Some((SIGTRAP, SigInfo { si_code: code as i32, ..own_info() }));
    stop(Stop { dying, code, msg, info, phase, nr, frame });
}

/// The calling thread is about to end by itself; `status` as wait will report it.
pub fn exit_event(frame: usize, status: u64) {
    // By a signal: not inside a system call.
    if status & 0x7f != 0 { event_at(frame, EV_EXIT, status, Phase::None, NO_CALL, false); } else { event(frame, EV_EXIT, status); }
}

/// The calling thread, on its way to user mode, is about to end because its process does (`killunwind`): its tracer hears of it
/// as of an end by itself. An `execve` ends its siblings without this: it would wait for a tracer that may be waiting for it.
pub(crate) fn dying_event(frame: usize) {
    if !enabled() || !current_traced() { return; }
    let me = super::current_pid();
    let status = loop {
        let rq = RUN_QUEUE.lock();
        let Some(t) = rq.find_pid(me) else { return };
        if !t.ptrace.as_ref().map_or(false, |l| l.tracer != 0 && l.options & O_TRACEEXIT != 0) { return; }
        let tgid = t.tgid;
        // Memory is short and this process was to give its own back: not to wait for a debugger.
        if super::oom::chosen(tgid) { return; }
        // The core file first: its writer waits until the others stand still, its tracer perhaps for the writer.
        if crate::coredump::holds(&rq, tgid, me) {
            drop(rq);
            crate::coredump::wait_while_held(tgid);
            continue;
        }
        break if t.term_signal != 0 { t.term_signal as u64 }
            else { rq.find_pid(tgid).map_or(0, |l| (l.group_exit_code as u64 & 0xff) << 8) };
    };
    event_at(frame, EV_EXIT, status, Phase::None, NO_CALL, true);
}

// ── Single step ──────────────────────────────────────────────────────────────

/// Bit of the saved status register that makes the CPU trap after one instruction.
#[cfg(target_arch = "x86_64")]
const STEP_BIT: u64 = 1 << 8;
#[cfg(target_arch = "aarch64")]
const STEP_BIT: u64 = 1 << 21;

fn status_reg(frame: usize) -> &'static mut u64 {
    // SAFETY: a frame of the calling thread, or of one that is stopped and off its CPU; used under RUN_QUEUE and not kept.
    let f = unsafe { &mut *(frame as *mut UserFrame) };
    #[cfg(target_arch = "x86_64")]
    { &mut f.rflags }
    #[cfg(target_arch = "aarch64")]
    { &mut f.spsr_el1 }
}

/// Ask for one instruction. A trap flag that the program set itself stays the program's.
fn step_on(l: &mut Link) {
    let r = status_reg(l.frame);
    if *r & STEP_BIT != 0 && cfg!(target_arch = "x86_64") { return; }
    *r |= STEP_BIT;
    l.step = true;
}

/// Take it back. On the thread itself, under RUN_QUEUE.
fn step_off(t: &mut Task, frame: usize) {
    let Some(l) = t.ptrace.as_deref_mut().filter(|l| l.step) else { return };
    l.step = false;
    if frame != 0 { *status_reg(frame) &= !STEP_BIT; }
    #[cfg(target_arch = "aarch64")]
    step_unload();
}

/// Must `t` have its CPU's step control set before it returns to user mode? (x86_64: the frame says it all.)
#[inline]
pub(crate) fn arm_due(t: &Task) -> bool { cfg!(target_arch = "aarch64") && t.ptrace.as_ref().map_or(false, |l| l.step) }

/// This CPU's MDSCR_EL1.SS is set.
#[cfg(target_arch = "aarch64")]
static STEPPING: [core::sync::atomic::AtomicBool; super::MAX_CPUS] = [const { core::sync::atomic::AtomicBool::new(false) }; super::MAX_CPUS];

/// The last thing before the return to user mode: from here to the `eret` interrupts are off, so that the thread leaves on
/// this CPU. If it is switched away later, it comes by here again.
pub(crate) fn step_arm() {
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { core::arch::asm!("msr daifset, #2", options(nomem, nostack, preserves_flags)); }
        let rq = RUN_QUEUE.lock();
        let Some(t) = rq.find_pid(super::current_pid()).filter(|t| arm_due(t)) else { return };
        // The switch away has to clear it (`step_unload`).
        crate::slot::mark_sb_slow(t.slot);
        STEPPING[unsafe { super::cpu_id() }].store(true, Ordering::Relaxed);
        // The OS lock, set at reset, holds all debug exceptions back.
        unsafe {
            core::arch::asm!("msr oslar_el1, xzr", "mrs {r}, mdscr_el1", "orr {r}, {r}, #1", "msr mdscr_el1, {r}", "isb",
                r = out(reg) _, options(nomem, nostack));
        }
    }
}

/// This CPU steps no more. Interrupts are off.
#[cfg(target_arch = "aarch64")]
pub(crate) fn step_unload() {
    let on = &STEPPING[unsafe { super::cpu_id() }];
    if !on.load(Ordering::Relaxed) { return; }
    on.store(false, Ordering::Relaxed);
    unsafe {
        core::arch::asm!("mrs {r}, mdscr_el1", "bic {r}, {r}, #1", "msr mdscr_el1, {r}", "isb", r = out(reg) _, options(nomem, nostack));
    }
}

/// The SIGTRAP of a step, for the tracer of the calling thread `me`.
fn step_signal(rq: &mut RunQueue, me: Pid, info: SigInfo) {
    crate::signal::trap_traced(rq, me, info);
    if let Some(l) = rq.find_pid_mut(me).and_then(|t| t.ptrace.as_deref_mut()) { l.step_sig = true; }
}

/// The calling thread `t` has dequeued a SIGTRAP: was it the report of a step? The tracer may have died since the step, and then
/// the signal must not end the thread.
pub(crate) fn take_step_signal(t: &mut Task) -> bool {
    t.ptrace.as_deref_mut().map_or(false, |l| core::mem::take(&mut l.step_sig))
}

/// The CPU's step exception in user mode. False: the program set the trap flag itself, the signal is its own affair.
pub fn step_trap(frame: usize) -> bool {
    let me = super::current_pid();
    let mut rq = RUN_QUEUE.lock();
    let Some(t) = rq.find_pid_mut(me) else { return false };
    if !t.ptrace.as_ref().map_or(false, |l| l.step) {
        // aarch64: no program can ask for it, so nobody wants to hear of it.
        #[cfg(target_arch = "aarch64")]
        step_unload();
        return cfg!(target_arch = "aarch64");
    }
    step_off(t, frame);
    // Not if the tracer has gone since.
    if t.seccomp.trace() & STEP != 0 {
        step_signal(&mut rq, me, SigInfo::fault(super::TRAP_TRACE, call_args(frame).1 as usize));
    }
    true
}

/// A signal handler is about to be set up in a thread that may be stepping. True: it was, and [`step_stop`] is due.
#[inline]
pub(crate) fn step_into_handler(frame: usize) -> bool {
    if *status_reg(frame) & STEP_BIT == 0 { return false; }
    let mut rq = RUN_QUEUE.lock();
    let Some(t) = rq.find_pid_mut(super::current_pid()) else { return false };
    if !t.ptrace.as_ref().map_or(false, |l| l.step) { return false; }
    step_off(t, frame);
    t.seccomp.trace() & STEP != 0
}

/// Stop at the first instruction of the handler.
pub(crate) fn step_stop(frame: usize) {
    let info = Some((SIGTRAP, SigInfo { si_code: SIGTRAP as i32, ..own_info() }));
    stop(Stop { dying: false, code: SIGTRAP, msg: 0, info, phase: Phase::None, nr: NO_CALL, frame });
}

// ── fork, vfork, clone ───────────────────────────────────────────────────────

/// The event a fork is (Linux `kernel_clone`).
pub(crate) fn fork_kind(vfork: bool, exit_signal: u8) -> u32 {
    if vfork { EV_VFORK } else if exit_signal != 17 { EV_CLONE } else { EV_FORK }
}

/// The box for a child that is to be traced as well, taken before any lock. `ev` = 0: never (CLONE_UNTRACED).
pub(crate) fn fork_prepare(ev: u32) -> Result<Option<Box<Link>>, isize> {
    if ev == 0 || !current_traced() { return Ok(None); }
    let me = super::current_pid();
    let wanted = RUN_QUEUE.lock().find_pid(me).and_then(|t| t.ptrace.as_ref()).map_or(false, |l| l.tracer != 0 && l.options >> ev & 1 != 0);
    if !wanted { return Ok(None); }
    Link::try_new().map(Some).ok_or(ENOMEM)
}

/// In the RUN_QUEUE hold that queues `child`: it gets its parent's tracer and stops before its first instruction. The access
/// check is not repeated: the child is what the parent is. The box stays unused if the parent was let go meanwhile.
pub(crate) fn fork_link(rq: &mut RunQueue, parent: Pid, child: &mut Task, ev: u32, spare: &mut Option<Box<Link>>) {
    // The tracer died while the parent was stepping onto this very call: the child has the trap flag in its copy of the frame.
    #[cfg(target_arch = "x86_64")]
    if enabled() && rq.find_pid(parent).and_then(|t| t.ptrace.as_ref()).map_or(false, |l| l.step) {
        *status_reg(child.kernel_stack + super::KERNEL_STACK_SIZE - ((UserFrame::SIZE + 15) & !15)) &= !STEP_BIT;
    }
    if spare.is_none() { return; }
    let Some((tracer, seized, options, cred)) = rq.find_pid(parent).and_then(|t| t.ptrace.as_ref())
        .filter(|l| l.tracer != 0 && l.options >> ev & 1 != 0)
        .and_then(|l| Some((l.tracer, l.seized, l.options, l.cred.clone()?))) else { return };
    child.ptrace = spare.take();
    fill(child, tracer, seized, options, cred);
    if seized {
        if let Some(l) = child.ptrace.as_deref_mut() { l.trap = true; }
    } else {
        child.signal_pending |= 1 << (SIGSTOP - 1);
        child.signal_info[(SIGSTOP - 1) as usize] = SigInfo::KERNEL;
    }
    child.sig_kick();
    if let Some(c) = rq.find_pid_mut(tracer) { c.tracer_used = true; }
}

/// The parent, after the child has been queued.
pub(crate) fn fork_event(frame: usize, ev: u32, child: Pid) {
    if ev != 0 && current_traced() { event(frame, ev, child as u64); }
}

/// The parent, after a vfork child has let its memory go.
pub(crate) fn vfork_done(frame: usize, child: Pid) {
    if current_traced() { event(frame, EV_VFORK_DONE, child as u64); }
}

// ── execve ───────────────────────────────────────────────────────────────────

/// An execve is deciding about the new image's credentials: nobody attaches to this process until the image is in place
/// (Linux `cred_guard_mutex`). Dropped when the execve fails; the image switch ends it otherwise.
pub struct ExecGuard { limited: bool }

impl ExecGuard {
    /// The tracer must not gain what a set-ID file gives (Linux `LSM_UNSAFE_PTRACE`): the file runs with the caller's ids.
    pub fn limited(&self) -> bool { self.limited }
}

pub fn exec_begin() -> Option<ExecGuard> {
    if !enabled() { return None; }
    let mut rq = RUN_QUEUE.lock();
    let t = rq.find_pid_mut(super::current_pid())?;
    t.exec_guard = true;
    let pid = t.pid;
    let nr = last_call();
    if let Some(l) = t.ptrace.as_deref_mut() { l.exec = (pid, nr as u32); }
    Some(ExecGuard { limited: limits_exec(t) })
}

impl Drop for ExecGuard {
    fn drop(&mut self) {
        if let Some(t) = RUN_QUEUE.lock().find_pid_mut(super::current_pid()) { t.exec_guard = false; }
    }
}

/// `t` is traced by one that had no CAP_SYS_PTRACE over it: an exec must not raise its privileges.
pub(crate) fn limits_exec(t: &Task) -> bool {
    t.ptrace.as_ref().map_or(false, |l| l.tracer != 0 && !l.cred.as_ref().map_or(false, |c| c.capable(t.userns.id())))
}

/// The new image is in place: start it through an ordinary user frame, so that signals, stops and a switch that is due come
/// before its first instruction, as on any return to user mode. A traced thread reports the exec and the end of the system
/// call first.
pub(crate) fn exec_return(entry: usize, user_sp: usize) -> ! {
    let Some(top) = RUN_QUEUE.lock().find_pid(super::current_pid()).map(|t| t.kernel_stack + super::KERNEL_STACK_SIZE) else {
        super::exit_group_signal(SIGKILL);
    };
    // The frame of the execve call itself, which nobody returns through any more.
    let frame = top - ((UserFrame::SIZE + 15) & !15);
    unsafe {
        let f = frame as *mut UserFrame;
        core::ptr::write_bytes(f as *mut u8, 0, UserFrame::SIZE);
        #[cfg(target_arch = "x86_64")]
        {
            // Ring 3, interrupts on, all other registers 0.
            (*f).rip = entry as u64;
            (*f).cs = 0x23;
            (*f).rflags = 0x202;
            (*f).rsp = user_sp as u64;
            (*f).ss = 0x1b;
        }
        #[cfg(target_arch = "aarch64")]
        {
            (*f).elr_el1 = entry as u64;
            (*f).sp_el0 = user_sp as u64;
            // The root in use, as the exception entry records it.
            core::arch::asm!("mrs {}, ttbr0_el1", out(reg) (*f).pt, options(nomem, nostack, preserves_flags));
            // A new program has no TLS yet and must start with tpidr_el0 = 0, so that its libc sets it up: the register
            // outlives the switch of the address space, and musl would go on with the TCB of the old program.
            core::arch::asm!("msr tpidr_el0, xzr", options(nomem, nostack, preserves_flags));
        }
    }
    if current_traced() { exec_report(frame); }
    // The call ends here for the accounts too.
    super::note_syscall_exit(0);
    // SAFETY: the frame is complete and lies at the top of this thread's own kernel stack, whose lower part is given up here.
    // Both stubs look for signals and stops first (`check_and_deliver_signals`).
    unsafe {
        #[cfg(target_arch = "x86_64")]
        core::arch::asm!("mov rsp, {f}", "jmp fork_ret_to_user", f = in(reg) frame, options(noreturn));
        #[cfg(target_arch = "aarch64")]
        core::arch::asm!("mov sp, {f}", "b ret_to_user_fork", f = in(reg) frame, options(noreturn));
    }
}

fn exec_report(frame: usize) {
    let (legacy, old, nr) = {
        let rq = RUN_QUEUE.lock();
        rq.find_pid(super::current_pid()).and_then(|t| t.ptrace.as_ref())
            .map_or((false, 0, 0), |l| (l.tracer != 0 && !l.seized && l.options & O_TRACEEXEC == 0, l.exec.0, l.exec.1))
    };
    if legacy { let _ = super::deliver_signal(super::current_pid(), SIGTRAP, SigInfo::user(super::current_pid(), super::current_uid())); }
    else { event(frame, EV_EXEC, old as u64); }
    syscall_exit(frame, nr as usize, 0);
}

// ── Signals sent to a tracee ─────────────────────────────────────────────────

/// SIGCONT for `t` (one thread of the group), which makes stopped threads run. True: `t` is in a trace stop and stays there.
pub(crate) fn on_sigcont(t: &mut Task, made_ready: &mut bool) -> bool {
    let Some(l) = t.ptrace.as_deref_mut().filter(|l| l.tracer != 0) else { return false };
    if l.seized { l.trap = true; }
    if l.stopped && !l.listening { return true; }
    // Listening: out of this stop and into the next, which says that the group runs again.
    l.stopped = false;
    l.listening = false;
    l.resume_sig = 0;
    let wake = l.trap && t.state == TaskState::Blocked;
    t.sig_kick();
    if wake {
        t.set_state(TaskState::Ready);
        *made_ready = true;
    }
    false
}

// ── wait4 / waitid ───────────────────────────────────────────────────────────

/// Is `t` traced by a thread of process `tgid`?
pub(crate) fn traced_by(rq: &RunQueue, t: &Task, tgid: Pid) -> bool {
    t.ptrace.as_ref().filter(|l| l.tracer != 0).and_then(|l| rq.find_pid(l.tracer)).map_or(false, |c| c.tgid == tgid)
}

/// The tracees of the caller's process: the report of one that stopped or died, or whether there is any.
pub(crate) fn wait_scan(rq: &mut RunQueue, tgid: Pid, matches: impl Fn(Pid, Pid) -> bool, exited: bool, consume: bool) -> (Option<WaitTry>, bool) {
    if !enabled() || !rq.thread_slots(tgid).any(|i| rq.get(i).map_or(false, |t| t.tracer_used)) { return (None, false); }
    let mut any = false;
    for i in rq.thread_slots(tgid) {
        let Some(c) = rq.get_mut(i) else { continue };
        let mut at = &mut c.dead_tracees.0;
        while let Some((pid, pgid, status)) = at.as_ref().map(|l| l.dead) {
            if matches(pid, pgid) {
                any = true;
                if exited {
                    if consume { if let Some(mut l) = at.take() { *at = l.next.take(); } }
                    return (Some(WaitTry::Reaped(pid, status, Default::default())), true);
                }
            }
            match at { Some(l) => at = &mut l.next, None => break }
        }
    }
    for i in rq.live_slots() {
        let Some(t) = rq.get(i) else { continue };
        if !matches(t.pid, t.pgid) || !traced_by(rq, t, tgid) { continue; }
        any = true;
        let (pid, dead) = (t.pid, t.eff_state() == TaskState::Zombie);
        let Some(l) = rq.get_mut(i).and_then(|t| t.ptrace.as_deref_mut()) else { continue };
        if l.stopped && !dead && !l.reported && !l.listening {
            if consume { l.reported = true; }
            return (Some(WaitTry::Trapped(pid, l.code)), true);
        }
    }
    (None, any)
}

// ── The tracer's side: ptrace(2) ─────────────────────────────────────────────

/// Run `f` on tracee `pid` of the calling thread, stopped and off its CPU, under RUN_QUEUE. ESRCH otherwise.
fn with_stopped<R>(pid: Pid, f: impl FnOnce(&mut RunQueue, usize) -> R) -> Result<R, isize> {
    let me = super::current_pid();
    loop {
        {
            let mut rq = RUN_QUEUE.lock();
            let idx = rq.find_pid_idx(pid).ok_or(ESRCH)?;
            let t = rq.get_mut(idx).ok_or(ESRCH)?;
            let state = t.state;
            if !link_to(t, me).map_or(false, |l| l.stopped && !l.listening) || state != TaskState::Stopped { return Err(ESRCH); }
            if crate::slot::on_cpu(idx).is_none() { return Ok(f(&mut rq, idx)); }
        }
        // It has told us and is on its way off that CPU.
        super::yield_now("ptrace: tracee switches out");
    }
}

/// Let the tracee go on. `mode`: the trace bits for its way to the next stop. Its last stop has taken back an earlier step.
fn go_on(pid: Pid, sig: usize, mode: u32) -> isize {
    if sig > 64 { return EIO; }
    let r = with_stopped(pid, |rq, i| {
        let Some(t) = rq.get_mut(i) else { return ESRCH };
        if mode & STEP != 0 {
            let Some(l) = t.ptrace.as_deref_mut().filter(|l| l.frame != 0) else { return EIO };
            step_on(l);
            // To the return to user mode, which sets the CPU up (`arm_due`).
            t.sig_kick();
        }
        t.seccomp.set_trace(mode);
        resume(t, sig as u32);
        0
    });
    super::wake_up_an_idle_cpu();
    r.unwrap_or_else(|e| e)
}

fn attach(pid: Pid, seize: bool, options: u32) -> isize {
    let me = super::current_pid();
    let Some(spare) = Link::try_new() else { return ENOMEM };
    loop {
        {
            let mut rq = RUN_QUEUE.lock();
            let Some(t) = rq.find_pid(pid) else { return ESRCH };
            let tgid = t.tgid;
            // An execve of any of its threads may be about to change what the process is: wait for the result.
            let exec = rq.thread_slots(tgid).any(|i| rq.get(i).map_or(false, |t| t.tgid == tgid && t.exec_guard));
            if !exec {
                let Some(c) = rq.find_pid(me) else { return ESRCH };
                let r = may_attach(&rq, c, t);
                if r != 0 { return r; }
                let left = link(&mut rq, pid, me, seize, options, spare);
                // A thread that is parked by a group stop goes to the return to user mode and stops there for the tracer.
                if let Some(t) = rq.find_pid_mut(pid) {
                    if t.state == TaskState::Stopped && !t.frozen {
                        t.stop_pending = true;
                        t.sig_kick();
                        t.set_state(TaskState::Ready);
                        crate::signal::clear_block_fields(t);
                    }
                }
                drop(rq);
                drop(left);
                break;
            }
        }
        if super::signal::has_deliverable_signal() { return EINTR; }
        super::kthread::msleep(1);
    }
    // Thread-directed, also to one that blocks or ignores it: the signal stop is the tracer's.
    if !seize { let _ = super::deliver_signal(pid, SIGSTOP, own_info()); }
    super::wake_up_an_idle_cpu();
    0
}

fn traceme() -> isize {
    let me = super::current_pid();
    let Some(spare) = Link::try_new() else { return ENOMEM };
    let mut rq = RUN_QUEUE.lock();
    let Some(t) = rq.find_pid(me) else { return ESRCH };
    let parent = rq.find_pid(t.tgid).map_or(0, |l| l.ppid);
    let Some(p) = rq.find_pid(parent).filter(|p| !p.kthread && !p.exiting && p.eff_state() != TaskState::Zombie) else { return EPERM };
    let scope = match SCOPE.load(Ordering::Relaxed) { 1 | 2 => true, 3 => TracerCred::of(p).capable(t.userns.id()), _ => false };
    if linked(t) || p.tgid == t.tgid || !crate::cred::caps_within(p.caps[1], p, t) || !scope
        || !crate::landlock::covers(&p.landlock, &t.landlock) { return EPERM; }
    let left = link(&mut rq, me, parent, false, 0, spare);
    drop(rq);
    drop(left);
    0
}

fn interrupt(pid: Pid) -> isize {
    let me = super::current_pid();
    let cpu = {
        let mut rq = RUN_QUEUE.lock();
        let Some(t) = rq.find_pid_mut(pid) else { return ESRCH };
        let Some(l) = link_to(t, me) else { return ESRCH };
        if !l.seized { return EIO; }
        l.trap = true;
        if l.stopped && l.listening { resume(t, 0); }
        t.sig_kick();
        if t.state == TaskState::Blocked { t.set_state(TaskState::Ready); }
        t.on_cpu()
    };
    match cpu { Some(c) => super::trigger_preempt(c), None => super::wake_up_an_idle_cpu() }
    0
}

fn listen(pid: Pid) -> isize {
    let r = with_stopped(pid, |rq, i| {
        let Some(t) = rq.get_mut(i) else { return ESRCH };
        let Some(l) = t.ptrace.as_deref_mut() else { return ESRCH };
        if !l.seized || l.code >> 8 != EV_STOP { return EIO; }
        l.listening = true;
        // Something happened since this stop began: say so at once.
        if l.trap { resume(t, 0); }
        0
    });
    super::wake_up_an_idle_cpu();
    r.unwrap_or_else(|e| e)
}

#[cfg(target_arch = "x86_64")]
const NREGS: usize = 27;
#[cfg(target_arch = "aarch64")]
const NREGS: usize = 34;

/// The registers as `user_regs_struct` (x86_64) or `user_pt_regs` (aarch64). `t` is stopped and off its CPU.
fn regs_of(t: &Task) -> Option<[u64; NREGS]> {
    let l = t.ptrace.as_ref()?;
    if l.frame == 0 { return None; }
    let f = unsafe { &*(l.frame as *const UserFrame) };
    #[cfg(target_arch = "x86_64")]
    let r = {
        // Before a call has a result Linux shows -ENOSYS; outside of one there is no call number.
        let rax = if matches!(l.phase, Phase::Entry | Phase::Inside) { l.ret } else { f.rax };
        // The selectors are Linux's: debuggers recognise a 64-bit program by them.
        [f.r15, f.r14, f.r13, f.r12, f.rbp, f.rbx, f.r11, f.r10, f.r9, f.r8, rax, f.rcx, f.rdx, f.rsi, f.rdi, l.nr, f.rip,
             0x33, f.rflags, f.rsp, 0x2b, t.ctx.fs_base, t.ctx.gs_base, 0, 0, 0, 0]
    };
    #[cfg(target_arch = "aarch64")]
    let r = {
        let mut r = [0u64; NREGS];
        r[..31].copy_from_slice(&f.x);
        r[31] = f.sp_el0;
        r[32] = f.elr_el1;
        r[33] = f.spsr_el1;
        r
    };
    Some(r)
}

/// May the tracer give register `i` the value `v`?
#[cfg(target_arch = "x86_64")]
fn settable(i: usize, v: u64) -> bool {
    match i {
        // cs, ss, ds, es, fs, gs: a program has the segments it starts with.
        17 | 20 | 23..=26 => false,
        // rip, fs_base, gs_base: the kernel's return and its loads fault on an address that is not canonical.
        16 | 21 | 22 => v < 1 << 47,
        _ => true,
    }
}
/// PSTATE: EL0 with interrupts on, and nothing else.
#[cfg(target_arch = "aarch64")]
fn settable(i: usize, v: u64) -> bool { i != 33 || v & 0x3df == 0 }

/// Linux's answer to a value that is not allowed.
const BAD_REG: isize = if cfg!(target_arch = "x86_64") { EIO } else { EINVAL };

/// Set register `i`. `t` is stopped and off its CPU, `v` is [`settable`].
fn store_reg(t: &mut Task, i: usize, v: u64) {
    let Some(l) = t.ptrace.as_deref_mut().filter(|l| l.frame != 0) else { return };
    let f = unsafe { &mut *(l.frame as *mut UserFrame) };
    #[cfg(target_arch = "x86_64")]
    {
        /// CF, PF, AF, ZF, SF, TF, DF, OF, RF, AC. Not IF, IOPL, NT, VM and the rest.
        const FLAGS: u64 = 0x5_0dd5;
        let slot = match i {
            0 => &mut f.r15, 1 => &mut f.r14, 2 => &mut f.r13, 3 => &mut f.r12, 4 => &mut f.rbp, 5 => &mut f.rbx, 6 => &mut f.r11,
            7 => &mut f.r10, 8 => &mut f.r9, 9 => &mut f.r8,
            10 => if matches!(l.phase, Phase::Entry | Phase::Inside) { &mut l.ret } else { &mut f.rax },
            11 => &mut f.rcx, 12 => &mut f.rdx, 13 => &mut f.rsi, 14 => &mut f.rdi, 15 => &mut l.nr, 16 => &mut f.rip,
            18 => { f.rflags = f.rflags & !FLAGS | v & FLAGS; return; }
            19 => &mut f.rsp, 21 => &mut t.ctx.fs_base, 22 => &mut t.ctx.gs_base,
            _ => return,
        };
        *slot = v;
    }
    #[cfg(target_arch = "aarch64")]
    match i {
        0..=30 => f.x[i] = v,
        31 => f.sp_el0 = v,
        32 => f.elr_el1 = v,
        33 => {
            /// NZCV, TCO, DIT, SSBS, BTYPE.
            const FLAGS: u64 = 0xf300_1c00;
            f.spsr_el1 = f.spsr_el1 & !FLAGS | v & FLAGS;
        }
        _ => {}
    }
}

/// Change the registers of `t`: all of them or, if one may not have its value, none.
fn set_regs(t: &mut Task, change: impl FnOnce(&mut [u64; NREGS])) -> isize {
    let Some(old) = regs_of(t) else { return EIO };
    let mut new = old;
    change(&mut new);
    let differ = |i: &usize| old[*i] != new[*i];
    if (0..NREGS).filter(differ).any(|i| !settable(i, new[i])) { return BAD_REG; }
    for i in (0..NREGS).filter(differ) { store_reg(t, i, new[i]); }
    0
}

/// Size of the floating point registers: `user_fpregs_struct` (x86_64), `user_fpsimd_state` (aarch64).
#[cfg(target_arch = "x86_64")]
const FPREGS: usize = 512;
#[cfg(target_arch = "aarch64")]
const FPREGS: usize = 528;

fn fpregs_of(t: &Task) -> [u8; FPREGS] {
    #[cfg(target_arch = "x86_64")]
    { t.ctx.fpu }
    #[cfg(target_arch = "aarch64")]
    {
        let mut b = [0u8; FPREGS];
        b[..512].copy_from_slice(&t.ctx.vregs);
        b[512..516].copy_from_slice(&(t.ctx.fpsr as u32).to_ne_bytes());
        b[516..520].copy_from_slice(&(t.ctx.fpcr as u32).to_ne_bytes());
        b
    }
}

fn set_fpregs(t: &mut Task, b: &[u8; FPREGS]) -> isize {
    let word = |b: &[u8], o: usize| u32::from_ne_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    #[cfg(target_arch = "x86_64")]
    {
        // The CPU's own list of MXCSR bits, as it saved it: any other makes the kernel's load of this image fault.
        let mask = match word(&t.ctx.fpu, 28) { 0 => 0xffbf, m => m };
        if word(b, 24) & !mask != 0 { return EINVAL; }
        t.ctx.fpu = *b;
        t.ctx.fpu[28..32].copy_from_slice(&mask.to_ne_bytes());
    }
    #[cfg(target_arch = "aarch64")]
    {
        t.ctx.vregs.copy_from_slice(&b[..512]);
        t.ctx.fpsr = word(b, 512) as u64;
        t.ctx.fpcr = word(b, 516) as u64;
    }
    0
}

#[cfg(target_arch = "x86_64")]
fn regs(pid: Pid) -> Result<[u64; NREGS], isize> {
    with_stopped(pid, |rq, i| rq.get(i).and_then(regs_of))?.ok_or(EIO)
}

fn put(dst: usize, bytes: &[u8]) -> isize {
    if unsafe { super::uaccess::copy_to_user(dst, bytes.as_ptr(), bytes.len()) } == 0 { 0 } else { EFAULT }
}

fn as_bytes(r: &[u64]) -> &[u8] {
    // SAFETY: plain integers, read as bytes.
    unsafe { core::slice::from_raw_parts(r.as_ptr() as *const u8, core::mem::size_of_val(r)) }
}

fn get(dst: &mut [u8], src: usize) -> isize {
    if unsafe { super::uaccess::copy_from_user(dst.as_mut_ptr(), src, dst.len()) } == 0 { 0 } else { EFAULT }
}

const NT_PRSTATUS: usize = 1;
const NT_PRFPREG: usize = 2;
#[cfg(target_arch = "aarch64")]
const NT_ARM_TLS: usize = 0x401;
#[cfg(target_arch = "aarch64")]
const NT_ARM_HW_BREAK: usize = 0x402;
#[cfg(target_arch = "aarch64")]
const NT_ARM_HW_WATCH: usize = 0x403;
#[cfg(target_arch = "aarch64")]
const NT_ARM_SYSTEM_CALL: usize = 0x404;

/// Room for the largest register set.
const SET_MAX: usize = 528;

/// Register set `note` of `t`: its bytes, their number and the size of one entry.
fn regset(t: &Task, note: usize) -> Result<([u8; SET_MAX], usize, usize), isize> {
    let mut b = [0u8; SET_MAX];
    let (len, unit) = match note {
        NT_PRSTATUS => {
            let r = regs_of(t).ok_or(EIO)?;
            b[..NREGS * 8].copy_from_slice(as_bytes(&r));
            (NREGS * 8, 8)
        }
        NT_PRFPREG => {
            b[..FPREGS].copy_from_slice(&fpregs_of(t));
            (FPREGS, if cfg!(target_arch = "x86_64") { 8 } else { 4 })
        }
        #[cfg(target_arch = "aarch64")]
        NT_ARM_TLS => { b[..8].copy_from_slice(&t.ctx.tpidr_el0.to_ne_bytes()); (8, 8) }
        #[cfg(target_arch = "aarch64")]
        NT_ARM_SYSTEM_CALL => { b[..4].copy_from_slice(&t.ptrace.as_ref().map_or(u32::MAX, |l| l.nr as u32).to_ne_bytes()); (4, 4) }
        // Debug architecture 8, no free slot: a debugger then watches memory in single steps.
        #[cfg(target_arch = "aarch64")]
        NT_ARM_HW_BREAK | NT_ARM_HW_WATCH => { b[1] = 6; (264, 4) }
        _ => return Err(EINVAL),
    };
    Ok((b, len, unit))
}

fn set_regset(t: &mut Task, note: usize, b: &[u8; SET_MAX], n: usize) -> isize {
    match note {
        NT_PRSTATUS => set_regs(t, |r| for (w, v) in r.iter_mut().zip(b[..n].chunks_exact(8)) {
            *w = u64::from_ne_bytes([v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7]]);
        }),
        NT_PRFPREG => {
            // x86_64: all or nothing, as on Linux.
            if cfg!(target_arch = "x86_64") && n != FPREGS { return EINVAL; }
            let mut f = [0u8; FPREGS];
            f.copy_from_slice(&b[..FPREGS]);
            set_fpregs(t, &f)
        }
        #[cfg(target_arch = "aarch64")]
        NT_ARM_TLS => { t.ctx.tpidr_el0 = u64::from_ne_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]); 0 }
        #[cfg(target_arch = "aarch64")]
        NT_ARM_SYSTEM_CALL => {
            if let Some(l) = t.ptrace.as_deref_mut() { l.nr = i32::from_ne_bytes([b[0], b[1], b[2], b[3]]) as i64 as u64; }
            0
        }
        #[cfg(target_arch = "aarch64")]
        NT_ARM_HW_BREAK | NT_ARM_HW_WATCH => ENOSPC,
        _ => EINVAL,
    }
}

/// PTRACE_GETREGSET, and with `set` PTRACE_SETREGSET. As much as both sides have room for.
fn regset_req(pid: Pid, note: usize, iov: usize, set: bool) -> isize {
    let mut v = [0u8; 16];
    if get(&mut v, iov) != 0 { return EFAULT; }
    let word = |o: usize| usize::from_ne_bytes([v[o], v[o + 1], v[o + 2], v[o + 3], v[o + 4], v[o + 5], v[o + 6], v[o + 7]]);
    let (base, want) = (word(0), word(8));
    let read = |t: &Task| -> Result<([u8; SET_MAX], usize), isize> {
        let (b, len, unit) = regset(t, note)?;
        if want % unit != 0 { Err(EINVAL) } else { Ok((b, want.min(len))) }
    };
    let (now, n) = match with_stopped(pid, |rq, i| rq.get(i).ok_or(ESRCH).and_then(read)) { Ok(Ok(r)) => r, Ok(Err(e)) | Err(e) => return e };
    let r = if !set { put(base, &now[..n]) } else {
        let mut new = [0u8; SET_MAX];
        let r = get(&mut new[..n], base);
        if r != 0 { return r; }
        // The rest keeps what it has: only the caller changes a stopped thread.
        new[n..].copy_from_slice(&now[n..]);
        with_stopped(pid, |rq, i| rq.get_mut(i).map_or(ESRCH, |t| set_regset(t, note, &new, n))).unwrap_or_else(|e| e)
    };
    if r != 0 { return r; }
    put(iov + 8, &n.to_ne_bytes())
}

/// PTRACE_GET_SYSCALL_INFO: `struct ptrace_syscall_info`, `size` bytes of it at most. Returns the size it has.
fn syscall_info(pid: Pid, size: usize, dst: usize) -> isize {
    let r = with_stopped(pid, |rq, i| {
        let t = rq.get(i)?;
        let l = t.ptrace.as_ref()?;
        if l.frame == 0 { return None; }
        let f = unsafe { &*(l.frame as *const UserFrame) };
        #[cfg(target_arch = "x86_64")]
        let (ip, sp, args, ret) = (f.rip, f.rsp, [f.rdi, f.rsi, f.rdx, f.r10, f.r8, f.r9], f.rax);
        #[cfg(target_arch = "aarch64")]
        let (ip, sp, args, ret) = (f.elr_el1, f.sp_el0, [f.x[0], f.x[1], f.x[2], f.x[3], f.x[4], f.x[5]], f.x[0]);
        let mut b = [0u64; 10];
        // Linux names a side only to a tracer that asked for the 0x80 mark.
        let phase = if l.code == SIGTRAP | 0x80 { l.phase } else { Phase::None };
        b[1] = ip;
        b[2] = sp;
        let (op, len) = match phase {
            Phase::None | Phase::Inside => (0u64, 24),
            Phase::Entry => { b[3] = l.nr; b[4..10].copy_from_slice(&args); (1, 80) }
            Phase::Exit => { b[3] = ret; b[4] = ((ret as i64) < 0 && ret as i64 >= -4095) as u64; (2, 33) }
        };
        b[0] = op | (crate::seccomp::AUDIT_ARCH_NATIVE as u64) << 32;
        Some((b, len))
    });
    match r {
        Err(e) => e,
        Ok(None) => EIO,
        Ok(Some((b, len))) => {
            let e = put(dst, &as_bytes(&b)[..size.min(len)]);
            if e != 0 { e } else { len as isize }
        }
    }
}

/// The memory of the calling thread's stopped tracee `pid`, if it may look into it. Asked for every access: since the attach the
/// tracee may have become an image that must not be read or changed (Linux `ptracer_access_allowed`).
fn memory(pid: Pid) -> Result<super::TraceeMem, isize> {
    with_stopped(pid, |rq, i| {
        let t = rq.get(i)?;
        let leader = rq.find_pid(t.tgid)?;
        let ok = leader.dumpable || t.ptrace.as_ref().and_then(|l| l.cred.as_ref()).map_or(false, |c| c.capable(leader.mm_userns.id()));
        if ok { super::TraceeMem::of(rq, t) } else { None }
    })?.ok_or(EIO)
}

/// Bytes of a word at `addr` that are on its first page.
fn first_part(addr: usize) -> usize { (mm::buddy::PAGE_SIZE - addr % mm::buddy::PAGE_SIZE).min(8) }

fn peek(pid: Pid, addr: usize) -> Result<u64, isize> {
    let m = memory(pid)?;
    let mut w = [0u8; 8];
    let n = first_part(addr);
    if !m.read(addr, &mut w[..n]) || !m.read(addr.wrapping_add(n), &mut w[n..]) { return Err(EIO); }
    Ok(u64::from_ne_bytes(w))
}

fn poke(pid: Pid, addr: usize, word: u64) -> isize {
    let m = match memory(pid) { Ok(m) => m, Err(e) => return e };
    let w = word.to_ne_bytes();
    let n = first_part(addr);
    if m.write(addr, &w[..n]) && m.write(addr.wrapping_add(n), &w[n..]) { 0 } else { EIO }
}

/// `struct user` of x86_64 behind the registers: nothing is kept there but the debug registers, all 0.
#[cfg(target_arch = "x86_64")]
mod user_area {
    pub const SIZE: usize = 912;
    pub const DEBUG: core::ops::Range<usize> = 848..912;
}

#[cfg(target_arch = "x86_64")]
fn poke_user(pid: Pid, addr: usize, v: u64) -> isize {
    if addr % 8 != 0 || addr >= user_area::SIZE { return EIO; }
    with_stopped(pid, |rq, i| {
        let Some(t) = rq.get_mut(i) else { return ESRCH };
        if addr / 8 < NREGS { return set_regs(t, |r| r[addr / 8] = v); }
        // There is no slot for a hardware breakpoint; debuggers clear them all the same.
        if !user_area::DEBUG.contains(&addr) || matches!((addr - user_area::DEBUG.start) / 8, 4 | 5) { return EIO; }
        if v == 0 { 0 } else { ENOSPC }
    }).unwrap_or_else(|e| e)
}

/// ptrace(2). Every request but TRACEME, ATTACH and SEIZE is for the tracer thread alone; for anybody else the target does not
/// exist (ESRCH).
pub fn sys_ptrace(req: usize, pid: usize, addr: usize, data: usize) -> isize {
    const TRACEME: usize = 0;
    const PEEKTEXT: usize = 1;
    const PEEKDATA: usize = 2;
    #[cfg(target_arch = "x86_64")]
    const PEEKUSR: usize = 3;
    const POKETEXT: usize = 4;
    const POKEDATA: usize = 5;
    #[cfg(target_arch = "x86_64")]
    const POKEUSR: usize = 6;
    const CONT: usize = 7;
    const KILL: usize = 8;
    const SINGLESTEP: usize = 9;
    #[cfg(target_arch = "x86_64")]
    const GETREGS: usize = 12;
    #[cfg(target_arch = "x86_64")]
    const SETREGS: usize = 13;
    #[cfg(target_arch = "x86_64")]
    const GETFPREGS: usize = 14;
    #[cfg(target_arch = "x86_64")]
    const SETFPREGS: usize = 15;
    const ATTACH: usize = 16;
    const DETACH: usize = 17;
    const SYSCALL: usize = 24;
    const SETOPTIONS: usize = 0x4200;
    const GETEVENTMSG: usize = 0x4201;
    const GETSIGINFO: usize = 0x4202;
    const SETSIGINFO: usize = 0x4203;
    const GETREGSET: usize = 0x4204;
    const SETREGSET: usize = 0x4205;
    const SEIZE: usize = 0x4206;
    const INTERRUPT: usize = 0x4207;
    const LISTEN: usize = 0x4208;
    const GETSIGMASK: usize = 0x420a;
    const SETSIGMASK: usize = 0x420b;
    const GET_SYSCALL_INFO: usize = 0x420e;

    if !enabled() { return ENOSYS; }
    if req == TRACEME { return traceme(); }
    let pid = match u32::try_from(pid as i32) { Ok(p) if p != 0 => p, _ => return ESRCH };
    let Ok(pid) = crate::pidns::from_cur(pid) else { return ESRCH };
    let res = |r: Result<isize, isize>| r.unwrap_or_else(|e| e);
    match req {
        ATTACH => attach(pid, false, 0),
        SEIZE => {
            if addr != 0 { return EIO; }
            // Unknown options are EIO here and EINVAL in SETOPTIONS, as on Linux.
            if data & !(O_ALL as usize) != 0 { return EIO; }
            attach(pid, true, data as u32)
        }
        INTERRUPT => interrupt(pid),
        LISTEN => listen(pid),
        KILL => {
            // Linux sends it to any tracee of the caller, stopped or not.
            let me = super::current_pid();
            if !RUN_QUEUE.lock().find_pid_mut(pid).map_or(false, |t| link_to(t, me).is_some()) { return ESRCH; }
            let _ = super::deliver_signal(pid, SIGKILL, own_info());
            0
        }
        CONT => go_on(pid, data, TRACED),
        SYSCALL => go_on(pid, data, TRACED | SYSCALLS),
        SINGLESTEP => go_on(pid, data, TRACED | STEP),
        DETACH => {
            if data > 64 { return EIO; }
            let r = with_stopped(pid, |rq, i| { unlink(rq, i, data as u32); 0 });
            super::wake_up_an_idle_cpu();
            res(r)
        }
        SETOPTIONS => {
            if data & !(O_ALL as usize) != 0 { return EINVAL; }
            res(with_stopped(pid, |rq, i| {
                if let Some(l) = rq.get_mut(i).and_then(|t| t.ptrace.as_deref_mut()) { l.options = data as u32; }
                0
            }))
        }
        GETEVENTMSG => match with_stopped(pid, |rq, i| rq.get(i).and_then(|t| t.ptrace.as_ref()).map_or((0, false), |l| {
            (l.msg, matches!(l.code >> 8, EV_FORK..=EV_VFORK_DONE))
        })) {
            // The thread of a fork or exec event, in the caller's numbering.
            Ok((m, true)) => put(data, &(crate::pidns::to_v(crate::pidns::cur(), m as u32) as u64).to_ne_bytes()),
            Ok((m, false)) => put(data, &m.to_ne_bytes()),
            Err(e) => e,
        },
        GETSIGINFO => match with_stopped(pid, |rq, i| rq.get(i).and_then(|t| t.ptrace.as_ref()).and_then(|l| l.info)) {
            Ok(Some((sig, info))) => {
                let mut b = [0u8; 128];
                crate::signal::write_siginfo(&mut b, 0, sig, info);
                put(data, &b)
            }
            Ok(None) => EINVAL,
            Err(e) => e,
        },
        SETSIGINFO => {
            let mut b = [0u8; 128];
            if get(&mut b, data) != 0 { return EFAULT; }
            let new = crate::signal::read_siginfo(&b);
            res(with_stopped(pid, |rq, i| match rq.get_mut(i).and_then(|t| t.ptrace.as_deref_mut()).and_then(|l| l.info.as_mut()) {
                Some(info) => { *info = new; 0 }
                None => EINVAL,
            }))
        }
        GETSIGMASK => {
            if addr != 8 { return res(with_stopped(pid, |_, _| EINVAL)); }
            match with_stopped(pid, |rq, i| rq.get(i).map_or(0, |t| t.saved_sigmask.unwrap_or(t.signal_mask))) {
                Ok(m) => put(data, &m.to_ne_bytes()),
                Err(e) => e,
            }
        }
        SETSIGMASK => {
            if addr != 8 { return res(with_stopped(pid, |_, _| EINVAL)); }
            let mut m = [0u8; 8];
            if get(&mut m, data) != 0 { return EFAULT; }
            res(with_stopped(pid, |rq, i| {
                let Some(t) = rq.get_mut(i) else { return ESRCH };
                t.saved_sigmask = None;
                t.set_signal_mask(u64::from_ne_bytes(m));
                t.sig_kick();
                0
            }))
        }
        POKETEXT | POKEDATA => poke(pid, addr, data as u64),
        PEEKTEXT | PEEKDATA => match peek(pid, addr) { Ok(w) => put(data, &w.to_ne_bytes()), Err(e) => e },
        #[cfg(target_arch = "x86_64")]
        PEEKUSR => {
            if addr % 8 != 0 || addr >= user_area::SIZE { return EIO; }
            match regs(pid) { Ok(r) => put(data, &r.get(addr / 8).copied().unwrap_or(0).to_ne_bytes()), Err(e) => e }
        }
        #[cfg(target_arch = "x86_64")]
        POKEUSR => poke_user(pid, addr, data as u64),
        #[cfg(target_arch = "x86_64")]
        GETREGS => match regs(pid) { Ok(r) => put(data, as_bytes(&r)), Err(e) => e },
        #[cfg(target_arch = "x86_64")]
        SETREGS => {
            let mut b = [0u8; SET_MAX];
            if get(&mut b[..NREGS * 8], data) != 0 { return EFAULT; }
            res(with_stopped(pid, |rq, i| rq.get_mut(i).map_or(ESRCH, |t| set_regset(t, NT_PRSTATUS, &b, NREGS * 8))))
        }
        #[cfg(target_arch = "x86_64")]
        GETFPREGS => match with_stopped(pid, |rq, i| rq.get(i).map(fpregs_of)) {
            Ok(Some(f)) => put(data, &f),
            Ok(None) => ESRCH,
            Err(e) => e,
        },
        #[cfg(target_arch = "x86_64")]
        SETFPREGS => {
            let mut f = [0u8; FPREGS];
            if get(&mut f, data) != 0 { return EFAULT; }
            res(with_stopped(pid, |rq, i| rq.get_mut(i).map_or(ESRCH, |t| set_fpregs(t, &f))))
        }
        GETREGSET => regset_req(pid, addr, data, false),
        SETREGSET => regset_req(pid, addr, data, true),
        GET_SYSCALL_INFO => syscall_info(pid, addr, data),
        // The rest exists only for a tracee of the caller; what is not implemented is EIO, as an unknown request on Linux.
        _ => res(with_stopped(pid, |_, _| EIO)),
    }
}
