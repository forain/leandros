//! Host tests for who may open, link, stamp and remove a file through `serve::Serve`.
use fscore::proto::*;
use fscore::serve::{Host, Serve};
use fscore::testfs::RamFs;
use fscore::*;
use ipc::Message;
use std::sync::Arc;

/// The process number is the user: 0 is root.
struct Users;
impl Host for Users {
    fn cred(&self, pid: u32) -> xattr::Cred { if pid == 0 { xattr::Cred::ROOT } else { xattr::Cred::new(pid, pid) } }
    fn cstr<'a>(&self, p: u64) -> &'a [u8] { unsafe { core::ffi::CStr::from_ptr(p as *const _).to_bytes() } }
    fn put(&self, _: u64, _: &[u8]) -> bool { true }
    fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
    fn write_statfs(&self, _: u64, _: &StatFs) {}
    fn now_ns(&self) -> u64 { 0 }
    fn strict_links(&self) -> bool { false }
    fn redirect(&self, _: &[u8], _: &[u8]) {}
}

fn call(sv: &Serve, pid: u32, tag: u64, args: &[u64]) -> i64 {
    let mut m = Message::empty();
    m.tag = tag;
    for (i, a) in args.iter().enumerate() { m.data[i * 8..i * 8 + 8].copy_from_slice(&a.to_le_bytes()); }
    i64::from_le_bytes(sv.handle(&Users, &m, pid).data[..8].try_into().unwrap())
}
fn p(s: &str) -> std::ffi::CString { std::ffi::CString::new(s).unwrap() }

const O_RDWR: u64 = 2;
const O_TMPFILE: u64 = 0o20200000;

/// `/pub` (1777) and `/priv` (0700, of user 1).
fn mount() -> (Arc<RamFs>, Arc<Serve>) {
    let fs = RamFs::new();
    let root = fs.root();
    let cx = Cx::root();
    fs.create(root, b"pub", NewNode::Dir, 0o1777, &cx).unwrap();
    let d = fs.create(root, b"priv", NewNode::Dir, 0o700, &cx).unwrap();
    fs.setattr(d.ino, &SetAttr { mask: sa::UID | sa::GID, uid: 1, gid: 1, ..SetAttr::default() }, &cx).unwrap();
    (fs.clone(), Serve::new(fs, "/mnt"))
}
fn ino_of(fs: &RamFs, path: &[&[u8]]) -> Option<Ino> {
    let mut d = fs.root();
    for n in path { d = fs.lookup(d, n, &Cx::root()).ok()?.ino; }
    Some(d)
}

#[test]
fn unnamed_file_has_no_name() {
    let (fs, sv) = mount();
    for dir in ["/mnt/priv", "/mnt/pub"] {
        let d = p(dir);
        let fd = call(&sv, 1, VFS_OPEN, &[d.as_ptr() as u64, O_TMPFILE | O_RDWR, 0o666]);
        assert!(fd >= 0, "{fd}");
        assert!(sv.is_unnamed(fd as u64));
        let ino = sv.file_info(fd as u64).unwrap().0;
        for tail in ["", " (deleted)"] {
            let (name, to) = (p(&format!("{dir}/#tmpfile:{ino}{tail}")), p("/mnt/pub/taken"));
            for pid in [1, 2] {
                assert!(call(&sv, pid, VFS_OPEN, &[name.as_ptr() as u64, O_RDWR, 0]) < 0);
                assert!(sv.open_direct(&Users, name.as_bytes(), O_RDWR, pid).is_none_or(|v| v < 0));
                assert!(call(&sv, pid, VFS_LINK, &[name.as_ptr() as u64, to.as_ptr() as u64, 0]) < 0);
            }
            assert!(ino_of(&fs, &[b"pub", b"taken"]).is_none());
        }
        // Through the descriptor it opens again, and gets a name.
        assert!(sv.reopen_fid(&Users, fd as u64, O_RDWR, 1).unwrap() >= 0);
        let (any, to) = (p("/mnt/gone"), p("/mnt/pub/named"));
        assert_eq!(call(&sv, 1, VFS_LINK, &[any.as_ptr() as u64, to.as_ptr() as u64, fd as u64 + 1]), 0);
        assert_eq!(ino_of(&fs, &[b"pub", b"named"]), Some(Ino(ino)));
        assert!(!sv.is_unnamed(fd as u64));
        assert_eq!(call(&sv, 1, VFS_UNLINK, &[to.as_ptr() as u64]), 0);
    }
}

#[test]
fn file_called_like_an_unnamed_one_is_itself() {
    let (fs, sv) = mount();
    let d = p("/mnt/pub");
    let fd = call(&sv, 1, VFS_OPEN, &[d.as_ptr() as u64, O_TMPFILE | O_RDWR, 0o666]);
    let ino = sv.file_info(fd as u64).unwrap().0;
    let (name, to) = (p(&format!("/mnt/pub/#tmpfile:{ino}")), p("/mnt/pub/l"));
    let own = call(&sv, 2, VFS_OPEN, &[name.as_ptr() as u64, O_RDWR | 0o100, 0o600]);
    assert!(own >= 0);
    assert!(!sv.is_unnamed(own as u64));
    assert_eq!(call(&sv, 2, VFS_LINK, &[name.as_ptr() as u64, to.as_ptr() as u64, own as u64 + 1]), 0);
    assert_eq!(ino_of(&fs, &[b"pub", b"l"]), Some(Ino(sv.file_info(own as u64).unwrap().0)));
}

#[test]
fn one_time_now_needs_the_owner() {
    const NOW: u64 = (1 << 30) - 1;
    const OMIT: u64 = (1 << 30) - 2;
    let (fs, sv) = mount();
    let f = fs.create(fs.root(), b"f", NewNode::Reg, 0o666, &Cx::root()).unwrap().ino;
    let old = SetAttr { mask: sa::ATIME | sa::MTIME, atime_ns: 1_000_000_007, mtime_ns: 2_000_000_009, ..SetAttr::default() };
    fs.setattr(f, &old, &Cx::root()).unwrap();
    let name = p("/mnt/f");
    let set = |pid, an, mn| call(&sv, pid, VFS_UTIMENS, &[name.as_ptr() as u64, 0, an, 0, mn, UTIMENS_EXPLICIT]);
    let times = || { let a = fs.getattr(f).unwrap(); (a.atime_ns, a.mtime_ns) };
    let was = times();
    for (an, mn) in [(NOW, OMIT), (OMIT, NOW), (5, NOW), (OMIT, 5)] { assert_eq!(set(1, an, mn), -1, "{an} {mn}"); }
    assert_eq!(times(), was);
    assert_eq!(set(1, OMIT, OMIT), 0);
    assert_eq!(times(), was);
    assert_eq!(set(1, NOW, NOW), 0);
    assert_eq!(set(0, NOW, OMIT), 0);
}

#[test]
fn noatime_is_for_the_owner() {
    const O_NOATIME: u64 = 0o1000000;
    let (fs, sv) = mount();
    let f = fs.create(fs.root(), b"f", NewNode::Reg, 0o666, &Cx::root()).unwrap().ino;
    fs.setattr(f, &SetAttr { mask: sa::UID, uid: 1, ..SetAttr::default() }, &Cx::root()).unwrap();
    let name = p("/mnt/f");
    let open = |pid, flags| call(&sv, pid, VFS_OPEN, &[name.as_ptr() as u64, flags, 0]);
    assert!(open(0, O_NOATIME) >= 0);
    assert!(open(1, O_NOATIME) >= 0);
    let fd = open(2, 0);
    assert!(fd >= 0);
    assert_eq!(open(2, O_NOATIME), -1);
    assert_eq!(sv.reopen_fid(&Users, fd as u64, O_NOATIME, 2), Some(-1));
    assert!(open(2, O_NOATIME | 0o10000000) >= 0, "a path handle reads nothing");
}

/// In a sticky directory nobody else removes or moves away a file, however the names change at the same time.
#[test]
fn sticky_directory_keeps_a_new_file() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let (_fs, sv) = mount();
    let done = AtomicBool::new(false);
    let (x, y) = (p("/mnt/pub/x"), p("/mnt/pub/y"));
    let make = |pid, n: &std::ffi::CString| call(&sv, pid, VFS_OPEN, &[n.as_ptr() as u64, O_RDWR | 0o300, 0o600]);
    std::thread::scope(|s| {
        // User 1 makes the file, and removes or moves whatever is there.
        s.spawn(|| {
            let mut i = 0u32;
            while !done.load(SeqCst) {
                let fd = make(1, &x);
                if fd >= 0 { call(&sv, 1, VFS_CLOSE, &[fd as u64]); }
                i += 1;
                if i % 2 == 0 { call(&sv, 1, VFS_UNLINK, &[x.as_ptr() as u64]); }
                else { call(&sv, 1, VFS_RENAME, &[x.as_ptr() as u64, y.as_ptr() as u64, 0]); call(&sv, 1, VFS_UNLINK, &[y.as_ptr() as u64]); }
            }
        });
        let (mut made, mut lost) = (0u32, 0u32);
        let end = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < end {
            let fd = make(2, &x);
            if fd < 0 { continue; }
            made += 1;
            for _ in 0..50 { std::hint::spin_loop(); }
            if call(&sv, 2, VFS_UNLINK, &[x.as_ptr() as u64]) != 0 { lost += 1; }
            call(&sv, 2, VFS_CLOSE, &[fd as u64]);
        }
        done.store(true, SeqCst);
        assert!(made > 100, "the second user hardly got a turn: {made}");
        assert_eq!(lost, 0, "of {made} files");
    });
}

/// O_TMPFILE with O_EXCL: no descriptor of the file gives it a name, but it opens again.
#[test]
fn exclusive_unnamed_file_is_never_named() {
    let (fs, sv) = mount();
    let (d, to) = (p("/mnt/pub"), p("/mnt/pub/named"));
    let fd = call(&sv, 1, VFS_OPEN, &[d.as_ptr() as u64, O_TMPFILE | O_RDWR | 0o200, 0o600]);
    assert!(fd >= 0 && sv.is_unnamed(fd as u64));
    let again = sv.reopen_fid(&Users, fd as u64, O_RDWR, 1).unwrap();
    assert!(again >= 0);
    for f in [fd, again] {
        assert_eq!(call(&sv, 1, VFS_LINK, &[to.as_ptr() as u64, to.as_ptr() as u64, f as u64 + 1]), -2);
    }
    assert!(ino_of(&fs, &[b"pub", b"named"]).is_none());
}

/// A mount with a server that may never answer: a removal in a sticky directory waits for the one before it, and goes on when that
/// one's thread was killed.
#[test]
fn sticky_directory_of_a_server_that_hangs() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    use std::time::Duration;
    /// `unlink` of "hang" never returns.
    struct Far(Arc<RamFs>);
    impl SuperOps for Far {
        fn info(&self) -> FsInfo { let mut i = self.0.info(); i.features = FsFeatures(i.features.0 | FsFeatures::REMOTE); i }
        fn root(&self) -> Ino { self.0.root() }
        fn statfs(&self) -> R<StatFs> { self.0.statfs() }
        fn sync_fs(&self, w: bool) -> R<()> { self.0.sync_fs(w) }
        fn iget(&self, i: Ino, g: Gen) -> R<Attr> { self.0.iget(i, g) }
        fn trait_mutations(&self) -> bool { true }
    }
    impl InodeOps for Far {
        fn lookup(&self, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { self.0.lookup(d, n, cx) }
        fn getattr(&self, i: Ino) -> R<Attr> { self.0.getattr(i) }
        fn setattr(&self, i: Ino, s: &SetAttr, cx: &Cx) -> R<Attr> { self.0.setattr(i, s, cx) }
        fn readdir(&self, d: Ino, c: u64, p: bool, s: &mut dyn DirSink) -> R<()> { self.0.readdir(d, c, p, s) }
        fn readlink(&self, i: Ino, o: &mut Vec<u8>) -> R<()> { self.0.readlink(i, o) }
        fn create(&self, d: Ino, n: &[u8], k: NewNode<'_>, m: u32, cx: &Cx) -> R<Entry> { self.0.create(d, n, k, m, cx) }
        fn link(&self, i: Ino, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { self.0.link(i, d, n, cx) }
        fn unlink(&self, d: Ino, n: &[u8], r: bool, cx: &Cx) -> R<()> {
            if n == b"hang" { ASKED.store(true, SeqCst); loop { std::thread::park(); } }
            self.0.unlink(d, n, r, cx)
        }
        fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> { self.0.rename(od, on, nd, nn, f, cx) }
    }
    impl FileOps for Far { fn fsync(&self, i: Ino, f: Fh, d: bool) -> R<()> { self.0.fsync(i, f, d) } }
    impl AddressSpaceOps for Far {}
    static ASKED: AtomicBool = AtomicBool::new(false);
    static KILLED: AtomicBool = AtomicBool::new(false);
    /// Thread `.0`; thread 1 is there until it is killed.
    struct Thread(u32);
    impl Host for Thread {
        fn cred(&self, _: u32) -> xattr::Cred { xattr::Cred::ROOT }
        fn cstr<'a>(&self, p: u64) -> &'a [u8] { unsafe { core::ffi::CStr::from_ptr(p as *const _).to_bytes() } }
        fn put(&self, _: u64, _: &[u8]) -> bool { true }
        fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
        fn write_statfs(&self, _: u64, _: &StatFs) {}
        fn now_ns(&self) -> u64 { 0 }
        fn strict_links(&self) -> bool { false }
        fn redirect(&self, _: &[u8], _: &[u8]) {}
        fn cur_tid(&self) -> u32 { self.0 }
        fn task_alive(&self, t: u32) -> bool { t != 1 || !KILLED.load(SeqCst) }
    }
    fn remove(sv: &Serve, tid: u32, name: &str) -> i64 {
        let n = p(name);
        let mut m = Message::empty();
        m.tag = VFS_UNLINK;
        m.data[..8].copy_from_slice(&(n.as_ptr() as u64).to_le_bytes());
        i64::from_le_bytes(sv.handle(&Thread(tid), &m, 0).data[..8].try_into().unwrap())
    }
    let (fs, _) = mount();
    let dir = ino_of(&fs, &[b"pub"]).unwrap();
    for n in [&b"hang"[..], b"a", b"b"] { fs.create(dir, n, NewNode::Reg, 0o644, &Cx::root()).unwrap(); }
    fs.create(fs.root(), b"c", NewNode::Reg, 0o644, &Cx::root()).unwrap();
    let sv = Serve::new(Arc::new(Far(fs)), "/mnt");
    let s1 = sv.clone();
    std::thread::spawn(move || remove(&s1, 1, "/mnt/pub/hang"));
    while !ASKED.load(SeqCst) { std::thread::yield_now(); }
    assert_eq!(remove(&sv, 2, "/mnt/c"), 0, "another directory is free");
    let s2 = sv.clone();
    let second = std::thread::spawn(move || remove(&s2, 2, "/mnt/pub/a"));
    std::thread::sleep(Duration::from_millis(100));
    assert!(!second.is_finished(), "the second removal waits for the first");
    KILLED.store(true, SeqCst);
    assert_eq!(second.join().unwrap(), 0);
    assert_eq!(remove(&sv, 3, "/mnt/pub/b"), 0);
}

/// fchmod and fchown of an open FIFO follow the rules of its inode, and are refused on a read-only mount.
#[test]
fn an_open_fifo_is_changed_by_its_inode() {
    let (fs, sv) = mount();
    let e = fs.create(fs.root(), b"f", NewNode::Fifo, 0o4755, &Cx::root()).unwrap();
    let id = (e.attr.gen as u64 & 0xff_ffff) << 32 | e.ino.0;
    let now = || { let a = fs.getattr(e.ino).unwrap(); (a.uid, a.gid, a.mode & 0o7777) };
    let keep = u32::MAX;
    sv.set_ro(true);
    for to in [Ok(0o600), Err((1, 1))] { assert_eq!(sv.fifo_change(&Users, id, 0, to), Some(EROFS.neg())); }
    sv.set_ro(false);
    for to in [Ok(0o600), Err((1, 1))] { assert_eq!(sv.fifo_change(&Users, id, 1, to), Some(EPERM.neg())); }
    assert_eq!(now(), (0, 0, 0o4755));
    assert_eq!(sv.fifo_change(&Users, id, 0, Err((1, 1))), Some(0));
    assert_eq!(now(), (1, 1, 0o755));
    assert_eq!(sv.fifo_change(&Users, id, 1, Ok(0o640)), Some(0));
    assert_eq!(sv.fifo_change(&Users, id, 1, Err((keep, 7))), Some(EPERM.neg()));
    assert_eq!(now(), (1, 1, 0o640));
    fs.unlink(fs.root(), b"f", false, &Cx::root()).unwrap();
    sv.drop_inode(e.ino.0);
    assert_eq!(sv.fifo_change(&Users, id, 1, Ok(0o600)), None);
}
