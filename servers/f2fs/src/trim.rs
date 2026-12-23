//! FITRIM (`fstrim`): tell the disk about free blocks.
//!
//! A block is named only when it is free now AND in the newest checkpoint on the medium: the very set the
//! allocator may hand out (`seg_busy_map`). FITRIM checkpoints first, so what was deleted before the call counts.
//!
//! No device I/O under F2FS_MOUNTS: each batch puts its blocks into `MountState::trim_hold`, which the allocator
//! treats like blocks freed since the checkpoint, drops the lock, discards, and lifts the hold. So nothing is ever
//! allocated, let alone written, while a discard for it is on its way. One FITRIM at a time (`TRIM`); an unmount
//! waits for the batch in flight (`drain`), so a later mount cannot meet a late discard either.

use super::*;

pub(crate) const FITRIM: u32 = 0xC018_5879;

/// Segments held per batch; one when space is short, so that a writer next to it still finds room.
const BATCH_SEGS: u32 = 64;
/// Segments looked at per hold of the lock.
const SCAN_SEGS: u32 = 1024;
/// Runs collected per batch; a segment has at most 256.
const RUNS: usize = 1024;

static TRIM: sched::ksync::KMutex<()> = sched::ksync::KMutex::new(());

/// Wait until no discard is on its way. The volume is already marked `unmounting`, so none starts after it.
pub(crate) fn drain() { drop(TRIM.lock()); }

/// The free runs `(first, blocks)` of a segment map (bit set = busy) of `n` blocks, at least `min` long and cut to `[lo, hi)`.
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

struct Next { seg: u32, end: bool }

/// Collect and hold the free runs of the next segments from `seg`. Runs with the lock held and, like every request, maybe
/// more than once: everything is set anew.
fn batch(ms: &mut MountState, mut seg: u32, (lo, hi): (u64, u64), min: u32, runs: &mut alloc::vec::Vec<(u32, u32)>) -> Next {
    runs.clear();
    ms.trim_hold.clear();
    let stop = Next { seg, end: true };
    if ms.read_only || ms.unmounting || io_err(ms.dev) { return stop; }
    let bps = ms.sb.blocks_per_seg;
    let segs = ms.sb.seg_cnt_main;
    if bps == 0 || bps > 512 { return stop; }
    let main = ms.sb.main_blkaddr as u64;
    let free = (segs as u64 * bps as u64).saturating_sub(ms.valid_blocks);
    let take = if free < 4 * BATCH_SEGS as u64 * bps as u64 { 1 } else { BATCH_SEGS };
    let (mut taken, mut seen) = (0, 0);
    while seg < segs && taken < take && seen < SCAN_SEGS && runs.capacity() - runs.len() >= 256 {
        let s = seg;
        seg += 1;
        seen += 1;
        let base = main + s as u64 * bps as u64;
        if base >= hi { return Next { seg: segs, end: true }; }
        if base + bps as u64 <= lo { continue; }
        // The logs write into their segments without asking for a free one; the reserved heads stay as the checkpoint has them.
        if s == ms.cp.cur_data_segno || s == ms.cp.cur_node_segno || ms.cp.logs.iter().any(|l| l.0 == s) || lx_reserved(ms, s) { continue; }
        let m = seg_busy_map(ms, s);
        let mut hold: SegMap = [0; 8];
        free_runs(&m, bps, lo.saturating_sub(base) as u32, (hi - base).min(bps as u64) as u32, min, |b, n| {
            for x in b..b + n { hold[x as usize / 64] |= 1u64 << (x % 64); }
            let at = (base + b as u64) as u32;
            // Neighbours over a segment border become one request.
            match runs.last_mut() {
                Some(r) if r.0 + r.1 == at => r.1 += n,
                _ => runs.push((at, n)),
            }
        });
        if hold != [0; 8] {
            ms.trim_hold.insert(s, hold);
            taken += 1;
        }
    }
    Next { seg, end: seg >= segs }
}

/// `ioctl(FITRIM)` on any file of the volume; `user`: `struct fstrim_range { u64 start, len, minlen }` in bytes of the
/// volume, `len` comes back as the bytes discarded.
pub(crate) fn fitrim(port: u32, pid: u32, user: usize) -> i64 {
    if !vfs_server::cred_of(pid).host_root { return -1; }
    let Some((dev, ro, blocks)) = with_mount(port, |ms| {
        (ms.dev, ms.read_only, ms.sb.main_blkaddr as u64 + ms.sb.seg_cnt_main as u64 * ms.sb.blocks_per_seg as u64)
    }) else { return -5 };
    let Some([unit, _, max]) = drivers::blkdev::discard_info(dev) else { return -95 };
    if max == 0 { return -95; }
    if ro { return -30; }
    let Some([start, len, minlen]) = sched::uaccess::read_user::<[u64; 3]>(user) else { return -14 };
    let bs = BLOCK_SIZE as u64;
    if start / bs >= blocks || len < bs { return -22; }
    let range = (start.div_ceil(bs), (start.saturating_add(len) / bs).min(blocks));
    // Shorter runs than the disk's unit would do nothing.
    let min = minlen.max(unit).div_ceil(bs).max(1);
    let mut runs = alloc::vec::Vec::new();
    if runs.try_reserve_exact(RUNS).is_err() { return -12; }

    let _one = TRIM.lock();
    let mut rc = if checkpoint_unlocked(port, None, CpWhy::Sync).is_ok() { 0 } else { -5 };
    let (mut done, mut seg) = (0u64, 0u32);
    // A run never spans more than a segment before neighbours are joined, so a larger minimum finds nothing.
    while rc == 0 && min <= 512 {
        if sched::signal::fatal_signal_pending() { rc = -4; break; }
        let Some(n) = with_mount(port, |ms| batch(ms, seg, range, min as u32, &mut runs)) else { rc = -5; break };
        for &(at, blks) in runs.iter() {
            use drivers::blockdev::{BlkErr, RawWriteErr};
            match drivers::blkdev::raw_discard(dev, at as u64 * bs, blks as u64 * bs) {
                Ok(()) => done += blks as u64 * bs,
                Err(RawWriteErr::Io(BlkErr::Unsupported)) => { rc = -95; break; }
                Err(RawWriteErr::ReadOnly) => { rc = -30; break; }
                Err(_) => { rc = -5; break; }
            }
        }
        if !runs.is_empty() { let _ = with_mount(port, |ms| ms.trim_hold.clear()); }
        if n.end { break; }
        seg = n.seg;
    }
    if rc != 0 { return rc; }
    if !sched::uaccess::write_user::<[u64; 3]>(user, [start, done, minlen]) { return -14; }
    0
}
