//! What the path walk of a call has used: links followed (41 are ELOOP, as on Linux) and work.
//!
//! One walk is made of parts: the file system's, those of the VFS (`dots_walked`, the links of the tmpfs), and again the file
//! system's after each redirect. The count belongs to the calling task, and every part goes on where the last one stopped. Only
//! `handle_as` and the AF_UNIX entries own a count ([`scope`]); it is empty for a walk without links, which costs one load.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

pub const MAX_LINKS: u32 = 40;
/// Bytes of path looked up again because of `..` and links; Linux, which never starts again, has no such limit. The longest path
/// with `..` after each name of a directory 1000 names deep stays below it.
const MAX_WORK: u32 = 2 << 20;

/// By thread, in shards as the contexts of paths are (`mnt::callctx_get`): (thread, links, work).
#[repr(align(128))]
struct Shard { n: AtomicU32, m: spin::Mutex<Vec<(u32, u32, u32)>> }
static COUNTS: [Shard; 16] = [const { Shard { n: AtomicU32::new(0), m: spin::Mutex::new(Vec::new()) } }; 16];

/// (links, work) of the calling task's walk so far.
pub fn get() -> (u32, u32) {
    let me = sched::current_pid();
    let sh = &COUNTS[me as usize % COUNTS.len()];
    if sh.n.load(Ordering::Acquire) == 0 { return (0, 0); }
    sh.m.lock().iter().find(|e| e.0 == me).map_or((0, 0), |e| (e.1, e.2))
}

/// False: no memory for it.
#[must_use]
pub fn set(v: (u32, u32)) -> bool { put(sched::current_pid(), v) }

fn put(me: u32, v: (u32, u32)) -> bool {
    let sh = &COUNTS[me as usize % COUNTS.len()];
    if v == (0, 0) && sh.n.load(Ordering::Acquire) == 0 { return true; }
    let mut t = sh.m.lock();
    match t.iter().position(|e| e.0 == me) {
        Some(i) if v == (0, 0) => { t.swap_remove(i); }
        Some(i) => t[i] = (me, v.0, v.1),
        None if v == (0, 0) => {}
        None => { if t.try_reserve(1).is_err() { return false; } t.push((me, v.0, v.1)); }
    }
    sh.n.store(t.len() as u32, Ordering::Release);
    true
}

/// Thread `pid` is gone: one killed while it sleeps in a call never gets to clear its count.
pub fn exit(pid: u32) { let _ = put(pid, (0, 0)); }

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
    // The caller runs with interrupts masked and holds no lock.
    if sched::irqs_masked() { sched::irq_window(); }
    if sched::signal::fatal_signal_pending() { Err(-4) } else { Ok(()) }
}

/// Another part of the walk has counted up to `links`.
pub fn reached(links: u32) -> Result<(), i32> { spent(links.saturating_sub(get().0), 0) }
