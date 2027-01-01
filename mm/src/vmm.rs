//! Virtual Memory Manager — per-process address space descriptors.
//!
//! Analogous to Linux's `mm_struct` / `vm_area_struct`.
//!
//! Demand paging
//! -------------
//! `map_lazy()` records a VMA without allocating or installing any page-table
//! entries.  On the first access the CPU takes a page fault; the fault handler
//! calls `handle_user_page_fault(fault_va)` which allocates exactly one 4 KiB
//! page, zeroes it, and maps it into the page table.  Each additional access
//! triggers its own fault.  Lazy VMAs are tracked with a heap-allocated Vec so
//! there is no per-VMA page-count limit.
//!
//! The VMAs are in a table of slots; [`crate::vmaindex`] finds the slot of an
//! address, the VMAs of a range and a free range in it.

extern crate alloc;
use alloc::boxed::Box;
use alloc::vec::Vec;
use crate::words::Words;
use crate::paging::{PageFlags, map_page, map_run, unmap_page, tlb_flush_range, tlb_flush_range_start, tlb_flush_local_page};
use crate::vmaindex::{Entry, VmaIndex};
use crate::buddy::{PAGE_SIZE, alloc as buddy_alloc, free as buddy_free};

/// A page or block for a user mapping, charged to the task's cgroup (`memcg`).
#[inline]
#[track_caller]
fn buddy_alloc_user(order: usize) -> Option<usize> {
    if !crate::memcg::on() { return crate::buddy::alloc_user(order); }
    crate::memcg::alloc(order, || crate::buddy::alloc_user(order))
}

// ── POSIX mmap/mprotect protection flags ─────────────────────────────────────
pub const PROT_NONE:  u32 = 0;
pub const PROT_READ:  u32 = 1 << 0;
pub const PROT_WRITE: u32 = 1 << 1;
pub const PROT_EXEC:  u32 = 1 << 2;
/// Any access bit; a VMA whose `prot` has none of them is PROT_NONE.
pub const PROT_ACCESS: u32 = PROT_READ | PROT_WRITE | PROT_EXEC;

// ── POSIX mmap map flags ──────────────────────────────────────────────────────
pub const MAP_SHARED:    u32 = 1 << 0;
pub const MAP_PRIVATE:   u32 = 1 << 1;
pub const MAP_ANONYMOUS: u32 = 1 << 5;
pub const MAP_FIXED:     u32 = 1 << 4;

/// Pages one hold of an address space walks at most (8 MiB): a munmap, mprotect, madvise or fork of any size lets interrupts and
/// the scheduler in between holds.
pub const WALK_BUDGET: usize = 2048;

/// A range whose protection changes again and again (a page of generated code, a guard page).
#[derive(Clone, Copy)]
struct Flip { start: usize, end: usize, calls: u8 }
/// Ranges an address space remembers so. Each may stay a VMA of its own: up to two VMAs more than Linux would have.
const FLIPS: usize = 8;
/// From this call for the same range on it is not joined: change, back, change, back.
const FLIP_CALLS: u8 = 4;

/// Represents a contiguous virtual memory region within an address space.
#[derive(Clone)]
pub struct VmaRegion {
    pub start: usize,
    pub end:   usize,   // exclusive
    /// For eager VMAs: physical base of the contiguous buddy allocation.
    /// For lazy VMAs: unused (see `lazy_pages`).
    pub phys:  usize,
    pub flags: PageFlags,
    /// True if physical pages are allocated lazily on first access.
    pub lazy:  bool,
    /// Per-page physical addresses for lazy VMAs (0 = not yet faulted in).
    /// Indexed by `(fault_va - start) / PAGE_SIZE`.  Grows on demand; no
    /// fixed upper bound on VMA size.
    pub lazy_pages: crate::pagevec::PageVec,
    /// Number of faulted-in pages tracked in `lazy_pages`.
    pub lazy_count: usize,

    // ── POSIX fields added in Phase 0 ────────────────────────────────────────
    /// POSIX protection flags (PROT_READ | PROT_WRITE | PROT_EXEC).
    pub prot:      u32,
    /// mmap flags (MAP_SHARED | MAP_PRIVATE | MAP_ANONYMOUS).
    pub map_flags: u32,
    /// Capability token for file-backed VMAs (0 = anonymous, usize::MAX =
    /// device mapping).  Any other value identifies a kernel-registered
    /// backing file; absent pages are populated through the file-read hook
    /// (see `set_file_backing_hooks`) instead of plain zero-fill.
    pub file_cap:  usize,
    /// Offset into the backing file (for file-backed VMAs).
    pub file_off:  u64,
    /// Number of bytes of file data backing this VMA, starting at `file_off`.
    /// Pages (or page tails) beyond this extent are zero-filled (BSS).
    pub file_len:  u64,
    /// True if this VMA is a copy-on-write clone; write faults allocate a
    /// new page and copy the content before remapping writable.
    pub cow:       bool,
    /// Private file-backed VMAs only: bit `i` set once page `i` (inside the
    /// file extent) has been written — it is then an anonymous copy, counted
    /// `RssAnon` like Linux's CoW'd private file page, not `RssFile`. A clean
    /// such page is mapped read-only even in a writable VMA, so its first
    /// write faults here (`plan_user_page_fault`) and sets the bit. Only
    /// meaningful where `lazy_pages[i] != 0`: every install clears it.
    pub written:   Words,
    /// Shared anonymous VMAs only: the object every mapping of this memory
    /// (across fork and VMA splits) resolves absent pages through, and the
    /// object page of this VMA's first page. See [`crate::shmem`].
    pub shm:       Option<crate::shmem::ShmMap>,
    pub shm_pgoff: usize,
    /// tmpfs/memfd `MAP_SHARED` VMAs only (`map_shared_frames` + [`AddressSpace::set_vmo`]):
    /// the VFS's identity of the VMO whose frames this VMA aliases (0 = none),
    /// with `file_off` the byte offset of the VMA's first page in it. Used to
    /// find every mapping of the object when the file shrinks, to grow the
    /// mapping (`mremap`), and to name it in `/proc/<pid>/maps`. An absent
    /// page of such a VMA (zapped by truncation) raises SIGBUS.
    pub vmo:       u64,
    /// The mount a built-in memory file was opened through, for as long as it is mapped (0: none; see `AddressSpace::set_via`).
    pub via:       u64,
    /// Adaptive fault-around state (page-cache hit path only), see [`FaState`].
    pub fa:        FaState,
}

/// Did any mapping ever get a mount ([`AddressSpace::set_via`])? Else there is nothing to look for.
pub static ANY_VIA: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Per-VMA fault-around history, mutated under the address-space lock the fault holds.
#[derive(Clone, Copy, Default)]
pub struct FaState {
    /// Page index just past the last run a cache-hit fault mapped.
    pub next: u32,
    /// Window (pages) of that run; 0 = no history.
    pub win: u8,
    /// 0 normal, `FA_RANDOM`, `FA_SEQ` (madvise).
    pub adv: u8,
    /// Shared mapping of a memory file that wants this many pages a fault ([`file_fault_window`], asked once when the mapping is
    /// made); its faults take the faulting page and the neighbours as one run. 0: no wish.
    pub wide: u8,
    /// With `wide`: the file's page-cache key, which its faults need not ask for. 0: not noted.
    pub key: u64,
}
pub const FA_RANDOM: u8 = 1;
pub const FA_SEQ: u8 = 2;
/// Largest adaptive window (pages).
const FA_MAX: usize = 64;
/// Fault-around runs mapped with a grown (above `mm.fawin`) window; /proc/lockstat `prof_fagrow`.
pub static FA_GROWN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

// ── File-backed VMA hooks ─────────────────────────────────────────────────────
//
// The mm crate cannot call into the VFS/filesystem servers (they depend on
// mm, not the reverse), so the kernel registers three function pointers at
// boot.  All three run synchronously in the faulting task's context; the
// filesystem side services them with direct handler calls and polling I/O,
// so they never block or reschedule.

/// Read up to `len` bytes at byte `offset` of the backing file identified by
/// `file_cap` into `dst` (a kernel HHDM pointer).  Returns the number of
/// bytes read (short only at end of file) or a negative errno.
pub type FileReadFn = fn(file_cap: usize, offset: u64, dst: *mut u8, len: usize) -> isize;
/// Adjust the reference count of `file_cap` (one reference per live VMA).
pub type FileRefFn = fn(file_cap: usize);

use core::sync::atomic::{AtomicUsize, Ordering};

// ── Deferred frame release behind an asynchronous TLB shootdown ─────────────
//
// Frames, page-table pages and device ranges a flush protects may only be
// freed once every remote CPU acknowledged it. Waiting for that with the
// address-space lock held convoys every sibling thread behind the slowest
// acknowledger, so the unmap paths start the flush, queue what it protects
// here, and the wait happens after the lock is dropped ([`drain_deferred`]).
// A timed-out wait never frees: the entry stays queued until the ack arrives.
struct Deferred {
    /// Page-table root of the address space whose unmap queued this entry.
    owner: usize,
    ticket: crate::paging::FlushTicket,
    held: Held,
    /// Next entry of the queue. A list, so that nothing is allocated under its lock and putting an entry back needs no memory.
    next: Option<Box<Deferred>>,
}

/// What a flush protects.
#[derive(Default)]
struct Held {
    frames: Vec<usize>,
    /// More frames, in full lists.
    more: Vec<Vec<usize>>,
    blocks: Vec<(usize, usize)>,
    dev: Vec<(usize, usize)>,
    tables: crate::paging::TableList,
}

impl Held {
    /// Free the memory; the device ranges stay. True: some of the pages still have an owner (`pageref::released`).
    fn free_pages(&mut self) -> bool {
        let mut shared = false;
        for phys in core::mem::take(&mut self.frames) { shared |= !crate::pageref::unref_or_free(phys, 0); }
        for v in core::mem::take(&mut self.more) { for phys in v { shared |= !crate::pageref::unref_or_free(phys, 0); } }
        for (phys, order) in core::mem::take(&mut self.blocks) { buddy_free(phys, order); }
        let tables = core::mem::take(&mut self.tables);
        tables.free();
        shared
    }
}

static DEFERRED: spin::Mutex<Option<Box<Deferred>>> = spin::Mutex::new(None);
static DEFERRED_LEN: AtomicUsize = AtomicUsize::new(0);
/// Frees postponed because a shootdown ack was not yet in.
pub static DEFERRED_FREES: AtomicUsize = AtomicUsize::new(0);
/// Waits that timed out (entry kept, nothing freed).
pub static DEFERRED_TIMEOUTS: AtomicUsize = AtomicUsize::new(0);
/// Pages given up for good because a CPU never acknowledged the flush that protects them. A page that others share counts for each
/// reference kept.
static LOST_PAGES: AtomicUsize = AtomicUsize::new(0);
pub fn lost_pages() -> usize { LOST_PAGES.load(Ordering::Relaxed) }
#[cold]
fn lost(pages: usize) { LOST_PAGES.fetch_add(pages, Ordering::Relaxed); }

/// No CPU's answer and no memory to wait for it any longer: `h` is kept for good.
#[cold]
fn give_up(h: Held) {
    lost(h.frames.len() + h.more.iter().map(|v| v.len()).sum::<usize>() + h.blocks.iter().map(|b| 1usize << b.1).sum::<usize>() + h.tables.count());
    core::mem::forget(h);
}

fn release_held(mut h: Held) {
    if h.free_pages() { crate::pageref::released(); }
    for (phys, len) in h.dev { device_vma_release(phys, len); }
}

/// Wait for `t` right here, whoever wants the address space meanwhile: there is no memory to remember what it protects. False:
/// a CPU never answered. The caller then gives that memory up; a stale translation of memory in use would cost more.
fn wait_flushed(t: &mut crate::paging::FlushTicket) -> bool {
    for _ in 0..8 {
        if crate::paging::flush_wait(t) { return true; }
        DEFERRED_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
    }
    false
}

/// The range an unmap flushes: page-table root, first address, pages.
#[derive(Clone, Copy)]
struct Span { root: usize, va: usize, pages: usize }

impl Span {
    /// Flush and wait; see [`wait_flushed`].
    fn flush_now(self) -> bool { wait_flushed(&mut tlb_flush_range_start(self.root, self.va, self.pages)) }
}

/// The frames an unmap takes out of a mapping, kept until the flush. An unmap cannot fail halfway, so neither can this: the
/// lists have at most a page each, however large the mapping, and without memory for another one the frames go through a small
/// array, flushed and released batch by batch.
struct Gone {
    list: Vec<usize>,
    full: Vec<Vec<usize>>,
    small: [core::mem::MaybeUninit<usize>; 32], // the first `nsmall` are written
    nsmall: usize,
    /// No memory for a list: not asked for again, each try may wait for some.
    dry: bool,
    n: usize,
}

impl Gone {
    /// Frames in one list.
    const LIST: usize = PAGE_SIZE / core::mem::size_of::<usize>();

    fn new() -> Gone { Gone { list: Vec::new(), full: Vec::new(), small: [const { core::mem::MaybeUninit::uninit() }; 32], nsmall: 0, dry: false, n: 0 } }

    /// `phys` left the page table; `s` is the range the caller unmaps.
    #[inline]
    fn push(&mut self, phys: usize, s: Span) {
        self.n += 1;
        if self.list.len() < self.list.capacity() || self.grow() { self.list.push(phys); return; }
        self.small[self.nsmall].write(phys);
        self.nsmall += 1;
        if self.nsmall == self.small.len() { self.settle(s); }
    }

    #[inline(never)]
    fn grow(&mut self) -> bool {
        if self.dry { return false; }
        let ok = !crate::failinj::fail(crate::failinj::UNMAP_LIST) && if self.list.capacity() < Self::LIST {
            self.list.try_reserve_exact(self.list.capacity().max(8).min(Self::LIST - self.list.len())).is_ok()
        } else {
            let mut next = Vec::new();
            next.try_reserve_exact(Self::LIST).is_ok() && self.full.try_reserve(1).is_ok() && {
                self.full.push(core::mem::replace(&mut self.list, next));
                true
            }
        };
        self.dry = !ok;
        ok
    }

    #[cold]
    fn settle(&mut self, s: Span) {
        if s.flush_now() {
            let mut shared = false;
            for phys in &self.small[..self.nsmall] {
                // SAFETY: `push` wrote each entry below `nsmall`.
                shared |= !crate::pageref::unref_or_free(unsafe { phys.assume_init() }, 0);
            }
            if shared { crate::pageref::released(); }
        } else { lost(self.nsmall); }
        self.nsmall = 0;
    }

    /// All frames are in: the lists, for the entry of the unmap's own flush.
    fn take_lists(&mut self, s: Span) -> (Vec<usize>, Vec<Vec<usize>>) {
        if self.nsmall != 0 { self.settle(s); }
        (core::mem::take(&mut self.list), core::mem::take(&mut self.full))
    }
}

/// Free `held` now if the flush `t` is already acknowledged, else queue it for the address space `owner`. The ticket stays where
/// it is until then: with one thread nobody has to acknowledge, and moving it about cost more than the rest of a small unmap.
#[inline]
fn free_after_flush(owner: usize, t: &mut crate::paging::FlushTicket, held: Held) {
    if crate::paging::flush_poll(t) { release_held(held); } else { defer(owner, t, held); }
}

#[inline(never)]
fn defer(owner: usize, t: &mut crate::paging::FlushTicket, held: Held) {
    let l = core::alloc::Layout::new::<Deferred>();
    // SAFETY: a layout of non-zero size.
    let p = if crate::failinj::fail(crate::failinj::DEFER) { core::ptr::null_mut() } else { unsafe { alloc::alloc::alloc(l) as *mut Deferred } };
    if p.is_null() {
        if wait_flushed(t) { release_held(held); } else { give_up(held); }
        return;
    }
    // SAFETY: a fresh block of the global allocator with the layout of `Deferred`, written before it becomes a Box.
    let b = unsafe { p.write(Deferred { owner, ticket: t.copy(), held, next: None }); Box::from_raw(p) };
    DEFERRED_FREES.fetch_add(1, Ordering::Relaxed);
    DEFERRED_LEN.fetch_add(1, Ordering::Relaxed);
    queue_deferred(b);
}

fn queue_deferred(mut b: Box<Deferred>) {
    let mut q = DEFERRED.lock();
    b.next = q.take();
    *q = Some(b);
}

/// Free frames whose translations the flush `t` drops, once every CPU has
/// acknowledged it. The caller drains the queue ([`drain_deferred_own`]) after
/// the address-space lock is dropped. A frame table goes in as its own chunks,
/// so no large allocation is made here, where memory is usually short.
fn free_prefill_after(owner: usize, t: crate::paging::FlushTicket, fill: Prefill) {
    let put = |frames, blocks| free_after_flush(owner, &mut t.copy(), Held { frames, blocks, ..Held::default() });
    match fill {
        Prefill::Block { phys, pages } => {
            let mut b = Vec::new();
            if b.try_reserve_exact(1).is_ok() { b.push((phys, pages_to_order(pages))); put(Vec::new(), b); }
            else if wait_flushed(&mut t.copy()) { buddy_free(phys, pages_to_order(pages)); }
        }
        Prefill::Pages(v) => for c in v.into_chunks() { put(c, Vec::new()); },
    }
}

/// Eager file copies that got per-page frames because no block was free.
pub static PREFILL_PAGED: AtomicUsize = AtomicUsize::new(0);

/// Release queued entries whose shootdowns completed. `wait`: bounded wait
/// for the others (call with no address-space lock held).
pub fn drain_deferred(wait: bool) { drain_deferred_inner(wait.then_some(None)); }

/// Whether any entry is queued.
pub fn deferred_waiting() -> bool { DEFERRED_LEN.load(Ordering::Acquire) != 0 }

/// Like `drain_deferred(true)` but waits only for the entries queued by
/// address space `owner` (the caller's own unmaps); every other entry is only
/// polled, so one munmap no longer convoys behind another process's slow ack.
pub fn drain_deferred_own(owner: usize) {
    if crate::paging::TLB_OFF.load(Ordering::Relaxed) & 8 != 0 { return drain_deferred_inner(Some(None)); }
    drain_deferred_inner(Some(Some(owner)));
}

/// [`drain_deferred`] for the allocator, before it refuses memory: the caller may hold any lock but the queue's, the heap's
/// and the reference table's. So entries with device ranges stay (their release calls a driver); their owner drains them.
/// With `wait` it also waits for what another CPU has just taken off the queue and is freeing: that memory is in neither place.
pub fn drain_deferred_pages(wait: bool) {
    drain_deferred_list(wait.then_some(None), false);
    if wait { wait_taken(); }
}

/// Entries taken off the queue to be freed, and those of them whose memory is free.
static TAKEN: AtomicUsize = AtomicUsize::new(0);
static FREED: AtomicUsize = AtomicUsize::new(0);
/// `FREED` + 1 at the end of the last wait that was in vain, 0 for none.
static WAITED_FOR: AtomicUsize = AtomicUsize::new(0);
/// Who waits in [`wait_taken`] now.
static TAKEN_WAITERS: AtomicUsize = AtomicUsize::new(0);
/// The longest wait there: a virtual CPU that the host stopped in the middle needs some milliseconds.
const TAKEN_WAIT_NS: u64 = 100_000_000;

/// Wait until as many entries were freed as are on their way now. It spins, as the wait for a flush does, for the caller may hold a
/// lock; the CPU that frees needs none but those `drain_deferred_pages` excludes. Not in an interrupt, which may have stopped it.
fn wait_taken() {
    let goal = TAKEN.load(Ordering::Acquire);
    let there = || FREED.load(Ordering::Acquire).wrapping_sub(goal) as isize >= 0;
    if there() || crate::atomic_pool::in_irq_context() { return; }
    // Somebody waited the full time for the CPU that is away, and nothing was freed since: not again.
    if WAITED_FOR.load(Ordering::Acquire) == FREED.load(Ordering::Acquire).wrapping_add(1) { return; }
    TAKEN_WAITERS.fetch_add(1, Ordering::AcqRel);
    let t0 = crate::paging::tlbstat::now_ns();
    while !there() && crate::paging::tlbstat::now_ns().saturating_sub(t0) < TAKEN_WAIT_NS {
        crate::paging::tlb_service_pending();
        core::hint::spin_loop();
    }
    TAKEN_WAITERS.fetch_sub(1, Ordering::AcqRel);
    if !there() { WAITED_FOR.store(FREED.load(Ordering::Acquire).wrapping_add(1), Ordering::Release); }
}

/// Unmaps whose memory still waits for a flush.
pub fn deferred_len() -> usize { DEFERRED_LEN.load(Ordering::Relaxed) }

/// Tests: no queued entry counts as flushed while set.
static HOLD_DEFERRED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
pub fn set_hold_deferred(on: bool) { HOLD_DEFERRED.store(on, Ordering::Relaxed); }
/// Tests: queue `frames` as an unmap whose flush is complete, but nobody looked yet.
pub fn test_defer(frames: Vec<usize>) {
    DEFERRED_LEN.fetch_add(1, Ordering::Relaxed);
    queue_deferred(Box::new(Deferred { owner: TEST_OWNER, ticket: crate::paging::FlushTicket::EMPTY, held: Held { frames, ..Held::default() }, next: None }));
}
/// No page-table root.
const TEST_OWNER: usize = 1;
/// Tests: is the entry of [`test_defer`] in the queue? Programs may queue others at any time.
pub fn test_queued() -> bool {
    let q = DEFERRED.lock();
    let mut at = q.as_deref();
    while let Some(d) = at {
        if d.owner == TEST_OWNER { return true; }
        at = d.next.as_deref();
    }
    false
}
/// Tests: while set, whoever has taken entries frees them only when somebody waits for that, or after a second.
static SLOW_FREE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
pub fn set_slow_free(on: bool) { SLOW_FREE.store(on, Ordering::Release); }
#[cold]
fn slow_free() {
    let t0 = crate::paging::tlbstat::now_ns();
    while SLOW_FREE.load(Ordering::Acquire) && TAKEN_WAITERS.load(Ordering::Acquire) == 0 && crate::paging::tlbstat::now_ns().saturating_sub(t0) < 1_000_000_000 {
        crate::paging::tlb_service_pending();
        core::hint::spin_loop();
    }
}

/// `None`: poll all. `Some(None)`: wait for all. `Some(Some(o))`: wait for owner `o`'s.
fn drain_deferred_inner(wait: Option<Option<usize>>) { drain_deferred_list(wait, true) }

/// An entry stays in the queue while somebody waits for its flush (on a copy of the ticket), so a CPU that needs memory
/// always finds it.
fn drain_deferred_list(wait: Option<Option<usize>>, dev: bool) {
    if DEFERRED_LEN.load(Ordering::Relaxed) == 0 { return; }
    // Waits left: one per entry there at the start, whatever is queued meanwhile. Usually the first wait covers all.
    let mut waits = None;
    loop {
        let (mut done, n, ticket) = take_flushed(wait, dev);
        if done.is_some() && SLOW_FREE.load(Ordering::Relaxed) { slow_free(); }
        // All memory first: a CPU that waits for it must not wait for a driver as well.
        let (mut shared, mut at) = (false, &mut done);
        while let Some(d) = at {
            shared |= d.held.free_pages();
            FREED.fetch_add(1, Ordering::Release);
            at = &mut d.next;
        }
        if shared { crate::pageref::released(); }
        while let Some(mut d) = done {
            done = d.next.take();
            release_held(core::mem::take(&mut d.held));
            DEFERRED_LEN.fetch_sub(1, Ordering::Relaxed); // after the release: 0 means nothing is on its way
        }
        let left: usize = waits.unwrap_or(n);
        let Some(mut t) = ticket.filter(|_| left != 0) else { return };
        waits = Some(left - 1);
        // After a wait that timed out the rest is not waited for: one CPU that does not answer must not stall every entry.
        if !crate::paging::flush_wait(&mut t) { DEFERRED_TIMEOUTS.fetch_add(1, Ordering::Relaxed); return; }
    }
}

/// Take the entries whose flush is complete off the queue. Of the others that `wait` asks for: how many there are, and the
/// ticket of the newest (a CPU that acknowledged it has acknowledged the older ones).
fn take_flushed(wait: Option<Option<usize>>, dev: bool) -> (Option<Box<Deferred>>, usize, Option<crate::paging::FlushTicket>) {
    let hold = HOLD_DEFERRED.load(Ordering::Relaxed);
    let (mut done, mut n, mut ticket) = (None, 0, None);
    let mut q = DEFERRED.lock();
    let mut at = &mut *q;
    while at.is_some() {
        let d = at.as_mut().unwrap();
        let skip = !dev && !d.held.dev.is_empty();
        if !skip && !hold && crate::paging::flush_poll(&mut d.ticket) {
            let mut d = at.take().unwrap();
            *at = d.next.take();
            d.next = done;
            done = Some(d);
            TAKEN.fetch_add(1, Ordering::Release); // under the lock: who finds the queue without it knows that it is on its way
            continue;
        }
        if !skip && match wait { None => false, Some(None) => true, Some(Some(o)) => d.owner == o } {
            n += 1;
            if ticket.is_none() { ticket = Some(d.ticket.copy()); }
        }
        at = &mut at.as_mut().unwrap().next;
    }
    (done, n, ticket)
}

static FILE_READ_HOOK:    AtomicUsize = AtomicUsize::new(0);
static FILE_RETAIN_HOOK:  AtomicUsize = AtomicUsize::new(0);
static FILE_RELEASE_HOOK: AtomicUsize = AtomicUsize::new(0);

/// Register the kernel's file-backing callbacks.  Must be called once during
/// boot, before the first file-backed VMA is created.
pub fn set_file_backing_hooks(read: FileReadFn, retain: FileRefFn, release: FileRefFn) {
    FILE_READ_HOOK.store(read as usize, Ordering::Release);
    FILE_RETAIN_HOOK.store(retain as usize, Ordering::Release);
    FILE_RELEASE_HOOK.store(release as usize, Ordering::Release);
}

/// `MADV_DONTFORK` marker kept in `VmaRegion::map_flags` (bit 31 is not a
/// user-visible mmap flag): `clone_as` skips such a region, so the child has
/// nothing there and the parent's guest-RAM frames never become CoW-shared.
pub const MAP_DONTFORK: u32 = 1 << 31;
/// `MADV_WIPEONFORK` marker, kept in the same way: a child gets the mapping without its pages, so they read as zeros there.
pub const MAP_WIPEONFORK: u32 = 1 << 20;
/// `MADV_GUARD_INSTALL` marker, kept in the same way: the VMA has no access rights until the guard is removed; the protection it
/// then gets back (and that mprotect changes meanwhile) is in the three bits from [`GUARD_PROT_SHIFT`] on.
pub const MAP_GUARD: u32 = 1 << 24;
const GUARD_PROT_SHIFT: u32 = 21;
const GUARD_PROT: u32 = 7 << GUARD_PROT_SHIFT;
/// `MADV_DONTDUMP` marker, likewise: the range stays out of core files.
pub const MAP_DONTDUMP: u32 = 1 << 26;
/// mlock marker, likewise (bit 13 is the MAP_LOCKED of mmap(2), which is never stored as such): the pages stay in memory.
pub const MAP_MLOCKED: u32 = 1 << 13;
/// With [`MAP_MLOCKED`]: locked as they come, not brought in by the lock (`MLOCK_ONFAULT`, `MCL_ONFAULT`).
pub const MAP_LOCK_ONFAULT: u32 = 1 << 14;
/// With [`MAP_MLOCKED`], for the main stack under mlockall: only what is above `AddressSpace::stack_from` counts and is brought in.
/// The mapping has its full size from the start here, while Linux counts a stack as it grows.
const MAP_LOCK_STACK: u32 = 1 << 15;
/// The mapping is (a part of) the stack that the program was started with. What is mapped over it, or moved away, is not.
const MAP_MAIN_STACK: u32 = 1 << 16;
pub const LOCK_BITS: u32 = MAP_MLOCKED | MAP_LOCK_ONFAULT | MAP_LOCK_STACK;
/// The size of a new stack on Linux (`stack_guard_gap` aside): 132 KiB. A stack counts for at least this much.
const STACK_LOCKED: usize = 33;
/// How many address spaces lock their future mappings (mlockall(MCL_FUTURE)). At 0 a new mapping has nothing to look for.
pub static LOCK_FUTURE_SPACES: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// What [`AddressSpace::look`] saw of a range.
pub struct RangeLook {
    /// It looked up to here: the end of the range, a locked mapping, or as far as one bounded hold goes.
    pub to: usize,
    /// Part of what it looked at is not mapped.
    pub hole: bool,
    /// The mapping at `to` is locked.
    pub locked: bool,
}

/// Range-invalidate hook (KVM stage 2): `fn(as_id, va, len)`, `as_id` being the
/// address space's page-table root. Called with the address space's `busy`
/// flag held, BEFORE frames of `[va, va+len)` are released, replaced, made
/// read-only or moved, so a hypervisor can unmap its stage-2 range, flush TLBs
/// and unpin. The hook must not take the address-space lock (lock order is
/// address space, then the hypervisor's own lock).
pub type RangeInvalidateFn = fn(as_id: usize, va: usize, len: usize);
/// The hook allocates nothing for a range of up to this many pages: write-back tells it when memory is short.
pub const HOOK_SMALL: usize = 64;
static RANGE_INVALIDATE_HOOK: AtomicUsize = AtomicUsize::new(0);

pub fn set_range_invalidate_hook(f: RangeInvalidateFn) {
    RANGE_INVALIDATE_HOOK.store(f as usize, Ordering::Release);
}

/// Notify the hook (one relaxed-cost atomic load when no hypervisor exists).
#[inline]
pub fn notify_range_invalidate(as_id: usize, va: usize, len: usize) {
    let f = RANGE_INVALIDATE_HOOK.load(Ordering::Acquire);
    if f != 0 && len != 0 {
        let f: RangeInvalidateFn = unsafe { core::mem::transmute(f) };
        f(as_id, va, len);
    }
}

/// Told the `AddressSpace::id` of an address space whose contents are about to go (exit, execve), once for each: what the
/// kernel keeps for a process by that id goes too (Linux AIO). May be interrupted, holds no lock of `mm`.
static SPACE_END_HOOK: AtomicUsize = AtomicUsize::new(0);

pub fn set_space_end_hook(f: fn(u64)) { SPACE_END_HOOK.store(f as usize, Ordering::Release); }

/// Reference a device range that a VMA maps (`phys`, `len` bytes). Called once
/// per device VMA that comes into being by aliasing (fork), and the release
/// once per device VMA that goes away (munmap, exit/exec teardown). The first
/// reference of a fresh `map_device` VMA is taken by its creator (sys_mmap),
/// not here. Lets a driver keep a device range (a virtio-gpu host-visible
/// window span) reserved until the last user mapping of it is gone.
pub type DeviceRefFn = fn(phys: usize, len: usize);
static DEVICE_RETAIN_HOOK:  AtomicUsize = AtomicUsize::new(0);
static DEVICE_RELEASE_HOOK: AtomicUsize = AtomicUsize::new(0);

/// Register the device-VMA reference callbacks (once, at boot).
pub fn set_device_vma_hooks(retain: DeviceRefFn, release: DeviceRefFn) {
    DEVICE_RETAIN_HOOK.store(retain as usize, Ordering::Release);
    DEVICE_RELEASE_HOOK.store(release as usize, Ordering::Release);
}

pub fn device_vma_retain(phys: usize, len: usize) {
    let f = DEVICE_RETAIN_HOOK.load(Ordering::Acquire);
    if f == 0 { return; }
    let f: DeviceRefFn = unsafe { core::mem::transmute(f) };
    f(phys, len)
}

pub fn device_vma_release(phys: usize, len: usize) {
    let f = DEVICE_RELEASE_HOOK.load(Ordering::Acquire);
    if f == 0 { return; }
    let f: DeviceRefFn = unsafe { core::mem::transmute(f) };
    f(phys, len)
}

/// Page-cache key of a backing file cap: a stable identity of the file
/// (mount + inode), 0 when its pages must not be shared through
/// [`crate::pagecache`].
pub type FileKeyFn = fn(file_cap: usize) -> u64;
static FILE_KEY_HOOK: AtomicUsize = AtomicUsize::new(0);

/// `page_mkwrite` of a shared writable mapping: may page `pgoff` of `file_cap` be written (the
/// filesystem charges the page against its space limit)? False: SIGBUS.
pub type FileMkwriteFn = fn(file_cap: usize, pgoff: u64) -> bool;
static FILE_MKWRITE_HOOK: AtomicUsize = AtomicUsize::new(0);
pub fn set_file_mkwrite_hook(f: FileMkwriteFn) { FILE_MKWRITE_HOOK.store(f as usize, Ordering::Release); }
fn file_mkwrite_ok(file_cap: usize, pgoff: u64) -> bool {
    let f = FILE_MKWRITE_HOOK.load(Ordering::Acquire);
    if f == 0 { return true; }
    let f: FileMkwriteFn = unsafe { core::mem::transmute(f) };
    f(file_cap, pgoff)
}

/// The sleeping `page_mkwrite` (xfsrw-wiring W3): a file system that must allocate or reserve blocks before a clean page of a
/// shared mapping becomes writable. `gate(cap, pgoff)` replaces the plain hook above when set and is asked under the
/// address-space lock (no sleep, one lookup): 0 = writable, 1 = SIGBUS, 2 = call `call(cap, pgoff)` first. On 2 the fault returns
/// [`FaultPlan::Mkwrite`]; the caller runs `call` with NO address-space lock held (false: SIGBUS), locks again and calls
/// [`AddressSpace::finish_mkwrite`], which plans the fault anew and dirties the page in the same lock hold. The permission is
/// never stored: nobody else can use it and it cannot go stale.
pub type FileMkwriteGateFn = fn(file_cap: usize, pgoff: u64) -> u8;
pub type FileMkwriteSleepFn = fn(file_cap: usize, pgoff: u64) -> bool;
static FILE_MKWRITE_GATE_HOOK: AtomicUsize = AtomicUsize::new(0);
static FILE_MKWRITE_SLEEP_HOOK: AtomicUsize = AtomicUsize::new(0);
pub fn set_file_mkwrite_sleep_hooks(gate: FileMkwriteGateFn, call: FileMkwriteSleepFn) {
    FILE_MKWRITE_SLEEP_HOOK.store(call as usize, Ordering::Release);
    FILE_MKWRITE_GATE_HOOK.store(gate as usize, Ordering::Release);
}
/// Run the sleeping `page_mkwrite` (task context, no lock held). True: the page may become writable.
pub fn file_mkwrite_sleep(file_cap: usize, pgoff: u64) -> bool {
    let f = FILE_MKWRITE_SLEEP_HOOK.load(Ordering::Acquire);
    if f == 0 { return true; }
    let f: FileMkwriteSleepFn = unsafe { core::mem::transmute(f) };
    f(file_cap, pgoff)
}
/// `Gone`: the frame is not the cached one any more (dropped, truncated): a store into it would be lost, the access is retried.
enum MkGate { Ok, Bus, Sleep(MkwriteFault), Gone }
/// Failure injection: time passes between the permission to write a page and the page being marked dirty.
fn mkw_stall() {
    if !crate::failinj::fail(crate::failinj::MKW_STALL) { return; }
    let end = crate::paging::tlbstat::now_ns() + 200_000_000;
    while crate::paging::tlbstat::now_ns() < end { core::hint::spin_loop(); }
}
/// The `page_mkwrite` decision of a write fault on page `pg` (frame `phys`, cache key `key`) of a shared mapping of `file_cap`;
/// on `Ok` the page has been marked dirty. `grant` is the completed sleeping call this fault is the second half of: it counts
/// only for exactly this page, and only if the page did not go clean (written back, dropped) since the call started.
fn mkwrite_gate(file_cap: usize, key: u64, pg: u64, phys: usize, grant: Option<&MkwriteFault>) -> MkGate {
    use crate::pagecache as pc;
    let g = FILE_MKWRITE_GATE_HOOK.load(Ordering::Acquire);
    let r = if g == 0 { !file_mkwrite_ok(file_cap, pg) as u8 } else {
        let g: FileMkwriteGateFn = unsafe { core::mem::transmute(g) };
        g(file_cap, pg)
    };
    if r == 0 { mkw_stall(); }
    match r {
        0 => if pc::mark_dirty(key, pg, phys) || key == 0 { MkGate::Ok } else { MkGate::Gone },
        2 => {
            if let Some(p) = grant.filter(|p| p.cap == file_cap && p.pgoff == pg) {
                match pc::mark_dirty_granted(key, pg, phys, p.stamp) {
                    pc::Granted::Dirtied => return MkGate::Ok,
                    pc::Granted::Gone => return if key == 0 { MkGate::Ok } else { MkGate::Gone },
                    pc::Granted::Stale => {}
                }
            }
            match pc::page_stamp(key, pg, phys) {
                Some(stamp) => MkGate::Sleep(MkwriteFault { cap: file_cap, pgoff: pg, stamp }),
                None => if key == 0 { MkGate::Ok } else { MkGate::Gone },
            }
        }
        _ => MkGate::Bus,
    }
}

/// May a write fault of a shared writable mapping of `file_cap` map the fault-around neighbours writable at once
/// (each neighbour still goes through `page_mkwrite`)? True for memory-backed files (no write-back to pay for).
pub type FileWfaultAroundFn = fn(file_cap: usize) -> bool;
static FILE_WFA_HOOK: AtomicUsize = AtomicUsize::new(0);
pub fn set_file_wfault_around_hook(f: FileWfaultAroundFn) { FILE_WFA_HOOK.store(f as usize, Ordering::Release); }
static FILE_WNEAR_HOOK: AtomicUsize = AtomicUsize::new(0);
/// Which of the `n` (at most 64) pages from `pgoff` on, the neighbours of a write fault, may be mapped writable without a store
/// of their own: bit `i` for page `pgoff + i`. One call for the whole window, so the file system is found and locked once.
pub type FileWnearFn = fn(file_cap: usize, pgoff: u64, n: usize) -> u64;
pub fn set_file_wnear_hook(f: FileWnearFn) { FILE_WNEAR_HOOK.store(f as usize, Ordering::Release); }
fn file_wnear(file_cap: usize, pgoff: u64, n: usize) -> u64 {
    let f = FILE_WNEAR_HOOK.load(Ordering::Acquire);
    if f == 0 || n == 0 { return 0; }
    let f: FileWnearFn = unsafe { core::mem::transmute(f) };
    f(file_cap, pgoff, n.min(64))
}

/// Put the pages of `[offset, offset + len)` into the page cache without copying them anywhere: enough for a shared mapping,
/// which maps the cached frames themselves. Returns the valid bytes; negative: not possible for this file now, read it with
/// [`file_read`].
pub type FileFillFn = fn(file_cap: usize, offset: u64, len: usize) -> isize;
static FILE_FILL_HOOK: AtomicUsize = AtomicUsize::new(0);
pub fn set_file_fill_hook(f: FileFillFn) { FILE_FILL_HOOK.store(f as usize, Ordering::Release); }
/// The first half of a [`FileFault`] that needs no copy (see [`FileFillFn`]); None: read into a buffer. No lock held.
pub fn file_fill(p: &FileFault) -> Option<isize> {
    if !p.maps_frames_only() { return None; }
    let f = FILE_FILL_HOOK.load(Ordering::Acquire);
    if f == 0 { return None; }
    let f: FileFillFn = unsafe { core::mem::transmute(f) };
    Some(f(p.cap, p.pos, p.len)).filter(|&n| n >= 0)
}
/// How many pages a fault of a shared mapping of `file_cap` may bring in at once, when the file system wants more than
/// `mm.fawin` (0: no wish). Anonymous memory files: nobody sees which of their pages exist but through mincore. The answer must
/// be the same for the whole life of a file, and only a file system whose [`FileWfaultAroundFn`] says yes may have a wish.
pub type FileFaultWindowFn = fn(file_cap: usize) -> usize;
static FILE_FAULT_WINDOW_HOOK: AtomicUsize = AtomicUsize::new(0);
pub fn set_file_fault_window_hook(f: FileFaultWindowFn) { FILE_FAULT_WINDOW_HOOK.store(f as usize, Ordering::Release); }
fn file_fault_window(file_cap: usize) -> usize {
    let f = FILE_FAULT_WINDOW_HOOK.load(Ordering::Acquire);
    if f == 0 { return 0; }
    let f: FileFaultWindowFn = unsafe { core::mem::transmute(f) };
    f(file_cap).min(FA_MAX)
}
fn file_wfault_around(file_cap: usize) -> bool {
    let f = FILE_WFA_HOOK.load(Ordering::Acquire);
    if f == 0 { return false; }
    let f: FileWfaultAroundFn = unsafe { core::mem::transmute(f) };
    f(file_cap)
}

/// Register the kernel's cap → page-cache key callback (see [`FileKeyFn`]).
/// Write the path of the backing file `file_cap` into `out`; returns its
/// length (0: unknown). For `/proc/<pid>/maps`; never called under `busy`.
pub type FileNameFn = fn(file_cap: usize, out: &mut [u8]) -> usize;
static FILE_NAME_HOOK: AtomicUsize = AtomicUsize::new(0);

pub fn set_file_name_hook(f: FileNameFn) {
    FILE_NAME_HOOK.store(f as usize, Ordering::Release);
}

/// The path `file_cap` was mapped through (see [`FileNameFn`]).
pub fn file_name(file_cap: usize, out: &mut [u8]) -> usize {
    let f = FILE_NAME_HOOK.load(Ordering::Acquire);
    if f == 0 || !is_file_backed(file_cap) { return 0; }
    let f: FileNameFn = unsafe { core::mem::transmute(f) };
    f(file_cap, out)
}

pub fn set_file_key_hook(f: FileKeyFn) {
    FILE_KEY_HOOK.store(f as usize, Ordering::Release);
}

/// Page-cache key of `file_cap` (0: not cacheable).
pub fn file_key(file_cap: usize) -> u64 {
    if !is_file_backed(file_cap) { return 0; }
    let f = FILE_KEY_HOOK.load(Ordering::Acquire);
    if f == 0 { return 0; }
    let f: FileKeyFn = unsafe { core::mem::transmute(f) };
    f(file_cap)
}

/// True for caps that name a registered backing file (not anonymous, not the
/// `usize::MAX` device-mapping sentinel).
#[inline]
pub fn is_file_backed(file_cap: usize) -> bool {
    file_cap != 0 && file_cap != usize::MAX
}

/// Read through the registered file hook (see [`FileReadFn`]). Public so
/// the scheduler's fault path can do the read with the address space
/// unlocked (see [`AddressSpace::plan_user_page_fault`]).
pub fn file_read(file_cap: usize, offset: u64, dst: *mut u8, len: usize) -> isize {
    let f = FILE_READ_HOOK.load(Ordering::Acquire);
    if f == 0 { return -5; }
    let f: FileReadFn = unsafe { core::mem::transmute(f) };
    f(file_cap, offset, dst, len)
}

/// Bumped (before any address space is visited) by every truncate/hole-punch
/// zap. A fault that read its backing with the address space unlocked
/// installs only if no zap started meanwhile: the bytes it read may predate
/// the shrink, and the zap may already have passed this address space. A
/// stale fault simply retries. Global: shrinks of mapped objects are rare,
/// so a false positive costs one re-read.
static BACKING_SHRINK_SEQ: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Note that an object's backing is about to be zapped (see
/// [`BACKING_SHRINK_SEQ`]). Call before visiting any address space.
pub fn backing_shrink_begin() {
    BACKING_SHRINK_SEQ.fetch_add(1, Ordering::SeqCst);
}

fn backing_seq() -> u64 { BACKING_SHRINK_SEQ.load(Ordering::SeqCst) }

/// One referenced frame of tmpfs/memfd object `vmo` holding byte `off`
/// (allocated zeroed if it is a hole), or None if `off` lies past the
/// object's end (or it is gone). Takes the VFS's tmpfs locks, so it is only
/// ever called with the address space unlocked. The flag: the batch ended
/// for want of memory.
pub type VmoPageFn = fn(vmo: u64, off: u64, out: &mut [usize]) -> (usize, bool);
/// Pages a VMO fault maps around the faulting one (aligned window).
pub const VMO_FAULT_AROUND: usize = 32;
static VMO_PAGE_HOOK: AtomicUsize = AtomicUsize::new(0);

/// Register the VFS's tmpfs/memfd page lookup (see [`VmoPageFn`]).
pub fn set_vmo_page_hook(f: VmoPageFn) {
    VMO_PAGE_HOOK.store(f as usize, Ordering::Release);
}

/// Acquire the frames of pages `off/4096 ..` into `out` through the
/// registered hook in one call (see [`VmoPageFn`]); returns how many
/// consecutive pages were acquired (0: none, the first is past the end),
/// and whether the next one failed for want of memory.
pub fn vmo_pages(vmo: u64, off: u64, out: &mut [usize]) -> (usize, bool) {
    let f = VMO_PAGE_HOOK.load(Ordering::Acquire);
    if f == 0 { return (0, false); }
    let f: VmoPageFn = unsafe { core::mem::transmute(f) };
    f(vmo, off, out)
}

/// Where every exec maps the time data page and, right after it, the vDSO image (`kernel::vdso`).
pub const VVAR_VA: usize = 0x0000_7fff_fe00_0000;
pub const VDSO_VA: usize = VVAR_VA + 0x1000;

/// Kernel-private `map_flags` bit (Linux never sets bit 30): the VMA is an
/// mmap(2) file mapping, so a page lying wholly past the file's *current*
/// end raises SIGBUS instead of being zero-filled, and the part of the last
/// page past EOF reads as zeros. ELF segments leave it clear: their span
/// past `p_filesz` is BSS and must zero-fill.
pub const MAP_EOF_SIGBUS: u32 = 1 << 30;
/// `map_flags` bit (kernel-private): file mapping from a noexec mount.
pub const MAP_NOEXEC_MOUNT: u32 = 1 << 28;
/// `map_flags` bit (kernel-private): MAP_SHARED mapping of a file opened without write access
/// (Linux clears VM_MAYWRITE): mprotect(PROT_WRITE) on it is EACCES.
pub const MAP_NOMAYWRITE: u32 = 1 << 27;
/// `map_flags` bit (kernel-private): a mapping of a tmpfs/memfd object made through a descriptor that was open for writing.
/// It counts as a writer of the file until it goes (Linux: the VMA holds the open file).
pub const MAP_WRITER: u32 = 1 << 25;
/// `map_flags` bit (kernel-private): nothing but the reservation of a range between two holds of the call that replaces what was there
/// ([`AddressSpace::set_placeholder`]).
pub const MAP_PLACEHOLDER: u32 = 1 << 19;

/// Every bit that `map_flags` uses, each once. A new marker goes in here.
const MAP_BITS: &[u32] = &[
    MAP_SHARED, MAP_PRIVATE, MAP_FIXED, MAP_ANONYMOUS, MAP_PLACEHOLDER, MAP_WRITER, MAP_NOMAYWRITE, MAP_NOEXEC_MOUNT, MAP_FILE_COPY,
    MAP_EOF_SIGBUS, MAP_DONTFORK, MAP_WIPEONFORK, MAP_GUARD, GUARD_PROT, MAP_DONTDUMP,
    MAP_MLOCKED, MAP_LOCK_ONFAULT, MAP_LOCK_STACK, MAP_MAIN_STACK,
];
const _: () = {
    let (mut i, mut seen) = (0, 0u32);
    while i < MAP_BITS.len() {
        assert!(MAP_BITS[i] != 0 && seen & MAP_BITS[i] == 0, "two markers of map_flags have the same bit");
        seen |= MAP_BITS[i];
        i += 1;
    }
};

/// How many pages of `[start, end)` count as locked in a mapping with `map_flags`, where a main stack counts from `stack_from` on.
/// A sum over parts of a range is the value of the range.
#[inline]
fn lock_cost(stack_from: usize, start: usize, end: usize, map_flags: u32) -> usize {
    if map_flags & MAP_MLOCKED == 0 { return 0; }
    let from = if map_flags & MAP_LOCK_STACK != 0 { stack_from } else { 0 };
    end.saturating_sub(start.max(from)) / PAGE_SIZE
}

/// Page flags of anonymous memory with protection `prot`.
fn anon_flags(prot: u32) -> PageFlags {
    let mut f = PageFlags::PRESENT | PageFlags::USER;
    if prot & PROT_WRITE != 0 { f |= PageFlags::WRITABLE; }
    if prot & PROT_EXEC != 0 { f |= PageFlags::EXECUTE; }
    f
}

/// Answer of [`AddressSpace::populate_step`].
pub enum Populate {
    /// Everything up to this address is there.
    Next(usize),
    /// This page has to be faulted in.
    Fault(usize),
    /// A negative errno: nothing is mapped, or the mapping does not allow it.
    Fail(isize),
}

/// Which mappings [`AddressSpace::lock_populate_step`] brings in.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LockFill {
    /// The locked ones, but those locked on fault; of the main stack what counts.
    Range,
    /// Of these the private ones that can be written.
    PrivateLocked,
}

/// Answer of [`AddressSpace::lock_populate_step`].
pub enum LockPopulate {
    /// Everything up to this address is there, or is not meant to be.
    Next(usize),
    /// This page has to be faulted in, for writing or not.
    Fault(usize, bool),
    /// A mapping that allows no access; the address is its end.
    NoAccess(usize),
}

/// The object behind `[start, stop)`, see [`AddressSpace::hole_at`].
pub struct Hole { pub start: usize, pub stop: usize, pub of: HoleOf }
pub enum HoleOf {
    /// Shared anonymous memory or a System V segment, and the page of it at `start`.
    Shm(alloc::sync::Arc<crate::shmem::ShmObj>, usize),
    /// A tmpfs or memfd object, and the byte of it at `start`.
    Vmo(u64, u64),
    /// A file of a mounted volume by its registry entry, and the byte of it at `start`. The caller takes a reference to the entry
    /// before it lets go of the address space.
    File(usize, u64),
}

/// What [`AddressSpace::futex_backing`] found at an address.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FutexBacking {
    /// No mapping covers the address.
    Unmapped,
    /// A private mapping: the futex is keyed by (address space, address).
    Private,
    /// A shared mapping: (kind, object, offset) names the futex in every
    /// address space that maps the same memory.
    Shared(u8, u64, u64),
    /// Shared, keyed physically, but the page is not faulted in yet.
    NotPresent,
}

/// Outcome of a user page fault.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fault {
    /// Resolved (or raced with a concurrent change): retry the access.
    Handled,
    /// Not mapped, or an access the mapping forbids: SIGSEGV.
    Segv,
    /// A file page past end of file, or a read error: SIGBUS.
    Bus,
    /// No frame (or page table) left for a user page: the caller runs the OOM
    /// killer and retries; it is never a bad access.
    Oom,
}

/// A file-backed fault whose read the caller performs with the address
/// space *unlocked*, then hands to [`AddressSpace::install_file_fault`].
#[derive(Clone, Copy, Debug)]
pub struct FileFault {
    pub cap:     usize,
    /// Page-aligned faulting address.
    pub page_va: usize,
    /// File byte offset backing `page_va`.
    pub pos:     u64,
    /// Bytes to read at `pos` (0: the window is pure BSS).
    pub len:     usize,
    /// Pages in the fault-around window, starting at `page_va`.
    pub window:  usize,
    pub eof_sigbus: bool,
    /// Page-cache key of the file (0: pages of this fault are not shared).
    pub key:     u64,
    /// The access was a write (a shared mapping then installs it writable).
    pub write:   bool,
    /// The mapping is MAP_SHARED.
    pub shared:  bool,
    /// [`BACKING_SHRINK_SEQ`] when the fault was planned.
    pub seq:     u64,
}

impl FileFault {
    /// Nothing but frames of the page cache can be installed for this fault: the bytes read are of no use.
    fn maps_frames_only(&self) -> bool { self.shared && self.key != 0 && self.eof_sigbus && self.len != 0 }

    /// The zeroed read buffer. When the whole window needs a contiguous block
    /// fragmented memory cannot give, the fault shrinks to its own page: the
    /// pages around it were only a bonus and fault on their own later. None:
    /// not even one page.
    pub fn bounce(&mut self) -> Option<Vec<u8>> {
        let mut v: Vec<u8> = Vec::new();
        if (self.len > PAGE_SIZE && crate::failinj::fail(crate::failinj::FAULT_WIN)) || v.try_reserve_exact(self.len).is_err() {
            if self.len <= PAGE_SIZE { return None; }
            self.len = PAGE_SIZE;
            self.window = 1;
            v.try_reserve_exact(self.len).ok()?;
        }
        v.resize(self.len, 0);
        Some(v)
    }
}

/// An absent page of a MAP_SHARED tmpfs/memfd VMA: the object's frame is
/// looked up with the address space unlocked (the tmpfs locks never nest
/// under `busy`), then [`AddressSpace::install_vmo_fault`] maps it.
pub struct VmoFault {
    pub vmo:     u64,
    /// Page-aligned faulting address.
    pub page_va: usize,
    /// Byte offset in the object backing `page_va`.
    pub off:     u64,
    /// First page of the fault-around window (<= `page_va`) and its length
    /// in pages, clamped to the VMA.
    pub win_va:  usize,
    pub win_n:   usize,
    /// [`BACKING_SHRINK_SEQ`] when the fault was planned.
    pub seq:     u64,
}

/// First half of a fault: either finished under the lock, or a file read to
/// do without it.
pub enum FaultPlan {
    Done(Fault),
    Read(FileFault),
    Vmo(VmoFault),
    /// A write to a clean page of a shared mapping whose file system wants a sleeping `page_mkwrite`: the caller unlocks the
    /// address space, calls [`file_mkwrite_sleep`], locks again and calls [`AddressSpace::finish_mkwrite`].
    Mkwrite(MkwriteFault),
}

/// Outcome of [`AddressSpace::debug_store`].
pub enum DebugStore {
    Done,
    Refused,
    /// The page has to be brought in first: carry the plan out and call again.
    Fault(FaultPlan),
    /// The page lies in a mapping without access rights and is not in memory: get its bytes and call again with them.
    Fetch(HiddenFrom),
}

/// Where a page of a mapping without access rights comes from, as seen at one moment: a store takes the bytes only while the
/// mapping still says the same and nothing was cut off a file since.
#[derive(Clone, Copy, PartialEq)]
pub struct HiddenFrom { pub load: HiddenLoad, seq: u64 }

/// Outcome of [`AddressSpace::load_no_access`].
#[derive(Clone, Copy, PartialEq)]
pub enum HiddenLoad {
    Done,
    Refused,
    /// The page is not in memory. Its first `len` bytes are at `pos` of the file `cap`, the rest is 0; `eof`: there is no page
    /// behind the end of the file.
    File { cap: usize, pos: u64, len: usize, eof: bool },
    /// The page is at `off` of the memory object `vmo`.
    Vmo { vmo: u64, off: u64 },
}

/// The page a sleeping `page_mkwrite` is needed for.
#[derive(Clone, Copy, Debug)]
pub struct MkwriteFault {
    pub cap: usize, pub pgoff: u64,
    /// `pagecache::page_stamp` before the call.
    stamp: u64,
}

/// VFS reference counting of the tmpfs/memfd object a VMA names, so the object
/// outlives its last descriptor while a lazily-mapped VMA may still fault.
/// `writer`: the VMA was made through a descriptor open for writing ([`MAP_WRITER`]).
pub type VmoRefFn = fn(vmo: u64, writer: bool);
static VMO_RETAIN_HOOK:  AtomicUsize = AtomicUsize::new(0);
static VMO_RELEASE_HOOK: AtomicUsize = AtomicUsize::new(0);

pub fn set_vmo_ref_hooks(retain: VmoRefFn, release: VmoRefFn) {
    VMO_RETAIN_HOOK.store(retain as usize, Ordering::Release);
    VMO_RELEASE_HOOK.store(release as usize, Ordering::Release);
}

/// The pages of tmpfs/memfd object `vmo` are about to be mapped executable: from now on the VFS synchronizes what it writes into
/// them. Takes the VFS's leaf lock of the objects, which every write holds: one that came before has its bytes in place for
/// the clean that follows the call, one that comes later finds the mark.
pub type VmoExecFn = fn(vmo: u64);
static VMO_EXEC_HOOK: AtomicUsize = AtomicUsize::new(0);

pub fn set_vmo_exec_hook(f: VmoExecFn) { VMO_EXEC_HOOK.store(f as usize, Ordering::Release); }

/// Before the clean and the first executable PTE. AArch64 only.
fn vmo_mark_exec(vmo: u64) {
    if !cfg!(target_arch = "aarch64") || vmo == 0 { return; }
    let f = VMO_EXEC_HOOK.load(Ordering::Acquire);
    if f == 0 { return; }
    let f: VmoExecFn = unsafe { core::mem::transmute(f) };
    f(vmo)
}

pub fn vmo_retain(vmo: u64, map_flags: u32) {
    if vmo == 0 { return; }
    let f = VMO_RETAIN_HOOK.load(Ordering::Acquire);
    if f == 0 { return; }
    let f: VmoRefFn = unsafe { core::mem::transmute(f) };
    f(vmo, map_flags & MAP_WRITER != 0)
}

pub fn vmo_release(vmo: u64, map_flags: u32) {
    if vmo == 0 { return; }
    let f = VMO_RELEASE_HOOK.load(Ordering::Acquire);
    if f == 0 { return; }
    let f: VmoRefFn = unsafe { core::mem::transmute(f) };
    f(vmo, map_flags & MAP_WRITER != 0)
}

pub fn file_retain(file_cap: usize) {
    let f = FILE_RETAIN_HOOK.load(Ordering::Acquire);
    if f == 0 { return; }
    let f: FileRefFn = unsafe { core::mem::transmute(f) };
    f(file_cap)
}

pub fn file_release(file_cap: usize) {
    let f = FILE_RELEASE_HOOK.load(Ordering::Acquire);
    if f == 0 { return; }
    let f: FileRefFn = unsafe { core::mem::transmute(f) };
    f(file_cap)
}

/// Pages a file-backed fault reads ahead in one go (64 KiB).
const FAULT_AROUND_PAGES: usize = 16;
/// Upper bound of `mm.fawin` (pages).
pub const FAWIN_MAX: usize = 128;
static FAWIN: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(FAULT_AROUND_PAGES);
static FAALIGN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// `mm.fawin=<pages>` (rounded down to a power of two, 1..=128) and `mm.faalign=0|1`.
pub fn set_fault_around(pages: usize, align: bool) {
    let p = pages.clamp(1, FAWIN_MAX);
    let p = 1usize << (usize::BITS - 1 - p.leading_zeros());
    FAWIN.store(p, core::sync::atomic::Ordering::Relaxed);
    FAALIGN.store(align, core::sync::atomic::Ordering::Relaxed);
}
/// Pages a batched anonymous fault mapped beyond the faulting one, per CPU:
/// set by [`AddressSpace::plan_user_page_fault`] (0 at its entry), read by the
/// fault entry to count minor faults per page mapped (the fault counters and
/// `rusage` keep meaning "pages first touched", as before the batching).
static FAULT_EXTRA: [AtomicUsize; 64] = [const { AtomicUsize::new(0) }; 64];
extern "C" { fn arch_cpu_id() -> usize; }
/// Extra pages the fault just handled on this CPU mapped (see `FAULT_EXTRA`).
pub fn fault_extra() -> usize {
    let c = unsafe { arch_cpu_id() };
    if c < 64 { FAULT_EXTRA[c].load(Ordering::Relaxed) } else { 0 }
}
/// Anonymous fault-around window (pages) for sequential first touches.
const ANON_AROUND: usize = 64;

/// Bottom of the window mmap places unhinted, non-MAP_FIXED mappings in (the
/// old bump cursor's start: 256 MiB above the dynamic loader at 768 MiB).
pub const MMAP_BASE: usize = 0x4000_0000;
/// Exclusive top of that window, well below the main stack at the top of the
/// user half (hints and MAP_FIXED may still go anywhere).
pub const MMAP_TOP: usize = 0x7F00_0000_0000;
/// Exclusive end of the addresses a mapping may cover. No mapping reaches
/// above it, whichever way it is made: the functions that make a VMA ask
/// [`user_range`], `brk` and the two `mremap_*` functions compare their new
/// end. Second line: `plan_fault` and `paging::map_page` refuse such a page.
///
/// x86-64 leaves the last page of the lower canonical half out, as Linux does
/// (`TASK_SIZE_MAX`): the address after an instruction at the end of that page
/// is not canonical, and CPUs fault in ring 0 on a return to one.
#[cfg(target_arch = "x86_64")]
pub const USER_VA_END: usize = 0x0000_8000_0000_0000 - PAGE_SIZE;
#[cfg(not(target_arch = "x86_64"))]
pub const USER_VA_END: usize = 0x0000_8000_0000_0000;

/// `[virt, virt + size)` as (first page, exclusive end, pages); `virt` is
/// rounded down and `size` up. None if it does not fit below [`USER_VA_END`].
fn user_range(virt: usize, size: usize) -> Option<(usize, usize, usize)> {
    let virt = virt & !(PAGE_SIZE - 1);
    let pages = size.div_ceil(PAGE_SIZE);
    let end = pages.checked_mul(PAGE_SIZE)?.checked_add(virt)?;
    (end <= USER_VA_END).then_some((virt, end, pages))
}

/// What `mremap` learns about its source range ([`AddressSpace::mremap_source`]).
#[derive(Clone, Copy, Debug)]
pub struct MremapSource {
    /// tmpfs/memfd object the range aliases (0: none).
    pub vmo: u64,
    /// Byte offset of the range's first page in that object.
    pub vmo_off: u64,
    /// A device aperture (never split or grown).
    pub device: bool,
    /// Private anonymous memory (what MREMAP_DONTUNMAP accepts).
    pub private_anon: bool,
    /// The range ends its VMA (growing in place is possible).
    pub ends_vma: bool,
    /// Private and writable: counts for RLIMIT_DATA.
    pub data: bool,
    pub locked: bool,
    /// Pages of the range that do not count as locked where they are (the unused part of the main stack), but would elsewhere.
    pub lock_spare: usize,
}

/// Room kept free above the brk break when the heap lies in the window.
const BRK_ROOM: usize = 256 << 20;

/// Per-process address space.
pub struct AddressSpace {
    pub page_table_root: usize,
    /// The VMAs, in no order, with holes. Read it freely (with the address space held); VMAs come, go and change
    /// their size only through `put_vma`, `take_vma` and `resize_vma`, which keep `index`, `free_slots`, `rss`, `locked`
    /// and `shape` in step.
    pub regions: Vec<Option<VmaRegion>>,
    /// Which slot holds which range, sorted by address.
    index: VmaIndex,
    /// The 2 MiB block whose empty page tables stay (`usize::MAX`: none yet), see [`Self::keeps_tables`].
    kept_block: usize,
    /// The block of the last small unmap if that was another one; the second time in a row it becomes `kept_block`.
    last_block: usize,
    /// Exactly the empty slots of `regions`; it has room for all of them, so emptying a slot takes no memory.
    free_slots: Vec<u32>,
    /// Resident pages of all VMAs (the sum of their `resident_pages`), for the peak `VmHWM`.
    rss: usize,
    /// Locked pages of all VMAs (the sum of `lock_cost`), for RLIMIT_MEMLOCK and `VmLck`.
    locked: usize,
    /// What a new mapping gets of [`LOCK_BITS`]: mlockall(MCL_FUTURE).
    lock_future: u32,
    /// The limit of the caller that set `lock_future`, in pages.
    future_limit: usize,
    /// From here on the main stack counts as locked (`MAP_LOCK_STACK`). Fixed when mlockall locks it.
    stack_from: usize,
    /// Virtual address where the heap begins (set by ELF loader; 0 = no heap).
    pub heap_start: usize,
    /// Where `execve` put the auxiliary vector on the stack (0: nowhere).
    pub auxv: usize,
    /// Current heap break (end of heap VMA).
    pub heap_end: usize,
    /// Exclusive-access flag, held (CAS true → work → store false) around
    /// every mutation of this address space — page-fault service, mmap/
    /// munmap/mprotect/brk, fork's CoW clone — *instead of* the global
    /// run-queue lock.  Address-space work allocates, copies whole pages,
    /// and waits on TLB-shootdown acknowledgements; doing that under the
    /// scheduler lock stalls every other CPU (see
    /// `sched::lock_leader_address_space`).
    pub busy: core::sync::atomic::AtomicBool,
    /// Set (under `busy`, before it is released) once the exiting owner has
    /// decided this space's contents are being torn down although other
    /// `Arc`s may still exist (an observer's transient clone, a debug hold).
    /// A taker that wins `busy` and sees it must release `busy` and use
    /// nothing: the regions and the page tables are gone or going.
    pub closed: core::sync::atomic::AtomicBool,
    /// `release_contents` has run (it is idempotent; the ring entry is
    /// written once, by the run that did the work).
    contents_released: bool,
    /// Bumped on every release of `busy`; a chunked operation compares it
    /// across its own unlock/relock to detect a foreign holder in between.
    pub lock_epoch: core::sync::atomic::AtomicU64,
    /// Changes whenever a VMA appears, goes, moves, is resized, or changes its protection or its slot in `regions` (not when only its
    /// pages change). Different address spaces never have the same value, so a list of slots taken earlier
    /// ([`VmaAhead`]) is exact as long as this is equal.
    shape: u64,
    /// Never used again, unlike the address of the page-table root: what keeps an address space by name keeps this.
    pub id: u64,
    /// One past the top of the main thread's stack VMA (0 = unknown), so
    /// `/proc/<pid>/status` can report `VmStk` and keep the stack out of
    /// `VmData`, as Linux's VM_STACK does. Set by whoever maps the stack.
    pub stack_top: usize,
    /// Set by `install_file_fault` when a shared mapping's page was not left in the page cache by the read (the caller
    /// retries the read a bounded number of times and then SIGBUSes: a file system that bypasses the cache must not livelock).
    pub nocache_miss: bool,
    /// Peak resident pages (`VmHWM`) and peak mapped pages (`VmPeak`), as of
    /// the last time either could have gone down. Linux's `hiwater_rss` /
    /// `hiwater_vm` scheme: resident and mapped totals only ever drop in
    /// `unmap_range` and `brk` shrink, so snapshotting there (plus the current
    /// value at read time) yields the exact peak with nothing on the fault
    /// path. See [`AddressSpace::mem_counters`].
    pub hiwater_rss: usize,
    pub hiwater_vm: usize,
    /// Kernel memory, in pages, that holds the argument strings of an execve in progress; anonymous memory of the process.
    pub arg_pages: AtomicUsize,
    /// Page faults serviced without / with file I/O (`minflt` / `majflt` of
    /// `/proc/<pid>/stat`, `getrusage`). Counted by `sched::page_fault`
    /// while it holds `busy`; atomics only so readers need not take it.
    pub min_flt: core::sync::atomic::AtomicU64,
    pub maj_flt: core::sync::atomic::AtomicU64,
    /// Index into `regions` of the last slot [`find`](Self::find) hit. Only a
    /// hint: `find` re-checks the slot it names, so a stale value (slot freed,
    /// reused, split, Vec shrunk) costs one fallback scan and is never wrong.
    /// Atomic because `find` takes `&self`; Relaxed is enough because the
    /// hint is never trusted.
    pub find_hint: AtomicUsize,
    /// Thread-group id of the process this space belongs to (0 = not yet
    /// attached to a Task). Set where the space gets its Task (fork, exec,
    /// clone); read only by the teardown ring (`/proc/leandros_asfree`).
    pub owner_tgid: AtomicUsize,
    /// membarrier(2) registrations (`MEMBARRIER_CMD_REGISTER_*` bits): copied by fork, empty after execve.
    pub membarrier: core::sync::atomic::AtomicU32,
    /// The ranges of the last mprotect calls, `flip_next` the oldest. Only a hint on what to join; a fork copies it.
    flips: [Flip; FLIPS],
    flip_next: usize,
}

/// First `shape` of the next address space.
static SHAPE_NEXT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static AS_ID_NEXT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

/// Entries of the address-space teardown ring.
pub const ASFREE_RING: usize = 256;
struct AsFreeSlot {
    /// Entry sequence number + 1 (0 = never written); stored last.
    seq: core::sync::atomic::AtomicU64,
    tgid: AtomicUsize,
    pages: AtomicUsize,
    pt_pages: AtomicUsize,
}
#[allow(clippy::declare_interior_mutable_const)]
const ASFREE_SLOT0: AsFreeSlot = AsFreeSlot {
    seq: core::sync::atomic::AtomicU64::new(0),
    tgid: AtomicUsize::new(0), pages: AtomicUsize::new(0), pt_pages: AtomicUsize::new(0),
};
static ASFREE_SLOTS: [AsFreeSlot; ASFREE_RING] = [ASFREE_SLOT0; ASFREE_RING];
/// Teardowns recorded so far (the next entry's sequence number).
static ASFREE_SEQ: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// One teardown ring entry: `(seq, owner tgid, pages whose refcount reached
/// zero, page-table pages freed)`.
pub type AsFreeEntry = (u64, usize, usize, usize);

fn asfree_record(tgid: usize, pages: usize, pt_pages: usize) {
    let n = ASFREE_SEQ.fetch_add(1, Ordering::Relaxed);
    let s = &ASFREE_SLOTS[(n as usize) % ASFREE_RING];
    s.seq.store(0, Ordering::Relaxed);
    // Seqlock writer: the 0 must be visible before any field store (a Release
    // store only orders what precedes it; aarch64 may otherwise reorder).
    core::sync::atomic::fence(Ordering::Release);
    s.tgid.store(tgid, Ordering::Relaxed);
    s.pages.store(pages, Ordering::Relaxed);
    s.pt_pages.store(pt_pages, Ordering::Relaxed);
    s.seq.store(n + 1, Ordering::Release);
}

/// Snapshot the teardown ring, oldest first. Returns the total number of
/// teardowns recorded since boot (more than [`ASFREE_RING`] means older
/// entries were overwritten).
pub fn asfree_snapshot(out: &mut Vec<AsFreeEntry>) -> u64 {
    let total = ASFREE_SEQ.load(Ordering::Acquire);
    let first = total.saturating_sub(ASFREE_RING as u64);
    for n in first..total {
        let s = &ASFREE_SLOTS[(n as usize) % ASFREE_RING];
        let a = s.seq.load(Ordering::Acquire);
        let (t, p, q) = (s.tgid.load(Ordering::Relaxed), s.pages.load(Ordering::Relaxed), s.pt_pages.load(Ordering::Relaxed));
        // Seqlock reader: the field loads must complete before the re-check.
        core::sync::atomic::fence(Ordering::Acquire);
        if a == n + 1 && s.seq.load(Ordering::Relaxed) == a { out.push((n, t, p, q)); }
    }
    total
}

/// Reschedule point for the arch walk that frees a dead address space's page tables, after each table of the second
/// lowest level (up to 512 tables freed): 10 GiB of memory have 5000 of them.
pub fn teardown_tables_point() { teardown_resched(); }

/// Called every [`TEARDOWN_BATCH`] pages of an address-space teardown:
/// `sched` registers `cond_resched` here (open an IRQ window, give up the CPU
/// if the tick asked for it; a no-op wherever sleeping is not allowed).
static TEARDOWN_RESCHED: core::sync::atomic::AtomicPtr<()> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// Pages freed between two reschedule points of a teardown. Freeing one page
/// costs well under a microsecond, so a batch is a few hundred microseconds
/// at most, while a multi-GiB address space is hundreds of thousands of
/// pages: seconds with IRQs masked when done in one go (`[WDOG]` on the PC).
pub const TEARDOWN_BATCH: usize = 512;

/// Install the teardown reschedule hook (see [`TEARDOWN_RESCHED`]).
pub fn register_teardown_resched(f: fn()) {
    TEARDOWN_RESCHED.store(f as *mut (), core::sync::atomic::Ordering::Release);
}

#[inline]
pub(crate) fn teardown_resched() {
    TEARDOWN_RESCHED_POINTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let p = TEARDOWN_RESCHED.load(core::sync::atomic::Ordering::Acquire);
    if !p.is_null() {
        let f: fn() = unsafe { core::mem::transmute(p) };
        f();
    }
}

/// Number of reschedule points the last teardowns passed (diagnostics: a
/// big teardown must show them, see memtest `teardown_irq_latency`).
pub static TEARDOWN_RESCHED_POINTS: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

impl Drop for AddressSpace {
    /// Unmap and free all VMAs, then release the page-table root page.
    ///
    /// Runs where the last reference goes: normally the exiting thread itself
    /// (`sched::release_exiting_address_space`), execve's displaced image, or
    /// the reaper. This is the authoritative cleanup path for per-process
    /// physical memory.
    ///
    /// Nobody else can reach this address space any more (no reference, not
    /// loaded on any CPU), so the work may be interrupted and preempted at
    /// any page boundary: every [`TEARDOWN_BATCH`] pages it passes a
    /// reschedule point. A multi-GiB teardown used to run start to end with
    /// IRQs masked.
    fn drop(&mut self) { self.release_contents(); }
}

impl AddressSpace {
    /// Tear down the CONTENTS (VMAs, backing pages, page-table tree), leaving
    /// the empty shell. Idempotent: the regions are taken, the root is zeroed
    /// after it is freed, and the teardown ring entry is written once, at the
    /// end of the run that did the work. Exit calls it explicitly (after
    /// `closed` is set under `busy`) whatever the `Arc` count; `Drop` calls it
    /// for every other last reference.
    pub fn release_contents(&mut self) {
        if self.contents_released { return; }
        self.set_lock_future(0, 0);
        self.contents_released = true;
        let f = SPACE_END_HOOK.load(Ordering::Acquire);
        if f != 0 {
            // SAFETY: only `set_space_end_hook` stores here.
            let f: fn(u64) = unsafe { core::mem::transmute(f) };
            f(self.id);
        }
        let mut batch = 0usize;
        let mut freed = 0usize;
        let mut pt_freed = 0usize;
        let mut shared = false;
        // No CPU has a dying address space loaded, but one may still cache translations of it: they go before any page does. Without
        // an answer neither the pages nor the tables are returned.
        let root = self.page_table_root;
        let flushed = root == 0 || (Span { root, va: 0, pages: usize::MAX }).flush_now();
        // Free all VMA backing pages.
        self.index.clear();
        self.free_slots = Vec::new(); // the table stays empty from here on
        self.rss = 0;
        self.locked = 0;
        for slot in self.regions.iter_mut() {
            if let Some(region) = slot.take() {
                // A process may have 65 000 mappings with hardly a page in them.
                batch += 8;
                if batch >= TEARDOWN_BATCH {
                    batch = 0;
                    teardown_resched();
                }
                if !flushed {
                    if region.lazy { lost(region.lazy_pages.present().count()); }
                    else if region.file_cap != usize::MAX && region.phys != 0 { lost(1 << pages_to_order((region.end - region.start) / PAGE_SIZE)); }
                } else if region.lazy {
                    for (_, phys) in region.lazy_pages.present() {
                        if crate::pageref::unref_or_free(phys, 0) { freed += 1; } else { shared = true; }
                        batch += 1;
                        if batch >= TEARDOWN_BATCH {
                            batch = 0;
                            teardown_resched();
                        }
                    }
                    batch += region.lazy_pages.scan_cost(0, usize::MAX);
                    if batch >= TEARDOWN_BATCH { batch = 0; teardown_resched(); }
                } else if region.file_cap == usize::MAX {
                    device_vma_release(region.phys, region.end - region.start);
                } else if region.phys != 0 {
                    let pages = (region.end - region.start) / PAGE_SIZE;
                    buddy_free(region.phys, pages_to_order(pages));
                    freed += pages;
                }
                if is_file_backed(region.file_cap) {
                    file_release(region.file_cap);
                }
                vmo_release(region.vmo, region.map_flags);
            }
        }
        if shared { crate::pageref::released(); }
        // Free the page-table tree: every intermediate node `map_page`
        // allocated on the way down, then the root (PGD on AArch64, PML4 on
        // x86-64). Every level below the root was allocated by this address
        // space's own mappings (fork maps page by page into a fresh root;
        // nothing shares tables between roots), so the whole user tree goes
        // with it. Until 2026-09-18 only the root was returned, and every
        // PDPT/PD/PT page a process ever touched leaked for the rest of the
        // boot — ~50 pages per `brush -c true`, ~1000 per greeter chain.
        // The leaves were unmapped or discarded above, so the walk frees
        // nodes only (see `arch_free_user_page_tables`).
        if root != 0 {
            if flushed {
                pt_freed = unsafe { crate::paging::free_user_page_tables(root) };
                buddy_free(root, 0);
            } else {
                let mut at = 0;
                while at != usize::MAX {
                    // SAFETY: the tables are this address space's own and stay.
                    let (n, next) = unsafe { crate::paging::count_user_page_tables(root, at, 128) };
                    lost(n);
                    at = next;
                }
            }
            self.page_table_root = 0;
        }
        asfree_record(self.owner_tgid.load(Ordering::Relaxed), freed, pt_freed);
    }
}

impl AddressSpace {
    pub fn new(page_table_root: usize) -> Self {
        Self::with_regions(page_table_root, alloc::vec::Vec::with_capacity(24))
    }

    /// Like [`new`](Self::new) but the region table (24 slots at first) is allocated
    /// fallibly: `None` on OOM (the caller returns ENOMEM) instead of the
    /// infallible-alloc panic.
    pub fn try_new(page_table_root: usize) -> Option<Self> {
        let mut v: alloc::vec::Vec<Option<VmaRegion>> = alloc::vec::Vec::new();
        v.try_reserve_exact(24).ok()?;
        Some(Self::with_regions(page_table_root, v))
    }

    /// Fallible `Box<AddressSpace>` for exec. On OOM the page-table root is
    /// released through the normal drop path and `None` is returned, so the
    /// caller must not free `page_table_root` itself.
    pub fn try_new_boxed(page_table_root: usize) -> Option<alloc::boxed::Box<Self>> {
        let me = match Self::try_new(page_table_root) {
            Some(m) => m,
            None => { drop(Self::new_empty(page_table_root)); return None; }
        };
        let layout = core::alloc::Layout::new::<Self>();
        let p = unsafe { alloc::alloc::alloc(layout) } as *mut Self;
        if p.is_null() { drop(me); return None; }
        unsafe { p.write(me); Some(alloc::boxed::Box::from_raw(p)) }
    }

    /// Shell with an empty (unallocated) region table; the caller sizes it.
    pub fn new_empty(page_table_root: usize) -> Self {
        Self::with_regions(page_table_root, alloc::vec::Vec::new())
    }

    fn with_regions(page_table_root: usize, regions: alloc::vec::Vec<Option<VmaRegion>>) -> Self {
        Self {
            page_table_root,
            regions,
            index: VmaIndex::new(),
            kept_block: usize::MAX,
            last_block: usize::MAX,
            free_slots: Vec::new(),
            rss: 0,
            locked: 0,
            lock_future: 0,
            future_limit: 0,
            stack_from: 0,
            heap_start: 0,
            auxv: 0,
            heap_end: 0,
            busy: core::sync::atomic::AtomicBool::new(false),
            closed: core::sync::atomic::AtomicBool::new(false),
            contents_released: false,
            arg_pages: AtomicUsize::new(0),
            nocache_miss: false,
            lock_epoch: core::sync::atomic::AtomicU64::new(0),
            shape: SHAPE_NEXT.fetch_add(1 << 32, Ordering::Relaxed),
            id: AS_ID_NEXT.fetch_add(1, Ordering::Relaxed),
            stack_top: 0,
            hiwater_rss: 0,
            hiwater_vm: 0,
            min_flt: core::sync::atomic::AtomicU64::new(0),
            maj_flt: core::sync::atomic::AtomicU64::new(0),
            find_hint: AtomicUsize::new(0),
            owner_tgid: AtomicUsize::new(0),
            membarrier: core::sync::atomic::AtomicU32::new(0),
            flips: [Flip { start: 0, end: 0, calls: 0 }; FLIPS],
            flip_next: 0,
        }
    }

    /// Map `size` bytes (rounded up to pages) at virtual address `virt`,
    /// backed by freshly allocated physical pages.
    ///
    /// Returns `true` on success, `false` if OOM or the VMA table is full.
    pub fn map(&mut self, virt: usize, size: usize, flags: PageFlags) -> bool {
        if size == 0 { return note_fail(FAIL_ZERO_SIZE); }
        let pages = (size + PAGE_SIZE - 1) / PAGE_SIZE;
        let phys = match buddy_alloc(pages_to_order(pages)) {
            Some(p) => p,
            None    => return note_fail(FAIL_BUDDY),
        };
        // Zero the backing memory via HHDM virtual address.
        unsafe { (crate::phys_to_virt(phys) as *mut u8).write_bytes(0, pages * PAGE_SIZE); }
        match self.map_prefilled(virt, size, flags, phys) {
            Ok(()) => true,
            Err(t) => { free_prefill_after(self.page_table_root, t, Prefill::Block { phys, pages }); false }
        }
    }

    /// Frames for an eager file-copy mapping of `size` bytes, to fill *before*
    /// they are published with [`map_prefill`](Self::map_prefill). Not zeroed.
    ///
    /// One contiguous block when the allocator has one at hand: it is mapped,
    /// unmapped and freed as a whole (one free instead of one per page, and no
    /// frame table). It is only tried, quietly: no page-cache reclaim, no dip
    /// into the reserve, no failure message. Otherwise per-page frames, so a
    /// fragmented machine with enough free memory still serves the mapping.
    /// `go_on` is called at least every 256 allocations of that second way (the caller
    /// opens an interrupt window there); false gives everything back.
    pub fn alloc_prefill(size: usize, go_on: &mut dyn FnMut() -> bool) -> Option<Prefill> {
        if size == 0 { return None; }
        let order = pages_to_order(size.div_ceil(PAGE_SIZE));
        if order < crate::buddy::MAX_ORDER && !crate::buddy::below_reserve(1usize << order) {
            if let Some(phys) = crate::memcg::alloc(order, || crate::buddy::try_alloc(order)) {
                return Some(Prefill::Block { phys, pages: size.div_ceil(PAGE_SIZE) });
            }
        }
        let pages = Self::alloc_prefill_pages(size, go_on);
        // A cgroup's refusal was answered here, with ENOMEM or by a try that did get the memory: the next page fault must
        // not take it for its own.
        crate::memcg::forget_refusal();
        let pages = pages?;
        PREFILL_PAGED.fetch_add(1, Ordering::Relaxed);
        Some(Prefill::Pages(pages))
    }

    /// Publish `fill` (from [`alloc_prefill`](Self::alloc_prefill) for the same
    /// `size`, already filled) at `virt`. `fill` is left empty either way: the
    /// frames belong to the VMA, or on failure are freed once no CPU can hold a
    /// translation to them (run [`drain_deferred_own`] after the lock is dropped).
    ///
    /// With `mm.copytrack` every page is mapped read-only until its first write, so that smaps can tell the pages the process
    /// changed ([`VmaRegion::tracks_copy`]). That needs one slot per page: without memory for them the block stays whole, and
    /// its writes are not seen.
    pub fn map_prefill(&mut self, virt: usize, size: usize, flags: PageFlags, fill: &mut Prefill, prot: u32) -> bool {
        if let (true, &mut Prefill::Block { phys, pages }) = (COPY_TRACK.load(Ordering::Relaxed), &mut *fill) {
            let mut slots = crate::pagevec::PageVec::new();
            if slots.try_set_run(0, phys, pages) {
                free_eager_tail(phys, pages);
                *fill = Prefill::Pages(slots);
            }
        }
        let res = match fill {
            Prefill::Block { phys, .. } => self.map_prefilled_prot(virt, size, flags, *phys, prot),
            Prefill::Pages(pages) => self.map_prefilled_pages(virt, size, flags, pages, prot),
        };
        let left = core::mem::replace(fill, Prefill::Pages(crate::pagevec::PageVec::new()));
        match res {
            Ok(()) => true,
            Err(t) => { free_prefill_after(self.page_table_root, t, left); false }
        }
    }

    /// Frames for an eager file-copy mapping of `size` bytes, as one slot per
    /// page (not contiguous as a whole: runs of adjacent frames come from
    /// opportunistic larger blocks, taken quietly, and the rest from single
    /// pages), so a fragmented machine with plenty of free memory still
    /// serves it. The table itself is a `PageVec` (one-page chunks), for the
    /// same reason. All or nothing: on failure everything taken is returned,
    /// and a fill that cannot finish is refused before it takes a frame. That is
    /// asked again every `CHECK_PAGES` pages taken, as others (a second fill)
    /// take memory meanwhile: it must not push other processes into the OOM
    /// killer on its way to ENOMEM.
    /// Contents are not zeroed. Publish with [`map_prefilled_pages`](Self::map_prefilled_pages)
    /// or release with [`free_prefill_pages`](Self::free_prefill_pages).
    fn alloc_prefill_pages(size: usize, go_on: &mut dyn FnMut() -> bool) -> Option<crate::pagevec::PageVec> {
        if size == 0 { return None; }
        let pages = size.div_ceil(PAGE_SIZE);
        const CHECK_PAGES: usize = 1024; // 4 MiB, also the largest run taken at once
        if !crate::buddy::user_fill_fits(pages, go_on) { return None; }
        let mut out = crate::pagevec::PageVec::new();
        if !out.try_prepare(0, pages) { return None; }
        // Highest order still worth trying; lowered when an attempt fails so a
        // fragmented heap is probed once per order, not once per block.
        let mut cap = CHECK_PAGES.trailing_zeros() as usize;
        let mut have = 0usize;
        let (mut calls, mut checked) = (0usize, 0usize); // allocations and pages at the last check
        while have < pages {
            calls += 1;
            if calls == 256 || have - checked >= CHECK_PAGES {
                (calls, checked) = (0, have);
                if !(go_on() && crate::buddy::user_fill_fits(pages - have, go_on)) {
                    Self::free_prefill_pages(&out);
                    return None;
                }
            }
            let rem = pages - have;
            let mut order = ((usize::BITS - 1 - rem.leading_zeros()) as usize).min(cap);
            let mut got = None;
            while order > 0 {
                if !crate::buddy::below_reserve(1usize << order) {
                    got = crate::memcg::alloc(order, || crate::buddy::try_alloc_nodrain(order));
                    if got.is_some() { break; }
                }
                order -= 1;
                cap = order;
            }
            if got.is_none() && crate::buddy::below_reserve(1) && !crate::buddy::user_fill_free(rem.min(CHECK_PAGES), go_on) {
                Self::free_prefill_pages(&out);
                return None;
            }
            match got.or_else(|| buddy_alloc_user(0)) {
                Some(p) => { out.set_run(have, p, 1usize << order); have += 1usize << order; }
                // Others took what was just made free (not a cgroup's limit): once more, as long as there is cache to take.
                None if crate::buddy::below_reserve(1) => {}
                None => { Self::free_prefill_pages(&out); return None; }
            }
        }
        Some(out)
    }

    /// Return frames from [`alloc_prefill_pages`](Self::alloc_prefill_pages) that were not mapped.
    fn free_prefill_pages(pages: &crate::pagevec::PageVec) {
        for (_, p) in pages.present() { buddy_free(p, 0); }
    }

    /// Install a private file-copy VMA over `pages` (from
    /// [`alloc_prefill_pages`](Self::alloc_prefill_pages) for the same `size`,
    /// already filled): a populated lazy anonymous-private region, so fork,
    /// munmap, mprotect and exit treat it like any anonymous memory. On
    /// success the frames belong to the VMA and `pages` is left empty; on
    /// failure they stay with the caller.
    fn map_prefilled_pages(&mut self, virt: usize, size: usize, flags: PageFlags, pages: &mut crate::pagevec::PageVec, prot: u32) -> Result<(), crate::paging::FlushTicket> {
        let install = prot & PROT_ACCESS != 0;
        if size == 0 { note_fail(FAIL_ZERO_SIZE); return Err(crate::paging::FlushTicket::EMPTY); }
        let n = size.div_ceil(PAGE_SIZE);
        if pages.len() != n { note_fail(FAIL_ZERO_SIZE); return Err(crate::paging::FlushTicket::EMPTY); }
        let slot = match self.alloc_vma_slot(virt) {
            Some(i) => i,
            None    => { note_fail(FAIL_NO_VMA_SLOT); return Err(crate::paging::FlushTicket::EMPTY); }
        };
        let (virt, end, _) = match user_range(virt, size) {
            Some(r) => r,
            None    => { note_fail(FAIL_VA_OVERFLOW); return Err(crate::paging::FlushTicket::EMPTY); }
        };
        if self.occupied(virt, end) { note_fail(FAIL_VMA_OVERLAP); return Err(crate::paging::FlushTicket::EMPTY); }
        // Nothing is written yet: see `VmaRegion::tracks_copy`.
        let entry = if COPY_TRACK.load(Ordering::Relaxed) { flags & !PageFlags::WRITABLE } else { flags };
        for i in 0..n {
            if !install { break; }
            let ok = unsafe { map_page(self.page_table_root, virt + i * PAGE_SIZE, pages[i], entry) };
            if !ok {
                for j in 0..i {
                    unsafe { unmap_page(self.page_table_root, virt + j * PAGE_SIZE); }
                }
                // The caller frees the frames next: a sibling thread that touched
                // the range meanwhile must not keep a translation to them.
                note_fail(FAIL_PTE_INSTALL);
                return Err(tlb_flush_range_start(self.page_table_root, virt, i));
            }
        }
        self.put_vma(slot, VmaRegion {
            start: virt,
            end,
            phys: 0,
            flags,
            lazy: true,
            lazy_pages: core::mem::replace(pages, crate::pagevec::PageVec::new()),
            lazy_count: n,
            prot:      prot,
            map_flags: MAP_PRIVATE | MAP_FILE_COPY,
            file_cap:  0,
            file_off:  0,
            file_len:  0,
            cow:       false,
            written:   Words::new(),
            shm:       None,
            shm_pgoff: 0,
            vmo: 0,
            via: 0,
            fa: FaState::default(),
        });
        Ok(())
    }

    /// Install an eager anonymous-private VMA over `phys` (a block from
    /// [`Prefill::Block`] of the same `size`, already filled by the caller).
    /// The block's ownership passes to the VMA on success; on failure it
    /// stays with the caller. Filling before publishing matters: once the
    /// VMA is in `regions`, a sibling thread's munmap may free the block,
    /// so it must never be written through the direct map afterwards
    /// without the address-space lock.
    fn map_prefilled(&mut self, virt: usize, size: usize, flags: PageFlags, phys: usize) -> Result<(), crate::paging::FlushTicket> {
        let mut prot = PROT_READ;
        if flags.contains(PageFlags::WRITABLE) { prot |= PROT_WRITE; }
        if flags.contains(PageFlags::EXECUTE)  { prot |= PROT_EXEC; }
        self.map_prefilled_prot(virt, size, flags, phys, prot)
    }

    /// [`map_prefilled`](Self::map_prefilled) recording POSIX protection
    /// `prot` at creation. A `prot` without any access right installs no
    /// PTE at all (the frames stay owned by the VMA; a later mprotect maps
    /// them), so no accessible entry ever exists for a PROT_NONE mapping.
    fn map_prefilled_prot(&mut self, virt: usize, size: usize, flags: PageFlags, phys: usize, prot: u32) -> Result<(), crate::paging::FlushTicket> {
        let install = prot & PROT_ACCESS != 0;
        if size == 0 { note_fail(FAIL_ZERO_SIZE); return Err(crate::paging::FlushTicket::EMPTY); }

        let slot = match self.alloc_vma_slot(virt) {
            Some(i) => i,
            None    => { note_fail(FAIL_NO_VMA_SLOT); return Err(crate::paging::FlushTicket::EMPTY); }
        };

        // Align virt down and size up to page granularity.
        let (virt, end, pages) = match user_range(virt, size) {
            Some(r) => r,
            None    => { note_fail(FAIL_VA_OVERFLOW); return Err(crate::paging::FlushTicket::EMPTY); }
        };

        // Reject if the new range overlaps any existing VMA.
        if self.occupied(virt, end) { note_fail(FAIL_VMA_OVERLAP); return Err(crate::paging::FlushTicket::EMPTY); }
        // Map each page.  If any individual mapping fails (OOM in page-table
        // node allocation), unmap the pages already installed and report
        // failure; the caller still owns (and frees) the block.
        for i in 0..pages {
            if !install { break; }
            let ok = unsafe {
                map_page(
                    self.page_table_root,
                    virt + i * PAGE_SIZE,
                    phys + i * PAGE_SIZE,
                    flags,
                )
            };
            if !ok {
                // Roll back already-mapped pages; the caller frees the block
                // next, so no sibling thread may keep a translation to it.
                for j in 0..i {
                    unsafe { unmap_page(self.page_table_root, virt + j * PAGE_SIZE); }
                }
                note_fail(FAIL_PTE_INSTALL);
                return Err(tlb_flush_range_start(self.page_table_root, virt, i));
            }
        }

        self.put_vma(slot, VmaRegion {
            start: virt,
            end:   virt + pages * PAGE_SIZE,
            phys,
            flags,
            lazy: false,
            lazy_pages: crate::pagevec::PageVec::new(),
            lazy_count: 0,
            prot,
            map_flags: MAP_ANONYMOUS | MAP_PRIVATE,
            file_cap:  0,
            file_off:  0,
            file_len:  0,
            cow:       false,
            written:   Words::new(),
            shm:       None,
            shm_pgoff: 0,
            vmo: 0,
            via: 0,
            fa: FaState::default(),
        });
        Ok(())
    }

        /// Map `size` bytes (rounded up to pages) at virtual address `virt`,
        /// backed by an existing physical address (e.g., a hardware framebuffer).
        ///
        /// The VMA records the rights that `flags` gives. Without `may_write` it never gets write access
        /// ([`MAP_NOMAYWRITE`]), and `flags` must not ask for it.
        ///
        /// Returns `true` on success, `false` if the VMA table is full or mapping fails.
        pub fn map_device(&mut self, virt: usize, phys: usize, size: usize, flags: PageFlags, may_write: bool) -> bool {
        if !may_write && flags.contains(PageFlags::WRITABLE) { return false; }
        if size == 0 { return note_fail(FAIL_ZERO_SIZE); }

        let slot = match self.alloc_vma_slot(virt) {
            Some(i) => i,
            None    => return note_fail(FAIL_NO_VMA_SLOT),
        };

        // Align virt/phys down and size up to page granularity.
        let phys  = phys & !(PAGE_SIZE - 1);
        let (virt, end, pages) = match user_range(virt, size) {
            Some(r) => r,
            None    => return note_fail(FAIL_VA_OVERFLOW), // overflow → reject
        };

        // Reject if the new range overlaps any existing VMA.
        if self.occupied(virt, end) { return note_fail(FAIL_VMA_OVERLAP); }

        // Map each page to the specified physical address.
        for i in 0..pages {
            let v = virt + i * PAGE_SIZE;
            let p = phys + i * PAGE_SIZE;
            unsafe {
                if !crate::paging::map_page(self.page_table_root, v, p, flags) {
                    for j in 0..i {
                        crate::paging::unmap_page(self.page_table_root, virt + j * PAGE_SIZE);
                    }
                    return note_fail(FAIL_PTE_INSTALL);
                }
            }
        }

        self.put_vma(slot, VmaRegion {
            start: virt,
            end,
            phys,
            flags,
            lazy: false,
            lazy_pages: crate::pagevec::PageVec::new(),
            lazy_count: 0,
            prot:      {
                let mut p = PROT_READ;
                if flags.contains(PageFlags::WRITABLE) { p |= PROT_WRITE; }
                if flags.contains(PageFlags::EXECUTE)  { p |= PROT_EXEC; }
                p
            },
            map_flags: MAP_SHARED | if may_write { 0 } else { MAP_NOMAYWRITE }, // Devices are shared
            file_cap:  usize::MAX, // Special marker for device mappings (do not free)
            file_off:  0,
            file_len:  0,
            cow:       false,
            written:   Words::new(),
            shm:       None,
            shm_pgoff: 0,
            vmo: 0,
            via: 0,
            fa: FaState::default(),
        });

        true
        }


    /// Reserve a virtual address range without allocating physical pages.
    ///
    /// Each page is allocated and mapped on the first access that faults into
    /// it.  Mirrors `mmap(PROT_…, MAP_ANONYMOUS | MAP_PRIVATE | MAP_SHARED, …)`
    /// with no `MAP_POPULATE` flag; `is_shared` records which of
    /// `MAP_PRIVATE`/`MAP_SHARED` the caller actually requested so a later
    /// `fork()` knows whether to CoW-protect this region or share it with
    /// full permissions (see `mm::cow::clone_as`).
    ///
    /// Returns `true` on success, `false` if the VMA table is full or the range
    /// overlaps an existing VMA.
    pub fn map_lazy(&mut self, virt: usize, size: usize, flags: PageFlags, is_shared: bool) -> bool {
        self.map_lazy_obj(virt, size, flags, is_shared, None)
    }

    /// Map the System V segment `seg`, all of it, at `virt`: a shared [`map_lazy`](Self::map_lazy) of an object that
    /// is already there. `prot` as for [`set_prot`](Self::set_prot).
    pub fn map_shm(&mut self, virt: usize, size: usize, flags: PageFlags, prot: u32, seg: crate::shmem::ShmMap) -> bool {
        if !self.map_lazy_obj(virt, size, flags, true, Some(seg)) { return false; }
        self.set_prot(virt, prot);
        true
    }

    /// The next piece, at most `max` bytes, of the System V attachment made at `addr`: `(object, start, length)`. A piece
    /// belongs to it when it lies where that attachment had put its page (Linux `shmdt`). `of`: only this object.
    pub fn shm_piece(&self, addr: usize, max: usize, of: Option<&alloc::sync::Arc<crate::shmem::ShmObj>>)
        -> Option<(alloc::sync::Arc<crate::shmem::ShmObj>, usize, usize)> {
        let r = self.overlapping(addr, usize::MAX).find(|r| r.shm.as_ref().is_some_and(|m| m.sysv().is_some()
            && r.start.checked_sub(r.shm_pgoff * PAGE_SIZE) == Some(addr) && of.is_none_or(|o| alloc::sync::Arc::ptr_eq(o, m))))?;
        let obj: &alloc::sync::Arc<crate::shmem::ShmObj> = r.shm.as_ref()?;
        Some((obj.clone(), r.start, (r.end - r.start).min(max)))
    }

    fn map_lazy_obj(&mut self, virt: usize, size: usize, flags: PageFlags, is_shared: bool, obj: Option<crate::shmem::ShmMap>) -> bool {
        if size == 0 { return note_fail(FAIL_ZERO_SIZE); }

        let slot = match self.alloc_vma_slot(virt) {
            Some(i) => i,
            None    => return note_fail(FAIL_NO_VMA_SLOT),
        };

        let (virt, end, _) = match user_range(virt, size) {
            Some(r) => r,
            None    => return note_fail(FAIL_VA_OVERFLOW),
        };

        if self.occupied(virt, end) { return note_fail(FAIL_VMA_OVERLAP); }

        self.put_vma(slot, VmaRegion {
            start: virt,
            end,
            phys: 0,
            flags,
            lazy: true,
            lazy_pages: crate::pagevec::PageVec::new(),
            lazy_count: 0,
            prot:      PROT_READ | PROT_WRITE,
            map_flags: MAP_ANONYMOUS | if is_shared { MAP_SHARED } else { MAP_PRIVATE },
            file_cap:  0,
            file_off:  0,
            file_len:  0,
            cow:       false,
            written:   Words::new(),
            // Shared: one object for every mapping this VMA will ever be
            // forked or split into (see `crate::shmem`).
            shm:       if obj.is_some() { obj } else if is_shared { Some(crate::shmem::ShmMap::new(crate::shmem::ShmObj::new())) } else { None },
            shm_pgoff: 0,
            vmo: 0,
            via: 0,
            fa: FaState::default(),
        });
        true
    }

    /// Map a run of already-allocated physical frames as a `MAP_SHARED`
    /// region, aliasing the frames rather than copying them.
    ///
    /// This is the K1 shared-VMO primitive: the frames belong to a tmpfs/memfd
    /// VMO (see `servers/vfs`), and the caller has **already** taken one
    /// `pageref` reference per frame (pin-before-publish, under the VMO lock).
    /// The VMA is shaped exactly like an already-faulted anonymous
    /// `MAP_SHARED` lazy region — `lazy = true` with `lazy_pages` pre-filled,
    /// `map_flags = MAP_SHARED`, `file_cap = 0`, `cow = false`, PTEs installed
    /// eagerly — so every existing fork/munmap/exit path handles it unchanged:
    /// `clone_as`'s `MAP_SHARED` branch pageref-incs and shares the frames,
    /// `unmap_range`/`AddressSpace::drop` `unref_or_free` them.
    ///
    /// The transferred +1 per frame becomes the VMA's reference, released by
    /// munmap/exit. This method therefore does **not** call `pageref::inc`.
    /// On any failure it unmaps whatever it installed and `unref_or_free`s
    /// **all** passed frames (dropping the caller's pins), returning `false`.
    pub fn map_shared_frames(&mut self, virt: usize, frames: &[usize], flags: PageFlags) -> bool {
        self.map_vmo_frames(virt, frames, flags, false)
    }

    /// `MAP_PRIVATE` twin of [`map_shared_frames`](Self::map_shared_frames): the
    /// VMA aliases the object's frames (each pinned +1 by the caller) but is a
    /// copy-on-write region. PTEs are installed read-only whatever `flags` say;
    /// the first store to a page finds it with another owner (the object) and
    /// takes the ordinary CoW promotion, copying it privately, so the file
    /// never sees the write. `mprotect(PROT_WRITE)` and fork follow the same
    /// rule as for any private region.
    pub fn map_private_vmo_frames(&mut self, virt: usize, frames: &[usize], flags: PageFlags) -> bool {
        self.map_vmo_frames(virt, frames, flags, true)
    }

    fn map_vmo_frames(&mut self, virt: usize, frames: &[usize], flags: PageFlags, private: bool) -> bool {
        let pte_flags = if private { flags & !PageFlags::WRITABLE } else { flags };
        if frames.is_empty() {
            return note_fail(FAIL_ZERO_SIZE);
        }

        let release_all = || {
            for &phys in frames {
                if phys != 0 { crate::pageref::unref_or_free(phys, 0); }
            }
        };

        let slot = match self.alloc_vma_slot(virt) {
            Some(i) => i,
            None    => return note_fail(FAIL_NO_VMA_SLOT),
        };

        let (virt, end, pages) = match user_range(virt, frames.len() * PAGE_SIZE) {
            Some(r) => r,
            None    => { release_all(); return note_fail(FAIL_VA_OVERFLOW); }
        };

        if self.occupied(virt, end) { release_all(); return note_fail(FAIL_VMA_OVERLAP); }

        // The frame table first (fallible), so no PTE needs undoing for it.
        let mut lazy_tab = crate::pagevec::PageVec::new();
        if !lazy_tab.try_prepare(0, pages) { release_all(); return note_fail(FAIL_NO_HEAP); }
        for i in 0..pages { lazy_tab[i] = frames[i]; }

        if flags.contains(PageFlags::EXECUTE) {
            // The object's bytes were written through the data side.
            for &phys in frames { crate::pagecache::clean_for_exec(phys, 0, PAGE_SIZE); }
            crate::pagecache::invalidate_icache();
        }

        // Install a PTE for each frame. On failure, roll back the PTEs already
        // installed, then release every pin.
        for i in 0..pages {
            let ok = unsafe {
                map_page(self.page_table_root, virt + i * PAGE_SIZE, frames[i], pte_flags)
            };
            if !ok {
                for j in 0..i {
                    unsafe { unmap_page(self.page_table_root, virt + j * PAGE_SIZE); }
                }
                release_all();
                return note_fail(FAIL_PTE_INSTALL);
            }
        }

        self.put_vma(slot, VmaRegion {
            start: virt,
            end,
            phys: 0,
            flags,
            lazy: true,
            lazy_pages: lazy_tab,
            lazy_count: pages,
            prot:      {
                let mut p = PROT_READ;
                if flags.contains(PageFlags::WRITABLE) { p |= PROT_WRITE; }
                if flags.contains(PageFlags::EXECUTE)  { p |= PROT_EXEC; }
                p
            },
            map_flags: if private { MAP_PRIVATE } else { MAP_SHARED },
            file_cap:  0,
            file_off:  0,
            file_len:  0,
            cow:       private,
            written:   Words::new(),
            shm:       None,
            shm_pgoff: 0,
            vmo: 0,
            via: 0,
            fa: FaState::default(),
        });
        true
    }

    /// Reserve a file-backed virtual range without reading any data.
    ///
    /// The first access to each page faults; `handle_user_page_fault` then
    /// allocates the page and populates it from the backing file identified
    /// by `file_cap` (bytes `file_off .. file_off + file_len`; anything past
    /// that extent within the VMA is zero-filled — ELF BSS).  The mapping is
    /// private: pages diverge from the file once written and fork CoW-shares
    /// them like anonymous memory.
    ///
    /// Takes one reference on `file_cap` (released when the VMA is destroyed).
    pub fn map_lazy_file(
        &mut self,
        virt: usize,
        size: usize,
        flags: PageFlags,
        file_cap: usize,
        file_off: u64,
        file_len: u64,
    ) -> bool {
        self.map_lazy_file_with(virt, size, flags, file_cap, file_off, file_len, MAP_PRIVATE)
    }

    /// `mmap(2)` of a regular file, `MAP_PRIVATE`: demand-paged like an exec
    /// segment, but with Linux end-of-file semantics ([`MAP_EOF_SIGBUS`]):
    /// the whole VMA may be read from the file, and what the file no longer
    /// covers at fault time is SIGBUS (whole pages) or zeros (last page).
    /// Pages are private copies from the first fault, so a write needs no
    /// copy-on-write of its own; fork shares them CoW like anonymous memory.
    pub fn map_private_file(
        &mut self,
        virt: usize,
        size: usize,
        flags: PageFlags,
        file_cap: usize,
        file_off: u64,
    ) -> bool {
        let span = ((size + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)) as u64;
        self.map_lazy_file_with(virt, size, flags, file_cap, file_off, span,
                                MAP_PRIVATE | MAP_EOF_SIGBUS)
    }

    /// `mmap(2)` of a regular file, `MAP_SHARED`, from a descriptor open for
    /// writing: every page is the file's page-cache frame itself
    /// ([`crate::pagecache`]), so stores are visible to read(2) and to every
    /// other mapping at once, and reach the file through write-back. A page
    /// is mapped read-only until its first write, which marks it dirty in
    /// the cache. Same end-of-file rules as [`map_private_file`]; fork shares
    /// the frames (no copy-on-write).
    ///
    /// [`map_private_file`]: Self::map_private_file
    pub fn map_shared_file(
        &mut self,
        virt: usize,
        size: usize,
        flags: PageFlags,
        file_cap: usize,
        file_off: u64,
    ) -> bool {
        if !self.map_shared_file_held(virt, size, flags, file_cap, file_off, file_fault_window(file_cap), 0) { return false; }
        file_retain(file_cap);
        true
    }

    /// [`map_shared_file`](Self::map_shared_file) by a caller that has a reference to `file_cap` and knows the pages the file wants a
    /// fault (`wide`) and its page-cache key (0: not known). If this returns true the reference is the mapping's, which gives it back when it goes.
    pub fn map_shared_file_held(&mut self, virt: usize, size: usize, flags: PageFlags, file_cap: usize, file_off: u64, wide: usize, key: u64)
        -> bool
    {
        let span = ((size + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)) as u64;
        let fa = FaState { wide: wide as u8, key: if wide != 0 { key } else { 0 }, ..Default::default() };
        self.map_lazy_file_held(virt, size, flags, file_cap, file_off, span, MAP_SHARED | MAP_EOF_SIGBUS, fa)
    }

    fn map_lazy_file_with(
        &mut self,
        virt: usize,
        size: usize,
        flags: PageFlags,
        file_cap: usize,
        file_off: u64,
        file_len: u64,
        map_flags: u32,
    ) -> bool {
        // The caller has a reference of its own meanwhile.
        let ok = self.map_lazy_file_held(virt, size, flags, file_cap, file_off, file_len, map_flags, FaState::default());
        if ok { file_retain(file_cap); }
        ok
    }

    /// The mapping takes over a reference of the caller's if this returns true.
    fn map_lazy_file_held(
        &mut self,
        virt: usize,
        size: usize,
        flags: PageFlags,
        file_cap: usize,
        file_off: u64,
        file_len: u64,
        map_flags: u32,
        fa: FaState,
    ) -> bool {
        if size == 0 { return note_fail(FAIL_ZERO_SIZE); }
        if !is_file_backed(file_cap) { return note_fail(FAIL_BAD_FILECAP); }

        let slot = match self.alloc_vma_slot(virt) {
            Some(i) => i,
            None    => return note_fail(FAIL_NO_VMA_SLOT),
        };

        let (virt, end, _) = match user_range(virt, size) {
            Some(r) => r,
            None    => return note_fail(FAIL_VA_OVERFLOW),
        };

        if self.occupied(virt, end) { return note_fail(FAIL_VMA_OVERLAP); }

        let mut prot = PROT_READ;
        if flags.contains(PageFlags::WRITABLE) { prot |= PROT_WRITE; }
        if flags.contains(PageFlags::EXECUTE)  { prot |= PROT_EXEC; }

        self.put_vma(slot, VmaRegion {
            start: virt,
            end,
            phys: 0,
            flags,
            lazy: true,
            lazy_pages: crate::pagevec::PageVec::new(),
            lazy_count: 0,
            prot,
            map_flags,
            file_cap,
            file_off,
            file_len,
            cow:       false,
            written:   Words::new(),
            shm:       None,
            shm_pgoff: 0,
            vmo: 0,
            via: 0,
            fa,
        });
        true
    }

    /// Handle a user-mode page fault at `fault_va`.
    ///
    /// Looks up the VMA that contains `fault_va`.  Three cases:
    ///   - Not backed yet (lazy VMA, page never faulted in): allocate one
    ///     4 KiB physical page, zero it, map it.
    ///   - Backed, write fault, `region.cow`: promote — copy the page (or
    ///     reuse it in place if we're already the sole remaining owner) and
    ///     remap it writable in this address space only.
    ///   - Backed, anything else: a real protection violation.
    ///
    /// Returns `true` if the fault was handled (execution can resume), or `false`
    /// if `fault_va` is not within any VMA, or it's a genuine protection
    /// violation (segmentation fault either way).
    pub fn handle_user_page_fault(&mut self, fault_va: usize, is_write: bool) -> bool {
        self.user_page_fault(fault_va, is_write) == Fault::Handled
    }

    /// [`handle_user_page_fault`] with the SIGSEGV/SIGBUS distinction, doing
    /// any file read *while this address space is held*. Only for callers
    /// that already hold it (prefault, the ELF loader); the scheduler's
    /// fault entry splits the work with [`plan_user_page_fault`] instead.
    ///
    /// [`handle_user_page_fault`]: Self::handle_user_page_fault
    /// [`plan_user_page_fault`]: Self::plan_user_page_fault
    pub fn user_page_fault(&mut self, fault_va: usize, is_write: bool) -> Fault {
        match self.plan_user_page_fault(fault_va, is_write) {
            FaultPlan::Done(f) => f,
            FaultPlan::Read(mut p) => {
                if p.len != 0 && crate::failinj::fail(crate::failinj::BOUNCE) { return Fault::Oom; }
                let Some(mut bounce) = p.bounce() else { return Fault::Oom };
                let got = if p.len == 0 { 0 } else {
                    file_read(p.cap, p.pos, bounce.as_mut_ptr(), p.len)
                };
                self.install_file_fault(&p, &bounce, got)
            }
            // The tmpfs lookup must not run under `busy`; kernel accesses
            // reach these pages through the unlocked path (prefault_range
            // stops at them), so only a stray locked caller lands here.
            FaultPlan::Vmo(_) => Fault::Bus,
            // The sleeping page_mkwrite cannot run under `busy`: the same stray-locked-caller case.
            FaultPlan::Mkwrite(_) => Fault::Bus,
        }
    }

    /// Second half of a tmpfs/memfd fault: map `frames` (one reference each,
    /// from [`vmo_pages`]; the pages of the fault-around window starting at
    /// `p.win_va`, possibly fewer than `p.win_n`) for `p`. Re-validated as
    /// [`install_file_fault`](Self::install_file_fault) is; on any mismatch
    /// the references are dropped and the access retries. Pages already
    /// mapped are left alone; the faulting page missing is SIGBUS.
    pub fn install_vmo_fault(&mut self, p: &VmoFault, frames: &[usize]) -> Fault {
        match self.faulting(p.page_va, |a, slot| a.install_vmo_fault_in(slot, p, frames)) {
            Some(f) => f,
            None => {
                for &f in frames { crate::pageref::unref_or_free(f, 0); }
                Fault::Handled
            }
        }
    }

    fn install_vmo_fault_in(&mut self, slot: usize, p: &VmoFault, frames: &[usize]) -> Fault {
        let release_all = |from: usize| {
            for &f in &frames[from.min(frames.len())..] { crate::pageref::unref_or_free(f, 0); }
        };
        if backing_seq() != p.seq { release_all(0); return Fault::Handled; }
        let page_table_root = self.page_table_root;
        let region = self.regions[slot].as_mut().unwrap();
        let page_idx = (p.page_va - region.start) / PAGE_SIZE;
        if !region.lazy || region.vmo != p.vmo
            || region.file_off + (page_idx * PAGE_SIZE) as u64 != p.off
            || region.lazy_pages.get(page_idx).copied().unwrap_or(0) != 0
            || p.win_va < region.start
            || p.win_va + p.win_n * PAGE_SIZE > region.end
        {
            release_all(0);
            return Fault::Handled;
        }
        let first = (p.page_va - p.win_va) / PAGE_SIZE;
        if frames.len() <= first { release_all(0); return Fault::Bus; }
        // A private (CoW) mapping shares the object's frame: read-only, the
        // first store copies it.
        let install = if region.cow { region.flags & !PageFlags::WRITABLE } else { region.flags };
        let base_idx = (p.win_va - region.start) / PAGE_SIZE;
        if !region.lazy_pages.try_prepare(base_idx, base_idx + frames.len()) {
            release_all(0);
            return Fault::Oom;
        }
        if region.flags.contains(PageFlags::EXECUTE) {
            // An executable page (a tmpfs exec image) holds bytes written through the data side.
            vmo_mark_exec(region.vmo);
            for (i, &phys) in frames.iter().enumerate() {
                if region.lazy_pages[base_idx + i] == 0 { crate::pagecache::clean_for_exec(phys, 0, PAGE_SIZE); }
            }
            crate::pagecache::invalidate_icache();
        }
        for (i, &phys) in frames.iter().enumerate() {
            let idx = base_idx + i;
            if region.lazy_pages[idx] != 0 { crate::pageref::unref_or_free(phys, 0); continue; }
            let va = p.win_va + i * PAGE_SIZE;
            if !unsafe { map_page(page_table_root, va, phys, install) } {
                crate::pageref::unref_or_free(phys, 0);
                if i == first { release_all(i + 1); return Fault::Oom; }
                release_all(i + 1);
                break;
            }
            region.lazy_pages[idx] = phys;
            region.lazy_count += 1;
        }
        Fault::Handled
    }

    /// First half of a user page fault.
    ///
    /// Looks up the VMA that contains `fault_va`:
    ///   - Not backed yet, anonymous: allocate one zeroed page and map it.
    ///   - Not backed yet, file-backed: return the read to perform
    ///     ([`FaultPlan::Read`]). The caller reads with the address space
    ///     *unlocked* — file I/O is milliseconds, and holding `busy` across
    ///     it stalls every sibling thread's fault and mm syscall — then
    ///     calls [`install_file_fault`](Self::install_file_fault).
    ///   - Backed, write fault, `region.cow`: promote — copy the page (or
    ///     reuse it in place if we're already the sole remaining owner) and
    ///     remap it writable in this address space only.
    ///   - Backed, anything else: a real protection violation.
    #[inline]
    pub fn plan_user_page_fault(&mut self, fault_va: usize, is_write: bool) -> FaultPlan {
        self.plan_fault(fault_va, is_write, None)
    }

    /// Second half of a [`FaultPlan::Mkwrite`] whose sleeping call succeeded (address space locked again). The address space may
    /// have changed completely meanwhile, so the fault is planned anew; a page that went clean since the call started, or a
    /// plan that needs the lock dropped, is left to the retried access (`Handled`).
    pub fn finish_mkwrite(&mut self, fault_va: usize, p: &MkwriteFault) -> Fault {
        match self.plan_fault(fault_va, true, Some(p)) { FaultPlan::Done(f) => f, _ => Fault::Handled }
    }

    fn plan_fault(&mut self, fault_va: usize, is_write: bool, grant: Option<&MkwriteFault>) -> FaultPlan {
        if fault_va >= USER_VA_END { return FaultPlan::Done(Fault::Segv); }
        {
            let c = unsafe { arch_cpu_id() };
            if c < 64 { FAULT_EXTRA[c].store(0, Ordering::Relaxed); }
        }

        self.faulting(fault_va, |a, slot| a.plan_fault_in(slot, fault_va, is_write, grant))
            .unwrap_or(FaultPlan::Done(Fault::Segv)) // not mapped at all
    }

    /// Run `f` on the slot of the VMA that holds `va`, and count the pages it installs. None: no such VMA.
    #[inline(always)]
    fn faulting<R>(&mut self, va: usize, f: impl FnOnce(&mut Self, usize) -> R) -> Option<R> {
        let slot = self.slot_of(va)?;
        let had = self.regions[slot].as_ref().map_or(0, |r| r.lazy_count);
        let out = f(self, slot);
        let has = self.regions[slot].as_ref().map_or(0, |r| r.lazy_count);
        self.rss = (self.rss + has).saturating_sub(had);
        Some(out)
    }

    fn plan_fault_in(&mut self, slot: usize, fault_va: usize, is_write: bool, grant: Option<&MkwriteFault>) -> FaultPlan {
        let page_va = fault_va & !(PAGE_SIZE - 1);
        let page_table_root = self.page_table_root;
        let region = self.regions[slot].as_mut().unwrap();

        if !region.lazy {
            return FaultPlan::Done(Fault::Segv);
        }
        // PROT_NONE: no access at all — pthread stack guards (musl maps the
        // whole thread stack PROT_NONE and mprotects all but the guard), and
        // reservations. Such a VMA never has PTEs installed (see `mprotect`,
        // `cow::clone_as`), so every touch lands here. Until 2026-09-26 the
        // fault path ignored `prot`: a read of a guard page got a fresh zero
        // page and a write livelocked on the read-only PTE it installed.
        if region.prot & PROT_ACCESS == 0 {
            return FaultPlan::Done(Fault::Segv);
        }

        // Compute the page index within this VMA.
        let page_idx = (page_va - region.start) / PAGE_SIZE;

        let lazy_phys = region.lazy_pages.get(page_idx).copied().unwrap_or(0);
        if lazy_phys != 0 {
            // First write to a page of a shared file mapping: the frame is
            // the file's cached page, so the write goes to it in place — mark
            // it dirty for write-back and make this PTE writable. A frame the
            // cache no longer holds (invalidated or truncated; the walk that
            // drops it here is on its way) must not take the store, which
            // would go with it: drop it now, the retried access finds the
            // file's page or SIGBUS.
            if is_write && region.map_flags & MAP_SHARED != 0 && is_file_backed(region.file_cap)
                && region.flags.contains(PageFlags::WRITABLE) && region.clean_file_page(page_idx)
            {
                if !region.reserve_written(page_idx) { return FaultPlan::Done(Fault::Oom); }
                if let Some(pg) = region.cache_pgoff(page_idx) {
                    match mkwrite_gate(region.file_cap, file_key(region.file_cap), pg, lazy_phys, grant) {
                        MkGate::Ok => {}
                        MkGate::Bus => return FaultPlan::Done(Fault::Bus),
                        MkGate::Sleep(p) => return FaultPlan::Mkwrite(p),
                        MkGate::Gone => {
                            region.lazy_pages[page_idx] = 0;
                            region.lazy_count = region.lazy_count.saturating_sub(1);
                            unsafe { unmap_page(page_table_root, page_va); }
                            // Not acknowledged: the reference stays, see `free_after_flush`.
                            if (Span { root: page_table_root, va: page_va, pages: 1 }).flush_now() { crate::pageref::unref_or_free(lazy_phys, 0); } else { lost(1); }
                            return FaultPlan::Done(Fault::Handled);
                        }
                    }
                }
                if !unsafe { map_page(page_table_root, page_va, lazy_phys, region.flags) } {
                    return FaultPlan::Done(Fault::Oom); // no memory for its page table
                }
                tlb_flush_local_page(page_va);
                region.set_written(page_idx, true);
                return FaultPlan::Done(Fault::Handled);
            }
            // A first write to a clean private file page in a writable VMA:
            // from now on it is this process's own (anonymous) copy. The
            // frame may be shared with the page cache (and through it with
            // every other process mapping that file page), so it takes the
            // copy-on-write promotion below: copied while it has another
            // owner, upgraded in place once it is this mapping's alone.
            let clean_write = is_write && region.flags.contains(PageFlags::WRITABLE)
                && region.clean_file_page(page_idx);
            // A write the mapping does not allow, also to a page shared with a fork sibling: the promotion below would map it
            // read-only again, and the access would fault for ever (in the kernel's own copies beyond the reach of SIGKILL).
            if is_write && region.prot & PROT_WRITE == 0 && !region.flags.contains(PageFlags::WRITABLE) {
                return FaultPlan::Done(Fault::Segv);
            }
            // Page already present. A write to a CoW-shared page needs a
            // promotion (below). Any other fault on a present page is most
            // likely a *concurrent* fault: a sibling thread touched the same
            // fresh page, lost the race on the per-AS fault lock, and by the
            // time it got here the winner had already mapped the page. If
            // the region's protections allow the access, resume — the retry
            // will succeed. Only an access the region forbids is a real
            // protection violation.
            if !(is_write && (region.cow || clean_write)) {
                if is_write && region.prot & PROT_WRITE == 0 { return FaultPlan::Done(Fault::Segv); }
                // Its entry may still be on the way (an mprotect of a big range between two holds) or have found no memory
                // for its table: put it there, or the retry would come back here.
                if !unsafe { map_page(page_table_root, page_va, lazy_phys, region.pte_flags(page_idx, lazy_phys)) } {
                    return FaultPlan::Done(Fault::Oom);
                }
                tlb_flush_local_page(page_va);
                return FaultPlan::Done(Fault::Handled);
            }

            return FaultPlan::Done(region.promote(page_table_root, page_idx, lazy_phys));
        }

        // ── Absent page ───────────────────────────────────────────────────────
        //
        // File-backed VMAs (demand-paged exec images and private mmap(2) of
        // a file) fault around: a run of following absent pages is read in
        // the same fault, so one gathered file read (which the filesystem
        // turns into few multi-block device requests) replaces up to
        // FAULT_AROUND_PAGES separate fault round trips.
        if is_file_backed(region.file_cap) {
            let region_pages = (region.end - region.start) / PAGE_SIZE;
            let key = if region.cache_pgoff(page_idx).is_none() { 0 }
                else if region.fa.key != 0 { region.fa.key } else { file_key(region.file_cap) };
            // Page cache hit: map the shared frame (and the cached pages
            // that follow it in the fault-around window) without any read.
            if key != 0 {
                let exec = region.flags.contains(PageFlags::EXECUTE);
                let pg0 = region.cache_pgoff(page_idx).unwrap();
                let t_fault = crate::lockprof::t0();
                // A shared mapping's write fault installs the page
                // writable at once (and dirty); everything else starts
                // read-only (clean).
                let shared_w = is_write && region.map_flags & MAP_SHARED != 0
                    && region.flags.contains(PageFlags::WRITABLE);
                // The faulting page and its neighbours as one run: every fault on a memory file, and the read faults on any
                // other (a store to a shared mapping of one may have to sleep in its filesystem first). What that
                // cannot do is left to the paths below.
                let mut absent = false;
                let (win, grown) = if shared_w { ((region.fa.wide as usize).max(FAULT_AROUND_PAGES), false) } else { region.read_window(page_idx) };
                if (region.fa.wide != 0 || !is_write && win <= FA_MAX)
                    && grant.is_none() && is_write == shared_w && !FAALIGN.load(Ordering::Relaxed)
                {
                    let (got, k) = region.install_wide(page_table_root, page_idx, key, win, shared_w);
                    if k != 0 {
                        if !shared_w {
                            region.fa.next = (page_idx + k) as u32;
                            region.fa.win = win as u8;
                            if grown { FA_GROWN.fetch_add(1, Ordering::Relaxed); }
                        }
                        crate::lockprof::done(crate::lockprof::S_FAULT, t_fault, 1);
                        return FaultPlan::Done(Fault::Handled);
                    }
                    absent = got == 0;
                }
                if let Some(phys) = if absent { None } else { crate::pagecache::lookup(key, pg0, exec) } {
                    if shared_w {
                        match mkwrite_gate(region.file_cap, key, pg0, phys, grant) {
                            MkGate::Ok => {}
                            MkGate::Bus => { crate::pageref::unref_or_free(phys, 0); return FaultPlan::Done(Fault::Bus); }
                            // Dropped from the cache since the lookup: the retried access reads it again.
                            MkGate::Gone => { crate::pageref::unref_or_free(phys, 0); return FaultPlan::Done(Fault::Handled); }
                            MkGate::Sleep(p) => {
                                // Mapped read-only first: the mapping's reference keeps the page in the cache while the
                                // filesystem sleeps, so the second half finds it.
                                if !region.install_cached(page_table_root, page_idx, phys, false) {
                                    crate::pageref::unref_or_free(phys, 0);
                                    return FaultPlan::Done(Fault::Oom);
                                }
                                return FaultPlan::Mkwrite(p);
                            }
                        }
                    }
                    let own = is_write && !shared_w && region.own_copy_wanted(page_idx);
                    if own {
                        let after_written = page_idx > 0 && region.is_written(page_idx - 1);
                        if !region.install_own_copy(page_table_root, page_idx, phys) { return FaultPlan::Done(Fault::Oom); }
                        // Stores one page after the other: a neighbour mapped read-only now would cost each of them a flush.
                        if after_written {
                            crate::lockprof::done(crate::lockprof::S_FAULT, t_fault, 1);
                            return FaultPlan::Done(Fault::Handled);
                        }
                    } else if !region.install_cached(page_table_root, page_idx, phys, shared_w) {
                        // No table slot, bitmap word or page table: out of memory.
                        crate::pageref::unref_or_free(phys, 0);
                        return FaultPlan::Done(Fault::Oom);
                    }
                    let wa = shared_w && file_wfault_around(region.file_cap);
                    if !wa {
                        // The advice of the mapping counts for the neighbours of a store too: they are mapped for reading.
                        let (win, grown) = region.read_window(page_idx);
                        // Read-only neighbours: batched cache lookups. `faalign=1` maps the
                        // whole file-offset-aligned window around the fault (pages before it
                        // too); otherwise the window starts at the fault and runs forward.
                        // Default window (<=16) stays a small stack array; the big
                        // one is only zero-filled when a larger window is asked for.
                        let mut small = [0usize; 16];
                        let mut big: [usize; FAWIN_MAX];
                        let run: &mut [usize] = if win <= 16 { &mut small } else {
                            big = [0usize; FAWIN_MAX];
                            &mut big
                        };
                        let (lo, hi) = if FAALIGN.load(Ordering::Relaxed) && !grown {
                            let back = (pg0 as usize & (win - 1)).min(page_idx);
                            (page_idx - back, (page_idx - back + win).min(region_pages))
                        } else { (page_idx, (page_idx + win).min(region_pages)) };
                        // Backward part: the contiguous absent, cache-contiguous pages before the fault.
                        let mut b = page_idx;
                        while b > lo
                            && region.lazy_pages.get(b - 1).copied().unwrap_or(0) == 0
                            && region.cache_pgoff(b - 1) == Some(pg0 - (page_idx - (b - 1)) as u64)
                        { b -= 1; }
                        if b < page_idx {
                            let got = crate::pagecache::lookup_run(key, pg0 - (page_idx - b) as u64, exec, &mut run[..page_idx - b]);
                            let k = region.install_cached_run(page_table_root, b, &run[..got], 0);
                            for &ph in &run[k..got] { crate::pageref::unref_or_free(ph, 0); }
                        }
                        // Forward part.
                        let mut m = 0usize;
                        while page_idx + m + 1 < hi
                            && region.lazy_pages.get(page_idx + m + 1).copied().unwrap_or(0) == 0
                            && region.cache_pgoff(page_idx + m + 1) == Some(pg0 + m as u64 + 1)
                        { m += 1; }
                        let got = if m != 0 { crate::pagecache::lookup_run(key, pg0 + 1, exec, &mut run[..m]) } else { 0 };
                        let k = region.install_cached_run(page_table_root, page_idx + 1, &run[..got], 0);
                        for &ph in &run[k..got] { crate::pageref::unref_or_free(ph, 0); }
                        region.fa.next = (page_idx + 1 + k) as u32;
                        if grown { FA_GROWN.fetch_add(1, Ordering::Relaxed); }
                        region.fa.win = win as u8;
                    } else {
                        // Neighbours of a write fault on a memory-backed file: found, allowed and dirtied as one run.
                        let mut run = [0usize; FA_MAX - 1];
                        let most = (region.fa.wide as usize).max(FAULT_AROUND_PAGES) - 1;
                        let mut m = 0usize;
                        while m < most && page_idx + m + 1 < region_pages
                            && region.lazy_pages.get(page_idx + m + 1).copied().unwrap_or(0) == 0
                            && region.cache_pgoff(page_idx + m + 1) == Some(pg0 + m as u64 + 1)
                        { m += 1; }
                        let got = crate::pagecache::lookup_run(key, pg0 + 1, exec, &mut run[..m]);
                        let may = file_wnear(region.file_cap, pg0 + 1, got);
                        let w = crate::pagecache::mark_dirty_run(key, pg0 + 1, &run[..got], may);
                        let k = region.install_cached_run(page_table_root, page_idx + 1, &run[..got], w);
                        for &ph in &run[k..got] { crate::pageref::unref_or_free(ph, 0); }
                    }
                    crate::lockprof::done(crate::lockprof::S_FAULT, t_fault, 1);
                    return FaultPlan::Done(Fault::Handled);
                }
            }
            let mut n = 1usize;
            let mut most = FAWIN.load(Ordering::Relaxed);
            if key != 0 { most = most.max(region.fa.wide as usize); }
            while n < most
                && page_idx + n < region_pages
                && region.lazy_pages.get(page_idx + n).copied().unwrap_or(0) == 0
            {
                n += 1;
            }
            // Window tails past the file extent are BSS and stay zero.
            let win_off = (page_idx * PAGE_SIZE) as u64;
            let len = if win_off < region.file_len {
                ((region.file_len - win_off) as usize).min(n * PAGE_SIZE)
            } else { 0 };
            return FaultPlan::Read(FileFault {
                cap: region.file_cap,
                page_va,
                pos: region.file_off + win_off,
                len,
                window: n,
                eof_sigbus: region.map_flags & MAP_EOF_SIGBUS != 0,
                key,
                write: is_write,
                shared: region.map_flags & MAP_SHARED != 0,
                seq: backing_seq(),
            });
        }

        // A tmpfs/memfd page that is absent was taken away by a truncate or
        // a hole punch of the object (its frames are installed at map time),
        // or lies in the part mremap added.
        // Map the object's page again if it has one now (the file grew back,
        // or the hole is read as zeros, as on Linux); past its end it is
        // SIGBUS. Zero-filling privately would detach this mapping from the
        // object without a word.
        if region.vmo != 0 {
            let win = VMO_FAULT_AROUND * PAGE_SIZE;
            let win_va = (page_va & !(win - 1)).max(region.start);
            let win_end = (win_va - (win_va & (win - 1)) + win).min(region.end);
            return FaultPlan::Vmo(VmoFault {
                vmo: region.vmo,
                page_va,
                off: region.file_off + (page_idx * PAGE_SIZE) as u64,
                win_va,
                win_n: (win_end - win_va) / PAGE_SIZE,
                seq: backing_seq(),
            });
        }

        // Anonymous: one zeroed page. A write to a region userspace may not
        // write is refused up front rather than after installing a page.
        if is_write && region.prot & PROT_WRITE == 0 && !region.flags.contains(PageFlags::WRITABLE) {
            return FaultPlan::Done(Fault::Segv);
        }
        // An executable page must not show what the instruction caches still hold of its frame (Linux syncs it too).
        let exec = region.flags.contains(PageFlags::EXECUTE);
        // Shared anonymous memory: the page is the object's, whichever
        // mapping (in whichever process) touched it first.
        if let Some(obj) = region.shm.as_ref() {
            // Behind the end of a System V segment (a mapping mremap made longer).
            if !obj.covers(region.shm_pgoff + page_idx) { return FaultPlan::Done(Fault::Bus); }
            let phys = match obj.get_or_alloc(region.shm_pgoff + page_idx) {
                Some(p) => p,
                // At the limit for all shared memory: SIGBUS, as on a full tmpfs. Nobody is ended for it.
                None if crate::shmem::over_limit(1) => return FaultPlan::Done(Fault::Bus),
                None    => return FaultPlan::Done(Fault::Oom),
            };
            if !region.lazy_pages.try_prepare(page_idx, page_idx + 1) {
                crate::pageref::unref_or_free(phys, 0);
                return FaultPlan::Done(Fault::Oom);
            }
            if exec { crate::pagecache::sync_icache(phys, 0, PAGE_SIZE); }
            if !unsafe { map_page(page_table_root, page_va, phys, region.flags) } {
                crate::pageref::unref_or_free(phys, 0);
                return FaultPlan::Done(Fault::Oom); // no memory for its page table
            }
            region.lazy_pages[page_idx] = phys;
            region.lazy_count += 1;
            return FaultPlan::Done(Fault::Handled);
        }
        // Sequential first touches (the previous page is already resident):
        // take a whole naturally aligned block, zero it in one go and map it
        // in this one fault, as a huge-page kernel would. One exception and
        // one allocator hit then pay for up to ANON_AROUND pages. Isolated
        // touches (sparse use, stack guards, malloc metadata) never trigger
        // it; if no block is free it falls back to a single page.
        if page_idx > 0 && region.lazy_pages.get(page_idx - 1).copied().unwrap_or(0) != 0 {
            let region_pages = (region.end - region.start) / PAGE_SIZE;
            let mut run = 1usize;
            while run < ANON_AROUND && page_idx + run < region_pages
                && region.lazy_pages.get(page_idx + run).copied().unwrap_or(0) == 0
            {
                run += 1;
            }
            let mut order = (usize::BITS - 1 - run.leading_zeros()) as usize;
            // The frame table first: without memory for it, one page below (which reports it).
            if order > 0 && !region.lazy_pages.try_prepare(page_idx, page_idx + (1 << order)) { order = 0; }
            while order > 0 {
                if crate::buddy::below_reserve(1usize << order) { order -= 1; continue; }
                if let Some(blk) = crate::memcg::alloc(order, || crate::buddy::try_alloc_nodrain(order)) {
                    let n = 1usize << order;
                    unsafe { (crate::phys_to_virt(blk) as *mut u8).write_bytes(0, n * PAGE_SIZE); }
                    if exec { crate::pagecache::sync_icache(blk, 0, n * PAGE_SIZE); }
                    let done = unsafe { crate::paging::map_block(page_table_root, page_va, blk, n, region.flags) };
                    for k in done..n { buddy_free(blk + k * PAGE_SIZE, 0); }
                    if done == 0 {
                        // No page table: one page below needs less room next to it, and reports it if that fails, too.
                        crate::memcg::forget_refusal();
                        break;
                    }
                    region.lazy_pages.set_run(page_idx, blk, done);
                    region.lazy_count += done;
                    {
                        let c = unsafe { arch_cpu_id() };
                        if c < 64 { FAULT_EXTRA[c].store(done - 1, Ordering::Relaxed); }
                    }
                    return FaultPlan::Done(Fault::Handled);
                }
                order -= 1;
            }
        }
        let phys = match buddy_alloc_user(0) {
            Some(p) => p,
            None    => return FaultPlan::Done(Fault::Oom), // OOM
        };
        unsafe { (crate::phys_to_virt(phys) as *mut u8).write_bytes(0, PAGE_SIZE); }
        if !region.lazy_pages.try_prepare(page_idx, page_idx + 1) {
            buddy_free(phys, 0);
            return FaultPlan::Done(Fault::Oom);
        }
        if exec { crate::pagecache::sync_icache(phys, 0, PAGE_SIZE); }
        if !unsafe { map_page(page_table_root, page_va, phys, region.flags) } {
            buddy_free(phys, 0);
            return FaultPlan::Done(Fault::Oom);
        }
        region.lazy_pages[page_idx] = phys;
        region.lazy_count += 1;
        FaultPlan::Done(Fault::Handled)
    }

    /// Second half of a file-backed fault: install the pages read for `p`.
    ///
    /// `data` holds the bytes read at `p.pos` and `got` is the read's result
    /// (bytes, or a negative errno). The address space was unlocked during
    /// the read, so everything is re-validated: if the VMA at `p.page_va` is
    /// gone or no longer maps the same file bytes (munmap, MAP_FIXED
    /// overlay, split with a different offset), nothing is installed and the
    /// access simply retries against the new state. Pages a concurrent fault
    /// populated meanwhile are left alone.
    pub fn install_file_fault(&mut self, p: &FileFault, data: &[u8], got: isize) -> Fault {
        self.nocache_miss = false;
        self.faulting(p.page_va, |a, slot| a.install_file_fault_in(slot, p, data, got))
            .unwrap_or(Fault::Handled) // unmapped meanwhile: the retry decides
    }

    fn install_file_fault_in(&mut self, slot: usize, p: &FileFault, data: &[u8], got: isize) -> Fault {
        let page_table_root = self.page_table_root;
        let region = self.regions[slot].as_mut().unwrap();
        let page_idx = (p.page_va - region.start) / PAGE_SIZE;
        if !region.lazy
            || region.file_cap != p.cap
            || region.file_off + (page_idx * PAGE_SIZE) as u64 != p.pos
            || (region.map_flags & MAP_EOF_SIGBUS != 0) != p.eof_sigbus
        {
            return Fault::Handled;
        }
        if region.lazy_pages.get(page_idx).copied().unwrap_or(0) != 0 {
            return Fault::Handled; // a sibling's fault got there first
        }
        // A truncate started after the read was planned: the bytes may be
        // from before it, and its zap may have passed us already. Retry.
        if backing_seq() != p.seq { return Fault::Handled; }
        // Only cached frames were made (`file_fill`), and the mapping is another one now that may need the bytes. Retry.
        let filled = data.is_empty() && p.maps_frames_only();
        if filled && region.map_flags & MAP_SHARED == 0 { return Fault::Handled; }
        let have = if filled { p.len } else { data.len() };

        // How many bytes are valid, and how many pages to populate.
        let (valid, pages) = if p.eof_sigbus {
            if got < 0 { return Fault::Bus; } // I/O error: SIGBUS, as on Linux
            let valid = (got as usize).min(p.len).min(have);
            if valid == 0 { return Fault::Bus; } // page wholly past EOF
            // Pages wholly past the end stay absent, so touching them later
            // raises SIGBUS (or reads data the file has grown into).
            (valid, ((valid + PAGE_SIZE - 1) / PAGE_SIZE).min(p.window))
        } else {
            // ELF segment: the file extent is exact, so a read error or a
            // short read (file shrunk under the mapping) is SIGBUS
            // (BUS_ADRERR), as on Linux. Until 2026-10-25 it was SIGSEGV.
            if p.len != 0 && got != p.len as isize { return Fault::Bus; }
            (p.len.min(have), p.window)
        };

        let region_pages = (region.end - region.start) / PAGE_SIZE;
        if !region.lazy_pages.try_prepare(page_idx, (page_idx + pages).min(region_pages)) {
            return Fault::Oom;
        }

        let shared = region.map_flags & MAP_SHARED != 0;
        let exec = region.flags.contains(PageFlags::EXECUTE);
        let wa = shared && p.write && p.key != 0 && region.flags.contains(PageFlags::WRITABLE)
            && (region.fa.wide != 0 || file_wfault_around(region.file_cap));
        let mut run = [0usize; FA_MAX];
        let mut next = 0usize;
        while next < pages {
            let i = next;
            next += 1;
            let idx = page_idx + i;
            if idx >= region_pages { break; }
            if region.lazy_pages[idx] != 0 { continue; }
            // The neighbours that are in the cache: found, allowed, dirtied and mapped as one run. What stops the run (a page
            // not cached, one not file data from end to end) is looked at alone below.
            // So is the faulting page itself on a memory file, and that of a read fault on any file.
            if p.key != 0 && (i > 0 || region.fa.wide != 0 || !p.write) {
                let whole = if p.eof_sigbus { (valid + PAGE_SIZE - 1) / PAGE_SIZE } else { valid / PAGE_SIZE };
                let end = pages.min(whole).min(region_pages - page_idx).min(i + run.len());
                if let Some(pg) = region.cache_pgoff(idx) {
                    let mut m = 0usize;
                    while i + m < end && region.lazy_pages[idx + m] == 0 && region.cache_pgoff(idx + m) == Some(pg + m as u64) { m += 1; }
                    if i == 0 {
                        let (got, k) = region.install_wide(page_table_root, idx, p.key, m, wa);
                        if k != 0 {
                            if k < got { return Fault::Handled; }
                            next = got;
                            continue;
                        }
                        m = 0;
                    }
                    let got = crate::pagecache::lookup_run(p.key, pg, exec, &mut run[..m]);
                    if got != 0 {
                        // Of a write fault on a memory-backed file: the neighbours that are writable at once.
                        let may = if wa { file_wnear(region.file_cap, pg, got) } else { 0 };
                        let w = crate::pagecache::mark_dirty_run(p.key, pg, &run[..got], may);
                        let k = region.install_cached_run(page_table_root, idx, &run[..got], w);
                        for &ph in &run[k..got] { crate::pageref::unref_or_free(ph, 0); }
                        if k < got { return Fault::Handled; } // no memory for a neighbour is not a failure
                        next = i + got;
                        continue;
                    }
                }
            }
            // A page that is file data from end to end is the cached frame.
            // So is an mmap(2) mapping's last page cut short by EOF: the
            // cache keeps the bytes past EOF zero. The tail of an ELF
            // segment's last page is BSS in this mapping (and the next
            // section's bytes in another), so that page stays private.
            let copy_start = i * PAGE_SIZE;
            let cacheable = copy_start + PAGE_SIZE <= valid || (p.eof_sigbus && copy_start < valid);
            let pgoff = if p.key != 0 && cacheable { region.cache_pgoff(idx) } else { None };
            if let Some(pg) = pgoff {
                if let Some(phys) = crate::pagecache::lookup(p.key, pg, exec) {
                    if i == 0 && p.write && !shared && region.own_copy_wanted(idx) {
                        if !region.install_own_copy(page_table_root, idx, phys) { return Fault::Oom; }
                        continue;
                    }
                    let mut shared_w = shared && i == 0 && p.write && region.flags.contains(PageFlags::WRITABLE);
                    if shared_w {
                        match mkwrite_gate(region.file_cap, p.key, pg, phys, None) {
                            MkGate::Ok => {}
                            MkGate::Bus => { crate::pageref::unref_or_free(phys, 0); return Fault::Bus; }
                            // Dropped from the cache since the lookup: read again, as below.
                            MkGate::Gone => { crate::pageref::unref_or_free(phys, 0); self.nocache_miss = true; return Fault::Handled; }
                            // Cannot sleep here (address space held). Mapped read-only, the page cannot be evicted: the
                            // retried store takes the planned path with the page present, never this read again.
                            MkGate::Sleep(_) => shared_w = false,
                        }
                    }
                    if !region.install_cached(page_table_root, idx, phys, shared_w) {
                        crate::pageref::unref_or_free(phys, 0);
                        return if i > 0 { Fault::Handled } else { Fault::Oom };
                    }
                    continue;
                }
            }
            // A shared mapping maps nothing but the cached frame: a page the
            // read did not leave in the cache (evicted meanwhile, or changed
            // under it) is read again by the retried access.
            if shared && p.key != 0 {
                if i == 0 {
                    // The caller re-reads a bounded number of times, then SIGBUS (see `nocache_miss`).
                    self.nocache_miss = true;
                    return Fault::Handled;
                }
                continue;
            }
            let phys = match buddy_alloc_user(0) {
                Some(p) => p,
                // OOM on a fault-around page is not a failure as long as the
                // faulting page itself (i == 0) was populated.
                None => return if i > 0 { Fault::Handled } else { Fault::Oom },
            };
            let dst = crate::phys_to_virt(phys) as *mut u8;
            unsafe { dst.write_bytes(0, PAGE_SIZE); }
            if copy_start < valid {
                let n = (valid - copy_start).min(PAGE_SIZE);
                unsafe {
                    core::ptr::copy_nonoverlapping(data.as_ptr().add(copy_start), dst, n);
                }
            }
            // This process's own page (the cached ones are synced by the lookup).
            if exec { crate::pagecache::sync_icache(phys, 0, PAGE_SIZE); }
            region.set_written(idx, false);
            let install = region.install_flags(idx, region.flags);
            let mapped = unsafe {
                map_page(page_table_root, region.start + idx * PAGE_SIZE, phys, install)
            };
            if !mapped {
                crate::pageref::unref_or_free(phys, 0);
                return if i > 0 { Fault::Handled } else { Fault::Oom };
            }
            region.lazy_pages[idx] = phys;
            region.lazy_count += 1;
        }

        // A page that had to be read is part of the reader's order too: the window neither starts anew behind it nor grows here.
        if !p.write {
            let base = FAWIN.load(Ordering::Relaxed).clamp(1, FA_MAX) as u8;
            region.fa.win = if region.fa.next as usize == page_idx { region.fa.win.max(base) } else { base };
            region.fa.next = (page_idx + pages.min(region_pages - page_idx)) as u32;
        }
        Fault::Handled
    }

    /// Is `va` a resident clean page of a shared writable mapping whose filesystem wants its sleeping `page_mkwrite` before a
    /// store? Such a page becomes writable only through the unlocked fault path.
    pub fn wants_mkwrite(&self, va: usize) -> bool {
        let g = FILE_MKWRITE_GATE_HOOK.load(Ordering::Acquire);
        if g == 0 { return false; }
        let g: FileMkwriteGateFn = unsafe { core::mem::transmute(g) };
        self.find(va).map_or(false, |r| {
            let idx = (va - r.start) / PAGE_SIZE;
            r.map_flags & MAP_SHARED != 0 && r.flags.contains(PageFlags::WRITABLE)
                && r.lazy_pages.get(idx).copied().unwrap_or(0) != 0 && r.clean_file_page(idx)
                && r.cache_pgoff(idx).map_or(false, |pg| g(r.file_cap, pg) == 2)
        })
    }

    /// Is `va` a resident, still-unwritten page of a writable private file
    /// VMA (mapped read-only until its first write)?
    fn is_clean_writable_file_page(&self, va: usize) -> bool {
        self.find(va)
            .map_or(false, |r| {
                let idx = (va - r.start) / PAGE_SIZE;
                r.flags.contains(PageFlags::WRITABLE)
                    && r.lazy_pages.get(idx).copied().unwrap_or(0) != 0
                    && r.clean_file_page(idx)
            })
    }

    /// Is `va` a resident page of a file VMA userspace may not write, whose
    /// frame has another owner (the page cache, or a fork sibling)?
    fn is_shared_readonly_file_page(&self, va: usize) -> bool {
        self.find(va)
            .map_or(false, |r| {
                let phys = r.lazy_pages.get((va - r.start) / PAGE_SIZE).copied().unwrap_or(0);
                r.lazy && is_file_backed(r.file_cap) && !r.flags.contains(PageFlags::WRITABLE)
                    && phys != 0 && crate::pageref::sharers(phys) > 1
            })
    }

    /// Does userspace have write access to all of `[addr, addr+len)`? The
    /// kernel checks this before it stores into a user buffer through a
    /// plain pointer (read(2) into the buffer): such a store into a
    /// read-only page takes a kernel-mode fault under filesystem locks, which
    /// cannot be answered with EFAULT there.
    pub fn range_writable(&self, addr: usize, len: usize) -> bool {
        if len == 0 { return true; }
        let end = match addr.checked_add(len) { Some(e) => e, None => return false };
        let mut va = addr;
        while va < end {
            let r = match self.find(va) {
                Some(r) => r,
                None => return false,
            };
            if r.prot & PROT_WRITE == 0 && !r.flags.contains(PageFlags::WRITABLE) { return false; }
            va = r.end;
        }
        true
    }

    /// Length of the leading part of `[addr, addr+len)` a user access can
    /// touch: stops at the first byte that is unmapped, PROT_NONE, or (when
    /// `write`) not writable. `len` when the whole range is usable. Linux
    /// copies up to the fault and returns that short count; callers clamp
    /// their transfer to this and answer EFAULT only for 0.
    pub fn user_prefix(&self, addr: usize, len: usize, write: bool) -> usize {
        let end = match addr.checked_add(len) { Some(e) => e, None => return 0 };
        let mut va = addr;
        while va < end {
            let r = match self.find(va) {
                Some(r) => r,
                None => break,
            };
            let ok = if write { r.prot & PROT_WRITE != 0 || r.flags.contains(PageFlags::WRITABLE) }
                     else { r.prot != 0 };
            if !ok { break; }
            va = r.end;
        }
        va.min(end) - addr
    }

    /// Is `va` an absent page of a file-backed VMA — one whose fault must read
    /// the file, which is only done with the address space unlocked?
    fn is_absent_file_page(&self, va: usize) -> bool {
        self.find(va)
            .map_or(false, |r| {
                r.lazy && (is_file_backed(r.file_cap) || r.vmo != 0)
                    && r.lazy_pages.get((va - r.start) / PAGE_SIZE).copied().unwrap_or(0) == 0
            })
    }

    /// Demand-page all unmapped pages in `[addr, addr+len)` so the kernel can
    /// safely write to user buffers without taking a kernel-mode page fault.
    ///
    /// Never reads a file: it stops at the first absent page of a file-backed
    /// VMA (or a clean page of a shared mapping whose filesystem wants its
    /// sleeping `page_mkwrite`) and returns its address. The caller (it holds this address space)
    /// must drop the lock, fault that page in through the unlocked fault path
    /// (`sched::prefault_user_page`) and call again from the next page —
    /// `sched::prefault_current_range` is that loop. `None`: the whole range
    /// was handled.
    #[must_use]
    pub fn prefault_range(&mut self, addr: usize, len: usize) -> Option<usize> {
        if len == 0 { return None; }
        let page_start = addr & !(PAGE_SIZE - 1);
        let page_end   = (addr + len + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        let mut va = page_start;
        while va < page_end {
            if self.virt_to_phys(va).is_none() {
                if self.is_absent_file_page(va) { return Some(va); }
                self.handle_user_page_fault(va, false);
            } else {
                // A kernel store into a writable page still shared
                // copy-on-write would fault (the PTE is read-only for the
                // kernel too) — possibly under a lock the fault path cannot
                // take. Prefaulting promises no fault afterwards, so give
                // this side its private copy now. Without memory for it the
                // page stays shared and read-only: the store faults, and a
                // write pin refuses the page (`pin_user_page_inner`).
                let _ = self.unshare_cow_page(va, true);
                // Same promise for a clean private file page, whose PTE is
                // read-only until its first write (see `VmaRegion::written`).
                if self.is_clean_writable_file_page(va)
                    && !self.handle_user_page_fault(va, true) && self.wants_mkwrite(va) { return Some(va); }
            }
            va += PAGE_SIZE;
        }
        None
    }

    /// [`prefault_range`](Self::prefault_range) for a buffer the kernel will
    /// only READ: absent pages are faulted in, but a present page still shared
    /// copy-on-write is left shared — a read through the read-only PTE (or
    /// the HHDM) never faults. Copying it would be pure waste: execve reads
    /// argv/envp from a freshly forked child's CoW stack just before throwing
    /// the whole address space away.
    ///
    /// Stops at an absent file-backed page like `prefault_range`.
    #[must_use]
    pub fn prefault_range_ro(&mut self, addr: usize, len: usize) -> Option<usize> {
        if len == 0 { return None; }
        let page_start = addr & !(PAGE_SIZE - 1);
        let page_end   = (addr + len + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        let mut va = page_start;
        while va < page_end {
            if self.virt_to_phys(va).is_none() {
                if self.is_absent_file_page(va) { return Some(va); }
                self.handle_user_page_fault(va, false);
            }
            va += PAGE_SIZE;
        }
        None
    }

    /// If the page at `va` is still shared copy-on-write with another address
    /// space, promote it to a private copy here (as a user write fault would).
    ///
    /// Required before any store the kernel makes through the HHDM
    /// (`write_user_buf`): that path bypasses the read-only PTE, so without
    /// this the store lands in the frame the fork sibling still maps.
    /// Returns false only when the private copy could not be made (OOM).
    /// `only_writable` restricts it to VMAs userspace may write (the
    /// prefault case, which also covers buffers the kernel only reads).
    pub fn unshare_cow_page(&mut self, va: usize, only_writable: bool) -> bool {
        let shared = match self.find(va) {
            Some(r) if r.lazy && r.cow
                && (!only_writable || r.flags.contains(PageFlags::WRITABLE)) =>
            {
                let idx = ((va & !(PAGE_SIZE - 1)) - r.start) / PAGE_SIZE;
                let phys = r.lazy_pages.get(idx).copied().unwrap_or(0);
                // Refcount 1 cannot rise under us: only a fork of an address
                // space mapping this frame could raise it, and the only such
                // space is this one, whose busy lock the caller holds.
                phys != 0 && crate::pageref::sharers(phys) > 1
            }
            _ => false,
        };
        // false only when a needed private copy could not be made (OOM).
        !shared || self.handle_user_page_fault(va, true)
    }

    /// Is the page of `va` present and, for `write`, no longer shared copy-on-write nor a clean page of a file: does an
    /// access that may touch it find it as a completed fault leaves it?
    pub fn page_ready(&self, va: usize, write: bool) -> bool {
        if self.virt_to_phys(va).is_none() || (write && self.is_clean_writable_file_page(va)) { return false; }
        match self.find(va) {
            // By the page flags, as they are what a write fault installs: without the right there is nothing to wait for.
            Some(r) if write && r.lazy && r.cow && r.flags.contains(PageFlags::WRITABLE) => {
                let phys = r.lazy_pages.get((va - r.start) / PAGE_SIZE).copied().unwrap_or(0);
                // The last owner left keeps the read-only entry of the fork until its next write fault.
                phys == 0 || (crate::pageref::sharers(phys) <= 1 && crate::paging::user_writable(self.page_table_root, va))
            }
            _ => true,
        }
    }

    /// Pick a free slot for a VMA that will start in the page of `start`, with everything [`put_vma`](Self::put_vma)
    /// needs. Fails (no panic) when the table would exceed `MAX_MAP_COUNT` entries or the heap cannot grow it; holes
    /// are always reused first so `regions.len()` bounds the count. Nothing is lost if the slot is not used.
    fn alloc_vma_slot(&mut self, start: usize) -> Option<usize> {
        if !self.index.prepare(start & !(PAGE_SIZE - 1)) { return None; }
        if self.free_slots.is_empty() {
            if self.regions.len() >= max_map_count() { return None; }
            self.regions.try_reserve(1).ok()?;
            self.free_slots.try_reserve(self.regions.len() + 1).ok()?;
            self.free_slots.push(self.regions.len() as u32);
            self.regions.push(None);
        }
        self.free_slots.last().map(|&s| s as usize)
    }

    /// Put `r` into the empty slot `slot` from [`alloc_vma_slot`](Self::alloc_vma_slot).
    fn put_vma(&mut self, slot: usize, r: VmaRegion) {
        self.shape += 1;
        if self.free_slots.last() == Some(&(slot as u32)) { self.free_slots.pop(); }
        else { self.free_slots.retain(|&s| s as usize != slot); }
        self.index.insert(r.start, r.end, slot as u32);
        self.rss += r.resident_pages();
        self.locked += self.lock_cost(&r);
        self.regions[slot] = Some(r);
    }

    /// Take the VMA out of `slot`. Its pages, page-table entries and references are the caller's now.
    fn take_vma(&mut self, slot: usize) -> Option<VmaRegion> {
        let r = self.regions[slot].take()?;
        self.shape += 1;
        self.index.remove(r.start);
        self.rss = self.rss.saturating_sub(r.resident_pages());
        self.locked = self.locked.saturating_sub(self.lock_cost(&r));
        self.free_slots.push(slot as u32);
        Some(r)
    }

    /// Move the end of the VMA in `slot`; the range it grows into is free. Not for a change of its page count.
    fn resize_vma(&mut self, slot: usize, end: usize) {
        let from = self.stack_from;
        let Some(r) = self.regions[slot].as_mut() else { return };
        self.shape += 1;
        self.index.set_end(r.start, end);
        let had = lock_cost(from, r.start, r.end, r.map_flags);
        r.end = end;
        self.locked = (self.locked + lock_cost(from, r.start, end, r.map_flags)).saturating_sub(had);
    }

    /// The pages of `r` that count as locked.
    #[inline]
    fn lock_cost(&self, r: &VmaRegion) -> usize { lock_cost(self.stack_from, r.start, r.end, r.map_flags) }

    /// Slot of the VMA that holds `va`; `find_hint` first.
    #[inline]
    fn slot_of(&self, va: usize) -> Option<usize> {
        let h = self.find_hint.load(Ordering::Relaxed);
        if let Some(Some(r)) = self.regions.get(h) {
            if va >= r.start && va < r.end { return Some(h); }
        }
        let i = self.index.find(va)?.slot as usize;
        self.find_hint.store(i, Ordering::Relaxed);
        Some(i)
    }

    /// The VMA that starts exactly at the page of `virt`.
    fn starting_at(&mut self, virt: usize) -> Option<&mut VmaRegion> {
        let virt = virt & !(PAGE_SIZE - 1);
        let slot = self.slot_of(virt)?;
        self.regions[slot].as_mut().filter(|r| r.start == virt)
    }

    /// Is any part of `[start, end)` in a VMA?
    fn occupied(&self, start: usize, end: usize) -> bool { self.index.from(start).is_some_and(|e| e.start < end) }

    /// The next VMA that overlaps `[at, end)`; `at` moves to its end. For loops that change the table as they go.
    fn next_in(&self, at: &mut usize, end: usize) -> Option<Entry> {
        let e = self.index.from(*at).filter(|e| e.start < end)?;
        *at = e.end;
        Some(e)
    }

    /// The VMAs that overlap `[start, end)`, in address order.
    fn overlapping(&self, start: usize, end: usize) -> impl Iterator<Item = &VmaRegion> + '_ {
        self.index.iter_from(start).take_while(move |e| e.start < end)
            .filter_map(|e| self.regions[e.slot as usize].as_ref())
    }

    /// Close the holes of the table (fork, which copies it slot by slot), keeping the order of the slots.
    pub(crate) fn compact_slots(&mut self) {
        let mut w = 0;
        for i in 0..self.regions.len() {
            let Some(r) = self.regions[i].as_ref() else { continue };
            if w != i {
                self.index.set_slot(r.start, w as u32);
                self.regions.swap(w, i);
            }
            w += 1;
        }
        self.regions.truncate(w);
        self.free_slots.clear();
        self.shape += 1;
    }

    /// Fork filled the slots of this (child) table directly, each like the parent's slot of the same number: make the
    /// rest fit them. `false`: no memory.
    pub(crate) fn index_like(&mut self, parent: &AddressSpace) -> bool {
        self.shape += 1;
        self.index.clear();
        self.free_slots.clear();
        self.rss = 0;
        self.locked = 0;
        if self.free_slots.try_reserve(self.regions.len()).is_err() { return false; }
        for e in parent.index.iter_from(0) {
            let Some(Some(r)) = self.regions.get_mut(e.slot as usize) else { continue };
            r.map_flags &= !LOCK_BITS; // a child has no locks
            if !self.index.prepare(r.start) { return false; }
            self.index.insert(r.start, r.end, e.slot);
            self.rss += r.resident_pages();
        }
        for (i, r) in self.regions.iter().enumerate() { if r.is_none() { self.free_slots.push(i as u32); } }
        true
    }

    /// For tests: does everything that follows the table agree with it?
    pub fn table_consistent(&self) -> bool {
        let live = self.regions.iter().flatten().count();
        let mut end = 0;
        live == self.index.len() && live + self.free_slots.len() == self.regions.len()
            && self.free_slots.iter().all(|&s| self.regions.get(s as usize).is_some_and(|r| r.is_none()))
            && self.rss == self.regions.iter().flatten().map(|r| r.resident_pages()).sum::<usize>()
            && self.locked == self.regions.iter().flatten().map(|r| self.lock_cost(r)).sum::<usize>()
            && self.regions.iter().flatten().all(|r| !r.lazy || r.lazy_count == r.lazy_pages.count_present())
            && self.index.iter_from(0).all(|e| {
                let ok = e.start >= end && self.regions[e.slot as usize].as_ref().is_some_and(|r| r.start == e.start && r.end == e.end);
                end = e.end;
                ok
            })
    }

    /// Make sure `split_at(addr)` and `split_at(end)` cannot fail: count the
    /// boundaries that fall strictly inside a splittable VMA, check the table
    /// stays within `MAX_MAP_COUNT` (Linux: ENOMEM when a split would exceed
    /// vm.max_map_count) and reserve the slots. Call BEFORE any mutation and
    /// fail the syscall with ENOMEM on `false`.
    pub fn reserve_vma_slots(&mut self, addr: usize, end: usize) -> bool {
        let inside = |b: usize| self.find(b).is_some_and(|r| r.start < b && r.file_cap != usize::MAX);
        let need = inside(addr & !(PAGE_SIZE - 1)) as usize + inside(end & !(PAGE_SIZE - 1)) as usize;
        if need == 0 { return true; }
        let holes = self.free_slots.len();
        if need > holes {
            let grow = need - holes;
            if self.regions.len() + grow > max_map_count() { return false; }
            if crate::failinj::fail(crate::failinj::SPLIT) || self.regions.try_reserve(grow).is_err() { return false; }
        }
        // Do the splits now, while failing is still harmless: a split changes
        // no mapping, so an ENOMEM half way leaves a valid (just more
        // fragmented) table, as on Linux. The caller's `split_at` calls
        // then find the boundaries on VMA edges and do nothing.
        self.try_split_at(addr).is_ok() && self.try_split_at(end).is_ok()
    }

    /// Split the VMA that *strictly* contains the page-aligned `boundary` into
    /// two adjacent VMAs `[start, boundary)` (kept in the original slot) and
    /// `[boundary, end)` (moved to a fresh slot).  Returns `true` if a split
    /// occurred.
    ///
    /// No-op (`false`) when `boundary` coincides with a VMA edge or falls in a
    /// hole (nothing to split), or when the containing VMA is a device mapping
    /// (`file_cap == usize::MAX`) — device ranges are mapped and torn down
    /// whole and are never sub-divided.
    ///
    /// The physical↔virtual mapping is untouched; only the VMA bookkeeping is
    /// repartitioned, so no PTE is rewritten here.  An *eager* (contiguous
    /// buddy-backed) VMA is first converted to per-page lazy tracking — exactly
    /// the transformation `mm::cow::clone_as` performs — so the two halves each
    /// own and free their own pages independently.  The original buddy block is
    /// reconstructed by the allocator's coalescing as its pages are freed one
    /// order-0 page at a time.
    ///
    /// This is the shared primitive behind `unmap_range`'s middle-punch and
    /// `mprotect`'s sub-range: the dynamic loader (`ld.so`) relies on both when
    /// it `MAP_FIXED`-overlays library segments and applies RELRO.
    pub fn split_at(&mut self, boundary: usize) -> bool {
        // Allocation failure leaves the table unchanged (no split): the
        // callers reserve through `reserve_vma_slots`, which splits first.
        self.try_split_at(boundary).unwrap_or(false)
    }

    /// `split_at` with every allocation done before any state changes
    /// (the eager->lazy conversion excepted: it preserves the mapping).
    /// `Err(())` = out of memory, nothing split.
    pub fn try_split_at(&mut self, boundary: usize) -> Result<bool, ()> {
        let boundary = boundary & !(PAGE_SIZE - 1);

        // Locate the VMA whose interior the boundary lands in.
        let idx = match self.index.find(boundary) {
            Some(e) if e.start < boundary => e.slot as usize,
            _ => return Ok(false),
        };
        // Device mappings are never split.
        if matches!(self.regions[idx], Some(ref r) if r.file_cap == usize::MAX) {
            return Ok(false);
        }
        // The tail's slot must exist before anything is touched.
        if self.free_slots.is_empty() && self.regions.len() >= self.regions.capacity()
            && crate::failinj::fail(crate::failinj::SPLIT) { return Err(()); }
        let Some(tail_slot) = self.alloc_vma_slot(boundary) else { return Err(()) };

        // Convert eager → per-page lazy in place, then peel the tail pages off.
        let head_fa = self.regions[idx].as_ref().map_or(FaState::default(), |r| r.fa);
        let (r_end, tail_pages, right_count, flags, prot, map_flags,
             file_cap, right_off, right_len, cow, tail_written,
             tail_shm, tail_shm_pgoff, (tail_vmo, tail_via)) = {
            let r = self.regions[idx].as_mut().unwrap();
            if !r.try_make_lazy() { return Err(()); }

            let split_idx   = (boundary - r.start) / PAGE_SIZE;
            let split_bytes = (split_idx * PAGE_SIZE) as u64;
            let orig_len    = r.file_len;

            // Same cut through the written bitmap: bit `split_idx + k` of
            // the left half becomes bit `k` of the right one. Built before
            // the (fallible) page-table cut so nothing is half done.
            let mut tail_w = Words::new();
            let w_bits = r.written.len() * 64;
            if split_idx < w_bits
                && (crate::failinj::fail(crate::failinj::SPLIT) || !tail_w.grow((w_bits - split_idx + 63) / 64)) { return Err(()); }
            for i in split_idx..w_bits {
                if r.is_written(i) {
                    let k = i - split_idx;
                    tail_w[k / 64] |= 1u64 << (k % 64);
                }
            }
            let tail = if split_idx < r.lazy_pages.len() {
                match r.lazy_pages.try_split_off(split_idx) { Some(t) => t, None => return Err(()) }
            } else {
                crate::pagevec::PageVec::new()
            };
            if split_idx / 64 < r.written.len() {
                r.written.truncate(split_idx / 64 + 1);
                if split_idx % 64 == 0 { r.written.truncate(split_idx / 64); }
                else { r.written[split_idx / 64] &= (1u64 << (split_idx % 64)) - 1; }
            }
            let r_end = r.end;
            // What moves to the tail is counted again when the tail goes in.
            self.locked = self.locked.saturating_sub(lock_cost(self.stack_from, boundary, r_end, r.map_flags));

            // Left half: ends at boundary, keeps its file offset but its file
            // extent is clipped to what precedes the boundary.
            self.shape += 1;
            self.index.set_end(r.start, boundary);
            r.end = boundary;
            // The two halves have what the whole had: only the shorter one is counted. A one-page mprotect at the end of
            // a big region must not walk the region.
            let had = r.lazy_count;
            let right_count = if tail.len() <= split_idx { tail.count_present() } else { had - r.lazy_pages.count_present().min(had) };
            r.lazy_count = had - right_count.min(had);
            self.rss = self.rss.saturating_sub(had - r.lazy_count);
            // Only the bytes of a file or a tmpfs object have an offset. Plain memory keeps 0, or `try_join` would never take
            // the two halves for equal again.
            let right_off = if r.file_cap == 0 && r.vmo == 0 && r.map_flags & MAP_FILE_COPY == 0 { r.file_off } else { r.file_off + split_bytes };
            let right_len = orig_len.saturating_sub(split_bytes);
            if is_file_backed(r.file_cap) && r.file_len > split_bytes {
                r.file_len = split_bytes;
            }

            (r_end, tail, right_count, r.flags, r.prot, r.map_flags,
             r.file_cap, right_off, right_len, r.cow, tail_w,
             r.shm.clone(), r.shm_pgoff + split_idx, (r.vmo, r.via))
        };

        // Each surviving VMA holds its own reference on the backing file.
        if is_file_backed(file_cap) { file_retain(file_cap); }
        vmo_retain(tail_vmo, map_flags);

        let new_region = VmaRegion {
            start: boundary,
            end:   r_end,
            phys:  0,
            flags,
            lazy:  true,
            lazy_pages: tail_pages,
            lazy_count: right_count,
            prot,
            map_flags,
            file_cap,
            file_off: right_off,
            file_len: right_len,
            cow,
            written: tail_written,
            shm: tail_shm,
            shm_pgoff: tail_shm_pgoff,
            vmo: tail_vmo,
            via: tail_via,
            fa: FaState { adv: head_fa.adv, wide: head_fa.wide, key: head_fa.key, ..Default::default() },
        };

        self.put_vma(tail_slot, new_region);
        Ok(true)
    }

    /// Unmap a virtual address range `[virt, virt+len)`, freeing any backing pages.
    ///
    /// Splits any VMA straddling either end of the range (see [`split_at`]) so
    /// that every overlap becomes a wholly-contained VMA, then removes those
    /// VMAs in full.  This makes front-, back-, and middle-punches uniform and
    /// leak-free — including the middle-punch the dynamic loader triggers with
    /// its `MAP_FIXED` segment overlays.
    ///
    /// [`split_at`]: Self::split_at
    pub fn unmap_range(&mut self, virt: usize, len: usize) -> bool { self.unmap_range_inner(virt, len, true) }

    /// The last part of a munmap of `[virt, end)`, as much as one bounded hold may do, from the top down: the end of what is left, `virt`
    /// when that is nothing. From the top, so that a large VMA only loses its tail each time, which costs what is in the tail. An
    /// eager block and a device range go whole. `tables`: free the page tables that get empty too (else [`Self::prune_step`] has to).
    /// `width`: kept by the caller, `usize::MAX` at first. `None`: no memory for a split, nothing changed.
    pub fn unmap_tail(&mut self, virt: usize, end: usize, tables: bool, width: &mut usize) -> Option<usize> {
        // Removing a VMA costs about as much as this many pages.
        const PER_VMA: usize = 8;
        let last = self.index.below(end).filter(|e| e.end > virt).and_then(|e| self.regions[e.slot as usize].as_ref());
        let Some(r) = last else {
            if tables { self.unmap_range_inner(virt, end - virt, true).then_some(())?; }
            return Some(virt);
        };
        let first = r.start.max(virt);
        let mut lo = first;
        let cut = if r.lazy && r.walk_cost(first, r.end.min(end)) > WALK_BUDGET {
            let ix = |va: usize| (va - r.start) / PAGE_SIZE;
            r.lazy_pages.last_part(ix(first), ix(r.end.min(end)), WALK_BUDGET).map(|i| r.start + i * PAGE_SIZE)
        } else {
            // More VMAs below it, as far as the budget goes.
            lo = first.saturating_sub(*width).max(virt);
            while lo < first {
                let mut cost = 0usize;
                for r in self.overlapping(lo, end) {
                    cost += PER_VMA + r.walk_cost(r.start.max(lo), r.end.min(end));
                    if cost > WALK_BUDGET { break; }
                }
                if cost <= WALK_BUDGET { break; }
                lo = first - ((first - lo) / 4 & !(PAGE_SIZE - 1));
            }
            *width = (first - lo).saturating_mul(16).max(PAGE_SIZE);
            // Whole VMAs only.
            if lo > virt {
                if let Some(e) = self.index.find(lo).filter(|e| e.start < lo) { lo = e.end; }
            }
            None
        };
        // No memory for the cut: the VMA goes whole.
        if let Some(c) = cut { if self.try_split_at(c).is_ok() { lo = c; } }
        self.unmap_range_inner(lo, end - lo, tables).then_some(lo)
    }

    /// Free the empty page tables of `[at, end)`, those of one GiB in one hold; returns the address to go on at, `end` when done. May run
    /// at any time: only empty tables go, and a table that is needed again is made again.
    pub fn prune_step(&mut self, at: usize, end: usize) -> usize {
        let pt = self.page_table_root;
        // Where the next GiB with tables after the first one begins: absent ones cost nothing.
        let next = unsafe { crate::paging::count_user_page_tables(pt, at, 1) }.1.min(end);
        let mut tables = crate::paging::TableList::default();
        unsafe { crate::paging::prune_user_page_tables(pt, at, next, &mut tables); }
        if !tables.is_empty() {
            let mut t = tlb_flush_range_start(pt, at, (next - at) / PAGE_SIZE);
            free_after_flush(pt, &mut t, Held { tables, ..Held::default() });
        }
        next
    }

    /// Take the page-table entries of the resident pages of `[at, end)` away, one bounded hold; returns the address to go on at, `end`
    /// when done. The pages stay: a touch puts the entry back. Before a move of a large mapping, whose own hold then finds few of them.
    pub fn drop_entries(&mut self, at: usize, end: usize, width: &mut usize) -> usize {
        // A fault repairs entries of per-page VMAs only.
        let mut pos = at;
        while let Some(e) = self.next_in(&mut pos, end) {
            if !self.regions[e.slot as usize].as_mut().is_none_or(|r| r.try_make_lazy()) { return end; }
        }
        let Some((lo, hi)) = self.walk_window(at, end, width, |r| r.lazy) else { return end };
        notify_range_invalidate(self.page_table_root, lo, hi - lo);
        let pt = self.page_table_root;
        let (mut next, mut left, mut top) = (hi, WALK_BUDGET, lo);
        for r in self.overlapping(lo, hi).filter(|r| r.lazy && r.has_pages()) {
            let (first, last) = ((r.start.max(lo) - r.start) / PAGE_SIZE, (r.end.min(hi) - r.start) / PAGE_SIZE);
            for (i, _) in r.lazy_pages.present_from(first).take_while(|&(i, _)| i < last) {
                let va = r.start + i * PAGE_SIZE;
                if left == 0 { next = next.min(va); break; }
                left -= 1;
                unsafe { unmap_page(pt, va); }
                top = top.max(va + PAGE_SIZE);
            }
        }
        tlb_flush_range(pt, lo, (top - lo) / PAGE_SIZE);
        next
    }

    /// May the page tables of the just unmapped `[virt, end)` stay although they may be empty now? A program that maps, touches and
    /// unmaps a small range again and again gets the same address each time; to clear, search and free a table and a directory
    /// for it cost a tenth of the round. So one 2 MiB block keeps its tables, at most three pages, until a larger unmap covers it
    /// or the process ends. Another one takes its place when two small unmaps in a row fall into it, and the tables of the old one
    /// go if they are empty: whatever a program does with its addresses, it keeps no more than these. The entries of the pages are
    /// gone and flushed as always.
    fn keeps_tables(&mut self, virt: usize, end: usize) -> bool {
        const BLOCK: usize = 1 << 21;
        let block = virt & !(BLOCK - 1);
        // The last block of the address space has no end that fits; no program has a page there.
        let Some(top) = block.checked_add(BLOCK) else { return false };
        if end > top || end - virt == BLOCK { return false; }
        if self.kept_block == block { self.last_block = usize::MAX; return true; }
        if self.last_block != block { self.last_block = block; return false; }
        self.last_block = usize::MAX;
        let old = core::mem::replace(&mut self.kept_block, block);
        // Only empty tables go, after a flush of their own.
        if old != usize::MAX { self.prune_step(old, old + BLOCK); }
        true
    }

    fn unmap_range_inner(&mut self, virt: usize, len: usize, prune: bool) -> bool {
        if len == 0 { return true; }
        let virt = virt & !(PAGE_SIZE - 1);
        let len  = (len + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        let end  = match virt.checked_add(len) { Some(e) => e, None => return true };
        // A split that cannot get a VMA slot fails the whole call (ENOMEM)
        // before anything is unmapped.
        if !self.reserve_vma_slots(virt, end) { return false; }

        // Resident and mapped totals are about to drop: record the peaks.
        let q0 = crate::lockprof::t();
        self.update_hiwater();

        // After splitting at both boundaries, any VMA overlapping [virt,end) is
        // fully contained within it.
        self.split_at(virt);
        self.split_at(end);
        notify_range_invalidate(self.page_table_root, virt, end - virt);
        crate::lockprof::seg(0, q0);
        let q1 = crate::lockprof::t();

        let pt = self.page_table_root;
        let mut did_unmap = false;
        // Frames are released only after the TLB flush below: until every
        // CPU has dropped its translation, a sibling thread can still write
        // through it, and a frame already handed to another process would
        // take that write.
        // Neither list may need memory that is not there: half an unmap
        // cannot be taken back (see `Gone`).
        let span = Span { root: pt, va: virt, pages: len / PAGE_SIZE };
        let mut released = Gone::new();
        let mut released_blocks: Vec<(usize, usize)> = Vec::new();
        let mut released_dev: Vec<(usize, usize)> = Vec::new();

        let mut at = virt;
        while let Some(e) = self.next_in(&mut at, end) {
            // A device mapping that sticks out is never split: it stays whole.
            if e.start < virt || e.end > end { continue; }
            let Some(region) = self.take_vma(e.slot as usize) else { continue };

            let r_start = region.start;
            let r_end   = region.end;
            let n_pages = (r_end - r_start) / PAGE_SIZE;

            if region.lazy {
                for (i, phys) in region.lazy_pages.present() {
                    {
                        unsafe { unmap_page(pt, r_start + i * PAGE_SIZE); }
                        released.push(phys, span);
                        did_unmap = true;
                    }
                }
            } else if region.file_cap == usize::MAX {
                // Device mapping: drop the PTEs but never free the phys range.
                // Its reference on the range goes after the TLB flush below.
                unsafe { crate::paging::unmap_pages(pt, r_start, n_pages); }
                if released_dev.try_reserve(1).is_ok() { released_dev.push((region.phys, r_end - r_start)); }
                else if span.flush_now() { device_vma_release(region.phys, r_end - r_start); }
                did_unmap = true;
            } else {
                // Eager, contiguous buddy-backed block: unmap and free whole.
                unsafe { crate::paging::unmap_pages(pt, r_start, n_pages); }
                if region.phys != 0 {
                    if released_blocks.try_reserve(1).is_ok() { released_blocks.push((region.phys, pages_to_order(n_pages))); }
                    else if span.flush_now() { buddy_free(region.phys, pages_to_order(n_pages)); }
                    else { lost(1 << pages_to_order(n_pages)); }
                }
                did_unmap = true;
            }

            if is_file_backed(region.file_cap) {
                file_release(region.file_cap);
            }
            vmo_release(region.vmo, region.map_flags);
        }

        // Only a PTE that was present can be cached in a TLB (an absent
        // lazy page never had one; every path that clears a lazy page's PTE
        // shoots down itself). So a VMA that was never touched — ld.so's
        // whole-library reservation it then MAP_FIXED-overlays with the
        // segments, now that file mappings are demand-paged — goes without
        // the all-CPU shootdown, which cost 0.5-1.2 s per overlay on
        // x86_64/TCG.
        //
        // Page-table nodes the range leaves empty go too. Without this a
        // process that maps and unmaps in a moving window (a video decoder's
        // frame buffers) kept every PT/PD it ever touched until exit. They
        // are unlinked now and freed only after the flush below, which covers
        // every VA they translated within the range: until then a walk cache
        // may still point into them (x86 `invlpg`/CR3 reload and AArch64
        // `tlbi vaae1is`/`vmalle1is` drop the non-leaf entries too).
        crate::lockprof::seg(1, q1);
        let q2 = crate::lockprof::t();
        let mut tables = crate::paging::TableList::default();
        if prune && !self.keeps_tables(virt, end) { unsafe { crate::paging::prune_user_page_tables(pt, virt, end, &mut tables); } }
        crate::lockprof::seg(2, q2);
        // Nothing was in the page table: nothing to flush and nothing that waits for a flush.
        if !did_unmap && tables.is_empty() { return true; }
        let q3 = crate::lockprof::t();
        let mut ticket = tlb_flush_range_start(pt, virt, len / PAGE_SIZE);
        crate::lockprof::seg(3, q3);
        let q4 = crate::lockprof::t();
        let (frames, more) = released.take_lists(span);
        free_after_flush(pt, &mut ticket, Held { frames, more, blocks: released_blocks, dev: released_dev, tables });
        crate::lockprof::seg(4, q4);
        true
    }

    /// True if `[start, start+len)` overlaps no VMA and no arch-reserved range.
    pub fn range_is_free(&self, start: usize, len: usize) -> bool {
        let end = match start.checked_add(len) { Some(e) => e, None => return false };
        if self.occupied(start, end) { return false; }
        let mut i = 0;
        while let Some((s, e)) = crate::paging::user_reserved_range(i) {
            if start < e && end > s { return false; }
            i += 1;
        }
        true
    }

    /// Lowest address in `[MMAP_BASE, MMAP_TOP)` where `len` bytes (rounded
    /// to pages) fit without touching a VMA, an arch-reserved range or the
    /// brk heap's growth room: the placement for every mmap that has neither
    /// MAP_FIXED nor a usable hint.
    ///
    /// First fit over this address space's own VMAs, so a freed range is
    /// reused. Until 2026-10-14 placement was a system-wide bump cursor that
    /// never went back: a long-lived process that maps and unmaps (Firefox
    /// decoding video) walked an ever-moving window up its address space,
    /// paying fresh page tables for every step (~10 KiB of MemFree per
    /// map/unmap cycle, returned only at exit) on the way to exhausting it.
    pub fn find_free_range(&self, len: usize) -> Option<usize> {
        let len = len.checked_add(PAGE_SIZE - 1)? & !(PAGE_SIZE - 1);
        if len == 0 || len > MMAP_TOP - MMAP_BASE { return None; }
        // brk grows up from heap_start; keep room above the break so a heap
        // that happens to sit inside the window is not walled in by mmap.
        let heap = if self.heap_start != 0 {
            Some((self.heap_start, self.heap_end.max(self.heap_start).saturating_add(BRK_ROOM)))
        } else { None };
        let mut cur = MMAP_BASE;
        // Each round but the last steps over one of the few ranges that are not VMAs.
        loop {
            cur = self.index.first_gap(cur, len);
            let end = cur.checked_add(len)?;
            if end > MMAP_TOP { return None; }
            let mut next = cur;
            let mut i = 0;
            while let Some((s, e)) = crate::paging::user_reserved_range(i) {
                if s < end && e > cur { next = next.max(e); }
                i += 1;
            }
            if let Some((s, e)) = heap { if s < end && e > cur { next = next.max(e); } }
            if next == cur { return Some(cur); }
            cur = next;
        }
    }

    /// `madvise(MADV_DONTNEED)`: drop the resident pages of `[virt, virt+len)`
    /// so the next touch faults afresh. For a private mapping that is the
    /// whole point of the call: anonymous pages read back as zeros and private
    /// file pages as the file's bytes again, discarding private writes. Shared
    /// mappings keep their data in the shared object: shared anonymous memory
    /// is zapped (PTEs and this mapping's references dropped) and refaults
    /// the same frames from its [`crate::shmem`] object; tmpfs/memfd and
    /// page-cache mappings, which cannot refault, and device mappings are
    /// left alone. Returns false if part of the range is not mapped (ENOMEM).
    ///
    /// Allocators depend on the zeros. Scudo's secondary cache (Firefox's
    /// allocator on Alpine) releases idle blocks with MADV_DONTNEED, marks
    /// them `Time = 0`, and later hands one out for calloc() *without* a
    /// memset because "released means zeroed". This used to be a no-op, so
    /// calloc returned stale data: hash tables with live-looking slots holding
    /// a NULL key, double frees ("Scudo ERROR: invalid chunk state").
    ///
    /// The whole range in one hold: for ranges the caller knows to be small. `madvise` uses [`Self::look`] and
    /// [`Self::drop_pages`] with an interrupt window between holds.
    pub fn discard_range(&mut self, virt: usize, len: usize) -> bool {
        let virt = virt & !(PAGE_SIZE - 1);
        let len  = (len + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        let end  = match virt.checked_add(len) { Some(e) => e, None => return false };
        let (mut at, mut width) = (virt, usize::MAX);
        while at < end { at = self.drop_pages(at, end, &mut width, true); }
        self.covers(virt, end)
    }

    /// Is every page of `[virt, end)` part of some VMA?
    pub fn covers(&self, virt: usize, end: usize) -> bool {
        let covered: usize = self.overlapping(virt, end)
            .map(|r| r.end.min(end) - r.start.max(virt)).sum();
        covered == end.saturating_sub(virt)
    }

    /// The next part of `[at, end)` one hold may work on: from the first VMA that `select` takes and that has something to walk,
    /// as far as [`WALK_BUDGET`] pages go. Only when that part is a single VMA may its cost be higher; the walk itself then
    /// stops within it. `width`: the caller keeps it from hold to hold (`usize::MAX` at first), it saves most of the estimates.
    fn walk_window(&self, at: usize, end: usize, width: &mut usize, select: fn(&VmaRegion) -> bool) -> Option<(usize, usize)> {
        let (first, first_end) = self.overlapping(at, end).find(|r| select(r) && r.has_pages()).map(|r| (r.start.max(at), r.end.min(end)))?;
        let mut stop = first.saturating_add(*width).min(end).max(first_end);
        while stop > first_end {
            let mut cost = 0usize;
            for r in self.overlapping(first, stop) {
                if !select(r) { continue; }
                cost += r.walk_cost(r.start.max(first), r.end.min(stop));
                if cost > WALK_BUDGET { break; }
            }
            if cost <= WALK_BUDGET { break; }
            stop = (first + ((stop - first) / 4 & !(PAGE_SIZE - 1))).max(first_end);
        }
        *width = (stop - first).saturating_mul(16);
        Some((first, stop))
    }

    /// Drop resident pages of `[at, end)` (page aligned): PTEs cleared, one TLB flush, then the frames released; every VMA
    /// stays. One bounded hold: returns the address to go on at with the next one, `end` when nothing is left. Parts without
    /// pages cost next to nothing, however large. `width`: see [`Self::walk_window`].
    ///
    /// `discard`: madvise(MADV_DONTNEED), see [`Self::discard_range`] for what it takes. Otherwise the first part of a munmap,
    /// which takes everything that could be faulted in again; what is left goes with the VMAs in `unmap_range`.
    ///
    /// Every PTE is cleared and the range flushed on every CPU before any
    /// frame is released, so no CPU can reach a frame after it is reused.
    pub fn drop_pages(&mut self, at: usize, end: usize, width: &mut usize, discard: bool) -> usize {
        let select = if discard { VmaRegion::discardable } else { VmaRegion::strippable };
        let window = self.walk_window(at, end, width, select);
        // The parts passed over too: a hypervisor may still map there what left the VMA another way (a hole punched into the
        // file), or a page of a VMA that keeps its own. Before the first frame goes, also for a munmap.
        let told = window.map_or(end, |(_, hi)| hi);
        notify_range_invalidate(self.page_table_root, at, told.saturating_sub(at));
        let Some((lo, hi)) = window else { return end };
        self.update_hiwater();
        let pt = self.page_table_root;
        let mut next = hi;
        let mut left = WALK_BUDGET;
        let span = Span { root: pt, va: lo, pages: (hi - lo) / PAGE_SIZE };
        let mut released = Gone::new();
        // End of the highest page dropped.
        let mut top = lo;
        let mut pos = lo;
        while let Some(e) = self.next_in(&mut pos, hi) {
            let Some(region) = self.regions[e.slot as usize].as_mut() else { continue };
            if !select(region) || !region.has_pages() { continue; }
            let (start, from) = (region.start, region.start.max(lo));
            let to = region.end.min(hi);
            if !region.lazy {
                // An eager anonymous block is never shared (fork converts it
                // to a lazy CoW VMA first): zero it in place.
                let to_now = to.min(from + left * PAGE_SIZE);
                unsafe {
                    core::ptr::write_bytes(crate::phys_to_virt(region.phys + (from - start)) as *mut u8, 0, to_now - from);
                }
                left -= (to_now - from) / PAGE_SIZE;
                if to_now < to { next = next.min(to_now); }
                continue;
            }
            let (written, mut n) = (&mut region.written, 0usize);
            let stopped = region.lazy_pages.take_range((from - start) / PAGE_SIZE, (to - start) / PAGE_SIZE, left, |i, phys| {
                unsafe { unmap_page(pt, start + i * PAGE_SIZE); }
                if let Some(w) = written.get_mut(i / 64) { *w &= !(1u64 << (i % 64)); }
                top = top.max(start + (i + 1) * PAGE_SIZE);
                released.push(phys, span);
                n += 1;
            });
            left -= n;
            region.lazy_count = region.lazy_count.saturating_sub(n);
            match stopped {
                Some(i) => next = next.min(start + i * PAGE_SIZE),
                // The table of a VMA that is about to go, or a big one without a page left, goes now and not in the hold that
                // removes the VMAs.
                None if from == start && to == region.end && (!discard || region.lazy_pages.scan_cost(0, usize::MAX) != 0) => {
                    region.lazy_pages = crate::pagevec::PageVec::new();
                }
                None => {}
            }
        }
        self.rss = self.rss.saturating_sub(released.n);
        if released.n != 0 {
            let mut t = tlb_flush_range_start(pt, lo, (top - lo) / PAGE_SIZE);
            let (frames, more) = released.take_lists(span);
            free_after_flush(pt, &mut t, Held { frames, more, ..Held::default() });
        }
        next
    }

    /// Unmap `size` bytes starting at `virt` and free the backing pages.
    ///
    /// Delegates to [`unmap_range`]; kept for compatibility with existing call sites.
    pub fn unmap(&mut self, virt: usize, size: usize) -> bool {
        self.unmap_range(virt, size)
    }

    /// Page-cache keys of the shared file mappings overlapping
    /// `[addr, addr+len)` (msync). None if part of the range is unmapped.
    pub fn shared_file_keys(&self, addr: usize, len: usize) -> Option<Vec<u64>> {
        let end = addr.checked_add((len + PAGE_SIZE - 1) & !(PAGE_SIZE - 1))?;
        let mut keys: Vec<u64> = Vec::new();
        let mut covered = 0usize;
        for r in self.overlapping(addr, end) {
            covered += r.end.min(end) - r.start.max(addr);
            if r.lazy && r.map_flags & MAP_SHARED != 0 && is_file_backed(r.file_cap) {
                let k = file_key(r.file_cap);
                if k != 0 && keys.last() != Some(&k) { keys.try_reserve(1).ok()?; keys.push(k); }
            }
        }
        if covered < end - addr { return None; }
        keys.sort_unstable();
        keys.dedup();
        Some(keys)
    }

    /// Lowest page in `[from, end)` that belongs to a file-backed VMA and is
    /// not populated yet — what a kernel prefault must read in (unlocked,
    /// through the real fault path) before its locked `prefault_range` walk.
    pub fn first_absent_file_page(&self, from: usize, end: usize) -> Option<usize> {
        let from = from & !(PAGE_SIZE - 1);
        for r in self.overlapping(from, end) {
            if !r.lazy || !(is_file_backed(r.file_cap) || r.vmo != 0) { continue; }
            let mut va = from.max(r.start);
            let stop = end.min(r.end);
            while va < stop {
                let idx = (va - r.start) / PAGE_SIZE;
                if r.lazy_pages.get(idx).copied().unwrap_or(0) == 0 { return Some(va); }
                va += PAGE_SIZE;
            }
        }
        None
    }

    /// Record the POSIX protection of the VMA starting at `virt` (used by
    /// mmap's eager file copy, which installs the final page flags directly
    /// through `map`, whose VMA would otherwise claim PROT_READ|PROT_WRITE).
    pub fn set_prot(&mut self, virt: usize, prot: u32) {
        if let Some(r) = self.starting_at(virt) {
            r.prot = prot;
        }
    }

    /// The VMA starting at `virt`, just made by [`map_lazy`](Self::map_lazy), only keeps the range from other threads: no access
    /// rights, and never joined to a mapping next to it.
    pub fn set_placeholder(&mut self, virt: usize) {
        if let Some(r) = self.starting_at(virt) { r.prot = 0; r.map_flags |= MAP_PLACEHOLDER; }
    }

    /// Release what is left of the placeholders in `[start, end)`, and nothing that another thread mapped there meanwhile.
    pub fn drop_placeholders(&mut self, start: usize, end: usize) {
        let mut at = start;
        while let Some(e) = self.next_in(&mut at, end) {
            if !self.regions[e.slot as usize].as_ref().is_some_and(|r| r.map_flags & MAP_PLACEHOLDER != 0) { continue; }
            let (lo, hi) = (e.start.max(start), e.end.min(end));
            self.unmap_range(lo, hi - lo);
        }
    }

    /// Join the private anonymous VMAs in and next to `[start, end)` that touch and differ in nothing but their extent
    /// (Linux's `vma_merge`): after a new mapping, and after an mprotect that made pieces equal again. Without this an
    /// allocator that maps one page at a time (musl's mallocng under rustc) ends with ~25 000 adjacent identical VMAs in
    /// one process, and one that opens a reservation piece by piece with mprotect (glibc's arenas) with one per step.
    ///
    /// The whole range in one hold: for one mapping. A caller with a range of any size takes [`Self::merge_anon_step`].
    pub fn merge_anon(&mut self, start: usize, end: usize) {
        let mut at = Some(start);
        while let Some(a) = at { at = self.merge_anon_step(a, end); }
    }

    /// [`Self::merge_anon`] as far as one bounded hold goes ([`WALK_BUDGET`] VMAs looked at and pages moved). Returns the
    /// address to go on at, None at the end. What is not joined yet is as valid as before.
    pub fn merge_anon_step(&mut self, start: usize, end: usize) -> Option<usize> {
        let start = start & !(PAGE_SIZE - 1);
        let mut cur = self.index.below(start).filter(|e| e.end >= start).or_else(|| self.index.from(start))?;
        let mut cost = 0;
        while let Some(next) = self.index.from(cur.end).filter(|e| e.start <= end) {
            // The next call finds `cur` again: it is the one that ends at or before this address.
            if cost >= WALK_BUDGET { return Some(next.start); }
            let pages = self.regions[next.slot as usize].as_ref().map_or(0, |r| r.lazy_count);
            cost += 1;
            cur = if next.start == cur.end && self.try_join(cur.slot as usize, next.slot as usize) {
                cost += pages;
                Entry { end: next.end, ..cur }
            } else { next };
        }
        None
    }

    /// One bounded hold of making `[start, end)` a single VMA, for a call that needs it to be one. Unlike [`Self::merge_anon_step`]
    /// it also takes a neighbour with a long table of frames, over in pieces, each cut off its front and joined to the VMA before
    /// it. `true`: there is more to do. What is not joined yet is as valid as before.
    pub fn join_step(&mut self, start: usize, end: usize) -> bool {
        /// Whole chunks of the table of frames, which a cut moves without copying, and no more than `try_join` takes.
        const PIECE: usize = 512;
        for _ in 0..WALK_BUDGET / PIECE {
            let Some(cur) = self.index.find(start).filter(|e| e.end < end) else { return false };
            let Some(next) = self.index.from(cur.end).filter(|e| e.start == cur.end) else { return false };
            let (a, b) = (cur.slot as usize, next.slot as usize);
            if !self.joinable(a, b) { return false; }
            if self.try_join(a, b) { continue; }
            if (next.end - next.start) / PAGE_SIZE <= PIECE
                || self.try_split_at(next.start + PIECE * PAGE_SIZE) != Ok(true) || !self.try_join(a, b) { return false; }
        }
        true
    }

    /// `[start, end)`, not empty, just got a protection. `.0`: leave it a VMA of its own, because its protection goes back and
    /// forth and every join is a split again at the next call, both moving the frames of the shorter neighbour. `.1`: a range
    /// left so before that is no longer among the last ones, to be joined now.
    pub fn protect_again(&mut self, start: usize, end: usize) -> (bool, Option<(usize, usize)>) {
        if let Some(f) = self.flips.iter_mut().find(|f| f.start == start && f.end == end) {
            f.calls = f.calls.saturating_add(1);
            // Only one that is a single VMA: pieces inside it are joined.
            return (f.calls >= FLIP_CALLS && self.index.find(start).is_some_and(|e| e.start == start && e.end == end), None);
        }
        let old = core::mem::replace(&mut self.flips[self.flip_next], Flip { start, end, calls: 1 });
        self.flip_next = (self.flip_next + 1) % FLIPS;
        (false, (old.calls >= FLIP_CALLS).then_some((old.start, old.end)))
    }

    /// May `[start, end)` hold VMAs that [`Self::protect_again`] left unjoined? For a call that wants the range in one VMA.
    pub fn unjoined(&self, start: usize, end: usize) -> bool {
        self.flips.iter().any(|f| f.calls >= FLIP_CALLS && f.start <= end && f.end >= start)
    }

    /// The child of a fork has the parent's VMAs, so also the unjoined ones.
    pub(crate) fn copy_flips(&mut self, from: &Self) { (self.flips, self.flip_next) = (from.flips, from.flip_next); }

    /// Are the VMAs in slots `a` and `b` neighbours that differ in nothing but their extent?
    fn joinable(&self, a: usize, b: usize) -> bool {
        fn plain(r: &VmaRegion) -> bool {
            r.lazy && r.phys == 0 && r.file_cap == 0 && r.file_off == 0 && r.file_len == 0
                && r.shm.is_none() && r.vmo == 0 && r.via == 0 && r.written.is_empty()
                && r.map_flags & (MAP_SHARED | MAP_ANONYMOUS) == MAP_ANONYMOUS
        }
        let (stack, heap) = (self.stack_top, self.heap_start);
        let named = |r: &VmaRegion| (stack != 0 && r.start < stack && stack <= r.end) || (heap != 0 && r.start <= heap && heap < r.end);
        let (Some(Some(p)), Some(Some(n))) = (self.regions.get(a), self.regions.get(b)) else { return false };
        p.end == n.start && plain(p) && plain(n) && !named(p) && !named(n)
            && p.flags.bits() == n.flags.bits() && p.prot == n.prot && p.map_flags == n.map_flags && p.fa.adv == n.fa.adv && p.fa.wide == n.fa.wide
    }

    /// Make the VMA in slot `b` part of the one in slot `a`, which ends where it starts. Only plain private anonymous
    /// memory outside the heap and the main stack (these two are known by one address in them).
    fn try_join(&mut self, a: usize, b: usize) -> bool {
        /// A VMA with a longer table of frames stays by itself: moving the table would cost more than it saves.
        const MOVE_PAGES: usize = 512;
        if !self.joinable(a, b) { return false; }
        let (Some(Some(p)), Some(Some(n))) = (self.regions.get(a), self.regions.get(b)) else { return false };
        if n.lazy_count != 0 && n.lazy_pages.len() > MOVE_PAGES { return false; }
        let (off, end, count) = (p.pages(), n.end, n.lazy_count);
        if count != 0 {
            let last = n.lazy_pages.present().last().map_or(0, |(i, _)| i);
            let first = n.lazy_pages.present().next().map_or(0, |(i, _)| i);
            if !self.regions[a].as_mut().unwrap().lazy_pages.try_prepare(off + first, off + last + 1) { return false; }
        }
        let Some(gone) = self.take_vma(b) else { return false };
        self.resize_vma(a, end);
        let p = self.regions[a].as_mut().unwrap();
        for (i, phys) in gone.lazy_pages.present() { p.lazy_pages[off + i] = phys; }
        p.lazy_count += count;
        // The careful one wins: with `cow` a page is checked for other owners before it is written in place.
        p.cow |= gone.cow;
        self.rss += count;
        true
    }

    /// Tag the tmpfs/memfd VMA starting at `virt` (just made by
    /// [`map_shared_frames`](Self::map_shared_frames)) with the VFS identity
    /// of its VMO and the byte offset of its first page in it.
    pub fn set_vmo(&mut self, virt: usize, vmo: u64, off: u64) {
        if let Some(r) = self.starting_at(virt) {
            let old = r.vmo;
            r.vmo = vmo;
            r.file_off = off;
            vmo_retain(vmo, r.map_flags);
            vmo_release(old, r.map_flags);
        }
    }

    /// The VMA starting at `virt`, just made for a tmpfs/memfd object, came through a descriptor open for writing.
    pub fn mark_writer(&mut self, virt: usize) {
        if let Some(r) = self.starting_at(virt).filter(|r| r.map_flags & MAP_WRITER == 0) {
            let was = r.map_flags;
            r.map_flags |= MAP_WRITER;
            vmo_retain(r.vmo, r.map_flags);
            vmo_release(r.vmo, was);
        }
    }

    /// The new mapping at `virt` is of a file opened through mount `via`.
    pub fn set_via(&mut self, virt: usize, via: u64) {
        ANY_VIA.store(true, Ordering::SeqCst);
        if let Some(r) = self.starting_at(virt) { r.via = via; }
    }

    /// The program in this new address space was started through mount `via`: its first mapping keeps it.
    pub fn set_image_via(&mut self, via: u64) {
        let first = self.regions.iter().flatten().filter(|r| r.start < r.end).map(|r| r.start).min();
        if let Some(virt) = first { self.set_via(virt, via); }
    }

    /// Mappings of files opened through a mount that `f` accepts.
    pub fn mapped_via_any(&self, f: &dyn Fn(u64) -> bool) -> usize {
        self.regions.iter().flatten().filter(|r| r.via != 0 && r.start < r.end && f(r.via)).count()
    }

    /// Mappings of files opened through mount `via`; with `write` those that are shared and are or can become writable.
    pub fn mapped_via(&self, via: u64, write: bool) -> usize {
        self.regions.iter().flatten().filter(|r| r.via == via && r.start < r.end
            && (!write || r.map_flags & MAP_SHARED != 0 && r.map_flags & MAP_NOMAYWRITE == 0)).count()
    }

    /// Lazy `MAP_SHARED` mapping of a tmpfs/memfd object: the VMA only names
    /// the object (`vmo`, byte offset `off` of its first page); every page
    /// is found by the fault path (`FaultPlan::Vmo`), so nothing is
    /// allocated, zeroed or pinned at mmap time. `writer`: it came through a descriptor open for writing
    /// ([`mark_writer`](Self::mark_writer)); counted with the mapping itself, under one hold of the objects' lock.
    pub fn map_shared_vmo_lazy(&mut self, virt: usize, size: usize, flags: PageFlags, vmo: u64, off: u64, writer: bool) -> bool {
        if vmo == 0 || !self.map_lazy(virt, size, flags, false) { return false; }
        let r = match self.starting_at(virt) {
            Some(r) => r,
            None => return false,
        };
        r.map_flags = MAP_SHARED | if writer { MAP_WRITER } else { 0 };
        r.prot = {
            let mut p = PROT_READ;
            if flags.contains(PageFlags::WRITABLE) { p |= PROT_WRITE; }
            if flags.contains(PageFlags::EXECUTE)  { p |= PROT_EXEC; }
            p
        };
        r.vmo = vmo;
        r.file_off = off;
        vmo_retain(vmo, r.map_flags);
        true
    }

    /// `MAP_PRIVATE` twin of [`map_shared_vmo_lazy`](Self::map_shared_vmo_lazy), for exec images on tmpfs and private
    /// maps too big to copy (with `mm.tmplazy=1` all of them):
    /// the VMA names the object and its pages are found by the fault path, mapped read-only; the first
    /// store (after an `mprotect`) takes the ordinary CoW promotion and never reaches the file.
    pub fn map_private_vmo_lazy(&mut self, virt: usize, size: usize, flags: PageFlags, vmo: u64, off: u64) -> bool {
        if vmo == 0 || !self.map_lazy(virt, size, flags, false) { return false; }
        let r = match self.starting_at(virt) {
            Some(r) => r,
            None => return false,
        };
        r.map_flags = MAP_PRIVATE;
        r.cow = true;
        r.prot = {
            let mut p = PROT_READ;
            if flags.contains(PageFlags::WRITABLE) { p |= PROT_WRITE; }
            if flags.contains(PageFlags::EXECUTE)  { p |= PROT_EXEC; }
            p
        };
        r.vmo = vmo;
        r.file_off = off;
        vmo_retain(vmo, r.map_flags);
        true
    }

    /// What `mremap` must know about `[addr, addr+len)` before it decides
    /// anything: the range must lie inside one VMA (else EFAULT).
    pub fn mremap_source(&self, addr: usize, len: usize) -> Result<MremapSource, isize> {
        let end = addr.checked_add(len).ok_or(-14isize)?;
        let r = self.find(addr).ok_or(-14isize)?;
        // A guard is a mapping of its own here: nothing moves or grows out of it.
        if end > r.end || r.map_flags & MAP_GUARD != 0 { return Err(-14); }
        Ok(MremapSource {
            vmo: r.vmo,
            // Plain memory has no offset: its VMA may start elsewhere at the caller's second look, when a neighbour was joined or
            // cut off, and it is still the same mapping.
            vmo_off: if r.file_cap == 0 && r.vmo == 0 && r.map_flags & MAP_FILE_COPY == 0 { 0 } else { r.file_off + (addr - r.start) as u64 },
            device: r.file_cap == usize::MAX,
            private_anon: r.file_cap == 0 && r.vmo == 0 && r.shm.is_none()
                && r.map_flags & (MAP_SHARED | MAP_FILE_COPY) == 0,
            ends_vma: end == r.end,
            locked: r.map_flags & MAP_MLOCKED != 0,
            lock_spare: if r.map_flags & MAP_LOCK_STACK != 0 { len / PAGE_SIZE - lock_cost(self.stack_from, addr, end, r.map_flags) } else { 0 },
            data: r.map_flags & MAP_SHARED == 0 && r.prot & PROT_WRITE != 0 && r.file_cap != usize::MAX && !self.is_stack_vma(r),
        })
    }

    /// `mremap` growing `[addr, addr+old_len)` to `new_len` bytes where it
    /// is (Linux's `vma_expandable`): the range must end its VMA and the room
    /// above must be free. The new pages fault in. Errors: EFAULT (-14) if the old range is
    /// not inside one VMA, ENOMEM (-12) if it cannot grow here.
    pub fn mremap_grow(&mut self, addr: usize, old_len: usize, new_len: usize) -> isize {
        if addr & (PAGE_SIZE - 1) != 0 { return -22; }
        let old_end = match addr.checked_add(old_len) { Some(e) => e, None => return -14 };
        let new_end = match addr.checked_add(new_len) { Some(e) => e, None => return -12 };
        let idx = match self.slot_of(addr) {
            Some(i) => i,
            None => return -14,
        };
        {
            let r = self.regions[idx].as_ref().unwrap();
            if old_end > r.end { return -14; }
            if old_end != r.end || r.file_cap == usize::MAX || new_end > USER_VA_END
                || new_end <= old_end
            {
                return -12;
            }
        }
        if !self.range_is_free(old_end, new_end - old_end) { return -12; }
        notify_range_invalidate(self.page_table_root, addr, old_len);
        let r = self.regions[idx].as_mut().unwrap();
        if !r.try_make_lazy() { return -12; }
        self.resize_vma(idx, new_end);
        self.regions[idx].as_mut().unwrap().extend_file_len();
        addr as isize
    }

    /// `mremap(MREMAP_MAYMOVE)`: move `[addr, addr+old_len)`, which lies in
    /// one VMA, to `[dest, dest+new_len)` (`new_len >= old_len`), which the
    /// caller has made free. The page-table entries move; the frames and the
    /// backing do not, so a moved shared mapping (shared anonymous memory, a
    /// shared file, a tmpfs/memfd object) keeps sharing with every other
    /// mapper, and a private one keeps its copy-on-write state. A grown tail
    /// faults in through the VMA's object or file as usual. With `dontunmap`
    /// (MREMAP_DONTUNMAP, private anonymous only) the old range stays mapped,
    /// empty. Returns `dest` or a negative errno.
    pub fn mremap_move(&mut self, addr: usize, old_len: usize, dest: usize, new_len: usize,
                       dontunmap: bool) -> isize {
        if addr & (PAGE_SIZE - 1) != 0 || dest & (PAGE_SIZE - 1) != 0 || new_len < old_len
            || old_len == 0
        {
            return -22;
        }
        let old_end = match addr.checked_add(old_len) { Some(e) => e, None => return -14 };
        let new_end = match dest.checked_add(new_len) { Some(e) => e, None => return -22 };
        if new_end > USER_VA_END { return -22; }
        if dest < old_end && new_end > addr { return -22; }
        if self.overlap_end(dest, new_len).is_some() { return -12; }
        let src = match self.mremap_source(addr, old_len) { Ok(s) => s, Err(e) => return e };
        let grow_pages = (new_len - old_len) / PAGE_SIZE;
        if dontunmap && !src.private_anon { return -22; }
        if src.device {
            // A device aperture is never split or grown (Linux: EFAULT for a
            // VM_PFNMAP grow); a whole one moves.
            let whole = self.find(addr).map_or(false, |r| r.start == addr && r.end == old_end);
            if grow_pages != 0 || !whole { return -14; }
        } else {
            if !self.reserve_vma_slots(addr, old_end) { return -12; }
            self.split_at(addr);
            self.split_at(old_end);
        }
        let idx = match self.index.find(addr) {
            Some(e) if e.start == addr && e.end == old_end => e.slot as usize,
            _ => return -14,
        };
        // Everything that can fail comes before the VMA is touched; it keeps its slot.
        if !self.index.prepare(dest) || !self.regions[idx].as_mut().unwrap().try_make_lazy() { return -12; }
        notify_range_invalidate(self.page_table_root, addr, old_len);
        let pt = self.page_table_root;
        let mut r = self.regions[idx].take().unwrap();
        self.locked = self.locked.saturating_sub(self.lock_cost(&r));
        r.map_flags &= !(MAP_LOCK_STACK | MAP_MAIN_STACK); // all of it counts now: see `MremapSource::lock_spare`
        let had = r.resident_pages();
        let old_pages = r.pages();

        if r.file_cap == usize::MAX {
            for i in 0..old_pages { unsafe { unmap_page(pt, addr + i * PAGE_SIZE); } }
            tlb_flush_range(pt, addr, old_pages);
            if r.prot & PROT_ACCESS != 0 {
                for i in 0..old_pages {
                    unsafe { map_page(pt, dest + i * PAGE_SIZE, r.phys + i * PAGE_SIZE, r.flags); }
                }
            }
            r.start = dest;
            r.end = new_end;
            self.put_back_moved(idx, addr, r, had);
            return dest as isize;
        }

        let access = r.prot & PROT_ACCESS != 0;
        // Every present page loses its old PTE whatever the protection says:
        // a mapping without access rights may still have had PTEs installed
        // (and the frames are freed once the new range goes away).
        let mut had_pte = false;
        if r.lazy_count > WALK_BUDGET {
            // Most went before this hold (`drop_entries`): by the tables there are, not by the pages.
            unsafe { crate::paging::unmap_pages(pt, addr, old_pages); }
            had_pte = true;
        } else {
            for (i, _) in r.lazy_pages.present() {
                unsafe { unmap_page(pt, addr + i * PAGE_SIZE); }
                had_pte = true;
            }
        }
        let mut tables = crate::paging::TableList::default();
        if !dontunmap {
            unsafe { crate::paging::prune_user_page_tables(pt, addr, old_end, &mut tables); }
        }
        if had_pte || !tables.is_empty() {
            let mut t = tlb_flush_range_start(pt, addr, old_pages);
            // The pages show up at the new place below: no CPU should still write to them at the old one.
            if had_pte { wait_flushed(&mut t); }
            if !tables.is_empty() { free_after_flush(pt, &mut t, Held { tables, ..Held::default() }); }
        }

        r.start = dest;
        r.end = dest + old_len;
        if access {
            // The first ones; the caller brings the others in (`mprotect_pages`), or a touch does.
            for (i, phys) in r.lazy_pages.present().take(WALK_BUDGET) {
                // A frame still shared copy-on-write stays read-only; a
                // clean file page too. An entry without memory for its table
                // is put there by the first access (`plan_fault`).
                unsafe { map_page(pt, dest + i * PAGE_SIZE, phys, r.pte_flags(i, phys)); }
            }
        }
        r.end = new_end;
        r.extend_file_len();
        let (flags, prot) = (r.flags, r.prot);
        self.put_back_moved(idx, addr, r, had);
        if dontunmap && self.map_lazy(addr, old_len, flags, false) {
            self.set_prot(addr, prot);
        }
        dest as isize
    }

    /// End of a move: `r`, taken out of slot `idx` where it began at `from` with `had` resident pages, is at its new place.
    fn put_back_moved(&mut self, idx: usize, from: usize, r: VmaRegion, had: usize) {
        self.shape += 1;
        self.index.insert(r.start, r.end, idx as u32); // room for it was made before the move
        self.index.remove(from);
        self.rss = (self.rss + r.resident_pages()).saturating_sub(had);
        self.locked += self.lock_cost(&r);
        self.regions[idx] = Some(r);
    }

    /// Drop the resident pages of every VMA of this address space backed by
    /// file `file_cap` or tmpfs object `vmo` (whichever is non-zero) whose
    /// backing bytes start in `[from, to)`: the object lost them (truncate,
    /// hole punch). The next touch of such a page faults again, and past end
    /// of file that is SIGBUS, as on Linux (whose truncate unmaps private
    /// copy-on-write copies too; a hole punch, a range with an end, leaves
    /// those). Returns the number of pages dropped.
    pub fn zap_backing(&mut self, file_cap: usize, vmo: u64, from: u64, to: u64) -> usize {
        if (file_cap == 0 && vmo == 0) || from >= to { return 0; }
        self.zap_backing_if(from, to, |r| (file_cap != 0 && r.file_cap == file_cap) || (vmo != 0 && r.vmo == vmo), to != u64::MAX)
    }

    /// [`zap_backing`](Self::zap_backing) for shared anonymous object `id`; the bytes are those of the object.
    pub fn zap_shm(&mut self, id: u64, from: u64, to: u64) -> usize {
        self.zap_backing_if(from, to, |r| r.shm.as_ref().is_some_and(|m| m.id == id), false)
    }

    /// [`zap_backing`](Self::zap_backing) for every file mapping of page-cache key `key`, private copies included.
    pub fn zap_backing_key(&mut self, key: u64, from: u64, to: u64) -> usize {
        if key == 0 || from >= to { return 0; }
        self.zap_backing_if(from, to, |r| is_file_backed(r.file_cap) && r.vmo == 0 && file_key(r.file_cap) == key, false)
    }

    /// [`zap_backing`](Self::zap_backing) for every file mapping of page-cache key `key` (the file's
    /// cached pages `[from, to)` bytes were invalidated): the next touch refaults the fresh page.
    /// A private mapping keeps the page it already copied on write.
    pub fn zap_cached_key(&mut self, key: u64, from: u64, to: u64) -> usize {
        if key == 0 || from >= to { return 0; }
        self.zap_backing_if(from, to, |r| is_file_backed(r.file_cap) && r.vmo == 0 && file_key(r.file_cap) == key, true)
    }

    fn zap_backing_if(&mut self, from: u64, to: u64, sel: impl Fn(&VmaRegion) -> bool, keep_cow: bool) -> usize {
        self.zap_backing_by(from, to, |r| sel(r).then_some(if keep_cow { u64::MAX } else { 0 }))
    }

    /// Drop the pages with file bytes in `[from, to)` of every lazy mapping for which `sel` gives a value; private pages the
    /// mapper has written go only from that file offset on.
    /// Works through each VMA in batches, so what it needs does not grow with the mapping; without memory for a batch's
    /// list it uses one on the stack and waits for each flush itself. A truncate must not fail, whatever memory there is.
    fn zap_backing_by(&mut self, from: u64, to: u64, sel: impl Fn(&VmaRegion) -> Option<u64>) -> usize {
        const BATCH: usize = 4096;
        let pt = self.page_table_root;
        let mut peak_noted = false;
        let mut total = 0usize;
        let mut small = [0usize; 64];
        for i in 0..self.regions.len() {
            let Some(cow_from) = self.regions[i].as_ref().filter(|r| r.lazy).and_then(&sel) else { continue };
            if !peak_noted { self.update_hiwater(); peak_noted = true; }
            let r = self.regions[i].as_mut().unwrap();
            let base = if r.shm.is_some() { (r.shm_pgoff * PAGE_SIZE) as u64 } else { r.file_off };
            // An ELF segment's pages past its file extent are BSS, not file.
            let extent = if r.vmo != 0 || r.shm.is_some() { u64::MAX } else { r.file_len };
            // A hypervisor lets go of these pages as well, or its guest would go on with the bytes the file lost. Also when
            // none is resident: a write fault may have dropped a stale one already.
            let size = (r.end - r.start) as u64;
            let (first, last) = (from.saturating_sub(base).min(size) as usize & !(PAGE_SIZE - 1), to.saturating_sub(base).min(size) as usize);
            notify_range_invalidate(pt, r.start + first, last.next_multiple_of(PAGE_SIZE).saturating_sub(first));
            if r.lazy_count == 0 { continue; }
            let mut next = (from.saturating_sub(base) / PAGE_SIZE as u64) as usize;
            let mut more = true;
            while more {
                let mut big: Vec<usize> = Vec::new();
                let cap = r.lazy_count.min(BATCH);
                let heap = big.try_reserve_exact(cap).is_ok();
                let cap = if heap { cap } else { small.len() };
                let (mut n, mut lo, mut hi) = (0usize, 0usize, 0usize);
                loop {
                    if n == cap { break; }
                    let idx = match r.lazy_pages.get(next) {
                        Some(&0) if next % 512 != 0 => { next += 1; continue; }
                        // A block boundary: jump over blocks nothing was faulted in.
                        Some(&0) => match r.lazy_pages.present_from(next).next() { Some((i, _)) => i, None => { more = false; break } },
                        Some(_) => next,
                        None => { more = false; break; }
                    };
                    let off = base + (idx * PAGE_SIZE) as u64;
                    if off >= to || (idx * PAGE_SIZE) as u64 >= extent { more = false; break; }
                    next = idx + 1;
                    if off < from { continue; }
                    if off < cow_from && r.map_flags & MAP_SHARED == 0 && r.is_written(idx) { continue; }
                    let phys = core::mem::replace(&mut r.lazy_pages[idx], 0);
                    unsafe { unmap_page(pt, r.start + idx * PAGE_SIZE); }
                    r.set_written(idx, false);
                    r.lazy_count = r.lazy_count.saturating_sub(1);
                    if heap { big.push(phys); } else { small[n] = phys; }
                    if n == 0 { lo = idx; }
                    hi = idx;
                    n += 1;
                }
                if n == 0 { break; }
                total += n;
                let (va, pages) = (r.start + lo * PAGE_SIZE, hi - lo + 1);
                if heap {
                    let mut ticket = tlb_flush_range_start(pt, va, pages);
                    free_after_flush(pt, &mut ticket, Held { frames: big, ..Held::default() });
                } else {
                    if (Span { root: pt, va, pages }).flush_now() { for &phys in &small[..n] { crate::pageref::unref_or_free(phys, 0); } }
                    else { lost(n); }
                }
            }
        }
        self.rss = self.rss.saturating_sub(total);
        total
    }

    /// Every page of every cached file or tmpfs object that this space can fault in again is dropped: all pages
    /// of shared mappings (the object holds the data), clean pages of private ones. For the child of a fork that
    /// a truncate or invalidation walk missed (`sched::aswalk`). A private page already copied on write goes only when
    /// it lies past the end its file has now, as the truncate's own walk does. A truncate changes the size in the page
    /// cache before it walks, so the size read here is the one the missed walk was for, or a newer one. Not known here,
    /// and so left alone: the size of a tmpfs object (`vmo`), and that a file shrank and grew again since.
    pub fn zap_all_refaultable(&mut self) -> usize {
        self.zap_backing_by(0, u64::MAX, |r| {
            if r.vmo != 0 || r.shm.is_some() { return Some(u64::MAX); }
            if !is_file_backed(r.file_cap) { return None; }
            let key = file_key(r.file_cap);
            if key == 0 { return None; }
            if r.map_flags & MAP_SHARED != 0 { return Some(u64::MAX); }
            Some(crate::pagecache::file_size(key).map_or(u64::MAX, |size| size.div_ceil(PAGE_SIZE as u64).saturating_mul(PAGE_SIZE as u64)))
        })
    }

    /// Write-back of the page-cache pages `pgoffs` (sorted) of file `key` is
    /// about to copy them: make every PTE of this address space that maps
    /// one of them writable read-only again and forget that it was written,
    /// so the next store takes the first-write fault, which marks the page
    /// dirty again (`pagecache::mark_dirty`). Linux's `page_mkclean`.
    /// Returns the number of PTEs write-protected.
    pub fn wrprotect_cached(&mut self, key: u64, pgoffs: &[u64]) -> usize {
        if key == 0 || pgoffs.is_empty() { return 0; }
        self.wrprotect_if(Some((key, pgoffs)))
    }

    /// [`wrprotect_cached`](Self::wrprotect_cached) for every page of every file with write-back: for the child of a fork that a
    /// write-back walk missed (`sched::aswalk`).
    pub fn wrprotect_all_cached(&mut self) -> usize { self.wrprotect_if(None) }

    fn wrprotect_if(&mut self, only: Option<(u64, &[u64])>) -> usize {
        let pt = self.page_table_root;
        // Fixed list, no allocation: write-back runs when memory is short, and the address space is locked here.
        let mut flush = [(0usize, 0usize); 16];
        let mut nf = 0usize;
        let mut n = 0usize;
        for i in 0..self.regions.len() {
            let r = match self.regions[i].as_mut() { Some(r) => r, None => continue };
            if !r.lazy || r.map_flags & MAP_SHARED == 0 || !is_file_backed(r.file_cap)
                || r.written.iter().all(|&w| w == 0)
            { continue; }
            match only {
                Some((key, _)) => if file_key(r.file_cap) != key { continue; },
                // Never written back: its pages are the data, and stay writable.
                None => if file_wfault_around(r.file_cap) { continue; },
            }
            // A mapping that is read-only now (mprotect) is treated the same: mprotect back to writable installs a writable PTE
            // for a written page, and the PTEs of a range that is being changed may still be the old, writable ones.
            let access = r.prot & PROT_ACCESS != 0;
            let (mut first, mut last) = (usize::MAX, 0usize);
            // Neighbouring pages the range-invalidate hook is told about in one call: at most HOOK_SMALL, for which it needs
            // no memory.
            let mut run = (0usize, 0usize);
            for idx in 0..r.file_pages().min(r.lazy_pages.len()) {
                if !r.is_written(idx) { continue; }
                let phys = r.lazy_pages[idx];
                if phys == 0 { continue; }
                if let Some((_, pgoffs)) = only {
                    match r.cache_pgoff(idx) { Some(pg) if pgoffs.binary_search(&pg).is_ok() => {} _ => continue }
                }
                r.set_written(idx, false);
                let va = r.start + idx * PAGE_SIZE;
                if access {
                    let fl = r.install_flags(idx, r.flags) & !PageFlags::WRITABLE;
                    unsafe { map_page(pt, va, phys, fl); }
                } else {
                    unsafe { unmap_page(pt, va); }
                }
                if va != run.1 || va - run.0 >= HOOK_SMALL * PAGE_SIZE {
                    notify_range_invalidate(pt, run.0, run.1 - run.0);
                    run.0 = va;
                }
                run.1 = va + PAGE_SIZE;
                first = first.min(va);
                last = last.max(va);
                n += 1;
            }
            notify_range_invalidate(pt, run.0, run.1 - run.0);
            if first != usize::MAX {
                if nf == flush.len() { for &(va, k) in &flush { tlb_flush_range(pt, va, k); } nf = 0; }
                flush[nf] = (first, (last - first) / PAGE_SIZE + 1);
                nf += 1;
            }
        }
        for &(va, k) in &flush[..nf] { tlb_flush_range(pt, va, k); }
        n
    }

    /// Refaudit: call `f(frame)` once per lazily mapped user page (one reference each).
    /// `owned` = the frame belongs to a shared file/VMO/shm object that holds its own reference; anonymous,
    /// private file (may be a plain copy) and CoW-broken pages are not audited for it.
    pub fn audit_frames(&self, f: &mut dyn FnMut(usize, bool)) {
        for r in self.regions.iter().flatten() {
            if !r.lazy { continue; }
            let shared_obj = r.map_flags & MAP_SHARED != 0 && (r.vmo != 0 || r.shm.is_some() || is_file_backed(r.file_cap));
            for (_, phys) in r.lazy_pages.present() {
                let owned = shared_obj; // private file pages may be plain copies (no cache reference): not auditable
                f(phys, owned);
            }
        }
    }

    /// The highest end of the regions that overlap `[virt, virt + len)`, or
    /// None when the range is free (as far as VMAs go: what every `map*`
    /// rejects with `vma-overlap`). mmap's placement uses it to step past
    /// whatever already occupies a candidate range.
    pub fn overlap_end(&self, virt: usize, len: usize) -> Option<usize> {
        let end = virt.saturating_add(len);
        self.index.below(end).map(|e| e.end).filter(|&e| e > virt)
    }

    /// Look up the VmaRegion that contains `virt`, if any.
    ///
    /// The slot last found is tried first (`find_hint`). Futex keying
    /// (`futex_backing`), page faults and `virt_to_phys` hit the same VMA
    /// over and over. The hint is validated against the live slot, so it cannot
    /// return a region that does not contain `virt`.
    pub fn find(&self, virt: usize) -> Option<&VmaRegion> {
        self.slot_of(virt).and_then(|i| self.regions[i].as_ref())
    }

    /// Translate a user virtual address to the physical address of its backing byte.
    ///
    /// For eager VMAs the backing memory is contiguous: `phys = vma.phys + (virt - vma.start)`.
    /// For lazy VMAs each faulted-in page is stored separately in `lazy_pages[]`.
    ///
    /// Returns `None` if:
    /// - no VMA covers `virt`, or
    /// - the containing VMA is lazy and the page hasn't been faulted in yet.
    pub fn virt_to_phys(&self, virt: usize) -> Option<usize> {
        let vma = self.find(virt)?;
        if vma.lazy {
            let offset     = virt - vma.start;
            let page_index = offset / PAGE_SIZE;
            let page_off   = offset % PAGE_SIZE;
            let phys_page  = vma.lazy_pages.get(page_index).copied().unwrap_or(0);
            if phys_page == 0 { return None; } // not yet faulted in
            Some(phys_page + page_off)
        } else {
            Some(vma.phys + (virt - vma.start))
        }
    }

    /// The identity of the memory a shared (non-`FUTEX_PRIVATE`) futex at
    /// `virt` names, as Linux's `get_futex_key` computes it:
    ///
    /// * not `MAP_SHARED`: [`FutexBacking::Private`] — the futex belongs to
    ///   this address space (the caller keys it by (mm, address));
    /// * shared anonymous memory: (object, byte offset in the object), the
    ///   same through every mapping of it, across fork and VMA splits;
    /// * a shared file mapping through the page cache: (file key, byte
    ///   offset in the file), the same in every process that maps the file,
    ///   at whatever address;
    /// * a shared tmpfs/memfd mapping: (the object's identity, byte offset in it);
    /// * anything else shared (device memory, a file whose pages are not
    ///   cached): the physical address of the byte, which those mappings share
    ///   by construction and pin while mapped.
    ///
    /// A waiter holds no reference on what its key names. So the identities of
    /// anonymous and tmpfs objects are serial numbers that are never used twice:
    /// a waiter whose mapping has gone can't meet the users of a later object.
    ///
    /// `NotPresent`: the page of a physical-keyed mapping is not faulted in;
    /// the caller touches it (no lock held) and asks again.
    pub fn futex_backing(&self, virt: usize) -> FutexBacking {
        let Some(vma) = self.find(virt) else { return FutexBacking::Unmapped };
        if vma.map_flags & MAP_SHARED == 0 { return FutexBacking::Private; }
        let off = virt - vma.start;
        if let Some(obj) = vma.shm.as_ref() {
            let pos = vma.shm_pgoff * PAGE_SIZE + off;
            return FutexBacking::Shared(1, obj.id, pos as u64);
        }
        if vma.vmo != 0 { return FutexBacking::Shared(5, vma.vmo, vma.file_off + off as u64); }
        if is_file_backed(vma.file_cap) {
            let key = file_key(vma.file_cap);
            if key != 0 { return FutexBacking::Shared(2, key, vma.file_off + off as u64); }
        }
        match self.virt_to_phys(virt) {
            Some(p) => FutexBacking::Shared(3, p as u64, 0),
            None    => FutexBacking::NotPresent,
        }
    }

    /// The page of `va` lies in a device's window (a VMA of `map_device` that is not plain memory): the direct map has no
    /// such page, so no copy may go through it.
    fn is_device_window(&self, va: usize) -> bool {
        self.find(va).map_or(false, |r| r.file_cap == usize::MAX)
            && self.virt_to_phys(va).map_or(false, |p| !crate::buddy::is_ram(p, 1))
    }

    /// Read data from user virtual memory into a kernel buffer. False: a page of the range is not mapped, not present,
    /// not accessible (PROT_NONE) or a device's window.
    pub fn read_user_buf(&self, user_va: usize, dest: &mut [u8]) -> bool {
        let mut offset = 0;
        while offset < dest.len() {
            let va = user_va + offset;
            if self.find(va).map_or(true, |r| r.prot & PROT_ACCESS == 0) || self.is_device_window(va) { return false; }
            let phys = match self.virt_to_phys(va) {
                Some(p) => p,
                None => return false,
            };
            
            // Calculate how many bytes we can read from this page
            let page_off = va % PAGE_SIZE;
            let avail = PAGE_SIZE - page_off;
            let chunk = usize::min(avail, dest.len() - offset);
            
            unsafe {
                let src_ptr = crate::phys_to_virt(phys) as *const u8;
                core::ptr::copy_nonoverlapping(src_ptr, dest.as_mut_ptr().add(offset), chunk);
            }
            offset += chunk;
        }
        true
    }

    /// Write data from a kernel buffer into user virtual memory.
    ///
    /// The store goes through the HHDM, not the user mapping, so it ignores
    /// the PTE's write protection: a page still shared copy-on-write with a
    /// fork sibling is unshared first, or the sibling would see the write.
    /// False, as the user's own store would fault: a page of the range is not
    /// mapped or may not be written.
    pub fn write_user_buf(&mut self, user_va: usize, src: &[u8]) -> bool { self.write_buf(user_va, src, false) }

    /// [`write_user_buf`](Self::write_user_buf) that also fills memory the user may not write: for setting up an address
    /// space nobody runs in yet (the sigreturn trampoline).
    pub fn write_setup_buf(&mut self, user_va: usize, src: &[u8]) -> bool { self.write_buf(user_va, src, true) }

    fn write_buf(&mut self, user_va: usize, src: &[u8], setup: bool) -> bool {
        let Some(end) = user_va.checked_add(src.len()) else { return false };
        // A range over more than one page: all of them first, so that a word across the end of the writable memory
        // is not stored by half.
        if !setup && user_va / PAGE_SIZE != end.saturating_sub(1) / PAGE_SIZE {
            let mut va = user_va;
            while va < end {
                if !self.find(va).map_or(false, |r| r.flags.contains(PageFlags::WRITABLE)) { return false; }
                va = (va & !(PAGE_SIZE - 1)) + PAGE_SIZE;
            }
        }
        let mut offset = 0;
        // Code written by the kernel (the signal return stub, a debugger's store): seen by instruction fetch too.
        let mut exec = false;
        while offset < src.len() {
            let va = user_va + offset;
            if !setup && !self.find(va).map_or(false, |r| r.flags.contains(PageFlags::WRITABLE)) { return false; }
            // A never-touched anonymous page (demand-zero .bss, heap, stack)
            // is a valid destination: populate it as the user's own store
            // would. Safe under this lock (`prefault_range` does the same).
            // An absent file-backed page needs file I/O with the address
            // space unlocked and is left to the caller's prefault — or to a
            // fault-tolerant copy (`uaccess::copy_to_user`) instead of this.
            if self.virt_to_phys(va).is_none() && !self.is_absent_file_page(va) {
                self.handle_user_page_fault(va, true);
            }
            if !self.unshare_cow_page(va, false) { return false; }
            // Never store into a page-cache frame through a mapping that may
            // not write it: the frame is every other mapper's file data too.
            if setup && self.is_shared_readonly_file_page(va) { return false; }
            // A store through the HHDM bypasses the read-only PTE of a clean
            // file page: account it as written, as the user's store would.
            // If it cannot become writable (ENOSPC, a sleeping page_mkwrite the
            // caller did not prefault) nothing is stored: a page changed but
            // not dirty would lose the data without a word.
            if self.is_clean_writable_file_page(va) && !self.handle_user_page_fault(va, true) { return false; }
            if self.is_device_window(va) { return false; }
            let phys = match self.virt_to_phys(va) {
                Some(p) => p,
                None => return false,
            };

            let page_off = va % PAGE_SIZE;
            let avail = PAGE_SIZE - page_off;
            let chunk = usize::min(avail, src.len() - offset);

            unsafe {
                let dest_ptr = crate::phys_to_virt(phys) as *mut u8;
                core::ptr::copy_nonoverlapping(src.as_ptr().add(offset), dest_ptr, chunk);
            }
            if self.find(va).is_some_and(|r| r.flags.contains(PageFlags::EXECUTE)) {
                crate::pagecache::clean_for_exec(phys, 0, chunk);
                exec = true;
            }
            offset += chunk;
        }
        if exec { crate::pagecache::invalidate_icache(); }
        true
    }

    /// A debugger's read inside one page of a mapping without any access right (Linux `FOLL_FORCE`). None: `va` is not in such
    /// a mapping. Nothing is mapped or brought in for it: a page that nobody touched reads as what a touch would find. Guard
    /// pages (`MADV_GUARD_INSTALL`) and devices are refused.
    pub fn load_no_access(&self, va: usize, dst: &mut [u8]) -> Option<HiddenLoad> {
        let r = self.find(va).filter(|r| r.prot & PROT_ACCESS == 0)?;
        let (idx, at) = ((va - r.start) / PAGE_SIZE, va % PAGE_SIZE);
        if r.file_cap == usize::MAX || r.map_flags & MAP_GUARD != 0 || dst.len() > PAGE_SIZE - at { return Some(HiddenLoad::Refused); }
        // SAFETY: a frame that the mapping or a reference taken here holds, and `dst` fits behind `at`.
        let mut copy = |page: usize| unsafe {
            core::ptr::copy_nonoverlapping((crate::phys_to_virt(page) as *const u8).add(at), dst.as_mut_ptr(), dst.len())
        };
        if let Some(p) = self.virt_to_phys(va).map(|p| p - at) {
            if !crate::buddy::is_ram(p, PAGE_SIZE) { return Some(HiddenLoad::Refused); }
            copy(p);
            return Some(HiddenLoad::Done);
        }
        let off = (idx * PAGE_SIZE) as u64;
        if is_file_backed(r.file_cap) {
            if let Some(p) = r.cache_pgoff(idx).and_then(|pg| crate::pagecache::lookup(file_key(r.file_cap), pg, false)) {
                copy(p);
                crate::pageref::unref_or_free(p, 0);
                return Some(HiddenLoad::Done);
            }
            let len = r.file_len.saturating_sub(off).min(PAGE_SIZE as u64) as usize;
            return Some(HiddenLoad::File { cap: r.file_cap, pos: r.file_off + off, len, eof: r.map_flags & MAP_EOF_SIGBUS != 0 });
        }
        if r.vmo != 0 { return Some(HiddenLoad::Vmo { vmo: r.vmo, off: r.file_off + off }); }
        if let Some(obj) = r.shm.as_ref() {
            let pg = r.shm_pgoff + idx;
            let Some(p) = obj.covers(pg).then(|| obj.get_or_alloc(pg)).flatten() else { return Some(HiddenLoad::Refused) };
            copy(p);
            crate::pageref::unref_or_free(p, 0);
            return Some(HiddenLoad::Done);
        }
        dst.fill(0);
        Some(HiddenLoad::Done)
    }

    /// A debugger's store into one page: also where the user may read but not write, if the mapping is private. The page then
    /// becomes the process's own copy and keeps its protection (Linux `FOLL_FORCE`). A shared mapping is written only where
    /// the user may write it, a device never. A read-only shared mapping of a file opened for reading is kept as a private one;
    /// [`MAP_NOMAYWRITE`] tells. `page`: what the last call asked for with [`DebugStore::Fetch`], a whole page.
    pub fn debug_store(&mut self, va: usize, src: &[u8], page: Option<(&HiddenFrom, &[u8])>) -> DebugStore {
        let root = self.page_table_root;
        let page_va = va & !(PAGE_SIZE - 1);
        if src.len() > PAGE_SIZE - (va - page_va) { return DebugStore::Refused; }
        let present = self.virt_to_phys(va).is_some();
        let mkwrite = self.wants_mkwrite(page_va);
        let Some(r) = self.regions.iter_mut().flatten().find(|r| va >= r.start && va < r.end) else { return DebugStore::Refused };
        if r.file_cap == usize::MAX || r.map_flags & MAP_GUARD != 0 { return DebugStore::Refused; }
        let no_access = r.prot & PROT_ACCESS == 0;
        if !no_access && r.flags.contains(PageFlags::WRITABLE) {
            if !present || mkwrite { return DebugStore::Fault(self.plan_user_page_fault(va, true)); }
            return if self.write_user_buf(va, src) { DebugStore::Done } else { DebugStore::Refused };
        }
        let private = r.map_flags & (MAP_SHARED | MAP_NOMAYWRITE) == 0 && r.shm.is_none() && (r.vmo == 0 || r.tracks_cow_vmo());
        if !private || r.prot & PROT_WRITE != 0 || !r.try_make_lazy() { return DebugStore::Refused; }
        let idx = (page_va - r.start) / PAGE_SIZE;
        let phys = r.lazy_pages.get(idx).copied().unwrap_or(0);
        if phys == 0 {
            if !no_access { return DebugStore::Fault(self.plan_user_page_fault(va, false)); }
            return self.store_hidden(va, src, page);
        }
        if !crate::buddy::is_ram(phys, PAGE_SIZE) || r.promote(root, idx, phys) != Fault::Handled { return DebugStore::Refused; }
        let exec = r.flags.contains(PageFlags::EXECUTE);
        let phys = r.lazy_pages[idx] + (va - page_va);
        // SAFETY: the frame is this mapping's alone and `src` ends inside it.
        unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), crate::phys_to_virt(phys) as *mut u8, src.len()); }
        if exec {
            crate::pagecache::clean_for_exec(phys, 0, src.len());
            crate::pagecache::invalidate_icache();
        }
        DebugStore::Done
    }

    /// [`debug_store`](Self::debug_store) to a page that is not in memory, of a private mapping without access rights: it gets
    /// a page of its own, without a page-table entry, as `mprotect` leaves the resident ones.
    fn store_hidden(&mut self, va: usize, src: &[u8], page: Option<(&HiddenFrom, &[u8])>) -> DebugStore {
        let (page_va, at) = (va & !(PAGE_SIZE - 1), va % PAGE_SIZE);
        let seq = backing_seq();
        let Some(phys) = buddy_alloc_user(0) else { return DebugStore::Refused };
        // SAFETY: the new frame is nobody else's yet.
        let new = unsafe { core::slice::from_raw_parts_mut(crate::phys_to_virt(phys) as *mut u8, PAGE_SIZE) };
        let out = match self.load_no_access(page_va, new) {
            Some(HiddenLoad::Done) => None,
            Some(load @ (HiddenLoad::File { .. } | HiddenLoad::Vmo { .. })) => {
                let from = HiddenFrom { load, seq };
                match page {
                    Some((f, bytes)) if *f == from && bytes.len() == PAGE_SIZE => { new.copy_from_slice(bytes); None }
                    _ => Some(DebugStore::Fetch(from)),
                }
            }
            _ => Some(DebugStore::Refused),
        };
        if let Some(o) = out { buddy_free(phys, 0); return o; }
        new[at..at + src.len()].copy_from_slice(src);
        let put = self.faulting(va, |a, slot| {
            let Some(r) = a.regions[slot].as_mut() else { return false };
            let idx = (page_va - r.start) / PAGE_SIZE;
            if !r.lazy_pages.try_prepare(idx, idx + 1) || !r.reserve_written(idx) { return false; }
            r.lazy_pages[idx] = phys;
            r.lazy_count += 1;
            r.set_written(idx, true);
            true
        });
        if put == Some(true) { return DebugStore::Done; }
        buddy_free(phys, 0);
        DebugStore::Refused
    }

    /// Tag the VMAs overlapping `[addr, addr+len)` as mapping a file from a
    /// noexec mount ([`MAP_NOEXEC_MOUNT`]); mprotect then refuses PROT_EXEC.
    pub fn mark_noexec_mount(&mut self, addr: usize, len: usize) -> bool {
        let addr = addr & !(PAGE_SIZE - 1);
        let end = addr.saturating_add((len + PAGE_SIZE - 1) & !(PAGE_SIZE - 1));
        if !self.reserve_vma_slots(addr, end) { return false; }
        self.split_at(addr);
        self.split_at(end);
        let mut at = addr;
        while let Some(e) = self.next_in(&mut at, end) {
            if e.start < addr || e.end > end { continue; }
            if let Some(r) = self.regions[e.slot as usize].as_mut() { r.map_flags |= MAP_NOEXEC_MOUNT; }
        }
        true
    }

    /// Tag the VMAs overlapping `[addr, addr+len)` [`MAP_NOMAYWRITE`].
    pub fn mark_nomaywrite(&mut self, addr: usize, len: usize) -> bool {
        let addr = addr & !(PAGE_SIZE - 1);
        let end = addr.saturating_add((len + PAGE_SIZE - 1) & !(PAGE_SIZE - 1));
        if !self.reserve_vma_slots(addr, end) { return false; }
        self.split_at(addr);
        self.split_at(end);
        let mut at = addr;
        while let Some(e) = self.next_in(&mut at, end) {
            if e.start < addr || e.end > end { continue; }
            if let Some(r) = self.regions[e.slot as usize].as_mut() { r.map_flags |= MAP_NOMAYWRITE; }
        }
        true
    }

    /// Number of shared mappings of the files `caps` (sorted) that are or can become writable (Linux: a `VM_MAYWRITE`
    /// mapping holds the file open for writing).
    pub fn shared_may_write(&self, caps: &[usize]) -> usize {
        self.regions.iter().flatten().filter(|r| r.start < r.end && r.map_flags & 1 != 0 && r.map_flags & MAP_NOMAYWRITE == 0
            && is_file_backed(r.file_cap) && caps.binary_search(&r.file_cap).is_ok()).count()
    }
    /// Is there a shared mapping of the object (page-cache key `key` or shared-memory object `vmo`, 0: none) that is
    /// writable or that mprotect may make writable?
    pub fn maps_maywrite(&self, key: u64, vmo: u64) -> bool {
        self.regions.iter().flatten().any(|r| r.map_flags & MAP_SHARED != 0 && r.map_flags & MAP_NOMAYWRITE == 0
            && ((vmo != 0 && r.vmo == vmo) || (key != 0 && r.vmo == 0 && is_file_backed(r.file_cap) && file_key(r.file_cap) == key)))
    }

    /// Is there a shared mapping of a file whose page-cache key is in `[lo, hi]` that is writable or that mprotect may make
    /// writable?
    pub fn maps_maywrite_in(&self, lo: u64, hi: u64) -> bool {
        self.regions.iter().flatten().any(|r| r.map_flags & MAP_SHARED != 0 && r.map_flags & MAP_NOMAYWRITE == 0
            && r.vmo == 0 && is_file_backed(r.file_cap) && (lo..=hi).contains(&file_key(r.file_cap)))
    }

    /// The same for a shared-memory object that `f` accepts.
    pub fn maps_maywrite_vmo(&self, f: &dyn Fn(u64) -> bool) -> bool {
        self.regions.iter().flatten().any(|r| r.map_flags & MAP_SHARED != 0 && r.map_flags & MAP_NOMAYWRITE == 0 && r.vmo != 0 && f(r.vmo))
    }

    /// Does any VMA overlapping `[addr, addr+len)` carry [`MAP_NOMAYWRITE`]?
    pub fn range_nomaywrite(&self, addr: usize, len: usize) -> bool {
        let addr = addr & !(PAGE_SIZE - 1);
        let end = addr.saturating_add((len + PAGE_SIZE - 1) & !(PAGE_SIZE - 1));
        self.overlapping(addr, end).any(|r| r.map_flags & MAP_NOMAYWRITE != 0)
    }

    /// Does any VMA overlapping `[addr, addr+len)` carry [`MAP_NOEXEC_MOUNT`]?
    pub fn range_noexec_mount(&self, addr: usize, len: usize) -> bool {
        let addr = addr & !(PAGE_SIZE - 1);
        let end = addr.saturating_add((len + PAGE_SIZE - 1) & !(PAGE_SIZE - 1));
        self.overlapping(addr, end).any(|r| r.map_flags & MAP_NOEXEC_MOUNT != 0)
    }

    /// The VMAs inside `[addr, end)` that are not executable yet are about to become so: make the bytes of their
    /// resident pages visible to instruction fetch, before any executable PTE exists. The kernel wrote them through the
    /// data side (the copy of a tmpfs file, a page read from a file, a copied-on-write page), and only mappings that
    /// are executable from the start were synced then. Linux does it in `set_pte` for a page not known to be clean.
    /// Pages that fault in later are synced by the fault path. Pages of a file, which a write(2) can still change, are marked
    /// before they are cleaned, so that the write takes care of what comes after (`pagecache::mark_exec_mapped`). AArch64 only.
    fn sync_new_exec(&self, addr: usize, end: usize) {
        if !cfg!(target_arch = "aarch64") { return; }
        let mut any = false;
        for r in self.overlapping(addr, end) {
            if r.start < addr || r.end > end || r.flags.contains(PageFlags::EXECUTE) || r.file_cap == usize::MAX { continue; }
            vmo_mark_exec(r.vmo);
            if r.lazy {
                let key = if r.vmo == 0 { file_key(r.file_cap) } else { 0 };
                if key != 0 {
                    let (mut run, mut n) = ([(0u64, 0usize); 32], 0);
                    for (idx, phys) in r.lazy_pages.present() {
                        let Some(pg) = r.cache_pgoff(idx) else { continue };
                        run[n] = (pg, phys);
                        n += 1;
                        if n == run.len() { crate::pagecache::mark_exec_mapped(key, &run); n = 0; }
                    }
                    crate::pagecache::mark_exec_mapped(key, &run[..n]);
                }
                for (_, phys) in r.lazy_pages.present() {
                    crate::pagecache::clean_for_exec(phys, 0, PAGE_SIZE);
                    any = true;
                }
            } else if r.phys != 0 {
                crate::pagecache::clean_for_exec(r.phys, 0, r.end - r.start);
                any = true;
            }
        }
        if any { crate::pagecache::invalidate_icache(); }
    }

    /// Change protection flags on `[addr, addr+len)`.
    ///
    /// Translates POSIX `prot` flags to `PageFlags` and remaps every already-
    /// faulted page in the affected VMAs.  W^X is enforced: PROT_WRITE and
    /// PROT_EXEC together return `false`.
    ///
    /// Returns `true` on success, `false` if the range is invalid or W^X
    /// would be violated.
    ///
    /// The whole range in one hold; `mprotect(2)` calls the two halves itself, with an interrupt window between holds.
    pub fn mprotect(&mut self, addr: usize, len: usize, prot: u32) -> bool {
        if !self.mprotect_begin(addr, len, prot) { return false; }
        let (mut at, end) = (addr & !(PAGE_SIZE - 1), (addr & !(PAGE_SIZE - 1)) + ((len + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)));
        let mut width = usize::MAX;
        while at < end { at = self.mprotect_pages(at, end, &mut width); }
        true
    }

    /// End of the mapped part of `[at, end)` that starts at `at`: `at` itself when nothing is there.
    pub fn mapped_until(&self, mut at: usize, end: usize) -> usize {
        for r in self.overlapping(at, end) { if r.start > at { break; } at = r.end; }
        at.min(end)
    }

    /// Pages of `[at, end)` that [`Self::mem_counters`] would count as data once they are writable and doesn't count now.
    pub fn not_data_pages(&self, at: usize, end: usize) -> usize {
        self.overlapping(at, end)
            .filter(|r| r.map_flags & MAP_SHARED == 0 && r.without_guard().0 & PROT_WRITE == 0 && r.file_cap != usize::MAX && !self.is_stack_vma(r))
            .map(|r| (r.end.min(end) - r.start.max(at)) / PAGE_SIZE).sum()
    }

    /// First half of [`Self::mprotect`]: the VMAs of the range get their new protection, which every fault and every check from
    /// now on goes by. The page-table entries of resident pages follow in [`Self::mprotect_pages`].
    pub fn mprotect_begin(&mut self, addr: usize, len: usize, prot: u32) -> bool {
        if prot & PROT_WRITE != 0 && prot & PROT_EXEC != 0 { return false; }

        let addr = addr & !(PAGE_SIZE - 1);
        let end  = match addr.checked_add((len + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)) {
            Some(e) => e,
            None    => return false,
        };

        // Split VMAs straddling either boundary so a sub-range mprotect changes
        // only the pages it names, never the flags recorded for the writable
        // remainder of the VMA.  This is what makes the dynamic loader's RELRO
        // pass (`mprotect(relro_start, len, PROT_READ)` over part of the RW LOAD
        // segment) correct: without the split the whole segment's recorded
        // flags would flip read-only and a later fault would re-install live
        // `.data` pages read-only.
        // Reserve first: a split that cannot get a slot fails with ENOMEM
        // before anything changes.
        if !self.reserve_vma_slots(addr, end) { return false; }
        self.split_at(addr);
        self.split_at(end);
        notify_range_invalidate(self.page_table_root, addr, end - addr);

        // Build the new PageFlags from the POSIX prot bits.
        let mut new_flags = PageFlags::PRESENT | PageFlags::USER;
        if prot & PROT_WRITE != 0 { new_flags |= PageFlags::WRITABLE; }
        if prot & PROT_EXEC  != 0 { new_flags |= PageFlags::EXECUTE; }

        if prot & PROT_EXEC != 0 { self.sync_new_exec(addr, end); }

        let mut changed = false;
        let mut at = addr;
        while let Some(e) = self.next_in(&mut at, end) {
            if e.start < addr || e.end > end { continue; }
            let Some(region) = self.regions[e.slot as usize].as_mut() else { continue };

            // Device mappings keep their cache attributes across mprotect.
            let new_flags = new_flags | (region.flags & (PageFlags::NOCACHE | PageFlags::WRITECOMBINE));
            changed = true;
            if region.map_flags & MAP_GUARD != 0 {
                region.map_flags = region.map_flags & !GUARD_PROT | (prot & PROT_ACCESS) << GUARD_PROT_SHIFT;
                continue;
            }
            region.prot  = prot;
            region.flags = new_flags;
        }
        if changed { self.shape += 1; }
        changed
    }

    /// Bring the page-table entries of `[at, end)` (page aligned) in line with the protection of their VMAs: second half of
    /// [`Self::mprotect`]. One bounded hold; returns the address to go on at, `end` when done. Going by what the VMA says at
    /// that moment, it may run at any time and any number of times, whatever happened between two holds.
    pub fn mprotect_pages(&mut self, at: usize, end: usize, width: &mut usize) -> usize {
        let Some((lo, hi)) = self.walk_window(at, end, width, |_| true) else { return end };
        let pt = self.page_table_root;
        let mut next = hi;
        let mut left = WALK_BUDGET;
        // End of the highest page changed.
        let mut top = lo;
        for region in self.overlapping(lo, hi) {
            if !region.has_pages() { continue; }
            let (first, last) = ((region.start.max(lo) - region.start) / PAGE_SIZE, (region.end.min(hi) - region.start) / PAGE_SIZE);
            let no_access = region.prot & PROT_ACCESS == 0;
            // Remap every already-backed page. PROT_NONE drops the PTEs
            // instead (the frames stay owned by the VMA, and a later mprotect
            // reinstalls them): PageFlags have no "present but inaccessible"
            // encoding.
            let mut one = |i: usize, phys: usize| {
                if left == 0 { return false; }
                left -= 1;
                let page_va = region.start + i * PAGE_SIZE;
                top = top.max(page_va + PAGE_SIZE);
                if no_access { unsafe { unmap_page(pt, page_va); } return true; }
                unsafe { map_page(pt, page_va, phys, region.pte_flags(i, phys)); }
                true
            };
            let stopped = if region.lazy {
                region.lazy_pages.present_from(first).take_while(|&(i, _)| i < last).find(|&(i, phys)| !one(i, phys)).map(|(i, _)| i)
            } else {
                (first..last).find(|&i| !one(i, region.phys + i * PAGE_SIZE))
            };
            if let Some(i) = stopped { next = next.min(region.start + i * PAGE_SIZE); }
        }
        tlb_flush_range(pt, lo, (top - lo) / PAGE_SIZE);
        next
    }

    /// Adjust the heap break (program break) for this address space.
    ///
    /// The heap is the range `[self.heap_start, break)` (`heap_start` set by the ELF loader in Phase 1;
    /// zero for kernel tasks), possibly split into several VMAs by `mprotect`/`MAP_FIXED`: growth expands
    /// the plain read-write VMA ending at the break or maps a new one, a shrink unmaps `[new, old)`.
    ///
    /// Follows Linux `brk(2)` semantics:
    ///   - `new_end == 0` → query: return the current break without modifying anything.
    ///   - Success        → return the new break.
    ///   - Failure (OOM, overlap) → return the **current** break unchanged.
    ///     (musl detects failure by comparing the return value to the requested value,
    ///     NOT by checking for a negative return.)
    /// Fault in (if needed) and pin the page containing `hva` for a
    /// hypervisor: returns its physical page address with one extra
    /// `pageref` reference, so the frame survives munmap/exit until
    /// [`unpin_user_page`] runs. `write` requires a private, writable frame
    /// (CoW is broken first). Call with this address space locked (it is the
    /// same work the fault path does). Returns None for an unmapped address,
    /// a PROT-incompatible VMA, a device mapping, no memory for the private
    /// copy, or an absent file page (the caller faults it in unlocked, via
    /// `sched::prefault_user_page`, and retries).
    pub fn pin_user_page(&mut self, hva: usize, write: bool) -> Option<usize> {
        self.pin_user_page_inner(hva, write, false)
    }

    /// The 2 MiB of private anonymous memory from `va` on as one block of physical memory, every page pinned as
    /// [`pin_user_page`](Self::pin_user_page) does for writing: for a hypervisor that maps them with one entry.
    ///
    /// Where nothing was touched yet, the block in `fresh` (order [`BLOCK_ORDER`], zeroed, charged) goes in and is taken out of
    /// the option. Whatever is still in it afterwards belongs to the caller. No page is ever moved.
    pub fn pin_user_block(&mut self, va: usize, fresh: &mut Option<usize>) -> UserBlock {
        const N: usize = 1 << BLOCK_ORDER;
        if va % (N * PAGE_SIZE) != 0 { return UserBlock::No; }
        self.faulting(va, |a, slot| {
            let root = a.page_table_root;
            let Some(r) = a.regions[slot].as_mut() else { return UserBlock::No };
            let own = r.lazy && !r.cow && r.file_cap == 0 && r.vmo == 0 && r.shm.is_none() && r.map_flags & (MAP_SHARED | MAP_FILE_COPY) == 0;
            if !own || r.prot & (PROT_READ | PROT_WRITE) != PROT_READ | PROT_WRITE || !r.flags.contains(PageFlags::WRITABLE)
                || r.end - va < N * PAGE_SIZE { return UserBlock::No; }
            let idx = (va - r.start) / PAGE_SIZE;
            let page = |r: &VmaRegion, k: usize| r.lazy_pages.get(idx + k).copied().unwrap_or(0);
            let base = if (0..N).all(|k| page(r, k) == 0) {
                let Some(blk) = *fresh else { return UserBlock::Untouched };
                if !r.lazy_pages.try_prepare(idx, idx + N) { return UserBlock::No; }
                if r.flags.contains(PageFlags::EXECUTE) { crate::pagecache::sync_icache(blk, 0, N * PAGE_SIZE); }
                let done = unsafe { crate::paging::map_block(root, va, blk, N, r.flags) };
                if done == 0 { return UserBlock::No; } // no memory for the page table
                // Threads of the process use the pages from here on.
                *fresh = None;
                for k in done..N { buddy_free(blk + k * PAGE_SIZE, 0); }
                r.lazy_pages.set_run(idx, blk, done);
                r.lazy_count += done;
                if done < N { return UserBlock::No; }
                blk
            } else {
                let base = page(r, 0);
                if base == 0 || base % (N * PAGE_SIZE) != 0 || (1..N).any(|k| page(r, k) != base + k * PAGE_SIZE) { return UserBlock::No; }
                base
            };
            // See `pin_user_page_inner`. Without `cow` no other address space has the pages.
            let _cow_guard = crate::cow::COW_LOCK.lock();
            for k in 0..N { crate::pageref::pin(base + k * PAGE_SIZE); }
            UserBlock::Pinned(base)
        }).unwrap_or(UserBlock::No)
    }

    /// [`pin_user_page`] for a device that only reads (`write == false`) from a frame the process
    /// may still share copy-on-write: also breaks the sharing of a private anonymous frame, so the
    /// pin never outlives the sharing (the CVE-2020-29374 class). Not for the hypervisor: breaking
    /// copy-on-write invalidates stage-2 mappings, which re-enters the memslot fault handler's locks.
    pub fn pin_user_page_dma(&mut self, hva: usize, write: bool) -> Option<usize> {
        self.pin_user_page_inner(hva, write, true)
    }

    fn pin_user_page_inner(&mut self, hva: usize, write: bool, break_cow: bool) -> Option<usize> {
        let hva = hva & !(PAGE_SIZE - 1);
        // A private anonymous frame still shared copy-on-write is un-shared before ANY pin, a
        // device read (write(2)) included: a pin on the shared frame outlives the sharing, and
        // whichever side then writes first would copy away or scribble over what the device
        // reads (the CVE-2020-29374 class). Needs a writable VMA to break the sharing.
        let write = {
            let r = self.find(hva)?;
            if r.file_cap == usize::MAX { return None; }
            if r.prot & PROT_READ == 0 && r.prot & PROT_WRITE == 0 { return None; }
            if write && r.prot & PROT_WRITE == 0 { return None; }
            let private_anon = r.file_cap == 0 && r.map_flags & MAP_SHARED == 0 && r.vmo == 0;
            write || (break_cow && private_anon && r.prot & PROT_WRITE != 0)
        };
        let missing = if write { self.prefault_range(hva, PAGE_SIZE) }
                      else { self.prefault_range_ro(hva, PAGE_SIZE) };
        if missing.is_some() { return None; }
        // A device or guest store through the pin would not be noticed on a page that could not be made writable.
        if write && self.is_clean_writable_file_page(hva) { return None; }
        // Under COW_LOCK: a concurrent fork's share decision (clone_as_step)
        // either sees this pin (and copies for the child) or ran first (and
        // the write prefault below re-checks the mapping).
        let _cow_guard = crate::cow::COW_LOCK.lock();
        // An eager (contiguous buddy block) VMA frees its frames whole at
        // munmap/exit, never looking at pins: convert it to per-page frames,
        // whose release goes through the reference counts.
        let cow = match self.slot_of(hva).and_then(|i| self.regions[i].as_mut()) {
            Some(r) => { if !r.try_make_lazy() { return None; } r.cow }
            None => return None,
        };
        let phys = self.virt_to_phys(hva)? & !(PAGE_SIZE - 1);
        // The prefault found no memory for the private copy.
        if write && cow && crate::pageref::sharers(phys) > 1 { return None; }
        crate::pageref::pin(phys);
        Some(phys)
    }

    /// KVM_CAP_ARM_MTE: Linux `VM_MTE_ALLOWED` for the VMA of `va` (anonymous, shared anonymous, tmpfs/memfd;
    /// not a file or device mapping). None: no VMA there.
    pub fn vma_mte_allowed(&self, va: usize) -> Option<bool> {
        self.find(va).map(|r| r.file_cap == 0 || r.vmo != 0)
    }

    /// True when a device may DMA *into* the frame behind `va` without anybody noticing: an
    /// anonymous, shared-anonymous or tmpfs/memfd mapping (never a file or device mapping, whose
    /// pages need dirty tracking). `pin_user_page` already refuses device mappings.
    pub fn vma_dma_ok(&self, va: usize) -> bool {
        self.find(va).map_or(false, |r| r.file_cap == 0 || r.vmo != 0)
    }

    /// End (exclusive) of the VMA containing `va`.
    pub fn vma_end(&self, va: usize) -> Option<usize> { self.find(va).map(|r| r.end) }

    /// `madvise(MADV_DONTFORK / MADV_DOFORK)` over `[addr, addr+len)`. Returns 0, or a
    /// negative errno: -ENOMEM if part of the range is unmapped (the mapped parts are still
    /// updated, as Linux) or the region table is full, -EINVAL if the range cuts a device
    /// mapping (never split) or wraps.
    pub fn set_dontfork(&mut self, addr: usize, len: usize, on: bool) -> isize { self.set_mark(addr, len, MAP_DONTFORK, on) }

    /// `madvise(MADV_WIPEONFORK/KEEPONFORK)`: for private anonymous memory only (`-EINVAL`), else as [`Self::set_dontfork`].
    pub fn set_wipeonfork(&mut self, addr: usize, len: usize, on: bool) -> isize {
        if on && !self.only_private_anon(addr, addr.saturating_add(len)) { return -22; }
        self.set_mark(addr, len, MAP_WIPEONFORK, on)
    }

    /// Is everything that is mapped in `[at, end)` private anonymous memory?
    pub fn only_private_anon(&self, at: usize, end: usize) -> bool { self.overlapping(at, end).all(|r| r.private_anon()) }

    /// The same for one of the markers above.
    pub fn set_mark(&mut self, addr: usize, len: usize, mark: u32, on: bool) -> isize {
        let addr = addr & !(PAGE_SIZE - 1);
        let end = match addr.checked_add((len + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)) {
            Some(e) => e, None => return -12 };
        if end == addr { return 0; }
        if !self.reserve_vma_slots(addr, end) { return -12; }
        self.split_at(addr);
        self.split_at(end);
        let mut covered = 0usize;
        let mut err = 0isize;
        let mut at = addr;
        while let Some(e) = self.next_in(&mut at, end) {
            let Some(r) = self.regions[e.slot as usize].as_mut() else { continue };
            if r.start >= addr && r.end <= end {
                covered += r.end - r.start;
                if on { r.map_flags |= mark } else { r.map_flags &= !mark }
            } else if r.file_cap == usize::MAX {
                err = -22;
            } else if err == 0 {
                err = -12; // region table full: could not split
            }
        }
        if err != 0 { return err; }
        if covered != end - addr { -12 } else { 0 }
    }

    /// The next run of resident pages in `[at, end)`, inside one VMA: (address, bytes), `max` bytes at most.
    pub fn next_resident(&self, at: usize, end: usize, max: usize) -> Option<(usize, usize)> {
        let r = self.find(at)?;
        let end = end.min(r.end);
        if !r.lazy { return Some((at, max.min(end - at))).filter(|x| x.1 != 0); }
        let mut run: Option<(usize, usize)> = None;
        for (pi, _) in r.lazy_pages.present_from((at - r.start) / PAGE_SIZE) {
            let va = r.start + pi * PAGE_SIZE;
            if va >= end { break; }
            match &mut run {
                None => run = Some((va, PAGE_SIZE)),
                Some((s, n)) if *s + *n == va && *n < max => *n += PAGE_SIZE,
                Some(_) => break,
            }
        }
        run
    }

    /// `madvise(MADV_GUARD_INSTALL/REMOVE)`, first half: the VMAs of `[addr, end)` (page aligned) lose all access rights, or get
    /// back those they had. After an install the caller drops the pages ([`Self::drop_pages`]) and after both it brings the
    /// page-table entries in line ([`Self::mprotect_pages`]). Holes are passed over. Unlike on Linux a guard is a VMA of its own.
    pub fn set_guard(&mut self, addr: usize, end: usize, on: bool) -> isize {
        if !self.only_private_anon(addr, end) || (on && self.any_locked(addr, end)) { return -22; }
        // Only a guard is cut for a removal: the rest stays as it is.
        let cut = |s: &Self, b: usize| on || s.find(b).is_some_and(|r| r.map_flags & MAP_GUARD != 0);
        for b in [addr, end] { if cut(self, b) && self.try_split_at(b).is_err() { return -12; } }
        notify_range_invalidate(self.page_table_root, addr, end - addr);
        let mut at = addr;
        while let Some(e) = self.next_in(&mut at, end) {
            let Some(r) = self.regions[e.slot as usize].as_mut() else { continue };
            if (r.map_flags & MAP_GUARD != 0) == on { continue; }
            if on {
                r.map_flags |= MAP_GUARD | (r.prot & PROT_ACCESS) << GUARD_PROT_SHIFT;
                r.prot = 0;
                r.flags = anon_flags(0);
            } else {
                (r.prot, r.map_flags) = r.without_guard();
                r.flags = anon_flags(r.prot);
            }
            self.shape += 1;
        }
        0
    }

    /// `madvise(MADV_POPULATE_READ/WRITE)`: the next page of `[at, end)` that is not there for this access, in one bounded hold.
    pub fn populate_step(&self, at: usize, end: usize, write: bool) -> Populate {
        let mut va = at;
        while va < end && va - at < WALK_BUDGET * PAGE_SIZE {
            let Some(r) = self.find(va) else { return Populate::Fail(-12) };
            if r.map_flags & MAP_GUARD != 0 { return Populate::Fail(-14); }
            if r.file_cap == usize::MAX || r.prot & (if write { PROT_WRITE } else { PROT_READ }) == 0 { return Populate::Fail(-22); }
            if !self.page_ready(va, write) { return Populate::Fault(va); }
            va += PAGE_SIZE;
        }
        Populate::Next(va)
    }

    /// Locked pages (`VmLck`).
    pub fn locked_pages(&self) -> usize { self.locked }

    /// The [`LOCK_BITS`] that new mappings get.
    pub fn lock_future(&self) -> u32 { self.lock_future }

    /// `limit`: how many pages the caller may lock, for a new mapping whose maker did not know that it needs its own.
    pub fn set_lock_future(&mut self, bits: u32, limit: usize) {
        if self.contents_released { return; } // its share of the count is given back
        match (self.lock_future != 0, bits != 0) {
            (false, true) => { LOCK_FUTURE_SPACES.fetch_add(1, Ordering::SeqCst); }
            (true, false) => { LOCK_FUTURE_SPACES.fetch_sub(1, Ordering::SeqCst); }
            _ => {}
        }
        self.lock_future = bits;
        self.future_limit = limit;
    }

    pub fn future_limit(&self) -> usize { self.future_limit }

    /// The mapping that ends at `top` is the main stack.
    pub fn set_main_stack(&mut self, top: usize) {
        self.stack_top = top;
        if let Some(r) = self.slot_of(top - 1).and_then(|i| self.regions[i].as_mut()) { r.map_flags |= MAP_MAIN_STACK; }
    }

    /// Does `r` count under mlockall as a stack does, by its use? Not if mlock was asked for all of it.
    fn counts_as_stack(&self, r: &VmaRegion) -> bool {
        r.map_flags & MAP_MAIN_STACK != 0 && self.is_stack_vma(r) && r.map_flags & (MAP_MLOCKED | MAP_LOCK_STACK) != MAP_MLOCKED
    }

    /// Where the locked part of the main stack `r` begins: at its lowest page in use, or at the size a stack starts with. What
    /// the program uses below that later is neither locked nor counted until the next mlockall.
    fn stack_bound(&self, r: &VmaRegion) -> usize {
        let used = if r.lazy { r.lazy_pages.present().next().map_or(r.end, |(i, _)| r.start + i * PAGE_SIZE) } else { r.start };
        used.min(self.stack_top.saturating_sub(STACK_LOCKED * PAGE_SIZE)).max(r.start)
    }

    /// How many pages mlockall(MCL_CURRENT) is measured by: all that is mapped, with the main stack at the size it counts for.
    pub fn lockable_pages(&self) -> usize {
        let stack = self.stack_top.checked_sub(1).and_then(|a| self.find(a)).filter(|r| self.counts_as_stack(r));
        (self.index.span() / PAGE_SIZE).saturating_sub(stack.map_or(0, |r| (self.stack_bound(r) - r.start) / PAGE_SIZE))
    }

    /// The pages of `[at, end)` that count as locked already, as far as one bounded hold goes, and where to go on.
    pub fn locked_in_step(&self, at: usize, end: usize) -> (usize, usize) {
        let (mut at, mut pages) = (at, 0);
        for _ in 0..WALK_BUDGET {
            let Some(e) = self.index.from(at).filter(|e| at < end && e.start < end) else { return (pages, end) };
            let stop = e.end.min(end);
            if let Some(r) = self.regions[e.slot as usize].as_ref() { pages += lock_cost(self.stack_from, r.start.max(at), stop, r.map_flags); }
            at = stop;
        }
        (pages, at)
    }

    /// Is a mapping in `[at, end)` locked? In one hold, for a caller that visits every mapping of the range in it anyway.
    fn any_locked(&self, at: usize, end: usize) -> bool {
        self.locked != 0 && self.overlapping(at, end).any(|r| r.map_flags & MAP_MLOCKED != 0)
    }

    /// What a walk over `[at, end)` must know before it changes anything, as far as one bounded hold goes, or up to the first
    /// locked mapping if `keep_locked`. What it says holds until the address space is let go: the change belongs into the same hold.
    pub fn look(&self, at: usize, end: usize, keep_locked: bool) -> RangeLook {
        let (mut to, mut hole) = (at, false);
        for _ in 0..WALK_BUDGET / 2 {
            if to >= end { break; }
            let Some(e) = self.index.from(to).filter(|e| e.start < end) else { return RangeLook { to: end, hole: true, locked: false } };
            hole |= e.start > to;
            if keep_locked && self.locked != 0 && self.regions[e.slot as usize].as_ref().is_some_and(|r| r.map_flags & MAP_MLOCKED != 0) {
                return RangeLook { to: e.start.max(to), hole, locked: true };
            }
            to = e.end.min(end);
        }
        RangeLook { to, hole, locked: false }
    }

    /// mlock, munlock and mlockall: give the mappings of `[at, end)` (page aligned) the lock markers `bits`, as far as one bounded
    /// hold goes. Returns where to go on, `end` when done. A hole is ENOMEM, unless `holes`; so is a VMA table without room for
    /// a split, and a mapping that would bring the locked pages over `limit`. What came before keeps its new state, as on Linux.
    /// A device's window is never locked.
    pub fn lock_step(&mut self, at: usize, end: usize, bits: u32, holes: bool, limit: usize) -> Result<usize, isize> {
        let mut at = at;
        for _ in 0..WALK_BUDGET / 2 {
            if at >= end { return Ok(end); }
            let Some(e) = self.index.from(at).filter(|e| e.start < end) else { return if holes { Ok(end) } else { Err(-12) } };
            if e.start > at {
                if !holes { return Err(-12); }
                at = e.start;
            }
            let stop = e.end.min(end);
            let slot = e.slot as usize;
            let Some(r) = self.regions[slot].as_ref() else { return Err(-12) };
            if holes && bits & MAP_MLOCKED != 0 && r.start == at && r.end == stop && self.counts_as_stack(r) {
                if !self.lock_stack(slot, bits | MAP_LOCK_STACK, limit) { return Err(-12); }
            } else if r.file_cap != usize::MAX && r.map_flags & LOCK_BITS != bits {
                let (had, now) = (lock_cost(self.stack_from, at, stop, r.map_flags), lock_cost(0, at, stop, bits));
                if now > had && self.locked + (now - had) > limit { return Err(-12); }
                if self.try_split_at(at).is_err() || self.try_split_at(stop).is_err() { return Err(-12); }
                let Some(slot) = self.slot_of(at) else { return Err(-12) };
                self.set_lock_bits(slot, bits);
            }
            at = stop;
        }
        Ok(at)
    }

    /// Lock the main stack in `slot`, or lock it again: `stack_from` follows its use. False if that is over `limit`.
    fn lock_stack(&mut self, slot: usize, bits: u32, limit: usize) -> bool {
        let Some(r) = self.regions[slot].as_ref() else { return true };
        let (old, from) = (self.stack_from, self.stack_bound(r));
        // Parts that were cut off the stack since it was locked are counted from the same address.
        let parts = |bound: usize| -> usize {
            self.overlapping(old.min(from), self.stack_top).filter(|p| p.start != r.start && p.map_flags & MAP_LOCK_STACK != 0)
                .map(|p| lock_cost(bound, p.start, p.end, p.map_flags)).sum()
        };
        let had = parts(old) + self.lock_cost(r);
        let now = parts(from) + lock_cost(from, r.start, r.end, bits);
        let locked = (self.locked + now).saturating_sub(had);
        if now > had && locked > limit { return false; }
        self.locked = locked;
        self.stack_from = from;
        if let Some(r) = self.regions[slot].as_mut() { r.map_flags = r.map_flags & !LOCK_BITS | bits; }
        true
    }

    /// Give the mapping that this hold just made at `[at, end)` the lock markers `bits`. The caller has checked the limit.
    pub fn lock_new(&mut self, at: usize, end: usize, bits: u32) {
        let mut at = at;
        while at < end { match self.lock_step(at, end, bits, true, usize::MAX) { Ok(n) => at = n, Err(_) => return } }
    }

    fn set_lock_bits(&mut self, slot: usize, bits: u32) {
        let from = self.stack_from;
        let Some(r) = self.regions[slot].as_mut() else { return };
        let had = lock_cost(from, r.start, r.end, r.map_flags);
        r.map_flags = r.map_flags & !LOCK_BITS | bits;
        self.locked = (self.locked + lock_cost(from, r.start, r.end, r.map_flags)).saturating_sub(had);
    }

    /// The parts of `[at, end)` whose locked private mappings cannot be written yet, for an mprotect that allows it: those get
    /// their own pages then. Neighbours are one part, and when `out` is full its last part takes in the rest. Returns how many.
    pub fn locked_read_only(&self, at: usize, end: usize, out: &mut [(usize, usize)]) -> usize {
        let mut n = 0;
        for r in self.overlapping(at, end) {
            if r.map_flags & (MAP_MLOCKED | MAP_LOCK_ONFAULT | MAP_SHARED | MAP_GUARD) != MAP_MLOCKED || r.prot & PROT_WRITE != 0
                || r.file_cap == usize::MAX { continue; }
            let (start, stop) = (r.start.max(at), r.end.min(end));
            if n > 0 && (out[n - 1].1 == start || n == out.len()) { out[n - 1].1 = stop; }
            else { out[n] = (start, stop); n += 1; }
        }
        n
    }

    /// Bringing in what was locked: the next page of `[at, end)` that is not there as its mapping needs it, in one bounded hold.
    /// Private memory that can be written gets pages of its own at once. Holes are passed over.
    pub fn lock_populate_step(&self, at: usize, end: usize, fill: LockFill) -> LockPopulate {
        let mut va = at;
        for _ in 0..WALK_BUDGET {
            let Some(e) = self.index.from(va).filter(|e| va < end && e.start < end) else { return LockPopulate::Next(end) };
            let Some(r) = self.regions[e.slot as usize].as_ref() else { return LockPopulate::Next(end) };
            va = va.max(r.start);
            let own = r.map_flags & MAP_SHARED == 0 && r.prot & PROT_WRITE != 0;
            if r.file_cap == usize::MAX || r.map_flags & (MAP_MLOCKED | MAP_LOCK_ONFAULT) != MAP_MLOCKED
                || (fill == LockFill::PrivateLocked && !own) { va = r.end; continue; }
            if r.prot & PROT_ACCESS == 0 { return LockPopulate::NoAccess(r.end); }
            if r.map_flags & MAP_LOCK_STACK != 0 && va < self.stack_from {
                va = self.stack_from.min(r.end);
                continue;
            }
            if !self.page_ready(va, own) { return LockPopulate::Fault(va, own); }
            va += PAGE_SIZE;
        }
        LockPopulate::Next(va.min(end))
    }

    /// `madvise(MADV_REMOVE)`: what the first mapping in `[at, end)` shows there, and the part of the range it covers. None: nothing
    /// is mapped there.
    pub fn hole_at(&self, at: usize, end: usize) -> Result<Option<Hole>, isize> {
        let Some(r) = self.overlapping(at, end).next() else { return Ok(None) };
        let (start, stop) = (r.start.max(at), r.end.min(end));
        let skip = start - r.start;
        if r.file_cap == usize::MAX || r.map_flags & MAP_MLOCKED != 0 || r.private_anon() { return Err(-22); }
        // Who could not make the mapping writable must not change the object either.
        let may_write = r.prot & PROT_WRITE != 0
            || (r.map_flags & MAP_NOMAYWRITE == 0 && !r.shm.as_ref().is_some_and(|m| m.sysv().is_some()));
        if r.map_flags & MAP_SHARED == 0 || !may_write { return Err(-13); }
        let of = if let Some(m) = &r.shm { HoleOf::Shm((**m).clone(), r.shm_pgoff + skip / PAGE_SIZE) }
            else if r.vmo != 0 { HoleOf::Vmo(r.vmo, r.file_off + skip as u64) }
            else if r.file_cap != 0 { HoleOf::File(r.file_cap, r.file_off + skip as u64) }
            else { return Err(-95) }; // EOPNOTSUPP
        Ok(Some(Hole { start, stop, of }))
    }

    /// `madvise(MADV_NORMAL/RANDOM/SEQUENTIAL)` over `[addr, addr+len)`: sets the fault-around
    /// hint of the file-backed VMAs it covers (whole VMAs only after splitting). 0 or -ENOMEM.
    pub fn set_fa_advice(&mut self, addr: usize, len: usize, adv: u8) -> isize {
        let addr = addr & !(PAGE_SIZE - 1);
        let end = match addr.checked_add((len + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)) {
            Some(e) => e, None => return -12 };
        if end == addr { return 0; }
        let is_file = |r: &VmaRegion| r.file_cap != 0 && r.file_cap != usize::MAX;
        for b in [addr, end] {
            let file = self.find(b).is_some_and(|r| r.start < b && is_file(r));
            if file { self.split_at(b); }
        }
        let mut covered = 0usize;
        let mut at = addr;
        while let Some(e) = self.next_in(&mut at, end) {
            let Some(r) = self.regions[e.slot as usize].as_mut() else { continue };
            if r.start >= addr && r.end <= end {
                covered += r.end - r.start;
                if is_file(r) { r.fa = FaState { adv, wide: r.fa.wide, key: r.fa.key, ..Default::default() }; }
            }
        }
        if covered != end - addr { -12 } else { 0 }
    }

    /// Return the page table root physical address.
    pub fn root(&self) -> usize {
        self.page_table_root
    }

    /// The program break: the end of the heap.
    pub fn current_break(&self) -> usize { if self.heap_end != 0 { self.heap_end } else { self.heap_start } }

    /// The heap above `end` (page aligned) was just unmapped.
    pub fn set_break(&mut self, end: usize) { self.heap_end = end; }

    pub fn brk(&mut self, new_end: usize) -> isize {
        let current_break = self.current_break();

        // Query: return the current break without any modification.
        if new_end == 0 { return current_break as isize; }

        if self.heap_start == 0 {
            note_fail(FAIL_NO_HEAP);
            return current_break as isize; // kernel task, no heap
        }
        // Linux: a break below `start_brk` is refused (the old break is answered).
        if new_end < self.heap_start || new_end > USER_VA_END { return current_break as isize; }
        let new_end = (new_end + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        let old_brk = current_break; // page aligned: every stored break went through the rounding above
        if new_end == old_brk { return new_end as isize; }

        if new_end < old_brk {
            // Shrink: Linux `do_vmi_align_munmap(newbrk, oldbrk)` -- whatever lies in the range goes, across
            // every piece `mprotect`/`MAP_FIXED` split the heap into (musl mallocng's PROT_NONE guard,
            // glibc-style trims through several pieces). `unmap_range` splits the edges and frees the pages.
            if !self.unmap_range(new_end, old_brk - new_end) { return current_break as isize; }
            self.heap_end = new_end;
            return new_end as isize;
        }

        // Grow: [old_brk, new_end) must be free (Linux: `find_vma_intersection` -> fail).
        if self.occupied(old_brk, new_end) {
            note_fail(FAIL_VMA_OVERLAP);
            return current_break as isize; // overlap: return unchanged
        }
        // Linux `do_brk_flags`: expand the VMA ending at the old break only when it is a plain private
        // read-write anonymous heap piece; otherwise (a PROT_NONE/RO tail, a MAP_FIXED file or shared
        // overlay, a munmapped tail, the first call after execve) start a fresh read-write VMA there.
        let heap_start = self.heap_start;
        let tail = self.index.below(old_brk).map(|e| e.slot as usize).filter(|&i| self.regions[i].as_ref().is_some_and(|r|
            r.end == old_brk && r.start >= heap_start
            && r.lazy && r.map_flags & (MAP_SHARED | MAP_FILE_COPY) == 0 && r.shm.is_none() && r.file_cap == 0
            && r.prot == PROT_READ | PROT_WRITE && r.map_flags & LOCK_BITS == self.lock_future));
        match tail {
            Some(i) => self.resize_vma(i, new_end),
            None => {
                let flags = PageFlags::PRESENT | PageFlags::USER | PageFlags::WRITABLE;
                if !self.map_lazy(old_brk, new_end - old_brk, flags, false) {
                    return current_break as isize; // no VMA slot / OOM: unchanged break
                }
                if self.lock_future != 0 {
                    if let Some(i) = self.slot_of(old_brk) { self.set_lock_bits(i, self.lock_future); }
                }
            }
        }
        self.heap_end = new_end;
        new_end as isize
    }
}

// ── Why the last mapping call refused ────────────────────────────────────────
//
// `map`, `map_lazy`, `map_device`, `map_shared_frames`, `map_lazy_file` and
// `brk` all answer `false` (or an unchanged break), and every caller turns that
// into the single errno 12. A VMA overlap, an address-space overflow and an
// exhausted buddy order are three different bugs wearing one number. This cell
// keeps the last reason so the syscall layer can name it; it is advisory
// diagnostics only -- nothing branches on it.

static LAST_MAP_FAIL: AtomicUsize = AtomicUsize::new(0);

/// Linux-style vm.max_map_count: most VMAs one address space may hold.
pub const DEFAULT_MAX_MAP_COUNT: usize = 65530;
static MAP_COUNT_LIMIT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(DEFAULT_MAX_MAP_COUNT);
/// Current `vm.max_map_count` (`/proc/sys/vm/max_map_count`, writable).
#[inline]
pub fn max_map_count() -> usize { MAP_COUNT_LIMIT.load(core::sync::atomic::Ordering::Relaxed) }
pub fn set_max_map_count(v: usize) { MAP_COUNT_LIMIT.store(v, core::sync::atomic::Ordering::Relaxed); }
const FAIL_NONE:        usize = 0;
const FAIL_ZERO_SIZE:   usize = 1;
const FAIL_VMA_OVERLAP: usize = 2;
const FAIL_VA_OVERFLOW: usize = 3;
const FAIL_BUDDY:       usize = 4;
const FAIL_PTE_INSTALL: usize = 5;
const FAIL_NO_HEAP:     usize = 6;
const FAIL_BAD_FILECAP: usize = 7;
const FAIL_NO_VMA_SLOT: usize = 8;

fn note_fail(code: usize) -> bool {
    LAST_MAP_FAIL.store(code, Ordering::Relaxed);
    false
}

/// Reason for the most recent mapping refusal, as a stable short token.
///
/// `buddy-order-unavailable` is the one that looks like "out of RAM" and is
/// not: `map` and `map_device` ask the buddy allocator for `2^order`
/// *physically contiguous* pages, which a fragmented heap can refuse with
/// gigabytes free.
pub fn last_map_fail() -> &'static str {
    match LAST_MAP_FAIL.load(Ordering::Relaxed) {
        FAIL_NONE        => "none-recorded",
        FAIL_ZERO_SIZE   => "zero-size",
        FAIL_VMA_OVERLAP => "vma-overlap",
        FAIL_VA_OVERFLOW => "va-overflow",
        FAIL_BUDDY       => "buddy-order-unavailable",
        FAIL_PTE_INSTALL => "pte-install",
        FAIL_NO_HEAP     => "no-heap-vma",
        FAIL_BAD_FILECAP => "bad-file-cap",
        _                => "unrecorded",
    }
}

/// Free the rounding tail of an eager VMA's buddy block.
///
/// `map` backs an `n`-page VMA with one naturally aligned block of
/// `2^pages_to_order(n)` pages and maps only the first `n`; the rest is
/// reachable solely through that order, which is how `Drop` and
/// `unmap_range` give the whole block back. The moment a VMA goes from eager
/// to per-page tracking (`split_at`, fork's `clone_as`) the order is
/// forgotten and each side frees exactly its `n` pages — so the tail, never
/// mapped and owned by nobody, must be returned right there. Until
/// 2026-09-24 it was not: a 5 MiB file mmap (8 MiB block) that `ld.so` then
/// MAP_FIXED-overlaid or RELRO-mprotected leaked 3 MiB for the rest of the
/// boot, ~14k pages (~55 MiB) per greeter-chain death on x86_64.
///
/// Freed as the largest aligned sub-blocks (the block is aligned to its
/// order, so every sub-block is aligned to its own), not page by page.
pub(crate) fn free_eager_tail(phys: usize, n: usize) {
    if phys == 0 || n == 0 { return; }
    let total = 1usize << pages_to_order(n);
    let mut i = n;
    while i < total {
        // Largest k with i aligned to 2^k and i + 2^k <= total.
        let mut k = i.trailing_zeros() as usize;
        while i + (1usize << k) > total { k -= 1; }
        buddy_free(phys + i * PAGE_SIZE, k);
        i += 1usize << k;
    }
}

/// Unpublished frames of an eager file-copy mapping, see [`AddressSpace::alloc_prefill`].
pub enum Prefill {
    /// One buddy block covering `pages` pages (rounded up to a power of two).
    Block { phys: usize, pages: usize },
    /// One frame per page.
    Pages(crate::pagevec::PageVec),
}

impl Prefill {
    /// Physical address of page `i` and the number of pages physically
    /// contiguous from there, looking no further than `max`.
    pub fn run(&self, i: usize, max: usize) -> (usize, usize) {
        match self {
            Prefill::Block { phys, pages } => (phys + i * PAGE_SIZE, (pages - i).min(max)),
            Prefill::Pages(v) => {
                let first = v[i];
                let mut n = 1;
                while n < max && i + n < v.len() && v[i + n] == first + n * PAGE_SIZE { n += 1; }
                (first, n)
            }
        }
    }

    /// Free frames that were not mapped (nothing after a successful map).
    pub fn free(self) {
        match self {
            Prefill::Block { phys, pages } => buddy_free(phys, pages_to_order(pages)),
            Prefill::Pages(v) => AddressSpace::free_prefill_pages(&v),
        }
    }
}

fn pages_to_order(pages: usize) -> usize {
    let mut order = 0;
    let mut cap   = 1usize;
    while cap < pages { cap <<= 1; order += 1; }
    order
}

// ── Per-process memory accounting (/proc/<pid>/status, statm, smaps) ─────────
//
// Nothing here walks a page table. Every VMA already keeps an exact count of
// the frames it maps: an eager VMA maps all of its pages, a per-page tracked
// one keeps `lazy_count` in step with `lazy_pages` on every fault, fork,
// split, brk shrink and unmap (the only places a frame enters or leaves a
// VMA). A CoW promotion swaps one frame for another and leaves the count
// alone. So the process totals are a sum over its VMAs — O(VMAs), taken
// under the address space's `busy` flag — and a frame still shared
// copy-on-write after fork counts once in each address space that maps it,
// which is what Linux's RSS does too.

/// Which RSS bucket a VMA's resident pages fall in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RssKind {
    /// Device/MMIO aliasing (`map_device`): not RAM this process owns, and
    /// not in RSS on Linux either (VM_PFNMAP).
    None,
    Anon,
    File,
    Shmem,
}

/// Memory totals of one address space, in 4 KiB pages.
#[derive(Clone, Copy, Default, Debug)]
pub struct MemCounters {
    /// Mapped span of every VMA (`VmSize`).
    pub size: usize,
    pub rss_anon: usize,
    pub rss_file: usize,
    pub rss_shmem: usize,
    /// Private writable span outside the stack (`VmData`).
    pub data: usize,
    /// Main-thread stack span (`VmStk`).
    pub stk: usize,
    /// Executable span (`VmExe`; libraries included, there is no exe/lib
    /// split).
    pub exe: usize,
    /// Locked pages (`VmLck`).
    pub locked: usize,
    /// Peak of `rss()` (`VmHWM`).
    pub hwm: usize,
    /// Peak of `size` (`VmPeak`).
    pub peak: usize,
    /// Page faults: minor (no I/O) and major (file read).
    pub minflt: u64,
    pub majflt: u64,
    /// Kernel memory that describes the mappings (the VMA table, the frame tables, the bitmaps of written pages); the page tables
    /// themselves are counted by [`AddressSpace::page_table_pages`].
    pub lists: usize,
}

impl MemCounters {
    pub fn rss(&self) -> usize { self.rss_anon + self.rss_file + self.rss_shmem }
}

/// One VMA's line in `/proc/<pid>/smaps`.
#[derive(Clone, Copy, Default, Debug)]
pub struct VmaStat {
    pub start: usize,
    pub end: usize,
    pub prot: u32,
    pub shared: bool,
    pub file_backed: bool,
    pub file_off: u64,
    pub is_stack: bool,
    pub is_heap: bool,
    /// Resident pages.
    pub rss: usize,
    /// Resident pages counted in the anonymous bucket.
    pub anon: usize,
    /// Resident pages some other owner also holds (fork CoW, shared memory).
    pub shared_pages: usize,
    /// Proportional set size in bytes: each frame's 4 KiB divided by the
    /// number of its owners.
    pub pss_bytes: usize,
    /// Backing file capability (0: none) and tmpfs/memfd object (0: none),
    /// so the reader can name the mapping (`/proc/<pid>/maps`).
    pub file_cap: usize,
    pub vmo: u64,
    /// A device aperture.
    pub device: bool,
    /// MADV_DONTDUMP.
    pub nodump: bool,
    pub locked: bool,
    /// A System V segment: its key and identifier.
    pub sysv: Option<(i32, i32)>,
}

/// `map_flags` bit (kernel-private, like [`MAP_EOF_SIGBUS`]): an eager VMA
/// holding a *copy* of file data (mmap's non-f2fs / MAP_SHARED f2fs path).
/// Only accounting reads it: such pages are `RssFile`, not `RssAnon`.
pub const MAP_FILE_COPY: u32 = 1 << 29;

/// `mm.copytrack` (default on): the pages of such a copy count as anonymous once they are written, as on Linux. Set at boot only.
pub static COPY_TRACK: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);

impl VmaRegion {
    fn pages(&self) -> usize { (self.end - self.start) / PAGE_SIZE }

    /// Resident page `page_idx` (frame `lazy_phys`) becomes this mapping's own: copied while it has another owner, otherwise
    /// kept, and mapped with the region's protection either way (without any access right: not mapped).
    fn promote(&mut self, page_table_root: usize, page_idx: usize, lazy_phys: usize) -> Fault {
        let page_va = self.start + page_idx * PAGE_SIZE;
        let access = self.prot & PROT_ACCESS != 0;
        // Serialize the get→copy→dec promotion against clone_as and
        // against promotions in the sibling address space — see
        // cow::COW_LOCK's doc comment.
        let t_promo = crate::paging::tlbstat::now_ns();
        let cow_guard = crate::lockprof::lock(&crate::cow::COW_LOCK, crate::lockprof::COW_LOCK);
        let refcount = crate::pageref::sharers(lazy_phys);
        if refcount <= 1 {
            // Sole remaining owner: same frame, read-only → writable. A
            // permission upgrade needs no break-before-make and no remote
            // flush (a stale read-only entry elsewhere only re-faults and
            // lands here); drop this CPU's copy of the entry that faulted.
            if !self.reserve_written(page_idx) { return Fault::Oom; }
            if access && !unsafe { map_page(page_table_root, page_va, lazy_phys, self.flags) } {
                return Fault::Oom; // no memory for its page table
            }
            tlb_flush_local_page(page_va);
            self.set_written(page_idx, true);
            crate::paging::tlbstat::COW_REUSE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            return Fault::Handled;
        }
        let new_phys = match buddy_alloc_user(0) {
            Some(p) => p,
            None    => return Fault::Oom,
        };
        unsafe {
            core::ptr::copy_nonoverlapping(
                crate::phys_to_virt(lazy_phys) as *const u8,
                crate::phys_to_virt(new_phys)  as *mut u8,
                PAGE_SIZE,
            );
        }
        // Allocation tags (MTE guest memory) follow the data: Linux copy_highpage -> mte_copy_page_tags.
        crate::mtetag::copy_tags(lazy_phys, new_phys);
        // Break-before-make with ONE flush: the output address changes,
        // which AArch64 only permits through an invalid entry plus TLB
        // invalidation, and which on x86 must not let one thread's CPU
        // keep reading the old frame while another already writes the new
        // one. Clear, flush this page on every CPU that may cache this
        // address space (x86: only CPUs with this root loaded — none but
        // this one for a single-threaded process; AArch64: one broadcast
        // `tlbi vaae1is`), then install. invalid → valid needs no second
        // flush on either architecture (neither caches a not-present or
        // translation-faulting entry). A sibling thread touching the page
        // meanwhile faults and waits for this address space's `busy`.
        // Until 2026-09-25 this did an all-CPU shootdown both before and
        // after the install.
        if !self.reserve_written(page_idx) {
            buddy_free(new_phys, 0);
            return Fault::Oom;
        }
        // A new frame with old code in it: a store next to instructions must not send a sibling thread into whatever
        // the instruction caches still hold of the frame.
        if self.flags.contains(PageFlags::EXECUTE) { crate::pagecache::sync_icache(new_phys, 0, PAGE_SIZE); }
        unsafe { unmap_page(page_table_root, page_va); }
        // One bounded wait: every fork and every other copy waits for this lock.
        let mut ticket = tlb_flush_range_start(page_table_root, page_va, 1);
        let flushed = crate::paging::flush_wait(&mut ticket);
        // The frame changes: see `RangeInvalidateFn`.
        notify_range_invalidate(page_table_root, page_va, PAGE_SIZE);
        if access && !unsafe { map_page(page_table_root, page_va, new_phys, self.flags) } {
            buddy_free(new_phys, 0);
            return Fault::Oom;
        }
        self.lazy_pages[page_idx] = new_phys;
        self.set_written(page_idx, true);
        // Drop our reference to the shared frame only now that no CPU can
        // still reach it through this address space: the other owner may
        // reuse it in place (and write it) as soon as it is sole owner.
        // `unref_or_free`, not `dec`: if the other owner already dropped its reference
        // (exit/unmap) the entry is gone and we are the last owner, and `dec` leaked the frame.
        // Without the acknowledgement of every CPU the reference stays until it is in: then the other owner copies as well.
        if flushed { crate::pageref::unref_or_free(lazy_phys, 0); }
        else {
            drop(cow_guard);
            DEFERRED_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
            let mut frames = Vec::new();
            if frames.try_reserve_exact(1).is_ok() { frames.push(lazy_phys); free_after_flush(page_table_root, &mut ticket, Held { frames, ..Held::default() }); }
            else if wait_flushed(&mut ticket) { crate::pageref::unref_or_free(lazy_phys, 0); }
            else { lost(1); }
        }
        {
            use crate::paging::tlbstat as ts;
            ts::COW_COPY.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            ts::add(&ts::COW_COPY_NS, &ts::COW_COPY_MAX_NS, ts::now_ns().saturating_sub(t_promo));
        }
        Fault::Handled
    }

    /// After `end` moved up (mremap grow): a mmap(2) file mapping's span is
    /// its extent (EOF is checked at fault time). The new pages of every kind
    /// fault in; those of a tmpfs/memfd VMA too: the fault knows the object's
    /// end and a truncate that runs beside it, and installs a private alias
    /// read-only.
    fn extend_file_len(&mut self) {
        if is_file_backed(self.file_cap) && self.map_flags & MAP_EOF_SIGBUS != 0 {
            self.file_len = (self.end - self.start) as u64;
        }
    }

    /// Convert an eager (one contiguous buddy block) VMA to the per-page
    /// lazy form in place, every page present. Not for device mappings.
    fn try_make_lazy(&mut self) -> bool {
        if self.lazy || self.file_cap == usize::MAX { return true; }
        let n = self.pages();
        let mut pv = crate::pagevec::PageVec::new();
        if self.phys != 0 {
            // Allocate the whole table first: failing leaves the VMA eager.
            if !pv.try_set_run(0, self.phys, n) { return false; }
            free_eager_tail(self.phys, n);
        }
        self.lazy = true;
        self.lazy_count = if self.phys != 0 { n } else { 0 };
        self.phys = 0;
        self.lazy_pages = pv;
        true
    }

    /// Pages holding file data (the rest of a file VMA is BSS).
    fn file_pages(&self) -> usize {
        ((self.file_len as usize) + PAGE_SIZE - 1) / PAGE_SIZE
    }

    /// Private file-backed per-page VMA: its pages start as clean copies of
    /// the file and are tracked in `written` once they diverge.
    fn tracks_written(&self) -> bool {
        self.lazy && is_file_backed(self.file_cap)
    }

    /// Private copy of file data made by mmap ([`MAP_FILE_COPY`]) whose writes are noted in `written`: a page stays read-only
    /// until the first one. The frames are the mapping's own from the start, so that write copies nothing (after a fork it does).
    fn tracks_copy(&self) -> bool {
        self.lazy && self.map_flags & (MAP_FILE_COPY | MAP_SHARED) == MAP_FILE_COPY && COPY_TRACK.load(Ordering::Relaxed)
    }

    /// Private copy-on-write alias of a tmpfs object's frames
    /// (`map_private_vmo_frames`). Not `tracks_written`: its pages start as the
    /// object's own frames, and the write-fault logic must not change.
    fn tracks_cow_vmo(&self) -> bool {
        self.lazy && self.cow && self.vmo != 0 && self.file_cap == 0
    }

    /// `fork` may leave a resident page below this index out of the child, which then refaults it, if
    /// the page is not `is_written` and `pageref::shared_unpinned` holds for its frame.
    /// So only a clean private page that is still the backing object's own frame: a tmpfs/VMO page
    /// or a page-cache page, never a private copy (`written`), never DMA-pinned, and never a frame
    /// the object/cache no longer co-owns (truncated away, so detached from the file).
    /// The caller has checked: private, not WRITABLE, knob on.
    ///
    /// The part that is the same for the whole mapping is decided here, once: below the result, and
    /// only there, a page is a tmpfs/VMO page or has a [`cache_pgoff`](Self::cache_pgoff).
    ///
    /// INVARIANT: any forced-write path into a private page (`debug_store`, a future /proc/pid/mem or
    /// process_vm_writev) must set `written` for it, or fork would skip a modified private page
    /// and the child would refault the file's data instead of the parent's.
    pub(crate) fn fork_skip_end(&self) -> usize {
        if self.vmo != 0 { return if self.tracks_cow_vmo() { usize::MAX } else { 0 }; }
        if !self.tracks_written() || crate::pagecache::pgoff_of(self.file_off).is_none() { return 0; }
        let page = PAGE_SIZE as u64;
        (if self.map_flags & MAP_EOF_SIGBUS != 0 { self.file_len.div_ceil(page) } else { self.file_len / page }) as usize
    }

    #[inline]
    pub fn is_written(&self, idx: usize) -> bool {
        self.written.get(idx / 64).map_or(false, |w| (w >> (idx % 64)) & 1 != 0)
    }

    /// Record that page `idx` was (`on`) or was not written. Only pages of
    /// the file extent of a tracking VMA are ever set, and only while
    /// present, so a popcount of `written` is the written-page total.
    /// Grow `written` so that `set_written(idx, true)` cannot allocate.
    /// Call before the state change it records; `false` = out of memory.
    fn reserve_written(&mut self, idx: usize) -> bool {
        if !self.written_applies(idx) { return true; }
        let need = idx / 64 + 1;
        if self.written.len() >= need { return true; }
        if crate::failinj::fail(crate::failinj::WRITTEN) || !self.written.grow(need) { return false; }
        true
    }

    fn written_applies(&self, idx: usize) -> bool {
        if self.tracks_cow_vmo() || self.tracks_copy() {
            // A private alias of a tmpfs object: `written` marks the
            // pages the mapper CoW'd, which a hole punch leaves alone.
            // A copy made by mmap has no file extent of its own either.
            idx < self.pages()
        } else { self.tracks_written() && idx < self.file_pages() }
    }

    pub(crate) fn set_written(&mut self, idx: usize, on: bool) {
        if on {
            if !self.written_applies(idx) { return; }
            if self.written.len() <= idx / 64 && !self.reserve_written(idx) { return; }
            self.written[idx / 64] |= 1u64 << (idx % 64);
        } else if let Some(w) = self.written.get_mut(idx / 64) {
            *w &= !(1u64 << (idx % 64));
        }
    }

    /// Resident page `idx` is still an unwritten copy of file data, so its
    /// PTE stays read-only whatever the VMA's protection: the first write
    /// must fault to be seen.
    fn clean_file_page(&self, idx: usize) -> bool {
        (self.tracks_written() && idx < self.file_pages() || self.tracks_copy()) && !self.is_written(idx)
    }

    /// Page offset in the file of page `idx`, if that page may be shared
    /// through the page cache: a private file mapping at a page-aligned
    /// offset, and a page that lies wholly inside the mapping's file extent
    /// (a segment's partial last page is BSS past `file_len`).
    fn cache_pgoff(&self, idx: usize) -> Option<u64> {
        if !self.lazy || !is_file_backed(self.file_cap) { return None; }
        // An mmap(2) mapping's `file_len` is its span (EOF is checked at fault
        // time); an ELF segment's is exact, and its partial last page is BSS.
        if self.map_flags & MAP_EOF_SIGBUS != 0 {
            if (idx * PAGE_SIZE) as u64 >= self.file_len { return None; }
        } else if ((idx + 1) * PAGE_SIZE) as u64 > self.file_len {
            return None;
        }
        crate::pagecache::pgoff_of(self.file_off + (idx * PAGE_SIZE) as u64)
    }

    /// Map the page-cache frame `phys` (a reference already taken for this
    /// mapping) at page `idx`, which must be absent. Clean, so read-only —
    /// unless `written`: a shared mapping's write fault, installed writable
    /// and recorded as written.
    fn install_cached(&mut self, root: usize, idx: usize, phys: usize, written: bool) -> bool {
        let t_ins = crate::lockprof::t0();
        let region_pages = self.pages();
        if !self.lazy_pages.try_prepare(idx, (idx + 1).min(region_pages)) { return false; }
        if written && !self.reserve_written(idx) { return false; }
        self.set_written(idx, written);
        let install = if written { self.flags } else {
            self.install_flags(idx, self.flags) & !PageFlags::WRITABLE
        };
        let t_map = crate::lockprof::t0();
        let ok = unsafe { map_page(root, self.start + idx * PAGE_SIZE, phys, install) };
        crate::lockprof::done(crate::lockprof::S_MAP, t_map, 1);
        if !ok {
            return false;
        }
        self.lazy_pages[idx] = phys;
        self.lazy_count += 1;
        crate::lockprof::done(crate::lockprof::S_INSTALL, t_ins, 1);
        true
    }

    /// [`install_cached`](Self::install_cached) of the absent pages from `idx` on, those with a bit in `written` (only the
    /// first 64 can have one) as written; returns how many were mapped. The page tables, the frame table and
    /// the written bits are each touched once for the run.
    fn install_cached_run(&mut self, root: usize, idx: usize, frames: &[usize], written: u64) -> usize {
        let is_w = |k: usize| k < 64 && written >> k & 1 != 0;
        let n = frames.len();
        if n == 0 || !self.lazy_pages.try_prepare(idx, idx + n) { return 0; }
        if written != 0 && !self.reserve_written(idx + n.min(64) - 1) { return 0; }
        let t_ins = crate::lockprof::t0();
        let mut k = 0usize;
        while k < n {
            let w = is_w(k);
            let mut e = k + 1;
            while e < n && is_w(e) == w { e += 1; }
            let flags = if w { self.flags } else { self.flags & !PageFlags::WRITABLE };
            let m = unsafe { map_run(root, self.start + (idx + k) * PAGE_SIZE, &frames[k..e], flags) };
            if w || self.written.len() > (idx + k) / 64 { for i in idx + k..idx + k + m { self.set_written(i, w); } }
            k += m;
            if k < e { break; }
        }
        self.lazy_pages.set_frames(idx, &frames[..k]);
        self.lazy_count += k;
        crate::lockprof::done(crate::lockprof::S_INSTALL, t_ins, k);
        k
    }

    /// Does a store to the absent page `idx` of this private mapping, whose file page is cached, end in a copy of that page?
    fn own_copy_wanted(&self, idx: usize) -> bool {
        self.map_flags & MAP_SHARED == 0 && self.prot & PROT_WRITE != 0 && self.flags.contains(PageFlags::WRITABLE)
            && self.tracks_written() && self.written_applies(idx)
    }

    /// First store to page `idx`, which must be absent ([`own_copy_wanted`](Self::own_copy_wanted)): map a copy of the cached
    /// frame `phys` as written, and drop the caller's reference to `phys` either way. The same end as mapping `phys` read-only
    /// and [`promote`](Self::promote), without the second exception, and without a flush: no processor has seen an entry for
    /// this page. No `COW_LOCK`: this mapping never had the shared frame. `false`: out of memory, nothing is mapped.
    fn install_own_copy(&mut self, root: usize, idx: usize, phys: usize) -> bool {
        let new = if self.lazy_pages.try_prepare(idx, idx + 1) && self.reserve_written(idx) { buddy_alloc_user(0) } else { None };
        let Some(new) = new else {
            crate::pageref::unref_or_free(phys, 0);
            return false;
        };
        unsafe {
            core::ptr::copy_nonoverlapping(crate::phys_to_virt(phys) as *const u8, crate::phys_to_virt(new) as *mut u8, PAGE_SIZE);
        }
        crate::mtetag::copy_tags(phys, new);
        crate::pageref::unref_or_free(phys, 0);
        if self.flags.contains(PageFlags::EXECUTE) { crate::pagecache::sync_icache(new, 0, PAGE_SIZE); }
        if !unsafe { map_page(root, self.start + idx * PAGE_SIZE, new, self.flags) } {
            buddy_free(new, 0);
            return false;
        }
        self.lazy_pages[idx] = new;
        self.lazy_count += 1;
        self.set_written(idx, true);
        crate::paging::tlbstat::COW_COPY.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        true
    }

    /// Pages a read fault on page `idx` maps from the cache, and whether that is a grown window. Code is entered here and there
    /// even when two faults follow each other: an executable mapping grows only by `MADV_SEQUENTIAL`.
    fn read_window(&self, idx: usize) -> (usize, bool) {
        let base = FAWIN.load(Ordering::Relaxed).max(self.fa.wide as usize);
        if self.fa.adv == FA_RANDOM { (1, false) }
        else if self.fa.adv == FA_SEQ { (FA_MAX.max(base), true) }
        else if self.flags.contains(PageFlags::EXECUTE) { (base, false) }
        else if self.fa.win != 0 && self.fa.next as usize == idx {
            let w = (self.fa.win as usize * 2).min(FA_MAX).max(base);
            (w, w > base)
        } else { (base, false) }
    }

    /// Map the absent page `idx` and the absent pages behind it, at most `most` together, that the cache has under `key`: found,
    /// allowed, dirtied (`write`: the store of a shared mapping) and mapped as one run. Returns how many the cache had and how
    /// many were mapped. None is mapped if `idx` itself may not be written, or is not the cached page any more: the caller asks
    /// for that page alone and gets the reason.
    fn install_wide(&mut self, root: usize, idx: usize, key: u64, most: usize, write: bool) -> (usize, usize) {
        let Some(pg) = self.cache_pgoff(idx) else { return (0, 0) };
        let end = self.pages().min(idx + most.min(FA_MAX));
        let mut m = 0usize;
        while idx + m < end && self.lazy_pages.get(idx + m).copied().unwrap_or(0) == 0
            && self.cache_pgoff(idx + m) == Some(pg + m as u64)
        { m += 1; }
        // Most mappings are small: no need to clear a big array for them.
        let (mut small, mut mid, mut big);
        let run: &mut [usize] = if m <= 8 { small = [0usize; 8]; &mut small }
            else if m <= FAULT_AROUND_PAGES { mid = [0usize; FAULT_AROUND_PAGES]; &mut mid }
            else { big = [0usize; FA_MAX]; &mut big };
        let exec = self.flags.contains(PageFlags::EXECUTE);
        // Pages that are dirty already were allowed and charged when they became so, and a memory file's page stays dirty until it
        // is dropped (which takes it out of this mapping too); no seal against writes lands while this mapping exists.
        let (got, mut w) = if write { crate::pagecache::lookup_run_store(key, pg, exec, &mut run[..m]) }
            else { (crate::pagecache::lookup_run(key, pg, exec, &mut run[..m]), 0) };
        if write && got != 0 && w == 0 {
            let may = file_wnear(self.file_cap, pg, got);
            if may & 1 != 0 {
                mkw_stall();
                w = crate::pagecache::mark_dirty_run(key, pg, &run[..got], may);
            }
        }
        let k = if write && w & 1 == 0 { 0 } else { self.install_cached_run(root, idx, &run[..got], w) };
        for &ph in &run[k..got] { crate::pageref::unref_or_free(ph, 0); }
        (got, k)
    }

    /// PTE flags for resident page `idx`: `flags` without WRITABLE while it
    /// is a clean file page.
    pub(crate) fn install_flags(&self, idx: usize, flags: PageFlags) -> PageFlags {
        if flags.contains(PageFlags::WRITABLE) && self.clean_file_page(idx) {
            flags & !PageFlags::WRITABLE
        } else { flags }
    }

    /// May this VMA have page-table entries to walk?
    fn has_pages(&self) -> bool { if self.lazy { self.lazy_count != 0 } else { self.phys != 0 } }

    /// Upper bound of the work a walk over the resident pages of `[lo, hi)` (inside this VMA) takes, in pages.
    fn walk_cost(&self, lo: usize, hi: usize) -> usize {
        if !self.has_pages() { return 0; }
        let span = (hi - lo) / PAGE_SIZE;
        if self.lazy { self.lazy_count.min(span) + self.lazy_pages.scan_cost((lo - self.start) / PAGE_SIZE, span) } else { span }
    }

    /// Does MADV_DONTNEED drop this VMA's pages?
    ///
    /// Shared anonymous memory is zapped like Linux does it: the PTEs
    /// and this mapping's references go, the data stays in the object
    /// and the next touch maps the very same frame again. Other shared
    /// mappings (tmpfs/memfd frames, page-cache frames) have no way to
    /// refault the frame they map, so they keep it.
    /// An eager copy of file data has no backing to refault from: dropping
    /// it would read back as zeros where Linux reads the file again. Keep
    /// the copy (exact for unwritten pages; a private store stays visible).
    fn discardable(&self) -> bool {
        self.map_flags & MAP_FILE_COPY == 0 && if self.lazy { self.strippable() } else { !is_file_backed(self.file_cap) && self.map_flags & MAP_SHARED == 0 && self.file_cap != usize::MAX }
    }

    /// Memory that is this mapping's alone and belongs to no file: Linux's `vma_is_anonymous`.
    fn private_anon(&self) -> bool {
        self.file_cap == 0 && self.vmo == 0 && self.shm.is_none() && self.map_flags & (MAP_SHARED | MAP_FILE_COPY) == 0
    }

    /// Protection and `map_flags` of this VMA once it is no guard any more.
    fn without_guard(&self) -> (u32, u32) {
        if self.map_flags & MAP_GUARD == 0 { return (self.prot, self.map_flags); }
        ((self.map_flags & GUARD_PROT) >> GUARD_PROT_SHIFT, self.map_flags & !(MAP_GUARD | GUARD_PROT))
    }

    /// What the child of a fork gets for a VMA with [`MAP_WIPEONFORK`]: the same without a page, and without a guard.
    pub(crate) fn wiped(&self) -> VmaRegion {
        let (prot, map_flags) = self.without_guard();
        VmaRegion {
            start: self.start, end: self.end, phys: 0, flags: anon_flags(prot), lazy: true,
            lazy_pages: crate::pagevec::PageVec::new(), lazy_count: 0, prot, map_flags, file_cap: 0, file_off: 0, file_len: 0,
            cow: false, written: Words::new(), shm: None, shm_pgoff: 0, vmo: 0, via: 0, fa: self.fa,
        }
    }

    /// Can the pages of this VMA be dropped ahead of the VMA itself, a touch in between finding the same contents?
    fn strippable(&self) -> bool {
        self.lazy && self.file_cap != usize::MAX && (self.map_flags & MAP_SHARED == 0 || self.shm.is_some())
    }

    /// Flags of the page-table entry of resident page `idx`, frame `phys`.
    ///
    /// A page still shared with another address space must
    /// stay read-only at the PTE level regardless of the
    /// requested prot — `flags` records the real target permission, so the CoW
    /// promotion fault handler applies it in full once this
    /// page is no longer shared.
    fn pte_flags(&self, idx: usize, phys: usize) -> PageFlags {
        if !self.lazy { self.flags }
        else if self.cow && crate::pageref::sharers(phys) > 1 { self.flags & !PageFlags::WRITABLE }
        else { self.install_flags(idx, self.flags) }
    }

    /// Frames this VMA maps.
    pub fn resident_pages(&self) -> usize {
        if self.file_cap == usize::MAX { 0 }
        else if self.lazy { self.lazy_count }
        else if self.phys != 0 { self.pages() }
        else { 0 }
    }

    pub fn rss_kind(&self) -> RssKind {
        if self.file_cap == usize::MAX { RssKind::None }
        else if self.map_flags & MAP_SHARED != 0 { RssKind::Shmem }
        else if is_file_backed(self.file_cap) || self.map_flags & MAP_FILE_COPY != 0 || self.tracks_cow_vmo() { RssKind::File }
        else { RssKind::Anon }
    }

    /// Split of `resident_pages()` into (file, anon). A file-backed VMA's
    /// pages past its file extent are the ELF segment's BSS — anonymous
    /// memory on Linux too — so only that tail is walked, never the file
    /// part. A written page of the file part is anonymous as well (Linux's
    /// CoW'd private file page): `written` has one bit per such page.
    fn file_anon_split(&self) -> (usize, usize) {
        let n = self.resident_pages();
        // A copy made by mmap may not know which pages were written. Locked and writable, all of them are private pages.
        if self.map_flags & (MAP_FILE_COPY | MAP_MLOCKED | MAP_LOCK_ONFAULT) == MAP_FILE_COPY | MAP_MLOCKED
            && self.prot & PROT_WRITE != 0 { return (0, n); }
        // Only present pages have a bit, so without any the answer is zero.
        let dirty: usize = self.written.iter().map(|w| w.count_ones() as usize).sum();
        if self.tracks_copy() || self.tracks_cow_vmo() { return (n - dirty.min(n), dirty.min(n)); }
        if !is_file_backed(self.file_cap) || !self.lazy { return (n, 0); }
        let file_pages = self.file_pages();
        let bss = if file_pages >= self.pages() { 0 } else {
            self.lazy_pages.present().filter(|&(i, _)| i >= file_pages).count()
        };
        let anon = (bss + dirty).min(n);
        (n - anon, anon)
    }
}

/// One VMA in brief, for the fault-kill diagnostic line.
#[derive(Clone, Copy)]
pub struct VmaBrief {
    pub start: usize,
    pub end: usize,
    pub prot: u32,
    pub map_flags: u32,
    pub file_cap: usize,
    pub file_off: u64,
}

impl AddressSpace {
    /// The VMA covering `addr`, the nearest one below it and the nearest one
    /// above it. Diagnostics only.
    pub fn fault_neighbours(&self, addr: usize) -> [Option<VmaBrief>; 3] {
        let brief = |e: Entry| self.regions[e.slot as usize].as_ref().map(|r| VmaBrief {
            start: r.start, end: r.end, prot: r.prot, map_flags: r.map_flags, file_cap: r.file_cap, file_off: r.file_off });
        let cov = self.index.find(addr);
        let prev = self.index.below(cov.map_or(addr, |e| e.start));
        let next = self.index.from(cov.map_or(addr, |e| e.end));
        [cov.and_then(brief), prev.and_then(brief), next.and_then(brief)]
    }

    fn is_stack_vma(&self, r: &VmaRegion) -> bool {
        self.stack_top != 0 && r.start < self.stack_top && self.stack_top <= r.end
    }

    /// (resident, mapped) page totals — the cheap part of `mem_counters`.
    fn totals(&self) -> (usize, usize) { (self.rss, self.index.span() / PAGE_SIZE) }

    /// Record `VmHWM`/`VmPeak` before something lowers them.
    pub fn update_hiwater(&mut self) {
        let (rss, size) = self.totals();
        if rss > self.hiwater_rss { self.hiwater_rss = rss; }
        if size > self.hiwater_vm { self.hiwater_vm = size; }
    }

    /// Mark the eager VMA starting at `virt` as a copy of file data (see
    /// [`MAP_FILE_COPY`]).
    pub fn mark_file_copy(&mut self, virt: usize) {
        if let Some(r) = self.starting_at(virt) {
            r.map_flags = (r.map_flags & !MAP_ANONYMOUS) | MAP_FILE_COPY;
        }
    }

    /// Process memory totals for `/proc/<pid>/status` and `statm`.
    pub fn mem_counters(&self) -> MemCounters {
        let mut c = MemCounters::default();
        let mut lists = self.regions.capacity() * core::mem::size_of::<Option<VmaRegion>>();
        for r in self.regions.iter().filter_map(|r| r.as_ref()) {
            let span = r.pages();
            c.size += span;
            lists += r.lazy_pages.bytes() + r.written.bytes();
            let stack = self.is_stack_vma(r);
            // Memory under a guard counts as before: the guard goes without a check of the limits.
            let prot = r.without_guard().0;
            if stack { c.stk += span; }
            else if r.map_flags & MAP_SHARED == 0 && prot & PROT_WRITE != 0
                && r.file_cap != usize::MAX
            {
                c.data += span;
            }
            if prot & PROT_EXEC != 0 && prot & PROT_WRITE == 0 { c.exe += span; }
            match r.rss_kind() {
                RssKind::None  => {}
                RssKind::Anon  => c.rss_anon += r.resident_pages(),
                RssKind::Shmem => c.rss_shmem += r.resident_pages(),
                RssKind::File  => {
                    let (f, a) = r.file_anon_split();
                    c.rss_file += f;
                    c.rss_anon += a;
                }
            }
        }
        c.lists = lists.div_ceil(PAGE_SIZE);
        c.locked = self.locked;
        c.rss_anon += self.arg_pages.load(core::sync::atomic::Ordering::Relaxed);
        c.hwm = self.hiwater_rss.max(c.rss());
        c.peak = self.hiwater_vm.max(c.size);
        c.minflt = self.min_flt.load(core::sync::atomic::Ordering::Relaxed);
        c.majflt = self.maj_flt.load(core::sync::atomic::Ordering::Relaxed);
        c
    }

    /// Page-table pages from address `from` on, a bounded part in each call: `(pages, where to go on)`, `usize::MAX` at the end.
    pub fn page_table_pages(&self, from: usize) -> (usize, usize) {
        if self.contents_released { return (0, usize::MAX); }
        unsafe { crate::paging::count_user_page_tables(self.page_table_root, from, 128) }
    }

    /// The words of `/proc/<pid>/pagemap` (Linux Documentation/admin-guide/mm/pagemap.rst) for the pages from `va` on. Bit 63: present,
    /// 61: page of a file or of shared memory, 56: mapped by nobody else, 55: soft-dirty, 0 to 54: frame number, only with `pfn`.
    /// Nothing here follows soft-dirty, so every present page says "may be dirty": a tool that saves only dirty pages then saves too much,
    /// never too little. No page is ever in swap (62). Device memory reads 0, it is not counted as memory of the process either.
    pub fn pagemap(&self, va: usize, pfn: bool, out: &mut [u64]) {
        out.fill(0);
        if self.contents_released { return; }
        let end = va.saturating_add(out.len() * PAGE_SIZE);
        for e in self.index.iter_from(va) {
            if e.start >= end { break; }
            let Some(r) = self.regions.get(e.slot as usize).and_then(|r| r.as_ref()) else { continue };
            let kind = r.rss_kind();
            if kind == RssKind::None { continue; }
            let shared = kind == RssKind::Shmem;
            let data_pages = if is_file_backed(r.file_cap) { r.file_pages() } else { usize::MAX };
            for at in (r.start.max(va)..r.end.min(end)).step_by(PAGE_SIZE) {
                let idx = (at - r.start) / PAGE_SIZE;
                let phys = if r.lazy { r.lazy_pages.get(idx).copied().unwrap_or(0) }
                           else if r.phys != 0 { r.phys + idx * PAGE_SIZE } else { 0 };
                if phys == 0 { continue; }
                let mut w = 1u64 << 63 | 1 << 55;
                if shared || (kind == RssKind::File && idx < data_pages && !r.is_written(idx)) { w |= 1 << 61; }
                // The object behind a shared mapping holds a reference of its own (see `vma_census_from`).
                if !r.lazy || (crate::pageref::get(phys) as usize).saturating_sub(shared as usize) <= 1 { w |= 1 << 56; }
                if pfn { w |= (phys / PAGE_SIZE) as u64 & ((1 << 55) - 1); }
                out[(at - va) / PAGE_SIZE] = w;
            }
        }
    }

    /// Changes whenever a VMA comes, goes, or changes its extent or protection; not when pages do.
    pub fn shape(&self) -> u64 { self.shape }

    /// Fill `a` with the lowest VMAs that end above `from`, in address order.
    fn vmas_ahead(&self, from: usize, a: &mut VmaAhead) {
        let mut it = self.index.iter_from(from);
        let mut n = 0;
        while n < a.buf.len() {
            let Some(e) = it.next() else { break };
            a.buf[n] = VmaAhead::entry(e.start, e.slot as usize);
            n += 1;
        }
        (a.n, a.at, a.more, a.from, a.shape) = (n, 0, it.next().is_some(), from, self.shape);
    }

    /// Put `a` on the first VMA that ends above `from`, with a scan only when what it holds is not (or no longer) about that.
    fn seek_ahead(&self, from: usize, a: &mut VmaAhead) {
        if a.shape != self.shape || from < a.from { self.vmas_ahead(from, a); return; }
        let first = VmaAhead::entry(from, 0);
        a.at = a.buf[..a.n].partition_point(|&e| e < first);
        // The one below may reach over `from`.
        if a.at > 0 && self.regions.get(VmaAhead::slot(a.buf[a.at - 1])).and_then(|r| r.as_ref()).is_some_and(|r| r.end > from) { a.at -= 1; }
    }

    /// Resumable census, in address order from `cur.next_start` on. `emit` answers whether to go on after this VMA. Visits at most about `budget_pages` resident frames
    /// (the owner count is what `Pss` and `Shared_*` are made of), then
    /// returns `false` with `cur` saying where to continue; `true` = no VMA is left.
    /// `pages == false` (`/proc/<pid>/maps`) skips all per-page counting. The
    /// snapshot is not atomic across calls, as on Linux: the walk continues at the next address, so a VMA that is there
    /// the whole time is reported once, in order. `ahead` only saves scans: it is used as long as the table has the same shape.
    pub fn vma_census_from(&self, cur: &mut CensusCursor, ahead: &mut VmaAhead, budget_pages: usize, pages: bool,
                           emit: &mut dyn FnMut(&VmaStat) -> bool) -> bool {
        let mut spent = 0usize;
        self.seek_ahead(cur.next_start, ahead);
        loop {
            if ahead.at == ahead.n {
                if !ahead.more { return true; }
                self.vmas_ahead(cur.next_start, ahead);
                if ahead.n == 0 { return true; }
            }
            // The table cannot change in here (`busy` is held), so the slot has what the scan saw.
            let Some(r) = self.regions.get(VmaAhead::slot(ahead.buf[ahead.at])).and_then(|r| r.as_ref()) else { ahead.at += 1; continue };
            let mut resumed = None;
            if cur.counted > 0 {
                match cur.partial.take() {
                    Some(p) if p.start == r.start.max(cur.next_start) && p.end == r.end => resumed = Some(p),
                    // Resized or replaced while its pages were counted: report what was seen of it (starting it again could go on for ever).
                    Some(p) => { cur.counted = 0; cur.next_start = p.end; self.seek_ahead(p.end, ahead); if !emit(&p) { return false; } continue; }
                    None => cur.counted = 0,
                }
            }
            let kind = r.rss_kind();
            // A VMA that grew down over what was already reported (a merge with its neighbour) is reported from there on: addresses
            // never go back and no two ranges overlap (Linux's promise for these files).
            let from = r.start.max(cur.next_start);
            let (mut st, first) = match resumed {
                Some(p) => (p, false),
                None => (VmaStat {
                    start: from, end: r.end, prot: r.prot,
                    shared: r.map_flags & MAP_SHARED != 0,
                    file_backed: is_file_backed(r.file_cap) || r.map_flags & MAP_FILE_COPY != 0,
                    file_off: r.file_off + (from - r.start) as u64,
                    is_stack: self.is_stack_vma(r),
                    is_heap: self.heap_start != 0 && r.start == self.heap_start,
                    file_cap: if is_file_backed(r.file_cap) { r.file_cap } else { 0 },
                    vmo: r.vmo,
                    device: r.file_cap == usize::MAX,
                    nodump: r.map_flags & MAP_DONTDUMP != 0,
                    locked: r.map_flags & MAP_MLOCKED != 0,
                    sysv: r.shm.as_ref().and_then(|m| m.sysv()).map(|s| (s.key, s.id.load(Ordering::Relaxed))),
                    ..VmaStat::default()
                }, true),
            };
            if pages && kind != RssKind::None {
                let skip = (from - r.start) / PAGE_SIZE; // pages already reported with the neighbour below
                if first {
                    st.rss = if skip == 0 { r.resident_pages() }
                             else if r.lazy { r.lazy_pages.present_from(skip).count() }
                             else { r.resident_pages().saturating_sub(skip) };
                    st.anon = match kind {
                        RssKind::Anon => st.rss,
                        RssKind::File => r.file_anon_split().1.min(st.rss), // the split is of the whole VMA
                        _ => 0,
                    };
                    if !r.lazy {
                        st.pss_bytes = st.rss * PAGE_SIZE; // eager: never shared
                    }
                }
                if r.lazy {
                    // A shared mapping's frames carry one more reference
                    // than they have mappings: the backing object's own (the
                    // shmem object, the tmpfs/memfd VMO, the page cache).
                    // Linux counts mappings (mapcount), so a shared page only
                    // one process maps is Private_* there, not Shared_*.
                    let backing = if st.shared { 1 } else { 0 };
                    for (pi, phys) in r.lazy_pages.present_from(skip.max(cur.counted.saturating_sub(r.start) / PAGE_SIZE)) {
                        if spent >= budget_pages {
                            cur.partial = Some(st);
                            cur.counted = r.start + pi * PAGE_SIZE;
                            cur.next_start = from;
                            return false;
                        }
                        let owners = (crate::pageref::get(phys) as usize)
                            .saturating_sub(backing).max(1);
                        if owners > 1 { st.shared_pages += 1; }
                        st.pss_bytes += PAGE_SIZE / owners;
                        spent += 1;
                    }
                }
            }
            cur.next_start = r.end;
            cur.counted = 0;
            ahead.at += 1;
            if !emit(&st) { return false; }
        }
    }
}

/// Where a resumable [`AddressSpace::vma_census_from`] stands.
#[derive(Default)]
pub struct CensusCursor {
    /// The walk goes on with the lowest VMA that ends above this address.
    pub next_start: usize,
    /// Not 0: the pages of that VMA below this address are counted in `partial`. An address, because the VMA may grow down meanwhile.
    pub counted: usize,
    pub partial: Option<VmaStat>,
}

/// The next VMAs of a census in address order, so that a walk in steps looks them up once. An entry is the page number of the start (36 bits)
/// and the slot in the table (28 bits). The size only decides how many scans of the table a long walk takes.
pub struct VmaAhead { buf: Vec<u64>, n: usize, at: usize, more: bool, from: usize, shape: u64 }
impl VmaAhead {
    /// For about `want` entries; at least one page of them. None: no memory.
    pub fn new(want: usize) -> Option<VmaAhead> {
        const PAGE: usize = PAGE_SIZE / core::mem::size_of::<u64>();
        let mut buf = Vec::new();
        let n = if want > PAGE && buf.try_reserve_exact(want).is_ok() { want } else { buf.try_reserve_exact(PAGE).ok()?; PAGE };
        buf.resize(n, 0);
        Some(VmaAhead { buf, n: 0, at: 0, more: true, from: 0, shape: u64::MAX })
    }
    fn entry(start: usize, slot: usize) -> u64 { ((start / PAGE_SIZE) as u64) << 28 | slot as u64 }
    fn slot(e: u64) -> usize { (e & 0xfff_ffff) as usize }
    /// VMAs lie beyond what the last scan kept.
    pub fn more(&self) -> bool { self.more }
}

/// Order of the blocks of [`AddressSpace::pin_user_block`]: 2 MiB.
pub const BLOCK_ORDER: usize = 9;

/// Answer of [`AddressSpace::pin_user_block`].
#[derive(Debug, PartialEq, Eq)]
pub enum UserBlock {
    /// Physical address of the first page.
    Pinned(usize),
    /// No page is there: call again with a block.
    Untouched,
    /// Not such memory, or its pages are spread, or no memory for the tables.
    No,
}

/// Drop the reference taken by [`AddressSpace::pin_user_page`]; frees the
/// frame when the pin was the last holder (its mapping already gone).
pub fn unpin_user_page(phys: usize) {
    // No COW_LOCK: the pin and reference counts live in one PAGE_REFS entry, so a copy-on-write
    // decision never sees them out of step. Taking it here deadlocked fork: `clone_as_step`
    // holds COW_LOCK while its range-invalidate notification makes KVM drop its stage-2 pins
    // (kvmtest forkvm hung with IRQs masked).
    //
    // Why that is safe: in tree mode `pageref::unpin` drops the pin count (e.1) and its reference (e.0) in ONE
    // PAGE_REFS critical section, so no reader sees them apart. In array mode (the default) the two
    // counters are separate atomics and `unpin` is not atomic: it is conservative instead. A reader may see
    // the pin already gone with the reference still held, or the reverse, and every such view only
    // over-estimates sharing/pinning, which costs an extra copy but never frees or shares wrongly.
    // - `sharers()` is `e.0 - e.1`: an unpin lowers both, the difference is unchanged, so a CoW
    //   promotion or a fork share decision gets the same answer before and after it.
    // - `copy_if_pinned()` (fork) reads `e.1` once under that lock. Seeing the pin means an extra
    //   private copy for the child (the parent keeps the original), which is always correct. Seeing it
    //   gone means the DMA/KVM user finished (unpin is called only after that), so sharing the frame
    //   copy-on-write is correct. A stale "pinned" can never free the frame under the copy: the
    //   owner's mapping holds its own reference (e.0 >= 2 with the pin), so unpin cannot be the last holder.
    // - The last-holder free happens after the lock is dropped, as in `unref_or_free`.
    // `pin()` still runs under COW_LOCK (the share decision must not miss a pin being taken); only the
    // release is lock-free, and releasing can only make a concurrent decision more conservative.
    crate::pageref::unpin(phys);
}
