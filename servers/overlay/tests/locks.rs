//! The write side with a lower layer that takes its time: who waits for whom, and what a killed thread leaves behind.
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{scope, sleep, spawn};
use std::time::Duration;

use fscore::stack::Layer;
use fscore::testfs::RamFs;
use fscore::*;
use overlay_server::{OvlFs, Waits};

thread_local! { static KILLED: Cell<Option<Arc<AtomicBool>>> = const { Cell::new(None) }; }
thread_local! { static AT_RELEASE: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) }; }
/// Run `f` as soon as the calling thread releases a lock: what another thread that waited for it would do.
fn at_release(f: impl FnOnce() + 'static) { AT_RELEASE.with(|a| a.set(Some(Box::new(f)))); }
/// The calling thread is "killed" as soon as `f` is set.
fn killed_by(f: &Arc<AtomicBool>) { KILLED.with(|k| k.set(Some(f.clone()))); }

#[derive(Default)]
struct Kernel { m: Mutex<()>, cv: Condvar, critical: AtomicI32 }
impl Waits for Kernel {
    fn critical(&self, on: bool) {
        self.critical.fetch_add(if on { 1 } else { -1 }, SeqCst);
        if !on { if let Some(f) = AT_RELEASE.with(|a| a.take()) { f(); } }
    }
    fn wait(&self, cond: &mut dyn FnMut() -> bool) -> bool {
        let mut g = self.m.lock().unwrap();
        loop {
            if cond() { return true; }
            if self.killed() { return false; }
            // The time limit is there for the flag of a killed thread.
            g = self.cv.wait_timeout(g, Duration::from_millis(20)).unwrap().0;
        }
    }
    fn killed(&self) -> bool {
        KILLED.with(|k| { let f = k.take(); let r = f.as_ref().is_some_and(|f| f.load(SeqCst)); k.set(f); r })
    }
    fn wake(&self) { let _g = self.m.lock().unwrap(); self.cv.notify_all(); }
}

fn cx() -> Cx { Cx::root() }
fn mk(fs: &Arc<RamFs>, dir: Ino, name: &str, n: NewNode<'_>) -> Ino { fs.create(dir, name.as_bytes(), n, 0o755, &cx()).unwrap().ino }
fn lk(o: &OvlFs, d: Ino, n: &str) -> R<Entry> { o.lookup(d, n.as_bytes(), &cx()) }
const MTIME: SetAttr = SetAttr { mask: sa::MTIME, mode: 0, uid: 0, gid: 0, size: 0, atime_ns: 0, mtime_ns: 5, ctime_ns: 0 };

/// Lower files `slow` (its data comes when `open` is set), `f` .. `k` and directories `d`, `e` with a file `x` each.
struct Setup { up: Arc<RamFs>, lo: Arc<RamFs>, w: Ino, o: Arc<OvlFs>, k: Arc<Kernel>, open: Arc<AtomicBool>, reads: Arc<AtomicU32>, work: Ino }
fn setup() -> Setup {
    let (up, lo) = (RamFs::new(), RamFs::new());
    let w = mk(&up, up.root(), "w", NewNode::Dir);
    let slow = mk(&lo, lo.root(), "slow", NewNode::Reg);
    lo.setattr(slow, &SetAttr { mask: sa::SIZE, size: 4096, ..SetAttr::default() }, &cx()).unwrap();
    for n in ["f", "g", "h", "k"] { mk(&lo, lo.root(), n, NewNode::Reg); }
    for n in ["d", "e"] { let d = mk(&lo, lo.root(), n, NewNode::Dir); mk(&lo, d, "x", NewNode::Reg); }
    let (open, reads) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicU32::new(0)));
    let mut l = Layer::new(lo.clone(), lo.root());
    let (op, rd) = (open.clone(), reads.clone());
    l.read = Some(Arc::new(move |_, off, dst, len| {
        if off == 0 { rd.fetch_add(1, SeqCst); }
        while !op.load(SeqCst) { sleep(Duration::from_millis(1)); }
        let n = len.min(4096usize.saturating_sub(off as usize));
        // SAFETY: the overlay reads into its own buffer of `len` bytes.
        unsafe { std::ptr::write_bytes(dst, 0, n) };
        Ok(n)
    }));
    let mut u = Layer::new(up.clone(), up.root());
    // SAFETY: as above; the test file system keeps no data, the upper layer reads as `u`s.
    u.read = Some(Arc::new(|_, _, dst, len| { unsafe { std::ptr::write_bytes(dst, b'u', len) }; Ok(len) }));
    let o = OvlFs::new_rw(vec![u, l], false, cx(), Layer::new(up.clone(), w)).unwrap_or_else(|e| panic!("new_rw {:?}", e));
    let k = Arc::new(Kernel::default());
    o.set_waits(k.clone());
    let work = up.lookup(w, b"work", &cx()).unwrap().ino;
    Setup { up, lo, w, o, k, open, reads, work }
}
impl Setup {
    /// The same layers mounted once more, as after a restart.
    fn again(&self) -> Arc<OvlFs> {
        OvlFs::new_rw(vec![Layer::new(self.up.clone(), self.up.root()), Layer::new(self.lo.clone(), self.lo.root())], false, cx(), Layer::new(self.up.clone(), self.w))
            .unwrap_or_else(|e| panic!("new_rw {:?}", e))
    }
    fn scrap(&self) -> usize {
        struct N(usize);
        impl DirSink for N { fn push(&mut self, n: &[u8], _: Ino, _: DirKind, _: u64, _: Option<Entry>) -> bool { if n != b"." && n != b".." { self.0 += 1; } true } }
        let mut n = N(0);
        self.up.readdir(self.work, 0, false, &mut n).unwrap();
        n.0
    }
    fn up_has(&self, n: &str) -> bool { self.up.lookup(self.up.root(), n.as_bytes(), &cx()).is_ok_and(|e| e.attr.kind() == S_IFREG) }
    fn copying(&self) { while self.reads.load(SeqCst) == 0 { sleep(Duration::from_millis(1)); } }
}

#[test]
fn others_go_on_while_one_copy_up_waits_for_its_layer() {
    let s = setup();
    let r = s.o.root();
    let slow = lk(&s.o, r, "slow").unwrap().ino;
    let o = s.o.clone();
    let t = spawn(move || o.setattr(slow, &MTIME, &cx()).map(|a| a.size));
    s.copying();
    // The same directory, other files: every kind of change.
    s.o.setattr(lk(&s.o, r, "f").unwrap().ino, &MTIME, &cx()).unwrap();
    s.o.create(r, b"new", NewNode::Reg, 0o644, &cx()).unwrap();
    s.o.unlink(r, b"g", false, &cx()).unwrap();
    s.o.rename(r, b"h", lk(&s.o, r, "d").unwrap().ino, b"h2", RenameFlags(0), &cx()).unwrap();
    s.o.link(lk(&s.o, r, "k").unwrap().ino, r, b"k2", &cx()).unwrap();
    assert_eq!(lk(&s.o, r, "slow").unwrap().attr.size, 4096);
    assert!(!t.is_finished() && !s.up_has("slow"));
    s.open.store(true, SeqCst);
    assert_eq!(t.join().unwrap(), Ok(4096));
    assert!(s.up_has("slow"));
    assert_eq!((s.scrap(), s.k.critical.load(SeqCst)), (0, 0));
}

#[test]
fn one_copies_the_others_wait_and_can_be_killed() {
    let s = setup();
    let slow = lk(&s.o, s.o.root(), "slow").unwrap().ino;
    let die = Arc::new(AtomicBool::new(false));
    scope(|sc| {
        let copier = sc.spawn(|| s.o.setattr(slow, &MTIME, &cx()).is_ok());
        s.copying();
        let victim = sc.spawn(|| { killed_by(&die); s.o.setattr(slow, &MTIME, &cx()).map(|_| ()) });
        let others: Vec<_> = (0..4).map(|_| sc.spawn(|| s.o.setattr(slow, &MTIME, &cx()).is_ok())).collect();
        sleep(Duration::from_millis(50));
        assert!(!victim.is_finished() && others.iter().all(|t| !t.is_finished()));
        die.store(true, SeqCst);
        assert_eq!(victim.join().unwrap(), Err(Errno(4)));
        assert!(!copier.is_finished());
        s.open.store(true, SeqCst);
        assert!(copier.join().unwrap() && others.into_iter().all(|t| t.join().unwrap()));
    });
    assert_eq!(s.reads.load(SeqCst), 1);
    assert_eq!((s.scrap(), s.k.critical.load(SeqCst)), (0, 0));
}

#[test]
fn a_killed_copier_leaves_nothing_and_the_next_one_copies() {
    let s = setup();
    let slow = lk(&s.o, s.o.root(), "slow").unwrap().ino;
    let die = Arc::new(AtomicBool::new(true));
    s.open.store(true, SeqCst);
    scope(|sc| {
        assert_eq!(sc.spawn(|| { killed_by(&die); s.o.setattr(slow, &MTIME, &cx()).map(|_| ()) }).join().unwrap(), Err(Errno(4)));
    });
    assert!(!s.up_has("slow"));
    assert_eq!((s.scrap(), s.k.critical.load(SeqCst)), (0, 0));
    assert_eq!(s.o.setattr(slow, &MTIME, &cx()).map(|a| (a.size, a.mtime_ns)), Ok((4096, 5)));
    assert!(s.up_has("slow"));
}

#[test]
fn a_removed_name_does_not_come_back_with_a_copy_up() {
    let s = setup();
    let r = s.o.root();
    // The copy-up is under way when the name goes: the unlink waits for it.
    let slow = lk(&s.o, r, "slow").unwrap().ino;
    scope(|sc| {
        let t = sc.spawn(|| s.o.setattr(slow, &MTIME, &cx()).is_ok());
        s.copying();
        let u = sc.spawn(|| s.o.unlink(r, b"slow", false, &cx()));
        sleep(Duration::from_millis(30));
        assert!(!u.is_finished());
        s.open.store(true, SeqCst);
        assert!(t.join().unwrap());
        assert_eq!(u.join().unwrap(), Ok(()));
    });
    assert_eq!(lk(&s.o, r, "slow").err(), Some(ENOENT));
    // The name goes first; a descriptor still changes the file.
    for (name, new) in [("f", false), ("g", true)] {
        let i = lk(&s.o, r, name).unwrap().ino;
        s.o.unlink(r, name.as_bytes(), false, &cx()).unwrap();
        let n = if new { Some(s.o.create(r, name.as_bytes(), NewNode::Reg, 0o600, &cx()).unwrap().ino) } else { None };
        assert_eq!(s.o.setattr(i, &MTIME, &cx()).map(|a| a.mtime_ns), Ok(5));
        assert_eq!(s.o.getattr(i).map(|a| a.mtime_ns), Ok(5));
        assert_eq!(lk(&s.o, r, name).ok().map(|e| (e.ino, e.attr.mode & 0o777)), n.map(|n| (n, 0o600)));
    }
    // A removed directory takes no new names.
    let d = lk(&s.o, r, "d").unwrap().ino;
    s.o.unlink(d, b"x", false, &cx()).unwrap();
    s.o.unlink(r, b"d", true, &cx()).unwrap();
    assert_eq!(s.o.create(d, b"y", NewNode::Reg, 0o644, &cx()).err(), Some(ENOENT));
    assert_eq!(lk(&s.o, r, "d").err(), Some(ENOENT));
}

/// The name goes as soon as the copy-up lets others at it: a change that had found the file still reaches it.
#[test]
fn a_change_reaches_the_file_whose_name_goes_after_the_copy_up() {
    let write = |o: &OvlFs, i: Ino, flags: u32| o.open(i, flags, &cx()).map(|(fh, _)| {
        assert_eq!(o.write_file(i, fh, 0, b"new".as_ptr(), 3, &cx()), Ok(3));
        assert_eq!(o.getattr(i).map(|a| a.size), Ok(3));
        o.release(i, fh);
    });
    type Change<'a> = &'a dyn Fn(&OvlFs, Ino) -> R<()>;
    let size = |n: u64| SetAttr { mask: sa::SIZE, size: n, ..SetAttr::default() };
    let changes: [(&str, Change); 7] = [
        ("mtime", &|o, i| o.setattr(i, &MTIME, &cx()).map(|a| assert_eq!(a.mtime_ns, 5))),
        ("truncate", &|o, i| o.setattr(i, &size(0), &cx()).map(|a| assert_eq!(a.size, 0))),
        ("extend", &|o, i| o.setattr(i, &size(9), &cx()).map(|a| assert_eq!(a.size, 9))),
        ("xattr", &|o, i| o.xattr_set(i, XattrNs::User, b"a", b"v", 0)),
        ("write", &|o, i| write(o, i, 1)),
        ("write a truncated file", &|o, i| write(o, i, 0o1001)),
        ("link", &|o, i| { let d = lk(o, o.root(), "d").unwrap().ino; o.link(i, d, b"new", &cx()).map(|_| ()) }),
    ];
    for (what, change) in changes {
        for over in [false, true] {
            let s = setup();
            let r = s.o.root();
            let i = lk(&s.o, r, "f").unwrap().ino;
            // `link` copies its directory up first: that lock is not the one.
            s.o.setattr(lk(&s.o, r, "d").unwrap().ino, &MTIME, &cx()).unwrap();
            let (o, done) = (s.o.clone(), Arc::new(AtomicBool::new(false)));
            let d2 = done.clone();
            at_release(move || {
                if over { o.rename(r, b"g", r, b"f", RenameFlags(0), &cx()).unwrap(); } else { o.unlink(r, b"f", false, &cx()).unwrap(); }
                d2.store(true, SeqCst);
            });
            assert_eq!(change(&s.o, i), Ok(()), "{what} {over}");
            assert!(done.load(SeqCst), "{what} {over}");
            assert_eq!(lk(&s.o, r, "f").ok().map(|e| e.ino != i), over.then_some(true), "{what} {over}");
            if what == "link" { assert_eq!(lk(&s.o, lk(&s.o, r, "d").unwrap().ino, "new").map(|e| e.ino), Ok(i)); }
            assert_eq!((s.scrap(), s.k.critical.load(SeqCst)), (0, 0), "{what} {over}");
        }
    }
}

/// A descriptor from before the copy-up is one of the lower file. It holds the copy too: the name goes, the file stays until the
/// last such descriptor is closed.
#[test]
fn a_removed_file_stays_for_a_descriptor_from_before_its_copy_up() {
    for over in [false, true] {
        let s = setup();
        let r = s.o.root();
        let i = lk(&s.o, r, "f").unwrap().ino;
        let fds: Vec<Fh> = (0..2).map(|_| s.o.open(i, 0, &cx()).unwrap().0).collect();
        s.o.setattr(i, &SetAttr { mask: sa::SIZE, size: 7, ..SetAttr::default() }, &cx()).unwrap();
        let up = s.up.lookup(s.up.root(), b"f", &cx()).unwrap().ino;
        if over { s.o.rename(r, b"g", r, b"f", RenameFlags(0), &cx()).unwrap(); } else { s.o.unlink(r, b"f", false, &cx()).unwrap(); }
        for fd in fds {
            assert_eq!(s.o.setattr(i, &MTIME, &cx()).map(|a| (a.size, a.mtime_ns, a.nlink)), Ok((7, 5, 0)));
            s.o.xattr_set(i, XattrNs::User, b"a", b"v", 0).unwrap();
            assert_eq!(s.o.getattr(i).map(|a| a.mtime_ns), Ok(5));
            let mut b = [0u8; 16];
            assert_eq!(s.o.read_file(i, fd, 0, b.as_mut_ptr(), 7, &cx()), Ok(7));
            assert_eq!(s.o.link(i, r, b"again", &cx()).err(), Some(ENOENT));
            assert!(s.up.getattr(up).is_ok());
            s.o.release(i, fd);
        }
        assert_eq!(s.up.getattr(up).err(), Some(ESTALE));
        assert_eq!((s.scrap(), s.k.critical.load(SeqCst)), (0, 0));
    }
    // Copied up when it has no name any more: still nothing to link.
    let s = setup();
    let r = s.o.root();
    let i = lk(&s.o, r, "f").unwrap().ino;
    let (fd, _) = s.o.open(i, 0, &cx()).unwrap();
    s.o.unlink(r, b"f", false, &cx()).unwrap();
    assert_eq!(s.o.link(i, r, b"again", &cx()).err(), Some(ENOENT));
    assert_eq!(s.o.setattr(i, &MTIME, &cx()).map(|a| a.mtime_ns), Ok(5));
    assert_eq!(s.o.link(i, r, b"again", &cx()).err(), Some(ENOENT));
    s.o.release(i, fd);
}

/// Renames between two directories in both directions, creates, unlinks and copy-ups at once: no deadlock, nothing lost.
#[test]
fn all_at_once() {
    let s = setup();
    s.open.store(true, SeqCst);
    let r = s.o.root();
    let (d, e) = (lk(&s.o, r, "d").unwrap().ino, lk(&s.o, r, "e").unwrap().ino);
    scope(|sc| {
        for t in 0..8u32 {
            let (s, (a, b)) = (&s, if t % 2 == 0 { (d, e) } else { (e, d) });
            sc.spawn(move || for i in 0..200 {
                let (n, m) = (format!("t{t}"), format!("m{t}"));
                s.o.create(a, n.as_bytes(), NewNode::Reg, 0o644, &cx()).unwrap();
                s.o.rename(a, n.as_bytes(), b, m.as_bytes(), RenameFlags(0), &cx()).unwrap();
                assert!(lk(&s.o, b, &m).is_ok());
                s.o.rename(b, m.as_bytes(), r, n.as_bytes(), RenameFlags(0), &cx()).unwrap();
                let _ = s.o.setattr(lk(&s.o, r, ["slow", "f", "g"][i % 3]).unwrap().ino, &MTIME, &cx()).unwrap();
                s.o.unlink(r, n.as_bytes(), false, &cx()).unwrap();
                assert_eq!(lk(&s.o, r, &n).err(), Some(ENOENT));
                let sub = format!("s{t}");
                s.o.create(a, sub.as_bytes(), NewNode::Dir, 0o755, &cx()).unwrap();
                let si = lk(&s.o, a, &sub).unwrap().ino;
                s.o.create(si, b"i", NewNode::Reg, 0o644, &cx()).unwrap();
                assert_eq!(s.o.unlink(a, sub.as_bytes(), true, &cx()), Err(ENOTEMPTY));
                s.o.unlink(si, b"i", false, &cx()).unwrap();
                s.o.rename(a, sub.as_bytes(), b, sub.as_bytes(), RenameFlags(0), &cx()).unwrap();
                s.o.unlink(b, sub.as_bytes(), true, &cx()).unwrap();
            });
        }
    });
    assert_eq!((s.scrap(), s.k.critical.load(SeqCst)), (0, 0));
}

/// A rename onto a directory above the source, or below the source, is refused and does not wait for itself.
#[test]
fn renames_along_one_branch() {
    let s = setup();
    let r = s.o.root();
    let a = s.o.create(r, b"a", NewNode::Dir, 0o755, &cx()).unwrap().ino;
    let b = s.o.create(a, b"b", NewNode::Dir, 0o755, &cx()).unwrap().ino;
    let c = s.o.create(b, b"c", NewNode::Dir, 0o755, &cx()).unwrap().ino;
    let mv = |d, n: &[u8], e, m: &[u8]| s.o.rename(d, n, e, m, RenameFlags(0), &cx());
    assert_eq!(mv(b, b"c", a, b"b"), Err(ENOTEMPTY));
    assert_eq!(mv(b, b"c", r, b"a"), Err(ENOTEMPTY));
    assert_eq!(mv(r, b"a", b, b"x"), Err(EINVAL));
    assert_eq!(mv(a, b"b", c, b"x"), Err(EINVAL));
    assert_eq!(mv(b, b"c", r, b"c"), Ok(()));
    assert_eq!(mv(r, b"c", a, b"c"), Ok(()));
    assert_eq!(s.k.critical.load(SeqCst), 0);
}

/// Linux `inode_init_owner`: a setgid directory gives its group, a new directory gets the bit too. What the workdir itself has
/// is of no importance.
#[test]
fn setgid_directories() {
    let (up, lo) = (RamFs::new(), RamFs::new());
    let w = mk(&up, up.root(), "w", NewNode::Dir);
    let k = mk(&up, w, "work", NewNode::Dir);
    up.setattr(k, &SetAttr { mask: sa::MODE | sa::GID, mode: 0o2775, gid: 9, ..SetAttr::default() }, &cx()).unwrap();
    let p = mk(&lo, lo.root(), "p", NewNode::Dir);
    lo.setattr(p, &SetAttr { mask: sa::MODE | sa::GID, mode: 0o2777, gid: 50, ..SetAttr::default() }, &cx()).unwrap();
    let o = OvlFs::new_rw(vec![Layer::new(up.clone(), up.root()), Layer::new(lo.clone(), lo.root())], false, cx(), Layer::new(up.clone(), w))
        .unwrap_or_else(|e| panic!("new_rw {:?}", e));
    assert_eq!(up.getattr(k).unwrap().mode & 0o7777, 0o700);
    let me = Cx { fsuid: 1001, fsgid: 1002, ..Cx::default() };
    let new = |d: Ino, n: &[u8], nn: NewNode<'_>, mode: u32| o.create(d, n, nn, mode, &me).map(|e| (e.attr.uid, e.attr.gid, e.attr.mode & 0o7777)).unwrap();
    assert_eq!(new(o.root(), b"plain", NewNode::Reg, 0o644), (1001, 1002, 0o644));
    let p = lk(&o, o.root(), "p").unwrap().ino;
    assert_eq!(new(p, b"f", NewNode::Reg, 0o644), (1001, 50, 0o644));
    assert_eq!(new(p, b"sg", NewNode::Reg, 0o2755), (1001, 50, 0o755)); // not a member of that group
    assert_eq!(new(p, b"d", NewNode::Dir, 0o755), (1001, 50, 0o2755));
    let d = lk(&o, p, "d").unwrap().ino;
    assert_eq!(new(d, b"l", NewNode::Symlink(b"x"), 0o777), (1001, 50, 0o777));
}

/// Three lower hard links `f`, `f2`, `f3`.
fn linked() -> (Setup, Ino) {
    let s = setup();
    let lf = s.lo.lookup(s.lo.root(), b"f", &cx()).unwrap().ino;
    for n in ["f2", "f3"] { s.lo.link(lf, s.lo.root(), n.as_bytes(), &cx()).unwrap(); }
    let r = s.o.root();
    (s, r)
}
/// (mtime changed by the test, st_nlink) of `n`.
fn state(o: &OvlFs, n: &str) -> R<(bool, u32)> { lk(o, o.root(), n).map(|e| (e.attr.mtime_ns == 5, e.attr.nlink)) }
fn shown(o: &OvlFs, n: &str) -> u64 { o.stat_ino(lk(o, o.root(), n).unwrap().ino) }

/// Linux without the index: a copy-up breaks a hard link. The name in use gets the copy, the others keep the lower file, at once and
/// after a remount.
#[test]
fn a_copy_up_breaks_a_hard_link() {
    let (s, r) = linked();
    let [i, i2, i3] = ["f", "f2", "f3"].map(|n| lk(&s.o, r, n).unwrap().ino);
    assert!(i != i2 && i2 != i3 && i != i3);
    assert_eq!((shown(&s.o, "f"), shown(&s.o, "f3")), (shown(&s.o, "f2"), shown(&s.o, "f2")));
    let (fh, _) = s.o.open(i2, 0, &cx()).unwrap();
    s.o.setattr(i2, &MTIME, &cx()).unwrap();
    assert_eq!((s.up_has("f"), s.up_has("f2"), s.up_has("f3")), (false, true, false));
    assert!(shown(&s.o, "f2") != shown(&s.o, "f") && shown(&s.o, "f3") == shown(&s.o, "f"));
    assert_eq!(lk(&s.o, r, "f2").unwrap().ino, i2);
    s.o.release(i2, fh);
    for o in [s.o.clone(), s.again()] {
        assert_eq!((state(&o, "f"), state(&o, "f2"), state(&o, "f3")), (Ok((false, 3)), Ok((true, 1)), Ok((false, 3))));
    }
    assert_eq!(s.scrap(), 0);
}

/// A descriptor opened for reading sees what is written later through the same name, one of another name does not.
#[test]
fn descriptors_of_hard_links() {
    let (s, r) = linked();
    let (i, i2) = (lk(&s.o, r, "f").unwrap().ino, lk(&s.o, r, "f2").unwrap().ino);
    let (h, h2) = (s.o.open(i, 0, &cx()).unwrap().0, s.o.open(i2, 0, &cx()).unwrap().0);
    let w = s.o.open(i2, 1, &cx()).unwrap().0;
    s.open.store(true, SeqCst);
    let read = |i, h| { let mut b = [9u8; 3]; assert_eq!(s.o.read_file(i, h, 0, b.as_mut_ptr(), 3, &cx()), Ok(3)); b };
    assert_eq!((read(i, h), read(i2, h2)), ([0; 3], *b"uuu"));
    for (i, h) in [(i, h), (i2, h2), (i2, w)] { s.o.release(i, h); }
}

/// One of three is removed: a change through the second goes to the second, never to the third.
#[test]
fn a_change_goes_to_the_name_in_use() {
    let (s, r) = linked();
    let [i, i2, _] = ["f", "f2", "f3"].map(|n| lk(&s.o, r, n).unwrap().ino);
    s.o.unlink(r, b"f", false, &cx()).unwrap();
    // The removed one, still open: nobody else sees its change.
    assert_eq!(s.o.link(i, r, b"f4", &cx()).err(), Some(ENOENT));
    s.o.setattr(i, &MTIME, &cx()).unwrap();
    assert_eq!(s.o.getattr(i).map(|a| a.mtime_ns), Ok(5));
    assert_eq!((state(&s.o, "f2"), state(&s.o, "f3")), (Ok((false, 3)), Ok((false, 3))));
    s.o.link(i2, r, b"f5", &cx()).unwrap();
    s.o.setattr(i2, &MTIME, &cx()).unwrap();
    for o in [s.o.clone(), s.again()] {
        assert_eq!(lk(&o, o.root(), "f").err(), Some(ENOENT));
        assert_eq!((state(&o, "f2"), state(&o, "f3"), state(&o, "f5")), (Ok((true, 2)), Ok((false, 3)), Ok((true, 2))));
        assert_eq!(lk(&o, o.root(), "f2").unwrap().ino, lk(&o, o.root(), "f5").unwrap().ino);
    }
}

/// Renaming one of them, also onto another one, moves that name.
#[test]
fn rename_of_a_hard_link() {
    let (s, r) = linked();
    for n in ["f", "f2", "f3"] { lk(&s.o, r, n).unwrap(); }
    let d = lk(&s.o, r, "d").unwrap().ino;
    s.o.rename(r, b"f2", d, b"q", RenameFlags(0), &cx()).unwrap();
    s.o.setattr(lk(&s.o, d, "q").unwrap().ino, &MTIME, &cx()).unwrap();
    assert_eq!((state(&s.o, "f"), state(&s.o, "f2"), state(&s.o, "f3")), (Ok((false, 3)), Err(ENOENT), Ok((false, 3))));
    s.o.rename(r, b"f3", r, b"f", RenameFlags(0), &cx()).unwrap();
    for o in [s.o.clone(), s.again()] {
        assert_eq!((state(&o, "f"), state(&o, "f2"), state(&o, "f3")), (Ok((false, 1)), Err(ENOENT), Err(ENOENT)));
        assert_eq!(lk(&o, lk(&o, o.root(), "d").unwrap().ino, "q").map(|e| (e.attr.mtime_ns, e.attr.nlink)), Ok((5, 1)));
    }
    assert_eq!(s.scrap(), 0);
}

/// A directory made or moved over a whiteout: no lookup meanwhile finds the removed lower directory.
#[test]
fn a_whiteout_replaced_by_a_directory_shows_nothing_old() {
    let s = setup();
    let r = s.o.root();
    let d = lk(&s.o, r, "d").unwrap().ino;
    s.o.unlink(d, b"x", false, &cx()).unwrap();
    s.o.unlink(r, b"d", true, &cx()).unwrap();
    let stop = AtomicBool::new(false);
    scope(|sc| {
        let looks: Vec<_> = (0..3).map(|_| sc.spawn(|| {
            let mut old = 0;
            while !stop.load(SeqCst) {
                if let Ok(e) = lk(&s.o, r, "d") { if e.ino == d || lk(&s.o, e.ino, "x").is_ok() { old += 1; } }
            }
            old
        })).collect();
        for _ in 0..3000 {
            s.o.create(r, b"d", NewNode::Dir, 0o755, &cx()).unwrap();
            s.o.unlink(r, b"d", true, &cx()).unwrap();
            s.o.create(r, b"n", NewNode::Dir, 0o755, &cx()).unwrap();
            s.o.rename(r, b"n", r, b"d", RenameFlags(0), &cx()).unwrap();
            s.o.unlink(r, b"d", true, &cx()).unwrap();
        }
        stop.store(true, SeqCst);
        assert_eq!(looks.into_iter().map(|t| t.join().unwrap()).sum::<u32>(), 0);
    });
    assert_eq!((s.scrap(), s.k.critical.load(SeqCst)), (0, 0));
}

/// An overlay as the lower layer of another one: its hard links have numbers of their own already. Read-only or not, a name keeps
/// its number, and both show one.
#[test]
fn hard_links_of_a_nested_overlay() {
    let (s, r) = linked();
    let up = RamFs::new();
    let w = mk(&up, up.root(), "w", NewNode::Dir);
    let ro = OvlFs::new(vec![Layer::new(s.o.clone(), r)], false, false, cx()).unwrap_or_else(|e| panic!("new {:?}", e));
    let rw = OvlFs::new_rw(vec![Layer::new(up.clone(), up.root()), Layer::new(s.o.clone(), r)], false, cx(), Layer::new(up.clone(), w)).unwrap_or_else(|e| panic!("new_rw {:?}", e));
    for o in [&ro, &rw] {
        assert_eq!(lk(o, o.root(), "f").unwrap().ino, lk(o, o.root(), "f").unwrap().ino);
        assert_eq!(shown(o, "f"), shown(o, "f2"));
        assert!(shown(o, "f") < INO_ALIAS);
    }
    rw.setattr(lk(&rw, rw.root(), "f2").unwrap().ino, &MTIME, &cx()).unwrap();
    assert_eq!((state(&rw, "f"), state(&rw, "f2"), state(&s.o, "f2")), (Ok((false, 3)), Ok((true, 1)), Ok((false, 3))));
    assert_ne!(shown(&rw, "f"), shown(&rw, "f2"));
}

/// The disk is full when the new directory is to take the whiteout's place: the removed lower directory stays away. With and without
/// RENAME_EXCHANGE in the upper file system.
#[test]
fn a_failed_mkdir_keeps_the_whiteout() {
    for (no_exchange, nth) in [(false, 1), (true, 2)] {
        let s = setup();
        s.up.probe.no_exchange.store(no_exchange, SeqCst);
        let r = s.o.root();
        let d = lk(&s.o, r, "d").unwrap().ino;
        s.o.unlink(d, b"x", false, &cx()).unwrap();
        s.o.unlink(r, b"d", true, &cx()).unwrap();
        s.o.create(r, b"n", NewNode::Dir, 0o755, &cx()).unwrap();
        // Without the exchange the whiteout is moved away, then the directory in.
        s.up.probe.rename_full.store(nth, SeqCst);
        assert_eq!(s.o.create(r, b"d", NewNode::Dir, 0o755, &cx()).err(), Some(ENOSPC));
        s.up.probe.rename_full.store(nth, SeqCst);
        assert_eq!(s.o.rename(r, b"n", r, b"d", RenameFlags(0), &cx()), Err(ENOSPC));
        assert_eq!((lk(&s.o, r, "d").err(), s.scrap(), s.up.probe.rename_full.load(SeqCst)), (Some(ENOENT), 0, 0));
        assert_eq!(lk(&s.again(), r, "d").err(), Some(ENOENT));
        // Now it works: over the whiteout, and over an empty directory that hides a lower one.
        s.o.rename(r, b"n", r, b"d", RenameFlags(0), &cx()).unwrap();
        s.o.create(r, b"n", NewNode::Dir, 0o755, &cx()).unwrap();
        s.o.rename(r, b"n", r, b"d", RenameFlags(0), &cx()).unwrap();
        // The old name has a lower directory of its own: it needs a whiteout.
        let e = lk(&s.o, r, "e").unwrap().ino;
        s.o.unlink(e, b"x", false, &cx()).unwrap();
        s.o.unlink(r, b"e", true, &cx()).unwrap();
        s.o.rename(r, b"d", r, b"e", RenameFlags(0), &cx()).unwrap();
        for o in [s.o.clone(), s.again()] {
            assert_eq!((lk(&o, r, "d").err(), lk(&o, r, "n").err()), (Some(ENOENT), Some(ENOENT)));
            assert_eq!((lk(&o, lk(&o, r, "e").unwrap().ino, "x").err(), s.scrap()), (Some(ENOENT), 0));
        }
    }
}

/// Two first lookups of one name: one has the answer of the lower layer when the other one is done and the file copied up and changed.
/// There is one node, and it has the change. For a file with one name and with several.
#[test]
fn a_slow_first_lookup_does_not_undo_a_copy_up() {
    for name in ["f", "g"] {
        let (s, r) = linked();
        let (held, go) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicBool::new(false)));
        let (h, g) = (held.clone(), go.clone());
        *s.lo.probe.on_lookup.lock() = Some(Arc::new(move |_| if h.fetch_add(1, SeqCst) == 0 { while !g.load(SeqCst) { sleep(Duration::from_millis(1)); } }));
        scope(|sc| {
            let slow = sc.spawn(|| lk(&s.o, r, name).map(|e| (e.ino, e.attr.mtime_ns)));
            while held.load(SeqCst) == 0 { sleep(Duration::from_millis(1)); }
            let i = lk(&s.o, r, name).unwrap().ino;
            s.o.setattr(i, &MTIME, &cx()).unwrap();
            go.store(true, SeqCst);
            assert_eq!(slow.join().unwrap(), Ok((i, 5)), "{name}");
            assert_eq!(lk(&s.o, r, name).map(|e| (e.ino, e.attr.mtime_ns)), Ok((i, 5)));
            s.o.setattr(lk(&s.o, r, name).unwrap().ino, &SetAttr { mask: sa::MODE, mode: 0o600, ..SetAttr::default() }, &cx()).unwrap();
        });
        assert_eq!(lk(&s.again(), r, name).map(|e| (e.attr.mtime_ns, e.attr.mode & 0o777)), Ok((5, 0o600)));
    }
}

/// The rename is done, what is left for the old name fails: the error is reported, and lookups see what the layers hold now.
#[test]
fn a_rename_that_fails_late_leaves_no_stale_names() {
    // The n-th rename in the upper layer: 1 is the exchange, 2 takes the replaced directory away, 3 puts the whiteout.
    for nth in [2, 3] {
        let s = setup();
        let r = s.o.root();
        // `e` hides a lower directory and is an upper one; so is `d`, and both are empty.
        for n in ["d", "e"] {
            s.o.unlink(lk(&s.o, r, n).unwrap().ino, b"x", false, &cx()).unwrap();
            s.o.unlink(r, n.as_bytes(), true, &cx()).unwrap();
            s.o.create(r, n.as_bytes(), NewNode::Dir, 0o755, &cx()).unwrap();
        }
        let d = lk(&s.o, r, "d").unwrap().ino;
        s.o.create(d, b"new", NewNode::Reg, 0o644, &cx()).unwrap();
        s.up.probe.rename_full.store(nth, SeqCst);
        assert_eq!(s.o.rename(r, b"d", r, b"e", RenameFlags(0), &cx()), Err(ENOSPC));
        assert!(lk(&s.o, lk(&s.o, r, "e").unwrap().ino, "new").is_ok());
        assert_eq!(lk(&s.o, r, "e").unwrap().ino, d);
        assert_ne!(lk(&s.o, r, "d").ok().map(|e| e.ino), Some(d));
        assert_eq!(s.scrap(), 0);
        assert_eq!(s.k.critical.load(SeqCst), 0);
    }
    // No space for the whiteout: nothing has moved.
    let s = setup();
    let r = s.o.root();
    s.up.probe.create_full.store(2, SeqCst); // the copy-up of `g`, then the whiteout
    assert_eq!(s.o.rename(r, b"g", r, b"q", RenameFlags(0), &cx()), Err(ENOSPC));
    assert!(lk(&s.o, r, "g").is_ok() && lk(&s.o, r, "q").is_err() && s.scrap() == 0);
}

/// An error of the layer that says nothing about the file is passed on; the name keeps its node.
#[test]
fn an_io_error_does_not_replace_the_node() {
    let s = setup();
    let r = s.o.root();
    let i = lk(&s.o, r, "f").unwrap().ino;
    s.o.setattr(i, &MTIME, &cx()).unwrap();
    s.up.probe.getattr_err.store(5, SeqCst);
    assert_eq!(lk(&s.o, r, "f").err(), Some(EIO));
    s.up.probe.getattr_err.store(0, SeqCst);
    assert_eq!(lk(&s.o, r, "f").map(|e| (e.ino, e.attr.mtime_ns)), Ok((i, 5)));
}

/// The lower layer is changed directly, which is unsupported: whatever comes out, it is not the data of another file.
#[test]
fn a_lower_file_removed_during_its_copy_up_is_held() {
    let s = setup();
    let slow = lk(&s.o, s.o.root(), "slow").unwrap().ino;
    let real = s.lo.lookup(s.lo.root(), b"slow", &cx()).unwrap().ino;
    let o = s.o.clone();
    let t = spawn(move || o.setattr(slow, &MTIME, &cx()).map(|a| a.size));
    s.copying();
    s.lo.unlink(s.lo.root(), b"slow", false, &cx()).unwrap();
    assert!(s.lo.getattr(real).is_ok(), "the copy does not hold the file");
    s.open.store(true, SeqCst);
    assert_eq!(t.join().unwrap(), Ok(4096));
    assert!(s.up_has("slow") && s.lo.getattr(real).is_err());
}

#[test]
fn a_reused_lower_number_is_another_file() {
    let s = setup();
    let (r, lr) = (s.o.root(), s.lo.root());
    s.open.store(true, SeqCst);
    let g = lk(&s.o, r, "g").unwrap().ino;
    let real = s.lo.lookup(lr, b"g", &cx()).unwrap().ino;
    s.lo.unlink(lr, b"g", false, &cx()).unwrap();
    let next = s.lo.set_next_ino(real.0);
    assert_eq!(mk(&s.lo, lr, "other", NewNode::Reg), real);
    s.lo.set_next_ino(next);
    assert_eq!(s.o.setattr(g, &MTIME, &cx()).map(|_| ()), Err(ESTALE));
    assert_eq!(s.o.open(g, 0, &cx()).map(|_| ()), Err(ESTALE));
    assert!(!s.up_has("g") && s.scrap() == 0);
    assert_eq!(lk(&s.o, r, "g").map(|_| ()), Err(ENOENT));
    s.o.setattr(lk(&s.o, r, "other").unwrap().ino, &MTIME, &cx()).unwrap();
    assert!(s.up_has("other") && !s.up_has("g"));
    // A directory with the number of a removed one.
    lk(&s.o, lk(&s.o, r, "d").unwrap().ino, "x").unwrap();
    let real = s.lo.lookup(lr, b"d", &cx()).unwrap().ino;
    s.lo.unlink(real, b"x", false, &cx()).unwrap();
    s.lo.unlink(lr, b"d", true, &cx()).unwrap();
    let next = s.lo.set_next_ino(real.0);
    assert_eq!(mk(&s.lo, lr, "new", NewNode::Dir), real);
    s.lo.set_next_ino(next);
    let new = lk(&s.o, r, "new").unwrap().ino;
    assert_eq!(lk(&s.o, new, "x").map(|_| ()), Err(ENOENT));
    s.o.create(new, b"y", NewNode::Reg, 0o644, &cx()).unwrap();
    assert!(lk(&s.o, r, "d").is_err() && s.up.lookup(s.up.root(), b"new", &cx()).is_ok());
}
