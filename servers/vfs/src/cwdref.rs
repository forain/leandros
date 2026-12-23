//! Tasks hold their working and root directory open (`vfs.cwdref=1` on the kernel command line, off by default).
//!
//! A task's directory is kept as a path (sched). On Linux it is the directory itself, on its mount: what is mounted over it later does
//! not show in it, and a mount that was unmounted lazily lives as long as a task is in it. With the option chdir, fchdir and chroot keep
//! an open description of the directory (no descriptor) beside the path. It belongs to the *stored path object*: every task that got its
//! path from that chdir, by fork, clone or exec, has a reference on the same `Arc`, so nothing is added there. When only the list here has
//! one left, no task is in the directory any more and [`reap`] closes it. That is asked for whenever a task leaves one: at chdir, at the
//! end of a task and before an umount looks for users.
//!
//! The path stays what relative names are looked up by, as long as it leads to the directory that is held ([`Dir::known`], asked once
//! per change of any mount). A new mount namespace starts with paths only: its mounts are copies, which the description is not on.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use spin::Mutex;
use crate::{FdEntry, FileRef, MntRec, TransferFd, VnodeKind};

type Path = Arc<[u8]>;

static ON: AtomicBool = AtomicBool::new(false);
#[inline] pub fn on() -> bool { ON.load(Ordering::Relaxed) }
/// From the command line, before the first program runs.
pub(crate) fn enable() {
    sched::set_fs_moved_hook(moved);
    ON.store(true, Ordering::Release);
}

/// An open description that no table has.
struct File(TransferFd);
impl Drop for File { fn drop(&mut self) { crate::drop_transfer(self.0); } }

/// A held directory, as one path names it.
pub struct Dir {
    file: Arc<File>,
    /// (st_dev, st_ino)
    id: (u64, u64),
    /// `count << 1 | leads there`, as of [`mounts_count`] = `count`. MAX: not known.
    seen: AtomicU64,
}
impl Dir {
    pub fn id(&self) -> (u64, u64) { self.id }
    /// The directory as a call's own file, with the mount it was opened through.
    pub fn file(&self) -> (FileRef, Option<MntRec>) {
        let t = &self.file.0;
        // (`self.file` keeps the description while the references are taken.)
        (FileRef::new(FdEntry { kind: t.kind, flags: t.flags, in_use: true, ofd: t.ofd }, true).with_desc(), crate::ofd::mnt_rec(t.ofd))
    }
    /// Does the path still lead to the directory? None: something was mounted or unmounted since that was asked; find out and
    /// [`Dir::learn`].
    pub fn known(&self, count: u64) -> Option<bool> { let s = self.seen.load(Ordering::Acquire); (s >> 1 == count).then_some(s & 1 != 0) }
    pub fn learn(&self, count: u64, leads: bool) { self.seen.store(count << 1 | leads as u64, Ordering::Release); }
}

/// Counts the changes to any mount.
pub fn mounts_count() -> u64 { (fscore::vfast::gen() + crate::mnt::trees_gen()) & u64::MAX >> 1 }

static HELD: Mutex<Vec<(Path, Arc<Dir>)>> = Mutex::new(Vec::new());
static HELD_N: AtomicUsize = AtomicUsize::new(0);

/// Hold the directory that descriptor `fd` of task `pid` has open for as long as a task has the path object `path`; `id` is its
/// (st_dev, st_ino). False: nothing is held (no memory, or it is no directory of a file system).
pub fn hold(path: &Path, pid: u32, fd: usize, id: (u64, u64)) -> bool {
    let _f = sched::ksync::MustFinish::new();
    let Some(t) = crate::export_fd(pid, fd) else { return false };
    let file = File(t);
    if !matches!(t.kind, VnodeKind::MountedFile { .. } | VnodeKind::TmpFile { .. }) { return false; }
    let dir = Arc::new(Dir { file: Arc::new(file), id, seen: AtomicU64::new(u64::MAX) });
    add(path, dir)
}
fn add(path: &Path, dir: Arc<Dir>) -> bool {
    match fscore::room::lock_room(&HELD, 1) {
        Ok(mut t) => { t.push((path.clone(), dir)); HELD_N.store(t.len(), Ordering::Release); true }
        Err(_) => false,
    }
}

/// The directory held for the path object `path`.
pub fn of(path: &Path) -> Option<Arc<Dir>> {
    if HELD_N.load(Ordering::Acquire) == 0 { return None; }
    HELD.lock().iter().find(|e| Arc::ptr_eq(&e.0, path)).map(|e| e.1.clone())
}

/// A rename or a pivot_root gave the tasks with the path object `old` the new one `new`: the directory is the same.
fn moved(old: &Path, new: &Path) {
    let Some(d) = of(old) else { return };
    let _f = sched::ksync::MustFinish::new();
    add(new, Arc::new(Dir { file: d.file.clone(), id: d.id, seen: AtomicU64::new(u64::MAX) }));
}

/// Close the directories that no task is in any more.
pub fn reap() {
    if HELD_N.load(Ordering::Acquire) == 0 { return; }
    let _f = sched::ksync::MustFinish::new();
    loop {
        // (Nobody can take a reference on a path of which only the list has one.) Closed without the lock: it may take long.
        let gone = {
            let mut t = HELD.lock();
            let Some(i) = t.iter().position(|e| Arc::strong_count(&e.0) == 1) else { return };
            let e = t.swap_remove(i);
            HELD_N.store(t.len(), Ordering::Release);
            e
        };
        drop(gone);
    }
}

/// [`reap`], and what exited tasks that nobody waited for yet still have: they are in no directory.
pub fn settle() {
    if HELD_N.load(Ordering::Acquire) == 0 { return; }
    sched::fs_paths_drop_zombies();
    reap();
}
/// Task `pid` ends.
pub fn leave(pid: u32) {
    if !on() { return; }
    sched::fs_paths_leave(pid);
    reap();
}
