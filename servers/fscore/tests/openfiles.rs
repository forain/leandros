//! O_CREAT through symbolic links, and the names under which open files are reported after an unlink or a rename.
use fscore::proto::*;
use fscore::serve::{Host, Serve};
use fscore::testfs::RamFs;
use fscore::*;
use ipc::Message;
use std::sync::{Arc, Mutex};

const CREAT: u64 = 0o100;
const EXCL: u64 = 0o200;
const NOFOLLOW: u64 = 0o400000;
const EXCHANGE: u64 = 2;

#[derive(Default)]
struct H { out: Mutex<Vec<u8>>, to: Mutex<Option<Vec<u8>>> }
impl Host for H {
    fn cred(&self, _: u32) -> xattr::Cred { xattr::Cred::ROOT }
    fn cstr<'a>(&self, p: u64) -> &'a [u8] { unsafe { &*(p as *const Vec<u8>) } }
    fn put(&self, _: u64, b: &[u8]) -> bool { *self.out.lock().unwrap() = b.to_vec(); true }
    fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
    fn write_statfs(&self, _: u64, _: &StatFs) {}
    fn now_ns(&self) -> u64 { 0 }
    fn strict_links(&self) -> bool { false }
    fn redirect(&self, _: &[u8], to: &[u8]) { *self.to.lock().unwrap() = Some(to.to_vec()); }
}
struct T { sv: Arc<Serve>, h: H }
impl T {
    fn new() -> T { T { sv: Serve::new(RamFs::new(), "/"), h: H::default() } }
    fn op(&self, tag: u64, paths: &[&str], extra: &[u64]) -> i64 {
        let p: Vec<Vec<u8>> = paths.iter().map(|p| p.as_bytes().to_vec()).collect();
        let a = p.iter().map(|v| v as *const _ as u64).chain(extra.iter().copied());
        let mut m = Message::empty();
        m.tag = tag;
        for (i, x) in a.enumerate() { m.data[i * 8..i * 8 + 8].copy_from_slice(&x.to_le_bytes()); }
        i64::from_le_bytes(self.sv.handle(&self.h, &m, 1).data[0..8].try_into().unwrap())
    }
    fn open(&self, p: &str, fl: u64) -> i64 { self.op(VFS_OPEN, &[p], &[1 | fl, 0o644]) }
    fn there(&self, p: &str) -> bool { self.op(VFS_LSTAT, &[p], &[0]) == 0 }
    fn name(&self, fid: i64) -> String {
        assert!(self.op(VFS_FD_PATH, &[], &[fid as u64, 1, 4096]) >= 0);
        let b = self.h.out.lock().unwrap().clone();
        String::from_utf8(b.split(|c| *c == 0).next().unwrap().to_vec()).unwrap()
    }
}

/// One write takes all that it is given, also above the 16 MiB that the file system gets at once: by the message and without it.
#[test]
fn a_long_write_is_whole() {
    const APPEND: u64 = 0o2000;
    let t = T::new();
    let data: Vec<u8> = (0..(33usize << 20) + 7).map(|i| (i / 4093) as u8).collect();
    let (p, n) = (data.as_ptr() as u64, data.len());
    let same = |f: i64, at: usize| {
        let mut b = vec![0u8; n + 1];
        assert_eq!(t.sv.read_at(t.sv.node_of_file(f as u64).unwrap(), at as u64, b.as_mut_ptr(), n + 1), n as isize);
        assert!(b[..n] == data[..]);
    };
    let f = t.open("/w", CREAT);
    assert_eq!(t.op(VFS_WRITE, &[], &[f as u64, p, n as u64, 0]), n as i64);
    assert_eq!(t.op(VFS_LSEEK, &[], &[f as u64, 0, 1]), n as i64, "the position is after it");
    same(f, 0);
    let f = t.open("/p", CREAT);
    assert_eq!(t.op(VFS_PWRITE, &[], &[f as u64, p, n as u64, 100, 0]), n as i64);
    assert_eq!(t.op(VFS_LSEEK, &[], &[f as u64, 0, 1]), 0);
    same(f, 100);
    let f = t.open("/a", CREAT | APPEND);
    assert_eq!(t.op(VFS_WRITE, &[], &[f as u64, b"abc".as_ptr() as u64, 3, 1]), 3);
    assert_eq!(t.op(VFS_WRITE, &[], &[f as u64, p, n as u64, 1]), n as i64);
    assert_eq!(t.op(VFS_LSEEK, &[], &[f as u64, 0, 1]), n as i64 + 3);
    same(f, 3);
    t.sv.set_fastw(true);
    let f = t.open("/f", CREAT);
    assert_eq!(t.sv.pwrite_fid(1, &xattr::Cred::ROOT, f as u64, data.as_ptr(), n, 5, false, 0), Some(n as isize));
    same(f, 5);
}

/// Twice each: from the filesystem and from the caches.
#[test]
fn create_through_dangling_links() {
    for warm in [false, true] {
        let t = T::new();
        assert_eq!(t.op(VFS_MKDIR, &["/d"], &[0o755]), 0);
        for (target, l) in [("new", "/d/rel"), ("/e/abs", "/d/abs"), ("two", "/d/one"), ("three", "/d/two"), ("no/such", "/d/deep"), ("loop", "/d/loop")] {
            assert_eq!(t.op(VFS_SYMLINK, &[target, l], &[]), 0);
        }
        if warm { for l in ["rel", "abs", "one", "two", "deep", "new", "three"] { for _ in 0..3 { t.op(VFS_STAT, &[&format!("/d/{l}")], &[0]); t.there(&format!("/d/{l}")); } } }
        assert_eq!(t.open("/d/rel", CREAT | EXCL), -17);
        assert_eq!(t.open("/d/rel", CREAT | NOFOLLOW), -40);
        assert!(!t.there("/d/new"));
        assert!(t.open("/d/rel", CREAT) >= 0);
        assert!(t.there("/d/new"));
        assert!(t.open("/d/one", CREAT) >= 0, "a link to a link");
        assert!(t.there("/d/three"));
        assert_eq!(t.open("/d/deep", CREAT), -2);
        assert_eq!(t.open("/d/loop", CREAT), -40);
        assert_eq!(t.open("/d/plain/", CREAT), -21);
        assert_eq!(t.open("/none/x", CREAT), -2);
        *t.h.to.lock().unwrap() = None;
        assert!(t.open("/d/abs", CREAT) < 0);
        assert_eq!(t.h.to.lock().unwrap().as_deref(), Some(&b"/e/abs"[..]), "an absolute target goes back to the vfs");
        assert!(t.open("/d/plain", CREAT) >= 0);
        assert_eq!(t.open("/d/plain", CREAT | EXCL), -17);
    }
}

/// A create after an unlink, a link put in the place of a missing name, and the other way round.
#[test]
fn a_name_that_changes_between_creates() {
    let t = T::new();
    for i in 0..4 {
        assert!(t.open("/x", CREAT) >= 0);
        assert_eq!(t.op(VFS_UNLINK, &["/x"], &[]), 0);
        assert_eq!(t.op(VFS_SYMLINK, &[&format!("y{i}"), "/x"], &[]), 0);
        assert!(t.open("/x", CREAT) >= 0);
        assert!(t.there(&format!("/y{i}")));
        assert_eq!(t.op(VFS_UNLINK, &["/x"], &[]), 0);
        assert!(!t.there("/x"));
    }
}

#[test]
fn open_files_follow_their_name() {
    let t = T::new();
    for d in ["/d", "/d/sub"] { assert_eq!(t.op(VFS_MKDIR, &[d], &[0o755]), 0); }
    let (a, a2, b, s) = (t.open("/d/a", CREAT), t.open("/d/a", 0), t.open("/d/b", CREAT), t.open("/d/sub/s", CREAT));
    assert!(a >= 0 && a2 >= 0 && b >= 0 && s >= 0);
    assert_eq!(t.name(a), "/d/a");
    assert_eq!(t.op(VFS_RENAME, &["/d/a", "/d/long-name-of-a"], &[0]), 0);
    assert_eq!((t.name(a), t.name(a2)), ("/d/long-name-of-a".into(), "/d/long-name-of-a".into()));
    assert_eq!(t.op(VFS_RENAME, &["/d/long-name-of-a", "/d/b"], &[EXCHANGE]), 0);
    assert_eq!((t.name(a), t.name(b)), ("/d/b".into(), "/d/long-name-of-a".into()));
    assert_eq!(t.op(VFS_RENAME, &["/d/sub", "/e"], &[0]), 0);
    assert_eq!(t.name(s), "/e/s", "below a directory that moved");
    // Over another open file: that one is deleted.
    assert_eq!(t.op(VFS_RENAME, &["/e/s", "/d/b"], &[0]), 0);
    assert_eq!((t.name(a), t.name(s)), ("/d/b (deleted)".into(), "/d/b".into()));
    assert_eq!(t.op(VFS_CLOSE, &[], &[s as u64]), 0);
    // The name is free of open files now; a new one gets it, and loses it.
    let n = t.open("/d/b", 0);
    assert_eq!(t.op(VFS_UNLINK, &["/d/b"], &[]), 0);
    assert_eq!((t.name(n), t.name(a)), ("/d/b (deleted)".into(), "/d/b (deleted)".into()));
    assert_eq!(t.op(VFS_UNLINK, &["/d/long-name-of-a"], &[]), 0);
    assert_eq!(t.name(b), "/d/long-name-of-a (deleted)");
}

/// An unmount that found no open file lets none in: an open waits, and goes on or finds nothing, as the unmount ends.
#[test]
fn no_open_during_an_unmount() {
    let t = T::new();
    let f = t.open("/f", CREAT);
    assert!(f >= 0 && !t.sv.end_opens());
    let g = t.open("/f", 0);
    assert!(g >= 0, "a refused unmount changes nothing");
    for f in [f, g] { assert_eq!(t.sv.close_direct(f as u64), 0); }
    for gone in [false, true] {
        assert!(t.sv.end_opens());
        let waits = std::sync::atomic::AtomicBool::new(true);
        std::thread::scope(|s| {
            let o = s.spawn(|| { let f = t.sv.open_direct(&t.h, b"/f", 0, 1); waits.store(false, std::sync::atomic::Ordering::SeqCst); f });
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(waits.load(std::sync::atomic::Ordering::SeqCst) && t.sv.open_files() == 0);
            if gone { t.sv.shutdown(); } else { t.sv.opens_again(); }
            let r = o.join().unwrap().unwrap();
            if gone { assert_eq!(r, -2); } else { assert_eq!(t.sv.close_direct(r as u64), 0); }
        });
    }
    // A mount that goes with a file open.
    let t = T::new();
    assert!(t.open("/f", CREAT) >= 0 && !t.sv.end_opens());
    t.sv.no_more_opens();
    t.sv.shutdown();
    assert_eq!((t.open("/f", 0), t.sv.open_files()), (-2, 0));
    // Opens and unmounts at once: never a file open once the unmount has begun.
    let t = T::new();
    let f = t.open("/f", CREAT);
    t.sv.close_direct(f as u64);
    std::thread::scope(|s| {
        for _ in 0..3 { s.spawn(|| for _ in 0..5000 { let f = t.sv.open_direct(&t.h, b"/f", 0, 1).unwrap(); assert!(f >= 0); t.sv.close_direct(f as u64); }); }
        s.spawn(|| for _ in 0..5000 { if t.sv.end_opens() { assert_eq!(t.sv.open_files(), 0); t.sv.opens_again(); } });
    });
}

/// One look for users is enough for an unmount: who opens the file again during the flush waits, and does not keep the mount.
#[test]
fn an_open_during_the_flush_does_not_keep_the_mount() {
    use fscore::serve::EndErr;
    use std::{cell::Cell, sync::atomic::{AtomicBool, Ordering::SeqCst}, time::Duration};
    let t = T::new();
    let f = t.open("/f", CREAT);
    assert_eq!(t.sv.end_when_flushed(|| false, || panic!("in use"), || false), Err(EndErr::Used));
    assert_eq!(t.sv.close_direct(f as u64), 0);
    let end = |ok: bool, clean_after: u32| {
        let (inside, n) = (AtomicBool::new(false), Cell::new(0));
        let (r, o) = std::thread::scope(|s| {
            let mut o = None;
            let r = t.sv.end_when_flushed(|| false, || {
                n.set(n.get() + 1);
                if o.is_none() { o = Some(s.spawn(|| { let f = t.sv.open_direct(&t.h, b"/f", 0, 1).unwrap(); inside.store(true, SeqCst); f })); }
                std::thread::sleep(Duration::from_millis(50));
                assert!(!inside.load(SeqCst) && t.sv.open_files() == 0, "nobody comes in during the flush");
                ok
            }, || n.get() < clean_after);
            if r.is_ok() { t.sv.shutdown(); }
            (r, o.unwrap().join().unwrap())
        });
        if o >= 0 { assert_eq!(t.sv.close_direct(o as u64), 0); }
        (r, o >= 0, n.get())
    };
    // It cannot be written, or there is always more of it: the mount goes on, and so does the open.
    assert_eq!(end(false, 1), (Err(EndErr::Flush), true, 1));
    assert_eq!(end(true, 99), (Err(EndErr::Used), true, 4));
    // A mapping of a closed file.
    assert_eq!(t.sv.end_when_flushed(|| true, || panic!("in use"), || false), Err(EndErr::Used));
    assert_eq!(end(true, 2), (Ok(()), false, 2));
}

#[test]
fn truncate_by_path() {
    let t = T::new();
    assert_eq!(t.op(VFS_MKDIR, &["/d"], &[0o755]), 0);
    let f = t.open("/d/f", CREAT);
    assert!(f >= 0 && t.op(VFS_SYMLINK, &["d/f", "/l"], &[]) == 0);
    let size = || { let (ino, _) = t.sv.file(f as u64).unwrap(); t.sv.fs.getattr(Ino(ino)).unwrap().size };
    let n = t.sv.open_files();
    assert_eq!((t.op(VFS_TRUNCATE, &["/l"], &[700, u64::MAX]), size()), (0, 700));
    // The limit counts for a file that grows.
    assert_eq!((t.op(VFS_TRUNCATE, &["/d/f"], &[701, 100]), size()), (-27, 700));
    assert_eq!((t.op(VFS_TRUNCATE, &["/d/f"], &[600, 100]), size()), (0, 600));
    assert_eq!((t.op(VFS_TRUNCATE, &["/d"], &[0, u64::MAX]), t.op(VFS_TRUNCATE, &["/no"], &[0, u64::MAX])), (-21, -2));
    assert_eq!(t.sv.open_files(), n);
}

/// A port whose mount is gone: an open is told to look its path up again, the rest fails.
#[test]
fn a_port_without_a_mount() {
    let ask = |tag| { let mut m = Message::empty(); m.tag = tag; i64::from_le_bytes(fscore::serve::ended_reply(&m).data[..8].try_into().unwrap()) };
    assert_eq!((ask(VFS_OPEN), ask(VFS_CLOSE)), (fscore::serve::VFS_ESHUT as i64, -5));
}

/// The file system ends while an open is inside it, and answers EIO: the open is told to look its path up again.
#[test]
fn a_mount_that_ends_inside_an_open() {
    const APPEND: u64 = 0o2000;
    for (name, flags, direct) in [("/f", CREAT | APPEND, false), ("/new", CREAT | APPEND, false), ("/f", 0, false), ("/f", 0, true), ("/none", 0, true)] {
        let fs = RamFs::new();
        let t = T { sv: Serve::new(fs.clone(), "/"), h: H::default() };
        let f = t.open("/f", CREAT);
        assert_eq!(t.op(VFS_CLOSE, &[], &[f as u64]), 0);
        t.sv.shrink_names();
        let (sv, once, disk) = (t.sv.clone(), std::sync::atomic::AtomicBool::new(false), fs.clone());
        *fs.probe.on_lookup.lock() = Some(Arc::new(move |_: &[u8]| {
            if once.swap(true, std::sync::atomic::Ordering::SeqCst) { return; }
            assert!(sv.shut_unless(|| false));
            sv.shutdown();
            disk.probe.ended.store(true, std::sync::atomic::Ordering::SeqCst);
        }));
        let r = if direct { t.sv.open_direct(&t.h, name.as_bytes(), flags, 1).unwrap() } else { t.open(name, flags) };
        *fs.probe.on_lookup.lock() = None; // (it holds the mount)
        assert!(fs.probe.ended.load(std::sync::atomic::Ordering::SeqCst), "the open asked the file system");
        assert_eq!((r, t.sv.open_files()), (fscore::serve::VFS_ESHUT as i64, 0), "{name} {flags:o} {direct}");
    }
}

/// An error of a mount that goes on is the caller's, also while an unmount looks for users.
#[test]
fn an_error_of_a_live_mount_stays() {
    let t = T::new();
    assert_eq!(t.open("/none", 0), -2);
    let mut r = 0;
    assert!(t.sv.shut_unless(|| { r = t.open("/none", 0); false }));
    assert_eq!((r, t.sv.open_direct(&t.h, b"/none", 0, 1)), (-2, Some(-2)));
}

/// An open while the mount is being ended: either the unmount sees the file, or the open is told to look the path up again.
#[test]
fn an_open_during_the_end_of_the_mount() {
    let t = T::new();
    let f = t.open("/f", CREAT);
    assert!(f >= 0);
    assert!(!t.sv.shut_unless(|| false), "a file is open");
    let g = t.open("/f", 0);
    assert!(g >= 0, "the mount goes on");
    for x in [f, g] { assert_eq!(t.op(VFS_CLOSE, &[], &[x as u64]), 0); }
    assert!(!t.sv.shut_unless(|| true), "another user");
    let mut during = 0;
    assert!(t.sv.shut_unless(|| { during = t.open("/f", 0); false }));
    let again = fscore::serve::VFS_ESHUT as i64;
    assert_eq!((during, t.open("/f", 0), t.open("/new", CREAT)), (again, again, again));
    assert_eq!(t.sv.open_files(), 0);
    // Against threads: a mount that is shut has no file, whoever was first.
    for _ in 0..200 {
        let t = T::new();
        let f = t.open("/f", CREAT);
        assert_eq!(t.op(VFS_CLOSE, &[], &[f as u64]), 0);
        std::thread::scope(|s| {
            let o = s.spawn(|| { let h = T { sv: t.sv.clone(), h: H::default() }; h.open("/f", 0) });
            let shut = t.sv.shut_unless(|| false);
            let fid = o.join().unwrap();
            if shut { assert_eq!((fid, t.sv.open_files()), (again, 0)); } else { assert_eq!((fid >= 0, t.sv.open_files()), (true, 1)); }
        });
    }
}

/// A copy of a hold, for a second description of the same FIFO, counts for itself.
#[test]
fn a_copied_hold_counts_for_itself() {
    let t = T::new();
    let a = t.sv.hold_open().unwrap();
    assert!(!t.sv.shut_unless(|| false));
    let b = a.clone();
    assert_eq!(t.sv.open_files(), 2);
    drop(a);
    assert_eq!(t.sv.open_files(), 1);
    drop(b);
    assert_eq!(t.sv.open_files(), 0);
}

/// The last open that ends its wait tells whoever finishes a detached mount, with the port, as the close of a file does; also when the
/// port leads nowhere any more.
#[test]
fn the_end_of_the_last_wait_is_told() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    const PORT: u32 = 77_001;
    static TOLD: AtomicUsize = AtomicUsize::new(0);
    fscore::serve::set_release_hook(|p| if p == PORT { TOLD.fetch_add(1, SeqCst); });
    let t = T::new();
    fscore::serve::register(PORT, t.sv.clone());
    let (a, b) = (t.sv.hold_open().unwrap(), t.sv.hold_open_now().unwrap());
    drop(a);
    assert_eq!(TOLD.load(SeqCst), 0, "one still waits");
    fscore::serve::unregister(PORT);
    drop(b);
    assert_eq!((TOLD.load(SeqCst), t.sv.open_files()), (1, 0));
}

/// An open that waits for an answer has no file yet, and still the mount is in use; it is told when the mount ends or has ended.
#[test]
fn an_open_that_waits_holds_the_mount() {
    let t = T::new();
    let f = t.open("/f", CREAT);
    assert_eq!(t.op(VFS_CLOSE, &[], &[f as u64]), 0);
    let p = t.sv.hold_open().unwrap();
    assert!(p.is_some());
    assert_eq!(t.sv.open_files(), 1);
    assert!(!t.sv.shut_unless(|| false));
    let f = t.open("/f", 0);
    assert!(f >= 0, "the mount goes on");
    drop(p);
    assert_eq!(t.sv.open_files(), 1, "the file");
    assert_eq!(t.op(VFS_CLOSE, &[], &[f as u64]), 0);
    let mut during = None;
    assert!(t.sv.shut_unless(|| { during = Some(t.sv.hold_open().map(|_| ())); false }));
    let again = Err(fscore::serve::VFS_ESHUT as i32);
    assert_eq!((during, t.sv.hold_open().map(|_| ())), (Some(again), again));
    assert_eq!(t.sv.open_files(), 0);
    // Against threads: whoever was first, no mount is shut with somebody in it, and one of the two always gets through.
    for _ in 0..200 {
        let t = T::new();
        std::thread::scope(|s| {
            let o = s.spawn(|| t.sv.hold_open());
            let shut = t.sv.shut_unless(|| false);
            let p = o.join().unwrap();
            assert_ne!(shut, p.is_ok());
            assert_eq!(t.sv.open_files(), p.is_ok() as usize);
        });
        assert_eq!(t.sv.open_files(), 0);
    }
}

/// A pin made while a file is open, which is closed then: an unmount in between finds one of them, whatever it had begun. Ended by
/// force, there is no pin.
#[test]
fn a_pin_beside_an_open_file_during_an_unmount() {
    let t = T::new();
    let mut f = t.open("/f", CREAT);
    for _ in 0..2000 {
        let go = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            let end = s.spawn(|| { go.wait(); t.sv.shut_unless(|| false) });
            go.wait();
            let pin = t.sv.hold_used();
            assert!(pin.is_some());
            assert_eq!(t.op(VFS_CLOSE, &[], &[f as u64]), 0);
            assert!(!end.join().unwrap(), "the mount ended with a pin");
        });
        f = t.open("/f", 0);
        assert!(f >= 0);
    }
    assert_eq!(t.op(VFS_CLOSE, &[], &[f as u64]), 0);
    assert!(t.sv.shut_unless(|| false));
    t.sv.shutdown();
    assert!(t.sv.hold_used().is_none());
}
