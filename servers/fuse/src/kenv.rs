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
    #[inline] pub fn poll_prepare_until(ns: u64) { sched::block_on_poll_prepare_until(ns) }
    #[inline] pub fn poll_commit() { sched::block_on_poll_commit() }
    #[inline] pub fn poll_cancel() { sched::block_on_poll_cancel() }

    /// The kernel's `Serve` of this mount (direct calls).
    pub struct ServeBind { serve: Once<Weak<Serve>>, port: AtomicU32 }
    impl ServeBind {
        pub fn new() -> Self { ServeBind { serve: Once::new(), port: AtomicU32::new(0) } }
        pub fn bind(&self, s: Weak<Serve>) { self.serve.call_once(|| s); }
        pub fn set_port(&self, p: u32) { self.port.store(p, Relaxed); }
        fn sv(&self) -> Option<Arc<Serve>> { self.serve.get().and_then(|w| w.upgrade()) }
        /// Superblock id once the fast table attached the mount (page cache keys).
        pub fn sb_id(&self) -> Option<SbId> {
            let p = self.port.load(Relaxed);
            if p == 0 { return None; }
            fscore::fast::sb_bound(p)
        }
        pub fn bump_ns_gen(&self) { if let Some(s) = self.sv() { s.bump_ns_gen(); } }
        pub fn inval_inode(&self, ino: u64, off: u64, len: u64) { if let Some(s) = self.sv() { s.inval_inode(ino, off, len); } }
        pub fn inval_entry(&self, parent: u64, name: &[u8]) { if let Some(s) = self.sv() { s.inval_entry(parent, name); } }
        pub fn drop_inode(&self, ino: u64) { if let Some(s) = self.sv() { s.drop_inode(ino); } }
        pub fn seed(&self, dir: u64, name: &[u8], e: &Entry) { if let Some(s) = self.sv() { s.seed(&vfs_server::FSCORE_HOST, dir, name, e); } }
        /// `inval_seq` to read before a request whose reply `seed_fill` will cache.
        pub fn fill_seq(&self) -> u64 { self.sv().map_or(0, |s| s.fill_seq()) }
        /// Cache a read-only reply's entry as a fill (dropped if an invalidation ran since `seq`).
        /// Namespace epoch to read before the same request.
        pub fn fill_epoch(&self) -> u64 { self.sv().map_or(0, |s| s.fill_epoch()) }
        pub fn seed_fill(&self, dir: u64, name: &[u8], e: &Entry, seq: u64, ep: u64) { if let Some(s) = self.sv() { s.seed_fill_ep(&vfs_server::FSCORE_HOST, dir, name, e, seq, ep); } }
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
    #[inline] pub fn has_signal() -> bool { unsafe { k::kapi_has_signal() != 0 } }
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
        pub fn seed(&self, dir: u64, name: &[u8], e: &Entry) { if let Some(sb) = self.sb() { unsafe { k::kapi_serve_seed(sb, dir, name.as_ptr(), name.len(), e); } } }
        // The module ABI has no fill entry point (a stable-ABI change): a loadable fuse keeps the plain seed.
        pub fn fill_seq(&self) -> u64 { 0 }
        pub fn fill_epoch(&self) -> u64 { 0 }
        pub fn seed_fill(&self, dir: u64, name: &[u8], e: &Entry, _seq: u64, _ep: u64) { self.seed(dir, name, e); }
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

pub use imp::*;
