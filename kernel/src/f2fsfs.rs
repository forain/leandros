//! The kernel's one door to f2fs. With `CONFIG_F2FS_FS=y` it is the server crate; without it the few calls that stay are
//! answered here as for a kernel with no f2fs volume. No other file names `f2fs_server`. With `CONFIG_F2FS_FS=m`
//! (`mod-f2fs-fs`) the answers are the same: the volumes of the loadable module are mounts of `fstype`, like those of xfs.

/// Is a mount of a type of this name served by the server behind this door? (Not when f2fs is a loadable module.)
#[inline]
pub fn serves(fstype: &str) -> bool { cfg!(feature = "drv-f2fs-fs") && fstype == "f2fs" }

#[cfg(feature = "drv-f2fs-fs")]
pub use f2fs_server::*;

#[cfg(not(feature = "drv-f2fs-fs"))]
pub use none::*;

#[cfg(not(feature = "drv-f2fs-fs"))]
mod none {
    /// What `hungtask` prints about the mount lock; nobody ever holds it here.
    #[derive(Default)]
    pub struct FsLockSnapshot {
        pub owner_pid: u32,
        pub hold_ns: u64,
        pub waiters: usize,
        pub oldest_pid: u32,
        pub oldest_wait_ns: u64,
        pub activity: alloc::string::String,
        pub op_age_ns: u64,
    }
    pub fn lock_snapshot() -> FsLockSnapshot { FsLockSnapshot::default() }
    pub fn set_cmdline(_cmdline: &str) {}
    pub fn writeback_tick() {}
    /// Volumes committed at shutdown.
    pub fn shutdown_all() -> usize { 0 }
    pub fn shutdown_on(_dev: Option<usize>) -> usize { 0 }
    pub fn dev_mounted(_dev: usize) -> bool { false }
    pub fn dev_detached(_dev: usize) -> bool { false }
    /// msync of a mapping whose file has no write-back through its mount: nothing to write.
    pub fn pcache_msync(_key: u64, _sync: bool) -> isize { 0 }
}
