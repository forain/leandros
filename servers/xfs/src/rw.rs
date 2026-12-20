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
pub(crate) struct KDev {
    blk: SharedBlk,
    dev: usize,
    owner: kenv::FenceOwner,
}

impl KDev {
    pub(crate) fn new(blk: SharedBlk, dev: usize, owner: kenv::FenceOwner) -> KDev { KDev { blk, dev, owner } }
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
}

impl Rw {
    pub(crate) fn new(xl: XLog<KDev>) -> Rw {
        let state = xl.state();
        let rw = Rw {
            tx: kenv::TxMutex::new(None),
            state,
            icount: AtomicU64::new(0),
            ifree: AtomicU64::new(0),
            fdblocks: AtomicU64::new(0),
            avail: AtomicU64::new(0),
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

    /// Run `f` as the one transaction user. EIO after a shutdown (checked before the mutex is taken) and after umount.
    pub(crate) fn with<R>(&self, f: impl FnOnce(&mut XLog<KDev>) -> core::result::Result<R, LogError>) -> core::result::Result<R, i32> {
        if self.state.is_shutdown() { return Err(EIO); }
        let mut g = self.tx.lock();
        let Some(xl) = g.as_mut() else { return Err(EIO) };
        if xl.is_shutdown() { return Err(EIO); }
        let r = f(xl).map_err(|e| -xfs_log::ops_ns::errno(&e));
        if xl.is_shutdown() {
            kenv::log("[XFS] read-write mount SHUT DOWN (I/O error or damaged metadata): changes are refused until it is mounted again, the log stays dirty\n");
        }
        r
    }

    /// Force the log and flush the device: everything committed so far is durable when this returns Ok.
    pub(crate) fn force(&self) -> core::result::Result<(), i32> {
        self.with(|xl| {
            xl.log_force()?;
            xl.dev.flush()
        })
    }
}

/// End of the mount (umount): the clean unmount record, or the log as it is after a shutdown. Drops the log writer, which
/// lifts the fence. Idempotent.
pub(crate) fn end(rw: &Rw) {
    let taken = rw.tx.lock().take();
    let Some(mut xl) = taken else { return };
    let ended = if xl.tx_count() == 0 && !xl.is_shutdown() { xfs_log::rwgate::Ended::Clean } else { xfs_log::rwgate::end_mount(&mut xl) };
    match ended {
        xfs_log::rwgate::Ended::Clean => kenv::log("[XFS] read-write mount ended, log clean\n"),
        xfs_log::rwgate::Ended::Dirty => kenv::log("[XFS] read-write mount ended with the log DIRTY (shutdown or failed unmount): the next mount replays it\n"),
    }
    drop(xl);
}
