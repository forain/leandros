//! File data operations (lane xfsw5, design xfsrw-wiring 2.2, 2.3, 3.2, 3.3, 3.5): byte-granular
//! write, tail zeroing, extend, truncate (up and down), hole punch, zero range, fallocate, the
//! conversion of unwritten extents after the data is on disk, trim of blocks past EOF, fsync and
//! fdatasync. Host-tested over `LogDev`; nothing here knows the kernel.
//!
//! `DataIo` owns a small page cache (one page = one block) and the in-core size of every file it
//! touched. The kernel's own page cache replaces it in W8; the steps are public so W8 can call them
//! one at a time (`map_prefix`, `convert_size`, `clear_past_eof`, `unwrite`, `set_size_down`,
//! `unmap_blocks`): none of them looks at the page cache here, none does data I/O, and each is a
//! series of whole transactions, so W8 can hold the tx mutex for them and write data without it.
//!
//! Ordering (design 3.2). The rule is "data before the metadata that makes it visible":
//!   * new blocks: map as UNWRITTEN (own transaction), write the data, then ONE transaction converts
//!     the written ranges and raises di_size. Whatever the old content of the blocks, a reader only
//!     sees it through a written extent, which exists only after the data is on disk (the commit
//!     record of that transaction carries PREFLUSH). `DBrk::convfirst` swaps the two: must fail.
//!   * overwrite of written blocks: in place; only timestamps are logged.
//!   * di_size = min(in-core size, end of the data written); it never goes ahead of the data.
//!   * truncate down: zero the tail of the last block and write what stays of the file, THEN log the
//!     size, then free the blocks in batches from the end; dirty pages past the new size are dropped,
//!     never written. (Extension zeroes the tail again, so a tail left behind by a crash is never
//!     visible; the two together are what Linux does too.)
//!   * a write that starts past EOF, a truncate up, an fallocate that extends and a zero range zero
//!     the old tail in the cache and write it before the size is logged; whole written blocks between
//!     the old size and the new one (a truncate that crashed half way leaves them) are made unwritten
//!     before it. `DBrk::no_tailzero` skips every one of these.
//!   * punch and zero range: the partial blocks at both ends are zeroed in place and written before
//!     the whole blocks between them are unmapped. Cached pages go only after the mapping changed:
//!     an operation that fails must not bring older data back.
//!   * a page stays dirty until its block is converted: an error on the way is retried by the next
//!     writeback (or given up by `drop_dirty`), never forgotten.
//!   * no transaction changes more than `STEP_EXTS` extents, whatever the range.
//!   * fsync = write back, force the log, flush the device (a pure overwrite logs nothing, the flush
//!     alone makes its data durable; `DBrk::no_flush` skips it).
//!
//! Space (design 3.5): every transaction that can take blocks asks for its worst case in
//! `trans_alloc_blocks` before anything is dirty. Mapping uses `Resv::Normal`; conversion and
//! the size transactions use `Resv::Pool`, unmap `Resv::Free` (they must work on a full disk); blocks for the conversion are
//! set aside when data is accepted (`set_aside`), so writeback does not run out. `map_prefix` and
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
/// Cached pages one step of a page loop looks at (drop, zero): the lists are this long whatever the cache holds.
const PAGE_BATCH: usize = 1024;
/// A data write is not made in smaller pieces than this (the kernel's reserve serves requests up to 32 KiB).
const WRITE_MIN: usize = 32768;
/// Extents one transaction maps, converts or marks unwritten at most: a larger range takes several, so
/// that no file is fragmented enough to overrun the log reservation or the reserve pool.
pub const STEP_EXTS: usize = 32;
/// Blocks one transaction maps at most: it is promised no more than that, whatever the range.
const STEP_BLOCKS: u64 = 1 << 16;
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
    /// Accept data without setting blocks aside for its conversion.
    pub no_aside: bool,
    /// fsync does not flush the device.
    pub no_flush: bool,
    /// Truncate down logs the size before the zeroed tail is written. No read(2) ever shows the tail
    /// (every raise of the size zeroes it again, Linux's too), but a mapping of the last page does:
    /// Linux maps the block as it is on disk.
    pub size_first: bool,
    /// Write in place although another file maps the block.
    pub write_shared: bool,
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
    /// Per file: dirty blocks over unwritten extents (at most; a partial writeback does not lower it),
    /// and the blocks set aside for their conversion.
    aside: BTreeMap<u64, (u64, u64)>,
    /// Tests: force the log after every transaction and between the intents of a chain and their work,
    /// so that a crash can fall between the steps of one operation.
    pub force_steps: bool,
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
            aside: BTreeMap::new(),
            force_steps: false,
        }
    }

    fn bsz(&self) -> u64 {
        self.bs as u64
    }

    fn dfops(&self) -> Dfops {
        let mut d = Dfops::new();
        d.force_after_intents = self.force_steps;
        d
    }

    /// Commit `tp`; the end of a step.
    fn commit<D: LogDev>(&self, xl: &mut XLog<D>, tp: Txn) -> Result<()> {
        xl.trans_commit(tp)?;
        if self.force_steps {
            xl.log_force()?;
        }
        Ok(())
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

    /// Is a page of `ino` dirty? (No list of them.)
    pub fn has_dirty(&self, ino: u64) -> bool {
        self.pages.range((ino, 0)..=(ino, u64::MAX)).any(|(_, p)| p.dirty)
    }

    /// Forget every page of `ino` and its in-core size (after a failed writeback or an unmount).
    pub fn forget(&mut self, ino: u64) {
        self.drop_pages(ino, 0, u64::MAX);
        self.isize.remove(&ino);
        self.mtime_dirty.remove(&ino);
        self.aside.remove(&ino);
    }

    /// Accept `nblocks` more dirty blocks of `ino` over unwritten extents (write, page_mkwrite): blocks
    /// for their conversion are set aside, so that it cannot run out of space once the data is
    /// accepted. NoSpace (nothing changed) when the disk cannot promise that: write back, which turns
    /// the estimate into what is really used, and ask again. Given back by a writeback of the file.
    pub fn set_aside<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, nblocks: u64) -> Result<()> {
        if nblocks == 0 || self.brk.no_aside {
            return Ok(());
        }
        let n = self.aside.get(&ino).map_or(0, |a| a.0) + nblocks;
        let need = crate::resv::convert_aside(xl, ino, n)?;
        let others: u64 = self.aside.iter().filter(|(i, _)| **i != ino).map(|(_, a)| a.1).sum();
        let total = others + need + crate::resv::convert_step_min(xl)?;
        if !xl.avail_at_least(Resv::Pool, total)? {
            return Err(LogError::NoSpace);
        }
        self.aside.insert(ino, (n, need));
        xl.set_aside = total;
        Ok(())
    }

    /// No dirty block of `ino` is left.
    fn aside_done<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64) -> Result<()> {
        self.aside.remove(&ino);
        let sum: u64 = self.aside.values().map(|a| a.1).sum();
        xl.set_aside = if sum == 0 { 0 } else { sum + crate::resv::convert_step_min(xl)? };
        Ok(())
    }

    /// `nblocks` of the blocks accepted by `set_aside` are converted now (a caller with a page cache of its own, which
    /// writes a file back in parts). A block accepted twice counts twice: too much stays set aside, never too little.
    pub fn aside_converted<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, nblocks: u64) -> Result<()> {
        let Some(&(n, _)) = self.aside.get(&ino) else { return Ok(()) };
        if n <= nblocks {
            return self.aside_drop(xl, ino);
        }
        let need = crate::resv::convert_aside(xl, ino, n - nblocks)?;
        self.aside.insert(ino, (n - nblocks, need));
        let sum: u64 = self.aside.values().map(|a| a.1).sum();
        xl.set_aside = sum + crate::resv::convert_step_min(xl)?;
        Ok(())
    }

    /// Nothing accepted for `ino` waits for its conversion any more.
    pub fn aside_drop<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64) -> Result<()> {
        self.aside_done(xl, ino)
    }

    fn drop_pages(&mut self, ino: u64, from: u64, to: u64) {
        if from >= to {
            return;
        }
        // one at a time, no list of them: this runs after a size change is committed
        while let Some(k) = self.pages.range((ino, from)..(ino, to)).next().map(|(k, _)| *k) {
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
    /// extent; holes and unwritten extents read as zeros already. The callers pass a part of one
    /// block (a tail, an edge).
    fn zero_cache<D: LogDev>(&mut self, xl: &XLog<D>, ino: u64, from: u64, to: u64) -> Result<()> {
        if from >= to {
            return Ok(());
        }
        let (fk, _) = load_ro(xl, ino)?;
        let isz = self.size(xl, ino)?;
        let (b0, b1) = (from / self.bsz(), cdiv(to, self.bsz()));
        // `PAGE_BATCH` blocks at a time: the cached pages and written extents in the window
        let mut w0 = b0;
        while w0 < b1 {
            let w1 = w0.saturating_add(PAGE_BATCH as u64).min(b1);
            let mut fbs: BTreeSet<u64> = self.pages.range((ino, w0)..(ino, w1)).map(|(k, _)| k.1).collect();
            let i0 = fk.exts.partition_point(|e| e.end() <= w0);
            for e in fk.exts[i0..].iter().take_while(|e| e.off < w1) {
                if !e.unw {
                    for fb in e.off.max(w0)..e.end().min(w1) {
                        fbs.insert(fb);
                    }
                }
            }
            // allocate every page of the window before one is changed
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
            w0 = w1;
        }
        Ok(())
    }

    // ---- transactions: mapping ----------------------------------------------------------------

    /// One transaction: map the holes of [fb, fb + n) from the left as unwritten extents, at most
    /// `STEP_EXTS` new ones. Returns the blocks mapped (0 with a hole left: no space). `prealloc`
    /// sets DIFLAG_PREALLOC. NoSpace is only answered on a clean transaction.
    fn map_once<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, fb: u64, n: u64, prealloc: bool) -> Result<u64> {
        let (f0, _) = load_ro(xl, ino)?;
        let hs = f0.holes_limited(fb, n, STEP_EXTS);
        let holes: u64 = hs.iter().map(|&(_, l)| l as u64).sum();
        let n = hs.last().map_or(n, |&(s, l)| s + l as u64 - fb);
        let fl0 = be16(&xl.inode_view(ino)?, 90);
        let flag = prealloc && fl0 & DIFLAG_PREALLOC == 0;
        if holes == 0 && !flag {
            return Ok(0);
        }
        let res = fork_res(xl, ino, RES, 2 * STEP_EXTS)?;
        let blocks = if holes == 0 { 0 } else { crate::resv::data_map_exts(xl, ino, holes, STEP_EXTS as u64)? };
        let mut tp = xl.trans_alloc_blocks(res, blocks, Resv::Normal)?;
        let mut d = self.dfops();
        let mut fk = load(xl, &mut tp, ino)?;
        let mut a = Alloc::new(xl, &mut tp);
        lock_fork_ags(&mut a, ino, &fk, &[])?;
        let added = alloc_range_n(&mut a, &mut d, ino, &mut fk, fb, n, true, STEP_EXTS)?.0;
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
        } else if !flag {
            drop(a);
            xl.trans_cancel(tp)?;
            return Ok(0);
        }
        drop(a);
        self.commit(xl, tp)?;
        Ok(added as u64)
    }

    /// Map the holes of [fb, fb + n) as unwritten extents, retrying in halves when the space
    /// promise fails. Returns (blocks of the range from `fb` on that are mapped without a hole,
    /// error that stopped it). A prefix may be mapped when the error is NoSpace.
    pub fn map_prefix<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, fb: u64, n: u64, prealloc: bool) -> (u64, Option<LogError>) {
        let mut done = 0u64; // blocks of the range mapped without a hole, from its start
        let mut chunk = n.clamp(1, STEP_BLOCKS);
        let mut first = prealloc;
        while done < n {
            let take = chunk.min(n - done);
            let r = self.map_once(xl, ino, fb + done, take, first);
            let added = match r {
                Ok(a) => a,
                Err(LogError::NoSpace) if take > 1 => {
                    chunk = take / 2;
                    continue;
                }
                Err(e) => return (done, Some(e)),
            };
            first = false;
            let now = match load_ro(xl, ino) {
                Ok((fk, _)) => fk.next_hole(fb + done, (fb + done).saturating_add(take)).map_or(take, |h| h.0 - (fb + done)),
                Err(e) => return (done, Some(e)),
            };
            done += now;
            if added == 0 && now < take {
                return (done, Some(LogError::NoSpace));
            }
        }
        (done, None)
    }

    // ---- transactions: data, conversion, size -------------------------------------------------

    /// Write the cached pages `fbs` (ascending, all mapped) to the device, run by run within an
    /// extent. No flush, nothing logged; the pages stay dirty (`clean`). Bytes past the in-core size
    /// go out as zeros: a store through a mapping can leave anything there.
    fn write_pages<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, fbs: &[u64]) -> Result<()> {
        // the in-core mappings of a volume that is shut down are not the disk's
        if xl.is_shutdown() {
            return Err(LogError::Shutdown("data write after a shutdown"));
        }
        let isz = self.size(xl, ino)?;
        // a write in place must not reach a block that another file maps
        if crate::reflink::is_reflink(xl, ino)? && !self.brk.write_shared {
            for (s, n) in runs(fbs)? {
                crate::reflink::unshare(xl, ino, s, n)?;
            }
        }
        let (fk, _) = load_ro(xl, ino)?;
        let mut i = 0;
        let mut buf = Vec::new();
        while i < fbs.len() {
            let e = fk.lookup(fbs[i]).ok_or(LogError::Corrupt("writeback: block without a mapping"))?;
            let fsb = e.fsb + (fbs[i] - e.off);
            let mut j = i + 1;
            while j < fbs.len() && fbs[j] == fbs[j - 1] + 1 && fbs[j] < e.end() {
                j += 1;
            }
            // one write for the whole run when there is memory for it (up to 4 MiB in one piece), else in smaller pieces:
            // write-back is what frees memory, so it must get on when none is left
            buf.clear();
            while buf.try_reserve_exact((j - i) * self.bs).is_err() {
                // (a single block cannot be cut, however large it is)
                if j - i == 1 || (j - i) * self.bs <= WRITE_MIN {
                    return Err(LogError::NoMemory);
                }
                j = i + (j - i).div_ceil(2);
            }
            for fb in &fbs[i..j] {
                let p = self.pages.get(&(ino, *fb)).ok_or(LogError::Corrupt("writeback: page vanished"))?;
                let live = if self.brk.no_tailzero { self.bs } else { isz.saturating_sub(fb * self.bsz()).min(self.bsz()) as usize };
                buf.extend_from_slice(&p.data[..live]);
                buf.resize(buf.len() + self.bs - live, 0);
            }
            xl.dev.write(xl.sb.fsb_daddr(fsb), &buf, false, false)?;
            i = j;
        }
        xl.dev.mark();
        Ok(())
    }

    /// The data of the pages `fbs` is on the device and visible: they are clean.
    fn clean(&mut self, ino: u64, fbs: &[u64]) {
        for fb in fbs {
            if let Some(p) = self.pages.get_mut(&(ino, *fb)) {
                p.dirty = false;
            }
        }
    }

    /// Convert the pieces `rs` (each inside one unwritten extent) to written, then raise di_size to
    /// `want` when it is higher and stamp the times when `stamp_t`. `STEP_EXTS` pieces per
    /// transaction; the size goes with the last, when all the data below it is visible. Uses the
    /// reserve pool: the data is on disk already. Returns whether anything changed.
    pub fn convert_size<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, rs: &[(u64, u64)], want: u64, stamp_t: bool) -> Result<bool> {
        let mut any = false;
        let mut at = 0;
        let mut k = STEP_EXTS;
        loop {
            let left = rs.len() - at;
            let r = if left <= k { self.convert_step(xl, ino, &rs[at..], want, stamp_t) } else { self.convert_step(xl, ino, &rs[at..at + k], 0, false) };
            match r {
                Ok(c) if left <= k => return Ok(c || any),
                Ok(c) => {
                    any |= c;
                    at += k;
                }
                // the worst case of fewer pieces may still fit (see `set_aside`)
                Err(LogError::NoSpace) if k.min(left) > 1 => k = k.min(left) / 2,
                Err(e) => return Err(e),
            }
        }
    }

    fn convert_step<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, rs: &[(u64, u64)], want: u64, stamp_t: bool) -> Result<bool> {
        let res = fork_res(xl, ino, RES, 2 * rs.len())?;
        let blocks = if rs.is_empty() { 0 } else { crate::resv::data_convert(xl, ino, rs.len() as u64)? };
        let mut tp = xl.trans_alloc_blocks(res, blocks, Resv::Pool)?;
        let mut d = self.dfops();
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
        self.commit(xl, tp)?;
        Ok(true)
    }

    /// Write back the dirty pages of `ino` in [from_fb, to_fb): map what has no block, write the
    /// data, then convert and raise di_size to min(in-core size, `size_limit`). Needs no dirty
    /// page to raise the size.
    ///
    /// `PAGE_BATCH` pages at a time, so that no list here follows the number of dirty pages; the size and
    /// the times go with the last batch, when all the data below the size is visible. When a batch
    /// fails, the ones before it are on disk and clean, its own pages and the later ones stay dirty.
    fn writeback_range<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, from_fb: u64, to_fb: u64, size_limit: u64, stamp_t: bool) -> Result<()> {
        let mut dirty: Vec<u64> = Vec::new();
        let mut from = from_fb;
        loop {
            dirty.clear();
            let mut more = false;
            for (k, _) in self.pages.range((ino, from)..(ino, to_fb)).filter(|(_, p)| p.dirty) {
                if dirty.len() == PAGE_BATCH {
                    more = true;
                    break;
                }
                dirty.try_reserve(1).map_err(|_| LogError::NoMemory)?;
                dirty.push(k.1);
            }
            self.writeback_batch(xl, ino, &dirty, (!more).then_some(size_limit), stamp_t && !more)?;
            match dirty.last() {
                Some(&l) if more => from = l + 1,
                _ => return Ok(()),
            }
        }
    }

    /// One batch of `writeback_range`: the dirty pages `dirty` (ascending). `size_limit`: None when more
    /// batches follow, the size is then left alone.
    fn writeback_batch<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, dirty: &[u64], size_limit: Option<u64>, stamp_t: bool) -> Result<()> {
        let isz = self.size(xl, ino)?;
        let runs_all = runs(dirty)?;
        // blocks without a mapping (stores through a mapping): map them first
        for &r in &runs_all {
            let (fk, _) = load_ro(xl, ino)?;
            if fk.next_hole(r.0, r.0.saturating_add(r.1)).is_some() {
                let (m, e) = self.map_prefix(xl, ino, r.0, r.1, false);
                if m < r.1 {
                    return Err(e.unwrap_or(LogError::NoSpace));
                }
            }
        }
        let want = match size_limit {
            Some(l) => isz.min(l).max(load_ro(xl, ino)?.1),
            None => 0,
        };
        let rs = {
            // unwritten ranges among the dirty pages
            let (fk, _) = load_ro(xl, ino)?;
            let mut out: Vec<(u64, u64)> = Vec::new();
            for &r in &runs_all {
                let mut cur = r.0;
                while cur < r.0 + r.1 {
                    match fk.lookup(cur) {
                        Some(e) => {
                            let stop = e.end().min(r.0 + r.1);
                            if e.unw {
                                out.try_reserve(1).map_err(|_| LogError::NoMemory)?;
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
            self.write_pages(xl, ino, dirty)?;
        } else {
            self.write_pages(xl, ino, dirty)?;
            self.convert_size(xl, ino, &rs, want, sp)?;
        }
        self.clean(ino, dirty);
        if sp {
            self.mtime_dirty.remove(&ino);
        }
        Ok(())
    }

    /// Write back everything dirty of `ino`.
    pub fn writeback<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64) -> Result<()> {
        self.writeback_range(xl, ino, 0, u64::MAX, u64::MAX, true)?;
        self.aside_done(xl, ino)
    }

    /// Drop the dirty pages of `ino` after a failed writeback; the in-core size goes back to
    /// di_size.
    pub fn drop_dirty<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64) -> Result<()> {
        let mut from = 0;
        while let Some(k) = self.pages.range((ino, from)..(ino, u64::MAX)).find(|(_, p)| p.dirty).map(|(k, _)| *k) {
            self.pages.remove(&k);
            from = k.1 + 1;
        }
        let (_, sz) = load_ro(xl, ino)?;
        self.isize.insert(ino, sz);
        self.aside_done(xl, ino)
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
        if off > isz {
            self.zero_past_eof(xl, ino, isz, off)?;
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
        // private copies now, so that a full disk refuses the write and not the writeback
        if crate::reflink::is_reflink(xl, ino)? && !self.brk.write_shared {
            crate::reflink::unshare(xl, ino, b0, b1 - b0)?;
        }
        let (mapped, err) = self.map_prefix(xl, ino, b0, b1 - b0, false);
        if mapped == 0 {
            return Err(err.unwrap_or(LogError::NoSpace));
        }
        // blocks for the conversion, before anything is dirty
        let fk = load_ro(xl, ino)?.0;
        let unw = |io: &DataIo| (b0..b0 + mapped).filter(|&fb| fk.lookup(fb).is_some_and(|e| e.unw) && !io.pages.get(&(ino, fb)).is_some_and(|p| p.dirty)).count() as u64;
        let n = unw(self);
        if let Err(e) = self.set_aside(xl, ino, n) {
            if e != LogError::NoSpace || !self.has_dirty(ino) {
                return Err(e);
            }
            // (the pages read above stay right: a writeback changes no contents)
            self.writeback(xl, ino)?;
            self.set_aside(xl, ino, mapped)?;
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

    /// Before the size goes from `isz` to `to` or past it: the old tail is zeroed in the cache (dirty),
    /// whole written blocks between the two become unwritten.
    fn zero_past_eof<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, isz: u64, to: u64) -> Result<()> {
        if self.brk.no_tailzero {
            return Ok(());
        }
        let first = cdiv(isz, self.bsz());
        self.zero_cache(xl, ino, isz, to.min(first * self.bsz()))?;
        self.clear_past_eof(xl, ino, isz, to)?;
        self.drop_pages(ino, first, cdiv(to, self.bsz()));
        Ok(())
    }

    /// Make the written blocks wholly between the size `isz` and `to` unwritten (the remains of a
    /// truncate that crashed before it freed them): nothing reads them now, and they must read as
    /// zeros once the size covers them. No data I/O, whatever their number.
    pub fn clear_past_eof<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, isz: u64, to: u64) -> Result<()> {
        self.unwrite(xl, ino, cdiv(isz, self.bsz()), cdiv(to, self.bsz()))
    }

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
        self.zero_past_eof(xl, ino, isz, new)?;
        self.isize.insert(ino, new);
        self.mtime_dirty.insert(ino);
        let r = self.writeback(xl, ino);
        if r.is_err() {
            // a failed truncate or fallocate does not show a new size
            self.isize.insert(ino, isz);
        }
        r
    }

    /// One transaction: set di_size (down), stamp, optionally clear the preallocation flag.
    pub fn set_size_down<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, new: u64) -> Result<()> {
        let mut tp = xl.trans_alloc_blocks(RES, 0, Resv::Pool)?;
        let big = xl.sb.features_incompat & xfs_core::feature::INCOMPAT_BIGTIME != 0;
        let now = self.now;
        let ip = xl.inode_mut(&mut tp, ino)?;
        let fl = be16(ip, 90);
        let nfl = if new == 0 { fl & !DIFLAG_PREALLOC } else { fl };
        ip[56..64].copy_from_slice(&new.to_be_bytes());
        ip[90..92].copy_from_slice(&nfl.to_be_bytes());
        // the time format is the inode's own flag, not the volume's (an inode from before the feature was set is converted)
        crate::ns::set_times(ip, big, now, &[40, 48]);
        xl.log_inode(&mut tp, ino)?;
        self.commit(xl, tp)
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
        let first_free = cdiv(new, bs);
        if self.brk.size_first {
            self.set_size_down(xl, ino, new)?;
            xl.log_force()?;
        }
        if !self.brk.no_tailzero {
            self.zero_cache(xl, ino, new, first_free * bs)?;
        }
        // what stays of the file goes to disk before the size; what is cut away is never written
        if self.has_dirty(ino) {
            self.writeback_range(xl, ino, 0, first_free, new, true)?;
        }
        self.set_size_down(xl, ino, new)?;
        self.isize.insert(ino, new);
        self.mtime_dirty.remove(&ino);
        self.drop_pages(ino, first_free, u64::MAX);
        self.aside_done(xl, ino)?;
        // keep the tail page (clean, zeroed) for readers; drop dirty state only
        self.unmap_blocks(xl, ino, first_free, u64::MAX / 2)
    }

    /// Free the blocks of [off, off + len) in batches from the end; each batch is a chain of its own
    /// (`Resv::Free`: also on a disk with less free than the AG floors). A crash between batches leaves blocks past the size, never visible.
    pub fn unmap_blocks<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, off: u64, len: u64) -> Result<()> {
        if crate::reflink::is_reflink(xl, ino)? {
            return crate::reflink::release(xl, ino, off, len);
        }
        let end = off.saturating_add(len);
        loop {
            let (f0, _) = load_ro(xl, ino)?;
            // the extents in the range are a slice of the sorted list: the last batch of them, no copy
            let i0 = f0.exts.partition_point(|e| e.end() <= off);
            let j0 = i0 + f0.exts[i0..].partition_point(|e| e.off < end);
            if i0 == j0 {
                return Ok(());
            }
            let take = (j0 - i0).min(UNMAP_BATCH);
            let from = &f0.exts[j0 - take..j0];
            let lo = from[0].off.max(off);
            let hi = end.min(from[take - 1].end());
            let gone = take as u32;
            let res = fork_res(xl, ino, RES, 4)?.saturating_add(gone.saturating_mul(96));
            let mut tp = xl.trans_alloc_blocks(res, crate::resv::data_unmap(xl, ino, gone as u64)?, Resv::Free)?;
            let mut d = self.dfops();
            d.roll_bytes = RES.saturating_add(gone.saturating_mul(96));
            let mut fk = load(xl, &mut tp, ino)?;
            let mut a = Alloc::new(xl, &mut tp);
            lock_fork_ags(&mut a, ino, &fk, &[(lo, hi - lo)])?;
            let delta = unmap_range(&mut a, &mut d, ino, &mut fk, lo, hi - lo)?;
            store(&mut a, &mut d, ino, &mut fk, delta)?;
            a.finish(&mut d)?;
            drop(a);
            self.commit(xl, tp)?;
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
            self.unmap_blocks(xl, ino, b0, b1 - b0)?;
            self.drop_pages(ino, b0, b1);
        }
        self.mtime_dirty.insert(ino);
        Ok(())
    }

    /// Make the written parts of [b0, b1) unwritten, `STEP_EXTS` extents per transaction. Uses the
    /// reserve pool: no block is taken for data.
    ///
    /// Of a file with shared blocks they become holes: the blocks may be another file's data.
    pub fn unwrite<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, b0: u64, b1: u64) -> Result<()> {
        if crate::reflink::is_reflink(xl, ino)? {
            return crate::reflink::release(xl, ino, b0, b1.saturating_sub(b0));
        }
        loop {
            let (f0, _) = load_ro(xl, ino)?;
            let w: Vec<Ext> = f0.exts.iter().filter(|e| !e.unw && e.off < b1 && e.end() > b0).take(STEP_EXTS).copied().collect();
            let (Some(x), Some(y)) = (w.first(), w.last()) else { return Ok(()) };
            let (lo, hi) = (x.off.max(b0), y.end().min(b1));
            let res = fork_res(xl, ino, RES, 2 * STEP_EXTS)?;
            let mut tp = xl.trans_alloc_blocks(res, crate::resv::data_convert(xl, ino, w.len() as u64)?, Resv::Pool)?;
            let mut d = self.dfops();
            let mut fk = load(xl, &mut tp, ino)?;
            let mut a = Alloc::new(xl, &mut tp);
            lock_fork_ags(&mut a, ino, &fk, &[(lo, hi - lo)])?;
            convert_range(&mut a, ino, &mut fk, lo, hi - lo, true)?;
            store(&mut a, &mut d, ino, &mut fk, 0)?;
            a.finish(&mut d)?;
            drop(a);
            self.commit(xl, tp)?;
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
            // holes become unwritten blocks (those under a partial edge too, like Linux), written blocks
            // unwritten: reads give zeros
            let (m0, m1) = (off / bs, cdiv(end, bs));
            // (shared blocks go first, so that the range is mapped again below)
            let shared = b1 > b0 && crate::reflink::is_reflink(xl, ino)?;
            if shared {
                self.unmap_blocks(xl, ino, b0, b1 - b0)?;
                self.drop_pages(ino, b0, b1);
            }
            let (m, e) = self.map_prefix(xl, ino, m0, m1 - m0, false);
            self.partial_blocks = m;
            if m < m1 - m0 {
                return Err(e.unwrap_or(LogError::NoSpace));
            }
            if b1 > b0 && !shared {
                self.unwrite(xl, ino, b0, b1)?;
                self.drop_pages(ino, b0, b1);
            }
        } else {
            let (b0, b1) = (off / bs, cdiv(end, bs));
            let (m, e) = self.map_prefix(xl, ino, b0, b1 - b0, true);
            self.partial_blocks = m;
            if m < b1 - b0 {
                return Err(e.unwrap_or(LogError::NoSpace));
            }
        }
        self.mtime_dirty.insert(ino);
        if !keep {
            self.extend_to(xl, ino, end)?;
        }
        Ok(())
    }

    // ---- shared blocks ----------------------------------------------------------------------------

    /// FICLONERANGE: [doff, doff + len) of `dst` becomes the data at `soff` of `src`, on the same blocks (`len`
    /// 0: to the end of `src`). Offsets on block boundaries; the length too, unless it ends at the end of
    /// `src` and at or past the end of `dst`. An error leaves a part from the start done, each piece whole.
    pub fn clone_range<D: LogDev>(&mut self, xl: &mut XLog<D>, src: u64, soff: u64, dst: u64, doff: u64, len: u64) -> Result<()> {
        if xl.sb.features_ro_compat & xfs_core::feature::RO_COMPAT_REFLINK == 0 {
            return Err(LogError::Unsupported("clone on a volume without the reflink feature"));
        }
        for ino in [src, dst] {
            let ip = xl.inode_view(ino)?;
            if be16(&ip, 2) & 0o170000 != 0o100000 {
                return Err(LogError::Invalid("clone: not a regular file"));
            }
            if be16(&ip, 90) & 1 != 0 {
                return Err(LogError::Unsupported("clone of a realtime file"));
            }
        }
        let bs = self.bsz();
        let (ssz, dsz) = (self.size(xl, src)?, self.size(xl, dst)?);
        let len = if len == 0 { ssz.saturating_sub(soff) } else { len };
        let (Some(send), Some(dend)) = (soff.checked_add(len), doff.checked_add(len).filter(|&e| e <= MAX_FILE_SIZE)) else {
            return Err(LogError::Invalid("clone range"));
        };
        if soff % bs != 0 || doff % bs != 0 || send > ssz || (len % bs != 0 && (send != ssz || dend < dsz)) {
            return Err(LogError::Invalid("clone: range not on block boundaries or past the end"));
        }
        if len == 0 {
            return Ok(());
        }
        let (sfb, dfb, n) = (soff / bs, doff / bs, cdiv(len, bs));
        if src == dst && sfb < dfb + n && dfb < sfb + n {
            return Err(LogError::Invalid("clone: the ranges overlap"));
        }
        // what is shared is what is on the disk
        self.writeback(xl, src)?;
        self.writeback(xl, dst)?;
        self.extend_to(xl, dst, doff)?;
        let mut done = 0;
        while done < n {
            // never more than the source's piece: a refusal then costs no data of `dst` past it
            let take = (n - done).min(STEP_BLOCKS);
            self.unmap_blocks(xl, dst, dfb + done, take)?;
            self.drop_pages(dst, dfb + done, dfb + done + take);
            let mut k = 0;
            while k < take {
                k += crate::reflink::clone_step(xl, src, sfb + done + k, dst, dfb + done + k, take - k)?;
            }
            done += take;
        }
        self.convert_size(xl, dst, &[], dend, true)?;
        self.isize.insert(dst, dsz.max(dend));
        Ok(())
    }

    // ---- fsync --------------------------------------------------------------------------------

    /// fsync(2) / fdatasync(2): write back, force the log (the commit record of its checkpoint
    /// starts with a cache flush), flush the device (an overwrite in place logged nothing).
    /// `datasync` leaves a timestamp-only change alone.
    pub fn fsync<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, datasync: bool) -> Result<()> {
        self.writeback_range(xl, ino, 0, u64::MAX, u64::MAX, !datasync)?;
        self.aside_done(xl, ino)?;
        xl.log_force()?;
        if !self.brk.no_flush && xl.dev.flush().is_err() {
            // what the cache lost is unknown, and the pages are clean already: no later fsync may say ok
            return Err(xl.shutdown("fsync: the cache flush failed"));
        }
        Ok(())
    }
}

/// Runs of consecutive numbers as (start, length).
fn runs(v: &[u64]) -> Result<Vec<(u64, u64)>> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    for &b in v {
        match out.last_mut() {
            Some(l) if l.0 + l.1 == b => l.1 += 1,
            _ => {
                out.try_reserve(1).map_err(|_| LogError::NoMemory)?;
                out.push((b, 1))
            }
        }
    }
    Ok(out)
}
