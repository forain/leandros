//! Stacking support (fscommon.md row 20/21): a stacking file system (overlay) works over `Layer`s, each one a
//! mounted file system object plus the ino of the directory the layer is rooted at. A layer pins the mount it
//! lives on, so that mount cannot be unmounted while a stacking mount uses it (`pinned`).
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use spin::Mutex;

use crate::errno::*;
use crate::traits::Fs;
use crate::types::{Cx, Fh, Ino};

/// Page-cache-aware read of a layer inode: `(ino, off, dst, len)` -> bytes read. A layer whose type reads through the
/// kernel's generic page cache (`FsFeatures::PCREAD`) has no `read_user`; the glue supplies this instead.
pub type ReadFn = Arc<dyn Fn(Ino, u64, *mut u8, usize) -> R<usize> + Send + Sync>;

/// Tells the layer's own `Serve` caches that the overlay changed the layer behind its back: `(parent, Some(name))`
/// drops a dentry, `(ino, None)` the cached attributes of an inode.
pub type NotifyFn = Arc<dyn Fn(u64, Option<&[u8]>) + Send + Sync>;

/// What a mapping of a stacked file really maps: inode `ino` of superblock `sb` of the fscore mount on `port` (Serve layers).
#[derive(Clone, Copy, Debug)]
pub enum RealTarget { Ino { port: u32, sb: crate::types::SbId, ino: u64 } }

/// `(real ino, layer fh or Fh(0))` -> the real file a mapping must map; None = not redirectable through the layer.
/// The closure resolves everything it needs while the caller still holds the open file (no use-after-close).
pub type RealFn = Arc<dyn Fn(Ino, crate::types::Fh) -> Option<RealTarget> + Send + Sync>;

/// Runs its argument, on the calling thread, with the credential of the stacking mount's mounter (Linux `ovl_override_creds`).
pub type RunAsFn = Arc<dyn Fn(&mut dyn FnMut()) + Send + Sync>;

/// How calls that carry no `Cx` (xattrs, readdir, reads, ...) get the mounter's credential; those that do carry the mounter's `Cx`.
#[derive(Clone)]
pub struct RunAs {
    pub run: RunAsFn,
    /// The file system looks at the calling task in every call without a `Cx` (FUSE sends its ids with each request). The
    /// others do so at most when they change something, and reads, close and fsync stay free of the switch.
    pub always: bool,
}

#[derive(Clone)]
pub struct Layer {
    pub fs: Arc<dyn Fs>,
    /// The directory of `fs` the layer is rooted at.
    pub root: Ino,
    pub read: Option<ReadFn>,
    /// Port of the mount the layer lives on (0 = not a kernel mount, host tests); it is pinned while `pin_port` holds.
    pub port: u32,
    pub notify: Option<NotifyFn>,
    pub real: Option<RealFn>,
    /// None: the file system does not need it (`VfsFs` runs everything as the mounter itself).
    pub run_as: Option<RunAs>,
    /// An open file is read by its handle (`VfsFs`, which finds its files by path, and FUSE): see `read_open`.
    pub by_path: bool,
}

impl Layer {
    pub fn new(fs: Arc<dyn Fs>, root: Ino) -> Layer { Layer { fs, root, read: None, port: 0, notify: None, real: None, run_as: None, by_path: false } }
    /// Read `len` bytes of `ino` at `off` into kernel-or-user memory `dst`.
    pub fn read_at(&self, ino: Ino, off: u64, dst: *mut u8, len: usize) -> R<usize> {
        self.reading(|fs| match &self.read { Some(f) => f(ino, off, dst, len), None => fs.read_user(ino, off, dst, len) })
    }
    /// As `read_at` for a file the caller has open as `fh`: a path-based layer reads the open file, not what has its name by now, and FUSE
    /// needs no second OPEN.
    pub fn read_open(&self, ino: Ino, fh: Fh, off: u64, dst: *mut u8, len: usize, cx: &Cx) -> R<usize> {
        if self.by_path { self.reading(|fs| fs.read_file(ino, fh, off, dst, len, cx)) } else { self.read_at(ino, off, dst, len) }
    }
    /// A call without a `Cx` that reads, closes or syncs, as the mounter.
    #[inline]
    pub fn reading<T>(&self, f: impl FnOnce(&Arc<dyn Fs>) -> T) -> T {
        match &self.run_as { Some(r) if r.always => self.switched(r, f), _ => f(&self.fs) }
    }
    /// A call without a `Cx` that changes something, as the mounter.
    pub fn changing<T>(&self, f: impl FnOnce(&Arc<dyn Fs>) -> T) -> T {
        match &self.run_as { Some(r) => self.switched(r, f), None => f(&self.fs) }
    }
    fn switched<T>(&self, r: &RunAs, f: impl FnOnce(&Arc<dyn Fs>) -> T) -> T {
        let (mut f, mut out) = (Some(f), None);
        (r.run)(&mut || if let Some(f) = f.take() { out = Some(f(&self.fs)); });
        out.expect("RunAsFn runs its argument")
    }
}

/// (port, directory of a layer on it) -> how many stacking mounts have it.
static PINS: Mutex<BTreeMap<(u32, u64), u32>> = Mutex::new(BTreeMap::new());

/// Count one stacking mount with a layer rooted at `root` of the mount served on `port`.
pub fn pin_port(port: u32, root: Ino) { if port != 0 { *PINS.lock().entry((port, root.0)).or_insert(0) += 1; } }
pub fn unpin_port(port: u32, root: Ino) {
    if port == 0 { return; }
    let mut g = PINS.lock();
    if let Some(n) = g.get_mut(&(port, root.0)) { *n -= 1; if *n == 0 { g.remove(&(port, root.0)); } }
}
/// A stacking mount uses the mount on `port` (umount of it is EBUSY).
pub fn pinned(port: u32) -> bool { layer_root(port, 0).is_some() }
/// The first directory from number `from` on that a layer on `port` is rooted at.
pub fn layer_root(port: u32, from: u64) -> Option<u64> {
    if port == 0 { return None; }
    PINS.lock().range((port, from)..=(port, u64::MAX)).next().map(|(k, _)| k.1)
}
