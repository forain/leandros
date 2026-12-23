//! `kenv`: the kernel services the fat server uses, and the only file of this crate that names a kernel crate
//! (`drivers`, `mm`). Everything else sees the kernel through these few functions, so the same sources build as the
//! loadable module `modules/fat` over a `kmod-kapi` implementation of the same set. The write path of a read-write mount
//! (`rwfs.rs`) exists in the kernel build only: `fence_owned` takes the owned write fence of the device, `blk_write` is admitted
//! by the block layer only for its owner. The module has none of these calls and stays read-only.

#[cfg(feature = "kernel")]
mod imp {
    /// Read `buf.len()` bytes at byte offset `byte` of block device `dev` (a registry index; sector multiples). False on I/O error.
    #[inline]
    pub fn blk_read(dev: usize, byte: u64, buf: &mut [u8]) -> bool { drivers::blkdev::raw_read(dev, byte, buf) }
    /// (logical sector size, length in bytes) of block device `dev`.
    #[inline]
    pub fn blk_geometry(dev: usize) -> Option<(u32, u64)> { drivers::blkdev::raw_geometry(dev) }

    // ── read-write mounts ──
    /// Proof that the holder owns the write fence of one device (see `drivers::blkdev::fence_owned`).
    pub use drivers::blkdev::FenceOwner;
    /// False when the device (or its disk) is read-only.
    pub fn blk_writable(dev: usize) -> bool { !drivers::blkdev::read_only(dev) }
    pub fn fence_owned(dev: usize) -> FenceOwner { drivers::blkdev::fence_owned(dev) }
    /// Lift the owned fence (idempotent); returns when every write admitted before is complete.
    pub fn fence_release(o: &FenceOwner) { drivers::blkdev::fence_release(o) }
    pub fn blk_write(dev: usize, byte: u64, buf: &[u8], o: &FenceOwner) -> bool {
        drivers::blkdev::raw_write_flags(dev, byte, buf, 0, Some(o)).is_ok()
    }
    /// Commit the device's write cache.
    pub fn blk_flush(dev: usize) -> bool { drivers::blkdev::flush(dev) }
    /// Wall clock in ns since the epoch.
    pub fn now_ns() -> i64 { sched::realtime_ns().min(i64::MAX as u64) as i64 }
    /// A sleeping lock.
    pub type KMutex<T> = sched::ksync::KMutex<T>;
    /// The page cache holds a mapping of the file.
    pub fn is_mapped(key: u64) -> bool { mm::pagecache::users(key) != 0 }
    /// The frame at kernel address `va` is still the dirty page `pg` of the file.
    pub fn still_dirty(key: u64, pg: u64, va: usize) -> bool { mm::pagecache::still_dirty(key, pg, mm::virt_to_phys(va)) }
    /// Dirty pages of the file.
    pub fn dirty_pages(key: u64) -> usize { fscore::filemap::PageStore::dirty_in(&fscore::kstore::KSTORE, key, key) }
    pub fn drop_file(key: u64) { mm::pagecache::drop_file(key) }
    /// The calling process is being killed.
    pub fn killed() -> bool { sched::signal::fatal_signal_pending() }

    // Memory of a read-write mount while its lock is held (as in the xfs server).
    pub type NoPool = mm::slab::nofail::Pool;
    pub type NoScope<'a> = mm::slab::nofail::Scope<'a>;
    /// A pool of `blocks` blocks of 32 KiB, or `None` (no memory).
    pub fn nopool_new(blocks: usize) -> Option<NoPool> { NoPool::new(blocks) }
    /// Bring the pool back to its size (may sleep, reclaim and kill: no lock held).
    pub fn nopool_refill(p: &NoPool) -> bool { p.refill().is_ok() }
    /// Reclaim and sleep about `ms` milliseconds, no lock held. Time taken in ns.
    pub fn nopool_coalesce(p: &NoPool, ms: u64) -> u64 { p.coalesce(ms) }
    /// Enter the scope if the pool holds `min` pages, `min_hi` of them in chunks of 8 KiB or more.
    pub fn noscope<'a>(p: &'a NoPool, min: usize, min_hi: usize) -> Option<NoScope<'a>> { mm::slab::nofail::scope_hi(p, min, min_hi).ok() }
    pub fn in_noscope() -> bool { mm::slab::nofail::in_scope() }
    pub fn can_noscope() -> bool { mm::slab::nofail::can_scope() }

    /// Console log line (no newline added).
    pub fn log(s: &str) { for b in s.bytes() { unsafe { arch_serial_putc(b); } } }
    /// Decimal number on the console log.
    pub fn log_dec(mut v: u64) {
        let mut b = [0u8; 20];
        let mut i = b.len();
        if v == 0 { i -= 1; b[i] = b'0'; }
        while v > 0 { i -= 1; b[i] = b'0' + (v % 10) as u8; v /= 10; }
        for &c in &b[i..] { unsafe { arch_serial_putc(c); } }
    }
    extern "C" { fn arch_serial_putc(c: u8); }
}
#[cfg(feature = "kernel")]
pub use imp::*;

#[cfg(all(feature = "module", not(feature = "kernel")))]
mod imp {
    use kmod_fs::abi::KBlkInfo;
    /// Read `buf.len()` bytes at byte offset `byte` of block device `dev` (a registry index; sector multiples). False on I/O error.
    #[inline]
    pub fn blk_read(dev: usize, byte: u64, buf: &mut [u8]) -> bool {
        if buf.is_empty() { return true; }
        unsafe { kmod_fs::abi::sys_fs::kapi_blk_raw_read(dev as u64, byte, buf.as_mut_ptr(), buf.len()) == 0 }
    }
    /// (logical sector size, length in bytes) of block device `dev`.
    pub fn blk_geometry(dev: usize) -> Option<(u32, u64)> {
        let mut i = KBlkInfo::default();
        if unsafe { kmod_fs::abi::sys_fs::kapi_blk_info(dev as u64, &mut i) } != 0 { return None; }
        Some((i.sector_size, i.bytes))
    }
    static LINE: spin::Mutex<alloc::string::String> = spin::Mutex::new(alloc::string::String::new());
    /// Console log text; the module log is line based, so the text is held until a newline.
    pub fn log(s: &str) {
        let mut l = LINE.lock();
        for c in s.chars() {
            if c == '\n' { kmod_rt::kinfo!("{}", l.as_str()); l.clear(); } else { l.push(c); }
        }
    }
    /// Decimal number on the console log.
    pub fn log_dec(v: u64) { LINE.lock().push_str(&alloc::format!("{}", v)); }
}
#[cfg(all(feature = "module", not(feature = "kernel")))]
pub use imp::*;
