//! Programs that the kernel starts for itself (`kmod.helper=1`: modprobe). See docs/kernel/modules.md, "The modprobe helper".
//!
//! A helper is a new task and no fork of the task that needs it: root, all capabilities, the initial namespaces, the default
//! limits and no parent. It inherits nothing.
//!
//! A request's place belongs to the helper until its process ends, also when the caller has stopped waiting. A helper is
//! born reported: nothing ever waits for it with `wait4`, so no zombie and no exit record can stay behind.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, Ordering};
use spin::Mutex;

use crate::task::{Pid, Task};
use crate::{ksync, KERNEL_STACK_SIZE, RUN_QUEUE};

/// Requests at once, and how long a further one waits for a place (Linux: 50 and 5 s).
pub const MAX: usize = 50;
const SLOT_WAIT_NS: u64 = 5_000_000_000;
/// How deep requests of a helper's own descendants may nest.
pub const MAX_DEPTH: u8 = 4;
/// Longest chain of parents looked at for a helper.
const CHAIN: usize = 256;

#[derive(Clone, Copy)]
struct Entry {
    used: bool,
    pid: Pid,
    depth: u8,
    /// `execve` has opened its program: an error after that is not about a missing program.
    found: bool,
    execed: bool,
    /// The requester still holds its `Slot`.
    held: bool,
    /// The helper's process has ended: exit code and terminating signal.
    end: Option<(i32, u32)>,
}
const FREE: Entry = Entry { used: false, pid: 0, depth: 0, found: false, execed: false, held: false, end: None };

/// Lock order: RUN_QUEUE before TABLE. Nothing is waited for with either held.
static TABLE: Mutex<[Entry; MAX]> = Mutex::new([FREE; MAX]);
/// Requests in the table; 0 keeps `execed` off the exec path.
static LIVE: AtomicU32 = AtomicU32::new(0);
static ROOM: ksync::KWaitQueue = ksync::KWaitQueue::new();

/// Requesters waiting for their helper to end.
static ENDED: ksync::KWaitQueue = ksync::KWaitQueue::new();

/// The requester's hold on a place among the requests. Dropping it gives the place back if the helper has ended or never
/// ran; else the place stays taken until it does (`note_end`).
pub struct Slot(usize);
impl Drop for Slot {
    fn drop(&mut self) {
        let free = {
            let mut t = TABLE.lock();
            let e = &mut t[self.0];
            e.held = false;
            let free = e.pid == 0 || e.end.is_some();
            if free { *e = FREE; LIVE.fetch_sub(1, Ordering::Release); }
            free
        };
        if free { ROOM.wake_one(); }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refused { Busy, TooDeep }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum End {
    /// The program file does not exist. (A missing interpreter of one that does is `NotRun`.)
    NoProgram,
    /// The program is there, or may be, but did not get to run: the errno of `execve`, or 0 and a signal before it.
    NotRun(i32, u32),
    Exited(i32),
    Killed(u32),
    /// The time was up or the caller was killed; the helper finishes by itself and keeps its place until then.
    Left,
}

const ENOENT: i32 = 2;
const ENOTDIR: i32 = 20;

/// Depth of a request of the current task: 0, or one more than that of the helper it descends from.
fn depth_of_caller() -> u8 {
    if LIVE.load(Ordering::Acquire) == 0 { return 0; }
    let rq = RUN_QUEUE.lock();
    let table = TABLE.lock();
    let mut pid = crate::current_pid();
    for _ in 0..CHAIN {
        let Some(t) = rq.find_pid(pid) else { return 0 };
        if let Some(e) = table.iter().find(|e| e.used && e.end.is_none() && e.pid == t.tgid && e.pid != 0) { return e.depth + 1; }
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
                t[i] = Entry { used: true, depth, held: true, ..FREE };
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
    let stack = crate::alloc_kstack().ok_or(0u32)?;
    let Some(pid) = crate::try_alloc_pid() else { crate::free_kstack(stack); return Err(0) };
    let mut task = Task::new_userspace(pid, entry, sp, stack, KERNEL_STACK_SIZE, as_.page_table_root);
    task.kernel_stack = stack;
    as_.owner_tgid.store(pid as usize, Ordering::Relaxed);
    task.address_space = Some(Arc::new(as_));
    // Born reported (see the top of this file). `execve` keeps the mark.
    task.wait_reported = true;
    let first = crate::ns::first_mntns();
    if first != 0 { task.mntns = crate::ns::NsRef::get(first); }
    TABLE.lock()[slot.0].pid = pid;
    before(pid);
    if !crate::lock_rq_room(1).enqueue(task) {
        crate::free_kstack(stack);
        TABLE.lock()[slot.0].pid = 0;
        return Err(pid);
    }
    crate::wake_up_an_idle_cpu();
    Ok(pid)
}

/// `execve` of the current task has found the file it was asked for.
#[inline]
pub fn note_found() {
    if LIVE.load(Ordering::Acquire) == 0 { return; }
    let pid = crate::current_tgid();
    if let Some(e) = TABLE.lock().iter_mut().find(|e| e.used && e.pid == pid) { e.found = true; }
}

/// The current task has executed a program (`exec_commit_ids`).
#[inline]
pub(crate) fn note_exec(pid: Pid) {
    if LIVE.load(Ordering::Acquire) == 0 { return; }
    if let Some(e) = TABLE.lock().iter_mut().find(|e| e.used && e.pid == pid) { e.execed = true; }
}

/// A request is in the table (cheap; for the exit path).
#[inline]
pub(crate) fn any() -> bool { LIVE.load(Ordering::Acquire) != 0 }

/// The process `tgid` ends (`exit` of its last thread). No locks held.
#[inline]
pub(crate) fn note_end(tgid: Pid, code: i32, signal: u32) {
    if LIVE.load(Ordering::Acquire) == 0 { return; }
    let held = {
        let mut t = TABLE.lock();
        let Some(e) = t.iter_mut().find(|e| e.used && e.pid == tgid && e.end.is_none()) else { return };
        let held = e.held;
        if held { e.end = Some((code, signal)); } else { *e = FREE; LIVE.fetch_sub(1, Ordering::Release); }
        held
    };
    if held { ENDED.wake_all(); } else { ROOM.wake_one(); }
}

/// Wait for the helper of `slot` until `deadline` (`monotonic_ns`).
pub fn wait(slot: &Slot, deadline: u64) -> End {
    ENDED.wait_event_killable_deadline(|| TABLE.lock()[slot.0].end.is_some(), deadline);
    let e = TABLE.lock()[slot.0];
    match e.end {
        None => End::Left,
        Some((code, 0)) if !e.execed => if !e.found && (code == ENOENT || code == ENOTDIR) { End::NoProgram } else { End::NotRun(code, 0) },
        Some((_, sig)) if !e.execed => End::NotRun(0, sig),
        Some((code, 0)) => End::Exited(code),
        Some((_, sig)) => End::Killed(sig),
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
