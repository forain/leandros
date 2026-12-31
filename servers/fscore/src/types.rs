//! Plain data types of the fscore interface (fscommon.md sec. 3).
use alloc::string::String;
use alloc::vec::Vec;

/// Inode number within one superblock.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Ino(pub u64);
/// From here on a number may be a node's name inside the kernel only: what `stat` shows is `SuperOps::stat_ino`.
pub const INO_ALIAS: u64 = 0xff << 56;
/// Inode generation: a handle with a stale generation is ESTALE.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Gen(pub u32);
/// Superblock (mount instance) id.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct SbId(pub u32);

/// Globally unique object identity (handles, special-object tables).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjKey { pub sb: SbId, pub ino: Ino, pub gen: Gen }

/// Open file handle chosen by the filesystem.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct Fh(pub u64);

/// `OpenFlags` out of `FileOps::open`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct OpenFlags(pub u32);
impl OpenFlags {
    pub const DIRECT_IO: u32 = 1;
    pub const KEEP_CACHE: u32 = 2;
    pub const NONSEEKABLE: u32 = 4;
    /// A DIRECT_IO file whose mmap is allowed anyway (FUSE_DIRECT_IO_ALLOW_MMAP): the mapping uses the page cache.
    pub const DIO_MMAP: u32 = 8;
    /// A stream without a position (FOPEN_STREAM): its reads and writes may block and take no position lock.
    pub const STREAM: u32 = 16;
    pub const fn has(self, b: u32) -> bool { self.0 & b != 0 }
}

pub const S_IFMT: u32 = 0o170000;
pub const S_IFSOCK: u32 = 0o140000;
pub const S_IFLNK: u32 = 0o120000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFBLK: u32 = 0o060000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFCHR: u32 = 0o020000;
pub const S_IFIFO: u32 = 0o010000;

/// statx-shaped attributes. Times are nanoseconds since the epoch.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Attr {
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u64,
    pub size: u64,
    pub blocks: u64,
    pub blksize: u32,
    pub gen: u32,
    pub atime_ns: i64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub btime_ns: i64,
    pub attributes: u64,
}
/// `Attr::attributes` bit (internal, never reported): the filesystem vouches the inode has no access ACL, so the generic
/// layer can cache its view without a separate ACL load (f2fs: no xattr area at all).
pub const ATTR_NO_ACL: u64 = 1 << 62;
/// `Attr::attributes` bit (internal, never reported): the node has an open-time gate (`InodeOps::gate`), so a cached walk must
/// ask the filesystem before searching a gated directory, following a gated link or reading its target.
pub const ATTR_GATED: u64 = 1 << 61;
/// `Attr::attributes` bit (internal, never reported): the open gate alone decides write access, the owner/mode check is skipped
/// for write opens (the reported mode is still the Linux one; /proc/sys writers depend on the caller's namespaces).
pub const ATTR_GATE_WR: u64 = 1 << 60;
/// `Attr::attributes` bit (internal, never reported): the inode is immutable (chattr +i). The generic write, truncate and
/// fallocate paths refuse every modification through an already-open descriptor (Linux `IS_IMMUTABLE`).
pub const ATTR_IMMUTABLE: u64 = 1 << 59;
/// `Attr::attributes` bit (internal, never reported): the inode is append-only (chattr +a): writes only through an `O_APPEND`
/// description, no truncate, no punch/zero/collapse/insert.
pub const ATTR_APPEND: u64 = 1 << 58;
/// `Attr::attributes` bit (internal, never reported): the gate alone decides who searches and opens this directory, the owner/mode check
/// is skipped (`/proc/<pid>/fd`: a process may always look into its own).
pub const ATTR_GATE_ALL: u64 = 1 << 57;
/// What a descriptor-based modification asks of `Serve::kill_priv_g`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ModGate {
    /// No chattr check (set-id kill only).
    None,
    /// A write at `pos`: EPERM on immutable, and on append-only unless the write is an append or starts at EOF.
    Write { append: bool, pos: u64 },
    /// A change an append-only inode does not take either (truncate, punch, zero, collapse, insert).
    Resize,
    /// A change append-only allows (fallocate extension): immutable only.
    Extend,
}
/// Why a gate is asked: an `open` (with its flags), a path walk through a gated directory (`Search`), `readlink` of a gated
/// link (`Readlink`), or a walk following it (`Follow`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access { Open(u32), Search, Readlink, Follow }
const _: () = assert!(core::mem::size_of::<Attr>() == 88 && core::mem::align_of::<Attr>() == 8);
impl Attr {
    pub const fn kind(&self) -> u32 { self.mode & S_IFMT }
    pub const fn is_dir(&self) -> bool { self.mode & S_IFMT == S_IFDIR }
}

/// `SetAttr::mask` bits.
pub mod sa {
    pub const MODE: u32 = 1;
    pub const UID: u32 = 2;
    pub const GID: u32 = 4;
    pub const SIZE: u32 = 8;
    pub const ATIME: u32 = 16;
    pub const MTIME: u32 = 32;
    pub const CTIME: u32 = 64;
    /// atime/mtime = "now" (UTIME_NOW), filesystem takes the clock.
    pub const ATIME_NOW: u32 = 128;
    pub const MTIME_NOW: u32 = 256;
    /// Only if owner, group and mode are still those that the caller checked ([`SetAttr::if_same`]), else EAGAIN.
    pub const IF_SAME: u32 = 512;
    /// `xattr_change` of an access ACL, beside `IF_SAME`: set-gid goes in the same hold that sets the ACL and the permission
    /// bits ([`SetAttr::acl_drops`]). A filesystem that does not know it leaves the bit; `Serve` takes it afterwards then.
    pub const ACL_SGID: u32 = 1024;
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SetAttr {
    pub mask: u32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub atime_ns: i64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
}
const _: () = assert!(core::mem::size_of::<SetAttr>() == 48);
impl SetAttr {
    /// Make the change (not of the size or the ctime) only while the inode has the owner, group and mode of `a`, which the
    /// caller's rights were checked with. The filesystem compares ([`SetAttr::same`]) in the hold that makes the change.
    pub fn if_same(self, a: &Attr) -> SetAttr {
        SetAttr { mask: self.mask | sa::IF_SAME, size: a.uid as u64 | (a.gid as u64) << 32, ctime_ns: a.mode as i64, ..self }
    }
    /// The mode bits that an access ACL set with this `seen` takes from the inode, beside the permission bits it replaces.
    pub fn acl_drops(&self) -> u32 { if self.mask & sa::ACL_SGID != 0 { 0o2000 } else { 0 } }
    /// May the change be made to an inode that has this owner, group and mode now?
    pub fn same(&self, uid: u32, gid: u32, mode: u32) -> bool {
        self.mask & sa::IF_SAME == 0 || (self.size == uid as u64 | (gid as u64) << 32 && self.ctime_ns == mode as i64)
    }
}

/// Result of lookup/create/link. TTL `u64::MAX` = local filesystem (never expires).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub ino: Ino,
    pub gen: Gen,
    pub attr: Attr,
    pub entry_ttl_ns: u64,
    pub attr_ttl_ns: u64,
}
const _: () = assert!(core::mem::size_of::<Entry>() == 120);
pub const TTL_FOREVER: u64 = u64::MAX;

/// Result of [`InodeOps::lookup2`]: a positive entry, or a negative one with the filesystem's own
/// negative TTL in ns (`None` = the generic default of the filesystem class).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup { Pos(Entry), Neg(Option<u64>) }

/// What `InodeOps::create` makes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NewNode<'a> {
    Reg, Dir, Symlink(&'a [u8]), Chr(u64), Blk(u64), Fifo, Sock, Whiteout, Tmpfile,
}

/// `RenameFlags` bits (renameat2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct RenameFlags(pub u32);
impl RenameFlags {
    pub const NOREPLACE: u32 = 1;
    pub const EXCHANGE: u32 = 2;
    pub const WHITEOUT: u32 = 4;
    pub const fn has(self, b: u32) -> bool { self.0 & b != 0 }
}

/// xattr namespace (the fs sees the namespace, not the prefix).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum XattrNs { User, Trusted, Security, System }

/// How a byte range of a file is backed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoMapKind { Hole, Mapped { dev: u64, sector: u64 }, Unwritten, Inline, Shared }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoMap { pub off: u64, pub len: u64, pub kind: IoMapKind }

/// Purpose of an `iomap_begin` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoOp { Read, Write, Fault, Direct, Report }

/// `FsFeatures` bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct FsFeatures(pub u32);
impl FsFeatures {
    pub const RDONLY: u32 = 1 << 0;
    pub const XATTR: u32 = 1 << 1;
    pub const ACL: u32 = 1 << 2;
    pub const REFLINK: u32 = 1 << 3;
    pub const DIRECT: u32 = 1 << 4;
    pub const PUNCH: u32 = 1 << 5;
    pub const REMOTE: u32 = 1 << 6;
    pub const NO_CACHE: u32 = 1 << 7;
    pub const EXPORT: u32 = 1 << 8;
    pub const QUOTA: u32 = 1 << 9;
    pub const CASEFOLD: u32 = 1 << 10;
    pub const BIGINO: u32 = 1 << 11;
    /// The filesystem decides access itself (FUSE without `default_permissions`): fscore skips mode-bit checks.
    pub const NOPERM: u32 = 1 << 12;
    /// Regular-file data is read by the kernel's generic page-cache path (`fscore::filemap` over
    /// `AddressSpaceOps::read_run`, the shared page store, readahead); the filesystem need not implement
    /// `FileOps::read_user`. Read-through policy only (`WritePolicy::Through`): xfs.
    pub const PCREAD: u32 = 1 << 13;
    /// Regular-file reads go through the open handle (`FileOps::read_file` with the reader's `Cx`), not `read_user`: a
    /// decision taken at open (a gate token) reaches every read of that handle. Synth trees.
    pub const HANDLE_READ: u32 = 1 << 14;
    /// sync(2), syncfs(2) and the last write-back before a reboot are `SuperOps::sync_fs(true)` alone: the filesystem keeps track of its
    /// dirty pages itself (NFS), and they wait for it. A `REMOTE` one without this (FUSE) is only told to start, `sync_fs(false)`.
    pub const OWN_SYNC: u32 = 1 << 15;
    pub const fn has(self, b: u32) -> bool { self.0 & b != 0 }
}

/// How file data reaches stable storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WritePolicy { Through, Back, Memory }

#[derive(Clone, Copy, Debug)]
pub struct FsInfo {
    pub magic: u32,
    pub name: &'static str,
    pub features: FsFeatures,
    pub wpolicy: WritePolicy,
    pub blksize: u32,
    pub max_file: u64,
    pub time_gran_ns: u32,
    pub name_max: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatFs {
    pub magic: u32,
    pub bsize: u32,
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
    pub files: u64,
    pub ffree: u64,
    pub namelen: u32,
    pub frsize: u32,
    pub flags: u64,
}
const _: () = assert!(core::mem::size_of::<StatFs>() == 64);

/// Mount parameter kind (fs_context).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsParamKind { Flag, U64, Size, Mode, Uid, Gid, Str, Path, Fd, Enum(&'static [&'static str]) }
#[derive(Clone, Copy, Debug)]
pub struct FsParam { pub name: &'static str, pub kind: FsParamKind }

/// Filesystem-type flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct FsTypeFlags(pub u32);
impl FsTypeFlags {
    pub const REQUIRES_DEV: u32 = 1;
    pub const USERNS_MOUNT: u32 = 2;
    /// Module file systems: only read-only mounts, behind the block-layer write fence.
    pub const RDONLY_ONLY: u32 = 1 << 8;
    /// The source is a server's directory (`server:/path`), listed as given in /proc/mounts.
    pub const NET: u32 = 1 << 10;
    /// With `RDONLY_ONLY`: asked for read-write (`FsContext::rdonly` false) the type can do that too; it then owns the device's
    /// write fence. The kernel asks only where the administrator allowed it.
    pub const RW: u32 = 1 << 9;
    pub const fn has(self, b: u32) -> bool { self.0 & b != 0 }
}

/// Mount-time configuration: parsed params plus a log readable from the fsopen fd.
#[derive(Clone, Debug, Default)]
pub struct FsContext {
    pub fstype: String,
    pub source: Option<String>,
    pub params: Vec<(String, Option<String>)>,
    pub log: Vec<String>,
    pub rdonly: bool,
    /// Last explicit `ro`/`rw` parameter (None = unspecified; reconfigure then keeps the mode).
    pub ro_req: Option<bool>,
    /// Block-device registry index the kernel resolved `source` to (module file systems; None = no device).
    pub dev: Option<usize>,
}
impl FsContext {
    pub fn param(&self, name: &str) -> Option<&Option<String>> {
        self.params.iter().find(|(n, _)| n == name).map(|(_, v)| v)
    }
}

/// Supplementary groups a [`Cx`] carries (the kernel's `NGROUPS_MAX`).
pub const CX_NGROUPS: usize = 32;

/// Caller credentials. `caps` is a bitmask of effective capabilities.
///
/// Plain data (`repr(C)`, no heap): it can cross the module ABI by pointer and is built per request
/// without an allocation. Layout is checked below; the supplementary groups are the first
/// `ngroups` entries of `groups`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Cx {
    pub caps: u64,
    pub pid: u32,
    pub fsuid: u32,
    pub fsgid: u32,
    pub userns: u32,
    pub ngroups: u32,
    /// Reserved, zero except for the `CX_*` flags below.
    pub _rsvd: u32,
    pub groups: [u32; CX_NGROUPS],
}
impl Default for Cx {
    fn default() -> Cx { Cx { caps: 0, pid: 0, fsuid: 0, fsgid: 0, userns: 0, ngroups: 0, _rsvd: 0, groups: [0; CX_NGROUPS] } }
}
/// `Cx::_rsvd` flag: the call is the filesystem layer's own (the set-id kill of a write, Linux
/// `file_remove_privs` -> `notify_change` as the kernel): a `setattr` carrying it applies the mode without
/// the caller's chmod permission checks (the writer is not the owner, and need not be).
pub const CX_KILLPRIV: u32 = 1;
/// A `Cx::pid` from here on is no task but a stacking mount: it names the credential registered for that mount
/// (`vfs::ovl`). Scheduler pids stay below 4194304.
pub const CX_STACK_PID: u32 = 0x7000_0000;
const _: () = assert!(core::mem::size_of::<Cx>() == 160 && core::mem::align_of::<Cx>() == 8);
impl Cx {
    pub fn root() -> Cx { Cx { caps: u64::MAX, ..Cx::default() } }
    /// The supplementary groups.
    #[inline] pub fn groups(&self) -> &[u32] { &self.groups[..(self.ngroups as usize).min(CX_NGROUPS)] }
    /// Set the supplementary groups (extra entries beyond `CX_NGROUPS` are dropped).
    pub fn set_groups(&mut self, g: &[u32]) {
        let n = g.len().min(CX_NGROUPS);
        self.groups[..n].copy_from_slice(&g[..n]);
        self.ngroups = n as u32;
    }
    pub fn in_group(&self, gid: u32) -> bool { self.fsgid == gid || self.groups().contains(&gid) }
    /// Linux `mode_strip_sgid`: a new non-directory in a set-group-ID directory loses S_ISGID (with
    /// group execute set) unless the caller is in the directory's group or has CAP_FSETID.
    pub fn strip_sgid(&self, mode: u32, dir_mode: u32, dir_gid: u32) -> u32 {
        if mode & 0o2010 != 0o2010 || mode & S_IFMT == S_IFDIR || dir_mode & 0o2000 == 0 { return mode; }
        if self.in_group(dir_gid) || self.caps >> 4 & 1 != 0 { return mode; }
        mode & !0o2000
    }
}

/// `getdents` entry kind (DT_*).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirKind { Unknown = 0, Fifo = 1, Chr = 2, Dir = 4, Blk = 6, Reg = 8, Lnk = 10, Sock = 12 }
impl DirKind {
    pub fn from_mode(mode: u32) -> DirKind {
        match mode & S_IFMT {
            S_IFIFO => DirKind::Fifo, S_IFCHR => DirKind::Chr, S_IFDIR => DirKind::Dir,
            S_IFBLK => DirKind::Blk, S_IFREG => DirKind::Reg, S_IFLNK => DirKind::Lnk,
            S_IFSOCK => DirKind::Sock, _ => DirKind::Unknown,
        }
    }
}

/// Receives directory entries; `push` returns false when the caller's buffer is full
/// (the entry was NOT consumed and the cookie must resume at it).
pub trait DirSink {
    fn push(&mut self, name: &[u8], ino: Ino, kind: DirKind, next: u64, plus: Option<Entry>) -> bool;
    /// Upper bound on the entries the sink can still take (a hint: an fs that batches a snapshot before
    /// pushing stops there instead of reading entries the sink would refuse; musl's getdents buffer is 2 KiB).
    fn room(&self) -> usize { usize::MAX }
    /// A whole run of `linux_dirent64` records already encoded (cookies as `push` would have been given them), the last one's
    /// cookie being `last`: taken when it fits, so a cached listing is copied once instead of pushed entry by entry. Default: refused.
    fn blob(&mut self, _recs: &[u8], _last: u64) -> bool { false }
    /// Has the same open directory been listed from the start before? Then the listing it gets now may be worth holding ([`DirSink::keep`]).
    fn relist(&self) -> bool { false }
    /// What `blob` was given just now, to be given again without asking the file system while it holds ([`crate::synth::Held::holds`]).
    fn keep(&mut self, _held: crate::synth::Held) {}
}

/// One dirty page handed to `writepages`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct DirtyPage { pub pgoff: u64, pub frame_va: usize, pub len: u32 }
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<DirtyPage>() == 24);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AclCodec { LinuxXattr, F2fsCompact, SgiAcl }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QIds { pub uid: u32, pub gid: u32, pub prj: u32 }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QType { User, Group, Project }
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DQuot {
    pub bhard: u64, pub bsoft: u64, pub curspace: u64,
    pub ihard: u64, pub isoft: u64, pub curinodes: u64,
}
const _: () = assert!(core::mem::size_of::<QIds>() == 12 && core::mem::size_of::<DQuot>() == 48);

/// ioctl argument window: `data` is the fs-private in/out buffer.
#[derive(Debug, Default)]
pub struct IoctlArg {
    pub data: Vec<u8>,
    /// The caller's argument as given (a user pointer for pointer ioctls; the fs reads/writes it).
    pub user: u64,
    /// The calling pid (credentials, rlimits).
    pub pid: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct RemapFlags(pub u32);
impl RemapFlags {
    pub const CLONE: u32 = 1;
    pub const DEDUPE: u32 = 2;
}
