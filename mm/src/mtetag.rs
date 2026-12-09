//! Per-physical-frame "allocation tags initialised" marks for MTE guests (Linux `PG_mte_tagged`).
//!
//! The tags live in the frame, not in any mapping: a frame handed to an MTE guest is cleared once and
//! keeps its tags across stage-2 unmaps/re-pins that retain the same frame. The mark is dropped when the
//! frame goes back to the buddy allocator (`buddy::free`), so the next owner is cleared again.
extern crate alloc;
use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::mem::transmute;
use spin::Mutex;

/// Chunk (2 MiB of frames) -> 512-bit bitmap. Leaf lock: nothing is called while it is held.
static MARKS: Mutex<BTreeMap<usize, [u64; 8]>> = Mutex::new(BTreeMap::new());
/// Serializes the clear-then-mark sequence of [`prepare`]; held across `clear`, never taken by `forget`.
static PREP: Mutex<()> = Mutex::new(());
/// Number of marked frames: the fast path of `forget` in `buddy::free`.
static NMARKED: AtomicUsize = AtomicUsize::new(0);

/// Copies the allocation tags of one frame to another (src, dst); installed by the KVM driver, 0 = none.
static COPY_HOOK: AtomicUsize = AtomicUsize::new(0);

/// Install the tag copier used by [`copy_tags`] (`drv-kvm` registers it when the first MTE VM is enabled).
pub fn set_copy_hook(f: fn(usize, usize) -> bool) { COPY_HOOK.store(f as usize, Ordering::Release); }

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
///
/// Must not allocate: `buddy::free` calls this, and the slab returns an emptied page to the buddy allocator while
/// holding its cache lock, so a heap allocation here re-enters that lock and spins forever. Emptied chunk entries
/// are therefore kept (at most one 64-byte bitmap per 2 MiB of RAM that ever held a tagged frame).
pub fn forget(pa: usize, len: usize) {
    if NMARKED.load(Ordering::Relaxed) == 0 || len == 0 { return; }
    let mut m = MARKS.lock();
    let (first, last) = (pa >> 12, (pa + len - 1) >> 12);
    for (k, e) in m.range_mut(first >> 9..=last >> 9) {
        let lo = first.max(k << 9) - (k << 9);
        let hi = last.min((k << 9) + 511) - (k << 9);
        for b in lo..=hi {
            if e[b / 64] >> (b % 64) & 1 != 0 { e[b / 64] &= !(1u64 << (b % 64)); NMARKED.fetch_sub(1, Ordering::Relaxed); }
        }
    }
}

/// The host replaced frame `src` by `dst` and copied the data (CoW break after fork, `copy_highpage`): when `src`
/// carries tags (marked) copy them and mark `dst` (Linux `copy_highpage` -> `mte_copy_page_tags` +
/// `set_page_mte_tagged`). A failed copy leaves `dst` unmarked, so it is cleared on its first guest mapping.
/// Cheap no-op while no frame is marked.
pub fn copy_tags(src: usize, dst: usize) {
    if NMARKED.load(Ordering::Relaxed) == 0 || !is_marked(src) { return; }
    let h = COPY_HOOK.load(Ordering::Acquire);
    if h == 0 { return; }
    let f: fn(usize, usize) -> bool = unsafe { transmute(h) };
    set_tagged(dst, || f(src, dst));
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::AtomicBool;
    static COPIED: AtomicBool = AtomicBool::new(false);
    fn hook(_s: usize, _d: usize) -> bool { COPIED.store(true, Ordering::SeqCst); true }

    #[test]
    fn copy_follows_the_mark() {
        let (src, dst, other) = (0x4000_0000usize, 0x4000_1000usize, 0x4000_2000usize);
        set_copy_hook(hook);
        copy_tags(other, dst); // unmarked source: nothing
        assert!(!COPIED.load(Ordering::SeqCst) && !is_marked(dst));
        assert!(prepare(src, || true));
        copy_tags(src, dst);
        assert!(COPIED.load(Ordering::SeqCst) && is_marked(dst));
        forget(src, 0x2000);
        assert!(!is_marked(src) && !is_marked(dst));
    }
}
