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
use core::sync::atomic::{AtomicI32, AtomicU32, AtomicUsize, Ordering};
use spin::Mutex;

use crate::errno::*;
use crate::traits::*;
use crate::types::*;

static FM: spin::held::LockKey = spin::held::LockKey("file mappings of a mount");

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
impl WbPage { pub const EMPTY: WbPage = WbPage { key: 0, pgoff: 0, phys: 0, seq: 0, mapped: false }; }

/// Where a [`writeback_pass`] continues: see [`PageStore::take_dirty_from`].
#[derive(Clone, Copy, Debug)]
pub struct WbScan {
    /// The next page to look at, and the page of that same file at which the pass stops in it.
    pub key: u64, pub pgoff: u64, pub end: u64,
    /// The last file of the pass.
    pub hi: u64,
    /// Also pages a shared mapping holds.
    pub mapped: bool,
    /// The pass's [`PageStore::wb_epoch`].
    pub epoch: u64,
}

/// The page cache as the filemap needs it. Frames are physical addresses (any unique `usize` for a
/// host store); frame `i` of an `alloc_run` run is `base + i * PG`.
pub trait PageStore: Sync {
    fn read_cache_enabled(&self) -> bool { true }
    fn file_size(&self, key: u64) -> Option<u64>;
    /// The filesystem's word on the size; creates the file entry.
    fn set_size(&self, key: u64, size: u64);
    fn pin_run(&self, key: u64, pg: u64, out: &mut [usize]) -> Run;
    /// True when a pin is cheap (one atomic per frame, no tree update), so a read may pin a long run
    /// and copy once instead of bouncing through `read_copy`.
    fn pins_cheap(&self) -> bool { false }
    fn unpin(&self, frames: &[usize]);
    /// Copy cached bytes into a kernel buffer under the store's lock, no pins (None: not supported).
    fn read_copy(&self, _key: u64, _pos: u64, _out: &mut [u8]) -> Option<usize> { None }
    fn page_ptr(&self, phys: usize) -> *mut u8;
    /// The frame at the address `va` that [`page_ptr`](Self::page_ptr) gave: all frames are mapped in one piece.
    fn phys_of(&self, va: usize) -> usize { va.wrapping_sub(self.page_ptr(0) as usize) }
    fn ra_window(&self, key: u64, pg: u64, req: usize, max: usize) -> usize;
    /// Readahead for the read path (the fault path uses [`Store::ra_window`]).
    fn ra_window_read(&self, key: u64, pg: u64, req: usize, max: usize) -> usize { self.ra_window(key, pg, req, max) }
    /// Make room for `n` pages; false: serve this read uncached (`over_cap_ok`: faults must cache).
    fn make_room(&self, n: usize, over_cap_ok: bool) -> bool;
    fn begin_fill(&self, key: u64, pg: u64, want: usize) -> Option<(u32, usize)>;
    /// Up to `n` contiguous frames: (base, pages); (0, 0) when none.
    fn alloc_run(&self, n: usize) -> (usize, usize);
    fn free_run(&self, base: usize, n: usize);
    /// Whether frames of zeros are better taken and zeroed one at a time than as one run.
    fn zero_singly(&self) -> bool { true }
    /// Zeroed frames for `out`, each on its own, zeroed as it is taken: how many (they are the first of `out`).
    fn alloc_zeroed(&self, out: &mut [usize]) -> usize {
        for i in 0..out.len() {
            let (p, got) = self.alloc_run(1);
            if got == 0 { return i; }
            // SAFETY: a frame of ours until it is published or freed.
            unsafe { core::ptr::write_bytes(self.page_ptr(p), 0, PG); }
            out[i] = p;
        }
        out.len()
    }
    fn end_fill(&self, key: u64, token: u32, pg: u64, frames: &[usize], valid: usize) -> usize;
    fn abort_fill(&self, key: u64, token: u32, pg: u64, n: usize);
    /// File truncated to `size`: pages wholly past it go (dirty or not), the new tail is zeroed,
    /// fills in flight are doomed, the known size is updated.
    fn truncate(&self, key: u64, size: u64);
    /// Zero the cached bytes of the old last page in `[from, upto)` (a write past EOF).
    fn extend(&self, key: u64, from: u64, upto: u64);
    /// Size grew/changed (no-op when the file is not tracked).
    fn note_size(&self, key: u64, size: u64);
    /// Counter that every shrink of `key` ([`truncate`](Self::truncate), [`drop_file`](Self::drop_file)) moves.
    fn shrink_seq(&self, key: u64) -> u32;
    /// Track `key` with `size`, or raise its known size to it, unless the file shrank since `seq` was sampled (false).
    fn set_size_if(&self, key: u64, size: u64, seq: u32) -> bool;
    /// [`set_size_if`](Self::set_size_if) that leaves an untracked file alone (true).
    fn note_grown_if(&self, key: u64, size: u64, seq: u32) -> bool;
    /// Copy `src` into the cached pages overlapping `[pos, pos+len)` and doom fills of them.
    fn update_cached(&self, key: u64, pos: u64, src: &[u8]);
    fn mark_dirty(&self, key: u64, pg: u64, phys: usize) -> bool;
    /// Copy kernel bytes into a cached page and dirty it under the store's lock, no pin (None: unsupported).
    fn write_copy(&self, _key: u64, _pg: u64, _poff: usize, _src: &[u8]) -> Option<bool> { None }
    /// Dirty the cached page if fill `token` published it. False: it is another page meanwhile, or none (None: unsupported, the
    /// caller copies its bytes once more into the page it pins).
    fn dirty_filled(&self, _key: u64, _pg: u64, _token: u32) -> Option<bool> { None }
    fn take_dirty(&self, lo: u64, hi: u64, mapped: bool, max: usize, out: &mut Vec<WbPage>);
    /// [`take_dirty`](Self::take_dirty) into a fixed buffer; returns the pages taken. 0 must mean "no dirty page
    /// there", never "no memory" (write-back would take it for done), so a real store allocates nothing here.
    fn take_dirty_into(&self, lo: u64, hi: u64, mapped: bool, out: &mut [WbPage]) -> usize {
        let mut v: Vec<WbPage> = Vec::new();
        self.take_dirty(lo, hi, mapped, out.len(), &mut v);
        out[..v.len()].copy_from_slice(&v);
        v.len()
    }
    /// Is a file with a key in `[lo, hi]` mapped shared and writable by any process? (going read-only is EBUSY then)
    fn mapped_writable(&self, _lo: u64, _hi: u64) -> bool { false }
    /// Wait for the write faults under way: one that asked its file system for the permission before this call has dirtied its page
    /// when it returns. No lock held.
    fn settle_faults(&self) {}
    /// A write-back pass begins: a number above every earlier one. Files that become dirty from now on are not the
    /// pass's: [`take_dirty_from`](Self::take_dirty_from) leaves them out.
    fn wb_epoch(&self) -> u64;
    /// Pin dirty pages in (key, page) order from the scan's position on, only of files that were dirty before its
    /// epoch began. `Some(0)` means there are none left; None: the store cannot tell (an old kernel under a module).
    fn take_dirty_from(&self, s: &WbScan, out: &mut [WbPage]) -> Option<usize>;
    fn still_dirty(&self, key: u64, pg: u64, phys: usize) -> bool;
    /// Write-protect mapped pages before the data is copied (per file, no fs lock held).
    fn mkclean(&self, _batch: &[WbPage]) {}
    fn writeback_done(&self, d: &WbPage, ok: bool);
    fn dirty_pages(&self) -> usize;
    /// Dirty pages of the files with keys in `lo..=hi` (one mount).
    fn dirty_in(&self, lo: u64, hi: u64) -> usize;
    /// Drop the cached pages of `[first, last]` (page numbers) of `key`, dirty or not, keeping the file
    /// entry (size, readahead state, users). Mappings keep their frames, detached.
    fn invalidate_range(&self, key: u64, first: u64, last: u64);
    /// [`invalidate_range`](Self::invalidate_range) that leaves dirty pages in place.
    fn invalidate_clean_range(&self, key: u64, first: u64, last: u64) {
        if self.dirty_in(key, key) == 0 { self.invalidate_range(key, first, last); }
    }
    /// Writers above this many dirty pages are throttled.
    fn dirty_limit(&self) -> usize;
    fn drop_file(&self, key: u64);
    /// Sleep a little (a fill of the first page is in flight elsewhere).
    /// Let others run for a moment (sleeps where the context allows it). Never call it with a lock held, a `spin::RwLock`
    /// included: those are not counted as a context that must not sleep.
    fn wait(&self);
    /// Let interrupts and other tasks in, in a long loop that does not wait for anything.
    fn breathe(&self) {}
    /// A fill was refused for lack of memory and the caller has already throttled and written back:
    /// let the OOM policy act. True: retry; false: give up with ENOMEM (this task is being killed,
    /// or nothing can be killed).
    fn oom_stall(&self) -> bool { false }
    /// Changes when who waits for memory has reason to go on: changed pages were written, of any mount, or a process was ended.
    fn oom_hope(&self) -> usize { 0 }
    /// The process of this task is ending (a stalled writer must stop writing back and exit, a reader stop waiting for a page).
    fn fatal(&self) -> bool { false }
    /// Monotonic nanoseconds (bounds the OOM stall); 0 = no clock, the stall then gives up at once.
    fn now_ns(&self) -> u64 { 0 }
    /// Copy kernel -> user-or-kernel `dst` / user-or-kernel `src` -> kernel `dst`; bytes NOT copied.
    fn copy_to(&self, dst: *mut u8, src: *const u8, len: usize) -> usize;
    fn copy_from(&self, dst: *mut u8, src: *const u8, len: usize) -> usize;
    /// [`copy_from`](Self::copy_from) that never brings a page in (the caller holds a spin lock): it ends short instead and
    /// may report some bytes more as not copied than there are.
    fn copy_from_nofault(&self, dst: *mut u8, src: *const u8, len: usize) -> usize { self.copy_from(dst, src, len) }
    /// Make `len` bytes at `ptr` visible to the page's other users (D-cache clean).
    fn flush(&self, _ptr: *mut u8, _len: usize) {}
    /// Bracket a fill's I/O (the kernel keeps the thread from being cancelled midway).
    fn critical(&self, _enter: bool) {}
    /// Dirty the `n` cached pages from `pg` on, whatever their frames (they were just filled). Returns how many, up to the
    /// first that is not cached. (New ones go to the end of the trait: modules are built against its order.)
    fn dirty_run(&self, key: u64, pg: u64, n: usize, token: u32) -> usize {
        (0..n).take_while(|&i| self.dirty_filled(key, pg + i as u64, token) == Some(true)).count()
    }
    /// [`copy_to`](Self::copy_to) that never brings a page in, for a caller that holds pins: a thread that sleeps in the fault
    /// can be removed there with its process, and the pins stay for good. It ends short instead (a store that cannot do this
    /// copies nothing) and may report some bytes more as not copied than there are.
    fn copy_to_nofault(&self, _dst: *mut u8, _src: *const u8, len: usize) -> usize { len }
    /// A write to a cached page copies straight into it, pinned, with [`copy_from_nofault`](Self::copy_from_nofault). False:
    /// it goes through a buffer, for a store with [`write_copy`](Self::write_copy) or one whose copy may sleep.
    fn write_pinned(&self) -> bool { true }
    /// [`end_fill`](Self::end_fill) of pages with a writer's bytes, which become dirty as they are published. Returns how many
    /// from the first on are cached and dirty. This version has a moment between the two in which a clean page can be dropped
    /// (a module on an old kernel): the caller writes again what is missing.
    fn end_fill_dirty(&self, key: u64, token: u32, pg: u64, frames: &[usize], valid: usize) -> usize {
        self.end_fill(key, token, pg, frames, valid);
        self.dirty_run(key, pg, frames.len(), token)
    }
    /// Copy the writer's `len` bytes straight into a cached page under the store's lock, with
    /// [`copy_from_nofault`](Self::copy_from_nofault), and dirty it. Returns the bytes copied: fewer than `len` when a page of the
    /// source is absent. `Some(None)`: the page is not cached. None: the store does not do this.
    fn write_from(&self, _key: u64, _pg: u64, _poff: usize, _src: *const u8, _len: usize) -> Option<Option<usize>> { None }
}

// ── errseq ────────────────────────────────────────────────────────────────────────────────────

/// Writeback error sequence of one inode (Linux `errseq_t`, simplified: a counter bumped by
/// every recorded error plus the latest errno). An open file samples the counter when it is
/// opened and sees each later error once.
pub struct ErrSeq { v: AtomicU32, err: AtomicI32, errored: core::sync::atomic::AtomicBool }
impl ErrSeq {
    // v = (count << 1) | SEEN. count 0: no error ever. A new error bumps the count only when the previous one
    // was seen (Linux errseq_set); an unseen error stays reportable to a later opener (sample returns 0).
    pub const fn new() -> Self { ErrSeq { v: AtomicU32::new(0), err: AtomicI32::new(0), errored: core::sync::atomic::AtomicBool::new(false) } }
    /// A sequence that starts SEEN at count `base` (> 0): an open file's sample of an earlier, dropped sequence
    /// of the same inode can never equal any value this one passes through (see `Mappings::get`).
    pub const fn with_base(base: u32) -> Self { ErrSeq { v: AtomicU32::new((base << 1) | 1), err: AtomicI32::new(0), errored: core::sync::atomic::AtomicBool::new(false) } }
    /// The count (including the base) of this sequence.
    pub fn count(&self) -> u32 { self.v.load(Ordering::Acquire) >> 1 }
    pub fn set(&self, e: Errno) {
        self.err.store(e.0, Ordering::Relaxed);
        self.errored.store(true, Ordering::Release);
        let mut old = self.v.load(Ordering::Acquire);
        loop {
            let new = if old >> 1 == 0 { 2 } else if old & 1 != 0 { ((old >> 1) + 1) << 1 } else { old };
            if new == old { return; }
            match self.v.compare_exchange(old, new, Ordering::AcqRel, Ordering::Acquire) { Ok(_) => return, Err(c) => old = c }
        }
    }
    /// 0 = no error was ever recorded, else the sequence word.
    pub fn raw(&self) -> u32 { if self.errored.load(Ordering::Acquire) { self.v.load(Ordering::Acquire) } else { 0 } }
    /// An error was recorded and nobody has seen it yet.
    pub fn pending(&self) -> bool { let v = self.v.load(Ordering::Acquire); v & 1 == 0 && v >> 1 != 0 }
    /// The sequence to remember in a new open file (0 when an error nobody has seen is pending).
    pub fn sample(&self) -> u32 {
        let v = self.v.load(Ordering::Acquire);
        if v & 1 == 0 && v >> 1 != 0 { 0 } else { v }
    }
    /// An error recorded since `*since`: reported once, then `*since` catches up (and the error is SEEN).
    pub fn check(&self, since: &mut u32) -> R<()> {
        let mut cur = self.v.load(Ordering::Acquire);
        if cur == *since { return Ok(()); }
        while cur & 1 == 0 && cur >> 1 != 0 {
            match self.v.compare_exchange(cur, cur | 1, Ordering::AcqRel, Ordering::Acquire) { Ok(_) => { cur |= 1; break; } Err(c) => cur = c }
        }
        *since = cur;
        match self.err.load(Ordering::Relaxed) { 0 => Ok(()), e => Err(Errno(e)) }
    }
}

/// [`late_error`](crate::FileOps::late_error) for one open file, whose sample `of` hands to its argument under the lock of the
/// table that has it (or does not, when the file is gone). The file system is asked without that lock. Of several at once one
/// moves the sample and has the error, the others look again from there.
pub fn late_once(fs: &dyn crate::Fs, ino: Ino, of: impl Fn(&mut dyn FnMut(&mut u32))) -> R<()> {
    loop {
        let mut seen = None;
        of(&mut |s| seen = Some(*s));
        let Some(old) = seen else { return Ok(()) };
        let mut new = old;
        let r = fs.late_error(ino, &mut new);
        if new == old { return r; }
        let mut mine = true;
        of(&mut |s| if *s == old { *s = new } else { mine = false });
        if mine { return r; }
    }
}

/// Per-inode filemap state.
pub struct Mapping { pub err: ErrSeq }

/// At most this many mappings per mount hold an unreported error (enforced by the sweeper, never by `get`).
pub const MAP_CAP: usize = 4096;

/// Live mappings of all mounts but those of FUSE (`/proc/f2fsstat` `filemaps`): what a drop forgets shows up here.
static LIVE: AtomicUsize = AtomicUsize::new(0);
pub fn live_mappings() -> usize { LIVE.load(Ordering::Relaxed) }

/// The inodes of one mount that have a [`Mapping`].
pub struct Mappings {
    m: Mutex<BTreeMap<u64, Arc<Mapping>>>,
    /// Per-superblock writeback error sequence (Linux `s_wb_err`): every error recorded on any inode of the mount
    /// is recorded here too; `syncfs(2)` reports it once per open file.
    pub sb: ErrSeq,
    /// Next base of a new mapping's sequence: above every count any dropped mapping reached, so an open file's
    /// sample of an old mapping never equals a value of its successor.
    gen: AtomicU32,
    /// Where the live mappings are counted.
    live: Option<&'static AtomicUsize>,
}
impl Mappings {
    /// Not in [`live_mappings`]. For code that may be in a module: that has a copy of fscore, which may not have a counter of its own.
    pub const fn new() -> Self { Self::with(None) }
    /// Counted in [`live_mappings`]; for the kernel's own code.
    pub const fn counted() -> Self { Self::with(Some(&LIVE)) }
    const fn with(live: Option<&'static AtomicUsize>) -> Self { Mappings { m: Mutex::new(BTreeMap::new()), sb: ErrSeq::new(), gen: AtomicU32::new(1), live } }
    pub fn get(&self, ino: Ino) -> Arc<Mapping> {
        let mut g = self.m.lock_keyed(&FM);
        let base = self.gen.load(Ordering::Acquire);
        g.entry(ino.0).or_insert_with(|| {
            if let Some(n) = self.live { n.fetch_add(1, Ordering::Relaxed); }
            Arc::new(Mapping { err: ErrSeq::with_base(base) })
        }).clone()
    }
    pub fn peek(&self, ino: Ino) -> Option<Arc<Mapping>> { self.m.lock_keyed(&FM).get(&ino.0).cloned() }
    /// Forget every mapping (the mount is gone).
    pub fn clear(&self) {
        let old = core::mem::take(&mut *self.m.lock_keyed(&FM));
        for m in old.values() { self.dropped(m); }
    }
    fn dropped(&self, m: &Mapping) {
        if let Some(n) = self.live { n.fetch_sub(1, Ordering::Relaxed); }
        self.gen.fetch_max((m.err.count().wrapping_add(1)) & 0x7fff_ffff, Ordering::AcqRel);
    }
    pub fn forget(&self, ino: Ino) {
        if let Some(m) = self.m.lock_keyed(&FM).remove(&ino.0) { self.dropped(&m); }
    }
    /// Forget `ino`'s mapping if `pred` holds, atomically: nobody else holds the mapping (an in-flight writeback or
    /// fsync keeps its `Arc`, so an error it is about to record is never lost), and `pred` is evaluated under the map lock.
    pub fn forget_if(&self, ino: Ino, pred: impl FnOnce(&Mapping) -> bool) -> bool {
        let mut g = self.m.lock_keyed(&FM);
        let ok = match g.get(&ino.0) { Some(m) => Arc::strong_count(m) == 1 && pred(m), None => false };
        if ok { if let Some(m) = g.remove(&ino.0) { self.dropped(&m); } }
        ok
    }
    pub fn len(&self) -> usize { self.m.lock_keyed(&FM).len() }
    /// The inodes that have a mapping, ascending.
    /// Empty without memory for the list (the periodic sweep, its only user, then waits for the next round).
    pub fn inos(&self) -> alloc::vec::Vec<u64> {
        let g = self.m.lock_keyed(&FM);
        let mut v = alloc::vec::Vec::new();
        if v.try_reserve_exact(g.len()).is_ok() { v.extend(g.keys().copied()); }
        v
    }
}

impl Drop for Mappings {
    fn drop(&mut self) { self.clear(); }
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
    pub fn key_range(&self) -> Option<(u64, u64)> {
        Some((crate::fast::key_of(self.sb, 0)?, crate::fast::key_of(self.sb, INO_MASK)?))
    }
}

#[inline]
fn neg(e: Errno) -> isize { -(e.0 as isize) }

/// How long a write waits for memory: until [`EACH_NS`](OomClock::EACH_NS) are over since the start or the last change of
/// [`PageStore::oom_hope`], or [`MOST_NS`](OomClock::MOST_NS) in all.
pub struct OomClock { end: u64, most: u64, hope: usize }
impl OomClock {
    pub const EACH_NS: u64 = 5_000_000_000;
    /// The longest write-back before a process is ended (30 s, `sched::oom::wb::MOST_NS`), a victim after it, and time for its end.
    pub const MOST_NS: u64 = 30_000_000_000 + 2 * Self::EACH_NS;
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self { OomClock { end: 0, most: 0, hope: 0 } }
    /// Is the time over? The first call starts it.
    pub fn over(&mut self, now: u64, hope: usize) -> bool {
        if self.end == 0 { self.most = now + Self::MOST_NS; }
        if self.end == 0 || hope != self.hope { self.end = now + Self::EACH_NS; self.hope = hope; }
        now > self.end || now > self.most
    }
}

enum FillErr { NoRoom, Retry, Resize, Io(Errno), Eof }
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
    let want = if write { 1 }
        else if fault || fm.aops.ra_fault_sizing() { st.ra_window(key, pg, req.min(RA_MAX), RA_MAX) }
        else { st.ra_window_read(key, pg, req.min(RA_MAX), RA_MAX) };
    if !st.make_room(want, fault) { return Err(FillErr::NoRoom); }
    // From before the pages are marked busy until they are published or given up: others wait for them without a limit.
    st.critical(true);
    let (token, n) = match st.begin_fill(key, pg, want) {
        Some(t) => t,
        None => {
            st.critical(false);
            // Past the cache's known EOF (one of the two sizes is stale) or busy/present: the caller settles the size.
            return match st.file_size(key) {
                Some(cs) if pg * PAGE >= cs && pg * PAGE < size => Err(FillErr::Resize),
                _ => Err(FillErr::Retry),
            };
        }
    };
    if !write && st.zero_singly() && fm.aops.only_zeros() { return fill_zeros(st, key, token, size, pg, n); }
    let (base, got_pages) = st.alloc_run(n);
    if got_pages == 0 { st.abort_fill(key, token, pg, n); st.critical(false); return Err(FillErr::NoRoom); }
    if got_pages < n { st.abort_fill(key, token, pg + got_pages as u64, n - got_pages); }
    let n = got_pages;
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
    // A page in memory only gets its bytes from stores through the CPU's caches all its life: cleaning the zeros helps nobody,
    // and an executable mapping cleans the page itself.
    if fm.policy != WritePolicy::Memory { st.flush(ptr, n * PG); }
    let frames: Vec<usize> = (0..n).map(|i| base + i * PG).collect();
    // Within the file's size every page exists: what the fs has not got (a hole, data still dirty
    // elsewhere) reads as zeros rather than ending the read short.
    let valid = if write { n * PG } else { got.max((size.saturating_sub(pg * PAGE) as usize).min(n * PG)) };
    st.end_fill(key, token, pg, &frames, valid);
    st.critical(false);
    if valid == 0 { return Err(FillErr::Eof); }
    Ok(n)
}

/// The rest of [`fill`] for a file that has nothing to read ([`AddressSpaceOps::only_zeros`]): frames taken and zeroed one at a time.
/// Zeroing one long run is slower on a Cortex-A76, and so is the first use of its pages after it; on x86_64 the run is faster
/// ([`PageStore::zero_singly`]).
fn fill_zeros(st: &dyn PageStore, key: u64, token: u32, size: u64, pg: u64, n: usize) -> Result<usize, FillErr> {
    let mut frames = [0usize; ZERO_RUN];
    let valid = size.saturating_sub(pg * PAGE).min((n * PG) as u64) as usize;
    let mut done = 0usize;
    while done < n {
        let want = (n - done).min(ZERO_RUN);
        let got = st.alloc_zeroed(&mut frames[..want]);
        if got != 0 { st.end_fill(key, token, pg + done as u64, &frames[..got], valid.saturating_sub(done * PG)); }
        done += got;
        if got < want { break; }
    }
    if done < n { st.abort_fill(key, token, pg + done as u64, n - done); }
    st.critical(false);
    if done == 0 { Err(FillErr::NoRoom) } else if valid == 0 { Err(FillErr::Eof) } else { Ok(done) }
}
/// Frames [`fill_zeros`] publishes at once.
const ZERO_RUN: usize = 64;

/// Bytes copied per cache-lock hold on the cached read path.
const BOUNCE: usize = 8192;
/// Frames pinned per cache-lock hold when a cached read pins (256 KiB).
const PIN_RUN: usize = 64;
/// Cached reads of more than one bounce pin a 64-frame run and copy straight to the user, instead of
/// `read_copy` through an 8 KiB kernel bounce. Needs `store.pins_cheap()` (the dense refcount array).
/// `fscore.readpin=0` (default until it is measured): no file, `1`: all, `2`: files in memory only (tmpfs).
static READPIN: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
pub fn set_readpin(mode: u8) { READPIN.store(mode, core::sync::atomic::Ordering::Relaxed); }
fn readpin(p: WritePolicy) -> bool {
    match READPIN.load(core::sync::atomic::Ordering::Relaxed) { 0 => false, 2 => p == WritePolicy::Memory, _ => true }
}

/// How the kernel's own store overwrites a cached page, `fscore.onecopy=`: `0` (default until it is measured) copies to a buffer and
/// from there to the page, `1` straight into the pinned page (as modules do; not files in memory), `2` straight into it under the
/// page cache's lock.
static ONECOPY: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
pub fn set_onecopy(mode: u8) { ONECOPY.store(mode, core::sync::atomic::Ordering::Relaxed); }
pub fn onecopy() -> u8 { ONECOPY.load(core::sync::atomic::Ordering::Relaxed) }

/// Teach the cache the file's size, and return it. A size sampled without a lock that keeps the file from shrinking may
/// be older than a truncate, and the cache must not grow back past that truncate: the size is read from the filesystem
/// after the shrink counter and refused when the counter moved. `hint`: for a filesystem without
/// [`AddressSpaceOps::cur_size`]. None: the file keeps shrinking under us (or is gone), do not cache.
fn settle_size(fm: &Fm, ino: Ino, key: u64, hint: u64) -> Option<u64> {
    for _ in 0..16 {
        let seq = fm.store.shrink_seq(key);
        let size = match fm.aops.cur_size(ino) { Some(r) => r.ok()?, None => hint };
        if fm.store.set_size_if(key, size, seq) { return Some(size); }
    }
    None
}

/// Read `len` bytes at `pos` of a regular file of `size` bytes into `dst` (user or kernel memory).
/// `size` may be a moment old: only the cache's own size decides which pages can be cached.
/// Returns bytes read or -errno. `fault`: a mapping's page fill (must be cached, may exceed the cap).
pub fn read_ex(fm: &Fm, ino: Ino, size: u64, pos: u64, dst: *mut u8, len: usize, fault: bool) -> isize {
    if len == 0 || pos >= size { return 0; }
    let st = fm.store;
    if !st.read_cache_enabled() { return read_uncached(fm, ino, size, pos, dst, len); }
    let Some(key) = fm.key(ino) else { return read_uncached(fm, ino, size, pos, dst, len); };
    let mut size = size;
    // Is it known that the cache has the file's size? Not asked before the first page that is not simply copied: a file whose size
    // the cache does not know has no page in it, so what `read_copy` finds needs no second look under the cache's lock.
    let mut settled = false;
    let mut end = pos.saturating_add(len as u64).min(size);
    let mut cur = pos;
    let mut frames = [0usize; PIN_RUN];
    let pinrun = readpin(fm.policy) && st.pins_cheap();
    // Copies that go through the buffer before the next pins: a page of the reader was absent, and nothing may be brought in while
    // pins are held. `ALL`: the rest of the read. With `pinrun` one such copy, which brings the page in, then twice as many each
    // time the pins again gave no more than such a copy does (a buffer that is absent as a whole).
    const ALL: u32 = u32::MAX;
    let mut buffered = 0u32;
    let mut again = 1u32;
    let mut lim = if pinrun { PIN_RUN } else { 16 };
    let mut retries = 0u32;
    // There was no room for a page of a file in memory: no further fill in this call, each may look through the whole cache.
    let mut dry = false;
    let tail = |cur: u64| (cur - pos) as isize;
    let mut bounce = core::mem::MaybeUninit::<[u8; BOUNCE]>::uninit();
    while cur < end {
        let pg = cur / PAGE;
        // Cached bytes first: one lock, a kernel bounce buffer, no page pins.
        let want = ((end - cur) as usize).min(BOUNCE);
        // SAFETY: only the `got` bytes `read_copy` wrote are read back.
        let buf = unsafe { core::slice::from_raw_parts_mut(bounce.as_mut_ptr() as *mut u8, want) };
        // Reads up to one bounce (a 4 KiB pread) keep the one-lock copy: pin + unpin costs more than it saves.
        if let Some(got) = if pinrun && buffered == 0 && (end - cur) as usize > BOUNCE { None } else { st.read_copy(key, cur, buf) } {
            if got != 0 {
                retries = 0;
                let left = st.copy_to(unsafe { dst.add((cur - pos) as usize) }, buf.as_ptr(), got);
                if left != 0 { cur += (got - left) as u64; return if cur > pos { tail(cur) } else { neg(EFAULT) }; }
                cur += got as u64;
                if buffered != ALL { buffered = buffered.saturating_sub(1); }
                continue;
            }
        }
        // The cache entry's size is the filesystem's word (set under its lock by every size change).
        if !settled {
            settled = true;
            if st.file_size(key).is_none() {
                size = match settle_size(fm, ino, key, size) { Some(s) => s, None => return uncached_rest(fm, ino, size, pos, cur, end, dst) };
                end = end.min(size);
                if cur >= end { break; }
            }
        }
        // Pin no more frames than this read touches (a 4 KiB pread pins one, not 64).
        let need = (((end - pg * PAGE + PAGE - 1) / PAGE) as usize).min(if buffered != 0 { BOUNCE / PG + 1 } else { lim });
        match st.pin_run(key, pg, &mut frames[..need]) {
            Run::Hit(n) => {
                retries = 0;
                // The size again, now that no truncate can take the pages: one that came before the pins has zeroed what is
                // past the new end, and that is no data. (Files in memory: elsewhere the cache may hear late of a file that grew,
                // and its size would end the read too early.)
                if let Some(s) = if fm.policy == WritePolicy::Memory { st.file_size(key) } else { None } {
                    if s < size {
                        size = s;
                        end = end.min(size);
                        cur = cur.min(end.max(pos));
                    }
                }
                if buffered != 0 {
                    // The same for a store without `read_copy`: into the buffer, the pins go, and then to the reader.
                    let mut got = 0usize;
                    for (i, &phys) in frames[..n].iter().enumerate() {
                        let at = cur + got as u64;
                        let pend = (pg + i as u64 + 1) * PAGE;
                        if at >= end || got == buf.len() { break; }
                        let m = ((end.min(pend) - at) as usize).min(buf.len() - got);
                        // SAFETY: the frame is pinned; `at` lies in it and `m` ends in it and in `buf`.
                        unsafe { core::ptr::copy_nonoverlapping(st.page_ptr(phys).add((at % PAGE) as usize) as *const u8, buf[got..].as_mut_ptr(), m); }
                        got += m;
                    }
                    st.unpin(&frames[..n]);
                    let left = st.copy_to(unsafe { dst.add((cur - pos) as usize) }, buf.as_ptr(), got);
                    cur += (got - left) as u64;
                    if left != 0 { return if cur > pos { tail(cur) } else { neg(EFAULT) }; }
                    if buffered != ALL { buffered -= 1; }
                    continue;
                }
                let from = cur;
                let mut short = false;
                let mut i = 0;
                while i < n {
                    let phys = frames[i];
                    let pstart = (pg + i as u64) * PAGE;
                    if pstart >= end || cur >= end { break; }
                    // Frames that lie one after the other (a file written or read in runs) are one copy.
                    let k = 1 + frames[i + 1..n].iter().enumerate().take_while(|(j, &f)| f == phys + (j + 1) * PG).count();
                    i += k;
                    let lo = cur.max(pstart);
                    let hi = end.min(pstart + k as u64 * PAGE);
                    let src = unsafe { st.page_ptr(phys).add((lo - pstart) as usize) } as *const u8;
                    let len = (hi - lo) as usize;
                    let left = st.copy_to_nofault(unsafe { dst.add((lo - pos) as usize) }, src, len).min(len);
                    cur = hi - left as u64;
                    if left != 0 { short = true; break; }
                }
                st.unpin(&frames[..n]);
                if !pinrun {
                    if short { buffered = ALL; }
                } else {
                    if cur - from > BOUNCE as u64 { again = 1; }
                    // Few pins until a run of them is copied to its end: the next page may be absent too.
                    lim = if short { 16 } else { PIN_RUN };
                    if short { buffered = again; again = again.saturating_mul(2).min(1024); }
                }
            }
            Run::Busy => {
                // Somebody else's fill, for as long as the filesystem likes.
                if st.fatal() { return if cur > pos { tail(cur) } else { neg(Errno(4)) }; }
                st.wait();
            }
            Run::Miss => {
                let req = ((end - pg * PAGE + PAGE - 1) / PAGE) as usize;
                match if dry { Err(FillErr::NoRoom) } else { fill(fm, ino, key, size, pg, req, Mode::Read, false, fault) } {
                    Ok(_) => {}
                    Err(FillErr::Resize) => {
                        retries += 1;
                        size = match settle_size(fm, ino, key, size) {
                            Some(s) if retries <= 64 => s,
                            _ => return uncached_rest(fm, ino, size, pos, cur, end, dst),
                        };
                        end = end.min(size);
                        // The zeroed rest of the new last page may have been copied with the old size already.
                        cur = cur.min(end.max(pos));
                    }
                    Err(FillErr::Retry) => {
                        retries += 1;
                        if retries > 64 { return uncached_rest(fm, ino, size, pos, cur, end, dst); }
                        if st.fatal() { return if cur > pos { tail(cur) } else { neg(Errno(4)) }; }
                        st.wait();
                    }
                    // A file in memory has nothing to read elsewhere: a page that is not cached is a hole. Only this page: those
                    // behind it may be cached.
                    Err(FillErr::NoRoom) if fm.policy == WritePolicy::Memory => {
                        dry = true;
                        if st.fatal() { return if cur > pos { tail(cur) } else { neg(Errno(4)) }; }
                        st.breathe();
                        if let Some(s) = st.file_size(key) { end = end.min(s); }
                        if cur >= end { break; }
                        let n = (end.min((pg + 1) * PAGE) - cur) as usize;
                        // SAFETY: `n` <= PG < BOUNCE, the size of `bounce`.
                        let zero = unsafe { core::ptr::write_bytes(bounce.as_mut_ptr() as *mut u8, 0, n); bounce.as_ptr() as *const u8 };
                        let left = st.copy_to(unsafe { dst.add((cur - pos) as usize) }, zero, n);
                        cur += (n - left) as u64;
                        if left != 0 { return if cur > pos { tail(cur) } else { neg(EFAULT) }; }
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

/// First half of a shared mapping's fault that missed the cache: fill from page `pos / PAGE` on, copying nothing (the mapping
/// takes the cached frames). Returns the bytes of `[pos, pos + len)` that lie inside the file; the pages after the first may be
/// missing from the cache. None: nothing was filled (no memory, somebody else is filling, an I/O error): read instead.
pub fn populate(fm: &Fm, ino: Ino, size: u64, pos: u64, len: usize) -> Option<usize> {
    let st = fm.store;
    if pos % PAGE != 0 || !st.read_cache_enabled() { return None; }
    if pos >= size { return Some(0); }
    let key = fm.key(ino)?;
    // As in `read_ex`: `size` may be older than a truncate, which the cache must not undo.
    let size = if st.file_size(key).is_none() { settle_size(fm, ino, key, size)? } else { size };
    if pos >= size { return Some(0); }
    let n = (size - pos).min(len as u64) as usize;
    if n == 0 { return None; }
    fill(fm, ino, key, size, pos / PAGE, (n + PG - 1) / PG, Mode::Read, false, true).ok()?;
    Some(n)
}

// ── write ─────────────────────────────────────────────────────────────────────────────────────

const WT_CHUNK: usize = 1 << 20;

/// Write `len` bytes at `pos` of a file whose size was `old_size`; the caller (holding the inode
/// `io_lock` exclusive) stores the new size `max(old_size, pos + n)` and times. Returns bytes
/// written or -errno (a short count when a later page failed).
pub fn write(fm: &Fm, ino: Ino, cx: &Cx, old_size: u64, pos: u64, src: *const u8, len: usize) -> isize {
    if len == 0 { return 0; }
    if pos.checked_add(len as u64).is_none() { return neg(EFBIG); }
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
    let mut seq = st.shrink_seq(key);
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
        if w != 0 { st.update_cached(key, cur, &bounce[..w]); }
        fm.aops.written_through();
        if w == 0 { break; }
        // A truncate that ran beside this write (a filesystem without an inode lock around both) decides the size: the
        // write's end may lie past it. The filesystem is asked then.
        if !st.note_grown_if(key, cur + w as u64, seq) {
            if st.file_size(key).is_some() { let _ = settle_size(fm, ino, key, 0); }
            seq = st.shrink_seq(key);
        }
        done += w;
        if w < n || left != 0 { break; }
    }
    done as isize
}

/// A writer's bytes; returns how many of the `n` were not copied. Memory-backed files are written under the inode's spin lock:
/// no page may be read in there. For the others this may sleep: never with a page pinned (see `copy_to_nofault`).
#[inline]
fn user_in(fm: &Fm, dst: *mut u8, src: *const u8, n: usize) -> usize {
    if fm.policy == WritePolicy::Memory { fm.store.copy_from_nofault(dst, src, n) } else { fm.store.copy_from(dst, src, n) }.min(n)
}

/// Fill page `pg` for a write: the user bytes land in the frame BEFORE it is published, so a lock-free
/// reader or a mapping never sees the zero/old content first. Ok((copied, kept)): the page is published, dirty when copied > 0.
/// Not `kept`: it is not in the cache with these bytes (a truncate, or a drop on a store that cannot publish a dirty page in one
/// step), the caller copies them again. A short copy into a page that was not read from the fs (Zero) aborts the fill:
/// publishing zeros would clobber valid disk data, so nothing is cached and Ok(0) comes back.
fn fill_write(fm: &Fm, ino: Ino, key: u64, pg: u64, mode: Mode, poff: usize, src: *const u8, n: usize)
    -> Result<(usize, bool), FillErr>
{
    let st = fm.store;
    // A write cannot be served uncached: it uses the fault policy (only a real shortage refuses).
    if !st.make_room(1, true) { return Err(FillErr::NoRoom); }
    st.critical(true); // as in `fill`
    let Some((token, _)) = st.begin_fill(key, pg, 1) else { st.critical(false); return Err(FillErr::Retry) };
    let (base, got_pages) = st.alloc_run(1);
    if got_pages == 0 { st.abort_fill(key, token, pg, 1); st.critical(false); return Err(FillErr::NoRoom); }
    let ptr = st.page_ptr(base);
    let buf = unsafe { core::slice::from_raw_parts_mut(ptr, PG) };
    let got = if mode == Mode::Zero { Ok(0) } else { fm.aops.read_run(ino, pg * PAGE, buf) };
    let got = match got {
        Ok(g) => g.min(PG),
        Err(e) => { st.abort_fill(key, token, pg, 1); st.critical(false); st.free_run(base, 1); return Err(FillErr::Io(e)); }
    };
    if mode == Mode::Zero { buf[..poff].fill(0); buf[poff + n..].fill(0); } else { buf[got..].fill(0); } // a new page: the span the copy overwrites needs no zeroing
    let left = user_in(fm, unsafe { ptr.add(poff) }, src, n);
    if left != 0 && mode == Mode::Zero {
        st.abort_fill(key, token, pg, 1); st.critical(false); st.free_run(base, 1);
        return Ok((0, false));
    }
    st.flush(ptr, PG);
    let copied = n - left;
    let kept = if copied != 0 { st.end_fill_dirty(key, token, pg, &[base], PG) == 1 } else { st.end_fill(key, token, pg, &[base], PG) == 1 };
    st.critical(false);
    Ok((copied, kept))
}

/// New whole pages written as one run by a memory-backed file.
const WRITE_RUN: usize = 16;

/// Whole new pages (`Memory`, all past the old end) filled from the caller's bytes as one run: one reservation, one publication
/// and one dirty pass for up to `WRITE_RUN` pages. Returns the pages that are cached AND dirty; 0 or fewer than asked for: the
/// caller goes on page by page, which also handles every error (no memory, a faulting source, a page someone else made).
fn write_run(fm: &Fm, key: u64, pg: u64, src: *const u8, want: usize) -> usize {
    let st = fm.store;
    // The source is touched before any page is reserved. A source that maps this very range of the file finds its pages made here
    // (or no file there yet) instead of waiting for a fill of our own.
    for i in 0..want {
        let mut b = 0u8;
        if user_in(fm, &mut b, unsafe { src.add(i * PG) }, 1) != 0 { return 0; }
    }
    if !st.make_room(want, true) { return 0; }
    st.critical(true); // as in `fill`
    let Some((token, n)) = st.begin_fill(key, pg, want) else { st.critical(false); return 0 };
    let (base, got) = st.alloc_run(n);
    if got < n { st.abort_fill(key, token, pg + got as u64, n - got); }
    if got == 0 { st.critical(false); return 0; }
    let ptr = st.page_ptr(base);
    // SAFETY: `got` contiguous frames that are ours until published or freed.
    let left = user_in(fm, ptr, src, got * PG);
    let whole = (got * PG - left.min(got * PG)) / PG;
    if whole < got {
        // Only whole pages are published: the rest of a frame holds whatever was there before.
        st.abort_fill(key, token, pg + whole as u64, got - whole);
        st.free_run(base + whole * PG, got - whole);
    }
    let mut done = 0;
    if whole != 0 {
        st.flush(ptr, whole * PG);
        let mut frames = [0usize; WRITE_RUN];
        for (i, f) in frames[..whole].iter_mut().enumerate() { *f = base + i * PG; }
        done = st.end_fill_dirty(key, token, pg, &frames[..whole], whole * PG);
    }
    st.critical(false);
    done
}

fn write_cached(fm: &Fm, ino: Ino, key: u64, cx: &Cx, old_size: u64, pos: u64, src: *const u8, len: usize) -> isize {
    let st = fm.store;
    let mem = fm.policy == WritePolicy::Memory;
    if !mem { balance_dirty(fm, Some(key)); }
    if let Err(e) = fm.aops.write_begin(ino, pos, len as u64, cx) { return neg(e); }
    let r = write_pages(fm, ino, key, old_size, pos, src, len);
    // Release the reservation of what did not land.
    let done = if r > 0 { r as u64 } else { 0 };
    if done < len as u64 { fm.aops.write_end(ino, pos, len as u64, done); }
    let _ = st;
    r
}

/// Rounds a write of a memory-backed file gives a page that someone else fills. It runs under the inode's spin lock, so
/// it never sleeps here: after them it stops with EAGAIN (or the count so far), and the filesystem waits with no lock
/// held. A fill only zeroes the page, so the rounds are enough unless the filler lost its CPU.
const MEM_TRIES: u32 = 16;
fn spin_a_moment() { for _ in 0..64 { core::hint::spin_loop(); } }

fn write_pages(fm: &Fm, ino: Ino, key: u64, old_size: u64, pos: u64, src: *const u8, len: usize) -> isize {
    let st = fm.store;
    let mem = fm.policy == WritePolicy::Memory;
    // A write inside one page that is cached, of a file that does not grow: one lock hold. (A page is only up to date when the
    // cache knows the size, so that needs no look of its own.)
    let mut bounce = core::mem::MaybeUninit::<[u8; PG]>::uninit();
    let bp = bounce.as_mut_ptr() as *mut u8;
    // How many of the bytes for the page at `cur` are there, in `bounce` from `landed` on (fewer than wanted: the source ends
    // there). None: not looked yet.
    let mut have: Option<usize> = None;
    let at = (pos % PAGE) as usize;
    // The first bytes of that part that are in the cached page `held` already, which is dirty since.
    let mut landed = 0usize;
    let mut held = 0usize;
    let direct = !mem && st.write_pinned();
    // The store said that the page for `cur` is not cached: no detour through `bounce` then.
    let mut absent = false;
    if !direct && len <= PG - at && pos + len as u64 <= old_size {
        match st.write_from(key, pos / PAGE, at, src, len) {
            Some(Some(c)) if c == len => return len as isize,
            Some(None) => absent = true,
            _ => {}
        }
    }
    if !direct && !absent && len <= PG - at && pos + len as u64 <= old_size {
        let got = len - user_in(fm, bp, src, len);
        if got == len {
            // SAFETY: `len` bytes were written just now.
            let b = unsafe { core::slice::from_raw_parts(bp as *const u8, len) };
            if st.write_copy(key, pos / PAGE, at, b) == Some(true) { return len as isize; }
        }
        have = Some(got);
    }
    if st.file_size(key).is_none() { st.set_size(key, old_size); }
    if pos > old_size { st.extend(key, old_size, pos); }
    let end = pos + len as u64;
    let mut cur = pos;
    let mut size = old_size;
    while cur < end {
        let poff = (cur % PAGE) as usize;
        let run = ((end - cur) as usize / PG).min(WRITE_RUN);
        if mem && poff == 0 && run > 1 && cur >= old_size {
            let upto = size.max(cur + (run * PG) as u64);
            if upto > size { st.set_size(key, upto); size = upto; }
            let done = write_run(fm, key, cur / PAGE, unsafe { src.add((cur - pos) as usize) }, run);
            cur += (done * PG) as u64;
            if done == run { continue; }
        }
        let pg = cur / PAGE;
        let n = (PG - poff).min((end - cur) as usize);
        // The cache must know the file is long enough before a page past the old end is filled.
        let upto = size.max(cur + n as u64);
        if upto > size { st.set_size(key, upto); size = upto; }
        let mode = if mem || (poff == 0 && n == PG) || pg * PAGE >= old_size { Mode::Zero } else { Mode::Read };
        // A cached page: bounce the user bytes, then copy + dirty under one lock hold (no pin).
        // Pages wholly past the old end are new: they go straight to the fill.
        let cached = !direct && !absent && have.is_none() && !(poff == 0 && pg * PAGE >= old_size);
        // A short copy (a page of the source is absent): what landed is the writer's, and the whole part is copied once more.
        let part = if cached { st.write_from(key, pg, poff, unsafe { src.add((cur - pos) as usize) }, n) } else { None };
        if part == Some(Some(n)) { cur += n as u64; continue; }
        if cached && part != Some(None) {
            let got = n - user_in(fm, bp, unsafe { src.add((cur - pos) as usize) }, n);
            if got == n {
                // SAFETY: `n` bytes were written just now.
                let b = unsafe { core::slice::from_raw_parts(bp as *const u8, n) };
                if st.write_copy(key, pg, poff, b) == Some(true) { cur += n as u64; continue; }
            }
            have = Some(got);
        }
        let mut attempts = 0u32;
        let mut stalls = 0u32;
        let mut clock = OomClock::new();
        let copied = loop {
            attempts += 1;
            if attempts > if mem { MEM_TRIES } else { 10_000 } { break Err(if mem { EAGAIN } else { EIO }); }
            // On a store that publishes a page before it is dirty (`end_fill_dirty`), each new page can go in between while
            // someone drops the clean ones all the time (drop_caches, fadvise). That is no error; the next one stays, or the one
            // after a pause.
            if !mem && attempts > 64 { if st.fatal() { break Err(EINTR); } st.wait(); }
            let mut one = [0usize; 1];
            match st.pin_run(key, pg, &mut one) {
                Run::Busy if mem => { spin_a_moment(); continue; }
                // Someone reads the page in, which takes as long as the device needs.
                Run::Busy => { attempts -= 1; if st.fatal() { break Err(EINTR); } st.wait(); continue; }
                Run::Miss => {
                    if landed != 0 { (have, landed) = (None, 0); } // the page went with what was in it: all of the part again
                    match fill_write(fm, ino, key, pg, mode, poff, unsafe { src.add((cur - pos) as usize) }, n) {
                        Ok((0, _)) => break Ok(0), // faulting source, nothing to dirty
                        Ok((c, true)) => break Ok(c),
                        Ok(_) => continue, // it is not there any more: copy again, into whatever is there now
                        Err(FillErr::Retry) | Err(FillErr::Resize) | Err(FillErr::Eof) => { if mem { spin_a_moment(); } else { st.wait(); } continue; }
                        Err(FillErr::NoRoom) => {
                            // A real shortage (the reserve). tmpfs holds a spin lock around this write, so it
                            // never waits here: memfs retries with nothing held. Others write back (the own
                            // file too: a `Back` filesystem's `writepages` must never take the inode write
                            // lock) and let the OOM killer act, bounded by `OomClock`: what makes room may be
                            // the pages of another mount. A killed
                            // writer leaves at once: its memory may be what everyone waits for.
                            if mem || st.fatal() { break Err(ENOMEM); }
                            attempts -= 1;
                            // Until this page is in, the file ends where the data landed so far does: a write-back now would
                            // write the old last page to its full length, zero bytes that stay in the file if this write fails.
                            st.set_size(key, if cur == pos { old_size } else { old_size.max(cur) });
                            if writeback_sb(fm, WB_BATCH * 4).0 > 0 { stalls = 0; clock = OomClock::new(); } else {
                                st.wait();
                                stalls += 1;
                                if stalls > 8 {
                                    let now = st.now_ns();
                                    if now == 0 || clock.over(now, st.oom_hope()) || !st.oom_stall() { break Err(ENOMEM); }
                                }
                            }
                            st.set_size(key, size);
                            continue;
                        }
                        Err(FillErr::Io(e)) => break Err(e),
                    }
                }
                // One copy, straight into the page. A page of the source that is absent ends it: bringing it in sleeps, which is
                // not done with a page pinned. What landed is the writer's and stays (dirty before the pin goes), and the rest
                // goes through `bounce`. Readers see old and new bytes in between, as in any write. Another page there by then
                // starts the part again.
                Run::Hit(_) if !mem && (have.is_none() || (landed != 0 && one[0] != held)) => {
                    let from = unsafe { src.add((cur - pos) as usize) };
                    let c = if direct { n - st.copy_from_nofault(unsafe { st.page_ptr(one[0]).add(poff) }, from, n).min(n) } else { 0 };
                    // Dirty at a count of 0 too: a few bytes more than counted may be there.
                    let ok = !direct || st.mark_dirty(key, pg, one[0]);
                    st.unpin(&one);
                    if !ok { continue; } // the page left the cache under us: redo it
                    if c == n { break Ok(c); }
                    (landed, held) = (c, one[0]);
                    // SAFETY: `landed < n <= PG`.
                    have = Some(n - user_in(fm, unsafe { bp.add(landed) }, unsafe { from.add(landed) }, n - landed));
                    attempts -= 1;
                    continue;
                }
                Run::Hit(_) => {}
            }
            let frame = one[0];
            let c = if mem {
                n - user_in(fm, unsafe { st.page_ptr(frame).add(poff) }, unsafe { src.add((cur - pos) as usize) }, n)
            } else {
                let got = have.unwrap_or(landed);
                // SAFETY: the bytes `landed..got` of `bounce` are written, `got <= n`; the frame is pinned and `poff + n` lies in it.
                unsafe { core::ptr::copy_nonoverlapping(bp.add(landed) as *const u8, st.page_ptr(frame).add(poff + landed), got - landed); }
                got
            };
            let ok = c == 0 || st.mark_dirty(key, pg, frame);
            st.unpin(&one);
            if !ok { continue; } // the page left the cache under us: redo it
            break Ok(c);
        };
        (have, landed, absent) = (None, 0, false); // the next page has other bytes
        match copied {
            Ok(c) if c == n => cur += n as u64,
            Ok(c) => { // faulting source: roll the cache's size back to what really landed
                cur += c as u64;
                st.truncate(key, old_size.max(cur));
                if cur == pos { return neg(EFAULT); }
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
    if fm.store.mark_dirty(key, pg, phys) { Ok(()) } else { fm.aops.write_end(ino, pg * PAGE, PAGE, 0); Err(EAGAIN) }
}

// ── truncate / invalidate ───────────────────────────────────────────────────────────────────

/// The file was truncated to `size`. Call after the filesystem changed its size (under the
/// exclusive `io_lock`): no cached page past EOF survives in any mapping of the inode.
pub fn truncate(fm: &Fm, ino: Ino, size: u64) {
    if let Some(key) = fm.key(ino) { fm.store.truncate(key, size); }
    fm.aops.invalidate(ino, size, u64::MAX - size);
}

/// Rounds of [`invalidate_range`].
const INVAL_TRIES: u32 = 8;

/// Drop the cached pages of `[off, off+len)` (punch / collapse / insert / remote invalidate): dirty
/// data is written first, then just those pages go (the file entry, size and readahead state stay).
/// Only clean pages are dropped: a store made while the write-back ran is written by the next round, and a page
/// that a writer keeps dirty through all rounds stays cached (Linux: `invalidate_inode_pages2` is EBUSY).
pub fn invalidate_range(fm: &Fm, ino: Ino, off: u64, len: u64) {
    let Some(key) = fm.key(ino) else { return };
    if fm.policy != WritePolicy::Memory && len > 0 {
        let last = off.saturating_add(len - 1) / PAGE;
        for _ in 0..INVAL_TRIES {
            let all = writeback_all(fm, key, key);
            fm.store.invalidate_clean_range(key, off / PAGE, last);
            if !all || fm.policy != WritePolicy::Back || fm.store.dirty_in(key, key) == 0 { break; }
        }
    }
    fm.aops.invalidate(ino, off, len);
}

// ── writeback ───────────────────────────────────────────────────────────────────────────────

/// Test injection: refuse the write-back buffers (`mm.failinj=2`/`3`; host tests set [`WB_NOMEM`]).
#[cfg(feature = "kstore")]
fn wb_nomem() -> bool { mm::failinj::wb_fail() }
#[cfg(not(feature = "kstore"))]
fn wb_nomem() -> bool { WB_NOMEM.load(core::sync::atomic::Ordering::Relaxed) }
#[cfg(not(feature = "kstore"))]
pub static WB_NOMEM: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// Pages per batch without memory for the buffers: the arrays live on the stack.
pub const WB_SMALL: usize = 8;

/// What one [`writeback_pass`] did, in pages. `deferred`: the filesystem wants them later (EAGAIN), they stay dirty. `err`: the
/// first error of a failed page (it is clean now, its data is lost) and `ino` that page's file. `killed`: a fatal signal ended a
/// killable pass early. `stopped`: the device kept failing and the pass left the rest dirty, untried (see [`Tries`]); `hung_ns`: the
/// time that went into calls that failed with an error of the device.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Pass { pub written: usize, pub failed: usize, pub deferred: usize, pub err: Option<Errno>, pub ino: u64, pub killed: bool,
                  pub stopped: bool, pub hung_ns: u64 }
impl Pass {
    /// Add what a later pass did; what is left is what that one left.
    pub fn add(&mut self, p: &Pass) {
        if self.err.is_none() { (self.err, self.ino) = (p.err, p.ino); }
        self.written += p.written;
        self.failed += p.failed;
        self.hung_ns += p.hung_ns;
        (self.deferred, self.killed, self.stopped) = (p.deferred, p.killed, p.stopped);
    }
}

/// Device errors in a row after which a pass stops.
const TRY_ERRS: u32 = 3;
/// Time in calls that failed after which a pass stops, and a caller that need not finish gives up on the device.
const TRY_NS: u64 = 1_000_000_000;
/// Passes in a row that stopped without a page written after which a device counts as dead.
const DEAD_PASSES: u32 = 3;

/// What becomes of a piece that fails with an error of the device. `Pages`: each page is tried alone. `Dead`: the piece is given up
/// with one wait, until a call succeeds. `Last`: the same, whatever succeeds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fail { Pages, Dead, Last }

/// The device errors of one pass. A piece that fails is tried page by page, so that one bad page costs only itself; a device that is
/// there but does not answer would make each of them wait for its timeout. So the pass ends after [`TRY_ERRS`] errors of the device
/// in a row, or after [`TRY_NS`] in calls that failed: the pages it did not try stay dirty. At least one page was given up before
/// that, so passes that follow each other come to an end. A pass that is not in [`Fail::Pages`] does not stop (see [`Retry`]).
struct Tries { mode: Fail, row: u32, took: u64, stop: bool, probed: bool }
impl Tries {
    /// After one call that took `ns`.
    fn after(&mut self, res: &R<()>, ns: u64, r: &mut Pass) {
        if matches!(res, Err(e) if of_device(*e)) { r.hung_ns += ns; self.took += ns; self.row += 1; } else { self.row = 0; }
        if res.is_ok() && self.mode == Fail::Dead { (self.mode, self.took) = (Fail::Pages, 0); }
        self.stop = self.mode == Fail::Pages && (self.row >= TRY_ERRS || self.took >= TRY_NS);
    }
}
/// Not "no room for this page", which is answered at once and says nothing about the next page, nor "later".
fn of_device(e: Errno) -> bool { !matches!(e, EAGAIN | ENOSPC | EDQUOT | EFBIG) }

/// What a caller does after a pass that stopped. With `finish` another one, page by page, as long as the device writes something in
/// between: bad pages cost only themselves, however slow they are. After [`DEAD_PASSES`] without a page written, and [`TRY_NS`] in
/// failed calls, the device is dead: one wait per piece. Without `finish`: until the failed calls took [`TRY_NS`] together, then the
/// pages stay dirty. Each stopped pass gave up a page: more passes than there were dirty pages means that somebody dirties
/// them all the time, and [`Fail::Last`] ends it.
struct Retry { finish: bool, mode: Fail, hung: u64, idle: u32, n: usize, max: usize }
impl Retry {
    fn new(finish: bool) -> Self { Retry { finish, mode: Fail::Pages, hung: 0, idle: 0, n: 0, max: 0 } }
    fn again(&mut self, p: &Pass, dirty: impl FnOnce() -> usize) -> bool {
        if self.n == 0 { self.max = if self.finish { dirty().max(MAX_PASSES) } else { MAX_PASSES }; }
        self.n += 1;
        if self.finish && p.written != 0 { (self.idle, self.hung) = (0, 0); } else { self.idle += 1; self.hung += p.hung_ns; }
        let late = self.n >= self.max;
        if !self.finish { return self.hung < TRY_NS && !late; }
        let dead = self.idle >= DEAD_PASSES && self.hung >= TRY_NS || self.idle as usize >= MAX_PASSES;
        self.mode = if late { Fail::Last } else if dead { Fail::Dead } else { Fail::Pages };
        true
    }
}

/// One pass over the files with keys in `lo..=hi`: every page that is dirty when it begins is written once (at most
/// about `max`; `mapped`: also pages a shared mapping holds). Never holds a cache lock across a filesystem call.
///
/// It ends whatever others dirty meanwhile, as Linux's sync, which tags the dirty pages first and writes those: the
/// pass only moves forward, so a page dirtied again behind it waits for the next one; a file that becomes dirty
/// after the start is left out; one that grows is followed to the size it had when the pass came to it. So hot pages
/// cannot keep it from the colder ones after them.
///
/// Needs no memory: without any for the full batch it works in batches of [`WB_SMALL`].
pub fn writeback_pass(fm: &Fm, lo: u64, hi: u64, max: usize, mapped: bool) -> Pass { pass(fm, lo, hi, max, mapped, false, Fail::Pages) }

fn pass(fm: &Fm, lo: u64, hi: u64, max: usize, mapped: bool, killable: bool, mode: Fail) -> Pass {
    if fm.policy != WritePolicy::Back || max == 0 { return Pass::default(); }
    // The common fsync: nothing, or a few pages, are dirty. Neither needs the 64-page heap buffers (two 2 KiB
    // allocations and their clearing for every call); the stack batch of WB_SMALL is the same code.
    let nd = fm.store.dirty_in(lo, hi);
    if nd == 0 { return Pass::default(); }
    let scan = WbScan { key: lo, pgoff: 0, end: u64::MAX, hi, mapped, epoch: fm.store.wb_epoch() };
    if nd > WB_SMALL {
        let (mut hb, mut hp): (Vec<WbPage>, Vec<DirtyPage>) = (Vec::new(), Vec::new());
        if !wb_nomem() && hb.try_reserve_exact(WB_BATCH).is_ok() && hp.try_reserve_exact(WB_BATCH).is_ok() {
            hb.resize(WB_BATCH, WbPage::EMPTY);
            hp.resize(WB_BATCH, NO_PAGE);
            return pass_in(fm, scan, max, killable, mode, &mut hb, &mut hp);
        }
    }
    pass_in(fm, scan, max, killable, mode, &mut [WbPage::EMPTY; WB_SMALL], &mut [NO_PAGE; WB_SMALL])
}

const NO_PAGE: DirtyPage = DirtyPage { pgoff: 0, frame_va: 0, len: 0 };
// `live` in `write_batch` is one bit per page of the batch.
const _: () = assert!(WB_BATCH <= 64);

/// [`writeback_pass`] with the caller's buffers (equally long, at most 64).
fn pass_in(fm: &Fm, mut scan: WbScan, max: usize, killable: bool, mode: Fail, buf: &mut [WbPage], pages: &mut [DirtyPage]) -> Pass {
    let mut r = Pass::default();
    let mut t = Tries { mode, row: 0, took: 0, stop: false, probed: false };
    let cap = buf.len().min(max);
    // The file the position is in, once the pass has begun to write it.
    let mut cur = None;
    while r.written + r.failed < max {
        if killable && fm.store.fatal() { r.killed = true; break; }
        // Not "done": the caller must not report pages as written that were never looked at.
        let Some(n) = fm.store.take_dirty_from(&scan, &mut buf[..cap]) else { r.deferred += 1; break };
        if n == 0 { break; }
        let last = buf[n - 1];
        if cur != Some(last.key) {
            cur = Some(last.key);
            scan.end = fm.store.file_size(last.key).map_or(u64::MAX, |s| s.div_ceil(PAGE)).max(last.pgoff + 1);
        }
        (scan.key, scan.pgoff) = (last.key, last.pgoff + 1);
        write_batch(fm, &buf[..n], pages, killable, &mut t, &mut r);
        // Not "done" either: there may be more behind this batch.
        if t.stop { r.stopped = true; r.deferred = r.deferred.max(1); break; }
    }
    r
}

/// Write the pages of one batch (sorted by key and page) and release their pins.
fn write_batch(fm: &Fm, batch: &[WbPage], pages: &mut [DirtyPage], killable: bool, t: &mut Tries, r: &mut Pass) {
    let st = fm.store;
    st.mkclean(batch);
    let mut i = 0usize;
    while i < batch.len() {
        let key = batch[i].key;
        let mut j = i;
        while j < batch.len() && batch[j].key == key { j += 1; }
        let ino = Ino(key & INO_MASK);
        let size = st.file_size(key).unwrap_or(0);
        let mut np = 0usize;
        let mut live = 0u64;
        for (k, d) in batch[i..j].iter().enumerate() {
            let start = d.pgoff * PAGE;
            if start >= size || !st.still_dirty(d.key, d.pgoff, d.phys) { continue; }
            pages[np] = DirtyPage { pgoff: d.pgoff, frame_va: st.page_ptr(d.phys) as usize,
                                    len: (size - start).min(PAGE) as u32 };
            np += 1;
            live |= 1 << k;
        }
        let t0 = st.now_ns();
        let res = match np {
            0 => Ok(()),
            _ if t.stop => Err(EAGAIN),
            _ if killable => fm.aops.writepages_killable(ino, &pages[..np], &|| st.fatal()),
            _ => fm.aops.writepages(ino, &pages[..np]),
        };
        // The error is of one of the pages, and the file system may not have tried those behind it: each one by itself, so that only
        // a page that cannot be written is given up. (Some are written twice. A server that does not answer is not asked 64 times,
        // nor a device: `Tries`.)
        let mut each = np > 1 && matches!(&res, Err(e) if *e != EAGAIN) && fm.aops.error_is_of_a_page();
        if each && t.mode != Fail::Pages && matches!(&res, Err(e) if of_device(*e)) {
            each = false;
            // Dead, or did the last passes only meet bad pages side by side? One more page, from the other end of the piece, tells.
            if t.mode == Fail::Dead && !t.probed {
                t.probed = true;
                let (t0, page) = (st.now_ns(), &pages[np - 1..np]);
                let one = if killable { fm.aops.writepages_killable(ino, page, &|| st.fatal()) } else { fm.aops.writepages(ino, page) };
                t.after(&one, st.now_ns().saturating_sub(t0), r);
                each = t.mode == Fail::Pages;
            }
        }
        if each { if matches!(&res, Err(e) if of_device(*e)) { r.hung_ns += st.now_ns().saturating_sub(t0); } }
        else if np != 0 && !t.stop { t.after(&res, st.now_ns().saturating_sub(t0), r); }
        let mut n = 0usize;
        for (k, d) in batch[i..j].iter().enumerate() {
            if live & (1 << k) == 0 { st.writeback_done(d, true); continue; }
            let page = &mut pages[n..n + 1];
            n += 1;
            let one = if !each { res } else if t.stop || killable && st.fatal() || !fm.aops.error_is_of_a_page() { Err(EAGAIN) } else {
                let left = st.file_size(key).unwrap_or(0).saturating_sub(d.pgoff * PAGE);
                if left == 0 || !st.still_dirty(d.key, d.pgoff, d.phys) { Ok(()) } // cut off meanwhile
                else {
                    page[0].len = left.min(PAGE) as u32; // or cut in the middle
                    let t0 = st.now_ns();
                    let one = if killable { fm.aops.writepages_killable(ino, page, &|| st.fatal()) } else { fm.aops.writepages(ino, page) };
                    t.after(&one, st.now_ns().saturating_sub(t0), r);
                    one
                }
            };
            match one {
                Ok(()) => { st.writeback_done(d, true); r.written += 1; }
                // Linux: a failed page is marked clean with the error recorded (EAGAIN: retry later).
                Err(e) if e == EAGAIN => { st.writeback_done(d, false); r.deferred += 1; }
                Err(e) => {
                    if r.err.is_none() { (r.err, r.ino) = (Some(e), ino.0); }
                    // Two passes (msync and the flusher) may have written the same page. The one that finished first has
                    // recorded the error and made the page clean: a second record would report one failure twice.
                    if st.still_dirty(d.key, d.pgoff, d.phys) {
                        fm.maps.get(ino).err.set(e);
                        fm.maps.sb.set(e);
                    }
                    st.writeback_done(d, true);
                    r.failed += 1;
                }
            }
        }
        i = j;
    }
}

/// [`writeback_pass`], with deferred pages tried again a few times at once. Returns (pages written, pages failed). It
/// returns early only when `max` is reached or the filesystem keeps deferring pages; it never means "no memory",
/// which fsync, sync and umount would take for "everything written". `finish`: as for [`writeback_all_pass`] (the caller needs
/// the memory, or the pages out of the way); without it the pages of a device that keeps failing wait for the next call.
pub fn writeback(fm: &Fm, lo: u64, hi: u64, max: usize, mapped: bool, finish: bool) -> (usize, usize) {
    let (mut written, mut failed, mut idle, mut n) = (0usize, 0usize, 0u32, 0usize);
    let mut again = Retry::new(finish);
    while n < MAX_PASSES {
        let p = pass(fm, lo, hi, max - (written + failed), mapped, false, again.mode);
        written += p.written;
        failed += p.failed;
        if p.stopped && written + failed < max { if again.again(&p, || fm.store.dirty_in(lo, hi)) { continue; } break; }
        n += 1;
        idle = if p.written + p.failed == 0 { idle + 1 } else { 0 };
        if p.deferred == 0 || idle > 2 || written + failed >= max { break; }
    }
    (written, failed)
}

/// Passes over pages that the filesystem defers, however many others are written meanwhile.
const MAX_PASSES: usize = 64;

/// Write back what is dirty in `lo..=hi` now (mapped pages too). Pages dirtied after the call began are the next
/// one's, so a writer that keeps dirtying a mapping cannot hold the caller, nor keep it from the other pages. False:
/// some of the pages are not written because the filesystem kept deferring them; the caller must report an error and
/// must not drop them.
#[must_use]
pub fn writeback_all(fm: &Fm, lo: u64, hi: u64) -> bool { writeback_all_pass(fm, lo, hi, false, true).deferred == 0 }

/// [`writeback_all`] with what became of the pages: `deferred` not 0: the filesystem kept deferring some; `err`: pages that could
/// not be written; `killable`: a fatal signal of the caller ends it (`killed`). With a device that keeps failing ([`Tries`]) it
/// ends soon and leaves pages dirty (`stopped`); with `finish` it does not: it tries all of them and
/// gives up what cannot be written, a failed piece with one wait once the device writes nothing at all. That is for whoever drops the pages next, or must not be stopped by them (umount).
pub fn writeback_all_pass(fm: &Fm, lo: u64, hi: u64, killable: bool, finish: bool) -> Pass {
    let mut r = Pass::default();
    let (mut stuck, mut n) = (0u32, 0usize);
    let mut again = Retry::new(finish);
    while n < MAX_PASSES {
        let p = pass(fm, lo, hi, usize::MAX, true, killable, again.mode);
        r.add(&p);
        if p.deferred == 0 || p.killed { break; }
        if p.stopped { if again.again(&p, || fm.store.dirty_in(lo, hi)) { continue; } break; }
        n += 1;
        stuck = if p.written + p.failed == 0 { stuck + 1 } else { 0 };
        if stuck >= 4 { break; }
        fm.store.wait();
    }
    r
}

/// Writeback of every file of the mount, for a writer that finds no memory.
pub fn writeback_sb(fm: &Fm, max: usize) -> (usize, usize) {
    match fm.key_range() { Some((lo, hi)) => writeback(fm, lo, hi, max, false, true), None => (0, 0) }
}

/// One step of the writeback worker; returns the pages it wrote (0: idle, sleep).
pub fn worker_step(fm: &Fm) -> usize {
    if fm.policy != WritePolicy::Back { return 0; }
    let Some((lo, hi)) = fm.key_range() else { return 0 };
    if fm.store.dirty_in(lo, hi) == 0 { return 0; }
    let (w, f) = writeback(fm, lo, hi, WB_BATCH * 4, false, false);
    w + f
}

/// The worker body a kernel thread runs per mount: `nap` sleeps, `stop` ends it.
pub fn worker_loop(fm: &Fm, nap: &dyn Fn(), stop: &dyn Fn() -> bool) {
    while !stop() { if worker_step(fm) == 0 { nap(); } }
}

/// How many dirty pages a mount may have whose server is a process (FUSE): 1 % of the limit, as Linux gives such a mount
/// (`max_ratio` 1 with `strictlimit`), so one that hangs keeps little memory. At least 4 MiB: less would only make every
/// write wait.
pub fn remote_dirty_max(st: &dyn PageStore) -> usize { (st.dirty_limit() / 100).max(1024).min(st.dirty_limit()) }

/// Dirty throttle (`balance_dirty_pages`): above the limit the writer writes back this mount's other files
/// itself (never `skip`, the inode being written: the caller holds its `io_lock`, so a filesystem's
/// `writepages` must never take that lock), in bounded rounds, and gives up at the first round without progress.
pub fn balance_dirty(fm: &Fm, skip: Option<u64>) {
    if fm.policy != WritePolicy::Back { return; }
    let st = fm.store;
    let Some((lo, hi)) = fm.key_range() else { return };
    for _ in 0..8 {
        if st.dirty_in(lo, hi) <= st.dirty_limit() { return; }
        let (mut w, mut f) = (0, 0);
        match skip {
            Some(k) => {
                if k > lo { let r = writeback(fm, lo, k - 1, WB_BATCH * 4, false, true); w += r.0; f += r.1; }
                if k < hi { let r = writeback(fm, k + 1, hi, WB_BATCH * 4, false, true); w += r.0; f += r.1; }
            }
            None => { let r = writeback(fm, lo, hi, WB_BATCH * 4, false, true); w += r.0; f += r.1; }
        }
        if w + f == 0 { return; }
    }
}

// ── fsync / msync ───────────────────────────────────────────────────────────────────────────

/// fsync(2) of an open file: its dirty pages (mapped ones too) are written, then the filesystem commits
/// (`FileOps::fsync`); any writeback error recorded since this open file's `*since` sample is returned once.
/// Pages the filesystem deferred (EAGAIN) are retried a bounded number of times, and a device that keeps failing is not asked for
/// every page (the others stay dirty for a later call); if some are still not written the call fails with EIO, never Ok. Pages dirtied after the call began are not its business. `fops`/`fh`: None for msync.
pub fn fsync(fm: &Fm, ino: Ino, fops: Option<(&dyn FileOps, Fh)>, since: &mut u32, datasync: bool) -> R<()> {
    let m = fm.maps.get(ino);
    let left_dirty = match fm.key(ino) { Some(key) => writeback_all_pass(fm, key, key, false, false).deferred != 0, None => false };
    let r = match fops { Some((f, fh)) => f.fsync(ino, fh, datasync), None => Ok(()) };
    let e = m.err.check(since);
    r?;
    e?;
    if left_dirty { Err(EIO) } else { Ok(()) }
}

/// msync(MS_SYNC) of a shared mapping of `ino`.
pub fn msync(fm: &Fm, ino: Ino, since: &mut u32) -> R<()> { fsync(fm, ino, None, since, false) }
