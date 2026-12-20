//! File data operations (lane xfsw5, design xfsrw-wiring 2.2, 2.3, 3.2, 3.3, 3.5): byte-granular
//! write, tail zeroing, extend, truncate (up and down), hole punch, zero range, fallocate, the
//! conversion of unwritten extents after the data is on disk, trim of blocks past EOF, fsync and
//! fdatasync. Host-tested over `LogDev`; nothing here knows the kernel.
//!
//! `DataIo` owns a small page cache (one page = one block) and the in-core size of every file it
//! touched. The kernel's own page cache replaces it in W8; the steps are public so W8 can call them
//! one at a time (`map_prefix`, `write_run`, `convert_size`, `unmap_blocks`).
//!
//! Ordering (design 3.2). The rule is "data before the metadata that makes it visible":
//!   * new blocks: map as UNWRITTEN (own transaction), write the data, then ONE transaction converts
//!     the written ranges and raises di_size. Whatever the old content of the blocks, a reader only
//!     sees it through a written extent, which exists only after the data is on disk (the commit
//!     record of that transaction carries PREFLUSH). `DBrk::convfirst` swaps the two: must fail.
//!   * overwrite of written blocks: in place; only timestamps are logged.
//!   * di_size = min(in-core size, end of the data written); it never goes ahead of the data.
//!   * truncate down: flush, zero the tail of the last block and write it, THEN log the size, then
//!     free the blocks in batches from the end. (Extension zeroes the tail again, so a tail left
//!     behind by a crash is never visible; the two together are what Linux does too.)
//!   * a write that starts past EOF, a truncate up, an fallocate that extends and a zero range zero
//!     the old tail (and every mapped written block between the old size and the new one) in the
//!     cache and write it before the size is logged. `DBrk::no_tailzero` skips every one of these.
//!   * punch and zero range: the partial blocks at both ends are zeroed in place and written before
//!     the whole blocks between them are unmapped.
//!   * fsync = write back, force the log, flush the device (a pure overwrite logs nothing, the flush
//!     alone makes its data durable; `DBrk::no_flush` skips it).
//!
//! Space (design 3.5): every transaction that can take blocks asks for its worst case in
//! `trans_alloc_blocks` before anything is dirty. Mapping uses `Resv::Normal`; conversion, unmap and
//! the size transactions use `Resv::Pool` (they must work on a full disk). `map_prefix` and
//! fallocate retry in halves and return the part that fits, like Linux: ENOSPC after a partial
//! success keeps the blocks that were mapped.
//!
//! On-disk values never index or overflow: sizes and offsets are checked, every lookup goes through
//! `Fork`, a malformed inode is an error. Page buffers are allocated (fallibly) before the first
//! transaction of an operation.
use crate::bmap::*;
use crate::defer::*;
use crate::ns::{stamp, Now};
use crate::space::*;
use crate::write::*;
use crate::*;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use xfs_core::util::{be16, be64};

const RES: u32 = 65536;
/// Extents freed per transaction chain of a truncate.
const UNMAP_BATCH: usize = 32;
/// Most blocks `zero_cache` handles in one call.
const ZERO_CACHE_MAX: u64 = 4096;
/// Largest file size (bytes) that is accepted.
pub const MAX_FILE_SIZE: u64 = i64::MAX as u64;

pub use crate::file::DIFLAG_PREALLOC;
pub const DIFLAG_APPEND: u16 = 1 << 4;

pub const FALLOC_KEEP_SIZE: u32 = 0x01;
pub const FALLOC_PUNCH_HOLE: u32 = 0x02;
pub const FALLOC_COLLAPSE_RANGE: u32 = 0x08;
pub const FALLOC_ZERO_RANGE: u32 = 0x10;
pub const FALLOC_INSERT_RANGE: u32 = 0x20;
pub const FALLOC_UNSHARE_RANGE: u32 = 0x40;

/// Deliberate bugs for the negative controls (each must make the crash matrix fail).
#[derive(Debug, Clone, Copy, Default)]
pub struct DBrk {
    /// Convert and raise the size before the data is written (log forced in between).
    pub convfirst: bool,
    /// Never zero a tail (truncate, extend, page-in beyond EOF).
    pub no_tailzero: bool,
    /// fsync does not flush the device.
    pub no_flush: bool,
}

#[derive(Debug, Clone)]
struct Page {
    data: Vec<u8>,
    dirty: bool,
}

/// Page cache, in-core sizes and timestamps to log of the files being operated on.
pub struct DataIo {
    pub bs: usize,
    pages: BTreeMap<(u64, u64), Page>,
    isize: BTreeMap<u64, u64>,
    mtime_dirty: BTreeSet<u64>,
    /// Time stamped into the inode by the next transaction that logs it.
    pub now: Now,
    pub brk: DBrk,
    /// Blocks of the last `fallocate` that was mapped before it ran out of space.
    pub partial_blocks: u64,
}

fn zbuf(n: usize) -> Result<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| LogError::NoMemory)?;
    v.resize(n, 0);
    Ok(v)
}

fn cdiv(a: u64, b: u64) -> u64 {
    a / b + (a % b != 0) as u64
}

impl DataIo {
    pub fn new<D: LogDev>(xl: &XLog<D>) -> DataIo {
        DataIo {
            bs: xl.sb.blocksize as usize,
            pages: BTreeMap::new(),
            isize: BTreeMap::new(),
            mtime_dirty: BTreeSet::new(),
            now: (1_700_000_000, 0),
            brk: DBrk::default(),
            partial_blocks: 0,
        }
    }

    fn bsz(&self) -> u64 {
        self.bs as u64
    }

    /// In-core size of `ino` in bytes.
    pub fn size<D: LogDev>(&mut self, xl: &XLog<D>, ino: u64) -> Result<u64> {
        if let Some(&s) = self.isize.get(&ino) {
            return Ok(s);
        }
        let (_, sz) = load_ro(xl, ino)?;
        if sz > MAX_FILE_SIZE {
            return Err(LogError::Corrupt("di_size out of range"));
        }
        self.isize.insert(ino, sz);
        Ok(sz)
    }

    /// Dirty pages of `ino`.
    pub fn dirty_blocks(&self, ino: u64) -> Vec<u64> {
        self.pages.range((ino, 0)..=(ino, u64::MAX)).filter(|(_, p)| p.dirty).map(|(k, _)| k.1).collect()
    }

    /// Forget every page of `ino` and its in-core size (after a failed writeback or an unmount).
    pub fn forget(&mut self, ino: u64) {
        self.drop_pages(ino, 0, u64::MAX);
        self.isize.remove(&ino);
        self.mtime_dirty.remove(&ino);
    }

    fn drop_pages(&mut self, ino: u64, from: u64, to: u64) {
        if from >= to {
            return;
        }
        let ks: Vec<(u64, u64)> = self.pages.range((ino, from)..(ino, to)).map(|(k, _)| *k).collect();
        for k in ks {
            self.pages.remove(&k);
        }
    }

    // ---- reading ------------------------------------------------------------------------------

    /// Bytes of block `fb` as a reader sees them (cache, else the device through the fork, zeros
    /// for holes and unwritten extents).
    fn block_bytes<D: LogDev>(&self, xl: &XLog<D>, fk: &Fork, ino: u64, fb: u64) -> Result<Vec<u8>> {
        if let Some(p) = self.pages.get(&(ino, fb)) {
            let mut v = zbuf(self.bs)?;
            v.copy_from_slice(&p.data);
            return Ok(v);
        }
        let mut out = zbuf(self.bs)?;
        if let Some(e) = fk.lookup(fb) {
            if !e.unw {
                xl.dev.read(xl.sb.fsb_daddr(e.fsb + (fb - e.off)), &mut out)?;
            }
        }
        Ok(out)
    }

    /// read(2): up to `len` bytes at `off`, clipped at the in-core size.
    pub fn read<D: LogDev>(&mut self, xl: &XLog<D>, ino: u64, off: u64, len: usize) -> Result<Vec<u8>> {
        let size = self.size(xl, ino)?;
        if off >= size || len == 0 {
            return Ok(Vec::new());
        }
        let n = (len as u64).min(size - off) as usize;
        let (fk, _) = load_ro(xl, ino)?;
        let mut out = Vec::new();
        out.try_reserve_exact(n).map_err(|_| LogError::NoMemory)?;
        let mut pos = off;
        while out.len() < n {
            let fb = pos / self.bsz();
            let inb = (pos % self.bsz()) as usize;
            let take = (self.bs - inb).min(n - out.len());
            let b = self.block_bytes(xl, &fk, ino, fb)?;
            out.extend_from_slice(&b[inb..inb + take]);
            pos += take as u64;
        }
        Ok(out)
    }

    // ---- pages --------------------------------------------------------------------------------

    /// A page for block `fb` made from the disk (zeros for a hole or an unwritten extent), with
    /// everything at or past `isz` zeroed (the tail rule). Not inserted.
    fn make_page<D: LogDev>(&self, xl: &XLog<D>, fk: &Fork, fb: u64, isz: u64) -> Result<(Vec<u8>, bool)> {
        let mut data = zbuf(self.bs)?;
        if let Some(e) = fk.lookup(fb) {
            if !e.unw {
                xl.dev.read(xl.sb.fsb_daddr(e.fsb + (fb - e.off)), &mut data)?;
            }
        }
        let mut changed = false;
        if !self.brk.no_tailzero {
            let start = fb * self.bsz();
            let from = isz.saturating_sub(start).min(self.bsz()) as usize;
            if data[from..].iter().any(|&b| b != 0) {
                data[from..].fill(0);
                changed = true;
            }
        }
        Ok((data, changed))
    }

    /// Zero bytes [from, to) of the file in the cache and mark the pages dirty where something
    /// changed. Only blocks that read back as data matter: a page that exists, or a written
    /// extent; holes and unwritten extents read as zeros already.
    fn zero_cache<D: LogDev>(&mut self, xl: &XLog<D>, ino: u64, from: u64, to: u64) -> Result<()> {
        if from >= to {
            return Ok(());
        }
        let (fk, _) = load_ro(xl, ino)?;
        let isz = self.size(xl, ino)?;
        let (b0, b1) = (from / self.bsz(), cdiv(to, self.bsz()));
        // only a handful of blocks ever need it (an edge, the old tail, blocks left past EOF by a
        // crash); a volume with a huge written range past EOF is refused, not cached
        let written: u64 = fk.exts.iter().filter(|e| !e.unw && e.off < b1 && e.end() > b0).map(|e| e.end().min(b1) - e.off.max(b0)).sum();
        if written > ZERO_CACHE_MAX || self.pages.range((ino, b0)..(ino, b1)).count() as u64 > ZERO_CACHE_MAX {
            return Err(LogError::Invalid("too many written blocks to zero in one step"));
        }
        // the blocks to look at: cached pages and written extents in [b0, b1)
        let mut fbs: BTreeSet<u64> = self.pages.range((ino, b0)..(ino, b1)).map(|(k, _)| k.1).collect();
        for e in &fk.exts {
            if !e.unw && e.off < b1 && e.end() > b0 {
                for fb in e.off.max(b0)..e.end().min(b1) {
                    fbs.insert(fb);
                }
            }
        }
        // allocate every page before one is changed
        let mut fresh: Vec<(u64, Vec<u8>, bool)> = Vec::new();
        for &fb in &fbs {
            if !self.pages.contains_key(&(ino, fb)) {
                let (d, ch) = self.make_page(xl, &fk, fb, isz)?;
                fresh.push((fb, d, ch));
            }
        }
        for (fb, d, ch) in fresh {
            self.pages.insert((ino, fb), Page { data: d, dirty: ch });
        }
        for &fb in &fbs {
            let start = fb * self.bsz();
            let a = from.max(start) - start;
            let b = to.min(start + self.bsz()) - start;
            if let Some(p) = self.pages.get_mut(&(ino, fb)) {
                let (a, b) = (a as usize, b as usize);
                if p.data[a..b].iter().any(|&x| x != 0) {
                    p.data[a..b].fill(0);
                    p.dirty = true;
                }
            }
        }
        Ok(())
    }

    // ---- transactions: mapping ----------------------------------------------------------------

    /// One transaction: map the holes of [fb, fb + n) as unwritten extents. Returns the blocks
    /// mapped. `prealloc` sets DIFLAG_PREALLOC. NoSpace is only answered on a clean transaction.
    fn map_once<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, fb: u64, n: u64, prealloc: bool) -> Result<u64> {
        let (f0, _) = load_ro(xl, ino)?;
        let holes: u64 = f0.holes(fb, n).iter().map(|&(_, l)| l as u64).sum();
        let fl0 = be16(&xl.inode_view(ino)?, 90);
        let flag = prealloc && fl0 & DIFLAG_PREALLOC == 0;
        if holes == 0 && !flag {
            return Ok(0);
        }
        let res = fork_res(xl, ino, RES, 4)?;
        let blocks = if holes == 0 { 0 } else { crate::resv::data_map(xl, ino, holes)? };
        let mut tp = xl.trans_alloc_blocks(res, blocks, Resv::Normal)?;
        let mut d = Dfops::new();
        let mut fk = load(xl, &mut tp, ino)?;
        let mut a = Alloc::new(xl, &mut tp);
        lock_fork_ags(&mut a, ino, &fk, &[])?;
        let (added, short) = alloc_range_p(&mut a, &mut d, ino, &mut fk, fb, n, true)?;
        if flag {
            let ip = a.xl.inode_mut(a.tp, ino)?;
            let fl = be16(ip, 90) | DIFLAG_PREALLOC;
            ip[90..92].copy_from_slice(&fl.to_be_bytes());
            // logged at once: the next call that fetches a buffer may evict a clean-looking one
            a.xl.log_inode(a.tp, ino)?;
        }
        if added != 0 {
            store(&mut a, &mut d, ino, &mut fk, added)?;
            a.finish(&mut d)?;
        } else if flag {
            a.xl.log_inode(a.tp, ino)?;
        } else {
            drop(a);
            xl.trans_cancel(tp)?;
            return Ok(0);
        }
        drop(a);
        xl.trans_commit(tp)?;
        let _ = short; // the part that did not fit is simply not mapped: the caller sees it
        Ok(added as u64)
    }

    /// Map the holes of [fb, fb + n) as unwritten extents, retrying in halves when the space
    /// promise fails. Returns (blocks of the range from `fb` on that are mapped without a hole,
    /// error that stopped it). A prefix may be mapped when the error is NoSpace.
    pub fn map_prefix<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, fb: u64, n: u64, prealloc: bool) -> (u64, Option<LogError>) {
        let mut done = 0u64; // blocks of the range handled (mapped, or already there)
        // never more than the filesystem holds: the hole sizes of the fork are 32 bit
        let mut chunk = n.min(xl.sb.dblocks).min(1 << 30).max(1);
        let mut err = None;
        while done < n {
            let take = chunk.min(n - done);
            match self.map_once(xl, ino, fb + done, take, prealloc && done == 0) {
                Ok(_) => {
                    // count the mapped prefix from the fork, not from what this call added
                    match load_ro(xl, ino) {
                        Ok((fk, _)) => {
                            if fk.holes(fb + done, take).is_empty() {
                                done += take;
                            } else {
                                err = Some(LogError::NoSpace);
                                break;
                            }
                        }
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    }
                }
                Err(LogError::NoSpace) if take > 1 => chunk = take / 2,
                Err(e) => {
                    err = Some(e);
                    break;
                }
            }
        }
        // the usable prefix: first hole of the whole range
        let mapped = match load_ro(xl, ino) {
            Ok((fk, _)) => fk.holes(fb, n).first().map_or(n, |h| h.0 - fb),
            Err(_) => done,
        };
        (mapped, err)
    }

    // ---- transactions: data, conversion, size -------------------------------------------------

    /// Write the cached pages `fbs` (ascending, all mapped) to the device, run by run within an
    /// extent. No flush, nothing logged.
    pub fn write_run<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, fbs: &[u64]) -> Result<()> {
        let (fk, _) = load_ro(xl, ino)?;
        let mut i = 0;
        while i < fbs.len() {
            let e = fk.lookup(fbs[i]).ok_or(LogError::Corrupt("writeback: block without a mapping"))?;
            let fsb = e.fsb + (fbs[i] - e.off);
            let mut j = i + 1;
            while j < fbs.len() && fbs[j] == fbs[j - 1] + 1 && fbs[j] < e.end() {
                j += 1;
            }
            let mut buf = Vec::new();
            buf.try_reserve_exact((j - i) * self.bs).map_err(|_| LogError::NoMemory)?;
            for fb in &fbs[i..j] {
                let p = self.pages.get(&(ino, *fb)).ok_or(LogError::Corrupt("writeback: page vanished"))?;
                buf.extend_from_slice(&p.data);
            }
            xl.dev.write(xl.sb.fsb_daddr(fsb), &buf, false, false)?;
            i = j;
        }
        xl.dev.mark();
        for fb in fbs {
            if let Some(p) = self.pages.get_mut(&(ino, *fb)) {
                p.dirty = false;
            }
        }
        Ok(())
    }

    /// One transaction: convert the written parts of `rs` (unwritten extents) to written, raise
    /// di_size to `want` when it is higher, stamp the times when `stamp_t`. Cancels when nothing
    /// changes. Uses the reserve pool: the data is on disk already.
    pub fn convert_size<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, rs: &[(u64, u64)], want: u64, stamp_t: bool) -> Result<bool> {
        let res = fork_res(xl, ino, RES, rs.len())?;
        let blocks = if rs.is_empty() { 0 } else { crate::resv::data_convert(xl, ino, rs.len() as u64)? };
        let mut tp = xl.trans_alloc_blocks(res, blocks, Resv::Pool)?;
        let mut d = Dfops::new();
        let mut fk = load(xl, &mut tp, ino)?;
        let mut a = Alloc::new(xl, &mut tp);
        lock_fork_ags(&mut a, ino, &fk, rs)?;
        let mut changed = false;
        for &(s, l) in rs {
            changed |= convert_range(&mut a, ino, &mut fk, s, l, false)?;
        }
        let ip = a.xl.inode_mut(a.tp, ino)?;
        let size_changed = want > be64(ip, 56);
        if size_changed {
            ip[56..64].copy_from_slice(&want.to_be_bytes());
            a.xl.log_inode(a.tp, ino)?;
        }
        if !changed && !size_changed && !stamp_t {
            drop(a);
            xl.trans_cancel(tp)?;
            return Ok(false);
        }
        if stamp_t {
            stamp(&mut a, ino, self.now, &[40, 48])?;
        }
        if changed {
            store(&mut a, &mut d, ino, &mut fk, 0)?;
            a.finish(&mut d)?;
        } else {
            a.xl.log_inode(a.tp, ino)?;
        }
        drop(a);
        xl.trans_commit(tp)?;
        Ok(true)
    }

    /// Write back the dirty pages of `ino` in [from_fb, to_fb): map what has no block, write the
    /// data, then convert and raise di_size to min(in-core size, `size_limit`). Needs no dirty
    /// page to raise the size.
    fn writeback_range<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, from_fb: u64, to_fb: u64, size_limit: u64, stamp_t: bool) -> Result<()> {
        let isz = self.size(xl, ino)?;
        let dirty: Vec<u64> = self.pages.range((ino, from_fb)..(ino, to_fb)).filter(|(_, p)| p.dirty).map(|(k, _)| k.1).collect();
        // blocks without a mapping (stores through a mapping): map them first
        for r in runs(&dirty) {
            let (fk, _) = load_ro(xl, ino)?;
            if !fk.holes(r.0, r.1).is_empty() {
                let (m, e) = self.map_prefix(xl, ino, r.0, r.1, false);
                if m < r.1 {
                    return Err(e.unwrap_or(LogError::NoSpace));
                }
            }
        }
        let (dsz_now, want_base) = {
            let (_, d) = load_ro(xl, ino)?;
            (d, isz.min(size_limit))
        };
        let want = want_base.max(dsz_now);
        let rs = {
            // unwritten ranges among the dirty pages
            let (fk, _) = load_ro(xl, ino)?;
            let mut out: Vec<(u64, u64)> = Vec::new();
            for r in runs(&dirty) {
                let mut cur = r.0;
                while cur < r.0 + r.1 {
                    match fk.lookup(cur) {
                        Some(e) => {
                            let stop = e.end().min(r.0 + r.1);
                            if e.unw {
                                out.push((cur, stop - cur));
                            }
                            cur = stop;
                        }
                        None => return Err(LogError::Corrupt("writeback: block without a mapping")),
                    }
                }
            }
            out
        };
        let sp = stamp_t && self.mtime_dirty.contains(&ino);
        if self.brk.convfirst {
            self.convert_size(xl, ino, &rs, want, sp)?;
            // another thread's fsync (or a space-driven push) forces the log in this window
            xl.log_force()?;
            self.write_run(xl, ino, &dirty)?;
        } else {
            self.write_run(xl, ino, &dirty)?;
            self.convert_size(xl, ino, &rs, want, sp)?;
        }
        if sp {
            self.mtime_dirty.remove(&ino);
        }
        Ok(())
    }

    /// Write back everything dirty of `ino`.
    pub fn writeback<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64) -> Result<()> {
        self.writeback_range(xl, ino, 0, u64::MAX, u64::MAX, true)
    }

    /// Drop the dirty pages of `ino` after a failed writeback; the in-core size goes back to
    /// di_size.
    pub fn drop_dirty<D: LogDev>(&mut self, xl: &XLog<D>, ino: u64) -> Result<()> {
        let ks: Vec<u64> = self.dirty_blocks(ino);
        for k in ks {
            self.pages.remove(&(ino, k));
        }
        let (_, sz) = load_ro(xl, ino)?;
        self.isize.insert(ino, sz);
        Ok(())
    }

    // ---- write --------------------------------------------------------------------------------

    /// write(2) of `data` at `off`: maps the blocks (unwritten), copies into the cache. Returns the
    /// bytes written: fewer than asked when the disk fills (ENOSPC only if none fit).
    pub fn write<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, off: u64, data: &[u8]) -> Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        let end = off.checked_add(data.len() as u64).filter(|&e| e <= MAX_FILE_SIZE).ok_or(LogError::Invalid("write beyond the maximum file size"))?;
        let bs = self.bsz();
        let isz = self.size(xl, ino)?;
        // the old tail and every mapped block between the old size and the write
        if off > isz && !self.brk.no_tailzero {
            self.zero_cache(xl, ino, isz, off)?;
        }
        let (b0, b1) = (off / bs, cdiv(end, bs));
        // pages first: nothing is dirty when an allocation fails
        let (fk, _) = load_ro(xl, ino)?;
        let mut fresh: Vec<(u64, Vec<u8>)> = Vec::new();
        for fb in b0..b1 {
            if self.pages.contains_key(&(ino, fb)) {
                continue;
            }
            let start = fb * bs;
            let whole = off <= start && end >= start + bs;
            let page = if whole { zbuf(self.bs)? } else { self.make_page(xl, &fk, fb, isz)?.0 };
            fresh.push((fb, page));
        }
        let (mapped, err) = self.map_prefix(xl, ino, b0, b1 - b0, false);
        if mapped == 0 {
            return Err(err.unwrap_or(LogError::NoSpace));
        }
        let stop = end.min((b0 + mapped) * bs);
        let n = (stop - off) as usize;
        for (fb, d) in fresh {
            if fb < b0 + mapped {
                self.pages.insert((ino, fb), Page { data: d, dirty: false });
            }
        }
        let mut pos = off;
        while pos < stop {
            let fb = pos / bs;
            let inb = (pos % bs) as usize;
            let take = (self.bs - inb).min((stop - pos) as usize);
            let src = (pos - off) as usize;
            let p = self.pages.get_mut(&(ino, fb)).ok_or(LogError::Corrupt("write: page vanished"))?;
            p.data[inb..inb + take].copy_from_slice(&data[src..src + take]);
            p.dirty = true;
            pos += take as u64;
        }
        let s = self.isize.entry(ino).or_insert(isz);
        *s = (*s).max(stop);
        self.mtime_dirty.insert(ino);
        Ok(n)
    }

    // ---- size ---------------------------------------------------------------------------------

    /// Raise the size to `new`: zero the old tail and the written blocks up to `new`, write the
    /// zeros, then log the size.
    fn extend_to<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, new: u64) -> Result<()> {
        let isz = self.size(xl, ino)?;
        if new <= isz {
            return Ok(());
        }
        if new > MAX_FILE_SIZE {
            return Err(LogError::Invalid("size beyond the maximum file size"));
        }
        if !self.brk.no_tailzero {
            self.zero_cache(xl, ino, isz, new)?;
        }
        self.isize.insert(ino, new);
        self.mtime_dirty.insert(ino);
        self.writeback_range(xl, ino, 0, u64::MAX, u64::MAX, true)
    }

    /// One transaction: set di_size (down), stamp, optionally clear the preallocation flag.
    fn set_size_down<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, new: u64) -> Result<()> {
        let mut tp = xl.trans_alloc_blocks(RES, 0, Resv::Pool)?;
        let big = xl.sb.features_incompat & xfs_core::feature::INCOMPAT_BIGTIME != 0;
        let ts = xfs_core::inode::Timestamp { sec: self.now.0, nsec: self.now.1 }.encode(big).to_be_bytes();
        let ip = xl.inode_mut(&mut tp, ino)?;
        let fl = be16(ip, 90);
        let nfl = if new == 0 { fl & !DIFLAG_PREALLOC } else { fl };
        ip[56..64].copy_from_slice(&new.to_be_bytes());
        ip[90..92].copy_from_slice(&nfl.to_be_bytes());
        ip[40..48].copy_from_slice(&ts);
        ip[48..56].copy_from_slice(&ts);
        xl.log_inode(&mut tp, ino)?;
        xl.trans_commit(tp)
    }

    /// ftruncate(2) to `new` bytes.
    pub fn truncate<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, new: u64) -> Result<()> {
        if new > MAX_FILE_SIZE {
            return Err(LogError::Invalid("size beyond the maximum file size"));
        }
        let isz = self.size(xl, ino)?;
        if new > isz {
            return self.extend_to(xl, ino, new);
        }
        let bs = self.bsz();
        // what the user wrote must be on disk (and converted) before blocks are cut away
        if !self.dirty_blocks(ino).is_empty() {
            self.writeback(xl, ino)?;
        }
        let tail = new % bs != 0 && !self.brk.no_tailzero;
        let first_free = cdiv(new, bs);
        let do_tail = |this: &mut DataIo, xl: &mut XLog<D>| -> Result<()> {
            if tail {
                this.zero_cache(xl, ino, new, first_free * bs)?;
                let fb = new / bs;
                if this.pages.get(&(ino, fb)).is_some_and(|p| p.dirty) {
                    // written in place: the block is a written extent (a page of an unwritten one
                    // does not exist after writeback)
                    this.write_run(xl, ino, &[fb])?;
                }
            }
            Ok(())
        };
        do_tail(self, xl)?;
        self.set_size_down(xl, ino, new)?;
        self.isize.insert(ino, new);
        self.mtime_dirty.remove(&ino);
        self.drop_pages(ino, first_free, u64::MAX);
        // keep the tail page (clean, zeroed) for readers; drop dirty state only
        self.unmap_blocks(xl, ino, first_free, u64::MAX / 2)
    }

    /// Free the blocks of [off, off + len) in batches from the end; each batch is a chain of its own
    /// (the reserve pool). A crash between batches leaves blocks past the size, never visible.
    pub fn unmap_blocks<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, off: u64, len: u64) -> Result<()> {
        let end = off.saturating_add(len);
        loop {
            let (f0, _) = load_ro(xl, ino)?;
            let mut inr: Vec<Ext> = f0.exts.iter().filter(|e| e.end() > off && e.off < end).copied().collect();
            if inr.is_empty() {
                return Ok(());
            }
            let take = inr.len().min(UNMAP_BATCH);
            let from = inr.split_off(inr.len() - take);
            let lo = from[0].off.max(off);
            let hi = end.min(from[take - 1].end());
            let gone = take as u32;
            let res = fork_res(xl, ino, RES, 4)?.saturating_add(gone.saturating_mul(96));
            let mut tp = xl.trans_alloc_blocks(res, crate::resv::data_unmap(xl, ino, gone as u64)?, Resv::Pool)?;
            let mut d = Dfops::new();
            d.roll_bytes = RES.saturating_add(gone.saturating_mul(96));
            let mut fk = load(xl, &mut tp, ino)?;
            let mut a = Alloc::new(xl, &mut tp);
            lock_fork_ags(&mut a, ino, &fk, &[(lo, hi - lo)])?;
            let delta = unmap_range(&mut a, &mut d, ino, &mut fk, lo, hi - lo)?;
            store(&mut a, &mut d, ino, &mut fk, delta)?;
            a.finish(&mut d)?;
            drop(a);
            xl.trans_commit(tp)?;
        }
    }

    /// Free the blocks past EOF (speculative preallocation, a failed write's leftovers). Not for a
    /// file marked PREALLOC or APPEND (fallocate's blocks stay). Returns whether blocks were freed.
    pub fn trim_eof<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64) -> Result<bool> {
        let fl = be16(&xl.inode_view(ino)?, 90);
        if fl & (DIFLAG_PREALLOC | DIFLAG_APPEND) != 0 {
            return Ok(false);
        }
        let isz = self.size(xl, ino)?;
        let first = cdiv(isz, self.bsz());
        let (f0, _) = load_ro(xl, ino)?;
        if !f0.exts.iter().any(|e| e.end() > first) {
            return Ok(false);
        }
        self.unmap_blocks(xl, ino, first, u64::MAX / 2)?;
        Ok(true)
    }

    // ---- punch, zero, fallocate ---------------------------------------------------------------

    /// Zero the partial blocks at the ends of [off, end) and write them (in place) before the
    /// whole blocks are touched. Returns the whole-block range [b0, b1).
    fn zero_edges<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, off: u64, end: u64) -> Result<(u64, u64)> {
        let bs = self.bsz();
        let (b0, b1) = (cdiv(off, bs), end / bs);
        let (hb, tb) = (off / bs, end / bs);
        if b0 > b1 || off >= end {
            // inside one block (or empty)
            if off < end {
                self.zero_cache(xl, ino, off, end)?;
            }
        } else {
            if off % bs != 0 {
                self.zero_cache(xl, ino, off, b0 * bs)?;
            }
            if end % bs != 0 && tb >= b0 {
                self.zero_cache(xl, ino, tb * bs, end)?;
            }
        }
        // the edge pages go to disk now (converted when they sit in unwritten extents)
        let edges: Vec<u64> = [hb, tb].into_iter().filter(|&fb| self.pages.get(&(ino, fb)).is_some_and(|p| p.dirty)).collect();
        for fb in edges {
            self.writeback_range(xl, ino, fb, fb + 1, 0, false)?;
        }
        Ok((b0, b1.max(b0)))
    }

    /// fallocate(PUNCH_HOLE | KEEP_SIZE): the size does not change.
    pub fn punch<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, off: u64, len: u64) -> Result<()> {
        let end = off.checked_add(len).ok_or(LogError::Invalid("range overflow"))?;
        if len == 0 {
            return Ok(());
        }
        let isz = self.size(xl, ino)?;
        // beyond EOF there is no data to zero (blocks there are unmapped below)
        let zend = end.min(isz.max(off));
        let (b0, b1) = self.zero_edges(xl, ino, off, zend.max(off))?;
        let bs = self.bsz();
        let (b0, b1) = if end > zend { (cdiv(off, bs), cdiv(end, bs).max(b0)) } else { (b0, b1) };
        if b1 > b0 {
            self.drop_pages(ino, b0, b1);
            self.unmap_blocks(xl, ino, b0, b1 - b0)?;
        }
        self.mtime_dirty.insert(ino);
        Ok(())
    }

    /// Convert the written parts of [b0, b1) to unwritten (one transaction).
    fn unwrite<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, b0: u64, b1: u64) -> Result<()> {
        let (f0, _) = load_ro(xl, ino)?;
        let n = f0.exts.iter().filter(|e| !e.unw && e.off < b1 && e.end() > b0).count() as u64;
        if n == 0 {
            return Ok(());
        }
        let res = fork_res(xl, ino, RES, 4)?;
        let mut tp = xl.trans_alloc_blocks(res, crate::resv::data_convert(xl, ino, n)?, Resv::Normal)?;
        let mut d = Dfops::new();
        let mut fk = load(xl, &mut tp, ino)?;
        let mut a = Alloc::new(xl, &mut tp);
        lock_fork_ags(&mut a, ino, &fk, &[(b0, b1 - b0)])?;
        if convert_range(&mut a, ino, &mut fk, b0, b1 - b0, true)? {
            store(&mut a, &mut d, ino, &mut fk, 0)?;
            a.finish(&mut d)?;
            drop(a);
            xl.trans_commit(tp)
        } else {
            drop(a);
            xl.trans_cancel(tp)
        }
    }

    /// fallocate(2). Modes: 0, KEEP_SIZE, PUNCH_HOLE|KEEP_SIZE, ZERO_RANGE, ZERO_RANGE|KEEP_SIZE.
    /// COLLAPSE, INSERT, UNSHARE, PUNCH without KEEP_SIZE and unknown bits: Unsupported/Invalid
    /// before anything is changed. Allocation that runs out of space keeps the part mapped
    /// (`partial_blocks`) and answers NoSpace; the size is not raised then.
    pub fn fallocate<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, mode: u32, off: u64, len: u64) -> Result<()> {
        const KNOWN: u32 = FALLOC_KEEP_SIZE | FALLOC_PUNCH_HOLE | FALLOC_ZERO_RANGE;
        if mode & (FALLOC_COLLAPSE_RANGE | FALLOC_INSERT_RANGE | FALLOC_UNSHARE_RANGE) != 0 {
            return Err(LogError::Unsupported("fallocate collapse, insert, unshare"));
        }
        if mode & !KNOWN != 0 {
            return Err(LogError::Invalid("fallocate mode"));
        }
        if len == 0 {
            return Err(LogError::Invalid("fallocate length 0"));
        }
        let end = off.checked_add(len).filter(|&e| e <= MAX_FILE_SIZE).ok_or(LogError::Invalid("fallocate range"))?;
        let keep = mode & FALLOC_KEEP_SIZE != 0;
        self.partial_blocks = 0;
        if mode & FALLOC_PUNCH_HOLE != 0 {
            if !keep || mode & FALLOC_ZERO_RANGE != 0 {
                return Err(LogError::Invalid("punch needs KEEP_SIZE alone"));
            }
            return self.punch(xl, ino, off, len);
        }
        let bs = self.bsz();
        let zero = mode & FALLOC_ZERO_RANGE != 0;
        if zero {
            let isz = self.size(xl, ino)?;
            let zend = end.min(isz.max(off));
            let (b0, b1) = self.zero_edges(xl, ino, off, zend.max(off))?;
            let (b0, b1) = if end > zend { (cdiv(off, bs), cdiv(end, bs).max(b0)) } else { (b0, b1) };
            if b1 > b0 {
                self.drop_pages(ino, b0, b1);
                // holes become unwritten blocks, written blocks unwritten: reads give zeros
                let (m, e) = self.map_prefix(xl, ino, b0, b1 - b0, false);
                self.partial_blocks = m;
                if m < b1 - b0 {
                    return Err(e.unwrap_or(LogError::NoSpace));
                }
                self.unwrite(xl, ino, b0, b1)?;
            }
        } else {
            let (b0, b1) = (off / bs, cdiv(end, bs));
            let (m, e) = self.map_prefix(xl, ino, b0, b1 - b0, true);
            self.partial_blocks = m;
            if m < b1 - b0 {
                return Err(e.unwrap_or(LogError::NoSpace));
            }
        }
        if !keep {
            self.extend_to(xl, ino, end)?;
        }
        Ok(())
    }

    // ---- fsync --------------------------------------------------------------------------------

    /// fsync(2) / fdatasync(2): write back, force the log (the commit record of its checkpoint
    /// starts with a cache flush), flush the device (an overwrite in place logged nothing).
    /// `datasync` leaves a timestamp-only change alone.
    pub fn fsync<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, datasync: bool) -> Result<()> {
        self.writeback_range(xl, ino, 0, u64::MAX, u64::MAX, !datasync)?;
        xl.log_force()?;
        if !self.brk.no_flush {
            xl.dev.flush()?;
        }
        Ok(())
    }
}

/// Runs of consecutive numbers as (start, length).
fn runs(v: &[u64]) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    for &b in v {
        match out.last_mut() {
            Some(l) if l.0 + l.1 == b => l.1 += 1,
            _ => out.push((b, 1)),
        }
    }
    out
}
