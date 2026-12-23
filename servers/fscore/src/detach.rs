//! `fscore::detach`: the one registry of lazily unmounted (MNT_DETACH) mounts, for every filesystem (serve-based
//! modules, memfs, f2fs). A detached mount is gone from the path tree and /proc/mounts but keeps its server, its
//! port, its device fence and its type pin until nothing holds it any more (`Detached::busy` is false); `reap`
//! then runs `Detached::finalize` (sync, checkpoint, port close, unfence) outside every registry lock.
//!
//! Hot-path cost while no mount is detached: one relaxed load of `count()` (every hook is gated on it).
//! `reap` sleeps (sync, port close): sleepable callers only; contexts that cannot sleep ask the kernel's
//! reaper task through the kick hook (`kernel/src/fsdetach.rs`).
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use spin::Mutex;

pub trait Detached: Send + Sync {
    /// IPC port of the detached mount.
    fn port(&self) -> u32;
    /// Block-device entry fenced by the mount (it stays "mounted" until `finalize` returns).
    fn dev(&self) -> Option<usize> { None }
    /// True while an open file, a mapping or another holder keeps the mount alive.
    fn busy(&self) -> bool;
    /// Final teardown; called exactly once, outside the registry lock.
    fn finalize(&self);
}

static LIST: Mutex<Vec<Arc<dyn Detached>>> = Mutex::new(Vec::new());
static N: AtomicUsize = AtomicUsize::new(0);
/// Devices whose mount left the registry (or its mount list) but whose server still syncs and holds the fence.
/// Lock order: the filesystem's own mount list -> LIST -> FINALIZING.
static FINALIZING: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// Number of detached mounts (relaxed): the gate of every hook.
pub fn count() -> usize { N.load(Ordering::Relaxed) }

/// Add a detached mount. The caller has already removed it from its own mount list (under that list's lock, so the
/// device never looks free in between).
pub fn register(e: Arc<dyn Detached>) {
    let mut g = LIST.lock();
    g.push(e);
    N.store(g.len(), Ordering::Relaxed);
}

/// True when a detached mount or a finalizing teardown still holds block device `dev`.
pub fn dev_busy(dev: usize) -> bool {
    LIST.lock().iter().any(|e| e.dev() == Some(dev)) || FINALIZING.lock().contains(&dev)
}
/// The block device of the detached mount on `port`.
pub fn dev_of(port: u32) -> Option<usize> { LIST.lock().iter().find(|e| e.port() == port).and_then(|e| e.dev()) }
/// A mount is leaving its list and will be finalized by the caller (plain umount): the device stays fenced meanwhile.
pub fn finalizing_begin(dev: Option<usize>) { if let Some(d) = dev { FINALIZING.lock().push(d); } }
/// Unmounts of block-device mounts under way (plain umount or reaper).
pub fn finalizing() -> bool { !FINALIZING.lock().is_empty() }
pub fn finalizing_end(dev: Option<usize>) {
    if let Some(d) = dev { let mut f = FINALIZING.lock(); if let Some(i) = f.iter().position(|x| *x == d) { f.remove(i); } }
}

/// Finish the detached mounts nothing holds any more. Sleeps.
pub fn reap() {
    if count() == 0 { return; }
    let done: Vec<Arc<dyn Detached>> = {
        let mut g = LIST.lock();
        let mut out = Vec::new();
        let mut fin = FINALIZING.lock();
        g.retain(|e| if !e.busy() {
            if let Some(d) = e.dev() { fin.push(d); }
            out.push(e.clone()); false } else { true });
        N.store(g.len(), Ordering::Relaxed);
        out
    };
    for e in done { e.finalize(); finalizing_end(e.dev()); }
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
pub fn ports() -> Vec<u32> { if count() == 0 { return Vec::new(); } LIST.lock().iter().map(|e| e.port()).collect() }
/// One line per detached mount, for the leak dump.
pub fn dump() -> Vec<(u32, bool)> { LIST.lock().iter().map(|e| (e.port(), e.busy())).collect() }
