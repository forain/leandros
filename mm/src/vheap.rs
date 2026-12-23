//! Kernel heap blocks made of scattered pages: the fallback of the global allocator for a request above 4 KiB when no free
//! block of that size is left (lane memfrag). The pages are mapped one by one into a window of their own.
//!
//! The rare path. A request asks the buddy allocator first and comes here only when that has no block, so buffers are
//! physically contiguous as long as memory is not fragmented.
//!
//! WINDOW. `[BASE, BASE + SIZE)` lies in the KVA window below the task tables, so its top-level entry exists in every address
//! space from boot (`kva::init`). [`init`] also creates every lower table of the part in use (1/4 of RAM, at most `SIZE`; the
//! tables cost 1/512 of that) and none is ever removed: mapping a page later writes one leaf entry and allocates nothing but
//! the page itself. One unmapped guard page follows every block.
//!
//! PHYSICAL ADDRESSES. A block here is contiguous for the CPU only. `mm::virt_to_phys_range` answers for a range inside one page
//! and refuses, with a line in the log, one that crosses into a page that is not adjacent. DMA buffers come from the page
//! allocator, never from the heap.
//!
//! TLB. A leaf goes from absent to present only when no CPU can hold an older translation of that address: the address of a freed
//! block is given out again, and its pages are freed, only after every CPU has confirmed a flush that started after the unmap.
//! That also covers speculative walks. New leaves need no flush; on aarch64 `map_page` ends with `dsb ishst; isb`, so the
//! mapping is visible to every CPU's walker before the address leaves [`alloc`].
//!
//! CONTEXTS. `alloc`: anywhere but hard IRQ context (counted and refused there); it never sleeps and waits for no other CPU,
//! except that a caller that may sleep collects freed blocks when the window is full or too many of them wait. `free`: anywhere. Freed blocks are pushed on a lock-free
//! list (the node lies in the block itself) and collected in batches ([`purge`]): by a later `free` outside IRQ context, by the
//! heap's slow path, and before the page allocator refuses a program memory. Neither uses the heap.

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::*};
use spin::Mutex;
use crate::buddy::PAGE_SIZE as PAGE;
use crate::paging::{self, FlushTicket, PageFlags};

/// Length of the reserved window.
pub const SIZE: usize = 2 << 30;
pub const BASE: usize = crate::tasktab::BASE - SIZE;
const PAGES: usize = SIZE / PAGE;
/// Pages below one leaf table (2 MiB).
const PER_TABLE: usize = 512;
/// Freed pages that wait before they are collected.
const PURGE_PAGES: usize = 256;
/// Freed pages that wait before a new block waits for the flush: blocks freed where nobody may wait would pile up without a
/// limit while a CPU does not answer (a virtual CPU the host does not run).
const WAIT_PAGES: usize = 2 * PURGE_PAGES;

/// Pages of the window in use; 0 until [`init`].
static LIMIT: AtomicUsize = AtomicUsize::new(0);
static OFF: AtomicBool = AtomicBool::new(false);
/// Test hook: as if a CPU did not confirm any flush.
static HOLD: AtomicBool = AtomicBool::new(false);
pub fn set_hold(on: bool) { HOLD.store(on, Relaxed); }

/// One bit per page of the window: given out, a guard, or freed and not flushed yet. Set under `RANGES`.
static USED: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];
/// Every page below this one is in use. Never held across an allocation or a wait.
static RANGES: Mutex<usize> = Mutex::new(0);

/// Freed blocks: address of the first [`Node`], 0 = none. Pushed anywhere, taken as a whole.
static FREED: AtomicUsize = AtomicUsize::new(0);
static FREED_PAGES: AtomicUsize = AtomicUsize::new(0);

/// First words of a freed block (still mapped).
#[repr(C)]
struct Node { next: usize, mapped: usize, span: usize }

/// First words of an unmapped page, through the direct map. `span` != 0: the first page of a block; `start` is its page index.
#[repr(C)]
struct Frame { next: usize, start: usize, span: usize }

/// Unmapped pages (a list of [`Frame`]s, 0 = none) and the flush they wait for. Only ever taken with `try_lock`: the holder
/// may wait for a flush.
struct Unmapped { t: FlushTicket, head: usize }
/// The longest wait for another CPU's [`purge`].
const LOCK_WAIT_NS: u64 = 20_000_000;
static UNMAPPED: Mutex<Unmapped> = Mutex::new(Unmapped { t: FlushTicket::EMPTY, head: 0 });

static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static FAILS: AtomicUsize = AtomicUsize::new(0);
static IRQ_REFUSED: AtomicUsize = AtomicUsize::new(0);
static PHYS_REFUSED: AtomicUsize = AtomicUsize::new(0);
/// `[blocks served, bytes served, live pages, most live pages, failures, refused in IRQ context, freed pages not collected yet, physical address requests refused]`
pub fn stats() -> [usize; 8] {
    [ALLOCS.load(Relaxed), BYTES.load(Relaxed), LIVE.load(Relaxed), PEAK.load(Relaxed), FAILS.load(Relaxed),
     IRQ_REFUSED.load(Relaxed), FREED_PAGES.load(Relaxed), PHYS_REFUSED.load(Relaxed)]
}

/// Create the page tables of the window. Once, after `kva::init`, before a second CPU runs.
pub fn init() {
    if LIMIT.load(Relaxed) != 0 { return; }
    let want = (crate::buddy::total_pages() / 4).clamp(PER_TABLE, PAGES) & !(PER_TABLE - 1);
    let root = paging::get_kernel_root();
    let Some(probe) = crate::buddy::alloc(0) else { return };
    let mut have = 0;
    while have < want {
        let va = BASE + have * PAGE;
        if !unsafe { paging::map_page(root, va, probe, PageFlags::PRESENT | PageFlags::WRITABLE) } { break; }
        unsafe { paging::unmap_page(root, va); }
        have += PER_TABLE;
    }
    paging::tlb_shootdown_kernel();
    crate::buddy::free(probe, 0);
    LIMIT.store(have, Release);
}

/// No new blocks and no collecting from now on (panic, the last steps before power-off or another kernel). Blocks in use stay readable.
pub fn disable() { OFF.store(true, Relaxed); }

#[inline(always)]
pub fn in_window(va: usize) -> bool { va.wrapping_sub(BASE) < SIZE }

fn set_bits(start: usize, n: usize, on: bool) {
    let mut i = start;
    while i < start + n {
        let k = (64 - i % 64).min(start + n - i);
        let m = (u64::MAX >> (64 - k)) << (i % 64);
        if on { USED[i / 64].fetch_or(m, Relaxed); } else { USED[i / 64].fetch_and(!m, Relaxed); }
        i += k;
    }
}

/// The lowest `span` free pages in a row.
fn reserve(span: usize) -> Option<usize> {
    let limit = LIMIT.load(Acquire);
    let mut low = RANGES.lock();
    let (mut i, mut run) = (*low, 0);
    while i < limit {
        let w = USED[i / 64].load(Relaxed) >> (i % 64);
        let left = 64 - i % 64;
        if w & 1 != 0 {
            run = 0;
            i += (w.trailing_ones() as usize).min(left);
            continue;
        }
        let n = (w.trailing_zeros() as usize).min(left).min(limit - i);
        run += n;
        i += n;
        if run >= span {
            let start = i - run;
            set_bits(start, span, true);
            if start == *low { *low = start + span; }
            return Some(start);
        }
    }
    None
}

fn release(start: usize, span: usize) {
    let mut low = RANGES.lock();
    set_bits(start, span, false);
    *low = (*low).min(start);
}

/// `size` bytes from single pages, page aligned, not zeroed. `None`: not possible here or now (an ordinary failure).
#[cold]
#[inline(never)]
pub fn alloc(size: usize) -> Option<*mut u8> {
    let limit = LIMIT.load(Acquire);
    if limit == 0 || OFF.load(Relaxed) { return None; }
    if crate::atomic_pool::in_irq_context() { IRQ_REFUSED.fetch_add(1, Relaxed); return None; }
    let p = alloc_pages(size.div_ceil(PAGE), limit);
    if p.is_none() { FAILS.fetch_add(1, Relaxed); }
    p
}

fn alloc_pages(n: usize, limit: usize) -> Option<*mut u8> {
    if n == 0 || n >= limit { return None; }
    // A large request (its caller can take a refusal) is refused while programs still get pages, which stop at the reserve: taking
    // more would make the next page fault of any program start the OOM killer. A small one may be infallible for its caller.
    let keep = if n > 8 { let r = crate::buddy::reserve_pages(); r + r / 2 } else { 0 };
    if crate::buddy::free_pages() < n + keep { return None; }
    if FREED_PAGES.load(Relaxed) >= WAIT_PAGES && crate::slab::may_wait() { purge(true); }
    let span = n + 1; // + guard
    let start = match reserve(span) {
        Some(s) => s,
        None if crate::slab::may_wait() => { purge(true); reserve(span)? }
        None => return None,
    };
    let va = BASE + start * PAGE;
    let root = paging::get_kernel_root();
    for i in 0..n {
        let page = if crate::kfail::fail_scatter() { None } else { crate::buddy::alloc(0) };
        let ok = match page {
            Some(p) => {
                let m = unsafe { paging::map_page(root, va + i * PAGE, p, PageFlags::PRESENT | PageFlags::WRITABLE) };
                if !m { crate::buddy::free(p, 0); }
                m
            }
            None => false,
        };
        if !ok {
            // Nobody has the address, but a CPU may have walked the new entries speculatively: they take the way of a freed block.
            if i == 0 { release(start, span); } else { push(va, i, span); }
            return None;
        }
    }
    ALLOCS.fetch_add(1, Relaxed);
    BYTES.fetch_add(n * PAGE, Relaxed);
    PEAK.fetch_max(LIVE.fetch_add(n, Relaxed) + n, Relaxed);
    Some(va as *mut u8)
}

fn push(va: usize, mapped: usize, span: usize) {
    let node = va as *mut Node;
    FREED_PAGES.fetch_add(mapped, Relaxed);
    let mut head = FREED.load(Relaxed);
    loop {
        unsafe { node.write(Node { next: head, mapped, span }); }
        match FREED.compare_exchange_weak(head, va, Release, Relaxed) { Ok(_) => return, Err(h) => head = h }
    }
}

/// Give back a block of [`alloc`] (`size`: the same).
///
/// # Safety
/// `ptr` came from [`alloc`] with this `size` and is not used any more.
#[cold]
#[inline(never)]
pub unsafe fn free(ptr: *mut u8, size: usize) {
    let n = size.div_ceil(PAGE);
    LIVE.fetch_sub(n, Relaxed);
    push(ptr as usize, n, n + 1);
    // Where waiting is not allowed the flush is only started; the next call finishes it.
    if FREED_PAGES.load(Relaxed) >= PURGE_PAGES { purge(crate::slab::may_wait()); }
}

/// Unmap the freed blocks and give their pages back once every CPU has flushed. `wait`: wait (bounded) for that; otherwise, or
/// when a CPU does not answer in time, a later call finishes it. Any context but IRQ. While another CPU is at it, a call
/// with `wait` waits for that too (bounded), so that a caller short of memory finds those pages free; without, it does nothing.
pub fn purge(wait: bool) {
    // After `disable` the page tables stay as they are, and a CPU stopped for good may hold `RANGES`.
    if FREED_PAGES.load(Relaxed) == 0 || OFF.load(Relaxed) || crate::atomic_pool::in_irq_context() { return; }
    let t0 = paging::tlbstat::now_ns();
    let mut u = loop {
        if let Some(u) = UNMAPPED.try_lock() { break u; }
        if !wait || paging::tlbstat::now_ns().saturating_sub(t0) >= LOCK_WAIT_NS { return; }
        // The holder may wait for this CPU's flush.
        paging::tlb_service_pending();
        core::hint::spin_loop();
    };
    let done = |t: &mut FlushTicket| !HOLD.load(Relaxed) && if wait { paging::flush_wait(t) } else { paging::flush_poll(t) };
    if u.head != 0 {
        // A batch at a time: a new flush would put off the end of the one that is on its way.
        if !done(&mut u.t) { return; }
        give_back(core::mem::take(&mut u.head));
    }
    let mut va = FREED.swap(0, Acquire);
    if va == 0 { return; }
    let root = paging::get_kernel_root();
    while va != 0 {
        let Node { next, mapped, span } = unsafe { (va as *const Node).read() };
        for i in 0..mapped {
            let Some(p) = phys_of(va + i * PAGE) else { panic!("vheap: page {} of a freed block is not mapped", i) };
            let first = i == 0;
            unsafe {
                (crate::phys_to_virt(p) as *mut Frame).write(Frame {
                    next: u.head, start: if first { (va - BASE) / PAGE } else { 0 }, span: if first { span } else { 0 },
                });
            }
            u.head = p;
        }
        unsafe { paging::unmap_pages(root, va, mapped); }
        va = next;
    }
    u.t = paging::tlb_shootdown_kernel_start();
    if done(&mut u.t) { give_back(core::mem::take(&mut u.head)); }
}

fn give_back(mut p: usize) {
    let mut n = 0;
    while p != 0 {
        let Frame { next, start, span } = unsafe { (crate::phys_to_virt(p) as *const Frame).read() };
        crate::buddy::free(p, 0);
        if span != 0 { release(start, span); }
        n += 1;
        p = next;
    }
    FREED_PAGES.fetch_sub(n, Relaxed);
}

/// Physical address behind an address of the window (`None`: not mapped).
pub fn phys_of(va: usize) -> Option<usize> {
    let e = paging::leaf_pte(paging::get_kernel_root(), va);
    if e & 1 == 0 { return None; }
    Some((e & 0x0000_FFFF_FFFF_F000) as usize | va & (PAGE - 1))
}

/// Physical address of `[va, va + len)` in the window if its pages are adjacent. Otherwise `None` and a line in the log: the caller
/// was about to hand scattered pages to a device as one buffer.
#[cold]
pub fn phys_range(va: usize, len: usize, loc: &core::panic::Location<'_>) -> Option<usize> {
    let first = phys_of(va);
    let mut ok = first.is_some();
    let mut at = (va & !(PAGE - 1)) + PAGE;
    while ok && at < va + len {
        ok = phys_of(at) == first.map(|p| p + (at - va));
        at += PAGE;
    }
    if ok { return first; }
    refuse(va, len, Some(loc));
    None
}

/// Count and log a request for a physical address that cannot be answered. `loc` `None`: a module asked (`kapi_virt_to_phys`); it logs its
/// own line with the place.
#[cold]
pub fn refuse(va: usize, len: usize, loc: Option<&core::panic::Location<'_>>) {
    use crate::buddy::{dbg_dec, dbg_hex, dbg_str};
    let n = PHYS_REFUSED.fetch_add(1, Relaxed) + 1;
    if n > 8 && !n.is_power_of_two() { return; }
    dbg_str(b"[vheap] BUG: physical address of heap memory in scattered pages asked for: va="); dbg_hex(va);
    dbg_str(b" len="); dbg_dec(len);
    dbg_str(b" from ");
    match loc {
        Some(l) => { dbg_str(l.file().as_bytes()); dbg_str(b":"); dbg_dec(l.line() as usize); }
        None => dbg_str(b"a module (its own line follows)"),
    }
    dbg_str(b"\n");
}
