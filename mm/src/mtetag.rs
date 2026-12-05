//! Per-physical-frame "allocation tags initialised" marks for MTE guests (Linux `PG_mte_tagged`).
//!
//! The tags live in the frame, not in any mapping: a frame handed to an MTE guest is cleared once and
//! keeps its tags across stage-2 unmaps/re-pins that retain the same frame. The mark is dropped when the
//! frame goes back to the buddy allocator (`buddy::free`), so the next owner is cleared again.
extern crate alloc;
use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicUsize, Ordering};
use spin::Mutex;

/// Chunk (2 MiB of frames) -> 512-bit bitmap. Leaf lock: nothing is called while it is held.
static MARKS: Mutex<BTreeMap<usize, [u64; 8]>> = Mutex::new(BTreeMap::new());
/// Serializes the clear-then-mark sequence of [`prepare`]; held across `clear`, never taken by `forget`.
static PREP: Mutex<()> = Mutex::new(());
/// Number of marked frames: the fast path of `forget` in `buddy::free`.
static NMARKED: AtomicUsize = AtomicUsize::new(0);

fn split(pa: usize) -> (usize, usize) { (pa >> 21, (pa >> 12) & 511) }

pub fn is_marked(pa: usize) -> bool {
    let (c, b) = split(pa);
    MARKS.lock().get(&c).map_or(false, |e| e[b / 64] >> (b % 64) & 1 != 0)
}

/// Make sure the tags of frame `pa` were cleared once since it was last allocated: run `clear` if not marked,
/// then mark. The caller keeps the frame pinned, so it cannot be freed meanwhile. False when `clear` failed.
pub fn prepare(pa: usize, clear: impl FnOnce() -> bool) -> bool {
    let _p = PREP.lock();
    if is_marked(pa) { return true; }
    if !clear() { return false; }
    let (c, b) = split(pa);
    let mut m = MARKS.lock();
    let e = m.entry(c).or_insert([0; 8]);
    e[b / 64] |= 1 << (b % 64);
    NMARKED.fetch_add(1, Ordering::Relaxed);
    true
}

/// Run `write` (which sets the frame's tags) serialized with [`prepare`], then mark the frame initialised when it
/// succeeded (`KVM_ARM_MTE_COPY_TAGS` to the guest, Linux `set_page_mte_tagged`). False when `write` failed.
pub fn set_tagged(pa: usize, write: impl FnOnce() -> bool) -> bool {
    let _p = PREP.lock();
    if !write() { return false; }
    if is_marked(pa) { return true; }
    let (c, b) = split(pa);
    let mut m = MARKS.lock();
    let e = m.entry(c).or_insert([0; 8]);
    e[b / 64] |= 1 << (b % 64);
    NMARKED.fetch_add(1, Ordering::Relaxed);
    true
}

/// The frames `[pa, pa+len)` are freed: forget their marks.
pub fn forget(pa: usize, len: usize) {
    if NMARKED.load(Ordering::Relaxed) == 0 || len == 0 { return; }
    let mut m = MARKS.lock();
    let (first, last) = (pa >> 12, (pa + len - 1) >> 12);
    let keys: alloc::vec::Vec<usize> = m.range(first >> 9..=last >> 9).map(|(k, _)| *k).collect();
    for k in keys {
        let lo = first.max(k << 9) - (k << 9);
        let hi = last.min((k << 9) + 511) - (k << 9);
        let e = m.get_mut(&k).unwrap();
        for b in lo..=hi {
            if e[b / 64] >> (b % 64) & 1 != 0 { e[b / 64] &= !(1u64 << (b % 64)); NMARKED.fetch_sub(1, Ordering::Relaxed); }
        }
        if e.iter().all(|w| *w == 0) { m.remove(&k); }
    }
}
