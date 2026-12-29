//! memfs: tmpfs on the fscore traits (lane memfs, design: orch/designs/fscommon.md lane 13).
//!
//! Inodes and directories live in memory (64-bit inode serials that are never reused or wrapped),
//! regular-file data lives in the shared page cache under `WritePolicy::Memory` (the pages are the
//! data: dirty forever, never written back, never reclaimed). Requests go through
//! `fscore::serve::Serve`, so permission, sticky, ACL, xattr-namespace and rename rules are the
//! generic Linux ones of `serve/mutate.rs`; this file only stores. On by default; `tmpfs.memfs=0` on
//! the kernel command line goes back to the old tmpfs in the VFS. See docs/design/fscore-memfs.md.
#![no_std]
extern crate alloc;

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use ipc::{port, Message};
use spin::{Mutex, Once, RwLock};

use fscore::filemap::{self, Fm, Mappings, PageStore};
use fscore::kstore::MEMSTORE;
use fscore::*;

/// Kind for the lock checker: one per mount otherwise.
static ST: spin::held::LockKey = spin::held::LockKey("memfs mount state");
const PG: u64 = 4096;
const NAME_MAX: usize = 255;
/// `TMPFS_MAGIC`.
const MAGIC: u32 = 0x0102_1994;
/// Page-cache keys carry 40 bits of inode number: a regular file needs a serial below this.
const KEY_LIMIT: u64 = 1 << 40;
/// `user.*` xattr bytes (names + values) one inode may hold (Linux tmpfs: 128 KiB of the inode budget).
const USER_XATTR_BUDGET: usize = 128 * 1024;
/// Inode-space accounting (Linux tmpfs `ispace`, `BOGO_INODE_SIZE`): an inode, a directory entry, a
/// symlink target and an xattr each cost bytes of a `nr_inodes * INODE_COST` budget (0 = unlimited).
const INODE_COST: u64 = 1024; // budget per allowed inode (the inode itself is counted by nr_inodes)
const DENT_COST: u64 = 32;
const XATTR_COST: u64 = 32;
const FALLOC_KEEP_SIZE: u32 = 1;
const FALLOC_PUNCH_HOLE: u32 = 2;

static ENABLED: AtomicBool = AtomicBool::new(true);
/// `memfd.memfs=1`: memfd_create on the anonymous-file instance instead of the pool of the VFS. The suite `memfdmemfs` boots with
/// the value that is not this one (`MEMFD_MEMFS_DEFAULT` in runtests.py; harnesstest.py compares the two).
static MEMFD_ON: AtomicBool = AtomicBool::new(false);
/// `tmpfs.builtin=`: which of the tmpfs trees that exist from boot are memfs instances ([`BUILTIN_TMP`] and so on). Default
/// none: they stay on the VFS pool until this has been through the full test run.
static BUILTIN: AtomicU32 = AtomicU32::new(0);
pub const BUILTIN_TMP: u32 = 1;
pub const BUILTIN_SHM: u32 = 2;
pub const BUILTIN_RUN: u32 = 4;

/// The value of `tmpfs.builtin=`: a comma list of `tmp`, `shm` and `run`, or `all`; anything else is ignored.
fn parse_builtin(v: &str) -> u32 {
    v.split(',').fold(0, |m, w| m | match w {
        "tmp" => BUILTIN_TMP, "shm" => BUILTIN_SHM, "run" => BUILTIN_RUN,
        "1" | "all" => BUILTIN_TMP | BUILTIN_SHM | BUILTIN_RUN,
        _ => 0,
    })
}
/// The built-in trees that are to be memfs instances (0 while memfs is off).
pub fn builtin() -> u32 { if enabled() { BUILTIN.load(Ordering::Relaxed) } else { 0 } }

/// Read the `tmpfs.memfs=`, `memfd.memfs=` and `tmpfs.builtin=` knobs from the kernel command line.
pub fn set_cmdline(cmdline: &str) {
    for t in cmdline.split_ascii_whitespace() {
        if let Some(v) = t.strip_prefix("memfd.memfs=") { MEMFD_ON.store(!(v == "0" || v == "off"), Ordering::Relaxed); }
        if let Some(v) = t.strip_prefix("tmpfs.builtin=") { BUILTIN.store(parse_builtin(v), Ordering::Relaxed); }
        if let Some(v) = t.strip_prefix("tmpfs.memfs=") { ENABLED.store(!(v == "0" || v == "off"), Ordering::Relaxed); }
    }
}
/// True when new tmpfs mounts should be memfs.
pub fn enabled() -> bool { ENABLED.load(Ordering::Relaxed) }

fn now() -> i64 { sched::realtime_ns() as i64 }
fn early_times(a: &mut Attr) {
    for t in [&mut a.atime_ns, &mut a.mtime_ns, &mut a.ctime_ns, &mut a.btime_ns] { *t = sched::early_stamp(*t); }
}

fn ns_idx(ns: XattrNs) -> u8 { match ns { XattrNs::User => 0, XattrNs::Trusted => 1, XattrNs::Security => 2, XattrNs::System => 3 } }
fn ns_prefix(i: u8) -> &'static [u8] { match i { 0 => b"user.", 1 => b"trusted.", 2 => b"security.", _ => b"system." } }

// ── mount options ───────────────────────────────────────────────────────────────────────────

/// Parsed `tmpfs` mount options. `size_pages`/`nr_inodes` `None` = the Linux default (half of RAM),
/// `Some(0)` = unlimited. `uid`/`gid` are as the caller names them (the kernel translates).
#[derive(Clone, Debug, Default)]
pub struct MountOpts {
    pub size_pages: Option<u64>,
    pub nr_inodes: Option<u64>,
    pub mode: Option<u16>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub noswap: bool,
    /// Set by the kernel for memfds and the built-in trees: the pages also count against `mm.shmmax_mb` (`mm::shmem`).
    pub shm: bool,
}

fn parse_count(v: &str, ram_pages: u64, pages: bool) -> Option<u64> {
    if let Some(p) = v.strip_suffix('%') { let p: u64 = p.parse().ok()?; return Some((ram_pages as u128 * p as u128 / 100).min(u64::MAX as u128) as u64); } // like Linux: not capped at 100%
    let (digits, mult) = match v.as_bytes().last()? {
        b'k' | b'K' => (&v[..v.len() - 1], 1u64 << 10),
        b'm' | b'M' => (&v[..v.len() - 1], 1u64 << 20),
        b'g' | b'G' => (&v[..v.len() - 1], 1u64 << 30),
        _ => (v, 1),
    };
    let n: u64 = digits.parse().ok()?;
    let n = n.checked_mul(mult)?;
    Some(if pages { (n + PG - 1) / PG } else { n })
}

/// Validate and parse a monolithic option string against the Linux tmpfs parameter table
/// (`fscore::mountapi::TMPFS`): unknown keys and malformed values are EINVAL, `huge=` is accepted
/// and ignored (no huge pages), `mpol=`/`inode32`/`inode64` likewise.
pub fn parse_opts(data: &str) -> R<MountOpts> {
    let mut c = FsContext::new("tmpfs");
    c.parse_monolithic(mountapi::TMPFS, data)?;
    let ram = mm::buddy::total_pages() as u64;
    let mut o = MountOpts::default();
    for (k, v) in &c.params {
        let v = v.as_deref().unwrap_or("");
        match k.as_str() {
            "size" => o.size_pages = Some(parse_count(v, ram, true).ok_or(EINVAL)?),
            "nr_blocks" => o.size_pages = Some(parse_count(v, ram, false).ok_or(EINVAL)?),
            "nr_inodes" => o.nr_inodes = Some(parse_count(v, ram, false).ok_or(EINVAL)?),
            "mode" => o.mode = Some((u32::from_str_radix(v, 8).map_err(|_| EINVAL)? & 0o7777) as u16),
            "uid" => o.uid = Some(v.parse().map_err(|_| EINVAL)?),
            "gid" => o.gid = Some(v.parse().map_err(|_| EINVAL)?),
            "noswap" => o.noswap = true,
            _ => {}
        }
    }
    Ok(o)
}

// ── in-memory state ─────────────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Dir { names: BTreeMap<Arc<[u8]>, (u64, u64)>, order: BTreeMap<u64, (Arc<[u8]>, u64)>, next_seq: u64 }

/// Charged page numbers as disjoint inclusive extents (`start -> end`), `n` pages in all.
#[derive(Default)]
struct Ext { m: BTreeMap<u64, u64>, n: u64 }

impl Ext {
    fn contains(&self, p: u64) -> bool { self.m.range(..=p).next_back().map_or(false, |(_, &e)| e >= p) }
    /// First charged page at or after `p`.
    fn next_from(&self, p: u64) -> Option<u64> {
        if self.contains(p) { Some(p) } else { self.m.range(p..).next().map(|(&a, _)| a) }
    }
    /// The first run of uncharged pages at or after `p`, clipped to `lim`.
    fn hole_from(&self, p: u64, lim: u64) -> Option<(u64, u64)> {
        let q = match self.m.range(..=p).next_back() { Some((_, &e)) if e >= p => e.checked_add(1)?, _ => p };
        if q > lim { return None; }
        let end = match self.m.range(q..).next() { Some((&a, _)) => (a - 1).min(lim), None => lim };
        Some((q, end))
    }
    /// Add `[a, b]` (disjoint from every extent).
    fn insert(&mut self, a: u64, b: u64) {
        let (mut a2, mut b2) = (a, b);
        if let Some((&pa, &pe)) = self.m.range(..a).next_back() { if pe + 1 == a { a2 = pa; self.m.remove(&pa); } }
        if let Some((&na, &ne)) = self.m.range(b + 1..).next() { if na == b + 1 { b2 = ne; self.m.remove(&na); } }
        self.m.insert(a2, b2);
        self.n += b - a + 1;
    }
    /// Add what `[a, b]` lacks.
    fn cover(&mut self, a: u64, b: u64) {
        while let Some((x, y)) = self.hole_from(a, b) { self.insert(x, y); }
    }
    /// Remove `[a, b]`; returns the pages that were charged.
    fn remove(&mut self, a: u64, b: u64) -> u64 {
        let hits: Vec<(u64, u64)> = self.m.range(..=b).rev().take_while(|(_, &e)| e >= a).map(|(&s, &e)| (s, e)).collect();
        let mut removed = 0;
        for (s, e) in hits {
            self.m.remove(&s);
            if s < a { self.m.insert(s, a - 1); }
            if e > b { self.m.insert(b + 1, e); }
            removed += e.min(b) - s.max(a) + 1;
        }
        self.n -= removed;
        removed
    }
}

struct Node {
    attr: Attr,
    parent: u64,
    link: Vec<u8>,
    dir: Option<Box<Dir>>,
    xattrs: BTreeMap<(u8, Vec<u8>), Vec<u8>>,
    ubytes: usize,
    /// Pages charged against the size limit (written, mmap-stored or fallocated; the holes are free).
    ext: Ext,
    /// While a write runs: the pages that stores through a mapping were let into meanwhile. They stay charged when the write
    /// is cut off before them.
    stored: Option<Ext>,
    /// Inode-space bytes held by this inode's xattrs and symlink target.
    ibytes: u64,
    /// Serialises data writes, size changes, punch and fallocate of this inode (reads are lock-free).
    io: Arc<RwLock<()>>,
    opens: u32,
    pins: u32,
    /// memfd seals (F_SEAL_*); only an anonymous-file instance accepts them.
    seals: u32,
    /// memfd label (`/memfd:<name> (deleted)` for `/proc/self/exe`).
    mname: fscore::fast::MemfdName,
    /// Made by the kernel (devtmpfs): `k_remove` deletes only such an inode (Linux `dev_mynode`).
    kmade: bool,
    /// Its times are from before the wall clock was set and are shown with [`sched::early_stamp`], until somebody sets them.
    early: bool,
}

struct St {
    nodes: BTreeMap<u64, Node>,
    next_ino: u64,
    used: u64,
    max_pages: u64,
    max_inodes: u64,
    /// Inode-space bytes in use / allowed (0 = unlimited).
    ispace: u64,
    max_ispace: u64,
    /// `used` is also part of `mm::shmem::OTHER` and stays below its limit ([`MountOpts::shm`]).
    shm: bool,
}

const SEAL_SEAL: u32 = 1;
const SEAL_SHRINK: u32 = 2;
const SEAL_GROW: u32 = 4;
const SEAL_WRITE: u32 = 8;
const SEAL_FUTURE_WRITE: u32 = 0x10;
const SEAL_EXEC: u32 = 0x20;
const SEAL_KNOWN: u32 = 0x3f;

/// Sequence number of a directory's first name: the listing has `.` at cookie 0 and `..` at 1.
const FIRST_SEQ: u64 = 2;

fn gen_of(ino: u64) -> u32 { ((ino as u32) ^ ((ino >> 32) as u32)) | 1 }

impl St {
    /// `n` more pages in use.
    fn use_pages(&mut self, n: u64) {
        self.used += n;
        if self.shm { mm::shmem::OTHER.fetch_add(n as usize, Ordering::Relaxed); }
    }
    fn free_pages(&mut self, n: u64) {
        self.used -= n;
        if self.shm { mm::shmem::OTHER.fetch_sub(n as usize, Ordering::Relaxed); }
    }
    /// Pages that may still be charged: the instance's own size, and the shared-memory limit where that counts.
    fn room_pages(&self) -> u64 {
        let own = if self.max_pages == 0 { u64::MAX } else { self.max_pages.saturating_sub(self.used) };
        if self.shm { own.min(mm::shmem::room() as u64) } else { own }
    }
    fn mk(&mut self, mode: u32, parent: u64, uid: u32, gid: u32, rdev: u64) -> u64 {
        // The serial counter skips the reserved identity ranges of the VFS (pipes, tmpfs pool, console, vts, pty, block).
        if self.next_ino >= 0x3000_0000 && self.next_ino < 0x6000_0000 { self.next_ino = 0x6000_0000; }
        let ino = self.next_ino;
        self.next_ino += 1;
        self.mk_raw(ino, mode, parent, uid, gid, rdev)
    }
    fn mk_raw(&mut self, ino: u64, mode: u32, parent: u64, uid: u32, gid: u32, rdev: u64) -> u64 {
        let t = now();
        let attr = Attr { mode, nlink: if mode & S_IFMT == S_IFDIR { 2 } else { 1 }, uid, gid, rdev, blksize: 4096,
                          atime_ns: t, mtime_ns: t, ctime_ns: t, btime_ns: t, gen: gen_of(ino), ..Attr::default() };
        let dir = if mode & S_IFMT == S_IFDIR { Some(Box::new(Dir { next_seq: FIRST_SEQ, ..Dir::default() })) } else { None };
        self.nodes.insert(ino, Node { attr, parent, link: Vec::new(), dir, xattrs: BTreeMap::new(), ubytes: 0,
                                      ext: Ext::default(), stored: None, ibytes: 0, io: Arc::new(RwLock::new(())), opens: 0, pins: 0, seals: 0, mname: None, kmade: false, early: false });
        ino
    }
    fn attr_of(&self, ino: u64) -> Option<Attr> {
        let n = self.nodes.get(&ino)?;
        let mut a = n.attr;
        if a.kind() == S_IFREG { a.blocks = n.ext.n * 8; }
        if n.early { early_times(&mut a); }
        // Said here, the attributes are cached as they are; else every first use of an inode asks for the ACL as well.
        if n.xattrs.is_empty() { a.attributes |= ATTR_NO_ACL; }
        Some(a)
    }
    /// The times of an early node change without a call when the clock is set: not kept for long before that.
    fn attr_ttl(&self, ino: u64) -> u64 {
        if self.nodes.get(&ino).is_some_and(|n| n.early) && !sched::clock_was_set() { 1_000_000_000 } else { TTL_FOREVER }
    }
    fn entry(&self, ino: u64) -> Entry {
        let a = self.attr_of(ino).unwrap_or_default();
        Entry { ino: Ino(ino), gen: Gen(a.gen), attr: a, entry_ttl_ns: TTL_FOREVER, attr_ttl_ns: self.attr_ttl(ino) }
    }
    fn dir(&self, d: Ino) -> R<&Dir> {
        let n = self.nodes.get(&d.0).ok_or(ESTALE)?;
        n.dir.as_deref().ok_or(ENOTDIR)
    }
    fn add(&mut self, dir: u64, name: &[u8], ino: u64) {
        let d = self.nodes.get_mut(&dir).unwrap().dir.as_mut().unwrap();
        let seq = d.next_seq;
        d.next_seq += 1;
        let nm: Arc<[u8]> = Arc::from(name);
        d.names.insert(nm.clone(), (seq, ino));
        d.order.insert(seq, (nm, ino));
        self.ispace += DENT_COST + name.len() as u64;
    }
    fn del(&mut self, dir: u64, name: &[u8]) -> Option<u64> {
        let d = self.nodes.get_mut(&dir).unwrap().dir.as_mut().unwrap();
        let (seq, ino) = d.names.remove(name)?;
        d.order.remove(&seq);
        self.ispace = self.ispace.saturating_sub(DENT_COST + name.len() as u64);
        Some(ino)
    }
    fn touch_dir(&mut self, dir: u64) {
        let t = now();
        let a = &mut self.nodes.get_mut(&dir).unwrap().attr;
        a.mtime_ns = t; a.ctime_ns = t;
    }
    fn is_ancestor(&self, anc: u64, mut d: u64) -> bool {
        loop {
            if d == anc { return true; }
            let p = match self.nodes.get(&d) { Some(n) => n.parent, None => return false };
            if p == d { return false; }
            d = p;
        }
    }
    fn room_inode(&self) -> R<()> {
        if self.max_inodes != 0 && self.nodes.len() as u64 >= self.max_inodes { Err(ENOSPC) } else { Ok(()) }
    }
    fn room_ispace(&self, cost: u64) -> R<()> {
        if self.max_ispace != 0 && self.ispace.saturating_add(cost) > self.max_ispace { Err(ENOSPC) } else { Ok(()) }
    }
    /// Hold `delta` more (or fewer) inode-space bytes for `ino`.
    fn icharge(&mut self, ino: u64, delta: i64) {
        let Some(n) = self.nodes.get_mut(&ino) else { return };
        if delta >= 0 { self.ispace += delta as u64; n.ibytes += delta as u64; }
        else { let d = (-delta) as u64; self.ispace = self.ispace.saturating_sub(d); n.ibytes = n.ibytes.saturating_sub(d); }
    }
    /// Remove `ino` when nothing names or holds it. Returns the page-cache key to drop.
    fn reap(&mut self, ino: u64) -> Option<u64> {
        let n = self.nodes.get(&ino)?;
        if n.attr.nlink != 0 || n.opens != 0 || n.pins != 0 || ino == 1 { return None; }
        let n = self.nodes.remove(&ino)?;
        self.free_pages(n.ext.n);
        self.ispace = self.ispace.saturating_sub(n.ibytes);
        if n.attr.kind() == S_IFREG { Some(ino) } else { None }
    }
    fn drop_link(&mut self, ino: u64, was_dir: bool) -> Option<u64> {
        let n = self.nodes.get_mut(&ino)?;
        if was_dir { n.attr.nlink = 0; } else { n.attr.nlink = n.attr.nlink.saturating_sub(1); }
        n.attr.ctime_ns = now();
        self.reap(ino)
    }
    /// Charge every page of `[p0, p1]` (fallocate): ENOSPC charges nothing. Extent arithmetic, so a
    /// range of 2^60 pages costs the same as one page (and never loops).
    fn charge_all(&mut self, ino: u64, p0: u64, p1: u64) -> R<()> {
        let room = self.room_pages();
        let n = self.nodes.get(&ino).ok_or(ESTALE)?;
        let mut need = 0u64;
        let mut p = p0;
        while let Some((a, b)) = n.ext.hole_from(p, p1) {
            need = need.saturating_add(b - a + 1);
            if need > room { return Err(ENOSPC); }
            if b >= p1 { break; }
            p = b + 1;
        }
        let n = self.nodes.get_mut(&ino).unwrap();
        let mut p = p0;
        while let Some((a, b)) = n.ext.hole_from(p, p1) {
            n.ext.insert(a, b);
            if b >= p1 { break; }
            p = b + 1;
        }
        self.use_pages(need);
        Ok(())
    }
    /// Charge pages `[p0, p1]` until the limit: returns (newly charged extents, last page of the
    /// leading run that is now charged).
    fn charge_upto(&mut self, ino: u64, p0: u64, p1: u64) -> (Vec<(u64, u64)>, Option<u64>) {
        let (room, mut taken) = (self.room_pages(), 0u64);
        let Some(n) = self.nodes.get_mut(&ino) else { return (Vec::new(), None) };
        let mut newly = Vec::new();
        let mut last = None;
        let mut p = p0;
        while p <= p1 {
            match n.ext.hole_from(p, p1) {
                None => { last = Some(p1); break; }
                Some((a, b)) => {
                    if a > p { last = Some(a - 1); }
                    let want = b - a + 1;
                    let take = want.min(room - taken);
                    if take > 0 {
                        n.ext.insert(a, a + take - 1);
                        taken += take;
                        newly.push((a, a + take - 1));
                        last = Some(a + take - 1);
                    }
                    if take < want { break; }
                    p = b + 1;
                }
            }
        }
        self.use_pages(taken);
        (newly, last)
    }
    fn uncharge_ranges(&mut self, ino: u64, ranges: &[(u64, u64)]) {
        if let Some(n) = self.nodes.get_mut(&ino) {
            let gone = ranges.iter().map(|&(a, b)| n.ext.remove(a, b)).sum();
            self.free_pages(gone);
        }
    }
}

/// Bits `a..=b` (both below 64).
fn bits(a: u64, b: u64) -> u64 { (u64::MAX >> (63 - (b - a))) << a }

fn check_name(name: &[u8]) -> R<()> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') { return Err(EINVAL); }
    if name.len() > NAME_MAX { return Err(ENAMETOOLONG); }
    Ok(())
}

pub struct MemFs {
    st: Mutex<St>,
    port: AtomicU32,
    ro: AtomicBool,
    /// Anonymous-file instance (memfd): its files take seals.
    anon: AtomicBool,
    sb: Once<SbId>,
    maps: Mappings,
}

impl MemFs {
    pub fn new(o: &MountOpts, uid: u32, gid: u32) -> Arc<MemFs> {
        let ram = mm::buddy::total_pages() as u64;
        let mut st = St { nodes: BTreeMap::new(), next_ino: 1, used: 0,
                          max_pages: o.size_pages.unwrap_or(ram / 2), max_inodes: o.nr_inodes.unwrap_or(ram / 2),
                          ispace: 0, max_ispace: 0, shm: o.shm };
        st.max_ispace = st.max_inodes.saturating_mul(INODE_COST);
        let mode = S_IFDIR | o.mode.unwrap_or(0o1777) as u32;
        let r = st.mk(mode, 1, uid, gid, 0);
        debug_assert_eq!(r, 1);
        Arc::new(MemFs { st: Mutex::new(st), port: AtomicU32::new(0), ro: AtomicBool::new(false), anon: AtomicBool::new(false), sb: Once::new(), maps: Mappings::counted() })
    }
    /// Make a node; `open`: with one open of it already counted, as `open` does.
    fn make(&self, dir: Ino, name: &[u8], n: NewNode<'_>, mode: u32, cx: &Cx, open: bool) -> R<(Entry, PostAttrs)> {
        self.rw()?;
        if !matches!(n, NewNode::Tmpfile) { check_name(name)?; }
        self.make_in(&mut self.st.lock_keyed(&ST), dir, name, n, mode, cx, open)
    }
    /// A new memfd, open once.
    fn make_memfd(&self, mode: u32, label: fscore::fast::MemfdName, seals: u32, cx: &Cx) -> R<Ino> {
        self.rw()?;
        let mut s = self.st.lock_keyed(&ST);
        let ino = self.make_in(&mut s, Ino(1), b"", NewNode::Tmpfile, mode, cx, true)?.0.ino;
        if let Some(n) = s.nodes.get_mut(&ino.0) { n.mname = label; n.seals = seals; }
        Ok(ino)
    }
    fn make_in(&self, s: &mut St, dir: Ino, name: &[u8], n: NewNode<'_>, mode: u32, cx: &Cx, open: bool) -> R<(Entry, PostAttrs)> {
        if !matches!(n, NewNode::Tmpfile) && s.dir(dir)?.names.contains_key(name) { return Err(EEXIST); }
        if matches!(n, NewNode::Tmpfile) { s.dir(dir)?; }
        s.room_inode()?;
        let extra = if let NewNode::Symlink(t) = &n { t.len() as u64 } else { 0 };
        s.room_ispace(if matches!(n, NewNode::Tmpfile) { 0 } else { DENT_COST + name.len() as u64 + extra })?;
        let (fmt, rdev) = match &n {
            NewNode::Reg | NewNode::Tmpfile => (S_IFREG, 0),
            NewNode::Dir => (S_IFDIR, 0),
            NewNode::Symlink(_) => (S_IFLNK, 0),
            NewNode::Chr(r) => (S_IFCHR, *r),
            NewNode::Blk(r) => (S_IFBLK, *r),
            NewNode::Fifo => (S_IFIFO, 0),
            NewNode::Sock => (S_IFSOCK, 0),
            NewNode::Whiteout => (S_IFCHR, 0),
        };
        if fmt == S_IFREG && s.next_ino >= KEY_LIMIT { return Err(ENOSPC); }
        let (rm, um) = xattr::unpack_create_mode(mode as u64);
        let (pmode, pgid, dacl) = {
            let p = &s.nodes[&dir.0];
            (p.attr.mode, p.attr.gid, if p.xattrs.is_empty() { None } else { p.xattrs.get(&(3, b"posix_acl_default".to_vec())).cloned() })
        };
        let is_dir = fmt == S_IFDIR;
        let cr = if fmt == S_IFLNK { None } else { Some(xattr::acl_create(dacl.as_deref(), rm, um, is_dir)) };
        let perm = match &cr { Some(c) => c.mode as u32, None => 0o777 };
        let mut gid = cx.fsgid;
        let mut perm = perm;
        if pmode & 0o2000 != 0 { gid = pgid; if is_dir { perm |= 0o2000; } }
        let perm = cx.strip_sgid(fmt | perm, pmode, pgid) & 0o7777;
        let ino = s.mk(fmt | perm, dir.0, cx.fsuid, gid, rdev);
        if let Some(c) = &cr {
            let nn = s.nodes.get_mut(&ino).unwrap();
            let mut cost = 0u64;
            if c.access_len > 0 { nn.xattrs.insert((3, b"posix_acl_access".to_vec()), c.access[..c.access_len].to_vec()); cost += XATTR_COST + 16 + c.access_len as u64; }
            if c.inherit_default { if let Some(d) = &dacl { nn.xattrs.insert((3, b"posix_acl_default".to_vec()), d.clone()); cost += XATTR_COST + 17 + d.len() as u64; } }
            s.icharge(ino, cost as i64);
        }
        if let NewNode::Symlink(t) = n {
            let nd = s.nodes.get_mut(&ino).unwrap();
            nd.link = t.to_vec();
            nd.attr.size = t.len() as u64;
            s.icharge(ino, t.len() as i64);
        }
        let mut pa = PostAttrs::NONE;
        if matches!(n, NewNode::Tmpfile) {
            s.nodes.get_mut(&ino).unwrap().attr.nlink = 0;
        } else {
            s.add(dir.0, name, ino);
            if is_dir { s.nodes.get_mut(&dir.0).unwrap().attr.nlink += 1; }
            s.touch_dir(dir.0);
            pa.dir = s.attr_of(dir.0);
        }
        if open { if let Some(n) = s.nodes.get_mut(&ino) { n.opens += 1; } }
        Ok((s.entry(ino), pa))
    }
    pub fn set_port(&self, p: u32) { self.port.store(p, Ordering::Relaxed); }
    /// A read-only mount refuses every mutation with EROFS (`ro` mount flag, remount).
    fn rw(&self) -> R<()> { if self.ro.load(Ordering::Relaxed) { Err(EROFS) } else { Ok(()) } }
    fn sbid(&self) -> Option<SbId> {
        if let Some(s) = self.sb.get() { return Some(*s); }
        let p = self.port.load(Ordering::Relaxed);
        if p == 0 { return None; }
        let s = fscore::fast::sb_bound(p)?;
        self.sb.call_once(|| s);
        Some(s)
    }
    fn fm(&self) -> Option<Fm<'_>> {
        Some(Fm { store: &MEMSTORE, aops: self, maps: &self.maps, sb: self.sbid()?, policy: WritePolicy::Memory })
    }
    fn key(&self, ino: u64) -> Option<u64> { fscore::fast::key_of(self.sbid()?, ino) }
    /// Free the pages of inodes that are gone. The CPU is given up now and then where the caller holds no lock; nobody else
    /// knows the pages, so a kill waits.
    fn drop_keys(&self, keys: &[u64]) {
        let _run = sched::ksync::must_finish();
        for &i in keys { if let Some(k) = self.key(i) { mm::pagecache::drop_file_paced(k); } }
    }
    fn io_of(&self, ino: Ino) -> R<Arc<RwLock<()>>> {
        self.st.lock_keyed(&ST).nodes.get(&ino.0).map(|n| n.io.clone()).ok_or(ESTALE)
    }
    /// Mappings (pins) of any inode of this filesystem.
    fn pins_total(&self) -> u64 { self.st.lock_keyed(&ST).nodes.values().map(|n| n.pins as u64).sum() }
    /// Apply `size=`/`nr_inodes=` of a remount (Linux `shmem_reconfigure`): a limit below the current
    /// use is EINVAL, and an unlimited mount cannot be limited retroactively.
    fn reconfigure_opts(&self, o: &MountOpts) -> R<()> {
        let mut s = self.st.lock_keyed(&ST);
        if let Some(sz) = o.size_pages {
            if sz != 0 && s.max_pages == 0 { return Err(EINVAL); }
            if sz != 0 && sz < s.used { return Err(EINVAL); }
        }
        if let Some(n) = o.nr_inodes {
            if n != 0 && s.max_inodes == 0 { return Err(EINVAL); }
            if n != 0 && n < s.nodes.len() as u64 { return Err(EINVAL); }
            if n != 0 && n.saturating_mul(INODE_COST) < s.ispace { return Err(EINVAL); }
        }
        if let Some(sz) = o.size_pages { s.max_pages = sz; }
        if let Some(n) = o.nr_inodes { s.max_inodes = n; s.max_ispace = n.saturating_mul(INODE_COST); }
        Ok(())
    }
    /// A shared mapping stores into page `pg` of `ino`: charge it (a page past EOF or past `size=`
    /// is SIGBUS), so `st_blocks`, SEEK_DATA and `statfs` see mapped writes. F_SEAL_FUTURE_WRITE does not concern a
    /// mapping that exists: `deny_map` kept every later one from being writable.
    fn page_mkwrite(&self, ino: u64, pg: u64) -> bool {
        if self.ro.load(Ordering::Relaxed) { return false; }
        let mut s = self.st.lock_keyed(&ST);
        match s.nodes.get(&ino) { Some(n) if n.seals & SEAL_WRITE == 0 && pg.saturating_mul(PG) < n.attr.size => {}, _ => return false }
        if s.charge_all(ino, pg, pg).is_err() { return false; }
        if let Some(t) = s.nodes.get_mut(&ino).and_then(|n| n.stored.as_mut()) { t.cover(pg, pg); }
        true
    }
    /// Which of the `n` pages from `pg` on may a write fault next to them map writable (bit 0: `pg`)? Those already charged.
    /// A memfd's whole window is charged at once, as far as the limit allows: its pages are in the cache already, nobody
    /// looks for holes in it by name, and one fault then serves the window (Linux does the same with large folios).
    /// The second value: something was charged.
    fn pages_wnear(&self, ino: u64, pg: u64, n: usize) -> (u64, bool) {
        if self.ro.load(Ordering::Relaxed) || n == 0 { return (0, false); }
        let mut s = self.st.lock_keyed(&ST);
        let Some(nd) = s.nodes.get(&ino) else { return (0, false) };
        if nd.seals & SEAL_WRITE != 0 || pg.saturating_mul(PG) >= nd.attr.size { return (0, false); }
        let last = (pg + n.min(64) as u64 - 1).min((nd.attr.size - 1) / PG);
        if nd.stored.is_none() && nd.ext.hole_from(pg, last).is_none() { return (bits(0, last - pg), false); }
        let before = s.used;
        if self.anon.load(Ordering::Relaxed) { let _ = s.charge_all(ino, pg, last); } // ENOSPC charges nothing
        let charged = s.used != before;
        let Some(nd) = s.nodes.get_mut(&ino) else { return (0, charged) };
        let mut may = 0u64;
        let mut p = pg;
        while p <= last {
            let (to, next) = match nd.ext.hole_from(p, last) { None => (last + 1, last + 1), Some((a, b)) => (a, b + 1) };
            if to > p {
                may |= bits(p - pg, to - 1 - pg);
                if let Some(t) = nd.stored.as_mut() { t.cover(p, to - 1); }
            }
            p = next;
        }
        (may, charged)
    }
    /// Pages in use (statfs, tests).
    pub fn used_pages(&self) -> u64 { self.st.lock_keyed(&ST).used }

    fn size_and_reg(&self, ino: Ino) -> R<(u64, bool)> {
        let s = self.st.lock_keyed(&ST);
        let n = s.nodes.get(&ino.0).ok_or(ESTALE)?;
        Ok((n.attr.size, n.attr.kind() == S_IFREG))
    }

    /// Positional read of regular file `ino` (also the page-fault and exec fill).
    pub fn read_ino(&self, ino: Ino, off: u64, dst: *mut u8, len: usize) -> R<usize> {
        let (size, reg) = self.size_and_reg(ino)?;
        if !reg { return Err(if self.st.lock_keyed(&ST).nodes.get(&ino.0).map_or(false, |n| n.dir.is_some()) { EISDIR } else { EINVAL }); }
        if len == 0 || off >= size { return Ok(0); }
        let fm = self.fm().ok_or(EIO)?;
        let r = filemap::read(&fm, ino, size, off, dst, len);
        if r < 0 { Err(Errno((-r) as i32)) } else { Ok(r as usize) }
    }

    /// A write that finds no memory waits for the OOM killer with NO lock held (the inode `io` lock is a spin
    /// RwLock: sleeping under it would park the holder behind its own spinners). Bounded to ~5 s; a fatal
    /// signal or no victim gives up with ENOMEM. `write_once` leaves no reservation behind on failure.
    ///
    /// Nor is a page of the source brought in under that lock (it may be a mapped file whose filesystem sleeps): when
    /// `write_once` stops at an absent page, the next bytes go through a buffer on the stack, filled with no lock held.
    /// That is always progress, however often the page leaves again. The callers prefault the source, so it is rare; only
    /// then can another write of the file come in between. The same holds for a page that another task is filling and does
    /// not finish at once (EAGAIN of `write_once`): the wait for it is here, with no lock held.
    fn write_at(&self, ino: Ino, off: u64, src: *const u8, len: usize, cx: &Cx, append: bool) -> R<(usize, u64)> {
        let mut w = fscore::kstore::OomWait::new();
        let mut done = 0usize;
        let mut at = off;
        // Returned offset: such that offset + count is the end of what was written last.
        let ret = |done: usize, at: u64| Ok((done, at.wrapping_sub(done as u64)));
        loop {
            // SAFETY: `done <= len`.
            let (n, want) = match self.write_once(ino, at, unsafe { src.add(done) }, len - done, cx, append) {
                Ok((n, o, want)) => { at = o + n as u64; done += n; (n, want) }
                Err(e) if e == ENOMEM && done == 0 && w.again() => continue,
                Err(e) if e == EAGAIN && !MEMSTORE.fatal() => { MEMSTORE.wait(); continue; }
                Err(e) if e == EFAULT => (0, 1),
                Err(e) => return if done > 0 { ret(done, at) } else { Err(e) },
            };
            if n == want || done == len { return ret(done, at); } // all, or cut at the size limit
            let mut b = core::mem::MaybeUninit::<[u8; 4096]>::uninit();
            let p = b.as_mut_ptr() as *mut u8;
            let k = (len - done).min(4096);
            let k = k - MEMSTORE.copy_from(p, unsafe { src.add(done) }, k);
            if k == 0 { return if done > 0 { ret(done, at) } else { Err(EFAULT) }; }
            loop {
                match self.write_once(ino, at, p, k, cx, append) {
                    Ok((n, o, _)) => { at = o + n as u64; done += n; if n < k || done == len { return ret(done, at); } break; }
                    Err(e) if e == ENOMEM && done == 0 && w.again() => {}
                    Err(e) if e == EAGAIN && !MEMSTORE.fatal() => MEMSTORE.wait(),
                    Err(e) => return if done > 0 { ret(done, at) } else { Err(e) },
                }
            }
        }
    }

    /// One write under the inode's `io` lock: (bytes that landed, where, bytes that fit under the size limit). Fewer than fit:
    /// the source has an absent page there, or memory ran out.
    fn write_once(&self, ino: Ino, off: u64, src: *const u8, len: usize, cx: &Cx, append: bool) -> R<(usize, u64, usize)> {
        self.rw()?;
        let io = self.io_of(ino)?;
        let _io = io.write();
        let mut len = len;
        // Reserve: size check, page charge (a write that does not fit entirely is cut at the limit).
        let (old, off, newly) = {
            let mut s = self.st.lock_keyed(&ST);
            let n = s.nodes.get(&ino.0).ok_or(ESTALE)?;
            if n.attr.kind() != S_IFREG { return Err(if n.dir.is_some() { EISDIR } else { EINVAL }); }
            if ino.0 >= KEY_LIMIT { return Err(EIO); }
            let old = n.attr.size;
            let off = if append { old } else { off };
            if len == 0 { return Ok((0, off, 0)); }
            let end = off.checked_add(len as u64).filter(|&e| e <= i64::MAX as u64).ok_or(EFBIG)?;
            if n.seals & (SEAL_WRITE | SEAL_FUTURE_WRITE) != 0 || (n.seals & SEAL_GROW != 0 && end > old) { return Err(EPERM); }
            let (p0, p1) = (off / PG, (end - 1) / PG);
            let (newly, last) = s.charge_upto(ino.0, p0, p1);
            let Some(last) = last else { return Err(ENOSPC) };
            if last < p1 { len = (((last + 1) * PG).saturating_sub(off)) as usize; }
            if len == 0 { s.uncharge_ranges(ino.0, &newly); return Err(ENOSPC); }
            let end = off + len as u64;
            if let Some(n) = s.nodes.get_mut(&ino.0) {
                n.stored = Some(Ext::default());
                if append { n.attr.size = end.max(old); } // reserve the tail for racing appenders
            }
            (old, off, newly)
        };
        let fm = match self.fm() { Some(f) => f, None => {
            let mut s = self.st.lock_keyed(&ST);
            if let Some(n) = s.nodes.get_mut(&ino.0) { n.stored = None; }
            s.uncharge_ranges(ino.0, &newly);
            return Err(EIO);
        } };
        let r = filemap::write(&fm, ino, cx, old, off, src, len);
        let done = if r > 0 { r as u64 } else { 0 };
        let mut rolled_back = false;
        // The page where the copy stopped may be dirty though nothing of it counts (`pagecache::write_with`): it stays charged.
        let stop = (off + done) / PG;
        let stopped_dirty = done < len as u64 && fm.key(ino).and_then(|k| mm::pagecache::first_dirty(k, stop)) == Some(stop);
        let mut s = self.st.lock_keyed(&ST);
        // Give back the pages past what landed. Not those a store was let into meanwhile: it found its page charged by this
        // write and asked for nothing, and a dirty page without a charge reads as a hole (SEEK_DATA) and escapes the size limit.
        let mut stored = s.nodes.get_mut(&ino.0).and_then(|n| n.stored.take()).unwrap_or_default();
        if stopped_dirty { stored.cover(stop, stop); }
        // The pages of a reserved tail that never landed go, dirty or not.
        let cut = append && done < len as u64 && s.nodes.get(&ino.0).is_some_and(|n| n.attr.size == off + len as u64);
        let eof = if cut { old.max(off + done).div_ceil(PG) } else { u64::MAX };
        let landed = if done == 0 { 0 } else { (off + done - 1) / PG + 1 }; // first page past it
        let mut back: Vec<(u64, u64)> = Vec::new();
        for &(a, b) in &newly {
            let mut p = a.max(landed);
            while p <= b {
                if p >= eof { back.push((p, b)); break; }
                let Some((x, y)) = stored.hole_from(p, b.min(eof - 1)) else { if b < eof { break; } p = eof; continue; };
                back.push((x, y));
                p = y + 1;
            }
        }
        s.uncharge_ranges(ino.0, &back);
        let reaped = !s.nodes.contains_key(&ino.0);
        if let Some(n) = s.nodes.get_mut(&ino.0) {
            let t = now();
            if r > 0 {
                if off + done > n.attr.size { n.attr.size = off + done; }
                n.attr.mtime_ns = t; n.attr.ctime_ns = t;
            }
            if cut {
                n.attr.size = old.max(off + done); // the rest of the reserved tail never landed
                rolled_back = true;
            }
        }
        drop(s);
        // A reader may have told the cache the reserved size meanwhile, and cached zero pages there.
        if rolled_back { filemap::truncate(&fm, ino, old.max(off + done)); }
        if reaped { self.drop_keys(&[ino.0]); } // never leave pages cached under a reaped inode's key
        if r < 0 { return Err(Errno((-r) as i32)); }
        Ok((r as usize, off, len))
    }

    /// Drop the whole pages of `[off, off+len)` (and zero the partial edges that hold data). The
    /// caller (the kernel) drops the range from every mapping afterwards. Waits as `write_at` does: with no lock held,
    /// then from the start (what was zeroed already stays zero).
    fn punch(&self, ino: Ino, off: u64, len: u64) -> R<()> {
        let mut w = fscore::kstore::OomWait::new();
        loop {
            match self.punch_once(ino, off, len) {
                Err(e) if e == EAGAIN && !MEMSTORE.fatal() => MEMSTORE.wait(),
                Err(e) if e == ENOMEM && w.again() => {}
                r => return r,
            }
        }
    }
    /// Take the pages `[first, last]` of `ino` and their charge away; `drop_pages` takes a range out of the cache. The caller
    /// holds the inode's `io` lock for writing.
    ///
    /// The charge goes first: a store fault takes a dirty page for charged and does not ask, so no dirty page may stay behind
    /// without one. A store that is let in between the two steps charges its page and then loses it, so what was charged
    /// meanwhile is taken away again, with its pages, until nothing came in between. A store let in after that keeps both (one
    /// let in before finds its frame gone and asks again).
    fn punch_pages(&self, ino: u64, first: u64, last: u64, mut drop_pages: impl FnMut(u64, u64)) {
        // Threads that store into the range without end must not keep the caller here. What is left charged after that is only
        // counted too high, until the next punch, truncate or the file's end.
        const ROUNDS: usize = 8;
        let mut gone: Vec<(u64, u64)> = alloc::vec![(first, last)];
        for round in 0..=ROUNDS {
            {
                let mut s = self.st.lock_keyed(&ST);
                let Some(n) = s.nodes.get_mut(&ino) else { return };
                if round > 0 {
                    let came = n.stored.take().unwrap_or_default();
                    gone = came.m.range(..=last).filter(|(_, &e)| e >= first).map(|(&a, &e)| (a.max(first), e.min(last))).collect();
                    if gone.is_empty() || round == ROUNDS { return; }
                }
                n.stored = Some(Ext::default());
                s.uncharge_ranges(ino, &gone);
            }
            for &(a, b) in &gone { drop_pages(a, b); }
        }
    }
    fn punch_once(&self, ino: Ino, off: u64, len: u64) -> R<()> {
        let io = self.io_of(ino)?;
        let _io = io.write();
        let end = off.saturating_add(len);
        let first_full = (off + PG - 1) / PG;
        let last_full_excl = end / PG;
        let fm = self.fm().ok_or(EIO)?;
        let key = fm.key(ino).ok_or(EIO)?;
        let (head, tail, size) = {
            let s = self.st.lock_keyed(&ST);
            let n = s.nodes.get(&ino.0).ok_or(ESTALE)?;
            // Under the inode's lock, as no seal lands while it is held.
            if fscore::fast::seals_deny_fallocate(n.seals, true, 0, 0) { return Err(EPERM); }
            let size = n.attr.size;
            let end = end.min(size);
            let head = if off % PG != 0 && off < end && n.ext.contains(off / PG) {
                Some((off, (end.min(first_full * PG)) - off))
            } else { None };
            let tail = if end % PG != 0 && end / PG >= first_full && end > off && n.ext.contains(end / PG) {
                Some((end / PG * PG, end - end / PG * PG))
            } else { None };
            (head, tail, size)
        };
        let zeros = [0u8; 4096];
        let cx = Cx::root();
        for (o, l) in [head, tail].into_iter().flatten() {
            let mut done = 0u64;
            while done < l {
                let n = (l - done).min(4096);
                let r = filemap::write(&fm, ino, &cx, size, o + done, zeros.as_ptr(), n as usize);
                if r < 0 { return Err(Errno((-r) as i32)); }
                if r == 0 { return Err(EIO); }
                done += r as u64;
            }
        }
        if last_full_excl > first_full {
            self.punch_pages(ino.0, first_full, last_full_excl - 1, |a, b| { MEMSTORE.invalidate_range(key, a, b); });
        }
        if let Some(n) = self.st.lock_keyed(&ST).nodes.get_mut(&ino.0) { let t = now(); n.attr.mtime_ns = t; n.attr.ctime_ns = t; }
        Ok(())
    }
}

impl SuperOps for MemFs {
    fn info(&self) -> FsInfo {
        FsInfo { magic: MAGIC, name: "tmpfs", features: FsFeatures(FsFeatures::XATTR | FsFeatures::ACL | FsFeatures::PUNCH | FsFeatures::BIGINO),
                 wpolicy: WritePolicy::Memory, blksize: 4096, max_file: i64::MAX as u64, time_gran_ns: 1, name_max: NAME_MAX as u32 }
    }
    fn root(&self) -> Ino { Ino(1) }
    fn statfs(&self) -> R<StatFs> {
        let s = self.st.lock_keyed(&ST);
        let mut f = StatFs { magic: MAGIC, bsize: 4096, frsize: 4096, namelen: NAME_MAX as u32, ..StatFs::default() };
        if s.max_pages != 0 { f.blocks = s.max_pages; f.bfree = s.max_pages.saturating_sub(s.used); f.bavail = f.bfree; }
        if s.max_inodes != 0 { f.files = s.max_inodes; f.ffree = s.max_inodes.saturating_sub(s.nodes.len() as u64); }
        Ok(f)
    }
    fn sync_fs(&self, _wait: bool) -> R<()> { Ok(()) }
    fn reconfigure(&self, ctx: &FsContext) -> R<()> {
        self.reconfigure_opts(&parse_opts(&ctx.data_string())?)
    }
    fn iget(&self, ino: Ino, gen: Gen) -> R<Attr> {
        let s = self.st.lock_keyed(&ST);
        let a = s.attr_of(ino.0).ok_or(ESTALE)?;
        if a.gen != gen.0 { return Err(ESTALE); }
        Ok(a)
    }
    fn trait_mutations(&self) -> bool { true }
}

impl MemFs {
    fn xattr_drop(&self, ino: Ino, ns: XattrNs, name: &[u8], seen: &SetAttr) -> R<()> {
        self.rw()?;
        let mut s = self.st.lock_keyed(&ST);
        let n = s.nodes.get_mut(&ino.0).ok_or(ESTALE)?;
        if !seen.same(n.attr.uid, n.attr.gid, n.attr.mode) { return Err(EAGAIN); }
        let key = (ns_idx(ns), name.to_vec());
        let v = n.xattrs.remove(&key).ok_or(ENODATA)?;
        if ns == XattrNs::User { n.ubytes -= v.len() + key.1.len(); }
        n.attr.ctime_ns = now();
        s.icharge(ino.0, -((XATTR_COST + (v.len() + key.1.len()) as u64) as i64));
        Ok(())
    }
}
impl InodeOps for MemFs {
    fn lookup(&self, dir: Ino, name: &[u8], _cx: &Cx) -> R<Entry> {
        let s = self.st.lock_keyed(&ST);
        let d = s.dir(dir)?;
        let (_, ino) = d.names.get(name).ok_or(ENOENT)?;
        Ok(s.entry(*ino))
    }
    fn getattr(&self, ino: Ino) -> R<Attr> { self.st.lock_keyed(&ST).attr_of(ino.0).ok_or(ESTALE) }
    fn getattr_ttl(&self, ino: Ino) -> R<(Attr, u64)> {
        let s = self.st.lock_keyed(&ST);
        Ok((s.attr_of(ino.0).ok_or(ESTALE)?, s.attr_ttl(ino.0)))
    }
    fn setattr(&self, ino: Ino, sa: &SetAttr, _cx: &Cx) -> R<Attr> {
        self.rw()?;
        let io = self.io_of(ino)?;
        let _io = if sa.mask & sa::SIZE != 0 { Some(io.write()) } else { None };
        let mut shrink: Option<u64> = None;
        let mut grown = false;
        let a = {
            let mut s = self.st.lock_keyed(&ST);
            let t = now();
            let n = s.nodes.get(&ino.0).ok_or(ESTALE)?;
            if !sa.same(n.attr.uid, n.attr.gid, n.attr.mode) { return Err(EAGAIN); }
            if sa.mask & sa::SIZE != 0 {
                match n.attr.kind() { S_IFREG => {}, S_IFDIR => return Err(EISDIR), _ => return Err(EINVAL) }
                if sa.size > i64::MAX as u64 { return Err(EFBIG); }
            }
            let old = n.attr.size;
            if sa.mask & sa::SIZE != 0 && n.seals != 0 && ((sa.size < old && n.seals & SEAL_SHRINK != 0) || (sa.size > old && n.seals & SEAL_GROW != 0) || (sa.size != old && n.seals & SEAL_WRITE != 0)) { return Err(EPERM); }
            if sa.mask & sa::MODE != 0 && n.seals & SEAL_EXEC != 0 && (n.attr.mode ^ sa.mode) & 0o111 != 0 { return Err(EPERM); }
            let first_gone = (sa.size + PG - 1) / PG;
            if sa.mask & sa::SIZE != 0 && sa.size < old {
                let nn = s.nodes.get_mut(&ino.0).unwrap();
                let gone = nn.ext.remove(first_gone, u64::MAX);
                s.free_pages(gone);
            }
            let n = s.nodes.get_mut(&ino.0).unwrap();
            if sa.mask & sa::SIZE != 0 {
                if sa.size < old { shrink = Some(sa.size); } else if sa.size > old { grown = true; }
                n.attr.size = sa.size;
                if sa.size != old { n.attr.mtime_ns = t; }
            }
            if sa.mask & sa::MODE != 0 {
                n.attr.mode = (n.attr.mode & S_IFMT) | (sa.mode & 0o7777);
                if let Some(v) = n.xattrs.get_mut(&(3, b"posix_acl_access".to_vec())) { xattr::acl_chmod_rewrite(v, (sa.mode & 0o7777) as u16); }
            }
            // A chown drops the set-id bits and the file capabilities of the inode as it is in this hold (Linux `notify_change`
            // under the inode lock). After the mode: one that comes with the owner may be from an earlier look, and must not
            // bring a bit back or leave one that a chmod set since.
            let chown = sa.mask & (sa::UID | sa::GID) != 0;
            let mut uncharge = 0i64;
            if chown && n.attr.kind() != S_IFDIR {
                n.attr.mode &= if n.attr.mode & 0o2010 == 0o2010 { !0o6000 } else { !0o4000 };
                let key = (ns_idx(XattrNs::Security), b"capability".to_vec());
                if let Some(v) = n.xattrs.remove(&key) { uncharge = (XATTR_COST + (v.len() + key.1.len()) as u64) as i64; }
            }
            if sa.mask & sa::UID != 0 { n.attr.uid = sa.uid; }
            if sa.mask & sa::GID != 0 { n.attr.gid = sa.gid; }
            if n.early && sa.mask & (sa::ATIME | sa::MTIME) != 0 { early_times(&mut n.attr); n.early = false; }
            if sa.mask & sa::ATIME != 0 { n.attr.atime_ns = sa.atime_ns; }
            if sa.mask & sa::ATIME_NOW != 0 { n.attr.atime_ns = t; }
            if sa.mask & sa::MTIME != 0 { n.attr.mtime_ns = sa.mtime_ns; }
            if sa.mask & sa::MTIME_NOW != 0 { n.attr.mtime_ns = t; }
            n.attr.ctime_ns = if sa.mask & sa::CTIME != 0 { sa.ctime_ns } else { t };
            if uncharge != 0 { s.icharge(ino.0, -uncharge); }
            s.attr_of(ino.0).unwrap()
        };
        if let Some(fm) = self.fm() {
            if let Some(sz) = shrink { filemap::truncate(&fm, ino, sz); }
            else if grown { if let Some(k) = fm.key(ino) { MEMSTORE.note_size(k, sa.size); } }
        }
        Ok(a)
    }
    fn readdir(&self, dir: Ino, cookie: u64, plus: bool, sink: &mut dyn DirSink) -> R<()> {
        let s = self.st.lock_keyed(&ST);
        let d = s.dir(dir)?;
        if cookie == 0 && !sink.push(b".", dir, DirKind::Dir, 1, None) { return Ok(()); }
        if cookie <= 1 && !sink.push(b"..", Ino(s.nodes.get(&dir.0).map_or(dir.0, |n| n.parent)), DirKind::Dir, FIRST_SEQ, None) { return Ok(()); }
        for (seq, (name, ino)) in d.order.range(cookie.max(FIRST_SEQ)..) {
            let ino = *ino;
            if plus {
                let e = s.entry(ino);
                let kind = DirKind::from_mode(e.attr.mode);
                if !sink.push(name, Ino(ino), kind, seq + 1, Some(e)) { break; }
            } else {
                let mode = s.nodes.get(&ino).map_or(0, |n| n.attr.mode);
                if !sink.push(name, Ino(ino), DirKind::from_mode(mode), seq + 1, None) { break; }
            }
        }
        Ok(())
    }
    fn readlink(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let s = self.st.lock_keyed(&ST);
        let n = s.nodes.get(&ino.0).ok_or(ESTALE)?;
        if n.attr.kind() != S_IFLNK { return Err(EINVAL); }
        out.extend_from_slice(&n.link);
        Ok(())
    }
    fn create(&self, dir: Ino, name: &[u8], n: NewNode<'_>, mode: u32, cx: &Cx) -> R<Entry> {
        self.create_x(dir, name, n, mode, cx).map(|r| r.0)
    }
    fn create_open_x(&self, dir: Ino, name: &[u8], mode: u32, _flags: u32, cx: &Cx) -> R<(Entry, Option<(Fh, OpenFlags)>, PostAttrs)> {
        self.make(dir, name, NewNode::Reg, mode, cx, true).map(|(e, pa)| (e, Some((Fh(1), OpenFlags(0))), pa))
    }
    fn create_x(&self, dir: Ino, name: &[u8], n: NewNode<'_>, mode: u32, cx: &Cx) -> R<(Entry, PostAttrs)> {
        self.make(dir, name, n, mode, cx, false)
    }
    fn link(&self, ino: Ino, dir: Ino, name: &[u8], cx: &Cx) -> R<Entry> {
        self.link_x(ino, dir, name, cx).map(|r| r.0)
    }
    fn link_x(&self, ino: Ino, dir: Ino, name: &[u8], _cx: &Cx) -> R<(Entry, PostAttrs)> {
        self.rw()?;
        check_name(name)?;
        let mut s = self.st.lock_keyed(&ST);
        if s.dir(dir)?.names.contains_key(name) { return Err(EEXIST); }
        s.room_ispace(DENT_COST + name.len() as u64)?;
        let t = now();
        let n = s.nodes.get_mut(&ino.0).ok_or(ESTALE)?;
        if n.dir.is_some() { return Err(EPERM); }
        if n.attr.nlink >= 65000 { return Err(EMLINK); }
        n.attr.nlink += 1;
        n.attr.ctime_ns = t;
        s.add(dir.0, name, ino.0);
        s.touch_dir(dir.0);
        let pa = PostAttrs { dir: s.attr_of(dir.0), ..PostAttrs::NONE };
        Ok((s.entry(ino.0), pa))
    }
    fn unlink(&self, dir: Ino, name: &[u8], rmdir: bool, cx: &Cx) -> R<()> {
        self.unlink_x(dir, name, rmdir, cx).map(|_| ())
    }
    fn unlink_x(&self, dir: Ino, name: &[u8], rmdir: bool, _cx: &Cx) -> R<PostAttrs> {
        self.rw()?;
        let (key, pa) = {
            let mut s = self.st.lock_keyed(&ST);
            let (_, ino) = *s.dir(dir)?.names.get(name).ok_or(ENOENT)?;
            let tgt = &s.nodes[&ino];
            let is_dir = tgt.dir.is_some();
            if rmdir {
                if !is_dir { return Err(ENOTDIR); }
                if !tgt.dir.as_ref().unwrap().names.is_empty() { return Err(ENOTEMPTY); }
            } else if is_dir {
                return Err(EISDIR);
            }
            s.del(dir.0, name);
            if is_dir { let d = &mut s.nodes.get_mut(&dir.0).unwrap().attr; d.nlink = d.nlink.saturating_sub(1); }
            s.touch_dir(dir.0);
            let key = s.drop_link(ino, is_dir);
            // The victim's attributes only while the inode survives (a remaining link or an open file).
            (key, PostAttrs { dir: s.attr_of(dir.0), dir2: None, victim: s.attr_of(ino).map(|a| (ino, a)) })
        };
        if let Some(k) = key { self.drop_keys(&[k]); }
        Ok(pa)
    }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> {
        self.rename_x(od, on, nd, nn, f, cx).map(|_| ())
    }
    fn rename_x(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<PostAttrs> {
        self.rw()?;
        check_name(nn)?;
        if f.0 & !(RenameFlags::NOREPLACE | RenameFlags::EXCHANGE | RenameFlags::WHITEOUT) != 0 { return Err(EINVAL); }
        if f.has(RenameFlags::NOREPLACE) && f.has(RenameFlags::EXCHANGE) { return Err(EINVAL); }
        if f.has(RenameFlags::WHITEOUT) && f.has(RenameFlags::EXCHANGE) { return Err(EINVAL); }
        let mut freed: Option<u64> = None;
        let mut pa = PostAttrs::NONE;
        {
            let mut s = self.st.lock_keyed(&ST);
            let (_, src) = *s.dir(od)?.names.get(on).ok_or(ENOENT)?;
            s.dir(nd)?;
            let dst = s.nodes[&nd.0].dir.as_ref().unwrap().names.get(nn).map(|x| x.1);
            let s_dir = s.nodes[&src].dir.is_some();
            if dst == Some(src) { return Ok(PostAttrs::NONE); }
            if s_dir && s.is_ancestor(src, nd.0) { return Err(EINVAL); }
            if f.has(RenameFlags::EXCHANGE) {
                let d = dst.ok_or(ENOENT)?;
                let d_dir = s.nodes[&d].dir.is_some();
                if d_dir && s.is_ancestor(d, od.0) { return Err(EINVAL); }
                s.del(od.0, on); s.del(nd.0, nn);
                s.add(od.0, on, d); s.add(nd.0, nn, src);
                s.nodes.get_mut(&d).unwrap().parent = od.0;
                s.nodes.get_mut(&src).unwrap().parent = nd.0;
                if od != nd && s_dir != d_dir {
                    let (plus, minus) = if s_dir { (od.0, nd.0) } else { (nd.0, od.0) };
                    s.nodes.get_mut(&minus).unwrap().attr.nlink += 1;
                    s.nodes.get_mut(&plus).unwrap().attr.nlink -= 1;
                }
                let t = now();
                s.nodes.get_mut(&d).unwrap().attr.ctime_ns = t;
            } else {
                if f.has(RenameFlags::WHITEOUT) { s.room_inode()?; s.room_ispace(DENT_COST + on.len() as u64)?; }
                if let Some(d) = dst {
                    if f.has(RenameFlags::NOREPLACE) { return Err(EEXIST); }
                    let dn = &s.nodes[&d];
                    let d_dir = dn.dir.is_some();
                    if d_dir && !s_dir { return Err(EISDIR); }
                    if !d_dir && s_dir { return Err(ENOTDIR); }
                    if d_dir && !dn.dir.as_ref().unwrap().names.is_empty() { return Err(ENOTEMPTY); }
                    s.del(nd.0, nn);
                    if d_dir { s.nodes.get_mut(&nd.0).unwrap().attr.nlink -= 1; }
                    freed = s.drop_link(d, d_dir);
                }
                s.del(od.0, on);
                s.add(nd.0, nn, src);
                s.nodes.get_mut(&src).unwrap().parent = nd.0;
                if s_dir && od != nd {
                    s.nodes.get_mut(&od.0).unwrap().attr.nlink -= 1;
                    s.nodes.get_mut(&nd.0).unwrap().attr.nlink += 1;
                }
                if f.has(RenameFlags::WHITEOUT) {
                    let w = s.mk(S_IFCHR, od.0, cx.fsuid, cx.fsgid, 0);
                    s.add(od.0, on, w);
                }
            }
            let t = now();
            s.nodes.get_mut(&src).unwrap().attr.ctime_ns = t;
            s.touch_dir(od.0);
            s.touch_dir(nd.0);
            pa.dir = s.attr_of(od.0);
            if nd != od { pa.dir2 = s.attr_of(nd.0); }
        }
        if let Some(k) = freed { self.drop_keys(&[k]); }
        Ok(pa)
    }
    fn xattr_get(&self, ino: Ino, ns: XattrNs, name: &[u8], out: &mut Vec<u8>) -> R<usize> {
        let s = self.st.lock_keyed(&ST);
        let n = s.nodes.get(&ino.0).ok_or(ESTALE)?;
        let v = n.xattrs.get(&(ns_idx(ns), name.to_vec())).ok_or(ENODATA)?;
        out.extend_from_slice(v);
        Ok(v.len())
    }
    fn xattr_set(&self, ino: Ino, ns: XattrNs, name: &[u8], v: &[u8], flags: u32) -> R<()> {
        self.xattr_change(ino, ns, name, Some(v), flags, &SetAttr::default())
    }
    fn xattr_change(&self, ino: Ino, ns: XattrNs, name: &[u8], v: Option<&[u8]>, flags: u32, seen: &SetAttr) -> R<()> {
        let Some(v) = v else { return self.xattr_drop(ino, ns, name, seen) };
        self.rw()?;
        if name.is_empty() { return Err(EINVAL); }
        if name.len() > 255 { return Err(ERANGE); }
        if v.len() > 65536 { return Err(E2BIG); }
        // An access ACL and the mode are one thing: the mode shows its owner, mask and other entries, and an ACL that says no more
        // than a mode is not stored. A set ACL replaces the old one, whatever the flags say (Linux `simple_set_acl`).
        let access = ns == XattrNs::System && name == b"posix_acl_access";
        let acl = if access || (ns == XattrNs::System && name == b"posix_acl_default") { Some(xattr::acl_validate(v).map_err(|_| EINVAL)?) } else { None };
        let flags = if acl.is_some() { 0 } else { flags };
        let mut s = self.st.lock_keyed(&ST);
        let n = s.nodes.get_mut(&ino.0).ok_or(ESTALE)?;
        if !seen.same(n.attr.uid, n.attr.gid, n.attr.mode) { return Err(EAGAIN); }
        let key = (ns_idx(ns), name.to_vec());
        let gone = 0o777 | seen.acl_drops();
        let bits = acl.as_ref().filter(|_| access).map(|a| xattr::acl_mode_bits(a) as u32 & 0o777);
        if let (Some(bits), Some(a)) = (bits, &acl) {
            if xattr::acl_is_trivial(a) {
                n.attr.mode = (n.attr.mode & !gone) | bits;
                n.attr.ctime_ns = now();
                if let Some(o) = n.xattrs.remove(&key) { s.icharge(ino.0, -((XATTR_COST + (o.len() + key.1.len()) as u64) as i64)); }
                return Ok(());
            }
        }
        let old = n.xattrs.get(&key).map(|o| o.len() + key.1.len());
        if flags & 1 != 0 && old.is_some() { return Err(EEXIST); }
        if flags & 2 != 0 && old.is_none() { return Err(ENODATA); }
        let ub = if ns == XattrNs::User {
            let nb = n.ubytes - old.unwrap_or(0) + v.len() + key.1.len();
            if nb > USER_XATTR_BUDGET { return Err(ENOSPC); }
            nb
        } else { n.ubytes };
        let new_cost = XATTR_COST + (v.len() + key.1.len()) as u64;
        let old_cost = old.map_or(0, |o| XATTR_COST + o as u64);
        if new_cost > old_cost { s.room_ispace(new_cost - old_cost)?; }
        let n = s.nodes.get_mut(&ino.0).unwrap();
        n.ubytes = ub;
        n.xattrs.insert(key, v.to_vec());
        if let Some(bits) = bits { n.attr.mode = (n.attr.mode & !gone) | bits; }
        n.attr.ctime_ns = now();
        s.icharge(ino.0, new_cost as i64 - old_cost as i64);
        Ok(())
    }
    fn xattr_list(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let s = self.st.lock_keyed(&ST);
        let n = s.nodes.get(&ino.0).ok_or(ESTALE)?;
        for ((ns, name), _) in n.xattrs.iter() {
            out.extend_from_slice(ns_prefix(*ns));
            out.extend_from_slice(name);
            out.push(0);
        }
        Ok(())
    }
    fn xattr_remove(&self, ino: Ino, ns: XattrNs, name: &[u8]) -> R<()> {
        self.xattr_drop(ino, ns, name, &SetAttr::default())
    }
}

impl FileOps for MemFs {
    fn open_plain(&self, ino: Ino, _flags: u32, _gen: u32) -> Option<R<(Fh, OpenFlags)>> { Some(self.open(ino, 0, &Cx::default())) }
    fn open(&self, ino: Ino, _flags: u32, _cx: &Cx) -> R<(Fh, OpenFlags)> {
        let mut s = self.st.lock_keyed(&ST);
        let n = s.nodes.get_mut(&ino.0).ok_or(ESTALE)?;
        n.opens += 1;
        Ok((Fh(1), OpenFlags(0)))
    }
    fn release(&self, ino: Ino, fh: Fh) {
        if fh.0 == 0 { return; }
        let (key, pinned) = {
            let mut s = self.st.lock_keyed(&ST);
            let mut pinned = false;
            if let Some(n) = s.nodes.get_mut(&ino.0) { n.opens = n.opens.saturating_sub(1); pinned = n.opens == 0 && n.pins != 0; }
            (s.reap(ino.0), pinned)
        };
        if let Some(k) = key { self.drop_keys(&[k]); }
        else if pinned && self.anon.load(Ordering::Relaxed) { fscore::fast::pinned_closed(self.port.load(Ordering::Relaxed), ino.0); }
    }
    fn fsync(&self, _ino: Ino, _fh: Fh, _datasync: bool) -> R<()> { Ok(()) }
    fn read_user(&self, ino: Ino, off: u64, dst: *mut u8, len: usize) -> R<usize> { self.read_ino(ino, off, dst, len) }
    fn write_file(&self, ino: Ino, _fh: Fh, off: u64, src: *const u8, len: usize, cx: &Cx) -> R<usize> {
        self.write_at(ino, off, src, len, cx, false).map(|r| r.0)
    }
    fn write_append(&self, ino: Ino, _fh: Fh, src: *const u8, len: usize, cx: &Cx) -> R<(usize, u64)> {
        self.write_at(ino, 0, src, len, cx, true)
    }
    fn fallocate(&self, ino: Ino, mode: u32, off: u64, len: u64) -> R<()> {
        self.rw()?;
        if mode & !(FALLOC_KEEP_SIZE | FALLOC_PUNCH_HOLE) != 0 { return Err(EOPNOTSUPP); }
        if len == 0 { return Err(EINVAL); }
        let end = off.checked_add(len).filter(|&e| e <= i64::MAX as u64).ok_or(EFBIG)?;
        if !self.size_and_reg(ino)?.1 { return Err(ENODEV); }
        if mode & FALLOC_PUNCH_HOLE != 0 {
            if mode & FALLOC_KEEP_SIZE == 0 { return Err(EOPNOTSUPP); }
            return self.punch(ino, off, len);
        }
        if ino.0 >= KEY_LIMIT { return Err(EIO); }
        let io = self.io_of(ino)?;
        let _io = io.write();
        let grown = {
            let mut s = self.st.lock_keyed(&ST);
            if s.nodes.get(&ino.0).is_some_and(|n| fscore::fast::seals_deny_fallocate(n.seals, false, end, n.attr.size)) { return Err(EPERM); }
            s.charge_all(ino.0, off / PG, (end - 1) / PG)?;
            let n = s.nodes.get_mut(&ino.0).unwrap();
            let t = now();
            // The size of now, under both locks: one from before them may be older than a write or a truncate.
            let grown = mode & FALLOC_KEEP_SIZE == 0 && end > n.attr.size;
            if grown { n.attr.size = end; }
            n.attr.mtime_ns = t; n.attr.ctime_ns = t;
            grown
        };
        if grown { if let Some(k) = self.key(ino.0) { MEMSTORE.note_size(k, end); } }
        Ok(())
    }
    fn seek_data_hole(&self, ino: Ino, _fh: Fh, off: u64, whence: u32, size: u64, _cx: &Cx) -> R<u64> {
        if off >= size { return Err(ENXIO); }
        let s = self.st.lock_keyed(&ST);
        let n = s.nodes.get(&ino.0).ok_or(ESTALE)?;
        let pg = off / PG;
        if whence == 3 {
            match n.ext.next_from(pg) {
                Some(p) => { let at = if p == pg { off } else { p * PG }; if at >= size { Err(ENXIO) } else { Ok(at) } }
                None => Err(ENXIO),
            }
        } else {
            let p = n.ext.hole_from(pg, u64::MAX).map_or(pg, |h| h.0);
            Ok(if p == pg { off } else { (p * PG).min(size) })
        }
    }
}

impl AddressSpaceOps for MemFs {
    /// Charge the pages `[off, off+len)` against `size=` (idempotent: the pages `write_at` already
    /// charged cost nothing more). A shared-mapping store goes through [`FastFs::page_mkwrite`].
    fn write_begin(&self, ino: Ino, off: u64, len: u64, _cx: &Cx) -> R<()> {
        if len == 0 { return Ok(()); }
        let mut s = self.st.lock_keyed(&ST);
        s.charge_all(ino.0, off / PG, (off + len - 1) / PG)
    }
    /// A cache miss: holes and never-written pages read as zeros (the caller zero-fills).
    fn read_run(&self, _ino: Ino, _off: u64, _buf: &mut [u8]) -> R<usize> { Ok(0) }
    fn read_pages(&self, _ino: Ino, _pgoff: u64, _bufs: &mut [&mut [u8; 4096]]) -> R<usize> { Ok(0) }
    /// The anonymous files only: they are mapped to be filled at once, as the pool of the VFS does it.
    fn only_zeros(&self) -> bool { self.anon.load(Ordering::Relaxed) }
    fn cur_size(&self, ino: Ino) -> Option<R<u64>> { Some(self.size_and_reg(ino).map(|x| x.0)) }
}

// ── mounts ──────────────────────────────────────────────────────────────────────────────────

struct Mnt { port: u32, prefix: &'static str, fs: Arc<MemFs>, serve: Arc<fscore::serve::Serve>, sb: u32, outer: u32 }
impl Mnt {
    /// Read-only or not, for whoever changes something (`fs`) and whoever opens a file for writing or asks access(2) (`serve`).
    fn set_ro(&self, ro: bool) { self.fs.ro.store(ro, Ordering::SeqCst); self.serve.set_ro(ro); }
}
static MOUNTS: Mutex<Vec<Arc<Mnt>>> = Mutex::new(Vec::new());
/// Lazily unmounted (MNT_DETACH) mounts: gone from the path tree, alive until their last handle and
/// mapping goes.
/// By port; a tree, so that it grows in small nodes under the lock.
static DETACHED: Mutex<BTreeMap<u32, Arc<Mnt>>> = Mutex::new(BTreeMap::new());
static DETACHED_N: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// The anonymous-file instance. It is made once and never unmounted ([`unmount`] refuses), so its users need neither the
/// lock of `MOUNTS` nor a count.
static ANON: Once<Arc<Mnt>> = Once::new();

/// The port of the instance that `anon_prefix` made.
pub fn anon_port() -> Option<u32> { ANON.get().map(|m| m.port) }

/// ftruncate of the memfd behind open-file slot `file_id` of `port`, which the caller found open for writing: 0 or a negative
/// errno, and whether the file is mapped (then the caller takes what lies past the new end out of the mappings). None: it is no
/// memfd, or one whose set-id bits, file capabilities or attributes have a say; VFS_FTRUNCATE knows all of that.
pub fn anon_truncate(port: u32, file_id: u64, size: u64) -> Option<(isize, bool)> {
    let m = anon_by_port(port)?;
    let _change = m.serve.changing()?;
    let (ino, false) = m.serve.file(file_id)? else { return None };
    {
        let s = m.fs.st.lock_keyed(&ST);
        let n = s.nodes.get(&ino)?;
        if n.attr.mode & 0o6000 != 0 || !n.xattrs.is_empty() || n.attr.attributes & (ATTR_IMMUTABLE | ATTR_APPEND) != 0 { return None; }
    }
    let r = m.fs.setattr(Ino(ino), &SetAttr { mask: sa::SIZE, size, ..SetAttr::default() }, &Cx::default());
    m.serve.drop_inode(ino);
    // After the change: who maps it from here on finds the new size.
    let mapped = m.fs.st.lock_keyed(&ST).nodes.get(&ino).map_or(false, |n| n.pins != 0);
    Some((match r { Ok(_) => 0, Err(e) => e.neg() as isize }, mapped))
}

fn anon_by_port(p: u32) -> Option<&'static Arc<Mnt>> { ANON.get().filter(|m| m.port == p) }

/// What [`mnt_by_port`] found.
enum MntRef { Anon(&'static Arc<Mnt>), Counted(Arc<Mnt>) }
impl core::ops::Deref for MntRef {
    type Target = Mnt;
    fn deref(&self) -> &Mnt { match self { MntRef::Anon(m) => m, MntRef::Counted(m) => m } }
}

fn mnt_by_port(p: u32) -> Option<MntRef> {
    if let Some(m) = anon_by_port(p) { return Some(MntRef::Anon(m)); }
    if let Some(m) = MOUNTS.lock().iter().find(|m| m.port == p) { return Some(MntRef::Counted(m.clone())); }
    if DETACHED_N.load(Ordering::Relaxed) != 0 { return DETACHED.lock().get(&p).cloned().map(MntRef::Counted); }
    None
}

fn idle(m: &Mnt) -> bool { m.serve.open_files() == 0 && m.fs.pins_total() == 0 }

/// [`idle`], and then no file is opened any more.
fn shut(m: &Mnt) -> bool { m.serve.shut_unless(|| m.fs.pins_total() != 0) }

/// Tear a mount down for good: handles closed, pages dropped, port gone.
fn finalize(m: &Mnt) {
    fscore::serve::unregister(m.port);
    vfs_server::close_doors(m.port);
    m.serve.shutdown();
    let keys: Vec<u64> = {
        let mut s = m.fs.st.lock_keyed(&ST);
        // Every page goes with the instance, whose nodes are not reaped one by one.
        if core::mem::take(&mut s.shm) { mm::shmem::OTHER.fetch_sub(s.used as usize, Ordering::Relaxed); }
        s.nodes.iter().filter(|(_, n)| n.attr.kind() == S_IFREG).map(|(i, _)| *i).collect()
    };
    m.fs.drop_keys(&keys);
    port::close(m.port);
    vfs_server::mnt::sb_put(m.sb); // the shared superblock registry entry (frees its anonymous device)
}

/// A lazily unmounted memfs in the `fscore::detach` registry (`DETACHED` above stays the port lookup table of its
/// open files).
struct MemDetached(Arc<Mnt>);
impl fscore::detach::Detached for MemDetached {
    fn port(&self) -> u32 { self.0.port }
    fn busy(&self) -> bool { !idle(&self.0) }
    fn finalize(self: Arc<Self>) {
        // A file opened just now (below a directory that a task still had) keeps the mount after all.
        if !shut(&self.0) {
            fscore::detach::register(self);
            return fscore::detach::kick();
        }
        {
            let mut g = DETACHED.lock();
            g.remove(&self.0.port);
            DETACHED_N.store(g.len(), Ordering::Relaxed);
        }
        finalize(&self.0);
    }
}

/// Ask the kernel reaper to finish the detached mounts whose last handle and mapping are gone. Never finalizes inline:
/// this runs under locks (unpin where an address space drops its last mapping) and must not run another filesystem's finalize.
fn reap_detached() { fscore::detach::kick(); }

fn dispatch(msg: &Message, caller: u32, port: u32) -> Message {
    let r = match fscore::serve::get(port) {
        Some(sv) => sv.handle(&vfs_server::FSCORE_HOST, msg, caller),
        None => fscore::serve::ended_reply(msg),
    };
    reap_detached();
    r
}

/// Mount a fresh memfs at `prefix` (`uid`/`gid` already translated, `o.mode` default 1777).
pub fn mount(prefix: &'static str, o: &MountOpts, uid: u32, gid: u32, rdonly: bool, nodev: bool) -> isize {
    mount_inner(prefix, o, uid, gid, vfs_server::MountFlags { rdonly, nodev, ..Default::default() }, None, "tmpfs")
}

/// Prefix of the anonymous-file instance (memfd): internal, never exposed in any namespace listing; its files are
/// unnamed (`O_TMPFILE` on its root) and addressed by the descriptor alone.
pub const ANON_PREFIX: &str = vfs_server::MEMFD_MOUNT;
static ANON_UP: spin::Mutex<()> = spin::Mutex::new(());

/// The anonymous-file instance, created on first use. `None`: memfs is off or the instance cannot be made.
pub fn anon_prefix() -> Option<&'static str> {
    if !memfd_wanted() { return None; }
    if ANON.get().is_some() { return Some(ANON_PREFIX); }
    let _one = ANON_UP.lock();
    if ANON.get().is_none() {
        let o = MountOpts { shm: true, ..Default::default() };
        if mount_inner(ANON_PREFIX, &o, 0, 0, vfs_server::MountFlags { nodev: true, ..Default::default() }, None, "tmpfs") != 0 { return None; }
        let m = find_mnt(ANON_PREFIX)?;
        m.fs.anon.store(true, Ordering::Relaxed);
        ANON.call_once(|| m);
    }
    Some(ANON_PREFIX)
}

/// Is memfd_create to use the anonymous-file instance?
pub fn memfd_wanted() -> bool { enabled() && MEMFD_ON.load(Ordering::Relaxed) }

/// Memfds that went to the pool although [`memfd_wanted`].
static FALLBACKS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
pub fn memfd_fallbacks() -> usize { FALLBACKS.load(Ordering::Relaxed) }
/// Count one more of them; true for the first.
pub fn memfd_fell_back() -> bool { FALLBACKS.fetch_add(1, Ordering::Relaxed) == 0 }

/// Files alive in the anonymous-file instance (for /proc/kobjcount): every node but its root.
pub fn anon_live() -> usize {
    match ANON.get() { Some(m) => m.fs.st.lock_keyed(&ST).nodes.len().saturating_sub(1), None => 0 }
}

/// A fresh memfs on a hidden superblock root (`vfs::mnt::sb_create`): the caller exposes `sb_root` with
/// `alias::add` / `mnt::add_mount`, so every mount namespace copy keeps its own reference to the instance.
/// The instance is torn down by [`sb_destroy`] (the superblock's destroy hook).
pub fn mount_hidden(sb: u32, sb_root: &[u8], o: &MountOpts, uid: u32, gid: u32, fl: vfs_server::MountFlags) -> isize {
    let Ok(s) = core::str::from_utf8(sb_root) else { return -22 };
    let prefix: &'static str = alloc::boxed::Box::leak(alloc::string::String::from(s).into_boxed_str());
    mount_inner(prefix, o, uid, gid, fl, Some(sb), "tmpfs")
}

/// Make root-owned directories in the fresh instance of superblock `sb`, parents first: `(path from its root, mode)`.
pub fn seed_dirs(sb: u32, dirs: &[(&[u8], u32)]) -> R<()> {
    let m = MOUNTS.lock().iter().find(|m| m.outer == sb).cloned().ok_or(ENOENT)?;
    for (path, mode) in dirs {
        let comps = dev_comps(path);
        let Some((last, parents)) = comps.split_last() else { continue };
        let dir = { let s = m.fs.st.lock_keyed(&ST); dev_walk(&s, parents).ok_or(ENOENT)?.1 };
        m.fs.create_x(Ino(dir), last, NewNode::Dir, *mode, &Cx::root())?;
    }
    m.serve.bump_ns_gen();
    Ok(())
}

/// Superblock destroy hook of a hidden memfs: the last mount node went. Open handles and mappings keep the
/// instance alive (detached) until they close.
pub fn sb_destroy(sb_root: &[u8]) {
    let Ok(s) = core::str::from_utf8(sb_root) else { return };
    if let Some(m) = find_mnt(s) { unmount(s, m.port, true); }
}

fn mount_inner(prefix: &'static str, o: &MountOpts, uid: u32, gid: u32, fl: vfs_server::MountFlags, outer: Option<u32>, fstype: &'static str) -> isize {
    // What can fail comes first, before anything can reach the mount.
    let (slot, room) = match vfs_server::mount_slot().and_then(|s| Ok((s, fscore::serve::Room::take()?))) { Ok(x) => x, Err(e) => return e as isize };
    let fs = MemFs::new(o, uid, gid);
    let Some(p) = port::create(0) else { return -12 };
    // One superblock-registry entry per instance (/proc/mntselftest sb_devs; its dev is the st_dev).
    let (sb, dev) = match outer {
        // Hidden instance: the caller's superblock entry owns the anonymous device.
        Some(o) => (0, vfs_server::mnt::sb_dev(o)),
        None => match vfs_server::mnt::sb_create(fstype, None) {
            Ok((sb, _)) => { vfs_server::mnt::sb_get(sb); (sb, vfs_server::mnt::sb_dev(sb)) }
            Err(e) => { port::close(p); return e as isize; }
        },
    };
    let sv = fscore::serve::Serve::in_room(room, fs.clone(), prefix);
    fs.set_port(p);
    sv.set_direct(true);
    let m = Arc::new(Mnt { port: p, prefix, fs, serve: sv.clone(), sb, outer: outer.unwrap_or(0) });
    if fl.rdonly { m.set_ro(true); }
    match fscore::room::lock_room(&MOUNTS, 1) {
        Ok(mut g) => g.push(m),
        Err(e) => { port::close(p); vfs_server::mnt::sb_put(sb); return e as isize; }
    }
    fscore::serve::register(p, sv);
    port::register_kernel_handler(p, dispatch);
    vfs_server::register_mount_dev(slot, prefix, p, fstype, fstype, dev, fl);
    if let Some(sb) = vfs_server::mount_sb_by_port(p) { fscore::fast::attach(p, sb, &MEMFS_FAST); }
    0
}

/// Does the memfs instance of superblock `sb` have an open file or a mapping (umount(2) without
/// MNT_DETACH of its last mount is EBUSY then)? False for a superblock that is not memfs.
pub fn sb_busy(sb: u32) -> bool {
    let m = { let g = MOUNTS.lock(); g.iter().find(|m| m.sb == sb || m.outer == sb).cloned() };
    m.map_or(false, |m| !idle(&m))
}

/// The memfs on top at `prefix`: other mounts may stand under it.
fn find_mnt(prefix: &str) -> Option<Arc<Mnt>> { MOUNTS.lock().iter().rev().find(|m| m.prefix == prefix).cloned() }

/// `MS_REMOUNT` of the memfs at `prefix`: `ro`/`nodev` and the `size=`/`nr_inodes=` of `data`.
/// 0 or -errno: EBUSY going read-only with a file open for writing or mapped shared and writable, EINVAL for a limit below current use.
pub fn remount(prefix: &str, ro: bool, nodev: Option<bool>, data: &str) -> isize {
    let Some(m) = find_mnt(prefix) else { return -22 };
    let opts = if data.is_empty() { None } else { match parse_opts(data) { Ok(o) => Some(o), Err(e) => return e.neg() as isize } };
    // Open for writing, or mapped shared and writable?
    let written = || m.serve.open_writers() > 0 || fscore::fast::key_range_of_port(m.port).map_or(false, |(lo, hi)| sched::shared_writable_in(lo, hi));
    let was = m.fs.ro.load(Ordering::Relaxed);
    if ro && !was {
        if written() { return -16; }
        // Asked again once no new file can be opened for writing: one opened in between is found now.
        m.set_ro(true);
        if written() { m.set_ro(false); return -16; }
    }
    if let Some(o) = &opts { if let Err(e) = m.fs.reconfigure_opts(o) { if ro && !was { m.set_ro(false); } return e.neg() as isize; } }
    if ro != m.fs.ro.load(Ordering::Relaxed) { m.set_ro(ro); }
    if let Some(nd) = nodev { m.serve.nodev.store(nd, Ordering::Relaxed); }
    vfs_server::set_mount_rdonly_by_port(m.port, ro);
    0
}

/// FSCONFIG_CMD_RECONFIGURE without a ro/rw request: apply `size=`/`nr_inodes=` of `data`.
pub fn reconfigure(prefix: &str, data: &str) -> isize {
    let Some(m) = find_mnt(prefix) else { return -22 };
    match parse_opts(data).and_then(|o| m.fs.reconfigure_opts(&o)) { Ok(()) => 0, Err(e) => e.neg() as isize }
}

/// True when `path` (a host path) lies on a memfs mount.
pub fn covers(path: &[u8]) -> bool {
    MOUNTS.lock().iter().any(|m| {
        let p = m.prefix.as_bytes();
        path.starts_with(p) && (path.len() == p.len() || path[p.len()] == b'/')
    })
}

/// Is the mount served on `port` a memfs?
pub fn serves(port: u32) -> bool { MOUNTS.lock().iter().any(|m| m.port == port) }
/// True when a memfs mount is at `prefix`.
pub fn is_mounted(prefix: &str) -> bool { MOUNTS.lock().iter().any(|m| m.prefix == prefix) }

/// umount(2) of the memfs at `prefix` served on `port` (EINVAL when that one is gone). Busy = an open file or a
/// mapping: EBUSY (the caller looks for a task's cwd inside).
/// MNT_FORCE changes nothing, as on Linux; `detach` (MNT_DETACH) removes the path now and
/// keeps the filesystem alive until its last handle and mapping are gone.
pub fn unmount(prefix: &str, port: u32, detach: bool) -> isize {
    if anon_by_port(port).is_some() { return -16; } // `ANON` counts on it
    let Some(m) = MOUNTS.lock().iter().find(|m| m.port == port && m.prefix == prefix).cloned() else { return -22 };
    // One look, from which on every open looks its path up again: none gets into a file system that is taken down.
    let held = !shut(&m);
    if !detach && held { return -16; }
    {
        let mut g = MOUNTS.lock();
        let Some(i) = g.iter().position(|x| Arc::ptr_eq(x, &m)) else { return -22 };
        g.remove(i);
    }
    if detach && held { vfs_server::unregister_mount_held(prefix, m.port); } else { vfs_server::unregister_mount(prefix, m.port); }
    if detach && held {
        let mut g = DETACHED.lock();
        g.insert(m.port, m.clone());
        DETACHED_N.store(g.len(), Ordering::Relaxed);
        drop(g);
        fscore::detach::register(Arc::new(MemDetached(m)));
    } else {
        finalize(&m);
    }
    0
}

fn fast_cx(pid: u32) -> Cx {
    let c = vfs_server::cred_of(pid);
    Cx { pid, fsuid: c.euid, fsgid: c.egid, ..Cx::default() }
}

struct MemFast;
static MEMFS_FAST: MemFast = MemFast;

impl fscore::fast::FastFs for MemFast {
    fn pread(&self, port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64, _pid: u32) -> Option<isize> {
        let m = mnt_by_port(port)?;
        Some(match m.serve.file_info(file_id) {
            None => -9,
            Some((_, true, ..)) => -21,
            Some((_, _, _, _, flags)) if flags & 3 == 1 => -9,
            Some((ino, ..)) => match m.fs.read_ino(Ino(ino), pos, dst, len) { Ok(n) => n as isize, Err(e) => e.neg() as isize },
        })
    }
    fn pwrite(&self, port: u32, file_id: u64, src: *const u8, len: usize, pos: u64, append: bool, pid: u32) -> Option<isize> {
        let m = mnt_by_port(port)?;
        Some(match m.serve.file_info(file_id) {
            None => -9,
            Some((_, true, ..)) => -21,
            Some((_, _, _, _, flags)) if flags & 3 == 0 => -9,
            Some((ino, _, fh, _, fl)) => {
                let cx = fast_cx(pid);
                if len > 0 {
                    if let Err(e) = m.serve.kill_priv_at_w(ino, &vfs_server::cred_of(pid), &cx, sched::monotonic_ns(), append || fl & 0o2000 != 0, pos) { return Some(e.neg() as isize); }
                }
                let r = if append { m.serve.append_write(ino, fh, src, len, &cx).map(|x| x.0) }
                        else { m.fs.write_file(Ino(ino), fh, pos, src, len, &cx) };
                m.serve.drop_inode(ino);
                match r { Ok(n) => n as isize, Err(e) => e.neg() as isize }
            }
        })
    }
    fn ino_of(&self, port: u32, file_id: u64) -> Option<u64> {
        let m = mnt_by_port(port)?;
        match m.serve.file(file_id) { Some((ino, false)) => Some(ino), _ => None }
    }
    fn fault_page(&self, port: u32, ino: u64, dst: *mut u8, len: usize, pos: u64) -> isize {
        let Some(m) = mnt_by_port(port) else { return -9 };
        match m.fs.read_ino(Ino(ino), pos, dst, len) { Ok(n) => n as isize, Err(e) => e.neg() as isize }
    }
    fn fault_fill(&self, port: u32, ino: u64, len: usize, pos: u64) -> Option<isize> {
        let m = mnt_by_port(port)?;
        let (size, reg) = m.fs.size_and_reg(Ino(ino)).ok()?;
        if !reg { return None; }
        filemap::populate(&m.fs.fm()?, Ino(ino), size, pos, len).map(|n| n as isize)
    }
    fn exec_read(&self, port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64) -> isize {
        self.pread(port, file_id, dst, len, pos, 0).unwrap_or(-9)
    }
    fn close(&self, port: u32, file_id: u64) {
        if let Some(m) = mnt_by_port(port) { m.serve.close(file_id); }
        reap_detached();
    }
    fn page_mkwrite(&self, port: u32, ino: u64, pgoff: u64) -> bool {
        let Some(m) = mnt_by_port(port) else { return true };
        let ok = m.fs.page_mkwrite(ino, pgoff);
        if ok { m.serve.drop_inode(ino); } // st_blocks changed: the attr cache must refetch
        ok
    }
    fn punch(&self, port: u32, ino: u64, off: u64, len: u64) -> isize {
        let Some(m) = mnt_by_port(port) else { return -9 };
        let r = m.fs.rw().and_then(|_| m.fs.punch(Ino(ino), off, len));
        m.serve.drop_inode(ino); // size on disk and times changed, also by a part
        match r { Ok(()) => 0, Err(e) => e.neg() as isize }
    }
    fn wfault_around(&self, _port: u32) -> bool { true }
    /// A memfd is mapped to be filled: as many pages at once as a fault of the VFS pool's objects brings in
    /// (`VMO_FAULT_AROUND`). A file with a name keeps the small window, its pages show in statfs.
    fn fault_window(&self, port: u32) -> usize { if mnt_by_port(port).map_or(false, |m| m.fs.anon.load(Ordering::Relaxed)) { 32 } else { 0 } }
    fn pages_wnear(&self, port: u32, ino: u64, pgoff: u64, n: usize) -> u64 {
        let Some(m) = mnt_by_port(port) else { return 0 };
        let (may, charged) = m.fs.pages_wnear(ino, pgoff, n);
        if charged { m.serve.drop_inode(ino); } // st_blocks changed
        may
    }
    fn seals(&self, port: u32, file_id: u64) -> Option<u32> {
        let m = mnt_by_port(port)?;
        if !m.fs.anon.load(Ordering::Relaxed) { return None; }
        let ino = match m.serve.file(file_id) { Some((ino, false)) => ino, _ => return None };
        let g = m.fs.st.lock_keyed(&ST);
        let r = g.nodes.get(&ino).map(|n| n.seals);
        r
    }
    fn add_seals(&self, port: u32, file_id: u64, bits: u32) -> isize {
        let Some(m) = mnt_by_port(port) else { return -22 };
        if !m.fs.anon.load(Ordering::Relaxed) { return -22; }
        let ino = match m.serve.file(file_id) { Some((ino, false)) => ino, _ => return -22 };
        if bits & !SEAL_KNOWN != 0 { return -22; }
        let io = match m.fs.io_of(Ino(ino)) { Ok(i) => i, Err(_) => return -9 };
        let _io = io.write(); // no write or truncate in flight while the seal lands
        let mut s = m.fs.st.lock_keyed(&ST);
        let Some(n) = s.nodes.get_mut(&ino) else { return -9 };
        if n.seals & SEAL_SEAL != 0 { return -1; }
        // Linux: sealing an executable file's execute bits seals its contents too (W^X).
        let all = fscore::fast::SEAL_CONTENTS;
        if bits & SEAL_EXEC != 0 && n.attr.mode & 0o111 != 0 && bits & all != all { return fscore::fast::SEALS_MORE; }
        n.seals |= bits;
        0
    }
    fn deny_map(&self, port: u32, file_id: u64, shared_write: bool) -> bool {
        if !shared_write { return false; }
        let Some(m) = mnt_by_port(port) else { return false };
        let ino = match m.serve.file(file_id) { Some((ino, false)) => ino, _ => return false };
        let g = m.fs.st.lock_keyed(&ST);
        let r = g.nodes.get(&ino).map_or(false, |n| n.seals & (SEAL_WRITE | SEAL_FUTURE_WRITE) != 0);
        r
    }
    fn memfd_name(&self, port: u32, file_id: u64) -> Option<fscore::fast::MemfdName> {
        let m = mnt_by_port(port)?;
        if !m.fs.anon.load(Ordering::Relaxed) { return None; }
        let ino = match m.serve.file(file_id) { Some((ino, false)) => ino, _ => return None };
        let s = m.fs.st.lock_keyed(&ST);
        let name = s.nodes.get(&ino)?.mname.clone();
        Some(name)
    }
    fn memfd_name_ino(&self, port: u32, ino: u64) -> Option<fscore::fast::MemfdName> {
        let s = anon_by_port(port)?.fs.st.lock_keyed(&ST);
        let name = s.nodes.get(&ino)?.mname.clone();
        Some(name)
    }
    fn anon_map(&self, port: u32, file_id: u64) -> Option<(u64, u32)> {
        let m = anon_by_port(port)?;
        let (ino, false) = m.serve.file(file_id)? else { return None };
        let s = m.fs.st.lock_keyed(&ST);
        let seals = s.nodes.get(&ino)?.seals;
        Some((ino, seals))
    }
    fn dup_open(&self, port: u32, file_id: u64, flags: u32, pid: u32) -> Option<u64> {
        mnt_by_port(port)?.serve.dup_file(file_id, flags, &fast_cx(pid))
    }
    fn memfd_open(&self, port: u32, pid: u32, flags: u32, mode: u32, name: fscore::fast::MemfdName, seals: u32) -> Option<u64> {
        let m = anon_by_port(port)?;
        let c = vfs_server::cred_of(pid);
        let cx = Cx { pid, fsuid: c.euid, fsgid: c.egid, caps: c.caps, userns: c.view.ns as u32, ..Cx::default() };
        let ino = m.fs.make_memfd(mode, name, seals, &cx).ok()?;
        // (1: what `open` of this file system gives.)
        match m.serve.adopt_unnamed(ANON_PREFIX, ino, Fh(1), flags as u64, &cx) {
            Ok(id) => Some(id),
            Err(_) => { m.fs.release(ino, Fh(1)); None }
        }
    }
    fn set_memfd_name(&self, port: u32, file_id: u64, name: fscore::fast::MemfdName, seals: u32) {
        let Some(m) = mnt_by_port(port).filter(|m| m.fs.anon.load(Ordering::Relaxed)) else { return };
        let ino = match m.serve.file(file_id) { Some((ino, false)) => ino, _ => return };
        let mut g = m.fs.st.lock_keyed(&ST);
        if let Some(n) = g.nodes.get_mut(&ino).filter(|n| n.seals == 0 && n.attr.size == 0) {
            n.mname = name;
            n.seals = seals;
        }
    }
    fn pin(&self, port: u32, ino: u64) {
        if let Some(m) = mnt_by_port(port) { if let Some(n) = m.fs.st.lock_keyed(&ST).nodes.get_mut(&ino) { n.pins += 1; } }
    }
    fn unpin(&self, port: u32, ino: u64) {
        let Some(m) = mnt_by_port(port) else { return };
        let key = { let mut s = m.fs.st.lock_keyed(&ST); if let Some(n) = s.nodes.get_mut(&ino) { n.pins = n.pins.saturating_sub(1); } s.reap(ino) };
        if let Some(k) = key { m.fs.drop_keys(&[k]); }
        reap_detached();
    }
    fn keep_pin(&self, port: u32, ino: u64) -> bool {
        anon_by_port(port).map_or(false, |m| m.fs.st.lock_keyed(&ST).nodes.get(&ino).map_or(false, |n| n.opens != 0))
    }
}

// ── devtmpfs: /dev as a memfs instance, nodes made by the kernel (docs/design/devtmpfs.md S2) ──

static DEV_FS: Once<Arc<Mnt>> = Once::new();

fn dev_walk(s: &St, comps: &[&[u8]]) -> Option<(u64, u64)> {
    // (parent ino, ino) of the node at `comps`; None if a component is missing.
    let mut parent = 1u64;
    let mut cur = 1u64;
    for c in comps {
        let d = s.nodes.get(&cur)?.dir.as_ref()?;
        let (_, i) = *d.names.get(*c)?;
        parent = cur;
        cur = i;
    }
    Some((parent, cur))
}

fn dev_comps(path: &[u8]) -> Vec<&[u8]> { path.split(|&c| c == b'/').filter(|c| !c.is_empty()).collect() }

fn dev_mknod(path: &[u8], k: vfs_server::devtmpfs::K<'_>, rdev: u64, mode: u32, uid: u32, gid: u32, ino: Option<u64>) -> i32 {
    use vfs_server::devtmpfs::K;
    let Some(m) = DEV_FS.get() else { return -19 };
    let comps = dev_comps(path);
    let Some((last, parents)) = comps.split_last() else { return 0 };
    let fs = &m.fs;
    let mut s = fs.st.lock_keyed(&ST);
    let mut cur = 1u64;
    for c in parents {
        let found = s.nodes.get(&cur).and_then(|n| n.dir.as_ref()).and_then(|d| d.names.get(*c).map(|x| x.1));
        cur = match found {
            Some(i) => { if s.nodes.get(&i).map_or(true, |n| n.dir.is_none()) { return -20; } i }
            None => {
                let i = s.mk(S_IFDIR | 0o755, cur, 0, 0, 0);
                let n = s.nodes.get_mut(&i).unwrap();
                n.kmade = true;
                n.early = !sched::clock_was_set();
                s.add(cur, c, i);
                s.nodes.get_mut(&cur).unwrap().attr.nlink += 1;
                s.touch_dir(cur);
                i
            }
        };
    }
    if s.nodes.get(&cur).and_then(|n| n.dir.as_ref()).map_or(true, |d| d.names.contains_key(*last)) { return 0; }
    let (fmt, kmade) = match &k { K::Chr => (S_IFCHR, true), K::Blk => (S_IFBLK, true), K::Dir => (S_IFDIR, true), K::DirKeep => (S_IFDIR, false), K::Link(_) => (S_IFLNK, true) };
    let ino_n = match ino {
        Some(f) if !s.nodes.contains_key(&f) => s.mk_raw(f, fmt | (mode & 0o7777), cur, uid, gid, rdev),
        _ => s.mk(fmt | (mode & 0o7777), cur, uid, gid, rdev),
    };
    {
        let n = s.nodes.get_mut(&ino_n).unwrap();
        n.kmade = kmade;
        n.early = !sched::clock_was_set();
    }
    if let K::Link(t) = &k {
        let nd = s.nodes.get_mut(&ino_n).unwrap();
        nd.link = t.to_vec();
        nd.attr.size = t.len() as u64;
        s.icharge(ino_n, t.len() as i64);
    }
    s.add(cur, last, ino_n);
    if fmt == S_IFDIR { s.nodes.get_mut(&cur).unwrap().attr.nlink += 1; }
    s.touch_dir(cur);
    drop(s);
    m.serve.bump_ns_gen();
    1
}

/// Linux `handle_remove`: delete the node only if the kernel made it and it still is the same kind and
/// rdev (a chmod/chown does not protect it, a user replacement does), then its empty kernel-made parents.
fn dev_remove(path: &[u8], is_blk: bool, rdev: u64) -> bool {
    let Some(m) = DEV_FS.get() else { return false };
    let comps = dev_comps(path);
    if comps.is_empty() { return false; }
    let mut keys: Vec<u64> = Vec::new();
    let done;
    {
        let mut s = m.fs.st.lock_keyed(&ST);
        let Some((parent, ino)) = dev_walk(&s, &comps) else { return false };
        let n = &s.nodes[&ino];
        let want = if is_blk { S_IFBLK } else { S_IFCHR };
        if !n.kmade || n.attr.kind() != want || n.attr.rdev != rdev { return false; }
        s.del(parent, comps[comps.len() - 1]);
        s.touch_dir(parent);
        if let Some(k) = s.drop_link(ino, false) { keys.push(k); }
        done = true;
        // Kernel-made parents that are now empty go too.
        let mut depth = comps.len() - 1;
        let mut dir = parent;
        while depth > 0 {
            let empty = s.nodes.get(&dir).map_or(false, |n| n.kmade && n.dir.as_ref().map_or(false, |d| d.names.is_empty()));
            if !empty { break; }
            let Some((pp, _)) = dev_walk(&s, &comps[..depth]) else { break };
            s.del(pp, comps[depth - 1]);
            { let d = &mut s.nodes.get_mut(&pp).unwrap().attr; d.nlink = d.nlink.saturating_sub(1); }
            s.touch_dir(pp);
            if let Some(k) = s.drop_link(dir, true) { keys.push(k); }
            dir = pp;
            depth -= 1;
        }
    }
    if !keys.is_empty() { m.fs.drop_keys(&keys); }
    m.serve.bump_ns_gen();
    done
}

/// Mount /dev as the one devtmpfs instance (fstype devtmpfs, nosuid, mode 0755), hand the kernel node API to
/// the VFS and populate it from the device tables. 0 or -errno; a second call is a no-op.
pub fn devtmpfs_init() -> isize {
    if DEV_FS.get().is_some() { return 0; }
    let mut o = MountOpts::default();
    o.mode = Some(0o755);
    let r = mount_inner("/dev", &o, 0, 0, Default::default(), None, "devtmpfs");
    if r != 0 { return r; }
    let Some(m) = find_mnt("/dev") else { return -2 };
    if let Some(n) = m.fs.st.lock_keyed(&ST).nodes.get_mut(&1) { n.early = !sched::clock_was_set(); }
    DEV_FS.call_once(|| m);
    vfs_server::devtmpfs::start(dev_mknod, dev_remove);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    // What the kernel's own crates ask the architecture for.
    #[unsafe(no_mangle)] extern "C" fn arch_monotonic_ns() -> u64 { 1 }
    #[unsafe(no_mangle)] extern "C" fn arch_cpu_id() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn serial_write_byte_direct(_: u8) {}
    #[unsafe(no_mangle)] extern "C" fn arch_interrupt_save() -> usize { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_interrupt_restore(_: usize) {}
    #[unsafe(no_mangle)] extern "C" fn arch_serial_putc(_: u8) {}

    /// Takes `max` names a call, as a small buffer does.
    struct Names { v: Vec<(Vec<u8>, u64)>, max: usize, next: u64 }
    impl DirSink for Names {
        fn push(&mut self, name: &[u8], ino: Ino, _: DirKind, next: u64, _: Option<Entry>) -> bool {
            if self.max == 0 { return false; }
            self.max -= 1;
            self.v.push((name.to_vec(), ino.0));
            self.next = next;
            true
        }
    }
    fn list(fs: &MemFs, dir: u64, step: usize, plus: bool) -> Vec<(Vec<u8>, u64)> {
        let mut n = Names { v: Vec::new(), max: 0, next: 0 };
        loop {
            let had = n.v.len();
            n.max = step;
            fs.readdir(Ino(dir), n.next, plus, &mut n).unwrap();
            if n.v.len() == had { return n.v; }
        }
    }

    /// Memfds and the built-in trees stay below the shared-memory limit and give their share back; a mounted tmpfs has only its own.
    #[test]
    fn the_shared_memory_limit_counts_kernel_instances_only() {
        let other = || mm::shmem::OTHER.load(Ordering::Relaxed);
        let o = MountOpts { size_pages: Some(0), nr_inodes: Some(64), shm: true, ..Default::default() };
        let (fs, own) = (MemFs::new(&o, 0, 0), MemFs::new(&MountOpts { shm: false, ..o.clone() }, 0, 0));
        mm::shmem::set_limit(10);
        let (mut s, mut p) = (fs.st.lock_keyed(&ST), own.st.lock_keyed(&ST));
        let ino = s.mk(S_IFREG | 0o600, 1, 0, 0, 0);
        assert_eq!(s.charge_all(ino, 0, 10), Err(ENOSPC));
        assert_eq!((s.used, other()), (0, 0));
        assert_eq!(s.charge_all(ino, 2, 5), Ok(()));
        assert_eq!(s.charge_upto(ino, 0, 99), (alloc::vec![(0, 1), (6, 9)], Some(9)));
        assert_eq!((s.used, other()), (10, 10));
        assert_eq!(s.charge_all(ino, 3, 4), Ok(())); // charged already
        let q = p.mk(S_IFREG | 0o600, 1, 0, 0, 0);
        assert_eq!(p.charge_all(q, 0, 99), Ok(()));
        assert_eq!((p.used, other()), (100, 10));
        s.uncharge_ranges(ino, &[(0, 1), (6, 6)]);
        assert_eq!((s.used, other()), (7, 7));
        s.nodes.get_mut(&ino).unwrap().attr.nlink = 0;
        assert_eq!(s.reap(ino), Some(ino));
        assert_eq!((s.used, other()), (0, 0));
        mm::shmem::set_limit(0);
    }

    /// A store fault that comes between the two halves of a punch loses its page, so it must not leave a charge behind.
    #[test]
    fn a_store_during_a_punch_leaves_no_charge() {
        let o = MountOpts { size_pages: Some(64), nr_inodes: Some(64), ..Default::default() };
        let fs = MemFs::new(&o, 0, 0);
        let ino = {
            let mut s = fs.st.lock_keyed(&ST);
            let ino = s.mk(S_IFREG | 0o600, 1, 0, 0, 0);
            s.nodes.get_mut(&ino).unwrap().attr.size = 32 * PG;
            s.charge_all(ino, 0, 31).unwrap();
            ino
        };
        let state = || {
            let s = fs.st.lock_keyed(&ST);
            let n = &s.nodes[&ino];
            (s.used, n.ext.m.iter().map(|(&a, &b)| (a, b)).collect::<Vec<_>>(), n.stored.is_some())
        };
        // One store inside, one outside the range, before the pages go; one more while the second round runs.
        let mut calls = Vec::new();
        fs.punch_pages(ino, 4, 11, |a, b| {
            calls.push((a, b));
            if calls.len() == 1 { assert!(fs.page_mkwrite(ino, 6) && fs.page_mkwrite(ino, 20)); }
            if calls.len() == 2 { assert!(fs.page_mkwrite(ino, 9)); }
        });
        assert_eq!(calls, [(4, 11), (6, 6), (9, 9)]);
        assert_eq!(state(), (24, alloc::vec![(0, 3), (12, 31)], false));
        // A store after the punch keeps its charge.
        assert!(fs.page_mkwrite(ino, 6));
        assert_eq!(state().0, 25);
        // One that comes every time does not keep the punch from ending.
        let mut n = 0;
        fs.punch_pages(ino, 4, 11, |_, _| { n += 1; fs.page_mkwrite(ino, 5); });
        assert!(n < 20);
        assert_eq!(state(), (25, alloc::vec![(0, 3), (5, 5), (12, 31)], false));
    }

    /// Every directory lists `.` and `..` first, whatever the size of the buffer, and the parent follows a rename.
    #[test]
    fn a_directory_lists_itself_and_its_parent() {
        let o = MountOpts { size_pages: Some(64), nr_inodes: Some(64), ..Default::default() };
        let fs = MemFs::new(&o, 0, 0);
        let cx = Cx::root();
        let mk = |dir: u64, name: &[u8]| fs.create(Ino(dir), name, NewNode::Dir, 0o755, &cx).unwrap().ino.0;
        let (a, b) = (mk(1, b"a"), mk(1, b"b"));
        let c = mk(a, b"c");
        let n = |v: &[(&[u8], u64)]| v.iter().map(|(n, i)| (n.to_vec(), *i)).collect::<Vec<_>>();
        for plus in [false, true] {
            for step in 1..6 {
                assert_eq!(list(&fs, 1, step, plus), n(&[(b".", 1), (b"..", 1), (b"a", a), (b"b", b)]));
                assert_eq!(list(&fs, a, step, plus), n(&[(b".", a), (b"..", 1), (b"c", c)]));
                assert_eq!(list(&fs, c, step, plus), n(&[(b".", c), (b"..", a)]));
            }
        }
        fs.rename(Ino(a), b"c", Ino(b), b"c", RenameFlags(0), &cx).unwrap();
        assert_eq!(list(&fs, c, 1, false), n(&[(b".", c), (b"..", b)]));
        assert_eq!(list(&fs, a, 3, false), n(&[(b".", a), (b"..", 1)]));
    }
}
