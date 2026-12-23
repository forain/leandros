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
/// The calling thread is "killed" as soon as `f` is set.
fn killed_by(f: &Arc<AtomicBool>) { KILLED.with(|k| k.set(Some(f.clone()))); }

#[derive(Default)]
struct Kernel { m: Mutex<()>, cv: Condvar, critical: AtomicI32 }
impl Waits for Kernel {
    fn critical(&self, on: bool) { self.critical.fetch_add(if on { 1 } else { -1 }, SeqCst); }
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
    let o = OvlFs::new_rw(vec![Layer::new(up.clone(), up.root()), l], false, cx(), Layer::new(up.clone(), w)).unwrap_or_else(|e| panic!("new_rw {:?}", e));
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

/// Two lower hard links are one object here. Both were looked up, one is removed: a change through the other, without another
/// lookup, belongs to the name that is left.
#[test]
fn the_other_hard_link_takes_the_change() {
    let s = setup();
    let r = s.o.root();
    let (lf, lg) = (s.lo.lookup(s.lo.root(), b"f", &cx()).unwrap().ino, s.lo.lookup(s.lo.root(), b"g", &cx()).unwrap().ino);
    s.lo.link(lf, s.lo.root(), b"f2", &cx()).unwrap();
    s.lo.link(lg, s.lo.root(), b"g2", &cx()).unwrap();
    let i = lk(&s.o, r, "f").unwrap().ino;
    assert_eq!(lk(&s.o, r, "f2").unwrap().ino, i);
    s.o.unlink(r, b"f", false, &cx()).unwrap();
    s.o.setattr(i, &MTIME, &cx()).unwrap();
    assert!(s.up_has("f2"));
    // A link to it is no error either.
    let i = lk(&s.o, r, "g").unwrap().ino;
    assert_eq!(lk(&s.o, r, "g2").unwrap().ino, i);
    s.o.unlink(r, b"g", false, &cx()).unwrap();
    assert_eq!(s.o.link(i, r, b"g3", &cx()).map(|e| e.ino), Ok(i));
    s.o.setattr(i, &MTIME, &cx()).unwrap();
    assert_eq!(s.scrap(), 0);
    let o = s.again();
    let r = o.root();
    assert_eq!((lk(&o, r, "f").err(), lk(&o, r, "g").err()), (Some(ENOENT), Some(ENOENT)));
    for n in ["f2", "g2", "g3"] { assert_eq!(lk(&o, r, n).map(|e| e.attr.mtime_ns), Ok(5), "{n}"); }
}

/// The other link is looked up only after a descriptor changed the nameless file: the next change gives the copy that name.
#[test]
fn a_nameless_copy_gets_the_name_found_later() {
    let s = setup();
    let r = s.o.root();
    s.lo.link(s.lo.lookup(s.lo.root(), b"f", &cx()).unwrap().ino, s.lo.root(), b"f2", &cx()).unwrap();
    let i = lk(&s.o, r, "f").unwrap().ino;
    s.o.unlink(r, b"f", false, &cx()).unwrap();
    assert_eq!(s.o.link(i, r, b"f3", &cx()).err(), Some(ENOENT));
    s.o.setattr(i, &MTIME, &cx()).unwrap();
    assert_eq!((s.scrap(), s.up_has("f2")), (1, false));
    assert_eq!(lk(&s.o, r, "f2").unwrap().ino, i);
    s.o.setattr(i, &MTIME, &cx()).unwrap();
    assert_eq!((s.scrap(), s.up_has("f2")), (0, true));
    assert_eq!(lk(&s.again(), r, "f2").map(|e| e.attr.mtime_ns), Ok(5));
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
