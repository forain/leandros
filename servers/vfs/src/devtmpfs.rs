//! devtmpfs: /dev as a memfs instance (docs/design/devtmpfs.md).
//!
//! The memfs crate owns the instance and hands this module two node functions ([`start`]); the device
//! tables ([`cdev`], [`block`]) stay the source of truth. [`settle`] diffs the tables against what it made
//! and creates / removes the nodes (Linux `devtmpfs_create_node` / `devtmpfs_delete_node`): a node that the
//! kernel made is removed only while it is still the same kind and rdev, so a user's replacement, mknod or
//! rename survives and a chmod does not protect a stale node. Registrations call [`changed`] (settles at
//! once, unless another task is settling: that one repeats); the block ioctls call [`changed_wait`], so that the nodes are
//! right when they return; other block changes and `/dev` lookups settle lazily.

use super::*;
use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicBool, Ordering};

/// What a kernel-made node is.
pub enum K<'a> { Chr, Blk, Dir, /// A directory the kernel never removes.
    DirKeep, Link(&'a [u8]) }

/// `mknod(path below /dev, kind, rdev, mode, uid, gid, fixed ino)`: 1 created, 0 existed (left alone), -errno.
type Mk = fn(&[u8], K<'_>, u64, u32, u32, u32, Option<u64>) -> i32;
/// `remove(path below /dev, is_block, rdev)`: remove only a kernel-made node of that kind and rdev.
type Rm = fn(&[u8], bool, u64) -> bool;

static ON: AtomicBool = AtomicBool::new(false);
static DIRTY: AtomicBool = AtomicBool::new(true);
static BACK: spin::Once<(Mk, Rm)> = spin::Once::new();
/// Held while settling. It sleeps: [`desired`] may read a partition table.
static DRAIN: sched::iolock::IoMutex<()> = sched::iolock::IoMutex::new(0, "devtmpfs", ());
/// Nodes this module made: name -> (is_block, rdev).
static TRACK: Mutex<BTreeMap<Vec<u8>, (bool, u64)>> = Mutex::new(BTreeMap::new());

/// Parse the VFS-related kernel command line knobs.
pub fn set_cmdline(cmdline: &str) {
    for t in cmdline.split_ascii_whitespace() {
        if let Some(v) = t.strip_prefix("fscore.pcache=") { fscore::serve::set_pcache_mode(match v { "0" | "off" => 0, "verify" => 2, _ => 1 }); }
        if let Some(v) = t.strip_prefix("fscore.readpin=") { fscore::filemap::set_readpin(match v { "0" | "off" => 0, "2" | "mem" => 2, _ => 1 }); }
        if let Some(v) = t.strip_prefix("fscore.onecopy=") { fscore::filemap::set_onecopy(match v { "1" | "pin" => 1, "2" | "lock" => 2, _ => 0 }); }
        if let Some(v) = t.strip_prefix("fscore.pattr=") { fscore::serve::set_pattr_mode(match v { "0" | "off" => 0, "2" | "verify" => 2, _ => 1 }); }
        if let Some(v) = t.strip_prefix("fscore.fifoyield=") { crate::FIFO_YIELD.store(v.parse().unwrap_or(0), Ordering::Relaxed); }
        if let Some(v) = t.strip_prefix("fscore.fillg=") { fscore::serve::set_fillg_mode(match v { "0" | "off" => 0, _ => 1 }); }
        if let Some(v) = t.strip_prefix("vfs.fastopen=") { crate::op::set_fastopen(v != "0" && v != "off"); }
        if let Some(v) = t.strip_prefix("procfs.cmdline=") { crate::set_proc_cmdline(v != "0" && v != "off"); }
        if let Some(v) = t.strip_prefix("procfs.root=") { crate::set_proc_links(crate::PROC_ROOT, v != "0" && v != "off"); }
        if let Some(v) = t.strip_prefix("procfs.cwd=") { crate::set_proc_links(crate::PROC_CWD, v != "0" && v != "off"); }
        if let Some(v) = t.strip_prefix("procfs.exe=") { crate::set_proc_links(crate::PROC_EXE, v != "0" && v != "off"); }
        if let Some(v) = t.strip_prefix("procfs.ns=") { crate::set_proc_links(crate::PROC_NS, v != "0" && v != "off"); }
        if let Some(v) = t.strip_prefix("procfs.fd=") { crate::set_proc_links(crate::PROC_FD, v != "0" && v != "off"); }
        if let Some(v) = t.strip_prefix("procfs.fdinfo=") { crate::set_proc_fdinfo(v != "0" && v != "off"); }
        if t == "vfs.cwdref=1" { crate::cwdref::enable(); }
        if let Some(v) = t.strip_prefix("vfs.mnttree=") { crate::mnt::want_first_tree(v != "0" && v != "off"); }
        if let Some(v) = t.strip_prefix("vfs.bindid=") { crate::set_bindid(v != "0" && v != "off"); }
        if let Some(v) = t.strip_prefix("vfs.fast=") { fscore::vfast::set_mode(match v { "1" | "on" => 1, "2" | "verify" => 2, _ => 0 }); }
    }
}
/// True once /dev is the memfs instance.
#[inline] pub fn on() -> bool { ON.load(Ordering::Relaxed) }

pub fn mark_dirty() { DIRTY.store(true, Ordering::Release); }

/// A device table changed: settle now.
pub fn changed() {
    mark_dirty();
    if on() { settle(); }
}

/// A device table changed: /dev shows it when this returns, also if another task is settling and has read the tables already
/// (Linux: `devtmpfs_submit_req` waits for the node to be made or removed). For callers that may sleep and hold no lock.
pub fn changed_wait() {
    mark_dirty();
    if !on() { return; }
    let _g = DRAIN.lock();
    // Clean: a pass that began after the change has ended.
    if DIRTY.load(Ordering::Acquire) { settle_locked(); }
}

/// Is there something to settle (a flagged change or a disk the registry has not seen)?
#[inline] pub fn pending() -> bool { on() && (DIRTY.load(Ordering::Acquire) || block::stale()) }

/// A flagged table change is waiting (the cheap half of [`pending`]: one load, no driver calls).
#[inline] pub fn dirty() -> bool { on() && DIRTY.load(Ordering::Acquire) }

pub fn settle_if_pending() { if pending() { settle(); } }

/// The instance is mounted: create the fixed entries and every node the tables hold.
pub fn start(mk: Mk, rm: Rm) {
    BACK.call_once(|| (mk, rm));
    for (n, mode) in [(&b"pts"[..], 0o755u32), (b"shm", 0o1777), (b"mqueue", 0o1777)] { mk(n, K::DirKeep, 0, mode, 0, 0, None); }
    for (n, t) in [(&b"fd"[..], &b"/proc/self/fd"[..]), (b"stdin", b"/proc/self/fd/0"), (b"stdout", b"/proc/self/fd/1"),
                   (b"stderr", b"/proc/self/fd/2"), (b"core", b"/proc/kcore")] { mk(n, K::Link(t), 0, 0o777, 0, 0, None); }
    ON.store(true, Ordering::Release);
    fscore::vfast::bump();
    settle();
}

struct Want { blk: bool, rdev: u64, mode: u32, uid: u32, gid: u32, ino: Option<u64> }

fn builtin_meta(b: cdev::Bi) -> (u32, u32, u32) {
    use cdev::Bi::*;
    match b {
        Mem => (0o640, 0, 0), Watchdog => (0o600, 0, 0), Vt(_) => (0o620, 0, GID_TTY), Console => (0o600, 0, 0), Fb0 => (0o660, 0, GID_VIDEO),
        LoopControl => (0o660, 0, 6),
        _ => (0o666, 0, 0),
    }
}

fn desired() -> BTreeMap<Vec<u8>, Want> {
    let mut w: BTreeMap<Vec<u8>, Want> = BTreeMap::new();
    for (maj, min, path, ops) in cdev::snapshot() {
        let Some(name) = path.strip_prefix("/dev/") else { continue };
        let rdev = makedev(maj, min);
        let (mode, uid, gid, ino) = match ops {
            cdev::Ops::Builtin(b) => {
                let (m, u, g) = builtin_meta(b);
                let ino = match b { cdev::Bi::Console => Some(CONSOLE_INO), cdev::Bi::Vt(n) => Some(VT_INO_BASE + n as u64), _ => None };
                (m, u, g, ino)
            }
            _ => { let m = dyn_dev_meta(maj, min); ((m.mode & 0o7777) as u32, m.uid, m.gid, None) }
        };
        w.insert(name.as_bytes().to_vec(), Want { blk: false, rdev, mode, uid, gid, ino });
        if (maj, min) == (10, 130) {
            w.insert(b"watchdog0".to_vec(), Want { blk: false, rdev, mode, uid, gid, ino: None });
        }
    }
    for (name, maj, min, private) in block::devtmpfs_nodes() {
        let (mode, gid) = if private { (0o600, 0) } else { (0o660, 6) };
        w.insert(name, Want { blk: true, rdev: makedev(maj, min), mode, uid: 0, gid, ino: None });
    }
    w
}

fn split_parent(name: &[u8]) -> (Vec<u8>, &[u8]) {
    match name.iter().rposition(|&c| c == b'/') {
        Some(i) => { let mut p = b"/dev/".to_vec(); p.extend_from_slice(&name[..i]); (p, &name[i + 1..]) }
        None => (b"/dev".to_vec(), name),
    }
}

/// Bring /dev in line with the device tables. A concurrent caller returns at once: the holder repeats until clean.
pub fn settle() {
    let Some(_g) = DRAIN.try_lock() else { return };
    settle_locked();
}

/// [`settle`], under `DRAIN`.
fn settle_locked() {
    let Some(&(mk, rm)) = BACK.get() else { return };
    for _ in 0..4 {
        // Before the tables are read, and with the changes that were flagged so far.
        DIRTY.swap(false, Ordering::AcqRel);
        let want = desired();
        let mut gone: Vec<Vec<u8>> = Vec::new();
        let mut made: Vec<Vec<u8>> = Vec::new();
        {
            let mut tr = TRACK.lock();
            let stale: Vec<(Vec<u8>, (bool, u64))> = tr.iter()
                .filter(|(n, v)| !want.get(*n).is_some_and(|w| w.blk == v.0 && w.rdev == v.1)).map(|(n, v)| (n.clone(), *v)).collect();
            for (n, (blk, rdev)) in stale {
                if rm(&n, blk, rdev) { gone.push(n.clone()); }
                tr.remove(&n);
            }
            for (n, w) in &want {
                if tr.contains_key(n) { continue; }
                let r = mk(n, if w.blk { K::Blk } else { K::Chr }, w.rdev, w.mode, w.uid, w.gid, w.ino);
                if r >= 0 { tr.insert(n.clone(), (w.blk, w.rdev)); }
                if r == 1 { made.push(n.clone()); }
            }
        }
        if inotify::armed() {
            for n in &gone { let mut p = b"/dev/".to_vec(); p.extend_from_slice(n); inotify::removed(&p, false); }
            for n in &made { let (par, leaf) = split_parent(n); inotify::dirent(&par, leaf, inotify::IN_CREATE, 0); }
        }
        if !DIRTY.load(Ordering::Acquire) { break; }
    }
}
