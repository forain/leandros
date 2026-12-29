//! `fscore::detach::end`: an open that comes between the look at a lazily unmounted mount and its teardown. In a program of its
//! own: the registry is a global.
use fscore::detach::{self, Detached, End};
use fscore::proto::VFS_OPEN;
use fscore::serve::{Host, Serve};
use fscore::testfs::RamFs;
use fscore::*;
use ipc::Message;
use std::sync::{atomic::{AtomicBool, Ordering::SeqCst}, mpsc, Arc, Mutex};
use std::time::Duration;

struct H;
impl Host for H {
    fn cred(&self, _: u32) -> xattr::Cred { xattr::Cred::ROOT }
    fn cstr<'a>(&self, p: u64) -> &'a [u8] { unsafe { &*(p as *const Vec<u8>) } }
    fn put(&self, _: u64, _: &[u8]) -> bool { true }
    fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
    fn write_statfs(&self, _: u64, _: &StatFs) {}
    fn now_ns(&self) -> u64 { 0 }
    fn strict_links(&self) -> bool { false }
    fn redirect(&self, _: &[u8], _: &[u8]) {}
}
fn open(sv: &Serve) -> i64 { sv.open_direct(&H, b"/f", 0, 1).unwrap() }
fn create(sv: &Serve) -> i64 {
    let p = b"/f".to_vec();
    let mut m = Message::empty();
    m.tag = VFS_OPEN;
    for (i, x) in [&p as *const Vec<u8> as u64, 0o101, 0o644].into_iter().enumerate() { m.data[i * 8..i * 8 + 8].copy_from_slice(&x.to_le_bytes()); }
    i64::from_le_bytes(sv.handle(&H, &m, 1).data[0..8].try_into().unwrap())
}

/// `first`: what happens after the look, before the end begins. `inside`: during the flush.
struct Mnt { sv: Arc<Serve>, first: Mutex<Option<Box<dyn FnOnce() + Send>>>, inside: Mutex<Option<Box<dyn FnOnce() + Send>>>, clean: AtomicBool, refuse: AtomicBool, did: Mutex<Vec<End>> }
impl Detached for Mnt {
    fn port(&self) -> u32 { 10 }
    fn dev(&self) -> Option<usize> { Some(3) }
    fn busy(&self) -> bool { self.sv.open_files() != 0 }
    fn finalize(self: Arc<Self>) {
        if let Some(f) = self.first.lock().unwrap().take() { f(); }
        let flush = || { if let Some(f) = self.inside.lock().unwrap().take() { f(); } true };
        let unmount = || {
            if self.refuse.load(SeqCst) { return false; }
            assert_eq!(self.sv.open_files(), 0, "torn down with a file open");
            self.sv.shutdown();
            true
        };
        let r = detach::end(self.clone(), Some(&self.sv), || false, flush, || !self.clean.load(SeqCst), unmount);
        self.did.lock().unwrap().push(r);
    }
}
fn mnt() -> Arc<Mnt> {
    let sv = Serve::new(RamFs::new(), "/");
    let f = create(&sv);
    assert!(f >= 0 && sv.close_direct(f as u64) == 0);
    let m = Arc::new(Mnt { sv, first: Mutex::new(None), inside: Mutex::new(None), clean: AtomicBool::new(true), refuse: AtomicBool::new(false), did: Mutex::new(Vec::new()) });
    detach::register(m.clone());
    m
}
fn did(m: &Mnt) -> Vec<End> { std::mem::take(&mut *m.did.lock().unwrap()) }

#[test]
fn an_open_after_the_look_keeps_the_mount_or_finds_nothing() {
    // The open is first: the mount goes on, and with the last close it goes.
    let m = mnt();
    let (tx, rx) = mpsc::channel();
    let sv = m.sv.clone();
    *m.first.lock().unwrap() = Some(Box::new(move || tx.send(open(&sv)).unwrap()));
    detach::reap();
    let f = rx.recv().unwrap();
    assert!(f >= 0 && did(&m) == [End::InUse] && detach::dev_busy(3));
    detach::reap();
    assert!(did(&m).is_empty(), "in use: not even tried");
    let g = open(&m.sv);
    assert!(g >= 0, "the mount works on");
    for f in [f, g] { assert_eq!(m.sv.close_direct(f as u64), 0); }
    detach::reap();
    assert!(did(&m) == [End::Gone] && !detach::dev_busy(3) && detach::count() == 0);

    // The teardown is first: the open waits for it, and finds nothing.
    let m = mnt();
    let (tx, rx) = mpsc::channel();
    let sv = m.sv.clone();
    *m.inside.lock().unwrap() = Some(Box::new(move || {
        let (begun, b) = mpsc::channel();
        let s = sv.clone();
        std::thread::spawn(move || { begun.send(()).unwrap(); tx.send(open(&s)).unwrap(); });
        b.recv().unwrap();
        std::thread::sleep(Duration::from_millis(50)); // (shorter: the open comes later, and finds nothing either)
        assert_eq!(sv.open_files(), 0);
    }));
    detach::reap();
    assert_eq!(rx.recv_timeout(Duration::from_secs(20)).unwrap(), -2);
    assert!(did(&m) == [End::Gone] && m.sv.open_files() == 0 && !detach::dev_busy(3));

    // Not through, or refused: registered again, opens go on, and the next reap ends it.
    let m = mnt();
    m.clean.store(false, SeqCst);
    detach::reap();
    m.clean.store(true, SeqCst);
    m.refuse.store(true, SeqCst);
    detach::reap();
    m.refuse.store(false, SeqCst);
    assert!(did(&m) == [End::Later, End::Refused] && detach::dev_busy(3));
    let f = open(&m.sv);
    assert!(f >= 0 && m.sv.close_direct(f as u64) == 0);
    detach::reap();
    assert!(did(&m) == [End::Gone] && detach::count() == 0);
}
