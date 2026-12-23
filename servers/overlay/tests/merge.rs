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
struct Names(Vec<(String, u64, DirKind, u64)>);
impl DirSink for Names {
    fn push(&mut self, name: &[u8], ino: Ino, kind: DirKind, next: u64, _p: Option<Entry>) -> bool {
        self.0.push((String::from_utf8_lossy(name).into(), ino.0, kind, next)); true
    }
}
fn ls(o: &OvlFs, d: Ino) -> Vec<String> {
    let mut n = Names(vec![]);
    o.readdir(d, 0, false, &mut n).unwrap();
    n.0.into_iter().map(|e| e.0).collect()
}
fn layer(fs: &Arc<RamFs>) -> Layer { Layer::new(fs.clone(), fs.root()) }
fn lk(o: &OvlFs, d: Ino, n: &str) -> R<Entry> { o.lookup(d, n.as_bytes(), &cx()) }

#[test]
fn merge_lookup_readdir() {
    let (up, l1, l2) = (RamFs::new(), RamFs::new(), RamFs::new());
    let (ur, r1, r2) = (up.root(), l1.root(), l2.root());
    mk(&l2, r2, "only2", NewNode::Reg);
    mk(&l2, r2, "shadow", NewNode::Reg);
    mk(&l1, r1, "shadow", NewNode::Dir); // type mismatch: l1 dir over l2 file? l1 is on top, so dir wins
    let d2 = mk(&l2, r2, "dir", NewNode::Dir);
    mk(&l2, d2, "c2", NewNode::Reg);
    let d1 = mk(&l1, r1, "dir", NewNode::Dir);
    mk(&l1, d1, "c1", NewNode::Reg);
    mk(&l2, r2, "gone", NewNode::Reg);
    mk(&up, ur, "gone", NewNode::Whiteout);
    mk(&up, ur, "upfile", NewNode::Reg);
    let od2 = mk(&l2, r2, "opq", NewNode::Dir);
    mk(&l2, od2, "hidden", NewNode::Reg);
    let od1 = mk(&l1, r1, "opq", NewNode::Dir);
    mk(&l1, od1, "shown", NewNode::Reg);
    l1.xattr_set(od1, XattrNs::Trusted, b"overlay.opaque", b"y", 0).unwrap();
    mk(&l2, r2, "wh_dir", NewNode::Dir);
    mk(&l1, r1, "wh_dir", NewNode::Whiteout);
    mk(&l2, r2, "filedir", NewNode::Dir); // upper file over lower dir
    mk(&up, ur, "filedir", NewNode::Reg);

    let o = OvlFs::new(vec![layer(&up), layer(&l1), layer(&l2)], true, false, cx()).unwrap();
    let root = o.root();
    let mut names = ls(&o, root);
    names.sort();
    assert_eq!(names, [".", "..", "dir", "filedir", "only2", "opq", "shadow", "upfile"]);
    assert_eq!(lk(&o, root, "gone").unwrap_err(), ENOENT);
    assert_eq!(lk(&o, root, "wh_dir").unwrap_err(), ENOENT);
    assert!(lk(&o, root, "only2").is_ok());
    // l1 dir shadows the l2 file
    assert_eq!(lk(&o, root, "shadow").unwrap().attr.kind(), S_IFDIR);
    // merged dir
    let d = lk(&o, root, "dir").unwrap();
    let mut dn = ls(&o, d.ino);
    dn.sort();
    assert_eq!(dn, [".", "..", "c1", "c2"]);
    assert!(lk(&o, d.ino, "c2").is_ok());
    // opaque cuts l2
    let q = lk(&o, root, "opq").unwrap();
    let mut qn = ls(&o, q.ino);
    qn.sort();
    assert_eq!(qn, [".", "..", "shown"]);
    assert_eq!(lk(&o, q.ino, "hidden").unwrap_err(), ENOENT);
    // file over dir
    assert_eq!(lk(&o, root, "filedir").unwrap().attr.kind(), S_IFREG);
    // d_ino == st_ino
    let mut n = Names(vec![]);
    o.readdir(root, 0, false, &mut n).unwrap();
    for (name, ino, kind, _) in &n.0 {
        if name == "." || name == ".." { continue; }
        let e = lk(&o, root, name).unwrap();
        assert_eq!(*ino, e.ino.0, "{name}");
        assert_eq!(*kind, DirKind::from_mode(e.attr.mode), "{name}");
    }
    // cookie resume
    let mut a = Names(vec![]);
    o.readdir(root, 0, false, &mut a).unwrap();
    let mid = a.0[3].3;
    let mut b = Names(vec![]);
    o.readdir(root, mid, false, &mut b).unwrap();
    assert_eq!(b.0.len(), a.0.len() - 4);
    // private xattrs
    assert_eq!(o.xattr_get(q.ino, XattrNs::Trusted, b"overlay.opaque", &mut vec![]).unwrap_err(), EOPNOTSUPP);
    let mut l = vec![];
    o.xattr_list(q.ino, &mut l).unwrap();
    assert!(l.is_empty());
    // writes
    assert_eq!(o.create(root, b"x", NewNode::Reg, 0o644, &cx()).unwrap_err(), EROFS);
    assert_eq!(o.unlink(root, b"only2", false, &cx()).unwrap_err(), EROFS);
}

#[test]
fn lower_only_ro() {
    let (l1, l2) = (RamFs::new(), RamFs::new());
    mk(&l1, l1.root(), "a", NewNode::Reg);
    mk(&l2, l2.root(), "b", NewNode::Reg);
    let o = OvlFs::new(vec![layer(&l1), layer(&l2)], false, true, cx()).unwrap();
    let mut n = ls(&o, o.root());
    n.sort();
    assert_eq!(n, [".", "..", "a", "b"]);
    assert_ne!(lk(&o, o.root(), "a").unwrap().ino, lk(&o, o.root(), "b").unwrap().ino); // tagged, distinct layers
}

/// `Serve` asks for access ACLs only where the file system says it has them.
#[test]
fn an_overlay_has_acls() {
    let (up, lo) = (RamFs::new(), RamFs::new());
    let w = mk(&up, up.root(), "w", NewNode::Dir);
    let f = mk(&lo, lo.root(), "f", NewNode::Reg);
    lo.xattr_set(f, XattrNs::System, b"posix_acl_access", b"value", 0).unwrap();
    let ro = OvlFs::new(vec![layer(&up), layer(&lo)], true, false, cx()).unwrap();
    let rw = OvlFs::new_rw(vec![layer(&up), layer(&lo)], false, cx(), Layer::new(up.clone(), w)).unwrap_or_else(|e| panic!("{e:?}"));
    for (o, ronly) in [(&*ro, true), (&*rw, false)] {
        let i = o.info().features;
        assert!(i.has(FsFeatures::ACL) && i.has(FsFeatures::XATTR) && i.has(FsFeatures::PCREAD));
        assert_eq!(i.has(FsFeatures::RDONLY), ronly);
        let e = lk(o, o.root(), "f").unwrap();
        assert_eq!(e.attr.attributes & ATTR_NO_ACL, 0);
        let mut v = vec![];
        o.xattr_get(e.ino, XattrNs::System, b"posix_acl_access", &mut v).unwrap();
        assert_eq!(v, b"value");
        // These layers are not served by a mount whose page cache could be read.
        o.set_layer_read(true);
        assert!(o.info().features.has(FsFeatures::PCREAD));
    }
}
