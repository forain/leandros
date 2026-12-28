//! Memory Manager — physical and virtual memory subsystem.
//!
//! Mirrors Linux mm/ but restricted to the microkernel nucleus:
//!   - Physical frame allocator (buddy system)
//!   - Kernel virtual address space
//!   - Per-process page table management
//!   - Slab/slub-style object allocator

#![no_std]
#![feature(allocator_api)] // Arc::try_new

pub mod atomic_pool;
pub mod lockprof;
pub mod buddy;
pub mod cow;
pub mod dma_cache;
pub mod gap2;
pub mod hmap;
pub mod kmodwin;
pub mod kva;
pub mod kstack;
pub mod tasktab;
pub mod mtetag;
pub mod pagecache;
pub mod pageref;
pub mod shmem;
pub mod pagevec;
pub mod words;
pub mod spare;
pub mod failinj;
pub mod kfail;
pub mod memcg;
pub mod shrink;
pub mod paging;
pub mod slab;
pub mod vheap;
pub mod vmaindex;
pub mod vmm;

use core::sync::atomic::{AtomicUsize, Ordering};

/// Higher-Half Direct Map offset.
static HHDM_OFFSET: AtomicUsize = AtomicUsize::new(0);

pub fn set_hhdm_offset(offset: usize) {
    HHDM_OFFSET.store(offset, Ordering::Relaxed);
    // Note: Debug logging would be added here but we don't have access to kernel print functions
    // The debug info will be logged from the kernel where this is called
}

pub fn phys_to_virt(phys: usize) -> usize {
    phys + HHDM_OFFSET.load(Ordering::Relaxed)
}

/// Physical address of a direct-map address. For a heap block made of scattered pages (`vheap`) the answer holds up to the end of
/// that page only, and the call is logged but NOT refused (there is no error to return here): any caller that has a length, a
/// device's buffer above all, uses [`virt_to_phys_range`], which refuses.
#[track_caller]
pub fn virt_to_phys(virt: usize) -> usize {
    if vheap::in_window(virt) { return scattered_phys(virt); }
    direct_to_phys(virt)
}

/// [`virt_to_phys`] for an address known to lie in the direct map (the allocators' own blocks).
#[inline(always)]
pub(crate) fn direct_to_phys(virt: usize) -> usize { virt - HHDM_OFFSET.load(Ordering::Relaxed) }

#[cold]
#[track_caller]
fn scattered_phys(virt: usize) -> usize {
    vheap::refuse(virt, 0, Some(core::panic::Location::caller()));
    vheap::phys_of(virt).unwrap_or(0)
}

/// Physical address of `[virt, virt + len)` when it is contiguous. `None`, and a line in the log, when it is not: heap memory
/// above 4 KiB may consist of scattered pages.
#[track_caller]
pub fn virt_to_phys_range(virt: usize, len: usize) -> Option<usize> {
    if vheap::in_window(virt) { return vheap::phys_range(virt, len, core::panic::Location::caller()); }
    Some(direct_to_phys(virt))
}

#[no_mangle]
pub extern "C" fn mm_get_hhdm_offset() -> u64 {
    HHDM_OFFSET.load(Ordering::Relaxed) as u64
}

/// Initialise all memory subsystems with a physical memory map.
/// Called once from `kernel_main` after boot info is parsed.
pub fn init_with_map(regions: &[boot::MemoryRegion], hhdm_offset: usize) {
    set_hhdm_offset(hhdm_offset);
    let v = buddy::verbose();
    if v {
        buddy::dbg_str(b"[mm] init: "); buddy::dbg_dec(regions.len());
        buddy::dbg_str(b" regions, hhdm "); buddy::dbg_hex(hhdm_offset); buddy::dbg_str(b"\n");
    }
    buddy::init_from_map(regions);
    buddy::init_site_tags();
    if v { buddy::dbg_str(b"[mm] slab\n"); }
    slab::init();
    if v { buddy::dbg_str(b"[mm] atomic pool\n"); }
    atomic_pool::init();
    if v { buddy::dbg_str(b"[mm] init done\n"); }
}

/// Fallback init with no memory map (used in unit tests).
pub fn init() {
    set_hhdm_offset(0);
    buddy::init_from_map(&[]);
    slab::init();
}
