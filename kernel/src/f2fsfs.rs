//! The kernel's one door to f2fs. With `CONFIG_F2FS_FS=y` it is the server crate; without it the few calls that stay are
//! answered here as for a kernel with no f2fs volume. No other file names `f2fs_server` (a loadable f2fs replaces this
//! file, not its callers).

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
    pub fn has_other_mounts(_prefix: &str, _port: u32) -> bool { false }
    /// msync of a mapping whose file has no write-back through its mount: nothing to write.
    pub fn pcache_msync(_key: u64, _sync: bool) -> isize { 0 }
    /// Firmware files are read from the f2fs root, and there is none (`firmware::root_port`).
    pub fn pread_by_port(_port: u32, _id: u64, _dst: *mut u8, _len: usize, _pos: u64) -> isize { -19 }
    pub fn close_by_port(_port: u32, _id: u64) {}
}
