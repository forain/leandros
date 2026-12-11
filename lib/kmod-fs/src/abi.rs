//! The file-system module ABI: `repr(C)` tables of `extern "C"` functions. Add-only, size-prefixed
//! (the `KBlkOps` pattern): a table whose `size` does not cover a slot has that slot empty. Build-id
//! pairing (bidcheck) is the real compatibility guarantee; `size` is defensive.
//!
//! Marshalling rules: `R<T>` is an `i32` (0 or -errno) plus an out pointer; `&[u8]` is (ptr, len);
//! `&mut Vec<u8>` and `DirSink` are kernel-owned sinks the module pushes into; `Cx`, `Attr`, `Entry`
//! and `StatFs` are fscore's own `repr(C)` structs (layout asserted in fscore). An empty slot means
//! "run the trait default in the kernel" or, for a required method, "not supported".
//!
//! `KFsOps` slots take the module's superblock handle `sb` first. They are called by the kernel
//! WITHOUT crossing the module gate: a live superblock pins its module (rmmod answers EBUSY).
use fscore::{Attr, Cx, Entry, SetAttr, StatFs};

/// `KFsInfo::flags`.
pub const KFSI_TRAIT_MUT: u32 = 1;
pub const KFSI_ATOMIC_TRUNC: u32 = 2;
pub const KFSI_HAS_IOCTL: u32 = 4;

/// Plain-data mirror of `fscore::FsInfo` (the name is the type's, copied into kernel memory at register).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KFsInfo {
    pub magic: u32,
    /// `fscore::FsFeatures` bits.
    pub features: u32,
    /// 0 Through, 1 Back, 2 Memory.
    pub wpolicy: u32,
    pub blksize: u32,
    pub max_file: u64,
    pub time_gran_ns: u32,
    pub name_max: u32,
    pub flags: u32,
    pub _rsvd: u32,
}
const _: () = assert!(core::mem::size_of::<KFsInfo>() == 40);

/// One mount option: `key[=val]`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct KFsKv { pub key: *const u8, pub klen: usize, pub val: *const u8, pub vlen: usize, pub has_val: u32, pub _pad: u32 }

pub type KLogFn = extern "C" fn(ctx: usize, msg: *const u8, len: usize);

/// What `get_tree` / `reconfigure` get: the mount configuration as flat data. The kernel has
/// already resolved the source to a block-device registry index (`dev`, -1 = none).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct KFsCtx {
    pub size: u32,
    pub rdonly: u32,
    /// Last explicit ro/rw: 1 ro, 0 rw, -1 unspecified.
    pub ro_req: i32,
    pub _pad: u32,
    pub dev: i64,
    pub source: *const u8,
    pub source_len: usize,
    pub params: *const KFsKv,
    pub nparams: usize,
    /// fsopen log line sink.
    pub log_ctx: usize,
    pub log: Option<KLogFn>,
}

/// What `get_tree` returns: the table of the new superblock and the module's handle for it.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct KSb { pub ops: *const KFsOps, pub sb: usize }

/// `KNewNode::kind` values (`fscore::NewNode`).
pub const KNN_REG: u32 = 0;
pub const KNN_DIR: u32 = 1;
pub const KNN_SYMLINK: u32 = 2;
pub const KNN_CHR: u32 = 3;
pub const KNN_BLK: u32 = 4;
pub const KNN_FIFO: u32 = 5;
pub const KNN_SOCK: u32 = 6;
pub const KNN_WHITEOUT: u32 = 7;
pub const KNN_TMPFILE: u32 = 8;

/// `fscore::NewNode` as plain data: `rdev` for chr/blk, `target` (ptr, len) for a symlink.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct KNewNode { pub kind: u32, pub _pad: u32, pub rdev: u64, pub target: *const u8, pub tlen: usize }

/// Append-only byte sink owned by the kernel (readlink target, xattr value, xattr names). Returns 0.
#[repr(C)]
pub struct KSink { pub ctx: usize, pub push: extern "C" fn(ctx: usize, data: *const u8, len: usize) -> i32 }
/// Directory entry sink: returns 1 when the entry was taken, 0 when the caller's buffer is full
/// (the entry was NOT consumed). `plus` is null or an `Entry`.
#[repr(C)]
pub struct KDirSink {
    pub ctx: usize,
    pub push: extern "C" fn(ctx: usize, name: *const u8, nlen: usize, ino: u64, kind: u32, next: u64, plus: *const Entry) -> i32,
}

/// `KFsTypeOps::flags`: the low bits are `fscore::FsTypeFlags`.
pub const KFST_REQUIRES_DEV: u32 = 1;
pub const KFST_USERNS_MOUNT: u32 = 2;
/// Only read-only mounts; the kernel raises the block-layer write fence for the mount's lifetime.
pub const KFST_RDONLY_ONLY: u32 = 1 << 8;

/// Mount parameter kinds (no `Enum`: strict value lists are checked by the module in `get_tree`).
pub const KFSP_FLAG: u32 = 0;
pub const KFSP_U64: u32 = 1;
pub const KFSP_SIZE: u32 = 2;
pub const KFSP_MODE: u32 = 3;
pub const KFSP_UID: u32 = 4;
pub const KFSP_GID: u32 = 5;
pub const KFSP_STR: u32 = 6;
pub const KFSP_PATH: u32 = 7;
pub const KFSP_FD: u32 = 8;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KFsParam { pub name: [u8; 24], pub kind: u32, pub _pad: u32 }

pub type KGetTreeFn = extern "C" fn(tctx: usize, ctx: *const KFsCtx, out: *mut KSb) -> i64;

/// The type table. Called through the module gate (mount setup is not a superblock operation).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct KFsTypeOps {
    pub size: u32,
    pub flags: u32,
    /// NUL padded; the kernel copies it.
    pub name: [u8; 16],
    pub params: *const KFsParam,
    pub nparams: usize,
    pub get_tree: KGetTreeFn,
}

/// One macro list generates the `KFsOps` struct and its empty constant, so the table cannot drift
/// from the list the module thunks (`shim`) and the kernel adapter (`adapter`) are checked against.
macro_rules! kfs_ops {
    ($($(#[$m:meta])* $name:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        #[repr(C)]
        #[derive(Clone, Copy)]
        pub struct KFsOps {
            pub size: u32,
            $($(#[$m])* pub $name: Option<extern "C" fn($($arg),*) $(-> $ret)?>,)*
        }
        impl KFsOps {
            /// Every slot empty, `size` of this layout.
            pub const EMPTY: KFsOps = KFsOps { size: core::mem::size_of::<KFsOps>() as u32, $($name: None,)* };
            /// Names of the slots, in table order (diagnostics and the round-trip test).
            pub const SLOT_NAMES: &'static [&'static str] = &[$(stringify!($name)),*];
        }
    };
}

kfs_ops! {
    /// Last use of the superblock: the module frees its state.
    kill_sb: fn(usize);
    info: fn(usize, *mut KFsInfo);
    root: fn(usize) -> u64;
    statfs: fn(usize, *mut StatFs) -> i32;
    sync_fs: fn(usize, u32) -> i32;
    reconfigure: fn(usize, *const KFsCtx) -> i32;
    iget: fn(usize, u64, u32, *mut Attr) -> i32;
    evict: fn(usize, u64, u64);
    drop_caches: fn(usize, u32);
    drop_block_caches: fn(usize);
    lookup: fn(usize, u64, *const u8, usize, *const Cx, *mut Entry) -> i32;
    getattr: fn(usize, u64, *mut Attr) -> i32;
    readdir: fn(usize, u64, u64, u32, *const KDirSink) -> i32;
    readlink: fn(usize, u64, *const KSink) -> i32;
    /// Returns the value length (all of it is pushed) or -errno.
    xattr_get: fn(usize, u64, u32, *const u8, usize, *const KSink) -> i64;
    xattr_list: fn(usize, u64, *const KSink) -> i32;
    /// 0 LinuxXattr, 1 F2fsCompact, 2 SgiAcl.
    acl_codec: fn(usize) -> u32;
    open: fn(usize, u64, u32, *const Cx, *mut u64, *mut u32) -> i32;
    flush: fn(usize, u64, u64) -> i32;
    release: fn(usize, u64, u64);
    fsync: fn(usize, u64, u64, u32) -> i32;
    /// One contiguous run of whole pages; returns the bytes that exist or -errno.
    read_run: fn(usize, u64, u64, *mut u8, usize) -> i64;

    // ---- ABI v2: mutation and handle I/O slots (a read-only module leaves all of them empty) ----
    /// Last reference gone: `SuperOps::shutdown`.
    shutdown: fn(usize);
    setattr: fn(usize, u64, *const SetAttr, *const Cx, *mut Attr) -> i32;
    /// (sb, dir, name, nlen, node, mode, cx, out). Covers mkdir/symlink/mknod/tmpfile through `KNewNode`.
    create: fn(usize, u64, *const u8, usize, *const KNewNode, u32, *const Cx, *mut Entry) -> i32;
    /// (sb, ino, dir, name, nlen, cx, out)
    link: fn(usize, u64, u64, *const u8, usize, *const Cx, *mut Entry) -> i32;
    /// (sb, dir, name, nlen, rmdir, cx)
    unlink: fn(usize, u64, *const u8, usize, u32, *const Cx) -> i32;
    /// (sb, old dir, old name, olen, new dir, new name, nlen, flags, cx)
    rename: fn(usize, u64, *const u8, usize, u64, *const u8, usize, u32, *const Cx) -> i32;
    /// (sb, ino, ns, name, nlen, value, vlen, flags)
    xattr_set: fn(usize, u64, u32, *const u8, usize, *const u8, usize, u32) -> i32;
    xattr_remove: fn(usize, u64, u32, *const u8, usize) -> i32;
    fallocate: fn(usize, u64, u32, u64, u64) -> i32;
    remote_access: fn(usize, u64, u32, *const Cx) -> i32;
    /// (sb, ino, fh, off, dst, len, cx) -> bytes or -errno. `dst` is kernel or user memory (see doc).
    read_file: fn(usize, u64, u64, u64, *mut u8, usize, *const Cx) -> i64;
    /// (sb, ino, fh, off, src, len, cx) -> bytes or -errno.
    write_file: fn(usize, u64, u64, u64, *const u8, usize, *const Cx) -> i64;
    /// (sb, ino, fh, src, len, cx, offset out) -> bytes or -errno.
    write_append: fn(usize, u64, u64, *const u8, usize, *const Cx, *mut u64) -> i64;
}

// ── module -> kernel (kapi_*) ────────────────────────────────────────────────────────────────

pub type FsRegisterFn = unsafe extern "C" fn(kmod_abi::KmodId, *const KFsTypeOps, usize) -> i64;
pub type FsUnregisterFn = unsafe extern "C" fn(i64) -> i32;
pub type BlkRawReadFn = unsafe extern "C" fn(u64, u64, *mut u8, usize) -> i32;
pub type BlkInfoFn = unsafe extern "C" fn(u64, *mut KBlkInfo) -> i32;
pub type FreeBytesFn = unsafe extern "C" fn() -> u64;

/// `kapi_blk_info` answer for a registry index.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KBlkInfo { pub sector_size: u32, pub read_only: u32, pub removable: u32, pub _pad: u32, pub bytes: u64 }
const _: () = assert!(core::mem::size_of::<KBlkInfo>() == 24);

pub mod sys_fs {
    use super::*;
    extern "C" {
        /// Register a file-system type (`ops` is copied; `tctx` comes back as `get_tree`'s first argument).
        /// Returns a handle (> 0) or -errno (-17 name taken, -22 bad table, -19 module not running).
        pub fn kapi_fs_register(owner: kmod_abi::KmodId, ops: *const KFsTypeOps, tctx: usize) -> i64;
        /// 0, or -16 (EBUSY) while a superblock, mount or lookup of the type is live, -2 unknown handle.
        pub fn kapi_fs_unregister(handle: i64) -> i32;
        /// Read `len` bytes at byte offset `off` of block device `dev` (registry index). 0 or -EIO / -ENXIO.
        pub fn kapi_blk_raw_read(dev: u64, off: u64, buf: *mut u8, len: usize) -> i32;
        pub fn kapi_blk_info(dev: u64, out: *mut KBlkInfo) -> i32;
        /// Free physical memory in bytes.
        pub fn kapi_free_bytes() -> u64;
    }
}
