//! `kenv`: the kernel services the FUSE server uses, and the only file of this crate that names a
//! kernel crate (`sched`, `vfs-server`, `ipc`) or a module kapi. Everything else sees the kernel
//! through these functions, so the same sources build in the kernel (`kernel`: direct calls) and as
//! the loadable module `modules/fuse` (`module`: the generic `kapi_*` file-system group).
use fscore::filemap::PageStore;

#[cfg(feature = "kernel")]
mod imp {
    use super::*;
    use alloc::sync::{Arc, Weak};
    use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
    use fscore::serve::Serve;
    use fscore::*;
    use spin::Once;

    pub use fscore::kstore::KSTORE;
    #[inline] pub fn store() -> &'static dyn PageStore { &KSTORE }
    #[inline] pub unsafe fn copy_raw(dst: *mut u8, src: *const u8, n: usize) -> usize { sched::uaccess::copy_raw(dst, src, n) }
    #[inline] pub fn cred_of(pid: u32) -> xattr::Cred { vfs_server::cred_of(pid) }
    #[inline] pub fn makedev(major: u32, minor: u32) -> u64 { vfs_server::makedev(major, minor) }
    #[inline] pub fn current_pid() -> u32 { sched::current_pid() as u32 }
    #[inline] pub fn monotonic_ns() -> u64 { sched::monotonic_ns() }
    #[inline] pub fn realtime_ns() -> u64 { sched::realtime_ns() }
    #[inline] pub fn wake_poll() { sched::wake_poll() }
    #[inline] pub fn wake_class(class: u32, index: u32) { sched::wake_poll_tagged(sched::poll_tag(class, index)) }
    #[inline] pub fn has_signal() -> bool { sched::has_deliverable_signal() }
    /// The calling process is ending (`sched::signal::ending_signal_pending`).
    #[inline] pub fn fatal() -> bool { sched::signal::ending_signal_pending() }
    /// The calling thread is inside `exit()` and has time for its closes; true: a signal ended the process (`sched::killunwind::in_exit`).
    #[inline] pub fn in_exit() -> Option<bool> { sched::killunwind::in_exit() }
    #[inline] pub fn poll_prepare_until(ns: u64) { sched::block_on_poll_prepare_until(ns) }
    #[inline] pub fn poll_commit() { sched::block_on_poll_commit() }
    #[inline] pub fn poll_cancel() { sched::block_on_poll_cancel() }

    /// Fill guard read before a request (`ServeBind::fill_begin`).
    #[derive(Clone, Copy)]
    pub struct FillTok { pub seq: u64, pub ep: u64 }

    /// The kernel's `Serve` of this mount (direct calls).
    pub struct ServeBind { serve: Once<Weak<Serve>>, port: AtomicU32, sb: Once<SbId> }
    impl ServeBind {
        pub fn new() -> Self { ServeBind { serve: Once::new(), port: AtomicU32::new(0), sb: Once::new() } }
        pub fn bind(&self, s: Weak<Serve>) { self.serve.call_once(|| s); }
        pub fn set_port(&self, p: u32) { self.port.store(p, Relaxed); }
        fn sv(&self) -> Option<Arc<Serve>> { self.serve.get().and_then(|w| w.upgrade()) }
        /// Superblock id once the fast table attached the mount (page cache keys). Kept here: the table forgets a mount that is gone.
        pub fn sb_id(&self) -> Option<SbId> {
            if let Some(s) = self.sb.get() { return Some(*s); }
            let p = self.port.load(Relaxed);
            if p == 0 { return None; }
            let s = fscore::fast::sb_bound(p)?;
            Some(*self.sb.call_once(|| s))
        }
        pub fn bump_ns_gen(&self) { if let Some(s) = self.sv() { s.bump_ns_gen(); } }
        pub fn inval_inode(&self, ino: u64, off: u64, len: u64) { if let Some(s) = self.sv() { s.inval_inode(ino, off, len); } }
        pub fn inval_entry(&self, parent: u64, name: &[u8]) { if let Some(s) = self.sv() { s.inval_entry(parent, name); } }
        pub fn drop_inode(&self, ino: u64) { if let Some(s) = self.sv() { s.drop_inode(ino); } }
        /// An overlay is made of this mount (`Serve::stacked`).
        pub fn stacked(&self) -> bool { self.layer_root(0).is_some() }
        /// The first directory from number `from` on that a layer is rooted at.
        pub fn layer_root(&self, from: u64) -> Option<u64> { self.sv()?.layer_root(from) }
        pub fn seed(&self, dir: u64, name: &[u8], e: &Entry) { if let Some(s) = self.sv() { s.seed(&vfs_server::FSCORE_HOST, dir, name, e); } }
        /// The guard counters to read BEFORE a request whose reply `seed_fill(_v)` will cache (a fill, not a mutation).
        pub fn fill_begin(&self) -> Option<FillTok> { self.sv().map(|s| FillTok { seq: s.fill_seq(), ep: s.fill_epoch() }) }
        /// Cache a read-only reply's entry as a fill (dropped if an invalidation ran since the token).
        pub fn seed_fill(&self, dir: u64, name: &[u8], e: &Entry, t: &FillTok) { if let Some(s) = self.sv() { s.seed_fill_ep(&vfs_server::FSCORE_HOST, dir, name, e, t.seq, t.ep); } }
        /// `seed_fill` for the entries of one reply.
        pub fn seed_fill_v(&self, dir: u64, ents: &[(&[u8], &Entry)], t: &FillTok) {
            if let Some(s) = self.sv() { for (n, e) in ents { s.seed_fill_ep(&vfs_server::FSCORE_HOST, dir, n, e, t.seq, t.ep); } }
        }
        /// Drop the generic caches of `ino`; the file system's own cache is already dropped, `invalidate` is not called back.
        pub fn inval_inode_nocb(&self, ino: u64, off: u64, len: u64) { if let Some(s) = self.sv() { s.inval_inode_nocb(ino, off, len); } }
        /// Attributes of `ino` (cached, else asked of the filesystem).
        pub fn attr(&self, ino: u64) -> R<Attr> {
            let s = self.sv().ok_or(EIO)?;
            s.iview(&vfs_server::FSCORE_HOST, ino, None, None).map(|v| v.attr)
        }
        /// Valid cached attributes only (never asks the daemon).
        pub fn peek_attr(&self, ino: u64) -> Option<Attr> { self.sv().and_then(|s| s.iview_peek(&vfs_server::FSCORE_HOST, ino)) }
    }
}

#[cfg(all(feature = "module", not(feature = "kernel")))]
mod imp {
    use super::*;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::{Acquire, Release, Relaxed}};
    use fscore::*;
    use kmod_fs::abi::sys_fsk as k;
    pub use kmod_fs::abi::KFillTok as FillTok;
    use kmod_fs::kstore::ModKStore;
    use kmod_rt::kmod_abi::sys as ks;

    /// The kernel page cache through the `kapi_kstore_ops` table, built on first use.
    pub struct LazyStore(spin::Once<ModKStore>);
    impl core::ops::Deref for LazyStore {
        type Target = ModKStore;
        fn deref(&self) -> &ModKStore { self.0.call_once(ModKStore::from_kernel) }
    }
    pub static KSTORE: LazyStore = LazyStore(spin::Once::new());
    #[inline] pub fn store() -> &'static dyn PageStore { &*KSTORE }
    #[inline] pub unsafe fn copy_raw(dst: *mut u8, src: *const u8, n: usize) -> usize { k::kapi_copy_raw(dst, src, n) }
    pub fn cred_of(pid: u32) -> xattr::Cred {
        let mut c = core::mem::MaybeUninit::<xattr::Cred>::uninit();
        let r = unsafe { k::kapi_cred_of(pid, c.as_mut_ptr(), core::mem::size_of::<xattr::Cred>()) };
        if r != 0 { return xattr::Cred::new(65534, 65534); }
        unsafe { c.assume_init() }
    }
    /// `dev_t` (Linux encoding), as `vfs_server::makedev`.
    #[inline] pub fn makedev(major: u32, minor: u32) -> u64 {
        let (ma, mi) = (major as u64, minor as u64);
        ((ma & 0xfff) << 8) | (mi & 0xff) | ((mi & !0xff) << 12)
    }
    #[inline] pub fn current_pid() -> u32 { unsafe { ks::kapi_current_pid() } }
    #[inline] pub fn monotonic_ns() -> u64 { unsafe { ks::kapi_monotonic_ns() } }
    #[inline] pub fn realtime_ns() -> u64 { unsafe { ks::kapi_realtime_ns() } }
    #[inline] pub fn wake_poll() { unsafe { k::kapi_poll_wake() } }
    #[inline] pub fn wake_class(class: u32, index: u32) { unsafe { k::kapi_poll_wake_class(class, index) } }
    #[inline] pub fn has_signal() -> bool { unsafe { k::kapi_has_signal() & 5 == 1 } }
    /// The calling process is ending (`sched::signal::ending_signal_pending`).
    #[inline] pub fn fatal() -> bool { unsafe { k::kapi_has_signal() & 2 != 0 } }
    /// The calling thread is inside `exit()` and has time for its closes; true: a signal ended the process (`sched::killunwind::in_exit`).
    #[inline] pub fn in_exit() -> Option<bool> { let v = unsafe { k::kapi_has_signal() }; (v & 4 != 0).then_some(v & 8 != 0) }
    #[inline] pub fn poll_prepare_until(ns: u64) { unsafe { k::kapi_poll_prepare_until(ns) } }
    #[inline] pub fn poll_commit() { unsafe { k::kapi_poll_commit() } }
    #[inline] pub fn poll_cancel() { unsafe { k::kapi_poll_cancel() } }

    /// The kernel's `Serve` of this mount, reached through its superblock handle (`kapi_serve_*`).
    pub struct ServeBind { sb: AtomicUsize, bound: AtomicBool }
    impl ServeBind {
        pub fn new() -> Self { ServeBind { sb: AtomicUsize::new(0), bound: AtomicBool::new(false) } }
        /// `SuperOps::bind_kernel_serve`: the kernel finished building the mount.
        pub fn bind_sb(&self, sb: usize) { self.sb.store(sb, Relaxed); self.bound.store(true, Release); }
        fn sb(&self) -> Option<usize> { if self.bound.load(Acquire) { Some(self.sb.load(Relaxed)) } else { None } }
        pub fn owner_only(&self, uid: u32, gid: u32) { if let Some(sb) = self.sb() { unsafe { k::kapi_serve_set_owner(sb, uid, gid); } } }
        pub fn sb_id(&self) -> Option<SbId> {
            let r = unsafe { k::kapi_serve_sbid(self.sb()?) };
            if r < 0 { None } else { Some(SbId(r as u32)) }
        }
        pub fn bump_ns_gen(&self) { if let Some(sb) = self.sb() { unsafe { k::kapi_serve_bump_ns_gen(sb); } } }
        pub fn inval_inode(&self, ino: u64, off: u64, len: u64) { if let Some(sb) = self.sb() { unsafe { k::kapi_serve_inval_inode(sb, ino, off, len); } } }
        pub fn inval_entry(&self, parent: u64, name: &[u8]) { if let Some(sb) = self.sb() { unsafe { k::kapi_serve_inval_entry(sb, parent, name.as_ptr(), name.len()); } } }
        pub fn drop_inode(&self, ino: u64) { if let Some(sb) = self.sb() { unsafe { k::kapi_serve_drop_inode(sb, ino); } } }
        /// An overlay is made of this mount (`Serve::stacked`).
        pub fn stacked(&self) -> bool { self.layer_root(0).is_some() }
        /// The first directory from number `from` on that a layer is rooted at.
        pub fn layer_root(&self, from: u64) -> Option<u64> { match unsafe { k::kapi_serve_layer_root(self.sb()?, from) } { 0 => None, i => Some(i) } }
        pub fn seed(&self, dir: u64, name: &[u8], e: &Entry) { if let Some(sb) = self.sb() { unsafe { k::kapi_serve_seed(sb, dir, name.as_ptr(), name.len(), e); } } }
        /// The opaque fill token of the kernel (`kapi_serve_fill_begin`), read before the request. None: no live mount.
        pub fn fill_begin(&self) -> Option<FillTok> {
            let mut t = FillTok { size: core::mem::size_of::<FillTok>() as u32, ..Default::default() };
            if unsafe { k::kapi_serve_fill_begin(self.sb()?, &mut t) } == 0 { Some(t) } else { None }
        }
        pub fn seed_fill(&self, dir: u64, name: &[u8], e: &Entry, t: &FillTok) {
            if let Some(sb) = self.sb() { unsafe { k::kapi_serve_seed_fill(sb, dir, name.as_ptr(), name.len(), e, t); } }
        }
        /// One kernel call (one mount lookup) for the whole reply.
        pub fn seed_fill_v(&self, dir: u64, ents: &[(&[u8], &Entry)], t: &FillTok) {
            let Some(sb) = self.sb() else { return };
            let v: alloc::vec::Vec<kmod_fs::abi::KSeedEnt> = ents.iter().map(|(n, e)| kmod_fs::abi::KSeedEnt { size: core::mem::size_of::<kmod_fs::abi::KSeedEnt>() as u32, _pad: 0, name: n.as_ptr(), nlen: n.len(), ent: *e as *const Entry }).collect();
            if !v.is_empty() { unsafe { k::kapi_serve_seed_fill_v(sb, dir, v.as_ptr(), v.len(), t); } }
        }
        /// The module dropped its own cache already (`KINV_NOCB`: the kernel does not enter the `invalidate` slot).
        pub fn inval_inode_nocb(&self, ino: u64, off: u64, len: u64) { if let Some(sb) = self.sb() { unsafe { k::kapi_serve_inval_inode2(sb, ino, off, len, kmod_fs::abi::KINV_NOCB); } } }
        pub fn attr(&self, ino: u64) -> R<Attr> {
            let sb = self.sb().ok_or(EIO)?;
            let (mut a, mut g) = (Attr::default(), 0u32);
            match unsafe { k::kapi_serve_iview(sb, ino, core::ptr::null(), &mut a, &mut g) } { 0 => Ok(a), r => Err(Errno(-r)) }
        }
        pub fn peek_attr(&self, ino: u64) -> Option<Attr> {
            let mut a = Attr::default();
            if unsafe { k::kapi_serve_iview_peek(self.sb()?, ino, &mut a) } == 0 { Some(a) } else { None }
        }
    }
}

#[cfg(all(feature = "hosttest", not(any(feature = "kernel", feature = "module"))))]
mod imp {
    use super::*;
    use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
    use fscore::memstore::MemStore;
    use fscore::*;
    use std::sync::OnceLock;

    pub struct HostStore(OnceLock<MemStore>);
    impl core::ops::Deref for HostStore { type Target = MemStore; fn deref(&self) -> &MemStore { self.0.get_or_init(|| MemStore::new(4096)) } }
    pub static KSTORE: HostStore = HostStore(OnceLock::new());
    pub fn store() -> &'static dyn PageStore { &*KSTORE }
    /// # Safety
    /// Both sides must be valid for `n` bytes.
    pub unsafe fn copy_raw(dst: *mut u8, src: *const u8, n: usize) -> usize { unsafe { core::ptr::copy_nonoverlapping(src, dst, n) }; 0 }
    pub fn cred_of(_: u32) -> xattr::Cred { xattr::Cred::new(0, 0) }
    pub fn makedev(major: u32, minor: u32) -> u64 { (major as u64) << 8 | minor as u64 }
    pub fn current_pid() -> u32 { 1 }
    pub fn monotonic_ns() -> u64 { static T: OnceLock<std::time::Instant> = OnceLock::new(); T.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64 + 1 }
    pub fn realtime_ns() -> u64 { monotonic_ns() }
    pub fn wake_poll() {}
    pub fn wake_class(_: u32, _: u32) {}
    pub fn has_signal() -> bool { false }
    pub fn fatal() -> bool { false }
    pub fn in_exit() -> Option<bool> { None }
    pub fn poll_prepare_until(_: u64) {}
    pub fn poll_commit() { std::thread::sleep(std::time::Duration::from_micros(100)); }
    pub fn poll_cancel() {}

    #[derive(Clone, Copy)]
    pub struct FillTok;
    /// No `Serve`: a file system with page cache keys of its own, all of whose files have `size` bytes.
    pub struct ServeBind { sb: u32, pub size: AtomicU64 }
    impl ServeBind {
        #[allow(clippy::new_without_default)]
        pub fn new() -> Self { static N: AtomicU32 = AtomicU32::new(1); ServeBind { sb: N.fetch_add(1, Relaxed), size: AtomicU64::new(0) } }
        pub fn sb_id(&self) -> Option<SbId> { Some(SbId(self.sb)) }
        pub fn bump_ns_gen(&self) {}
        pub fn inval_inode(&self, _: u64, _: u64, _: u64) {}
        pub fn inval_entry(&self, _: u64, _: &[u8]) {}
        pub fn drop_inode(&self, _: u64) {}
        pub fn stacked(&self) -> bool { false }
        pub fn layer_root(&self, _: u64) -> Option<u64> { None }
        pub fn fill_begin(&self) -> Option<FillTok> { None }
        pub fn seed_fill(&self, _: u64, _: &[u8], _: &Entry, _: &FillTok) {}
        pub fn seed_fill_v(&self, _: u64, _: &[(&[u8], &Entry)], _: &FillTok) {}
        pub fn seed(&self, _: u64, _: &[u8], _: &Entry) {}
        pub fn attr(&self, _: u64) -> R<Attr> { Ok(Attr { mode: S_IFREG | 0o644, size: self.size.load(Relaxed), ..Attr::default() }) }
        pub fn peek_attr(&self, ino: u64) -> Option<Attr> { self.attr(ino).ok() }
    }
}

pub use imp::*;

/// While it lives the calling thread is not reaped where it waits: when another thread ends the process or runs execve, it leaves
/// the kernel by itself first. A thread that has a request on its way, or holds what others wait for, needs one: nobody else
/// cleans up after it. Every wait under it must look at [`fatal`].
pub struct MustFinish(());
impl MustFinish {
    pub fn new() -> MustFinish { store().critical(true); MustFinish(()) }
}
impl Drop for MustFinish { fn drop(&mut self) { store().critical(false); } }
