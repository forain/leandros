//! Host test: the kernel's buddy allocator (included verbatim) initialised
//! from a sanitized, deliberately hostile memory map -- 400 unsorted,
//! overlapping, partly unaligned entries, RAM out past 64 GiB -- then drained
//! and refilled. Checks that init neither faults nor corrupts its lists, that
//! it never hands out a page the map does not call usable, and that every
//! usable page is accounted for.

use std::sync::atomic::{AtomicUsize, Ordering};

#[path = "../../src/buddy.rs"]
pub mod buddy;

/// Base of the host mapping standing in for physical address 0.
static HHDM: AtomicUsize = AtomicUsize::new(0);
pub fn phys_to_virt(p: usize) -> usize { HHDM.load(Ordering::Relaxed) + p }

pub mod mtetag {
    pub fn forget(_addr: usize, _len: usize) {}
}

pub mod lockprof {
    pub const FREE_LISTS: usize = 0;
    pub fn lock<T>(m: &spin::Mutex<T>, _id: usize) -> spin::MutexGuard<'_, T> { m.lock() }
}

/// A page cache of clean pages whose lock another CPU always holds when it is only tried.
pub mod pagecache {
    use std::sync::{Mutex, atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed}};
    pub static PAGES: Mutex<Vec<usize>> = Mutex::new(Vec::new());
    /// All pages still count as mapped.
    pub static STALE: AtomicBool = AtomicBool::new(false);
    /// So many scans find only pages that are in use at that moment.
    pub static EMPTY: AtomicUsize = AtomicUsize::new(0);
    pub static SCANS: AtomicUsize = AtomicUsize::new(0);
    pub fn emergency_reclaim(_pages: usize) -> usize { 0 }
    pub fn reclaim_scan(want: usize, _scan: usize) -> usize {
        SCANS.fetch_add(1, Relaxed);
        if EMPTY.load(Relaxed) != 0 { EMPTY.fetch_sub(1, Relaxed); return 0; }
        let mut c = PAGES.lock().unwrap();
        let n = want.min(c.len());
        for p in c.drain(..n) { crate::buddy::free(p, 0); }
        n
    }
    pub fn reclaimable_pages() -> usize { if STALE.load(Relaxed) { 0 } else { cached_pages() } }
    pub fn cached_pages() -> usize { PAGES.lock().unwrap().len() }
    pub fn clean_pages() -> usize { cached_pages() }
}

// Nothing is parked, pinned or failed on purpose here.
pub mod kva { pub fn drain(_wait: bool) {} }
pub mod kstack { pub fn drain(_wait: bool) {} pub fn try_drain() -> bool { false } }
pub mod kmodwin { pub fn try_drain() {} }
pub mod vmm { pub fn drain_deferred_pages(_wait: bool) {} }
pub mod vheap { pub fn purge(_wait: bool) {} }
pub mod memcg { pub fn release(_addr: usize, _order: usize) {} }
pub mod slab { pub fn mag_drain_all() {} pub fn task_dying() -> bool { false } }
pub mod kfail { pub fn fail_order(_order: usize) -> bool { false } }
pub mod pageref {
    pub fn any_pinned(_phys: usize, _len: usize) -> bool { false }
    pub fn array_nonzero(_phys: usize, _len: usize) -> bool { false }
}

#[no_mangle]
pub extern "C" fn serial_write_byte_direct(b: u8) {
    use std::io::Write;
    let _ = std::io::stderr().write_all(&[b]);
}

/// The CPU the code under test believes to run on.
pub static CPU: AtomicUsize = AtomicUsize::new(0);
#[no_mangle]
pub extern "C" fn arch_cpu_id() -> usize { CPU.load(Ordering::Relaxed) }

#[cfg(test)]
mod tests {
    use super::*;
    use boot::memmap::*;
    use boot::{MemoryRegion, MemoryType::*};

    const PAGE: u64 = 4096;
    const GIB: u64 = 1 << 30;
    const SPAN: usize = 80 << 30;

    extern "C" { fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8; }
    const PROT_READ_WRITE: i32 = 1 | 2;
    /// MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE
    const MAP_FLAGS: i32 = if cfg!(target_os = "macos") { 0x2 | 0x1000 | 0x40 } else { 0x2 | 0x20 | 0x4000 };

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; self.0 }
        fn below(&mut self, n: u64) -> u64 { self.next() % n }
    }

    fn r(base: u64, length: u64, kind: boot::MemoryType) -> MemoryRegion { MemoryRegion { base, length, kind } }

    fn hostile_map() -> Vec<MemoryRegion> {
        let mut g = Rng(0x5eed_f00d);
        let mut v = Vec::new();
        // ~200 small usable fragments below 4 GiB with holes between them.
        let mut addr = 0x1000u64;
        while v.len() < 200 {
            let len = (1 + g.below(256)) * PAGE + if g.below(6) == 0 { g.below(PAGE) } else { 0 };
            v.push(r(addr, len, Available));
            addr += len + if g.below(2) == 0 { (1 + g.below(32)) * PAGE } else { 0 };
        }
        // Big ranges above 4 GiB (one ending past 64 GiB), split oddly.
        v.push(r(4 * GIB, 30 * GIB, Available));
        v.push(r(34 * GIB, 31 * GIB + 0x123000, Available));
        v.push(r(65 * GIB + 0x200000, 3 * GIB, Available));
        // ~200 reserved/ACPI/bad punches anywhere, many overlapping usable.
        let kinds = [Reserved, AcpiNvs, AcpiReclaimable, BadMemory];
        while v.len() < 400 {
            let base = g.below(70 * GIB) & !0xFFF | if g.below(5) == 0 { g.below(PAGE) } else { 0 };
            let len = if g.below(12) == 0 { 0 } else { (1 + g.below(64)) * PAGE };
            v.push(r(base, len, kinds[g.below(4) as usize]));
        }
        v.push(r(u64::MAX - 0x5000, 0x10000, Reserved)); // wraps
        for i in (1..v.len()).rev() { let j = g.below(i as u64 + 1) as usize; v.swap(i, j); }
        v
    }

    #[test]
    fn buddy_on_sanitized_hostile_map() {
        // Lazily committed host memory standing in for 80 GiB of physical space. mmap and not alloc_zeroed: with an
        // alignment above 16 that one writes the whole span. NORESERVE: hosts with less RAM than the span.
        let base = unsafe { mmap(std::ptr::null_mut(), SPAN, PROT_READ_WRITE, MAP_FLAGS, -1, 0) };
        assert!(base as isize != -1, "could not reserve the simulated physical span");
        HHDM.store(base as usize, Ordering::Relaxed);

        let input = hostile_map();
        assert!(input.len() >= 400);
        let mut scratch = input.clone();
        let mut bounds = vec![0u64; 2 * input.len()];
        let mut out = vec![MemoryRegion::EMPTY; 2 * input.len()];
        let st = sanitize(&mut scratch, &mut bounds, &mut out);
        out.truncate(st.output);
        eprintln!("sanitize: {:?}", st);
        assert!(st.unsorted && st.overlaps > 0 && st.wrapped == 1);
        assert!(out.iter().all(|e| e.base + e.length <= SPAN as u64 || e.kind != Available));

        // Expected free pages: usable pages at or above 1 MiB (LOW_RESERVED_END),
        // minus the free-head bitmap the allocator carves for itself.
        let usable = |p: u64| out.iter().any(|e| e.kind == Available && p >= e.base && p + PAGE <= e.base + e.length);
        let expect_pages: u64 = out.iter().filter(|e| e.kind == Available).map(|e| {
            let s = e.base.max(1 << 20);
            let end = e.base + e.length;
            if end > s { (end - s) / PAGE } else { 0 }
        }).sum();

        buddy::set_verbose(true);
        buddy::init_from_map(&out);
        buddy::init_site_tags();
        buddy::set_verbose(false);
        let total = buddy::total_pages() as u64;
        let top = out.iter().filter(|e| e.kind == Available).map(|e| e.base + e.length).max().unwrap();
        let bitmap_pages = 3 * (((top / PAGE).div_ceil(64) * 8 + PAGE - 1) / PAGE) as u64;
        assert_eq!(total, expect_pages - bitmap_pages, "pages handed to the buddy");

        // Drain everything at order 0 in chunks (via larger orders first so it
        // is quick), checking every block lies wholly inside usable RAM.
        let mut got: Vec<(usize, usize)> = Vec::new();
        for order in (0..buddy::MAX_ORDER).rev() {
            while let Some(a) = buddy::try_alloc(order) {
                let a64 = a as u64;
                let n = 1u64 << order;
                assert_eq!(a64 % (PAGE << order), 0, "misaligned block {:#x} order {}", a, order);
                // Check first, last and a middle page of the block.
                for p in [a64, a64 + (n - 1) * PAGE, a64 + (n / 2) * PAGE] {
                    assert!(usable(p), "allocated non-usable page {:#x} (block {:#x} order {})", p, a, order);
                }
                assert!(a64 >= 1 << 20, "allocated below 1 MiB: {:#x}", a);
                got.push((a, order));
            }
        }
        let alloc_pages: u64 = got.iter().map(|&(_, o)| 1u64 << o).sum();
        // init_site_tags took one block; everything else must have come back.
        assert_eq!(buddy::free_pages(), 0);
        let tag_bytes = buddy::phys_end() as u64 / PAGE;
        let tag_pages = tag_bytes.div_ceil(PAGE).next_power_of_two();
        assert_eq!(alloc_pages + tag_pages, total, "drained {} + tags {} of {}", alloc_pages, tag_pages, total);
        // No two allocations overlap.
        got.sort();
        for w in got.windows(2) {
            assert!(w[0].0 + (4096usize << w[0].1) <= w[1].0, "overlapping blocks {:x?}", w);
        }
        // Give it all back; it must coalesce without tripping a check.
        for &(a, o) in got.iter().rev() { buddy::free(a, o); }
        assert_eq!(buddy::free_pages() as u64, alloc_pages);
        assert_eq!(buddy::bad_frees(), 0);
        // And it can satisfy a 1 GiB block again (the big ranges re-merged).
        assert!(buddy::try_alloc(buddy::MAX_ORDER - 1).is_some());

        // A frame parked on a per-CPU list is not a free-list head: freeing it
        // twice must still be refused (and counted), once.
        buddy::pcp_enable();
        let a = buddy::try_alloc(0).expect("order-0 page");
        let before = buddy::bad_frees();
        buddy::free(a, 0);
        assert_eq!(buddy::bad_frees(), before, "first free is legal");
        buddy::free(a, 0);
        assert_eq!(buddy::bad_frees(), before + 1, "double free of a pcp-held frame refused");
        // It is still allocatable exactly once afterwards.
        let b = buddy::try_alloc(0).expect("order-0 page");
        assert_eq!(b, a, "pcp is LIFO");
        buddy::free(b, 0);
        assert_eq!(buddy::bad_frees(), before + 1);

        // Two threads race to free the same order-0 frame: exactly one free
        // may succeed, the other must be reported, and the frame must not
        // come back from alloc twice.
        for round in 0..2000 {
            let a = buddy::try_alloc(0).expect("order-0 page");
            let before = buddy::bad_frees();
            let bar = std::sync::Barrier::new(2);
            std::thread::scope(|sc| {
                for _ in 0..2 { sc.spawn(|| { bar.wait(); buddy::free(a, 0); }); }
            });
            assert_eq!(buddy::bad_frees(), before + 1, "round {round}: exactly one racing free refused");
            let x = buddy::try_alloc(0).expect("page");
            let y = buddy::try_alloc(0).expect("page");
            assert_ne!(x, y, "round {round}: frame handed out twice");
            buddy::free(x, 0);
            buddy::free(y, 0);
        }

        // The last free page is in another CPU's list: an opportunistic single page finds it too.
        let mut all = Vec::new();
        for order in (0..buddy::MAX_ORDER).rev() {
            while let Some(a) = buddy::try_alloc(order) { all.push((a, order)); }
        }
        let (last, order) = all.pop().expect("something was free");
        for k in 1..1usize << order { all.push((last + (k << 12), 0)); }
        CPU.store(1, Ordering::Relaxed);
        buddy::free(last, 0);
        CPU.store(0, Ordering::Relaxed);
        assert_eq!(buddy::try_alloc(0), Some(last), "page in another CPU's list not found");
        assert_eq!(buddy::try_alloc(0), None);
        all.push((last, 0));
        big_fill_takes_the_cache(all);
    }

    /// 1000 pages free above the reserve and 3000 in the cache: a fill of 2000 gets them, whoever else holds the cache.
    fn big_fill_takes_the_cache(all: Vec<(usize, usize)>) {
        use pagecache::*;
        const FREE: usize = 1000;
        const CACHED: usize = 3000;
        let mut pages = all.into_iter().flat_map(|(a, o)| (0..1usize << o).map(move |k| a + (k << 12)));
        while buddy::free_pages() < buddy::reserve_pages() + FREE { buddy::free(pages.next().unwrap(), 0); }
        PAGES.lock().unwrap().extend(pages.by_ref().take(CACHED));
        let above = || buddy::free_pages() - buddy::reserve_pages();
        let go = &mut || true;

        // More than all of the cache: refused at once, nothing taken.
        assert!(!buddy::user_fill_fits(FREE + CACHED + 1, go));
        assert_eq!((SCANS.load(Ordering::Relaxed), cached_pages()), (0, CACHED));
        // Told to stop.
        STALE.store(true, Ordering::Relaxed);
        EMPTY.store(usize::MAX, Ordering::Relaxed);
        assert!(!buddy::user_fill_fits(2000, &mut || false));
        // Every page stays in use: refused, after a bounded search.
        SCANS.store(0, Ordering::Relaxed);
        assert!(!buddy::user_fill_fits(2000, go));
        assert!((2..=8).contains(&SCANS.load(Ordering::Relaxed)), "{} scans", SCANS.load(Ordering::Relaxed));
        assert_eq!((above(), cached_pages()), (FREE, CACHED));
        // In use for the first scans only, and it looks mapped until it is taken.
        EMPTY.store(3, Ordering::Relaxed);
        assert!(buddy::user_fill_fits(1500, go), "refused although the cache could be given back");
        assert!(above() >= 1500);
        // Counted as free for the taking: admitted untouched, then really made free.
        STALE.store(false, Ordering::Relaxed);
        let before = above();
        assert!(buddy::user_fill_fits(2000, go));
        assert_eq!(above(), before);
        assert!(buddy::user_fill_free(2000, go), "not made free although the cache could be given back");
        assert!(above() >= 2000);
        assert_eq!(above() + cached_pages(), FREE + CACHED);
    }
}
