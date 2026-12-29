//! Programs that the kernel starts for itself (`kmod.helper=1`: modprobe). See docs/kernel/modules.md, "The modprobe helper".
//!
//! A helper is a new task and no fork of the task that needs it: root, all capabilities, the initial namespaces, the default
//! limits and no parent. It inherits nothing.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, Ordering};
use spin::Mutex;

use crate::runqueue::{self, RunQueue};
use crate::task::{Pid, Task};
use crate::{ksync, WaitSel, WaitTry, WaitWhat, KERNEL_STACK_SIZE, RUN_QUEUE};

/// Requests at once, and how long a further one waits for a place (Linux: 50 and 5 s).
pub const MAX: usize = 50;
const SLOT_WAIT_NS: u64 = 5_000_000_000;
/// How deep requests of a helper's own descendants may nest.
pub const MAX_DEPTH: u8 = 4;
/// Longest chain of parents looked at for a helper.
const CHAIN: usize = 256;

#[derive(Clone, Copy)]
struct Entry { used: bool, pid: Pid, depth: u8, execed: bool }
const FREE: Entry = Entry { used: false, pid: 0, depth: 0, execed: false };

/// Lock order: RUN_QUEUE before TABLE.
static TABLE: Mutex<[Entry; MAX]> = Mutex::new([FREE; MAX]);
/// Requests in the table; 0 keeps `execed` off the exec path.
static LIVE: AtomicU32 = AtomicU32::new(0);
static ROOM: ksync::KWaitQueue = ksync::KWaitQueue::new();

/// The caller's place among the requests; dropping it gives the place back.
pub struct Slot(usize);
impl Drop for Slot {
    fn drop(&mut self) {
        TABLE.lock()[self.0] = FREE;
        LIVE.fetch_sub(1, Ordering::Release);
        ROOM.wake_one();
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refused { Busy, TooDeep }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum End {
    /// The program could not be executed.
    NoProgram,
    Exited(i32),
    Killed(u32),
    /// The time was up or the caller was killed; the helper finishes by itself.
    Left,
}

/// Depth of a request of the current task: 0, or one more than that of the helper it descends from.
fn depth_of_caller() -> u8 {
    if LIVE.load(Ordering::Acquire) == 0 { return 0; }
    let rq = RUN_QUEUE.lock();
    let table = TABLE.lock();
    let mut pid = crate::current_pid();
    for _ in 0..CHAIN {
        let Some(t) = rq.find_pid(pid) else { return 0 };
        if let Some(e) = table.iter().find(|e| e.used && e.pid == t.tgid && e.pid != 0) { return e.depth + 1; }
        pid = rq.find_pid(t.tgid).map_or(0, |l| l.ppid);
        if pid == 0 { return 0; }
    }
    0
}

/// A place for one request. Waits when all are taken.
pub fn slot() -> Result<Slot, Refused> {
    let depth = depth_of_caller();
    if depth > MAX_DEPTH { return Err(Refused::TooDeep); }
    let mut got = None;
    ROOM.wait_event_killable_deadline(|| {
        let mut t = TABLE.lock();
        if got.is_none() {
            if let Some(i) = t.iter().position(|e| !e.used) {
                t[i] = Entry { used: true, pid: 0, depth, execed: false };
                LIVE.fetch_add(1, Ordering::Release);
                got = Some(Slot(i));
            }
        }
        got.is_some()
    }, ksync::deadline_after(SLOT_WAIT_NS));
    got.ok_or(Refused::Busy)
}

/// Start the program in `as_` as the helper of `slot`. `before(pid)` runs before the task can: it sets up what other parts
/// of the kernel keep per process. Err(pid): it did not start, and `before` has run for `pid` if that is not 0.
pub fn spawn(slot: &Slot, entry: usize, sp: usize, as_: mm::vmm::AddressSpace, before: impl FnOnce(Pid)) -> Result<Pid, Pid> {
    let pid = crate::try_alloc_pid().ok_or(0u32)?;
    let stack = crate::alloc_kstack().ok_or(0u32)?;
    let mut task = Task::new_userspace(pid, entry, sp, stack, KERNEL_STACK_SIZE, as_.page_table_root);
    task.kernel_stack = stack;
    as_.owner_tgid.store(pid as usize, Ordering::Relaxed);
    task.address_space = Some(Arc::new(as_));
    let first = crate::ns::first_mntns();
    if first != 0 { task.mntns = crate::ns::NsRef::get(first); }
    TABLE.lock()[slot.0].pid = pid;
    before(pid);
    if !crate::lock_rq_room(1).enqueue(task) {
        crate::free_kstack(stack);
        return Err(pid);
    }
    crate::wake_up_an_idle_cpu();
    Ok(pid)
}

/// The current task has executed a program (`exec_commit_ids`).
#[inline]
pub(crate) fn note_exec(pid: Pid) {
    if LIVE.load(Ordering::Acquire) == 0 { return; }
    if let Some(e) = TABLE.lock().iter_mut().find(|e| e.used && e.pid == pid) { e.execed = true; }
}

/// Wait for the helper `pid` of `slot` until `deadline` (`monotonic_ns`).
pub fn wait(slot: &Slot, pid: Pid, deadline: u64) -> End {
    loop {
        match crate::wait_try(WaitSel::Pid(pid), 0, WaitWhat::EXITED) {
            WaitTry::Reaped(_, st, _) => {
                if !TABLE.lock()[slot.0].execed { return End::NoProgram; }
                return if st.term_signal != 0 { End::Killed(st.term_signal as u32) } else { End::Exited(st.code as i32) };
            }
            WaitTry::NoChildren => return End::Left,
            _ => {}
        }
        let now = crate::monotonic_ns();
        if now >= deadline || crate::signal::fatal_signal_pending() { leave(pid); return End::Left; }
        // The exit wakes this tag; the second is only a backstop, as in wait4.
        crate::block_on_poll_prepare_masked(deadline.min(now + 1_000_000_000), crate::poll_tag(crate::poll_class::WAIT, 0));
        if matches!(crate::wait_peek(WaitSel::Pid(pid), 0, WaitWhat::EXITED), WaitTry::StillRunning)
            && !crate::signal::fatal_signal_pending() {
            crate::block_on_poll_commit();
        } else {
            crate::block_on_poll_cancel();
        }
    }
}

/// Nobody waits for `pid` any more: its end is not to stay as a zombie.
fn leave(pid: Pid) {
    {
        let mut rq = RUN_QUEUE.lock();
        mark_reported(&mut rq, pid);
    }
    // It may have ended just before.
    let _ = crate::wait_try(WaitSel::Pid(pid), 0, WaitWhat::EXITED);
}

fn mark_reported(rq: &mut RunQueue, pid: Pid) {
    if let Some(t) = rq.find_pid_mut(pid) {
        t.wait_reported = true;
        runqueue::TASK_GEN.fetch_add(1, Ordering::Release);
    }
}

// ── /proc/sys/kernel/modprobe ────────────────────────────────────────────────

/// Linux's KMOD_PATH_LEN.
pub const PATH_MAX: usize = 256;
const DEFAULT: &[u8] = b"/usr/sbin/modprobe";
static PATH: Mutex<([u8; PATH_MAX], usize)> = Mutex::new({
    let mut p = [0u8; PATH_MAX];
    let mut i = 0;
    while i < DEFAULT.len() { p[i] = DEFAULT[i]; i += 1; }
    (p, DEFAULT.len())
});
pub fn modprobe_path() -> ([u8; PATH_MAX], usize) { *PATH.lock() }
/// Up to a NUL or a line end; empty: the kernel loads no modules by itself.
pub fn set_modprobe_path(p: &[u8]) -> isize {
    let n = p.iter().position(|&c| c == 0 || c == b'\n').unwrap_or(p.len());
    if n >= PATH_MAX { return -22; }
    let mut t = PATH.lock();
    t.0[..n].copy_from_slice(&p[..n]);
    t.1 = n;
    0
}
