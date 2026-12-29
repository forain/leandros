//! The kernel's global fast-path table (feature `kernel`): port -> (superblock, backend), lock-free reads.
use super::{key_of, slots::Slots, FastFs, EBADF};
use crate::types::SbId;

/// 1024 port buckets; 4096 blocks of 64 slots = 262144 mounts at a time; the superblocks of the last 1024 mounts that went away
/// can still be named (while their pages are torn down).
static SLOTS: Slots<1024, 4096, 1024> = Slots::new();

/// The backend as the two words a slot holds, and back.
fn words(ops: &'static dyn FastFs) -> [usize; 2] {
    // SAFETY: a reference to a trait object is two words, and the first one is an address, never 0.
    unsafe { core::mem::transmute::<&'static dyn FastFs, [usize; 2]>(ops) }
}
#[inline]
fn backend(w: [usize; 2]) -> Option<&'static dyn FastFs> {
    if w[0] == 0 { return None; }
    // SAFETY: `Slots` hands back the two words of one `set`, which came from `words`.
    Some(unsafe { core::mem::transmute::<[usize; 2], &'static dyn FastFs>(w) })
}

/// Make sure that the next `bind` finds a slot, also when some other mounts are made meanwhile. False: no memory, or too many mounts.
pub fn reserve() -> bool { SLOTS.reserve() }

/// Called when the VFS registers a mount: ties `port` to its superblock (also for a while after the mount is gone, so a page-cache
/// key can still be named while its pages are torn down).
pub fn bind(port: u32, sb: SbId) { SLOTS.set(port, sb.0, [0, 0]); }

/// Make `ops` the direct-call backend of the mount served on `port` (superblock `sb`).
pub fn attach(port: u32, sb: SbId, ops: &'static dyn FastFs) { SLOTS.set(port, sb.0, words(ops)); }

/// The mount on `port` is gone.
pub fn detach(port: u32) { SLOTS.detach(port); }

#[inline]
fn find(port: u32) -> Option<(SbId, &'static dyn FastFs)> {
    let h = SLOTS.get(port)?;
    if !h.alive { return None; }
    Some((SbId(h.sb), backend(h.ops)?))
}

/// Superblock id of the mount on `port` once a backend is attached.
pub fn sb_of(port: u32) -> Option<SbId> { find(port).map(|x| x.0) }
/// Superblock id `port` was last bound to, alive or not (`None` also for a mount that is gone for long).
pub fn sb_bound(port: u32) -> Option<SbId> { SLOTS.get(port).map(|h| SbId(h.sb)) }
/// Every superblock id some slot knows, of mounts and of those that went away last.
pub fn each_sb(f: impl FnMut(u32)) { SLOTS.each_sb(f) }
/// True when `port`'s filesystem has a backend attached.
pub fn attached(port: u32) -> bool { find(port).is_some() }

/// Key of `ino` on the mount at `port` (also while it is being torn down).
pub fn key_of_port(port: u32, ino: u64) -> Option<u64> { key_of(sb_bound(port)?, ino) }
/// `(mount port, inode)` back from a key made by `key_of` (port 0 if the superblock is unknown).
pub fn port_ino_of_key(key: u64) -> (u32, u64) {
    let sb = (key >> 40).wrapping_sub(1) as u32;
    let ino = key & ((1u64 << 40) - 1);
    (SLOTS.port_of_sb(sb), ino)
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
pub fn map_direct(port: u32, file_id: u64) { if let Some((_, f)) = find(port) { f.map_direct(port, file_id); } }
pub fn close(port: u32, file_id: u64) {
    if let Some((_, f)) = find(port) { f.close(port, file_id); }
}
pub fn pin(port: u32, ino: u64) { if let Some((_, f)) = find(port) { f.pin(port, ino); } }
pub fn unpin(port: u32, ino: u64) { if let Some((_, f)) = find(port) { f.unpin(port, ino); } }
pub fn keep_pin(port: u32, ino: u64) -> bool { find(port).map_or(false, |x| x.1.keep_pin(port, ino)) }
pub fn punch(port: u32, ino: u64, off: u64, len: u64) -> isize { find(port).map_or(-95, |x| x.1.punch(port, ino, off, len)) }
pub fn seals(port: u32, file_id: u64) -> Option<u32> { find(port)?.1.seals(port, file_id) }
pub fn add_seals(port: u32, file_id: u64, bits: u32) -> isize { find(port).map_or(-22, |x| x.1.add_seals(port, file_id, bits)) }
pub fn deny_map(port: u32, file_id: u64, shared_write: bool) -> bool { find(port).map_or(false, |x| x.1.deny_map(port, file_id, shared_write)) }
pub fn no_map(port: u32, file_id: u64) -> bool {
    // Generated procfs files (size 0) cannot be mapped (Linux: ENODEV); procfs has no fast table entry, so ask the Serve.
    let Some(sv) = crate::serve::get(port) else { return false };
    if sv.info.name != "proc" { return false; }
    match sv.file(file_id) { Some((ino, false)) => sv.fs.getattr(crate::Ino(ino)).map_or(false, |a| a.size == 0), _ => false }
}
pub fn memfd_name(port: u32, file_id: u64) -> Option<super::MemfdName> { find(port)?.1.memfd_name(port, file_id) }
pub fn memfd_name_ino(port: u32, ino: u64) -> Option<super::MemfdName> { find(port)?.1.memfd_name_ino(port, ino) }
/// `(superblock, inode, seals)` of a memfd: see `FastFs::anon_map`.
pub fn anon_map(port: u32, file_id: u64) -> Option<(SbId, u64, u32)> {
    let (sb, f) = find(port)?;
    let (ino, seals) = f.anon_map(port, file_id)?;
    Some((sb, ino, seals))
}
pub fn memfd_open(port: u32, pid: u32, flags: u32, mode: u32, name: super::MemfdName, seals: u32) -> Option<u64> {
    find(port)?.1.memfd_open(port, pid, flags, mode, name, seals)
}
pub fn set_memfd_name(port: u32, file_id: u64, name: super::MemfdName, seals: u32) { if let Some((_, f)) = find(port) { f.set_memfd_name(port, file_id, name, seals); } }
pub fn dup_open(port: u32, file_id: u64, flags: u32, pid: u32) -> Option<u64> { find(port)?.1.dup_open(port, file_id, flags, pid) }
pub fn close_file(port: u32, file_id: u64) { if let Some((_, f)) = find(port) { f.close(port, file_id); } }
pub fn wfault_around(port: u32) -> bool { find(port).map_or(false, |x| x.1.wfault_around(port)) }
pub fn fault_window(port: u32) -> usize { find(port).map_or(0, |x| x.1.fault_window(port)) }
pub fn pages_wnear(port: u32, ino: u64, pgoff: u64, n: usize) -> u64 { find(port).map_or(0, |x| x.1.pages_wnear(port, ino, pgoff, n)) }
/// The mm gate of a store to a clean shared page: 0 writable, 1 SIGBUS, 2 call `page_mkwrite_sleep` first. One lookup.
pub fn page_mkwrite_gate(port: u32, ino: u64, pgoff: u64) -> u8 {
    find(port).map_or(0, |x| x.1.page_mkwrite_gate(port, ino, pgoff))
}
pub fn page_mkwrite_sleep(port: u32, ino: u64, pgoff: u64) -> isize { find(port).map_or(0, |x| x.1.page_mkwrite_sleep(port, ino, pgoff)) }
pub fn page_mkwrite(port: u32, ino: u64, pgoff: u64) -> bool { find(port).map_or(true, |x| x.1.page_mkwrite(port, ino, pgoff)) }
