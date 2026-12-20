//! sync(2) / syncfs(2), umount, remount-ro and reboot of a generic `Serve` mount (xfsrw-wiring W3): thin glue
//! from the mount to [`crate::syncer`].
use super::*;
use crate::filemap::{Fm, PageStore};
use crate::syncer;
use crate::traits::AddressSpaceOps;

const CLOSING: u32 = 1 << 31;

/// A whole-mount sync in progress: the teardown of the mount waits for it ([`Serve::umount_sync_with`]).
struct Syncing<'a>(&'a Serve);
impl Drop for Syncing<'_> { fn drop(&mut self) { self.0.syncs.fetch_sub(1, SeqCst); } }

impl Serve {
    /// None: the mount is being torn down, whose own sync writes everything.
    fn sync_enter(&self) -> Option<Syncing<'_>> {
        let g = Syncing(self);
        if self.syncs.fetch_add(1, SeqCst) & CLOSING != 0 { return None; }
        Some(g)
    }

    /// First half of the teardown, before the server's `shutdown`: no sync(2), syncfs or flusher round that still holds this
    /// `Serve` may reach the server afterwards (the device may have its next owner by then), then the dirty pages of a
    /// writable `Back` mount and the server's `sync_fs`. A fatal signal of the caller does not cut it short: what is not
    /// written here is lost.
    pub fn umount_sync_with(&self, store: &dyn PageStore) -> R<()> {
        self.syncs.fetch_or(CLOSING, SeqCst);
        while self.syncs.load(SeqCst) & !CLOSING != 0 { store.wait(); }
        if self.is_ro() || self.info.wpolicy != WritePolicy::Back || self.info.features.has(FsFeatures::REMOTE) { return Ok(()); }
        self.sync_all_with(store, true, false)
    }

    /// Bind the superblock id the page-cache keys of this mount use (the kernel's fast-path table does it at attach).
    pub fn bind_sb(&self, sb: SbId) { self.sb.store(sb.0, Relaxed); }

    fn fm_with<'a>(&'a self, store: &'a dyn PageStore) -> Option<Fm<'a>> {
        let sb = self.sb_id()?;
        let aops: &dyn AddressSpaceOps = &*self.fs;
        Some(Fm { store, aops, maps: &self.maps, sb: SbId(sb), policy: self.info.wpolicy })
    }

    /// sync(2) of this mount against `store`: dirty files, then `sync_fs(wait)`. A mount without a bound superblock
    /// has no cached pages: only `sync_fs`.
    pub fn sync_with(&self, store: &dyn PageStore, wait: bool) -> R<()> {
        let Some(_g) = self.sync_enter() else { return Ok(()) };
        self.sync_all_with(store, wait, true)
    }

    fn sync_all_with(&self, store: &dyn PageStore, wait: bool, killable: bool) -> R<()> {
        match self.fm_with(store) {
            Some(fm) if killable => syncer::sync_mount(&fm, &*self.fs, wait),
            Some(fm) => syncer::sync_mount_final(&fm, &*self.fs),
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
        let Some(_g) = self.sync_enter() else { return 0 };
        match self.fm_with(store) {
            Some(fm) => syncer::flush_tick(&fm, &*self.fs, st, now, self.is_ro()),
            None => 0,
        }
    }

    /// Finish the mount for reboot, poweroff or kexec: no more mutations, everything written back, the server told to
    /// finish. The mount stays visible and read-only.
    pub fn finalize_with(&self, store: &dyn PageStore) -> R<()> {
        let Some(_g) = self.sync_enter() else { return Ok(()) };
        if self.is_ro() { return Ok(()); }
        self.set_ro(true);
        self.sync_all_with(store, true, false)?;
        self.fs.finish()
    }

    /// Remount read-only: EBUSY with a file open for writing, else written back and finished like
    /// [`finalize_with`](Self::finalize_with). Mutations stop before the write-back (nothing may follow the server's `finish`);
    /// on an error the mount is read-write again.
    pub fn prepare_ro_with(&self, store: &dyn PageStore) -> R<()> {
        let Some(_g) = self.sync_enter() else { return Err(EBUSY) };
        if self.is_ro() { return Ok(()); }
        self.set_ro(true);
        let r = if self.open_writers() != 0 { Err(EBUSY) } else { self.sync_all_with(store, true, true).and_then(|_| self.fs.finish()) };
        if r.is_err() { self.set_ro(false); }
        r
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

    /// umount / flusher / reboot / remount against the kernel page cache.
    #[cfg(feature = "kstore")]
    pub fn umount_sync(&self) -> R<()> { self.umount_sync_with(&crate::kstore::KSTORE) }
    #[cfg(feature = "kstore")]
    pub fn flush_tick(&self, st: &mut syncer::FlushState, now: u64) -> usize { self.flush_tick_with(&crate::kstore::KSTORE, st, now) }
    #[cfg(feature = "kstore")]
    pub fn finalize(&self) -> R<()> { self.finalize_with(&crate::kstore::KSTORE) }
    #[cfg(feature = "kstore")]
    pub fn prepare_ro(&self) -> R<()> { self.prepare_ro_with(&crate::kstore::KSTORE) }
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
    fn update_cached(&self, _: u64, _: u64, _: &[u8]) {}
    fn mark_dirty(&self, _: u64, _: u64, _: usize) -> bool { false }
    fn take_dirty(&self, _: u64, _: u64, _: bool, _: usize, _: &mut Vec<crate::filemap::WbPage>) {}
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
