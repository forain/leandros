//! A group kill (exit_group, a fatal signal, execve) and the threads it finds in the middle of a system call.
//!
//! With `sched.killunwind=0` the killer takes such a thread out of the run queue where it sleeps and frees its kernel stack: no destructor
//! on that stack ever runs, so every buffer, reference, counter and flag the call held stays behind (only threads with a
//! sleeping lock or a `ksync::must_finish_begin` section are let out first). By default (`=1`) the thread leaves the
//! call by itself, as on Linux: the kill wakes it, its wait sees the dying group (`signal::has_deliverable_signal`,
//! `signal::fatal_signal_pending`) and returns an error, the stack unwinds, and the thread runs its own `exit()` at its return to
//! user mode. For an `execve` it parks there instead (`signal::park_for_group_exit`), and is taken with an empty stack.
//!
//! Nothing is reaped in the middle of a system call then: a wait that ignores the kill keeps its process, as on Linux. The file
//! below names such threads and their system calls, and an `execve` that waits for one says so in the log every 5 s.
//!
//! `/proc/leandros_killunwind` shows the counters. Writes (CAP_SYS_ADMIN, checked by the VFS): `on`, `off`.
//! See docs/kernel/processes.md.

use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use crate::slot;
use crate::task::{Pid, Task, TaskState};

static ON: AtomicBool = AtomicBool::new(false);
static EVER: AtomicBool = AtomicBool::new(false);

/// Threads reaped in place inside a system call, by what they did: blocked, ready (preempted), stopped.
static IN_PLACE: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// Threads reaped in place in a page fault from user mode, with a buffer or references in hand.
static IN_FAULT: AtomicU64 = AtomicU64::new(0);
/// Threads woken so that they leave their system call.
static WOKEN: AtomicU64 = AtomicU64::new(0);
/// Group kills that had to wait for a member, and the longest group kill.
static WAITED: AtomicU64 = AtomicU64::new(0);
static LONGEST_US: AtomicU64 = AtomicU64::new(0);
/// The last threads reaped in place: pid, system call. Rows are written under RUN_QUEUE.
const LAST: usize = 16;
static LAST_N: AtomicU32 = AtomicU32::new(0);
static LAST_ROW: [AtomicU64; LAST] = [const { AtomicU64::new(0) }; LAST];

#[inline]
pub fn on() -> bool { ON.load(Relaxed) }
/// At boot, or from a task.
pub fn set_on(v: bool) {
    if v { EVER.store(true, Relaxed); }
    ON.store(v, Relaxed)
}

/// Was the option on at any time? A process whose end began then (`Task::group_dying`) goes on ending that way after `off`, as
/// nobody reaps its threads.
#[inline]
pub(crate) fn ever_on() -> bool { EVER.load(Relaxed) }

/// With the option on, a thread inside `exit()` has no signals any more, as on Linux after `exit_signals`: what it still does,
/// such as the FLUSH of a FUSE file, must not be cut short by the kill that made it exit, or by one that comes later.
#[inline]
pub(crate) fn past_signals(t: &Task) -> bool { t.exiting && on() }

/// With the option on: the running thread is inside `exit()`. True: a signal ended its process, or SIGKILL has come since.
pub fn in_exit() -> Option<bool> {
    if !on() { return None; }
    let rq = crate::RUN_QUEUE.lock();
    let t = rq.find_pid(crate::current_pid()).filter(|t| t.exiting)?;
    let kill = 1u64 << (crate::signal::SIGKILL - 1);
    Some(t.term_signal != 0 || t.signal_pending & kill != 0
        || rq.find_pid(t.tgid).map_or(false, |l| l.term_signal != 0 || l.shared_signal_pending & kill != 0))
}

/// [`in_exit`] of a process that ends, not of one thread among others that go on.
pub(crate) fn process_leaves() -> bool {
    if !on() { return false; }
    let rq = crate::RUN_QUEUE.lock();
    let Some(t) = rq.find_pid(crate::current_pid()).filter(|t| t.exiting) else { return false };
    rq.group_dying(t.tgid) || rq.thread_slots(t.tgid).filter_map(|i| rq.get(i))
        .all(|x| x.tgid != t.tgid || x.exiting || x.state == TaskState::Zombie)
}

/// `t` has been told that its process is dying: its waits end by themselves (`RunQueue::end_wait_if_dying`). Under RUN_QUEUE.
pub(crate) fn note_looked(t: &Task) {
    if t.slot != slot::NO_SLOT { slot::slot(t.slot as usize).kill_seen.store(u8::MAX, Relaxed); }
}

/// Is the running thread being killed? With the option on also inside `exit()`, where it sees no signals any more. What it still
/// allocates it needs to reach its end. This tells no wait of the kill (`signal::fatal_pending`).
pub(crate) fn dying() -> bool {
    (on() && crate::RUN_QUEUE.lock().find_pid(crate::current_pid()).map_or(false, |t| t.exiting)) || crate::signal::fatal_pending(false)
}

/// With the option on: the running thread is on its way out and gives a copy to or from user memory up instead of waiting for a page.
/// Not a thread that ends while others of its process go on: one of them may sleep until its number is cleared
/// (`set_tid_address`), and the memory the end of the process sets free does not come.
pub(crate) fn leaving() -> bool {
    if !on() || crate::current_sig_quiet() { return false; }
    let ends = crate::RUN_QUEUE.lock().find_pid(crate::current_pid()).map_or(false, |t| t.exiting);
    if ends { process_leaves() } else { crate::signal::fatal_pending(false) }
}

/// The system call `t` is in. Exact for a task that is on no CPU (its last switch-back stored it before it let the task go);
/// for one on a CPU a snapshot, wrong if the CPU switches meanwhile.
pub(crate) fn syscall_of(t: &Task) -> Option<u32> {
    if t.slot == slot::NO_SLOT { return None; }
    let nr = match t.on_cpu() { Some(c) => crate::syscall_on_cpu(c), None => t.sc_saved_nr() };
    (nr != crate::NO_SYSCALL).then_some(nr & 0xffff)
}

/// The running thread is in the part of a page fault that reads a file, waits for the file system or fetches shared pages: it
/// holds a buffer and references to a file or to pages, and nothing on its stack may be dropped unseen.
pub(crate) struct FaultMark(Option<usize>);

impl FaultMark {
    pub fn new() -> Self {
        let i = crate::current_slot_idx();
        if let Some(i) = i { slot::slot(i).in_fault.store(true, Relaxed); }
        FaultMark(i)
    }
}

impl Drop for FaultMark {
    fn drop(&mut self) { if let Some(i) = self.0 { slot::slot(i).in_fault.store(false, Relaxed); } }
}

fn in_fault(t: &Task) -> bool { t.slot != slot::NO_SLOT && slot::slot(t.slot as usize).in_fault.load(Relaxed) }

/// Must the killer let `t` leave its system call (or a page fault that sleeps) by itself? Not one inside `exit()`: that call never returns, and the
/// thread is done once it is a Zombie.
pub(crate) fn must_unwind(t: &Task) -> bool { on() && (syscall_of(t).is_some() || in_fault(t)) && may_unwind(t) }

/// [`must_unwind`] for the dispatch loop, which has switched away from `t` but not let go of it yet.
pub(crate) fn must_unwind_switched(t: &Task) -> bool { on() && (t.sc_saved_nr() != crate::NO_SYSCALL || in_fault(t)) && may_unwind(t) }

fn may_unwind(t: &Task) -> bool {
    !t.exiting && t.slot != slot::NO_SLOT
}

/// `t`, off the CPU for good and in state `was` before, is reaped in place. Under RUN_QUEUE.
pub(crate) fn note_reaped(t: &Task, was: TaskState) {
    let nr = t.sc_saved_nr();
    if t.exiting { return; }
    if nr == crate::NO_SYSCALL {
        if in_fault(t) { IN_FAULT.fetch_add(1, Relaxed); }
        return;
    }
    let nr = nr & 0xffff;
    IN_PLACE[match was { TaskState::Blocked => 0, TaskState::Stopped => 2, _ => 1 }].fetch_add(1, Relaxed);
    let i = LAST_N.fetch_add(1, Relaxed) as usize % LAST;
    LAST_ROW[i].store((t.pid as u64) << 32 | nr as u64, Relaxed);
}

pub(crate) fn note_woken(n: usize) { WOKEN.fetch_add(n as u64, Relaxed); }

pub(crate) fn note_kill(ns: u64, waited: bool) {
    if waited { WAITED.fetch_add(1, Relaxed); }
    LONGEST_US.fetch_max(ns / 1000, Relaxed);
}

/// The text of `/proc/leandros_killunwind`.
pub fn render(s: &mut impl Write) {
    let v = |a: &AtomicU64| a.load(Relaxed);
    let _ = writeln!(s, "mode {}", if on() { "on" } else { "off" });
    let _ = writeln!(s, "in_place_blocked {}\nin_place_ready {}\nin_place_stopped {}\nin_place_fault {}",
                     v(&IN_PLACE[0]), v(&IN_PLACE[1]), v(&IN_PLACE[2]), v(&IN_FAULT));
    let _ = writeln!(s, "woken {}\nkills_waited {}\nlongest_kill_us {}", v(&WOKEN), v(&WAITED), v(&LONGEST_US));
    let _ = writeln!(s, "reserve_taken {}", mm::buddy::dying_took());
    // Threads of dying processes that are still in the kernel: pid, system call (-1 = a page fault), ms since the kill.
    let mut late = [(0 as Pid, 0i64, 0u64); LAST];
    let mut nlate = 0;
    {
        let rq = crate::RUN_QUEUE.lock();
        let now = crate::monotonic_ns();
        for t in rq.live_slots().filter_map(|i| rq.get(i)) {
            if nlate == LAST { break; }
            if t.state == TaskState::Zombie || !must_unwind(t) { continue; }
            let Some(l) = rq.find_pid(t.tgid).filter(|l| l.group_dying != 0) else { continue };
            late[nlate] = (t.pid, syscall_of(t).map_or(-1, |n| n as i64), now.saturating_sub(l.group_dying) / 1_000_000);
            nlate += 1;
        }
    }
    for (tid, nr, ms) in &late[..nlate] { let _ = writeln!(s, "dying tid {} syscall {} ms {}", tid, nr, ms); }
    let n = LAST_N.load(Relaxed) as usize;
    for k in n.saturating_sub(LAST)..n {
        let r = LAST_ROW[k % LAST].load(Relaxed);
        let _ = writeln!(s, "last tid {} syscall {}", r >> 32, r as u32);
    }
}

/// One command written to `/proc/leandros_killunwind`: 0 or -errno.
pub fn control(cmd: &str) -> i32 {
    match cmd.trim() {
        "on" => set_on(true),
        "off" => set_on(false),
        _ => return -22,
    }
    0
}
