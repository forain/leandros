//! The kernel services of this crate, and the only file that names a kernel crate. `kernel`: direct calls;
//! `hosttest`: the same functions over std and the heap page store, with the in-process server behind [`test`].
use alloc::sync::{Arc, Weak};
use core::any::Any;
use fscore::serve::{Host, Serve};
use fscore::{Entry, SbId};
use nfs4::Env;
use spin::Once;

/// `dev_t` in Linux's encoding.
pub fn makedev(major: u32, minor: u32) -> u64 {
    let (a, i) = (major as u64, minor as u64);
    (a & 0xfff) << 8 | i & 0xff | (i & !0xff) << 12 | (a & !0xfff) << 32
}
pub fn splitdev(d: u64) -> (u32, u32) { ((d >> 8 & 0xfff | d >> 32 & !0xfff) as u32, (d & 0xff | d >> 12 & !0xff) as u32) }

/// Guard counters read before a request whose reply fills the name cache.
pub struct FillTok { seq: u64, ep: u64 }

/// The kernel's `Serve` of this mount.
pub struct ServeBind(Once<Weak<Serve>>);
impl ServeBind {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self { ServeBind(Once::new()) }
    pub fn bind(&self, s: Weak<dyn Any + Send + Sync>) {
        if let Some(s) = s.upgrade().and_then(|a| a.downcast::<Serve>().ok()) { self.0.call_once(|| Arc::downgrade(&s)); }
    }
    fn sv(&self) -> Option<Arc<Serve>> { self.0.get()?.upgrade() }
    pub fn sb_id(&self) -> Option<SbId> { sb_of(&*self.sv()?) }
    pub fn bump_ns_gen(&self) { if let Some(s) = self.sv() { s.bump_ns_gen(); } }
    pub fn inval_entry(&self, dir: u64, name: &[u8]) { if let Some(s) = self.sv() { s.inval_entry(dir, name); } }
    pub fn drop_inode(&self, ino: u64) { if let Some(s) = self.sv() { s.drop_inode(ino); } }
    /// An overlay is made of this mount (`Serve::stacked`).
    pub fn stacked(&self) -> bool { self.layer_root(0).is_some() }
    /// The first directory from number `from` on that a layer is rooted at.
    pub fn layer_root(&self, from: u64) -> Option<u64> { self.sv()?.layer_root(from) }
    pub fn fill_begin(&self) -> Option<FillTok> { self.sv().map(|s| FillTok { seq: s.fill_seq(), ep: s.fill_epoch() }) }
    pub fn seed_fill_v(&self, dir: u64, ents: &[(&[u8], &Entry)], t: &FillTok) {
        if let Some(s) = self.sv() { for (n, e) in ents { s.seed_fill_ep(host(), dir, n, e, t.seq, t.ep); } }
    }
}

/// The locks of programs here on file `ino` of the mount, see `Host::file_locks`. False: no memory.
pub fn file_locks(sv: &ServeBind, ino: u64, posix: bool, flock: bool, out: &mut alloc::vec::Vec<(u64, u64, bool)>) -> bool {
    sv.sv().is_none_or(|s| host().file_locks(port_of(&s), ino, posix, flock, out))
}

/// While one lives the task is not taken down in the middle of its work, even when its process is killed: requests, the sender's
/// turn, slots and gates have others waiting for them. What waits looks at `Env::killed` and ends soon.
pub struct Finish(());
impl Finish {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Finish { finish_begin(); Finish(()) }
}
impl Drop for Finish { fn drop(&mut self) { finish_end(); } }

#[cfg(feature = "kernel")]
mod imp {
    use super::*;
    use crate::Opts;
    use alloc::boxed::Box;
    use alloc::vec::Vec;
    use fscore::filemap::PageStore;
    use net_server::ksock::KSock;
    use nfs4::env::{Conn, Event};

    pub fn store() -> &'static dyn PageStore { &fscore::kstore::KSTORE }
    pub fn host() -> &'static dyn Host { &vfs_server::FSCORE_HOST }
    pub fn sb_of(s: &Serve) -> Option<SbId> { s.sb_id().map(SbId) }
    pub fn port_of(s: &Serve) -> u32 { s.port() }
    /// Copy between kernel and user memory; returns the number of bytes not copied.
    /// # Safety
    /// The kernel side must be valid for `n` bytes.
    pub unsafe fn copy_raw(dst: *mut u8, src: *const u8, n: usize) -> usize { unsafe { sched::uaccess::copy_raw(dst, src, n) } }
    pub fn finish_begin() { sched::ksync::must_finish_begin() }
    pub fn finish_end() { sched::ksync::must_finish_end() }
    /// Nodes of one mount at most, apart from those in use.
    pub const MAX_NODES: usize = 1 << 16;
    pub fn cred_of(pid: u32) -> xattr::Cred { vfs_server::cred_of(pid) }
    pub fn current_pid() -> u32 { sched::current_pid() as u32 }
    pub fn realtime_ns() -> u64 { sched::realtime_ns() }
    /// This open is execve() reading a program: execute permission is enough.
    pub fn exec_open() -> bool { vfs_server::exec_open_active() }
    pub fn random() -> [u8; 16] { let mut b = [0u8; 16]; sched::random::fill(&mut b); b }
    pub fn machine_name() -> Vec<u8> { let ((h, n), _) = sched::ns::uts_names(0); h[..n.min(h.len())].to_vec() }

    struct TcpConn(KSock);
    impl Conn for TcpConn {
        fn send(&self, b: &[u8], deadline: u64) -> Result<(), i32> { self.0.send(b, deadline) }
        fn recv(&self, b: &mut [u8]) -> Result<usize, i32> { self.0.recv(b) }
        fn shutdown(&self) { self.0.shutdown() }
    }

    struct KernelEnv { addr: core::net::IpAddr, port: u16, resvport: bool }
    /// A server that does not answer a connection request by then is tried again by the caller.
    const CONNECT_NS: u64 = 20_000_000_000;

    impl Env for KernelEnv {
        fn now_ns(&self) -> u64 { sched::monotonic_ns() }
        fn connect(&self) -> Result<Arc<dyn Conn>, i32> {
            let s = KSock::connect(self.addr, self.port, self.resvport, sched::monotonic_ns().saturating_add(CONNECT_NS))?;
            Ok(Arc::new(TcpConn(s)))
        }
        fn wait(&self, ev: &Event, seen: u64, deadline: u64) {
            if ev.seq() != seen { return; }
            let key = sched::poll_key(sched::poll_class::NFS, ev.id());
            sched::block_on_poll_prepare_tag(deadline, &sched::PollTag::keyed(&[key], 0));
            if ev.seq() != seen { sched::block_on_poll_cancel(); return; }
            sched::block_on_poll_commit();
        }
        fn wake(&self, ev: &Event) { sched::wake_poll_key(sched::poll_key(sched::poll_class::NFS, ev.id())); }
        // A service thread never has a signal, so this is false there.
        fn killed(&self) -> bool { sched::signal::fatal_signal_pending() }
        // Not the exit of a program that ends by itself: as on Linux that waits for a hard mount until somebody kills it.
        fn leaving(&self) -> bool { sched::killunwind::in_exit() == Some(true) }
        fn spawn(&self, name: &'static str, f: Box<dyn FnOnce() + Send>) -> bool { sched::kthread::spawn(name, f).is_some() }
        fn log(&self, msg: &str) {
            unsafe extern "C" { fn arch_serial_putc(b: u8); }
            // SAFETY: the console output routine of the kernel, callable from any context.
            for part in ["[NFS] ", msg, "\n"] { for &b in part.as_bytes() { unsafe { arch_serial_putc(b) } } }
        }
    }

    pub fn env(o: &Opts) -> Arc<dyn Env> { Arc::new(KernelEnv { addr: o.addr, port: o.port, resvport: o.resvport }) }
}

#[cfg(all(feature = "hosttest", not(feature = "kernel")))]
mod imp {
    use super::*;
    use crate::Opts;
    use alloc::vec::Vec;
    use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use fscore::filemap::PageStore;
    use fscore::memstore::MemStore;
    use std::cell::{Cell, RefCell};
    use std::sync::{Mutex, OnceLock};

    static STORE: OnceLock<MemStore> = OnceLock::new();
    pub fn heap_store() -> &'static MemStore { STORE.get_or_init(|| MemStore::new(16384)) }
    pub fn store() -> &'static dyn PageStore { heap_store() }
    /// # Safety
    /// Both sides must be valid for `n` bytes.
    pub unsafe fn copy_raw(dst: *mut u8, src: *const u8, n: usize) -> usize { unsafe { core::ptr::copy_nonoverlapping(src, dst, n) }; 0 }
    std::thread_local! {
        static CRED: RefCell<xattr::Cred> = RefCell::new(xattr::Cred::new(0, 0));
        static EXEC: Cell<bool> = const { Cell::new(false) };
    }
    pub fn finish_begin() {}
    pub fn finish_end() {}
    pub const MAX_NODES: usize = 4096;
    pub fn cred_of(_pid: u32) -> xattr::Cred { CRED.with(|c| c.borrow().clone()) }
    pub fn current_pid() -> u32 { 1 }
    pub fn realtime_ns() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64) }
    pub fn exec_open() -> bool { EXEC.with(Cell::get) }
    pub fn random() -> [u8; 16] {
        static N: AtomicU64 = AtomicU64::new(1);
        let mut b = [0u8; 16];
        b[..8].copy_from_slice(&(realtime_ns() ^ (std::process::id() as u64) << 40).to_le_bytes());
        b[8..].copy_from_slice(&N.fetch_add(1, Relaxed).to_le_bytes());
        b
    }
    pub fn machine_name() -> Vec<u8> { b"test".to_vec() }

    /// Every mount gets a page-cache key space of its own, as the kernel's mount table gives one.
    pub fn sb_of(s: &Serve) -> Option<SbId> {
        static SBS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        let (mut v, p) = (SBS.lock().unwrap(), s as *const Serve as usize);
        let i = v.iter().position(|x| *x == p).unwrap_or_else(|| { v.push(p); v.len() - 1 });
        Some(SbId(i as u32 + 1))
    }
    /// The tests' mounts have no port: the page-cache number tells them apart.
    pub fn port_of(s: &Serve) -> u32 { sb_of(s).map_or(0, |s| s.0) }
    /// The lock table: port, inode, program, start, end, exclusive.
    static LOCKS: Mutex<Vec<(u32, u64, u32, u64, u64, bool)>> = Mutex::new(Vec::new());
    pub struct TestHost;
    impl Host for TestHost {
        fn cred(&self, pid: u32) -> xattr::Cred { cred_of(pid) }
        /// `p` is the address of a `&[u8]`.
        fn cstr<'a>(&self, p: u64) -> &'a [u8] { unsafe { *(p as *const &'a [u8]) } }
        fn put(&self, _: u64, _: &[u8]) -> bool { true }
        fn write_stat(&self, _: u64, _: u64, _: &fscore::Attr) {}
        fn write_statfs(&self, _: u64, _: &fscore::StatFs) {}
        fn now_ns(&self) -> u64 { static T: OnceLock<std::time::Instant> = OnceLock::new(); T.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64 + 1 }
        fn strict_links(&self) -> bool { false }
        fn redirect(&self, _: &[u8], _: &[u8]) {}
        fn file_locks(&self, port: u32, ino: u64, posix: bool, _flock: bool, out: &mut Vec<(u64, u64, bool)>) -> bool {
            if posix { out.extend(LOCKS.lock().unwrap().iter().filter(|l| (l.0, l.1) == (port, ino)).map(|l| (l.3, l.4, l.5))); }
            true
        }
    }
    pub fn host() -> &'static dyn Host { &TestHost }

    /// The tests mount with `NfsFs::mount` and the mock server's `Env`.
    pub fn env(_o: &Opts) -> Arc<dyn Env> { nfs4::mock::Server::new().env() }

    pub mod test {
        use super::*;
        /// One request of program `who`, as the VFS makes it.
        pub struct Req { pub port: u32, pub ino: u64, pub who: u32, pub start: u64, pub end: u64, pub want: Option<bool> }
        impl fscore::LocalLock for Req {
            fn busy(&mut self) -> fscore::R<bool> {
                let x = self.want == Some(true);
                Ok(LOCKS.lock().unwrap().iter().any(|l| (l.0, l.1) == (self.port, self.ino) && l.2 != self.who && l.3 < self.end && self.start < l.4 && (x || l.5)))
            }
            fn set(&mut self) -> fscore::R<bool> {
                let mut t = LOCKS.lock().unwrap();
                let old = std::mem::take(&mut *t);
                let mut freed = false;
                for l in old {
                    if (l.0, l.1, l.2) != (self.port, self.ino, self.who) || l.4 <= self.start || self.end <= l.3 { t.push(l); continue; }
                    freed |= self.want != Some(l.5);
                    if l.3 < self.start { t.push((l.0, l.1, l.2, l.3, self.start, l.5)); }
                    if self.end < l.4 { t.push((l.0, l.1, l.2, self.end, l.4, l.5)); }
                }
                if let Some(x) = self.want { t.push((self.port, self.ino, self.who, self.start, self.end, x)); }
                Ok(freed)
            }
        }
        /// Program `who` closed the file or ended.
        pub fn drop_locks(who: u32) { LOCKS.lock().unwrap().retain(|l| l.2 != who); }
        /// Who the calling thread is from now on.
        pub fn set_cred(c: xattr::Cred) { super::CRED.with(|s| *s.borrow_mut() = c); }
        pub fn set_exec(on: bool) { super::EXEC.with(|s| s.set(on)); }
    }
}

pub use imp::*;
