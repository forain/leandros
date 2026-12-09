//! Host conformance suite for the fscore traits. `run_all` takes any `Arc<dyn Fs>`
//! whose root is empty; later lanes call it on XfsFs, memfs, ...
use fscore::testfs::RamFs;
use fscore::*;
use std::sync::Arc;

struct Collect { v: Vec<(Vec<u8>, u64, u64)>, cap: usize }
impl DirSink for Collect {
    fn push(&mut self, name: &[u8], ino: Ino, _k: DirKind, next: u64, _e: Option<Entry>) -> bool {
        if self.v.len() >= self.cap { return false; }
        self.v.push((name.to_vec(), ino.0, next));
        true
    }
}

fn names(fs: &dyn Fs, d: Ino) -> Vec<Vec<u8>> {
    let mut all = Vec::new();
    let mut cookie = 0;
    loop {
        let mut c = Collect { v: vec![], cap: 1000 };
        fs.readdir(d, cookie, false, &mut c).unwrap();
        if c.v.is_empty() { break; }
        cookie = c.v.last().unwrap().2;
        all.extend(c.v.into_iter().map(|x| x.0));
    }
    all
}

pub fn run_all(fs: Arc<dyn Fs>) {
    let cx = Cx::root();
    let root = fs.root();
    let n = |s: &str| s.as_bytes().to_vec();

    // root getattr
    let ra = fs.getattr(root).unwrap();
    assert!(ra.is_dir() && ra.nlink >= 2);

    // lookup hit / ENOENT; create kinds
    assert_eq!(fs.lookup(root, b"nope", &cx).unwrap_err(), ENOENT);
    let f = fs.create(root, b"f", NewNode::Reg, 0o644, &cx).unwrap();
    assert_eq!(fs.lookup(root, b"f", &cx).unwrap().ino, f.ino);
    assert_eq!(f.attr.kind(), S_IFREG);
    assert_eq!(fs.create(root, b"f", NewNode::Reg, 0o644, &cx).unwrap_err(), EEXIST);
    let d = fs.create(root, b"d", NewNode::Dir, 0o755, &cx).unwrap();
    assert!(d.attr.is_dir());
    assert_eq!(fs.getattr(root).unwrap().nlink, ra.nlink + 1);
    let s = fs.create(root, b"s", NewNode::Symlink(b"/target"), 0o777, &cx).unwrap();
    assert_eq!(s.attr.kind(), S_IFLNK);
    assert_eq!(s.attr.size, 7);
    let mut out = Vec::new();
    fs.readlink(s.ino, &mut out).unwrap();
    assert_eq!(out, b"/target");
    assert_eq!(fs.readlink(f.ino, &mut out).unwrap_err(), EINVAL);
    let fifo = fs.create(root, b"fifo", NewNode::Fifo, 0o600, &cx).unwrap();
    assert_eq!(fifo.attr.kind(), S_IFIFO);
    let sock = fs.create(root, b"sock", NewNode::Sock, 0o600, &cx).unwrap();
    assert_eq!(sock.attr.kind(), S_IFSOCK);
    let chr = fs.create(root, b"chr", NewNode::Chr(0x0501), 0o600, &cx).unwrap();
    assert_eq!((chr.attr.kind(), chr.attr.rdev), (S_IFCHR, 0x0501));
    let blk = fs.create(root, b"blk", NewNode::Blk(0x0801), 0o600, &cx).unwrap();
    assert_eq!((blk.attr.kind(), blk.attr.rdev), (S_IFBLK, 0x0801));
    let wo = fs.create(root, b"wo", NewNode::Whiteout, 0, &cx).unwrap();
    assert_eq!((wo.attr.kind(), wo.attr.rdev), (S_IFCHR, 0));
    assert_eq!(fs.create(f.ino, b"x", NewNode::Reg, 0o644, &cx).unwrap_err(), ENOTDIR);

    // link / unlink / rmdir
    let l = fs.link(f.ino, root, b"f2", &cx).unwrap();
    assert_eq!(l.ino, f.ino);
    assert_eq!(fs.getattr(f.ino).unwrap().nlink, 2);
    assert_eq!(fs.link(d.ino, root, b"d2", &cx).unwrap_err(), EPERM);
    fs.unlink(root, b"f2", false, &cx).unwrap();
    assert_eq!(fs.getattr(f.ino).unwrap().nlink, 1);
    assert_eq!(fs.unlink(root, b"d", false, &cx).unwrap_err(), EISDIR);
    assert_eq!(fs.unlink(root, b"f", true, &cx).unwrap_err(), ENOTDIR);
    fs.create(d.ino, b"in", NewNode::Reg, 0o644, &cx).unwrap();
    assert_eq!(fs.unlink(root, b"d", true, &cx).unwrap_err(), ENOTEMPTY);
    fs.unlink(d.ino, b"in", false, &cx).unwrap();
    fs.unlink(root, b"d", true, &cx).unwrap();
    assert_eq!(fs.lookup(root, b"d", &cx).unwrap_err(), ENOENT);
    assert_eq!(fs.getattr(root).unwrap().nlink, ra.nlink);

    // rename: plain, NOREPLACE, EXCHANGE, over dir, WHITEOUT
    let a = fs.create(root, b"a", NewNode::Reg, 0o644, &cx).unwrap();
    let b = fs.create(root, b"b", NewNode::Reg, 0o644, &cx).unwrap();
    fs.rename(root, b"a", root, b"a1", RenameFlags(0), &cx).unwrap();
    assert_eq!(fs.lookup(root, b"a", &cx).unwrap_err(), ENOENT);
    assert_eq!(fs.lookup(root, b"a1", &cx).unwrap().ino, a.ino);
    assert_eq!(fs.rename(root, b"a1", root, b"b", RenameFlags(RenameFlags::NOREPLACE), &cx).unwrap_err(), EEXIST);
    fs.rename(root, b"a1", root, b"b", RenameFlags(RenameFlags::EXCHANGE), &cx).unwrap();
    assert_eq!(fs.lookup(root, b"a1", &cx).unwrap().ino, b.ino);
    assert_eq!(fs.lookup(root, b"b", &cx).unwrap().ino, a.ino);
    assert_eq!(fs.rename(root, b"a1", root, b"zz", RenameFlags(RenameFlags::EXCHANGE), &cx).unwrap_err(), ENOENT);
    fs.rename(root, b"a1", root, b"b", RenameFlags(0), &cx).unwrap(); // replaces a's old file
    assert_eq!(fs.lookup(root, b"b", &cx).unwrap().ino, b.ino);
    assert_eq!(fs.getattr(a.ino).unwrap_err(), ESTALE);
    let d1 = fs.create(root, b"d1", NewNode::Dir, 0o755, &cx).unwrap();
    let d2 = fs.create(root, b"d2", NewNode::Dir, 0o755, &cx).unwrap();
    fs.create(d2.ino, b"k", NewNode::Reg, 0o644, &cx).unwrap();
    assert_eq!(fs.rename(root, b"d1", root, b"d2", RenameFlags(0), &cx).unwrap_err(), ENOTEMPTY);
    fs.unlink(d2.ino, b"k", false, &cx).unwrap();
    fs.rename(root, b"d1", root, b"d2", RenameFlags(0), &cx).unwrap();
    assert_eq!(fs.lookup(root, b"d2", &cx).unwrap().ino, d1.ino);
    assert_eq!(fs.rename(root, b"b", root, b"d2", RenameFlags(0), &cx).unwrap_err(), EISDIR);
    assert_eq!(fs.rename(root, b"d2", d1.ino, b"sub", RenameFlags(0), &cx).unwrap_err(), EINVAL);
    fs.rename(root, b"b", root, b"w", RenameFlags(RenameFlags::WHITEOUT), &cx).unwrap();
    let wh = fs.lookup(root, b"b", &cx).unwrap();
    assert_eq!((wh.attr.kind(), wh.attr.rdev), (S_IFCHR, 0));
    fs.unlink(root, b"b", false, &cx).unwrap();
    fs.unlink(root, b"w", false, &cx).unwrap();
    fs.unlink(root, b"d2", true, &cx).unwrap();

    // setattr
    let t = fs.create(root, b"t", NewNode::Reg, 0o644, &cx).unwrap();
    let at = fs.setattr(t.ino, &SetAttr { mask: sa::SIZE | sa::MODE | sa::MTIME | sa::UID | sa::GID,
        size: 10_000, mode: 0o600, mtime_ns: 42, uid: 7, gid: 8, ..SetAttr::default() }, &cx).unwrap();
    assert_eq!((at.size, at.mode & 0o7777, at.mtime_ns, at.uid, at.gid), (10_000, 0o600, 42, 7, 8));
    assert_eq!(at.kind(), S_IFREG);
    assert_eq!(fs.setattr(root, &SetAttr { mask: sa::SIZE, ..SetAttr::default() }, &cx).unwrap_err(), EISDIR);
    assert!(at.ctime_ns >= t.attr.ctime_ns);

    // xattr
    let mut v = Vec::new();
    assert_eq!(fs.xattr_get(t.ino, XattrNs::User, b"a", &mut v).unwrap_err(), ENODATA);
    fs.xattr_set(t.ino, XattrNs::User, b"a", b"one", 0).unwrap();
    fs.xattr_set(t.ino, XattrNs::Trusted, b"b", b"", 0).unwrap();
    assert_eq!(fs.xattr_get(t.ino, XattrNs::User, b"a", &mut v).unwrap(), 3);
    assert_eq!(v, b"one");
    assert_eq!(fs.xattr_set(t.ino, XattrNs::User, b"a", b"x", 1).unwrap_err(), EEXIST);
    assert_eq!(fs.xattr_set(t.ino, XattrNs::User, b"zz", b"x", 2).unwrap_err(), ENODATA);
    assert_eq!(fs.xattr_set(t.ino, XattrNs::User, &vec![b'n'; 300], b"x", 0).unwrap_err(), ERANGE);
    let mut l = Vec::new();
    fs.xattr_list(t.ino, &mut l).unwrap();
    assert_eq!(l, b"user.a\0trusted.b\0");
    fs.xattr_remove(t.ino, XattrNs::User, b"a").unwrap();
    assert_eq!(fs.xattr_remove(t.ino, XattrNs::User, b"a").unwrap_err(), ENODATA);

    // iget / handles: ESTALE on gen mismatch and on a removed inode
    let h = fs.lookup(root, b"t", &cx).unwrap();
    assert_eq!(fs.iget(h.ino, h.gen).unwrap().size, 10_000);
    assert_eq!(fs.iget(h.ino, Gen(h.gen.0.wrapping_add(1))).unwrap_err(), ESTALE);
    fs.unlink(root, b"t", false, &cx).unwrap();
    assert_eq!(fs.iget(h.ino, h.gen).unwrap_err(), ESTALE);

    // readdir cookie resume across 3 calls of 1000 entries
    let big = fs.create(root, b"big", NewNode::Dir, 0o755, &cx).unwrap();
    for k in 0..2500 {
        fs.create(big.ino, format!("e{k:05}").as_bytes(), NewNode::Reg, 0o644, &cx).unwrap();
    }
    let mut cookie = 0;
    let mut got = Vec::new();
    for _ in 0..3 {
        let mut c = Collect { v: vec![], cap: 1000 };
        fs.readdir(big.ino, cookie, false, &mut c).unwrap();
        if let Some(last) = c.v.last() { cookie = last.2; }
        got.extend(c.v);
    }
    assert_eq!(got.len(), 2500);
    let mut u: Vec<_> = got.iter().map(|x| x.0.clone()).collect();
    u.sort(); u.dedup();
    assert_eq!(u.len(), 2500);
    // unlink during iteration keeps the cookie valid
    let mut c = Collect { v: vec![], cap: 10 };
    fs.readdir(big.ino, 0, true, &mut c).unwrap();
    let ck = c.v.last().unwrap().2;
    fs.unlink(big.ino, &c.v[0].0, false, &cx).unwrap();
    let mut c2 = Collect { v: vec![], cap: 5 };
    fs.readdir(big.ino, ck, false, &mut c2).unwrap();
    assert_eq!(c2.v.len(), 5);
    assert!(c2.v.iter().all(|x| !c.v.iter().any(|y| y.0 == x.0)));
    assert_eq!(names(&*fs, big.ino).len(), 2499);
    assert_eq!(fs.readdir(f.ino, 0, false, &mut Collect { v: vec![], cap: 1 }).unwrap_err(), ENOTDIR);

    // long name
    assert_eq!(fs.create(root, &vec![b'x'; 256], NewNode::Reg, 0o644, &cx).unwrap_err(), ENAMETOOLONG);

    // tmpfile has no name; link gives it one
    let tf = fs.create(root, b"", NewNode::Tmpfile, 0o600, &cx);
    if let Ok(tf) = tf { assert_eq!(tf.attr.nlink, 0); }
    let _ = n("");
}

#[test]
fn ramfs_conformance() { run_all(RamFs::new()); }

#[test]
fn ramfs_tmpfile() {
    let fs = RamFs::new();
    let cx = Cx::root();
    let tf = fs.create(fs.root(), b"x", NewNode::Tmpfile, 0o600, &cx).unwrap();
    assert_eq!(tf.attr.nlink, 0);
    assert_eq!(fs.lookup(fs.root(), b"x", &cx).unwrap_err(), ENOENT);
    fs.link(tf.ino, fs.root(), b"named", &cx).unwrap();
    assert_eq!(fs.getattr(tf.ino).unwrap().nlink, 1);
}

#[test]
fn decode_open() {
    use fscore::proto::{DEVNODE_BASE, FIFO_BASE};
    let m = SbId(3);
    assert_eq!(decode_open_reply(m, 9), Ok(Opened::File { mnt: m, fid: 9 }));
    assert_eq!(decode_open_reply(m, -2), Err(ENOENT));
    match decode_open_reply(m, -(DEVNODE_BASE + (1 << 32 | 0x0801))).unwrap() {
        Opened::Special { kind: SpecialKind::Blk, rdev, .. } => assert_eq!(rdev, 0x0801),
        o => panic!("{o:?}"),
    }
    match decode_open_reply(m, -(DEVNODE_BASE + 0x0501)).unwrap() {
        Opened::Special { kind: SpecialKind::Chr, rdev, .. } => assert_eq!(rdev, 0x0501),
        o => panic!("{o:?}"),
    }
    match decode_open_reply(m, -(FIFO_BASE + (5i64 << 32 | 77))).unwrap() {
        Opened::Special { kind: SpecialKind::Fifo, key, .. } => assert_eq!((key.ino, key.gen), (Ino(77), Gen(5))),
        o => panic!("{o:?}"),
    }
}
