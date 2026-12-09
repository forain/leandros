//! memfs: tmpfs on the fscore traits (lane memfs, design: orch/designs/fscommon.md lane 13).
//!
//! Inodes and directories live in memory (64-bit inode serials that are never reused or wrapped),
//! regular-file data lives in the shared page cache under `WritePolicy::Memory` (the pages are the
//! data: dirty forever, never written back, never reclaimed). Requests go through
//! `fscore::serve::Serve`, so permission, sticky, ACL, xattr-namespace and rename rules are the
//! generic Linux ones of `serve/mutate.rs`; this file only stores. Selected by the kernel command
//! line knob `tmpfs.memfs=1` (off by default; the old tmpfs stays). See docs/design/fscore-memfs.md.
#![no_std]
extern crate alloc;

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use ipc::{port, Message};
use spin::{Mutex, Once};

use fscore::filemap::{self, Fm, Mappings, PageStore};
use fscore::kstore::KSTORE;
use fscore::*;

const PG: u64 = 4096;
const NAME_MAX: usize = 255;
/// `TMPFS_MAGIC`.
const MAGIC: u32 = 0x0102_1994;
/// Page-cache keys carry 40 bits of inode number: a regular file needs a serial below this.
const KEY_LIMIT: u64 = 1 << 40;
/// `user.*` xattr bytes (names + values) one inode may hold (Linux tmpfs: 128 KiB of the inode budget).
const USER_XATTR_BUDGET: usize = 128 * 1024;
const FALLOC_KEEP_SIZE: u32 = 1;
const FALLOC_PUNCH_HOLE: u32 = 2;

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Read the `tmpfs.memfs=` knob from the kernel command line.
pub fn set_cmdline(cmdline: &str) {
    for t in cmdline.split_ascii_whitespace() {
        if let Some(v) = t.strip_prefix("tmpfs.memfs=") { ENABLED.store(v == "1" || v == "on", Ordering::Relaxed); }
    }
}
/// True when new tmpfs mounts should be memfs.
pub fn enabled() -> bool { ENABLED.load(Ordering::Relaxed) }

fn now() -> i64 { sched::realtime_ns() as i64 }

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
}

fn parse_count(v: &str, ram_pages: u64, pages: bool) -> Option<u64> {
    if let Some(p) = v.strip_suffix('%') { let p: u64 = p.parse().ok()?; return Some(ram_pages * p.min(100) / 100); }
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
struct Dir { names: BTreeMap<Vec<u8>, (u64, u64)>, order: BTreeMap<u64, Vec<u8>>, next_seq: u64 }

struct Node {
    attr: Attr,
    parent: u64,
    link: Vec<u8>,
    dir: Option<Box<Dir>>,
    xattrs: BTreeMap<(u8, Vec<u8>), Vec<u8>>,
    ubytes: usize,
    /// Page numbers charged against the size limit (written or fallocated; the holes are free).
    charged: BTreeSet<u64>,
    opens: u32,
    pins: u32,
}

struct St {
    nodes: BTreeMap<u64, Node>,
    next_ino: u64,
    used: u64,
    max_pages: u64,
    max_inodes: u64,
}

fn gen_of(ino: u64) -> u32 { ((ino as u32) ^ ((ino >> 32) as u32)) | 1 }

impl St {
    fn mk(&mut self, mode: u32, parent: u64, uid: u32, gid: u32, rdev: u64) -> u64 {
        let ino = self.next_ino;
        self.next_ino += 1;
        let t = now();
        let attr = Attr { mode, nlink: if mode & S_IFMT == S_IFDIR { 2 } else { 1 }, uid, gid, rdev, blksize: 4096,
                          atime_ns: t, mtime_ns: t, ctime_ns: t, btime_ns: t, gen: gen_of(ino), ..Attr::default() };
        let dir = if mode & S_IFMT == S_IFDIR { Some(Box::new(Dir { next_seq: 1, ..Dir::default() })) } else { None };
        self.nodes.insert(ino, Node { attr, parent, link: Vec::new(), dir, xattrs: BTreeMap::new(), ubytes: 0,
                                      charged: BTreeSet::new(), opens: 0, pins: 0 });
        ino
    }
    fn attr_of(&self, ino: u64) -> Option<Attr> {
        let n = self.nodes.get(&ino)?;
        let mut a = n.attr;
        if a.kind() == S_IFREG { a.blocks = n.charged.len() as u64 * 8; }
        Some(a)
    }
    fn entry(&self, ino: u64) -> Entry {
        let a = self.attr_of(ino).unwrap_or_default();
        Entry { ino: Ino(ino), gen: Gen(a.gen), attr: a, entry_ttl_ns: TTL_FOREVER, attr_ttl_ns: TTL_FOREVER }
    }
    fn dir(&self, d: Ino) -> R<&Dir> {
        let n = self.nodes.get(&d.0).ok_or(ESTALE)?;
        n.dir.as_deref().ok_or(ENOTDIR)
    }
    fn add(&mut self, dir: u64, name: &[u8], ino: u64) {
        let d = self.nodes.get_mut(&dir).unwrap().dir.as_mut().unwrap();
        let seq = d.next_seq;
        d.next_seq += 1;
        d.names.insert(name.to_vec(), (seq, ino));
        d.order.insert(seq, name.to_vec());
    }
    fn del(&mut self, dir: u64, name: &[u8]) -> Option<u64> {
        let d = self.nodes.get_mut(&dir).unwrap().dir.as_mut().unwrap();
        let (seq, ino) = d.names.remove(name)?;
        d.order.remove(&seq);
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
    /// Remove `ino` when nothing names or holds it. Returns the page-cache key to drop.
    fn reap(&mut self, ino: u64) -> Option<u64> {
        let n = self.nodes.get(&ino)?;
        if n.attr.nlink != 0 || n.opens != 0 || n.pins != 0 || ino == 1 { return None; }
        let n = self.nodes.remove(&ino)?;
        self.used -= n.charged.len() as u64;
        if n.attr.kind() == S_IFREG { Some(ino) } else { None }
    }
    fn drop_link(&mut self, ino: u64, was_dir: bool) -> Option<u64> {
        let n = self.nodes.get_mut(&ino)?;
        if was_dir { n.attr.nlink = 0; } else { n.attr.nlink = n.attr.nlink.saturating_sub(1); }
        n.attr.ctime_ns = now();
        self.reap(ino)
    }
    /// Charge pages `[p0, p1]`; returns the pages newly charged, or ENOSPC (nothing charged).
    fn charge_all(&mut self, ino: u64, p0: u64, p1: u64) -> R<Vec<u64>> {
        let n = self.nodes.get(&ino).ok_or(ESTALE)?;
        let mut need = 0u64;
        // Cheap bound first: a range wider than the free space cannot fit even if all are new.
        let width = p1 - p0 + 1;
        if self.max_pages != 0 && width > self.max_pages.saturating_sub(self.used) + n.charged.range(p0..=p1).count() as u64 {
            return Err(ENOSPC);
        }
        for p in p0..=p1 { if !n.charged.contains(&p) { need += 1; } }
        if self.max_pages != 0 && self.used + need > self.max_pages { return Err(ENOSPC); }
        let n = self.nodes.get_mut(&ino).unwrap();
        let mut newly = Vec::with_capacity(need as usize);
        for p in p0..=p1 { if n.charged.insert(p) { newly.push(p); } }
        self.used += need;
        Ok(newly)
    }
    /// Charge pages `[p0, p1]` one by one until the limit: returns (newly charged, last page that fit).
    fn charge_upto(&mut self, ino: u64, p0: u64, p1: u64) -> (Vec<u64>, Option<u64>) {
        let mut newly = Vec::new();
        let mut last = None;
        for p in p0..=p1 {
            let have = self.nodes.get(&ino).map_or(true, |n| n.charged.contains(&p));
            if !have {
                if self.max_pages != 0 && self.used >= self.max_pages { break; }
                self.nodes.get_mut(&ino).unwrap().charged.insert(p);
                self.used += 1;
                newly.push(p);
            }
            last = Some(p);
        }
        (newly, last)
    }
    fn uncharge(&mut self, ino: u64, pages: &[u64]) {
        if let Some(n) = self.nodes.get_mut(&ino) {
            for p in pages { if n.charged.remove(p) { self.used -= 1; } }
        }
    }
    fn uncharge_from(&mut self, ino: u64, first: u64, last: u64) {
        if let Some(n) = self.nodes.get_mut(&ino) {
            let gone: Vec<u64> = n.charged.range(first..=last).copied().collect();
            for p in gone { n.charged.remove(&p); self.used -= 1; }
        }
    }
}

fn check_name(name: &[u8]) -> R<()> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') { return Err(EINVAL); }
    if name.len() > NAME_MAX { return Err(ENAMETOOLONG); }
    Ok(())
}

pub struct MemFs {
    st: Mutex<St>,
    port: AtomicU32,
    ro: AtomicBool,
    sb: Once<SbId>,
    maps: Mappings,
}

impl MemFs {
    pub fn new(o: &MountOpts, uid: u32, gid: u32) -> Arc<MemFs> {
        let ram = mm::buddy::total_pages() as u64;
        let mut st = St { nodes: BTreeMap::new(), next_ino: 1, used: 0,
                          max_pages: o.size_pages.unwrap_or(ram / 2), max_inodes: o.nr_inodes.unwrap_or(ram / 2) };
        let mode = S_IFDIR | o.mode.unwrap_or(0o1777) as u32;
        let r = st.mk(mode, 1, uid, gid, 0);
        debug_assert_eq!(r, 1);
        Arc::new(MemFs { st: Mutex::new(st), port: AtomicU32::new(0), ro: AtomicBool::new(false), sb: Once::new(), maps: Mappings::new() })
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
        Some(Fm { store: &KSTORE, aops: self, maps: &self.maps, sb: self.sbid()?, policy: WritePolicy::Memory })
    }
    fn key(&self, ino: u64) -> Option<u64> { fscore::fast::key_of(self.sbid()?, ino) }
    fn drop_keys(&self, keys: &[u64]) {
        for &i in keys { if let Some(k) = self.key(i) { KSTORE.drop_file(k); } }
    }
    /// Pages in use (statfs, tests).
    pub fn used_pages(&self) -> u64 { self.st.lock().used }

    fn size_and_reg(&self, ino: Ino) -> R<(u64, bool)> {
        let s = self.st.lock();
        let n = s.nodes.get(&ino.0).ok_or(ESTALE)?;
        Ok((n.attr.size, n.attr.kind() == S_IFREG))
    }

    /// Positional read of regular file `ino` (also the page-fault and exec fill).
    pub fn read_ino(&self, ino: Ino, off: u64, dst: *mut u8, len: usize) -> R<usize> {
        let (size, reg) = self.size_and_reg(ino)?;
        if !reg { return Err(if self.st.lock().nodes.get(&ino.0).map_or(false, |n| n.dir.is_some()) { EISDIR } else { EINVAL }); }
        if len == 0 || off >= size { return Ok(0); }
        let fm = self.fm().ok_or(EIO)?;
        let r = filemap::read(&fm, ino, size, off, dst, len);
        if r < 0 { Err(Errno((-r) as i32)) } else { Ok(r as usize) }
    }

    fn write_at(&self, ino: Ino, off: u64, src: *const u8, len: usize, cx: &Cx, append: bool) -> R<(usize, u64)> {
        self.rw()?;
        let mut len = len;
        // Reserve: size check, page charge (a write that does not fit entirely is cut at the limit).
        let (old, off, newly) = {
            let mut s = self.st.lock();
            let n = s.nodes.get(&ino.0).ok_or(ESTALE)?;
            if n.attr.kind() != S_IFREG { return Err(if n.dir.is_some() { EISDIR } else { EINVAL }); }
            if ino.0 >= KEY_LIMIT { return Err(EIO); }
            let old = n.attr.size;
            let off = if append { old } else { off };
            if len == 0 { return Ok((0, off)); }
            let end = off.checked_add(len as u64).filter(|&e| e <= i64::MAX as u64).ok_or(EFBIG)?;
            let (p0, p1) = (off / PG, (end - 1) / PG);
            let (newly, last) = s.charge_upto(ino.0, p0, p1);
            let Some(last) = last else { return Err(ENOSPC) };
            if last < p1 { len = (((last + 1) * PG).saturating_sub(off)) as usize; }
            if len == 0 { s.uncharge(ino.0, &newly); return Err(ENOSPC); }
            let end = off + len as u64;
            if append { s.nodes.get_mut(&ino.0).unwrap().attr.size = end.max(old); } // reserve the tail for racing appenders
            (old, off, newly)
        };
        let fm = match self.fm() { Some(f) => f, None => { self.st.lock().uncharge(ino.0, &newly); return Err(EIO); } };
        let r = filemap::write(&fm, ino, cx, old, off, src, len);
        let done = if r > 0 { r as u64 } else { 0 };
        let mut s = self.st.lock();
        // Give back the pages past what landed.
        let keep_last = if done == 0 { None } else { Some((off + done - 1) / PG) };
        let back: Vec<u64> = newly.iter().copied().filter(|&p| keep_last.map_or(true, |k| p > k)).collect();
        s.uncharge(ino.0, &back);
        if let Some(n) = s.nodes.get_mut(&ino.0) {
            let t = now();
            if r > 0 {
                if off + done > n.attr.size { n.attr.size = off + done; }
                n.attr.mtime_ns = t; n.attr.ctime_ns = t;
            } else if append && n.attr.size == off + len as u64 {
                n.attr.size = old; // the reserved tail never landed
            }
        }
        if r < 0 { return Err(Errno((-r) as i32)); }
        Ok((r as usize, off))
    }

    /// Drop the whole pages of `[off, off+len)` (and zero the partial edges that hold data).
    fn punch(&self, ino: Ino, off: u64, len: u64) -> R<()> {
        let end = off.saturating_add(len);
        let first_full = (off + PG - 1) / PG;
        let last_full_excl = end / PG;
        let fm = self.fm().ok_or(EIO)?;
        let key = fm.key(ino).ok_or(EIO)?;
        let (head, tail) = {
            let s = self.st.lock();
            let n = s.nodes.get(&ino.0).ok_or(ESTALE)?;
            let size = n.attr.size;
            let end = end.min(size);
            let head = if off % PG != 0 && off < end && n.charged.contains(&(off / PG)) {
                Some((off, (end.min(first_full * PG)) - off))
            } else { None };
            let tail = if end % PG != 0 && end / PG >= first_full && end > off && n.charged.contains(&(end / PG)) {
                Some((end / PG * PG, end - end / PG * PG))
            } else { None };
            (head, tail)
        };
        let zeros = [0u8; 4096];
        let cx = Cx::root();
        for (o, l) in [head, tail].into_iter().flatten() {
            let mut done = 0u64;
            while done < l {
                let n = (l - done).min(4096);
                let r = filemap::write(&fm, ino, &cx, u64::MAX >> 1, o + done, zeros.as_ptr(), n as usize);
                if r <= 0 { break; }
                done += r as u64;
            }
        }
        if last_full_excl > first_full {
            KSTORE.invalidate_range(key, first_full, last_full_excl - 1);
            let mut s = self.st.lock();
            s.uncharge_from(ino.0, first_full, last_full_excl - 1);
        }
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
        let s = self.st.lock();
        let mut f = StatFs { magic: MAGIC, bsize: 4096, frsize: 4096, namelen: NAME_MAX as u32, ..StatFs::default() };
        if s.max_pages != 0 { f.blocks = s.max_pages; f.bfree = s.max_pages.saturating_sub(s.used); f.bavail = f.bfree; }
        if s.max_inodes != 0 { f.files = s.max_inodes; f.ffree = s.max_inodes.saturating_sub(s.nodes.len() as u64); }
        Ok(f)
    }
    fn sync_fs(&self, _wait: bool) -> R<()> { Ok(()) }
    fn reconfigure(&self, ctx: &FsContext) -> R<()> {
        let o = parse_opts(&ctx.data_string())?;
        let mut s = self.st.lock();
        if let Some(sz) = o.size_pages { if sz != 0 && sz < s.used { return Err(EINVAL); } }
        if let Some(n) = o.nr_inodes { if n != 0 && n < s.nodes.len() as u64 { return Err(EINVAL); } }
        if let Some(sz) = o.size_pages { s.max_pages = sz; }
        if let Some(n) = o.nr_inodes { s.max_inodes = n; }
        Ok(())
    }
    fn iget(&self, ino: Ino, gen: Gen) -> R<Attr> {
        let s = self.st.lock();
        let a = s.attr_of(ino.0).ok_or(ESTALE)?;
        if a.gen != gen.0 { return Err(ESTALE); }
        Ok(a)
    }
    fn trait_mutations(&self) -> bool { true }
}

impl InodeOps for MemFs {
    fn lookup(&self, dir: Ino, name: &[u8], _cx: &Cx) -> R<Entry> {
        let s = self.st.lock();
        let d = s.dir(dir)?;
        let (_, ino) = d.names.get(name).ok_or(ENOENT)?;
        Ok(s.entry(*ino))
    }
    fn getattr(&self, ino: Ino) -> R<Attr> { self.st.lock().attr_of(ino.0).ok_or(ESTALE) }
    fn setattr(&self, ino: Ino, sa: &SetAttr, _cx: &Cx) -> R<Attr> {
        self.rw()?;
        let mut shrink: Option<u64> = None;
        let mut grown = false;
        let a = {
            let mut s = self.st.lock();
            let t = now();
            let n = s.nodes.get(&ino.0).ok_or(ESTALE)?;
            if sa.mask & sa::SIZE != 0 {
                match n.attr.kind() { S_IFREG => {}, S_IFDIR => return Err(EISDIR), _ => return Err(EINVAL) }
                if sa.size > i64::MAX as u64 { return Err(EFBIG); }
            }
            let old = n.attr.size;
            let first_gone = (sa.size + PG - 1) / PG;
            if sa.mask & sa::SIZE != 0 && sa.size < old {
                let nn = s.nodes.get_mut(&ino.0).unwrap();
                let gone: Vec<u64> = nn.charged.range(first_gone..).copied().collect();
                for p in &gone { nn.charged.remove(p); }
                s.used -= gone.len() as u64;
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
            if sa.mask & sa::UID != 0 { n.attr.uid = sa.uid; }
            if sa.mask & sa::GID != 0 { n.attr.gid = sa.gid; }
            if sa.mask & sa::ATIME != 0 { n.attr.atime_ns = sa.atime_ns; }
            if sa.mask & sa::ATIME_NOW != 0 { n.attr.atime_ns = t; }
            if sa.mask & sa::MTIME != 0 { n.attr.mtime_ns = sa.mtime_ns; }
            if sa.mask & sa::MTIME_NOW != 0 { n.attr.mtime_ns = t; }
            n.attr.ctime_ns = if sa.mask & sa::CTIME != 0 { sa.ctime_ns } else { t };
            s.attr_of(ino.0).unwrap()
        };
        if let Some(fm) = self.fm() {
            if let Some(sz) = shrink { filemap::truncate(&fm, ino, sz); }
            else if grown { if let Some(k) = fm.key(ino) { KSTORE.note_size(k, sa.size); } }
        }
        Ok(a)
    }
    fn readdir(&self, dir: Ino, cookie: u64, plus: bool, sink: &mut dyn DirSink) -> R<()> {
        let s = self.st.lock();
        let d = s.dir(dir)?;
        for (seq, name) in d.order.range(cookie..) {
            let (_, ino) = d.names[name];
            let e = s.entry(ino);
            let kind = DirKind::from_mode(e.attr.mode);
            if !sink.push(name, Ino(ino), kind, seq + 1, if plus { Some(e) } else { None }) { break; }
        }
        Ok(())
    }
    fn readlink(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let s = self.st.lock();
        let n = s.nodes.get(&ino.0).ok_or(ESTALE)?;
        if n.attr.kind() != S_IFLNK { return Err(EINVAL); }
        out.extend_from_slice(&n.link);
        Ok(())
    }
    fn create(&self, dir: Ino, name: &[u8], n: NewNode<'_>, mode: u32, cx: &Cx) -> R<Entry> {
        self.rw()?;
        check_name(name)?;
        let mut s = self.st.lock();
        if s.dir(dir)?.names.contains_key(name) { return Err(EEXIST); }
        s.room_inode()?;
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
            (p.attr.mode, p.attr.gid, p.xattrs.get(&(3, b"posix_acl_default".to_vec())).cloned())
        };
        let is_dir = fmt == S_IFDIR;
        let cr = if fmt == S_IFLNK { None } else { Some(xattr::acl_create(dacl.as_deref(), rm, um, is_dir)) };
        let perm = match &cr { Some(c) => c.mode as u32, None => 0o777 };
        let mut gid = cx.fsgid;
        let mut perm = perm;
        if pmode & 0o2000 != 0 { gid = pgid; if is_dir { perm |= 0o2000; } }
        let ino = s.mk(fmt | perm, dir.0, cx.fsuid, gid, rdev);
        if let Some(c) = &cr {
            let nn = s.nodes.get_mut(&ino).unwrap();
            if c.access_len > 0 { nn.xattrs.insert((3, b"posix_acl_access".to_vec()), c.access[..c.access_len].to_vec()); }
            if c.inherit_default { if let Some(d) = &dacl { nn.xattrs.insert((3, b"posix_acl_default".to_vec()), d.clone()); } }
        }
        if let NewNode::Symlink(t) = n {
            let nd = s.nodes.get_mut(&ino).unwrap();
            nd.link = t.to_vec();
            nd.attr.size = t.len() as u64;
        }
        if matches!(n, NewNode::Tmpfile) {
            s.nodes.get_mut(&ino).unwrap().attr.nlink = 0;
        } else {
            s.add(dir.0, name, ino);
            if is_dir { s.nodes.get_mut(&dir.0).unwrap().attr.nlink += 1; }
            s.touch_dir(dir.0);
        }
        Ok(s.entry(ino))
    }
    fn link(&self, ino: Ino, dir: Ino, name: &[u8], _cx: &Cx) -> R<Entry> {
        self.rw()?;
        check_name(name)?;
        let mut s = self.st.lock();
        if s.dir(dir)?.names.contains_key(name) { return Err(EEXIST); }
        let t = now();
        let n = s.nodes.get_mut(&ino.0).ok_or(ESTALE)?;
        if n.dir.is_some() { return Err(EPERM); }
        if n.attr.nlink >= 65000 { return Err(EMLINK); }
        n.attr.nlink += 1;
        n.attr.ctime_ns = t;
        s.add(dir.0, name, ino.0);
        s.touch_dir(dir.0);
        Ok(s.entry(ino.0))
    }
    fn unlink(&self, dir: Ino, name: &[u8], rmdir: bool, _cx: &Cx) -> R<()> {
        self.rw()?;
        let key = {
            let mut s = self.st.lock();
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
            s.drop_link(ino, is_dir)
        };
        if let Some(k) = key { self.drop_keys(&[k]); }
        Ok(())
    }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> {
        self.rw()?;
        check_name(nn)?;
        if f.0 & !(RenameFlags::NOREPLACE | RenameFlags::EXCHANGE | RenameFlags::WHITEOUT) != 0 { return Err(EINVAL); }
        if f.has(RenameFlags::NOREPLACE) && f.has(RenameFlags::EXCHANGE) { return Err(EINVAL); }
        if f.has(RenameFlags::WHITEOUT) && f.has(RenameFlags::EXCHANGE) { return Err(EINVAL); }
        let mut freed: Option<u64> = None;
        {
            let mut s = self.st.lock();
            let (_, src) = *s.dir(od)?.names.get(on).ok_or(ENOENT)?;
            s.dir(nd)?;
            let dst = s.nodes[&nd.0].dir.as_ref().unwrap().names.get(nn).map(|x| x.1);
            let s_dir = s.nodes[&src].dir.is_some();
            if dst == Some(src) { return Ok(()); }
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
                if f.has(RenameFlags::WHITEOUT) { s.room_inode()?; }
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
        }
        if let Some(k) = freed { self.drop_keys(&[k]); }
        Ok(())
    }
    fn xattr_get(&self, ino: Ino, ns: XattrNs, name: &[u8], out: &mut Vec<u8>) -> R<usize> {
        let s = self.st.lock();
        let n = s.nodes.get(&ino.0).ok_or(ESTALE)?;
        let v = n.xattrs.get(&(ns_idx(ns), name.to_vec())).ok_or(ENODATA)?;
        out.extend_from_slice(v);
        Ok(v.len())
    }
    fn xattr_set(&self, ino: Ino, ns: XattrNs, name: &[u8], v: &[u8], flags: u32) -> R<()> {
        self.rw()?;
        if name.is_empty() { return Err(EINVAL); }
        if name.len() > 255 { return Err(ERANGE); }
        if v.len() > 65536 { return Err(E2BIG); }
        let mut s = self.st.lock();
        let n = s.nodes.get_mut(&ino.0).ok_or(ESTALE)?;
        let key = (ns_idx(ns), name.to_vec());
        let old = n.xattrs.get(&key).map(|o| o.len() + key.1.len());
        if flags & 1 != 0 && old.is_some() { return Err(EEXIST); }
        if flags & 2 != 0 && old.is_none() { return Err(ENODATA); }
        if ns == XattrNs::User {
            let nb = n.ubytes - old.unwrap_or(0) + v.len() + key.1.len();
            if nb > USER_XATTR_BUDGET { return Err(ENOSPC); }
            n.ubytes = nb;
        }
        n.xattrs.insert(key, v.to_vec());
        n.attr.ctime_ns = now();
        Ok(())
    }
    fn xattr_list(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let s = self.st.lock();
        let n = s.nodes.get(&ino.0).ok_or(ESTALE)?;
        for ((ns, name), _) in n.xattrs.iter() {
            out.extend_from_slice(ns_prefix(*ns));
            out.extend_from_slice(name);
            out.push(0);
        }
        Ok(())
    }
    fn xattr_remove(&self, ino: Ino, ns: XattrNs, name: &[u8]) -> R<()> {
        self.rw()?;
        let mut s = self.st.lock();
        let n = s.nodes.get_mut(&ino.0).ok_or(ESTALE)?;
        let key = (ns_idx(ns), name.to_vec());
        let v = n.xattrs.remove(&key).ok_or(ENODATA)?;
        if ns == XattrNs::User { n.ubytes -= v.len() + key.1.len(); }
        n.attr.ctime_ns = now();
        Ok(())
    }
}

impl FileOps for MemFs {
    fn open(&self, ino: Ino, _flags: u32, _cx: &Cx) -> R<(Fh, OpenFlags)> {
        let mut s = self.st.lock();
        let n = s.nodes.get_mut(&ino.0).ok_or(ESTALE)?;
        n.opens += 1;
        Ok((Fh(1), OpenFlags(0)))
    }
    fn release(&self, ino: Ino, fh: Fh) {
        if fh.0 == 0 { return; }
        let key = {
            let mut s = self.st.lock();
            if let Some(n) = s.nodes.get_mut(&ino.0) { n.opens = n.opens.saturating_sub(1); }
            s.reap(ino.0)
        };
        if let Some(k) = key { self.drop_keys(&[k]); }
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
        let (size, reg) = self.size_and_reg(ino)?;
        if !reg { return Err(ENODEV); }
        if mode & FALLOC_PUNCH_HOLE != 0 {
            if mode & FALLOC_KEEP_SIZE == 0 { return Err(EOPNOTSUPP); }
            return self.punch(ino, off, len);
        }
        if ino.0 >= KEY_LIMIT { return Err(EIO); }
        {
            let mut s = self.st.lock();
            s.charge_all(ino.0, off / PG, (end - 1) / PG)?;
            let n = s.nodes.get_mut(&ino.0).unwrap();
            let t = now();
            if mode & FALLOC_KEEP_SIZE == 0 && end > size { n.attr.size = end; }
            n.attr.mtime_ns = t; n.attr.ctime_ns = t;
        }
        if mode & FALLOC_KEEP_SIZE == 0 && end > size { if let Some(k) = self.key(ino.0) { KSTORE.note_size(k, end); } }
        Ok(())
    }
    fn seek_data_hole(&self, ino: Ino, _fh: Fh, off: u64, whence: u32, size: u64, _cx: &Cx) -> R<u64> {
        if off >= size { return Err(ENXIO); }
        let s = self.st.lock();
        let n = s.nodes.get(&ino.0).ok_or(ESTALE)?;
        let pg = off / PG;
        if whence == 3 {
            match n.charged.range(pg..).next() {
                Some(&p) => { let at = if p == pg { off } else { p * PG }; if at >= size { Err(ENXIO) } else { Ok(at) } }
                None => Err(ENXIO),
            }
        } else {
            let mut p = pg;
            for &c in n.charged.range(pg..) { if c != p { break; } p += 1; }
            Ok(if p == pg { off } else { (p * PG).min(size) })
        }
    }
}

impl AddressSpaceOps for MemFs {
    /// A cache miss: holes and never-written pages read as zeros (the caller zero-fills).
    fn read_run(&self, _ino: Ino, _off: u64, _buf: &mut [u8]) -> R<usize> { Ok(0) }
    fn read_pages(&self, _ino: Ino, _pgoff: u64, _bufs: &mut [&mut [u8; 4096]]) -> R<usize> { Ok(0) }
}

// ── mounts ──────────────────────────────────────────────────────────────────────────────────

struct Mnt { port: u32, prefix: &'static str, fs: Arc<MemFs>, serve: Arc<fscore::serve::Serve> }
static MOUNTS: Mutex<Vec<Arc<Mnt>>> = Mutex::new(Vec::new());

fn mnt_by_port(p: u32) -> Option<Arc<Mnt>> { MOUNTS.lock().iter().find(|m| m.port == p).cloned() }

fn dispatch(msg: &Message, caller: u32, port: u32) -> Message {
    match fscore::serve::get(port) {
        Some(sv) => sv.handle(&vfs_server::FSCORE_HOST, msg, caller),
        None => { let mut m = Message::empty(); m.data[0..8].copy_from_slice(&(-5i64 as u64).to_le_bytes()); m }
    }
}

/// Mount a fresh memfs at `prefix` (`uid`/`gid` already translated, `o.mode` default 1777).
pub fn mount(prefix: &'static str, o: &MountOpts, uid: u32, gid: u32, rdonly: bool) -> isize {
    let fs = MemFs::new(o, uid, gid);
    let Some(p) = port::create(0) else { return -12 };
    let sv = fscore::serve::Serve::new(fs.clone(), prefix);
    fs.set_port(p);
    fs.ro.store(rdonly, Ordering::Relaxed);
    fscore::serve::register(p, sv.clone());
    port::register_kernel_handler(p, dispatch);
    MOUNTS.lock().push(Arc::new(Mnt { port: p, prefix, fs, serve: sv }));
    vfs_server::register_mount(prefix, p, "tmpfs", "tmpfs");
    vfs_server::set_mount_rdonly_by_port(p, rdonly);
    if let Some(sb) = vfs_server::mount_sb_by_port(p) { fscore::fast::attach(p, sb, &MEMFS_FAST); }
    0
}

/// `ro`/`rw` remount of the memfs at `prefix`. False when none is mounted there.
pub fn remount(prefix: &str, ro: bool) -> bool {
    let g = MOUNTS.lock();
    let Some(m) = g.iter().find(|m| m.prefix == prefix) else { return false };
    m.fs.ro.store(ro, Ordering::Relaxed);
    vfs_server::set_mount_rdonly_by_port(m.port, ro);
    true
}

/// True when `path` (a host path) lies on a memfs mount.
pub fn covers(path: &[u8]) -> bool {
    MOUNTS.lock().iter().any(|m| {
        let p = m.prefix.as_bytes();
        path.starts_with(p) && (path.len() == p.len() || path[p.len()] == b'/')
    })
}

/// True when a memfs mount is at `prefix`.
pub fn is_mounted(prefix: &str) -> bool { MOUNTS.lock().iter().any(|m| m.prefix == prefix) }

/// umount(2) of the memfs at `prefix`. `force`: MNT_FORCE/MNT_DETACH.
pub fn unmount(prefix: &str, force: bool) -> isize {
    let m = {
        let mut g = MOUNTS.lock();
        let Some(i) = g.iter().position(|m| m.prefix == prefix) else { return -22 };
        if !force && g[i].serve.open_files() > 0 { return -16; }
        g.remove(i)
    };
    fscore::serve::unregister(m.port);
    m.serve.shutdown();
    let keys: Vec<u64> = { let s = m.fs.st.lock(); s.nodes.iter().filter(|(_, n)| n.attr.kind() == S_IFREG).map(|(i, _)| *i).collect() };
    m.fs.drop_keys(&keys);
    vfs_server::unregister_mount(prefix);
    port::close(m.port);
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
            Some((ino, _, fh, ..)) => {
                let cx = fast_cx(pid);
                if len > 0 {
                    if let Err(e) = m.serve.kill_priv_at(ino, &vfs_server::cred_of(pid), &cx, sched::monotonic_ns()) { return Some(e.neg() as isize); }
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
    fn exec_read(&self, port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64) -> isize {
        self.pread(port, file_id, dst, len, pos, 0).unwrap_or(-9)
    }
    fn close(&self, port: u32, file_id: u64) { if let Some(m) = mnt_by_port(port) { m.serve.close(file_id); } }
    fn pin(&self, port: u32, ino: u64) {
        if let Some(m) = mnt_by_port(port) { if let Some(n) = m.fs.st.lock().nodes.get_mut(&ino) { n.pins += 1; } }
    }
    fn unpin(&self, port: u32, ino: u64) {
        let Some(m) = mnt_by_port(port) else { return };
        let key = { let mut s = m.fs.st.lock(); if let Some(n) = s.nodes.get_mut(&ino) { n.pins = n.pins.saturating_sub(1); } s.reap(ino) };
        if let Some(k) = key { m.fs.drop_keys(&[k]); }
    }
}
