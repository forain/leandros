//! Physical-page reference counts for copy-on-write sharing.
//!
//! Only pages that have ever been shared (by `fork()`) are tracked here —
//! absence from the map means refcount 1 (sole owner), which is the common
//! case for memory that's never been through `clone_as`.  This keeps the
//! non-forking fast path exactly as cheap as it was before CoW existed.

extern crate alloc;
use alloc::collections::BTreeMap;
use spin::Mutex;

/// Per tracked frame: `(references, pins)`. A pin (`pin_user_page`) is one of the references and is
/// counted again in `pins`, under the same lock, so `sharers` reads both atomically. An entry with
/// pins is never dropped from the table, whatever the reference count says.
static PAGE_REFS: Mutex<BTreeMap<usize, (u32, u32)>> = Mutex::new(BTreeMap::new());

/// Current reference count for `phys`. `1` if untracked (sole owner).
pub fn get(phys: usize) -> u32 {
    if !crate::buddy::track_maybe(phys) { return 1; }
    crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS).get(&phys).map_or(1, |e| e.0)
}

/// Record a new reference to `phys` (called once per additional owner, e.g.
/// once per sibling created by `clone_as`).
pub fn inc(phys: usize) {
    let t = crate::lockprof::t0();
    let mut refs = crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS);
    crate::buddy::track_set(phys, true);
    refs.entry(phys).or_insert((1, 0)).0 += 1;
    drop(refs);
    crate::lockprof::done(crate::lockprof::S_REF_INC, t, 1);
}

/// [`inc`] for every frame of `frames`, under one acquisition of the table.
pub fn inc_many(frames: &[usize]) {
    if frames.is_empty() { return; }
    let t = crate::lockprof::t0();
    let mut refs = crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS);
    for &phys in frames {
        crate::buddy::track_set(phys, true);
        refs.entry(phys).or_insert((1, 0)).0 += 1;
    }
    drop(refs);
    crate::lockprof::done(crate::lockprof::S_REF_INC, t, frames.len());
}

/// [`get`] that never waits: None when the table is busy (the page cache's
/// emergency reclaim, which may run under any lock, including this one).
pub fn try_get(phys: usize) -> Option<u32> {
    if !crate::buddy::track_maybe(phys) { return Some(1); }
    PAGE_REFS.try_lock().map(|r| r.get(&phys).map_or(1, |e| e.0))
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
    let t = crate::lockprof::t0();
    dec_inner(phys);
    crate::lockprof::done(crate::lockprof::S_REF_DEC, t, 1);
}

fn dec_inner(phys: usize) {
    if !crate::buddy::track_maybe(phys) { return; }
    let mut refs = crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS);
    if let Some(e) = refs.get_mut(&phys) {
        if e.0 > 1 { e.0 -= 1; }
        if e.0 <= 1 && e.1 == 0 { refs.remove(&phys); crate::buddy::track_set(phys, false); }
    }
}

/// Release a reference to a single physical page, freeing it back to the
/// buddy allocator only if this was the last reference.
/// Returns true when this was the last reference and the block was freed.
pub fn unref_or_free(phys: usize, order: usize) -> bool {
    let t = crate::lockprof::t0();
    let r = unref_or_free_inner(phys, order);
    crate::lockprof::done(crate::lockprof::S_UNREF, t, 1);
    r
}

fn unref_or_free_inner(phys: usize, order: usize) -> bool {
    // Never shared by fork: sole owner, no table lookup, no lock.
    if !crate::buddy::track_maybe(phys) {
        crate::buddy::free(phys, order);
        return true;
    }
    let mut refs = crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS);
    match refs.get_mut(&phys) {
        Some(e) if e.0 > 1 => {
            e.0 -= 1;
            // A pinned frame stays tracked until its last pin is dropped.
            if e.0 <= 1 && e.1 == 0 { refs.remove(&phys); crate::buddy::track_set(phys, false); }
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

static PIN_TOTAL: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// DMA/hypervisor pin (`pin_user_page`): the frame may be written by a device while the owner's
/// mapping is unchanged. A pinned private frame must never be shared copy-on-write at fork (Linux
/// `page_maybe_dma_pinned`): the parent keeps it, the child gets a copy. A pin is one `PAGE_REFS`
/// reference plus a pin count, in the same entry. Callers hold `cow::COW_LOCK`, so this is atomic
/// against `clone_as_step`'s share decision.
///
/// Pins always go through the tracked path (the entry is created here and the buddy track bit set),
/// which is what lets `buddy::free` assert that a frame it takes back has no pins.
pub fn pin(phys: usize) {
    let mut refs = crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS);
    crate::buddy::track_set(phys, true);
    let e = refs.entry(phys).or_insert((1, 0));
    e.0 += 1;
    e.1 += 1;
    debug_assert!(crate::buddy::track_maybe(phys), "pin on an untracked frame");
    PIN_TOTAL.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
}

/// Owners of `phys` other than device pins: the count the copy-on-write
/// decisions compare against 1. A pin adds a reference but is not another
/// mapping, so a pinned sole-owner frame must be reused in place, never copied
/// away from the DMA that is filling it. References and pins are read under one
/// lock, so the answer never mixes two states.
pub fn sharers(phys: usize) -> u32 {
    if !crate::buddy::track_maybe(phys) { return 1; }
    let refs = crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS);
    refs.get(&phys).map_or(1, |e| e.0.saturating_sub(e.1).max(1))
}

/// Pin references held right now (every `pin` not yet `unpin`ned).
pub fn pinned_total() -> usize { PIN_TOTAL.load(core::sync::atomic::Ordering::SeqCst) }

/// True when `phys` holds at least one live pin.
pub fn is_pinned(phys: usize) -> bool {
    if PIN_TOTAL.load(core::sync::atomic::Ordering::SeqCst) == 0 { return false; }
    if !crate::buddy::track_maybe(phys) { return false; }
    crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS).get(&phys).map_or(false, |e| e.1 > 0)
}

/// True when any 4 KiB frame in `[phys, phys + len)` holds a pin.
pub fn any_pinned(phys: usize, len: usize) -> bool {
    if PIN_TOTAL.load(core::sync::atomic::Ordering::SeqCst) == 0 || len == 0 { return false; }
    crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS).range(phys..phys + len).any(|(_, e)| e.1 > 0)
}

/// Drop a pin taken by [`pin`] and its reference (frees the frame if last).
pub fn unpin(phys: usize) {
    let mut refs = crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS);
    let Some(e) = refs.get_mut(&phys) else { return };
    if e.1 == 0 { return; }
    e.1 -= 1;
    PIN_TOTAL.fetch_sub(1, core::sync::atomic::Ordering::SeqCst);
    if e.0 > 1 {
        e.0 -= 1;
        if e.0 <= 1 && e.1 == 0 { refs.remove(&phys); crate::buddy::track_set(phys, false); }
    } else {
        refs.remove(&phys);
        crate::buddy::track_set(phys, false);
        drop(refs);
        crate::buddy::free(phys, 0);
    }
}
