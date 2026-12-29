//! `fscore::detach`: the one registry of lazily unmounted (MNT_DETACH) mounts, for every filesystem (serve-based
//! modules, memfs, f2fs). A detached mount is gone from the path tree and /proc/mounts but keeps its server, its
//! port, its device fence and its type pin until nothing holds it any more (`Detached::busy` is false); `reap`
//! then runs `Detached::finalize` (sync, checkpoint, port close, unfence) outside every registry lock.
//!
//! Hot-path cost while no mount is detached: one relaxed load of `count()` (every hook is gated on it).
//! `reap` sleeps (sync, port close): sleepable callers only; contexts that cannot sleep ask the kernel's
//! reaper task through the kick hook (`kernel/src/fsdetach.rs`).
//!
//! The last user's close(2), munmap(2) or exit returns after the device is free, as on Linux: the release only notes
//! `(task, port)` ([`note`]), and the task finishes the mount itself, or waits for the reaper, on its way out of the kernel
//! ([`settle`]).
use alloc::sync::Arc;
use alloc::{collections::BTreeMap, vec::Vec};
use core::sync::atomic::{fence, AtomicU64, AtomicUsize, Ordering};
use spin::Mutex;

use crate::room::gather;
use crate::serve::{EndErr, Serve};

pub trait Detached: Send + Sync {
    /// IPC port of the detached mount.
    fn port(&self) -> u32;
    /// Block-device entry fenced by the mount (it stays "mounted" until `finalize` returns).
    fn dev(&self) -> Option<usize> { None }
    /// True while an open file, a mapping or another holder keeps the mount alive.
    fn busy(&self) -> bool;
    /// May the task whose release made the mount idle finish it? False: only the reaper (a teardown that waits for a daemon,
    /// which may be that very task).
    fn by_last_user(&self) -> bool { true }
    /// Is an open file or a mapping what makes it [`Self::busy`]? If not, it is a sync that is inside for a moment: the last user
    /// waits for it. Under the registry lock, like `busy`.
    fn in_use(&self) -> bool { self.busy() }
    /// Final teardown, outside the registry lock. Called once, unless it [`register`]s itself again because it could not finish.
    fn finalize(self: Arc<Self>);
}

/// By port. A tree, so that it grows in small nodes under the lock.
static LIST: Mutex<BTreeMap<u32, Arc<dyn Detached>>> = Mutex::new(BTreeMap::new());
static N: AtomicUsize = AtomicUsize::new(0);
/// What the unmount of a mount is known by while it is under way: the block device, or the port when there is none (a daemon's
/// or a network server's files), or both when a daemon writes the device (`fuseblk`): the device is taken until the daemon is through,
/// but nobody waits for it as for a disk.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Who { Dev(usize), Port(u32), Served(usize, u32) }
impl Who {
    /// `served`: the end of the mount waits for a daemon.
    pub fn of(dev: Option<usize>, port: u32, served: bool) -> Who {
        match dev { None => Who::Port(port), Some(d) if served => Who::Served(d, port), Some(d) => Who::Dev(d) }
    }
}
/// The mounts that left the registry (or their mount list) but whose server still syncs and holds the device's fence.
/// Lock order: the filesystem's own mount list -> LIST -> FINALIZING.
/// With the number of the entry, which only grows, and the port for [`settle`] ([`NO_PORT`]: not to be waited for).
static FINALIZING: Mutex<Vec<(Who, u64, u32)>> = Mutex::new(Vec::new());
/// The next number, from 1 on. Under the lock of `FINALIZING`.
static NEXT: AtomicU64 = AtomicU64::new(1);
const NO_PORT: u32 = u32::MAX;
/// Entries of `FINALIZING` that [`settle`] may wait for (those with a port), for [`note`], which takes no lock for it. Never too
/// low. The others do not count: an unmount that waits for a daemon can take long, and every close would leave a note.
static FINALIZING_N: AtomicUsize = AtomicUsize::new(0);
fn push(l: &mut Vec<(Who, u64, u32)>, who: Who, port: u32) -> u64 {
    if port != NO_PORT { FINALIZING_N.fetch_add(1, Ordering::SeqCst); }
    let nr = NEXT.fetch_add(1, Ordering::Relaxed);
    l.push((who, nr, port));
    nr
}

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
    LIST.lock().values().any(|e| e.dev() == Some(dev))
        || FINALIZING.lock().iter().any(|e| matches!(e.0, Who::Dev(d) | Who::Served(d, _) if d == dev))
}
/// [`dev_busy`] with a file system of the kernel, not with that of a daemon.
pub fn dev_busy_here(dev: usize) -> bool {
    LIST.lock().values().any(|e| e.dev() == Some(dev) && e.by_last_user()) || FINALIZING.lock().iter().any(|e| e.0 == Who::Dev(dev))
}
/// The block device of the detached mount on `port`.
pub fn dev_of(port: u32) -> Option<usize> { LIST.lock().get(&port).and_then(|e| e.dev()) }
/// A mount is leaving its list and will be finalized by the caller (plain umount): the device stays fenced and sync(2) waits
/// meanwhile. Returns the number of the mark (not 0), for [`finalizing_end`].
#[must_use]
pub fn finalizing_begin(who: Who) -> u64 { push(&mut FINALIZING.lock(), who, NO_PORT) }
/// Unmounts of block-device mounts under way (plain umount or reaper), without those that wait for a daemon.
pub fn finalizing() -> bool { FINALIZING.lock().iter().any(|e| matches!(e.0, Who::Dev(_))) }
/// mount(2) of block device `dev` waits for an unmount of it that is under way, as Linux waits for a superblock that is dying: whoever
/// killed an umount(2), or did not see it end, finds no list that has the mount any more. Not for a lazily unmounted one that is in use, nor for a
/// daemon: the device is busy then. `pause` sleeps for a moment; false: give up (a kill), and so says this.
pub fn wait_dev(dev: usize, pause: &mut dyn FnMut() -> bool) -> bool {
    while FINALIZING.lock().iter().any(|e| e.0 == Who::Dev(dev)) { if !pause() { return false; } }
    true
}
/// The mark `nr` goes, and no other: one teardown may be marked twice (by the umount that was killed and by the reaper), in any
/// order, and [`settle`] waits for the reaper's.
pub fn finalizing_end(nr: u64) {
    let mut f = FINALIZING.lock();
    let Some(i) = f.iter().position(|x| x.1 == nr) else { return };
    if f.remove(i).2 != NO_PORT { FINALIZING_N.fetch_sub(1, Ordering::SeqCst); }
}
/// [`finalizing_begin`] until it is dropped.
pub struct Finalizing(Option<u64>);
impl Finalizing {
    /// Of a block device; None marks nothing.
    pub fn new(dev: Option<usize>) -> Finalizing { Finalizing(dev.map(|d| finalizing_begin(Who::Dev(d)))) }
    pub fn of(who: Who) -> Finalizing { Finalizing(Some(finalizing_begin(who))) }
}
impl Drop for Finalizing { fn drop(&mut self) { if let Some(nr) = self.0 { finalizing_end(nr); } } }

/// How long [`wait_begun`] waits for the servers of mounts without a device while nothing moves.
const QUIET_NS: u64 = 1_000_000_000;

/// Wait until the end of the mount on `port` that is under way now is through. One that still waits for its last user is not waited
/// for. `pause` sleeps a little; false: give up.
pub fn wait_port(port: u32, pause: &mut dyn FnMut() -> bool) {
    // (The mark of the reaper goes only after the thread that does the rest has one of its own.)
    while FINALIZING.lock().iter().any(|e| matches!(e.0, Who::Port(p) | Who::Served(_, p) if p == port)) { if !pause() { return; } }
}

/// Wait for the unmounts under way now, not for those that begin later. sync(2) needs it: a mount that is being torn down is in
/// no list any more and takes no sync, the teardown writes its data. `pause` sleeps for a moment; false: give up (a kill).
/// A block device of a file system in the kernel is waited for until it is through. The others depend on a server, which may be any user's process: for them the
/// wait ends after a second (`now`, in ns) in which no unmount ended and no page was written, as that of sync(2) for a mounted one.
/// `dirty`: the pages of the mount on a port that are still to be written.
pub fn wait_begun(pause: &mut dyn FnMut() -> bool, now: &dyn Fn() -> u64, dirty: &dyn Fn(u32) -> usize) {
    let end = { let _g = FINALIZING.lock(); NEXT.load(Ordering::Relaxed) };
    while FINALIZING.lock().iter().any(|e| e.1 < end && matches!(e.0, Who::Dev(_))) { if !pause() { return; } }
    // What is left to do. The lock is not held in `dirty`; the entries are in the order of their numbers.
    let left = || {
        let (mut from, mut n) = (0, 0);
        loop {
            let next = FINALIZING.lock().iter().find_map(|e| match e.0 { Who::Port(p) | Who::Served(_, p) if (from..end).contains(&e.1) => Some((p, e.1)), _ => None });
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

/// Finish the detached mounts nothing holds any more. Sleeps.
pub fn reap() {
    if count() == 0 { return; }
    critical(true);
    // One at a time: one whose teardown is slow keeps no other from its own last user ([`settle`]). By port, so that one that
    // registers itself again is not looked at twice.
    let mut from = 0;
    while let Some(e) = take(from..=u32::MAX, |_| true) {
        let port = e.0.port();
        finish(e);
        let Some(next) = port.checked_add(1) else { break };
        from = next;
    }
    critical(false);
}

/// The first idle mount with a port in `ports`: out of the registry, its device marked in the same step (with the mark's number).
fn take(ports: core::ops::RangeInclusive<u32>, ok: impl Fn(&dyn Detached) -> bool) -> Option<(Arc<dyn Detached>, u64)> {
    let mut g = LIST.lock();
    let port = *g.range(ports).find(|(_, e)| ok(&***e) && !e.busy())?.0;
    let e = g.remove(&port)?;
    let nr = push(&mut FINALIZING.lock(), Who::of(e.dev(), port, !e.by_last_user()), if e.by_last_user() { port } else { NO_PORT });
    N.store(g.len(), Ordering::Release); // after the mark: `note` sees one of the two
    Some((e, nr))
}
fn finish((e, nr): (Arc<dyn Detached>, u64)) { e.finalize(); finalizing_end(nr); }

/// What [`end`] did. All but `Gone`: the mount is registered again and goes on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum End {
    Gone,
    /// Somebody came after the look at [`Detached::busy`].
    InUse,
    /// Nobody uses it (any more), but it was not through: try again in a moment.
    Later,
    /// A failed `flush`, or `unmount` said no.
    Refused,
}
/// The end of the mount `e`, which `sv` serves, for its [`Detached::finalize`]. `busy` was only a look: an open that found the mount
/// before it was detached may come after it. Such an open keeps the mount when it was first; else it waits, and finds nothing
/// when the mount is gone. `used`, `flush` and `dirty` as in [`Serve::end_when_flushed`].
pub fn end(e: Arc<dyn Detached>, sv: Option<&Serve>, used: impl Fn() -> bool, mut flush: impl FnMut() -> bool, dirty: impl Fn() -> bool, unmount: impl FnOnce() -> bool) -> End {
    let r = match sv {
        Some(s) => s.end_when_flushed(used, flush, dirty),
        None => if flush() { Ok(()) } else { Err(EndErr::Flush) },
    };
    let r = match r {
        Ok(()) if unmount() => return End::Gone,
        Ok(()) => { if let Some(s) = sv { s.opens_again(); } End::Refused }
        Err(EndErr::Flush) => End::Refused,
        // (Before it is registered: a close that comes in between needs the kick that `InUse` asks for.)
        Err(EndErr::Used) => if e.busy() { End::InUse } else { End::Later },
    };
    register(e);
    r
}

/// Who released something of which mount: `task << 32 | port`, 0: free. Written where nothing may sleep or allocate.
/// When it is full the oldest go: those mounts are the reaper's alone.
static NOTES: [AtomicU64; 64] = [const { AtomicU64::new(0) }; 64];
static NOTED: AtomicUsize = AtomicUsize::new(0);
static NOTE_AT: AtomicUsize = AtomicUsize::new(0);

/// Task `task` (not 0) closed a file or dropped a mapping of the mount on `port`, any mount: [`settle`] sorts it out. Takes
/// no lock, and costs two loads while no mount is detached or being finished. The caller wakes the reaper as well, for a task that is
/// reaped before it gets there.
pub fn note(task: u32, port: u32) {
    if task == 0 || (N.load(Ordering::Acquire) == 0 && FINALIZING_N.load(Ordering::Acquire) == 0) { return; }
    let v = (task as u64) << 32 | port as u64;
    if NOTES.iter().any(|n| n.load(Ordering::Relaxed) == v) { return; }
    // Counted first: the count is never too low.
    NOTED.fetch_add(1, Ordering::SeqCst);
    let at = NOTE_AT.fetch_add(1, Ordering::Relaxed) % NOTES.len();
    if NOTES[at].swap(v, Ordering::SeqCst) != 0 { NOTED.fetch_sub(1, Ordering::SeqCst); }
}
/// Has any task something to [`settle`]? The gate of the system call path: one relaxed load.
#[inline] pub fn noted() -> bool { NOTED.load(Ordering::Relaxed) != 0 }
/// Take a note `pick` wants (given the task).
fn unnote(pick: impl Fn(u32) -> bool) -> Option<u32> {
    if !noted() { return None; }
    NOTES.iter().find_map(|n| {
        let v = n.load(Ordering::SeqCst);
        if v == 0 || !pick((v >> 32) as u32) || n.compare_exchange(v, 0, Ordering::SeqCst, Ordering::SeqCst).is_err() { return None; }
        NOTED.fetch_sub(1, Ordering::SeqCst);
        Some(v as u32)
    })
}
/// Drop the notes of the tasks `gone` names: they will not settle them.
pub fn forget(gone: impl Fn(u32) -> bool) { while unnote(&gone).is_some() {} }

/// `task`, which is the caller and holds no lock, leaves the kernel: the mounts it was the last user of are finished when this
/// returns, by itself or by the reaper that was faster. `pause` sleeps for a moment. True: there was one.
pub fn settle(task: u32, pause: &mut dyn FnMut()) -> bool {
    let mut any = false;
    // (Finishing one may close the last file of another.)
    while let Some(port) = unnote(|t| t == task) {
        critical(true);
        loop {
            if let Some(e) = take(port..=port, |e| e.by_last_user()) {
                finish(e);
                any = true;
                break; // (a teardown that could not end is in the registry again: the reaper's)
            }
            // A sync is inside (or was, until now): not a user, wait for its end. The reaper may be faster then.
            if LIST.lock().get(&port).is_some_and(|e| e.by_last_user() && !e.in_use()) { pause(); continue; }
            // By its number: the port may be another mount's soon. Only what left the registry; one still in it has users.
            // Then once more: whoever did it may have been killed and have given it back.
            let Some(n) = FINALIZING.lock().iter().find(|e| e.2 == port).map(|e| e.1) else { break };
            while FINALIZING.lock().iter().any(|e| e.1 == n) { pause(); }
            any = true;
        }
        critical(false);
    }
    any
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
