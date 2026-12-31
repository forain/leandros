//! Slab allocator — fixed-size object caches backed by the buddy allocator.
//!
//! Design: one `Cache` per size class (16..=4096, power-of-two).  Each cache
//! keeps a doubly-linked free list threaded through its free slots (next at
//! word 0, prev at word 1 — hence no 8-byte class: 8-byte requests use the
//! 16-byte class) and a per-page count of live objects in a side table
//! indexed by page frame number. When a cache is exhausted a buddy page is
//! split into slots and pushed onto the list; when a page's last object is
//! freed and the class already holds `EMPTY_RESERVE` empty pages, the page's
//! slots are unlinked (O(1) each, thanks to the back links) and the page goes
//! back to the buddy allocator. Until 2026-09-26 no page ever went back, so
//! every burst of kernel allocations (a greeter chain's death: ~1.5 pages)
//! stayed charged to the slab for the rest of the boot.
//!
//! For requests larger than PAGE_SIZE the buddy allocator is used directly.
//!
//! Analogues: Linux SLUB (mm/slub.c) — its per-slab `inuse` and
//! `min_partial` reserve.

use spin::Mutex;
use crate::buddy;

const PAGE_SIZE: usize = buddy::PAGE_SIZE;

// ── Size classes ──────────────────────────────────────────────────────────────

const SIZE_CLASSES: [usize; 9] = [16, 32, 64, 128, 256, 512, 1024, 2048, 4096];
const NUM_CLASSES:  usize = SIZE_CLASSES.len();

/// Empty pages each class keeps instead of returning them, so an alloc/free
/// ping-pong at a page boundary does not hit the buddy allocator every time.
const EMPTY_RESERVE: usize = 4;

// ── Per-page live-object counts ───────────────────────────────────────────────
//
// One u16 per physical page (from address 0 up to the buddy allocator's
// PHYS_END), set up by `init`: 2 bytes per 4 KiB page, 0.05 % of RAM. Only
// slab pages' entries are ever non-zero. Accessed only with `CACHES` held.
static INUSE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static INUSE_PAGES: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// The live-object counter of the page holding HHDM address `virt`, or null
/// if there is no table (then nothing is ever reclaimed).
#[inline]
fn inuse_slot(virt: usize) -> *mut u16 {
    let base = INUSE.load(Ordering::Relaxed);
    if base == 0 { return core::ptr::null_mut(); }
    let pfn = crate::direct_to_phys(virt) / PAGE_SIZE;
    if pfn >= INUSE_PAGES.load(Ordering::Relaxed) { return core::ptr::null_mut(); }
    (base + pfn * 2) as *mut u16
}

// ── Per-class cache ───────────────────────────────────────────────────────────

struct Cache {
    obj_size:  usize,
    /// HHDM address of the first free slot, or 0.
    free_head: usize,
    /// Pages of this class with no live object (all slots on the list).
    empty_pages: usize,
}

#[inline] unsafe fn next_of(slot: usize) -> usize { *(slot as *const usize) }
#[inline] unsafe fn set_next(slot: usize, v: usize) { *(slot as *mut usize) = v; }
#[inline] unsafe fn set_prev(slot: usize, v: usize) { *((slot + 8) as *mut usize) = v; }
#[inline] unsafe fn prev_of(slot: usize) -> usize { *((slot + 8) as *const usize) }

impl Cache {
    const fn new(obj_size: usize) -> Self {
        Self { obj_size, free_head: 0, empty_pages: 0 }
    }

    unsafe fn push(&mut self, slot: usize) {
        set_next(slot, self.free_head);
        set_prev(slot, 0);
        if self.free_head != 0 { set_prev(self.free_head, slot); }
        self.free_head = slot;
    }

    unsafe fn unlink(&mut self, slot: usize) {
        let n = next_of(slot);
        let p = prev_of(slot);
        if p != 0 { set_next(p, n); } else { self.free_head = n; }
        if n != 0 { set_prev(n, p); }
    }

    /// Slice a freshly-allocated buddy page into `obj_size` chunks and push
    /// them onto the free list.  Returns `false` on OOM, and when only the last part of the reserve is left (`dip`).
    #[inline(never)]
    fn refill(&mut self) -> bool {
        if buddy::kernel_low() { return false; }
        self.refill_low()
    }

    /// [`Cache::refill`] that may take the last page.
    #[inline(never)]
    fn refill_low(&mut self) -> bool {
        match buddy::alloc(0) {
            Some(p) => { self.refill_with(p); true }
            None    => false,
        }
    }

    /// `refill` with the page `phys` (order 0) already in hand (the nofail pool gives one).
    #[inline(never)]
    fn refill_with(&mut self, phys: usize) {
        if let Some(i) = size_class_idx(self.obj_size) {
            CLASS_PAGES[i].fetch_add(1, Ordering::Relaxed);
        }
        let virt = crate::phys_to_virt(phys);
        let c = inuse_slot(virt);
        if !c.is_null() { unsafe { *c = 0; } }
        self.empty_pages += 1;
        let n = PAGE_SIZE / self.obj_size;
        // Pushed highest-first so the list hands the page out in address order.
        for k in (0..n).rev() {
            unsafe { self.push(virt + k * self.obj_size); }
        }
    }

    fn alloc(&mut self) -> Option<*mut u8> {
        if self.free_head == 0 && !self.refill() {
            return None;
        }
        let slot = self.free_head;
        unsafe { self.unlink(slot); }
        let c = inuse_slot(slot);
        if !c.is_null() {
            unsafe {
                if *c == 0 { self.empty_pages = self.empty_pages.saturating_sub(1); }
                *c += 1;
            }
        }
        Some(slot as *mut u8)
    }

    fn free(&mut self, ptr: *mut u8) {
        let slot = ptr as usize;
        unsafe { self.push(slot); }
        let c = inuse_slot(slot);
        if c.is_null() { return; }
        unsafe {
            if *c == 0 { return; } // not a counted page: never reclaim it
            *c -= 1;
            if *c != 0 { return; }
        }
        self.empty_pages += 1;
        if self.empty_pages <= EMPTY_RESERVE { return; }
        // Past the reserve: every slot of this page is on the list now.
        // Unlink them all and give the page back.
        let page = slot & !(PAGE_SIZE - 1);
        let n = PAGE_SIZE / self.obj_size;
        for k in 0..n {
            unsafe { self.unlink(page + k * self.obj_size); }
        }
        self.empty_pages -= 1;
        if let Some(i) = size_class_idx(self.obj_size) {
            CLASS_PAGES[i].fetch_sub(1, Ordering::Relaxed);
        }
        RECLAIMED_PAGES.fetch_add(1, Ordering::Relaxed);
        buddy::free(crate::direct_to_phys(page), 0);
    }
}

// ── Global cache table ────────────────────────────────────────────────────────

struct CacheTable([Cache; NUM_CLASSES]);
unsafe impl Send for CacheTable {}
unsafe impl Sync for CacheTable {}

/// `stop.test_hold=heap`: per-CPU magazines off (every allocation needs the
/// global caches), then take the global caches' lock for good.
pub fn test_hold() {
    mag_disable();
    core::mem::forget(CACHES.lock());
}

static CACHES: Mutex<CacheTable> = Mutex::new(CacheTable([
    Cache::new(16),   Cache::new(32),   Cache::new(64),
    Cache::new(128),  Cache::new(256),  Cache::new(512),  Cache::new(1024),
    Cache::new(2048), Cache::new(4096),
]));

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Index into `SIZE_CLASSES` for the smallest class that fits `size`.
fn size_class_idx(size: usize) -> Option<usize> {
    SIZE_CLASSES.iter().position(|&s| size <= s)
}

/// Compute the buddy order needed to cover `pages` pages.
///
/// Returns `None` when `pages` exceeds the maximum buddy allocation
/// (`2^(MAX_ORDER-1)` pages = 4 MiB).  Callers that ignore this and
/// proceed would get a silently under-sized allocation — a buffer overrun
/// waiting to happen.
fn pages_to_order(pages: usize) -> Option<usize> {
    let max_pages = 1usize << (buddy::MAX_ORDER - 1);
    if pages > max_pages { return None; }
    let mut order = 0;
    let mut cap   = 1usize;
    while cap < pages { cap <<= 1; order += 1; }
    Some(order)
}

// ── Accounting ────────────────────────────────────────────────────────────────
//
// Live objects per exact size (8-byte granularity up to 4096; larger requests
// by page count up to 1024 pages, the rest lumped), plus pages each class
// currently owns (live objects + free slots + up to EMPTY_RESERVE empty
// pages) and the pages returned to the buddy so far. A leak shows as
// `LIVE_BY_SIZE` growing at one size across identical workloads, which names
// the type far better than a class does. Read by `/proc/kmemstat`.

use core::sync::atomic::{AtomicUsize, AtomicIsize, Ordering};
const SMALL_BUCKETS: usize = 4096 / 8 + 1;
const LARGE_BUCKETS: usize = 1025;
/// Per-CPU live-object counters (a global counter was one shared line written by every alloc and free
/// on every CPU). `account` bumps the calling CPU's copy; the census sums them (a CPU's copy can go
/// negative: it freed what another CPU allocated).
#[repr(align(128))]
struct Acct {
    by_size: [AtomicIsize; SMALL_BUCKETS],
    class_live: [AtomicIsize; NUM_CLASSES],
}
const ACCT_CPUS: usize = 64;
static ACCT: [Acct; ACCT_CPUS] = [const { Acct {
    by_size: [const { AtomicIsize::new(0) }; SMALL_BUCKETS],
    class_live: [const { AtomicIsize::new(0) }; NUM_CLASSES],
} }; ACCT_CPUS];
static LIVE_BY_PAGES: [AtomicIsize; LARGE_BUCKETS] = [const { AtomicIsize::new(0) }; LARGE_BUCKETS];
static CLASS_PAGES: [AtomicUsize; NUM_CLASSES] = [const { AtomicUsize::new(0) }; NUM_CLASSES];
static RECLAIMED_PAGES: AtomicUsize = AtomicUsize::new(0);

/// Empty slab pages given back to the buddy allocator since boot.
pub fn reclaimed_pages() -> usize { RECLAIMED_PAGES.load(Ordering::Relaxed) }

#[inline]
fn acct_cpu() -> usize {
    if !MAG_READY.load(Ordering::Relaxed) { return 0; }
    let c = unsafe { arch_cpu_id() };
    if c < ACCT_CPUS { c } else { 0 }
}

fn account(size: usize, delta: isize) {
    if size <= 4096 {
        let a = &ACCT[acct_cpu()];
        // Plain load + store, not an RMW: the cell is this CPU's own (an interrupt allocating between the
        // two would lose one count of a diagnostic census, never corrupt anything).
        let c = &a.by_size[(size + 7) / 8];
        c.store(c.load(Ordering::Relaxed).wrapping_add(delta), Ordering::Relaxed);
        if let Some(i) = size_class_idx(size) {
            let c = &a.class_live[i];
            c.store(c.load(Ordering::Relaxed).wrapping_add(delta), Ordering::Relaxed);
        }
    } else {
        let pages = (size + PAGE_SIZE - 1) / PAGE_SIZE;
        LIVE_BY_PAGES[pages.min(LARGE_BUCKETS - 1)].fetch_add(delta, Ordering::Relaxed);
    }
}

/// `emit(class_size, pages_owned, live_objects)` per size class.
pub fn class_census(emit: &mut dyn FnMut(usize, usize, isize)) {
    for i in 0..NUM_CLASSES {
        let live: isize = ACCT.iter().map(|a| a.class_live[i].load(Ordering::Relaxed)).sum();
        emit(SIZE_CLASSES[i], CLASS_PAGES[i].load(Ordering::Relaxed), live);
    }
}

/// `emit(size_upper_bytes, live_objects)` for every exact-size bucket with a
/// live object; sizes > 4096 are reported as `pages * 4096` (the last bucket
/// is "1024 pages or more").
pub fn size_census(emit: &mut dyn FnMut(usize, isize)) {
    for i in 1..SMALL_BUCKETS {
        let n: isize = ACCT.iter().map(|a| a.by_size[i].load(Ordering::Relaxed)).sum();
        if n != 0 { emit(i * 8, n); }
    }
    for p in 1..LARGE_BUCKETS {
        let n = LIVE_BY_PAGES[p].load(Ordering::Relaxed);
        if n != 0 { emit(p * PAGE_SIZE, n); }
    }
}

// ── Per-CPU magazines ─────────────────────────────────────────────────────────
//
// Every small allocation used to take the one `CACHES` lock: a cache line written by every CPU on every
// alloc and free (cross-L3 it cost ~0.8 us of a 1.8 us syscall). Each CPU now keeps a small stack of free
// objects per class; the global lock is taken once per half magazine. Like the buddy allocator's per-CPU
// lists, a slot is guarded by its own `busy` flag taken with a try-lock: an interrupt that allocates while
// the interrupted code holds the slot, or a thread that migrated mid-operation, uses the global path.
// Objects parked here still count as live in their page's `INUSE` entry, so their pages are not reclaimed
// until the magazine is drained (`mag_drain_all`, run when the buddy allocator runs dry).

const MAG_CPUS: usize = 64;
const MAG_MAX: usize = 32;
/// Magazine capacity per class (16 B .. 4 KiB): big classes park fewer objects.
const MAG_CAP: [usize; NUM_CLASSES] = [32, 32, 32, 32, 32, 16, 16, 8, 8];

struct MagData { n: [usize; NUM_CLASSES], objs: [[usize; MAG_MAX]; NUM_CLASSES] }

#[repr(align(128))]
struct Mag {
    busy: core::sync::atomic::AtomicBool,
    d: core::cell::UnsafeCell<MagData>,
}
unsafe impl Sync for Mag {}

static MAGS: [Mag; MAG_CPUS] = [const { Mag {
    busy: core::sync::atomic::AtomicBool::new(false),
    d: core::cell::UnsafeCell::new(MagData { n: [0; NUM_CLASSES], objs: [[0; MAG_MAX]; NUM_CLASSES] }),
} }; MAG_CPUS];
/// Set once every CPU's id is valid (the scheduler is online); `mm.mag=0` switches back to the global path.
static MAG_READY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static MAG_OFF: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
extern "C" { fn arch_cpu_id() -> usize; }

/// Start using the per-CPU magazines. Call once, when the scheduler goes online.
pub fn mag_enable() { MAG_READY.store(true, Ordering::Release); }
/// `mm.mag=0`: the global caches only (A/B switch).
pub fn mag_disable() { MAG_OFF.store(true, Ordering::Release); mag_drain_all(); }

#[inline]
fn mag_take() -> Option<&'static Mag> {
    if !MAG_READY.load(Ordering::Relaxed) || MAG_OFF.load(Ordering::Relaxed) { return None; }
    let c = unsafe { arch_cpu_id() };
    if c >= MAG_CPUS { return None; }
    let m = &MAGS[c];
    if m.busy.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() { Some(m) } else { None }
}

#[inline]
fn mag_put(m: &Mag) { m.busy.store(false, Ordering::Release); }

/// One object of class `idx` from this CPU's magazine (refilled half full from the global cache when
/// empty). `None`: no slot available or the cache is out of memory; the caller takes the global path.
fn mag_alloc(idx: usize) -> Option<*mut u8> {
    let m = mag_take()?;
    let d = unsafe { &mut *m.d.get() };
    if d.n[idx] == 0 {
        let mut c = CACHES.lock();
        while d.n[idx] < MAG_CAP[idx] / 2 {
            match c.0[idx].alloc() {
                Some(p) => { d.objs[idx][d.n[idx]] = p as usize; d.n[idx] += 1; }
                None => break,
            }
        }
    }
    let r = if d.n[idx] > 0 { d.n[idx] -= 1; Some(d.objs[idx][d.n[idx]] as *mut u8) } else { None };
    mag_put(m);
    r
}

/// Park `ptr` in this CPU's magazine (draining half of it to the global cache when full).
/// `false`: no slot available; the caller frees to the global cache.
fn mag_free(idx: usize, ptr: *mut u8) -> bool {
    let Some(m) = mag_take() else { return false };
    let d = unsafe { &mut *m.d.get() };
    if d.n[idx] >= MAG_CAP[idx] {
        let mut c = CACHES.lock();
        while d.n[idx] > MAG_CAP[idx] / 2 {
            d.n[idx] -= 1;
            c.0[idx].free(d.objs[idx][d.n[idx]] as *mut u8);
        }
    }
    d.objs[idx][d.n[idx]] = ptr as usize;
    d.n[idx] += 1;
    mag_put(m);
    true
}

/// Return every CPU's parked objects to the global caches (slots in use right now are skipped). Never
/// blocks on `CACHES` (the buddy allocator calls this from its failure path, possibly from a slab refill).
pub fn mag_drain_all() {
    for m in MAGS.iter() {
        if m.busy.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() { continue; }
        let d = unsafe { &mut *m.d.get() };
        if let Some(mut c) = CACHES.try_lock() {
            for idx in 0..NUM_CLASSES {
                while d.n[idx] > 0 { d.n[idx] -= 1; c.0[idx].free(d.objs[idx][d.n[idx]] as *mut u8); }
            }
        }
        mag_put(m);
    }
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Set up the per-page live-object table (caches fill lazily on first
/// allocation). Called once from `mm::init_with_map`, after the buddy
/// allocator and before the first heap allocation.
pub fn init() {
    let n = buddy::phys_end() / PAGE_SIZE;
    if n == 0 { return; }
    let pages = (n * 2 + PAGE_SIZE - 1) / PAGE_SIZE;
    let mut order = 0; while (1usize << order) < pages { order += 1; }
    let phys = match buddy::alloc(order) { Some(p) => p, None => return };
    let virt = crate::phys_to_virt(phys);
    unsafe { core::ptr::write_bytes(virt as *mut u8, 0, n * 2); }
    INUSE_PAGES.store(n, Ordering::Relaxed);
    INUSE.store(virt, Ordering::Release);
}

/// Allocate `size` bytes, from the last part of the reserve too.  Returns `None` on OOM.
///
/// For `size == 0` a dangling non-null pointer is returned (matches the
/// Rust allocator contract for zero-sized types).
pub fn alloc(size: usize) -> Option<*mut u8> {
    if size == 0 {
        return Some(core::ptr::NonNull::dangling().as_ptr());
    }
    alloc_gated(size).or_else(|| dip(size))
}

/// [`alloc`] that leaves the last part of the reserve alone ([`buddy::kernel_low`]).
fn alloc_gated(size: usize) -> Option<*mut u8> {
    let r = alloc_inner(size);
    if r.is_some() { account(size, 1); }
    r
}

#[inline(always)]
fn alloc_class(idx: usize) -> Option<*mut u8> { mag_alloc(idx).or_else(|| CACHES.lock().0[idx].alloc()) }

/// Allocate `size` bytes without regard to the reserve: for callers that cannot wait, and for those that waited in vain.
#[cold]
#[inline(never)]
fn dip(size: usize) -> Option<*mut u8> {
    let r = match size_class_idx(size) {
        Some(idx) => {
            let mut g = CACHES.lock();
            let c = &mut g.0[idx];
            if c.free_head == 0 && !c.refill_low() { return None; }
            c.alloc()
        }
        None => buddy::alloc(pages_to_order(size.div_ceil(PAGE_SIZE))?).map(|p| crate::phys_to_virt(p) as *mut u8),
    };
    if r.is_some() { account(size, 1); SLOW_DIPS.fetch_add(1, Ordering::Relaxed); }
    r
}

fn alloc_inner(size: usize) -> Option<*mut u8> {
    match size_class_idx(size) {
        Some(idx) => alloc_class(idx),
        None => {
            // Larger than the biggest class: round up to pages, use buddy.
            let pages = (size + PAGE_SIZE - 1) / PAGE_SIZE;
            let order = pages_to_order(pages)?; // None → OOM (too large)
            if buddy::kernel_low() { return None; }
            buddy::alloc(order).map(|p| crate::phys_to_virt(p) as *mut u8)
        }
    }
}

/// Non-blocking `alloc`: `None` if the slab lock is busy right now (or OOM).
/// Only size classes (<= 4 KiB) are served; larger sizes return `None`.
pub fn try_alloc(size: usize) -> Option<*mut u8> {
    if size == 0 { return Some(core::ptr::NonNull::dangling().as_ptr()); }
    let idx = size_class_idx(size)?;
    let r = match mag_alloc(idx) {
        Some(p) => Some(p),
        None => {
            let mut g = CACHES.try_lock()?;
            let c = &mut g.0[idx];
            if c.free_head == 0 && !c.refill_low() { return None; }
            c.alloc()
        }
    };
    if r.is_some() { account(size, 1); }
    r
}

/// Return `ptr` to its slab cache.
///
/// # Safety
/// `ptr` must have been returned by `slab::alloc` with the same `size`.
pub unsafe fn free(ptr: *mut u8, size: usize) {
    if size == 0 || ptr.is_null() { return; }
    account(size, -1);
    match size_class_idx(size) {
        Some(idx) => { if !mag_free(idx, ptr) { CACHES.lock().0[idx].free(ptr) } }
        // Scattered pages: `vheap` keeps its own count.
        None if crate::vheap::in_window(ptr as usize) => { account(size, 1); crate::vheap::free(ptr, size) }
        None => {
            let pages = (size + PAGE_SIZE - 1) / PAGE_SIZE;
            if let Some(order) = pages_to_order(pages) {
                buddy::free(crate::direct_to_phys(ptr as usize), order);
            }
        }
    }
}

// ── Global Allocator Interface ───────────────────────────────────────────────

pub struct SlabAllocator;

unsafe impl core::alloc::GlobalAlloc for SlabAllocator {
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        // The background page-cache task has a reserve: it frees the memory everybody else waits for.
        if let Some(p) = crate::failinj::bg_alloc(layout.size(), layout.align()) { return p; }
        // Hard-IRQ context: the atomic pool first (never blocks), then the
        // ordinary path as before if the pool cannot serve it.
        if crate::atomic_pool::in_irq_context() {
            if let Some(p) = crate::atomic_pool::alloc(layout.size(), layout.align()) {
                return p;
            }
            IRQ_HEAP.fetch_add(1, Ordering::Relaxed);
        }
        // Test-only (mm.failinj=1): a large heap request fails like exhausted memory.
        if layout.size() >= 65536 && crate::failinj::fail(crate::failinj::HEAP) { return core::ptr::null_mut(); }
        // Injected failures (`kmem.failinj`) return here, before the allocator is even asked, and a
        // buddy-order injection is recognised in `slow_path`: like Linux's failslab, an injected failure
        // skips reclaim, the retry loop and the OOM killer, so the injection stays a faithful "the
        // allocation failed" and the callers' error paths are what get exercised.
        if let Some(p) = crate::kfail::injected(layout.size()) { return p; }
        // One look at the size decides: a small request does nothing for the sake of the large ones.
        let Some(idx) = size_class_idx(layout.size()) else { return alloc_large(layout) };
        match alloc_class(idx) {
            Some(p) => { account(layout.size(), 1); p }
            None => slow_path(layout.size(), layout.align() <= PAGE_SIZE),
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: core::alloc::Layout) {
        if crate::atomic_pool::owns(ptr) {
            crate::atomic_pool::free(ptr);
            return;
        }
        free(ptr, layout.size())
    }
}

/// Heap requests of interrupt handlers that the atomic pool did not serve. Each takes locks the interrupted code may hold.
static IRQ_HEAP: AtomicUsize = AtomicUsize::new(0);
pub fn irq_heap_requests() -> usize { IRQ_HEAP.load(Ordering::Relaxed) }

/// A request above the size classes: a contiguous block if there is one, else scattered pages (`vheap`). No reclaim and no wait
/// for a contiguous block before that; then the slow path.
#[inline(never)]
fn alloc_large(layout: core::alloc::Layout) -> *mut u8 {
    try_large(layout).or_else(|| alloc_gated(layout.size())).unwrap_or_else(|| slow_path(layout.size(), layout.align() <= PAGE_SIZE))
}

fn try_large(layout: core::alloc::Layout) -> Option<*mut u8> {
    let size = layout.size();
    let order = pages_to_order(size.div_ceil(PAGE_SIZE))?;
    // Injected failures and probes of the slow path are about contiguous blocks (except the ones for this path).
    let kf = crate::kfail::large(order);
    if kf == crate::kfail::Large::Contiguous || buddy::kernel_low() { return None; }
    if kf == crate::kfail::Large::Usual {
        if let Some(p) = buddy::try_alloc(order) {
            account(size, 1);
            return Some(crate::phys_to_virt(p) as *mut u8);
        }
    }
    if layout.align() > PAGE_SIZE { return None; }
    crate::vheap::alloc(size)
}

/// The slow path's last look at the reserve: [`dip`], then single pages where they will do.
#[cold]
#[inline(never)]
fn dip_large(size: usize, order: usize, scatter: bool) -> Option<*mut u8> { dip(size).or_else(|| scattered(size, order, scatter)) }

#[cold]
#[inline(never)]
fn scattered(size: usize, order: usize, scatter: bool) -> Option<*mut u8> {
    if scatter && order > 0 && crate::kfail::large(order) != crate::kfail::Large::Contiguous { crate::vheap::alloc(size) } else { None }
}

/// May the running task wait for memory or for other CPUs? (`false` before the scheduler runs.)
pub(crate) fn may_wait() -> bool {
    let h = SLOW_HOOKS.load(Ordering::Acquire);
    !h.is_null() && unsafe { ((*h).can_wait)() }
}

// ── Allocation slow path (lane kallocpol, oomaudit 2.3) ──────────────────────
//
// `GlobalAlloc::alloc` reaches `slow_path` only after `alloc()` returned `None`; the fast path above is
// unchanged. The infallible `Vec`/`Box`/`String` sites cannot take a null, so a null here is a kernel
// panic. Linux's rule (`__alloc_pages_slowpath`): a small (order <= PAGE_ALLOC_COSTLY_ORDER = 3)
// allocation made in a context that may sleep does not fail while progress is still possible, and a
// costly one is never worth an OOM kill (killing a process does not defragment memory).
//
// * small + sleepable: loop { emergency reclaim; drain the per-CPU slab magazines; `on_oom` (the OOM
//   killer picks a victim, or says one is already dying); yield; retry } until success, no victim
//   left, or `SLOW_LIMIT_NS`. Each round sleeps ~1 ms.
// * large (order > 3): one retry after reclaim, then null. No OOM kill.
// * atomic context (IRQ, any spin lock, preemption off, ...): never waits, never kills; the atomic pool
//   was already tried first in hard IRQ; null.
//
// Locks reachable from here (all taken only when `can_sleep()` holds, which excludes every spin
// lock, KSpinLock, irq-save section, lockwatch lock and the address-space busy flag of the caller, so
// none of them can be held already):
//   `pagecache::emergency_reclaim`: IN_EMERGENCY flag (swap, not a lock) and CACHE via `try_lock` with
//     IRQs saved; allocates nothing; the frames go to `buddy::free` (zone locks, leaf).
//   `mag_drain_all`: each magazine's `busy` flag (CAS, skipped when taken) and CACHES via `try_lock`.
//   `on_oom` (sched::oom::on_kalloc_oom): RUN_QUEUE, EXIT_LOG, EXE_PATHS (spin locks, leaves), a foreign
//     address space's busy flag (nothing parks while it is set), and `deliver_signal_process` (RUN_QUEUE).
//     It takes no sleeping mutex, so a sleeping lock the caller holds (vfs/fscore/f2fs mounts, an inode
//     mutex) can never be re-acquired by the OOM path: no self-deadlock.
// The heavier `shrink::shrink_all` is deliberately NOT called: the f2fs shrinker takes the sleeping
// F2FS_MOUNTS lock, which the allocating caller may hold.
//
// Recursion: anything the slow path allocates itself (the OOM report, signal delivery) re-enters
// `GlobalAlloc::alloc`; that nested call is detected per task (`IN_SLOW`, keyed by task id so a
// migration across `yield` does not matter), runs one allocation-free reclaim and one retry, then
// returns null: depth is bounded to 1 and it never loops.
//
// Deadlock bound (the caller holds a sleeping mutex M that the victim V needs in order to exit): V
// cannot finish while we wait, and we cannot release M. `on_oom` waits for one victim at most
// `GRACE_NS` (3 s) and never picks the same process twice, and the whole loop ends at
// `SLOW_LIMIT_NS`; the end of the wait is the null the caller would have got immediately before this
// change. So the worst case is a bounded delay followed by the old behaviour, never a hang. The
// SIGKILL is asynchronous (nothing exits inside the allocator). When the victim is the current task it
// cannot exit before this allocation ends, so `on_oom` moves on to the next candidate after 0.5 s: one more
// process killed is better than a null in an infallible `Vec`, which is a kernel panic.

/// Hooks installed by the layer above (`mm` cannot depend on `sched`). All must be callable from any
/// sleepable task context.
pub struct SlowHooks {
    /// The running task may wait here (`sched::kalloc_can_wait`).
    pub can_wait: fn() -> bool,
    /// A non-zero id of the running task (thread id).
    pub task_id: fn() -> usize,
    /// `sched::oom::on_kalloc_oom(order, frag)`: false = no victim left and nothing to wait for. `frag`: memory is free but no
    /// block of the order came for too long; kill although memory is not short.
    pub on_oom: fn(order: usize, frag: bool) -> bool,
    /// Sleep about a millisecond (the victim needs the CPU to exit).
    pub pause: fn(),
    /// Entering (true) / leaving (false) code that must run to completion even if the task's group is killed.
    pub hold: fn(bool),
    pub now_ns: fn() -> u64,
    /// The running task may use the last part of the reserve without waiting (`sched::kalloc_may_dip`).
    pub may_dip: fn() -> bool,
    /// The running task is being killed (`sched::killunwind::dying`).
    pub dying: fn() -> bool,
}

/// Is the running task being killed? What it still allocates it needs to reach its end.
#[cold]
pub(crate) fn task_dying() -> bool {
    let h = SLOW_HOOKS.load(Ordering::Acquire);
    // SAFETY: set once, to a static.
    !h.is_null() && !crate::atomic_pool::in_irq_context() && unsafe { ((*h).dying)() }
}

static SLOW_HOOKS: core::sync::atomic::AtomicPtr<SlowHooks> = core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());
/// Install the slow-path hooks (once, when the scheduler is online). Until then the slow path is a plain null.
pub fn set_slow_hooks(h: &'static SlowHooks) { SLOW_HOOKS.store(h as *const _ as *mut _, Ordering::Release); }

/// Longest one allocation waits for memory in total.
const SLOW_LIMIT_NS: u64 = 10_000_000_000;
/// A nofail wait for a block of order 1..=3 in fragmented memory this long is treated as a shortage (OOM kill, then panic).
/// The same time after which an ordinary allocation gives up (Linux kills after a few failed rounds of compaction, well below
/// that). The waiting task holds its file system's lock, so everybody else who writes there waits too: far below the 120 s of
/// a hung task, and longer than two victims need to give their memory back (`sched::oom`: 3 s each), because it is also the
/// least time between two such kills.
const NOFAIL_FRAG_LIMIT_NS: u64 = SLOW_LIMIT_NS;
/// Rounds after which a failure with memory above the reserve (fragmentation or a lost race, nothing to
/// kill for) gives up.
const BACK_ROUNDS: u32 = 4;
/// Highest order that is "too small to fail" (Linux PAGE_ALLOC_COSTLY_ORDER).
const COSTLY_ORDER: usize = 3;

const SLOW_SLOTS: usize = 64;
static IN_SLOW: [AtomicUsize; SLOW_SLOTS] = [const { AtomicUsize::new(0) }; SLOW_SLOTS];
/// `kmem.failinj=1` + `slow 0` (mm/src/kfail.rs): the old behaviour, for the test's negative control.
pub static SLOW_OFF: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static SLOW_ATOMIC: AtomicUsize = AtomicUsize::new(0);
static SLOW_ENTERED: AtomicUsize = AtomicUsize::new(0);
static SLOW_RETRIES: AtomicUsize = AtomicUsize::new(0);
static SLOW_RECOVERED: AtomicUsize = AtomicUsize::new(0);
static SLOW_NULL: AtomicUsize = AtomicUsize::new(0);
static SLOW_DIPS: AtomicUsize = AtomicUsize::new(0);
/// `[entered, retry rounds, recovered, null returned, refused: the context may not wait, served from the last part of the
/// reserve]` since boot. Counted in the slow path only.
pub fn slow_stats() -> [usize; 6] {
    [SLOW_ENTERED.load(Ordering::Relaxed), SLOW_RETRIES.load(Ordering::Relaxed),
     SLOW_RECOVERED.load(Ordering::Relaxed), SLOW_NULL.load(Ordering::Relaxed),
     SLOW_ATOMIC.load(Ordering::Relaxed), SLOW_DIPS.load(Ordering::Relaxed)]
}

enum Enter { Marked(usize), Nested, Full }
/// Mark task `id` as inside the slow path. Only the task itself adds or removes its id.
fn slow_enter(id: usize) -> Enter {
    if IN_SLOW.iter().any(|s| s.load(Ordering::Relaxed) == id) { return Enter::Nested; }
    for (i, s) in IN_SLOW.iter().enumerate() {
        if s.compare_exchange(0, id, Ordering::AcqRel, Ordering::Relaxed).is_ok() { return Enter::Marked(i); }
    }
    Enter::Full
}

/// `scatter`: scattered pages (`vheap`) will do; the caller hands the memory out as a heap block, not to the page allocator.
#[cold]
#[inline(never)]
fn slow_path(size: usize, scatter: bool) -> *mut u8 {
    let null = core::ptr::null_mut();
    let order = if size_class_idx(size).is_some() { 0 }
        else { match pages_to_order((size + PAGE_SIZE - 1) / PAGE_SIZE) { Some(o) => o, None => return null } };
    // An injected buddy-order failure is a simulated failure: report it as is.
    // `pages` refuses single pages too, but a small request nobody guards is served: its caller could not take the null.
    if crate::kfail::order_injected(order) && !nofail::covers_heap(size) {
        return if order <= COSTLY_ORDER { crate::kfail::let_through(|| alloc(size)).unwrap_or(null) } else { null };
    }
    let h = SLOW_HOOKS.load(Ordering::Acquire);
    if h.is_null() { return dip_large(size, order, scatter).unwrap_or(null); }
    let h = unsafe { &*h };
    if SLOW_OFF.load(Ordering::Relaxed) { return dip_large(size, order, scatter).unwrap_or(null); }
    // Who cannot wait, or gives memory back when it gets some, has the last part of the reserve.
    let can_wait = (h.can_wait)();
    if !can_wait || (h.may_dip)() || (order <= COSTLY_ORDER && nofail::pool_of(h).is_some()) {
        if let Some(p) = dip_large(size, order, scatter) { return p; }
    }
    // A task inside a nofail scope (lane nofailmm): small requests are served from its pool and wait instead of failing.
    if order <= COSTLY_ORDER {
        if let Some(pool) = nofail::pool_of(h) {
            if !can_wait {
                // May not sleep: the pool only (no reclaim, no wait).
                return match nofail::serve(size, order, pool) { Some(p) => p, None => { SLOW_ATOMIC.fetch_add(1, Ordering::Relaxed); null } };
            }
            let id = (h.task_id)();
            (h.hold)(true);
            let p = slow_wait(size, order, id, h, Some(pool), scatter);
            (h.hold)(false);
            return p;
        }
    }
    // Atomic context (including hard IRQ, whose atomic-pool attempt already happened): no waiting.
    if !can_wait { SLOW_ATOMIC.fetch_add(1, Ordering::Relaxed); return null; }
    let id = (h.task_id)();
    if id == 0 { return dip_large(size, order, scatter).unwrap_or(null); }
    (h.hold)(true);
    let p = slow_wait(size, order, id, h, None, scatter);
    (h.hold)(false);
    p
}

#[cold]
#[inline(never)]
fn slow_wait(size: usize, order: usize, id: usize, h: &SlowHooks, pool: Option<&nofail::Pool>, scatter: bool) -> *mut u8 {
    let null = core::ptr::null_mut();
    let want = (4usize << order).max(64);
    let reclaim = || { crate::vheap::purge(true); crate::vmm::drain_deferred_pages(true); crate::pagecache::emergency_reclaim(want); mag_drain_all(); };
    // After a reclaim: a contiguous block, else the single pages it freed.
    let again = || alloc_gated(size).or_else(|| if crate::buddy::kernel_low() { None } else { scattered(size, order, scatter) });
    let low = || dip_large(size, order, scatter);
    let t0 = (h.now_ns)();
    let late = || (h.now_ns)().saturating_sub(t0) >= SLOW_LIMIT_NS;
    let slot = loop {
        match slow_enter(id) {
            Enter::Marked(s) => break s,
            // Nested allocation made by the slow path itself: one reclaim, one retry, no loop.
            Enter::Nested => {
                reclaim();
                if let Some(p) = again().or_else(low) { return p; }
                return pool.and_then(|pl| nofail::serve(size, order, pl)).unwrap_or(null);
            }
            // SLOW_SLOTS tasks already wait (and kill): wait behind them without judging.
            Enter::Full => {
                reclaim();
                if let Some(p) = again() { return p; }
                if pool.is_some() { if let Some(p) = low() { return p; } }
                if let Some(p) = pool.and_then(|pl| nofail::serve(size, order, pl)) { return p; }
                if pool.is_none() && late() { return low().unwrap_or(null); }
                (h.pause)();
            }
        }
    };
    SLOW_ENTERED.fetch_add(1, Ordering::Relaxed);
    let mut res = null;
    if let Some(pl) = pool {
        // nofail scope: the pool before any kill or sleep, then wait for memory without a limit.
        let mut waited = false;
        let mut fragged = false;
        let mut last_log = t0;
        loop {
            reclaim();
            if let Some(p) = again().or_else(low) { res = p; break; }
            if let Some(p) = nofail::serve(size, order, pl) { res = p; break; }
            if !waited { waited = true; nofail::WAITS.fetch_add(1, Ordering::Relaxed); nofail::set_waiting(id, true); }
            SLOW_RETRIES.fetch_add(1, Ordering::Relaxed);
            // Memory above the reserve but no block of this order: fragmentation, not a shortage. Killing does not cure it;
            // the request waits until blocks coalesce (a request of up to one page never gets here: the cache takes order 0).
            // A wait for a block of this order that outlasts NOFAIL_FRAG_LIMIT_NS is treated as a shortage, or it would hold the
            // file system's lock for ever: a kill first (the memory of a whole process nearly always holds such a block, and one
            // process lost is better than the machine), the next one only a whole limit later, the panic when nothing is left to kill.
            let stuck = order > 0 && (h.now_ns)().saturating_sub(t0) >= nofail::frag_limit_ns();
            let short = stuck || crate::buddy::below_reserve(64);
            if order > 0 && !short && !fragged { fragged = true; nofail::FRAG_WAITS.fetch_add(1, Ordering::Relaxed); }
            if short && !(h.on_oom)(order, stuck) { panic!("nofail pool empty"); }
            let now = (h.now_ns)();
            if now.saturating_sub(last_log) >= 10_000_000_000 {
                last_log = now;
                if order > 0 && !short {
                    crate::buddy::dbg_str(b"[nofail] pool empty, no free block of order "); crate::buddy::dbg_hex(order);
                    crate::buddy::dbg_str(b" in fragmented memory, waiting, size ");
                } else {
                    crate::buddy::dbg_str(b"[nofail] pool empty, waiting for memory, size ");
                }
                crate::buddy::dbg_hex(size); crate::buddy::dbg_str(b"\n");
            }
            (h.pause)();
        }
        if waited { nofail::set_waiting(id, false); }
    } else if order > COSTLY_ORDER {
        // Fragmentation is not cured by killing: one retry after reclaim, then null.
        reclaim();
        if let Some(p) = again() { res = p; }
    } else {
        // Consecutive failures with memory above the reserve. Waiting for a victim resets it: the memory may
        // come back between the failed retry and the check, and that must not be the last retry.
        let mut frag = 0u32;
        loop {
            reclaim();
            if let Some(p) = again() { res = p; break; }
            SLOW_RETRIES.fetch_add(1, Ordering::Relaxed);
            if !crate::buddy::below_reserve(64) {
                // Memory is not short: a race or fragmentation. A few retries, no kill.
                frag += 1;
                if frag >= BACK_ROUNDS { break; }
            } else {
                frag = 0;
                if !(h.on_oom)(order, false) { break; }
            }
            if late() { break; }
            (h.pause)();
        }
    }
    IN_SLOW[slot].store(0, Ordering::Release);
    // Waiting did not help: rather the last pages than a caller without an error path stopping the machine.
    if res.is_null() { if let Some(p) = low() { res = p; } }
    if res.is_null() { SLOW_NULL.fetch_add(1, Ordering::Relaxed); } else { SLOW_RECOVERED.fetch_add(1, Ordering::Relaxed); }
    res
}

// ── nofail scope (lane nofailmm) ─────────────────────────────────────────────
//
// A task that holds a lock which memory reclaim may need (the transaction mutex of a file system) cannot afford a
// null from a small allocation: the callers are infallible. Inside a `Scope` the allocator slow path serves requests of
// order <= COSTLY_ORDER (up to 32 KiB) from a per-owner `Pool` of pages set aside beforehand, and when the pool cannot
// answer it waits for memory without the 10 s and fragmentation limits instead of returning null. Only the slow path
// looks at the scope table (keyed by task id like `IN_SLOW`), so allocations that succeed pay nothing. See
// docs/servers/filesystems.md#xfs ("Memory").
//
// Guarantees: a small request (<= 32 KiB) made by the scoped task while it may sleep is not answered with null; it is
// served from the pool or waits; if memory is short and nothing can be killed the kernel panics ("nofail pool empty").
// Does not cover: hard-IRQ context and other tasks (the scope belongs to the task); a context that may not sleep gets
// the pool and, when the pool is empty, null as before; requests above 32 KiB are unchanged (one retry, then null).
//
// Use (lane D): the pool must hold what one hold of the lock takes. `scope(pool, min)` returns `Err(PoolLow)` below `min`
// pages: leave the lock, `Pool::refill()`, enter again. `Scope::taken_pages()` measures a hold; `min` is the largest
// value seen. A scope also holds back a kill of the task's group until it ends.
// A request of 2..=8 pages (order 1..=3) when the pool has no chunk of that order and memory is free but no such block is
// (fragmentation; counted in `FRAG_WAITS`, logged as "no free block of order") waits `NOFAIL_FRAG_LIMIT_NS`, then kills.
// Requests of up to one page do not wait for a block: the pool refill falls back to single pages (`FRAG_REFILLS`) and
// the size-class caches take order 0. A real shortage with nothing to kill is a panic ("nofail pool empty").
pub mod nofail {
    use super::*;


    /// Pool of order-3 blocks (32 KiB). A block is split to the order a request asks for, the rest stays in the pool.
    /// Memory handed out goes back to the normal allocator when freed; only `refill` fills the pool.
    pub struct Pool {
        inner: Mutex<Inner>,
        /// Size of the pool in pages (blocks of 8).
        want: usize,
        /// Pages taken from the pool since it was made.
        taken: AtomicUsize,
    }
    struct Inner {
        /// Free chunks per order 0..=3 (HHDM address), chained through their first word.
        head: [usize; 4],
        pages: usize,
        /// Pages held in chunks of order 1..=3 (what a request of 2..=8 pages can be served from).
        hi: usize,
    }
    #[derive(Debug)]
    pub struct NoMem;
    /// `scope` refused: the pool holds fewer pages than the caller needs for one lock hold. Leave the lock, `refill`, retry.
    #[derive(Debug)]
    pub struct PoolLow { pub level: usize, pub need: usize, pub hi: usize, pub need_hi: usize }

    pub static TAKEN: AtomicUsize = AtomicUsize::new(0);
    pub static WAITS: AtomicUsize = AtomicUsize::new(0);
    /// Scopes alive now (a scope left behind by a killed task shows up here).
    pub static LIVE: AtomicUsize = AtomicUsize::new(0);
    /// Waits of an empty pool for a block of order 1..=3 while memory is free but fragmented.
    pub static FRAG_WAITS: AtomicUsize = AtomicUsize::new(0);
    /// Refills that had to use single pages because no block of order 1..=3 was free.
    pub static FRAG_REFILLS: AtomicUsize = AtomicUsize::new(0);
    /// Scopes entered since boot (a file system's holds of its lock: the proof that its code runs in a scope).
    pub static ENTERED: AtomicUsize = AtomicUsize::new(0);
    /// Test knob (`nofail nohold 1`): a scope does not hold back a kill of its task group (the negative control).
    pub static NOHOLD: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    static LOWEST: AtomicUsize = AtomicUsize::new(usize::MAX);
    /// Test knob (`nofail fraglimit MS`): `NOFAIL_FRAG_LIMIT_NS` in milliseconds, 0 = the built-in value.
    pub static FRAG_LIMIT_MS: AtomicUsize = AtomicUsize::new(0);
    /// How long a wait for a block of order 1..=3 lasts before a kill, and the least time between two such kills (`sched::oom::step`).
    #[cold]
    pub fn frag_limit_ns() -> u64 {
        match FRAG_LIMIT_MS.load(Ordering::Relaxed) { 0 => NOFAIL_FRAG_LIMIT_NS, ms => ms as u64 * 1_000_000 }
    }
    /// Test knob (`nofail singles MS`): until this time (monotonic ns, 0 = off) every refill finds single pages only and breaks up
    /// the pool's larger chunks, as if physical memory were fragmented.
    static SINGLES_UNTIL: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    #[cold]
    pub fn set_singles_ms(ms: u64) {
        if let Some(h) = hooks() { SINGLES_UNTIL.store(if ms == 0 { 0 } else { (h.now_ns)() + ms * 1_000_000 }, Ordering::Relaxed); }
    }
    #[cold]
    fn singles_only() -> bool {
        let t = SINGLES_UNTIL.load(Ordering::Relaxed);
        t != 0 && hooks().map_or(false, |h| (h.now_ns)() < t)
    }
    /// `kmem.failinj=1` + `nofail 0` (mm/src/kfail.rs): scopes are ignored, for the tests' negative control.
    pub static OFF: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

    /// `[taken from the pool, lowest level seen (pages, 0 = no pool used), waits with an empty pool, scopes alive now,
    /// waits for a block of a given order in fragmented memory, refills made of single pages, scopes entered]`.
    #[cold]
    pub fn stats() -> [usize; 7] {
        let l = LOWEST.load(Ordering::Relaxed);
        [TAKEN.load(Ordering::Relaxed), if l == usize::MAX { 0 } else { l }, WAITS.load(Ordering::Relaxed), LIVE.load(Ordering::Relaxed),
         FRAG_WAITS.load(Ordering::Relaxed), FRAG_REFILLS.load(Ordering::Relaxed), ENTERED.load(Ordering::Relaxed)]
    }

    /// Sleep about `ms` milliseconds (test probes only).
    #[cold]
    pub fn pause_ms(ms: u64) {
        if let Some(h) = hooks() {
            let t0 = (h.now_ns)();
            while (h.now_ns)().saturating_sub(t0) < ms * 1_000_000 { (h.pause)(); }
        }
    }

    impl Pool {
        /// A pool of `blocks` blocks of 32 KiB, or `None` if memory for them is not there (no waiting, no kill).
        #[cold]
        pub fn new(blocks: usize) -> Option<Pool> {
            let p = Pool { inner: Mutex::new(Inner { head: [0; 4], pages: 0, hi: 0 }), want: blocks * 8, taken: AtomicUsize::new(0) };
            p.fill(false).ok()?;
            Some(p)
        }
        /// Put a chunk of `order` into the pool. `false`: the pool is full already (a concurrent refill was faster), the
        /// caller gives the chunk back.
        #[cold]
        fn push(&self, virt: usize, order: usize, force: bool) -> bool {
            let mut g = self.inner.lock();
            if g.pages >= self.want || (!force && g.pages + (1 << order) > self.want) { return false; }
            unsafe { set_next(virt, g.head[order]); }
            g.head[order] = virt; g.pages += 1 << order;
            if order > 0 { g.hi += 1 << order; }
            true
        }
        /// Pages in the pool now.
        #[cold]
        pub fn level(&self) -> usize { self.inner.lock().pages }
        /// Pages in the pool held in chunks of order 1..=3.
        #[cold]
        pub fn level_hi(&self) -> usize { self.inner.lock().hi }
        /// Pages taken from the pool since it was made. A lock hold needs at most the difference of two readings.
        #[cold]
        pub fn taken_pages(&self) -> usize { self.taken.load(Ordering::Relaxed) }
        /// Bring the pool back to its size. May sleep, reclaim and kill: call outside any scope and with no lock held.
        #[cold]
        pub fn refill(&self) -> Result<(), NoMem> { self.fill(true) }
        /// After a refill that left too few chunks of order 1..=3 (fragmented memory): free clean page cache and cached heap pages so
        /// that blocks can coalesce, and sleep about `ms` milliseconds. Returns the time it took (ns, at least `ms`). Same place as
        /// `refill`: outside any scope and with no lock of the file system held.
        #[cold]
        pub fn coalesce(&self, ms: u64) -> u64 {
            let least = ms.max(1) * 1_000_000;
            let Some(h) = hooks() else { return least };
            if !(h.can_wait)() { return least; }
            let t0 = (h.now_ns)();
            // A kill of the group waits: the caller may hold sleeping locks of the layers above.
            (h.hold)(true);
            crate::pagecache::emergency_reclaim((64 * ms as usize).clamp(64, 1024));
            mag_drain_all();
            while (h.now_ns)().saturating_sub(t0) < least { (h.pause)(); }
            (h.hold)(false);
            (h.now_ns)().saturating_sub(t0).max(least)
        }
        /// Chunks of order 3 while the buddy has them, single pages when it has no block of order 1..=3 (fragmented memory).
        #[cold]
        fn fill(&self, wait: bool) -> Result<(), NoMem> {
            let mut frag = singles_only();
            if frag { self.split_all(); }
            loop {
                let need = self.want.saturating_sub(self.inner.lock().pages);
                if need == 0 { self.upgrade(); return Ok(()); }
                let o = if frag { 0 } else if need >= 8 { 3 } else { (usize::BITS - 1 - need.leading_zeros()) as usize };
                let virt = match buddy::alloc(o) {
                    Some(p) => crate::phys_to_virt(p),
                    // Order 1..=3 failed. Fragmentation (memory above the reserve) is served with single pages; a plain shortage
                    // (a refill that may wait) goes to the slow path below, which reclaims and kills.
                    None if o > 0 && !(wait && crate::buddy::below_reserve(64)) => {
                        if !frag { frag = true; FRAG_REFILLS.fetch_add(1, Ordering::Relaxed); }
                        continue;
                    }
                    None if wait => {
                        // Not even a single page: reclaim and, if memory is really short, kill.
                        let r = slow_path(8 * PAGE_SIZE, false);
                        if r.is_null() { return Err(NoMem); }
                        account(8 * PAGE_SIZE, -1); // the block is the pool's, not a live heap object
                        if !self.push(r as usize, 3, true) { buddy::free(crate::direct_to_phys(r as usize), 3); return Ok(()); }
                        continue;
                    }
                    None => return Err(NoMem),
                };
                if !self.push(virt, o, false) { buddy::free(crate::direct_to_phys(virt), o); return Ok(()); }
            }
        }
        /// Break every chunk of the pool into single pages (test knob `singles`).
        #[cold]
        fn split_all(&self) {
            let mut g = self.inner.lock();
            for o in 1..4 {
                while g.head[o] != 0 {
                    let v = g.head[o];
                    g.head[o] = unsafe { next_of(v) };
                    for i in 0..1usize << o { let p = v + i * PAGE_SIZE; unsafe { set_next(p, g.head[0]); } g.head[0] = p; }
                }
            }
            g.hi = 0;
        }
        /// A pool made of single pages (refilled in fragmented memory) cannot serve a request of 8..=32 KiB. When the pages in
        /// chunks of order 1..=3 are below a quarter of the pool and the buddy has a block of order 3 again, swap 8 single pages
        /// of the pool for that block (the pool's size is unchanged). Best effort: no block, no swap.
        #[cold]
        fn upgrade(&self) {
            if singles_only() { return; }
            while self.inner.lock().hi < self.want / 4 {
                let Some(p) = buddy::alloc(3) else { return };
                let virt = crate::phys_to_virt(p);
                let mut singles = [0usize; 8];
                {
                    let mut g = self.inner.lock();
                    let mut n = 0;
                    while n < 8 && g.head[0] != 0 { let v = g.head[0]; g.head[0] = unsafe { next_of(v) }; singles[n] = v; n += 1; }
                    if n < 8 {
                        for &v in &singles[..n] { unsafe { set_next(v, g.head[0]); } g.head[0] = v; }
                        drop(g);
                        buddy::free(p, 3);
                        return;
                    }
                    unsafe { set_next(virt, g.head[3]); }
                    g.head[3] = virt; g.hi += 8;
                }
                for v in singles { buddy::free(crate::direct_to_phys(v), 0); }
            }
        }
        /// A chunk of `order` (virtual address), split from the smallest free one that is big enough.
        #[cold]
        fn take(&self, order: usize) -> Option<usize> {
            let mut g = self.inner.lock();
            let mut o = (order..4).find(|&o| g.head[o] != 0)?;
            let v = g.head[o];
            g.head[o] = unsafe { next_of(v) };
            if o > 0 { g.hi -= 1 << o; }
            while o > order {
                o -= 1;
                let b = v + (PAGE_SIZE << o);
                unsafe { set_next(b, g.head[o]); }
                g.head[o] = b;
                if o > 0 { g.hi += 1 << o; }
            }
            g.pages -= 1 << order;
            self.taken.fetch_add(1 << order, Ordering::Relaxed);
            LOWEST.fetch_min(g.pages, Ordering::Relaxed);
            TAKEN.fetch_add(1, Ordering::Relaxed);
            Some(v)
        }
    }

    impl Drop for Pool {
        #[cold]
        fn drop(&mut self) {
            let g = self.inner.get_mut();
            for o in 0..4 {
                let mut v = g.head[o];
                while v != 0 {
                    let n = unsafe { next_of(v) };
                    buddy::free(crate::direct_to_phys(v), o);
                    v = n;
                }
                g.head[o] = 0;
            }
            g.pages = 0; g.hi = 0;
        }
    }

    /// Serve `size` (order `order` <= 3) from `pool`; the memory is accounted and freed like any heap block.
    #[cold]
    pub(super) fn serve(size: usize, order: usize, pool: &Pool) -> Option<*mut u8> {
        match size_class_idx(size) {
            Some(idx) => {
                let v = pool.take(0)?;
                // The page and the object come out under one hold of the lock: another CPU must not find the new
                // objects first (a page of 4 KiB is one object) and leave this request with nothing.
                let r = {
                    let mut g = CACHES.lock();
                    g.0[idx].refill_with(crate::direct_to_phys(v));
                    g.0[idx].alloc()
                };
                if r.is_some() { account(size, 1); }
                r
            }
            None => {
                let v = pool.take(order)?;
                account(size, 1);
                Some(v as *mut u8)
            }
        }
    }

    /// Test knob (`nofail force N`): serve a request of the scoped running task from its pool although the caches could. `None`: not in
    /// a scope that covers it, or the pool cannot; the allocation goes the normal way.
    #[cold]
    pub fn serve_forced(size: usize) -> Option<*mut u8> {
        if !covers_heap(size) { return None; }
        let order = if size_class_idx(size).is_some() { 0 } else { pages_to_order((size + PAGE_SIZE - 1) / PAGE_SIZE)? };
        serve(size, order, pool_of(hooks()?)?)
    }

    const SLOTS: usize = SLOW_SLOTS;
    static SCOPE_ID: [AtomicUsize; SLOTS] = [const { AtomicUsize::new(0) }; SLOTS];
    static SCOPE_POOL: [AtomicUsize; SLOTS] = [const { AtomicUsize::new(0) }; SLOTS];
    /// The scope's task waits for memory with its pool empty (`slow_wait`).
    static SCOPE_WAIT: [core::sync::atomic::AtomicBool; SLOTS] = [const { core::sync::atomic::AtomicBool::new(false) }; SLOTS];

    #[cold]

    fn hooks() -> Option<&'static SlowHooks> {
        let h = SLOW_HOOKS.load(Ordering::Acquire);
        if h.is_null() { None } else { Some(unsafe { &*h }) }
    }

    /// The pool of the running task's scope. Never in hard-IRQ context: the interrupted task may hold the pool's lock.
    #[cold]
    pub(super) fn pool_of(h: &SlowHooks) -> Option<&'static Pool> {
        if OFF.load(Ordering::Relaxed) || crate::atomic_pool::in_irq_context() { return None; }
        let id = (h.task_id)();
        if id == 0 { return None; }
        let i = SCOPE_ID.iter().position(|s| s.load(Ordering::Relaxed) == id)?;
        Some(unsafe { &*(SCOPE_POOL[i].load(Ordering::Relaxed) as *const Pool) })
    }

    /// Is a heap request of `size` bytes made now by the running task one that cannot fail because of its scope (small, the
    /// task may sleep)? `kfail` uses it to leave such requests out of its injections; direct buddy requests and requests
    /// made in a context that may not sleep stay injectable.
    #[cold]
    pub fn covers_heap(size: usize) -> bool {
        if size > 8 * PAGE_SIZE { return false; }
        match hooks() { Some(h) => pool_of(h).is_some() && (h.can_wait)(), None => false }
    }

    /// May the running task enter a scope (it may sleep)? `scope` panics otherwise.
    #[cold]
    pub fn can_scope() -> bool {
        #[cfg(test)]
        if MAY_WAIT.load(Ordering::Relaxed) { return true; }
        match hooks() { Some(h) => (h.can_wait)(), None => false }
    }
    /// Host tests have no hooks: `can_scope` says yes while this is set.
    #[cfg(test)]
    pub static MAY_WAIT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

    /// The scoped task `id` starts or stops waiting for memory with its pool empty.
    #[cold]
    pub(super) fn set_waiting(id: usize, on: bool) {
        if let Some(i) = SCOPE_ID.iter().position(|s| s.load(Ordering::Relaxed) == id) { SCOPE_WAIT[i].store(on, Ordering::Relaxed); }
    }

    /// Ids of the tasks that wait for memory inside a scope with its pool empty: a kill of their group is held until the scope
    /// ends, and the scope ends only once memory comes. A scope that is not waiting ends soon and is not listed. Returns how
    /// many were stored.
    #[cold]
    pub fn waiting_ids(out: &mut [usize]) -> usize {
        let mut n = 0;
        for (s, w) in SCOPE_ID.iter().zip(SCOPE_WAIT.iter()) {
            let id = s.load(Ordering::Relaxed);
            if id != 0 && w.load(Ordering::Relaxed) && n < out.len() { out[n] = id; n += 1; }
        }
        n
    }

    /// Is the running task inside a scope now? (A file system stacked on a file of another one enters a second time.)
    #[cold]
    pub fn in_scope() -> bool {
        match hooks() { Some(h) => { let id = (h.task_id)(); id != 0 && SCOPE_ID.iter().any(|s| s.load(Ordering::Relaxed) == id) } None => false }
    }

    /// While alive, small allocations of the creating task are served from the pool and do not fail, and a kill of the
    /// task's group waits until the scope ends. `!Send` (the task id is the key), not nestable.
    pub struct Scope<'a> {
        held: bool,
        slot: usize,
        pool: &'a Pool,
        taken0: usize,
        _nosend: core::marker::PhantomData<*mut ()>,
    }

    impl Scope<'_> {
        /// Pages this scope has taken from its pool so far.
        pub fn taken_pages(&self) -> usize { self.pool.taken_pages() - self.taken0 }

        /// Leave the scope open and give a number (never 0) for it: for a caller that cannot hold a `Scope` (a module).
        pub fn into_raw(self) -> usize {
            let r = (self.slot + 1) << 1 | self.held as usize;
            core::mem::forget(self);
            r
        }
    }

    /// End the scope behind `raw`. False: the running task has no such scope, nothing happened.
    #[cold]
    pub fn exit_raw(raw: usize) -> bool {
        let (Some(slot), Some(h)) = ((raw >> 1).checked_sub(1).filter(|s| *s < SLOTS), hooks()) else { return false };
        let id = (h.task_id)();
        if id == 0 || SCOPE_ID[slot].load(Ordering::Relaxed) != id { return false; }
        // SAFETY: the pool of a live scope is alive (`into_raw`'s caller answers for it).
        let pool = unsafe { &*(SCOPE_POOL[slot].load(Ordering::Relaxed) as *const Pool) };
        drop(Scope { held: raw & 1 != 0, slot, pool, taken0: 0, _nosend: core::marker::PhantomData });
        true
    }

    /// Enter a scope if the pool holds at least `min_pages`; otherwise `Err`: the caller leaves its lock, calls
    /// `Pool::refill` and tries again. `min_pages` is what one lock hold takes at most (see `Scope::taken_pages`).
    /// Panics if the task may not sleep, is already in a scope, or the table is full.
    #[cold]
    pub fn scope<'a>(p: &'a Pool, min_pages: usize) -> Result<Scope<'a>, PoolLow> { scope_hi(p, min_pages, 0) }

    /// Like `scope`, and the pool must also hold `min_hi` pages in chunks of order 1..=3: a pool refilled with single pages
    /// (fragmented memory) cannot serve a request of 4..=32 KiB, which would then wait with the caller's lock held.
    #[cold]
    pub fn scope_hi<'a>(p: &'a Pool, min_pages: usize, min_hi: usize) -> Result<Scope<'a>, PoolLow> {
        let h = hooks().expect("nofail scope before the scheduler is online");
        // The caller checked `can_scope()` (one run-queue lookup per entry, not two).
        debug_assert!((h.can_wait)(), "nofail scope in a context that may not sleep");
        let id = (h.task_id)();
        assert!(id != 0 && !SCOPE_ID.iter().any(|s| s.load(Ordering::Relaxed) == id), "nofail scopes do not nest");
        let (level, hi) = { let g = p.inner.lock(); (g.pages, g.hi) };
        if level < min_pages || hi < min_hi { return Err(PoolLow { level, need: min_pages, hi, need_hi: min_hi }); }
        // A kill of the group waits for the end of the scope: otherwise the thread would leave its slot and pool behind.
        let held = !NOHOLD.load(Ordering::Relaxed);
        if held { (h.hold)(true); }
        for (i, s) in SCOPE_ID.iter().enumerate() {
            if s.compare_exchange(0, id, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
                SCOPE_POOL[i].store(p as *const Pool as usize, Ordering::Release);
                LIVE.fetch_add(1, Ordering::Relaxed);
                ENTERED.fetch_add(1, Ordering::Relaxed);
                return Ok(Scope { held, slot: i, pool: p, taken0: p.taken_pages(), _nosend: core::marker::PhantomData });
            }
        }
        if held { (h.hold)(false); }
        panic!("nofail scope table full");
    }

    impl Drop for Scope<'_> {
        #[cold]
        fn drop(&mut self) {
            LIVE.fetch_sub(1, Ordering::Relaxed);
            SCOPE_POOL[self.slot].store(0, Ordering::Relaxed);
            SCOPE_WAIT[self.slot].store(false, Ordering::Relaxed);
            SCOPE_ID[self.slot].store(0, Ordering::Release);
            if self.held { if let Some(h) = hooks() { (h.hold)(false); } }
        }
    }
}
