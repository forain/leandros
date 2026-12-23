//! Modes and ACLs of the objects an overlay makes.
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

/// A POSIX ACL as the xattr holds it: (tag, permissions, id).
fn acl(e: &[(u16, u16, u32)]) -> Vec<u8> {
    let mut v = 2u32.to_le_bytes().to_vec();
    for &(t, p, i) in e { v.extend(t.to_le_bytes()); v.extend(p.to_le_bytes()); v.extend(i.to_le_bytes()); }
    v
}
fn get_acl(o: &dyn InodeOps, i: Ino, which: &str) -> Option<Vec<u8>> {
    let mut v = Vec::new();
    o.xattr_get(i, XattrNs::System, format!("posix_acl_{which}").as_bytes(), &mut v).ok().map(|_| v)
}
const NOID: u32 = u32::MAX;

#[test]
fn a_new_object_has_the_mode_the_umask_leaves() {
    let (up, _lo, o) = setup();
    let d = lk(&o, o.root(), "d").unwrap().ino; // a directory of the lower layer
    for dir in [o.root(), d] {
        for (umask, file, sub) in [(0u32, 0o666, 0o777), (0o022, 0o644, 0o755), (0o077, 0o600, 0o700)] {
            let kinds = [("reg", NewNode::Reg, 0o666, file), ("fifo", NewNode::Fifo, 0o666, file), ("sock", NewNode::Sock, 0o666, file),
                         ("chr", NewNode::Chr(0x103), 0o666, file), ("dir", NewNode::Dir, 0o777, sub), ("sticky", NewNode::Dir, 0o1777, sub | 0o1000),
                         ("lnk", NewNode::Symlink(b"f"), 0o777, 0o777)];
            for (n, k, mode, want) in kinds {
                let name = format!("{n}{umask:o}");
                let e = o.create(dir, name.as_bytes(), k, xattr::pack_create_mode(mode, umask) as u32, &cx()).unwrap();
                assert_eq!(e.attr.mode & 0o7777, want, "{name}");
                assert_eq!(lk(&o, dir, &name).unwrap().attr.mode & 0o7777, want, "{name}");
                assert_eq!(get_acl(&*o, e.ino, "access"), None);
            }
        }
    }
    // in the upper layer too
    assert_eq!(up.lookup(up.root(), b"reg22", &cx()).unwrap().attr.mode & 0o7777, 0o644);
}

#[test]
fn a_default_acl_stands_in_for_the_umask() {
    let (up, lo, o) = setup();
    // user::rwx user:7:rwx group::r-x mask::rwx other::---
    let dacl = acl(&[(1, 7, NOID), (2, 7, 7), (4, 5, NOID), (0x10, 7, NOID), (0x20, 0, NOID)]);
    // one directory gets it through the overlay, one has it in the lower layer
    let r = o.create(o.root(), b"r", NewNode::Dir, 0o755, &cx()).unwrap().ino;
    o.xattr_set(r, XattrNs::System, b"posix_acl_default", &dacl, 0).unwrap();
    let ld = lo.lookup(lo.root(), b"d", &cx()).unwrap().ino;
    lo.xattr_set(ld, XattrNs::System, b"posix_acl_default", &dacl, 0).unwrap();
    let d = lk(&o, o.root(), "d").unwrap().ino;
    let packed = |m| xattr::pack_create_mode(m, 0o077) as u32;
    for dir in [r, d] {
        let f = o.create(dir, b"f", NewNode::Reg, packed(0o666), &cx()).unwrap();
        assert_eq!(f.attr.mode & 0o7777, 0o660);
        let want = acl(&[(1, 6, NOID), (2, 7, 7), (4, 5, NOID), (0x10, 6, NOID), (0x20, 0, NOID)]);
        assert_eq!(get_acl(&*o, f.ino, "access"), Some(want));
        assert_eq!(get_acl(&*o, f.ino, "default"), None);
        let s = o.create(dir, b"s", NewNode::Dir, packed(0o777), &cx()).unwrap();
        assert_eq!(s.attr.mode & 0o7777, 0o770);
        assert_eq!(get_acl(&*o, s.ino, "access"), Some(dacl.clone()));
        assert_eq!(get_acl(&*o, s.ino, "default"), Some(dacl.clone()));
        // and on to the next level; a symbolic link has none
        let g = o.create(s.ino, b"g", NewNode::Fifo, packed(0o600), &cx()).unwrap();
        assert_eq!(g.attr.mode & 0o7777, 0o600);
        assert!(get_acl(&*o, g.ino, "access").is_some());
        let l = o.create(dir, b"l", NewNode::Symlink(b"f"), packed(0o777), &cx()).unwrap();
        assert_eq!((l.attr.mode & 0o7777, get_acl(&*o, l.ino, "access")), (0o777, None));
    }
    // an ACL without named entries is only a mode
    let plain = acl(&[(1, 7, NOID), (4, 5, NOID), (0x20, 0, NOID)]);
    o.xattr_set(r, XattrNs::System, b"posix_acl_default", &plain, 0).unwrap();
    let e = o.create(r, b"p", NewNode::Reg, packed(0o666), &cx()).unwrap();
    assert_eq!((e.attr.mode & 0o7777, get_acl(&*o, e.ino, "access")), (0o640, None));
    // the ACLs are in the upper layer
    let ur = up.lookup(up.root(), b"r", &cx()).unwrap().ino;
    assert!(get_acl(&*up, up.lookup(ur, b"f", &cx()).unwrap().ino, "access").is_some());
}

#[test]
fn the_work_directory_has_no_acl() {
    let (up, lo) = (RamFs::new(), RamFs::new());
    let w = mk(&up, up.root(), "w", NewNode::Dir);
    let work = mk(&up, w, "work", NewNode::Dir);
    let a = acl(&[(1, 7, NOID), (2, 7, 7), (4, 7, NOID), (0x10, 7, NOID), (0x20, 7, NOID)]);
    for n in [&b"posix_acl_default"[..], b"posix_acl_access"] { up.xattr_set(work, XattrNs::System, n, &a, 0).unwrap(); }
    OvlFs::new_rw(vec![layer(&up), layer(&lo)], false, cx(), Layer::new(up.clone(), w)).unwrap_or_else(|e| panic!("new_rw {:?}", e));
    assert_eq!((get_acl(&*up, work, "default"), get_acl(&*up, work, "access")), (None, None));
}
