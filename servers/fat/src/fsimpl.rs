//! `FatFs`: a FAT12/16/32 or exFAT volume as an `fscore` file system (read-only).
//!
//! Inode numbers. Number = byte position of the 8.3 entry (FAT) or of the File entry (exFAT) divided by 32, root = 1
//! (no entry lives in the first 32 bytes of a volume, so the numbers cannot clash). They are stable across mounts of the
//! same image. A table of the inodes seen by lookups (bounded, 64 Ki) maps a number back to what the library needs (the
//! byte stream, the attributes, the parent); a number the table forgot is ESTALE. Open files and open directories are
//! pinned in the table's shadow (`pins`) until the last close.
//!
//! Names. The library gives UTF-16; the mount shows UTF-8. Lookup is case-insensitive (FAT: simple upper-casing, exFAT:
//! the volume's table) and also finds an entry by its 8.3 alias. The entry answered carries the on-disk spelling's
//! exactness: a name spelled exactly as shown is cached forever by the dcache, any other spelling answers with
//! `entry_ttl_ns = 0` and a miss with `Neg(Some(0))`, so the dcache never holds a second spelling.
//!
//! Directories are read whole into a bounded listing (entries plus a sorted hash index), kept in a small LRU and dropped by
//! `drop_block_caches`. A directory that contains one of its own ancestors is refused with ELOOP at lookup.
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use fat_core::entry::{DirEntry, ATTR_RO};
use fat_core::exfat::ExfatVolume;
use fat_core::fat::{decode_short, FatVolume};
use fat_core::stream::{dir_chain_len, Hint, Storage, Stream};
use fat_core::time::FatTime;
use fat_core::Error;
use fscore::{
    Attr, Cx, DirKind, DirSink, Entry, Errno, Fh, FsFeatures, FsInfo, Gen, Ino, Lookup, NewNode, OpenFlags, RenameFlags, SetAttr,
    StatFs, WritePolicy, EINVAL, EIO, ELOOP, ENOENT, ENOMEM, ENOTDIR, EISDIR, EROFS, ESTALE, R, S_IFDIR, S_IFREG, TTL_FOREVER,
};
use spin::Mutex;

use crate::blk::{Blk, BlkRef};
use crate::kenv;
use crate::opts::{Opts, Short};

const ROOT: u64 = 1;
/// Most entries in one cached directory, and in all cached directories together.
const LIST_MAX: usize = 100_000;
const LIST_TOTAL: usize = 150_000;
const LISTS_MAX: usize = 32;
/// Inodes the lookup table remembers.
const RECS_MAX: usize = 65_536;
/// Deepest directory tree followed (the ancestor test needs the parents in the table, this bounds it for the rest).
const MAX_DEPTH: u32 = 1024;
const ALIAS: u32 = 1 << 31;
/// 1980-01-01 00:00:00, what the root directory (no entry) shows.
const EPOCH_1980: i64 = 315_532_800;
pub(crate) const VFAT_MAGIC: u32 = 0x4d44;
pub(crate) const EXFAT_MAGIC: u32 = 0x2011_BAB0;

enum Vol {
    Fat(FatVolume<BlkRef>),
    Exfat(ExfatVolume<BlkRef>),
}

macro_rules! vol {
    ($s:expr, $v:ident => $e:expr) => {
        match &$s.vol {
            Vol::Fat($v) => $e,
            Vol::Exfat($v) => $e,
        }
    };
}

/// What the table keeps of an inode.
#[derive(Clone, Copy)]
struct Rec {
    is_dir: bool,
    attr: u16,
    size: u64,
    /// Directories: the size shown (clusters of the chain times the cluster size).
    dsize: u64,
    stream: Stream,
    /// Start cluster, with 0 (the root as `..` names it) already replaced by the root's.
    first_cluster: u32,
    parent: u64,
    depth: u32,
    exe: bool,
    ct: i64,
    mt: i64,
    at: i64,
}

struct Listing {
    dir: u64,
    ents: Vec<DirEntry>,
    /// (hash of the folded name, entry index, ALIAS bit when it is the 8.3 alias), sorted.
    idx: Vec<(u32, u32)>,
    nsub: u32,
}

struct Lists {
    v: Vec<Arc<Listing>>,
    total: usize,
}

struct RunFile {
    s: Stream,
    hint: Mutex<Hint>,
}

pub(crate) struct FatFs {
    vol: Vol,
    blk: Arc<Blk>,
    o: Opts,
    exfat: bool,
    cb: u64,
    ncl: u64,
    root_first: u32,
    recs: Mutex<BTreeMap<u64, Rec>>,
    pins: Mutex<BTreeMap<u64, (u32, Rec, Arc<RunFile>)>>,
    lists: Mutex<Lists>,
    runs: Mutex<Vec<(u64, Arc<RunFile>)>>,
    free: Mutex<Option<u64>>,
    warned: AtomicBool,
}

fn fnv(units: impl Iterator<Item = u16>) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for u in units {
        h = (h ^ (u & 0xff) as u32).wrapping_mul(0x0100_0193);
        h = (h ^ (u >> 8) as u32).wrapping_mul(0x0100_0193);
    }
    h
}

/// The mode shown for an entry with DOS attributes `attr` (`exe`: its 8.3 extension is EXE, COM or BAT).
pub(crate) fn mode_of(o: &Opts, exfat: bool, attr: u16, is_dir: bool, exe: bool) -> u32 {
    let mut m = 0o777u32;
    if attr & ATTR_RO != 0 && (exfat || !is_dir || o.rodir) {
        m &= !0o222;
    }
    if is_dir {
        (m & !o.dmask) | S_IFDIR
    } else {
        if o.showexec && !exfat && !exe {
            m &= !0o111;
        }
        (m & !o.fmask) | S_IFREG
    }
}

pub(crate) fn is_exe(short: &Option<[u8; 11]>) -> bool {
    match short {
        Some(s) => {
            let mut x = [0u8; 3];
            for (d, c) in x.iter_mut().zip(&s[8..11]) {
                *d = c.to_ascii_uppercase();
            }
            matches!(&x, b"EXE" | b"COM" | b"BAT")
        }
        None => false,
    }
}

impl FatFs {
    pub(crate) fn open(blk: Arc<Blk>, o: Opts, exfat: bool) -> Result<FatFs, (String, Errno)> {
        let ss = blk.sector_size();
        let fail = |e: Error| -> (String, Errno) {
            let en = match e {
                Error::Io => EIO,
                Error::NoMem => ENOMEM,
                _ => EINVAL,
            };
            (alloc::format!("{}", e), en)
        };
        let (vol, cb, ncl, root_first, label) = if exfat {
            let v = ExfatVolume::open_on(BlkRef(blk.clone()), ss).map_err(fail)?;
            let g = v.geometry();
            let r = (g.cluster_size, g.cluster_count as u64, g.root_cluster);
            (Vol::Exfat(v), r.0, r.1, r.2, "exFAT")
        } else {
            let v = FatVolume::open_on(BlkRef(blk.clone()), ss).map_err(fail)?;
            let g = v.geometry();
            let r = (g.cluster_bytes(), g.cluster_count as u64, g.root_cluster);
            let l = match g.fat_type {
                fat_core::fat::FatType::Fat12 => "FAT12",
                fat_core::fat::FatType::Fat16 => "FAT16",
                fat_core::fat::FatType::Fat32 => "FAT32",
            };
            (Vol::Fat(v), r.0, r.1, r.2, l)
        };
        let fs = FatFs {
            vol,
            blk,
            o,
            exfat,
            cb: cb.max(1),
            ncl,
            root_first,
            recs: Mutex::new(BTreeMap::new()),
            pins: Mutex::new(BTreeMap::new()),
            lists: Mutex::new(Lists { v: Vec::new(), total: 0 }),
            runs: Mutex::new(Vec::new()),
            free: Mutex::new(None),
            warned: AtomicBool::new(false),
        };
        let stream = vol!(fs, v => v.root());
        // Linux shows the FAT root (it has no directory entry) at the epoch; exFAT's root shows the mount time there, which a mount cannot repeat, so it keeps 1980-01-01.
        let t = match &fs.vol {
            Vol::Fat(_) => 0,
            _ => (EPOCH_1980 - fs.o.time_offset as i64 * 60).saturating_mul(1_000_000_000),
        };
        let root = Rec {
            is_dir: true,
            attr: 0x10,
            size: 0,
            dsize: fs.dir_size(&stream, None).map_err(|en| (String::from("bad root directory chain"), en))?,
            stream,
            first_cluster: root_first,
            parent: ROOT,
            depth: 0,
            exe: false,
            ct: t,
            mt: t,
            at: t,
        };
        fs.recs.lock().insert(ROOT, root);
        kenv::log("[FAT] ");
        kenv::log(if exfat { "exfat" } else { "vfat" });
        kenv::log(" mounted read-only, ");
        kenv::log(label);
        kenv::log(", ");
        kenv::log_dec(ncl);
        kenv::log(" clusters of ");
        kenv::log_dec(cb);
        kenv::log(" bytes, sector ");
        kenv::log_dec(ss as u64);
        kenv::log(", device never written\n");
        Ok(fs)
    }

    /// Log the first library error of this mount, give its errno.
    fn err(&self, e: Error) -> Errno {
        if !self.warned.swap(true, Ordering::Relaxed) && !self.o.quiet {
            kenv::log(if self.exfat { "[FAT] exfat: " } else { "[FAT] vfat: " });
            kenv::log(&alloc::format!("{}\n", e));
        }
        match e {
            Error::NoMem => ENOMEM,
            Error::NotFound => ENOENT,
            Error::OutOfRange => EINVAL,
            _ => EIO,
        }
    }

    fn eff_cluster(&self, c: u32) -> u32 {
        if c == 0 { self.root_first } else { c }
    }

    fn ns(&self, t: &FatTime) -> i64 {
        t.unix_utc(self.o.time_offset).saturating_mul(1_000_000_000).saturating_add(t.nsec as i64)
    }

    fn dir_size(&self, s: &Stream, esize: Option<u64>) -> R<u64> {
        match s.storage {
            Storage::Fixed { .. } => Ok(s.len),
            Storage::Chain { start, nfc } => {
                if let (true, Some(z)) = (self.exfat, esize) {
                    return Ok(z);
                }
                if nfc {
                    return Ok(0);
                }
                // capped walk: a crafted chain fails the lookup instead of stalling the mount
                vol!(self, v => dir_chain_len(v, start)).map(|n| n.saturating_mul(self.cb)).map_err(|x| self.err(x))
            }
        }
    }

    fn make_rec(&self, e: &DirEntry, parent: u64, depth: u32) -> R<Rec> {
        let stream = if e.is_dir { vol!(self, v => v.dir_stream(e)).map_err(|x| self.err(x))? } else { vol!(self, v => v.file_stream(e)) };
        Ok(Rec {
            is_dir: e.is_dir,
            attr: e.attr,
            size: e.size,
            dsize: if e.is_dir { self.dir_size(&stream, Some(e.size))? } else { 0 },
            stream,
            first_cluster: self.eff_cluster(e.first_cluster),
            parent,
            depth,
            exe: is_exe(&e.short),
            ct: self.ns(&e.ctime),
            mt: self.ns(&e.mtime),
            at: self.ns(&e.atime),
        })
    }

    fn mode_of(&self, r: &Rec) -> u32 {
        mode_of(&self.o, self.exfat, r.attr, r.is_dir, r.exe)
    }

    fn attr_of(&self, ino: u64, r: &Rec) -> Attr {
        let size = if r.is_dir { r.dsize } else { r.size };
        let nlink = if !r.is_dir {
            1
        } else {
            match self.listing(ino, r) {
                Ok(l) => 2 + l.nsub,
                Err(_) => 2,
            }
        };
        Attr {
            mode: self.mode_of(r),
            nlink,
            uid: self.o.uid,
            gid: self.o.gid,
            rdev: 0,
            size,
            blocks: size.div_ceil(self.cb).saturating_mul(self.cb) / 512,
            blksize: self.cb.min(u32::MAX as u64) as u32,
            gen: 0,
            atime_ns: r.at,
            mtime_ns: r.mt,
            ctime_ns: r.ct,
            btime_ns: r.ct,
            attributes: 0,
        }
    }

    fn rec_of(&self, ino: u64) -> R<Rec> {
        if let Some(r) = self.recs.lock().get(&ino) {
            return Ok(*r);
        }
        if let Some(p) = self.pins.lock().get(&ino) {
            return Ok(p.1);
        }
        Err(ESTALE)
    }

    fn put(&self, ino: u64, r: Rec) {
        let mut g = self.recs.lock();
        if g.len() >= RECS_MAX && !g.contains_key(&ino) {
            // forget everything but the root; a number a client still holds is ESTALE afterwards (open files are pinned)
            let root = g.get(&ROOT).copied();
            let old = core::mem::take(&mut *g);
            if let Some(r) = root {
                g.insert(ROOT, r);
            }
            drop(g);
            drop(old);
            g = self.recs.lock();
        }
        g.insert(ino, r);
    }

    // ── names ──────────────────────────────────────────────────────────────────────────────────

    fn fold(&self, c: u16) -> u16 {
        match &self.vol {
            Vol::Fat(_) => fat_core::name::fold(c),
            Vol::Exfat(v) => v.upcase().up(c),
        }
    }

    fn hash(&self, name: &[u16]) -> u32 {
        fnv(name.iter().map(|c| self.fold(*c)))
    }

    fn names_eq(&self, a: &[u16], b: &[u16]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x == y || self.fold(*x) == self.fold(*y))
    }

    /// The name as it is shown (only 8.3-only entries are affected by `shortname=lower|win95`).
    fn shown(&self, e: &DirEntry) -> Vec<u16> {
        let mut n = e.name.clone();
        if !e.long && !self.exfat {
            match self.o.shortname {
                Short::Lower => n.iter_mut().for_each(|c| if (b'A' as u16..=b'Z' as u16).contains(c) { *c += 32 }),
                Short::Win95 => n.iter_mut().for_each(|c| if (b'a' as u16..=b'z' as u16).contains(c) { *c -= 32 }),
                _ => {}
            }
        }
        n
    }

    // ── directories ────────────────────────────────────────────────────────────────────────────

    fn build_listing(&self, dir: u64, st: &Stream) -> R<Listing> {
        let mut ents: Vec<DirEntry> = Vec::new();
        let mut nsub = 0u32;
        vol!(self, v => {
            for e in v.read_dir(st) {
                let e = e.map_err(|x| self.err(x))?;
                if e.is_dot() || e.name.is_empty() || e.name.iter().any(|c| *c == 0 || *c == b'/' as u16) {
                    continue;
                }
                if ents.len() >= LIST_MAX {
                    kenv::log("[FAT] directory too large to list\n");
                    return Err(EIO);
                }
                ents.try_reserve(1).map_err(|_| ENOMEM)?;
                if e.is_dir {
                    nsub += 1;
                }
                ents.push(e);
            }
        });
        let mut idx: Vec<(u32, u32)> = Vec::new();
        idx.try_reserve_exact(ents.len() * 2).map_err(|_| ENOMEM)?;
        for (i, e) in ents.iter().enumerate() {
            idx.push((self.hash(&e.name), i as u32));
            if e.long {
                if let Some(sh) = &e.short {
                    idx.push((self.hash(&decode_short(sh, 0)), i as u32 | ALIAS));
                }
            }
        }
        idx.sort_unstable();
        Ok(Listing { dir, ents, idx, nsub })
    }

    fn listing(&self, ino: u64, r: &Rec) -> R<Arc<Listing>> {
        {
            let mut c = self.lists.lock();
            if let Some(p) = c.v.iter().position(|l| l.dir == ino) {
                let l = c.v.remove(p);
                c.v.push(l.clone());
                return Ok(l);
            }
        }
        let l = Arc::new(self.build_listing(ino, &r.stream)?);
        let mut c = self.lists.lock();
        if let Some(p) = c.v.iter().position(|x| x.dir == ino) {
            let o = c.v.remove(p);
            c.total -= o.ents.len();
        }
        c.total += l.ents.len();
        c.v.push(l.clone());
        while (c.total > LIST_TOTAL || c.v.len() > LISTS_MAX) && c.v.len() > 1 {
            let o = c.v.remove(0);
            c.total -= o.ents.len();
        }
        Ok(l)
    }

    /// (index of the entry, true when `name` is spelled exactly as shown). Exact spelling first, then any case, then the 8.3 alias.
    fn find(&self, l: &Listing, name: &[u16]) -> Option<(usize, bool)> {
        let h = self.hash(name);
        let start = l.idx.partition_point(|x| x.0 < h);
        let mut fold_hit = None;
        let mut alias_hit = None;
        for &(hh, ix) in l.idx.get(start..)? {
            if hh != h {
                break;
            }
            let i = (ix & !ALIAS) as usize;
            let e = l.ents.get(i)?;
            if ix & ALIAS != 0 {
                if alias_hit.is_none() {
                    if let Some(sh) = &e.short {
                        if self.names_eq(&decode_short(sh, 0), name) {
                            alias_hit = Some(i);
                        }
                    }
                }
            } else {
                if self.shown(e) == name {
                    return Some((i, true));
                }
                if fold_hit.is_none() && self.names_eq(&e.name, name) {
                    fold_hit = Some(i);
                }
            }
        }
        fold_hit.or(alias_hit).map(|i| (i, false))
    }

    /// Is a directory starting at `cluster` one of the ancestors of `parent` (or `parent` itself)?
    fn is_ancestor(&self, parent: u64, cluster: u32) -> bool {
        let g = self.recs.lock();
        let mut cur = parent;
        for _ in 0..MAX_DEPTH {
            let Some(r) = g.get(&cur) else { return false };
            if r.first_cluster == cluster {
                return true;
            }
            if cur == ROOT || r.parent == cur {
                return false;
            }
            cur = r.parent;
        }
        true
    }

    fn lookup_inner(&self, dir: u64, name: &[u8]) -> R<Entry> {
        let rec = self.rec_of(dir)?;
        if !rec.is_dir {
            return Err(ENOTDIR);
        }
        if name == b"." {
            return Ok(self.entry_of(dir, &rec, TTL_FOREVER));
        }
        if name == b".." {
            let p = self.rec_of(rec.parent)?;
            return Ok(self.entry_of(rec.parent, &p, TTL_FOREVER));
        }
        let orig: Vec<u16> = core::str::from_utf8(name).map_err(|_| ENOENT)?.encode_utf16().collect();
        let mut n16 = orig.clone();
        if !(self.exfat && self.o.keep_last_dots) {
            while n16.last() == Some(&(b'.' as u16)) {
                n16.pop();
            }
        }
        if n16.is_empty() {
            return Err(ENOENT);
        }
        let l = self.listing(dir, &rec)?;
        let (i, exact) = self.find(&l, &n16).ok_or(ENOENT)?;
        let e = l.ents.get(i).ok_or(EIO)?;
        if e.is_dir && (rec.depth + 1 > MAX_DEPTH || self.is_ancestor(dir, self.eff_cluster(e.first_cluster))) {
            return Err(ELOOP);
        }
        let r = self.make_rec(e, dir, rec.depth + 1)?;
        let ino = e.pos / 32;
        self.put(ino, r);
        let exact = exact && n16.len() == orig.len() && self.shown(e) == orig;
        Ok(self.entry_of(ino, &r, if exact { TTL_FOREVER } else { 0 }))
    }

    fn entry_of(&self, ino: u64, r: &Rec, ttl: u64) -> Entry {
        Entry { ino: Ino(ino), gen: Gen(0), attr: self.attr_of(ino, r), entry_ttl_ns: ttl, attr_ttl_ns: TTL_FOREVER }
    }

    fn run_file(&self, ino: u64) -> R<Arc<RunFile>> {
        if let Some(p) = self.pins.lock().get(&ino) {
            return Ok(p.2.clone());
        }
        if let Some(e) = self.runs.lock().iter().find(|e| e.0 == ino) {
            return Ok(e.1.clone());
        }
        let r = self.rec_of(ino)?;
        if r.is_dir {
            return Err(EISDIR);
        }
        let rf = Arc::new(RunFile { s: r.stream, hint: Mutex::new(Hint::default()) });
        let mut g = self.runs.lock();
        if g.len() >= 16 {
            g.remove(0);
        }
        g.push((ino, rf.clone()));
        Ok(rf)
    }

    fn free_clusters(&self) -> u64 {
        if let Some(f) = *self.free.lock() {
            return f;
        }
        let f = match &self.vol {
            Vol::Fat(v) => {
                let hint = if self.o.usefree { v.fsinfo().ok().flatten().and_then(|i| i.free_clusters).map(u64::from) } else { None };
                hint.or_else(|| v.count_free().ok().map(u64::from))
            }
            Vol::Exfat(v) => v.count_allocated().ok().map(|a| self.ncl.saturating_sub(a)),
        };
        match f {
            Some(f) => {
                *self.free.lock() = Some(f);
                f
            }
            None => 0,
        }
    }
}

impl Drop for FatFs {
    fn drop(&mut self) {
        kenv::log("[FAT] unmounted (cache hits ");
        kenv::log_dec(self.blk.hits.load(Ordering::Relaxed));
        kenv::log(" misses ");
        kenv::log_dec(self.blk.misses.load(Ordering::Relaxed));
        kenv::log(")\n");
    }
}

impl fscore::SuperOps for FatFs {
    fn info(&self) -> FsInfo {
        FsInfo {
            magic: if self.exfat { EXFAT_MAGIC } else { VFAT_MAGIC },
            name: if self.exfat { "exfat" } else { "vfat" },
            features: FsFeatures(FsFeatures::RDONLY | FsFeatures::BIGINO | FsFeatures::PCREAD),
            wpolicy: WritePolicy::Through,
            blksize: self.cb.min(u32::MAX as u64) as u32,
            max_file: if self.exfat { i64::MAX as u64 } else { 0xffff_ffff },
            time_gran_ns: if self.exfat { 10_000_000 } else { 2_000_000_000 },
            name_max: 255,
        }
    }
    fn root(&self) -> Ino {
        Ino(ROOT)
    }
    fn statfs(&self) -> R<StatFs> {
        let free = self.free_clusters().min(self.ncl);
        Ok(StatFs {
            magic: if self.exfat { EXFAT_MAGIC } else { VFAT_MAGIC },
            bsize: self.cb.min(u32::MAX as u64) as u32,
            blocks: self.ncl,
            bfree: free,
            bavail: free,
            files: 0,
            ffree: 0,
            namelen: 1530, // Linux: 255 * NLS_MAX_CHARSET_SIZE (6)
            frsize: self.cb.min(u32::MAX as u64) as u32,
            flags: 0,
        })
    }
    fn sync_fs(&self, _wait: bool) -> R<()> {
        Ok(())
    }
    fn iget(&self, ino: Ino, gen: Gen) -> R<Attr> {
        if gen.0 != 0 {
            return Err(ESTALE);
        }
        let r = self.rec_of(ino.0)?;
        Ok(self.attr_of(ino.0, &r))
    }
    fn drop_block_caches(&self) {
        self.drop_block_caches_counted();
    }
    fn drop_block_caches_counted(&self) -> (usize, usize) {
        let (l, r) = {
            let mut c = self.lists.lock();
            let n = c.v.len();
            let old = core::mem::take(&mut c.v);
            c.total = 0;
            drop(c);
            drop(old);
            let mut g = self.runs.lock();
            let m = g.len();
            g.clear();
            (n, m)
        };
        (self.blk.drop_caches() + l + r, 0)
    }
}

impl fscore::InodeOps for FatFs {
    fn lookup(&self, dir: Ino, name: &[u8], _cx: &Cx) -> R<Entry> {
        self.lookup_inner(dir.0, name)
    }
    fn lookup2(&self, dir: Ino, name: &[u8], _cx: &Cx) -> R<Lookup> {
        match self.lookup_inner(dir.0, name) {
            Ok(e) => Ok(Lookup::Pos(e)),
            // not found under any spelling: not cached, so a later create of another spelling can never meet a stale miss
            Err(e) if e == ENOENT => Ok(Lookup::Neg(Some(0))),
            Err(e) => Err(e),
        }
    }
    fn getattr(&self, ino: Ino) -> R<Attr> {
        let r = self.rec_of(ino.0)?;
        Ok(self.attr_of(ino.0, &r))
    }
    fn setattr(&self, _: Ino, _: &SetAttr, _: &Cx) -> R<Attr> {
        Err(EROFS)
    }
    fn readdir(&self, dir: Ino, cookie: u64, _plus: bool, sink: &mut dyn DirSink) -> R<()> {
        let rec = self.rec_of(dir.0)?;
        if !rec.is_dir {
            return Err(ENOTDIR);
        }
        let mut i = cookie as usize;
        if i == 0 {
            if !sink.push(b".", dir, DirKind::Dir, 1, None) {
                return Ok(());
            }
            i = 1;
        }
        if i == 1 {
            if !sink.push(b"..", Ino(rec.parent), DirKind::Dir, 2, None) {
                return Ok(());
            }
            i = 2;
        }
        let l = self.listing(dir.0, &rec)?;
        while let Some(e) = l.ents.get(i - 2) {
            let name = fat_core::name::utf16_lossy(&self.shown(e));
            let kind = if e.is_dir { DirKind::Dir } else { DirKind::Reg };
            if !sink.push(name.as_bytes(), Ino(e.pos / 32), kind, (i + 1) as u64, None) {
                break;
            }
            i += 1;
        }
        Ok(())
    }
    fn readlink(&self, _: Ino, _: &mut Vec<u8>) -> R<()> {
        Err(EINVAL)
    }
    fn create(&self, _: Ino, _: &[u8], _: NewNode<'_>, _: u32, _: &Cx) -> R<Entry> {
        Err(EROFS)
    }
    fn link(&self, _: Ino, _: Ino, _: &[u8], _: &Cx) -> R<Entry> {
        Err(EROFS)
    }
    fn unlink(&self, _: Ino, _: &[u8], _: bool, _: &Cx) -> R<()> {
        Err(EROFS)
    }
    fn rename(&self, _: Ino, _: &[u8], _: Ino, _: &[u8], _: RenameFlags, _: &Cx) -> R<()> {
        Err(EROFS)
    }
}

impl fscore::FileOps for FatFs {
    fn open(&self, ino: Ino, flags: u32, _cx: &Cx) -> R<(Fh, OpenFlags)> {
        const O_ACCMODE: u32 = 3;
        const O_TRUNC: u32 = 0o1000;
        let r = self.rec_of(ino.0)?;
        if !r.is_dir && flags & (O_ACCMODE | O_TRUNC) != 0 {
            return Err(EROFS);
        }
        let mut p = self.pins.lock();
        match p.get_mut(&ino.0) {
            Some(e) => e.0 += 1,
            None => {
                let rf = Arc::new(RunFile { s: r.stream, hint: Mutex::new(Hint::default()) });
                p.insert(ino.0, (1, r, rf));
            }
        }
        Ok(Default::default())
    }
    fn release(&self, ino: Ino, _fh: Fh) {
        let mut p = self.pins.lock();
        let gone = match p.get_mut(&ino.0) {
            Some(e) => {
                e.0 -= 1;
                e.0 == 0
            }
            None => false,
        };
        if gone {
            p.remove(&ino.0);
        }
    }
    fn fsync(&self, _: Ino, _: Fh, _: bool) -> R<()> {
        Ok(())
    }
    fn fallocate(&self, _: Ino, _: u32, _: u64, _: u64) -> R<()> {
        Err(EROFS)
    }
}

impl fscore::AddressSpaceOps for FatFs {
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> {
        let rf = self.run_file(ino.0)?;
        let mut h = *rf.hint.lock();
        let n = vol!(self, v => v.read_hint(&rf.s, off, buf, &mut h)).map_err(|x| self.err(x))?;
        *rf.hint.lock() = h;
        Ok(n)
    }
}
