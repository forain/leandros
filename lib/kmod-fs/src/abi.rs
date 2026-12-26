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
/// ABI v6: the generic serve mount uses the direct open/stat/close fast path for this type (replaces a type-name test).
pub const KFSI_DIRECT: u32 = 8;
/// ABI v6: the generic flusher writes this mount's dirty pages back (`WritePolicy::Back`, non-REMOTE; see the `writeback` slot).
pub const KFSI_FLUSH_BACK: u32 = 16;
/// ABI v6: the module vouches for `ATTR_GATED` / `ATTR_GATE_WR` (opt-in): without it the bits are scrubbed from everything it returns.
pub const KFSI_GATE: u32 = 32;
/// ABI v7: the module wants its `page_mkwrite` slot called before a clean page of a shared mapping becomes writable (opt-in).
pub const KFSI_MKWRITE: u32 = 64;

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
/// Opaque fill token of `kapi_serve_fill_begin`: read BEFORE the request whose reply `kapi_serve_seed_fill(_v)` caches. The
/// module must not interpret the words (`sbid` names the mount generation, `seq`/`ep` are the kernel's guard counters).
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct KFillTok { pub size: u32, pub _pad: u32, pub sbid: u64, pub seq: u64, pub ep: u64, pub _rsvd: [u64; 2] }
/// One entry of a `kapi_serve_seed_fill_v` batch.
#[repr(C)] #[derive(Clone, Copy)]
pub struct KSeedEnt { pub size: u32, pub _pad: u32, pub name: *const u8, pub nlen: usize, pub ent: *const Entry }
/// `kapi_serve_inval_inode2` flag: the caller already dropped the filesystem's own cache; do not call its `invalidate` slot back.
pub const KINV_NOCB: u32 = 1;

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
/// Beside `KFST_RDONLY_ONLY`: the type can mount read-write as well. `get_tree` sees `KFsCtx::rdonly` 0 only for such a type, and
/// only when the kernel command line allows it; the module then owns the write fence (`kapi_blk_fence_own`).
pub const KFST_RW: u32 = 1 << 9;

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
    // ---- ABI v6: version word. A table whose `size` stops before this field reads as 1.0 ----
    /// `major << 16 | minor` the module was built against (`KFS_ABI`); the kernel refuses another major.
    pub abi: u32,
    pub _pad: u32,
}

/// Major version of the module ABI: bumped when the layout of an fscore `repr(C)` struct that crosses the ABI changes
/// (`Attr`, `SetAttr`, `Entry`, `StatFs`, `Cx`) or a slot's signature changes. Slots are add-only and their order is frozen
/// (`tests/abi_golden.rs` against `abi.golden`).
pub const KFS_ABI_MAJOR: u32 = 1;
/// Minor version = the number of `KFsOps` slots.
pub const KFS_ABI_MINOR: u32 = (core::mem::size_of::<KFsOps>() / 8 - 1) as u32;
/// The version word of this build.
pub const KFS_ABI: u32 = (KFS_ABI_MAJOR << 16) | KFS_ABI_MINOR;
/// The version a table declares (`abi` field beyond its `size`: 1.0).
pub fn kfs_abi_of(t: &KFsTypeOps) -> u32 {
    if (t.size as usize) >= core::mem::offset_of!(KFsTypeOps, abi) + 4 { t.abi } else { KFS_ABI_MAJOR << 16 }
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
            /// Signatures of the slots, in table order (the golden list `abi.golden` pins them).
            pub const SLOT_SIGS: &'static [&'static str] = &[$(stringify!(fn($($arg),*) $(-> $ret)?)),*];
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

    // ---- ABI v3: handle, poll, ioctl, direct I/O, TTL slots (lane fusekapi) ----
    /// (sb, dir, name, nlen, mode, open flags, cx, entry out, ret) -> 0 or -errno; `ret` is a `KCreateOpen`.
    create_open: fn(usize, u64, *const u8, usize, u32, u32, *const Cx, *mut Entry, *mut KCreateOpen) -> i32;
    /// (sb, ino, fh, events) -> ready events (>= 0) or -errno.
    poll: fn(usize, u64, u64, u32) -> i64;
    /// (sb, ino, fh, cmd, arg) -> result (>= 0) or -errno. See `KIoctlArg`.
    ioctl: fn(usize, u64, u64, u32, *mut KIoctlArg) -> i64;
    /// (sb, ino, fh, off, whence, size, cx, out) -> 0 or -errno.
    seek_data_hole: fn(usize, u64, u64, u64, u32, u64, *const Cx, *mut u64) -> i32;
    /// (sb, ino, fh, off, dst, len) -> bytes or -errno (kernel memory).
    read_direct: fn(usize, u64, u64, u64, *mut u8, usize) -> i64;
    /// (sb, ino, fh, off, src, len) -> bytes or -errno (kernel memory).
    write_direct: fn(usize, u64, u64, u64, *const u8, usize) -> i64;
    /// (sb, ino, pages, npages) -> 0 or -errno.
    writepages: fn(usize, u64, *const KDirtyPage, usize) -> i32;
    /// (sb, ino, attr out, ttl ns out) -> 0 or -errno.
    getattr_ttl: fn(usize, u64, *mut Attr, *mut u64) -> i32;
    /// (sb, dir, name, nlen, cx, entry out, neg out) -> 0 positive (entry set), 1 negative (`neg` set), -errno.
    lookup2: fn(usize, u64, *const u8, usize, *const Cx, *mut Entry, *mut KNegTtl) -> i32;
    /// The kernel's `Serve` of this superblock exists: the `kapi_serve_*` callbacks now take `sb`.
    serve_bound: fn(usize);

    // ---- ABI v4: calls through an open handle, copy_file_range, poll edge (lane fusegaps) ----
    /// (sb, ino, fh, sa, cx, attr out) -> 0 or -errno: `setattr` through open handle `fh` (ftruncate).
    setattr_fh: fn(usize, u64, u64, *const SetAttr, *const Cx, *mut Attr) -> i32;
    /// (sb, ino, fh, attr out, ttl ns out) -> 0 or -errno: `getattr_ttl` through open handle `fh` (fstat).
    getattr_fh: fn(usize, u64, u64, *mut Attr, *mut u64) -> i32;
    /// (sb, src ino, src fh, src off, dst ino, dst fh, dst off, len, cx) -> bytes or -errno.
    copy_file_range: fn(usize, u64, u64, u64, u64, u64, u64, u64, *const Cx) -> i64;
    /// (sb) -> the edge counter of the readiness `poll` reports.
    poll_seq: fn(usize) -> u64;

    // ---- ABI v5: mapping redirect (lane ovlmmap3) ----
    /// (sb, ino, fh, shared, out) -> 0 (`out` set), 1 (no target) or -errno: the real file a mapping of open file `fh` must map.
    map_target: fn(usize, u64, u64, u32, *mut KRealTarget) -> i32;
    // (lane fusemmap2, same ABI v5)
    /// (sb, ino, fh, off, dst, len, cx) -> bytes or -errno: `FileOps::read_fault` (a page fault fills the page cache even for DIRECT_IO).
    read_fault: fn(usize, u64, u64, u64, *mut u8, usize, *const Cx) -> i64;

    // ---- ABI v6: post-op attributes, handle fallocate, cache callbacks (lane fsabi6) ----
    /// (sb, dir, name, nlen, node, mode, cx, entry out, post out): `create` plus the parent's post-op attributes (`KPostAttrs`).
    create_x: fn(usize, u64, *const u8, usize, *const KNewNode, u32, *const Cx, *mut Entry, *mut KPostAttrs) -> i32;
    /// (sb, dir, name, nlen, mode, open flags, cx, entry out, ret, post out)
    create_open_x: fn(usize, u64, *const u8, usize, u32, u32, *const Cx, *mut Entry, *mut KCreateOpen, *mut KPostAttrs) -> i32;
    /// (sb, ino, dir, name, nlen, cx, entry out, post out)
    link_x: fn(usize, u64, u64, *const u8, usize, *const Cx, *mut Entry, *mut KPostAttrs) -> i32;
    /// (sb, dir, name, nlen, rmdir, cx, post out)
    unlink_x: fn(usize, u64, *const u8, usize, u32, *const Cx, *mut KPostAttrs) -> i32;
    /// (sb, old dir, old name, olen, new dir, new name, nlen, flags, cx, post out)
    rename_x: fn(usize, u64, *const u8, usize, u64, *const u8, usize, u32, *const Cx, *mut KPostAttrs) -> i32;
    /// (sb, ino, fh, mode, off, len, cx) -> 0 or -errno: `fallocate` through open handle `fh`.
    fallocate_fh: fn(usize, u64, u64, u32, u64, u64, *const Cx) -> i32;
    /// (sb, ino, off, len): drop the module's own cache of `ino`. May be entered from inside any `kapi_serve_*` call (rule U3).
    invalidate: fn(usize, u64, u64, u64);
    /// (sb, ino, attr out, ttl ns out, acl sink) -> 0 (attr only, no ACL), 2 (attr and the access ACL value pushed to the sink),
    /// 1 "not supported here" (the kernel asks `getattr_ttl` + `xattr_get`), -errno.
    getattr_acl: fn(usize, u64, *mut Attr, *mut u64, *const KSink) -> i32;
    /// (sb, ino, access kind `KACC_*`, open flags of `KACC_OPEN`, cx) -> 0 or -errno: the gate of a node whose `Attr` carries `ATTR_GATED`.
    gate: fn(usize, u64, u32, u32, *const Cx) -> i32;
    /// (sb, dropped out, kept out): `drop_block_caches` with the counts.
    drop_block_caches_counted: fn(usize, *mut u64, *mut u64);
    /// (sb, nr_pages, reason) -> pages written or -errno. Empty: the generic flusher calls `sync_fs(false)`.
    writeback: fn(usize, u64, u32) -> i64;
    // (lane fusemsync, after ABI v6)
    /// (sb, ino) -> (): `FileOps::flush_pages` (msync(MS_ASYNC) starts write-back; no error, no handle sample consumed).
    flush_pages: fn(usize, u64);
    // (lane xfsw3, after ABI v6 + fusemsync)
    /// (sb) -> 0 or -errno: `SuperOps::finish`, called at reboot, poweroff, kexec and remount read-only after every dirty page was
    /// written back: commit and leave the medium clean. May sleep. Empty: nothing to finish.
    finish: fn(usize) -> i32;
    /// (sb, ino, pgoff) -> 0 or -errno: `AddressSpaceOps::page_mkwrite` before a clean page of a shared mapping becomes writable.
    /// May sleep; an error is the store's SIGBUS. Called only when the module set `KFSI_MKWRITE`; no kernel lock held.
    page_mkwrite: fn(usize, u64, u64) -> i32;
    /// (sb): `SuperOps::umount_begin`, umount(2) with MNT_FORCE. Empty: nothing can hang.
    umount_begin: fn(usize);
    /// (sb, ino) -> st_ino: `SuperOps::stat_ino`, for numbers from `INO_ALIAS` on (memory only). Empty: the number itself.
    stat_ino: fn(usize, u64) -> u64;
    // (lane r2fs)
    /// (sb, ino, generation) -> 1 (pinned, `unpin_inode` is due), 0 (this filesystem does not pin) or -errno: `InodeOps::pin_inode`.
    pin_inode: fn(usize, u64, u32) -> i32;
    /// (sb, ino)
    unpin_inode: fn(usize, u64);
    /// (sb, ino, ns, name, nlen, value, vlen, flags, seen) -> 0 or -errno: `InodeOps::xattr_change`, an `xattr_set` or (`KXA_REMOVE`
    /// in the flags, no value) an `xattr_remove` made only while the inode is as in `seen`. Empty: the kernel compares just before.
    xattr_change: fn(usize, u64, u32, *const u8, usize, *const u8, usize, u32, *const SetAttr) -> i32;
    /// (sb, ino): `FileOps::map_direct`, before a private mapping of a DIRECT_IO file. Empty: nothing is cached.
    map_direct: fn(usize, u64);
    /// (sb, ino) -> sample, and (sb, ino, sample in/out) -> 0 or -errno: `FileOps::late_sample` and `late_error`, the write-back
    /// errors of a REMOTE file system by open file. Empty: `fsync` reports them all.
    late_sample: fn(usize, u64) -> u32;
    late_error: fn(usize, u64, *mut u32) -> i32;
    /// (sb, fh, pid out, fd out) -> 1, or 0 for none: `FileOps::backing_fd`, the descriptor in table `pid` that a stacking file
    /// system's open file stands for. Memory only. Empty: none.
    backing_fd: fn(usize, u64, *mut u32, *mut u64) -> i32;
    /// As `read_file` and `write_file`, of an open file with O_DIRECT: `FileOps::read_file_odirect` and `write_file_odirect`, past
    /// the file system's own page cache. Empty: `read_file`, `write_file`.
    read_file_odirect: fn(usize, u64, u64, u64, *mut u8, usize, *const Cx) -> i64;
    write_file_odirect: fn(usize, u64, u64, u64, *const u8, usize, *const Cx) -> i64;
}

/// `xattr_change` flag beside XATTR_CREATE and XATTR_REPLACE: remove the attribute.
pub const KXA_REMOVE: u32 = 1 << 31;

/// `gate` access kinds.
pub const KACC_OPEN: u32 = 0;
pub const KACC_SEARCH: u32 = 1;
pub const KACC_READLINK: u32 = 2;
pub const KACC_FOLLOW: u32 = 3;

/// `KPostAttrs::valid` bits.
pub const KPA_DIR: u32 = 1;
pub const KPA_DIR2: u32 = 2;
pub const KPA_VICTIM: u32 = 4;

/// Post-op attributes of a namespace mutation (`fscore::PostAttrs`). Size handshake: the kernel sets `size` to its own
/// layout and zeroes `valid`; the module writes only `min(size, its own size)` bytes and sets `valid` only for the parts
/// that fit.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct KPostAttrs { pub size: u32, pub valid: u32, pub victim_ino: u64, pub dir: Attr, pub dir2: Attr, pub victim: Attr }

/// Target of a mapping redirect (`map_target`, `KLayer.real`). `kind` `KRT_INO`: inode `ino` of superblock `sb` on `port`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KRealTarget { pub size: u32, pub kind: u32, pub port: u32, pub sb: u32, pub ino: u64 }
pub const KRT_INO: u32 = 1;

/// `create_open` answer: `has_open` says whether the filesystem opened the file as part of the create.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KCreateOpen { pub fh: u64, pub open_flags: u32, pub has_open: u32 }

/// `ioctl` argument: `data[..len]` is the caller's copy, the module may rewrite it and set `len <= cap`
/// (the kernel hands the reply buffer back to the caller). `user` is the caller's raw argument.
#[repr(C)]
pub struct KIoctlArg { pub data: *mut u8, pub len: usize, pub cap: usize, pub user: u64, pub pid: u32, pub _pad: u32 }

/// `fscore::DirtyPage` as plain data (`frame_va` is a kernel virtual address of the page).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct KDirtyPage { pub pgoff: u64, pub frame_va: usize, pub len: u32, pub _pad: u32 }
// Both sides hand a slice of pages on as it is: write-back must not need memory.
const _: () = {
    use core::mem::{offset_of, size_of};
    use fscore::DirtyPage as D;
    assert!(size_of::<KDirtyPage>() == size_of::<D>() && offset_of!(KDirtyPage, pgoff) == offset_of!(D, pgoff)
        && offset_of!(KDirtyPage, frame_va) == offset_of!(D, frame_va) && offset_of!(KDirtyPage, len) == offset_of!(D, len));
};

/// Negative `lookup2` answer: `has_ttl` 0 means no TTL given.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KNegTtl { pub ttl_ns: u64, pub has_ttl: u32, pub _pad: u32 }

// ── module -> kernel (kapi_*) ────────────────────────────────────────────────────────────────

pub type FsRegisterFn = unsafe extern "C" fn(kmod_abi::KmodId, *const KFsTypeOps, usize) -> i64;
pub type FsUnregisterFn = unsafe extern "C" fn(i64) -> i32;
pub type FsAbiFn = unsafe extern "C" fn() -> u32;
pub type BlkRawReadFn = unsafe extern "C" fn(u64, u64, *mut u8, usize) -> i32;
pub type BlkInfoFn = unsafe extern "C" fn(u64, *mut KBlkInfo) -> i32;
pub type BlkPathFn = unsafe extern "C" fn(u64, *mut u8, usize) -> isize;
pub type FreeBytesFn = unsafe extern "C" fn() -> u64;
pub type BlkFenceOwnFn = unsafe extern "C" fn(u64) -> i64;
pub type BlkFenceReleaseFn = unsafe extern "C" fn(i64) -> i32;
pub type BlkWriteFn = unsafe extern "C" fn(u64, u64, *const u8, usize, i64) -> i32;
pub type BlkWriteFlagsFn = unsafe extern "C" fn(u64, u64, *const u8, usize, u32, i64) -> i32;
pub type BlkWriteBatchFn = unsafe extern "C" fn(u64, *const KBlkReq, usize, i64, *mut usize) -> i32;
pub type BlkCapsFn = unsafe extern "C" fn(u64) -> u32;
pub type BlkDiscardInfoFn = unsafe extern "C" fn(u64, *mut KBlkDiscard) -> i32;
pub type BlkDiscardFn = unsafe extern "C" fn(u64, u64, u64, i64, Option<KBlkDiscardAsk>, usize) -> i32;
pub type BlkFlushFn = unsafe extern "C" fn(u64) -> i32;
pub type NofailNewFn = unsafe extern "C" fn(usize) -> usize;
pub type NofailFreeFn = unsafe extern "C" fn(usize);
pub type NofailRefillFn = unsafe extern "C" fn(usize) -> i32;
pub type NofailCoalesceFn = unsafe extern "C" fn(usize, u64) -> u64;
pub type NofailStateFn = unsafe extern "C" fn() -> u32;
pub type NofailEnterFn = unsafe extern "C" fn(usize, usize, usize) -> usize;
pub type ServeWriteCachedFn = unsafe extern "C" fn(usize, u64, *const Cx, u64, u64, *const u8, usize) -> i64;
pub type ServeResizeCachedFn = unsafe extern "C" fn(usize, u64, u64, u64) -> i32;

/// `kapi_nofail_state` bits: the running task is in a scope; it may enter one.
pub const KNF_IN: u32 = 1;
pub const KNF_CAN: u32 = 2;

/// `kapi_blk_info` answer for a registry index.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KBlkInfo { pub sector_size: u32, pub read_only: u32, pub removable: u32, pub _pad: u32, pub bytes: u64 }
const _: () = assert!(core::mem::size_of::<KBlkInfo>() == 24);

/// One write of `kapi_blk_write_batch`: whole blocks of 4096 bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KBlkReq { pub off: u64, pub buf: *const u8, pub len: usize }

/// `kapi_blk_write_flags`: the data is durable when it returns; every write completed before is durable before it starts.
pub const KBW_FUA: u32 = 1;
pub const KBW_PREFLUSH: u32 = 2;

/// `kapi_blk_caps` bits: the writes of a batch overlap in time; the device takes discards.
pub const KBC_QUEUES: u32 = 1;
pub const KBC_DISCARD: u32 = 2;

/// Discard units of a device, in bytes: the size of one, where the first whole one starts, the largest request.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KBlkDiscard { pub unit: u64, pub first: u64, pub max: u64 }

/// Asked with (ctx, byte offset, bytes) before every discard command, with no lock held: 0 refuses it.
pub type KBlkDiscardAsk = unsafe extern "C" fn(usize, u64, u64) -> i32;

pub mod sys_fs {
    use super::*;
    extern "C" {
        /// Register a file-system type (`ops` is copied; `tctx` comes back as `get_tree`'s first argument).
        /// Returns a handle (> 0) or -errno (-17 name taken, -22 bad table, -19 module not running).
        pub fn kapi_fs_register(owner: kmod_abi::KmodId, ops: *const KFsTypeOps, tctx: usize) -> i64;
        /// 0, or -16 (EBUSY) while a superblock, mount or lookup of the type is live, -2 unknown handle.
        pub fn kapi_fs_unregister(handle: i64) -> i32;
        /// The kernel's module file-system ABI version (`major << 16 | minor`); `kapi_fs_register` answers -71 for another major.
        pub fn kapi_fs_abi() -> u32;
        /// Read `len` bytes at byte offset `off` of block device `dev` (registry index). 0 or -EIO / -ENXIO.
        pub fn kapi_blk_raw_read(dev: u64, off: u64, buf: *mut u8, len: usize) -> i32;
        pub fn kapi_blk_info(dev: u64, out: *mut KBlkInfo) -> i32;
        /// The `/dev/...` name of block device `dev`, at most `cap` bytes of it. Its whole length, or -ENXIO.
        pub fn kapi_blk_path(dev: u64, out: *mut u8, cap: usize) -> isize;
        /// Free physical memory in bytes.
        pub fn kapi_free_bytes() -> u64;

        // ── writing (a type with `KFST_RW`) ──
        /// Raise the write fence of `dev` as its owner: only `kapi_blk_write` with the returned id (> 0, never reused) reaches the
        /// device. -EROFS: the device cannot be written. -ENXIO, -ENOMEM.
        pub fn kapi_blk_fence_own(dev: u64) -> i64;
        /// Lift the fence and return when the writes admitted before are complete. 0, or -2: no such fence (any more).
        pub fn kapi_blk_fence_release(id: i64) -> i32;
        /// Write `len` bytes at byte offset `off` (sector multiples) as the owner `id`. 0, -EROFS (stale id), -EIO, -EINVAL.
        pub fn kapi_blk_write(dev: u64, off: u64, buf: *const u8, len: usize, id: i64) -> i32;
        /// The same with `KBW_*`; -EINVAL for a bit it does not know.
        pub fn kapi_blk_write_flags(dev: u64, off: u64, buf: *const u8, len: usize, flags: u32, id: i64) -> i32;
        /// `n` writes that may overlap in time, in no order; two on the same blocks keep theirs. All have ended when it returns, and a
        /// flush after it covers them. On an error `*failed` (may be null) is the index of the first write that is not done; later
        /// ones may be. -EROFS, -EIO, -EINVAL (not whole blocks, off the device), -ENXIO.
        pub fn kapi_blk_write_batch(dev: u64, reqs: *const KBlkReq, n: usize, id: i64, failed: *mut usize) -> i32;
        /// `KBC_*` of the device; 0 also when there is none.
        pub fn kapi_blk_caps(dev: u64) -> u32;
        /// 0, or -EOPNOTSUPP: no discard.
        pub fn kapi_blk_discard_info(dev: u64, out: *mut KBlkDiscard) -> i32;
        /// Discard the whole units inside `len` bytes at `off` (sector multiples) as the owner `id`; none inside is 0. `ask` (may be
        /// null) gets `ctx` back. -EROFS, -EACCES (`ask` refused), -EIO, -EINVAL, -EOPNOTSUPP, -ENXIO. May stop early after a fatal signal (0).
        pub fn kapi_blk_discard(dev: u64, off: u64, len: u64, id: i64, ask: Option<KBlkDiscardAsk>, ctx: usize) -> i32;
        /// Commit the device's write cache: 0 or -EIO.
        pub fn kapi_blk_flush(dev: u64) -> i32;

        // ── allocations that do not fail (`mm::slab::nofail`) ──
        /// A pool of `blocks` blocks of 32 KiB; 0: no memory.
        pub fn kapi_nofail_new(blocks: usize) -> usize;
        /// No scope on the pool may be open.
        pub fn kapi_nofail_free(pool: usize);
        /// Bring the pool back to its size (may sleep, reclaim and kill: no lock held). 0 or -ENOMEM.
        pub fn kapi_nofail_refill(pool: usize) -> i32;
        /// Reclaim and sleep about `ms` milliseconds, no lock held. Time taken in ns.
        pub fn kapi_nofail_coalesce(pool: usize, ms: u64) -> u64;
        /// `KNF_*` of the running task.
        pub fn kapi_nofail_state() -> u32;
        /// Until `kapi_nofail_exit`, small allocations of this task are served from the pool and do not fail. Only when the state is
        /// `KNF_CAN` alone. 0: the pool holds less than `min` pages, `min_hi` of them in chunks of 8 KiB or more.
        pub fn kapi_nofail_enter(pool: usize, min: usize, min_hi: usize) -> usize;
        pub fn kapi_nofail_exit(token: usize);
    }
}

// ── kernel services for any file-system module (lane fusekapi) ───────────────────────────────

/// A dirty page taken for writeback (`fscore::filemap::WbPage` as plain data).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KWbPage { pub key: u64, pub pgoff: u64, pub phys: usize, pub seq: u32, pub mapped: u32 }

/// The kernel page cache as a table (`kapi_kstore_ops`): what `fscore::filemap::PageStore` needs.
/// Add-only, size-prefixed. Booleans are u32. `pin_run` returns n > 0 (hit of n frames), 0 (miss),
/// -1 (busy). Everything is callable from any context the in-kernel `KSTORE` is.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct KStoreOps {
    pub size: u32,
    pub _pad: u32,
    pub read_cache_enabled: extern "C" fn() -> u32,
    /// 1 and `*out` set when the file is tracked.
    pub file_size: extern "C" fn(u64, *mut u64) -> u32,
    pub set_size: extern "C" fn(u64, u64),
    pub pin_run: extern "C" fn(u64, u64, *mut usize, usize) -> i64,
    pub unpin: extern "C" fn(*const usize, usize),
    pub page_ptr: extern "C" fn(usize) -> *mut u8,
    pub ra_window: extern "C" fn(u64, u64, usize, usize) -> usize,
    pub ra_window_read: extern "C" fn(u64, u64, usize, usize) -> usize,
    pub make_room: extern "C" fn(usize, u32) -> u32,
    /// (key, pg, want, token out, n out) -> 1 when a fill was begun.
    pub begin_fill: extern "C" fn(u64, u64, usize, *mut u32, *mut usize) -> u32,
    /// (n, base out) -> pages got (0: none).
    pub alloc_run: extern "C" fn(usize, *mut usize) -> usize,
    pub free_run: extern "C" fn(usize, usize),
    /// (key, token, pg, frames, nframes, valid) -> pages published.
    pub end_fill: extern "C" fn(u64, u32, u64, *const usize, usize, usize) -> usize,
    pub abort_fill: extern "C" fn(u64, u32, u64, usize),
    pub truncate: extern "C" fn(u64, u64),
    pub extend: extern "C" fn(u64, u64, u64),
    pub note_size: extern "C" fn(u64, u64),
    pub update_cached: extern "C" fn(u64, u64, *const u8, usize),
    pub mark_dirty: extern "C" fn(u64, u64, usize) -> u32,
    /// (lo, hi, mapped, max, out, cap) -> count written (<= min(max, cap)).
    pub take_dirty: extern "C" fn(u64, u64, u32, usize, *mut KWbPage, usize) -> usize,
    pub still_dirty: extern "C" fn(u64, u64, usize) -> u32,
    pub mkclean: extern "C" fn(*const KWbPage, usize),
    pub writeback_done: extern "C" fn(*const KWbPage, u32),
    pub dirty_pages: extern "C" fn() -> usize,
    pub dirty_in: extern "C" fn(u64, u64) -> usize,
    pub invalidate_range: extern "C" fn(u64, u64, u64),
    pub invalidate_clean_range: extern "C" fn(u64, u64, u64),
    pub dirty_limit: extern "C" fn() -> usize,
    pub drop_file: extern "C" fn(u64),
    pub wait: extern "C" fn(),
    /// `sched::uaccess::copy_raw`: bytes NOT copied (user or kernel on either side).
    pub copy_raw: extern "C" fn(*mut u8, *const u8, usize) -> usize,
    pub flush: extern "C" fn(*mut u8, usize),
    pub critical: extern "C" fn(u32),
    /// 1: retry a refused fill (the OOM policy acted or memory is back), 0: give up with ENOMEM.
    pub oom_stall: extern "C" fn() -> u32,
    /// 1: the process of the current task is ending (a stalled writer gives up, a reader stops waiting for a page).
    pub fatal: extern "C" fn() -> u32,
    /// `PageStore::wb_epoch`: a write-back pass begins. (This and the next: check `size`, older kernels end above.)
    pub wb_epoch: extern "C" fn() -> u64,
    /// `PageStore::take_dirty_from`: (key, pgoff, end, hi, mapped, epoch, out, cap) -> count written.
    pub take_dirty_from: extern "C" fn(u64, u64, u64, u64, u32, u64, *mut KWbPage, usize) -> usize,
    /// `PageStore::shrink_seq` / `set_size_if` / `note_grown_if` (check `size`, older kernels end above).
    pub shrink_seq: extern "C" fn(u64) -> u32,
    pub set_size_if: extern "C" fn(u64, u64, u32) -> u32,
    pub note_grown_if: extern "C" fn(u64, u64, u32) -> u32,
    /// Mappings of the file (check `size`, older kernels end above).
    pub users: extern "C" fn(u64) -> u32,
    /// `sched::uaccess::copy_raw_nofault`: `copy_raw` that brings no page in, for a caller that holds pins. It may report up to
    /// 63 bytes too many as not copied (check `size`, older kernels end above).
    pub copy_raw_nofault: extern "C" fn(*mut u8, *const u8, usize) -> usize,
    /// `PageStore::dirty_run`: (key, pgoff, n, token of the fill) -> pages dirtied (check `size`, older kernels end above).
    pub dirty_run: extern "C" fn(u64, u64, usize, u32) -> usize,
    /// `PageStore::oom_hope` (check `size`, older kernels end above).
    pub oom_hope: extern "C" fn() -> usize,
    /// `PageStore::end_fill_dirty`, arguments as `end_fill` -> pages dirty from the first on (check `size`, older kernels end above).
    pub end_fill_dirty: extern "C" fn(u64, u32, u64, *const usize, usize, usize) -> usize,
    // What a file system needs that keeps its own data path (check `size` up to `housekeep`, older kernels end above).
    /// (key, pos, len, copy, ctx): put a write that is being applied into the cached pages it overlaps and doom their fills in
    /// flight. `copy(ctx, at, dst, n)` copies `n` bytes that start `at` bytes into the write; it must not sleep. Never fails.
    pub wt_update: extern "C" fn(u64, u64, usize, KWtCopy, usize),
    /// The file's ctime/mtime changed: the next read looks at atime again.
    pub note_ctime: extern "C" fn(u64),
    /// (key, now): atime is up to date.
    pub atime_checked: extern "C" fn(u64, u64),
    /// (key, now, period) -> 1: a read has to look at atime.
    pub atime_due: extern "C" fn(u64, u64, u64) -> u32,
    /// The last name of a file went while it was open or mapped.
    pub set_orphan: extern "C" fn(u64),
    pub is_orphan: extern "C" fn(u64) -> u32,
    /// (first key, last key, out, cap) -> how many of the orphans in the range were stored. The rest is for a later sweep.
    pub orphans: extern "C" fn(u64, u64, *mut u64, usize) -> usize,
    /// (key, from, out, cap) -> the physical addresses of the next cached pages from page `*from` on, which moves behind them;
    /// 0: no more. No reference is taken.
    pub frames_from: extern "C" fn(u64, *mut u64, *mut usize, usize) -> usize,
    /// Pages of a cache of the module that count as buffers (negative: given back).
    pub buffer_account: extern "C" fn(isize),
    /// Background work: evict when memory is short or the cache over its cap. Cheap when there is nothing to do.
    pub housekeep: extern "C" fn(),
    /// `mm::pagecache::drop_unused_range`: (key, first page, last page) -> cached pages that stay, because a mapping, a pin or
    /// unwritten data needs them (check `size`, older kernels end above).
    pub drop_unused_range: extern "C" fn(u64, u64, u64) -> usize,
}

/// (ctx, offset in the write, destination, bytes)
pub type KWtCopy = extern "C" fn(usize, usize, *mut u8, usize);

/// A cache that gives memory back (`kapi_shrinker_register`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct KShrinkOps {
    pub size: u32,
    /// `KSHRINK_*`: the `drop_caches` bits it serves.
    pub levels: u32,
    /// Place in the order: 0 dentries and inodes, 1 page cache, 2 file-system metadata, 3 block layer.
    pub order: u32,
    pub _pad: u32,
    /// (ctx) -> pages that could be given back.
    pub count: Option<extern "C" fn(usize) -> usize>,
    /// (ctx, how, result): may sleep; drops nothing dirty or pinned.
    pub scan: Option<extern "C" fn(usize, *const KShrinkCtl, *mut KShrinkStat)>,
}
pub const KSHRINK_PAGECACHE: u32 = 1;
pub const KSHRINK_SLAB: u32 = 2;
/// `want`: pages asked for; `pressure`: 1 for a shortage of memory, 0 for `drop_caches`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct KShrinkCtl { pub level: u32, pub pressure: u32, pub want: usize }
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct KShrinkStat { pub freed_pages: usize, pub objs: usize, pub kept: usize }

/// What `kapi_iolock_stat` tells, times in ns. The `win_*` counters start again with every call that asks for them.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct KIoLockStat {
    /// Thread that holds the lock (0: free) and since how long.
    pub owner: u32,
    /// Threads that wait, and the oldest of them.
    pub waiters: u32,
    pub oldest: u32,
    pub _pad: u32,
    pub held_ns: u64,
    pub oldest_ns: u64,
    pub waits: u64,
    pub wait_ns: u64,
    pub wait_max_ns: u64,
    pub hold_max_ns: u64,
    pub win_acquires: u64,
    pub win_waits: u64,
    pub win_wait_ns: u64,
    pub win_wait_max_ns: u64,
    pub win_hold_ns: u64,
    pub win_hold_max_ns: u64,
}
pub const KIOL_NOWAIT: u32 = 1;
pub const KIOL_BOUNDED: u32 = 2;

/// Character-device operations a module serves (`kapi_chrdev_register`). `open_id` is the kernel's
/// identity of one open file description. `open` runs once per `open_id`, `close` once when the last
/// descriptor of it is gone. The device is busy (rmmod EBUSY) while any `open_id` is open.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct KChrOps {
    pub size: u32,
    /// `CHR_KEYED_POLL`: the poll answer carries the open's poll key (`kapi_chrdev_wake` wakes it).
    pub flags: u32,
    /// (ctx, open_id, pid) -> 0 or -errno.
    pub open: Option<extern "C" fn(usize, u32, u32) -> i32>,
    /// (ctx, open_id, user buf, count) -> bytes or -errno (-EAGAIN = nothing yet).
    pub read: Option<extern "C" fn(usize, u32, *mut u8, usize) -> i64>,
    /// (ctx, open_id, user buf, count, pid) -> bytes or -errno.
    pub write: Option<extern "C" fn(usize, u32, *const u8, usize, u32) -> i64>,
    /// (ctx, open_id, seq out) -> POLL* mask. `seq` changes when the state may have (poll re-arm token).
    pub poll: Option<extern "C" fn(usize, u32, *mut u64) -> u32>,
    /// (ctx, open_id)
    pub close: Option<extern "C" fn(usize, u32)>,
    /// (ctx, open_id, cmd, arg, pid) -> result or -errno (-ENOTTY when None). `arg` is a user address.
    pub ioctl: Option<extern "C" fn(usize, u32, u32, usize, u32) -> i64>,
}
pub const CHR_KEYED_POLL: u32 = 1;

/// `kapi_fd_chrdev` answer: the module that serves the descriptor's device.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KChrFd { pub open_id: u32, pub _pad: u32, pub ctx: usize }

/// What a stacking file system (overlay) is handed per layer: the kernel exports a mounted file system (`ops`/`sb` are
/// the module-side-shim table over the kernel's `Arc<dyn Fs>`; `sb` 0 = the same file system as the layer whose `fs_id`
/// is equal) plus the layer's page-cache read and dentry-notify callbacks. `release(ctx)` runs once, when the layer drops.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct KLayer {
    pub size: u32,
    pub port: u32,
    pub ops: *const KFsOps,
    pub sb: usize,
    /// Identity of the underlying `Arc<dyn Fs>` (equal ids = the same file system object).
    pub fs_id: usize,
    pub root: u64,
    pub ctx: usize,
    /// (ctx, ino, off, dst, len) -> bytes or -errno.
    pub read: Option<extern "C" fn(usize, u64, u64, *mut u8, usize) -> i64>,
    /// (ctx, ino, name or null, nlen, has_name): `has_name` 1 = invalidate the entry, 0 = drop the inode.
    pub notify: Option<extern "C" fn(usize, u64, *const u8, usize, u32)>,
    pub release: Option<extern "C" fn(usize)>,
    // ---- ABI v5 (size handshake: the kernel writes only `min(size the module set, its own size)` bytes) ----
    /// (ctx, ino, fh, out) -> 0 (`out` set) or 1 (no redirect target for this layer file).
    pub real: Option<extern "C" fn(usize, u64, u64, *mut KRealTarget) -> i32>,
    // ---- appended (same size handshake) ----
    /// (ctx, f, arg): run `f(arg)` on this thread with the mounter's credential (`fscore::stack::RunAs`); None = not needed.
    pub run_as: Option<extern "C" fn(usize, extern "C" fn(usize), usize)>,
    /// `RunAs::always`.
    pub run_always: u32,
    /// `Layer::by_path`; 0 from a kernel that does not know the field.
    pub by_path: u32,
}

/// `kapi_ovl_stage_info`: the staged mount a module's `get_tree` builds its overlay from.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct KOvlStage {
    pub size: u32,
    pub nlayers: u32,
    pub has_upper: u32,
    pub has_work: u32,
    pub userxattr: u32,
    pub want_ro: u32,
    pub cx: Cx,
    /// Appended field (size handshake: a kernel or module with the shorter struct never reads/writes it, so it stays 0).
    /// Layout: bit 0 = redirect_dir=on (create), bit 1 = follow redirects, bit 3 = the field is valid. Bits 2 and 4..31 are
    /// reserved: a module ignores them; with bit 3 clear the whole field is ignored (default: follow, never create).
    pub redir: u32,
    /// Appended field after `redir` (same handshake: 0 from an older kernel, never read by an older module): `OVL_F_*`.
    pub flags: u64,
}
/// `KOvlStage::flags`: `volatile` (syncs are skipped, the workdir is marked).
pub const OVL_F_VOLATILE: u64 = 1;
/// `KOvlStage::flags`: `metacopy=on`.
pub const OVL_F_METACOPY: u64 = 2;
/// `KOvlStage::flags`: `read(2)` uses the layers' page cache (`ovl.layer_read=1`); an older module goes on with its own.
pub const OVL_F_LAYER_READ: u64 = 4;

pub type KstoreOpsFn = unsafe extern "C" fn() -> *const KStoreOps;
pub type UserPagesPinFn = unsafe extern "C" fn(usize, u32, *mut u64, usize) -> i32;
pub type UserPagesUnpinFn = unsafe extern "C" fn(*const u64, usize);
pub type ShrinkerRegisterFn = unsafe extern "C" fn(kmod_abi::KmodId, *const u8, usize, *const KShrinkOps, usize) -> i64;
pub type ShrinkerUnregisterFn = unsafe extern "C" fn(i64) -> i32;
pub type IolockNewFn = unsafe extern "C" fn(*const u8, usize, u32) -> usize;
pub type IolockFreeFn = unsafe extern "C" fn(usize);
pub type IolockLockFn = unsafe extern "C" fn(usize, u32) -> i64;
pub type IolockUnlockFn = unsafe extern "C" fn(usize, i64);
pub type IolockStatFn = unsafe extern "C" fn(usize, u32, *mut KIoLockStat);
pub type CopyRawFn = unsafe extern "C" fn(*mut u8, *const u8, usize) -> usize;
pub type PollWakeFn = unsafe extern "C" fn();
pub type PollPrepareFn = unsafe extern "C" fn(u64);
pub type HasSignalFn = unsafe extern "C" fn() -> u32;
pub type FsWaitFn = unsafe extern "C" fn(Option<extern "C" fn(usize) -> u32>, usize) -> u32;
pub type CredOfFn = unsafe extern "C" fn(u32, *mut xattr::Cred, usize) -> i32;
pub type ChrdevRegisterFn = unsafe extern "C" fn(kmod_abi::KmodId, u32, u32, *const u8, usize, *const KChrOps, usize) -> i64;
pub type ChrdevUnregisterFn = unsafe extern "C" fn(i64) -> i32;
pub type ChrdevHideFn = unsafe extern "C" fn(i64) -> i32;
pub type ChrdevWakeFn = unsafe extern "C" fn(u32);
pub type FdChrdevFn = unsafe extern "C" fn(i32, i64, *mut KChrFd) -> i32;

pub mod sys_fsk {
    use super::*;
    #[allow(improper_ctypes)] // `Cred` is repr(C); what is left is its id map's `(u32, u32, u32)`
    extern "C" {
        /// The kernel's page cache table. Never null; valid forever.
        pub fn kapi_kstore_ops() -> *const KStoreOps;

        // ── a file system with a data path of its own ──
        /// Pin `n` consecutive pages of the calling process from the page-aligned `ptr` on for device DMA; their physical addresses go
        /// to `out`. `write`: the device writes into them. 0, or -EFAULT with nothing pinned: go through a buffer.
        pub fn kapi_user_pages_pin(ptr: usize, write: u32, out: *mut u64, n: usize) -> i32;
        pub fn kapi_user_pages_unpin(pages: *const u64, n: usize);
        /// `ops` is copied. Handle (> 0), -EINVAL, -ENODEV. Unloading the module drops it too.
        pub fn kapi_shrinker_register(owner: kmod_abi::KmodId, name: *const u8, nlen: usize, ops: *const KShrinkOps, ctx: usize) -> i64;
        /// When it returns, `scan` may still be running; the unload waits for that. 0 or -ENOENT.
        pub fn kapi_shrinker_unregister(handle: i64) -> i32;
        /// A sleeping lock held across device I/O, with the wait and hold reports of `sched::iolock`. `spin`: a waiter spins for a
        /// moment while the owner runs. 0: no memory.
        pub fn kapi_iolock_new(name: *const u8, nlen: usize, spin: u32) -> usize;
        /// Nobody holds it or waits for it.
        pub fn kapi_iolock_free(h: usize);
        /// `how`: 0 waits; `KIOL_NOWAIT` never does; `KIOL_BOUNDED` gives up after a while where sleeping is not allowed. The token for
        /// `kapi_iolock_unlock` (>= 0), or -EAGAIN.
        pub fn kapi_iolock_lock(h: usize, how: u32) -> i64;
        pub fn kapi_iolock_unlock(h: usize, token: i64);
        /// Takes no lock. `window` 0 leaves the `win_*` counters alone and out.
        pub fn kapi_iolock_stat(h: usize, window: u32, out: *mut KIoLockStat);
        /// Copy between user and kernel memory (either side may fault): the bytes NOT copied.
        pub fn kapi_copy_raw(dst: *mut u8, src: *const u8, len: usize) -> usize;
        /// Wake every poller (`sched::wake_poll`).
        pub fn kapi_poll_wake();
        /// Wake the pollers whose interest names poll object (class, index) (`sched::wake_poll_tagged(poll_tag(..))`).
        pub fn kapi_poll_wake_class(class: u32, index: u32);
        /// `block_on_poll_*`: prepare (deadline in `kapi_monotonic_ns` units, 0 = none), then commit
        /// (sleep until woken or the deadline) or cancel. Only from a thread that may sleep.
        pub fn kapi_poll_prepare_until(deadline_ns: u64);
        pub fn kapi_poll_commit();
        pub fn kapi_poll_cancel();
        /// Bit 0: the current task has a deliverable signal; bit 1: one that ends its process.
        pub fn kapi_has_signal() -> u32;
        /// Sleep until `cond(ctx)` is not 0 (1) or a signal the thread will die of is pending (0): the wait of a module's sleeping
        /// lock. `cond` runs with interrupts off and must not sleep. The caller has entered `KStoreOps::critical`: a thread killed in
        /// this wait must come back out of it.
        pub fn kapi_fs_wait_killable(cond: Option<extern "C" fn(usize) -> u32>, ctx: usize) -> u32;
        /// Every `kapi_fs_wait_killable` looks at its condition again. Any context.
        pub fn kapi_fs_wait_wake();
        /// 1 when a signal the current thread will die of is pending (killed, or a default action that ends the process).
        pub fn kapi_fs_dying() -> u32;
        /// Credentials of `pid` (`vfs_server::cred_of`). `size` = `size_of::<xattr::Cred>()` of the
        /// caller's build; -22 on a mismatch.
        pub fn kapi_cred_of(pid: u32, out: *mut xattr::Cred, size: usize) -> i32;
        /// Serve a character device `/dev/<name>` (major, minor). Returns a handle (> 0) or -errno
        /// (-17 taken, -22 bad name/table, -19 module not running). `ctx` is passed to every op.
        pub fn kapi_chrdev_register(owner: kmod_abi::KmodId, major: u32, minor: u32, name: *const u8, nlen: usize, ops: *const KChrOps, ctx: usize) -> i64;
        /// 0, or -16 (EBUSY) while an open file description of the device is live, -2 unknown handle.
        pub fn kapi_chrdev_unregister(handle: i64) -> i32;
        /// Take the node out of /dev (device unplugged) but keep the device state until its open
        /// descriptions close: later opens fail with ENOENT, the module unregisters at the last close.
        pub fn kapi_chrdev_hide(handle: i64) -> i32;
        /// Wake the pollers of open `open_id` of a `CHR_KEYED_POLL` device.
        pub fn kapi_chrdev_wake(open_id: u32);
        /// Resolve descriptor `fd` of the calling task: -9 not an fd, -22 not a device of `handle`.
        pub fn kapi_fd_chrdev(fd: i32, handle: i64, out: *mut KChrFd) -> i32;
        /// Serve-side callbacks (`fscore::serve::Serve` of the mount whose superblock handle is `sb`).
        /// -19 when `sb` has no live mount (not mounted yet, or unmounted).
        pub fn kapi_serve_bump_ns_gen(sb: usize) -> i32;
        pub fn kapi_serve_inval_entry(sb: usize, parent: u64, name: *const u8, nlen: usize) -> i32;
        pub fn kapi_serve_inval_inode(sb: usize, ino: u64, off: u64, len: u64) -> i32;
        pub fn kapi_serve_drop_inode(sb: usize, ino: u64) -> i32;
        /// `kapi_serve_inval_inode` with `flags` (`KINV_NOCB`: do not enter the module's `invalidate` slot).
        pub fn kapi_serve_inval_inode2(sb: usize, ino: u64, off: u64, len: u64, flags: u32) -> i32;
        /// Fill token (`KFillTok`, `size` set by the caller) for a read-only reply that `kapi_serve_seed_fill(_v)` will cache.
        /// -19 when the mount is gone or not attached yet, -22 bad size.
        pub fn kapi_serve_fill_begin(sb: usize, tok: *mut KFillTok) -> i32;
        /// Cache a read-only reply's entry as a fill: 0 cached or dropped by the guards, 1 token refused (another mount
        /// generation), -19 mount gone, -22 bad arguments. Never replaces a live entry; dropped if any invalidation ran since the token.
        pub fn kapi_serve_seed_fill(sb: usize, dir: u64, name: *const u8, nlen: usize, ent: *const Entry, tok: *const KFillTok) -> i32;
        /// `kapi_serve_seed_fill` for `n` entries of one directory with one mount lookup; same return codes.
        pub fn kapi_serve_seed_fill_v(sb: usize, dir: u64, ents: *const KSeedEnt, n: usize, tok: *const KFillTok) -> i32;
        /// An entry without a fill token: checked, never cached (nothing says when the filesystem was asked). 0, -19 mount gone, -22 no entry.
        pub fn kapi_serve_seed(sb: usize, dir: u64, name: *const u8, nlen: usize, ent: *const Entry) -> i32;
        /// (sb, ino, seed or null, attr out, gen out) -> 0 or -errno. With a seed the answer is the seed's and nothing is cached.
        pub fn kapi_serve_iview(sb: usize, ino: u64, seed: *const Entry, attr: *mut Attr, gen: *mut u32) -> i32;
        /// (sb, ino, attr out) -> 0, -61 when no valid cached attributes (never asks the filesystem).
        pub fn kapi_serve_iview_peek(sb: usize, ino: u64, attr: *mut Attr) -> i32;
        /// The mount's superblock id (page cache key space): >= 0, or -19.
        pub fn kapi_serve_sbid(sb: usize) -> i64;
        /// The first directory from number `from` on that a layer of a stacking mount (overlay) on this one is rooted at; 0: none.
        /// Below a stacking mount drop_caches forgets no inode number, and those of the layer roots are never forgotten.
        pub fn kapi_serve_layer_root(sb: usize, from: u64) -> u64;
        /// Only callers with exactly these effective ids reach the mount.
        pub fn kapi_serve_set_owner(sb: usize, uid: u32, gid: u32) -> i32;
        /// Drop the page-cache pages `[off, off+len)` of inode `ino` of the mount `sb` (an overlay's own cache).
        pub fn kapi_serve_pc_inval(sb: usize, ino: u64, off: u64, len: u64) -> i32;
        /// Staged overlay mount `token` (the `ovl.stage=` parameter): its shape, 0 or -2.
        pub fn kapi_ovl_stage_info(token: u64, out: *mut KOvlStage) -> i32;
        /// Take layer `idx` (`idx` >= nlayers: the workdir layer) out of the staged mount, once: 0 or -errno.
        pub fn kapi_ovl_stage_layer(token: u64, idx: u32, out: *mut KLayer) -> i32;
        /// (sb, ino, fh, src, len, cx, written out, offset out) -> 0 or -errno.
        pub fn kapi_serve_append_write(sb: usize, ino: u64, fh: u64, src: *const u8, len: usize, cx: *const Cx, n: *mut usize, off: *mut u64) -> i32;
        /// `Serve::write_cached` for a `Back` file system that serialises its writers: (sb, ino, cx, old size, pos, src, len) -> bytes
        /// put into the page cache, or -errno.
        pub fn kapi_serve_write_cached(sb: usize, ino: u64, cx: *const Cx, old: u64, pos: u64, src: *const u8, len: usize) -> i64;
        /// The file system changed the size of `ino` from `old` to `new`: bring the cached pages in line.
        pub fn kapi_serve_resize_cached(sb: usize, ino: u64, old: u64, new: u64) -> i32;
        /// (sb, ino, cred, cx, now_ns) -> 0 or -errno.
        pub fn kapi_serve_kill_priv_at(sb: usize, ino: u64, cred: *const xattr::Cred, cx: *const Cx, now_ns: u64) -> i32;
        /// (sb, ino, cred, cx, now_ns, append, pos) -> 0 or -errno: `kill_priv_at` plus the chattr +i/+a gate of a write
        /// (every module's write path must use this one).
        pub fn kapi_serve_kill_priv_at_w(sb: usize, ino: u64, cred: *const xattr::Cred, cx: *const Cx, now_ns: u64, append: u32, pos: u64) -> i32;
    }
}
