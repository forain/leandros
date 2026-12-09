//! fscore::filemap: the generic page-cache I/O of every filesystem (fscommon.md sec. 4 "filemap").
//!
//! * read: cached hit path (`pin_run`, no fs lock) + sequential readahead window (up to
//!   [`RA_MAX`] pages = 1 MiB; the store decides the window); a miss fills a run through
//!   [`AddressSpaceOps::read_run`]. The same call serves `pread`, page faults ([`fault`]) and exec.
//! * write, per [`WritePolicy`]: `Through` (fs `write_through`, cached pages patched afterwards),
//!   `Back` (`write_begin` reservation, copy into cache pages, dirty; the writeback worker /
//!   throttle / fsync call `writepages`), `Memory` (the pages are the data: filled with zeros,
//!   dirty forever, never written back).
//! * truncate / invalidate: [`truncate`] drops every cached page past EOF (mappings keep their
//!   frame, detached) and zeroes the new tail; [`invalidate_range`] flushes then drops.
//! * writeback errors follow Linux errseq: a failed `writepages` records the error in the
//!   inode's [`Mapping`]; each open file keeps the sequence it sampled at open and sees the
//!   error once, on its next `fsync`/`msync`/`close` check. The failed pages are marked clean
//!   (data lost, as Linux) so memory pressure can never wedge on them.
//! * dirty throttle ([`balance_dirty`]): a writer above the dirty limit does bounded writeback
//!   itself (no waiting on another thread) and goes on when no progress is possible, so it can
//!   neither deadlock under memory pressure nor spin.
//!
//! The cache itself is behind [`PageStore`] (kernel: `kstore::KStore` over `mm::pagecache`;
//! host tests: [`crate::memstore::MemStore`]).
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use spin::Mutex;

use crate::errno::*;
use crate::traits::*;
use crate::types::*;

pub const PG: usize = 4096;
pub const PAGE: u64 = 4096;
/// Largest readahead / fill run in pages.
pub const RA_MAX: usize = 256;
/// Pages taken from the cache per writeback batch.
pub const WB_BATCH: usize = 64;
/// Inode part of a page-cache key (`fast::key_of`: 40 bits).
pub const INO_MASK: u64 = (1u64 << 40) - 1;

/// Result of [`PageStore::pin_run`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Run { Hit(usize), Miss, Busy }

/// A dirty cached page taken for writeback (pinned until `writeback_done`).
#[derive(Clone, Copy, Debug)]
pub struct WbPage { pub key: u64, pub pgoff: u64, pub phys: usize, pub seq: u16, pub mapped: bool }

/// The page cache as the filemap needs it. Frames are physical addresses (any unique `usize` for a
/// host store); frame `i` of an `alloc_run` run is `base + i * PG`.
pub trait PageStore: Sync {
    fn read_cache_enabled(&self) -> bool { true }
    fn file_size(&self, key: u64) -> Option<u64>;
    /// The filesystem's word on the size; creates the file entry.
    fn set_size(&self, key: u64, size: u64);
    fn pin_run(&self, key: u64, pg: u64, out: &mut [usize]) -> Run;
    fn unpin(&self, frames: &[usize]);
    fn page_ptr(&self, phys: usize) -> *mut u8;
    fn ra_window(&self, key: u64, pg: u64, req: usize, max: usize) -> usize;
    /// Make room for `n` pages; false: serve this read uncached (`over_cap_ok`: faults must cache).
    fn make_room(&self, n: usize, over_cap_ok: bool) -> bool;
    fn begin_fill(&self, key: u64, pg: u64, want: usize) -> Option<(u32, usize)>;
    /// Up to `n` contiguous frames: (base, pages); (0, 0) when none.
    fn alloc_run(&self, n: usize) -> (usize, usize);
    fn free_run(&self, base: usize, n: usize);
    fn end_fill(&self, key: u64, token: u32, pg: u64, frames: &[usize], valid: usize) -> usize;
    fn abort_fill(&self, key: u64, token: u32, pg: u64, n: usize);
    /// File truncated to `size`: pages wholly past it go (dirty or not), the new tail is zeroed,
    /// fills in flight are doomed, the known size is updated.
    fn truncate(&self, key: u64, size: u64);
    /// Zero the cached bytes of the old last page in `[from, upto)` (a write past EOF).
    fn extend(&self, key: u64, from: u64, upto: u64);
    /// Size grew/changed (no-op when the file is not tracked).
    fn note_size(&self, key: u64, size: u64);
    /// Copy `src` into the cached pages overlapping `[pos, pos+len)` and doom fills of them.
    fn update_cached(&self, key: u64, pos: u64, src: &[u8]);
    fn mark_dirty(&self, key: u64, pg: u64, phys: usize) -> bool;
    fn take_dirty(&self, lo: u64, hi: u64, mapped: bool, max: usize, out: &mut Vec<WbPage>);
    fn still_dirty(&self, key: u64, pg: u64, phys: usize) -> bool;
    /// Write-protect mapped pages before the data is copied (per file, no fs lock held).
    fn mkclean(&self, _batch: &[WbPage]) {}
    fn writeback_done(&self, d: &WbPage, ok: bool);
    fn dirty_pages(&self) -> usize;
    /// Writers above this many dirty pages are throttled.
    fn dirty_limit(&self) -> usize;
    fn drop_file(&self, key: u64);
    /// Sleep a little (a fill of the first page is in flight elsewhere).
    fn wait(&self);
    /// Copy kernel -> user-or-kernel `dst` / user-or-kernel `src` -> kernel `dst`; bytes NOT copied.
    fn copy_to(&self, dst: *mut u8, src: *const u8, len: usize) -> usize;
    fn copy_from(&self, dst: *mut u8, src: *const u8, len: usize) -> usize;
    /// Make `len` bytes at `ptr` visible to the page's other users (D-cache clean).
    fn flush(&self, _ptr: *mut u8, _len: usize) {}
    /// Bracket a fill's I/O (the kernel keeps the thread from being cancelled midway).
    fn critical(&self, _enter: bool) {}
}

// ── errseq ────────────────────────────────────────────────────────────────────────────────────

/// Writeback error sequence of one inode (Linux `errseq_t`, simplified: a counter bumped by
/// every recorded error plus the latest errno). An open file samples the counter when it is
/// opened and sees each later error once.
pub struct ErrSeq { seq: AtomicU32, err: AtomicI32 }
impl ErrSeq {
    pub const fn new() -> Self { ErrSeq { seq: AtomicU32::new(0), err: AtomicI32::new(0) } }
    pub fn set(&self, e: Errno) { self.err.store(e.0, Ordering::Relaxed); self.seq.fetch_add(1, Ordering::Release); }
    /// The sequence to remember in a new open file.
    pub fn sample(&self) -> u32 { self.seq.load(Ordering::Acquire) }
    /// An error recorded since `*since`: reported once, then `*since` catches up.
    pub fn check(&self, since: &mut u32) -> R<()> {
        let s = self.seq.load(Ordering::Acquire);
        if s == *since { return Ok(()); }
        *since = s;
        match self.err.load(Ordering::Relaxed) { 0 => Ok(()), e => Err(Errno(e)) }
    }
}

/// Per-inode filemap state.
pub struct Mapping { pub err: ErrSeq }

/// The inodes of one mount that have a [`Mapping`].
pub struct Mappings { m: Mutex<BTreeMap<u64, Arc<Mapping>>> }
impl Mappings {
    pub const fn new() -> Self { Mappings { m: Mutex::new(BTreeMap::new()) } }
    pub fn get(&self, ino: Ino) -> Arc<Mapping> {
        self.m.lock().entry(ino.0).or_insert_with(|| Arc::new(Mapping { err: ErrSeq::new() })).clone()
    }
    pub fn peek(&self, ino: Ino) -> Option<Arc<Mapping>> { self.m.lock().get(&ino.0).cloned() }
    pub fn forget(&self, ino: Ino) { self.m.lock().remove(&ino.0); }
}

// ── context ───────────────────────────────────────────────────────────────────────────────────

/// Everything the filemap needs about one mount.
#[derive(Clone, Copy)]
pub struct Fm<'a> {
    pub store: &'a dyn PageStore,
    pub aops: &'a dyn AddressSpaceOps,
    pub maps: &'a Mappings,
    pub sb: SbId,
    pub policy: WritePolicy,
}

impl<'a> Fm<'a> {
    pub fn key(&self, ino: Ino) -> Option<u64> { crate::fast::key_of(self.sb, ino.0) }
    fn key_range(&self) -> Option<(u64, u64)> {
        Some((crate::fast::key_of(self.sb, 0)?, crate::fast::key_of(self.sb, INO_MASK)?))
    }
}

#[inline]
fn neg(e: Errno) -> isize { -(e.0 as isize) }

enum FillErr { NoRoom, Retry, Io(Errno), Eof }
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode { Read, Zero }

// ── read ──────────────────────────────────────────────────────────────────────────────────────

/// Read from the filesystem straight into `dst`, no cache. Returns bytes or -errno.
fn read_uncached(fm: &Fm, ino: Ino, size: u64, pos: u64, dst: *mut u8, len: usize) -> isize {
    let len = len.min(size.saturating_sub(pos) as usize);
    let mut done = 0usize;
    let mut tmp: Vec<u8> = Vec::new();
    if tmp.try_reserve_exact(len.min(1 << 18).max(1)).is_err() { return neg(ENOMEM); }
    tmp.resize(len.min(1 << 18).max(1), 0);
    while done < len {
        let n = (len - done).min(tmp.len());
        let got = match fm.aops.read_run(ino, pos + done as u64, &mut tmp[..n]) {
            Ok(g) => g,
            Err(e) => return if done > 0 { done as isize } else { neg(e) },
        };
        if got == 0 { break; }
        let left = fm.store.copy_to(unsafe { dst.add(done) }, tmp.as_ptr(), got);
        if left != 0 { return if done + got > left { (done + got - left) as isize } else { neg(EFAULT) }; }
        done += got;
        if got < n { break; }
    }
    done as isize
}

/// Uncached read of any inode kind (non-regular files, no key): straight from the filesystem.
pub fn read_uncached_pub(fm: &Fm, ino: Ino, size: u64, pos: u64, dst: *mut u8, len: usize) -> isize {
    read_uncached(fm, ino, size, pos, dst, len)
}

/// Fill `req` pages (plus readahead for reads) from page `pg`. `Mode::Zero`: the pages are new
/// (a full overwrite, or `Memory`), nothing is read.
fn fill(fm: &Fm, ino: Ino, key: u64, size: u64, pg: u64, req: usize, mode: Mode, write: bool, fault: bool)
    -> Result<usize, FillErr>
{
    let st = fm.store;
    let want = if write { 1 } else { st.ra_window(key, pg, req.min(RA_MAX), RA_MAX) };
    if !st.make_room(want, fault) { return Err(FillErr::NoRoom); }
    let (token, n) = st.begin_fill(key, pg, want).ok_or(FillErr::Retry)?;
    let (base, got_pages) = st.alloc_run(n);
    if got_pages == 0 { st.abort_fill(key, token, pg, n); return Err(FillErr::NoRoom); }
    if got_pages < n { st.abort_fill(key, token, pg + got_pages as u64, n - got_pages); }
    let n = got_pages;
    st.critical(true);
    let ptr = st.page_ptr(base);
    // SAFETY: the run is `n` contiguous frames we own until published or freed.
    let buf = unsafe { core::slice::from_raw_parts_mut(ptr, n * PG) };
    let got = if mode == Mode::Zero { Ok(0) } else { fm.aops.read_run(ino, pg * PAGE, buf) };
    let got = match got {
        Ok(g) => g.min(n * PG),
        Err(e) => {
            st.abort_fill(key, token, pg, n);
            st.critical(false);
            st.free_run(base, n);
            return Err(FillErr::Io(e));
        }
    };
    buf[got..].fill(0);
    st.flush(ptr, n * PG);
    let frames: Vec<usize> = (0..n).map(|i| base + i * PG).collect();
    // Within the file's size every page exists: what the fs has not got (a hole, data still dirty
    // elsewhere) reads as zeros rather than ending the read short.
    let valid = if write { n * PG } else { got.max((size.saturating_sub(pg * PAGE) as usize).min(n * PG)) };
    st.end_fill(key, token, pg, &frames, valid);
    st.critical(false);
    if valid == 0 { return Err(FillErr::Eof); }
    Ok(n)
}

/// Read `len` bytes at `pos` of a regular file of `size` bytes into `dst` (user or kernel memory).
/// Returns bytes read or -errno. `fault`: a mapping's page fill (must be cached, may exceed the cap).
pub fn read_ex(fm: &Fm, ino: Ino, size: u64, pos: u64, dst: *mut u8, len: usize, fault: bool) -> isize {
    if len == 0 || pos >= size { return 0; }
    let st = fm.store;
    if !st.read_cache_enabled() { return read_uncached(fm, ino, size, pos, dst, len); }
    let Some(key) = fm.key(ino) else { return read_uncached(fm, ino, size, pos, dst, len); };
    // The cache entry's size is the filesystem's word (set under its lock by every size change).
    if st.file_size(key).is_none() { st.set_size(key, size); }
    let end = pos.saturating_add(len as u64).min(size);
    let mut cur = pos;
    let mut frames = [0usize; 16];
    let mut retries = 0u32;
    let tail = |cur: u64| (cur - pos) as isize;
    while cur < end {
        let pg = cur / PAGE;
        match st.pin_run(key, pg, &mut frames) {
            Run::Hit(n) => {
                retries = 0;
                let mut short = false;
                for (i, &phys) in frames[..n].iter().enumerate() {
                    let pstart = (pg + i as u64) * PAGE;
                    if pstart >= end { break; }
                    let lo = cur.max(pstart);
                    let hi = end.min(pstart + PAGE);
                    let src = unsafe { st.page_ptr(phys).add((lo - pstart) as usize) } as *const u8;
                    let left = st.copy_to(unsafe { dst.add((lo - pos) as usize) }, src, (hi - lo) as usize);
                    if left != 0 { cur = hi - left as u64; short = true; break; }
                    cur = hi;
                }
                st.unpin(&frames[..n]);
                if short { return if cur > pos { tail(cur) } else { neg(EFAULT) }; }
            }
            Run::Busy => st.wait(),
            Run::Miss => {
                let req = ((end - pg * PAGE + PAGE - 1) / PAGE) as usize;
                match fill(fm, ino, key, size, pg, req, Mode::Read, false, fault) {
                    Ok(_) => {}
                    Err(FillErr::Retry) => {
                        retries += 1;
                        if retries > 64 { return uncached_rest(fm, ino, size, pos, cur, end, dst); }
                        st.wait();
                    }
                    Err(FillErr::NoRoom) => return uncached_rest(fm, ino, size, pos, cur, end, dst),
                    Err(FillErr::Eof) => break,
                    Err(FillErr::Io(e)) => return if cur > pos { tail(cur) } else { neg(e) },
                }
            }
        }
    }
    tail(cur)
}

fn uncached_rest(fm: &Fm, ino: Ino, size: u64, pos: u64, cur: u64, end: u64, dst: *mut u8) -> isize {
    let r = read_uncached(fm, ino, size, cur, unsafe { dst.add((cur - pos) as usize) }, (end - cur) as usize);
    if r < 0 { if cur > pos { (cur - pos) as isize } else { r } } else { (cur - pos) as isize + r }
}

/// Plain cached read (`pread`, exec).
pub fn read(fm: &Fm, ino: Ino, size: u64, pos: u64, dst: *mut u8, len: usize) -> isize {
    read_ex(fm, ino, size, pos, dst, len, false)
}

/// Page fault fill: read page `pg` (at most `len` bytes) into `dst`.
pub fn fault(fm: &Fm, ino: Ino, size: u64, pg: u64, dst: *mut u8, len: usize) -> isize {
    read_ex(fm, ino, size, pg * PAGE, dst, len.min(PG), true)
}

// ── write ─────────────────────────────────────────────────────────────────────────────────────

const WT_CHUNK: usize = 1 << 20;

/// Write `len` bytes at `pos` of a file whose size was `old_size`; the caller (holding the inode
/// `io_lock` exclusive) stores the new size `max(old_size, pos + n)` and times. Returns bytes
/// written or -errno (a short count when a later page failed).
pub fn write(fm: &Fm, ino: Ino, cx: &Cx, old_size: u64, pos: u64, src: *const u8, len: usize) -> isize {
    if len == 0 { return 0; }
    let Some(key) = fm.key(ino) else { return neg(EIO) };
    match fm.policy {
        WritePolicy::Through => write_through(fm, ino, key, old_size, pos, src, len),
        WritePolicy::Back | WritePolicy::Memory => write_cached(fm, ino, key, cx, old_size, pos, src, len),
    }
}

fn write_through(fm: &Fm, ino: Ino, key: u64, old_size: u64, pos: u64, src: *const u8, len: usize) -> isize {
    let st = fm.store;
    if pos > old_size { st.extend(key, old_size, pos); }
    let mut done = 0usize;
    let mut bounce: Vec<u8> = Vec::new();
    if bounce.try_reserve_exact(len.min(WT_CHUNK)).is_err() { return neg(ENOMEM); }
    bounce.resize(len.min(WT_CHUNK), 0);
    while done < len {
        let n = (len - done).min(WT_CHUNK);
        let left = st.copy_from(bounce.as_mut_ptr(), unsafe { src.add(done) }, n);
        if left != 0 && n == left { return if done > 0 { done as isize } else { neg(EFAULT) }; }
        let n = n - left;
        let cur = pos + done as u64;
        let w = match fm.aops.write_through(ino, cur, &bounce[..n]) {
            Ok(w) => w.min(n),
            Err(e) => return if done > 0 { done as isize } else { neg(e) },
        };
        if w == 0 { break; }
        st.update_cached(key, cur, &bounce[..w]);
        st.note_size(key, old_size.max(cur + w as u64));
        done += w;
        if w < n || left != 0 { break; }
    }
    done as isize
}

fn write_cached(fm: &Fm, ino: Ino, key: u64, cx: &Cx, old_size: u64, pos: u64, src: *const u8, len: usize) -> isize {
    let st = fm.store;
    let mem = fm.policy == WritePolicy::Memory;
    if !mem { balance_dirty(fm); }
    if let Err(e) = fm.aops.write_begin(ino, pos, len as u64, cx) { return neg(e); }
    if st.file_size(key).is_none() { st.set_size(key, old_size); }
    if pos > old_size { st.extend(key, old_size, pos); }
    let end = pos + len as u64;
    let mut cur = pos;
    let mut size = old_size;
    while cur < end {
        let pg = cur / PAGE;
        let poff = (cur % PAGE) as usize;
        let n = (PG - poff).min((end - cur) as usize);
        // The cache must know the file is long enough before a page past the old end is filled.
        let upto = size.max(cur + n as u64);
        if upto > size { st.set_size(key, upto); size = upto; }
        let mode = if mem || (poff == 0 && n == PG) || pg * PAGE >= old_size { Mode::Zero } else { Mode::Read };
        let mut attempts = 0u32;
        let copied = loop {
            attempts += 1;
            if attempts > 64 { break Err(EAGAIN); }
            let mut one = [0usize; 1];
            match st.pin_run(key, pg, &mut one) {
                Run::Busy => { st.wait(); continue; }
                Run::Miss => {
                    match fill(fm, ino, key, size, pg, 1, mode, true, false) {
                        Ok(_) | Err(FillErr::Retry) | Err(FillErr::Eof) => { st.wait(); continue; }
                        Err(FillErr::NoRoom) => { balance_dirty(fm); st.wait(); if attempts > 8 { break Err(ENOMEM); } continue; }
                        Err(FillErr::Io(e)) => break Err(e),
                    }
                }
                Run::Hit(_) => {}
            }
            let frame = one[0];
            let left = st.copy_from(unsafe { st.page_ptr(frame).add(poff) }, unsafe { src.add((cur - pos) as usize) }, n);
            let ok = st.mark_dirty(key, pg, frame);
            st.unpin(&one);
            if left != 0 { break Ok(n - left); }
            if !ok { continue; } // the page left the cache under us: redo it
            break Ok(n);
        };
        match copied {
            Ok(c) if c == n => cur += n as u64,
            Ok(c) => { // faulting source: roll the cache's size back to what really landed
                cur += c as u64;
                st.truncate(key, old_size.max(cur));
                break;
            }
            Err(e) => {
                if cur == pos { if size > old_size { st.truncate(key, old_size); } return neg(e); }
                st.truncate(key, old_size.max(cur));
                break;
            }
        }
    }
    (cur - pos) as isize
}

/// `page_mkwrite` of a shared writable mapping: reserve space then mark the page dirty. EAGAIN: the
/// page left the cache, take the fault again.
pub fn page_mkwrite(fm: &Fm, ino: Ino, cx: &Cx, pg: u64, phys: usize) -> R<()> {
    let key = fm.key(ino).ok_or(EIO)?;
    fm.aops.write_begin(ino, pg * PAGE, PAGE, cx)?;
    if fm.store.mark_dirty(key, pg, phys) { Ok(()) } else { Err(EAGAIN) }
}

// ── truncate / invalidate ───────────────────────────────────────────────────────────────────

/// The file was truncated to `size`. Call after the filesystem changed its size (under the
/// exclusive `io_lock`): no cached page past EOF survives in any mapping of the inode.
pub fn truncate(fm: &Fm, ino: Ino, size: u64) {
    if let Some(key) = fm.key(ino) { fm.store.truncate(key, size); }
    fm.aops.invalidate(ino, size, u64::MAX - size);
}

/// Drop the cached pages of `[off, off+len)` (punch / collapse / insert / remote invalidate): dirty
/// data is written first, then the file's cache is dropped and refilled on demand.
pub fn invalidate_range(fm: &Fm, ino: Ino, off: u64, len: u64) {
    let Some(key) = fm.key(ino) else { return };
    if fm.policy == WritePolicy::Back { let _ = writeback(fm, key, key, usize::MAX, true); }
    if fm.policy != WritePolicy::Memory { fm.store.drop_file(key); }
    fm.aops.invalidate(ino, off, len);
}

// ── writeback ───────────────────────────────────────────────────────────────────────────────

/// Write back dirty pages of the files with keys in `lo..=hi` (at most about `max`; `mapped`: also
/// pages a shared mapping holds). Returns (pages written, pages failed). Never holds a cache lock
/// across a filesystem call.
pub fn writeback(fm: &Fm, lo: u64, hi: u64, max: usize, mapped: bool) -> (usize, usize) {
    if fm.policy != WritePolicy::Back { return (0, 0); }
    let st = fm.store;
    let (mut written, mut failed) = (0usize, 0usize);
    let mut batch: Vec<WbPage> = Vec::new();
    let mut progress_guard = 0u32;
    while written + failed < max {
        batch.clear();
        st.take_dirty(lo, hi, mapped, WB_BATCH.min(max), &mut batch);
        if batch.is_empty() { break; }
        batch.sort_unstable_by_key(|d| (d.key, d.pgoff));
        st.mkclean(&batch);
        let mut i = 0usize;
        let (w0, f0) = (written, failed);
        while i < batch.len() {
            let key = batch[i].key;
            let mut j = i;
            while j < batch.len() && batch[j].key == key { j += 1; }
            let ino = Ino(key & INO_MASK);
            let size = st.file_size(key).unwrap_or(0);
            let mut pages: Vec<DirtyPage> = Vec::new();
            let mut live: Vec<usize> = Vec::new();
            for (k, d) in batch[i..j].iter().enumerate() {
                let start = d.pgoff * PAGE;
                if start >= size || !st.still_dirty(d.key, d.pgoff, d.phys) { continue; }
                pages.push(DirtyPage { pgoff: d.pgoff, frame_va: st.page_ptr(d.phys) as usize,
                                       len: (size - start).min(PAGE) as u32 });
                live.push(i + k);
            }
            let res = if pages.is_empty() { Ok(()) } else { fm.aops.writepages(ino, &pages) };
            for (k, d) in batch[i..j].iter().enumerate() {
                let was_live = live.contains(&(i + k));
                match &res {
                    // Linux: a failed page is marked clean with the error recorded (EAGAIN: retry later).
                    Err(e) if was_live && *e == EAGAIN => { st.writeback_done(d, false); }
                    Err(e) if was_live => {
                        fm.maps.get(ino).err.set(*e);
                        st.writeback_done(d, true);
                        failed += 1;
                    }
                    _ => { st.writeback_done(d, true); if was_live { written += 1; } }
                }
            }
            i = j;
        }
        if written == w0 && failed == f0 { progress_guard += 1; if progress_guard > 2 { break; } }
    }
    (written, failed)
}

/// Writeback of every file of the mount (the background worker's unit of work).
pub fn writeback_sb(fm: &Fm, max: usize) -> (usize, usize) {
    match fm.key_range() { Some((lo, hi)) => writeback(fm, lo, hi, max, false), None => (0, 0) }
}

/// One step of the writeback worker; returns the pages it wrote (0: idle, sleep).
pub fn worker_step(fm: &Fm) -> usize {
    if fm.policy != WritePolicy::Back || fm.store.dirty_pages() == 0 { return 0; }
    let (w, f) = writeback_sb(fm, WB_BATCH * 4);
    w + f
}

/// The worker body a kernel thread runs per mount: `nap` sleeps, `stop` ends it.
pub fn worker_loop(fm: &Fm, nap: &dyn Fn(), stop: &dyn Fn() -> bool) {
    while !stop() { if worker_step(fm) == 0 { nap(); } }
}

/// Dirty throttle (`balance_dirty_pages`): above the limit the writer writes back itself, in
/// bounded rounds, and gives up the moment a round makes no progress.
pub fn balance_dirty(fm: &Fm) {
    if fm.policy != WritePolicy::Back { return; }
    let st = fm.store;
    for _ in 0..8 {
        if st.dirty_pages() <= st.dirty_limit() { return; }
        let (w, f) = writeback_sb(fm, WB_BATCH * 4);
        if w + f == 0 { return; }
    }
}

// ── fsync / msync ───────────────────────────────────────────────────────────────────────────

/// fsync(2) of an open file: its dirty pages (mapped ones too) are written, then the filesystem
/// commits (`FileOps::fsync`); any writeback error recorded since this open file's `*since`
/// sample is returned once. `fops`/`fh`: None for msync.
pub fn fsync(fm: &Fm, ino: Ino, fops: Option<(&dyn FileOps, Fh)>, since: &mut u32, datasync: bool) -> R<()> {
    let m = fm.maps.get(ino);
    if let Some(key) = fm.key(ino) { let _ = writeback(fm, key, key, usize::MAX, true); }
    let r = match fops { Some((f, fh)) => f.fsync(ino, fh, datasync), None => Ok(()) };
    let e = m.err.check(since);
    r?;
    e
}

/// msync(MS_SYNC) of a shared mapping of `ino`.
pub fn msync(fm: &Fm, ino: Ino, since: &mut u32) -> R<()> { fsync(fm, ino, None, since, false) }
