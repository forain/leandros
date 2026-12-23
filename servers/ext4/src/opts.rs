//! Mount options, as on Linux. An unknown option or a bad value is EINVAL. Options that only steer writing are checked and
//! have no effect: the mount is read-only.
use alloc::string::String;
use fscore::{Errno, EINVAL};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opts {
    /// `noload`, `norecovery`: do not replay the log, show the disk as it lies.
    pub noload: bool,
    pub acl: bool,
    pub user_xattr: bool,
    /// `minixdf`: statfs counts the file system's own blocks too.
    pub minixdf: bool,
}

/// Options the generic mount layer and mount(8) hand to every file system.
const GENERIC: &[&str] = &[
    "ro", "rw", "nosuid", "suid", "noexec", "exec", "nodev", "dev", "noatime", "atime", "relatime", "strictatime", "nodiratime",
    "diratime", "nofail", "defaults", "sync", "async", "dirsync", "silent", "lazytime", "nolazytime", "mand", "nomand", "auto",
    "noauto", "user", "nouser", "users", "owner", "group", "_netdev", "seclabel",
];
const NOOP_FLAGS: &[&str] = &[
    "nobarrier", "journal_checksum", "nojournal_checksum", "journal_async_commit", "delalloc", "nodelalloc", "discard", "nodiscard",
    "noauto_da_alloc", "dioread_lock", "dioread_nolock", "noinit_itable", "block_validity", "noblock_validity", "grpid", "nogrpid",
    "bsdgroups", "sysvgroups", "quota", "noquota", "usrquota", "grpquota", "prjquota", "debug", "i_version", "orlov", "oldalloc",
];
/// Options with a number that change nothing here; the flag says whether the number may be left out.
const NOOP_NUMBERS: &[(&str, bool)] = &[
    ("barrier", true), ("auto_da_alloc", true), ("init_itable", true), ("commit", false), ("stripe", false), ("journal_ioprio", false),
    ("inode_readahead_blks", false), ("max_batch_time", false), ("min_batch_time", false), ("max_dir_size_kb", false),
    ("resuid", false), ("resgid", false),
];

impl Opts {
    pub fn parse(params: &[(String, Option<String>)]) -> Result<Opts, Errno> {
        let mut o = Opts { noload: false, acl: true, user_xattr: true, minixdf: false };
        for (k, v) in params {
            let (k, v) = (k.as_str(), v.as_deref());
            if let Some((_, optional)) = NOOP_NUMBERS.iter().find(|n| n.0 == k) {
                match v {
                    None if *optional => {}
                    Some(n) if n.parse::<u32>().is_ok() => {}
                    _ => return Err(EINVAL),
                }
                continue;
            }
            let known = match k {
                "errors" => matches!(v, Some("continue" | "panic" | "remount-ro")),
                "data" => matches!(v, Some("journal" | "ordered" | "writeback")),
                "data_err" => matches!(v, Some("abort" | "ignore")),
                _ if GENERIC.contains(&k) || k.starts_with("x-") => true,
                _ if v.is_some() => false,
                "noload" | "norecovery" => { o.noload = true; true }
                "acl" => { o.acl = true; true }
                "noacl" => { o.acl = false; true }
                "user_xattr" => { o.user_xattr = true; true }
                "nouser_xattr" => { o.user_xattr = false; true }
                "minixdf" => { o.minixdf = true; true }
                "bsddf" => { o.minixdf = false; true }
                _ => NOOP_FLAGS.contains(&k),
            };
            if !known {
                return Err(EINVAL);
            }
        }
        Ok(o)
    }
}
