use std::sync::Arc;
use fscore::stack::Layer;
use fscore::testfs::RamFs;
use fscore::*;
use overlay_server::OvlFs;

fn cx() -> Cx { Cx::root() }
fn mk(fs: &Arc<RamFs>, dir: Ino, name: &str, n: NewNode<'_>) -> Ino {
    let mode = if matches!(n, NewNode::Dir) { 0o755 } else { 0o644 };
    fs.create(dir, name.as_bytes(), n, mode, &cx()).unwrap().ino
}
fn layer(fs: &Arc<RamFs>) -> Layer { Layer::new(fs.clone(), fs.root()) }
fn lk(o: &OvlFs, d: Ino, n: &str) -> R<Entry> { o.lookup(d, n.as_bytes(), &cx()) }
struct Names(Vec<String>);
impl DirSink for Names {
    fn push(&mut self, name: &[u8], _i: Ino, _k: DirKind, _n: u64, _p: Option<Entry>) -> bool { self.0.push(String::from_utf8_lossy(name).into()); true }
}
fn ls(o: &OvlFs, d: Ino) -> Vec<String> { let mut n = Names(vec![]); o.readdir(d, 0, false, &mut n).unwrap(); let mut v = n.0; v.sort(); v }
fn setup() -> (Arc<RamFs>, Arc<RamFs>, Arc<OvlFs>) {
    // upper and work on one fs; one lower
    let (up, lo) = (RamFs::new(), RamFs::new());
    let w = mk(&up, up.root(), "w", NewNode::Dir);
    let f = mk(&lo, lo.root(), "f", NewNode::Reg);
    let _ = f;
    let d = mk(&lo, lo.root(), "d", NewNode::Dir);
    mk(&lo, d, "x", NewNode::Reg);
    mk(&lo, lo.root(), "g", NewNode::Reg);
    let wl = Layer::new(up.clone(), w);
    let o = OvlFs::new_rw(vec![layer(&up), layer(&lo)], false, cx(), wl).unwrap_or_else(|e| panic!("new_rw {:?}", e));
    (up, lo, o)
}

#[test]
fn copy_up_on_write_open() {
    let (up, _lo, o) = setup();
    let e = lk(&o, o.root(), "f").unwrap();
    assert!(up.lookup(up.root(), b"f", &cx()).is_err());
    let (fh, _) = o.open(e.ino, 1, &cx()).unwrap();
    o.release(e.ino, fh);
    assert!(up.lookup(up.root(), b"f", &cx()).is_ok());
    assert_eq!(lk(&o, o.root(), "f").unwrap().ino, e.ino);
    // workdir is clean after publish
    let w = up.lookup(up.root(), b"w", &cx()).unwrap().ino;
    let wk = up.lookup(w, b"work", &cx()).unwrap().ino;
    let mut n = Names(vec![]);
    up.readdir(wk, 0, false, &mut n).unwrap();
    assert!(n.0.iter().all(|x| x == "." || x == ".."), "{:?}", n.0);
}

#[test]
fn unlink_whiteout_and_recreate() {
    let (up, _lo, o) = setup();
    o.unlink(o.root(), b"g", false, &cx()).unwrap();
    assert_eq!(lk(&o, o.root(), "g").err(), Some(ENOENT));
    let wh = up.lookup(up.root(), b"g", &cx()).unwrap();
    assert_eq!(wh.attr.kind(), S_IFCHR);
    assert!(!ls(&o, o.root()).contains(&"g".to_string()));
    o.create(o.root(), b"g", NewNode::Reg, 0o644, &cx()).unwrap();
    assert_eq!(lk(&o, o.root(), "g").unwrap().attr.kind(), S_IFREG);
}

#[test]
fn rmdir_mkdir_opaque_and_exdev() {
    let (up, _lo, o) = setup();
    let d = lk(&o, o.root(), "d").unwrap();
    assert_eq!(o.unlink(o.root(), b"d", true, &cx()), Err(ENOTEMPTY));
    o.unlink(d.ino, b"x", false, &cx()).unwrap();
    o.unlink(o.root(), b"d", true, &cx()).unwrap();
    assert_eq!(lk(&o, o.root(), "d").err(), Some(ENOENT));
    o.create(o.root(), b"d", NewNode::Dir, 0o755, &cx()).unwrap();
    let d2 = lk(&o, o.root(), "d").unwrap();
    assert_eq!(ls(&o, d2.ino), vec![".", ".."]);
    let ud = up.lookup(up.root(), b"d", &cx()).unwrap();
    let mut v = Vec::new();
    assert!(up.xattr_get(ud.ino, XattrNs::Trusted, b"overlay.opaque", &mut v).is_ok());
    // a lower directory cannot be renamed (EXDEV), a pure upper one can
    let (_up, _lo, o) = setup();
    assert_eq!(o.rename(o.root(), b"d", o.root(), b"d2", RenameFlags(0), &cx()), Err(EXDEV));
    o.create(o.root(), b"nd", NewNode::Dir, 0o755, &cx()).unwrap();
    o.rename(o.root(), b"nd", o.root(), b"nd2", RenameFlags(0), &cx()).unwrap();
    assert!(lk(&o, o.root(), "nd2").is_ok());
    assert_eq!(lk(&o, o.root(), "nd").err(), Some(ENOENT));
}

#[test]
fn rename_file_leaves_whiteout_and_setattr_copies_up() {
    let (up, _lo, o) = setup();
    o.rename(o.root(), b"f", o.root(), b"f2", RenameFlags(0), &cx()).unwrap();
    assert_eq!(lk(&o, o.root(), "f").err(), Some(ENOENT));
    let e = lk(&o, o.root(), "f2").unwrap();
    assert_eq!(up.lookup(up.root(), b"f", &cx()).unwrap().attr.kind(), S_IFCHR);
    let a = o.setattr(e.ino, &SetAttr { mask: sa::MODE, mode: 0o600, ..SetAttr::default() }, &cx()).unwrap();
    assert_eq!(a.mode & 0o7777, 0o600);
}

#[test]
fn xattr_whiteouts_in_an_x_dir_hide_lower_names() {
    // upper dir `d` (opaque=x) holds a zero-size file with overlay.whiteout for "x"; the lower `d/x` and `d/y` exist.
    let (up, lo) = (RamFs::new(), RamFs::new());
    let w = mk(&up, up.root(), "w", NewNode::Dir);
    let ld = mk(&lo, lo.root(), "d", NewNode::Dir);
    mk(&lo, ld, "x", NewNode::Reg);
    mk(&lo, ld, "y", NewNode::Reg);
    let ud = mk(&up, up.root(), "d", NewNode::Dir);
    let wh = mk(&up, ud, "x", NewNode::Reg);
    up.xattr_set(wh, XattrNs::Trusted, b"overlay.whiteout", b"", 0).unwrap();
    let plain = mk(&up, ud, "z", NewNode::Reg); // no xattr: stays visible
    let _ = plain;
    let wl = Layer::new(up.clone(), w);
    let o = OvlFs::new_rw(vec![layer(&up), layer(&lo)], false, cx(), wl).unwrap();
    let d = lk(&o, o.root(), "d").unwrap();
    // without the `x` marker the file is an ordinary file
    assert_eq!(lk(&o, d.ino, "x").unwrap().attr.kind(), S_IFREG);
    up.xattr_set(ud, XattrNs::Trusted, b"overlay.opaque", b"x", 0).unwrap();
    let o = OvlFs::new_rw(vec![layer(&up), layer(&lo)], false, cx(), Layer::new(up.clone(), w)).unwrap();
    let d = lk(&o, o.root(), "d").unwrap();
    assert_eq!(lk(&o, d.ino, "x").err(), Some(ENOENT));
    assert!(lk(&o, d.ino, "z").is_ok());
    assert_eq!(lk(&o, d.ino, "y").err(), Some(ENOENT), "opaque dir hides lower names");
    let names = ls(&o, d.ino);
    assert!(!names.contains(&"x".to_string()) && names.contains(&"z".to_string()), "{:?}", names);
}

#[test]
fn redirect_dir_rename_of_lower_dir() {
    let (up, _lo, o) = setup();
    o.set_redirect(true, true);
    let d = lk(&o, o.root(), "d").unwrap();
    let p = o.create(o.root(), b"p", NewNode::Dir, 0o755, &cx()).unwrap();
    o.rename(o.root(), b"d", p.ino, b"d3", RenameFlags(0), &cx()).unwrap();
    assert_eq!(lk(&o, o.root(), "d").err(), Some(ENOENT));
    let n = lk(&o, p.ino, "d3").unwrap();
    assert_eq!(n.ino, d.ino);
    assert_eq!(ls(&o, n.ino), vec![".", "..", "x"]);
    let pu = up.lookup(up.root(), b"p", &cx()).unwrap();
    let ud = up.lookup(pu.ino, b"d3", &cx()).unwrap();
    let mut v = Vec::new();
    up.xattr_get(ud.ino, XattrNs::Trusted, b"overlay.redirect", &mut v).unwrap();
    assert_eq!(v, b"/d");
    // a second rename keeps the original path; a file written through the new name lands in the upper dir
    o.rename(p.ino, b"d3", o.root(), b"d4", RenameFlags(0), &cx()).unwrap();
    let n4 = lk(&o, o.root(), "d4").unwrap();
    o.create(n4.ino, b"y", NewNode::Reg, 0o644, &cx()).unwrap();
    assert_eq!(ls(&o, n4.ino), vec![".", "..", "x", "y"]);
    let mut v = Vec::new();
    let ud4 = up.lookup(up.root(), b"d4", &cx()).unwrap();
    up.xattr_get(ud4.ino, XattrNs::Trusted, b"overlay.redirect", &mut v).unwrap();
    assert_eq!(v, b"/d");
    // rename back over the whited-out original name
    o.rename(o.root(), b"d4", o.root(), b"d", RenameFlags(0), &cx()).unwrap();
    assert_eq!(ls(&o, lk(&o, o.root(), "d").unwrap().ino), vec![".", "..", "x", "y"]);
    // off: EXDEV again
    let (_u2, _l2, o2) = setup();
    o2.set_redirect(false, true);
    assert_eq!(o2.rename(o2.root(), b"d", o2.root(), b"d2", RenameFlags(0), &cx()), Err(EXDEV));
}

/// What the overlay changes below the upper fs's dentry cache is reported to it: the `work` directory made at mount, a
/// stale workdir entry removed at mount, and the names inside a removed directory. An unreported one leaves a dentry
/// that a later directory with the same (recycled) inode number inherits.
#[test]
fn namespace_changes_are_notified() {
    let seen: Arc<std::sync::Mutex<Vec<(u64, Option<Vec<u8>>)>>> = Arc::default();
    let has = |i: Ino, n: Option<&str>| seen.lock().unwrap().contains(&(i.0, n.map(|s| s.as_bytes().to_vec())));
    let (up, lo) = (RamFs::new(), RamFs::new());
    let w = mk(&up, up.root(), "w", NewNode::Dir);
    let d = mk(&lo, lo.root(), "d", NewNode::Dir);
    mk(&lo, d, "x", NewNode::Reg);
    let mount = || {
        let mut u = layer(&up);
        let s = seen.clone();
        u.notify = Some(Arc::new(move |i, n: Option<&[u8]>| s.lock().unwrap().push((i, n.map(|n| n.to_vec())))));
        OvlFs::new_rw(vec![u, layer(&lo)], false, cx(), Layer::new(up.clone(), w)).unwrap_or_else(|e| panic!("new_rw {:?}", e))
    };
    let o = mount();
    assert!(has(w, Some("work")) && has(w, None));
    // rmdir of a merged directory: its upper half still holds the whiteout of `x`
    let od = lk(&o, o.root(), "d").unwrap();
    o.unlink(od.ino, b"x", false, &cx()).unwrap();
    let ud = up.lookup(up.root(), b"d", &cx()).unwrap().ino;
    seen.lock().unwrap().clear();
    o.unlink(o.root(), b"d", true, &cx()).unwrap();
    assert!(has(ud, Some("x")) && has(ud, None));
    drop(o);
    let wk = up.lookup(w, b"work", &cx()).unwrap().ino;
    mk(&up, wk, "#dead", NewNode::Reg);
    let _o = mount();
    assert!(up.lookup(wk, b"#dead", &cx()).is_err() && has(wk, Some("#dead")));
}

/// A directory made on a recycled upper inode number does not inherit the merge stack of the number's previous owner.
#[test]
fn recycled_upper_ino_is_a_new_node() {
    let (up, lo, o) = setup();
    let d = lk(&o, o.root(), "d").unwrap().ino;
    o.create(d, b"y", NewNode::Reg, 0o644, &cx()).unwrap(); // `d` is copied up
    drop(o);
    let w = up.lookup(up.root(), b"w", &cx()).unwrap().ino;
    let o = OvlFs::new_rw(vec![layer(&up), layer(&lo)], false, cx(), Layer::new(up.clone(), w)).unwrap_or_else(|e| panic!("new_rw {:?}", e));
    let d = lk(&o, o.root(), "d").unwrap().ino;
    let ud = up.lookup(up.root(), b"d", &cx()).unwrap().ino;
    assert_eq!(ls(&o, d), [".", "..", "x", "y"]);
    o.unlink(d, b"x", false, &cx()).unwrap();
    o.unlink(d, b"y", false, &cx()).unwrap();
    o.unlink(o.root(), b"d", true, &cx()).unwrap();
    assert!(up.getattr(ud).is_err());
    let next = up.set_next_ino(ud.0);
    let e = o.create(o.root(), b"e", NewNode::Dir, 0o755, &cx()).unwrap().ino;
    up.set_next_ino(next);
    assert_eq!(up.lookup(up.root(), b"e", &cx()).unwrap().ino, ud);
    assert_eq!(ls(&o, e), [".", ".."]);
    assert_eq!(lk(&o, e, "x").err(), Some(ENOENT));
}

/// Calls that carry no `Cx` run inside `Layer::run_as`: those that change something always, the reading ones when the file
/// system asks for it.
#[test]
fn calls_without_a_context_run_as_the_mounter() {
    for always in [false, true] {
        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let runs = || n.swap(0, std::sync::atomic::Ordering::Relaxed);
        let (up, lo) = (RamFs::new(), RamFs::new());
        let w = mk(&up, up.root(), "w", NewNode::Dir);
        mk(&lo, lo.root(), "f", NewNode::Reg);
        let with = |fs: &Arc<RamFs>| {
            let c = n.clone();
            let mut l = layer(fs);
            l.run_as = Some(fscore::stack::RunAs { always, run: Arc::new(move |f| { c.fetch_add(1, std::sync::atomic::Ordering::Relaxed); f() }) });
            l
        };
        let mut wl = with(&up);
        wl.root = w;
        let o = OvlFs::new_rw(vec![with(&up), with(&lo)], false, cx(), wl).unwrap_or_else(|e| panic!("new_rw {:?}", e));
        let f = lk(&o, o.root(), "f").unwrap().ino;
        runs();
        o.getattr(f).unwrap();
        ls(&o, o.root());
        assert_eq!(runs() > 0, always);
        o.xattr_set(f, XattrNs::User, b"a", b"1", 0).unwrap();
        assert!(runs() > 0);
        o.xattr_remove(f, XattrNs::User, b"a").unwrap();
        assert!(runs() > 0);
    }
}

/// A mounter without CAP_CHOWN: new objects are the caller's from the start, a copy-up of somebody else's file fails and leaves
/// nothing, one of its own file works. With the capability the copy keeps owner and setid bits.
#[test]
fn owners_without_cap_chown() {
    for caps in [0, u64::MAX] {
        let (up, lo) = (RamFs::new(), RamFs::new());
        let w = mk(&up, up.root(), "w", NewNode::Dir);
        for (n, uid) in [("theirs", 7), ("own", 1000)] {
            let i = mk(&lo, lo.root(), n, NewNode::Reg);
            lo.setattr(i, &SetAttr { mask: sa::UID | sa::GID | sa::MODE, uid, gid: uid, mode: 0o4755, ..SetAttr::default() }, &cx()).unwrap();
        }
        let me = Cx { caps, fsuid: 1000, fsgid: 1000, ..Cx::default() };
        let o = OvlFs::new_rw(vec![layer(&up), layer(&lo)], false, me, Layer::new(up.clone(), w)).unwrap_or_else(|e| panic!("new_rw {:?}", e));
        let e = o.create(o.root(), b"new", NewNode::Reg, 0o644, &Cx { fsuid: 1001, fsgid: 1002, ..Cx::default() }).unwrap();
        assert_eq!((e.attr.uid, e.attr.gid), (1001, 1002));
        let utimes = SetAttr { mask: sa::MTIME, mtime_ns: 5, ..SetAttr::default() };
        let (own, theirs) = (lk(&o, o.root(), "own").unwrap().ino, lk(&o, o.root(), "theirs").unwrap().ino);
        assert_eq!(o.setattr(own, &utimes, &cx()).map(|a| (a.uid, a.mode & 0o7777)), Ok((1000, 0o4755)));
        let r = o.setattr(theirs, &utimes, &cx()).map(|a| (a.uid, a.mode & 0o7777));
        if caps == 0 {
            assert_eq!(r, Err(EPERM));
            assert!(up.lookup(up.root(), b"theirs", &cx()).is_err());
        } else { assert_eq!(r, Ok((7, 0o4755))); }
    }
}
