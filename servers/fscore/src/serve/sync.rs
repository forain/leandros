//! sync(2) / syncfs(2), umount, remount-ro and reboot of a generic `Serve` mount (xfsrw-wiring W3): thin glue
//! from the mount to [`crate::syncer`].
use super::*;
use crate::filemap::{Fm, PageStore};
use crate::syncer;
use crate::traits::AddressSpaceOps;

const EINTR: Errno = Errno(4);
const CLOSING: u32 = 1 << 31;
/// How long going read-only, finalise and umount wait for changes under way: one that is stuck (a lost device) must not hold them.
pub const DRAIN_LIMIT_NS: u64 = 3_000_000_000;

/// `PageStore::critical` of the kernel's store: the thread runs on until the matching `false`, so the guard it holds is dropped.
#[cfg(feature = "kstore")]
fn critical(on: bool) { crate::kstore::KSTORE.critical(on) }
#[cfg(not(feature = "kstore"))]
fn critical(_on: bool) {}

/// A whole-mount sync in progress: the teardown of the mount waits for it ([`Serve::umount_sync_with`]). The section is
/// `critical`: others wait for the count, so the thread that raised it lowers it. A fatal signal ends the sync early.
struct Syncing<'a>(&'a Serve, &'a dyn PageStore);
impl Drop for Syncing<'_> {
    fn drop(&mut self) {
        // The last one: a detached mount may have waited for it (the reaper passes over one that is `syncing`).
        if self.0.syncs.fetch_sub(1, SeqCst) & !CLOSING == 1 { core::sync::atomic::fence(SeqCst); crate::detach::kick(); }
        self.1.critical(false);
    }
}

/// A change of the mount in progress ([`Serve::changing`]); `critical` like [`Syncing`].
pub struct Changing<'a>(Option<&'a Serve>);
impl Drop for Changing<'_> { fn drop(&mut self) { if let Some(s) = self.0 { s.changes.fetch_sub(1, SeqCst); critical(false); } } }

impl Serve {
    /// The mount writes a local medium of its own (not memory-backed, not REMOTE, not an overlay, whose calls may sleep for a
    /// FUSE layer and which has nothing to finish; f2fs has its own handlers): changes are counted, so that
    /// going read-only can wait for them, and open files sample the write-back error of their inode. Set before the first open.
    pub fn set_local_rw(&self) { self.local_rw.store(true, SeqCst); }

    /// The read-only check of every operation that changes the mount (an open for writing too: it adds a writer). None: read-only,
    /// refuse. Else the change is counted until the guard is dropped, after the server call: once `set_ro(true)` and
    /// [`drain`](Self::drain) are through, nothing that passed the check is still running. A refused call is not counted (beyond
    /// the moment of the second look), so callers that keep trying cannot hold the drain; nor is anything that only reads.
    pub fn changing(&self) -> Option<Changing<'_>> {
        if self.is_ro() { return None; }
        if !self.local_rw.load(Relaxed) { return Some(Changing(None)); }
        critical(true);
        self.changes.fetch_add(1, SeqCst);
        let g = Changing(Some(self));
        core::sync::atomic::fence(SeqCst); // the count is visible before the read-only flag is read again
        if self.is_ro() { None } else { Some(g) }
    }

    /// Wait for the changes that passed the read-only check before `set_ro(true)`. EBUSY: one is still running after
    /// [`DRAIN_LIMIT_NS`], the server must not be told to finish; EINTR: a fatal signal (`killable`).
    fn drain(&self, store: &dyn PageStore, killable: bool) -> R<()> {
        core::sync::atomic::fence(SeqCst);
        let t0 = store.now_ns();
        while self.changes.load(SeqCst) != 0 {
            if killable && store.fatal() { return Err(EINTR); }
            if store.now_ns().saturating_sub(t0) > DRAIN_LIMIT_NS { return Err(EBUSY); }
            store.wait();
        }
        Ok(())
    }

    /// The write-back error sample of a new open file of `ino` (0: none recorded, or one nobody has seen yet).
    pub(super) fn wb_sample(&self, ino: u64) -> u32 {
        if self.info.features.has(FsFeatures::REMOTE) { return self.fs.late_sample(Ino(ino)); }
        if !self.local_rw.load(Relaxed) { return 0; }
        self.maps.peek(Ino(ino)).map_or(0, |m| m.err.sample())
    }

    /// What `fsync` of a REMOTE file system could not say to open file `fid` itself ([`FileOps::late_error`]).
    fn late_error(&self, fid: u64, ino: u64) -> R<()> {
        if !self.info.features.has(FsFeatures::REMOTE) { return Ok(()); }
        let of = |f: &mut dyn FnMut(&mut u32)| if let Some(Some(x)) = self.files.lock(fid).get_mut(fid as usize) { if x.ino == ino && !x.dir { f(&mut x.wbseq); } };
        crate::filemap::late_once(&*self.fs, Ino(ino), of)
    }

    /// fsync(2) / fdatasync(2) of open file `fid`. On a local `Back` mount its dirty pages (mapped ones too) are written first,
    /// and a write-back error of the inode since this open, the flusher's included, is returned once; the server's commit runs
    /// in any case.
    pub fn fsync_with(&self, store: &dyn PageStore, fid: u64, datasync: bool) -> R<()> {
        let (ino, dir, fh, ..) = self.file_info(fid).ok_or(EBADF)?;
        let fm = if dir || self.info.wpolicy != WritePolicy::Back || !self.local_rw.load(Relaxed) { None } else { self.fm_with(store) };
        let Some((fm, key)) = fm.and_then(|fm| fm.key(Ino(ino)).map(|k| (fm, k))) else {
            let r = self.fs.fsync(Ino(ino), fh, datasync);
            return r.and(self.late_error(fid, ino));
        };
        let data = syncer::write_back(&fm, key, key, true);
        let meta = self.fs.fsync(Ino(ino), fh, datasync);
        let seen = match self.maps.peek(Ino(ino)) {
            Some(m) => match self.files.lock(fid).get_mut(fid as usize) { Some(Some(f)) if f.ino == ino => m.err.check(&mut f.wbseq), _ => Ok(()) },
            None => Ok(()),
        };
        data.and(seen).and(meta)
    }

    /// msync(MS_SYNC) of a shared mapping of `ino`: an fsync as on Linux, but no open file is at hand, so only errors from now on
    /// are returned. Nothing to do where no page is written back (tmpfs, read-only mounts).
    pub fn msync_with(&self, store: &dyn PageStore, ino: u64) -> R<()> {
        if self.info.wpolicy != WritePolicy::Back || !self.local_rw.load(Relaxed) { return Ok(()); }
        let Some((fm, key)) = self.fm_with(store).and_then(|fm| fm.key(Ino(ino)).map(|k| (fm, k))) else { return Ok(()) };
        // No descriptor keeps the mount: with the mapping gone, an umount may run now. It writes everything itself.
        let Some(_g) = self.sync_enter(store) else { return Ok(()) };
        let mut since = self.wb_sample(ino);
        let data = syncer::write_back(&fm, key, key, true);
        let meta = self.fs.fsync(Ino(ino), Fh(0), false);
        data.and(self.maps.peek(Ino(ino)).map_or(Ok(()), |m| m.err.check(&mut since))).and(meta)
    }

    /// None: the mount is being torn down, whose own sync writes everything.
    fn sync_enter<'a>(&'a self, store: &'a dyn PageStore) -> Option<Syncing<'a>> {
        store.critical(true);
        let g = Syncing(self, store);
        if self.syncs.fetch_add(1, SeqCst) & CLOSING != 0 { return None; }
        Some(g)
    }

    /// A sync or flusher round is inside the mount.
    pub fn syncing(&self) -> bool { self.syncs.load(SeqCst) & !CLOSING != 0 }

    /// First half of the teardown, before the server's `shutdown`: no sync(2), syncfs or flusher round that still holds this
    /// `Serve` may reach the server afterwards (the device may have its next owner by then), then the dirty pages of a
    /// writable `Back` mount and the server's `sync_fs`. A fatal signal of the caller does not cut it short: what is not
    /// written here is lost. Hence [`sync_before_umount_with`](Self::sync_before_umount_with), which takes most of the work away.
    /// Only the wait for the others ends with one, with None: nothing was written, the server may still be in use, and the caller
    /// must leave the teardown (this call included) to somebody who can wait.
    #[must_use]
    pub fn umount_sync_with(&self, store: &dyn PageStore) -> Option<R<()>> {
        self.syncs.fetch_or(CLOSING, SeqCst);
        while self.syncing() {
            if store.fatal() { return None; }
            store.wait();
        }
        // A change that looked the mount up before it left the registry; what the others wrote is synced even if one is stuck.
        let drained = self.drain(store, false);
        if self.is_ro() || self.info.wpolicy != WritePolicy::Back || self.info.features.has(FsFeatures::REMOTE) { return Some(drained); }
        Some(drained.and(self.sync_all_with(store, true, false)))
    }

    /// The long part of an unmount, while the mount is still whole. Err(EINTR): the caller was killed, the mount stays. Other
    /// errors are found again and reported by the teardown.
    pub fn sync_before_umount_with(&self, store: &dyn PageStore) -> R<()> {
        if self.is_ro() || self.info.wpolicy != WritePolicy::Back || self.info.features.has(FsFeatures::REMOTE) { return Ok(()); }
        match self.sync_with(store, true) { Err(Errno(4)) => Err(Errno(4)), _ => Ok(()) }
    }

    /// Bind the superblock id the page-cache keys of this mount use (the kernel's fast-path table does it at attach).
    pub fn bind_sb(&self, sb: SbId) { self.sb.store(sb.0, Relaxed); }

    pub(super) fn fm_with<'a>(&'a self, store: &'a dyn PageStore) -> Option<Fm<'a>> {
        let sb = self.sb_id()?;
        let aops: &dyn AddressSpaceOps = &*self.fs;
        Some(Fm { store, aops, maps: &self.maps, sb: SbId(sb), policy: self.info.wpolicy })
    }

    /// sync(2) of this mount against `store`: dirty files, then `sync_fs(wait)`. A mount without a bound superblock
    /// has no cached pages: only `sync_fs`.
    pub fn sync_with(&self, store: &dyn PageStore, wait: bool) -> R<()> {
        let Some(_g) = self.sync_enter(store) else { return Ok(()) };
        self.sync_all_with(store, wait, true)
    }

    fn sync_all_with(&self, store: &dyn PageStore, wait: bool, killable: bool) -> R<()> {
        match self.fm_with(store).filter(|_| !self.info.features.has(FsFeatures::OWN_SYNC)) {
            Some(fm) if killable => syncer::sync_mount(&fm, &*self.fs, wait),
            Some(fm) => syncer::sync_mount_final(&fm, &*self.fs),
            None if killable && wait => self.fs.sync_fs_killable(&|| store.fatal()),
            None => self.fs.sync_fs(wait),
        }
    }

    /// syncfs(2) through open file `fid`: as [`sync_with`](Self::sync_with), then the mount's write-back error, once per opener.
    pub fn syncfs_with(&self, store: &dyn PageStore, fid: u64) -> R<()> {
        if !matches!(self.files.lock(fid).get(fid as usize), Some(Some(_))) { return Err(EBADF); }
        let r = self.sync_with(store, true);
        // Checked and advanced in one step under the file's lock: two syncfs on one open file report an error once.
        let e = match self.files.lock(fid).get_mut(fid as usize) { Some(Some(f)) => self.maps.sb.check(&mut f.sbseq), _ => Ok(()) };
        r.and(e)
    }

    /// One flusher round of this mount (see [`syncer::flush_tick`]); a read-only mount does nothing.
    pub fn flush_tick_with(&self, store: &dyn PageStore, st: &mut syncer::FlushState, now: u64) -> usize {
        let Some(_g) = self.sync_enter(store) else { return 0 };
        match self.fm_with(store) {
            Some(fm) => syncer::flush_tick(&fm, &*self.fs, st, now, self.is_ro()),
            None => 0,
        }
    }

    /// See [`syncer::flush_now`].
    pub fn flush_now_with(&self, store: &dyn PageStore, max: usize) -> usize {
        let Some(_g) = self.sync_enter(store) else { return 0 };
        self.fm_with(store).map_or(0, |fm| syncer::flush_now(&fm, self.is_ro(), max))
    }

    /// Finish the mount for reboot, poweroff or kexec: no more mutations, everything written back, the server told to
    /// finish. The mount stays visible and read-only.
    pub fn finalize_with(&self, store: &dyn PageStore) -> R<()> {
        let Some(_g) = self.sync_enter(store) else { return Ok(()) };
        if self.is_ro() { return Ok(()); }
        self.set_ro(true);
        let drained = self.drain(store, false);
        // No page becomes dirty through a mapping any more; one that is just about to is dirty before the write-back looks.
        store.settle_faults();
        drained.and(self.sync_all_with(store, true, false))?; // a stuck change: the rest is written, no finish
        self.fs.finish()
    }

    /// Can a store through a mapping still reach a file of this mount?
    fn mapped_writable(&self, store: &dyn PageStore) -> bool {
        let Some(sb) = self.sb_id() else { return false }; // no page-cache keys, no file mappings
        match (crate::fast::key_of(SbId(sb), 0), crate::fast::key_of(SbId(sb), (1u64 << 40) - 1)) {
            (Some(lo), Some(hi)) => store.mapped_writable(lo, hi),
            _ => false,
        }
    }

    /// Remount read-only: EBUSY with a file open for writing or mapped shared and writable, else written back and finished like
    /// [`finalize_with`](Self::finalize_with). Mutations stop before the write-back (nothing may follow the server's `finish`);
    /// on an error the mount is read-write again. A REMOTE mount goes read-only also when its server took not every page
    /// (Linux ignores that too; fsync reports it to the writer).
    pub fn prepare_ro_with(&self, store: &dyn PageStore) -> R<()> {
        let Some(_g) = self.sync_enter(store) else { return Err(EBUSY) };
        if self.is_ro() { return Ok(()); }
        // Asked first, so that a remount that is refused does not take a page from under a program that stores into its mapping.
        if self.open_writers() != 0 || self.mapped_writable(store) { return Err(EBUSY); }
        self.set_ro(true);
        // Counted again after the drain: an open for writing that passed the read-only check is in the table by then.
        let r = self.drain(store, true).and_then(|_| if self.open_writers() != 0 || self.mapped_writable(store) { Err(EBUSY) } else {
            let r = self.sync_all_with(store, true, true);
            if self.info.features.has(FsFeatures::REMOTE) { Ok(()) } else { r }
        }).and_then(|_| self.fs.finish());
        if r.is_err() { self.set_ro(false); }
        r
    }

    /// Remount read-write of a mount that [`prepare_ro_with`](Self::prepare_ro_with) made read-only: the server starts to write
    /// again (`SuperOps::reconfigure`), then changes are let in. EROFS when it cannot, and the mount stays as it is.
    pub fn back_to_rw_with(&self, store: &dyn PageStore) -> R<()> {
        let Some(_g) = self.sync_enter(store) else { return Err(EBUSY) };
        if !self.is_ro() { return Ok(()); }
        self.fs.reconfigure(&FsContext { ro_req: Some(false), ..FsContext::default() }).map_err(|e| if e == EINVAL { EROFS } else { e })?;
        self.set_ro(false);
        Ok(())
    }

    pub fn port(&self) -> u32 { self.port.load(Relaxed) }

    /// `VFS_FSYNC` of kind sync(2) / syncfs(2) (the message path; fsync of one file stays in `mutate`).
    pub(super) fn sync_msg(&self, msg: &Message) -> R<()> {
        #[cfg(feature = "kstore")]
        let store: &dyn PageStore = &crate::kstore::KSTORE;
        #[cfg(not(feature = "kstore"))]
        let store: &dyn PageStore = &NoStore;
        if arg(msg, 1) == FSYNC_KIND_SYNCFS { self.syncfs_with(store, arg(msg, 0)) } else { self.sync_with(store, true) }
    }

    /// `VFS_FSYNC` of one file.
    pub(super) fn fsync_msg(&self, fid: u64, datasync: bool) -> R<()> {
        #[cfg(feature = "kstore")]
        let store: &dyn PageStore = &crate::kstore::KSTORE;
        #[cfg(not(feature = "kstore"))]
        let store: &dyn PageStore = &NoStore;
        self.fsync_with(store, fid, datasync)
    }

    /// fsync / umount / flusher / reboot / remount against the kernel page cache.
    #[cfg(feature = "kstore")]
    pub fn fsync_fid(&self, fid: u64, datasync: bool) -> R<()> { self.fsync_with(&crate::kstore::KSTORE, fid, datasync) }
    /// sync(2) of this mount, waiting for the data. Err(EINTR): the caller was killed.
    #[cfg(feature = "kstore")]
    pub fn sync(&self) -> R<()> { self.sync_with(&crate::kstore::KSTORE, true) }
    #[cfg(feature = "kstore")]
    pub fn msync(&self, ino: u64) -> R<()> { self.msync_with(&crate::kstore::KSTORE, ino) }
    #[cfg(feature = "kstore")]
    pub fn umount_sync(&self) -> Option<R<()>> { self.umount_sync_with(&crate::kstore::KSTORE) }
    #[cfg(feature = "kstore")]
    pub fn sync_before_umount(&self) -> R<()> { self.sync_before_umount_with(&crate::kstore::KSTORE) }
    #[cfg(feature = "kstore")]
    pub fn flush_now(&self, max: usize) -> usize { self.flush_now_with(&crate::kstore::KSTORE, max) }
    #[cfg(feature = "kstore")]
    pub fn flush_tick(&self, st: &mut syncer::FlushState, now: u64) -> usize { self.flush_tick_with(&crate::kstore::KSTORE, st, now) }
    #[cfg(feature = "kstore")]
    pub fn finalize(&self) -> R<()> { self.finalize_with(&crate::kstore::KSTORE) }
    #[cfg(feature = "kstore")]
    pub fn prepare_ro(&self) -> R<()> { self.prepare_ro_with(&crate::kstore::KSTORE) }
    #[cfg(feature = "kstore")]
    pub fn back_to_rw(&self) -> R<()> { self.back_to_rw_with(&crate::kstore::KSTORE) }
}

/// Without the kernel page cache (host builds without `kstore`): nothing is ever cached, so nothing is dirty.
#[cfg(not(feature = "kstore"))]
struct NoStore;
#[cfg(not(feature = "kstore"))]
impl PageStore for NoStore {
    fn file_size(&self, _: u64) -> Option<u64> { None }
    fn set_size(&self, _: u64, _: u64) {}
    fn pin_run(&self, _: u64, _: u64, _: &mut [usize]) -> crate::filemap::Run { unreachable!() }
    fn unpin(&self, _: &[usize]) {}
    fn page_ptr(&self, _: usize) -> *mut u8 { core::ptr::null_mut() }
    fn ra_window(&self, _: u64, _: u64, _: usize, _: usize) -> usize { 0 }
    fn make_room(&self, _: usize, _: bool) -> bool { false }
    fn begin_fill(&self, _: u64, _: u64, _: usize) -> Option<(u32, usize)> { None }
    fn alloc_run(&self, _: usize) -> (usize, usize) { (0, 0) }
    fn free_run(&self, _: usize, _: usize) {}
    fn end_fill(&self, _: u64, _: u32, _: u64, _: &[usize], _: usize) -> usize { 0 }
    fn abort_fill(&self, _: u64, _: u32, _: u64, _: usize) {}
    fn truncate(&self, _: u64, _: u64) {}
    fn extend(&self, _: u64, _: u64, _: u64) {}
    fn note_size(&self, _: u64, _: u64) {}
    fn shrink_seq(&self, _: u64) -> u32 { 0 }
    fn set_size_if(&self, _: u64, _: u64, _: u32) -> bool { false }
    fn note_grown_if(&self, _: u64, _: u64, _: u32) -> bool { true }
    fn update_cached(&self, _: u64, _: u64, _: &[u8]) {}
    fn mark_dirty(&self, _: u64, _: u64, _: usize) -> bool { false }
    fn take_dirty(&self, _: u64, _: u64, _: bool, _: usize, _: &mut Vec<crate::filemap::WbPage>) {}
    fn wb_epoch(&self) -> u64 { 0 }
    fn take_dirty_from(&self, _: &crate::filemap::WbScan, _: &mut [crate::filemap::WbPage]) -> Option<usize> { Some(0) }
    fn still_dirty(&self, _: u64, _: u64, _: usize) -> bool { false }
    fn writeback_done(&self, _: &crate::filemap::WbPage, _: bool) {}
    fn dirty_pages(&self) -> usize { 0 }
    fn dirty_in(&self, _: u64, _: u64) -> usize { 0 }
    fn invalidate_range(&self, _: u64, _: u64, _: u64) {}
    fn dirty_limit(&self) -> usize { usize::MAX }
    fn drop_file(&self, _: u64) {}
    fn wait(&self) {}
    fn copy_to(&self, _: *mut u8, _: *const u8, _: usize) -> usize { 0 }
    fn copy_from(&self, _: *mut u8, _: *const u8, _: usize) -> usize { 0 }
}
