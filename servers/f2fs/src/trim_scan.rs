//! Which blocks a FITRIM batch may name (`trim`): plain arithmetic over segment maps, tested on the host.

use alloc::{collections::BTreeMap, vec::Vec};

/// One bit per block of a segment, set = busy.
type SegMap = [u64; 8];

/// The main area: its first block, its segments, blocks per segment (at most 512).
#[derive(Clone, Copy)]
pub(crate) struct Area { pub main: u64, pub segs: u32, pub bps: u32 }

/// What is known about a segment.
pub(crate) enum Seg {
    Busy(SegMap),
    /// Left out: a log writes there.
    Skip,
    /// Its map could not be read. Nothing is known then, least of all that it is free.
    Unread,
}

pub(crate) struct Next { pub seg: u32, pub end: bool }

/// The free runs `(first, blocks)` of a segment map of `n` blocks, at least `min` long and cut to `[lo, hi)`.
fn free_runs(m: &SegMap, n: u32, lo: u32, hi: u32, min: u32, mut f: impl FnMut(u32, u32)) {
    let hi = hi.min(n);
    let mut b = lo;
    while b < hi {
        if m[b as usize / 64] & (1u64 << (b % 64)) != 0 { b += 1; continue; }
        let from = b;
        while b < hi && m[b as usize / 64] & (1u64 << (b % 64)) == 0 { b += 1; }
        if b - from >= min { f(from, b - from); }
    }
}

/// Collect the free runs of the segments from `seg` on inside the blocks `[lo, hi)`: `runs` (never more than its capacity)
/// and the same blocks by segment in `hold`. Stops after `take` segments with free runs or `look` segments seen.
/// None when a map could not be read: `runs` and `hold` are empty then, whatever was found before.
pub(crate) fn collect(a: Area, mut seg: u32, (lo, hi): (u64, u64), min: u32, take: u32, look: u32, runs: &mut Vec<(u32, u32)>,
                      hold: &mut BTreeMap<u32, SegMap>, mut map: impl FnMut(u32) -> Seg) -> Option<Next> {
    runs.clear();
    hold.clear();
    let (mut taken, mut seen) = (0, 0);
    // The most runs a segment can have: each is `min` blocks or more, with a busy one before the next.
    let most = (a.bps as usize + 1) / (min.max(1) as usize + 1);
    while seg < a.segs && taken < take && seen < look && runs.capacity() - runs.len() >= most {
        let s = seg;
        seg += 1;
        seen += 1;
        let base = a.main + s as u64 * a.bps as u64;
        if base >= hi { return Some(Next { seg: a.segs, end: true }); }
        if base + a.bps as u64 <= lo { continue; }
        let m = match map(s) {
            Seg::Busy(m) => m,
            Seg::Skip => continue,
            Seg::Unread => { runs.clear(); hold.clear(); return None; }
        };
        let mut h: SegMap = [0; 8];
        free_runs(&m, a.bps, lo.saturating_sub(base) as u32, (hi - base).min(a.bps as u64) as u32, min, |b, n| {
            for x in b..b + n { h[x as usize / 64] |= 1u64 << (x % 64); }
            let at = (base + b as u64) as u32;
            // Neighbours over a segment border become one request.
            match runs.last_mut() {
                Some(r) if r.0 + r.1 == at => r.1 += n,
                _ => runs.push((at, n)),
            }
        });
        if h != [0; 8] {
            hold.insert(s, h);
            taken += 1;
        }
    }
    Some(Next { seg, end: seg >= a.segs })
}

/// What the `discard` mount option may name of a segment: of the blocks that were `freed`, those that are not `busy` now.
pub(crate) fn only_freed(busy: &SegMap, freed: &SegMap) -> SegMap { core::array::from_fn(|w| busy[w] | !freed[w]) }

/// Freed blocks by segment, in the order of the segments. All of its memory is taken when it is made: it is filled under the mount lock.
pub(crate) struct Queue { v: Vec<(u32, SegMap)>, cap: usize }

impl Queue {
    /// Room for `cap` segments. None: no memory.
    pub(crate) fn new(cap: usize) -> Option<Queue> {
        let mut v = Vec::new();
        v.try_reserve_exact(cap).ok()?;
        Some(Queue { v, cap })
    }
    /// Add the blocks a checkpoint has just freed; what does not fit is forgotten (fstrim finds it).
    pub(crate) fn add(&mut self, freed: &BTreeMap<u32, SegMap>) {
        let old = self.v.len();
        for (&s, m) in freed {
            match self.v[..old].binary_search_by_key(&s, |e| e.0) {
                Ok(i) => for w in 0..8 { self.v[i].1[w] |= m[w]; },
                Err(_) if self.v.len() < self.cap => self.v.push((s, *m)),
                Err(_) => {}
            }
        }
        if old != 0 && self.v.len() > old { self.v.sort_unstable_by_key(|e| e.0); }
    }
    pub(crate) fn is_empty(&self) -> bool { self.v.is_empty() }
    pub(crate) fn first(&self) -> Option<u32> { self.v.first().map(|e| e.0) }
    pub(crate) fn get(&self, s: u32) -> Option<&SegMap> { self.v.binary_search_by_key(&s, |e| e.0).ok().map(|i| &self.v[i].1) }
    /// Forget the segments below `s`.
    pub(crate) fn drop_below(&mut self, s: u32) { self.v.drain(..self.v.partition_point(|e| e.0 < s)); }
    pub(crate) fn clear(&mut self) { self.v.clear(); }
}

/// How many blocks a map names.
pub(crate) fn count(m: &BTreeMap<u32, SegMap>) -> u64 { m.values().flatten().map(|w| w.count_ones() as u64).sum() }

/// Add the blocks `[at, at + n)` of the volume to the map by segment `m`.
pub(crate) fn mark(a: Area, m: &mut BTreeMap<u32, SegMap>, at: u32, n: u32) {
    for b in at as u64..at as u64 + n as u64 {
        let Some(o) = b.checked_sub(a.main) else { continue };
        let (s, x) = ((o / a.bps as u64) as u32, (o % a.bps as u64) as usize);
        if s < a.segs { m.entry(s).or_insert([0; 8])[x / 64] |= 1u64 << (x % 64); }
    }
}
