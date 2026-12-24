//! Mount API core (fscommon.md sec. 4, lane 8): the `FsType` registry, the per-filesystem
//! parameter tables and the `FsContext` configuration step shared by `fsopen`/`fsconfig`/
//! `fspick`, by `mount(2)` (monolithic option string) and by fstab.
//!
//! Errors follow Linux `fs_context`: an unknown or malformed parameter returns EINVAL and
//! appends a line to the context log. A log line is `"e <fs>: <message>"` (error),
//! `"w ..."` (warning) or `"i ..."` (info), each newline terminated, exactly what a read
//! of the fs_context fd returns.
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

use crate::errno::*;
use crate::traits::{Fs, FsType};
use crate::types::*;

use FsParamKind::*;
const fn p(name: &'static str, kind: FsParamKind) -> FsParam { FsParam { name, kind } }

/// Parameters every filesystem accepts (Linux `vfs_parse_sb_flag`). `source` is separate.
pub const COMMON: &[FsParam] = &[
    p("ro", Flag), p("rw", Flag), p("sync", Flag), p("dirsync", Flag), p("silent", Flag),
    p("lazytime", Flag), p("mand", Flag), p("nomand", Flag), p("nolazytime", Flag),
    p("context", Str), p("fscontext", Str), p("defcontext", Str), p("rootcontext", Str), p("seclabel", Flag),
];

pub const TMPFS: &[FsParam] = &[
    p("size", Size), p("nr_blocks", Size), p("nr_inodes", Size), p("mode", Mode),
    p("uid", Uid), p("gid", Gid), p("huge", Enum(&["never", "always", "within_size", "advise"])),
    p("mpol", Str), p("inode32", Flag), p("inode64", Flag), p("noswap", Flag),
];
pub const PROC: &[FsParam] = &[p("hidepid", Str), p("gid", Gid), p("subset", Str)];
pub const SYSFS: &[FsParam] = &[];
pub const MQUEUE: &[FsParam] = &[];
pub const DEVPTS: &[FsParam] = &[
    p("newinstance", Flag), p("ptmxmode", Mode), p("mode", Mode), p("uid", Uid), p("gid", Gid), p("max", U64),
];
pub const CGROUP2: &[FsParam] = &[
    p("nsdelegate", Flag), p("favordynmods", Flag), p("nofavordynmods", Flag), p("memory_localevents", Flag),
    p("memory_recursiveprot", Flag), p("memory_hugetlb_accounting", Flag), p("pids_localevents", Flag),
];
pub const F2FS: &[FsParam] = &[
    p("background_gc", Enum(&["on", "off", "sync"])), p("gc_merge", Flag), p("nogc_merge", Flag),
    p("disable_roll_forward", Flag), p("norecovery", Flag), p("discard", Flag), p("nodiscard", Flag),
    p("heap", Flag), p("noheap", Flag), p("user_xattr", Flag), p("nouser_xattr", Flag), p("acl", Flag),
    p("noacl", Flag), p("active_logs", U64), p("disable_ext_identify", Flag), p("inline_xattr", Flag),
    p("noinline_xattr", Flag), p("inline_data", Flag), p("noinline_data", Flag), p("inline_dentry", Flag),
    p("noinline_dentry", Flag), p("flush_merge", Flag), p("noflush_merge", Flag), p("barrier", Flag),
    p("nobarrier", Flag), p("fastboot", Flag), p("extent_cache", Flag), p("noextent_cache", Flag),
    p("data_flush", Flag), p("mode", Enum(&["adaptive", "lfs", "fragment:segment", "fragment:block"])),
    p("io_bits", U64), p("usrquota", Flag), p("grpquota", Flag), p("prjquota", Flag), p("quota", Flag),
    p("noquota", Flag), p("alloc_mode", Enum(&["default", "reuse"])),
    p("fsync_mode", Enum(&["posix", "strict", "nobarrier"])), p("checkpoint", Str),
    p("checkpoint_merge", Flag), p("nocheckpoint_merge", Flag), p("lxcp", Flag), p("nolxcp", Flag), p("ssafix", Flag), p("nossafix", Flag), p("atgc", Flag), p("memory", Enum(&["normal", "low"])),
];
pub const XFS: &[FsParam] = &[
    p("allocsize", Size), p("attr2", Flag), p("noattr2", Flag), p("barrier", Flag), p("nobarrier", Flag),
    p("inode32", Flag), p("inode64", Flag), p("logbufs", U64), p("logbsize", Size), p("logdev", Str),
    p("rtdev", Str), p("noalign", Flag), p("norecovery", Flag), p("nouuid", Flag), p("sunit", U64),
    p("swidth", U64), p("uquota", Flag), p("usrquota", Flag), p("gquota", Flag), p("grpquota", Flag),
    p("pquota", Flag), p("prjquota", Flag), p("uqnoenforce", Flag), p("gqnoenforce", Flag),
    p("pqnoenforce", Flag), p("noquota", Flag), p("quota", Flag), p("discard", Flag), p("nodiscard", Flag),
    p("wsync", Flag), p("ikeep", Flag), p("noikeep", Flag), p("largeio", Flag), p("nolargeio", Flag),
    p("grpid", Flag), p("nogrpid", Flag), p("bsdgroups", Flag), p("sysvgroups", Flag),
    p("dax", Enum(&["always", "never", "inode"])), p("filestreams", Flag), p("ro", Flag),
];
/// vfat (lane fatread): the Linux options of fs/fat; every one is parsed again by the server (EINVAL for what it does not know).
pub const VFAT: &[FsParam] = &[
    p("uid", Uid), p("gid", Gid), p("umask", Mode), p("dmask", Mode), p("fmask", Mode), p("allow_utime", Mode),
    p("check", Str), p("codepage", U64), p("conv", Str), p("debug", Flag), p("discard", Flag), p("dos1xfloppy", Flag),
    p("errors", Enum(&["continue", "panic", "remount-ro"])), p("fat", U64), p("iocharset", Str), p("nfs", Str),
    p("tz", Str), p("time_offset", Str), p("quiet", Flag), p("rodir", Flag), p("showexec", Flag), p("sys_immutable", Flag),
    p("flush", Flag), p("usefree", Flag), p("dots", Flag), p("nodots", Flag), p("dotsOK", Str), p("shortname", Enum(&["lower", "win95", "winnt", "mixed"])),
    p("utf8", Str), p("uni_xlate", Flag), p("nonumtail", Str), p("sys_tz", Flag),
];
/// exfat (lane fatread).
pub const EXFAT: &[FsParam] = &[
    p("uid", Uid), p("gid", Gid), p("umask", Mode), p("dmask", Mode), p("fmask", Mode), p("allow_utime", Mode),
    p("iocharset", Str), p("errors", Enum(&["continue", "panic", "remount-ro"])), p("discard", Flag),
    p("keep_last_dots", Flag), p("sys_tz", Flag), p("time_offset", Str),
];
/// ext2, ext3 and ext4: the Linux options of fs/ext4; the server parses every one again (EINVAL for what it does not know).
pub const EXT4: &[FsParam] = &[
    p("noload", Flag), p("norecovery", Flag), p("acl", Flag), p("noacl", Flag), p("user_xattr", Flag), p("nouser_xattr", Flag),
    p("minixdf", Flag), p("bsddf", Flag), p("errors", Enum(&["continue", "panic", "remount-ro"])),
    p("data", Enum(&["journal", "ordered", "writeback"])), p("data_err", Enum(&["abort", "ignore"])), p("commit", U64),
    p("barrier", Str), p("nobarrier", Flag), p("journal_checksum", Flag), p("nojournal_checksum", Flag),
    p("journal_async_commit", Flag), p("journal_ioprio", U64), p("delalloc", Flag), p("nodelalloc", Flag), p("discard", Flag),
    p("nodiscard", Flag), p("auto_da_alloc", Str), p("noauto_da_alloc", Flag), p("dioread_lock", Flag), p("dioread_nolock", Flag),
    p("init_itable", Str), p("noinit_itable", Flag), p("block_validity", Flag), p("noblock_validity", Flag), p("stripe", U64),
    p("inode_readahead_blks", U64), p("max_batch_time", U64), p("min_batch_time", U64), p("max_dir_size_kb", U64),
    p("grpid", Flag), p("nogrpid", Flag), p("bsdgroups", Flag), p("sysvgroups", Flag), p("resuid", Uid), p("resgid", Gid),
    p("quota", Flag), p("noquota", Flag), p("usrquota", Flag), p("grpquota", Flag), p("prjquota", Flag), p("lazytime", Flag),
    p("nolazytime", Flag), p("debug", Flag), p("i_version", Flag), p("orlov", Flag), p("oldalloc", Flag),
];
/// nfs and nfs4: what mount.nfs passes and what fstab lines contain. `Opts::parse` of servers/nfs decides what each means.
#[cfg(feature = "nfs")]
pub const NFS: &[FsParam] = &[
    p("nosuid", Flag), p("suid", Flag), p("noexec", Flag), p("exec", Flag), p("nodev", Flag), p("dev", Flag),
    p("noatime", Flag), p("atime", Flag), p("relatime", Flag), p("strictatime", Flag), p("nodiratime", Flag),
    p("diratime", Flag), p("nofail", Flag), p("defaults", Flag), p("async", Flag), p("auto", Flag), p("noauto", Flag),
    p("user", Flag), p("nouser", Flag), p("users", Flag), p("owner", Flag), p("group", Flag), p("_netdev", Flag),
    p("lock", Flag), p("nolock", Flag), p("intr", Flag), p("nointr", Flag), p("bg", Flag), p("fg", Flag),
    p("acl", Flag), p("noacl", Flag), p("rdirplus", Flag), p("nordirplus", Flag), p("sharecache", Flag),
    p("nosharecache", Flag), p("cto", Flag), p("nocto", Flag), p("sloppy", Flag), p("nofsc", Flag), p("tcp", Flag),
    p("udp", Flag), p("rdma", Flag), p("trunkdiscovery", Flag), p("notrunkdiscovery", Flag), p("v2", Flag),
    p("v3", Flag), p("v4", Flag), p("v4.0", Flag), p("v4.1", Flag), p("v4.2", Flag), p("hard", Flag), p("soft", Flag),
    p("softerr", Flag), p("ac", Flag), p("noac", Flag), p("resvport", Flag), p("noresvport", Flag), p("addr", Str),
    p("clientaddr", Str), p("mounthost", Str), p("mountaddr", Str), p("mountport", Str), p("mountproto", Str),
    p("mountvers", Str), p("local_lock", Str), p("retry", Str), p("namlen", Str), p("bsize", Str), p("nconnect", Str),
    p("max_connect", Str), p("nfsprog", Str), p("xprtsec", Str), p("vers", Str), p("nfsvers", Str), p("proto", Str),
    p("sec", Str), p("lookupcache", Str), p("minorversion", U64), p("port", U64), p("rsize", U64), p("wsize", U64),
    p("timeo", U64), p("retrans", U64), p("acregmin", U64), p("acregmax", U64), p("acdirmin", U64),
    p("acdirmax", U64), p("actimeo", U64),
];
pub const FUSE: &[FsParam] = &[
    p("fd", U64), p("rootmode", Mode), p("user_id", Uid), p("group_id", Gid), p("default_permissions", Flag),
    p("allow_other", Flag), p("max_read", U64), p("blksize", U64),
];
pub const OVERLAY: &[FsParam] = &[
    p("lowerdir", Path), p("upperdir", Path), p("workdir", Path), p("default_permissions", Flag),
    p("redirect_dir", Str), p("index", Str), p("nfs_export", Str), p("xino", Str), p("metacopy", Str),
    p("volatile", Flag), p("userxattr", Flag), p("override_creds", Str),
];

/// A filesystem type known to the mount API. The kernel serves most types through legacy
/// servers, so `get_tree` is not used for them: the mount itself still runs through the
/// shared mount path (see docs/design/fscore-mount.md); the table, flags and checks here
/// are the registry's.
pub struct TypeEntry {
    pub name: &'static str,
    pub flags: u32,
    pub params: &'static [FsParam],
}

pub const BUILTIN: &[TypeEntry] = &[
    TypeEntry { name: "tmpfs", flags: FsTypeFlags::USERNS_MOUNT, params: TMPFS },
    TypeEntry { name: "proc", flags: FsTypeFlags::USERNS_MOUNT, params: PROC },
    TypeEntry { name: "sysfs", flags: FsTypeFlags::USERNS_MOUNT, params: SYSFS },
    TypeEntry { name: "devpts", flags: FsTypeFlags::USERNS_MOUNT, params: DEVPTS },
    TypeEntry { name: "mqueue", flags: FsTypeFlags::USERNS_MOUNT, params: MQUEUE },
    TypeEntry { name: "cgroup2", flags: FsTypeFlags::USERNS_MOUNT, params: CGROUP2 },
    TypeEntry { name: "devtmpfs", flags: 0, params: &[] },
    TypeEntry { name: "overlay", flags: FsTypeFlags::USERNS_MOUNT, params: OVERLAY },
    TypeEntry { name: "f2fs", flags: FsTypeFlags::REQUIRES_DEV, params: F2FS },
    TypeEntry { name: "xfs", flags: FsTypeFlags::REQUIRES_DEV, params: XFS },
    TypeEntry { name: "vfat", flags: FsTypeFlags::REQUIRES_DEV, params: VFAT },
    TypeEntry { name: "exfat", flags: FsTypeFlags::REQUIRES_DEV, params: EXFAT },
    TypeEntry { name: "ext4", flags: FsTypeFlags::REQUIRES_DEV, params: EXT4 },
    TypeEntry { name: "ext3", flags: FsTypeFlags::REQUIRES_DEV, params: EXT4 },
    TypeEntry { name: "ext2", flags: FsTypeFlags::REQUIRES_DEV, params: EXT4 },
    #[cfg(feature = "nfs")]
    TypeEntry { name: "nfs", flags: FsTypeFlags::NET, params: NFS },
    #[cfg(feature = "nfs")]
    TypeEntry { name: "nfs4", flags: FsTypeFlags::NET, params: NFS },
    TypeEntry { name: "fuse", flags: FsTypeFlags::USERNS_MOUNT, params: FUSE },
    TypeEntry { name: "fuseblk", flags: FsTypeFlags::USERNS_MOUNT | FsTypeFlags::REQUIRES_DEV, params: FUSE },
];

/// Builtin type lookup (`fuse.<subtype>` is the `fuse` type).
pub fn builtin(name: &str) -> Option<&'static TypeEntry> {
    let base = match name.split_once('.') { Some((b @ ("fuse" | "fuseblk"), _)) => b, _ => name };
    BUILTIN.iter().find(|t| t.name == base)
}

/// Types whose table is complete enough that mount(2) rejects unknown options like Linux
/// does (the others take their legacy parser's word for it).
pub fn strict_in_mount(name: &str) -> bool { matches!(name, "tmpfs" | "proc" | "sysfs" | "devpts" | "mqueue" | "cgroup2") }

/// `FsType` over a builtin table (mounting is done by the legacy path).
struct Legacy(&'static TypeEntry);
impl FsType for Legacy {
    fn name(&self) -> &'static str { self.0.name }
    fn flags(&self) -> FsTypeFlags { FsTypeFlags(self.0.flags) }
    fn params(&self) -> &'static [FsParam] { self.0.params }
    fn get_tree(&self, _ctx: &FsContext) -> R<Arc<dyn Fs>> { Err(ENODEV) }
}

/// The registry of mountable filesystem types.
pub struct TypeRegistry { types: Mutex<Vec<Arc<dyn FsType>>> }
impl TypeRegistry {
    pub const fn new() -> TypeRegistry { TypeRegistry { types: Mutex::new(Vec::new()) } }
    /// A registry holding the builtin tables.
    pub fn with_builtins() -> TypeRegistry {
        let r = TypeRegistry::new();
        for t in BUILTIN { r.register(Arc::new(Legacy(t))).ok(); }
        r
    }
    /// EEXIST if the name is taken.
    pub fn register(&self, t: Arc<dyn FsType>) -> R<()> {
        let mut v = self.types.lock();
        if v.iter().any(|e| e.name() == t.name()) { return Err(EEXIST); }
        v.push(t);
        Ok(())
    }
    pub fn unregister(&self, name: &str) { self.types.lock().retain(|e| e.name() != name); }
    pub fn get(&self, name: &str) -> Option<Arc<dyn FsType>> {
        let base = match name.split_once('.') { Some((b @ ("fuse" | "fuseblk"), _)) => b, _ => name };
        self.types.lock().iter().find(|e| e.name() == base).cloned()
    }
    pub fn names(&self) -> Vec<&'static str> { self.types.lock().iter().map(|e| e.name()).collect() }
}

fn parse_u64(s: &str) -> Option<u64> {
    if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) { return u64::from_str_radix(h, 16).ok(); }
    if s.len() > 1 && s.starts_with('0') { return u64::from_str_radix(&s[1..], 8).ok(); }
    s.parse().ok()
}
fn parse_size(s: &str) -> Option<u64> {
    let (d, m) = match s.as_bytes().last()? {
        b'k' | b'K' => (&s[..s.len() - 1], 1u64 << 10), b'm' | b'M' => (&s[..s.len() - 1], 1 << 20),
        b'g' | b'G' => (&s[..s.len() - 1], 1 << 30), b'%' => (&s[..s.len() - 1], 1),
        _ => (s, 1),
    };
    parse_u64(d)?.checked_mul(m)
}

/// Messages kept per context, and the length cap of one.
pub const LOG_MAX: usize = 8;
pub const LOG_MSG_MAX: usize = 256;

impl FsContext {
    pub fn new(fstype: &str) -> FsContext { FsContext { fstype: fstype.to_string(), ..FsContext::default() } }

    /// The log is a ring of `LOG_MAX` messages (oldest dropped), each at most `LOG_MSG_MAX` bytes.
    fn logline(&mut self, c: char, msg: &str) {
        let mut end = msg.len().min(LOG_MSG_MAX);
        while !msg.is_char_boundary(end) { end -= 1; }
        if self.log.len() >= LOG_MAX { self.log.remove(0); }
        self.log.push(alloc::format!("{} {}: {}\n", c, self.fstype, &msg[..end]));
    }
    pub fn log_error(&mut self, msg: &str) { self.logline('e', msg) }
    pub fn log_warn(&mut self, msg: &str) { self.logline('w', msg) }
    pub fn log_info(&mut self, msg: &str) { self.logline('i', msg) }

    /// Pending log text (what reads of the fd return), not consumed.
    pub fn log_text(&self) -> Vec<u8> { self.log.concat().into_bytes() }
    /// Drain up to `max` bytes from the log (Linux: one message per read, consumed).
    pub fn log_read(&mut self, max: usize) -> Option<Vec<u8>> {
        if self.log.is_empty() { return None; }
        if self.log[0].len() > max { return Some(Vec::new()); }
        Some(self.log.remove(0).into_bytes())
    }

    fn find(&self, table: &'static [FsParam], key: &str) -> Option<FsParam> {
        table.iter().chain(COMMON.iter()).find(|q| q.name == key).copied()
    }
    fn common(&mut self, key: &str) -> bool {
        match key {
            "ro" => { self.rdonly = true; self.ro_req = Some(true); true }
            "rw" => { self.rdonly = false; self.ro_req = Some(false); true }
            "sync" | "dirsync" | "silent" | "lazytime" | "mand" | "nomand" | "nolazytime" => { self.set_raw(key, None); true }
            _ => false,
        }
    }
    fn set_raw(&mut self, key: &str, val: Option<String>) {
        self.params.retain(|(k, _)| k != key);
        self.params.push((key.to_string(), val));
    }

    /// FSCONFIG_SET_FLAG.
    pub fn set_flag(&mut self, table: &'static [FsParam], key: &str) -> R<()> {
        if key == "source" { self.log_error("Unknown parameter 'source'"); return Err(EINVAL); }
        match self.find(table, key) {
            None => { self.log_error(&alloc::format!("Unknown parameter '{}'", key)); Err(EINVAL) }
            Some(q) => match q.kind {
                Flag => { if !self.common(key) { self.set_raw(key, None); } Ok(()) }
                _ => { self.log_error(&alloc::format!("Missing value for '{}' parameter", key)); Err(EINVAL) }
            },
        }
    }
    /// FSCONFIG_SET_STRING (and the monolithic `key=value` form).
    pub fn set_string(&mut self, table: &'static [FsParam], key: &str, val: &str) -> R<()> {
        if key == "source" {
            if self.source.is_some() { self.log_error("Multiple sources specified"); return Err(EINVAL); }
            self.source = Some(val.to_string());
            return Ok(());
        }
        let q = match self.find(table, key) {
            None => { self.log_error(&alloc::format!("Unknown parameter '{}'", key)); return Err(EINVAL); }
            Some(q) => q,
        };
        // Values are re-joined with ',' into the option string handed to the mount code: a
        // comma in one would smuggle in further options.
        if val.contains(',') { self.log_error(&alloc::format!("Invalid character in value of '{}' parameter", key)); return Err(EINVAL); }
        let bad = |c: &mut FsContext, why: &str| { c.log_error(&alloc::format!("{} for '{}' parameter", why, key)); Err(EINVAL) };
        match q.kind {
            Flag => return self.log_flag_value(key),
            U64 => if parse_u64(val).is_none() { return bad(self, "Bad value") },
            Size => if parse_size(val).is_none() { return bad(self, "Bad value") },
            Mode => if u32::from_str_radix(val, 8).map_or(true, |m| m > 0o177777) { return bad(self, "Bad value") },
            Uid | Gid => if val.parse::<u32>().is_err() { return bad(self, "Bad value") },
            Enum(vals) => if !vals.contains(&val) { return bad(self, "Unknown value") },
            Fd => if val.parse::<i32>().is_err() { return bad(self, "Bad value") },
            Str | Path => {}
        }
        self.set_raw(key, Some(val.to_string()));
        Ok(())
    }
    fn log_flag_value(&mut self, key: &str) -> R<()> {
        self.log_error(&alloc::format!("Unexpected value for '{}' parameter", key));
        Err(EINVAL)
    }
    /// FSCONFIG_SET_BINARY: no filesystem here takes binary blobs.
    pub fn set_binary(&mut self, table: &'static [FsParam], key: &str, _len: usize) -> R<()> {
        match self.find(table, key) {
            None => self.log_error(&alloc::format!("Unknown parameter '{}'", key)),
            Some(_) => self.log_error(&alloc::format!("Invalid binary value for '{}' parameter", key)),
        }
        Err(EINVAL)
    }
    /// FSCONFIG_SET_FD / SET_PATH: `val` is the rendered fd number or path.
    pub fn set_fd_or_path(&mut self, table: &'static [FsParam], key: &str, val: &str, is_fd: bool) -> R<()> {
        if val.contains(',') { self.log_error(&alloc::format!("Invalid character in value of '{}' parameter", key)); return Err(EINVAL); }
        match self.find(table, key) {
            Some(q) if (is_fd && q.kind == Fd) || (!is_fd && q.kind == Path) => { self.set_raw(key, Some(val.to_string())); Ok(()) }
            Some(q) if is_fd && q.kind == U64 => self.set_string(table, key, val),
            Some(_) => { self.log_error(&alloc::format!("Invalid value for '{}' parameter", key)); Err(EINVAL) }
            None => { self.log_error(&alloc::format!("Unknown parameter '{}'", key)); Err(EINVAL) }
        }
    }

    /// mount(2)/fstab: split a monolithic option string and apply every item; the first
    /// failure is returned, later items are still checked so the log names all of them.
    pub fn parse_monolithic(&mut self, table: &'static [FsParam], data: &str) -> R<()> {
        let mut r = Ok(());
        for item in data.split(',') {
            if item.is_empty() { continue; }
            let e = match item.split_once('=') {
                Some((k, v)) => self.set_string(table, k, v),
                None => self.set_flag(table, item),
            };
            if r.is_ok() { r = e; }
        }
        r
    }

    /// The option string handed to the filesystem's mount code (without source/ro/rw).
    pub fn data_string(&self) -> String {
        let mut s = String::new();
        for (k, v) in &self.params {
            if !s.is_empty() { s.push(','); }
            s.push_str(k);
            if let Some(v) = v { s.push('='); s.push_str(v); }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unknown_param_logs_and_einvals() {
        let mut c = FsContext::new("tmpfs");
        assert_eq!(c.set_string(TMPFS, "size", "16m"), Ok(()));
        assert_eq!(c.set_string(TMPFS, "bogus", "1"), Err(EINVAL));
        assert_eq!(c.log_text(), b"e tmpfs: Unknown parameter 'bogus'\n");
        assert_eq!(c.set_flag(TMPFS, "size"), Err(EINVAL));
        assert_eq!(c.set_string(TMPFS, "mode", "9"), Err(EINVAL));
        assert_eq!(c.set_string(TMPFS, "huge", "x"), Err(EINVAL));
        assert_eq!(c.set_flag(TMPFS, "ro"), Ok(()));
        assert!(c.rdonly);
        assert_eq!(c.set_flag(TMPFS, "rw"), Ok(()));
        assert!(!c.rdonly);
    }
    #[test]
    fn monolithic_and_data() {
        let mut c = FsContext::new("tmpfs");
        assert_eq!(c.parse_monolithic(TMPFS, "size=1m,mode=755,ro"), Ok(()));
        assert_eq!(c.data_string(), "size=1m,mode=755"); assert!(c.rdonly);
        let mut c = FsContext::new("tmpfs");
        assert_eq!(c.parse_monolithic(TMPFS, "size=1m,nope,zz=1"), Err(EINVAL));
        assert_eq!(c.log.len(), 2);
    }
    #[test]
    fn registry_and_flags() {
        let r = TypeRegistry::with_builtins();
        assert!(r.get("tmpfs").unwrap().flags().0 & FsTypeFlags::USERNS_MOUNT != 0);
        assert!(r.get("f2fs").unwrap().flags().0 & FsTypeFlags::USERNS_MOUNT == 0);
        assert!(r.get("fuse.sshfs").is_some());
        assert_eq!(r.get("fuseblk.ntfs").map(|t| t.name()), Some("fuseblk"));
        assert!(r.get("fusey.x").is_none());
        for t in ["ext2", "ext3", "ext4"] {
            let f = r.get(t).unwrap().flags().0;
            assert!(f & FsTypeFlags::REQUIRES_DEV != 0 && f & FsTypeFlags::USERNS_MOUNT == 0, "{t}");
        }
        assert!(r.get("btrfs").is_none());
        assert_eq!(r.register(Arc::new(Legacy(&BUILTIN[0]))), Err(EEXIST));
        let mut c = FsContext::new("tmpfs");
        c.set_string(TMPFS, "source", "x").unwrap();
        assert_eq!(c.set_string(TMPFS, "source", "y"), Err(EINVAL));
    }
    #[test]
    fn log_read_consumes() {
        let mut c = FsContext::new("f2fs");
        c.log_warn("careful");
        assert_eq!(c.log_read(100).unwrap(), b"w f2fs: careful\n");
        assert!(c.log_read(100).is_none());
    }
}
