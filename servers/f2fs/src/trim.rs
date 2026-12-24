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
//!
//! The `discard` mount option ([`set_discard`], off by default) does the same for what is deleted, without being asked: every checkpoint
//! hands the blocks it freed to `MountState::trim_queue`, and a thread takes them from there a second later, in the same batches. The queue only
//! says where to look. Whether a block may be named is decided when the batch is made, by the same map as for FITRIM, so one that
//! was allocated again meanwhile is not in it, and the queue keeps nothing from the allocator.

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

/// The `discard` option: segments in the queue, and the shortest run that is sent (64 KiB, as Linux's f2fs in the background).
const QUEUE_SEGS: usize = 4096;
const ONLINE_MIN: u64 = 64 << 10;
/// Runs per second and volume. A segment has at most 30 of `ONLINE_MIN`.
const ONLINE_RUNS: usize = 256;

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
/// more than once: everything is set anew. Err: a block of the SIT could not be read; nothing is held then. `queued`: only what is in
/// `trim_queue`, from its first segment on; it is taken out of there.
fn batch(ms: &mut MountState, seg: u32, range: (u64, u64), min: u32, runs: &mut alloc::vec::Vec<(u32, u32)>, queued: bool) -> Result<Next, ()> {
    runs.clear();
    ms.trim_hold.clear();
    if io_err(ms.dev) { return Err(()); }
    let a = area(ms);
    if ms.read_only || ms.unmounting || a.bps == 0 || a.bps > 512 { return Ok(Next { seg, end: true }); }
    let seg = if queued {
        match ms.trim_queue.as_ref().and_then(|q| q.first()) { Some(s) => s, None => return Ok(Next { seg, end: true }) }
    } else { seg };
    let free = (a.segs as u64 * a.bps as u64).saturating_sub(ms.valid_blocks);
    let take = if free < 4 * BATCH_SEGS as u64 * a.bps as u64 { 1 } else { BATCH_SEGS };
    let mut hold = SegMaps::new();
    ms.cache.read_failed = false;
    let next = trim_scan::collect(a, seg, range, min, take, SCAN_SEGS, runs, &mut hold, |s| {
        let freed = if queued {
            match ms.trim_queue.as_ref().and_then(|q| q.get(s)) { Some(m) => Some(*m), None => return Seg::Skip }
        } else { None };
        // The logs write into their segments without asking for a free one; the reserved heads stay as the checkpoint has them.
        if s == ms.cp.cur_data_segno || s == ms.cp.cur_node_segno || ms.cp.logs.iter().any(|l| l.0 == s) || lx_reserved(ms, s) { return Seg::Skip; }
        match seg_map(ms, s) {
            Some(m) => Seg::Busy(freed.map_or(m, |f| trim_scan::only_freed(&m, &f))),
            // Not in memory: this run is done again once the block is; go on to find the others that are missing.
            None if ms.cache.poisoned() => Seg::Skip,
            None => Seg::Unread,
        }
    });
    let failed = core::mem::replace(&mut ms.cache.read_failed, false) || io_err(ms.dev);
    match next {
        Some(n) if !failed => {
            ms.trim_hold = hold;
            // A run that is done again needs the queue as it was.
            if let (true, false, Some(q)) = (queued, ms.cache.poisoned(), ms.trim_queue.as_mut()) {
                if n.end { q.clear(); } else { q.drop_below(n.seg); }
            }
            Ok(n)
        }
        _ => { runs.clear(); Err(()) }
    }
}

/// Discard the `runs` that a batch holds on the volume of `port` and lift the hold: 0 or the errno, and the blocks discarded.
fn send(dev: usize, port: u32, runs: &[(u32, u32)]) -> (i64, u64) {
    use drivers::blockdev::{BlkErr, RawWriteErr};
    let bs = BLOCK_SIZE as u64;
    let (mut rc, mut done, mut lost) = (0, 0, None);
    for &(at, blks) in runs {
        let sent = core::cell::Cell::new((0u64, 0u64));
        match drivers::blkdev::raw_discard(dev, at as u64 * bs, blks as u64 * bs, &|o, n| { sent.set((o, n)); true }) {
            Ok(()) => done += blks as u64,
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
    (rc, done)
}

/// A checkpoint is on the medium: the blocks it freed (`prot_inflight`) may be used again.
pub(crate) fn freed(ms: &mut MountState) {
    if let Some(q) = ms.trim_queue.as_mut() {
        q.add(&ms.prot_inflight);
    }
    ms.prot_inflight.clear();
}

/// The volumes with the `discard` option, by port (0: free place). A port that is not mounted any more leaves at the next round.
static ONLINE: spin::Mutex<[u32; MAX_MOUNTS]> = spin::Mutex::new([0; MAX_MOUNTS]);
/// Held while the option of a volume and its place in `ONLINE` change together.
static SWITCH: sched::ksync::KMutex<()> = sched::ksync::KMutex::new(());
static WAKE: sched::ksync::KSemaphore = sched::ksync::KSemaphore::new(0);
static STARTED: atomic::AtomicBool = atomic::AtomicBool::new(false);

/// The `discard` (`on`) or `nodiscard` mount option of the volume on `port`. Whether it is on afterwards: a disk without discard keeps it off.
pub fn set_discard(port: u32, on: bool) -> bool {
    let _one = SWITCH.lock();
    let Some(dev) = with_mount(port, |ms| ms.dev) else { return false };
    let mut on = on;
    if on && !drivers::blkdev::discard_info(dev).is_some_and(|i| i[2] != 0) {
        dbg_str("[F2FS] mount option discard: the disk has no discard, the option stays off\n");
        on = false;
    }
    if on && !STARTED.swap(true, atomic::Ordering::AcqRel)
        && sched::spawn(worker, 0).map(|p| sched::set_comm(p, b"f2fs-discard")).is_none() {
        STARTED.store(false, atomic::Ordering::Release);
        on = false;
    }
    if on {
        let mut l = ONLINE.lock();
        if !l.contains(&port) {
            match l.iter_mut().find(|p| **p == 0) { Some(p) => *p = port, None => on = false }
        }
    }
    // The memory of the queue comes and goes outside the mount lock.
    let mut spare = if on { trim_scan::Queue::new(QUEUE_SEGS) } else { None };
    on = with_mount(port, |ms| {
        if !on { if let Some(q) = ms.trim_queue.take() { spare = Some(q); } } else if ms.trim_queue.is_none() { ms.trim_queue = spare.take(); }
        ms.trim_queue.is_some()
    }).unwrap_or(false);
    drop(spare);
    vfs_server::set_mount_discard(port, on);
    if on { WAKE.up(); }
    on
}

fn worker() -> ! {
    loop {
        let ports = *ONLINE.lock();
        let any = ports.iter().any(|&p| p != 0);
        let _ = WAKE.down_timeout(if any { 1_000_000_000 } else { 60_000_000_000 });
        for port in ports.into_iter().filter(|&p| p != 0) {
            if online(port) { continue; }
            let _one = SWITCH.lock();
            if with_mount(port, |ms| ms.trim_queue.is_some()) == Some(true) { continue; }
            for p in ONLINE.lock().iter_mut().filter(|p| **p == port) { *p = 0; }
        }
    }
}

/// One batch of the queue of `port`. False: the option is not on (any more).
pub(crate) fn online(port: u32) -> bool {
    let Some(Some((dev, lock, idle))) = with_mount(port, |ms| ms.trim_queue.as_ref().map(|q| (ms.dev, ms.trim_lock.clone(), q.is_empty() || ms.read_only))) else { return false };
    if idle { return true; }
    let bs = BLOCK_SIZE as u64;
    let unit = drivers::blkdev::discard_info(dev).map_or(u64::MAX, |i| if i[2] == 0 { u64::MAX } else { i[0] });
    let min = unit.max(ONLINE_MIN).div_ceil(bs);
    let mut runs = alloc::vec::Vec::new();
    if runs.try_reserve_exact(ONLINE_RUNS).is_err() { return true; }
    let rc = if min > 512 { -95 } else {
        let _one = lock.lock();
        // The volume may have been unmounted while the lock was awaited, and another one be on the port.
        match with_mount(port, |ms| if ms.dev == dev { Some(batch(ms, 0, (0, u64::MAX), min as u32, &mut runs, true)) } else { None }) {
            Some(Some(Ok(_))) => send(dev, port, &runs).0,
            Some(Some(Err(()))) => -5,
            Some(None) => return true, // the next round asks the new disk for its limits
            None => return false,
        }
    };
    if rc == 0 { return true; }
    dbg_str("[F2FS] mount option discard: switched off after error "); dbg_dec((-rc) as usize); dbg_str("\n");
    set_discard(port, false);
    false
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
    match trim_volume(port, dev, &lock, range, min) {
        Err(e) => e,
        Ok(done) => if sched::uaccess::write_user::<[u64; 3]>(user, [start, done, minlen]) { 0 } else { -14 },
    }
}

/// FITRIM of the blocks in `range` that lie in runs of `min` and more: the bytes, or the errno.
pub(crate) fn trim_volume(port: u32, dev: usize, lock: &Lock, range: (u64, u64), min: u64) -> Result<u64, i64> {
    let bs = BLOCK_SIZE as u64;
    let mut runs = alloc::vec::Vec::new();
    if runs.try_reserve_exact(RUNS).is_err() { return Err(-12); }

    let _one = lock.lock();
    let mut rc = if checkpoint_unlocked(port, None, CpWhy::Sync).is_ok() { 0 } else { -5 };
    let (mut done, mut seg) = (0u64, 0u32);
    // A run never spans more than a segment before neighbours are joined, so a larger minimum finds nothing.
    while rc == 0 && min <= 512 {
        if sched::signal::fatal_signal_pending() { rc = -4; break; }
        let Some(n) = with_mount(port, |ms| batch(ms, seg, range, min as u32, &mut runs, false)) else { rc = -5; break };
        let Ok(n) = n else { rc = -5; break };
        let (e, blks) = send(dev, port, &runs);
        rc = e;
        done += blks * bs;
        if n.end { break; }
        seg = n.seg;
    }
    if rc != 0 { Err(rc) } else { Ok(done) }
}
