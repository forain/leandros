//! The state that belongs to one machine and must not be the same on two of them. The root is a block
//! copy of the running system, so an install removes it from the copy; the first boot makes it anew
//! (sshd its host key, the dbus service the machine id, `netctl duid` the DHCPv6 identifier).
//!
//! Every path is walked from the copied root without following a link: a link in the copy would
//! otherwise lead into the running system.

use std::fs;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const FILES: &[&str] = &["etc/machine-id", "var/lib/dbus/machine-id", "var/lib/dhcp6/duid", "var/lib/dhcp6/duid.tmp"];
const HOST_KEYS: (&str, &str) = ("etc/ssh", "ssh_host_");
const BLUETOOTH: &str = "var/lib/bluetooth";
const LOGS: &str = "var/log";
/// `/var/log` is not nested deeper than this.
const LOG_DEPTH: u32 = 8;

fn err(p: &Path, e: io::Error) -> String {
    format!("{}: {e}", p.display())
}

/// `root/rel` if every component of `rel` is a real directory.
fn real_dir(root: &Path, rel: &str) -> Result<Option<PathBuf>, String> {
    let mut p = root.to_path_buf();
    for c in rel.split('/').filter(|c| !c.is_empty()) {
        p.push(c);
        match fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(err(&p, e)),
        }
    }
    Ok(Some(p))
}

/// Remove a file or link; not there is fine.
fn remove(p: &Path) -> Result<(), String> {
    match fs::remove_file(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(err(p, e)),
    }
}

fn entries(dir: &Path) -> Result<Vec<fs::DirEntry>, String> {
    fs::read_dir(dir).and_then(|r| r.collect()).map_err(|e| err(dir, e))
}

/// Empty every regular file below `dir`; names, owners and modes stay for the programs that log there.
fn empty_logs(dir: &Path, depth: u32) -> Result<(), String> {
    for e in entries(dir)? {
        let p = e.path();
        let t = e.file_type().map_err(|e| err(&p, e))?;
        if t.is_dir() && depth > 0 {
            empty_logs(&p, depth - 1)?;
        } else if t.is_file() {
            fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&p)
                .map_err(|e| err(&p, e))?;
        }
    }
    Ok(())
}

/// Remove the identity of the running system from the copy mounted at `root`.
pub fn renew(root: &Path) -> Result<(), String> {
    for f in FILES {
        let (dir, name) = f.rsplit_once('/').unwrap_or(("", f));
        if let Some(d) = real_dir(root, dir)? {
            remove(&d.join(name))?;
        }
    }
    if let Some(d) = real_dir(root, HOST_KEYS.0)? {
        for e in entries(&d)? {
            if e.file_name().to_string_lossy().starts_with(HOST_KEYS.1) {
                remove(&e.path())?;
            }
        }
    }
    if let Some(d) = real_dir(root, BLUETOOTH)? {
        for e in entries(&d)? {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                fs::remove_dir_all(e.path()).map_err(|x| err(&e.path(), x))?;
            } else {
                remove(&e.path())?;
            }
        }
    }
    if let Some(d) = real_dir(root, LOGS)? {
        empty_logs(&d, LOG_DEPTH)?;
    }
    Ok(())
}

/// What the installed system keeps from the running one although it gives access to something: the
/// installer says so.
pub fn kept(root: &Path) -> Vec<&'static str> {
    let mut v = Vec::new();
    let has = |dir: &str, want: &dyn Fn(&str) -> bool| {
        real_dir(root, dir).ok().flatten().and_then(|d| entries(&d).ok()).is_some_and(|l| {
            l.iter().any(|e| want(&e.file_name().to_string_lossy()) && e.metadata().is_ok_and(|m| m.is_file() && m.len() > 0))
        })
    };
    if has("root/.ssh", &|n| n == "authorized_keys") {
        v.push("the SSH keys that may log in as root (/root/.ssh/authorized_keys)");
    }
    if has("etc/leandros/network", &|n| n == "profiles.a" || n == "profiles.b") {
        v.push("the saved Wi-Fi networks (/etc/leandros/network)");
    }
    v
}
