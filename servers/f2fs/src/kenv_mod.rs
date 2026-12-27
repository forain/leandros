//! The module half of [`crate::kenv`]: the names this server uses of the kernel crates, over the `kapi_*` groups.
//!
//! The generic mount path of the kernel owns what a loaded file system has no part in: the mount table, the paths, the request
//! port, `Serve` with its name and inode caches. So a "port" is only this module's number of a mounted volume, `Serve` is the
//! handle `bind` got for it, and the calls that keep the mount table do nothing.

// The names are those of the kernel crates, also where the server does not read an answer.
#![allow(dead_code)]

pub use drivers::blkdev as virtio_blk;
#[path = "kenv_vfs.rs"]
pub mod vfs_server;

macro_rules! thread_fn {
    ($(#[$m:meta])* fn $n:ident() { $(let mut $v:ident = $i:expr;)? loop $b:block }) => {
        $(#[$m])* fn $n() { $(let mut $v = $i;)? while !$crate::kenv::sched::kthread::should_stop() $b }
    };
    (extern "C" fn $n:ident($a:ident: usize) $b:block) => { extern "C" fn $n($a: usize) $b };
}
pub(crate) use thread_fn;
pub fn start_thread(f: fn(), name: &'static [u8]) -> bool { sched::spawn_named(f, name).is_some() }

/// The page cache as the shared filemap uses it.
pub fn page_store() -> &'static kmod_fs::kstore::ModKStore {
    static S: spin::Once<kmod_fs::kstore::ModKStore> = spin::Once::new();
    S.call_once(kmod_fs::kstore::ModKStore::from_kernel)
}

/// End of the module: no volume is mounted. Ends the background threads and gives back what belongs to no volume.
pub fn module_exit() {
    sched::kthread::stop_all();
    mm::shrink::unregister_all();
}

pub mod sched {
    use alloc::string::String;
    use kmod_rt::kmod_abi::sys;

    pub type Pid = u32;
    pub const POLL_MASK_TIMED_ONLY: u64 = 0;
    pub fn block_on_poll_prepare_masked(deadline: u64, _mask: u64) { unsafe { kmod_fs::abi::sys_fsk::kapi_poll_prepare_until(deadline) } }
    pub fn block_on_poll_commit() { unsafe { kmod_fs::abi::sys_fsk::kapi_poll_commit() } }
    pub fn block_on_poll_cancel() { unsafe { kmod_fs::abi::sys_fsk::kapi_poll_cancel() } }
    pub fn monotonic_ns() -> u64 { unsafe { sys::kapi_monotonic_ns() } }
    pub fn clock_ts() -> (i64, i64) { let n = unsafe { sys::kapi_realtime_ns() }; ((n / 1_000_000_000) as i64, (n % 1_000_000_000) as i64) }
    /// The kernel has no call for it.
    pub fn thread_cpu_ns(_pid: Pid) -> u64 { 0 }
    pub fn current_pid() -> Pid { unsafe { sys::kapi_current_pid() } }
    /// Only of the calling thread: a request of another one names itself.
    pub fn tgid_of(pid: Pid) -> Pid { if pid == current_pid() { unsafe { sys::kapi_current_tgid() } } else { pid } }
    pub fn exe_path_try(tgid: Pid, out: &mut [u8]) -> Option<usize> {
        if tgid != unsafe { sys::kapi_current_tgid() } { return None; }
        let n = unsafe { sys::kapi_exe_path(out.as_mut_ptr(), out.len()) };
        (n > 0).then_some((n as usize).min(out.len()))
    }
    // The kernel applies RLIMIT_FSIZE before a write reaches a loaded file system.
    pub fn rlimit_of(_pid: Pid, _res: usize) -> u64 { task::RLIM_INFINITY }
    pub fn fsize_check(_pid: Pid, _limit: u64, _pos: u64, len: usize) -> Result<usize, isize> { Ok(len) }
    pub mod task { pub const RLIM_INFINITY: u64 = u64::MAX; pub const RLIMIT_FSIZE: usize = 1; }
    pub const KERNEL_STACK_SIZE: usize = 64 * 1024;

    pub fn pin_user_pages(ptr: usize, write: bool, out: &mut [u64]) -> bool {
        unsafe { kmod_fs::abi::sys_fsk::kapi_user_pages_pin(ptr, write as u32, out.as_mut_ptr(), out.len()) == 0 }
    }
    pub fn unpin_user_pages(pages: &[u64]) { unsafe { kmod_fs::abi::sys_fsk::kapi_user_pages_unpin(pages.as_ptr(), pages.len()) } }

    pub mod conline {
        static LINE: spin::Mutex<super::String> = spin::Mutex::new(super::String::new());
        /// Text for the kernel log, which takes whole lines: held until the end of the line.
        pub fn puts(s: &str) {
            let mut l = LINE.lock();
            for part in s.split_inclusive('\n') {
                let text = part.strip_suffix('\n').unwrap_or(part);
                if l.try_reserve(text.len()).is_ok() { l.push_str(text); }
                if text.len() != part.len() { let t = core::mem::take(&mut *l); kmod_rt::kinfo!("{}", t); }
            }
        }
        pub fn dec(v: u64) {
            let (mut b, mut i, mut v) = ([0u8; 20], 20, v);
            loop { i -= 1; b[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
            puts(core::str::from_utf8(&b[i..]).unwrap_or(""));
        }
    }

    pub mod irqctx {
        pub fn can_sleep() -> bool { unsafe { super::sys::kapi_can_sleep() } }
        pub fn sleep_forbidden_reason() -> Option<&'static str> { if can_sleep() { None } else { Some("may not sleep here") } }
    }

    pub mod signal {
        pub fn fatal_signal_pending() -> bool { unsafe { super::sys::kapi_fatal_signal_pending() } }
        pub fn has_deliverable_signal() -> bool { unsafe { kmod_fs::abi::sys_fsk::kapi_has_signal() != 0 } }
    }

    pub mod uaccess {
        pub const USER_END: usize = 0x0000_8000_0000_0000;
        /// # Safety
        /// One side is kernel memory of `len` bytes; the other may be user memory. Returns the bytes NOT copied.
        pub unsafe fn copy_raw(dst: *mut u8, src: *const u8, len: usize) -> usize { kmod_fs::abi::sys_fsk::kapi_copy_raw(dst, src, len) }
        pub fn read_user<T: Copy>(src: usize) -> Option<T> {
            let mut v = core::mem::MaybeUninit::<T>::uninit();
            let r = unsafe { super::sys::kapi_copy_from_user(v.as_mut_ptr() as *mut u8, src, core::mem::size_of::<T>()) };
            // SAFETY: all bytes were copied, and the callers ask for plain integers only.
            (r == 0).then(|| unsafe { v.assume_init() })
        }
        pub fn write_user<T: Copy>(dst: usize, v: T) -> bool {
            unsafe { super::sys::kapi_copy_to_user(dst, &v as *const T as *const u8, core::mem::size_of::<T>()) == 0 }
        }
    }

    pub mod ksync {
        pub use kmod_kapi::ksync::{KSemaphore, KSpinLock};
        use super::sys;
        use core::sync::atomic::{AtomicU32, Ordering};
        /// `sched::ksync::KMutex`, whose `new` takes no name and which knows its owner.
        pub struct KMutex<T> { m: kmod_kapi::ksync::KMutex<T>, owner: AtomicU32 }
        pub struct KMutexGuard<'a, T> { owner: &'a AtomicU32, g: kmod_kapi::ksync::KMutexGuard<'a, T> }
        impl<T> KMutex<T> {
            pub const fn new(v: T) -> Self { KMutex { m: kmod_kapi::ksync::KMutex::new("f2fs", v), owner: AtomicU32::new(0) } }
            fn held<'a>(&'a self, g: kmod_kapi::ksync::KMutexGuard<'a, T>) -> KMutexGuard<'a, T> {
                self.owner.store(super::current_pid() as u32 + 1, Ordering::Release);
                KMutexGuard { owner: &self.owner, g }
            }
            /// The pid of the holder + 1; 0: nobody holds it.
            pub fn owner_raw(&self) -> u32 { self.owner.load(Ordering::Acquire) }
            pub fn lock(&self) -> KMutexGuard<'_, T> { self.held(self.m.lock()) }
            pub fn lock_killable(&self) -> Option<KMutexGuard<'_, T>> { self.m.lock_killable().map(|g| self.held(g)) }
            pub fn try_lock(&self) -> Option<KMutexGuard<'_, T>> { self.m.try_lock().map(|g| self.held(g)) }
            pub fn lock_timeout(&self, ns: u64) -> Option<KMutexGuard<'_, T>> {
                let end = super::monotonic_ns().saturating_add(ns);
                loop {
                    if let Some(g) = self.try_lock() { return Some(g); }
                    if super::monotonic_ns() >= end { return None; }
                    super::kthread::msleep(1);
                }
            }
        }
        impl<T> core::ops::Deref for KMutexGuard<'_, T> { type Target = T; fn deref(&self) -> &T { &self.g } }
        impl<T> core::ops::DerefMut for KMutexGuard<'_, T> { fn deref_mut(&mut self) -> &mut T { &mut self.g } }
        // Runs before `g` lets go of the lock.
        impl<T> Drop for KMutexGuard<'_, T> { fn drop(&mut self) { self.owner.store(0, Ordering::Release) } }
        pub fn must_finish_begin() { unsafe { sys::kapi_must_finish_begin() } }
        pub fn must_finish_end() { unsafe { sys::kapi_must_finish_end() } }
        /// While it lives a fatal signal does not end the sleeps of this thread.
        pub struct MustFinish(());
        impl MustFinish { pub fn new() -> Self { must_finish_begin(); MustFinish(()) } }
        impl Drop for MustFinish { fn drop(&mut self) { must_finish_end() } }
        pub fn must_finish() -> MustFinish { MustFinish::new() }
    }

    pub mod kthread {
        use super::sys;
        use core::sync::atomic::{AtomicUsize, Ordering};
        pub fn cond_resched() { unsafe { sys::kapi_cond_resched() } }
        pub fn msleep(ms: u64) { unsafe { sys::kapi_msleep(ms) } }
        pub fn should_stop() -> bool { STOP.load(Ordering::Acquire) != 0 || unsafe { sys::kapi_kthread_should_stop() } }
        static STOP: AtomicUsize = AtomicUsize::new(0);
        static RUN: AtomicUsize = AtomicUsize::new(0);
        /// What a thread runs: a function without or with an argument.
        #[derive(Clone, Copy)]
        pub enum Body { Plain(fn()), Arg(extern "C" fn(usize), usize) }
        extern "C" fn tramp(p: *mut u8) {
            // SAFETY: made by `start`, and this is the only user.
            match *unsafe { alloc::boxed::Box::from_raw(p as *mut Body) } { Body::Plain(f) => f(), Body::Arg(f, a) => f(a) }
            RUN.fetch_sub(1, Ordering::AcqRel);
        }
        pub fn start(name: &[u8], b: Body) -> Option<super::Pid> {
            let p = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(b)) as *mut u8;
            RUN.fetch_add(1, Ordering::AcqRel);
            let r = unsafe { sys::kapi_kthread_spawn(name.as_ptr(), name.len(), tramp, p, kmod_rt::owner()) };
            if r > 0 { return Some(r as super::Pid); }
            RUN.fetch_sub(1, Ordering::AcqRel);
            // SAFETY: no thread was made that could take it.
            drop(unsafe { alloc::boxed::Box::from_raw(p as *mut Body) });
            None
        }
        /// Ask the threads to end and wait until each has left its function. The kernel still joins them before it frees the code.
        pub fn stop_all() {
            STOP.store(1, Ordering::Release);
            while RUN.load(Ordering::Acquire) != 0 { msleep(5); }
        }
    }
    pub fn spawn_named(f: fn(), name: &[u8]) -> Option<Pid> { kthread::start(name, kthread::Body::Plain(f)) }
    pub fn spawn_with_arg_named(f: extern "C" fn(usize), arg: usize, name: &[u8]) -> Option<Pid> { kthread::start(name, kthread::Body::Arg(f, arg)) }

    pub mod oom {
        /// The kernel's own flusher answers a wait for memory; this server's threads only keep their rhythm.
        pub mod wb {
            pub fn sleep(_i: usize, ns: u64) -> Option<u64> { super::super::kthread::msleep(ns / 1_000_000); None }
            pub fn served(_i: usize, _round: u64, _pages: usize, _left_out: bool) {}
        }
    }

    pub mod lockwatch { pub const L_F2FS: u8 = 9; }

    /// `sched::iolock` over the kernel's I/O lock.
    pub mod iolock {
        use core::cell::UnsafeCell;
        use core::sync::atomic::{AtomicUsize, Ordering};
        use kmod_fs::abi::{sys_fsk, KIoLockStat, KIOL_BOUNDED, KIOL_NOWAIT};
        pub const LONG_HOLD_NS: u64 = 500_000_000;
        #[derive(Default, Clone, Copy)]
        pub struct IoLockWindow { pub acquires: u64, pub waits: u64, pub wait_ns: u64, pub wait_max_ns: u64, pub hold_ns: u64, pub hold_max_ns: u64 }
        #[derive(Default, Clone, Copy)]
        pub struct IoLockStats { pub waits: u64, pub wait_ns: u64, pub wait_max_ns: u64, pub hold_max_ns: u64 }
        pub struct IoMutex<T> { h: AtomicUsize, name: &'static str, spin: bool, data: UnsafeCell<T> }
        // SAFETY: the kernel's lock lets one thread at a time at the data.
        unsafe impl<T: Send> Sync for IoMutex<T> {}
        unsafe impl<T: Send> Send for IoMutex<T> {}
        pub struct IoGuard<'a, T> { m: &'a IoMutex<T>, token: i64 }
        impl<T> IoMutex<T> {
            pub const fn new(_id: u8, name: &'static str, v: T) -> Self { IoMutex { h: AtomicUsize::new(0), name, spin: false, data: UnsafeCell::new(v) } }
            pub const fn new_spinning(_id: u8, name: &'static str, v: T) -> Self { IoMutex { h: AtomicUsize::new(0), name, spin: true, data: UnsafeCell::new(v) } }
            fn handle(&self) -> usize {
                let h = self.h.load(Ordering::Acquire);
                if h != 0 { return h; }
                loop {
                    let n = unsafe { sys_fsk::kapi_iolock_new(self.name.as_ptr(), self.name.len(), self.spin as u32) };
                    if n != 0 {
                        return match self.h.compare_exchange(0, n, Ordering::AcqRel, Ordering::Acquire) {
                            Ok(_) => n,
                            Err(w) => { unsafe { sys_fsk::kapi_iolock_free(n) }; w }
                        };
                    }
                    super::kthread::msleep(1); // no memory for the lock itself: only before the first mount
                }
            }
            fn take(&self, how: u32) -> Option<IoGuard<'_, T>> {
                let token = unsafe { sys_fsk::kapi_iolock_lock(self.handle(), how) };
                (token >= 0).then_some(IoGuard { m: self, token })
            }
            pub fn lock(&self) -> IoGuard<'_, T> { loop { if let Some(g) = self.take(0) { return g; } } }
            pub fn lock_bounded(&self) -> Option<IoGuard<'_, T>> { self.take(KIOL_BOUNDED) }
            pub fn try_lock(&self) -> Option<IoGuard<'_, T>> { self.take(KIOL_NOWAIT) }
            pub fn try_lock_nowait(&self) -> Option<IoGuard<'_, T>> { self.take(KIOL_NOWAIT) }
            fn stat(&self, window: bool) -> KIoLockStat {
                let mut s = KIoLockStat::default();
                let h = self.h.load(Ordering::Acquire);
                if h != 0 { unsafe { sys_fsk::kapi_iolock_stat(h, window as u32, &mut s) } }
                s
            }
            pub fn stats(&self) -> IoLockStats { let s = self.stat(false); IoLockStats { waits: s.waits, wait_ns: s.wait_ns, wait_max_ns: s.wait_max_ns, hold_max_ns: s.hold_max_ns } }
            pub fn take_window(&self) -> IoLockWindow {
                let s = self.stat(true);
                IoLockWindow { acquires: s.win_acquires, waits: s.win_waits, wait_ns: s.win_wait_ns, wait_max_ns: s.win_wait_max_ns, hold_ns: s.win_hold_ns, hold_max_ns: s.win_hold_max_ns }
            }
            pub fn waiters(&self) -> (usize, u32, u64) { let s = self.stat(false); (s.waiters as usize, s.oldest, s.oldest_ns) }
            pub fn owner_pid(&self) -> u32 { self.stat(false).owner }
            pub fn is_locked(&self) -> bool { self.owner_pid() != 0 }
            pub fn holder(&self) -> (u32, u64) { let s = self.stat(false); (s.owner, s.held_ns) }
        }
        impl<T> Drop for IoGuard<'_, T> { fn drop(&mut self) { unsafe { sys_fsk::kapi_iolock_unlock(self.m.h.load(Ordering::Relaxed), self.token) } } }
        impl<T> core::ops::Deref for IoGuard<'_, T> { type Target = T; fn deref(&self) -> &T { unsafe { &*self.m.data.get() } } }
        impl<T> core::ops::DerefMut for IoGuard<'_, T> { fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.m.data.get() } } }
    }
}

pub mod mm {
    use kmod_rt::kmod_abi::sys;
    pub fn phys_to_virt(phys: usize) -> usize { unsafe { sys::kapi_phys_to_virt(phys as u64) } }
    pub fn virt_to_phys(va: usize) -> usize { unsafe { sys::kapi_virt_to_phys(va) as usize } }
    pub mod buddy {
        pub fn total_pages() -> usize { let mut o = [0u64; 8]; unsafe { super::sys::kapi_mem_info(o.as_mut_ptr()) }; o[0] as usize }
    }
    /// Fault injection stays in the kernel: nothing fails here on purpose.
    pub mod failinj {
        pub static ENABLED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
        pub const F2FS_TAIL: usize = 6;
        pub const F2FS_TAIL_IO: usize = 7;
        pub const F2FS_WB: usize = 13;
        pub const F2FS_META: usize = 20;
        pub const F2FS_DATA: usize = 21;
        pub const F2FS_HOME: usize = 22;
        pub const F2FS_ICSUM: usize = 23;
        pub const F2FS_WBIO: usize = 24;
        pub const F2FS_WBPAGE: usize = 26;
        #[inline(always)] pub fn fail(_site: usize) -> bool { false }
        pub fn bg_enter(_cur: fn() -> u32) {}
        pub fn bg_leave() {}
    }
    /// `mm::pagecache` by the table the kernel gives a loaded file system.
    pub mod pagecache {
        use super::super::page_store as ps;
        use alloc::vec::Vec;
        use fscore::filemap::PageStore;
        pub fn atime_checked(key: u64, now: u64) { ps().atime_checked(key, now) }
        pub fn atime_due(key: u64, now: u64, period: u64) -> bool { ps().atime_due(key, now, period) }
        pub fn buffer_account(delta: isize) { ps().buffer_account(delta) }
        pub fn cap_pages() -> usize { super::buddy::total_pages() / 2 }
        /// The kernel configured its cache itself.
        pub fn configure(_read_cache: bool, _cap_mb: Option<u64>) {}
        pub fn dirty_in(lo: u64, hi: u64) -> usize { ps().dirty_in(lo, hi) }
        pub fn dirty_pages() -> usize { ps().dirty_pages() }
        pub fn drop_file(key: u64) { ps().drop_file(key) }
        pub fn drop_unused_range(key: u64, first: u64, last: u64) -> usize { ps().drop_unused_range(key, first, last) }
        pub fn extend(key: u64, from: u64, upto: u64) { ps().extend(key, from, upto) }
        pub fn file_size(key: u64) -> Option<u64> { ps().file_size(key) }
        pub fn frames_from(key: u64, from: &mut u64, out: &mut [usize]) -> usize { ps().frames_from(key, from, out) }
        pub fn invalidate_clean_range(key: u64, first: u64, last: u64) { ps().invalidate_clean_range(key, first, last) }
        pub fn invalidate_range(key: u64, first: u64, last: u64) { ps().invalidate_range(key, first, last) }
        pub fn is_orphan(key: u64) -> bool { ps().is_orphan(key) }
        pub fn is_mapped(key: u64) -> bool { ps().is_mapped(key) }
        pub fn maybe_reclaim() { ps().housekeep() }
        /// Part of `maybe_reclaim` here.
        pub fn purge() {}
        pub fn note_ctime(key: u64) { ps().note_ctime(key) }
        pub fn note_size(key: u64, size: u64) { ps().note_size(key, size) }
        /// Only of this module's volumes.
        pub fn orphans(out: &mut Vec<u64>) {
            super::super::serve::each_range(|lo, hi| {
                let mut b = [0u64; 64];
                let mut from = lo;
                loop {
                    let n = ps().orphans(from, hi, &mut b).min(b.len());
                    if n == 0 || out.try_reserve(n).is_err() { return; }
                    out.extend_from_slice(&b[..n]);
                    let last = b[..n].iter().copied().max().unwrap_or(hi);
                    if n < b.len() || last >= hi { return; }
                    from = last + 1;
                }
            })
        }
        pub fn set_orphan(key: u64) { ps().set_orphan(key) }
        pub fn set_size(key: u64, size: u64) { ps().set_size(key, size) }
        pub fn still_dirty(key: u64, pg: u64, phys: usize) -> bool { ps().still_dirty(key, pg, phys) }
        pub fn truncate(key: u64, size: u64) { ps().truncate(key, size) }
        pub fn wt_update<F: FnMut(usize, *mut u8, usize)>(key: u64, pos: u64, len: usize, copy: F) { ps().wt_update(key, pos, len, copy) }
    }
    pub mod shrink {
        use kmod_fs::abi::{sys_fsk, KShrinkCtl, KShrinkOps, KShrinkStat, KSHRINK_PAGECACHE, KSHRINK_SLAB};
        pub const DROP_PAGECACHE: u32 = KSHRINK_PAGECACHE;
        pub const DROP_SLAB: u32 = KSHRINK_SLAB;
        pub struct ShrinkCtl { pub level: u32, pub want: usize }
        #[derive(Default, Clone, Copy)]
        pub struct ShrinkStat { pub freed_pages: usize, pub objs: usize, pub kept: usize }
        pub trait Shrinker: Sync {
            fn name(&self) -> &'static str;
            fn levels(&self) -> u32;
            fn order(&self) -> u8;
            fn count(&self) -> usize;
            fn scan(&self, c: &ShrinkCtl) -> ShrinkStat;
        }
        static IDS: spin::Mutex<[(i64, usize); 4]> = spin::Mutex::new([(0, 0); 4]);
        // SAFETY (both): `ctx` is the box `register` made; it is freed only after the kernel gave the registration back.
        extern "C" fn count(ctx: usize) -> usize { unsafe { (*(ctx as *const &'static dyn Shrinker)).count() } }
        extern "C" fn scan(ctx: usize, c: *const KShrinkCtl, out: *mut KShrinkStat) {
            unsafe {
                let s = (*(ctx as *const &'static dyn Shrinker)).scan(&ShrinkCtl { level: (*c).level, want: (*c).want });
                *out = KShrinkStat { freed_pages: s.freed_pages, objs: s.objs, kept: s.kept };
            }
        }
        /// False when the kernel has no place for one more.
        fn register(s: &'static dyn Shrinker) -> bool {
            let ctx = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(s)) as usize;
            let ops = KShrinkOps { size: core::mem::size_of::<KShrinkOps>() as u32, levels: s.levels(), order: s.order() as _, _pad: 0, count: Some(count), scan: Some(scan) };
            let n = s.name();
            let id = unsafe { sys_fsk::kapi_shrinker_register(kmod_rt::owner(), n.as_ptr(), n.len(), &ops, ctx) };
            if id <= 0 {
                // SAFETY: the kernel did not take it.
                drop(unsafe { alloc::boxed::Box::from_raw(ctx as *mut &'static dyn Shrinker) });
                return false;
            }
            if let Some(p) = IDS.lock().iter_mut().find(|p| p.0 == 0) { *p = (id, ctx); return true; }
            unsafe { sys_fsk::kapi_shrinker_unregister(id) };
            false
        }
        pub fn register_once(done: &core::sync::atomic::AtomicBool, s: &'static dyn Shrinker) {
            use core::sync::atomic::Ordering::Relaxed;
            if !done.swap(true, Relaxed) && !register(s) { done.store(false, Relaxed); }
        }
        pub fn unregister_all() { for p in core::mem::take(&mut *IDS.lock()) { if p.0 != 0 { unsafe { sys_fsk::kapi_shrinker_unregister(p.0) }; } } }
    }
}

pub mod drivers {
    pub mod usb_storage { pub fn task_disk_wait_ns(_pid: u32) -> u64 { 0 } }
    pub mod nvidia_probe {
        fn cmdline() -> &'static str {
            let mut n = 0usize;
            let p = unsafe { kmod_rt::kmod_abi::sys::kapi_cmdline(&mut n) };
            if p.is_null() { return ""; }
            // SAFETY: the kernel's own command line, which stays.
            core::str::from_utf8(unsafe { core::slice::from_raw_parts(p, n) }).unwrap_or("")
        }
        pub fn cmdline_word(key: &str) -> Option<&'static str> {
            cmdline().split_ascii_whitespace().find_map(|t| t.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
        }
        pub fn cmdline_opt(key: &str) -> Option<u64> {
            let v = cmdline_word(key)?;
            match v.strip_prefix("0x") { Some(h) => u64::from_str_radix(h, 16).ok(), None => v.parse().ok() }
        }
    }
    pub mod blockdev {
        pub const WRITE_FUA: u32 = kmod_fs::abi::KBW_FUA;
        pub const WRITE_PREFLUSH: u32 = kmod_fs::abi::KBW_PREFLUSH;
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum BlkErr { Io, Unsupported, ReadOnly }
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum RawWriteErr { NoDevice, ReadOnly, Fenced, Unaligned, Io(BlkErr) }
    }
    pub mod blkdev {
        use super::blockdev::{BlkErr, RawWriteErr};
        use kmod_fs::abi::{sys_fs, KBlkDiscard, KBlkInfo, KBlkReq, KBC_QUEUES};
        const BLOCK: usize = 4096;

        // The owner id of the write fence of each device a volume of this module is on.
        static FENCES: spin::Mutex<[(usize, i64); 32]> = spin::Mutex::new([(0, 0); 32]);
        /// Take the write fence of `dev`: until [`fence_drop`] nobody else writes to it. False when a mount holds it already.
        pub fn fence_take(dev: usize) -> bool {
            if fence(dev) != 0 { return false; }
            let id = unsafe { sys_fs::kapi_blk_fence_own(dev as u64) };
            if id <= 0 { return false; }
            if let Some(p) = FENCES.lock().iter_mut().find(|p| p.1 == 0) { *p = (dev, id); return true; }
            unsafe { sys_fs::kapi_blk_fence_release(id) };
            false
        }
        pub fn fence_drop(dev: usize) {
            let id = { let mut t = FENCES.lock(); t.iter_mut().find(|p| p.1 != 0 && p.0 == dev).map(|p| core::mem::take(p).1) };
            if let Some(id) = id { unsafe { sys_fs::kapi_blk_fence_release(id) }; }
        }
        fn fence(dev: usize) -> i64 { FENCES.lock().iter().find(|p| p.1 != 0 && p.0 == dev).map_or(0, |p| p.1) }

        fn info(dev: usize) -> Option<KBlkInfo> { let mut i = KBlkInfo::default(); (unsafe { sys_fs::kapi_blk_info(dev as u64, &mut i) } == 0).then_some(i) }
        pub fn raw_geometry(dev: usize) -> Option<(u32, u64)> { info(dev).map(|i| (i.sector_size, i.bytes)) }
        /// The `/dev` name of the entry. The few names there are stay for the life of the module.
        pub fn dev_path(dev: usize) -> &'static str {
            static NAMES: spin::Mutex<alloc::vec::Vec<(usize, &'static str)>> = spin::Mutex::new(alloc::vec::Vec::new());
            let mut b = [0u8; 64];
            let n = unsafe { sys_fs::kapi_blk_path(dev as u64, b.as_mut_ptr(), b.len()) };
            if n <= 0 { return "?"; }
            let Ok(s) = core::str::from_utf8(&b[..(n as usize).min(b.len())]) else { return "?" };
            let mut t = NAMES.lock();
            if let Some(p) = t.iter().find(|p| p.0 == dev && p.1 == s) { return p.1; }
            let s: &'static str = alloc::boxed::Box::leak(alloc::string::String::from(s).into_boxed_str());
            t.push((dev, s));
            s
        }
        pub fn read_blocks(dev: usize, blk: u64, buf: &mut [u8]) -> bool {
            buf.is_empty() || unsafe { sys_fs::kapi_blk_raw_read(dev as u64, blk * BLOCK as u64, buf.as_mut_ptr(), buf.len()) == 0 }
        }
        pub fn read_block(dev: usize, blk: u64, buf: &mut [u8; BLOCK]) -> bool { read_blocks(dev, blk, buf) }
        pub fn write_blocks_flags(dev: usize, blk: u64, buf: &[u8], flags: u32) -> bool {
            let id = fence(dev);
            id != 0 && unsafe { sys_fs::kapi_blk_write_flags(dev as u64, blk * BLOCK as u64, buf.as_ptr(), buf.len(), flags, id) == 0 }
        }
        pub fn write_blocks(dev: usize, blk: u64, buf: &[u8]) -> bool { write_blocks_flags(dev, blk, buf, 0) }
        pub fn write_block(dev: usize, blk: u64, buf: &[u8; BLOCK]) -> bool { write_blocks_flags(dev, blk, buf, 0) }
        pub fn flush(dev: usize) -> bool { unsafe { sys_fs::kapi_blk_flush(dev as u64) == 0 } }

        /// [unit, first, max] in bytes.
        pub fn discard_info(dev: usize) -> Option<[u64; 3]> {
            let mut d = KBlkDiscard::default();
            (unsafe { sys_fs::kapi_blk_discard_info(dev as u64, &mut d) } == 0).then_some([d.unit, d.first, d.max])
        }
        pub fn raw_discard(dev: usize, off: u64, len: u64, allowed: &dyn Fn(u64, u64) -> bool) -> Result<(), RawWriteErr> {
            unsafe extern "C" fn ask(ctx: usize, off: u64, len: u64) -> i32 { (*(ctx as *const &dyn Fn(u64, u64) -> bool))(off, len) as i32 }
            match unsafe { sys_fs::kapi_blk_discard(dev as u64, off, len, fence(dev), Some(ask), &allowed as *const _ as usize) } {
                0 => Ok(()),
                -30 => Err(RawWriteErr::ReadOnly),
                -13 => Err(RawWriteErr::Fenced),
                -22 => Err(RawWriteErr::Unaligned),
                -95 => Err(RawWriteErr::Io(BlkErr::Unsupported)),
                -6 => Err(RawWriteErr::NoDevice),
                _ => Err(RawWriteErr::Io(BlkErr::Io)),
            }
        }

        // No direct I/O into user pages: the caller goes through its own buffer.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum ZcRes { Done, NoZc, Failed, Hung(u64) }
        pub fn rw_pages(_dev: usize, _write: bool, _blk: u64, _pages: &[u64]) -> ZcRes { ZcRes::NoZc }
        pub fn dma_epoch(_dev: usize) -> u64 { 0 }

        /// Writes of one checkpoint interval, handed over together (`drivers::blkdev::Batch`).
        #[must_use = "call finish() and check its result"]
        pub struct Batch<'a> { dev: usize, id: i64, queued: bool, n: usize, reqs: [KBlkReq; 64], bad: usize, first_bad: usize, seen: usize, _b: core::marker::PhantomData<&'a [u8]> }
        impl<'a> Batch<'a> {
            pub fn new(dev: usize) -> Option<Batch<'a>> {
                let id = fence(dev);
                if id == 0 { return None; }
                let queued = unsafe { sys_fs::kapi_blk_caps(dev as u64) } & KBC_QUEUES != 0;
                Some(Batch { dev, id, queued, n: 0, reqs: [KBlkReq { off: 0, buf: core::ptr::null(), len: 0 }; 64], bad: 0, first_bad: 0, seen: 0, _b: core::marker::PhantomData })
            }
            pub fn is_queued(&self) -> bool { self.queued }
            pub fn write(&mut self, blk: u64, buf: &'a [u8]) -> bool {
                if self.n == self.reqs.len() { self.send(); }
                self.reqs[self.n] = KBlkReq { off: blk * BLOCK as u64, buf: buf.as_ptr(), len: buf.len() };
                self.n += 1;
                true
            }
            fn send(&mut self) {
                if self.n == 0 { return; }
                let mut failed = 0usize;
                let r = unsafe { sys_fs::kapi_blk_write_batch(self.dev as u64, self.reqs.as_ptr(), self.n, self.id, &mut failed) };
                if r != 0 {
                    if self.bad == 0 { self.first_bad = self.seen + failed; }
                    self.bad += 1;
                }
                self.seen += self.n;
                self.n = 0;
            }
            /// Err: (index of the first write that is not done, how many failed at least).
            pub fn finish(mut self) -> Result<(), (usize, usize)> {
                self.send();
                if self.bad == 0 { Ok(()) } else { Err((self.first_bad, self.bad)) }
            }
        }
        impl Drop for Batch<'_> { fn drop(&mut self) { self.send(); } }
    }
}

pub mod ipc {
    pub const MESSAGE_INLINE_BYTES: usize = 440;
    #[derive(Clone, Copy)]
    pub struct Message { pub tag: u64, pub reply_port: u32, pub data: [u8; MESSAGE_INLINE_BYTES] }
    impl Message { pub fn empty() -> Self { Message { tag: 0, reply_port: 0, data: [0; MESSAGE_INLINE_BYTES] } } }
    pub mod port {
        use core::sync::atomic::{AtomicU32, Ordering};
        pub type Port = u32;
        /// A number for a volume, never one of a request port.
        pub fn create(_pid: u32) -> Option<Port> { static N: AtomicU32 = AtomicU32::new(0x4000_0000); Some(N.fetch_add(1, Ordering::Relaxed)) }
        pub fn register_kernel_handler(_p: Port, _h: fn(&super::Message, u32, u32) -> super::Message) -> bool { true }
        pub fn close(_p: Port) {}
    }
}

/// `fscore::serve`: the kernel's `Serve` of a volume, by the handle it gave this file system.
pub mod serve {
    use kmod_fs::abi::sys_fsk;
    use spin::Mutex;
    const N: usize = 64;
    /// The kernel gives a mount its superblock id only after it told us the handle: the id is asked for at the first use.
    const NO_ID: u32 = u32::MAX;
    /// (port, handle, id of the superblock or `NO_ID`)
    static TAB: Mutex<[(u32, usize, u32); N]> = Mutex::new([(0, 0, 0); N]);
    #[derive(Clone, Copy)]
    pub struct ServeRef(usize);
    /// What `get` gives, and `attach` makes.
    pub type Handle = ServeRef;
    pub use ServeRef as Serve;
    pub struct Room;
    impl Room { pub fn take() -> Result<Room, i32> { Ok(Room) } }
    pub fn bind(port: u32, sb: usize) -> bool {
        let mut t = TAB.lock();
        match t.iter_mut().find(|e| e.0 == 0) { Some(e) => { *e = (port, sb, NO_ID); true } None => false }
    }
    /// The keys stay until the last checkpoint is written, see `unbind`.
    pub fn unregister(_port: u32) {}
    pub fn unbind(port: u32) { for e in TAB.lock().iter_mut().filter(|e| e.0 == port) { *e = (0, 0, 0); } }
    /// The handle comes later, with `bind`.
    pub fn register(_port: u32, _s: ServeRef) {}
    pub fn get(port: u32) -> Option<ServeRef> { TAB.lock().iter().find(|e| port != 0 && e.0 == port).map(|e| ServeRef(e.1)) }
    pub fn has(port: u32) -> bool { get(port).is_some() }
    /// Asks the kernel without our lock held.
    fn ask(port: u32, sb: usize) -> Option<u32> {
        let id = u32::try_from(unsafe { sys_fsk::kapi_serve_sbid(sb) }).ok().filter(|&i| i != NO_ID)?;
        if let Some(e) = TAB.lock().iter_mut().find(|e| e.0 == port && e.1 == sb) { e.2 = id; }
        Some(id)
    }
    pub(super) fn sbid(port: u32) -> Option<u32> {
        let e = TAB.lock().iter().find(|e| port != 0 && e.0 == port).copied()?;
        if e.2 != NO_ID { Some(e.2) } else { ask(e.0, e.1) }
    }
    pub(super) fn port_of(sbid: u32) -> u32 {
        if sbid == NO_ID { return 0; }
        let t = *TAB.lock();
        if let Some(e) = t.iter().find(|e| e.0 != 0 && e.2 == sbid) { return e.0; }
        t.iter().find(|e| e.0 != 0 && e.2 == NO_ID && ask(e.0, e.1) == Some(sbid)).map_or(0, |e| e.0)
    }
    /// The page cache keys of every volume. One without an id has no pages yet.
    pub(super) fn each_range(mut f: impl FnMut(u64, u64)) {
        let t = *TAB.lock();
        for e in t.iter().filter(|e| e.0 != 0 && e.2 != NO_ID) { let (lo, hi) = super::fast::range(e.2); f(lo, hi); }
    }
    impl ServeRef {
        pub fn drop_inode(&self, ino: u64) { unsafe { sys_fsk::kapi_serve_drop_inode(self.0, ino) }; }
        pub fn open_path_tail(&self, _ino: u64, _out: &mut [u8]) -> usize { 0 }
        // The kernel closes its descriptors and changes its read-only state itself.
        pub fn close(&self, _id: u64) {}
        pub fn set_ro(&self, _ro: bool) {}
        pub fn no_more_opens(&self) {}
        pub fn shutdown(&self) {}
        // The rest is asked by the request port and the direct path of the built-in version, which a module does not have.
        pub fn in_room<T>(_room: Room, _fs: T, _prefix: &'static str) -> ServeRef { ServeRef(0) }
        pub fn set_direct(&self, _on: bool) {}
        pub fn is_ro(&self) -> bool { false }
        pub fn file_info(&self, _id: u64) -> Option<(u64, bool, fscore::Fh, u64, u64)> { None }
        pub fn kill_priv_at_w(&self, _ino: u64, _c: &xattr::Cred, _cx: &fscore::Cx, _now: u64, _append: bool, _pos: u64) -> Result<(), fscore::Errno> { Ok(()) }
        pub fn handle(&self, _host: &super::vfs_server::FscoreHost, _msg: &super::ipc::Message, _caller: u32) -> super::ipc::Message { super::ipc::Message::empty() }
    }
}

/// `fscore::detach`: the generic unmount path has its own.
pub mod detach {
    pub struct Finalizing;
    impl Finalizing { pub fn new(_dev: Option<usize>) -> Self { Finalizing } }
}

/// `fscore::fast`: the page cache keys of a volume.
pub mod fast {
    use super::serve;
    pub fn attach<T>(_port: u32, _sb: fscore::SbId, _ops: &'static T) {}
    pub fn sb_bound(port: u32) -> Option<fscore::SbId> { serve::sbid(port).map(fscore::SbId) }
    /// As `fscore::fast::key_of`.
    pub(super) fn range(sbid: u32) -> (u64, u64) { let lo = (sbid as u64 + 1) << 40; (lo, lo | ((1 << 40) - 1)) }
    pub fn key_of_port(port: u32, ino: u64) -> Option<u64> { serve::sbid(port).and_then(|s| fscore::fast::key_of(fscore::SbId(s), ino)) }
    pub fn key_range_of_port(port: u32) -> Option<(u64, u64)> { serve::sbid(port).map(range) }
    pub fn port_ino_of_key(key: u64) -> (u32, u64) { (((key >> 40) as u32).checked_sub(1).map_or(0, serve::port_of), key & ((1 << 40) - 1)) }
}
