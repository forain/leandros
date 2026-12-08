//! Pending TLB-shootdown ranges (lane tlbdefer, x86_64; always empty on AArch64).
//!
//! # Why this exists
//!
//! munmap / madvise(DONTNEED) / truncate start a shootdown and return without
//! waiting for the remote CPUs to acknowledge it; the frames the flush protects
//! sit in `vmm::DEFERRED` until it is acknowledged. Remote CPUs that have not
//! acknowledged yet may still hold the OLD translation of the unmapped VAs
//! (they are inside one IRQ-masked kernel section, which flushes before it
//! returns to user mode or switches).
//!
//! # Invariants
//!
//! * I-C1 (frame reuse): a frame, block, device range or page-table page named
//!   by a flush is released only after every CPU of that flush acknowledged it
//!   (or left the root). A stale translation therefore only ever reaches a
//!   frame that is still owned by the deferral, never a reused one. Unchanged
//!   from `Deferred`; this module does not touch it.
//! * I-C3 (VA reuse): no PTE is installed at a VA of root R while R has a
//!   pending (un-acknowledged) range covering that VA. Otherwise a CPU holding
//!   the stale entry would keep seeing the old frame while the rest of the
//!   process sees the new one. `vmm::guard_install` enforces it at the single
//!   choke point every PTE install goes through (`paging::map_page`): it waits,
//!   bounded, for the covering ranges, then proceeds (bypass counted).
//! * A root keeps up to `RANGES_PER_ROOT` disjoint ranges; a new one that
//!   overlaps or touches an entry merges into it, and past the limit it folds
//!   into the nearest entry. Every entry is a HULL: it may cover more VAs than
//!   were unmapped (conservative: a wait for a range that needed none is a
//!   latency cost only). Dropping an entry (guard timeout) drops its whole hull.
//! * `gens` coalescing: `FLUSH_GEN` per CPU is monotonic and a CPU's ack of the
//!   newer flush implies it reloaded CR3 after the older one too, so merging two
//!   snapshots of the same root keeps the NEWER (larger) generation per CPU.

/// Number of pending ranges at once, over all roots.
pub const SLOTS: usize = 32;
/// Ranges kept per root before the nearest two are folded into one hull.
pub const RANGES_PER_ROOT: usize = 4;

#[derive(Clone, Copy)]
pub struct Pend {
    pub root: usize,
    pub start: usize,
    pub end: usize,
    pub mask: u64,
    pub gens: [u64; 64],
}

impl Pend {
    pub fn overlaps(&self, root: usize, start: usize, end: usize) -> bool {
        self.root == root && start < self.end && self.start < end
    }

    /// Fold `o` (same root) into `self`: hull of the ranges, union of the CPU
    /// masks, per-CPU the larger generation.
    pub fn merge(&mut self, o: &Pend) {
        debug_assert!(self.root == o.root);
        self.start = self.start.min(o.start);
        self.end = self.end.max(o.end);
        let mut m = o.mask;
        while m != 0 {
            let c = m.trailing_zeros() as usize;
            m &= m - 1;
            if self.mask & (1 << c) == 0 || o.gens[c] > self.gens[c] { self.gens[c] = o.gens[c]; }
        }
        self.mask |= o.mask;
    }
}

pub struct Table {
    e: [Option<Pend>; SLOTS],
    n: usize,
}

impl Table {
    pub const fn new() -> Self { Table { e: [None; SLOTS], n: 0 } }
    pub fn len(&self) -> usize { self.n }

    /// Record `p`. `done` reports (and may shrink) an entry's ticket, true when
    /// nothing is pending any more; finished entries are dropped on the way.
    /// Returns an entry that had to be evicted because every slot was taken by
    /// another root (the caller waits for it once the lock is released).
    pub fn record(&mut self, p: Pend, done: &mut dyn FnMut(&mut Pend) -> bool) -> Option<Pend> {
        // Same root: merge into an entry the range overlaps or touches, else
        // remember the nearest one.
        let mut cnt = 0usize;
        let mut near: Option<(usize, usize)> = None; // (gap, index)
        for (i, s) in self.e.iter().enumerate() {
            if let Some(x) = s {
                if x.root != p.root { continue; }
                cnt += 1;
                let gap = if p.start > x.end { p.start - x.end } else if x.start > p.end { x.start - p.end } else { 0 };
                if gap == 0 { self.e[i].as_mut().unwrap().merge(&p); return None; }
                if near.map_or(true, |(g, _)| gap < g) { near = Some((gap, i)); }
            }
        }
        let mut free = None;
        if cnt < RANGES_PER_ROOT {
            for (i, s) in self.e.iter_mut().enumerate() {
                let fin = match s { Some(x) => done(x), None => true };
                if fin {
                    if s.take().is_some() { self.n -= 1; }
                    if free.is_none() { free = Some(i); }
                }
            }
            if let Some(i) = free { self.e[i] = Some(p); self.n += 1; return None; }
        }
        if let Some((_, i)) = near { self.e[i].as_mut().unwrap().merge(&p); return None; }
        self.e[0].replace(p)
    }

    /// Index of an entry of `root` overlapping `[start, end)`.
    pub fn find(&self, root: usize, start: usize, end: usize) -> Option<usize> {
        self.e.iter().position(|s| s.map_or(false, |x| x.overlaps(root, start, end)))
    }

    pub fn get(&mut self, i: usize) -> Option<&mut Pend> { self.e[i].as_mut() }

    pub fn remove(&mut self, i: usize) { if self.e[i].take().is_some() { self.n -= 1; } }

    /// Drop every entry of `root` (the address space is gone).
    pub fn forget(&mut self, root: usize) {
        for s in self.e.iter_mut() {
            if s.map_or(false, |x| x.root == root) { *s = None; self.n -= 1; }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pend(root: usize, start: usize, end: usize, cpus: &[(usize, u64)]) -> Pend {
        let mut p = Pend { root, start, end, mask: 0, gens: [0; 64] };
        for &(c, g) in cpus { p.mask |= 1 << c; p.gens[c] = g; }
        p
    }
    fn never(_: &mut Pend) -> bool { false }

    #[test]
    fn merge_hull_union_newer_gen() {
        let mut a = pend(1, 0x1000, 0x3000, &[(1, 5), (2, 7)]);
        a.merge(&pend(1, 0x2000, 0x9000, &[(2, 9), (3, 4)]));
        assert_eq!((a.start, a.end), (0x1000, 0x9000));
        assert_eq!(a.mask, 0b1110);
        assert_eq!((a.gens[1], a.gens[2], a.gens[3]), (5, 9, 4));
        // An older snapshot never lowers a generation.
        a.merge(&pend(1, 0x1000, 0x2000, &[(2, 3)]));
        assert_eq!(a.gens[2], 9);
    }

    #[test]
    fn record_coalesces_per_root_and_find_overlap() {
        let mut t = Table::new();
        assert!(t.record(pend(1, 0x1000, 0x2000, &[(1, 1)]), &mut never).is_none());
        assert!(t.record(pend(1, 0x1800, 0x3000, &[(1, 2)]), &mut never).is_none()); // overlaps: merges
        assert_eq!(t.len(), 1);
        assert!(t.record(pend(1, 0x8000, 0x9000, &[(1, 3)]), &mut never).is_none()); // disjoint: own entry
        assert_eq!(t.len(), 2);
        assert!(t.find(1, 0x4000, 0x5000).is_none()); // the gap is NOT covered
        assert!(t.find(1, 0x2800, 0x2900).is_some());
        assert!(t.find(1, 0x9000, 0xa000).is_none()); // past it
        assert!(t.find(2, 0x1000, 0x2000).is_none()); // other root
    }

    #[test]
    fn finished_entries_are_reused_and_overflow_evicts() {
        let mut t = Table::new();
        for r in 0..SLOTS { assert!(t.record(pend(r + 1, 0, 0x1000, &[(1, 1)]), &mut never).is_none()); }
        assert_eq!(t.len(), SLOTS);
        // All acknowledged: the next record takes a slot back, no eviction.
        let mut all_done = |_: &mut Pend| true;
        assert!(t.record(pend(99, 0, 0x1000, &[(1, 1)]), &mut all_done).is_none());
        assert_eq!(t.len(), 1);
        for r in 0..SLOTS - 1 { assert!(t.record(pend(100 + r, 0, 0x1000, &[(1, 1)]), &mut never).is_none()); }
        assert_eq!(t.len(), SLOTS);
        // Full of live entries: one is evicted and returned to be waited for.
        let ev = t.record(pend(500, 0, 0x1000, &[(1, 1)]), &mut never);
        assert!(ev.is_some());
        assert_eq!(t.len(), SLOTS);
        assert!(t.find(500, 0, 0x1000).is_some());
    }

    #[test]
    fn multi_range_per_root_folds_nearest_past_limit() {
        let mut t = Table::new();
        for i in 0..RANGES_PER_ROOT {
            let a = 0x10_0000 * (i + 1);
            assert!(t.record(pend(1, a, a + 0x1000, &[(1, 1)]), &mut never).is_none());
        }
        assert_eq!(t.len(), RANGES_PER_ROOT);
        // A fifth, near the first: folds into it (hull), no eviction, no new slot.
        assert!(t.record(pend(1, 0x10_8000, 0x10_9000, &[(2, 1)]), &mut never).is_none());
        assert_eq!(t.len(), RANGES_PER_ROOT);
        assert!(t.find(1, 0x10_4000, 0x10_5000).is_some()); // inside the folded hull
        assert!(t.find(1, 0x15_0000, 0x15_1000).is_none()); // still a gap elsewhere
        assert!(t.find(1, 0x20_0000, 0x20_1000).is_some()); // the others kept
    }

    #[test]
    fn eviction_returns_victim_only_when_root_has_nothing_to_fold_into() {
        let mut t = Table::new();
        for r in 0..SLOTS { assert!(t.record(pend(r + 1, 0, 0x1000, &[(1, 1)]), &mut never).is_none()); }
        // A new root with no entry of its own cannot fold: one entry is evicted.
        let ev = t.record(pend(1000, 0, 0x1000, &[(1, 1)]), &mut never);
        assert!(ev.is_some());
        assert_eq!(t.len(), SLOTS);
        // An existing root folds instead of evicting even when the table is full.
        assert!(t.record(pend(1000, 0x50_0000, 0x50_1000, &[(1, 2)]), &mut never).is_none());
        assert_eq!(t.len(), SLOTS);
    }

    #[test]
    fn forget_and_remove() {
        let mut t = Table::new();
        t.record(pend(1, 0, 0x1000, &[(1, 1)]), &mut never);
        t.record(pend(2, 0, 0x1000, &[(1, 1)]), &mut never);
        t.forget(1);
        assert_eq!(t.len(), 1);
        let i = t.find(2, 0, 0x1000).unwrap();
        t.remove(i);
        assert_eq!(t.len(), 0);
        t.remove(i); // idempotent
        assert_eq!(t.len(), 0);
    }
}
