//! `fscore::detach`: the one registry of lazily unmounted (MNT_DETACH) mounts, for every filesystem (serve-based
//! modules, memfs, f2fs). A detached mount is gone from the path tree and /proc/mounts but keeps its server, its
//! port, its device fence and its type pin until nothing holds it any more (`Detached::busy` is false); `reap`
//! then runs `Detached::finalize` (sync, checkpoint, port close, unfence) outside every registry lock.
//!
//! Hot-path cost while no mount is detached: one relaxed load of `count()` (every hook is gated on it).
//! `reap` sleeps (sync, port close): sleepable callers only; contexts that cannot sleep ask the kernel's
//! reaper task through the kick hook (`kernel/src/fsdetach.rs`).
use alloc::sync::Arc;
use alloc::{collections::BTreeMap, vec::Vec};
use core::sync::atomic::{fence, AtomicU64, AtomicUsize, Ordering};
use spin::Mutex;

use crate::room::gather;

pub trait Detached: Send + Sync {
    /// IPC port of the detached mount.
    fn port(&self) -> u32;
    /// Block-device entry fenced by the mount (it stays "mounted" until `finalize` returns).
    fn dev(&self) -> Option<usize> { None }
    /// True while an open file, a mapping or another holder keeps the mount alive.
    fn busy(&self) -> bool;
    /// Final teardown, outside the registry lock. Called once, unless it [`register`]s itself again because it could not finish.
    fn finalize(self: Arc<Self>);
}

/// By port. A tree, so that it grows in small nodes under the lock.
static LIST: Mutex<BTreeMap<u32, Arc<dyn Detached>>> = Mutex::new(BTreeMap::new());
static N: AtomicUsize = AtomicUsize::new(0);
/// What the unmount of a mount is known by while it is under way: the block device, or the port when there is none (a daemon's
/// or a network server's files).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Who { Dev(usize), Port(u32) }
impl Who { pub fn of(dev: Option<usize>, port: u32) -> Who { dev.map_or(Who::Port(port), Who::Dev) } }
/// The mounts that left the registry (or their mount list) but whose server still syncs and holds the device's fence.
/// Lock order: the filesystem's own mount list -> LIST -> FINALIZING.
/// With the number of the entry, which only grows.
static FINALIZING: Mutex<Vec<(Who, u64)>> = Mutex::new(Vec::new());
/// The next number. Under the lock of `FINALIZING`.
static NEXT: AtomicU64 = AtomicU64::new(0);
fn push(l: &mut Vec<(Who, u64)>, who: Who) { l.push((who, NEXT.fetch_add(1, Ordering::Relaxed))); }

/// Number of detached mounts (relaxed): the gate of every hook.
pub fn count() -> usize { N.load(Ordering::Relaxed) }

/// Add a detached mount. The caller has already removed it from its own mount list (under that list's lock, so the
/// device never looks free in between).
pub fn register(e: Arc<dyn Detached>) {
    let port = e.port();
    let mut g = LIST.lock();
    g.insert(port, e);
    N.store(g.len(), Ordering::Relaxed);
    drop(g);
    // Whoever makes the mount idle from here on sees it registered (`kick`); who did before is seen by the caller's `reap`.
    fence(Ordering::SeqCst);
}

/// True when a detached mount or a finalizing teardown still holds block device `dev`.
pub fn dev_busy(dev: usize) -> bool {
    LIST.lock().values().any(|e| e.dev() == Some(dev)) || FINALIZING.lock().iter().any(|e| e.0 == Who::Dev(dev))
}
/// The block device of the detached mount on `port`.
pub fn dev_of(port: u32) -> Option<usize> { LIST.lock().get(&port).and_then(|e| e.dev()) }
/// A mount is leaving its list and will be finalized by the caller (plain umount): the device stays fenced and sync(2) waits
/// meanwhile.
pub fn finalizing_begin(who: Who) { push(&mut FINALIZING.lock(), who); }
/// Unmounts of block-device mounts under way (plain umount or reaper).
pub fn finalizing() -> bool { FINALIZING.lock().iter().any(|e| matches!(e.0, Who::Dev(_))) }
/// The youngest entry of `who` goes: one teardown may be marked twice (by the umount that was killed and by the reaper), and
/// [`wait_begun`] must see the old mark until both are gone.
pub fn finalizing_end(who: Who) { let mut f = FINALIZING.lock(); if let Some(i) = f.iter().rposition(|x| x.0 == who) { f.remove(i); } }
/// [`finalizing_begin`] until it is dropped.
pub struct Finalizing(Option<Who>);
impl Finalizing {
    /// Of a block device; None marks nothing.
    pub fn new(dev: Option<usize>) -> Finalizing { let w = dev.map(Who::Dev); if let Some(w) = w { finalizing_begin(w); } Finalizing(w) }
    pub fn of(who: Who) -> Finalizing { finalizing_begin(who); Finalizing(Some(who)) }
}
impl Drop for Finalizing { fn drop(&mut self) { if let Some(w) = self.0 { finalizing_end(w); } } }

/// How long [`wait_begun`] waits for the servers of mounts without a device while nothing moves.
const QUIET_NS: u64 = 1_000_000_000;

/// Wait for the unmounts under way now, not for those that begin later. sync(2) needs it: a mount that is being torn down is in
/// no list any more and takes no sync, the teardown writes its data. `pause` sleeps for a moment; false: give up (a kill).
/// A block device is waited for until it is through. The others depend on a server, which may be any user's process: for them the
/// wait ends after a second (`now`, in ns) in which no unmount ended and no page was written, as that of sync(2) for a mounted one.
/// `dirty`: the pages of the mount on a port that are still to be written.
pub fn wait_begun(pause: &mut dyn FnMut() -> bool, now: &dyn Fn() -> u64, dirty: &dyn Fn(u32) -> usize) {
    let end = { let _g = FINALIZING.lock(); NEXT.load(Ordering::Relaxed) };
    while FINALIZING.lock().iter().any(|e| e.1 < end && matches!(e.0, Who::Dev(_))) { if !pause() { return; } }
    // What is left to do. The lock is not held in `dirty`; the entries are in the order of their numbers.
    let left = || {
        let (mut from, mut n) = (0, 0);
        loop {
            let next = FINALIZING.lock().iter().find_map(|e| match e.0 { Who::Port(p) if (from..end).contains(&e.1) => Some((p, e.1)), _ => None });
            let Some((port, nr)) = next else { return n };
            n += 1 + dirty(port);
            from = nr + 1;
        }
    };
    let (mut least, mut since) = (usize::MAX, now());
    loop {
        let (n, t) = (left(), now());
        if n == 0 { return; }
        if n < least { (least, since) = (n, t); }
        if t.saturating_sub(since) > QUIET_NS || !pause() { return; }
    }
}

/// The caller's thread finishes what it took out of a list, also when its process is killed meanwhile
/// (`ksync::must_finish_begin` / `_end`): nobody else knows the mount any more.
#[cfg(feature = "kstore")]
fn critical(on: bool) { use crate::filemap::PageStore; crate::kstore::KSTORE.critical(on) }
#[cfg(not(feature = "kstore"))]
fn critical(_on: bool) {}

/// Finish the detached mounts nothing holds any more, a few at a time: the lists do not grow with their number. Sleeps.
pub fn reap() {
    if count() == 0 { return; }
    critical(true);
    reap_all();
    critical(false);
}

fn reap_all() {
    const BATCH: usize = 64;
    let mut done: Vec<Arc<dyn Detached>> = Vec::new();
    while count() != 0 {
        done.reserve_exact(BATCH);
        {
            let mut g = LIST.lock();
            let mut fin = FINALIZING.lock();
            g.retain(|_, e| {
                if done.len() == BATCH || e.busy() { return true; }
                push(&mut fin, Who::of(e.dev(), e.port()));
                done.push(e.clone());
                false
            });
            N.store(g.len(), Ordering::Relaxed);
        }
        let last = done.len() < BATCH;
        for e in done.drain(..) { let who = Who::of(e.dev(), e.port()); e.finalize(); finalizing_end(who); }
        if last { return; }
    }
}

static KICK: AtomicUsize = AtomicUsize::new(0);
/// Install the hook that wakes the kernel's reaper task (`kernel/src/fsdetach.rs`).
pub fn set_kick_hook(f: fn()) { KICK.store(f as usize, Ordering::Release); }
/// Ask the reaper task to run `reap` in its own context. Safe under any lock and from non-sleeping contexts: hot
/// paths of a filesystem (close, unpin) only kick, they never finalize (possibly another filesystem's) mount.
pub fn kick() {
    if count() == 0 { return; }
    let f = KICK.load(Ordering::Acquire);
    if f != 0 { let f: fn() = unsafe { core::mem::transmute(f) }; f(); }
}

/// Ports of every detached mount (sync(2) walks them too: their dirty data is still live).
pub fn ports() -> impl Iterator<Item = u32> {
    gather(|| LIST.lock(), |g| g.len(), |g, l| for p in g.keys() { l.push(*p); }).into_iter()
}
/// Is the mount on `port` a detached one?
pub fn has(port: u32) -> bool { count() != 0 && LIST.lock().contains_key(&port) }
/// One line per detached mount, for the leak dump.
pub fn dump() -> impl Iterator<Item = (u32, bool)> {
    gather(|| LIST.lock(), |g| g.len(), |g, l| for (p, e) in g.iter() { l.push((*p, e.busy())); }).into_iter()
}
