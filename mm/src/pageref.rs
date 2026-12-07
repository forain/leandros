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
    let count = refs.entry(phys).or_insert(1);
    *count += 1;
    crate::buddy::track_set(phys, true);
}

/// [`inc`] for every frame of `frames`, under one acquisition of the table.
pub fn inc_many(frames: &[usize]) {
    if frames.is_empty() { return; }
    let mut refs = crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS);
    for &phys in frames {
        *refs.entry(phys).or_insert(1) += 1;
        crate::buddy::track_set(phys, true);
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
