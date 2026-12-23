//! ptrace(2): one thread watches another. This part is what strace needs and only reads: no request writes a register or memory
//! of the tracee. Reference: Linux `kernel/ptrace.c`, `kernel/signal.c`, `security/yama/yama_lsm.c`.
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

const EPERM: isize = -1;
const ESRCH: isize = -3;
const EINTR: isize = -4;
const EIO: isize = -5;
const ENOMEM: isize = -12;
const EFAULT: isize = -14;
const EINVAL: isize = -22;
const ENOSYS: isize = -38;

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

const O_TRACESYSGOOD: u32 = 1;
const O_TRACEFORK: u32 = 1 << EV_FORK;
const O_TRACEVFORK: u32 = 1 << EV_VFORK;
const O_TRACECLONE: u32 = 1 << EV_CLONE;
const O_TRACEEXEC: u32 = 1 << EV_EXEC;
const O_TRACEVFORKDONE: u32 = 1 << EV_VFORK_DONE;
const O_EXITKILL: u32 = 1 << 20;
const O_ALL: u32 = O_TRACESYSGOOD | O_TRACEFORK | O_TRACEVFORK | O_TRACECLONE | O_TRACEEXEC | O_TRACEVFORKDONE | O_EXITKILL;

/// Events, `PTRACE_EVENT_*`. The option of an event is `1 << event`.
const EV_FORK: u32 = 1;
const EV_VFORK: u32 = 2;
const EV_CLONE: u32 = 3;
const EV_EXEC: u32 = 4;
const EV_VFORK_DONE: u32 = 5;
const EV_STOP: u32 = 128;

/// Which side of a system call a stop is at.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase { None, Entry, Exit }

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
    nr: u32,
    frame: usize,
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
            tracer: 0, seized: false, options: 0, cred: None, stopped: false, killed: false, reported: false, listening: false,
            trap: false, code: 0, msg: 0, info: None, phase: Phase::None, nr: 0, frame: 0, resume_sig: 0, exec: (0, 0),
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
    super::request_poll_wake_key(super::signal_wake_key(tracer_tgid));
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

struct Stop { code: u32, msg: u64, info: Option<(u32, SigInfo)>, phase: Phase, nr: u32, frame: usize }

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
fn stop(s: Stop) -> End {
    let me = super::current_pid();
    let code = s.code;
    let (tracer, uid) = {
        let mut rq = RUN_QUEUE.lock();
        let Some(tgid) = rq.find_pid(me).filter(|t| linked(t)).map(|t| t.tgid) else { return End::Untraced };
        // Decided in the hold that parks: a kill from now on finds the stop and ends it.
        let no = if kill_pending(&rq, tgid) || rq.group_dying(tgid) { Some(End::Killed) }
            else if super::group_exiting_locked(&rq, me) { Some(End::Leaving) } else { None };
        let Some(t) = rq.find_pid_mut(me) else { return End::Killed };
        let uid = t.uid;
        let Some(l) = t.ptrace.as_deref_mut() else { return End::Untraced };
        if let Some(no) = no {
            // Nothing may ask for the same stop again on the way out.
            l.trap = false;
            return no;
        }
        l.code = s.code;
        l.msg = s.msg;
        l.info = s.info;
        l.phase = s.phase;
        l.nr = s.nr;
        l.frame = s.frame;
        l.reported = false;
        l.listening = false;
        l.killed = false;
        l.resume_sig = 0;
        l.stopped = true;
        let tracer = l.tracer;
        t.set_state(TaskState::Stopped);
        crate::signal::clear_block_fields(t);
        (tracer, uid)
    };
    crate::signal::notify_parent_state_change(me, tracer, uid, SigInfo::child_state(super::task::CLD_TRAPPED, me, uid, code & 0x7f));
    loop {
        super::yield_now("ptrace");
        let mut rq = RUN_QUEUE.lock();
        let Some(t) = rq.find_pid_mut(me) else { return End::Killed };
        let frozen = t.frozen && t.stop_pending;
        let Some(l) = t.ptrace.as_deref_mut() else { return End::Untraced };
        if l.stopped || frozen && !l.killed {
            // Woken by something else, or let go while the cgroup is frozen: the thaw makes it runnable.
            t.set_state(TaskState::Stopped);
            crate::signal::clear_block_fields(t);
            continue;
        }
        l.info = None;
        l.phase = Phase::None;
        l.frame = 0;
        if core::mem::take(&mut l.killed) { return End::Killed; }
        return End::Go(core::mem::take(&mut l.resume_sig));
    }
}

/// The caller has a trap or a group stop to report ([`trap_due`]), on its way to user mode.
pub(crate) fn trap(frame: usize) {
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
    stop(Stop { code, msg: 0, info, phase: Phase::None, nr: 0, frame });
}

fn own_info() -> SigInfo { SigInfo::user(super::current_pid(), super::current_uid()) }

/// `sig` has been dequeued and is about to act: the tracer may take it, change it or let it through. Returns the signal that
/// acts (0 = none), `info` then belongs to it.
pub(crate) fn signal_stop(frame: usize, sig: u32, info: &mut SigInfo) -> u32 {
    match stop(Stop { code: sig, msg: 0, info: Some((sig, *info)), phase: Phase::None, nr: 0, frame }) {
        // Leaving: a signal that ends the process still has to be handed to the thread that owns its end.
        End::Untraced | End::Leaving => sig,
        End::Killed => 0,
        End::Go(n) => {
            if n != 0 && n != sig { *info = own_info(); }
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

fn syscall_stop(frame: usize, nr: usize, phase: Phase) -> bool {
    let me = super::current_pid();
    let good = {
        let rq = RUN_QUEUE.lock();
        rq.find_pid(me).and_then(|t| t.ptrace.as_ref()).map_or(0, |l| if l.options & O_TRACESYSGOOD != 0 { 0x80 } else { 0 })
    };
    let code = SIGTRAP | good;
    let info = Some((SIGTRAP, SigInfo { si_code: code as i32, ..own_info() }));
    let msg = if phase == Phase::Entry { 1 } else { 2 };
    match stop(Stop { code, msg, info, phase, nr: nr as u32, frame }) {
        End::Killed | End::Leaving => false,
        End::Untraced => true,
        End::Go(sig) => {
            if sig != 0 { let _ = super::deliver_signal(me, sig, SigInfo::KERNEL); }
            true
        }
    }
}

/// A system call begins and the tracer wants to know. False: the thread is to die, the call must not run.
pub fn syscall_enter(frame: usize, nr: usize) -> bool { syscall_stop(frame, nr, Phase::Entry) }

/// A system call ends with `ret`, before a restart is decided. Only if the tracer still asks for it.
pub fn syscall_exit(frame: usize, nr: usize, ret: isize) {
    if super::current_seccomp().map_or(true, |s| s.trace() & SYSCALLS == 0) { return; }
    frame_set_ret(frame, ret);
    syscall_stop(frame, nr, Phase::Exit);
}

fn event(frame: usize, ev: u32, msg: u64) {
    let me = super::current_pid();
    let wanted = RUN_QUEUE.lock().find_pid(me).and_then(|t| t.ptrace.as_ref()).map_or(false, |l| l.tracer != 0 && l.options >> ev & 1 != 0);
    if !wanted { return; }
    let code = SIGTRAP | ev << 8;
    let info = Some((SIGTRAP, SigInfo { si_code: code as i32, ..own_info() }));
    stop(Stop { code, msg, info, phase: Phase::None, nr: 0, frame });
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

/// First return of a new task to user mode: a traced one stops here (`user_rip_fixup` on x86_64, `ret_to_user_fork` on aarch64).
#[no_mangle]
pub extern "C" fn ptrace_first_return(frame: usize) {
    if current_traced() { crate::signal::check_and_deliver_signals(frame); }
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
    let nr = super::LAST_SYSCALL[(pid as usize) & 1023].load(Ordering::Relaxed) >> 1 & 0xffff;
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

/// The new image of a traced thread is in place: report the exec and the end of the system call, then start it through an
/// ordinary user frame, so that signals and stops come before its first instruction.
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
            // As `arch_execve_return` builds it.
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
            core::arch::asm!("msr tpidr_el0, xzr", options(nomem, nostack, preserves_flags));
        }
    }
    let (legacy, old, nr) = {
        let rq = RUN_QUEUE.lock();
        rq.find_pid(super::current_pid()).and_then(|t| t.ptrace.as_ref())
            .map_or((false, 0, 0), |l| (l.tracer != 0 && !l.seized && l.options & O_TRACEEXEC == 0, l.exec.0, l.exec.1))
    };
    if legacy { let _ = super::deliver_signal(super::current_pid(), SIGTRAP, SigInfo::user(super::current_pid(), super::current_uid())); }
    else { event(frame, EV_EXEC, old as u64); }
    syscall_exit(frame, nr as usize, 0);
    // SAFETY: the frame is complete and lies at the top of this thread's own kernel stack, whose lower part is given up here.
    // Both stubs look for signals and stops first (`ptrace_first_return`).
    unsafe {
        #[cfg(target_arch = "x86_64")]
        core::arch::asm!("mov rsp, {f}", "jmp fork_ret_to_user", f = in(reg) frame, options(noreturn));
        #[cfg(target_arch = "aarch64")]
        core::arch::asm!("mov sp, {f}", "b ret_to_user_fork", f = in(reg) frame, options(noreturn));
    }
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

/// Let the tracee go on. `mode`: the trace bits for its way to the next stop.
fn go_on(pid: Pid, sig: usize, mode: u32) -> isize {
    if sig > 64 { return EIO; }
    let r = with_stopped(pid, |rq, i| if let Some(t) = rq.get_mut(i) { t.seccomp.set_trace(mode); resume(t, sig as u32); });
    if let Err(e) = r { return e; }
    super::wake_up_an_idle_cpu();
    0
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
    if linked(t) || p.tgid == t.tgid || !crate::cred::caps_within(p.caps[1], p, t) || !scope { return EPERM; }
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
        // At the entry of a call Linux shows -ENOSYS as its result; outside of one there is no call number.
        let rax = if l.phase == Phase::Entry { ENOSYS as u64 } else { f.rax };
        let orig = if l.phase == Phase::None { u64::MAX } else { l.nr as u64 };
        // The selectors are Linux's: debuggers recognise a 64-bit program by them.
        [f.r15, f.r14, f.r13, f.r12, f.rbp, f.rbx, f.r11, f.r10, f.r9, f.r8, rax, f.rcx, f.rdx, f.rsi, f.rdi, orig, f.rip,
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

fn get_regset(pid: Pid, note: usize, iov: usize) -> isize {
    const NT_PRSTATUS: usize = 1;
    #[cfg(target_arch = "aarch64")]
    const NT_ARM_TLS: usize = 0x401;
    #[cfg(target_arch = "aarch64")]
    const NT_ARM_SYSTEM_CALL: usize = 0x404;
    #[cfg(target_arch = "aarch64")]
    let first = |w: u64| { let mut b = [0u64; NREGS]; b[0] = w; b };
    let mut v = [0u64; 2];
    if unsafe { super::uaccess::copy_from_user(v.as_mut_ptr() as *mut u8, iov, 16) } != 0 { return EFAULT; }
    let (buf, len, unit) = match note {
        NT_PRSTATUS => match regs(pid) { Ok(r) => (r, NREGS * 8, 8), Err(e) => return e },
        #[cfg(target_arch = "aarch64")]
        NT_ARM_TLS => match with_stopped(pid, |rq, i| rq.get(i).map_or(0, |t| t.ctx.tpidr_el0)) {
            Ok(tls) => (first(tls), 8, 8),
            Err(e) => return e,
        },
        #[cfg(target_arch = "aarch64")]
        NT_ARM_SYSTEM_CALL => match with_stopped(pid, |rq, i| rq.get(i).and_then(|t| t.ptrace.as_ref())
            .map_or(u32::MAX, |l| if l.phase == Phase::None { u32::MAX } else { l.nr })) {
            Ok(nr) => (first(nr as u64), 4, 4),
            Err(e) => return e,
        },
        _ => return with_stopped(pid, |_, _| EINVAL).unwrap_or_else(|e| e),
    };
    let want = v[1] as usize;
    if want % unit != 0 { return EINVAL; }
    let n = want.min(len);
    let r = put(v[0] as usize, &as_bytes(&buf)[..n]);
    if r != 0 { return r; }
    put(iov + 8, &(n as u64).to_ne_bytes())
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
            Phase::None => (0u64, 24),
            Phase::Entry => { b[3] = l.nr as u64; b[4..10].copy_from_slice(&args); (1, 80) }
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

/// May the calling thread look into the memory of its stopped tracee `pid`? Asked for every access: since the attach the tracee
/// may have become an image that must not be read (Linux `ptracer_access_allowed`).
fn may_read(pid: Pid) -> Result<(), isize> {
    let ok = with_stopped(pid, |rq, i| {
        let Some(t) = rq.get(i) else { return false };
        let Some(leader) = rq.find_pid(t.tgid) else { return false };
        leader.dumpable || t.ptrace.as_ref().and_then(|l| l.cred.as_ref()).map_or(false, |c| c.capable(leader.mm_userns.id()))
    })?;
    if ok { Ok(()) } else { Err(EIO) }
}

fn peek(pid: Pid, addr: usize) -> Result<u64, isize> {
    may_read(pid)?;
    let mut w = [0u8; 8];
    let first = (mm::buddy::PAGE_SIZE - addr % mm::buddy::PAGE_SIZE).min(8);
    if !super::read_task_any(pid, addr, &mut w[..first]) || !super::read_task_any(pid, addr.wrapping_add(first), &mut w[first..]) { return Err(EIO); }
    Ok(u64::from_ne_bytes(w))
}

/// ptrace(2). Every request but TRACEME, ATTACH and SEIZE is for the tracer thread alone; for anybody else the target does not
/// exist (ESRCH).
pub fn sys_ptrace(req: usize, pid: usize, addr: usize, data: usize) -> isize {
    const TRACEME: usize = 0;
    const PEEKTEXT: usize = 1;
    const PEEKDATA: usize = 2;
    const PEEKUSR: usize = 3;
    const CONT: usize = 7;
    const KILL: usize = 8;
    #[cfg(target_arch = "x86_64")]
    const GETREGS: usize = 12;
    const ATTACH: usize = 16;
    const DETACH: usize = 17;
    const SYSCALL: usize = 24;
    const SETOPTIONS: usize = 0x4200;
    const GETEVENTMSG: usize = 0x4201;
    const GETSIGINFO: usize = 0x4202;
    const GETREGSET: usize = 0x4204;
    const SEIZE: usize = 0x4206;
    const INTERRUPT: usize = 0x4207;
    const LISTEN: usize = 0x4208;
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
        PEEKTEXT | PEEKDATA => match peek(pid, addr) { Ok(w) => put(data, &w.to_ne_bytes()), Err(e) => e },
        PEEKUSR => {
            if addr % 8 != 0 || addr / 8 >= NREGS || cfg!(target_arch = "aarch64") { return EIO; }
            match regs(pid) { Ok(r) => put(data, &r[addr / 8].to_ne_bytes()), Err(e) => e }
        }
        #[cfg(target_arch = "x86_64")]
        GETREGS => match regs(pid) { Ok(r) => put(data, as_bytes(&r)), Err(e) => e },
        GETREGSET => get_regset(pid, addr, data),
        GET_SYSCALL_INFO => syscall_info(pid, addr, data),
        // The rest exists only for a tracee of the caller; what is not implemented is EIO, as an unknown request on Linux.
        _ => res(with_stopped(pid, |_, _| EIO)),
    }
}
