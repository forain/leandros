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

// ---- Dense per-frame reference array (`mm.prefarr=1`) -----------------------------------------------
//
// One `AtomicU32` per 4 KiB frame of the RAM the boot map describes, `extra = references - 1`
// (so 0 is "sole owner", the same encoding as "untracked" in the map). The array is carved in 4 MiB
// chunks (one 4 KiB page of 1024 counters each); a frame whose chunk has no array (not RAM in the boot
// map, or the knob off) keeps the old `PAGE_REFS` map path, unchanged. Pins (`pin_user_page`) stay in
// the small `PINS` map (the pin also holds one reference in the array).
//
// Safety rules (a missed increment is a use-after-free of a user-visible frame):
//  * `inc` needs a reference already held by the caller, or the page-cache lock with the frame published
//    in the cache (every 0 -> 1 transition of a cache frame happens under that lock; eviction reads
//    `extra == 0` under the same lock).
//  * drops are a CAS loop with Release; the freeing drop (count 0, sole owner) does an Acquire fence first.
//    Of N racing droppers exactly one observes 0 and frees.
const CH_SHIFT: usize = 22; // 4 MiB of physical address per chunk
const CH_FRAMES: usize = 1 << (CH_SHIFT - 12);
use core::sync::atomic::{AtomicPtr, AtomicUsize, AtomicU32, AtomicBool, Ordering as O};
static DIR: AtomicPtr<AtomicPtr<AtomicU32>> = AtomicPtr::new(core::ptr::null_mut());
/// Number of chunk slots in `DIR`; 0 = array off (the single check on every fast path).
static DIR_LEN: AtomicUsize = AtomicUsize::new(0);
/// Pin counts of frames that live in the array.
static PINS: Mutex<BTreeMap<usize, u32>> = Mutex::new(BTreeMap::new());
/// `mm.refaudit=1`: `/proc/lockstat` recounts the PTE references (see `sched::refaudit`).
pub static REFAUDIT: AtomicBool = AtomicBool::new(false);

#[inline(always)]
fn slot(phys: usize) -> Option<&'static AtomicU32> {
    if DIR_LEN.load(O::Acquire) == 0 { return None; }
    slot_slow(phys)
}
#[inline]
fn slot_slow(phys: usize) -> Option<&'static AtomicU32> {
    let c = phys >> CH_SHIFT;
    if c >= DIR_LEN.load(O::Acquire) { return None; }
    let d = DIR.load(O::Acquire);
    let p = unsafe { (*d.add(c)).load(O::Acquire) };
    if p.is_null() { return None; }
    Some(unsafe { &*p.add((phys >> 12) & (CH_FRAMES - 1)) })
}

/// Counter ceiling: past it a frame is leaked (never freed) instead of letting the u32 wrap.
const SAT: u32 = 1 << 31;
static SAT_LOGGED: AtomicBool = AtomicBool::new(false);
#[inline(always)]
fn bump(s: &AtomicU32) {
    if s.fetch_add(1, O::Relaxed) >= SAT {
        // Saturated: hold the count at the ceiling forever (a leaked frame, never a freed mapped one).
        s.store(SAT, O::Relaxed);
        if !SAT_LOGGED.swap(true, O::Relaxed) { crate::buddy::dbg_str(b"[mm] pageref: refcount saturated, frame leaked\n"); }
    }
}

/// True when the dense array is active.
pub fn array_on() -> bool { DIR_LEN.load(O::Relaxed) != 0 }

/// `extra` (references - 1) of `phys` when it lives in the array.
pub fn array_extra(phys: usize) -> Option<u32> { slot(phys).map(|s| s.load(O::Acquire)) }

/// Pins recorded for array frames, for the audit.
pub fn array_pins(phys: usize) -> u32 { PINS.lock().get(&phys).copied().unwrap_or(0) }

/// True when any array frame of `[phys, phys + len)` has a nonzero count (debug assert in `buddy::free`).
pub fn array_nonzero(phys: usize, len: usize) -> bool {
    if !array_on() { return false; }
    (0..len / 4096).any(|i| slot(phys + i * 4096).map_or(false, |s| s.load(O::Relaxed) != 0))
}

/// Allocate the array for the RAM of `regions` and move the counts the map already holds into it. Boot
/// only (`kernel_main`, before userspace): no other CPU is touching shared frames yet.
pub fn enable_array(regions: &[boot::MemoryRegion]) {
    if array_on() { return; }
    let mut top = 0usize;
    for r in regions {
        if r.kind != boot::MemoryType::Available { continue; }
        top = top.max((r.base.saturating_add(r.length)) as usize);
    }
    let n = (top + (1 << CH_SHIFT) - 1) >> CH_SHIFT;
    if n == 0 { return; }
    let dir: &'static mut [AtomicPtr<AtomicU32>] = alloc::boxed::Box::leak(
        (0..n).map(|_| AtomicPtr::new(core::ptr::null_mut())).collect::<alloc::vec::Vec<_>>().into_boxed_slice());
    let mut made = 0usize;
    for r in regions {
        if r.kind != boot::MemoryType::Available || r.length == 0 { continue; }
        let (a, b) = (r.base as usize, (r.base.saturating_add(r.length)) as usize);
        for c in (a >> CH_SHIFT)..=((b - 1) >> CH_SHIFT) {
            if c >= n || !dir[c].load(O::Relaxed).is_null() { continue; }
            let Some(ph) = crate::buddy::alloc(0) else { continue };
            unsafe { core::ptr::write_bytes(crate::phys_to_virt(ph) as *mut u8, 0, 4096); }
            dir[c].store(crate::phys_to_virt(ph) as *mut AtomicU32, O::Release);
            made += 1;
        }
    }
    DIR.store(dir.as_mut_ptr(), O::Release);
    // Migrate what the map holds; the slots are reachable before DIR_LEN publishes the mode.
    let mut refs = PAGE_REFS.lock();
    let keys: alloc::vec::Vec<usize> = refs.keys().copied().collect();
    for k in keys {
        let c = k >> CH_SHIFT;
        if c >= n { continue; }
        let p = dir[c].load(O::Relaxed);
        if p.is_null() { continue; }
        let (r, pn) = refs.remove(&k).unwrap();
        unsafe { (*p.add((k >> 12) & (CH_FRAMES - 1))).store(r.saturating_sub(1), O::Relaxed); }
        if pn > 0 { PINS.lock().insert(k, pn); } else { crate::buddy::track_set(k, false); }
    }
    drop(refs);
    DIR_LEN.store(n, O::Release);
    crate::buddy::dbg_str(b"[mm] prefarr: "); crate::buddy::dbg_dec(made); crate::buddy::dbg_str(b" chunks\n");
}

/// Current reference count for `phys`. `1` if untracked (sole owner).
pub fn get(phys: usize) -> u32 {
    if let Some(s) = slot(phys) { return s.load(O::Acquire) + 1; }
    if !crate::buddy::track_maybe(phys) { return 1; }
    crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS).get(&phys).map_or(1, |e| e.0)
}

/// Record a new reference to `phys` (called once per additional owner, e.g.
/// once per sibling created by `clone_as`).
pub fn inc(phys: usize) {
    let t = crate::lockprof::t0();
    if let Some(s) = slot(phys) {
        bump(s);
        crate::lockprof::done(crate::lockprof::S_REF_INC, t, 1);
        return;
    }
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
    if array_on() {
        let mut rest = false;
        for &phys in frames {
            match slot(phys) { Some(s) => bump(s), None => rest = true }
        }
        if rest {
            let mut refs = crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS);
            for &phys in frames {
                if slot(phys).is_some() { continue; }
                crate::buddy::track_set(phys, true);
                refs.entry(phys).or_insert((1, 0)).0 += 1;
            }
        }
        crate::lockprof::done(crate::lockprof::S_REF_INC, t, frames.len());
        return;
    }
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
    if let Some(s) = slot(phys) { return Some(s.load(O::Acquire) + 1); }
    if !crate::buddy::track_maybe(phys) { return Some(1); }
    PAGE_REFS.try_lock().map(|r| r.get(&phys).map_or(1, |e| e.0))
}

/// True when any 4 KiB frame in `[phys, phys + len)` has a tracked count,
/// i.e. somebody besides its owner holds it. One acquisition, O(log n).
pub fn any_tracked(phys: usize, len: usize) -> bool { first_tracked(phys, len).is_some() }

/// Offset of the first such frame.
pub fn first_tracked(phys: usize, len: usize) -> Option<usize> {
    if len == 0 { return None; }
    let mut hit = None;
    if array_on() {
        let mut rest = false;
        for i in 0..len.div_ceil(4096) {
            match slot(phys + i * 4096) { Some(s) => if s.load(O::Acquire) != 0 { hit = Some(i * 4096); break; }, None => rest = true }
        }
        if !rest { return hit; }
    }
    let end = phys + hit.unwrap_or(len);
    crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS).range(phys..end).next().map(|(p, _)| p - phys).or(hit)
}

/// Blocks whose owner waits for the last mapping of them to go (GPU buffers).
static WATCHED: AtomicUsize = AtomicUsize::new(0);
static RELEASE_HOOK: AtomicUsize = AtomicUsize::new(0);

/// `f` runs after an unmapping gave pages back while a block is watched. It must not block.
pub fn set_release_hook(f: fn()) { RELEASE_HOOK.store(f as usize, O::Release); }

/// One more block is watched, or one less.
pub fn watch_releases(on: bool) {
    if on { WATCHED.fetch_add(1, O::SeqCst); } else { WATCHED.fetch_sub(1, O::SeqCst); }
    core::sync::atomic::fence(O::SeqCst);
}

/// The caller dropped the references of an unmapped range or a whole address
/// space, and some of the pages still have an owner.
pub fn released() {
    // Against `watch_releases`: either this sees the watcher or the watcher sees the references gone.
    core::sync::atomic::fence(O::SeqCst);
    if WATCHED.load(O::Relaxed) == 0 { return; }
    let f = RELEASE_HOOK.load(O::Acquire);
    if f != 0 { let f: fn() = unsafe { core::mem::transmute(f) }; f(); }
}

/// Drop one reference to `phys` without freeing it. Removes the tracking
/// entry once the count returns to 1 (back to sole ownership, untracked).
pub fn dec(phys: usize) {
    let t = crate::lockprof::t0();
    dec_inner(phys);
    crate::lockprof::done(crate::lockprof::S_REF_DEC, t, 1);
}

fn dec_inner(phys: usize) {
    if let Some(s) = slot(phys) {
        let _ = s.fetch_update(O::Release, O::Relaxed, |v| if v > 0 && v < SAT { Some(v - 1) } else { None });
        return;
    }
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
    if let Some(s) = slot(phys) {
        let mut v = s.load(O::Relaxed);
        loop {
            if v >= SAT { return false; } // saturated: leaked on purpose
            if v == 0 {
                // Sole owner: every other dropper's Release decrement happens-before this fence.
                core::sync::atomic::fence(O::Acquire);
                crate::buddy::free(phys, order);
                return true;
            }
            match s.compare_exchange_weak(v, v - 1, O::Release, O::Relaxed) {
                Ok(_) => return false,
                Err(x) => v = x,
            }
        }
    }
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
    if let Some(s) = slot(phys) {
        // Pin count, reference and PIN_TOTAL change under the PINS lock, so `sharers` (which reads
        // counter and pins under the same lock once PIN_TOTAL > 0) never sees one without the other.
        let mut pins = PINS.lock();
        PIN_TOTAL.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
        *pins.entry(phys).or_insert(0) += 1;
        s.fetch_add(1, O::SeqCst);
        crate::buddy::track_set(phys, true);
        drop(pins);
        return;
    }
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
    if let Some(s) = slot(phys) {
        let r = s.load(O::SeqCst).saturating_add(1);
        if PIN_TOTAL.load(O::SeqCst) == 0 { return r; }
        let pins = PINS.lock();
        let r = s.load(O::SeqCst).saturating_add(1);
        return r.saturating_sub(pins.get(&phys).copied().unwrap_or(0)).max(1);
    }
    if !crate::buddy::track_maybe(phys) { return 1; }
    let refs = crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS);
    refs.get(&phys).map_or(1, |e| e.0.saturating_sub(e.1).max(1))
}

/// `!is_pinned(phys) && sharers(phys) > 1`, for a walk over many frames. The caller holds `cow::COW_LOCK`, so no
/// pin comes in between.
#[inline]
pub fn shared_unpinned(phys: usize) -> bool {
    if PIN_TOTAL.load(O::SeqCst) == 0 {
        if let Some(s) = slot(phys) { return s.load(O::Acquire) != 0; }
    }
    !is_pinned(phys) && sharers(phys) > 1
}

/// Pin references held right now (every `pin` not yet `unpin`ned).
pub fn pinned_total() -> usize { PIN_TOTAL.load(core::sync::atomic::Ordering::SeqCst) }

/// True when `phys` holds at least one live pin.
pub fn is_pinned(phys: usize) -> bool {
    if PIN_TOTAL.load(core::sync::atomic::Ordering::SeqCst) == 0 { return false; }
    if slot(phys).is_some() { return PINS.lock().contains_key(&phys); }
    if !crate::buddy::track_maybe(phys) { return false; }
    crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS).get(&phys).map_or(false, |e| e.1 > 0)
}

/// Does one of these frames hold a pin?
pub fn any_of_pinned(frames: &[usize]) -> bool {
    pinned_total() != 0 && frames.iter().any(|&p| p != 0 && is_pinned(p))
}

/// True when any 4 KiB frame in `[phys, phys + len)` holds a pin.
pub fn any_pinned(phys: usize, len: usize) -> bool {
    if PIN_TOTAL.load(core::sync::atomic::Ordering::SeqCst) == 0 || len == 0 { return false; }
    if array_on() && PINS.lock().range(phys..phys + len).next().is_some() { return true; }
    crate::lockprof::lock(&PAGE_REFS, crate::lockprof::PAGE_REFS).range(phys..phys + len).any(|(_, e)| e.1 > 0)
}

/// Drop a pin taken by [`pin`] and its reference (frees the frame if last).
pub fn unpin(phys: usize) {
    if let Some(s) = slot(phys) {
        let last;
        {
            let mut pins = PINS.lock();
            let Some(n) = pins.get_mut(&phys) else { return };
            *n -= 1;
            if *n == 0 { pins.remove(&phys); crate::buddy::track_set(phys, false); }
            PIN_TOTAL.fetch_sub(1, core::sync::atomic::Ordering::SeqCst);
            // Drop the pin's reference under the lock too (see `pin`); free after releasing it.
            let mut v = s.load(O::Relaxed);
            loop {
                if v >= SAT { last = false; break; }
                if v == 0 { last = true; break; }
                match s.compare_exchange_weak(v, v - 1, O::Release, O::Relaxed) {
                    Ok(_) => { last = false; break; }
                    Err(x) => v = x,
                }
            }
        }
        if last {
            core::sync::atomic::fence(O::Acquire);
            crate::buddy::free(phys, 0);
        }
        return;
    }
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
