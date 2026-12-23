//! What the path walk of a call has used: links followed (41 are ELOOP, as on Linux) and work.
//!
//! One walk is made of parts: the file system's, those of the VFS (`dots_walked`, the links of the tmpfs), and again the file
//! system's after each redirect. The count belongs to the calling task, and every part goes on where the last one stopped. Only
//! `handle_as` and the AF_UNIX entries own a count ([`scope`]); it is empty for a walk without links, which costs one load.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

pub const MAX_LINKS: u32 = 40;
/// Bytes of path looked up again because of `..` and links; Linux, which never starts again, has no such limit. To look at each
/// directory of the longest path takes 4 MiB, if all names have one letter; a [`Pass`] that does it for the first time is free.
const MAX_WORK: u32 = 16 << 20;

/// `args`: of a call with two paths what each has used, by the address the file system gets it at. `links` is the larger one.
#[derive(Clone, Copy)]
struct Count { thread: u32, links: u32, work: u32, args: [(usize, u32); 2] }

/// By thread, in shards as the contexts of paths are (`mnt::callctx_get`).
#[repr(align(128))]
struct Shard { n: AtomicU32, m: spin::Mutex<Vec<Count>> }
static COUNTS: [Shard; 16] = [const { Shard { n: AtomicU32::new(0), m: spin::Mutex::new(Vec::new()) } }; 16];

/// (links, work) of the calling task's walk so far.
pub fn get() -> (u32, u32) { mine().map_or((0, 0), |e| (e.links, e.work)) }

/// The links followed for the path at `ptr`.
pub fn links_at(ptr: usize) -> u32 {
    mine().map_or(0, |e| e.args.iter().find(|a| a.0 == ptr && ptr != 0).map_or(e.links, |a| a.1))
}

fn mine() -> Option<Count> {
    let me = sched::current_pid();
    let sh = &COUNTS[me as usize % COUNTS.len()];
    if sh.n.load(Ordering::Acquire) == 0 { return None; }
    sh.m.lock().iter().find(|e| e.thread == me).copied()
}

/// False: no memory for it.
#[must_use]
pub fn set(v: (u32, u32)) -> bool { put(sched::current_pid(), v, [(0, 0); 2]) }

/// The same for a call with two paths, `(address, links)`, that goes to a file system now.
#[must_use]
pub fn set_two(args: [(usize, u32); 2], work: u32) -> bool { put(sched::current_pid(), (args[0].1.max(args[1].1), work), args) }

fn put(me: u32, v: (u32, u32), args: [(usize, u32); 2]) -> bool {
    let sh = &COUNTS[me as usize % COUNTS.len()];
    if v == (0, 0) && sh.n.load(Ordering::Acquire) == 0 { return true; }
    let mut t = sh.m.lock();
    let new = Count { thread: me, links: v.0, work: v.1, args };
    match t.iter().position(|e| e.thread == me) {
        Some(i) if v == (0, 0) => { t.swap_remove(i); }
        Some(i) => t[i] = new,
        None if v == (0, 0) => {}
        None => { if t.try_reserve(1).is_err() { return false; } t.push(new); }
    }
    sh.n.store(t.len() as u32, Ordering::Release);
    true
}

/// Thread `pid` is gone: one killed while it sleeps in a call never gets to clear its count.
pub fn exit(pid: u32) { let _ = put(pid, (0, 0), [(0, 0); 2]); }

/// `f` with a count of its own.
pub fn scope<R>(f: impl FnOnce() -> R) -> R {
    let outer = get();
    let _ = set((0, 0));
    let r = f();
    let _ = set(outer);
    r
}

/// More links and work. ELOOP: too much. EINTR: the task is being killed.
pub fn spent(links: u32, work: usize) -> Result<(), i32> {
    let (l, w) = get();
    let v = (l + links, w.saturating_add(work.min(1 << 24) as u32));
    if v.0 > MAX_LINKS || v.1 > MAX_WORK { return Err(-40); }
    if !set(v) { return Err(-12); }
    pause()
}

/// ELOOP when `work` more would be too much, for a walk that counts by itself. Else as [`pause`].
pub fn look(work: usize) -> Result<(), i32> {
    if work.saturating_add(get().1 as usize) > MAX_WORK as usize { return Err(-40); }
    pause()
}

/// In a long walk: let interrupts in. EINTR: the task is being killed.
fn pause() -> Result<(), i32> {
    // The caller runs with interrupts masked and holds no lock.
    if sched::irqs_masked() { sched::irq_window(); }
    if sched::signal::fatal_signal_pending() { Err(-4) } else { Ok(()) }
}

/// A look at the directories of a path one after the other. The first one of a call is as long as the path is and free; after
/// links and `..` it counts.
pub struct Pass { work: usize, again: bool }
impl Pass {
    pub fn new() -> Pass { Pass { work: 0, again: get() != (0, 0) } }
    /// A prefix of `n` bytes is looked up.
    pub fn step(&mut self, n: usize) -> Result<(), i32> {
        self.work += n;
        if self.work <= 1 << 14 { return Ok(()); }
        let w = core::mem::take(&mut self.work);
        if self.again { spent(0, w) } else { pause() }
    }
    /// It goes on where a link leads.
    pub fn link(&mut self) { if !self.again { (self.again, self.work) = (true, 0); } }
    pub fn end(self) -> Result<(), i32> { if self.again { spent(0, self.work) } else { Ok(()) } }
}

/// Another part of the walk has counted up to `links`.
pub fn reached(links: u32) -> Result<(), i32> { spent(links.saturating_sub(get().0), 0) }
