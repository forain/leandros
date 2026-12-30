//! The read-write half of the XFS server (lane xfsw7a, design orch/designs/xfsrw-wiring.md).
//!
//! * [`KDev`] is the log writer's device: reads go to the block layer, writes are sector-granular FUA/PREFLUSH writes that
//!   the block layer admits only for the owner of the mount's write fence (taken before the gate, before any write,
//!   released at umount and by `Drop` on every failure path). Every write also drops the metadata cache's copy of the
//!   bytes it wrote.
//! * [`Rw`] is the state of one read-write mount: the transaction mutex (a sleeping lock, ONE transaction at a time,
//!   owns the `XLog`), the shutdown state readable without the mutex, and the counters statfs reads without it.
//!   Readers never take the mutex on a cache hit (the inode snapshots in `XMount::icache` are replaced under it, after
//!   the commit); a miss takes it, reads the inode as the log sees it and inserts the snapshot before it lets go.
use super::*;
use xfs_log::{LogDev, LogError, LogState, XLog};

/// The device of the log writer.
///
/// Memory below `blk_write` (called with the transaction mutex held, in the nofail scope): the log writer hands over at most one
/// log record (33 KiB) or one metadata buffer (`MAX_BUF_BB`: 512 KiB) per call. The block layer allocates nothing for it, and of the drivers only
/// NVMe does: one list entry per command (`exec_reqs`), a few hundred bytes for that length. virtio-blk, USB storage, SDHCI and
/// module disks copy through buffers made when the disk was found. So no request there is larger than the pool serves (32 KiB);
/// a caller that writes file data through here in one long call would have to split it.
pub(crate) struct KDev {
    blk: SharedBlk,
    dev: usize,
    owner: Arc<kenv::FenceOwner>,
}

impl KDev {
    pub(crate) fn new(blk: SharedBlk, dev: usize, owner: Arc<kenv::FenceOwner>) -> KDev { KDev { blk, dev, owner } }
}

impl xfs_log::BlockDev for KDev {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> xfs_log::Result<()> {
        let byte = daddr.checked_mul(512).ok_or(LogError::Io)?;
        self.blk.raw(byte, buf).map_err(|_| LogError::Io)
    }
}

impl LogDev for KDev {
    fn write(&mut self, daddr: u64, data: &[u8], preflush: bool, fua: bool) -> xfs_log::Result<()> {
        let byte = daddr.checked_mul(512).ok_or(LogError::Io)?;
        let mut fl = 0;
        if preflush { fl |= kenv::WRITE_PREFLUSH; }
        if fua { fl |= kenv::WRITE_FUA; }
        let ok = kenv::blk_write(self.dev, byte, data, fl, &self.owner);
        // whatever the outcome, the cached copy of these bytes can no longer be trusted
        self.blk.invalidate(byte, data.len());
        if ok { Ok(()) } else { Err(LogError::Io) }
    }
    fn flush(&mut self) -> xfs_log::Result<()> {
        if kenv::blk_flush(self.dev) { Ok(()) } else { Err(LogError::Io) }
    }
}

impl Drop for KDev {
    fn drop(&mut self) { kenv::fence_release(&self.owner); }
}

/// One read-write mount.
pub(crate) struct Rw {
    /// The transaction mutex. `None` once the mount ended (umount): every later call is EIO.
    pub tx: kenv::TxMutex<Option<XLog<KDev>>>,
    /// Shutdown state, readable without the mutex.
    pub state: Arc<LogState>,
    pub icount: AtomicU64,
    pub ifree: AtomicU64,
    pub fdblocks: AtomicU64,
    pub avail: AtomicU64,
    /// The reserve behind every hold of the mutex: small allocations made under it do not fail (`kenv::noscope`).
    pool: kenv::NoPool,
    /// The largest number of pages one hold of the mutex took from the pool (the measure behind `HOLD_MIN_PAGES`).
    max_hold: AtomicUsize,
    /// Entries that found the pool too low and had to refill first.
    refills: AtomicUsize,
    /// Names: directory snapshots, open and unlinked inodes (`names.rs`).
    pub names: names::Names,
    /// File data (`xfs.rw_data=1`, `data.rs`). None: files are read only.
    pub data: Option<data::Data>,
    /// Data goes to the device beside the transaction mutex. The fence comes down with the log writer: later writes are refused.
    dev: usize,
    owner: Arc<kenv::FenceOwner>,
    /// Log forces begun and the last begun one that ended well: who waited while a later one ran needs none of its own.
    forced: (AtomicU64, AtomicU64),
}

/// The pool of a read-write mount: 32 blocks of 32 KiB (1 MiB, 256 pages).
pub(crate) const POOL_BLOCKS: usize = 32;
/// A hold of the mutex starts only with this many pages in the pool (half of it: the bound of one hold), ...
const HOLD_MIN_PAGES: usize = POOL_BLOCKS * 8 / 2;
/// ... of which this many in chunks of 8 KiB or more, so that a request of 8..=32 KiB never waits for a block.
const HOLD_MIN_HI: usize = POOL_BLOCKS * 8 / 4;
/// How long one entry waits for a good pool before it gives up with ENOMEM (nothing is dirty then). A refill that finds only single
/// pages succeeds at once although memory is free, so the retries are paced: 1, 2, 4 .. 64 ms, with page cache given back in between.
const ENTER_WAIT_NS: u64 = 2_000_000_000;
const ENTER_PAUSE_MAX_MS: u64 = 64;

impl Rw {
    pub(crate) fn new(xl: XLog<KDev>, pool: kenv::NoPool, names: names::Names, data: Option<data::Data>) -> Rw {
        let state = xl.state();
        let rw = Rw {
            tx: kenv::TxMutex::new(None),
            state,
            icount: AtomicU64::new(0),
            ifree: AtomicU64::new(0),
            fdblocks: AtomicU64::new(0),
            avail: AtomicU64::new(0),
            pool,
            max_hold: AtomicUsize::new(0),
            refills: AtomicUsize::new(0),
            names,
            data,
            dev: xl.dev.dev,
            owner: xl.dev.owner.clone(),
            forced: (AtomicU64::new(0), AtomicU64::new(0)),
        };
        rw.publish(&xl);
        *rw.tx.lock() = Some(xl);
        rw
    }

    /// Publish the live counters for statfs (call with the mutex held, after a commit that can change them).
    pub(crate) fn publish(&self, xl: &XLog<KDev>) {
        if let Ok((ic, fr, fd)) = xfs_log::rwgate::live_counters(xl) {
            self.icount.store(ic, Ordering::Relaxed);
            self.ifree.store(fr, Ordering::Relaxed);
            self.fdblocks.store(fd, Ordering::Relaxed);
            let av = xl.avail_blocks(xfs_log::Resv::Normal).unwrap_or(fd).min(fd);
            self.avail.store(av, Ordering::Relaxed);
        }
    }

    /// The ONE place that takes the transaction mutex (rule R1 of the design; `tests/xfs/fence-test.sh` greps for others).
    /// Order: refill the pool with no lock held, take the mutex, enter the scope (the pool must hold `HOLD_MIN_PAGES`), run `f`,
    /// leave the scope, then the mutex. A pool that is too low sends the entry back to the refill with the mutex released.
    /// `strict`: a refill that cannot make the pool good gives ENOMEM, and nothing is dirty yet. Not strict (the paths that make
    /// memory clean: log force, unmount): they run with whatever the pool holds.
    /// A task that is inside a scope already (a file system stacked on a file of this or another one) keeps its scope and the
    /// pool of the OUTER mount: the inner mount's pool and its minimum level are not used or checked for that hold.
    /// A task that may not sleep gets no scope: `strict` callers and the unmount get EAGAIN (nothing is dirty) when the task is past its own exit; every other caller
    /// that may not sleep runs unguarded and the reason is logged once (open, close and fstat come without the mount registry's
    /// spin guard: `fscore::serve::with_*` clone the Arc). Known: a tmpfs write whose source is a mapping of a file of this mount
    /// faults under the tmpfs inode's `io` guard.
    pub(crate) fn locked<R>(&self, strict: bool, f: impl FnOnce(&mut Option<XLog<KDev>>) -> R) -> core::result::Result<R, i32> {
        self.locked_mode(strict, strict, ENTER_WAIT_NS, f)
    }

    /// `locked`, with `refuse` set separately: a caller that may not sleep gets EAGAIN instead of an unguarded hold. `wait`: how
    /// long to wait for a good pool.
    fn locked_mode<R>(&self, strict: bool, refuse: bool, wait: u64, f: impl FnOnce(&mut Option<XLog<KDev>>) -> R) -> core::result::Result<R, i32> {
        if kenv::in_noscope() || !kenv::can_noscope() {
            if !kenv::in_noscope() {
                static LOGGED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
                if !LOGGED.swap(true, Ordering::Relaxed) {
                    kenv::log("[XFS] transaction mutex taken by a task that may not sleep (");
                    kenv::log(kenv::nosleep_reason());
                    kenv::log("): no nofail scope for it\n");
                }
                // Only a task past its own exit is refused: a caller that holds a spin guard (no sleeping, no
                // scope possible) must keep working, unguarded.
                if refuse && kenv::has_nofail() && kenv::nosleep_is_exit() { return Err(EAGAIN); }
            }
            let mut g = self.tx.lock();
            return Ok(f(&mut g));
        }
        let (mut waited, mut pause) = (0u64, 1u64);
        loop {
            let refilled = kenv::nopool_refill(&self.pool);
            let mut g = self.tx.lock();
            let (min, hi) = if strict { (HOLD_MIN_PAGES, HOLD_MIN_HI) } else { (0, 0) };
            match kenv::noscope(&self.pool, min, hi) {
                Some(sc) => {
                    let r = f(&mut g);
                    self.max_hold.fetch_max(kenv::noscope_taken(&sc), Ordering::Relaxed);
                    drop(sc);
                    return Ok(r);
                }
                None => {
                    drop(g);
                    self.refills.fetch_add(1, Ordering::Relaxed);
                    if !refilled || waited >= wait { return Err(ENOMEM); }
                    waited += kenv::nopool_coalesce(&self.pool, pause);
                    pause = (pause * 2).min(ENTER_PAUSE_MAX_MS);
                }
            }
        }
    }

    /// Run `f` on the log writer's state without changing it: what the readers use on a snapshot miss. It works after a
    /// shutdown (reads go on); EIO after umount.
    pub(crate) fn read<R>(&self, f: impl FnOnce(&XLog<KDev>) -> core::result::Result<R, LogError>) -> core::result::Result<R, i32> {
        self.read_mode(true, f)
    }
    /// `read`; not `strict` for write-back, which makes memory clean and must get on without any.
    pub(crate) fn read_mode<R>(&self, strict: bool, f: impl FnOnce(&XLog<KDev>) -> core::result::Result<R, LogError>) -> core::result::Result<R, i32> {
        self.locked(strict, |g| match g.as_ref() {
            Some(xl) => f(xl).map_err(|e| -xfs_log::ops_ns::errno(&e)),
            None => Err(EIO),
        })?
    }

    /// Run `f` as the one transaction user. EIO after a shutdown (checked before the mutex is taken) and after umount.
    pub(crate) fn with<R>(&self, f: impl FnOnce(&mut XLog<KDev>) -> core::result::Result<R, LogError>) -> core::result::Result<R, i32> {
        // Noted in the same hold, after the change: a log force either finds the note, or runs after this hold and logs the change.
        self.with_data(true, f)
    }
    /// `with`; not `strict` for write-back.
    pub(crate) fn with_data<R>(&self, strict: bool, f: impl FnOnce(&mut XLog<KDev>) -> core::result::Result<R, LogError>) -> core::result::Result<R, i32> {
        self.with_mode(strict, ENTER_WAIT_NS, |xl| { let r = f(xl); self.names.note_change(); r })
    }
    /// `with` for a caller that holds what write-back needs: ENOMEM at once, since the wait could be for that write-back.
    pub(crate) fn with_now<R>(&self, f: impl FnOnce(&mut XLog<KDev>) -> core::result::Result<R, LogError>) -> core::result::Result<R, i32> {
        self.with_mode(true, 0, |xl| { let r = f(xl); self.names.note_change(); r })
    }

    /// File data to the device, without a transaction or the mutex. The metadata cache may keep an old copy of these blocks: what
    /// becomes metadata again is written through [`KDev`], which drops it, and file data is never read through the cache.
    pub(crate) fn write_data(&self, byte: u64, buf: &[u8]) -> core::result::Result<(), i32> {
        if self.state.is_shutdown() || !kenv::blk_write(self.dev, byte, buf, 0, &self.owner) { return Err(EIO); }
        Ok(())
    }

    fn with_mode<R>(&self, strict: bool, wait: u64, f: impl FnOnce(&mut XLog<KDev>) -> core::result::Result<R, LogError>) -> core::result::Result<R, i32> {
        if self.state.is_shutdown() { return Err(EIO); }
        self.locked_mode(strict, strict, wait, |g| {
            let Some(xl) = g.as_mut() else { return Err(EIO) };
            if xl.is_shutdown() { return Err(EIO); }
            let r = f(xl).map_err(|e| -xfs_log::ops_ns::errno(&e));
            if xl.is_shutdown() {
                kenv::log("[XFS] read-write mount SHUT DOWN (I/O error or damaged metadata): changes are refused until it is mounted again, the log stays dirty\n");
            }
            r
        })?
    }

    /// Give page cache back and sleep about `ms` milliseconds. No lock held.
    pub(crate) fn wait_for_memory(&self, ms: u64) { kenv::nopool_coalesce(&self.pool, ms); }

    /// Force the log and flush the device: everything committed so far is durable when this returns Ok.
    /// One force serves everybody who asked before it began: many tasks that sync at once share the flushes.
    /// A force that writes a checkpoint needs no flush of its own: the commit record asks for a flush before it, and everything
    /// this caller needs had left the cache for the disk by then, and the record itself is written through (FUA). A force that
    /// finds nothing to log writes nothing, so data written in place still needs the flush here.
    pub(crate) fn force(&self) -> core::result::Result<(), i32> {
        // (all that must become durable was committed, or written, before this)
        let before = self.forced.0.load(Ordering::SeqCst);
        self.with_mode(false, ENTER_WAIT_NS, |xl| {
            if self.forced.1.load(Ordering::SeqCst) > before { return Ok(()); }
            let mine = self.forced.0.fetch_add(1, Ordering::SeqCst) + 1;
            let checkpoints = xl.stats.checkpoints;
            xl.log_force()?;
            if xl.stats.checkpoints == checkpoints && xl.dev.flush().is_err() {
                // what the cache lost is unknown, and the pages are clean already: no later sync may say that all is well
                return Err(if self.data.is_some() { xl.shutdown("a cache flush failed") } else { LogError::Io });
            }
            self.forced.1.store(mine, Ordering::SeqCst);
            Ok(())
        })
    }
}

/// End of the mount (umount): the clean unmount record, or the log as it is after a shutdown. Drops the log writer, which
/// lifts the fence. Idempotent.
/// An unlinked inode that could not be freed leaves the log dirty too, with every change in it: the recovery frees the inode, but
/// after a clean unmount nobody would look for it.
pub(crate) fn end(rw: &Rw) {
    let _whole = kenv::Finish::new();
    // Taken out under the scope, and the end runs inside it too: it writes the log and allocates like any transaction.
    let _ = rw.locked_mode(false, true, ENTER_WAIT_NS, |g| end_locked(rw, g.take()));
}

fn end_locked(rw: &Rw, taken: Option<XLog<KDev>>) {
    let Some(mut xl) = taken else { return };
    let ended = if !rw.names.none_unlinked() {
        kenv::log("[XFS] an unlinked inode could not be freed\n");
        if !xl.is_shutdown() { let _ = xl.log_force().and_then(|_| xl.dev.flush()); }
        xfs_log::rwgate::Ended::Dirty
    } else if xl.tx_count() == 0 && !xl.is_shutdown() { xfs_log::rwgate::Ended::Clean } else { xfs_log::rwgate::end_mount(&mut xl) };
    match ended {
        xfs_log::rwgate::Ended::Clean => kenv::log("[XFS] read-write mount ended, log clean\n"),
        xfs_log::rwgate::Ended::Dirty => kenv::log("[XFS] read-write mount ended with the log DIRTY (shutdown, failed unmount or an inode left): the next mount replays it\n"),
    }
    drop(xl);
    kenv::log("[XFS] nofail pool: largest hold ");
    kenv::log_dec(rw.max_hold.load(Ordering::Relaxed) as u64);
    kenv::log(" pages of ");
    kenv::log_dec((POOL_BLOCKS * 8) as u64);
    kenv::log(", entries sent to a refill ");
    kenv::log_dec(rw.refills.load(Ordering::Relaxed) as u64);
    kenv::log("\n");
}
