use std::sync::Arc;
use fscore::stack::Layer;
use fscore::testfs::RamFs;
use fscore::*;
use overlay_server::OvlFs;
use std::sync::atomic::Ordering;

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
    // The mark says that there may be such whiteouts, not that the directory is opaque (Linux 6.8).
    assert!(lk(&o, d.ino, "y").is_ok(), "the directory is merged");
    assert_eq!(ls(&o, d.ino), [".", "..", "y", "z"]);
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
            lo.setattr(i, &SetAttr { mask: sa::UID | sa::GID, uid, gid: uid, ..SetAttr::default() }, &cx()).unwrap();
            lo.setattr(i, &SetAttr { mask: sa::MODE, mode: 0o4755, ..SetAttr::default() }, &cx()).unwrap(); // (a chown takes the set-id bits)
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

fn put(fs: &Arc<RamFs>, i: Ino, s: &[u8]) { let (fh, _) = fs.open(i, 1, &cx()).unwrap(); fs.write_file(i, fh, 0, s.as_ptr(), s.len(), &cx()).unwrap(); fs.release(i, fh); }
fn get(o: &dyn FileOps, i: Ino) -> Vec<u8> { let mut b = vec![0u8; 64]; let n = o.read_user(i, 0, b.as_mut_ptr(), 64).unwrap(); b.truncate(n); b }
fn is_meta(up: &Arc<RamFs>, dir: Ino, n: &str) -> bool {
    let i = up.lookup(dir, n.as_bytes(), &cx()).unwrap().ino;
    up.xattr_get(i, XattrNs::Trusted, b"overlay.metacopy", &mut Vec::new()).is_ok()
}
fn chmod(o: &OvlFs, i: Ino, mode: u32) { o.setattr(i, &SetAttr { mask: sa::MODE, mode, ..SetAttr::default() }, &cx()).unwrap(); }
fn meta_setup() -> (Arc<RamFs>, Arc<RamFs>, Arc<OvlFs>) {
    let (up, lo, o) = setup();
    put(&lo, lo.lookup(lo.root(), b"f", &cx()).unwrap().ino, b"lower-data");
    o.set_metacopy(true);
    o.set_redirect(true, true);
    (up, lo, o)
}
fn again(up: &Arc<RamFs>, lo: &Arc<RamFs>) -> R<Arc<OvlFs>> {
    let w = up.lookup(up.root(), b"w", &cx()).unwrap().ino;
    OvlFs::new_rw(vec![layer(up), layer(lo)], false, cx(), Layer::new(up.clone(), w))
}

/// `metacopy=on`: a chmod copies no data, reads still show it, a later write open completes the file.
#[test]
fn metacopy_chmod_then_write() {
    let (up, lo, o) = meta_setup();
    let f = lk(&o, o.root(), "f").unwrap().ino;
    chmod(&o, f, 0o600);
    let u = up.lookup(up.root(), b"f", &cx()).unwrap();
    assert!(is_meta(&up, up.root(), "f") && u.attr.size == 10);
    assert_eq!(get(&*up, u.ino), vec![0u8; 10], "no data was copied");
    let a = o.getattr(f).unwrap();
    assert_eq!((a.mode & 0o7777, a.size), (0o600, 10));
    assert_eq!(get(&*o, f), b"lower-data");
    let (fh, _) = o.open(f, 0, &cx()).unwrap();
    let mut b = [0u8; 10];
    assert_eq!(o.read_file(f, fh, 0, b.as_mut_ptr(), 10, &cx()).unwrap(), 10);
    o.release(f, fh);
    assert_eq!(&b, b"lower-data");
    let (fh, _) = o.open(f, 1, &cx()).unwrap();
    o.write_file(f, fh, 0, b"UPPER".as_ptr(), 5, &cx()).unwrap();
    o.release(f, fh);
    assert!(!is_meta(&up, up.root(), "f"));
    assert_eq!(get(&*o, f), b"UPPER-data");
    assert_eq!(get(&*lo, lo.lookup(lo.root(), b"f", &cx()).unwrap().ino), b"lower-data");
}

/// The next mount finds the data again; without `metacopy=on` it refuses the file instead of showing zeros; EIO without the data.
#[test]
fn metacopy_survives_a_remount() {
    let (up, lo, o) = meta_setup();
    chmod(&o, lk(&o, o.root(), "f").unwrap().ino, 0o600);
    drop(o);
    let o = again(&up, &lo).unwrap();
    assert_eq!(lk(&o, o.root(), "f").err(), Some(EPERM));
    o.set_metacopy(true);
    let f = lk(&o, o.root(), "f").unwrap().ino;
    assert_eq!(get(&*o, f), b"lower-data");
    drop(o);
    lo.unlink(lo.root(), b"f", false, &cx()).unwrap();
    let o = again(&up, &lo).unwrap();
    o.set_metacopy(true);
    assert_eq!(lk(&o, o.root(), "f").err(), Some(EIO));
}

/// Rename and link complete the data first; truncating to nothing needs none and leaves an ordinary file.
#[test]
fn metacopy_rename_link_truncate() {
    let (up, lo, o) = meta_setup();
    let f = lk(&o, o.root(), "f").unwrap().ino;
    chmod(&o, f, 0o600);
    o.rename(o.root(), b"f", o.root(), b"f2", RenameFlags(0), &cx()).unwrap();
    assert!(!is_meta(&up, up.root(), "f2"));
    assert_eq!(get(&*o, lk(&o, o.root(), "f2").unwrap().ino), b"lower-data");
    let (up, _lo, o) = meta_setup();
    let f = lk(&o, o.root(), "f").unwrap().ino;
    chmod(&o, f, 0o600);
    o.link(f, o.root(), b"l", &cx()).unwrap();
    assert!(!is_meta(&up, up.root(), "l"));
    assert_eq!(get(&*o, f), b"lower-data");
    let (up, _lo, o) = meta_setup();
    let f = lk(&o, o.root(), "f").unwrap().ino;
    chmod(&o, f, 0o600);
    o.setattr(f, &SetAttr { mask: sa::SIZE, size: 0, ..SetAttr::default() }, &cx()).unwrap();
    assert!(!is_meta(&up, up.root(), "f"));
    assert_eq!(get(&*o, f), b"");
    let _ = lo;
}

/// A redirect on a metadata-only file (written by Linux on rename) names its data.
#[test]
fn metacopy_follows_a_file_redirect() {
    let (up, lo) = (RamFs::new(), RamFs::new());
    let w = mk(&up, up.root(), "w", NewNode::Dir);
    let d = mk(&lo, lo.root(), "d", NewNode::Dir);
    put(&lo, mk(&lo, d, "orig", NewNode::Reg), b"abc");
    for (n, r) in [("abs", &b"/d/orig"[..]), ("gone", b"/d/none")] {
        let i = mk(&up, up.root(), n, NewNode::Reg);
        up.setattr(i, &SetAttr { mask: sa::SIZE, size: 3, ..SetAttr::default() }, &cx()).unwrap();
        up.xattr_set(i, XattrNs::Trusted, b"overlay.metacopy", b"", 0).unwrap();
        up.xattr_set(i, XattrNs::Trusted, b"overlay.redirect", r, 0).unwrap();
    }
    let o = OvlFs::new_rw(vec![layer(&up), layer(&lo)], false, cx(), Layer::new(up.clone(), w)).unwrap();
    o.set_metacopy(true);
    assert_eq!(get(&*o, lk(&o, o.root(), "abs").unwrap().ino), b"abc");
    assert_eq!(lk(&o, o.root(), "gone").err(), Some(EIO));
}

/// Without `metacopy=on` a chmod copies the data as before.
#[test]
fn no_metacopy_by_default() {
    let (up, lo, o) = setup();
    put(&lo, lo.lookup(lo.root(), b"f", &cx()).unwrap().ino, b"lower-data");
    chmod(&o, lk(&o, o.root(), "f").unwrap().ino, 0o600);
    assert!(!is_meta(&up, up.root(), "f"));
    assert_eq!(get(&*up, up.lookup(up.root(), b"f", &cx()).unwrap().ino), b"lower-data");
}

/// `volatile` marks the workdir; no later mount takes it over until the mark is removed.
#[test]
fn volatile_marks_the_workdir() {
    let (up, lo, o) = setup();
    o.set_volatile().unwrap();
    let f = lk(&o, o.root(), "f").unwrap().ino;
    let (fh, _) = o.open(f, 1, &cx()).unwrap();
    o.fsync(f, fh, false).unwrap();
    o.release(f, fh);
    drop(o);
    assert_eq!(again(&up, &lo).err(), Some(EINVAL));
    let w = up.lookup(up.root(), b"w", &cx()).unwrap().ino;
    let wk = up.lookup(w, b"work", &cx()).unwrap().ino;
    let i = up.lookup(wk, b"incompat", &cx()).unwrap().ino;
    let v = up.lookup(i, b"volatile", &cx()).unwrap().ino;
    up.unlink(v, b"dirty", false, &cx()).unwrap();
    up.unlink(i, b"volatile", true, &cx()).unwrap();
    // an empty `incompat` is no objection
    assert!(again(&up, &lo).is_ok());
}

/// A mark that cannot be made in full is taken back: the next mount is not refused for a mount that never was.
#[test]
fn volatile_failure_leaves_no_mark() {
    for n in 1..=3 {
        let (up, lo, o) = setup();
        up.probe.create_full.store(n, Ordering::Relaxed);
        assert_eq!(o.set_volatile(), Err(ENOSPC));
        drop(o);
        assert!(again(&up, &lo).is_ok(), "create {n}");
    }
}

/// The mount could not be attached: the mark goes, whatever else is in the workdir stays.
#[test]
fn volatile_mark_of_a_mount_never_attached() {
    let (up, lo, o) = setup();
    o.set_volatile().unwrap();
    drop(o);
    let w = up.lookup(up.root(), b"w", &cx()).unwrap().ino;
    overlay_server::unmark_volatile(&Layer::new(up.clone(), w), &cx());
    let work = up.lookup(w, b"work", &cx()).unwrap().ino;
    assert_eq!(up.lookup(work, b"incompat", &cx()).err(), Some(ENOENT));
    let o = again(&up, &lo).unwrap();
    // Without a mark there is nothing to do.
    overlay_server::unmark_volatile(&Layer::new(up.clone(), w), &cx());
    assert!(lk(&o, o.root(), "f").is_ok());
}

/// Only "no such xattr" and "no xattrs here" say that a file is complete.
#[test]
fn metacopy_xattr_errors_are_reported() {
    let (up, lo, o) = meta_setup();
    chmod(&o, lk(&o, o.root(), "f").unwrap().ino, 0o600);
    drop(o);
    for (err, want) in [(EIO, Some(EIO)), (Errno(4), Some(Errno(4))), (EACCES, Some(EACCES)), (EOPNOTSUPP, None), (ENODATA, None)] {
        let o = again(&up, &lo).unwrap();
        o.set_metacopy(true);
        up.probe.xattr_err.store(err.0, Ordering::Relaxed);
        assert_eq!(lk(&o, o.root(), "f").err(), want);
        up.probe.xattr_err.store(0, Ordering::Relaxed);
    }
    let o = again(&up, &lo).unwrap();
    o.set_metacopy(true);
    assert_eq!(get(&*o, lk(&o, o.root(), "f").unwrap().ino), b"lower-data");
}

/// A reader finds the data while a file whose top copy is a lower metadata-only one gets a full copy.
#[test]
fn metacopy_read_during_a_full_copy() {
    let (up, mid, lo) = (RamFs::new(), RamFs::new(), RamFs::new());
    let w = mk(&up, up.root(), "w", NewNode::Dir);
    let o = {
        for i in 0..400 {
            let n = format!("f{i}");
            put(&lo, mk(&lo, lo.root(), &n, NewNode::Reg), b"lower-data");
            let s = mk(&mid, mid.root(), &n, NewNode::Reg);
            mid.setattr(s, &SetAttr { mask: sa::SIZE, size: 10, ..SetAttr::default() }, &cx()).unwrap();
            mid.xattr_set(s, XattrNs::Trusted, b"overlay.metacopy", b"", 0).unwrap();
        }
        OvlFs::new_rw(vec![layer(&up), layer(&mid), layer(&lo)], false, cx(), Layer::new(up.clone(), w)).unwrap()
    };
    o.set_metacopy(true);
    for i in 0..400 {
        let f = lk(&o, o.root(), &format!("f{i}")).unwrap().ino;
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| { while !done.load(Ordering::Acquire) { assert_eq!(get(&*o, f), b"lower-data"); } });
            let (fh, _) = o.open(f, 1, &cx()).unwrap();
            o.release(f, fh);
            done.store(true, Ordering::Release);
        });
        assert_eq!(get(&*o, f), b"lower-data");
    }
}

/// Removes `old` of `fs`'s root directly and makes `new` with its inode number and other data.
fn reuse(fs: &Arc<RamFs>, old: &str, new: &str) {
    let real = fs.lookup(fs.root(), old.as_bytes(), &cx()).unwrap().ino;
    fs.unlink(fs.root(), old.as_bytes(), false, &cx()).unwrap();
    let next = fs.set_next_ino(real.0);
    assert_eq!(mk(fs, fs.root(), new, NewNode::Reg), real);
    fs.set_next_ino(next);
    put(fs, real, b"other-data");
}

/// After a remount the top copy and its data below are two objects with a generation each: open, map and write go on.
#[test]
fn metacopy_remount_open_write() {
    let (up, lo, o) = meta_setup();
    chmod(&o, lk(&o, o.root(), "f").unwrap().ino, 0o600);
    drop(o);
    let gen = |fs: &Arc<RamFs>| fs.lookup(fs.root(), b"f", &cx()).unwrap().attr.gen;
    assert_ne!(gen(&up), gen(&lo));
    let o = again(&up, &lo).unwrap();
    o.set_metacopy(true);
    let f = lk(&o, o.root(), "f").unwrap().ino;
    assert_eq!(lk(&o, o.root(), "f").unwrap().ino, f);
    let (r, _) = o.open(f, 0, &cx()).unwrap();
    let (w, _) = o.open(f, 1, &cx()).unwrap();
    assert!(!is_meta(&up, up.root(), "f"));
    o.write_file(f, w, 0, b"UPPER".as_ptr(), 5, &cx()).unwrap();
    let mut b = [0u8; 10];
    assert_eq!(o.read_file(f, r, 0, b.as_mut_ptr(), 10, &cx()).unwrap(), 10);
    assert_eq!(&b, b"UPPER-data");
    o.release(f, r);
    o.release(f, w);
}

/// The data below a metadata-only copy is another file's by now: neither read nor copied, and a new lookup looks again.
#[test]
fn metacopy_data_with_a_reused_number() {
    let (up, lo, o) = meta_setup();
    let f = lk(&o, o.root(), "f").unwrap().ino;
    chmod(&o, f, 0o600);
    assert_eq!(get(&*o, f), b"lower-data");
    reuse(&lo, "f", "other");
    assert_eq!(o.open(f, 0, &cx()).err(), Some(ESTALE));
    assert_eq!(o.open(f, 1, &cx()).err(), Some(ESTALE));
    assert_eq!(o.link(f, o.root(), b"l", &cx()).err(), Some(ESTALE));
    assert!(is_meta(&up, up.root(), "f"));
    assert_eq!(lk(&o, o.root(), "f").err(), Some(EIO));
    lo.rename(lo.root(), b"other", lo.root(), b"f", RenameFlags(0), &cx()).unwrap();
    let f = lk(&o, o.root(), "f").unwrap().ino;
    assert_eq!(get(&*o, f), b"other-data");
    let (fh, _) = o.open(f, 1, &cx()).unwrap();
    o.release(f, fh);
    assert!(!is_meta(&up, up.root(), "f"));
    assert_eq!(get(&*o, f), b"other-data");
}

/// A lower metadata-only file and its data are both checked when the file is copied up.
#[test]
fn metacopy_checks_both_lower_objects() {
    for what in ["none", "data", "stub"] {
        let (up, mid, lo) = (RamFs::new(), RamFs::new(), RamFs::new());
        let w = mk(&up, up.root(), "w", NewNode::Dir);
        for n in ["x", "y", "z"] { mk(&lo, lo.root(), n, NewNode::Reg); }
        put(&lo, mk(&lo, lo.root(), "f", NewNode::Reg), b"lower-data");
        let s = mk(&mid, mid.root(), "f", NewNode::Reg);
        mid.setattr(s, &SetAttr { mask: sa::SIZE, size: 10, ..SetAttr::default() }, &cx()).unwrap();
        mid.xattr_set(s, XattrNs::Trusted, b"overlay.metacopy", b"", 0).unwrap();
        let o = OvlFs::new_rw(vec![layer(&up), layer(&mid), layer(&lo)], false, cx(), Layer::new(up.clone(), w)).unwrap();
        o.set_metacopy(true);
        let f = lk(&o, o.root(), "f").unwrap().ino;
        match what { "data" => reuse(&lo, "f", "other"), "stub" => reuse(&mid, "f", "other"), _ => {} }
        let want = if what == "none" { None } else { Some(ESTALE) };
        assert_eq!(o.open(f, 1, &cx()).map(|(h, _)| o.release(f, h)).err(), want, "{what}");
        assert_eq!(up.lookup(up.root(), b"f", &cx()).is_ok(), what == "none");
        if what == "none" { assert_eq!(get(&*o, f), b"lower-data"); }
    }
}

/// The caller of the opens below: uid 1000, or root.
struct Caller(u32);
impl fscore::serve::Host for Caller {
    fn cred(&self, _: u32) -> xattr::Cred { xattr::Cred::new(self.0, self.0) }
    fn cstr<'a>(&self, _: u64) -> &'a [u8] { b"" }
    fn put(&self, _: u64, _: &[u8]) -> bool { true }
    fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
    fn write_statfs(&self, _: u64, _: &StatFs) {}
    fn now_ns(&self) -> u64 { 0 }
    fn strict_links(&self) -> bool { false }
    fn redirect(&self, _: &[u8], _: &[u8]) {}
}

/// Truncating at the open asks for write permission in every access mode, before a file of the lower layer is copied up.
#[test]
fn truncating_open_needs_write_permission() {
    const O_TRUNC: u64 = 0o1000;
    let (up, lo, o) = setup();
    let f = lo.lookup(lo.root(), b"f", &cx()).unwrap().ino;
    lo.setattr(f, &SetAttr { mask: sa::SIZE, size: 5, ..SetAttr::default() }, &cx()).unwrap();
    let sv = fscore::serve::Serve::new(o, "/mnt");
    let open = |uid: u32, flags: u64| {
        let r = sv.open_direct(&Caller(uid), b"/mnt/f", flags, 1).expect("answered without the message path");
        if r >= 0 { sv.close_direct(r as u64); }
        r
    };
    for flags in [O_TRUNC, 1, 1 | O_TRUNC, 2, 2 | O_TRUNC, 3, 3 | O_TRUNC] {
        assert_eq!(open(1000, flags), -13, "flags {flags:o}");
        assert!(up.lookup(up.root(), b"f", &cx()).is_err(), "flags {flags:o}: copied up");
    }
    assert!(open(1000, 0) >= 0);
    assert_eq!(lo.getattr(f).unwrap().size, 5);
    // Who may write the file empties it, in the upper layer.
    assert!(open(0, O_TRUNC) >= 0);
    assert_eq!(up.lookup(up.root(), b"f", &cx()).unwrap().attr.size, 0);
    assert_eq!(lo.getattr(f).unwrap().size, 5);
}

/// The overlay hands on what the caller's rights were checked with: a file that was given away since is not changed.
#[test]
fn setattr_is_refused_when_the_file_changed() {
    let (up, _lo, o) = setup();
    let e = o.create(o.root(), b"n", NewNode::Reg, 0o755, &cx()).unwrap();
    let seen = o.getattr(e.ino).unwrap();
    let u = up.lookup(up.root(), b"n", &cx()).unwrap().ino;
    up.setattr(u, &SetAttr { mask: sa::UID, uid: 7, ..SetAttr::default() }, &cx()).unwrap();
    let s = SetAttr { mask: sa::MODE, mode: 0o4755, ..SetAttr::default() };
    assert_eq!(o.setattr(e.ino, &s.if_same(&seen), &cx()).unwrap_err(), EAGAIN);
    assert_eq!(up.getattr(u).unwrap().mode & 0o7777, 0o755);
    let now = o.getattr(e.ino).unwrap();
    assert_eq!(o.setattr(e.ino, &s.if_same(&now), &cx()).unwrap().mode & 0o7777, 0o4755);
}

const CAP: &[u8] = &[1, 0, 0, 2, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

#[test]
fn copy_up_keeps_owner_mode_and_capabilities() {
    let (up, lo, o) = setup();
    let f = lo.lookup(lo.root(), b"f", &cx()).unwrap().ino;
    lo.setattr(f, &SetAttr { mask: sa::UID | sa::GID, uid: 7, gid: 8, ..SetAttr::default() }, &cx()).unwrap();
    lo.setattr(f, &SetAttr { mask: sa::MODE, mode: 0o6755, ..SetAttr::default() }, &cx()).unwrap();
    lo.xattr_set(f, XattrNs::Security, b"capability", CAP, 0).unwrap();
    lo.xattr_set(f, XattrNs::User, b"note", b"n", 0).unwrap();
    let e = lk(&o, o.root(), "f").unwrap();
    o.setattr(e.ino, &SetAttr { mask: sa::MTIME, mtime_ns: 5, ..SetAttr::default() }, &cx()).unwrap();
    let u = up.lookup(up.root(), b"f", &cx()).unwrap();
    assert_eq!((u.attr.uid, u.attr.gid, u.attr.mode & 0o7777), (7, 8, 0o6755));
    for (ns, n, want) in [(XattrNs::Security, &b"capability"[..], CAP), (XattrNs::User, b"note", b"n")] {
        let mut v = Vec::new();
        up.xattr_get(u.ino, ns, n, &mut v).unwrap();
        assert_eq!(v, want);
    }
    // a chown through the overlay takes them, as on any file system
    o.setattr(e.ino, &SetAttr { mask: sa::UID, uid: 9, ..SetAttr::default() }, &cx()).unwrap();
    let u = up.lookup(up.root(), b"f", &cx()).unwrap();
    assert_eq!((u.attr.uid, u.attr.mode & 0o7777), (9, 0o755));
    assert_eq!(up.xattr_get(u.ino, XattrNs::Security, b"capability", &mut Vec::new()), Err(ENODATA));
}

/// The same by an open for writing, at once and when the metadata went first.
#[test]
fn a_write_open_keeps_owner_mode_and_capabilities() {
    for meta in [false, true] {
        let (up, lo, o) = meta_setup();
        o.set_metacopy(meta);
        let f = lo.lookup(lo.root(), b"f", &cx()).unwrap().ino;
        lo.setattr(f, &SetAttr { mask: sa::UID | sa::GID, uid: 7, gid: 8, ..SetAttr::default() }, &cx()).unwrap();
        lo.setattr(f, &SetAttr { mask: sa::MODE, mode: 0o6755, ..SetAttr::default() }, &cx()).unwrap();
        lo.xattr_set(f, XattrNs::Security, b"capability", CAP, 0).unwrap();
        let i = lk(&o, o.root(), "f").unwrap().ino;
        if meta {
            o.setattr(i, &SetAttr { mask: sa::MTIME, mtime_ns: 5, ..SetAttr::default() }, &cx()).unwrap();
            assert!(is_meta(&up, up.root(), "f"));
        }
        let (fh, _) = o.open(i, 1, &cx()).unwrap();
        o.release(i, fh);
        assert!(!is_meta(&up, up.root(), "f"));
        let u = up.lookup(up.root(), b"f", &cx()).unwrap();
        assert_eq!((u.attr.uid, u.attr.gid, u.attr.mode & 0o7777, u.attr.size), (7, 8, 0o6755, 10), "metacopy {meta}");
        let mut v = Vec::new();
        up.xattr_get(u.ino, XattrNs::Security, b"capability", &mut v).unwrap();
        assert_eq!(v, CAP, "metacopy {meta}");
        assert_eq!(get(&*up, u.ino), b"lower-data");
    }
}

#[test]
fn a_user_creates_a_set_id_file() {
    let (up, _lo, o) = setup();
    let user = Cx { fsuid: 7, fsgid: 8, ..cx() };
    for (n, k, mode) in [("a", NewNode::Reg, 0o4755), ("b", NewNode::Reg, 0o2755), ("c", NewNode::Fifo, 0o6711), ("d2", NewNode::Dir, 0o1755), ("e", NewNode::Reg, 0o640)] {
        let e = o.create(o.root(), n.as_bytes(), k, mode, &user).unwrap();
        assert_eq!((e.attr.uid, e.attr.gid, e.attr.mode & 0o7777), (7, 8, mode), "{n}");
        assert_eq!(up.lookup(up.root(), n.as_bytes(), &cx()).unwrap().attr.mode & 0o7777, mode, "{n}");
    }
}

/// A file that loses its name while it is open. An upper layer that finds files by path gives it a name in the workdir until the last
/// descriptor is closed, and no layer keeps the copy of a file without a name longer than that.
#[test]
fn an_open_file_without_a_name_is_in_the_workdir_until_it_is_closed() {
    let scraps = |up: &Arc<RamFs>, w: Ino| {
        let work = up.lookup(w, b"work", &cx()).unwrap().ino;
        let mut c = Names(vec![]);
        up.readdir(work, 0, false, &mut c).unwrap();
        c.0.iter().filter(|n| n.starts_with("#")).count()
    };
    for by_path in [false, true] {
        for replace in [false, true] {
            let (up, lo) = (RamFs::new(), RamFs::new());
            let w = mk(&up, up.root(), "w", NewNode::Dir);
            for n in ["low", "other"] { mk(&lo, lo.root(), n, NewNode::Reg); }
            mk(&up, up.root(), "new", NewNode::Reg);
            let mut ul = Layer::new(up.clone(), up.root()); ul.by_path = by_path;
            let mut wl = Layer::new(up.clone(), w); wl.by_path = by_path;
            let o = OvlFs::new_rw(vec![ul, Layer::new(lo.clone(), lo.root())], false, cx(), wl).unwrap();
            let r = o.root();
            let chmod = |i: Ino, m: u32| o.setattr(i, &SetAttr { mask: sa::MODE, mode: m, ..SetAttr::default() }, &cx());
            let remove = |n: &[u8]| if replace { o.rename(r, b"other", r, n, RenameFlags(0), &cx()) } else { o.unlink(r, n, false, &cx()) };
            // a file of the upper layer
            let i = o.lookup(r, b"new", &cx()).unwrap().ino;
            let (a, b) = (o.open(i, 0, &cx()).unwrap().0, o.open(i, 1, &cx()).unwrap().0);
            remove(b"new").unwrap();
            assert_eq!(scraps(&up, w), by_path as usize);
            if by_path { chmod(i, 0o600).unwrap(); assert_eq!((o.getattr(i).unwrap().nlink, o.getattr(i).unwrap().mode & 0o777), (0, 0o600)); }
            assert_eq!(o.link(i, r, b"again", &cx()).err(), Some(ENOENT));
            o.release(i, a);
            assert_eq!(scraps(&up, w), by_path as usize, "still open");
            o.release(i, b);
            assert_eq!(scraps(&up, w), 0);
            // a file of the lower layer, changed when it has no name any more
            let i = o.lookup(r, b"low", &cx()).unwrap().ino;
            let a = o.open(i, 0, &cx()).unwrap().0;
            o.unlink(r, b"low", false, &cx()).unwrap();
            assert_eq!(scraps(&up, w), 0);
            assert_eq!(chmod(i, 0o640).unwrap().mode & 0o777, 0o640);
            assert_eq!((scraps(&up, w), o.getattr(i).unwrap().nlink), (1, 0));
            assert_eq!(o.link(i, r, b"again", &cx()).err(), Some(ENOENT));
            o.release(i, a);
            assert_eq!(scraps(&up, w), 0);
        }
    }
}
