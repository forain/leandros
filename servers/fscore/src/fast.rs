//! `fscore::fast`: direct (no IPC hop, no extra lock) data-path calls the kernel makes on a mounted
//! filesystem: positional read/write, fstat, page-fault fill, exec read, inode pin/unpin.
//!
//! It generalises the f2fs-only direct calls (`f2fs_server::pread_fd` & co): every filesystem
//! `attach`es a `FastFs` for the port it serves, and the kernel's mmap/exec registries are keyed by
//! `(SbId, ino)` and call through here. Lookup is a lock-free scan of a small atomic table.
//!
//! All offsets are bytes; every call returns a byte count or a negative errno (`ENOSYS` from a
//! default method means "not supported here, take the VFS message path").
use alloc::boxed::Box;
use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

use crate::types::SbId;

pub const EBADF: isize = -9;
pub const ENOSYS: isize = -38;

/// Per-filesystem direct entry points. `port` names the mount (the backend finds its own state).
pub trait FastFs: Sync {
    /// pread(2) on open-file slot `file_id`; the descriptor's offset is untouched.
    fn pread(&self, port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64) -> isize;
    /// pwrite(2); `append` writes at EOF (O_APPEND / RWF_APPEND). Read-only filesystems keep EBADF.
    fn pwrite(&self, _port: u32, _file_id: u64, _src: *const u8, _len: usize, _pos: u64, _append: bool,
              _pid: u32) -> isize { EBADF }
    /// read(2)/write(2)/fstat(2) on the descriptor's own offset: not wired to a direct path yet.
    fn read(&self, _port: u32, _file_id: u64, _dst: *mut u8, _len: usize) -> isize { ENOSYS }
    fn write(&self, _port: u32, _file_id: u64, _src: *const u8, _len: usize) -> isize { ENOSYS }
    fn fstat(&self, _port: u32, _file_id: u64, _stat_ptr: u64) -> isize { ENOSYS }
    /// Inode behind an open-file slot (None: closed, a directory is allowed, or unsupported).
    fn ino_of(&self, _port: u32, _file_id: u64) -> Option<u64> { None }
    /// Fill `dst` from inode `ino` for a page fault (mapping holds a pin, no descriptor).
    fn fault_page(&self, _port: u32, _ino: u64, _dst: *mut u8, _len: usize, _pos: u64) -> isize { EBADF }
    /// Read through an open-file slot a demand-paged exec image keeps (the per-open fallback).
    fn exec_read(&self, _port: u32, _file_id: u64, _dst: *mut u8, _len: usize, _pos: u64) -> isize { EBADF }
    /// May executables / mappings be demand-paged from this filesystem at all.
    fn can_map(&self) -> bool { true }
    /// Close an open-file slot (callable where sleeping is not allowed).
    fn close(&self, _port: u32, _file_id: u64) {}
    /// Keep inode `ino` alive for a mapping / drop that pin.
    fn pin(&self, _port: u32, _ino: u64) {}
    fn unpin(&self, _port: u32, _ino: u64) {}
    /// Key of inode `ino` in `mm::pagecache` (never 0).
    fn cache_key(&self, port: u32, ino: u64) -> u64 { ((port as u64 + 1) << 32) | (ino & 0xffff_ffff) }
}

const SLOTS: usize = 128;

struct Slot {
    port: AtomicU32,
    sb:   AtomicU32,
    ops:  AtomicPtr<&'static dyn FastFs>,
}

static TABLE: [Slot; SLOTS] = [const {
    Slot { port: AtomicU32::new(0), sb: AtomicU32::new(0), ops: AtomicPtr::new(core::ptr::null_mut()) }
}; SLOTS];

/// Serialises attach/detach only; lookups never take it.
static WLOCK: spin::Mutex<()> = spin::Mutex::new(());

/// Make `ops` the direct-call backend of the mount served on `port` (superblock `sb`).
pub fn attach(port: u32, sb: SbId, ops: &'static dyn FastFs) {
    if port == 0 { return; }
    let _g = WLOCK.lock();
    detach_locked(port);
    let leaked: &'static mut &'static dyn FastFs = Box::leak(Box::new(ops));
    for s in TABLE.iter() {
        if s.port.load(Ordering::Relaxed) == 0 {
            s.sb.store(sb.0, Ordering::Relaxed);
            s.ops.store(leaked as *mut _, Ordering::Relaxed);
            s.port.store(port, Ordering::Release);
            return;
        }
    }
}

fn detach_locked(port: u32) {
    for s in TABLE.iter() {
        if s.port.load(Ordering::Relaxed) == port { s.port.store(0, Ordering::Release); }
    }
}

/// The mount on `port` is gone.
pub fn detach(port: u32) {
    if port == 0 { return; }
    let _g = WLOCK.lock();
    detach_locked(port);
}

#[inline]
fn find(port: u32) -> Option<(SbId, &'static dyn FastFs)> {
    if port == 0 { return None; }
    for s in TABLE.iter() {
        if s.port.load(Ordering::Acquire) == port {
            let p = s.ops.load(Ordering::Relaxed);
            if p.is_null() { return None; }
            // SAFETY: `ops` points at a leaked box that is never freed.
            return Some((SbId(s.sb.load(Ordering::Relaxed)), unsafe { *p }));
        }
    }
    None
}

/// Superblock id of the mount on `port` once a backend is attached.
pub fn sb_of(port: u32) -> Option<SbId> { find(port).map(|x| x.0) }
/// True when `port`'s filesystem has a backend attached.
pub fn attached(port: u32) -> bool { find(port).is_some() }

pub fn pread(port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64) -> isize {
    match find(port) { Some((_, f)) => f.pread(port, file_id, dst, len, pos), None => EBADF }
}
pub fn pwrite(port: u32, file_id: u64, src: *const u8, len: usize, pos: u64, append: bool, pid: u32) -> isize {
    match find(port) { Some((_, f)) => f.pwrite(port, file_id, src, len, pos, append, pid), None => EBADF }
}
pub fn read(port: u32, file_id: u64, dst: *mut u8, len: usize) -> isize {
    match find(port) { Some((_, f)) => f.read(port, file_id, dst, len), None => EBADF }
}
pub fn write(port: u32, file_id: u64, src: *const u8, len: usize) -> isize {
    match find(port) { Some((_, f)) => f.write(port, file_id, src, len), None => EBADF }
}
pub fn fstat(port: u32, file_id: u64, stat_ptr: u64) -> isize {
    match find(port) { Some((_, f)) => f.fstat(port, file_id, stat_ptr), None => EBADF }
}
/// `(superblock, inode)` behind an open-file slot, when the filesystem can be mapped / exec'd.
pub fn ino_of(port: u32, file_id: u64) -> Option<(SbId, u64)> {
    let (sb, f) = find(port)?;
    if !f.can_map() { return None; }
    Some((sb, f.ino_of(port, file_id)?))
}
pub fn fault_page(port: u32, ino: u64, dst: *mut u8, len: usize, pos: u64) -> isize {
    match find(port) { Some((_, f)) => f.fault_page(port, ino, dst, len, pos), None => EBADF }
}
pub fn exec_read(port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64) -> isize {
    match find(port) { Some((_, f)) => f.exec_read(port, file_id, dst, len, pos), None => EBADF }
}
/// Whether an exec image may be backed by an open-file slot of `port`.
pub fn can_exec(port: u32) -> bool { find(port).map_or(false, |x| x.1.can_map()) }
pub fn close(port: u32, file_id: u64) {
    if let Some((_, f)) = find(port) { f.close(port, file_id); }
}
pub fn pin(port: u32, ino: u64) { if let Some((_, f)) = find(port) { f.pin(port, ino); } }
pub fn unpin(port: u32, ino: u64) { if let Some((_, f)) = find(port) { f.unpin(port, ino); } }
pub fn cache_key(port: u32, ino: u64) -> u64 {
    match find(port) { Some((_, f)) => f.cache_key(port, ino), None => ((port as u64 + 1) << 32) | (ino & 0xffff_ffff) }
}
