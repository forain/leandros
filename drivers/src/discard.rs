//! What a disk announces about discard (TRIM) and how a request is cut to it. Pure arithmetic: a discard
//! destroys data, so everything here is host-tested (`drivers/flush-tests`).
//!
//! A range only ever shrinks: a command starts and ends on the device's granules INSIDE the request, so a
//! device that rounds outwards still touches nothing else. What does not fill a granule is left alone.

use crate::blockdev::DiscardLimits;

/// Largest discard sent as one command, whatever the device allows; keeps it well within the time limits.
pub const MAX_BYTES: u64 = 1 << 30;

/// Limits that can be used: non-zero values, and room for at least one whole granule per command.
pub fn usable(l: DiscardLimits) -> Option<DiscardLimits> {
    if l.granularity == 0 || l.max < l.granularity { return None; }
    Some(DiscardLimits { alignment: l.alignment % l.granularity, ..l })
}

/// The commands `(first sector, sectors)` for `[start, start + n)`, in order.
#[derive(Debug, Clone)]
pub struct Pieces { at: u64, end: u64, step: u64 }

/// `ss`: bytes per logical sector (for [`MAX_BYTES`]).
pub fn pieces(start: u64, n: u64, l: DiscardLimits, ss: u32) -> Pieces {
    let none = Pieces { at: 0, end: 0, step: 1 };
    let (Some(l), Some(stop)) = (usable(l), start.checked_add(n)) else { return none };
    let (g, a) = (l.granularity as u64, l.alignment as u64);
    // Granule borders are at `a + k * g`; below `a` there is no whole granule to name.
    let up = |x: u64| if x <= a { Some(a) } else { (x - a).div_ceil(g).checked_mul(g)?.checked_add(a) };
    let Some(at) = up(start) else { return none };
    if stop < a { return none; }
    let end = a + (stop - a) / g * g;
    let max = (l.max as u64).min(MAX_BYTES / ss.max(1) as u64);
    let step = max / g * g;
    if at >= end || step == 0 { return none; }
    Pieces { at, end, step }
}

impl Iterator for Pieces {
    type Item = (u64, u32);
    fn next(&mut self) -> Option<(u64, u32)> {
        if self.at >= self.end { return None; }
        let n = self.step.min(self.end - self.at);
        let r = (self.at, n as u32);
        self.at += n;
        Some(r)
    }
}

/// virtio-blk (virtio 1.2, 5.2.4): `max_discard_sectors`, `max_discard_seg` and `discard_sector_alignment` from the
/// device configuration, all in 512-byte units; `blk_size` in bytes when the device offers F_BLK_SIZE. A device that
/// names no maximum does not discard here.
pub fn virtio_limits(max_sectors: u32, max_seg: u32, align: u32, blk_size: Option<u32>) -> Option<DiscardLimits> {
    if max_sectors == 0 || max_seg == 0 { return None; }
    let bs = match blk_size { None => 1, Some(b) if b >= 512 && b % 512 == 0 => b / 512, Some(_) => return None };
    let al = align.max(1);
    // Both must hold: the smallest common multiple.
    let g = al as u64 / gcd(al, bs) as u64 * bs as u64;
    usable(DiscardLimits { granularity: u32::try_from(g).ok()?, alignment: 0, max: max_sectors })
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 { (a, b) = (b, a % b); }
    a
}
