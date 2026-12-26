//! O_DIRECT write without a copy: the device reads the caller's pinned pages and writes them over blocks the file has already.
//! `f2fs.diozc=1` on the command line, off by default. Everything that is not plainly safe goes through [`write_at`].
//!
//! One piece: **plan** under the lock, **pin** with no lock (it may fault on a file of this volume), **transfer** without the lock
//! but under a [`DioHold`], **end** under the lock. Only blocks that are *settled* ([`durable::is_settled`]) are written this way:
//! no fsync record, present or future, has their checksum, and no journal has an image that the next mount would write over them.
//! That can only change by a write to the file, which shows in `gen_slot`, or later in the `blk_gen` of the block.
use super::*;
use atomic::Ordering::*;

const MAX: usize = DIO_ZC_MAX / BLOCK_SIZE;

static ON: atomic::AtomicBool = atomic::AtomicBool::new(false);
/// The knob, read again by each mount.
pub(crate) fn read_knob() { ON.store(drivers::nvidia_probe::cmdline_opt("f2fs.diozc").is_some_and(|v| v != 0), Relaxed); }
#[inline]
pub(crate) fn on() -> bool { ON.load(Relaxed) }

/// Pieces of a volume between the start of the transfer and the end of the piece. A volume that shall take no more writes sets
/// `dio_nowr` or `unmounting` under its lock and then waits for this to be 0, without the lock: the end of a piece needs it.
pub(crate) type Running = alloc::sync::Arc<atomic::AtomicU32>;
struct Run1(Running);
impl Run1 {
    fn new(r: &Running) -> Self { r.fetch_add(1, AcqRel); sched::ksync::must_finish_begin(); Run1(r.clone()) }
}
impl Drop for Run1 {
    fn drop(&mut self) { self.0.fetch_sub(1, AcqRel); sched::ksync::must_finish_end(); }
}
/// The driver's time limit bounds this: a command that never completed is no longer counted (`hung`).
pub(crate) fn drain(r: &Running) { while r.load(Acquire) != 0 { nap(100_000); } }

/// Devices with a write that never completed: (device, its `dma_epoch` then). Until the controller was stopped the write can still
/// land, also after the volume was unmounted, on blocks that belong to another file by then.
struct Late { e: [(usize, u64); 16], n: usize, full: bool }
static LATE: Mutex<Late> = Mutex::new(Late { e: [(0, 0); 16], n: 0, full: false });
fn note_late(dev: usize, epoch: u64) {
    let mut l = LATE.lock();
    let n = l.n;
    if n == l.e.len() { l.full = true; } else { l.e[n] = (dev, epoch); l.n = n + 1; }
}
/// A mount of `dev` must not write.
pub(crate) fn late(dev: usize) -> bool {
    let mut l = LATE.lock();
    let mut i = 0;
    while i < l.n {
        let (d, epoch) = l.e[i];
        if virtio_blk::dma_epoch(d) > epoch { l.n -= 1; let n = l.n; l.e[i] = l.e[n]; } else { i += 1; }
    }
    let n = l.n;
    l.full || l.e[..n].iter().any(|&(d, _)| d == dev)
}

/// Where the pages of the caller come from (the host test has no address space to pin).
pub(crate) trait Pin {
    /// Pin the pages at `va`.
    fn pin(&self, va: usize, out: &mut [u64]) -> bool;
    fn unpin(&self, pages: &[u64]);
}
struct UserPages;
impl Pin for UserPages {
    fn pin(&self, va: usize, out: &mut [u64]) -> bool { sched::pin_user_pages(va, false, out) }
    fn unpin(&self, pages: &[u64]) { sched::unpin_user_pages(pages) }
}

struct Plan { dev: usize, phys: u64, np: usize, gen: u32, gens: [u32; MAX], running: Running }

enum Piece {
    /// So many bytes are written.
    Done(usize),
    /// So many bytes have to go through the cache.
    Copy(usize),
    Fail(isize),
}

/// The file may be written by this descriptor, and it is still the one that was planned for.
fn may_write(ms: &MountState, slot: usize, ino: u32) -> bool { of_ino(ms, slot) == Some((ino, true)) }

fn takes_writes(ms: &MountState) -> bool { !ms.read_only && !ms.unmounting && !ms.dio_nowr && !io_err(ms.dev) && !ms.dur.commit_unknown }

/// `rest`: what is left of the request; `Err` = how much of it to copy.
fn plan(ms: &mut MountState, slot: usize, ino: u32, pos: u64, rest: usize) -> core::result::Result<Plan, usize> {
    let first_len = rest.min(DIO_ZC_MAX);
    if !takes_writes(ms) || ms.dur.lx.is_some() || !ms.cache.jh.on() || !may_write(ms, slot, ino) { return Err(rest); }
    let at = nat_lookup(ms, ino);
    let (size, mode) = { let b = ms.cache.read(ms.dev, at as u64); (inode_size(b), inode_mode(b)) };
    // (set-ID bits go before the data changes)
    if xattr::setid_kill_bits(mode) != 0 || pos >= size { return Err(rest); }
    let len = (first_len as u64).min(size - pos) as usize & !(BLOCK_SIZE - 1);
    if len < DIO_ZC_MIN { return Err(rest); }
    let m = f2fs_iomap(ms, ino, pos, len as u64);
    let fscore::IoMapKind::Mapped { sector, .. } = m.kind else { return Err(first_len) };
    let phys = sector / (BLOCK_SIZE as u64 / 512);
    let mut np = (m.len.min(len as u64) / BLOCK_SIZE as u64) as usize;
    np = (0..np).find(|&i| {
        let b = phys + i as u64;
        !durable::is_settled(ms, b) || ms.cache.find(b).is_some_and(|s| ms.cache.pinned(s))
    }).unwrap_or(np);
    if np * BLOCK_SIZE < DIO_ZC_MIN { return Err(first_len); }
    let mut p = Plan { dev: ms.dev, phys, np, gen: gen_slot(ms.port, ino).load(Acquire), gens: [0; MAX], running: ms.dio_running.clone() };
    if !ms.cache.poisoned() {
        for i in 0..np {
            ms.cache.forget_clean(phys + i as u64);
            p.gens[i] = ms.cache.blk_gen(phys + i as u64);
        }
    }
    Ok(p)
}

/// The transfer may start: nothing has changed since the plan, and nobody waits for the file or the volume.
fn start(port: u32, slot: usize, ino: u32, p: &Plan) -> Option<(DioHold, Run1)> {
    let ms = lock_vol(port)?;
    if ms.dev != p.dev || !takes_writes(&ms) || !may_write(&ms, slot, ino) || dio_gated(port, ino) || gen_slot(port, ino).load(Acquire) != p.gen { return None; }
    // (the simulated power cut stops these writes, too)
    if !durable::crash_pass(p.dev, p.np as u64) { return None; }
    Some((DioHold::new(port, ino)?, Run1::new(&p.running)))
}

/// Take the file's pages at `pos` out of the page cache, as Linux does before and after a direct write. False: some have to stay (a
/// mapping shows them, somebody has them pinned, or they are not written back). Then the bytes go through the cache, which is the
/// only way that such a page and the medium get the same ones: the caller may change its buffer while the device reads it, and a copy
/// from the buffer afterwards would not be what the device took. A page of the buffer that is itself one of these is pinned.
fn uncache(port: u32, ino: u32, pos: u64, np: usize) -> bool {
    let first = pos / BLOCK_SIZE as u64;
    mm::pagecache::drop_unused_range(page_cache_key(port, ino), first, first + np as u64 - 1) == 0
}

fn frame(pages: &[u64], i: usize) -> *const u8 { mm::phys_to_virt(pages[i] as usize) as *const u8 }

/// The medium has new contents of `np` blocks at `phys`: no older ones may stay in the block cache or enter it, and reads of the file
/// that are under way start again. (Its pages: `uncache`.)
fn publish(ms: &mut MountState, ino: u32, phys: u64, np: usize) {
    for b in phys..phys + np as u64 {
        ms.cache.forget_clean(b);
        ms.cache.bump_gen(b);
    }
    data_changed(ms, ino);
}

/// The device has written the piece. Ok(bytes), or the errno with nothing of it done. May run several times (`with_mount`).
fn end(ms: &mut MountState, slot: usize, ino: u32, pos: u64, p: &Plan, pages: &[u64], cred: &xattr::Cred) -> core::result::Result<usize, i32> {
    let len = pages.len() * BLOCK_SIZE;
    let failed = if io_err(ms.dev) { -5 } else if ms.read_only { -30 } else { 0 };
    let at = nat_lookup(ms, ino);
    // (0: the file is gone, which an open descriptor rules out)
    let there = at != 0 && of_ino(ms, slot).is_some_and(|x| x.0 == ino) && {
        let size = inode_size(ms.cache.read(ms.dev, at as u64));
        let m = f2fs_iomap(ms, ino, pos, len as u64);
        let first = p.phys * (BLOCK_SIZE as u64 / 512);
        size >= pos + len as u64 && m.len >= len as u64 && matches!(m.kind, fscore::IoMapKind::Mapped { sector, .. } if sector == first)
    };
    if failed != 0 {
        // Nothing can be recorded any more, but the blocks have changed.
        if there && !ms.cache.poisoned() {
            if !uncache(ms.port, ino, pos, pages.len()) {
                // The volume takes no copy any more: what a mapping shows gets the bytes the buffer has now.
                // The pages are read through the direct map: a fault under the lock could wait for this very volume.
                mm::pagecache::wt_update(page_cache_key(ms.port, ino), pos, len, |at, d, n| {
                    // (`pos` is a multiple of the page size, so these are parts of one page)
                    // SAFETY: a pinned frame and a frame of the page cache, both in the direct map; they may be the same one.
                    unsafe { core::ptr::copy(frame(pages, at / BLOCK_SIZE).add(at % BLOCK_SIZE), d, n); }
                });
            }
            publish(ms, ino, p.phys, pages.len());
        }
        return Err(failed);
    }
    if !may_write(ms, slot, ino) || at == 0 { return Err(-9); }
    ms.cred = *cred;
    ms.req_ino = ino;
    // (a chmod may have set them since the plan)
    kill_setid(ms, ino);
    let alone = there && (0..pages.len()).all(|i| {
        let b = p.phys + i as u64;
        ms.cache.find(b).is_none() && ms.cache.blk_gen(b) == p.gens[i]
    }) && (ms.cache.poisoned() || uncache(ms.port, ino, pos, pages.len()));
    if alone {
        inode_touch_mtime(ms.cache.get_mut(ms.dev, at as u64));
        nat_update(ms, ino, at);
        maybe_flush(ms);
        if !ms.cache.poisoned() {
            publish(ms, ino, p.phys, pages.len());
            // The next fsync or checkpoint flushes the device before it answers or commits.
            ms.cache.evicted.note();
        }
        return Ok(len);
    }
    // Somebody else used the blocks or pages meanwhile, or they are the file's no more: the same bytes again, in order with the others.
    let mut i = 0;
    while i < pages.len() {
        let n = 1 + (i + 1..pages.len()).take_while(|&j| pages[j] == pages[j - 1] + BLOCK_SIZE as u64).count();
        let (w, e) = write_file_data(ms, ino, pos + (i * BLOCK_SIZE) as u64, frame(pages, i), n * BLOCK_SIZE);
        if w < n * BLOCK_SIZE {
            let done = i * BLOCK_SIZE + w;
            if !ms.cache.poisoned() {
                let key = page_cache_key(ms.port, ino);
                mm::pagecache::invalidate_clean_range(key, (pos + done as u64) / BLOCK_SIZE as u64, (pos + len as u64 - 1) / BLOCK_SIZE as u64);
            }
            return if done > 0 { Ok(done) } else { Err(if e != 0 { e } else { -5 }) };
        }
        i += n;
    }
    if !ms.cache.poisoned() { REDONE.fetch_add(len as u64, Relaxed); }
    Ok(len)
}
/// Bytes that were written without a copy and then again through the cache.
pub(crate) static REDONE: atomic::AtomicU64 = atomic::AtomicU64::new(0);

fn piece(port: u32, slot: usize, ino: u32, pos: u64, va: usize, rest: usize, cred: &xattr::Cred, user: &dyn Pin) -> Piece {
    let p = match with_mount(port, |ms| plan(ms, slot, ino, pos, rest)) {
        Some(Ok(p)) => p,
        Some(Err(n)) => return Piece::Copy(n),
        None => return Piece::Copy(rest),
    };
    let len = p.np * BLOCK_SIZE;
    let mut pages = [0u64; MAX];
    let pages = &mut pages[..p.np];
    // (a bad pointer: the copy reports it)
    if !user.pin(va, pages) { return Piece::Copy(rest); }
    let pages = &*pages;
    let started = if uncache(port, ino, pos, p.np) { start(port, slot, ino, &p) } else { None };
    let Some((hold, running)) = started else { user.unpin(pages); return Piece::Copy(len) };
    let t0 = sched::monotonic_ns();
    let res = virtio_blk::rw_pages(p.dev, true, p.phys, pages);
    io_charge(p.dev, IO_WRITE, t0);
    match res {
        virtio_blk::ZcRes::Done => {}
        virtio_blk::ZcRes::Hung(epoch) => {
            // The device may still read the pages and write the blocks: both stay as they are, and nothing that somebody is told is
            // on the disk may be written there.
            note_late(p.dev, epoch);
            io_err_mark_why(p.dev, "a direct write never completed: mount is now read-only (I/O error)");
            vfs_server::block::park_hung_pins(p.dev, epoch, pages);
            hold.park(p.dev, epoch);
            drop(running);
            return Piece::Fail(-5);
        }
        // Nothing was submitted, or the write failed: the copy does it, or reports it.
        r => {
            drop((hold, running));
            user.unpin(pages);
            return Piece::Copy(if r == virtio_blk::ZcRes::NoZc { rest } else { len });
        }
    }
    // A truncate that waits under the lock must not wait for a task that waits for the lock.
    drop(hold);
    let r = run_mutating(port, |ms| { act_code(ms, VFS_WRITE); end(ms, slot, ino, pos, &p, pages, cred) });
    drop(running);
    user.unpin(pages);
    match r {
        Some(Ok(n)) => { vfs_server::F2FS_DIO_ZC_BYTES.fetch_add(n as u64, Relaxed); Piece::Done(n) }
        Some(Err(e)) => Piece::Fail(e as isize),
        None => {
            mm::pagecache::invalidate_clean_range(page_cache_key(port, ino), pos / BLOCK_SIZE as u64, (pos + len as u64 - 1) / BLOCK_SIZE as u64);
            Piece::Fail(-5)
        }
    }
}

/// `dio_write` at `pos` (its checks are done) with the knob on.
pub(crate) fn write(port: u32, slot: usize, ino: u32, buf: u64, total: usize, pos: u64, caller: u32) -> (isize, u64) {
    write_from(port, slot, ino, buf, total, pos, caller, &UserPages)
}

pub(crate) fn write_from(port: u32, slot: usize, ino: u32, buf: u64, total: usize, pos: u64, caller: u32, user: &dyn Pin) -> (isize, u64) {
    let copy = |done: usize, n: usize| write_at(port, slot, buf + done as u64, n, WritePos::At(pos + done as u64), caller);
    let block = BLOCK_SIZE as u64 - 1;
    if total < DIO_ZC_MIN || pos & block != 0 || buf & block != 0 { return copy(0, total); }
    // At the limit: `write_at` has the signal for it. Below, the request ends there, once, whatever way its pieces take.
    let fsize = sched::rlimit_of(caller, sched::task::RLIMIT_FSIZE);
    let total = if fsize == sched::task::RLIM_INFINITY { total }
                else if pos >= fsize { return copy(0, total) }
                else { (total as u64).min(fsize - pos) as usize };
    let cred = vfs_server::cred_of(caller);
    let mut done = 0usize;
    while done < total {
        if done != 0 && sched::signal::fatal_signal_pending() { break; }
        let rest = total - done;
        let how = if rest < DIO_ZC_MIN { Piece::Copy(rest) }
                  else { piece(port, slot, ino, pos + done as u64, buf as usize + done, rest, &cred, user) };
        let (r, want) = match how {
            Piece::Done(n) => (n as isize, n.max(1)),
            Piece::Copy(n) => (copy(done, n).0, n),
            Piece::Fail(e) => (e, 1),
        };
        // What was written before an error counts.
        if r < 0 && done == 0 { return (r, pos); }
        if r > 0 { done += r as usize; }
        if r < want as isize { break; }
    }
    (done as isize, pos + done as u64)
}
