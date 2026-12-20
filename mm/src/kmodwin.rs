//! Kernel-module window: a 256 MiB range of kernel virtual address space,
//! mapped page by page (4 KiB, kernel root, never USER) for loadable modules.
//! The constants live in `kmod_abi::layout` and are only re-exported here.
//!
//! `init` creates the intermediate tables in the kernel root once (the same
//! probe pattern as `kva::init`, so every user PML4 created afterwards copies
//! them) and proves the window is otherwise empty. Slots are `SLOT_ALIGN`
//! (256 KiB) units tracked in a bitmap.
//!
//! `release` is for a load that failed before any code ran, or whose init
//! returned an error with no registrations (nothing can reference the slot).
//!
//! Note: the HHDM alias of the backing frames is RW and executable on both
//! direct kernels (2 MiB / 1 GiB blocks without NX/PXN); the "never W+X"
//! property holds for the window only.

extern crate alloc;
use crate::paging::{self, PageFlags};
use spin::Mutex;
use kmod_abi::layout;

pub const BASE: usize = layout::BASE as usize;
pub const SIZE: usize = layout::SIZE as usize;
pub const SLOT_ALIGN: usize = layout::SLOT_ALIGN as usize;
pub const TEST_SLOT_OFF: usize = layout::TEST_SLOT_OFF as usize;
const NSLOTS: usize = SIZE / SLOT_ALIGN;
const PAGE: usize = 4096;
const L2: usize = 2 << 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Perm { R, RX, RW }

static SLOTS: Mutex<[u64; NSLOTS / 64]> = Mutex::new([0; NSLOTS / 64]);

#[cfg(target_arch = "aarch64")]
fn check_tcr() -> bool {
    let tcr: u64;
    unsafe { core::arch::asm!("mrs {}, tcr_el1", out(reg) tcr, options(nomem, nostack)); }
    // T1SZ (bits 21:16) must be <= 16 so that the window (top 16 VA bits set) translates.
    ((tcr >> 16) & 0x3f) <= 16
}
#[cfg(not(target_arch = "aarch64"))]
fn check_tcr() -> bool { true }

fn in_window(va: usize) -> bool { va >= BASE && va - BASE < SIZE }

/// Create the window's intermediate tables and verify it is empty.
/// Returns false (window unusable) on OOM, a bad TCR, or any pre-existing leaf.
pub fn init() -> bool {
    if !check_tcr() { return false; }
    let root = paging::get_kernel_root();
    // A pre-existing block (or page) anywhere in the window means it is not ours.
    let mut off = 0;
    while off < SIZE {
        if paging::leaf_pte(root, BASE + off) != 0 { return false; }
        off += L2;
    }
    let probe = match crate::buddy::alloc(0) { Some(p) => p, None => return false };
    let mut ok = true;
    let mut off = 0;
    while off < SIZE {
        let va = BASE + off;
        if unsafe { paging::map_page(root, va, probe, PageFlags::PRESENT | PageFlags::WRITABLE) } {
            unsafe { paging::unmap_page(root, va); }
            paging::tlb_flush_local_page(va);
        } else { ok = false; break; }
        off += L2;
    }
    crate::buddy::free(probe, 0);
    ok && present_pages() == 0
}

/// Number of present 4 KiB leaves (or blocks) in the window.
pub fn present_pages() -> usize {
    let root = paging::get_kernel_root();
    let mut n = 0;
    let mut va = BASE;
    while va < BASE + SIZE {
        if paging::leaf_pte(root, va) != 0 { n += 1; }
        va += PAGE;
    }
    n
}

fn slot_range(base: usize, size: usize) -> Option<(usize, usize)> {
    if size == 0 || base % SLOT_ALIGN != 0 || !in_window(base) { return None; }
    let n = (size + SLOT_ALIGN - 1) / SLOT_ALIGN;
    let first = (base - BASE) / SLOT_ALIGN;
    if first + n > NSLOTS { return None; }
    Some((first, n))
}

/// Claim a slot range (SLOT_ALIGN aligned, inside the window, not overlapping).
pub fn reserve(base: usize, size: usize) -> bool {
    let (first, n) = match slot_range(base, size) { Some(r) => r, None => return false };
    // An earlier unmap (of this slot or another) may only have been waiting for a late acknowledgement.
    drain();
    try_claim(first, n)
}

fn try_claim(first: usize, n: usize) -> bool {
    let mut m = SLOTS.lock();
    if (first..first + n).any(|i| m[i / 64] & (1 << (i % 64)) != 0) { return false; }
    for i in first..first + n { m[i / 64] |= 1 << (i % 64); }
    true
}

/// Return a slot range claimed by `reserve`.
pub fn release(base: usize, size: usize) {
    if let Some((first, n)) = slot_range(base, size) {
        let mut m = SLOTS.lock();
        for i in first..first + n { m[i / 64] &= !(1 << (i % 64)); }
    }
}

/// Map one 4 KiB page of the window. Never USER; R and RX are read-only.
/// RX is kernel-only executable (UXN on aarch64).
pub unsafe fn map(va: usize, phys: usize, perm: Perm) -> bool {
    if !in_window(va) || va % PAGE != 0 { return false; }
    let f = match perm {
        Perm::R => PageFlags::PRESENT,
        Perm::RX => PageFlags::PRESENT | PageFlags::EXECUTE | PageFlags::KERNEL_ONLY_X,
        Perm::RW => PageFlags::PRESENT | PageFlags::WRITABLE,
    };
    let root = paging::get_kernel_root();
    if paging::leaf_pte(root, va) != 0 { return false; }
    paging::map_page(root, va, phys, f)
}

/// Start the flush for `[va, va + pages)` after the PTEs were cleared. x86_64: every online CPU, whatever
/// root it has loaded. A range or user-root flush would miss CPUs idling on the kernel root (and `arch_get_kernel_root`
/// is only the CURRENT root there): they would keep running on stale module text. aarch64: broadcast TLBI.
pub fn flush_start(va: usize, pages: usize) -> paging::FlushTicket {
    #[cfg(target_arch = "x86_64")]
    { let _ = (va, pages); paging::tlb_shootdown_kernel_start() }
    #[cfg(not(target_arch = "x86_64"))]
    { paging::tlb_flush_range_start(paging::get_kernel_root(), va, pages) }
}

fn clear_ptes(va: usize, pages: usize) {
    let root = paging::get_kernel_root();
    for i in 0..pages {
        let v = va + i * PAGE;
        if in_window(v) { unsafe { paging::unmap_page(root, v); } }
    }
}

/// Bounded wait on one ticket (re-waited a few times).
fn wait_ticket(t: &mut paging::FlushTicket) -> bool {
    for _ in 0..64 { if paging::flush_wait(t) { return true; } }
    false
}

/// Unmap `pages` pages starting at `va` and flush them on every CPU. True once THIS request's
/// shootdown was acknowledged by every CPU it targeted (per-ticket completion, not a global
/// counter): only then may the caller free the frames. Timed-out waits are re-waited on the same
/// ticket a bounded number of times before giving up. Prefer [`unmap_and_free`].
pub unsafe fn unmap(va: usize, pages: usize) -> bool {
    if !in_window(va) { return true; }
    clear_ptes(va, pages);
    let mut t = flush_start(va, pages);
    wait_ticket(&mut t)
}

struct Parked { t: paging::FlushTicket, base: usize, size: usize, frames: alloc::vec::Vec<usize> }
static PARKED: Mutex<alloc::vec::Vec<Parked>> = Mutex::new(alloc::vec::Vec::new());

/// Unmap the module slot `[base, base + size)`, flush every CPU, then free `frames` (order-0 buddy pages)
/// and release the slot. If some CPU has not acknowledged the flush, the frames and the slot stay parked
/// (the slot stays reserved, so the address is not handed out again) until a later call to this function,
/// [`drain`], a [`reserve`] or the allocator under memory pressure sees the ticket complete. Returns true when everything was released now.
pub fn unmap_and_free(base: usize, size: usize, frames: &[usize]) -> bool {
    drain();
    clear_ptes(base, (size + PAGE - 1) / PAGE);
    let mut t = flush_start(base, (size + PAGE - 1) / PAGE);
    if wait_ticket(&mut t) {
        for &p in frames { crate::buddy::free(p, 0); }
        release(base, size);
        return true;
    }
    let p = Parked { t, base, size, frames: frames.to_vec() };
    PARKED.lock().push(p);
    false
}

/// Release the parked unmaps whose flush has completed since. Task context.
pub fn drain() { drain_locked(&mut PARKED.lock()); }

/// [`drain`] for the allocator's memory-pressure path: skipped if the list is in use (the holder may be
/// the caller, allocating under the lock). Frees the memory even if no module is ever loaded again.
pub fn try_drain() { if let Some(mut l) = PARKED.try_lock() { drain_locked(&mut l); } }

/// Released under the list lock, so nobody sees a completed entry gone while its slot is still busy.
fn drain_locked(l: &mut alloc::vec::Vec<Parked>) {
    let mut i = 0;
    while i < l.len() {
        if !paging::flush_poll(&mut l[i].t) { i += 1; continue; }
        let p = l.swap_remove(i);
        for &f in &p.frames { crate::buddy::free(f, 0); }
        release(p.base, p.size);
    }
}

/// Unmaps still waiting for a CPU's acknowledgement (their slot stays reserved).
pub fn parked() -> usize { PARKED.lock().len() }
