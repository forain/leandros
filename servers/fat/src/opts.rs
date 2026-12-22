//! Mount options of `vfat` and `exfat`, as on Linux. An unknown option or a bad value is EINVAL.
use alloc::string::String;
use fscore::{Errno, EINVAL};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Short {
    Lower,
    Win95,
    Winnt,
    Mixed,
}

#[derive(Clone, Debug)]
pub struct Opts {
    pub uid: u32,
    pub gid: u32,
    pub fmask: u32,
    pub dmask: u32,
    pub shortname: Short,
    pub showexec: bool,
    pub rodir: bool,
    /// Minutes subtracted from a stored local time to get UTC (`time_offset=`, `tz=UTC` = 0).
    pub time_offset: i32,
    pub usefree: bool,
    pub quiet: bool,
    pub keep_last_dots: bool,
}

/// Options the generic mount layer and mount(8) hand to every file system.
const GENERIC: &[&str] = &[
    "ro", "rw", "nosuid", "suid", "noexec", "exec", "nodev", "dev", "noatime", "atime", "relatime", "strictatime", "nodiratime",
    "diratime", "nofail", "defaults", "sync", "async", "dirsync", "silent", "lazytime", "nolazytime", "mand", "nomand", "auto",
    "noauto", "user", "nouser", "users", "owner", "group", "_netdev", "seclabel",
];
/// vfat-only flags that change nothing for a read-only mount.
const FAT_NOOP_FLAGS: &[&str] = &[
    "flush", "nonumtail", "uni_xlate", "dots", "nodots", "dotsOK", "debug", "discard", "dos1xfloppy", "sys_immutable", "sys_tz",
    "allow_utime",
];

fn num(v: &Option<String>, radix: u32) -> Result<u32, Errno> {
    v.as_deref().and_then(|s| u32::from_str_radix(s, radix).ok()).ok_or(EINVAL)
}

fn boolean(v: &Option<String>) -> Result<bool, Errno> {
    match v.as_deref() {
        None | Some("1") | Some("y") | Some("yes") | Some("true") | Some("on") => Ok(true),
        Some("0") | Some("n") | Some("no") | Some("false") | Some("off") => Ok(false),
        _ => Err(EINVAL),
    }
}

impl Opts {
    pub fn parse(params: &[(String, Option<String>)], exfat: bool) -> Result<Opts, Errno> {
        let mut o = Opts {
            uid: 0,
            gid: 0,
            fmask: 0o022,
            dmask: 0o022,
            shortname: Short::Mixed,
            showexec: false,
            rodir: false,
            time_offset: 0,
            usefree: false,
            quiet: false,
            keep_last_dots: false,
        };
        for (k, v) in params {
            let k = k.as_str();
            match k {
                "uid" => o.uid = num(v, 10)?,
                "gid" => o.gid = num(v, 10)?,
                "umask" => {
                    let m = num(v, 8)? & 0o7777;
                    o.fmask = m;
                    o.dmask = m;
                }
                "fmask" => o.fmask = num(v, 8)? & 0o7777,
                "dmask" => o.dmask = num(v, 8)? & 0o7777,
                "iocharset" => {
                    if v.as_deref() != Some("utf8") {
                        return Err(EINVAL);
                    }
                }
                "errors" => match v.as_deref() {
                    Some("continue") | Some("panic") | Some("remount-ro") => {}
                    _ => return Err(EINVAL),
                },
                "time_offset" => {
                    let s = v.as_deref().ok_or(EINVAL)?;
                    let n: i32 = s.parse().map_err(|_| EINVAL)?;
                    if n <= -24 * 60 || n >= 24 * 60 {
                        return Err(EINVAL);
                    }
                    o.time_offset = n;
                }
                "allow_utime" | "discard" | "sys_tz" => {
                    if k == "allow_utime" {
                        num(v, 8)?;
                    } else if v.is_some() {
                        return Err(EINVAL);
                    }
                }
                "keep_last_dots" if exfat => o.keep_last_dots = true,
                _ if GENERIC.contains(&k) || k.starts_with("x-") => {}
                _ if exfat => return Err(EINVAL),
                "codepage" => {
                    if num(v, 10)? != 437 {
                        return Err(EINVAL);
                    }
                }
                "utf8" => {
                    boolean(v)?;
                }
                "tz" => {
                    if v.as_deref() != Some("UTC") {
                        return Err(EINVAL);
                    }
                    o.time_offset = 0;
                }
                "shortname" => {
                    o.shortname = match v.as_deref() {
                        Some("lower") => Short::Lower,
                        Some("win95") => Short::Win95,
                        Some("winnt") => Short::Winnt,
                        Some("mixed") => Short::Mixed,
                        _ => return Err(EINVAL),
                    }
                }
                "showexec" => o.showexec = true,
                "rodir" => o.rodir = true,
                "usefree" => o.usefree = true,
                "quiet" => o.quiet = true,
                "check" => match v.as_deref() {
                    Some("r") | Some("relaxed") | Some("n") | Some("normal") | Some("s") | Some("strict") => {}
                    _ => return Err(EINVAL),
                },
                "conv" => match v.as_deref() {
                    Some("b") | Some("binary") | Some("t") | Some("text") | Some("a") | Some("auto") => {}
                    _ => return Err(EINVAL),
                },
                "fat" => match v.as_deref() {
                    Some("12") | Some("16") | Some("32") => {}
                    _ => return Err(EINVAL),
                },
                "nfs" => match v.as_deref() {
                    Some("stale_rw") | Some("nostale_ro") => {}
                    _ => return Err(EINVAL),
                },
                _ if FAT_NOOP_FLAGS.contains(&k) => {}
                _ => return Err(EINVAL),
            }
        }
        Ok(o)
    }
}
