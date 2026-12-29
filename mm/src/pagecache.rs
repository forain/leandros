//! Unified page cache: regular-file data kept in memory after it was read
//! once (lane pagecache, 2026-10-11).
//!
//! One frame per (file, page index), shared by everything that reads the
//! file: read(2)/pread/readv copy out of it, mmap(2) and exec map it. Pages
//! stay after close and after the last unmap; memory pressure, a cap, or the
//! file going away is what frees them.
//!
//! IDENTITY. A file is a `key` the filesystem chooses: (mount, inode) for
//! f2fs (`f2fs_server::page_cache_key`), never 0. Rename does not change it;
//! hard links share it; the filesystem drops it (`drop_file`) before an
//! inode number can be reused.
//!
//! COHERENCY MODEL: write-through. Every change of a file's data runs under
//! the filesystem lock, and at the end of the request (its final no-I/O
//! round) the filesystem applies it to the cached pages as well:
//!   * write(2)/pwrite: `wt_update` — the cached pages of the
//!     written range get the new bytes in place, so MAP_SHARED and private
//!     mappings that still map the frame see the write, exactly as on Linux;
//!     `extend` zeroes the gap a write past EOF leaves in the old last page;
//!   * truncate: `truncate` frees the pages past the new end and zeroes the
//!     tail of the new last page; grow is `extend` + `note_size`;
//!   * an inode freed (last link and last opener gone): `drop_file`.
//! Invalidate-on-write was the alternative and is wrong here: without a
//! reverse map a mapped frame cannot be taken away from the processes that
//! map it, so dropping it from the cache would split the file into the
//! mapping's stale copy and the filesystem's new one. Updating the one frame
//! everyone maps keeps a single copy of the truth.
//!
//! FILLS. A miss inserts FILLING placeholders for the pages it will read
//! (`begin_fill`) before it asks the filesystem for the data, then publishes
//! the frames (`end_fill`). A write or truncate that meets a placeholder
//! marks it STALE and the fill discards that page: the read may predate the
//! change. Concurrent misses of the same page see the placeholder (`Busy`)
//! and wait for the one fill instead of reading the device again.
//!
//! SHARED MAPPINGS. A MAP_SHARED file mapping maps the cached frame itself,
//! read-only until its first write; the write fault marks the page DIRTY
//! (`mark_dirty`) and makes it writable. Dirty pages are never evicted and
//! are written back through the filesystem (`take_dirty_from` / `writeback_done`)
//! by msync, fsync/sync, and the background task once no mapping holds them.
//! Write-back write-protects the page in every mapping first (a walk of every
//! address space, `sched::wrprotect_cache_all`: there is no reverse map), so
//! a store after it faults and re-marks the page dirty, as on Linux.
//!
//! EVICTION: a clock over (key, page) order. Only clean, published pages no
//! one but the cache references (`pageref` count 1: no mapping, no reader
//! copying out of it) are candidates; a page referenced since the hand last
//! passed gets a second chance. Driven by
//!   * the cap (`pcache.max_mb`, default half of RAM) and the free-memory
//!     low watermark, checked before every fill (`make_room`);
//!   * the background task, polling the watermark;
//!   * the buddy allocator's failure path (`emergency_reclaim`): try-locks
//!     only, no heap traffic, so it is safe under any lock an allocating
//!     path may hold.
//!
//! `pcache=0` on the command line: read(2) bypasses the cache and pages
//! cached for mappings are dropped when the last mapping goes (the
//! behaviour before this lane), for A/B runs.
//!
//! Lock order: `CACHE` → `pageref` → buddy/slab. Nothing here is called with
//! `CACHE` held except those, and `CACHE` is never taken under them except
//! by the try-lock emergency path.

extern crate alloc;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::sync::atomic::{fence, AtomicU64, AtomicBool, AtomicU32, AtomicUsize, Ordering};
use spin::Mutex;
use crate::buddy::PAGE_SIZE;

const ST_FILLING: u8 = 0;
const ST_UPTODATE: u8 = 1;

/// Referenced since the clock hand last passed.
const F_REF: u8 = 1;
/// Written through a shared mapping; not written back yet.
const F_DIRTY: u8 = 2;
/// Has been mapped executable: a change needs I-cache maintenance.
const F_EXEC: u8 = 4;
/// FILLING only: the data being read is already out of date.
const F_STALE: u8 = 8;
/// Hint: handed to a mapping, not seen unmapped by the hand since.
const F_MAPPED: u8 = 16;
/// AArch64: instruction fetch sees the frame's bytes on every CPU (Linux's `PG_dcache_clean`). Set under the cache lock by
/// the first executable lookup, once the maintenance is complete; cleared by a store the kernel makes or lets through.
const F_ICLEAN: u8 = 32;

#[derive(Clone, Copy)]
struct Page {
    /// The frame (0: evicted by the emergency path, entry not yet purged,
    /// or a placeholder still being filled).
    phys: usize,
    token: u32,
    state: u8,
    flags: u8,
    /// Bumped by every `mark_dirty` (a store through a mapping after its
    /// PTE was read-only). Write-back records it when it takes the page and
    /// cleans the page only if it has not moved: no store was noticed after
    /// the page was write-protected for that write-back.
    seq: u16,
}

struct FileEnt {
    pages: BTreeMap<u64, Page>,
    size: u64,
    size_known: bool,
    /// Last name gone while still open: free the pages at the last close.
    orphan: bool,
    /// Live mapping-registry entries (`key_get`/`key_put`, pcache=0 only).
    users: u32,
    /// Readahead: page after the last fill, and the current window.
    ra_next: u64,
    ra_win: u32,
    /// Read-path readahead (separate from the mmap fault path's above).
    rd_next: u64,
    rd_win: u32,
    /// `monotonic` ns of the last relatime check that needed no update (0:
    /// due).
    atime_ok: u64,
    ndirty: u32,
    /// The cache is the file's only place (memfs, [`set_size_mem`]): a dirty page is its data and never leaves before it.
    mem: bool,
    /// [`WB_EPOCH`] when `ndirty` last went from 0 to 1: a write-back pass that began later (a higher
    /// epoch) has to look at the file, an earlier one does not.
    dirty_epoch: u64,
}

impl FileEnt {
    const fn new() -> Self {
        FileEnt { pages: BTreeMap::new(), size: 0, size_known: false, orphan: false, users: 0,
                  ra_next: u64::MAX, ra_win: 0, rd_next: u64::MAX, rd_win: 0, atime_ok: 0, ndirty: 0, mem: false, dirty_epoch: 0 }
    }
}

impl FileEnt {
    /// One more dirty page (cache lock held).
    fn note_dirty(&mut self) { self.note_dirty_n(1); }
    /// `n` more dirty pages (cache lock held).
    fn note_dirty_n(&mut self, n: usize) {
        if n == 0 { return; }
        if self.ndirty == 0 { self.dirty_epoch = WB_EPOCH.load(Ordering::SeqCst); }
        self.ndirty += n as u32;
        DIRTY.fetch_add(n, Ordering::Relaxed);
        if self.mem { MEM_DIRTY.fetch_add(n, Ordering::Relaxed); }
    }
    /// One dirty page less: written back, or gone (cache lock held).
    fn note_undirty(&mut self) {
        self.ndirty = self.ndirty.saturating_sub(1);
        DIRTY.fetch_sub(1, Ordering::Relaxed);
        if self.mem { MEM_DIRTY.fetch_sub(1, Ordering::Relaxed); }
    }
    /// What a lookup for a mapping notes at the page. Not in a file in memory: its pages are nearly all dirty, and
    /// [`reclaimable_pages`] would take each off twice for as long as the file lives.
    fn mapped_hint(&self) -> u8 { if self.mem { 0 } else { F_MAPPED } }
    /// Nothing here for reclaim: every page is dirty. Tells without a look at the pages.
    fn all_dirty(&self) -> bool { self.ndirty != 0 && self.ndirty as usize == self.pages.len() }
}

struct Cache {
    files: BTreeMap<u64, FileEnt>,
    /// Clock hand: (key, page index) where the next scan starts.
    hand: (u64, u64),
    next_token: u32,
    holds: [HoldEnt; HOLDS],
}

static CACHE: Mutex<Cache> = Mutex::new(Cache { files: BTreeMap::new(), hand: (0, 0), next_token: 1, holds: [HoldEnt::FREE; HOLDS] });

/// Pages that a fault waits for, see [`hold`].
const HOLDS: usize = 32;
/// A hold this old may be replaced: its thread was removed while it slept in the read.
const HOLD_NS: u64 = 30_000_000_000;

#[derive(Clone, Copy)]
struct HoldEnt {
    key: u64,
    pg: u64,
    /// `now_ns` when taken or last asked about.
    at: u64,
    /// 0: a free entry.
    id: u32,
    /// The page was in the cache since the hold began.
    seen: bool,
}

impl HoldEnt { const FREE: HoldEnt = HoldEnt { key: 0, pg: 0, at: 0, id: 0, seen: false }; }

/// Entries of `holds` in use, so that who finds none does not look at the table. Changed under the cache lock.
static NHOLDS: AtomicUsize = AtomicUsize::new(0);

/// Does a fault wait for this page? (cache lock held)
#[inline]
fn is_held(holds: &[HoldEnt; HOLDS], key: u64, pg: u64) -> bool {
    NHOLDS.load(Ordering::Relaxed) != 0 && holds.iter().any(|h| h.id != 0 && h.key == key && h.pg == pg)
}

/// A page that reclaim (`drop_caches`, a shortage) leaves in the cache, from the read that brings it in until the fault has mapped
/// it. Truncate and invalidation take it all the same: its data is out of date then. Release it with [`unhold`].
pub struct Hold { slot: usize, id: u32 }

/// Hold page `pg` of `key`, cached or not yet. None: all entries are in use.
pub fn hold(key: u64, pg: u64) -> Option<Hold> {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let now = crate::paging::tlbstat::now_ns();
    let mut c = cache_lock();
    let slot = c.holds.iter().position(|h| h.id == 0)
        .or_else(|| c.holds.iter().position(|h| now.saturating_sub(h.at) > HOLD_NS))?;
    let id = NEXT.fetch_add(1, Ordering::Relaxed).max(1);
    if c.holds[slot].id == 0 { NHOLDS.fetch_add(1, Ordering::Relaxed); }
    c.holds[slot] = HoldEnt { key, pg, at: now, id, seen: false };
    Some(Hold { slot, id })
}

/// Has the page been in the cache since the hold began? Also says that the holder is alive.
pub fn hold_seen(h: &Hold) -> bool {
    let now = crate::paging::tlbstat::now_ns();
    let mut c = cache_lock();
    let e = &mut c.holds[h.slot];
    // Someone else's meanwhile: this one was too old. Nothing is known then, which counts as seen.
    if e.id != h.id { return true; }
    e.at = now;
    e.seen
}

pub fn unhold(h: Hold) {
    let mut c = cache_lock();
    if c.holds[h.slot].id == h.id {
        c.holds[h.slot] = HoldEnt::FREE;
        NHOLDS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Published frames the cache holds.
/// CACHE lock acquisitions / those that found it held (/proc/pcache
/// `cache_lock_acq` / `cache_lock_contended`).
pub static LOCK_ACQ: AtomicUsize = AtomicUsize::new(0);
pub static LOCK_CONTENDED: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn cache_lock() -> spin::MutexGuard<'static, Cache> {
    LOCK_ACQ.fetch_add(1, Ordering::Relaxed);
    match CACHE.try_lock() {
        Some(g) => g,
        None => { LOCK_CONTENDED.fetch_add(1, Ordering::Relaxed); CACHE.lock() }
    }
}

static CACHED: AtomicUsize = AtomicUsize::new(0);
static DIRTY: AtomicUsize = AtomicUsize::new(0);
/// Those of [`DIRTY`] that are the data of a file in memory: used memory, but neither reclaim nor write-back can do anything
/// about them, so the cap and the write-back limits leave them out.
static MEM_DIRTY: AtomicUsize = AtomicUsize::new(0);
static FILLING: AtomicUsize = AtomicUsize::new(0);
static MAPPED: AtomicUsize = AtomicUsize::new(0);

/// Cumulative counters (pages unless noted).
pub struct Counters {
    pub hits: AtomicUsize,
    pub misses: AtomicUsize,
    pub readahead: AtomicUsize,
    pub evicted: AtomicUsize,
    pub emergency: AtomicUsize,
    pub waits: AtomicUsize,
    pub stale: AtomicUsize,
    pub wrote_through: AtomicUsize,
    pub written_back: AtomicUsize,
    pub bypass: AtomicUsize,
    pub fills: AtomicUsize,
}
pub static COUNTERS: Counters = Counters {
    hits: AtomicUsize::new(0), misses: AtomicUsize::new(0), readahead: AtomicUsize::new(0),
    evicted: AtomicUsize::new(0), emergency: AtomicUsize::new(0), waits: AtomicUsize::new(0),
    stale: AtomicUsize::new(0), wrote_through: AtomicUsize::new(0), written_back: AtomicUsize::new(0),
    bypass: AtomicUsize::new(0), fills: AtomicUsize::new(0),
};

#[inline]
fn bump(c: &AtomicUsize, n: usize) { if n != 0 { c.fetch_add(n, Ordering::Relaxed); } }

// ── configuration ─────────────────────────────────────────────────────────────

/// read(2) goes through the cache and pages outlive their mappings
/// (`pcache=0` clears it).
static READ_CACHE: AtomicBool = AtomicBool::new(true);
/// Cap in pages (0: half of RAM).
static CAP_PAGES: AtomicUsize = AtomicUsize::new(0);

/// Apply the command line: `pcache=0` turns the read cache off,
/// `pcache.max_mb=N` caps it.
pub fn configure(read_cache: bool, cap_mb: Option<u64>) {
    READ_CACHE.store(read_cache, Ordering::Relaxed);
    if let Some(mb) = cap_mb {
        CAP_PAGES.store(((mb as usize) << 20) / PAGE_SIZE, Ordering::Relaxed);
    }
}

pub fn read_cache_enabled() -> bool { READ_CACHE.load(Ordering::Relaxed) }

pub fn cap_pages() -> usize {
    match CAP_PAGES.load(Ordering::Relaxed) {
        0 => crate::buddy::total_pages() / 2,
        n => n,
    }
}

/// (low, high) free-page watermarks: under `low` the cache gives frames
/// back until `high` are free. Both sit above init's memory-pressure floor
/// (RAM/10), so the guard sees memory the cache could not give back.
pub fn watermarks() -> (usize, usize) {
    let total = crate::buddy::total_pages();
    (total / 8, total / 6)
}

/// Fills may not take free memory below this (they are then served
/// uncached): RAM/12, between the guard's floor and the low watermark.
fn hard_floor() -> usize { crate::buddy::total_pages() / 12 }

// ── statistics ────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Default)]
pub struct Stats {
    pub cached: usize,
    pub dirty: usize,
    pub mem: usize,
    pub filling: usize,
    pub mapped_hint: usize,
    pub files: usize,
    pub cap: usize,
    pub hits: usize,
    pub misses: usize,
    pub readahead: usize,
    pub evicted: usize,
    pub emergency: usize,
    pub waits: usize,
    pub stale: usize,
    pub wrote_through: usize,
    pub written_back: usize,
    pub bypass: usize,
    pub fills: usize,
}

/// Snapshot of the counters (no lock; `files` needs one and is a try).
pub fn stats() -> Stats {
    let c = &COUNTERS;
    Stats {
        cached: CACHED.load(Ordering::Relaxed),
        dirty: DIRTY.load(Ordering::Relaxed),
        mem: mem_pages(),
        filling: FILLING.load(Ordering::Relaxed),
        mapped_hint: MAPPED.load(Ordering::Relaxed),
        files: CACHE.try_lock().map_or(0, |c| c.files.len()),
        cap: cap_pages(),
        hits: c.hits.load(Ordering::Relaxed),
        misses: c.misses.load(Ordering::Relaxed),
        readahead: c.readahead.load(Ordering::Relaxed),
        evicted: c.evicted.load(Ordering::Relaxed),
        emergency: c.emergency.load(Ordering::Relaxed),
        waits: c.waits.load(Ordering::Relaxed),
        stale: c.stale.load(Ordering::Relaxed),
        wrote_through: c.wrote_through.load(Ordering::Relaxed),
        written_back: c.written_back.load(Ordering::Relaxed),
        bypass: c.bypass.load(Ordering::Relaxed),
        fills: c.fills.load(Ordering::Relaxed),
    }
}

/// Frames currently held by the cache.
pub fn cached_pages() -> usize { CACHED.load(Ordering::Relaxed) }

/// Pages held by block-device buffer caches (the f2fs server's `BlockCache`
/// chunks and slot tables; `Buffers:` in /proc/meminfo). They grow lazily, one
/// chunk at a time, when a mount touches more distinct blocks than it has
/// slots, and are never handed back: counting them keeps `MemFree + Cached +
/// Buffers` steady across that growth (lane memoneoff: a 256-page chunk plus
/// its slot table landing inside memtest's drift window read as a 288-page
/// loss).
static BUFFERS: AtomicUsize = AtomicUsize::new(0);
pub fn buffer_pages() -> usize { BUFFERS.load(Ordering::Relaxed) }
/// Adjust the buffer-cache page count by `delta` (negative when released).
pub fn buffer_account(delta: isize) {
    if delta >= 0 { BUFFERS.fetch_add(delta as usize, Ordering::Relaxed); }
    else { BUFFERS.fetch_sub(delta.unsigned_abs(), Ordering::Relaxed); }
}
/// Pages that write-back made clean and that no mapping held then: reclaim can take them.
static MADE_USABLE: AtomicUsize = AtomicUsize::new(0);
pub fn made_usable() -> usize { MADE_USABLE.load(Ordering::Relaxed) }
/// Changed pages that wait for their write-back. The data of files in memory is not among them ([`mem_pages`]).
pub fn dirty_pages() -> usize { DIRTY.load(Ordering::Relaxed).saturating_sub(MEM_DIRTY.load(Ordering::Relaxed)) }
/// Pages that hold the data of files in memory (memfs: tmpfs, memfd).
pub fn mem_pages() -> usize { MEM_DIRTY.load(Ordering::Relaxed) }
/// Pages with nothing to write back, mapped or not: more than these reclaim can never free.
pub fn clean_pages() -> usize { CACHED.load(Ordering::Relaxed).saturating_sub(DIRTY.load(Ordering::Relaxed)) }
/// Pages that count toward the cap, those being read included.
fn capped_pages() -> usize { (CACHED.load(Ordering::Relaxed) + FILLING.load(Ordering::Relaxed)).saturating_sub(mem_pages()) }

/// Pages the cache could give back now, as far as it knows without a scan:
/// clean published pages not believed mapped (for MemAvailable).
pub fn reclaimable_pages() -> usize {
    CACHED.load(Ordering::Relaxed)
        .saturating_sub(DIRTY.load(Ordering::Relaxed))
        .saturating_sub(MAPPED.load(Ordering::Relaxed))
}

/// Count the counters the old `/proc/kmemstat` line printed.
pub fn legacy_stats() -> (usize, usize, usize) {
    let c = &COUNTERS;
    (c.hits.load(Ordering::Relaxed), c.fills.load(Ordering::Relaxed),
     c.evicted.load(Ordering::Relaxed) + c.emergency.load(Ordering::Relaxed))
}

// ── helpers ───────────────────────────────────────────────────────────────────

/// Byte offset `off` as a page offset, if page-aligned.
pub fn pgoff_of(off: u64) -> Option<u64> {
    if off % PAGE_SIZE as u64 == 0 { Some(off / PAGE_SIZE as u64) } else { None }
}

fn note_gone(p: &Page, fe: &mut FileEnt) {
    if p.state == ST_UPTODATE && p.phys != 0 {
        CACHED.fetch_sub(1, Ordering::Relaxed);
        if p.flags & F_DIRTY != 0 { fe.note_undirty(); }
        if p.flags & F_MAPPED != 0 { MAPPED.fetch_sub(1, Ordering::Relaxed); }
    } else if p.state == ST_FILLING {
        FILLING.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Make the bytes of a frame that changed in place visible to instruction
/// fetch (AArch64; x86 keeps the I-cache coherent).
pub fn sync_icache(phys: usize, off: usize, len: usize) {
    clean_for_exec(phys, off, len);
    invalidate_icache();
}

/// First half of [`sync_icache`]: write the bytes back to where instruction fetch reads. After the last frame of a
/// batch, [`invalidate_icache`] once, before the first executable PTE of any of them.
#[allow(unused_variables)]
pub(crate) fn clean_for_exec(phys: usize, off: usize, len: usize) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        let base = crate::phys_to_virt(phys) + off;
        let mut line = base & !63;
        while line < base + len {
            core::arch::asm!("dc cvau, {}", in(reg) line);
            line += 64;
        }
    }
}

/// Drop the instruction caches of every CPU, once the cleans before it are done.
pub(crate) fn invalidate_icache() {
    #[cfg(target_arch = "aarch64")]
    unsafe { core::arch::asm!("dsb ish", "ic ialluis", "dsb ish", "isb"); }
}

/// How many pages were marked `F_EXEC` so far; changes under the cache lock.
static EXEC_MARKS: AtomicU64 = AtomicU64::new(0);

/// The page (of the locked cache) is about to be mapped executable for the first time, or again. Comes before
/// [`clean_first_exec`]: the count and the fence are visible before the first clean, so a writer whose bytes that clean
/// may have missed finds the count changed after its own fence ([`wt_run`]).
#[inline]
fn mark_exec(p: &mut Page) {
    if p.flags & F_EXEC != 0 { return; }
    p.flags |= F_EXEC;
    EXEC_MARKS.fetch_add(1, Ordering::Relaxed);
    fence(Ordering::SeqCst);
}

/// Frames that are mapped already are about to become executable (mprotect): `frames` names the page and the frame of each. Those
/// that are the cached page still are marked as in [`mark_exec`]; the others (a private copy, a truncated page) no write reaches.
/// The caller then cleans all of them, whatever `F_ICLEAN` says (the process may have stored through a mapping since), and
/// invalidates, before the first executable PTE.
///
/// No write can stay unseen by instruction fetch. One under the cache lock ([`write_copy`], [`write_with`]) and one that says
/// so under it after its copy ([`mark_dirty`]) comes either before the mark, then its bytes are there before the clean, or
/// after it, then it finds `F_EXEC` and synchronizes by itself. For one that copies with no lock ([`wt_run`]) the count and the
/// fences decide the same.
pub(crate) fn mark_exec_mapped(key: u64, frames: &[(u64, usize)]) {
    if key == 0 || frames.is_empty() { return; }
    let mut c = cache_lock();
    let Some(fe) = c.files.get_mut(&key) else { return };
    for &(pgoff, phys) in frames {
        if let Some(p) = fe.pages.get_mut(&pgoff).filter(|p| p.state == ST_UPTODATE && p.phys == phys) { mark_exec(p); }
    }
}

/// Bytes of the page (of the locked cache) changed in place: a page that is mapped executable, or was, is synchronized at once.
#[inline]
fn sync_if_exec(p: &Page, off: usize, len: usize) {
    if cfg!(target_arch = "aarch64") && p.flags & F_EXEC != 0 && len != 0 { sync_icache(p.phys, off, len); }
}

/// The page is about to be mapped executable: write its bytes back unless that was done before. True: the caller must
/// [`invalidate_icache`] before it drops the cache lock, so that whoever finds `F_ICLEAN` set may install an executable
/// PTE at once.
fn clean_first_exec(p: &mut Page) -> bool {
    if !cfg!(target_arch = "aarch64") || p.flags & F_ICLEAN != 0 { return false; }
    clean_for_exec(p.phys, 0, PAGE_SIZE);
    p.flags |= F_ICLEAN;
    true
}

/// Clean a freshly filled frame to the point of coherency, so a later
/// executable mapping of it (in any process) fetches these bytes.
#[allow(unused_variables)]
pub fn clean_dcache(virt: usize, len: usize) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        let mut line = virt & !63;
        while line < virt + len {
            core::arch::asm!("dc cvac, {}", in(reg) line);
            line += 64;
        }
        core::arch::asm!("dsb ish");
    }
}

// ── file-level state ──────────────────────────────────────────────────────────

/// The file's size, if the cache knows it (set by the filesystem).
pub fn file_size(key: u64) -> Option<u64> {
    let c = cache_lock();
    c.files.get(&key).filter(|f| f.size_known).map(|f| f.size)
}

/// The filesystem's word on the file's size (under its lock, from a request
/// that completes). Creates the entry: from now on every size change of the
/// file must reach `note_size`/`truncate`.
pub fn set_size(key: u64, size: u64) { set_size_as(key, size, false) }
/// [`set_size`] of a file whose only place is this cache.
pub fn set_size_mem(key: u64, size: u64) { set_size_as(key, size, true) }
fn set_size_as(key: u64, size: u64, mem: bool) {
    if key == 0 { return; }
    let mut c = cache_lock();
    let fe = c.files.entry(key).or_insert_with(FileEnt::new);
    // No page comes before the size is known, so none was counted the other way.
    if mem && fe.pages.is_empty() { fe.mem = true; }
    fe.size = size;
    fe.size_known = true;
}

/// Shrink counters, one per hash slot of the key: [`truncate`] and [`drop_file`] move the file's counter under the cache
/// lock, also when the cache does not track the file. Whoever wants to tell the cache a size it read without a lock that
/// keeps the file from shrinking samples the counter first ([`shrink_seq`]) and hands the sample in with the size: a
/// shrink that ran in between refuses it. Without that a reader could give the cache back the size from before a
/// truncate, and pages past the new end could be filled behind the truncate's walk (a mapping would then read zeros
/// there instead of getting SIGBUS). Linux has the mapping's invalidate lock for this.
static SHRINK_SEQ: [AtomicU32; SHRINK_SLOTS] = [const { AtomicU32::new(0) }; SHRINK_SLOTS];
const SHRINK_SLOTS: usize = 256;
fn shrink_slot(key: u64) -> &'static AtomicU32 {
    &SHRINK_SEQ[(key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as usize % SHRINK_SLOTS]
}

/// Sample for [`set_size_if`] / [`note_grown_if`]: take it before reading the size from the filesystem.
pub fn shrink_seq(key: u64) -> u32 { shrink_slot(key).load(Ordering::SeqCst) }

/// The file is (at least) `size` bytes long, read from the filesystem after `seq` was sampled: track the file with it,
/// or raise the known size to it. False: the file shrank meanwhile, nothing was changed; read the size again.
pub fn set_size_if(key: u64, size: u64, seq: u32) -> bool { set_size_if_as(key, size, seq, false) }
/// [`set_size_if`] of a file whose only place is this cache.
pub fn set_size_if_mem(key: u64, size: u64, seq: u32) -> bool { set_size_if_as(key, size, seq, true) }
fn set_size_if_as(key: u64, size: u64, seq: u32, mem: bool) -> bool {
    if key == 0 { return false; }
    let mut c = cache_lock();
    if shrink_slot(key).load(Ordering::SeqCst) != seq { return false; }
    let fe = c.files.entry(key).or_insert_with(FileEnt::new);
    if mem && fe.pages.is_empty() { fe.mem = true; }
    if !fe.size_known || fe.size < size { fe.size = size; }
    fe.size_known = true;
    true
}

/// [`set_size_if`] of a write that ended at `size`: only for a file the cache tracks already.
pub fn note_grown_if(key: u64, size: u64, seq: u32) -> bool {
    let mut c = cache_lock();
    if shrink_slot(key).load(Ordering::SeqCst) != seq { return false; }
    if let Some(fe) = c.files.get_mut(&key) {
        if fe.size_known && fe.size < size { fe.size = size; }
        fe.atime_ok = 0;
    }
    true
}

/// The file's size changed to `size` (no-op unless the cache tracks it).
pub fn note_size(key: u64, size: u64) {
    let mut c = cache_lock();
    if let Some(fe) = c.files.get_mut(&key) {
        if fe.size_known { fe.size = size; }
        fe.atime_ok = 0;
    }
}

/// The file's metadata changed in a way relatime looks at (ctime/mtime):
/// the next read checks atime again.
pub fn note_ctime(key: u64) {
    let mut c = cache_lock();
    if let Some(fe) = c.files.get_mut(&key) { fe.atime_ok = 0; }
}

/// relatime: does a read at `now` need the filesystem to look at atime?
/// `period` bounds how long a "no update needed" answer is trusted.
pub fn atime_due(key: u64, now: u64, period: u64) -> bool {
    let c = cache_lock();
    match c.files.get(&key) {
        Some(fe) => fe.atime_ok == 0 || now.saturating_sub(fe.atime_ok) >= period,
        None => true,
    }
}

/// The filesystem checked (and if needed updated) atime at `now`.
pub fn atime_checked(key: u64, now: u64) {
    let mut c = cache_lock();
    if let Some(fe) = c.files.get_mut(&key) { fe.atime_ok = now.max(1); }
}

/// The file's last name went while it was still open or mapped.
pub fn set_orphan(key: u64) {
    let mut c = cache_lock();
    if let Some(fe) = c.files.get_mut(&key) { fe.orphan = true; }
}

pub fn is_orphan(key: u64) -> bool {
    cache_lock().files.get(&key).map_or(false, |f| f.orphan)
}

/// Keys of orphaned files (background sweep).
pub fn orphans(out: &mut Vec<u64>) {
    let c = cache_lock();
    // Fallible: without memory the sweep is skipped. Missed keys are found by the next one.
    let n = c.files.values().filter(|fe| fe.orphan).count();
    if out.try_reserve(n).is_err() { return; }
    for (k, fe) in c.files.iter() { if fe.orphan { out.push(*k); } }
}

/// [`drop_file`] for every cached file whose key lies in `lo..=hi` (a whole mount's key range).
pub fn drop_range(lo: u64, hi: u64) {
    // One at a time, no list: an unmount must not fail for want of memory. Only forward, so it ends whatever is cached meanwhile.
    let mut from = lo;
    while from <= hi {
        let k = match cache_lock().files.range(from..=hi).next() { Some((&k, _)) => k, None => return };
        drop_file(k);
        from = match k.checked_add(1) { Some(n) => n, None => return };
    }
}

/// The first key from `from` on that the cache or a mapping knows.
pub fn next_key(from: u64) -> Option<u64> { cache_lock().files.range(from..).next().map(|(k, _)| *k) }

/// Forget the file: every cached page goes (frames a mapping still holds
/// stay with it, detached), dirty data included — the file is gone or its
/// identity is about to be reused. In-flight fills find no placeholder and
/// discard what they read. While the file is mapped its key stays known (`next_key`), with an entry that says nothing else.
pub fn drop_file(key: u64) { drop_file_as(key, false) }

/// [`drop_file`] for a file that may be as large as the memory: the CPU is given up now and then if the caller holds no lock.
/// The pages are known to nobody else, so the caller must be one that a kill waits for (`ksync::must_finish`).
pub fn drop_file_paced(key: u64) { drop_file_as(key, true) }

fn drop_file_as(key: u64, paced: bool) {
    if key == 0 { return; }
    // The owned page map is taken under the lock, which costs the same for every size, and walked after it is released.
    let old = {
        let mut c = cache_lock();
        shrink_slot(key).fetch_add(1, Ordering::SeqCst);
        let users = c.files.get(&key).map_or(0, |fe| fe.users);
        if users == 0 { c.files.remove(&key) } else { c.files.insert(key, FileEnt { users, ..FileEnt::new() }) }
    };
    let Some(fe) = old else { return };
    let mem = fe.mem as usize;
    // As `note_gone` for each page, with one change of every counter per batch. Until then the counters are too high, never
    // too low.
    let mut it = fe.pages.iter();
    loop {
        let (mut seen, mut cached, mut dirty, mut mapped, mut filling) = (0usize, 0usize, 0usize, 0usize, 0usize);
        for (_, p) in it.by_ref().take(crate::vmm::TEARDOWN_BATCH) {
            seen += 1;
            if p.state == ST_UPTODATE && p.phys != 0 {
                cached += 1;
                dirty += (p.flags & F_DIRTY != 0) as usize;
                mapped += (p.flags & F_MAPPED != 0) as usize;
                crate::pageref::unref_or_free(p.phys, 0);
            } else if p.state == ST_FILLING { filling += 1; }
        }
        for (c, n) in [(&CACHED, cached), (&MEM_DIRTY, dirty * mem), (&DIRTY, dirty), (&MAPPED, mapped), (&FILLING, filling)] {
            if n != 0 { c.fetch_sub(n, Ordering::Relaxed); }
        }
        if seen < crate::vmm::TEARDOWN_BATCH { return; }
        if paced { crate::vmm::teardown_resched(); }
    }
}

/// A mapping registry entry for `key` was created.
pub fn key_get(key: u64) {
    if key == 0 { return; }
    let mut c = cache_lock();
    c.files.entry(key).or_insert_with(FileEnt::new).users += 1;
}

/// Mapping registry entries of `key` (0: nothing maps the file).
pub fn users(key: u64) -> u32 {
    if key == 0 { return 0; }
    cache_lock().files.get(&key).map_or(0, |f| f.users)
}

/// A mapping registry entry for `key` went away. With `pcache=0` the last
/// one drops the file's pages (mapping-lifetime caching, as before).
pub fn key_put(key: u64) {
    if key == 0 { return; }
    let last = {
        let mut c = cache_lock();
        match c.files.get_mut(&key) {
            Some(fe) => {
                fe.users = fe.users.saturating_sub(1);
                let last = fe.users == 0;
                // What `drop_file` left.
                if last && !fe.size_known && fe.pages.is_empty() && !fe.orphan { c.files.remove(&key); }
                last
            }
            None => false,
        }
    };
    if last && !read_cache_enabled() { drop_file(key); }
}

// ── reads ─────────────────────────────────────────────────────────────────────

/// Result of [`pin_run`].
pub enum Run {
    /// This many frames, from the requested page on, were pinned.
    Hit(usize),
    /// The first page is not cached: fill it.
    Miss,
    /// The first page is being filled by someone else: wait and retry.
    Busy,
}

/// Pin up to `out.len()` consecutive cached pages of `key` starting at
/// `pgoff` (one `pageref` reference each, dropped with [`unpin`]), so they
/// can be copied out with no lock held.
pub fn pin_run(key: u64, pgoff: u64, out: &mut [usize]) -> Run {
    let t = crate::lockprof::t0();
    let mut c = cache_lock();
    let fe = match c.files.get_mut(&key) { Some(f) => f, None => return Run::Miss };
    let mut n = 0usize;
    let mut first_state = None;
    for (&pg, p) in fe.pages.range_mut(pgoff..) {
        if pg != pgoff + n as u64 || n == out.len() { break; }
        if n == 0 { first_state = Some(p.state); }
        if p.state != ST_UPTODATE || p.phys == 0 { break; }
        p.flags |= F_REF;
        out[n] = p.phys;
        n += 1;
    }
    if n == 0 {
        return if first_state == Some(ST_FILLING) { Run::Busy } else { Run::Miss };
    }
    crate::pageref::inc_many(&out[..n]);
    drop(c);
    crate::lockprof::done(crate::lockprof::S_PIN_RUN, t, n);
    bump(&COUNTERS.hits, n);
    Run::Hit(n)
}

/// Copy cached bytes of `key` from byte `pos` into the kernel buffer `out`, under the one cache
/// lock (no per-page reference is taken: a pin costs a PAGE_REFS tree insert and remove per page).
/// Stops at the first page that is not cached and up to date; returns the bytes copied. The caller
/// moves them on to the user with no lock held.
pub fn read_copy(key: u64, pos: u64, out: &mut [u8]) -> usize {
    let t = crate::lockprof::t0();
    let mut c = cache_lock();
    let fe = match c.files.get_mut(&key) { Some(f) => f, None => return 0 };
    let mut done = 0usize;
    let mut pg = pos / PAGE_SIZE as u64;
    let mut off = (pos % PAGE_SIZE as u64) as usize;
    let mut touched = 0usize;
    while done < out.len() {
        let p = match fe.pages.get_mut(&pg) { Some(p) if p.state == ST_UPTODATE && p.phys != 0 => p, _ => break };
        p.flags |= F_REF;
        let n = (PAGE_SIZE - off).min(out.len() - done);
        // SAFETY: `p.phys` is a live cache frame (the lock keeps it from being freed).
        unsafe { core::ptr::copy_nonoverlapping((crate::phys_to_virt(p.phys) + off) as *const u8, out.as_mut_ptr().add(done), n); }
        done += n; off = 0; pg += 1; touched += 1;
    }
    drop(c);
    crate::lockprof::done(crate::lockprof::S_READ_COPY, t, touched);
    if touched != 0 { bump(&COUNTERS.hits, touched); }
    done
}

/// Drop the references [`pin_run`]/[`pin_page`] took.
pub fn unpin(frames: &[usize]) {
    for &p in frames { crate::pageref::unref_or_free(p, 0); }
}

/// The cached, published frame for (`key`, `pgoff`), pinned, if any.
pub fn pin_page(key: u64, pgoff: u64) -> Option<usize> {
    let mut one = [0usize; 1];
    match pin_run(key, pgoff, &mut one) { Run::Hit(_) => Some(one[0]), _ => None }
}

/// Readahead: how many pages a miss at `pgoff` for a request of `req` pages
/// should fill (at most `max`). A miss right where the previous fill ended
/// doubles the window; any other miss starts again at `RA_INIT`.
pub fn ra_window(key: u64, pgoff: u64, req: usize, max: usize) -> usize {
    const RA_INIT: u32 = 16;
    let mut c = cache_lock();
    let fe = match c.files.get_mut(&key) { Some(f) => f, None => return req.max(1) };
    let seq = pgoff == fe.ra_next;
    let win = if seq { (fe.ra_win.saturating_mul(2)).max(RA_INIT) } else { RA_INIT };
    let win = (win as usize).min(max.max(1));
    fe.ra_win = win as u32;
    let n = req.max(win).min(max.max(req)).max(1);
    fe.ra_next = pgoff + n as u64;
    n
}

/// Read-path readahead, Linux style: the first read of a file (or the first after the state was
/// reset, or a seek) fills `get_init_ra_size(req)` pages (4x a small request, 2x a medium one, `max`
/// for a big one, at least 4); a miss right where the previous fill ended doubles the window.
/// The mmap fault path has its own state and sizing ([`ra_window`]).
pub fn ra_window_read(key: u64, pgoff: u64, req: usize, max: usize) -> usize {
    let mut c = cache_lock();
    let fe = match c.files.get_mut(&key) { Some(f) => f, None => return req.max(1) };
    let max = max.max(1);
    // Linux `page_cache_sync_ra`: a miss that neither starts the file nor continues the previous read is a random
    // read: fetch exactly the request ("as is"), no readahead, and forget the sequential state.
    if pgoff != 0 && pgoff != fe.rd_next {
        let n = req.max(1).min(max.max(req));
        fe.rd_win = 0;
        fe.rd_next = pgoff + n as u64;
        return n;
    }
    let win = if pgoff == fe.rd_next && fe.rd_win != 0 {
        (fe.rd_win as usize).saturating_mul(2).min(max)
    } else {
        let r = req.max(1).next_power_of_two();
        (if r <= max / 32 { r * 4 } else if r <= max / 4 { r * 2 } else { max }).max(4).min(max)
    };
    fe.rd_win = win as u32;
    let n = req.max(win).min(max.max(req)).max(1);
    fe.rd_next = pgoff + n as u64;
    n
}

/// Insert FILLING placeholders for up to `want` consecutive absent pages of
/// `key` from `pgoff` (stopping at the first page that is cached or being
/// filled, and at end of file). None if the file is not tracked or the
/// first page is not absent; else the fill's token and the page count.
pub fn begin_fill(key: u64, pgoff: u64, want: usize) -> Option<(u32, usize)> {
    let mut c = cache_lock();
    let token = c.next_token;
    c.next_token = c.next_token.wrapping_add(1).max(1);
    let fe = c.files.get_mut(&key)?;
    if !fe.size_known || fe.size == 0 { return None; }
    let last = (fe.size - 1) / PAGE_SIZE as u64;
    if want == 0 || pgoff > last { return None; }
    let end = last.min(pgoff.saturating_add(want as u64 - 1));
    // Up to the first page that is there (an entry that the emergency path emptied is not).
    let stop = fe.pages.range(pgoff..=end).find(|(_, p)| !(p.state == ST_UPTODATE && p.phys == 0)).map(|(&pg, _)| pg);
    let n = (stop.unwrap_or(end + 1) - pgoff) as usize;
    if n == 0 { return None; }
    for pg in pgoff..pgoff + n as u64 {
        fe.pages.insert(pg, Page { phys: 0, token, state: ST_FILLING, flags: 0, seq: 0 });
    }
    FILLING.fetch_add(n, Ordering::Relaxed);
    Some((token, n))
}

/// Publish the frames read for the fill `token` (one per placeholder from
/// `pgoff`; `valid` bytes of real data from the first). A placeholder that
/// went stale or away, and a page wholly past `valid`, discards its frame.
/// Every frame passed in is either taken by the cache or freed. Returns how
/// many were published.
pub fn end_fill(key: u64, token: u32, pgoff: u64, frames: &[usize], valid: usize) -> usize {
    publish_fill(key, token, pgoff, frames, valid, false).0
}

/// [`end_fill`] of pages that hold a writer's bytes: they are dirty from the moment they are published, so whoever drops clean
/// pages cannot take them in between. Returns the pages from the first on that are published and dirty; those after a rejected
/// one stay clean, the caller writes them again.
pub fn end_fill_dirty(key: u64, token: u32, pgoff: u64, frames: &[usize], valid: usize) -> usize {
    publish_fill(key, token, pgoff, frames, valid, true).1
}

/// (pages published, pages from the first on published dirty).
fn publish_fill(key: u64, token: u32, pgoff: u64, frames: &[usize], valid: usize, dirty: bool) -> (usize, usize) {
    let mut published = 0usize;
    let mut dirtied = 0usize;
    let mut stale = 0usize;
    // One lock hold per 64 frames, the rejected ones in a bit mask: nothing here needs memory.
    for (c64, chunk) in frames.chunks(64).enumerate() {
        let mut freed = u64::MAX; // rejected until its placeholder is found
        {
            let mut c = cache_lock();
            let c = &mut *c;
            match c.files.get_mut(&key) {
                None => {}
                Some(fe) => {
                    let held = NHOLDS.load(Ordering::Relaxed) != 0;
                    let first = pgoff + c64 as u64 * 64;
                    // `doomed`: the placeholder goes too.
                    let (mut doomed, mut took, mut fresh) = (0u64, 0usize, 0usize);
                    for (&pg, p) in fe.pages.range_mut(first..first + chunk.len() as u64) {
                        if p.state != ST_FILLING || p.token != token { continue; }
                        let j = (pg - first) as usize;
                        let i = c64 * 64 + j;
                        if p.flags & F_STALE != 0 || i * PAGE_SIZE >= valid {
                            if p.flags & F_STALE != 0 { stale += 1; }
                            doomed |= 1 << j;
                            continue;
                        }
                        p.phys = chunk[j];
                        p.state = ST_UPTODATE;
                        p.flags = F_REF;
                        took += 1;
                        freed &= !(1 << j);
                        if held {
                            for h in c.holds.iter_mut().filter(|h| h.id != 0 && h.key == key && h.pg == pg) { h.seen = true; }
                        }
                        if dirty && dirtied == i {
                            p.seq = p.seq.wrapping_add(1);
                            p.flags |= F_DIRTY;
                            dirtied += 1;
                            fresh += 1;
                        }
                    }
                    let gone = doomed.count_ones() as usize;
                    while doomed != 0 {
                        fe.pages.remove(&(first + doomed.trailing_zeros() as u64));
                        doomed &= doomed - 1;
                    }
                    // Counted under the lock: whoever drops a page next must find it counted.
                    if took + gone != 0 { FILLING.fetch_sub(took + gone, Ordering::Relaxed); }
                    if took != 0 { CACHED.fetch_add(took, Ordering::Relaxed); }
                    fe.note_dirty_n(fresh);
                    published += took;
                }
            }
        }
        if freed != 0 {
            for (j, &phys) in chunk.iter().enumerate() { if freed & (1 << j) != 0 { crate::buddy::free(phys, 0); } }
        }
    }
    bump(&COUNTERS.fills, published);
    bump(&COUNTERS.stale, stale);
    (published, dirtied)
}

/// Remove the placeholders of fill `token` for `n` pages from `pgoff` (the
/// read failed or was cut short).
pub fn abort_fill(key: u64, token: u32, pgoff: u64, n: usize) {
    let mut c = cache_lock();
    if let Some(fe) = c.files.get_mut(&key) {
        for i in 0..n as u64 {
            let ours = matches!(fe.pages.get(&(pgoff + i)),
                Some(p) if p.state == ST_FILLING && p.token == token);
            if ours {
                fe.pages.remove(&(pgoff + i));
                FILLING.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }
}

// ── mappings ──────────────────────────────────────────────────────────────────

/// The cached frame for (`key`, `pgoff`), with a new reference taken for
/// the caller's mapping. `exec`: the mapping is executable; the frame then needs no further cache maintenance before its
/// PTE is set.
pub fn lookup(key: u64, pgoff: u64, exec: bool) -> Option<usize> {
    if key == 0 { return None; }
    let t = crate::lockprof::t0();
    let mut c = cache_lock();
    let fe = c.files.get_mut(&key)?;
    let hint = fe.mapped_hint();
    let p = fe.pages.get_mut(&pgoff)?;
    if p.state != ST_UPTODATE || p.phys == 0 { return None; }
    if hint & !p.flags != 0 { MAPPED.fetch_add(1, Ordering::Relaxed); }
    p.flags |= F_REF | hint;
    if exec { mark_exec(p); }
    if exec && clean_first_exec(p) { invalidate_icache(); }
    let phys = p.phys;
    crate::pageref::inc(phys);
    drop(c);
    crate::lockprof::done(crate::lockprof::S_CACHE_HOLD, t, 1);
    crate::lockprof::done(crate::lockprof::S_LOOKUP, t, 1);
    bump(&COUNTERS.hits, 1);
    Some(phys)
}

/// The frames of the next cached pages of `key` from page `*from` on, holes left out, and `*from` moved behind them; how
/// many (0: no more). They are only named: no reference is taken.
pub fn frames_from(key: u64, from: &mut u64, out: &mut [usize]) -> usize {
    let c = cache_lock();
    let Some(fe) = c.files.get(&key) else { return 0 };
    let mut n = 0;
    for (&pg, p) in fe.pages.range(*from..).take(out.len()) {
        out[n] = p.phys;
        n += 1;
        *from = pg + 1;
    }
    n
}

/// [`lookup`] for up to `out.len()` consecutive pages from `pgoff`: one cache-lock hold and one
/// reference-table hold for the whole run. Returns how many frames were taken (each with a
/// reference for the caller's mapping); stops at the first page that is not cached and up to date.
pub fn lookup_run(key: u64, pgoff: u64, exec: bool, out: &mut [usize]) -> usize { run_of(key, pgoff, exec, false, out).0 }

/// [`lookup_run`] for a store into at most 64 pages: if every page found is dirty already, they are marked written again
/// ([`mark_dirty_run`]) and each has its bit in the second value. Otherwise that is 0, and the file system has to be asked.
pub fn lookup_run_store(key: u64, pgoff: u64, exec: bool, out: &mut [usize]) -> (usize, u64) {
    let (n, dirty) = run_of(key, pgoff, exec, true, out);
    (n, if dirty && n != 0 && n <= 64 { u64::MAX >> (64 - n) } else { 0 })
}

#[inline(always)]
fn run_of(key: u64, pgoff: u64, exec: bool, store: bool, out: &mut [usize]) -> (usize, bool) {
    if key == 0 || out.is_empty() { return (0, false); }
    let t = crate::lockprof::t0();
    let mut c = cache_lock();
    let fe = match c.files.get_mut(&key) { Some(f) => f, None => return (0, false) };
    let mut n = 0usize;
    let mut stale = false;
    let mut dirty = store;
    let mut mapped = 0usize;
    let hint = fe.mapped_hint();
    for (&pg, p) in fe.pages.range_mut(pgoff..) {
        if pg != pgoff + n as u64 || n == out.len() { break; }
        if p.state != ST_UPTODATE || p.phys == 0 { break; }
        mapped += (hint & !p.flags != 0) as usize;
        p.flags |= F_REF | hint;
        if exec { mark_exec(p); }
        if exec { stale |= clean_first_exec(p); }
        if store {
            // For a page that is not dirty the caller asks first, and then marks the whole run.
            if p.flags & F_DIRTY != 0 {
                p.seq = p.seq.wrapping_add(1);
                p.flags &= !F_ICLEAN;
                sync_if_exec(p, 0, PAGE_SIZE);
            } else { dirty = false; }
        }
        out[n] = p.phys;
        n += 1;
    }
    bump(&MAPPED, mapped);
    if stale { invalidate_icache(); }
    if n != 0 { crate::pageref::inc_many(&out[..n]); }
    drop(c);
    crate::lockprof::done(crate::lockprof::S_CACHE_HOLD, t, n);
    crate::lockprof::done(crate::lockprof::S_LOOKUP_RUN, t, n);
    if n != 0 { bump(&COUNTERS.hits, n); }
    (n, dirty)
}

/// A shared mapping is about to write (`key`, `pgoff`), or the kernel wrote into its pinned frame: it must be written
/// back, and instruction fetch must see what the kernel wrote. False if the page is not the cached frame `phys` (anymore).
pub fn mark_dirty(key: u64, pgoff: u64, phys: usize) -> bool {
    let mut c = cache_lock();
    let fe = match c.files.get_mut(&key) { Some(f) => f, None => return false };
    let p = match fe.pages.get_mut(&pgoff) { Some(p) => p, None => return false };
    if p.state != ST_UPTODATE || p.phys != phys { return false; }
    p.seq = p.seq.wrapping_add(1);
    p.flags &= !F_ICLEAN;
    sync_if_exec(p, 0, PAGE_SIZE);
    if p.flags & F_DIRTY == 0 {
        p.flags |= F_DIRTY;
        fe.note_dirty();
    }
    true
}

/// [`mark_dirty`] for the pages from `pgoff` on whose bit is set in `may` (`frames[i]`: the frame of page `pgoff + i`), in one
/// lock hold. Returns the bits of the pages that are dirty now; the others are not the cached frames (any more).
pub fn mark_dirty_run(key: u64, pgoff: u64, frames: &[usize], may: u64) -> u64 {
    if may == 0 || frames.is_empty() { return 0; }
    let mut c = cache_lock();
    let fe = match c.files.get_mut(&key) { Some(f) => f, None => return 0 };
    let n = frames.len().min(64);
    let (mut done, mut fresh) = (0u64, 0usize);
    for (&pg, p) in fe.pages.range_mut(pgoff..pgoff.saturating_add(n as u64)) {
        let i = (pg - pgoff) as usize;
        if may >> i & 1 == 0 || p.state != ST_UPTODATE || p.phys != frames[i] { continue; }
        p.seq = p.seq.wrapping_add(1);
        p.flags &= !F_ICLEAN;
        sync_if_exec(p, 0, PAGE_SIZE);
        if p.flags & F_DIRTY == 0 { p.flags |= F_DIRTY; fresh += 1; }
        done |= 1 << i;
    }
    fe.note_dirty_n(fresh);
    done
}

/// What [`mark_dirty_granted`] did.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Granted {
    /// The page is dirty: the store may go ahead.
    Dirtied,
    /// `phys` is no longer the cached frame (truncated, punched away or dropped): a store into it would be lost.
    Gone,
    /// The page was written back (or dropped and read again) since the stamp: `page_mkwrite` must be asked again.
    Stale,
}

/// Identity of the cached page (`key`, `pgoff`) while a sleeping `page_mkwrite` runs: it changes when the page is dirtied,
/// cleaned, or dropped and filled again. None: `phys` is not the cached frame.
pub fn page_stamp(key: u64, pgoff: u64, phys: usize) -> Option<u64> {
    let c = cache_lock();
    let p = c.files.get(&key)?.pages.get(&pgoff)?;
    if p.state != ST_UPTODATE || p.phys != phys { return None; }
    Some((p.token as u64) << 16 | p.seq as u64)
}

/// [`mark_dirty`] after a sleeping `page_mkwrite` that started when the page had `stamp`. The check and the dirtying are one
/// step under the cache lock: a page that went clean in between is not dirtied behind the filesystem's back. A page that is
/// dirty now has been through the filesystem (its own `page_mkwrite` or `write_begin`) and needs no second call.
pub fn mark_dirty_granted(key: u64, pgoff: u64, phys: usize, stamp: u64) -> Granted {
    let mut c = cache_lock();
    let fe = match c.files.get_mut(&key) { Some(f) => f, None => return Granted::Gone };
    let p = match fe.pages.get_mut(&pgoff) { Some(p) => p, None => return Granted::Gone };
    if p.state != ST_UPTODATE || p.phys != phys { return Granted::Gone; }
    let clean = p.flags & F_DIRTY == 0;
    if clean && (p.token as u64) << 16 | p.seq as u64 != stamp { return Granted::Stale; }
    p.seq = p.seq.wrapping_add(1);
    p.flags &= !F_ICLEAN;
    if clean {
        p.flags |= F_DIRTY;
        fe.note_dirty();
    }
    Granted::Dirtied
}

/// Write the kernel bytes `src` at offset `poff` of the cached, up-to-date page (`key`, `pgoff`) and
/// mark it dirty, all under the one cache lock (no pin). False: the page is not cached (or not up to
/// date): take the slow path.
pub fn write_copy(key: u64, pgoff: u64, poff: usize, src: &[u8]) -> bool {
    if poff + src.len() > PAGE_SIZE { return false; }
    let mut c = cache_lock();
    let fe = match c.files.get_mut(&key) { Some(f) => f, None => return false };
    let p = match fe.pages.get_mut(&pgoff) { Some(p) if p.state == ST_UPTODATE && p.phys != 0 => p, _ => return false };
    // SAFETY: `p.phys` is a live cache frame (the lock keeps it from being freed).
    unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), (crate::phys_to_virt(p.phys) + poff) as *mut u8, src.len()); }
    p.seq = p.seq.wrapping_add(1);
    p.flags &= !F_ICLEAN;
    sync_if_exec(p, poff, src.len());
    p.flags |= F_REF;
    if p.flags & F_DIRTY == 0 {
        p.flags |= F_DIRTY;
        fe.note_dirty();
    }
    true
}

/// [`write_copy`] whose bytes `copy` brings: it gets the address in the page, writes at most `len` bytes there and returns how many.
/// It runs under the cache lock: no page fault may be resolved in it. The page is dirty after it at a count of 0 too, as a few more
/// bytes than counted may be there. None: the page is not cached (or not up to date).
pub fn write_with(key: u64, pgoff: u64, poff: usize, len: usize, copy: impl FnOnce(*mut u8) -> usize) -> Option<usize> {
    if poff + len > PAGE_SIZE { return None; }
    let mut c = cache_lock();
    let fe = c.files.get_mut(&key)?;
    let p = match fe.pages.get_mut(&pgoff) { Some(p) if p.state == ST_UPTODATE && p.phys != 0 => p, _ => return None };
    let n = copy((crate::phys_to_virt(p.phys) + poff) as *mut u8);
    p.seq = p.seq.wrapping_add(1);
    p.flags &= !F_ICLEAN;
    sync_if_exec(p, poff, len);
    p.flags |= F_REF;
    if p.flags & F_DIRTY == 0 {
        p.flags |= F_DIRTY;
        fe.note_dirty();
    }
    Some(n)
}

/// Mark the cached page (`key`, `pgoff`) dirty whatever frame it is. False: not cached.
pub fn dirty_at(key: u64, pgoff: u64) -> bool {
    let mut c = cache_lock();
    let fe = match c.files.get_mut(&key) { Some(f) => f, None => return false };
    let p = match fe.pages.get_mut(&pgoff) { Some(p) if p.state == ST_UPTODATE && p.phys != 0 => p, _ => return false };
    p.seq = p.seq.wrapping_add(1);
    p.flags &= !F_ICLEAN;
    if p.flags & F_DIRTY == 0 {
        p.flags |= F_DIRTY;
        fe.note_dirty();
    }
    true
}

/// Mark `n` pages from `pgoff` on dirty in one lock hold, as far as they are the ones that fill `token` published with the caller's
/// bytes: a clean page can be dropped, and read in anew without them. Returns the pages dirtied, up to the first other one.
pub fn dirty_run(key: u64, pgoff: u64, n: usize, token: u32) -> usize {
    let mut c = cache_lock();
    let fe = match c.files.get_mut(&key) { Some(f) => f, None => return 0 };
    for i in 0..n {
        let p = match fe.pages.get_mut(&(pgoff + i as u64)) { Some(p) if p.state == ST_UPTODATE && p.phys != 0 && p.token == token => p, _ => return i };
        p.seq = p.seq.wrapping_add(1);
        p.flags &= !F_ICLEAN;
        if p.flags & F_DIRTY == 0 {
            p.flags |= F_DIRTY;
            fe.note_dirty();
        }
    }
    n
}

/// PTEs write-protected by write-back before it copied a mapped page
/// (`sched::wrprotect_cache_all`), for /proc/pcache `mkclean_ptes`.
pub static MKCLEAN_PTES: AtomicUsize = AtomicUsize::new(0);

/// A dirty page pinned for write-back (see [`take_dirty`]).
#[derive(Clone, Copy)]
pub struct DirtyPage {
    pub key: u64, pub pgoff: u64, pub phys: usize,
    /// The page's `seq` when taken (see [`writeback_done`]).
    pub seq: u16,
    /// A mapping held the frame when taken: its PTEs must be write-protected
    /// (`sched::wrprotect_cache_all`) before the data is copied.
    pub mapped: bool,
}

/// Counts write-back passes ([`wb_epoch_next`]).
static WB_EPOCH: AtomicU64 = AtomicU64::new(0);

/// A write-back pass begins: its number. Files that become dirty from now on are not older than it, so
/// [`take_dirty_from`] leaves them out.
pub fn wb_epoch_next() -> u64 { WB_EPOCH.fetch_add(1, Ordering::SeqCst) + 1 }

/// Where a write-back pass continues: see [`take_dirty_from`].
#[derive(Clone, Copy)]
pub struct DirtyScan {
    /// The next page to look at, and the page of that same file at which the pass stops in it.
    pub key: u64, pub pgoff: u64, pub end: u64,
    /// The last file of the pass.
    pub hi: u64,
    /// Also pages a mapping still holds.
    pub mapped: bool,
    /// The pass's [`wb_epoch_next`].
    pub epoch: u64,
}

/// [`take_dirty_with`] for a pass that must end while others keep dirtying pages: in (key, page) order from the
/// scan's position on, only files that were dirty before the pass began. A caller that continues behind the last
/// page it got sees every page that was dirty at the start, and none twice.
pub fn take_dirty_from(s: &DirtyScan, max: usize, out: &mut dyn FnMut(DirtyPage)) -> usize {
    if DIRTY.load(Ordering::Relaxed) == 0 || max == 0 || s.key > s.hi { return 0; }
    let mut n = 0usize;
    let c = cache_lock();
    for (&key, fe) in c.files.range(s.key..=s.hi) {
        if fe.ndirty == 0 || fe.dirty_epoch >= s.epoch { continue; }
        let (from, to) = if key == s.key { (s.pgoff, s.end) } else { (0, u64::MAX) };
        if from >= to { continue; }
        for (&pg, p) in fe.pages.range(from..to) {
            if p.state != ST_UPTODATE || p.phys == 0 || p.flags & F_DIRTY == 0 { continue; }
            let held = crate::pageref::get(p.phys) > 1;
            if !s.mapped && held { continue; }
            crate::pageref::inc(p.phys);
            out(DirtyPage { key, pgoff: pg, phys: p.phys, seq: p.seq, mapped: held });
            n += 1;
            if n >= max { return n; }
        }
    }
    n
}

/// Pin up to `max` dirty pages of the files with keys in `lo..=hi` for write-back and hand each to `out`
/// (called under the cache lock: it must only store it). Pages a mapping still holds are included only with
/// `mapped`. Allocates nothing and cannot fail, so fewer than `max` means there are no more.
pub fn take_dirty_with(lo: u64, hi: u64, mapped: bool, max: usize, out: &mut dyn FnMut(DirtyPage)) -> usize {
    if DIRTY.load(Ordering::Relaxed) == 0 || max == 0 { return 0; }
    let mut n = 0usize;
    let c = cache_lock();
    for (&key, fe) in c.files.range(lo..=hi) {
        if fe.ndirty == 0 { continue; }
        for (&pg, p) in fe.pages.iter() {
            if p.state != ST_UPTODATE || p.phys == 0 || p.flags & F_DIRTY == 0 { continue; }
            let held = crate::pageref::get(p.phys) > 1;
            if !mapped && held { continue; }
            crate::pageref::inc(p.phys);
            out(DirtyPage { key, pgoff: pg, phys: p.phys, seq: p.seq, mapped: held });
            n += 1;
            if n >= max { return n; }
        }
    }
    n
}

/// [`take_dirty_with`] into a `Vec` (tests; it grows under the cache lock, so not for write-back).
pub fn take_dirty(lo: u64, hi: u64, mapped: bool, max: usize, out: &mut Vec<DirtyPage>) {
    take_dirty_with(lo, hi, mapped, max.saturating_sub(out.len()), &mut |d| out.push(d));
}

/// Is `d` still the dirty cached page it was when taken? (Checked by the
/// filesystem under its lock right before it writes the page back: a file
/// freed meanwhile dropped its pages under that same lock.)
pub fn still_dirty(key: u64, pgoff: u64, phys: usize) -> bool {
    let c = cache_lock();
    c.files.get(&key).and_then(|f| f.pages.get(&pgoff))
        .map_or(false, |p| p.state == ST_UPTODATE && p.phys == phys && p.flags & F_DIRTY != 0)
}

/// The first dirty page of `key` from page `from` on. A page whose write-back has not finished counts.
pub fn first_dirty(key: u64, from: u64) -> Option<u64> {
    let c = cache_lock();
    let f = c.files.get(&key).filter(|f| f.ndirty != 0)?;
    f.pages.range(from..).find(|(_, p)| p.flags & F_DIRTY != 0).map(|(pg, _)| *pg)
}

/// Write-back of `d` finished (`ok`: the filesystem took the data). The
/// page is clean again unless a store was noticed since it was taken: every
/// mapping's PTE was write-protected before the copy (Linux's
/// `clear_page_dirty_for_io` + `page_mkclean`), so a later store faults and
/// bumps `seq` through `mark_dirty`. Unpins.
pub fn writeback_done(d: &DirtyPage, ok: bool) {
    let mut usable = false;
    {
        let mut c = cache_lock();
        if let Some(fe) = c.files.get_mut(&d.key) {
            if let Some(p) = fe.pages.get_mut(&d.pgoff) {
                // Two references: the cache's and this write-back's pin.
                if ok && p.phys == d.phys && p.flags & F_DIRTY != 0 && p.seq == d.seq {
                    p.flags &= !F_DIRTY;
                    p.seq = p.seq.wrapping_add(1); // a `page_mkwrite` in flight sees that the page went clean
                    usable = crate::pageref::get(p.phys) <= 2;
                    fe.note_undirty();
                }
            }
        }
    }
    if usable { MADE_USABLE.fetch_add(1, Ordering::Relaxed); }
    if ok { bump(&COUNTERS.written_back, 1); crate::memcg::page_written(d.phys); }
    crate::pageref::unref_or_free(d.phys, 0);
}

// ── writes ────────────────────────────────────────────────────────────────────

/// A cached page pinned for a write-through copy.
#[derive(Clone, Copy)]
struct Pinned { pgoff: u64, phys: usize, exec: bool }
/// Pages pinned per cache-lock hold.
const WT_RUN: usize = 32;

/// A write of `len` bytes at `pos` is being applied (filesystem lock held, final round): put the new bytes into the cached
/// pages it overlaps and doom fills of those pages in flight. `copy(at, dst, n)` copies `n` bytes that start `at` bytes
/// into the write to `dst`; it runs with the frame pinned and no lock held. Needs no memory: a write must not fail here.
pub fn wt_update(key: u64, pos: u64, len: usize, mut copy: impl FnMut(usize, *mut u8, usize)) {
    if len == 0 { return; }
    let first = pos / PAGE_SIZE as u64;
    // Most writes lie in one page: no table of `WT_RUN` pins to clear for them.
    if first == (pos + len as u64 - 1) / PAGE_SIZE as u64 { wt_run::<1>(key, pos, len, &mut copy) } else { wt_run::<WT_RUN>(key, pos, len, &mut copy) }
}

fn wt_run<const RUN: usize>(key: u64, pos: u64, len: usize, copy: &mut impl FnMut(usize, *mut u8, usize)) {
    let end = pos + len as u64;
    let last = (end - 1) / PAGE_SIZE as u64;
    let mut from = pos / PAGE_SIZE as u64;
    while from <= last {
        let mut pins = [Pinned { pgoff: 0, phys: 0, exec: false }; RUN];
        let (n, marks) = wt_pin(key, from, last, &mut pins);
        for p in &pins[..n] {
            let pstart = p.pgoff * PAGE_SIZE as u64;
            let lo = pos.max(pstart);
            let hi = end.min(pstart + PAGE_SIZE as u64);
            let (off, n) = ((lo - pstart) as usize, (hi - lo) as usize);
            copy((lo - pos) as usize, (crate::phys_to_virt(p.phys) + off) as *mut u8, n);
            // The new bytes must be visible to instruction fetch. A fault that made the page executable during the copy
            // synced only what had landed by then.
            if p.exec || (cfg!(target_arch = "aarch64") && marked_since(marks) && mapped_exec(key, p)) { sync_icache(p.phys, off, n); }
            crate::pageref::unref_or_free(p.phys, 0);
        }
        if n != 0 { bump(&COUNTERS.wrote_through, n); }
        if n < RUN { return; }
        from = pins[n - 1].pgoff + 1;
    }
}

/// Was any page marked executable since the count was `marks`? The fence puts the caller's stores to a page before the look:
/// either the clean of [`mark_exec`]'s caller saw them, or the count has changed here.
#[inline]
fn marked_since(marks: u64) -> bool {
    fence(Ordering::SeqCst);
    EXEC_MARKS.load(Ordering::Relaxed) != marks
}

/// Pin the first cached pages of `[first, last]`, as many as `out` holds; fewer: there are no more. Also `EXEC_MARKS` as it
/// was when their `exec` was read.
fn wt_pin<const RUN: usize>(key: u64, first: u64, last: u64, out: &mut [Pinned; RUN]) -> (usize, u64) {
    let mut c = cache_lock();
    let marks = EXEC_MARKS.load(Ordering::Relaxed);
    let fe = match c.files.get_mut(&key) { Some(f) => f, None => return (0, marks) };
    fe.atime_ok = 0;
    let mut phys = [0usize; RUN];
    let mut n = 0usize;
    for (&pg, p) in fe.pages.range_mut(first..=last) {
        if p.state == ST_FILLING { p.flags |= F_STALE; continue; }
        if p.phys == 0 { continue; }
        out[n] = Pinned { pgoff: pg, phys: p.phys, exec: p.flags & F_EXEC != 0 };
        phys[n] = p.phys;
        n += 1;
        if n == RUN { break; }
    }
    crate::pageref::inc_many(&phys[..n]);
    (n, marks)
}

/// Is the pinned frame still the cached page, and has it been mapped executable?
fn mapped_exec(key: u64, pin: &Pinned) -> bool {
    let c = cache_lock();
    c.files.get(&key).and_then(|f| f.pages.get(&pin.pgoff)).is_some_and(|p| p.phys == pin.phys && p.flags & F_EXEC != 0)
}

/// Zero `[from, upto)` of the cached page holding byte `from` (bytes past an
/// old end of file that a write or truncate now brings inside it). A fill
/// of that page in flight is doomed.
pub fn extend(key: u64, from: u64, upto: u64) {
    if upto <= from { return; }
    let pg = from / PAGE_SIZE as u64;
    let off = (from % PAGE_SIZE as u64) as usize;
    if off == 0 { return; } // the old end was page-aligned: nothing cached past it
    let end = ((upto - pg * PAGE_SIZE as u64) as usize).min(PAGE_SIZE);
    let mut c = cache_lock();
    let fe = match c.files.get_mut(&key) { Some(f) => f, None => return };
    fe.atime_ok = 0;
    if let Some(p) = fe.pages.get_mut(&pg) {
        if p.state == ST_FILLING { p.flags |= F_STALE; return; }
        if p.phys == 0 || end <= off { return; }
        unsafe { core::ptr::write_bytes((crate::phys_to_virt(p.phys) + off) as *mut u8, 0, end - off); }
        if p.flags & F_EXEC != 0 { sync_icache(p.phys, off, end - off); }
    }
}

/// Pages handled per lock hold by the range-drop walkers below: the batch lives on the stack, so
/// nothing allocated here grows with the file size.
const DROP_CHUNK: usize = 128;

/// Drop the cached pages `first..=last` of `key` in bounded chunks (cache_lock released between
/// them). A page being filled is doomed instead; with `keep_dirty` a dirty page stays.
fn drop_pages(key: u64, first: u64, last: u64, keep_dirty: bool) {
    let mut next = first;
    loop {
        let mut gone = [0usize; DROP_CHUNK];
        let mut n = 0usize;
        let done = {
            let mut c = cache_lock();
            let fe = match c.files.get_mut(&key) { Some(f) => f, None => return };
            let mut keys = [0u64; DROP_CHUNK];
            let mut nk = 0usize;
            for (k, _) in fe.pages.range(next..=last) {
                keys[nk] = *k;
                nk += 1;
                if nk == DROP_CHUNK { break; }
            }
            for &pg in &keys[..nk] {
                let p = *fe.pages.get(&pg).unwrap();
                if p.state == ST_FILLING { fe.pages.get_mut(&pg).unwrap().flags |= F_STALE; continue; }
                if keep_dirty && p.flags & F_DIRTY != 0 { continue; }
                fe.pages.remove(&pg);
                note_gone(&p, fe);
                if p.phys != 0 { gone[n] = p.phys; n += 1; }
            }
            if nk < DROP_CHUNK { true } else { next = keys[nk - 1] + 1; next > last }
        };
        for &phys in &gone[..n] { crate::pageref::unref_or_free(phys, 0); }
        if done { return; }
    }
}

/// The file was truncated to `size`: pages wholly past it go (dirty or not;
/// a mapping keeps its frame, detached), the tail of the new last page is
/// zeroed, fills of affected pages in flight are doomed.
///
/// The walk is one forward pass with the lock dropped between chunks. No page can appear past `size` behind it: the known
/// size is lowered first and `begin_fill` inserts nothing past it; it can rise again only through a writer or an extending
/// truncate, which the filesystem keeps out until this returns (f2fs: the mount lock, tmpfs: the inode's `io` lock, FUSE:
/// the inode gate), or through [`set_size_if`] / [`note_grown_if`], which refuse a size read before this call.
pub fn truncate(key: u64, size: u64) {
    {
        let mut c = cache_lock();
        shrink_slot(key).fetch_add(1, Ordering::SeqCst);
        let fe = match c.files.get_mut(&key) { Some(f) => f, None => return };
        if fe.size_known { fe.size = size; }
        fe.atime_ok = 0;
        let off = (size % PAGE_SIZE as u64) as usize;
        if off != 0 {
            if let Some(p) = fe.pages.get_mut(&(size / PAGE_SIZE as u64)) {
                if p.state == ST_FILLING {
                    p.flags |= F_STALE;
                } else if p.phys != 0 {
                    unsafe {
                        core::ptr::write_bytes((crate::phys_to_virt(p.phys) + off) as *mut u8, 0,
                                               PAGE_SIZE - off);
                    }
                    if p.flags & F_EXEC != 0 { sync_icache(p.phys, off, PAGE_SIZE - off); }
                }
            }
        }
    }
    let first_gone = (size + PAGE_SIZE as u64 - 1) / PAGE_SIZE as u64;
    drop_pages(key, first_gone, u64::MAX, false);
}

/// Dirty pages of the files with keys in `lo..=hi`.
pub fn dirty_in(lo: u64, hi: u64) -> usize {
    if DIRTY.load(Ordering::Relaxed) == 0 { return 0; }
    let c = cache_lock();
    c.files.range(lo..=hi).map(|(_, f)| f.ndirty as usize).sum()
}

/// Drop the pages `first..=last` of `key` (dirty or not; fills in flight are doomed), keeping the
/// file's entry: size, read-ahead state and users stay. A mapping keeps its frame, detached.
pub fn invalidate_range(key: u64, first: u64, last: u64) {
    {
        let mut c = cache_lock();
        let fe = match c.files.get_mut(&key) { Some(f) => f, None => return };
        fe.atime_ok = 0;
        if first == 0 { fe.rd_next = u64::MAX; fe.rd_win = 0; fe.ra_next = u64::MAX; fe.ra_win = 0; }
    }
    drop_pages(key, first, last, false);
}

/// Like [`invalidate_range`] but a dirty page stays (its data has not reached the filesystem yet).
pub fn invalidate_clean_range(key: u64, first: u64, last: u64) {
    {
        let mut c = cache_lock();
        let fe = match c.files.get_mut(&key) { Some(f) => f, None => return };
        fe.atime_ok = 0;
    }
    drop_pages(key, first, last, true);
}

/// The device has, or is about to get, new contents for the pages `first..=last` of `key`: drop the clean ones nobody else has a
/// reference to and doom fills in flight. How many cached pages are left, because a mapping, a pin or unwritten data needs them.
pub fn drop_unused_range(key: u64, first: u64, last: u64) -> usize {
    let (mut next, mut left) = (first, 0usize);
    while next <= last {
        let mut gone = [(0u64, 0usize); DROP_CHUNK];
        let (mut n, mut seen) = (0usize, 0usize);
        {
            let mut c = cache_lock();
            let Some(fe) = c.files.get_mut(&key) else { return left };
            fe.atime_ok = 0;
            for (&pg, p) in fe.pages.range_mut(next..=last).take(DROP_CHUNK) {
                seen += 1;
                next = pg + 1;
                if p.state == ST_FILLING { p.flags |= F_STALE; continue; }
                // (0: an entry whose frame is gone already)
                if p.phys != 0 && (p.flags & F_DIRTY != 0 || crate::pageref::get(p.phys) > 1) { left += 1; continue; }
                gone[n] = (pg, p.phys);
                n += 1;
            }
            for &(pg, _) in &gone[..n] {
                if let Some(p) = fe.pages.remove(&pg) { note_gone(&p, fe); }
            }
        }
        for &(_, phys) in &gone[..n] { if phys != 0 { crate::pageref::unref_or_free(phys, 0); } }
        if seen < DROP_CHUNK { break; }
    }
    left
}

// ── reclaim ───────────────────────────────────────────────────────────────────

static DRY: AtomicUsize = AtomicUsize::new(0);
const DRY_SKIP: usize = 1024;

/// Before a fill of `n` pages: keep the cache under its cap and free memory
/// above the low watermark, evicting as needed. False if the fill should be
/// served uncached instead (`over_cap_ok`: a mapping's fault, which must be
/// cached to share its frames, may exceed the cap and the hard floor).
pub fn make_room(n: usize, over_cap_ok: bool) -> bool {
    crate::memcg::make_cache_room(n);
    // A scan that freed nothing (every page dirty or pinned, e.g. tmpfs) lets the next DRY_SKIP pages
    // through unscanned; the reserve gate in the allocator still applies. Fault/write callers only.
    if over_cap_ok && DRY.load(Ordering::Relaxed) > 0 {
        let d = DRY.load(Ordering::Relaxed);
        DRY.store(d.saturating_sub(n), Ordering::Relaxed);
        return true;
    }
    let mut scanned = false;
    let mut freed = 0usize;
    let cap = cap_pages();
    let cached = capped_pages();
    if cached + n > cap {
        scanned = true; freed += reclaim_pages(cached + n - cap + 64);
    }
    let (low, high) = watermarks();
    let free = crate::buddy::free_pages();
    if free < low + n {
        scanned = true; freed += reclaim_pages((high + n).saturating_sub(free));
    }
    if over_cap_ok && scanned && freed == 0 { DRY.store(DRY_SKIP, Ordering::Relaxed); }
    // A fault must be cached (a shared mapping maps the cached frame
    // itself); only a failed frame allocation stops it.
    if over_cap_ok { return true; }
    let free = crate::buddy::free_pages();
    if free < hard_floor() + n { return false; }
    capped_pages() + n <= cap
}

/// Background/opportunistic: free memory under the low watermark or the
/// cache over its cap → evict back to the high watermark / the cap. Cheap
/// when neither holds (two atomic loads).
pub fn maybe_reclaim() {
    let (low, high) = watermarks();
    let cached = CACHED.load(Ordering::Relaxed).saturating_sub(mem_pages());
    if cached == 0 { return; }
    let free = crate::buddy::free_pages();
    let cap = cap_pages();
    let mut want = 0;
    if free < low { want = high - free; }
    if cached > cap { want = want.max(cached - cap); }
    if want != 0 { reclaim_pages(want); }
}

/// Clock eviction of up to `want` pages. Normal context only (it edits the
/// index, which allocates and frees heap memory). Returns pages freed.
pub fn reclaim_pages(want: usize) -> usize { reclaim_below(want, usize::MAX) }

/// As [`reclaim_pages`], but only pages below the physical address `limit`.
pub fn reclaim_below(want: usize, limit: usize) -> usize { reclaim_where(want, usize::MAX, |phys| phys < limit) }

/// As [`reclaim_pages`], looking at about `scan` pages at most; the next call goes on where this one stopped.
pub fn reclaim_scan(want: usize, scan: usize) -> usize { reclaim_where(want, scan, |_| true) }

/// As [`reclaim_pages`], but only pages charged to the cgroup `cg` or one below it, looking at `scan` pages at most.
pub fn reclaim_cgroup(cg: u16, want: usize, scan: usize) -> usize {
    reclaim_where(want, scan, |phys| crate::memcg::charged_below(phys, cg))
}

/// Clock eviction of pages at an address that `may` takes; `scan`: how many entries to look at.
fn reclaim_where(want: usize, scan: usize, may: impl Fn(usize) -> bool) -> usize {
    // Fixed-size batches on the stack (3 KiB of a 128 KiB kernel stack): this runs exactly when memory is
    // short, so it must not allocate.
    const BATCH: usize = 128;
    let mut freed = 0usize;
    // Scan budget: every entry twice (a referenced page gets one pass to
    // lose its bit, the next to go).
    let mut budget = (2 * (CACHED.load(Ordering::Relaxed) + FILLING.load(Ordering::Relaxed)) + BATCH).min(scan);
    let mut victims = FixedVec::<(u64, u64), BATCH>::new();
    let mut frames = FixedVec::<usize, BATCH>::new();
    while freed < want && budget > 0 {
        victims.clear();
        frames.clear();
        // Entries `emergency_reclaim` emptied: they are purged on the way, but are no page freed and nothing the budget knows
        // of (CACHED counts frames). Each goes at the first look, so they cannot keep the loop here.
        let (mut scanned, mut holes) = (0usize, 0usize);
        {
            let mut c = cache_lock();
            let c = &mut *c;
            if c.files.is_empty() { break; }
            let (mut hk, mut hp) = c.hand;
            let need = (want - freed).min(BATCH);
            let mut wraps = 0;
            loop {
                let k = match c.files.range(hk..).next() {
                    Some((k, _)) => *k,
                    None => {
                        wraps += 1;
                        if wraps > 1 { break; }
                        hk = 0; hp = 0;
                        continue;
                    }
                };
                if k != hk { hk = k; hp = 0; }
                let fe = c.files.get_mut(&k).unwrap();
                let orphan = fe.orphan;
                let mut stopped = None;
                // All dirty: nothing to take. So is a file in memory but for few pages: holes that were read. Not worth a look
                // at all its data each time.
                let clean = fe.pages.len().saturating_sub(fe.ndirty as usize);
                if fe.all_dirty() || (fe.mem && fe.ndirty != 0 && clean * 64 <= fe.pages.len()) { scanned += 1; hp = u64::MAX; }
                for (&pg, p) in fe.pages.range_mut(hp..) {
                    if scanned >= BATCH || victims.len() - holes >= need { stopped = Some(pg); break; }
                    scanned += 1;
                    if p.state != ST_UPTODATE { continue; }
                    if p.phys == 0 { victims.push((k, pg)); holes += 1; continue; }
                    if p.flags & F_DIRTY != 0 || !may(p.phys) { continue; }
                    if crate::pageref::get(p.phys) > 1 {
                        if p.flags & F_MAPPED == 0 {
                            p.flags |= F_MAPPED;
                            MAPPED.fetch_add(1, Ordering::Relaxed);
                        }
                        continue;
                    }
                    if p.flags & F_MAPPED != 0 {
                        p.flags &= !F_MAPPED;
                        MAPPED.fetch_sub(1, Ordering::Relaxed);
                    }
                    if p.flags & F_REF != 0 && !orphan {
                        p.flags &= !F_REF;
                        continue;
                    }
                    if is_held(&c.holds, k, pg) { continue; }
                    victims.push((k, pg));
                }
                if let Some(pg) = stopped { hp = pg; break; }
                // This file is done: on to the next key.
                match k.checked_add(1) {
                    Some(n) => { hk = n; hp = 0; }
                    None => { hk = 0; hp = 0; wraps += 1; if wraps > 1 { break; } }
                }
                if scanned >= BATCH || victims.len() - holes >= need { break; }
            }
            c.hand = (hk, hp);
            for &(k, pg) in victims.as_slice() {
                let fe = match c.files.get_mut(&k) { Some(f) => f, None => continue };
                if let Some(p) = fe.pages.remove(&pg) {
                    if p.phys != 0 {
                        CACHED.fetch_sub(1, Ordering::Relaxed);
                        frames.push(p.phys);
                    }
                }
                if fe.pages.is_empty() && fe.users == 0 { c.files.remove(&k); }
            }
        }
        budget = budget.saturating_sub(scanned - holes);
        for &phys in frames.as_slice() { crate::buddy::free(phys, 0); }
        freed += frames.len();
        bump(&COUNTERS.evicted, frames.len());
        if scanned == 0 { break; }
    }
    freed
}

/// A `Vec` with inline storage and a fixed capacity: `push` past it is a no-op (callers size
/// their batches to the capacity). No allocation.
struct FixedVec<T: Copy + Default, const N: usize> { a: [T; N], n: usize }
impl<T: Copy + Default, const N: usize> FixedVec<T, N> {
    fn new() -> Self { Self { a: [T::default(); N], n: 0 } }
    fn clear(&mut self) { self.n = 0; }
    fn len(&self) -> usize { self.n }
    fn push(&mut self, v: T) { if self.n < N { self.a[self.n] = v; self.n += 1; } }
    fn as_slice(&self) -> &[T] { &self.a[..self.n] }
}

/// Recursion guard for [`emergency_reclaim`].
static IN_EMERGENCY: AtomicBool = AtomicBool::new(false);
static EMERGENCY_HAND: AtomicU32 = AtomicU32::new(0);

/// The buddy allocator found no block: free up to `want` clean, unmapped
/// pages right now. Callable from any context with any lock held: it only
/// try-locks the cache and the refcount table, allocates nothing and frees
/// no heap memory (an evicted entry keeps its slot with `phys = 0` until
/// the background task purges it). Returns pages freed.
pub fn emergency_reclaim(want: usize) -> usize {
    extern "C" {
        fn arch_interrupt_save() -> usize;
        fn arch_interrupt_restore(flags: usize);
    }
    if CACHED.load(Ordering::Relaxed) == 0 { return 0; }
    if IN_EMERGENCY.swap(true, Ordering::Acquire) { return 0; }
    // Never be preempted holding the cache lock (an allocation may come
    // from a context that runs with interrupts on).
    let irq = unsafe { arch_interrupt_save() };
    let mut freed = 0usize;
    if let Some(mut c) = CACHE.try_lock() {
        let c = &mut *c;
        // Start at a rotating file so repeated emergencies spread out.
        let skip = EMERGENCY_HAND.fetch_add(1, Ordering::Relaxed) as usize % c.files.len().max(1);
        let n_files = c.files.len();
        let mut scanned = 0usize;
        // Sweep 0 spares pages referenced since the clock last passed (a
        // fill just published, about to be mapped by the fault that read
        // it); sweep 1 takes any clean unmapped page. Each sweep starts at
        // the rotating file and wraps.
        for pass in 0..4 {
            let spare_ref = pass < 2;
            let first_half = pass % 2 == 0;
            for (&key, fe) in c.files.iter_mut().skip(if first_half { skip } else { 0 })
                .take(if first_half { n_files } else { skip })
            {
                if scanned >= 1 << 18 { break; }
                if fe.all_dirty() { scanned += 1; continue; }
                for (&pg, p) in fe.pages.iter_mut() {
                    if freed >= want || scanned >= 1 << 18 { break; }
                    scanned += 1;
                    if p.state != ST_UPTODATE || p.phys == 0 || p.flags & F_DIRTY != 0 { continue; }
                    if spare_ref && p.flags & F_REF != 0 { continue; }
                    match crate::pageref::try_get(p.phys) {
                        Some(1) => {}
                        _ => continue,
                    }
                    if is_held(&c.holds, key, pg) { continue; }
                    if p.flags & F_MAPPED != 0 {
                        p.flags &= !F_MAPPED;
                        MAPPED.fetch_sub(1, Ordering::Relaxed);
                    }
                    let phys = p.phys;
                    p.phys = 0;
                    CACHED.fetch_sub(1, Ordering::Relaxed);
                    crate::buddy::free(phys, 0);
                    freed += 1;
                }
                if freed >= want { break; }
            }
            if freed >= want { break; }
        }
    }
    unsafe { arch_interrupt_restore(irq); }
    IN_EMERGENCY.store(false, Ordering::Release);
    bump(&COUNTERS.emergency, freed);
    bump(&HOLES, freed);
    freed
}

/// Entries the emergency path emptied (`phys = 0`) and `purge` has not
/// removed yet.
static HOLES: AtomicUsize = AtomicUsize::new(0);

/// Background housekeeping: drop the entries the emergency path emptied.
pub fn purge() {
    if HOLES.swap(0, Ordering::Relaxed) == 0 { return; }
    let mut c = cache_lock();
    // In place (no key list): removing never allocates, so this works with no free memory.
    for (_, fe) in c.files.iter_mut() {
        fe.pages.retain(|_, p| !(p.state == ST_UPTODATE && p.phys == 0));
    }
}
