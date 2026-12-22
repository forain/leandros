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
    let pfn = crate::virt_to_phys(virt) / PAGE_SIZE;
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
    /// them onto the free list.  Returns `false` on OOM.
    fn refill(&mut self) -> bool {
        let phys = match buddy::alloc(0) {
            Some(p) => p,
            None    => return false,
        };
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
        true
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
        buddy::free(crate::virt_to_phys(page), 0);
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

/// Allocate `size` bytes.  Returns `None` on OOM.
///
/// For `size == 0` a dangling non-null pointer is returned (matches the
/// Rust allocator contract for zero-sized types).
pub fn alloc(size: usize) -> Option<*mut u8> {
    if size == 0 {
        return Some(core::ptr::NonNull::dangling().as_ptr());
    }
    let r = alloc_inner(size);
    if r.is_some() { account(size, 1); }
    r
}

fn alloc_inner(size: usize) -> Option<*mut u8> {
    match size_class_idx(size) {
        Some(idx) => mag_alloc(idx).or_else(|| CACHES.lock().0[idx].alloc()),
        None => {
            // Larger than the biggest class: round up to pages, use buddy.
            let pages = (size + PAGE_SIZE - 1) / PAGE_SIZE;
            let order = pages_to_order(pages)?; // None → OOM (too large)
            buddy::alloc(order).map(|p| crate::phys_to_virt(p) as *mut u8)
        }
    }
}

/// Non-blocking `alloc`: `None` if the slab lock is busy right now (or OOM).
/// Only size classes (<= 4 KiB) are served; larger sizes return `None`.
pub fn try_alloc(size: usize) -> Option<*mut u8> {
    if size == 0 { return Some(core::ptr::NonNull::dangling().as_ptr()); }
    let idx = size_class_idx(size)?;
    let r = match mag_alloc(idx) { Some(p) => Some(p), None => CACHES.try_lock()?.0[idx].alloc() };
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
        None => {
            let pages = (size + PAGE_SIZE - 1) / PAGE_SIZE;
            if let Some(order) = pages_to_order(pages) {
                buddy::free(crate::virt_to_phys(ptr as usize), order);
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
        }
        // Test-only (mm.failinj=1): a large heap request fails like exhausted memory.
        if layout.size() >= 65536 && crate::failinj::fail(crate::failinj::HEAP) { return core::ptr::null_mut(); }
        // Injected failures (`kmem.failinj`) return here, before the allocator is even asked, and a
        // buddy-order injection is recognised in `slow_path`: like Linux's failslab, an injected failure
        // skips reclaim, the retry loop and the OOM killer, so the injection stays a faithful "the
        // allocation failed" and the callers' error paths are what get exercised.
        if crate::kfail::fail_heap(layout.size()) { return core::ptr::null_mut(); }
        match alloc(layout.size()) {
            Some(p) => p,
            None => slow_path(layout.size()),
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
    /// `sched::oom::on_kalloc_oom(order)`: false = no victim left and nothing to wait for.
    pub on_oom: fn(order: usize) -> bool,
    /// Sleep about a millisecond (the victim needs the CPU to exit).
    pub pause: fn(),
    /// Entering (true) / leaving (false) code that must run to completion even if the task's group is killed.
    pub hold: fn(bool),
    pub now_ns: fn() -> u64,
}

static SLOW_HOOKS: core::sync::atomic::AtomicPtr<SlowHooks> = core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());
/// Install the slow-path hooks (once, when the scheduler is online). Until then the slow path is a plain null.
pub fn set_slow_hooks(h: &'static SlowHooks) { SLOW_HOOKS.store(h as *const _ as *mut _, Ordering::Release); }

/// Longest one allocation waits for memory in total.
const SLOW_LIMIT_NS: u64 = 10_000_000_000;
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
/// `[entered, retry rounds, recovered, null returned, refused: the context may not wait]` since boot.
/// Counted in the slow path only.
pub fn slow_stats() -> [usize; 5] {
    [SLOW_ENTERED.load(Ordering::Relaxed), SLOW_RETRIES.load(Ordering::Relaxed),
     SLOW_RECOVERED.load(Ordering::Relaxed), SLOW_NULL.load(Ordering::Relaxed),
     SLOW_ATOMIC.load(Ordering::Relaxed)]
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

#[cold]
#[inline(never)]
fn slow_path(size: usize) -> *mut u8 {
    let null = core::ptr::null_mut();
    let order = if size_class_idx(size).is_some() { 0 }
        else { match pages_to_order((size + PAGE_SIZE - 1) / PAGE_SIZE) { Some(o) => o, None => return null } };
    // An injected buddy-order failure is a simulated failure: report it as is.
    if crate::kfail::order_injected(order) { return null; }
    let h = SLOW_HOOKS.load(Ordering::Acquire);
    if h.is_null() { return null; }
    let h = unsafe { &*h };
    if SLOW_OFF.load(Ordering::Relaxed) { return null; }
    // Atomic context (including hard IRQ, whose atomic-pool attempt already happened): no waiting.
    if !(h.can_wait)() { SLOW_ATOMIC.fetch_add(1, Ordering::Relaxed); return null; }
    let id = (h.task_id)();
    if id == 0 { return null; }
    (h.hold)(true);
    let p = slow_wait(size, order, id, h);
    (h.hold)(false);
    p
}

fn slow_wait(size: usize, order: usize, id: usize, h: &SlowHooks) -> *mut u8 {
    let null = core::ptr::null_mut();
    let want = (4usize << order).max(64);
    let reclaim = || { crate::pagecache::emergency_reclaim(want); mag_drain_all(); };
    let t0 = (h.now_ns)();
    let late = || (h.now_ns)().saturating_sub(t0) >= SLOW_LIMIT_NS;
    let slot = loop {
        match slow_enter(id) {
            Enter::Marked(s) => break s,
            // Nested allocation made by the slow path itself: one reclaim, one retry, no loop.
            Enter::Nested => { reclaim(); return alloc(size).unwrap_or(null); }
            // SLOW_SLOTS tasks already wait (and kill): wait behind them without judging.
            Enter::Full => {
                reclaim();
                if let Some(p) = alloc(size) { return p; }
                if late() { return null; }
                (h.pause)();
            }
        }
    };
    SLOW_ENTERED.fetch_add(1, Ordering::Relaxed);
    let mut res = null;
    if order > COSTLY_ORDER {
        // Fragmentation is not cured by killing: one retry after reclaim, then null.
        reclaim();
        if let Some(p) = alloc(size) { res = p; }
    } else {
        // Consecutive failures with memory above the reserve. Waiting for a victim resets it: the memory may
        // come back between the failed retry and the check, and that must not be the last retry.
        let mut frag = 0u32;
        loop {
            reclaim();
            if let Some(p) = alloc(size) { res = p; break; }
            SLOW_RETRIES.fetch_add(1, Ordering::Relaxed);
            if !crate::buddy::below_reserve(64) {
                // Memory is not short: a race or fragmentation. A few retries, no kill.
                frag += 1;
                if frag >= BACK_ROUNDS { break; }
            } else {
                frag = 0;
                if !(h.on_oom)(order) { break; }
            }
            if late() { break; }
            (h.pause)();
        }
    }
    IN_SLOW[slot].store(0, Ordering::Release);
    if res.is_null() { SLOW_NULL.fetch_add(1, Ordering::Relaxed); } else { SLOW_RECOVERED.fetch_add(1, Ordering::Relaxed); }
    res
}
