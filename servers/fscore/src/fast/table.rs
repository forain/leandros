//! The kernel's global fast-path table (feature `kernel`): port -> (superblock, backend), lock-free reads.
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicUsize, Ordering};

use super::{key_of, FastFs, EBADF};
use crate::types::SbId;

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
    /// Chunks of slots, put in place under WLOCK (`lock_slot`); a slot is written only under WLOCK, before `len` publishes it.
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

/// Take `WLOCK` with a chunk for the next slot in place. Its memory is taken without the lock.
fn lock_slot() -> spin::MutexGuard<'static, ()> {
    let mut spare: Option<alloc::boxed::Box<Chunk>> = None;
    loop {
        let g = WLOCK.lock();
        let n = TABLE.len.load(Ordering::Relaxed);
        if n >= CH * NCH || !TABLE.chunks[n / CH].load(Ordering::Relaxed).is_null() { return g; }
        if let Some(c) = spare { TABLE.chunks[n / CH].store(alloc::boxed::Box::into_raw(c), Ordering::Release); return g; }
        drop(g);
        spare = Some(alloc::boxed::Box::new([const { core::cell::UnsafeCell::new(core::mem::MaybeUninit::uninit()) }; CH]));
    }
}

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
    let _g = lock_slot();
    if let Some(s) = latest(port) {
        if s.sb == sb.0 && s.alive.load(Ordering::Relaxed) { return; }
        s.alive.store(false, Ordering::Release);
    }
    push_locked(port, sb, None);
}

/// The caller holds `lock_slot`, so the chunk is there.
fn push_locked(port: u32, sb: SbId, ops: Option<&'static dyn FastFs>) -> bool {
    let n = TABLE.len.load(Ordering::Relaxed);
    if n >= CH * NCH { return false; }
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
    let _g = lock_slot();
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

#[inline(always)] // as for pwrite
pub fn pread(port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64, pid: u32) -> Option<isize> {
    find(port)?.1.pread(port, file_id, dst, len, pos, pid)
}
#[inline(always)] // pwrite(2) has no call more than before the overlay and the loop device used this too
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
/// See `FastFs::real_target`.
pub fn real_target(port: u32, file_id: u64, shared: bool) -> Option<Result<Option<crate::stack::RealTarget>, isize>> {
    find(port)?.1.real_target(port, file_id, shared)
}
pub fn fault_page(port: u32, ino: u64, dst: *mut u8, len: usize, pos: u64) -> isize {
    match find(port) { Some((_, f)) => f.fault_page(port, ino, dst, len, pos), None => EBADF }
}
pub fn fault_fill(port: u32, ino: u64, len: usize, pos: u64) -> Option<isize> { find(port)?.1.fault_fill(port, ino, len, pos) }
pub fn exec_read(port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64) -> isize {
    match find(port) { Some((_, f)) => f.exec_read(port, file_id, dst, len, pos), None => EBADF }
}
/// Whether an exec image may be backed by an open-file slot of `port`.
pub fn can_exec(port: u32) -> bool { find(port).map_or(false, |x| x.1.can_exec()) }
/// Whether regular files of `port` may be mapped (demand-paged) at all.
pub fn can_map(port: u32) -> bool { find(port).map_or(false, |x| x.1.can_map()) }
pub fn remote(port: u32) -> bool { find(port).map_or(false, |x| x.1.remote()) }
pub fn hold_open(port: u32, file_id: u64, flags: u32, pid: u32) -> Option<u64> { find(port)?.1.hold_open(port, file_id, flags, pid) }
pub fn open_flags(port: u32, file_id: u64) -> u32 { find(port).map_or(0, |x| x.1.open_flags(port, file_id)) }
pub fn fsync_file(port: u32, file_id: u64, datasync: bool) -> isize { find(port).map_or(-9, |x| x.1.fsync_file(port, file_id, datasync)) }
pub fn flush_file(port: u32, file_id: u64) -> isize { find(port).map_or(-9, |x| x.1.flush_file(port, file_id)) }
pub fn set_noatime(port: u32, file_id: u64) { if let Some((_, f)) = find(port) { f.set_noatime(port, file_id); } }
pub fn close(port: u32, file_id: u64) {
    if let Some((_, f)) = find(port) { f.close(port, file_id); }
}
pub fn pin(port: u32, ino: u64) { if let Some((_, f)) = find(port) { f.pin(port, ino); } }
pub fn unpin(port: u32, ino: u64) { if let Some((_, f)) = find(port) { f.unpin(port, ino); } }
pub fn seals(port: u32, file_id: u64) -> Option<u32> { find(port)?.1.seals(port, file_id) }
pub fn add_seals(port: u32, file_id: u64, bits: u32) -> isize { find(port).map_or(-22, |x| x.1.add_seals(port, file_id, bits)) }
pub fn deny_map(port: u32, file_id: u64, shared_write: bool) -> bool { find(port).map_or(false, |x| x.1.deny_map(port, file_id, shared_write)) }
pub fn no_map(port: u32, file_id: u64) -> bool {
    // Generated procfs files (size 0) cannot be mapped (Linux: ENODEV); procfs has no fast table entry, so ask the Serve.
    let Some(sv) = crate::serve::get(port) else { return false };
    if sv.info.name != "proc" { return false; }
    match sv.file(file_id) { Some((ino, false)) => sv.fs.getattr(crate::Ino(ino)).map_or(false, |a| a.size == 0), _ => false }
}
pub fn memfd_name(port: u32, file_id: u64) -> Option<([u8; 32], usize)> { find(port)?.1.memfd_name(port, file_id) }
pub fn set_memfd_name(port: u32, file_id: u64, name: &[u8]) { if let Some((_, f)) = find(port) { f.set_memfd_name(port, file_id, name); } }
pub fn dup_open(port: u32, file_id: u64, flags: u32, pid: u32) -> Option<u64> { find(port)?.1.dup_open(port, file_id, flags, pid) }
pub fn close_file(port: u32, file_id: u64) { if let Some((_, f)) = find(port) { f.close(port, file_id); } }
pub fn wfault_around(port: u32) -> bool { find(port).map_or(false, |x| x.1.wfault_around(port)) }
pub fn pages_wnear(port: u32, ino: u64, pgoff: u64, n: usize) -> u64 { find(port).map_or(0, |x| x.1.pages_wnear(port, ino, pgoff, n)) }
/// The mm gate of a store to a clean shared page: 0 writable, 1 SIGBUS, 2 call `page_mkwrite_sleep` first. One lookup.
pub fn page_mkwrite_gate(port: u32, ino: u64, pgoff: u64) -> u8 {
    match find(port) {
        None => 0,
        Some(x) if x.1.page_mkwrite_sleeps(port, ino) => 2,
        Some(x) => if x.1.page_mkwrite(port, ino, pgoff) { 0 } else { 1 },
    }
}
pub fn page_mkwrite_sleep(port: u32, ino: u64, pgoff: u64) -> isize { find(port).map_or(0, |x| x.1.page_mkwrite_sleep(port, ino, pgoff)) }
pub fn page_mkwrite(port: u32, ino: u64, pgoff: u64) -> bool { find(port).map_or(true, |x| x.1.page_mkwrite(port, ino, pgoff)) }
