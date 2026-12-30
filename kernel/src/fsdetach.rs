//! Lazy umount (MNT_DETACH) support shared by every filesystem: the reaper task that finalizes detached mounts
//! (`fscore::detach` holds the registry) and the f2fs entry. A detached mount is gone from the path tree and
//! /proc/mounts, but its server, port, device fence and open files and mappings live until the last holder releases.
//! The last holder finishes the mount itself before it returns to user space or its exit is reported (`settle`), so that the
//! device is free then, as on Linux; the reaper does what no such task comes to do.
//!
//! Hot-path cost while nothing is detached: `kick_reap` is one relaxed load of `fscore::detach::count()`.
#[cfg(feature = "drv-f2fs-fs")]
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

/// Set by the paths that cannot sleep (munmap / exec teardown under the address-space spin, fast-path close); the
/// reaper task, the caller on its way out (`settle`) or the next sleepable `fscore::detach::reap` does the actual teardown.
static REAP_PENDING: AtomicBool = AtomicBool::new(false);
/// A mount could not be finished now, without anything that will wake the reaper when it can.
static RETRY: AtomicBool = AtomicBool::new(false);
static REAP_WQ: sched::ksync::KWaitQueue = sched::ksync::KWaitQueue::new();
static REAPER_STARTED: AtomicBool = AtomicBool::new(false);

/// Ask for a deferred reap from a context that must not sleep.
pub(crate) fn kick_reap() {
    if fscore::detach::count() != 0 || kmod_fs::adapter::deferred_pending() != 0 {
        REAP_PENDING.store(true, Ordering::Release);
        REAP_WQ.wake_one();
    }
}

/// The current task released a file or a mapping of the mount on `port`, in a context that must not sleep.
pub(crate) fn released(port: u32) {
    fscore::detach::note(sched::current_pid(), port);
    // Also with the note: a task that is reaped does not settle, and a kernel thread never does. Its note must go, also when the
    // last mount has left the registry already.
    if fscore::detach::noted() { request_reap(); } else { kick_reap(); }
}

/// End of every system call and of a task's exit: finish the mounts whose last user the current task was. No lock is held.
#[inline]
pub(crate) fn settle() { if fscore::detach::noted() { settle_noted(); } }
#[cold]
fn settle_noted() {
    let did = crate::fstype::masked(|| fscore::detach::settle(sched::current_pid(), &mut || sched::kthread::msleep(1)));
    if did {
        kmod_fs::adapter::reap_deferred();
        request_reap(); // a loop device that the mount was the last user of
    }
}

/// The same, asked for by something else than a detached mount (a loop device whose mounter died).
pub(crate) fn request_reap() {
    REAP_PENDING.store(true, Ordering::Release);
    REAP_WQ.wake_one();
}

/// Reap again in a moment: there was no memory or no thread for the mount.
pub(crate) fn retry_reap() {
    RETRY.store(true, Ordering::Release);
    REAP_WQ.wake_one();
}

fn reaper() -> ! {
    extern "C" {
        fn arch_interrupt_save() -> usize;
        fn arch_interrupt_restore(flags: usize);
    }
    loop {
        REAP_WQ.wait_event(|| REAP_PENDING.load(Ordering::Acquire) || RETRY.load(Ordering::Acquire));
        // Others may ask meanwhile and are not kept waiting.
        if RETRY.load(Ordering::Acquire) { REAP_WQ.wait_event_timeout(|| REAP_PENDING.load(Ordering::Acquire), 200_000_000); }
        // (Both, not one or the other: the round does for both.)
        if REAP_PENDING.swap(false, Ordering::AcqRel) | RETRY.swap(false, Ordering::AcqRel) {
            let f = unsafe { arch_interrupt_save() };
            // Kernel threads settle nothing.
            fscore::detach::forget(sched::is_kernel_only);
            crate::fstype::reap_detached();
            unsafe { arch_interrupt_restore(f) };
            kmod_fs::adapter::reap_deferred();
        }
    }
}

/// Start the reaper task (once) and hook it to every open-file release. False: it could not be started, a later call tries again.
pub(crate) fn start_reaper() -> bool {
    if REAPER_STARTED.swap(true, Ordering::AcqRel) { return true; }
    fscore::serve::set_release_hook(released);
    fscore::detach::set_kick_hook(kick_reap);
    fscore::fast::set_pinned_closed_hook(crate::syscall::mmap_files_closed);
    let ok = sched::spawn(reaper, 0).map(|p| sched::set_comm(p, b"serve-reap")).is_some();
    if !ok { REAPER_STARTED.store(false, Ordering::Release); }
    ok
}

/// A lazily unmounted f2fs volume. It stays in F2FS_MOUNTS under a private key (so `dev_mounted` keeps fencing the
/// device and a remount at the same path cannot collide) and is fully live: writes through open fds and mappings,
/// background writeback and checkpoints continue. Finalize flushes every dirty page (mapped ones included) and then
/// runs the ordinary unmount (umount checkpoint).
///
/// `force` (MNT_FORCE with MNT_DETACH): pages that cannot be written any more, the disk is gone, do not keep the volume.
#[cfg(feature = "drv-f2fs-fs")]
pub(crate) struct F2fsDetached { pub port: u32, pub key: &'static str, pub range: Option<(u64, u64)>, pub force: bool, pub dev: usize }
#[cfg(feature = "drv-f2fs-fs")]
impl fscore::detach::Detached for F2fsDetached {
    fn port(&self) -> u32 { self.port }
    fn dev(&self) -> Option<usize> { Some(self.dev) }
    fn busy(&self) -> bool {
        // Runs under the registry spinlock: no sleeping call (umount_f2fs drained the map holds already).
        fscore::serve::get(self.port).map_or(false, |s| s.open_files() > 0) || crate::syscall::mmap_files_on_port(self.port)
    }
    fn finalize(self: Arc<Self>) {
        use fscore::detach::End;
        let (port, range, force, key) = (self.port, self.range, self.force, self.key);
        // Not killed while opens wait for it.
        let _run = sched::ksync::MustFinish::new();
        // Pages that could not be written back keep the volume, not after a forced umount.
        let dirty = || !force && range.map_or(false, |(lo, hi)| mm::pagecache::dirty_in(lo, hi) != 0);
        let flush = || crate::f2fsfs::flush_to_unmount(port) || force;
        let sv = fscore::serve::get(port);
        match fscore::detach::end(self, sv.as_deref(), || crate::syscall::mmap_files_on_port(port), flush, dirty, || crate::f2fsfs::unmount(key, port)) {
            End::Gone => {
                fscore::fast::detach(port); // the registry entry left earlier with its fast table kept
                if let Some((lo, hi)) = range { mm::pagecache::drop_range(lo, hi); }
            }
            // Its last close finishes it, also one that came before the volume was registered again.
            End::InUse => kick_reap(),
            End::Later => retry_reap(),
            // A failed write, or an alias or nested mount appeared: the device fence and the checkpoint still belong to the entry. A
            // later reap tries again.
            End::Refused => {
                crate::serial_print_str("[FSDETACH] f2fs finalize failed; keeping the detached entry: "); crate::serial_print_str(key); crate::serial_print_str("\n");
            }
        }
    }
}

/// MNT_DETACH of the f2fs volume at `target` whose holders (open files, mappings) keep it alive. True when the mount
/// went into the detach registry (the path is free from here on).
#[cfg(feature = "drv-f2fs-fs")]
pub(crate) fn detach_f2fs(target: &str, port: u32, force: bool) -> bool {
    let range = fscore::fast::key_range_of_port(port);
    let Some((key, dev)) = crate::f2fsfs::detach_rekey(target, port) else { return false };
    // In this order, so that a sync(2) finds the volume in one of the two places.
    fscore::detach::register(Arc::new(F2fsDetached { port, key, range, force, dev }));
    vfs_server::unregister_mount_keep_fast(target, port);
    start_reaper();
    true
}
