//! `kenv`: the kernel services the xfs server uses, and the only file of this crate that names a
//! kernel crate (`drivers`, `mm`, `vfs-server`). Everything else (`lib.rs`, `fsimpl.rs`) sees the
//! kernel through these few functions, so the same sources can be built as a loadable module over a
//! `kmod-kapi` implementation of this same set (orch/designs/fskmod.md, lane xfsmod).
//!
//! The block WRITE path of a read-write mount (lane xfsw7a) is reachable only from here, and only as three calls:
//! `fence_owned` (take the owned write fence), `blk_write` (a sector-granular FUA/PREFLUSH write that the block layer
//! admits only for the owner of that fence) and `blk_flush`; `fence_release` gives the fence back. Every other writer
//! stays refused while the fence is up (`tests/xfs/fence-test.sh`). The module build has none of them: it stays read-only.

#[cfg(feature = "kernel")]
mod imp {
    /// Read `buf.len()` bytes at byte offset `byte` of block device `dev` (a registry index). False on I/O error.
    #[inline]
    pub fn blk_read(dev: usize, byte: u64, buf: &mut [u8]) -> bool { drivers::blkdev::raw_read(dev, byte, buf) }

    /// Does block device `dev` hold an XFS volume (superblock magic)?
    #[inline]
    pub fn blk_has_xfs(dev: usize) -> bool { drivers::blkdev::has_xfs(dev) }

    // ── write path of a read-write mount ──
    /// Proof that the holder owns the write fence of one device (see `drivers::blkdev::fence_owned`).
    pub use drivers::blkdev::FenceOwner;
    pub const WRITE_FUA: u32 = drivers::blockdev::WRITE_FUA;
    pub const WRITE_PREFLUSH: u32 = drivers::blockdev::WRITE_PREFLUSH;
    /// False when the device (or its disk) is read-only: the driver says so, or `blk.rw=`.
    #[inline]
    pub fn blk_writable(dev: usize) -> bool { !drivers::blkdev::read_only(dev) }
    /// Fence `dev` against every writer but the returned owner.
    #[inline]
    pub fn fence_owned(dev: usize) -> FenceOwner { drivers::blkdev::fence_owned(dev) }
    /// Lift the owned fence (idempotent); returns when every write admitted before is complete.
    #[inline]
    pub fn fence_release(o: &FenceOwner) { drivers::blkdev::fence_release(o) }
    /// Write `buf` at byte `byte` (multiples of 512) with FUA/PREFLUSH `flags`. False on any error, a lifted fence included.
    #[inline]
    pub fn blk_write(dev: usize, byte: u64, buf: &[u8], flags: u32, o: &FenceOwner) -> bool {
        drivers::blkdev::raw_write_flags(dev, byte, buf, flags, Some(o)).is_ok()
    }
    /// Commit the device's write cache.
    #[inline]
    pub fn blk_flush(dev: usize) -> bool { drivers::blkdev::flush(dev) }
    /// Wall clock: (seconds since the epoch, nanoseconds).
    #[inline]
    pub fn realtime() -> (i64, u32) { let ns = sched::realtime_ns(); ((ns / 1_000_000_000) as i64, (ns % 1_000_000_000) as u32) }
    /// The per-mount transaction mutex: a sleeping lock.
    pub type TxMutex<T> = sched::ksync::KMutex<T>;

    /// `true`: the task starts something that others wait for and that a kill must not cut off half way; `false`: it is done. Nests.
    #[inline]
    pub fn must_finish(on: bool) { if on { sched::ksync::must_finish_begin() } else { sched::ksync::must_finish_end() } }

    // ── nofail memory of a read-write mount (lane xfsnofail, design orch/designs/xfslog-mem.md) ──
    /// The mount's reserve of pages for the allocations made while its transaction mutex is held.
    pub type NoPool = mm::slab::nofail::Pool;
    /// While alive, small allocations of the task come from the pool or wait; they do not fail.
    pub type NoScope<'a> = mm::slab::nofail::Scope<'a>;
    /// A pool of `blocks` blocks of 32 KiB, or `None` (no memory).
    #[inline]
    pub fn nopool_new(blocks: usize) -> Option<NoPool> { NoPool::new(blocks) }
    /// Bring the pool back to its size (may sleep, reclaim and kill: no lock held). False: it could not be.
    #[inline]
    pub fn nopool_refill(p: &NoPool) -> bool { p.refill().is_ok() }
    /// The refill left too few larger chunks (fragmented memory): reclaim and sleep about `ms` milliseconds, no lock held. Time taken in ns.
    #[inline]
    pub fn nopool_coalesce(p: &NoPool, ms: u64) -> u64 { p.coalesce(ms) }
    /// Enter the scope if the pool holds `min` pages, `min_hi` of them in chunks of 8 KiB or more; `None` below that.
    #[inline]
    pub fn noscope<'a>(p: &'a NoPool, min: usize, min_hi: usize) -> Option<NoScope<'a>> { mm::slab::nofail::scope_hi(p, min, min_hi).ok() }
    /// Pages the scope has taken from its pool so far.
    #[inline]
    pub fn noscope_taken(s: &NoScope<'_>) -> usize { s.taken_pages() }
    /// Is the task inside a scope already (a file system stacked on a file of another one)?
    #[inline]
    pub fn in_noscope() -> bool { mm::slab::nofail::in_scope() }
    /// This build has nofail scopes.
    #[inline]
    pub fn has_nofail() -> bool { true }
    /// Why the task may not enter a scope (for the log): the scheduler's reason, else a task past its own exit or a reader/writer lock.
    #[inline]
    pub fn nosleep_reason() -> &'static str { sched::kalloc_wait_forbidden_reason().unwrap_or("may sleep") }
    /// The task is past its own exit (a zombie closing files): the only no-scope case in which the mount refuses work.
    #[inline]
    pub fn nosleep_is_exit() -> bool { sched::kalloc_wait_forbidden_reason() == Some(sched::KALLOC_PAST_EXIT) }
    /// May the task enter a scope (is it allowed to sleep)?
    #[inline]
    pub fn can_noscope() -> bool { mm::slab::nofail::can_scope() }

    /// The kernel's page cache of this mount's files, by inode number. Unbound (before the kernel made the `Serve`, or while
    /// it is torn down) nothing is cached and nothing is mapped.
    pub struct Pages(spin::Once<alloc::sync::Weak<dyn core::any::Any + Send + Sync>>);
    impl Pages {
        pub const fn new() -> Pages { Pages(spin::Once::new()) }
        pub fn bind(&self, serve: alloc::sync::Weak<dyn core::any::Any + Send + Sync>) { self.0.call_once(|| serve); }
        fn key(&self, ino: u64) -> Option<u64> {
            let any = self.0.get()?.upgrade()?;
            let sv = any.downcast_ref::<fscore::serve::Serve>()?;
            fscore::fast::key_of(fscore::SbId(sv.sb_id()?), ino)
        }
        /// Does a mapping hold the file?
        pub fn mapped(&self, ino: u64) -> bool { self.key(ino).map_or(false, |k| mm::pagecache::users(k) != 0) }
        /// Forget every cached page: the inode number is about to name another file.
        pub fn forget(&self, ino: u64) { if let Some(k) = self.key(ino) { mm::pagecache::drop_file(k); } }
        fn with<T>(&self, f: impl FnOnce(&fscore::serve::Serve) -> T) -> Option<T> {
            let any = self.0.get()?.upgrade()?;
            Some(f(any.downcast_ref::<fscore::serve::Serve>()?))
        }
        /// Are there pages that wait to be written?
        pub fn dirty(&self, ino: u64) -> bool { self.key(ino).map_or(false, |k| fscore::filemap::PageStore::dirty_in(&fscore::kstore::KSTORE, k, k) != 0) }
        /// The frame at kernel address `va` is still the dirty page `pg` of the file.
        pub fn still_dirty(&self, ino: u64, pg: u64, va: usize) -> bool { self.key(ino).map_or(false, |k| mm::pagecache::still_dirty(k, pg, mm::virt_to_phys(va))) }
        /// The first dirty page of the file from page `from` on.
        pub fn first_dirty(&self, ino: u64, from: u64) -> Option<u64> { mm::pagecache::first_dirty(self.key(ino)?, from) }
        /// Make a cached page dirty: a write-back on its way does not make it clean. False: it is not cached.
        pub fn redirty(&self, ino: u64, pg: u64) -> bool { self.key(ino).map_or(false, |k| mm::pagecache::dirty_at(k, pg)) }
        /// The caller's bytes into the pages of a file of `size` bytes. Bytes written or a negative errno.
        pub fn write(&self, ino: u64, cx: &fscore::Cx, size: u64, pos: u64, src: *const u8, len: usize) -> isize {
            self.with(|s| s.write_cached(ino, cx, size, pos, src, len)).unwrap_or(-5)
        }
        /// The size went from `old` to `new`.
        pub fn resize(&self, ino: u64, old: u64, new: u64) { self.with(|s| s.resize_cached(ino, old, new)); }
        /// Forget the pages `first..=last`, dirty ones too.
        pub fn drop_range(&self, ino: u64, first: u64, last: u64) { self.with(|s| s.drop_cached(ino, first, last)); }
        /// Write the dirty pages of the file back (`writepages`: no lock of that may be held).
        pub fn write_back(&self, ino: u64) -> bool { self.with(|s| s.write_back_file(ino).is_ok()).unwrap_or(false) }
    }

    /// The task is being killed.
    pub fn killed() -> bool { sched::signal::ending_signal_pending() }
    /// Free physical memory in bytes (sizes the log-replay budget).
    #[inline]
    pub fn free_bytes() -> usize { mm::buddy::free_pages().saturating_mul(4096) }

    /// `dev_t` of a character/block special file (Linux encoding).
    #[inline]
    pub fn makedev(major: u32, minor: u32) -> u64 { vfs_server::makedev(major, minor) }
    /// (major, minor) of a `dev_t`.
    #[inline]
    pub fn dev_major_minor(dev: u64) -> (u32, u32) { vfs_server::dev_major_minor(dev) }

    /// Console log line (no newline added).
    pub fn log(s: &str) { sched::conline::puts(s) }
    /// Decimal number on the console log.
    pub fn log_dec(v: u64) { sched::conline::dec(v) }
}
#[cfg(feature = "kernel")]
pub use imp::*;

#[cfg(all(feature = "module", not(feature = "kernel")))]
mod imp {
    /// Read `buf.len()` bytes at byte offset `byte` of block device `dev` (a registry index). False on I/O error.
    #[inline]
    pub fn blk_read(dev: usize, byte: u64, buf: &mut [u8]) -> bool {
        if buf.is_empty() { return true; }
        unsafe { kmod_fs::abi::sys_fs::kapi_blk_raw_read(dev as u64, byte, buf.as_mut_ptr(), buf.len()) == 0 }
    }

    /// Does block device `dev` hold an XFS volume (superblock magic)?
    pub fn blk_has_xfs(dev: usize) -> bool {
        let mut b = [0u8; 512];
        blk_read(dev, 0, &mut b) && &b[0..4] == b"XFSB"
    }

    // ── no write path in the module build: a read-write mount is refused ──
    pub struct FenceOwner;
    pub const WRITE_FUA: u32 = 1;
    pub const WRITE_PREFLUSH: u32 = 2;
    pub fn blk_writable(_dev: usize) -> bool { false }
    pub fn fence_owned(_dev: usize) -> FenceOwner { FenceOwner }
    pub fn fence_release(_o: &FenceOwner) {}
    pub fn blk_write(_dev: usize, _byte: u64, _buf: &[u8], _flags: u32, _o: &FenceOwner) -> bool { false }
    pub fn blk_flush(_dev: usize) -> bool { false }
    pub fn realtime() -> (i64, u32) { (0, 0) }
    pub type TxMutex<T> = spin::Mutex<T>;
    pub fn must_finish(_on: bool) {}

    // The module build has no write path: the pool types exist so that rw.rs compiles; no mount ever makes one.
    pub struct NoPool;
    pub struct NoScope<'a>(core::marker::PhantomData<&'a NoPool>);
    pub fn nopool_new(_blocks: usize) -> Option<NoPool> { None }
    pub fn nopool_refill(_p: &NoPool) -> bool { false }
    pub fn nopool_coalesce(_p: &NoPool, ms: u64) -> u64 { ms.max(1) * 1_000_000 }
    pub fn noscope<'a>(_p: &'a NoPool, _min: usize, _min_hi: usize) -> Option<NoScope<'a>> { None }
    pub fn noscope_taken(_s: &NoScope<'_>) -> usize { 0 }
    pub fn in_noscope() -> bool { false }
    pub fn can_noscope() -> bool { false }
    /// The loadable module has no nofail scopes at all: nothing is refused for lack of one.
    pub fn has_nofail() -> bool { false }
    pub fn nosleep_is_exit() -> bool { false }
    pub fn nosleep_reason() -> &'static str { "no nofail scopes in the module build" }
    pub struct Pages;
    impl Pages {
        pub const fn new() -> Pages { Pages }
        pub fn bind(&self, _serve: alloc::sync::Weak<dyn core::any::Any + Send + Sync>) {}
        pub fn mapped(&self, _ino: u64) -> bool { false }
        pub fn forget(&self, _ino: u64) {}
        pub fn dirty(&self, _ino: u64) -> bool { false }
        pub fn still_dirty(&self, _ino: u64, _pg: u64, _va: usize) -> bool { false }
        pub fn first_dirty(&self, _ino: u64, _from: u64) -> Option<u64> { None }
        pub fn redirty(&self, _ino: u64, _pg: u64) -> bool { false }
        pub fn write(&self, _ino: u64, _cx: &fscore::Cx, _size: u64, _pos: u64, _src: *const u8, _len: usize) -> isize { -30 }
        pub fn resize(&self, _ino: u64, _old: u64, _new: u64) {}
        pub fn drop_range(&self, _ino: u64, _first: u64, _last: u64) {}
        pub fn write_back(&self, _ino: u64) -> bool { false }
    }
    pub fn killed() -> bool { false }

    /// Free physical memory in bytes (sizes the log-replay budget).
    #[inline]
    pub fn free_bytes() -> usize { unsafe { kmod_fs::abi::sys_fs::kapi_free_bytes() as usize } }

    /// `dev_t` of a character/block special file (Linux encoding, as `vfs_server::makedev`).
    #[inline]
    pub fn makedev(major: u32, minor: u32) -> u64 {
        let (ma, mi) = (major as u64, minor as u64);
        ((ma & 0xfff) << 8) | (mi & 0xff) | ((mi & !0xff) << 12)
    }
    /// (major, minor) of a `dev_t` (as `vfs_server::dev_major_minor`).
    pub fn dev_major_minor(dev: u64) -> (u32, u32) { (((dev >> 8) & 0xfff) as u32, ((dev & 0xff) | ((dev >> 12) & !0xff)) as u32) }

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

/// Host tests (`tests/names.rs`): disks in memory, threads instead of tasks.
#[cfg(all(feature = "host", not(any(feature = "kernel", feature = "module"))))]
#[path = "kenv_host.rs"]
mod imp;
#[cfg(all(feature = "host", not(any(feature = "kernel", feature = "module"))))]
pub use imp::*;

/// A [`must_finish`] section that ends with the scope.
pub struct Finish(());
impl Finish { pub fn new() -> Finish { must_finish(true); Finish(()) } }
impl Drop for Finish { fn drop(&mut self) { must_finish(false); } }
