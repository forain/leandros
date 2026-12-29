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
    /// [`fault_page`](Self::fault_page) that only puts the pages into the page cache: a shared mapping maps those frames and has
    /// no use for a copy. The valid bytes; None: not supported or not possible now, the caller reads with `fault_page`.
    fn fault_fill(&self, _port: u32, _ino: u64, _len: usize, _pos: u64) -> Option<isize> { None }
    /// Read through an open-file slot a demand-paged exec image keeps (the per-open fallback).
    fn exec_read(&self, _port: u32, _file_id: u64, _dst: *mut u8, _len: usize, _pos: u64) -> isize { EBADF }
    /// May executables / mappings be demand-paged from this filesystem at all.
    fn can_map(&self) -> bool { true }
    /// May an executable image be demand-paged from this filesystem (default: whenever mappings are allowed).
    fn can_exec(&self) -> bool { self.can_map() }
    /// A remote filesystem (FUSE): a mapping keeps its own open handle (`hold_open`), msync is an fsync of it.
    fn remote(&self) -> bool { false }
    /// A second open-file slot for a mapping to keep alive after the descriptor is closed (None: refused).
    fn hold_open(&self, _port: u32, _file_id: u64, _flags: u32, _pid: u32) -> Option<u64> { None }
    /// `OpenFlags` (DIRECT_IO, KEEP_CACHE) the file system answered for open-file slot `file_id`.
    fn open_flags(&self, _port: u32, _file_id: u64) -> u32 { 0 }
    /// fsync(2) of the inode through open-file slot `file_id`: 0 or a negative errno.
    fn fsync_file(&self, _port: u32, _file_id: u64, _datasync: bool) -> isize { -38 }
    /// msync(MS_ASYNC) on a remote file: start write-back of its dirty pages (no fsync to the server).
    fn flush_file(&self, _port: u32, _file_id: u64) -> isize { 0 }
    /// Reads through open-file slot `file_id` leave the access time alone (a file on a noatime mount).
    fn set_noatime(&self, _port: u32, _file_id: u64) {}
    /// A mapping of the DIRECT_IO file `file_id` follows: drop its cached pages (`FileSystem::map_direct`).
    fn map_direct(&self, _port: u32, _file_id: u64) {}
    /// Close an open-file slot (callable where sleeping is not allowed).
    fn close(&self, _port: u32, _file_id: u64) {}
    /// A stacking fs (overlay): the real file behind open-file slot `file_id` for a mapping. None: not stacking
    /// (map the slot's own inode). `shared`: MAP_SHARED of a writable descriptor.
    fn real_target(&self, _port: u32, _file_id: u64, _shared: bool) -> Option<Result<Option<crate::stack::RealTarget>, isize>> { None }
    /// Keep inode `ino` alive for a mapping / drop that pin.
    fn pin(&self, _port: u32, _ino: u64) {}
    fn unpin(&self, _port: u32, _ino: u64) {}
    /// The last mapping of `ino` went. True: the pin may stay for the next one, the file is open still; when its last open file
    /// closes, the file system says so ([`pinned_closed`]). Asked with the lock held that `pinned_closed` takes.
    fn keep_pin(&self, _port: u32, _ino: u64) -> bool { false }
    /// A shared writable mapping stores into page `pgoff` of `ino` (`page_mkwrite`): false = SIGBUS.
    fn page_mkwrite(&self, _port: u32, _ino: u64, _pgoff: u64) -> bool { true }
    /// `MADV_REMOVE`: punch the bytes `[off, off+len)` (page aligned) out of the mapped inode `ino`. 0 or a negative errno;
    /// EOPNOTSUPP where only a descriptor can punch. The caller drops the range from every mapping afterwards.
    fn punch(&self, _port: u32, _ino: u64, _off: u64, _len: u64) -> isize { -95 }
    /// The file system of `port` wants a sleeping `page_mkwrite_sleep` before a clean shared page becomes writable
    /// (checked under the address-space lock: must not sleep; false for every file system that has no such call).
    fn page_mkwrite_sleeps(&self, _port: u32, _ino: u64) -> bool { false }
    /// The answer to a store to a clean shared page, under the address-space lock: 0 writable, 1 SIGBUS, 2 call `page_mkwrite_sleep`
    /// first. The store that comes back from the sleeping call is asked again. A mount that is read-only says 1, not 2: a permission
    /// the sleeping call gave before the mount changed would count.
    fn page_mkwrite_gate(&self, port: u32, ino: u64, pgoff: u64) -> u8 {
        if self.page_mkwrite_sleeps(port, ino) { 2 } else { !self.page_mkwrite(port, ino, pgoff) as u8 }
    }
    /// The sleeping `page_mkwrite`: 0 or a negative errno (SIGBUS). Called with no address-space lock held.
    fn page_mkwrite_sleep(&self, _port: u32, _ino: u64, _pgoff: u64) -> isize { 0 }
    /// Memory-backed (no write-back): a write fault may map the fault-around neighbours writable at once.
    fn wfault_around(&self, _port: u32) -> bool { false }
    /// Pages a fault of a shared mapping may bring in at once if that is more than `mm.fawin` (0: no wish).
    fn fault_window(&self, _port: u32) -> usize { 0 }
    /// Which of the `n` (at most 64) fault-around neighbours from page `pgoff` on may be mapped writable without a store of
    /// their own (bit 0: `pgoff`): pages that are already charged. A page of a file with a name is never charged here, SEEK_DATA,
    /// st_blocks and statfs would show a page nobody wrote.
    fn pages_wnear(&self, _port: u32, _ino: u64, _pgoff: u64, _n: usize) -> u64 { 0 }
    /// memfd seals of the file behind open-file slot `file_id` (None: not a seal-capable file => EINVAL).
    fn seals(&self, _port: u32, _file_id: u64) -> Option<u32> { None }
    /// `F_ADD_SEALS`: 0 or a negative errno (EINVAL: not seal-capable / unknown bit, EPERM: sealed with F_SEAL_SEAL,
    /// EBUSY: F_SEAL_WRITE with a writable shared mapping alive), or [`SEALS_MORE`].
    fn add_seals(&self, _port: u32, _file_id: u64, _bits: u32) -> isize { -22 }
    /// mmap of the open file: true = refuse with EPERM (shared writable mapping of a file with F_SEAL_WRITE or
    /// F_SEAL_FUTURE_WRITE).
    fn deny_map(&self, _port: u32, _file_id: u64, _shared_write: bool) -> bool { false }
    /// memfd label of the file (for `/proc/self/exe` = "/memfd:<name> (deleted)").
    fn memfd_name(&self, _port: u32, _file_id: u64) -> Option<MemfdName> { None }
    /// The same for the inode of a mapping, whose descriptor may be closed.
    fn memfd_name_ino(&self, _port: u32, _ino: u64) -> Option<MemfdName> { None }
    /// Everything mmap asks about a memfd, in one lookup: its inode and its seals. Such a file is no layer of another file
    /// system, may always be mapped and is on a mount without flags. None: any other file, which is asked one by one.
    fn anon_map(&self, _port: u32, _file_id: u64) -> Option<(u64, u32)> { None }
    /// A new memfd, open with `flags` for `pid`: the open-file slot. It takes no path, and nobody sees the file before its
    /// name and seals are there. None: not the file system of the memfds, or it has no room.
    fn memfd_open(&self, _port: u32, _pid: u32, _flags: u32, _mode: u32, _name: MemfdName, _seals: u32) -> Option<u64> { None }
    /// Name a new anonymous file and give it its first seals (memfd_create). Nothing happens to any other file.
    fn set_memfd_name(&self, _port: u32, _file_id: u64, _name: MemfdName, _seals: u32) {}
    /// A second open-file slot on the same inode with access mode `flags & 3` (exe pin of an anonymous file).
    fn dup_open(&self, _port: u32, _file_id: u64, _flags: u32, _pid: u32) -> Option<u64> { None }
}

/// The longest name memfd_create takes (Linux: NAME_MAX less "memfd:").
pub const MEMFD_NAME_MAX: usize = 249;
/// The name a memfd was made with: shared, so that its inode holds one pointer. None: it has none (yet).
pub type MemfdName = Option<alloc::sync::Arc<alloc::vec::Vec<u8>>>;

/// `/memfd:<name> (deleted)`, what a link and a mapping of a memfd read as, into `out`: the bytes written.
pub fn memfd_path(name: &MemfdName, out: &mut [u8]) -> usize {
    let name = name.as_deref().map_or(&[][..], |n| n.as_slice());
    let mut n = 0;
    for part in [&b"/memfd:"[..], name, b" (deleted)"] {
        let k = part.len().min(out.len() - n);
        out[n..n + k].copy_from_slice(&part[..k]);
        n += k;
    }
    n
}

/// Linux `shmem_fallocate`: do `seals` refuse a fallocate that ends at byte `end` of a file of `size` bytes? A hole needs
/// neither F_SEAL_WRITE nor F_SEAL_FUTURE_WRITE; anything else may not pass the size under F_SEAL_GROW, also with KEEP_SIZE.
pub fn seals_deny_fallocate(seals: u32, punch: bool, end: u64, size: u64) -> bool {
    if punch { seals & (8 | 0x10) != 0 } else { seals & 4 != 0 && end > size }
}

/// The seals of the contents of a memfd: F_SEAL_SHRINK, F_SEAL_GROW, F_SEAL_WRITE and F_SEAL_FUTURE_WRITE.
pub const SEAL_CONTENTS: u32 = 2 | 4 | 8 | 0x10;
/// Answer of [`FastFs::add_seals`] to F_SEAL_EXEC of an executable file without all of [`SEAL_CONTENTS`]: nothing was added,
/// ask again with those. (The caller has to look for writable mappings before F_SEAL_WRITE.)
pub const SEALS_MORE: isize = -4105;

/// Page-cache key of `(sb, ino)`: 24 bits of superblock id over 40 bits of inode number, so keys of
/// different filesystems and inodes can never overlap. None when either does not fit (the caller
/// then refuses to map / cache that inode). Never 0.
pub fn key_of(sb: SbId, ino: u64) -> Option<u64> {
    if ino >= 1u64 << 40 || sb.0 as u64 + 1 >= 1u64 << 24 { return None; }
    Some(((sb.0 as u64 + 1) << 40) | ino)
}
static PINNED_CLOSED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
/// Who hears that the last open file of a pinned inode closed (see `FastFs::keep_pin`).
pub fn set_pinned_closed_hook(f: fn(port: u32, ino: u64)) { PINNED_CLOSED.store(f as usize, core::sync::atomic::Ordering::Release); }
/// The last open file of `ino` closed and it is pinned: a pin that no mapping needs goes now. No lock held.
pub fn pinned_closed(port: u32, ino: u64) {
    let f = PINNED_CLOSED.load(core::sync::atomic::Ordering::Acquire);
    if f == 0 { return; }
    // SAFETY: only `set_pinned_closed_hook` stores here.
    unsafe { core::mem::transmute::<usize, fn(u32, u64)>(f)(port, ino) }
}
#[cfg(any(feature = "kernel", test))]
#[cfg_attr(not(feature = "kernel"), allow(dead_code))]
mod slots;
#[cfg(feature = "kernel")]
mod table;
/// The per-boot port -> backend table and the direct-call entry points (kernel only: it is global state
/// that a module never links; modules never install a `FastFs`, the kernel's generic fast path serves them).
#[cfg(feature = "kernel")]
pub use table::*;
