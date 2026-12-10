//! `fscore::fast`: direct (no IPC hop, no extra lock) data-path calls the kernel makes on a mounted
//! filesystem: positional read/write, fstat, page-fault fill, exec read, inode pin/unpin.
//!
//! It generalises the f2fs-only direct calls (`f2fs_server::pread_fd` & co): every filesystem
//! `attach`es a `FastFs` for the port it serves, and the kernel's mmap/exec registries are keyed by
//! `(SbId, ino)` and call through here. Lookup is a lock-free scan of a small atomic table.
//!
//! All offsets are bytes; every call returns a byte count or a negative errno. `None` from a
//! data-path method means "no direct path here, take the VFS message path" (an `-ENOSYS` a
//! filesystem returns is a real answer and reaches the caller).
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicUsize, Ordering};

use crate::types::SbId;

pub const EBADF: isize = -9;

/// Per-filesystem direct entry points. `port` names the mount (the backend finds its own state).
pub trait FastFs: Sync {
    /// pread(2) on open-file slot `file_id` for process `pid`; the descriptor's offset is untouched.
    fn pread(&self, port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64, pid: u32) -> Option<isize>;
    /// pwrite(2); `append` writes at EOF (O_APPEND / RWF_APPEND). Read-only filesystems keep EBADF.
    fn pwrite(&self, _port: u32, _file_id: u64, _src: *const u8, _len: usize, _pos: u64, _append: bool,
              _pid: u32) -> Option<isize> { Some(EBADF) }
    /// read(2)/write(2)/fstat(2) on the descriptor's own offset: not wired to a direct path yet.
    fn read(&self, _port: u32, _file_id: u64, _dst: *mut u8, _len: usize) -> Option<isize> { None }
    fn write(&self, _port: u32, _file_id: u64, _src: *const u8, _len: usize) -> Option<isize> { None }
    fn fstat(&self, _port: u32, _file_id: u64, _stat_ptr: u64) -> Option<isize> { None }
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
    /// A shared writable mapping stores into page `pgoff` of `ino` (`page_mkwrite`): false = SIGBUS.
    fn page_mkwrite(&self, _port: u32, _ino: u64, _pgoff: u64) -> bool { true }
    /// Memory-backed (no write-back): a write fault may map the fault-around neighbours writable at once.
    fn wfault_around(&self, _port: u32) -> bool { false }
    /// A fault-around neighbour may be mapped writable without a store: only when its page is already
    /// charged (never charge a page nobody wrote: SEEK_DATA / st_blocks / statfs must not see it).
    fn page_wnear(&self, _port: u32, _ino: u64, _pgoff: u64) -> bool { false }
    /// memfd seals of the file behind open-file slot `file_id` (None: not a seal-capable file => EINVAL).
    fn seals(&self, _port: u32, _file_id: u64) -> Option<u32> { None }
    /// `F_ADD_SEALS`: 0 or a negative errno (EINVAL: not seal-capable / unknown bit, EPERM: sealed with F_SEAL_SEAL,
    /// EBUSY: F_SEAL_WRITE with a writable shared mapping alive).
    fn add_seals(&self, _port: u32, _file_id: u64, _bits: u32) -> isize { -22 }
    /// mmap of the open file: true = refuse with EPERM (shared writable mapping of a F_SEAL_WRITE file).
    fn deny_map(&self, _port: u32, _file_id: u64, _shared_write: bool) -> bool { false }
    /// memfd label of the file (for `/proc/self/exe` = "/memfd:<name> (deleted)").
    fn memfd_name(&self, _port: u32, _file_id: u64) -> Option<([u8; 32], usize)> { None }
    fn set_memfd_name(&self, _port: u32, _file_id: u64, _name: &[u8]) {}
    /// A second open-file slot on the same inode with access mode `flags & 3` (exe pin of an anonymous file).
    fn dup_open(&self, _port: u32, _file_id: u64, _flags: u32, _pid: u32) -> Option<u64> { None }
}

/// Mounts that can ever be bound in one boot. Slots are append-only and immutable once published
/// (never reused), so a lock-free reader that found a port in slot `i` sees that slot's own
/// superblock and backend for good: a detach + attach on the same port makes a NEW slot.
const CH: usize = 512;
const NCH: usize = 4096; // 2M slots; chunks are allocated on demand and never freed
const HB: usize = 1024;

struct Slot {
    port:  u32,
    sb:    u32,
    /// Previous slot of the same port bucket (index + 1, 0 = none); written before the slot is published.
    prev:  u32,
    ops:   spin::Once<&'static dyn FastFs>,
    alive: AtomicBool,
}

type Chunk = [core::cell::UnsafeCell<core::mem::MaybeUninit<Slot>>; CH];

struct Table {
    /// Chunks of slots, allocated under WLOCK; a slot is written only under WLOCK, before `len` publishes it.
    chunks: [AtomicPtr<Chunk>; NCH],
    /// Newest slot (index + 1) of each port bucket.
    head:  [AtomicU32; HB],
    len:   AtomicUsize,
}
// SAFETY: a slot is written once before `len` (Release) covers it and is read-only afterwards.
unsafe impl Sync for Table {}

static TABLE: Table = Table {
    chunks: [const { AtomicPtr::new(core::ptr::null_mut()) }; NCH],
    head:  [const { AtomicU32::new(0) }; HB],
    len:   AtomicUsize::new(0),
};

/// Serialises bind/attach/detach only; lookups never take it.
static WLOCK: spin::Mutex<()> = spin::Mutex::new(());

#[inline]
fn slot_at(i: usize) -> &'static Slot {
    let c = TABLE.chunks[i / CH].load(Ordering::Acquire);
    // SAFETY: i < len, so the chunk exists and the slot was fully written before it was published.
    unsafe { (*(*c)[i % CH].get()).assume_init_ref() }
}

/// Newest slot of `port` (a re-bound port's older slots are dead and shadowed): walks the port's bucket chain.
#[inline]
fn latest(port: u32) -> Option<&'static Slot> {
    if port == 0 { return None; }
    let mut i = TABLE.head[port as usize % HB].load(Ordering::Acquire) as usize;
    while i != 0 {
        let s = slot_at(i - 1);
        if s.port == port { return Some(s); }
        i = s.prev as usize;
    }
    None
}

/// Called when the VFS registers a mount: ties `port` to its superblock for good (even after the
/// mount is gone, so a page-cache key can still be named while its pages are torn down).
pub fn bind(port: u32, sb: SbId) {
    if port == 0 { return; }
    let _g = WLOCK.lock();
    if let Some(s) = latest(port) {
        if s.sb == sb.0 && s.alive.load(Ordering::Relaxed) { return; }
        s.alive.store(false, Ordering::Release);
    }
    push_locked(port, sb, None);
}

fn push_locked(port: u32, sb: SbId, ops: Option<&'static dyn FastFs>) -> bool {
    let n = TABLE.len.load(Ordering::Relaxed);
    if n >= CH * NCH { return false; }
    if TABLE.chunks[n / CH].load(Ordering::Relaxed).is_null() {
        let c: alloc::boxed::Box<Chunk> = alloc::boxed::Box::new([const { core::cell::UnsafeCell::new(core::mem::MaybeUninit::uninit()) }; CH]);
        TABLE.chunks[n / CH].store(alloc::boxed::Box::into_raw(c), Ordering::Release);
    }
    let hb = port as usize % HB;
    let prev = TABLE.head[hb].load(Ordering::Relaxed);
    let slot = Slot { port, sb: sb.0, prev, ops: spin::Once::new(), alive: AtomicBool::new(true) };
    if let Some(o) = ops { slot.ops.call_once(|| o); }
    // SAFETY: slot n is unpublished and WLOCK serialises writers.
    unsafe { (*(*TABLE.chunks[n / CH].load(Ordering::Relaxed))[n % CH].get()).write(slot); }
    TABLE.len.store(n + 1, Ordering::Release);
    TABLE.head[hb].store(n as u32 + 1, Ordering::Release);
    true
}

/// Make `ops` the direct-call backend of the mount served on `port` (superblock `sb`).
pub fn attach(port: u32, sb: SbId, ops: &'static dyn FastFs) {
    if port == 0 { return; }
    let _g = WLOCK.lock();
    if let Some(s) = latest(port) {
        if s.sb == sb.0 && s.alive.load(Ordering::Relaxed) && s.ops.get().is_none() {
            s.ops.call_once(|| ops);
            return;
        }
        s.alive.store(false, Ordering::Release);
    }
    push_locked(port, sb, Some(ops));
}

/// The mount on `port` is gone (its slot stays, dead, so the superblock id is never reassigned).
pub fn detach(port: u32) {
    if port == 0 { return; }
    let _g = WLOCK.lock();
    if let Some(s) = latest(port) { s.alive.store(false, Ordering::Release); }
}

#[inline]
fn find(port: u32) -> Option<(SbId, &'static dyn FastFs)> {
    let s = latest(port)?;
    if !s.alive.load(Ordering::Acquire) { return None; }
    Some((SbId(s.sb), *s.ops.get()?))
}

/// Superblock id of the mount on `port` once a backend is attached.
pub fn sb_of(port: u32) -> Option<SbId> { find(port).map(|x| x.0) }
/// Superblock id `port` was last bound to, alive or not.
pub fn sb_bound(port: u32) -> Option<SbId> { latest(port).map(|s| SbId(s.sb)) }
/// True when `port`'s filesystem has a backend attached.
pub fn attached(port: u32) -> bool { find(port).is_some() }

/// Page-cache key of `(sb, ino)`: 24 bits of superblock id over 40 bits of inode number, so keys of
/// different filesystems and inodes can never overlap. None when either does not fit (the caller
/// then refuses to map / cache that inode). Never 0.
pub fn key_of(sb: SbId, ino: u64) -> Option<u64> {
    if ino >= 1u64 << 40 || sb.0 as u64 + 1 >= 1u64 << 24 { return None; }
    Some(((sb.0 as u64 + 1) << 40) | ino)
}
/// Key of `ino` on the mount at `port` (also while it is being torn down).
pub fn key_of_port(port: u32, ino: u64) -> Option<u64> { key_of(sb_bound(port)?, ino) }
/// `(mount port, inode)` back from a key made by `key_of` (port 0 if the superblock is unknown).
pub fn port_ino_of_key(key: u64) -> (u32, u64) {
    let sb = (key >> 40).wrapping_sub(1) as u32;
    let ino = key & ((1u64 << 40) - 1);
    let n = TABLE.len.load(Ordering::Acquire);
    let mut i = n;
    while i > 0 {
        i -= 1;
        let s = slot_at(i);
        if s.sb == sb { return (s.port, ino); }
    }
    (0, ino)
}
/// Inclusive key range of every inode of the mount at `port`.
pub fn key_range_of_port(port: u32) -> Option<(u64, u64)> {
    let sb = sb_bound(port)?;
    Some((key_of(sb, 0)?, key_of(sb, (1u64 << 40) - 1)?))
}

pub fn pread(port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64, pid: u32) -> Option<isize> {
    find(port)?.1.pread(port, file_id, dst, len, pos, pid)
}
pub fn pwrite(port: u32, file_id: u64, src: *const u8, len: usize, pos: u64, append: bool, pid: u32) -> Option<isize> {
    find(port)?.1.pwrite(port, file_id, src, len, pos, append, pid)
}
pub fn read(port: u32, file_id: u64, dst: *mut u8, len: usize) -> Option<isize> {
    find(port)?.1.read(port, file_id, dst, len)
}
pub fn write(port: u32, file_id: u64, src: *const u8, len: usize) -> Option<isize> {
    find(port)?.1.write(port, file_id, src, len)
}
pub fn fstat(port: u32, file_id: u64, stat_ptr: u64) -> Option<isize> {
    find(port)?.1.fstat(port, file_id, stat_ptr)
}
/// `(superblock, inode)` behind an open-file slot, when the filesystem can be mapped / exec'd.
pub fn ino_of(port: u32, file_id: u64) -> Option<(SbId, u64)> {
    let (sb, f) = find(port)?;
    if !f.can_map() { return None; }
    let ino = f.ino_of(port, file_id)?;
    key_of(sb, ino)?;
    Some((sb, ino))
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
pub fn seals(port: u32, file_id: u64) -> Option<u32> { find(port)?.1.seals(port, file_id) }
pub fn add_seals(port: u32, file_id: u64, bits: u32) -> isize { find(port).map_or(-22, |x| x.1.add_seals(port, file_id, bits)) }
pub fn deny_map(port: u32, file_id: u64, shared_write: bool) -> bool { find(port).map_or(false, |x| x.1.deny_map(port, file_id, shared_write)) }
pub fn memfd_name(port: u32, file_id: u64) -> Option<([u8; 32], usize)> { find(port)?.1.memfd_name(port, file_id) }
pub fn set_memfd_name(port: u32, file_id: u64, name: &[u8]) { if let Some((_, f)) = find(port) { f.set_memfd_name(port, file_id, name); } }
pub fn dup_open(port: u32, file_id: u64, flags: u32, pid: u32) -> Option<u64> { find(port)?.1.dup_open(port, file_id, flags, pid) }
pub fn close_file(port: u32, file_id: u64) { if let Some((_, f)) = find(port) { f.close(port, file_id); } }
pub fn wfault_around(port: u32) -> bool { find(port).map_or(false, |x| x.1.wfault_around(port)) }
pub fn page_wnear(port: u32, ino: u64, pgoff: u64) -> bool { find(port).map_or(false, |x| x.1.page_wnear(port, ino, pgoff)) }
pub fn page_mkwrite(port: u32, ino: u64, pgoff: u64) -> bool { find(port).map_or(true, |x| x.1.page_mkwrite(port, ino, pgoff)) }
