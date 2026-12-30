//! Sorted index over the VMA table of an address space ([`crate::vmm::AddressSpace`]).
//!
//! The table itself is a `Vec` of slots in no order; this says which slot holds which range, in address order, and
//! where the first gap of a given size is. Entries live in blocks of at most [`CAP`], and the blocks' own summaries
//! (first start, last end, largest gap) are in one array, so with 65 000 VMAs a lookup is two short binary searches
//! and a change moves at most one block and the array of about a thousand summaries. It plays the part of Linux's
//! maple tree with its gap tracking.
//!
//! Ranges never overlap. Nothing here can fail or allocate except [`VmaIndex::prepare`], which is called before a
//! change is begun.

extern crate alloc;
use alloc::vec::Vec;

/// Most entries of a block (3 KiB).
const CAP: usize = 128;
/// First allocation of a block: enough for a small process.
const FIRST: usize = 24;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Entry { pub start: usize, pub end: usize, pub slot: u32 }

struct Block {
    e: Vec<Entry>,
    /// Largest distance from the end of an entry's predecessor (address 0 for the first of all) to its start.
    gap: usize,
    /// No other distance in the block is larger than this (it may be too high). While the largest one stays at or above it
    /// after a change, nobody has to look at all entries again.
    rest: usize,
}

pub struct VmaIndex {
    b: Vec<Block>,
    len: usize,
    /// Sum of the lengths of all ranges, in bytes.
    span: usize,
    /// Memory for the next block, taken by `prepare` for the insert that needs it. Normally without capacity.
    spare: Vec<Entry>,
    /// Where the last change was (block, position). Only a place to look first: a map, its faults and its unmap ask for the
    /// same few entries again and again.
    hot: (usize, usize),
}

impl VmaIndex {
    pub const fn new() -> Self { VmaIndex { b: Vec::new(), len: 0, span: 0, spare: Vec::new(), hot: (0, 0) } }
    pub fn len(&self) -> usize { self.len }
    pub fn is_empty(&self) -> bool { self.len == 0 }
    pub fn span(&self) -> usize { self.span }
    pub fn clear(&mut self) { *self = Self::new(); }

    /// Block whose entries surround `at`: the last one that starts at or below it (0 if none does).
    #[inline]
    fn block_of(&self, at: usize) -> usize { self.b.partition_point(|b| b.e[0].start <= at).saturating_sub(1) }

    /// [`block_of`](Self::block_of) `at`, and the position in it of the first entry that ends above `at` (its length if none
    /// does). There is at least one block.
    #[inline]
    fn place(&self, at: usize) -> (usize, usize) {
        let (bi, i) = self.hot;
        if let Some(b) = self.b.get(bi) {
            for k in [i, i + 1] {
                // The entry before ends at or below `at`, so the block begins below it; this one, or the end of all, is above.
                if k == 0 || k > b.e.len() || b.e[k - 1].end > at { continue; }
                if b.e.get(k).map_or(bi + 1 == self.b.len(), |e| e.end > at) { return (bi, k); }
            }
        }
        let bi = self.block_of(at);
        (bi, self.b[bi].e.partition_point(|e| e.end <= at))
    }

    /// (block, position) of the first entry that ends above `at`.
    #[inline]
    fn seek(&self, at: usize) -> Option<(usize, usize)> {
        if self.b.is_empty() { return None; }
        let (bi, i) = self.place(at);
        if i < self.b[bi].e.len() { Some((bi, i)) } else if bi + 1 < self.b.len() { Some((bi + 1, 0)) } else { None }
    }

    /// The entry with the lowest address that ends above `at`: the one that holds `at`, else the next one.
    #[inline]
    pub fn from(&self, at: usize) -> Option<Entry> { self.seek(at).map(|(b, i)| self.b[b].e[i]) }

    /// The entry that holds `at`.
    #[inline]
    pub fn find(&self, at: usize) -> Option<Entry> { self.from(at).filter(|e| e.start <= at) }

    /// The entry with the highest address that starts below `at`.
    pub fn below(&self, at: usize) -> Option<Entry> {
        if at == 0 || self.b.is_empty() { return None; }
        let (bi, i) = self.place(at - 1);
        let b = &self.b[bi].e;
        b.get(i).filter(|e| e.start < at).or_else(|| b.get(i.checked_sub(1)?)).copied()
    }

    /// All entries that end above `at`, in address order.
    pub fn iter_from(&self, at: usize) -> impl Iterator<Item = Entry> + '_ {
        let (b, i) = self.seek(at).unwrap_or((self.b.len(), 0));
        self.b[b.min(self.b.len())..].iter().enumerate()
            .flat_map(move |(k, blk)| blk.e[if k == 0 { i } else { 0 }..].iter().copied())
    }

    /// Lowest address `a >= from` with `len` free bytes behind it, as far as the entries go (the caller checks its own
    /// upper limit).
    pub fn first_gap(&self, from: usize, len: usize) -> usize {
        let Some((mut bi, mut i)) = self.seek(from) else { return from };
        let mut cur = from;
        while bi < self.b.len() {
            let b = &self.b[bi];
            // A gap counted in `gap` may begin below `from`, so it can only be larger than what is usable.
            if b.gap >= len {
                for e in &b.e[i..] {
                    if e.start > cur && e.start - cur >= len { return cur; }
                    cur = e.end;
                }
            }
            cur = b.e[b.e.len() - 1].end;
            bi += 1;
            i = 0;
        }
        cur
    }

    /// Will an entry at `start` open a new last block? Ranges mostly come with growing addresses, so a full last block
    /// is left full instead of being cut in two.
    fn opens_block(&self, start: usize) -> bool {
        self.b.last().is_none_or(|b| b.e.len() >= CAP && start >= b.e[b.e.len() - 1].end)
    }

    /// Make room for one [`insert`](Self::insert) at `start`. `false`: no memory; the entries are as before.
    #[must_use]
    pub fn prepare(&mut self, start: usize) -> bool {
        if self.opens_block(start) {
            let want = if self.b.is_empty() { FIRST } else { CAP };
            return self.spare.try_reserve_exact(want).is_ok() && self.b.try_reserve(1).is_ok();
        }
        let (bi, _) = self.place(start);
        let n = self.b[bi].e.len();
        if n < self.b[bi].e.capacity() { return true; }
        if n < CAP { return self.b[bi].e.try_reserve_exact((n * 2).clamp(FIRST, CAP) - n).is_ok(); }
        let mut e = Vec::new();
        if e.try_reserve_exact(CAP).is_err() || self.b.try_reserve(1).is_err() { return false; }
        e.extend_from_slice(&self.b[bi].e[n / 2..]);
        self.b[bi].e.truncate(n / 2);
        self.b.insert(bi + 1, Block { e, gap: 0, rest: 0 });
        self.regap(bi);
        self.regap(bi + 1);
        true
    }

    /// Add `[start, end)`, which overlaps no entry. Does not allocate after [`prepare`](Self::prepare) for this `start`.
    pub fn insert(&mut self, start: usize, end: usize, slot: u32) {
        debug_assert!(start < end && self.from(start).is_none_or(|e| e.start >= end));
        let new = Entry { start, end, slot };
        self.len += 1;
        self.span += end - start;
        if self.opens_block(start) {
            let mut e = core::mem::take(&mut self.spare);
            e.push(new);
            self.b.push(Block { e, gap: 0, rest: 0 });
            self.hot = (self.b.len() - 1, 0);
            self.regap(self.b.len() - 1);
            return;
        }
        let (bi, i) = self.place(start);
        self.hot = (bi, i);
        let before = self.end_before(bi, i);
        self.b[bi].e.insert(i, new);
        match self.b[bi].e.get(i + 1).map(|e| e.start) {
            Some(next) => self.regapped(bi, [next - before, 0], [start - before, next - end]),
            None => {
                self.regapped(bi, [0, 0], [start - before, 0]);
                self.next_first(bi, before, end);
            }
        }
    }

    /// Position of the entry that begins at `start`.
    fn at(&self, start: usize) -> Option<(usize, usize)> { self.seek(start).filter(|&(b, i)| self.b[b].e[i].start == start) }

    /// Take out the entry that begins at `start`.
    pub fn remove(&mut self, start: usize) -> Option<Entry> {
        let (bi, i) = self.at(start)?;
        self.hot = (bi, i);
        let before = self.end_before(bi, i);
        let old = self.b[bi].e.remove(i);
        self.len -= 1;
        self.span -= old.end - old.start;
        let n = self.b[bi].e.len();
        if n == 0 {
            self.b.remove(bi);
            if bi < self.b.len() { self.regap(bi); }
            return Some(old);
        }
        // Many small blocks would make every search longer: a small one moves into its neighbour if there is room.
        if n <= CAP / 4 && bi > 0 && self.b[bi - 1].e.len() + n <= CAP / 2 && self.b[bi - 1].e.capacity() >= self.b[bi - 1].e.len() + n {
            let gone = self.b.remove(bi);
            self.b[bi - 1].e.extend_from_slice(&gone.e);
            self.regap(bi - 1);
            if bi < self.b.len() { self.regap(bi); }
            return Some(old);
        }
        match self.b[bi].e.get(i).map(|e| e.start) {
            Some(next) => self.regapped(bi, [old.start - before, next - old.end], [next - before, 0]),
            None => {
                self.regapped(bi, [old.start - before, 0], [0, 0]);
                self.next_first(bi, old.end, before);
            }
        }
        Some(old)
    }

    /// The entry that begins at `start` now ends at `end` (still below its successor).
    pub fn set_end(&mut self, start: usize, end: usize) {
        let Some((bi, i)) = self.at(start) else { debug_assert!(false); return };
        let e = &mut self.b[bi].e[i];
        let was = e.end;
        self.span = self.span - (was - start) + (end - start);
        e.end = end;
        self.hot = (bi, i);
        match self.b[bi].e.get(i + 1).map(|e| e.start) {
            Some(next) => self.regapped(bi, [next - was, 0], [next - end, 0]),
            None => self.next_first(bi, was, end),
        }
    }

    /// The entry that begins at `start` is in another slot now.
    pub fn set_slot(&mut self, start: usize, slot: u32) {
        let Some((bi, i)) = self.at(start) else { debug_assert!(false); return };
        self.b[bi].e[i].slot = slot;
    }

    /// End of the entry before position `i` of block `bi`, 0 for the first of all.
    #[inline]
    fn end_before(&self, bi: usize, i: usize) -> usize {
        if i > 0 { return self.b[bi].e[i - 1].end; }
        bi.checked_sub(1).and_then(|p| self.b[p].e.last()).map_or(0, |e| e.end)
    }

    /// The last end of block `bi` went from `was` to `end`: the first distance of the next block begins there.
    #[inline]
    fn next_first(&mut self, bi: usize, was: usize, end: usize) {
        let Some(first) = self.b.get(bi + 1).map(|b| b.e[0].start) else { return };
        self.regapped(bi + 1, [first - was, 0], [first - end, 0]);
    }

    /// In block `bi` the distances `old` gave way to `new` (0: none). All entries are looked at only if the largest one went
    /// and the block may have a larger one than the new ones.
    #[inline]
    fn regapped(&mut self, bi: usize, old: [usize; 2], new: [usize; 2]) {
        let b = &mut self.b[bi];
        let (big, small) = (new[0].max(new[1]), new[0].min(new[1]));
        if old[0] != b.gap && old[1] != b.gap {
            if big > b.gap { b.rest = b.gap.max(small); b.gap = big; } else { b.rest = b.rest.max(big); }
        } else if big >= b.rest {
            b.rest = b.rest.max(small);
            b.gap = big;
        } else {
            self.regap(bi);
        }
    }

    fn regap(&mut self, bi: usize) {
        let mut end = self.end_before(bi, 0);
        let (mut gap, mut rest) = (0, 0);
        for e in &self.b[bi].e {
            let g = e.start - end;
            if g > gap { rest = gap; gap = g; } else if g > rest { rest = g; }
            end = e.end;
        }
        self.b[bi].gap = gap;
        self.b[bi].rest = rest;
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::collections::BTreeMap;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17;
            (self.0 >> 11) as usize % n
        }
    }

    fn check(x: &VmaIndex, m: &BTreeMap<usize, (usize, u32)>) {
        assert_eq!(x.len(), m.len());
        assert_eq!(x.span(), m.iter().map(|(s, v)| v.0 - s).sum::<usize>());
        assert!(x.iter_from(0).map(|e| (e.start, e.end, e.slot)).eq(m.iter().map(|(&s, v)| (s, v.0, v.1))));
        let mut end = 0;
        for b in &x.b {
            assert!(!b.e.is_empty() && b.e.len() <= CAP);
            let mut gaps = Vec::new();
            for e in &b.e { gaps.push(e.start - end); end = e.end; }
            gaps.sort_unstable();
            assert_eq!(gaps.pop(), Some(b.gap));
            assert!(gaps.pop().unwrap_or(0) <= b.rest);
        }
    }

    fn first_gap(m: &BTreeMap<usize, (usize, u32)>, from: usize, len: usize) -> usize {
        let mut cur = from;
        for (&s, v) in m { if s >= cur && s - cur >= len { break; } cur = cur.max(v.0); }
        cur
    }

    /// Every operation against a plain map, with few and with thousands of entries.
    #[test]
    fn same_answers_as_a_plain_map() {
        for (seed, space, steps) in [(1u64, 40usize, 20_000usize), (2, 3_000, 60_000), (3, 60_000, 60_000)] {
            let mut r = Rng(0x9e37_79b9_7f4a_7c15 ^ seed);
            let (mut x, mut m) = (VmaIndex::new(), BTreeMap::new());
            for step in 0..steps {
                let at = 1 + r.next(space);
                let hit = m.range(..=at).next_back().filter(|(_, v): &(&usize, &(usize, u32))| v.0 > at).map(|(&s, &v)| (s, v));
                assert_eq!(x.find(at).map(|e| (e.start, (e.end, e.slot))), hit);
                assert_eq!(x.below(at).map(|e| e.start), m.range(..at).next_back().map(|(&s, _)| s));
                let next = hit.map(|h| h.0).or(m.range(at..).next().map(|(&s, _)| s));
                assert_eq!(x.from(at).map(|e| e.start), next);
                let len = 1 + r.next(12);
                assert_eq!(x.first_gap(at, len), first_gap(&m, at, len));
                // More removals in the second half: blocks run empty and join.
                match (r.next(if step < steps / 2 { 6 } else { 3 }), hit) {
                    (0 | 1, Some((s, _))) => { assert_eq!(x.remove(s).map(|e| e.start), Some(s)); m.remove(&s); }
                    (2, Some((s, v))) => { x.set_slot(s, step as u32); m.insert(s, (v.0, step as u32)); }
                    (3, Some((s, _))) => {
                        let lim = m.range(s + 1..).next().map_or(space + 20, |(&n, _)| n);
                        let e = s + 1 + r.next(lim - s);
                        x.set_end(s, e);
                        m.get_mut(&s).unwrap().0 = e;
                    }
                    (_, None) => {
                        let lim = m.range(at..).next().map_or(at + 8, |(&n, _)| n.min(at + 8));
                        let e = at + 1 + r.next(lim - at);
                        assert!(x.prepare(at));
                        x.insert(at, e, step as u32);
                        m.insert(at, (e, step as u32));
                    }
                    _ => {}
                }
                if step % 97 == 0 { check(&x, &m); }
            }
            check(&x, &m);
            while let Some((&s, _)) = m.iter().next() { assert!(x.remove(s).is_some()); m.remove(&s); }
            check(&x, &m);
            assert!(x.is_empty() && x.b.is_empty() && x.first_gap(5, 9) == 5);
        }
    }

    /// `prepare` is all the memory an insert takes, also when the block is cut.
    #[test]
    fn insert_after_prepare_never_grows() {
        let mut x = VmaIndex::new();
        let mut r = Rng(7);
        let mut left: Vec<usize> = (1..5_000).collect();
        while !left.is_empty() {
            let at = left.swap_remove(r.next(left.len())) * 2;
            assert!(x.prepare(at));
            if x.opens_block(at) { assert!(x.spare.capacity() > 0 && x.b.len() < x.b.capacity()); }
            else { let b = &x.b[x.block_of(at)].e; assert!(b.len() < b.capacity()); }
            x.insert(at, at + 1, 0);
        }
        assert!(x.b.len() < 5_000 / (CAP / 3));
    }

    #[test]
    fn growing_addresses_fill_the_blocks() {
        let mut x = VmaIndex::new();
        for i in 1..=65_530usize { assert!(x.prepare(i * 2)); x.insert(i * 2, i * 2 + 1, i as u32); }
        assert_eq!(x.b.len(), 65_530usize.div_ceil(CAP));
        assert_eq!(x.first_gap(2, 2), 65_530 * 2 + 1);
        assert_eq!(x.find(77_777 * 1), None);
        assert_eq!(x.find(77_778).unwrap().slot, 77_778 / 2);
    }
}
