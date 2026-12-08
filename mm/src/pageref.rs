//! Physical-page reference counts for copy-on-write sharing.
//!
//! Only pages that have ever been shared (by `fork()`) are tracked here —
//! absence from the map means refcount 1 (sole owner), which is the common
//! case for memory that's never been through `clone_as`.  This keeps the
//! non-forking fast path exactly as cheap as it was before CoW existed.

extern crate alloc;
use alloc::collections::BTreeMap;
use spin::Mutex;

static PAGE_REFS: Mutex<BTreeMap<usize, u32>> = Mutex::new(BTreeMap::new());

/// Current reference count for `phys`. `1` if untracked (sole owner).
pub fn get(phys: usize) -> u32 {
    if !crate::buddy::track_maybe(phys) { return 1; }
    crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS).get(&phys).copied().unwrap_or(1)
}

/// Record a new reference to `phys` (called once per additional owner, e.g.
/// once per sibling created by `clone_as`).
pub fn inc(phys: usize) {
    let mut refs = crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS);
    crate::buddy::track_set(phys, true);
    *refs.entry(phys).or_insert(1) += 1;
}

/// [`inc`] for every frame of `frames`, under one acquisition of the table.
pub fn inc_many(frames: &[usize]) {
    if frames.is_empty() { return; }
    let mut refs = crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS);
    for &phys in frames {
        crate::buddy::track_set(phys, true);
        *refs.entry(phys).or_insert(1) += 1;
    }
}

/// [`get`] that never waits: None when the table is busy (the page cache's
/// emergency reclaim, which may run under any lock, including this one).
pub fn try_get(phys: usize) -> Option<u32> {
    if !crate::buddy::track_maybe(phys) { return Some(1); }
    PAGE_REFS.try_lock().map(|r| r.get(&phys).copied().unwrap_or(1))
}

/// True when any 4 KiB frame in `[phys, phys + len)` has a tracked count,
/// i.e. somebody besides its owner holds it. One acquisition, O(log n).
pub fn any_tracked(phys: usize, len: usize) -> bool {
    if len == 0 { return false; }
    crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS).range(phys..phys + len).next().is_some()
}

/// Drop one reference to `phys` without freeing it. Removes the tracking
/// entry once the count returns to 1 (back to sole ownership, untracked).
pub fn dec(phys: usize) {
    if !crate::buddy::track_maybe(phys) { return; }
    let mut refs = crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS);
    if let Some(count) = refs.get_mut(&phys) {
        if *count > 1 { *count -= 1; }
        if *count <= 1 { refs.remove(&phys); crate::buddy::track_set(phys, false); }
    }
}

/// Release a reference to a single physical page, freeing it back to the
/// buddy allocator only if this was the last reference.
/// Returns true when this was the last reference and the block was freed.
pub fn unref_or_free(phys: usize, order: usize) -> bool {
    // Never shared by fork: sole owner, no table lookup, no lock.
    if !crate::buddy::track_maybe(phys) {
        crate::buddy::free(phys, order);
        return true;
    }
    let mut refs = crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS);
    match refs.get_mut(&phys) {
        Some(count) if *count > 1 => {
            *count -= 1;
            if *count <= 1 { refs.remove(&phys); crate::buddy::track_set(phys, false); }
            false
        }
        _ => {
            refs.remove(&phys);
            crate::buddy::track_set(phys, false);
            drop(refs);
            crate::buddy::free(phys, order);
            true
        }
    }
}

/// Free a block of `2^order` pages at `phys` that its owner (a GPU buffer) is
/// done with, honouring references other holders took on its pages (a device
/// mmap pins each mapped frame, L1.14). Nothing else holds a page: the block
/// goes back whole. Otherwise the owner's reference is dropped page by page and
/// the last holder of each page frees it (order 0; the buddy allocator
/// coalesces). Returns true when some page was still held.
pub fn free_block_pinned(phys: usize, order: usize) -> bool {
    if !any_tracked(phys, crate::buddy::PAGE_SIZE << order) {
        crate::buddy::free(phys, order);
        return false;
    }
    for i in 0..(1usize << order) {
        unref_or_free(phys + i * crate::buddy::PAGE_SIZE, 0);
    }
    true
}

/// DMA/hypervisor pins (`pin_user_page`): frames a device may write while the
/// owner's mapping is unchanged. A pinned private frame must never be shared
/// copy-on-write at fork (Linux `page_maybe_dma_pinned`): the parent keeps it,
/// the child gets a copy. Each pin also holds one `PAGE_REFS` reference.
static PINS: Mutex<BTreeMap<usize, u32>> = Mutex::new(BTreeMap::new());
static PIN_TOTAL: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Take a pin on `phys`: one pageref reference plus a pin count. Callers hold
/// `cow::COW_LOCK`, so this is atomic against `clone_as_step`'s share decision.
pub fn pin(phys: usize) {
    inc(phys);
    *PINS.lock().entry(phys).or_insert(0) += 1;
    PIN_TOTAL.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
}

/// Owners of `phys` other than device pins: the count the copy-on-write
/// decisions compare against 1. A pin adds a `PAGE_REFS` reference but is not
/// another mapping, so a pinned sole-owner frame must be reused in place — never
/// copied away from the DMA that is filling it. Called with `COW_LOCK` held
/// where the answer decides a copy (pin/unpin also run under it).
pub fn sharers(phys: usize) -> u32 {
    let refs = get(phys);
    if PIN_TOTAL.load(core::sync::atomic::Ordering::SeqCst) == 0 { return refs; }
    let pins = PINS.lock().get(&phys).copied().unwrap_or(0);
    refs.saturating_sub(pins).max(1)
}

/// Pin references held right now (every `pin` not yet `unpin`ned).
pub fn pinned_total() -> usize { PIN_TOTAL.load(core::sync::atomic::Ordering::SeqCst) }

/// True when `phys` holds at least one live pin.
pub fn is_pinned(phys: usize) -> bool {
    if PIN_TOTAL.load(core::sync::atomic::Ordering::SeqCst) == 0 { return false; }
    PINS.lock().contains_key(&phys)
}

/// Drop a pin taken by [`pin`] and its reference (frees the frame if last).
pub fn unpin(phys: usize) {
    {
        let mut pins = PINS.lock();
        if let Some(c) = pins.get_mut(&phys) {
            *c -= 1;
            if *c == 0 { pins.remove(&phys); }
            PIN_TOTAL.fetch_sub(1, core::sync::atomic::Ordering::SeqCst);
        }
    }
    unref_or_free(phys, 0);
}
