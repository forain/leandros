//! FITRIM (`fstrim`): tell the disk about free blocks.
//!
//! A block is named only when it is free now AND in the newest checkpoint on the medium: the very set the
//! allocator may hand out (`seg_map`). FITRIM checkpoints first, so what was deleted before the call counts.
//!
//! No device I/O under F2FS_MOUNTS: each batch puts its blocks into `MountState::trim_hold`, which the allocator
//! treats like blocks freed since the checkpoint, drops the lock, discards, and lifts the hold. So nothing is ever
//! allocated, let alone written, while a discard for it is on its way. One FITRIM at a time on a volume; an unmount
//! waits for the batch in flight (`MountState::trim_lock`), so a later mount cannot meet a late discard either.
//! A discard that fails may only have timed out and still be carried out later: its blocks stay out of the allocator's
//! reach until the next boot (`trim_lost`), and `statfs` does not count them as free. Only the blocks of the command that
//! failed: those before it were done, those after it never sent.
//! A segment whose SIT block cannot be read is not free, it is unknown: the FITRIM ends with EIO and discards nothing of
//! that batch.

use super::*;
use trim_scan::{Area, Next, Seg};

/// Blocks by segment.
pub(crate) type SegMaps = alloc::collections::BTreeMap<u32, SegMap>;

pub(crate) const FITRIM: u32 = 0xC018_5879;

/// Segments held per batch; one when space is short, so that a writer next to it still finds room.
const BATCH_SEGS: u32 = 64;
/// Segments looked at per hold of the lock.
const SCAN_SEGS: u32 = 1024;
/// Runs collected per batch; a segment has at most 256.
const RUNS: usize = 1024;

/// One per volume (`MountState::trim_lock`).
pub(crate) type Lock = alloc::sync::Arc<sched::ksync::KMutex<()>>;

/// Blocks of unmounted volumes whose discard got no answer, by device: a later mount keeps away from them, too.
static LOST: spin::Mutex<alloc::vec::Vec<(usize, SegMaps)>> = spin::Mutex::new(alloc::vec::Vec::new());

/// What an earlier mount of `dev` left in `LOST`. It stays there: this mount may still fail.
pub(crate) fn lost_of(dev: usize) -> SegMaps {
    LOST.lock().iter().find(|e| e.0 == dev).map_or(SegMaps::new(), |e| e.1.clone())
}

/// The volume on `dev` goes away; `m` began as `lost_of(dev)`.
pub(crate) fn lost_keep(dev: usize, m: SegMaps) {
    if m.is_empty() { return; }
    let mut l = LOST.lock();
    if let Some(e) = l.iter_mut().find(|e| e.0 == dev) { let old = core::mem::replace(&mut e.1, m); drop(l); drop(old); return; }
    if l.try_reserve(1).is_ok() { l.push((dev, m)); }
}

fn area(ms: &MountState) -> Area { Area { main: ms.sb.main_blkaddr as u64, segs: ms.sb.seg_cnt_main, bps: ms.sb.blocks_per_seg } }

/// Collect and hold the free runs of the next segments from `seg`. Runs with the lock held and, like every request, maybe
/// more than once: everything is set anew. Err: a block of the SIT could not be read; nothing is held then.
fn batch(ms: &mut MountState, seg: u32, range: (u64, u64), min: u32, runs: &mut alloc::vec::Vec<(u32, u32)>) -> Result<Next, ()> {
    runs.clear();
    ms.trim_hold.clear();
    if io_err(ms.dev) { return Err(()); }
    let a = area(ms);
    if ms.read_only || ms.unmounting || a.bps == 0 || a.bps > 512 { return Ok(Next { seg, end: true }); }
    let free = (a.segs as u64 * a.bps as u64).saturating_sub(ms.valid_blocks);
    let take = if free < 4 * BATCH_SEGS as u64 * a.bps as u64 { 1 } else { BATCH_SEGS };
    let mut hold = SegMaps::new();
    ms.cache.read_failed = false;
    let next = trim_scan::collect(a, seg, range, min, take, SCAN_SEGS, runs, &mut hold, |s| {
        // The logs write into their segments without asking for a free one; the reserved heads stay as the checkpoint has them.
        if s == ms.cp.cur_data_segno || s == ms.cp.cur_node_segno || ms.cp.logs.iter().any(|l| l.0 == s) || lx_reserved(ms, s) { return Seg::Skip; }
        match seg_map(ms, s) {
            Some(m) => Seg::Busy(m),
            // Not in memory: this run is done again once the block is; go on to find the others that are missing.
            None if ms.cache.poisoned() => Seg::Skip,
            None => Seg::Unread,
        }
    });
    let failed = core::mem::replace(&mut ms.cache.read_failed, false) || io_err(ms.dev);
    match next {
        Some(n) if !failed => { ms.trim_hold = hold; Ok(n) }
        _ => { runs.clear(); Err(()) }
    }
}

/// `ioctl(FITRIM)` on any file of the volume; `user`: `struct fstrim_range { u64 start, len, minlen }` in bytes of the
/// volume, `len` comes back as the bytes discarded.
pub(crate) fn fitrim(port: u32, pid: u32, user: usize) -> i64 {
    if !vfs_server::cred_of(pid).host_root { return -1; }
    let Some((dev, lock, ro, blocks)) = with_mount(port, |ms| {
        (ms.dev, ms.trim_lock.clone(), ms.read_only, ms.sb.main_blkaddr as u64 + ms.sb.seg_cnt_main as u64 * ms.sb.blocks_per_seg as u64)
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

    let _one = lock.lock();
    let mut rc = if checkpoint_unlocked(port, None, CpWhy::Sync).is_ok() { 0 } else { -5 };
    let (mut done, mut seg) = (0u64, 0u32);
    // A run never spans more than a segment before neighbours are joined, so a larger minimum finds nothing.
    while rc == 0 && min <= 512 {
        if sched::signal::fatal_signal_pending() { rc = -4; break; }
        let Some(n) = with_mount(port, |ms| batch(ms, seg, range, min as u32, &mut runs)) else { rc = -5; break };
        let Ok(n) = n else { rc = -5; break };
        let mut lost = None;
        for &(at, blks) in runs.iter() {
            use drivers::blockdev::{BlkErr, RawWriteErr};
            let sent = core::cell::Cell::new((0u64, 0u64));
            match drivers::blkdev::raw_discard(dev, at as u64 * bs, blks as u64 * bs, &|o, n| { sent.set((o, n)); true }) {
                Ok(()) => done += blks as u64 * bs,
                Err(RawWriteErr::Io(BlkErr::Unsupported)) => { rc = -95; break; }
                Err(RawWriteErr::ReadOnly) => { rc = -30; break; }
                Err(RawWriteErr::Io(_)) => {
                    rc = -5;
                    let (o, n) = sent.get(); // of the last command, in bytes of the volume
                    lost = Some(((o / bs) as u32, ((o + n).div_ceil(bs) - o / bs) as u32));
                    break;
                }
                Err(_) => { rc = -5; break; }
            }
        }
        if !runs.is_empty() {
            let _ = with_mount(port, |ms| {
                if let Some((at, n)) = lost {
                    let a = area(ms);
                    trim_scan::mark(a, &mut ms.trim_lost, at, n);
                    ms.trim_lost_n = trim_scan::count(&ms.trim_lost);
                }
                ms.trim_hold.clear();
            });
        }
        if n.end { break; }
        seg = n.seg;
    }
    if rc != 0 { return rc; }
    if !sched::uaccess::write_user::<[u64; 3]>(user, [start, done, minlen]) { return -14; }
    0
}
