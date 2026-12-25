//! Mount source and options, named and defaulted as on Linux. An unknown option is EINVAL.
use alloc::string::String;
use alloc::vec::Vec;
use core::net::IpAddr;
use fscore::{Errno, EINVAL, R};

const EPROTONOSUPPORT: Errno = Errno(93);
const SEC: u64 = 1_000_000_000;

#[derive(Clone, Debug, PartialEq)]
pub struct Opts {
    pub addr: IpAddr,
    pub port: u16,
    /// The exported directory.
    pub path: Vec<u8>,
    pub rdonly: bool,
    pub rsize: u32,
    pub wsize: u32,
    pub timeo_ns: u64,
    pub retrans: u32,
    pub soft: bool,
    /// `softerr`: a soft mount reports ETIMEDOUT instead of EIO.
    pub softerr: bool,
    /// Attribute lifetimes in ns: files (min, max), directories (min, max).
    pub acreg: (u64, u64),
    pub acdir: (u64, u64),
    /// `lookupcache=`: keep names, keep missing names.
    pub cache_pos: bool,
    pub cache_neg: bool,
    /// `sync` and `noac`: a write returns when its data is on the server.
    pub sync: bool,
    pub resvport: bool,
    /// Locks of fcntl(2) and of flock(2) are also the server's (`nolock`, `local_lock=`).
    pub lock_posix: bool,
    pub lock_flock: bool,
    /// At the end of the mount: without a reply for the first, and in any case after the second (ns), what is not written is lost.
    pub last: (u64, u64),
    /// How long the exit of a killed program waits for a server that sends nothing (`nfs4::client::Config::leave_ns`).
    pub leave_ns: u64,
}

/// Options that change nothing here: generic ones, and those of features this client does not have or always has.
const IGNORED: &[&str] = &[
    "rw", "nosuid", "suid", "noexec", "exec", "nodev", "dev", "noatime", "atime", "relatime", "strictatime", "nodiratime", "diratime",
    "nofail", "defaults", "async", "silent", "auto", "noauto", "user", "nouser", "users", "owner", "group", "_netdev", "clientaddr",
    "mounthost", "mountaddr", "mountport", "mountproto", "mountvers", "intr", "nointr", "bg", "fg", "retry",
    "acl", "noacl", "rdirplus", "nordirplus", "sharecache", "nosharecache", "namlen", "bsize", "nconnect", "max_connect", "cto", "nocto",
    "sloppy", "nofsc", "tcp", "nfsprog", "trunkdiscovery", "notrunkdiscovery",
];

fn num(v: &Option<String>) -> R<u32> { v.as_deref().and_then(|s| s.parse().ok()).ok_or(EINVAL) }

impl Opts {
    pub fn parse(source: &str, params: &[(String, Option<String>)], rdonly: bool) -> R<Opts> {
        // host:/path, [v6]:/path
        let (host, path) = match source.strip_prefix('[') {
            Some(r) => { let (h, r) = r.split_once(']').ok_or(EINVAL)?; (h, r.strip_prefix(':').ok_or(EINVAL)?) }
            None => source.split_once(':').ok_or(EINVAL)?,
        };
        if host.is_empty() || !path.starts_with('/') || path.split('/').any(|c| c == ".." || c.len() > 255) { return Err(EINVAL); }
        let mut addr = host.parse::<IpAddr>().ok();
        let mut o = Opts { addr: IpAddr::from([0, 0, 0, 0]), port: 2049, path: path.as_bytes().to_vec(), rdonly, rsize: 1 << 20, wsize: 1 << 20, timeo_ns: 60 * SEC,
            retrans: 2, soft: false, softerr: false, acreg: (3 * SEC, 60 * SEC), acdir: (30 * SEC, 60 * SEC), cache_pos: true, cache_neg: true, sync: false, resvport: true, lock_posix: true, lock_flock: true, last: (60 * SEC, 600 * SEC), leave_ns: 10 * SEC };
        let (mut major, mut minor) = (4, None);
        for (k, v) in params {
            let s = v.as_deref().unwrap_or("");
            match k.as_str() {
                "ro" => o.rdonly = true,
                "addr" => addr = Some(s.parse().map_err(|_| EINVAL)?),
                "vers" | "nfsvers" => match s.split_once('.') {
                    Some((a, b)) => { major = a.parse().map_err(|_| EINVAL)?; minor = Some(b.parse().map_err(|_| EINVAL)?); }
                    None => major = num(v)?,
                },
                "minorversion" => minor = Some(num(v)?),
                "v2" | "v3" | "v4.0" | "v4.1" => return Err(EPROTONOSUPPORT),
                "v4" => major = 4,
                "v4.2" => minor = Some(2),
                "proto" => if !matches!(s, "tcp" | "tcp6") { return Err(EPROTONOSUPPORT) },
                "udp" | "rdma" => return Err(EPROTONOSUPPORT),
                "sec" => if !matches!(s, "sys" | "unix") { return Err(EINVAL) },
                // Never a connection in the clear for somebody who asked for TLS.
                "xprtsec" => if s != "none" { return Err(EINVAL) },
                "port" => o.port = match u16::try_from(num(v)?) { Ok(0) => 2049, Ok(p) => p, Err(_) => return Err(EINVAL) },
                "rsize" => o.rsize = Self::io_size(num(v)?),
                "wsize" => o.wsize = Self::io_size(num(v)?),
                // Tenths of a second.
                "timeo" => o.timeo_ns = (num(v)?.clamp(1, 6000) as u64) * SEC / 10,
                "retrans" => o.retrans = num(v)?.min(1000),
                "hard" => o.soft = false,
                "soft" => { o.soft = true; o.softerr = false; }
                "softerr" => { o.soft = true; o.softerr = true; }
                "acregmin" => o.acreg.0 = num(v)? as u64 * SEC,
                "acregmax" => o.acreg.1 = num(v)? as u64 * SEC,
                "acdirmin" => o.acdir.0 = num(v)? as u64 * SEC,
                "acdirmax" => o.acdir.1 = num(v)? as u64 * SEC,
                "actimeo" => { let t = num(v)? as u64 * SEC; o.acreg = (t, t); o.acdir = (t, t); }
                "ac" => {}
                "noac" => { o.acreg = (0, 0); o.acdir = (0, 0); o.sync = true; }
                "sync" => o.sync = true,
                "lookupcache" => (o.cache_pos, o.cache_neg) = match s { "all" => (true, true), "pos" | "positive" => (true, false), "none" => (false, false), _ => return Err(EINVAL) },
                "lock" => (o.lock_posix, o.lock_flock) = (true, true),
                // Linux ignores these for version 4; here they do what their names say.
                "nolock" => (o.lock_posix, o.lock_flock) = (false, false),
                "local_lock" => (o.lock_posix, o.lock_flock) = match s { "none" => (true, true), "flock" => (true, false), "posix" => (false, true), "all" => (false, false), _ => return Err(EINVAL) },
                "resvport" => o.resvport = true,
                "noresvport" => o.resvport = false,
                k if IGNORED.contains(&k) || k.starts_with("x-") => {}
                _ => return Err(EINVAL),
            }
        }
        // `vers=4` alone lets the client choose the minor version, and this one speaks only 2.
        if major != 4 || minor.unwrap_or(2) != 2 { return Err(EPROTONOSUPPORT); }
        if o.acreg.0 > o.acreg.1 || o.acdir.0 > o.acdir.1 { return Err(EINVAL); }
        o.addr = addr.ok_or(EINVAL)?;
        Ok(o)
    }
    fn io_size(n: u32) -> u32 { if n == 0 { 1 << 20 } else { n.clamp(4096, 1 << 20) & !4095 } }
}
