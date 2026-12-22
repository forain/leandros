//! FUSE kernel protocol 7.x wire constants and little-endian field access.

pub const IN_HDR: usize = 40;
pub const OUT_HDR: usize = 16;
pub const ATTR_SZ: usize = 88;
pub const ENTRY_SZ: usize = 40 + ATTR_SZ;
pub const KERNEL_MINOR: u32 = 40;

pub const LOOKUP: u32 = 1;
pub const FORGET: u32 = 2;
pub const GETATTR: u32 = 3;
pub const SETATTR: u32 = 4;
pub const READLINK: u32 = 5;
pub const SYMLINK: u32 = 6;
pub const MKNOD: u32 = 8;
pub const MKDIR: u32 = 9;
pub const UNLINK: u32 = 10;
pub const RMDIR: u32 = 11;
pub const RENAME: u32 = 12;
pub const LINK: u32 = 13;
pub const OPEN: u32 = 14;
pub const READ: u32 = 15;
pub const WRITE: u32 = 16;
pub const STATFS: u32 = 17;
pub const RELEASE: u32 = 18;
pub const FSYNC: u32 = 20;
pub const SETXATTR: u32 = 21;
pub const GETXATTR: u32 = 22;
pub const LISTXATTR: u32 = 23;
pub const REMOVEXATTR: u32 = 24;
pub const FLUSH: u32 = 25;
pub const INIT: u32 = 26;
pub const OPENDIR: u32 = 27;
pub const READDIR: u32 = 28;
pub const RELEASEDIR: u32 = 29;
pub const FSYNCDIR: u32 = 30;
pub const IOCTL: u32 = 39;
pub const POLL: u32 = 40;
pub const COPY_FILE_RANGE: u32 = 47;
pub const ACCESS: u32 = 34;
pub const CREATE: u32 = 35;
pub const INTERRUPT: u32 = 36;
pub const DESTROY: u32 = 38;
pub const BATCH_FORGET: u32 = 42;
pub const READDIRPLUS: u32 = 44;
pub const FALLOCATE: u32 = 43;
pub const RENAME2: u32 = 45;
pub const LSEEK: u32 = 46;
pub const NOTIFY_REPLY: u32 = 41;
/// SETATTR valid bits: FATTR_MTIME | FATTR_CTIME.
pub const SETATTR_MTIME_CTIME: u32 = 32 | 1024;

// INIT flags (fuse.h 7.40).
pub const F_ASYNC_READ: u32 = 1 << 0;
pub const F_ATOMIC_O_TRUNC: u32 = 1 << 3;
pub const F_EXPORT_SUPPORT: u32 = 1 << 4;
pub const F_BIG_WRITES: u32 = 1 << 5;
pub const F_AUTO_INVAL_DATA: u32 = 1 << 12;
pub const F_DO_READDIRPLUS: u32 = 1 << 13;
pub const F_READDIRPLUS_AUTO: u32 = 1 << 14;
pub const F_PARALLEL_DIROPS: u32 = 1 << 18;
pub const F_ABORT_ERROR: u32 = 1 << 21;
pub const F_MAX_PAGES: u32 = 1 << 22;
pub const F_WRITEBACK_CACHE: u32 = 1 << 16;
pub const F_SETXATTR_EXT: u32 = 1 << 29;
/// INIT carries `flags2` (high 32 flag bits) in both directions.
pub const F_INIT_EXT: u32 = 1 << 30;
/// flags2 bit 4 (FUSE_DIRECT_IO_ALLOW_MMAP): mmap of a FOPEN_DIRECT_IO file is allowed and goes through the page cache.
pub const F2_DIRECT_IO_ALLOW_MMAP: u32 = 1 << 4;
/// flags2 bits offered in INIT.
pub const WANT_FLAGS2: u32 = F2_DIRECT_IO_ALLOW_MMAP;
/// What this kernel side offers in INIT; the reply's flags are the intersection actually used.
pub const WANT_FLAGS: u32 = F_ASYNC_READ | F_ATOMIC_O_TRUNC | F_EXPORT_SUPPORT | F_BIG_WRITES | F_AUTO_INVAL_DATA
    | F_DO_READDIRPLUS | F_READDIRPLUS_AUTO | F_PARALLEL_DIROPS | F_ABORT_ERROR | F_MAX_PAGES | F_SETXATTR_EXT | F_WRITEBACK_CACHE | F_INIT_EXT;
// Notifications (reply with unique 0; `error` carries the code).
pub const NOTIFY_INVAL_INODE: i32 = 2;
pub const NOTIFY_POLL: i32 = 1;
pub const NOTIFY_STORE: i32 = 4;
pub const NOTIFY_RETRIEVE: i32 = 5;
pub const NOTIFY_INVAL_ENTRY: i32 = 3;
pub const NOTIFY_DELETE: i32 = 6;

pub const S_IFMT: u32 = 0o170000;
pub const S_IFDIR: u32 = 0o040000;
#[cfg(feature = "kernel")]
pub const S_IFLNK: u32 = 0o120000;

pub fn u64_at(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8).map_or(0, |s| u64::from_le_bytes(s.try_into().unwrap()))
}
pub fn u32_at(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).map_or(0, |s| u32::from_le_bytes(s.try_into().unwrap()))
}

/// `fuse_attr` accessors over an 88-byte slice.
#[derive(Clone, Copy)]
pub struct Attr(pub [u8; ATTR_SZ]);
impl Attr {
    pub fn from(b: &[u8]) -> Attr {
        let mut a = [0u8; ATTR_SZ];
        let n = b.len().min(ATTR_SZ);
        a[..n].copy_from_slice(&b[..n]);
        Attr(a)
    }
    #[cfg(feature = "kernel")]
    pub fn ino(&self) -> u64 { u64_at(&self.0, 0) }
    pub fn size(&self) -> u64 { u64_at(&self.0, 8) }
    pub fn blocks(&self) -> u64 { u64_at(&self.0, 16) }
    pub fn atime(&self) -> (i64, i64) { (u64_at(&self.0, 24) as i64, u32_at(&self.0, 48) as i64) }
    pub fn mtime(&self) -> (i64, i64) { (u64_at(&self.0, 32) as i64, u32_at(&self.0, 52) as i64) }
    pub fn ctime(&self) -> (i64, i64) { (u64_at(&self.0, 40) as i64, u32_at(&self.0, 56) as i64) }
    pub fn mode(&self) -> u32 { u32_at(&self.0, 60) }
    pub fn nlink(&self) -> u32 { u32_at(&self.0, 64) }
    pub fn uid(&self) -> u32 { u32_at(&self.0, 68) }
    pub fn gid(&self) -> u32 { u32_at(&self.0, 72) }
    pub fn rdev(&self) -> u32 { u32_at(&self.0, 76) }
    #[cfg(feature = "kernel")]
    pub fn is_dir(&self) -> bool { self.mode() & S_IFMT == S_IFDIR }
    #[cfg(feature = "kernel")]
    pub fn is_lnk(&self) -> bool { self.mode() & S_IFMT == S_IFLNK }
}
