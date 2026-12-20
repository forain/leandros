//! sync(2) / syncfs(2), umount, remount-ro and reboot of a generic `Serve` mount (xfsrw-wiring W3): thin glue
//! from the mount to [`crate::syncer`].
use super::*;
use crate::filemap::{Fm, PageStore};
use crate::syncer;
use crate::traits::AddressSpaceOps;

impl Serve {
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
        match self.fm_with(store) {
            Some(fm) => syncer::sync_mount(&fm, &*self.fs, wait),
            None => self.fs.sync_fs(wait),
        }
    }

    /// syncfs(2) through open file `fid`: as [`sync_with`](Self::sync_with), then the mount's write-back error, once per opener.
    pub fn syncfs_with(&self, store: &dyn PageStore, fid: u64) -> R<()> {
        let mut since = self.files.lock(fid).get(fid as usize).and_then(|f| f.as_ref()).map(|f| f.sbseq).ok_or(EBADF)?;
        let r = match self.fm_with(store) {
            Some(fm) => syncer::syncfs(&fm, &*self.fs, &mut since),
            None => { let r = self.fs.sync_fs(true); let e = self.maps.sb.check(&mut since); r.and(e) }
        };
        if let Some(Some(f)) = self.files.lock(fid).get_mut(fid as usize) { f.sbseq = since; }
        r
    }

    /// One flusher round of this mount (see [`syncer::flush_tick`]); a read-only mount does nothing.
    pub fn flush_tick_with(&self, store: &dyn PageStore, st: &mut syncer::FlushState, now: u64) -> usize {
        match self.fm_with(store) {
            Some(fm) => syncer::flush_tick(&fm, &*self.fs, st, now, self.is_ro()),
            None => 0,
        }
    }

    /// Finish the mount for reboot, poweroff or kexec: no more mutations, everything written back, the server told to
    /// finish. The mount stays visible and read-only.
    pub fn finalize_with(&self, store: &dyn PageStore) -> R<()> {
        if self.is_ro() { return Ok(()); }
        self.set_ro(true);
        self.sync_with(store, true)?;
        self.fs.finish()
    }

    /// Remount read-only: written back and finished like [`finalize_with`](Self::finalize_with), but the caller flips
    /// `set_ro` only when this succeeds (the mount keeps working read-write on an error).
    pub fn prepare_ro_with(&self, store: &dyn PageStore) -> R<()> {
        self.sync_with(store, true)?;
        self.fs.finish()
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

    /// sync(2) / umount / remount against the kernel page cache.
    #[cfg(feature = "kstore")]
    pub fn sync_mount(&self) -> R<()> { self.sync_with(&crate::kstore::KSTORE, true) }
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
