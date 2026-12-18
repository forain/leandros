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
/// A mount is leaving its list and will be finalized by the caller (plain umount): the device stays fenced meanwhile.
pub fn finalizing_begin(dev: Option<usize>) { if let Some(d) = dev { FINALIZING.lock().push(d); } }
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
