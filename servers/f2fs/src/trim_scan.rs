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
    // A segment of 512 blocks has at most 256 runs.
    while seg < a.segs && taken < take && seen < look && runs.capacity() - runs.len() >= 256 {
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
