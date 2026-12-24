//! Buddy allocator — Linux-style power-of-two physical page allocator.
//!
//! See: linux/mm/page_alloc.c

use spin::Mutex;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

pub const PAGE_SIZE: usize = 4096;
pub const MAX_ORDER: usize = 19; // 2^18 pages = 1 GiB max contiguous block.

/// Total pages ever freed into the allocator (proxy for physical RAM size).
static TOTAL_PAGES: AtomicUsize = AtomicUsize::new(0);
/// Current free page count (updated on alloc/free).
static FREE_PAGES:  AtomicUsize = AtomicUsize::new(0);

/// One past the highest physical address `init_from_map` handed to the
/// allocator. Every block that is ever freed must lie below it.
static PHYS_END: AtomicUsize = AtomicUsize::new(0);
/// Number of `free()` calls the sanity checks refused (leaked instead of
/// corrupting the lists). Shown by the Ctrl-T census.
static BAD_FREES: AtomicUsize = AtomicUsize::new(0);
pub fn bad_frees() -> usize { BAD_FREES.load(Ordering::Relaxed) }

/// Sanity checks on every `free()` and on every link the allocator follows.
/// Each is a handful of compares (plus one bitmap read for the double-free
/// test), so they stay on in release builds; a refused free leaks the block
/// and prints who asked, which is strictly better than the alternative — a
/// corrupt intrusive list that faults in some later, unrelated `free()`.
const CHECKS: bool = true;

extern "C" { fn serial_write_byte_direct(b: u8); }
pub(crate) fn dbg_str(s: &[u8]) { for &b in s { unsafe { serial_write_byte_direct(b); } } }
pub(crate) fn dbg_hex(v: usize) {
    const HEX: &[u8] = b"0123456789abcdef";
    dbg_str(b"0x");
    let mut started = false;
    for i in (0..16).rev() {
        let n = (v >> (i * 4)) & 0xF;
        if n != 0 || started || i == 0 { dbg_str(&HEX[n..n + 1]); started = true; }
    }
}
pub(crate) fn dbg_dec(mut v: usize) {
    let mut buf = [0u8; 20]; let mut i = buf.len();
    loop { i -= 1; buf[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
    dbg_str(&buf[i..]);
}

/// Report a refused `free(addr, order)`; `why` names the failed check.
#[cold]
fn report_bad_free(addr: usize, order: usize, why: &[u8], loc: &core::panic::Location<'_>) {
    BAD_FREES.fetch_add(1, Ordering::Relaxed);
    dbg_str(b"[BUDDY] BAD FREE refused: addr="); dbg_hex(addr);
    dbg_str(b" order="); dbg_dec(order);
    dbg_str(b" ("); dbg_str(why); dbg_str(b") from ");
    dbg_str(loc.file().as_bytes()); dbg_str(b":"); dbg_dec(loc.line() as usize);
    dbg_str(b" phys_end="); dbg_hex(PHYS_END.load(Ordering::Relaxed));
    dbg_str(b"\n");
}

/// Report a link (`next`/`prev`) that cannot be a free block's address, and
/// halt: the list is already corrupt and every later step would fault
/// somewhere less informative.
#[cold]
fn report_bad_link(node: usize, order: usize, what: &[u8], val: usize) -> ! {
    dbg_str(b"[BUDDY] CORRUPT LINK: node="); dbg_hex(node);
    dbg_str(b" order="); dbg_dec(order);
    dbg_str(b" "); dbg_str(what); dbg_str(b"="); dbg_hex(val);
    dbg_str(b" phys_end="); dbg_hex(PHYS_END.load(Ordering::Relaxed));
    dbg_str(b" node[0..4]=");
    unsafe {
        let p = crate::phys_to_virt(node) as *const usize;
        for i in 0..4 { dbg_hex(*p.add(i)); dbg_str(b" "); }
    }
    dbg_str(b"\n");
    panic!("buddy free list corrupt");
}

/// A link is sane if it is the null sentinel or a page-aligned address
/// inside the RAM the allocator was given.
#[inline]
fn link_ok(val: usize) -> bool {
    val == 0 || (val & (PAGE_SIZE - 1) == 0 && val < PHYS_END.load(Ordering::Relaxed))
}
#[inline]
fn check_links(node: usize, order: usize, next: usize, prev: usize) {
    if !CHECKS { return; }
    if !link_ok(next) { report_bad_link(node, order, b"next", next); }
    if !link_ok(prev) { report_bad_link(node, order, b"prev", prev); }
}

// ── RAM ranges ───────────────────────────────────────────────────────────────
// Every `Available` region of the boot memory map, as handed to the allocator
// (adjacent regions coalesced). `is_ram` answers "could the allocator ever
// hand these frames to someone": a device mapping of such a range that holds
// no page reference is a use-after-free waiting to happen (a DRM token whose
// buffer was freed between the mmap ioctl and the page pin, L1.14), whereas
// MMIO/BAR apertures and the firmware framebuffer are never in this table.
const MAX_RAM_RANGES: usize = 256;
static RAM_RANGES: Mutex<([(usize, usize); MAX_RAM_RANGES], usize)> =
    Mutex::new(([(0, 0); MAX_RAM_RANGES], 0));

fn note_ram(start: usize, end: usize) {
    if start >= end { return; }
    let mut g = RAM_RANGES.lock();
    let (ref mut r, ref mut n) = *g;
    if *n > 0 && r[*n - 1].1 == start { r[*n - 1].1 = end; return; }
    if *n == MAX_RAM_RANGES {
        // Out of slots: widen the last entry (errs towards "RAM", i.e. refusing).
        r[*n - 1].1 = r[*n - 1].1.max(end);
        return;
    }
    r[*n] = (start, end);
    *n += 1;
}

/// True if any byte of `[phys, phys + len)` lies in RAM the allocator manages
/// (or may later be given). False for MMIO, BARs and firmware-owned memory.
pub fn is_ram(phys: usize, len: usize) -> bool {
    let end = phys.saturating_add(len.max(1));
    let g = RAM_RANGES.lock();
    g.0[..g.1].iter().any(|&(s, e)| phys < e && s < end)
}

/// /dev/mem STRICT_DEVMEM: true if the range touches RAM the allocator manages
/// or ANY firmware-described RAM (DT /memory, Limine usable/reclaimable/kernel),
/// including reserved holes inside it (armstub, memreserve, kernel, initrd).
pub fn is_devmem_ram(phys: usize, len: usize) -> bool {
    is_ram(phys, len) || boot::fw_ram_overlaps(phys as u64, len as u64)
}

/// One past the highest physical address the allocator manages.
pub fn phys_end() -> usize { PHYS_END.load(Ordering::Relaxed) }

/// Return total pages registered with the buddy allocator.
pub fn total_pages() -> usize { TOTAL_PAGES.load(Ordering::Relaxed) }
/// Mark/unmark `phys` as tracked by pageref. False: not covered (callers then
/// keep using the lock for everything).
pub fn track_set(phys: usize, on: bool) {
    let base = TRACK_PTR.load(Ordering::Relaxed);
    if base == 0 || !covered(phys) { return; }
    let pfn = phys / PAGE_SIZE;
    let w = unsafe { &*((base + (pfn / 64) * 8) as *const AtomicU64) };
    if on { w.fetch_or(1u64 << (pfn % 64), Ordering::AcqRel); }
    else { w.fetch_and(!(1u64 << (pfn % 64)), Ordering::AcqRel); }
}
/// True if the track bit of `phys` is definitely set (false when no bitmap covers it).
pub fn track_is_set(phys: usize) -> bool {
    let base = TRACK_PTR.load(Ordering::Relaxed);
    if base == 0 || !covered(phys) { return false; }
    let pfn = phys / PAGE_SIZE;
    let w = unsafe { &*((base + (pfn / 64) * 8) as *const AtomicU64) };
    w.load(Ordering::Acquire) & (1u64 << (pfn % 64)) != 0
}
/// True if `phys` MAY be tracked (set bit, or no bitmap covers it).
#[inline]
pub fn track_maybe(phys: usize) -> bool {
    let base = TRACK_PTR.load(Ordering::Relaxed);
    if base == 0 || !covered(phys) { return true; }
    let pfn = phys / PAGE_SIZE;
    let w = unsafe { &*((base + (pfn / 64) * 8) as *const AtomicU64) };
    w.load(Ordering::Acquire) & (1u64 << (pfn % 64)) != 0
}

/// Return approximate number of free pages.
pub fn free_pages()  -> usize { FREE_PAGES.load(Ordering::Relaxed) + pcp_pages() }

/// Pages the kernel keeps back from user-driven allocations (anonymous and
/// copy-on-write faults, page tables), like Linux's min watermark: 1/32 of
/// RAM, at least 8 MiB and at most 256 MiB (never more than a quarter of RAM).
/// Kernel-internal allocations (heap, kernel stacks, exit paths, the OOM
/// killer's own bookkeeping) may still use it, so the allocations a dying or
/// forking task needs keep succeeding while user memory is exhausted; the
/// kernel heap cannot fail soft (`Vec` aborts), the user side can.
pub fn reserve_pages() -> usize {
    (total_pages() / 32).clamp(2048, 65536).min(total_pages() / 4)
}

/// True when fewer than `reserve_pages() + extra` frames are free.
pub fn below_reserve(extra: usize) -> bool {
    free_pages() < reserve_pages() + extra
}

/// Has free memory reached the part of the reserve kept for allocations that cannot wait (its last quarter, about 1/128 of
/// RAM, like Linux's distance from the low to the min watermark)? The kernel heap takes no page for a caller that may sleep
/// from here on: it reclaims, waits for a victim of the OOM killer, and gets a page of this part only when that did not
/// help (`slab::slow_path`). Interrupts, code under a spin lock, kernel threads and nofail scopes take it at once.
#[inline]
pub fn kernel_low() -> bool {
    let min = reserve_pages() / 4;
    // The per-CPU lists are counted only when it matters.
    FREE_PAGES.load(Ordering::Relaxed) < min && free_pages() < min
}

static ADMIT_REFUSED: AtomicUsize = AtomicUsize::new(0);
/// How many fork/clone/thread creations were refused for lack of memory.
pub fn admit_refused() -> usize { ADMIT_REFUSED.load(Ordering::Relaxed) }

/// Admission test for work that allocates kernel memory on a user's behalf
/// (fork, clone, thread creation): true (and counted) when `extra` frames
/// beyond the reserve are not free, after giving back unmapped page cache.
pub fn refuse_for_memory(extra: usize) -> bool {
    let need = reserve_pages() + extra;
    if free_pages() >= need || give_back(need) { return false; }
    ADMIT_REFUSED.fetch_add(1, Ordering::Relaxed);
    true
}

/// Memory parked behind unacked kernel-VA shootdowns (kva ranges/frames, kstack slots, module pages) is released (with a
/// bounded wait) before a user allocation is refused or the OOM killer is reached.
fn drain_kernel_parked() { crate::kva::drain(true); crate::kstack::drain(true); crate::kmodwin::try_drain(); crate::vheap::purge(false); }

/// Memory that is free but for a late TLB flush, the kernel's and that of user unmaps: collect it, with a bounded wait.
pub fn drain_parked() { drain_kernel_parked(); drain_late(); }

/// The second step: what the first one only started or looked at, the freed heap blocks of scattered pages and late user unmaps.
fn drain_late() { crate::vheap::purge(true); crate::vmm::drain_deferred_pages(true); }

/// Fewer than `need` pages are free: give back what waits for a TLB flush and unmapped page cache. True when `need` are free
/// then. Other CPUs are waited for only if the rest was not enough.
fn give_back(need: usize) -> bool {
    drain_kernel_parked();
    crate::vmm::drain_deferred_pages(false);
    crate::pagecache::emergency_reclaim(need.min(4096));
    if free_pages() >= need { return true; }
    drain_late();
    free_pages() >= need
}

static USER_REFUSED: AtomicUsize = AtomicUsize::new(0);
/// How many user-driven allocations were refused by the reserve.
pub fn user_refused() -> usize { USER_REFUSED.load(Ordering::Relaxed) }

/// [`alloc`] for memory a user process drives (faults, page tables): refused
/// with `None` (silently) once it would dip into the reserve, after one
/// attempt to give back unmapped page-cache frames. The caller reports ENOMEM
/// or starts the OOM killer.
#[track_caller]
pub fn alloc_user(order: usize) -> Option<usize> {
    let need = reserve_pages() + (1usize << order);
    if free_pages() < need && !give_back(need) && !dying_may_take(1 << order) {
        USER_REFUSED.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    alloc(order)
}

/// A program being killed (the victim of the OOM killer, for one) that asks for `pages` in the middle of a system call has the
/// reserve down to its last quarter, like Linux's `oom_reserves_allowed`: it ends when it gets them, and until then its own
/// memory stays taken and another program would be stopped in its place.
#[cold]
fn dying_may_take(pages: usize) -> bool {
    if free_pages() < reserve_pages() / 4 + pages || !crate::slab::task_dying() { return false; }
    DYING_TOOK.fetch_add(pages, Ordering::Relaxed);
    true
}
static DYING_TOOK: AtomicUsize = AtomicUsize::new(0);
/// Pages of the reserve that tasks being killed took.
pub fn dying_took() -> usize { DYING_TOOK.load(Ordering::Relaxed) }

/// Could a user-driven fill of `pages` more frames finish without dipping into
/// the reserve, counting the page cache that can be given back? Asked before
/// and during a large all-or-nothing fill: one that cannot finish would take
/// every frame down to the reserve first, and another process's fault in that
/// window would start the OOM killer.
///
/// `reclaimable_pages` counts a cache page as mapped until a scan has looked at
/// it, so the cache of programs that have exited looks taken. Before saying no
/// the cache is therefore really reclaimed, in bounded steps with `go_on` (an
/// interrupt window; false = give up) between them, unless even all of its
/// clean pages would not be enough.
pub fn user_fill_fits(pages: usize, go_on: &mut dyn FnMut() -> bool) -> bool {
    let need = reserve_pages() + pages;
    let fits = || free_pages() + crate::pagecache::reclaimable_pages() >= need;
    fits() || reclaim_until(need, fits, go_on)
}

/// Make `pages` frames free above the reserve for a fill that [`user_fill_fits`] let in. That one only counts the cache;
/// the background reclaim of another CPU may hold it just when [`alloc_user`] wants a page of it.
pub fn user_fill_free(pages: usize, go_on: &mut dyn FnMut() -> bool) -> bool {
    let need = reserve_pages() + pages;
    let free = || free_pages() >= need;
    free() || reclaim_until(need, free, go_on)
}

/// Reclaim page cache until `enough`. False: `go_on` said stop, all clean pages together would not do, or two sweeps over
/// the whole cache, with the late TLB flushes collected before each, gave nothing. This waits for the cache's lock (callers
/// may sleep and hold no lock): `emergency_reclaim` answers 0 as well when another CPU has the cache.
fn reclaim_until(need: usize, enough: impl Fn() -> bool, go_on: &mut dyn FnMut() -> bool) -> bool {
    use crate::pagecache as pc;
    const STEP: usize = 1 << 14; // cache entries looked at between two calls of `go_on`
    // A referenced page is spared once: a sweep passes every page twice.
    let sweep = || 2 * pc::cached_pages() + STEP;
    drain_parked();
    let (mut left, mut second) = (sweep(), false);
    while !enough() {
        let free = free_pages();
        if free + pc::cached_pages().saturating_sub(pc::dirty_pages()) < need { return false; }
        let freed = pc::reclaim_scan(need.saturating_sub(free).clamp(1, 4096), STEP);
        if !go_on() { return false; }
        if freed != 0 {
            (left, second) = (sweep(), false);
        } else if left > STEP {
            left -= STEP;
        } else if second {
            return enough();
        } else {
            drain_parked();
            (left, second) = (sweep(), true);
        }
    }
    true
}

/// How many of `want` frames a user-driven bulk fill (page-cache run) may take
/// without dipping into the reserve: `want` when `free >= reserve + want` (one
/// load and compare), otherwise after one reclaim attempt whatever surplus
/// remains, 0 (counted in `user_refused`) when there is none.
/// Invariant: user-driven frame sources (anon/COW faults, page tables, page
/// cache fills, tmpfs/memfd/shmem pages) never take free memory below
/// `reserve_pages()`; only kernel-internal and exit paths may.
pub fn user_budget(want: usize) -> usize {
    let res = reserve_pages();
    let free = free_pages();
    if free >= res + want { return want; }
    give_back(res + want);
    let free = free_pages();
    if free > res { return (free - res).min(want); }
    if dying_may_take(1) { return 1; }
    USER_REFUSED.fetch_add(1, Ordering::Relaxed);
    0
}

/// A free list for one order level.
///
/// Doubly-linked: each free block stores its own `next` pointer at byte
/// offset 0, `prev` pointer at byte offset 8 and its order at byte offset 16
/// (accessed via the HHDM). This gives O(1) removal of an arbitrary node,
/// which `free()` needs to unlink a buddy from the middle of its list when
/// coalescing. `0` is never a valid block address (`init_from_map` keeps
/// everything below `LOW_RESERVED_END` out of the pool) so it doubles as
/// the "no link" sentinel, matching the convention the allocator already
/// used before coalescing.
struct FreeList {
    head: Option<usize>, // physical address of first free block
}

impl FreeList {
    const fn empty() -> Self { Self { head: None } }
}

static FREE_LISTS: Mutex<[FreeList; MAX_ORDER]> = Mutex::new([const { FreeList::empty() }; MAX_ORDER]);

/// One bit per physical page: set while that page is the head of a block on
/// a free list. This is what lets `free()` answer "is my buddy free, and at
/// my order?" in O(1) (the order is then read from the node itself, which
/// the bit guarantees is free memory and so holds real link data). Without
/// it the coalesce check was a walk of the whole order-0 list per page
/// freed — fine on a fresh boot (one block), but fork's eager copies
/// fragment RAM fast (2,285 order-0 blocks after 40 fork+exec cycles) and
/// the exec-time teardown of a forked child went from 50 ms to seconds,
/// growing with uptime.
///
/// Sized at `init_from_map` time to cover every physical address up to the
/// highest usable page, so `try_remove` always takes the O(1) path. (It was a
/// static 16 GiB array once; on a 16.86 GiB machine every free above 16 GiB
/// fell back to a linear list walk under `FREE_LISTS` with IRQs off, and a
/// Firefox exit wedged cpu0 for 32+ s.) The array lives in a page range carved
/// out of the first usable region that fits it (1 bit per 4 KiB page, i.e.
/// 1/32768 of RAM: 540 KiB at 16.9 GiB) and is excluded from the free pool via
/// `overlaps_reserved`. Addresses at or above `COVER_END` (only possible if the
/// carve failed) fall back to the list walk, so coverage is a speed bound, not
/// a correctness one. Accessed only with `FREE_LISTS` held.
static FREE_HEAD_PTR: AtomicUsize = AtomicUsize::new(0); // virtual address of the u64 array
/// One bit per physical page, set while `pageref` tracks the frame (it has
/// more than one owner). Lets the single-owner free path skip pageref's lock.
static TRACK_PTR: AtomicUsize = AtomicUsize::new(0);
/// One bit per physical page, set while the frame sits on a per-CPU list
/// (`pcp`). Lets `free` refuse a double free of a pcp-held frame, which the
/// free-head bit does not see.
static PCPBIT_PTR: AtomicUsize = AtomicUsize::new(0);
static COVER_END: AtomicUsize = AtomicUsize::new(0);     // bytes of phys space covered, from 0
static BITMAP_PHYS: AtomicUsize = AtomicUsize::new(0);   // carved [start, end)
static BITMAP_PHYS_END: AtomicUsize = AtomicUsize::new(0);

#[inline] fn covered(addr: usize) -> bool { addr < COVER_END.load(Ordering::Relaxed) }
/// Caller holds `FREE_LISTS`.
#[inline] unsafe fn head_bit_set(addr: usize, v: bool) {
    if !covered(addr) { return; }
    let page = addr / PAGE_SIZE;
    let w = &mut *(FREE_HEAD_PTR.load(Ordering::Relaxed) as *mut u64).add(page / 64);
    if v { *w |= 1 << (page % 64); } else { *w &= !(1 << (page % 64)); }
}
/// Caller holds `FREE_LISTS`. Only meaningful for `covered` addresses.
#[inline] unsafe fn head_bit(addr: usize) -> bool {
    let page = addr / PAGE_SIZE;
    *(FREE_HEAD_PTR.load(Ordering::Relaxed) as *const u64).add(page / 64) & (1 << (page % 64)) != 0
}

unsafe fn node_next(addr: usize) -> usize { *(crate::phys_to_virt(addr) as *const usize) }
unsafe fn node_set_next(addr: usize, v: usize) { *(crate::phys_to_virt(addr) as *mut usize) = v; }
unsafe fn node_prev(addr: usize) -> usize { *((crate::phys_to_virt(addr) + 8) as *const usize) }
unsafe fn node_set_prev(addr: usize, v: usize) { *((crate::phys_to_virt(addr) + 8) as *mut usize) = v; }
unsafe fn node_order(addr: usize) -> usize { *((crate::phys_to_virt(addr) + 16) as *const usize) }
unsafe fn node_set_order(addr: usize, v: usize) { *((crate::phys_to_virt(addr) + 16) as *mut usize) = v; }

/// Push `addr` onto the head of `lists[order]`.
fn push_front(lists: &mut [FreeList; MAX_ORDER], order: usize, addr: usize) {
    let old_head = lists[order].head;
    unsafe {
        node_set_next(addr, old_head.unwrap_or(0));
        node_set_prev(addr, 0);
        node_set_order(addr, order);
        if let Some(h) = old_head { node_set_prev(h, addr); }
        head_bit_set(addr, true);
    }
    lists[order].head = Some(addr);
}

/// Unlink `addr`, known to be on `lists[order]`, in O(1) via its own links.
fn unlink(lists: &mut [FreeList; MAX_ORDER], order: usize, addr: usize) {
    unsafe {
        let next = node_next(addr);
        let prev = node_prev(addr);
        check_links(addr, order, next, prev);
        if prev != 0 {
            node_set_next(prev, next);
        } else {
            lists[order].head = if next == 0 { None } else { Some(next) };
        }
        if next != 0 { node_set_prev(next, prev); }
        head_bit_set(addr, false);
    }
}

/// If `target` is the head of a free block of exactly `order`, unlink and
/// remove it. O(1) through the bitmap where it covers `target`; otherwise a
/// walk of `lists[order]`.
///
/// Safe to walk: every node visited here is, by definition, already-free
/// memory holding real next/prev link data (never arbitrary or allocated
/// memory), since the only way an address gets onto this list is via
/// `push_front`.
fn try_remove(lists: &mut [FreeList; MAX_ORDER], order: usize, target: usize) -> bool {
    if covered(target) {
        unsafe {
            if !head_bit(target) || node_order(target) != order { return false; }
        }
        unlink(lists, order, target);
        return true;
    }
    let mut cur = lists[order].head;
    while let Some(addr) = cur {
        let next = unsafe { node_next(addr) };
        check_links(addr, order, next, 0);
        if addr == target {
            unlink(lists, order, addr);
            return true;
        }
        cur = if next == 0 { None } else { Some(next) };
    }
    false
}

/// Physical [start, end) ranges that must never be handed out by the allocator
/// (kernel image, page tables, initrd, …). Limine marks these reserved in its
/// memory map; on direct boot the DTB map calls all RAM available, so the
/// kernel registers them explicitly via `reserve_range` before `init_from_map`.
const MAX_RESERVED: usize = 64;
/// `reserve_range` calls that found no free slot (the range was NOT
/// reserved). Printed by `init_from_map`; must stay 0.
static RESERVE_OVERFLOW: AtomicUsize = AtomicUsize::new(0);
static RESERVED: Mutex<[(usize, usize); MAX_RESERVED]> =
    Mutex::new([(0, 0); MAX_RESERVED]);
/// Lock-free mirror of `RESERVED` for the free path (`overlaps_reserved` runs
/// on every free; taking the RESERVED lock there made every page free a
/// second global lock). Written only under the `RESERVED` lock; `RES_N` is
/// the highest slot ever used + 1.
static RES_S: [AtomicUsize; MAX_RESERVED] = [const { AtomicUsize::new(0) }; MAX_RESERVED];
static RES_E: [AtomicUsize; MAX_RESERVED] = [const { AtomicUsize::new(0) }; MAX_RESERVED];
static RES_N: AtomicUsize = AtomicUsize::new(0);

/// Record a physical [start, end) range to exclude from the free pool.
/// Must be called before `init_from_map`.
pub fn reserve_range(start: usize, end: usize) {
    if start >= end { return; }
    let mut r = RESERVED.lock();
    for (i, slot) in r.iter_mut().enumerate() {
        if slot.0 == slot.1 { // empty slot
            *slot = (leandros_lib::align_down(start, PAGE_SIZE),
                     end.checked_add(PAGE_SIZE - 1).map_or(usize::MAX & !(PAGE_SIZE - 1),
                                                           |e| e & !(PAGE_SIZE - 1)));
            RES_S[i].store(slot.0, Ordering::Relaxed);
            RES_E[i].store(slot.1, Ordering::Release);
            if RES_N.load(Ordering::Relaxed) < i + 1 { RES_N.store(i + 1, Ordering::Release); }
            return;
        }
    }
    drop(r);
    RESERVE_OVERFLOW.fetch_add(1, Ordering::Relaxed);
    dbg_str(b"[BUDDY] WARNING: reserve_range table full, NOT reserved: ");
    dbg_hex(start); dbg_str(b"-"); dbg_hex(end); dbg_str(b"\n");
}

/// Undo a [`reserve_range`] of exactly `[start, end)` after `init_from_map`
/// and give its pages to the allocator (a boot hand-over buffer the kernel
/// has finished reading). The range must lie in Available RAM of the map
/// `init_from_map` saw. Returns the pages freed (0: no such reservation).
pub fn release_reserved(start: usize, end: usize) -> usize {
    let s = leandros_lib::align_down(start, PAGE_SIZE);
    let e = match end.checked_add(PAGE_SIZE - 1) { Some(v) => v & !(PAGE_SIZE - 1), None => return 0 };
    {
        let mut r = RESERVED.lock();
        let Some(i) = r.iter().position(|x| x.0 == s && x.1 == e && s != e) else { return 0 };
        r[i] = (0, 0);
        // E first, S last: a reader that sees S == 0 then also sees E == 0.
        RES_E[i].store(0, Ordering::Release);
        RES_S[i].store(0, Ordering::Release);
    }
    let mut a = s.max(LOW_RESERVED_END);
    let mut n = 0;
    while a < e {
        if !overlaps_reserved(a, PAGE_SIZE) { free(a, 0); n += 1; }
        a += PAGE_SIZE;
    }
    n
}

/// Give the pages of `[start, end)` to the allocator that `init_from_map`
/// never saw as RAM (a hole in the boot map the kernel has since proven is
/// free, e.g. the kexec boot FDT block). Pages overlapping a reservation are
/// skipped. Returns the pages freed. The caller guarantees the range was not
/// in the map's Available set (no double free).
pub fn add_free_range(start: usize, end: usize) -> usize {
    let mut a = leandros_lib::align_down(start, PAGE_SIZE).max(LOW_RESERVED_END);
    let e = end & !(PAGE_SIZE - 1);
    let mut n = 0;
    while a < e {
        if !overlaps_reserved(a, PAGE_SIZE) { free(a, 0); n += 1; }
        a += PAGE_SIZE;
    }
    n
}

/// Progress lines from `init_from_map` (and `mm::init_with_map`), for the
/// early framebuffer text dump (`earlyfb.memmap=1`): a hang in the middle of
/// memory-manager init then shows on a photo which region it was in.
static VERBOSE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
pub fn set_verbose(on: bool) { VERBOSE.store(on, Ordering::Relaxed); }
pub(crate) fn verbose() -> bool { VERBOSE.load(Ordering::Relaxed) }

/// One past the last byte of `r`, page-aligned down, saturating (never wraps
/// even for a map entry that reaches the top of the address space).
#[inline]
fn region_end(r: &boot::MemoryRegion) -> usize {
    leandros_lib::align_down(r.base.saturating_add(r.length).min(usize::MAX as u64) as usize, PAGE_SIZE)
}
#[inline]
fn region_start(r: &boot::MemoryRegion) -> usize {
    (r.base as usize).checked_add(PAGE_SIZE - 1).map_or(usize::MAX & !(PAGE_SIZE - 1), |v| v & !(PAGE_SIZE - 1))
}

/// True if the page-aligned block [addr, addr + size) touches any reserved range.
fn overlaps_reserved(addr: usize, size: usize) -> bool {
    let (bs, be) = (BITMAP_PHYS.load(Ordering::Relaxed), BITMAP_PHYS_END.load(Ordering::Relaxed));
    if bs != be && addr < be && bs < addr + size { return true; }
    let n = RES_N.load(Ordering::Acquire);
    for i in 0..n {
        // Torn-read guard: release_reserved zeroes E first, then S; a new
        // reservation writes S then E. Read S, E, S again and retry on a
        // mismatch, so a pair from two different reservations is never used.
        let (mut s, mut e);
        loop {
            s = RES_S[i].load(Ordering::Acquire);
            e = RES_E[i].load(Ordering::Acquire);
            if RES_S[i].load(Ordering::Acquire) == s { break; }
        }
        if s == e { continue; }
        if addr < e && s < addr + size { return true; }
    }
    false
}

/// Physical memory below this is never handed to the allocator, whatever
/// the memory map says about it.
///
/// Page 0 first: the free lists are intrusive and use address 0 as their
/// "no link" sentinel (`push_front`, `unlink`), and `alloc` returning 0 reads
/// as failure to half its callers. The x86-64 UEFI map from OVMF lists
/// `[0, 0x87000)` as usable, so before this `init_from_map` put a 512 KiB
/// block *at address 0* on the order-7 list: the block behind it became
/// unreachable the first time anything was pushed in front of it (its `next`
/// was written as 0 = end of list), its buddy-coalescing state went stale
/// with it, and the frame the allocator did hand out as "0" was reported as
/// an out-of-memory failure. The rest of the first MiB is the AP startup
/// trampoline at 0x7000 (`arch/x86_64/src/smp.rs`), which the buddy must not
/// hand out from under a SIPI, plus real-mode firmware structures. Linux
/// reserves the same megabyte for the same reasons.
const LOW_RESERVED_END: usize = 1 << 20;

/// Size and place the free-head bitmap (see `FREE_HEAD_PTR`). Must run before
/// any `free`.
fn setup_free_head_bitmap(regions: &[boot::MemoryRegion]) {
    let mut top = 0usize;
    for r in regions {
        if r.kind != boot::MemoryType::Available { continue; }
        let end = region_end(r);
        if end > top { top = end; }
    }
    let pages = top / PAGE_SIZE;
    let one = leandros_lib::align_up(pages.div_ceil(64) * 8, PAGE_SIZE);
    // Three bitmaps in one carve: free heads, pageref's "shared" bits, pcp-held frames.
    let bytes = one * 3;
    if one == 0 { return; }
    // First region (lowest address, at or above 1 MiB) that fits. A top-down
    // placement was tried in lane fbmm and faulted on the HP with Fast Boot
    // OFF: the bootloader's HHDM did not map the top of RAM there (the
    // kernel now drops unmapped usable ranges from the map before mm init,
    // see `hhdm_holes` in kernel/src/main.rs), and the low placement is the
    // one every machine has booted with.
    for r in regions {
        if r.kind != boot::MemoryType::Available { continue; }
        let end = region_end(r);
        let start = region_start(r).max(LOW_RESERVED_END);
        if start >= end || end - start < bytes { continue; }
        let mut cand = start;
        // Step past any explicitly reserved range (kernel image, initrd, ...).
        loop {
            let mut bumped = false;
            {
                let rs = RESERVED.lock();
                for &(s, e) in rs.iter() {
                    if s != e && cand < e && s < cand + bytes { cand = e; bumped = true; }
                }
            }
            if !bumped || cand >= end { break; }
        }
        if cand.saturating_add(bytes) > end { continue; }
        if verbose() {
            dbg_str(b"[mm] free-head bitmap: "); dbg_hex(cand); dbg_str(b"+"); dbg_hex(bytes);
            dbg_str(b" covers 0-"); dbg_hex(top); dbg_str(b"\n");
        }
        unsafe { core::ptr::write_bytes(crate::phys_to_virt(cand) as *mut u8, 0, bytes); }
        BITMAP_PHYS.store(cand, Ordering::Relaxed);
        BITMAP_PHYS_END.store(cand + bytes, Ordering::Relaxed);
        FREE_HEAD_PTR.store(crate::phys_to_virt(cand) as usize, Ordering::Relaxed);
        TRACK_PTR.store(crate::phys_to_virt(cand + one) as usize, Ordering::Relaxed);
        PCPBIT_PTR.store(crate::phys_to_virt(cand + 2 * one) as usize, Ordering::Relaxed);
        COVER_END.store(top, Ordering::Relaxed);
        return;
    }
    dbg_str(b"[buddy] WARNING: no region fits the free-head bitmap; coalescing is O(n)\n");
}

/// Initialise the buddy allocator from the boot memory map.
pub fn init_from_map(regions: &[boot::MemoryRegion]) {
    if RESERVE_OVERFLOW.load(Ordering::Relaxed) != 0 {
        dbg_str(b"[BUDDY] WARNING: "); dbg_dec(RESERVE_OVERFLOW.load(Ordering::Relaxed));
        dbg_str(b" reserve_range call(s) were dropped (table full)\n");
    }
    setup_free_head_bitmap(regions);
    let v = verbose();
    for (i, region) in regions.iter().enumerate() {
        if region.kind != boot::MemoryType::Available { continue; }

        // Use all available RAM. Limine marks kernel/modules as reserved.
        let start = region_start(region).max(LOW_RESERVED_END);
        let end = region_end(region);

        if start >= end { continue; }
        if v {
            dbg_str(b"[mm] free #"); dbg_dec(i); dbg_str(b" "); dbg_hex(start);
            dbg_str(b"-"); dbg_hex(end); dbg_str(b"\n");
        }
        if end > PHYS_END.load(Ordering::Relaxed) { PHYS_END.store(end, Ordering::Relaxed); }
        note_ram(region_start(region), end);

        // Walk from start to end, releasing the largest aligned block each time.
        let mut addr = start;
        while addr < end {
            // Skip pages that fall inside a reserved range.
            if overlaps_reserved(addr, PAGE_SIZE) {
                addr += PAGE_SIZE;
                continue;
            }
            let remaining_pages = (end - addr) / PAGE_SIZE;
            let max_order = usize::min(MAX_ORDER - 1,
                (usize::BITS - 1 - remaining_pages.leading_zeros()) as usize);
            // Also constrain by alignment.
            let align_order = (addr / PAGE_SIZE).trailing_zeros() as usize;
            let mut order = usize::min(max_order, usize::min(align_order, MAX_ORDER - 1));
            // Shrink the block until it no longer spans a reserved range.
            while order > 0 && overlaps_reserved(addr, PAGE_SIZE << order) {
                order -= 1;
            }
            free(addr, order);
            addr += PAGE_SIZE << order;
        }
    }
    // Snapshot total = free pages right after init (before any allocations).
    TOTAL_PAGES.store(FREE_PAGES.load(Ordering::Relaxed), Ordering::Relaxed);
    if v {
        dbg_str(b"[mm] buddy: "); dbg_dec(FREE_PAGES.load(Ordering::Relaxed));
        dbg_str(b" pages free, phys_end "); dbg_hex(PHYS_END.load(Ordering::Relaxed)); dbg_str(b"\n");
    }
}

// ── Per-call-site accounting ─────────────────────────────────────────────────
//
// Every block `alloc` hands out is charged to the source location that asked
// for it (`#[track_caller]`, so a helper that wants its own callers charged
// instead marks itself `#[track_caller]` too). A one-byte tag per physical
// page remembers which site owns it, so `free` — which may release a block in
// different pieces than it was allocated in — credits the right site page by
// page. `/proc/kmemstat` prints the live pages per site; a site whose count
// only ever grows across identical workloads is a leak, and its file:line
// names the allocation.
//
// Cost: a hashed probe of a 255-entry table and one byte store per page on
// alloc, one byte load per page on free; no lock beyond the atomics.

const SITE_SLOTS: usize = 256;
/// `&'static Location` of the site, as an address; 0 = empty slot. Slot 0 is
/// reserved for "untagged" (allocated before the tag array existed, or the
/// table was full).
static SITE_KEY: [AtomicUsize; SITE_SLOTS] = [const { AtomicUsize::new(0) }; SITE_SLOTS];
/// Live pages charged to the site. Signed: slot 0 goes negative when pages
/// allocated before `init_site_tags` are freed.
static SITE_PAGES: [core::sync::atomic::AtomicIsize; SITE_SLOTS] =
    [const { core::sync::atomic::AtomicIsize::new(0) }; SITE_SLOTS];
/// Peak of `SITE_PAGES`, for "what did it cost at worst".
static SITE_PEAK: [core::sync::atomic::AtomicIsize; SITE_SLOTS] =
    [const { core::sync::atomic::AtomicIsize::new(0) }; SITE_SLOTS];
/// Base of the per-page tag array (HHDM virtual address), 0 until set up.
static TAGS: AtomicUsize = AtomicUsize::new(0);
/// Number of pages the tag array covers (from physical address 0).
static TAG_PAGES: AtomicUsize = AtomicUsize::new(0);

fn site_slot(loc: &'static core::panic::Location<'static>) -> usize {
    let key = loc as *const _ as usize;
    let mut i = (key >> 3).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56; // 0..=255
    for _ in 0..SITE_SLOTS {
        if i == 0 { i = 1; }
        let k = SITE_KEY[i].load(Ordering::Relaxed);
        if k == key { return i; }
        if k == 0 {
            match SITE_KEY[i].compare_exchange(0, key, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return i,
                Err(k2) if k2 == key => return i,
                Err(_) => {}
            }
        }
        i = (i + 1) % SITE_SLOTS;
    }
    0
}

fn charge(slot: usize, pages: isize) {
    let now = SITE_PAGES[slot].fetch_add(pages, Ordering::Relaxed) + pages;
    if pages > 0 && now > SITE_PEAK[slot].load(Ordering::Relaxed) {
        SITE_PEAK[slot].store(now, Ordering::Relaxed);
    }
}

fn tag_block(addr: usize, order: usize, slot: u8) {
    let tags = TAGS.load(Ordering::Relaxed);
    if tags == 0 { return; }
    let first = addr / PAGE_SIZE;
    let n = TAG_PAGES.load(Ordering::Relaxed);
    let last = (first + (1usize << order)).min(n);
    for pfn in first..last {
        unsafe { *((tags + pfn) as *mut u8) = slot; }
    }
}

/// Credit every page of [addr, addr + 2^order) back to the site that owns it.
fn untag_block(addr: usize, order: usize) {
    let tags = TAGS.load(Ordering::Relaxed);
    if tags == 0 { return; }
    let first = addr / PAGE_SIZE;
    let n = TAG_PAGES.load(Ordering::Relaxed);
    let last = (first + (1usize << order)).min(n);
    // Runs of the same tag are credited in one atomic op.
    let mut run_tag = 0u8; let mut run_len = 0isize;
    for pfn in first..last {
        let t = unsafe { core::ptr::replace((tags + pfn) as *mut u8, 0) };
        if t != run_tag && run_len != 0 { charge(run_tag as usize, -run_len); run_len = 0; }
        run_tag = t; run_len += 1;
    }
    if run_len != 0 { charge(run_tag as usize, -run_len); }
}

/// Set up the per-page site tags. Called once, right after `init_from_map`;
/// allocations before this are untagged (slot 0).
pub fn init_site_tags() {
    let n = PHYS_END.load(Ordering::Relaxed) / PAGE_SIZE;
    if n == 0 { return; }
    let pages = (n + PAGE_SIZE - 1) / PAGE_SIZE;
    let mut order = 0; while (1usize << order) < pages { order += 1; }
    let phys = match alloc_untracked(order) { Some(p) => p, None => return };
    if verbose() { dbg_str(b"[mm] site tags: "); dbg_hex(phys); dbg_str(b"+"); dbg_hex(n); dbg_str(b"\n"); }
    let virt = crate::phys_to_virt(phys);
    unsafe { core::ptr::write_bytes(virt as *mut u8, 0, n); }
    TAG_PAGES.store(n, Ordering::Relaxed);
    TAGS.store(virt, Ordering::Release);
}

/// Walk the site table: `emit(file, line, live_pages, peak_pages)` for every
/// site that has ever allocated (slot 0 is reported with file "untagged").
pub fn site_census(emit: &mut dyn FnMut(&str, u32, isize, isize)) {
    emit("untagged", 0, SITE_PAGES[0].load(Ordering::Relaxed), SITE_PEAK[0].load(Ordering::Relaxed));
    for i in 1..SITE_SLOTS {
        let k = SITE_KEY[i].load(Ordering::Relaxed);
        if k == 0 { continue; }
        let loc = unsafe { &*(k as *const core::panic::Location<'static>) };
        emit(loc.file(), loc.line(), SITE_PAGES[i].load(Ordering::Relaxed),
             SITE_PEAK[i].load(Ordering::Relaxed));
    }
}

/// Log a failed allocation: the first few, then every power of two. The allocator slow path retries every
/// millisecond for up to 10 s, and one line is ~4 ms of a 115200-baud console.
#[cold]
fn note_failed() {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 8 || n.is_power_of_two() { dbg_str(b"[BUDDY] Allocation failed! Out of memory.\n"); }
}

/// Allocate 2^order contiguous physical pages, charged to the caller's
/// source location (see "Per-call-site accounting"). Returns physical
/// address or None.
#[track_caller]
pub fn alloc(order: usize) -> Option<usize> {
    if crate::kfail::fail_order(order) { return None; }
    let loc = core::panic::Location::caller();
    let addr = match alloc_untracked(order).or_else(|| { pcp_drain_all(); alloc_untracked(order) })
        // Kernel stacks behind a flush that is complete by now: no wait, no heap, try-locks only.
        .or_else(|| { if crate::kstack::try_drain() { alloc_untracked(order) } else { None } })
    {
        Some(a) => a,
        None => {
            // Out of blocks of this order: give back page-cache frames no one
            // maps and try once more (try-locks only; see
            // `pagecache::emergency_reclaim`). Order-0 frames coalesce, so a
            // few times the request is asked for.
            if crate::pagecache::emergency_reclaim((4usize << order).max(64)) == 0 {
                note_failed();
                return None;
            }
            match alloc_untracked(order) {
                Some(a) => a,
                None => { note_failed(); return None; }
            }
        }
    };
    if TAGS.load(Ordering::Relaxed) != 0 {
        let slot = site_slot(loc);
        charge(slot, 1isize << order);
        tag_block(addr, order, slot as u8);
    }
    Some(addr)
}

/// [`alloc`] that leaves the page cache alone and prints nothing when RAM is
/// short: for opportunistic multi-page allocations (readahead buffers) that
/// fall back to a smaller order.
#[track_caller]
pub fn try_alloc(order: usize) -> Option<usize> {
    let loc = core::panic::Location::caller();
    let addr = match alloc_untracked(order) {
        Some(a) => a,
        // Also for a single page: the last ones may be in another CPU's list.
        None => { pcp_drain_all(); alloc_untracked(order)? }
    };
    if TAGS.load(Ordering::Relaxed) != 0 {
        let slot = site_slot(loc);
        charge(slot, 1isize << order);
        tag_block(addr, order, slot as u8);
    }
    Some(addr)
}

/// [`try_alloc`] that never drains the per-CPU lists: for opportunistic
/// allocations (fault-around) where failure just means a smaller order.
#[track_caller]
pub fn try_alloc_nodrain(order: usize) -> Option<usize> {
    let loc = core::panic::Location::caller();
    let addr = alloc_untracked(order)?;
    if TAGS.load(Ordering::Relaxed) != 0 {
        let slot = site_slot(loc);
        charge(slot, 1isize << order);
        tag_block(addr, order, slot as u8);
    }
    Some(addr)
}

/// Allocate 2^order contiguous pages that end at or below physical address
/// `limit` — DMA memory for devices that address only part of RAM (an xHCI
/// controller with AC64=0 reaches only the low 4 GiB). Walks the free lists
/// rather than retrying `alloc`, which hands out high memory first and could
/// return nothing but unreachable blocks for a long time. Slow (a list
/// walk under the allocator lock); meant for rare, long-lived buffers.
#[track_caller]
pub fn alloc_below(order: usize, limit: usize) -> Option<usize> {
    let loc = core::panic::Location::caller();
    let addr = match alloc_below_untracked(order, limit) {
        Some(a) => a,
        None => { pcp_drain_all(); alloc_below_untracked(order, limit)? }
    };
    if TAGS.load(Ordering::Relaxed) != 0 {
        let slot = site_slot(loc);
        charge(slot, 1isize << order);
        tag_block(addr, order, slot as u8);
    }
    Some(addr)
}

fn alloc_below_untracked(order: usize, limit: usize) -> Option<usize> {
    if order >= MAX_ORDER { return None; }
    let size = PAGE_SIZE << order;
    let mut lists = crate::lockprof::lock(&FREE_LISTS, crate::lockprof::FREE_LISTS);
    for o in order..MAX_ORDER {
        let mut cur = lists[o].head;
        while let Some(addr) = cur {
            let next = unsafe { node_next(addr) };
            check_links(addr, o, next, 0);
            // The block is split keeping its lowest 2^order pages, so only
            // those have to fit under the limit.
            if addr + size <= limit {
                unlink(&mut lists, o, addr);
                for split in (order..o).rev() {
                    push_front(&mut lists, split, addr + (PAGE_SIZE << split));
                }
                FREE_PAGES.fetch_sub(1 << order, Ordering::Relaxed);
                return Some(addr);
            }
            cur = if next == 0 { None } else { Some(next) };
        }
    }
    None
}

fn alloc_untracked(order: usize) -> Option<usize> {
    if order >= MAX_ORDER { return None; }
    if order == 0 {
        if let Some(a) = pcp_alloc() { return Some(a); }
    }
    let mut lists = crate::lockprof::lock(&FREE_LISTS, crate::lockprof::FREE_LISTS);
    alloc_locked(&mut lists, order)
}

/// Pop a 2^order block with the free-list lock held.
fn alloc_locked(lists: &mut [FreeList; MAX_ORDER], order: usize) -> Option<usize> {
    // Walk up from requested order looking for a free block.
    for o in order..MAX_ORDER {
        if let Some(addr) = lists[o].head.take() {
            // Pop from head: the new head (if any) becomes the list head
            // with no predecessor.
            unsafe {
                let next_val = node_next(addr);
                check_links(addr, o, next_val, 0);
                if next_val != 0 {
                    node_set_prev(next_val, 0);
                    lists[o].head = Some(next_val);
                } else {
                    lists[o].head = None;
                }
                head_bit_set(addr, false);
            }

            // Split excess blocks back down, pushing each buddy half onto
            // its own order's free list.
            for split in (order..o).rev() {
                let buddy = addr + (PAGE_SIZE << split);
                push_front(lists, split, buddy);
            }
            FREE_PAGES.fetch_sub(1 << order, Ordering::Relaxed);
            return Some(addr);
        }
    }
    None
}

// ── Per-CPU order-0 page lists (pcp) ─────────────────────────────────────────
//
// Order-0 allocations and frees (page faults, munmap, exit) used to take the
// one global free-list lock per page. Each CPU now keeps up to `PCP_HIGH`
// free pages; it refills `PCP_BATCH` at a time from the buddy lists and
// drains `PCP_BATCH` back (with coalescing) when full, so the global lock is
// taken once per batch. A slot is guarded by its own `busy` flag, taken with
// a try-lock: an interrupt that allocates while the interrupted code holds
// the slot, or a thread that migrated mid-operation, simply uses the global
// path. Pages held here are counted by `free_pages()`; a failed allocation
// drains every CPU's list (`pcp_drain_all`) before giving up.

extern "C" { fn arch_cpu_id() -> usize; }

#[inline]
fn pcpbit_word(phys: usize) -> Option<&'static AtomicU64> {
    let base = PCPBIT_PTR.load(Ordering::Relaxed);
    if base == 0 || !covered(phys) { return None; }
    Some(unsafe { &*((base + (phys / PAGE_SIZE / 64) * 8) as *const AtomicU64) })
}
#[inline]
fn pcpbit_set(phys: usize, on: bool) {
    if let Some(w) = pcpbit_word(phys) {
        let m = 1u64 << (phys / PAGE_SIZE % 64);
        if on { w.fetch_or(m, Ordering::AcqRel); } else { w.fetch_and(!m, Ordering::AcqRel); }
    }
}
/// Atomically set the pcp bit of `phys`; true if it was already set (another
/// free of the same frame, or the frame is parked on a pcp list).
#[inline]
fn pcpbit_try_claim(phys: usize) -> bool {
    match pcpbit_word(phys) {
        Some(w) => { let m = 1u64 << (phys / PAGE_SIZE % 64); w.fetch_or(m, Ordering::AcqRel) & m != 0 }
        None => false,
    }
}
/// True if any frame of the order-`order` block at `addr` is parked on a pcp list.
fn block_has_pcp_frame(addr: usize, order: usize) -> bool {
    if !covered(addr) { return false; }
    (0..1usize << order).any(|i| pcpbit_test(addr + i * PAGE_SIZE))
}
/// True if `phys` is currently parked on a per-CPU list.
#[inline]
fn pcpbit_test(phys: usize) -> bool {
    pcpbit_word(phys).is_some_and(|w| w.load(Ordering::Acquire) & (1u64 << (phys / PAGE_SIZE % 64)) != 0)
}

/// True if the frame at `phys` is free right now: parked on a per-CPU list or inside a free block.
/// Unlike a difference of two `free_pages()` readings this is not disturbed by other CPUs, but the
/// frame may be handed out again at once: only `true` is a fact about an earlier free. For tests.
pub fn frame_is_free(phys: usize) -> bool {
    if !covered(phys) { return false; }
    let _lists = crate::lockprof::lock(&FREE_LISTS, crate::lockprof::FREE_LISTS);
    if pcpbit_test(phys) { return true; }
    (0..MAX_ORDER).any(|o| {
        let base = phys & !((PAGE_SIZE << o) - 1);
        // SAFETY: `base` is covered (not above `phys`), the lists are locked, and a set head bit means
        // that `base` is a free block, which holds its node.
        unsafe { head_bit(base) && node_order(base) >= o }
    })
}

const PCP_CPUS: usize = 64;
const PCP_HIGH: usize = 64;
const PCP_BATCH: usize = 32;

#[repr(align(128))]
struct Pcp {
    busy: core::sync::atomic::AtomicBool,
    n: AtomicUsize,
    pages: core::cell::UnsafeCell<[usize; PCP_HIGH]>,
}
unsafe impl Sync for Pcp {}

static PCP: [Pcp; PCP_CPUS] = [const { Pcp {
    busy: core::sync::atomic::AtomicBool::new(false),
    n: AtomicUsize::new(0),
    pages: core::cell::UnsafeCell::new([0; PCP_HIGH]),
} }; PCP_CPUS];
/// Set once every CPU's id is valid (the scheduler is online); until then the
/// per-CPU lists are not used (`arch_cpu_id` reads GS on x86_64).
static PCP_READY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static PCP_OFF: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Start using the per-CPU lists. Call once, when the scheduler goes online.
pub fn pcp_enable() { PCP_READY.store(true, Ordering::Release); }
/// `mm.pcp=0`: back to the global lists only (A/B switch).
pub fn pcp_disable() { PCP_OFF.store(true, Ordering::Release); pcp_drain_all(); }

/// `stop.test_hold=heap`: per-CPU lists off (every allocation needs the
/// global lists), then take the global lists' lock for good.
pub fn test_hold() {
    pcp_disable();
    core::mem::forget(FREE_LISTS.lock());
}

fn pcp_pages() -> usize {
    let mut t = 0;
    for p in PCP.iter() { t += p.n.load(Ordering::Relaxed); }
    t
}

#[inline]
fn pcp_take() -> Option<&'static Pcp> {
    if !PCP_READY.load(Ordering::Relaxed) || PCP_OFF.load(Ordering::Relaxed) { return None; }
    let c = unsafe { arch_cpu_id() };
    if c >= PCP_CPUS { return None; }
    let p = &PCP[c];
    if p.busy.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() { Some(p) } else { None }
}

#[inline]
fn pcp_put(p: &Pcp) { p.busy.store(false, Ordering::Release); }

fn pcp_alloc() -> Option<usize> {
    let p = pcp_take()?;
    let pages = unsafe { &mut *p.pages.get() };
    let mut n = p.n.load(Ordering::Relaxed);
    if n == 0 {
        let mut lists = crate::lockprof::lock(&FREE_LISTS, crate::lockprof::FREE_LISTS);
        while n < PCP_BATCH {
            match alloc_locked(&mut lists, 0) {
                Some(a) => { pcpbit_set(a, true); pages[n] = a; n += 1; }
                None => break,
            }
        }
        drop(lists);
        if n == 0 { pcp_put(p); return None; }
    }
    n -= 1;
    let a = pages[n];
    pcpbit_set(a, false);
    p.n.store(n, Ordering::Relaxed);
    pcp_put(p);
    Some(a)
}

/// Try to park a free order-0 page on this CPU's list. False: use the global path.
fn pcp_free(addr: usize) -> bool {
    let Some(p) = pcp_take() else { return false };
    let pages = unsafe { &mut *p.pages.get() };
    let mut n = p.n.load(Ordering::Relaxed);
    if n >= PCP_HIGH {
        let mut lists = crate::lockprof::lock(&FREE_LISTS, crate::lockprof::FREE_LISTS);
        while n > PCP_HIGH - PCP_BATCH {
            n -= 1;
            pcpbit_set(pages[n], false);
            free_locked(&mut lists, pages[n], 0);
        }
    }
    pages[n] = addr; // pcp bit already set by `free`
    p.n.store(n + 1, Ordering::Relaxed);
    pcp_put(p);
    true
}

/// Return every CPU's cached pages to the global lists (those whose slot is
/// not in use right now).
pub fn pcp_drain_all() {
    crate::slab::mag_drain_all();
    for p in PCP.iter() {
        if p.n.load(Ordering::Relaxed) == 0 { continue; }
        if p.busy.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() { continue; }
        let pages = unsafe { &mut *p.pages.get() };
        let mut n = p.n.load(Ordering::Relaxed);
        if n != 0 {
            let mut lists = crate::lockprof::lock(&FREE_LISTS, crate::lockprof::FREE_LISTS);
            while n > 0 { n -= 1; pcpbit_set(pages[n], false); free_locked(&mut lists, pages[n], 0); }
            p.n.store(0, Ordering::Relaxed);
        }
        pcp_put(p);
    }
}

/// Free 2^order contiguous pages starting at `addr`.
///
/// Coalesces with the buddy block repeatedly (bounded by `MAX_ORDER`) before
/// inserting, so freed memory is always merged back into the largest
/// available contiguous block instead of fragmenting permanently.  Every
/// block this allocator hands out is naturally aligned to its own order
/// (preserved by both `init_from_map`'s alignment-constrained order pick and
/// `alloc`'s splitting), so `addr ^ (PAGE_SIZE << order)` always yields the
/// correct buddy address.
#[track_caller]
pub fn free(addr: usize, order: usize) {
    let loc = core::panic::Location::caller();
    if order >= MAX_ORDER { report_bad_free(addr, order, b"order", loc); return; }
    // A frame handed back to the allocator is no longer shared and no longer pinned: whoever
    // freed it dropped the last reference first (`pageref::unref_or_free`/`unpin`), which clears
    // the track bit. A set bit means a still-shared (or pinned, i.e. DMA-writable) frame is being
    // reused.
    debug_assert!(!(0..1usize << order).any(|i| track_is_set(addr + i * PAGE_SIZE)), "buddy::free of a pageref-tracked frame");
    debug_assert!(!crate::pageref::any_pinned(addr, PAGE_SIZE << order), "buddy::free of a pinned frame");
    debug_assert!(!crate::pageref::array_nonzero(addr, PAGE_SIZE << order), "buddy::free of a frame with live references");
    // Release-mode check (one slot load per frame when the array is on): refuse and count, like the other bad frees.
    if crate::pageref::array_nonzero(addr, PAGE_SIZE << order) { report_bad_free(addr, order, b"live references", loc); return; }
    if CHECKS {
        let size = PAGE_SIZE << order;
        let end = PHYS_END.load(Ordering::Relaxed);
        if addr == 0 { report_bad_free(addr, order, b"null", loc); return; }
        if addr & (size - 1) != 0 { report_bad_free(addr, order, b"misaligned", loc); return; }
        if end != 0 && addr.checked_add(size).map_or(true, |e| e > end) {
            report_bad_free(addr, order, b"beyond RAM", loc); return;
        }
        if overlaps_reserved(addr, size) { report_bad_free(addr, order, b"reserved", loc); return; }
    }
    crate::mtetag::forget(addr, PAGE_SIZE << order);
    if order == 0 {
        // Claim the frame with an atomic test-and-set of its pcp bit: of two
        // racing frees of the same frame exactly one wins, the other is refused.
        // The bit stays set until the frame is off the pcp lists (alloc/drain)
        // or on the global lists (cleared below, under FREE_LISTS).
        if covered(addr) {
            if pcpbit_try_claim(addr) {
                report_bad_free(addr, order, b"double free", loc); return;
            }
            if CHECKS && unsafe { head_bit(addr) } {
                pcpbit_set(addr, false);
                report_bad_free(addr, order, b"double free", loc); return;
            }
        }
        // The block is ours (untagging needs no lock) until it is parked.
        untag_block(addr, 0);
        crate::memcg::release(addr, 0);
        if pcp_free(addr) { return; }
    } else if CHECKS && block_has_pcp_frame(addr, order) {
        report_bad_free(addr, order, b"double free", loc); return;
    }
    let mut lists = crate::lockprof::lock(&FREE_LISTS, crate::lockprof::FREE_LISTS);
    if CHECKS && covered(addr) && unsafe { head_bit(addr) } {
        drop(lists);
        if order == 0 { pcpbit_set(addr, false); }
        report_bad_free(addr, order, b"double free", loc); return;
    }
    // Under FREE_LISTS: the block is still ours until it is pushed below, and
    // a racing double free has just been refused above (order 0: by the pcp
    // bit claimed in this call, which stays set until the frame is listed;
    // order > 0: by the head bit).
    if order != 0 { untag_block(addr, order); crate::memcg::release(addr, order); }
    free_locked(&mut lists, addr, order);
    if order == 0 { pcpbit_set(addr, false); }
}

/// Insert a free block, coalescing with its buddies, with the lock held.
fn free_locked(lists: &mut [FreeList; MAX_ORDER], addr: usize, order: usize) {
    FREE_PAGES.fetch_add(1 << order, Ordering::Relaxed);
    let lists = lists;
    let mut addr = addr;
    let mut order = order;
    while order + 1 < MAX_ORDER {
        let buddy = addr ^ (PAGE_SIZE << order);
        if overlaps_reserved(buddy, PAGE_SIZE << order) { break; }
        if !try_remove(lists, order, buddy) { break; }
        addr = addr.min(buddy);
        order += 1;
    }
    push_front(lists, order, addr);
}

/// The highest order with a free block (the largest contiguous allocation
/// that can succeed right now), without walking any list. `None` when the
/// allocator is busy (`try_lock`) or empty.
pub fn largest_free_order() -> Option<usize> {
    let lists = FREE_LISTS.try_lock()?;
    (0..MAX_ORDER).rev().find(|&o| lists[o].head.is_some())
}

/// Free-list census for the Ctrl-T task dump: the number of free blocks at
/// each order, written with `emit`. With the bitmap covering all RAM
/// `try_remove` is O(1); the census is only a fragmentation diagnostic (the
/// list-walk fallback only exists if the bitmap carve failed). Uses `try_lock` so an IRQ-context caller cannot
/// deadlock against an allocation in progress.
pub fn free_list_census(emit: &mut dyn FnMut(usize, usize)) -> bool {
    let lists = match FREE_LISTS.try_lock() { Some(l) => l, None => return false };
    for order in 0..MAX_ORDER {
        let mut n = 0usize;
        let mut cur = lists[order].head;
        // Bounded: a corrupted (cyclic) list must not turn a diagnostic into
        // a hang. `usize::MAX` reports a walk that hit the bound.
        while let Some(addr) = cur {
            n += 1;
            if n > 4_000_000 { n = usize::MAX; break; }
            let next = unsafe { node_next(addr) };
            cur = if next == 0 { None } else { Some(next) };
        }
        emit(order, n);
    }
    true
}
