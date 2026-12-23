//! Layers that somebody else prepared or answers for: redirects that lead out of the layer, listings that never end, deep trees in
//! the workdir.
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use fscore::stack::Layer;
use fscore::testfs::RamFs;
use fscore::*;
use overlay_server::OvlFs;

fn cx() -> Cx { Cx::root() }
fn mk(fs: &Arc<RamFs>, dir: Ino, name: &str, n: NewNode<'_>) -> Ino {
    let mode = if matches!(n, NewNode::Dir) { 0o755 } else { 0o644 };
    fs.create(dir, name.as_bytes(), n, mode, &cx()).unwrap().ino
}

#[derive(Clone, Copy, PartialEq)]
enum Endless { No, Names, Dots, OneCall }
/// A RamFs that has `..` as a real entry of directory `sub` (f2fs and FAT do), and can list for ever.
struct Odd { ram: Arc<RamFs>, sub: Ino, above: Ino, endless: Endless, calls: AtomicU64 }
impl SuperOps for Odd {
    fn info(&self) -> FsInfo { self.ram.info() }
    fn root(&self) -> Ino { self.ram.root() }
    fn statfs(&self) -> R<StatFs> { self.ram.statfs() }
    fn sync_fs(&self, w: bool) -> R<()> { self.ram.sync_fs(w) }
    fn iget(&self, i: Ino, g: Gen) -> R<Attr> { self.ram.iget(i, g) }
}
impl InodeOps for Odd {
    fn lookup(&self, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> {
        if n == b"." || n == b".." {
            let ino = if n == b".." && d == self.sub { self.above } else { d };
            return Ok(Entry { ino, gen: Gen(0), attr: self.ram.getattr(ino)?, entry_ttl_ns: 0, attr_ttl_ns: 0 });
        }
        self.ram.lookup(d, n, cx)
    }
    fn getattr(&self, i: Ino) -> R<Attr> { self.ram.getattr(i) }
    fn setattr(&self, i: Ino, s: &SetAttr, cx: &Cx) -> R<Attr> { self.ram.setattr(i, s, cx) }
    fn readdir(&self, d: Ino, c: u64, p: bool, s: &mut dyn DirSink) -> R<()> {
        self.calls.fetch_add(1, Relaxed);
        match self.endless {
            Endless::No => return self.ram.readdir(d, c, p, s),
            Endless::Names => for i in 0..1000 { if !s.push(format!("n{}", c + i).as_bytes(), Ino(9), DirKind::Reg, c + i + 1, None) { break; } },
            Endless::Dots => for i in 0..1000 { if !s.push(b".", d, DirKind::Dir, c + i + 1, None) { break; } },
            Endless::OneCall => { let mut i = c; while s.push(format!("n{i}").as_bytes(), Ino(9), DirKind::Reg, i + 1, None) { i += 1; } }
        }
        Ok(())
    }
    fn readlink(&self, i: Ino, o: &mut Vec<u8>) -> R<()> { self.ram.readlink(i, o) }
    fn create(&self, d: Ino, n: &[u8], k: NewNode<'_>, m: u32, cx: &Cx) -> R<Entry> { self.ram.create(d, n, k, m, cx) }
    fn link(&self, i: Ino, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { self.ram.link(i, d, n, cx) }
    fn unlink(&self, d: Ino, n: &[u8], r: bool, cx: &Cx) -> R<()> { self.ram.unlink(d, n, r, cx) }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> { self.ram.rename(od, on, nd, nn, f, cx) }
    fn xattr_get(&self, i: Ino, ns: XattrNs, n: &[u8], o: &mut Vec<u8>) -> R<usize> { self.ram.xattr_get(i, ns, n, o) }
    fn xattr_set(&self, i: Ino, ns: XattrNs, n: &[u8], v: &[u8], f: u32) -> R<()> { self.ram.xattr_set(i, ns, n, v, f) }
    fn xattr_list(&self, i: Ino, o: &mut Vec<u8>) -> R<()> { self.ram.xattr_list(i, o) }
    fn xattr_remove(&self, i: Ino, ns: XattrNs, n: &[u8]) -> R<()> { self.ram.xattr_remove(i, ns, n) }
}
impl FileOps for Odd { fn fsync(&self, i: Ino, f: Fh, d: bool) -> R<()> { self.ram.fsync(i, f, d) } }
impl AddressSpaceOps for Odd {}

/// The lower layer is `layer` of a file system that also has `secret/key`.
fn odd(endless: Endless) -> Arc<Odd> {
    let ram = RamFs::new();
    let r = ram.root();
    let s = mk(&ram, r, "secret", NewNode::Dir);
    mk(&ram, s, "key", NewNode::Reg);
    let sub = mk(&ram, r, "layer", NewNode::Dir);
    let d = mk(&ram, sub, "d", NewNode::Dir);
    mk(&ram, d, "x", NewNode::Reg);
    Arc::new(Odd { ram, sub, above: r, endless, calls: AtomicU64::new(0) })
}

#[test]
fn a_redirect_stays_in_its_layer() {
    for ux in [false, true] {
        let lo = odd(Endless::No);
        let up = RamFs::new();
        let ns = if ux { XattrNs::User } else { XattrNs::Trusted };
        // no path; a path with dots in it, which only counts when it is followed (Linux gives the same numbers)
        let bad: [(&[u8], Errno); 14] = [(b"/", EINVAL), (b"//d", EINVAL), (b"/d/", EINVAL), (b"a/b", EINVAL), (b"../secret", EINVAL), (b"/d\0", EINVAL),
            (b"/../secret", EACCES), (b"/d/../../secret", EACCES), (b"..", EACCES), (b".", EACCES), (b"/.", EACCES), (b"/./d", EACCES), (b"/..", EACCES), (b"/d/..", EACCES)];
        for (i, (v, _)) in bad.iter().enumerate() {
            let d = mk(&up, up.root(), &format!("bad{i}"), NewNode::Dir);
            up.xattr_set(d, ns, b"overlay.redirect", v, 0).unwrap();
        }
        for (n, v) in [("abs", &b"/d"[..]), ("rel", b"d"), ("none", b"/nothing/here"), ("file", b"/d/x"), ("dots", b"/..d"), ("gone", b"/nothing/../secret"), ("opaque", b"/d"), ("opaque2", b"/../secret")] {
            let d = mk(&up, up.root(), n, NewNode::Dir);
            up.xattr_set(d, ns, b"overlay.redirect", v, 0).unwrap();
            if n.starts_with("opaque") { up.xattr_set(d, ns, b"overlay.opaque", b"y", 0).unwrap(); }
        }
        let o = OvlFs::new(vec![Layer::new(up.clone(), up.root()), Layer::new(lo.clone(), lo.sub)], true, ux, cx()).unwrap();
        o.set_redirect(true, true);
        let sees = |n: &str, f: &str| { let d = o.lookup(o.root(), n.as_bytes(), &cx()).unwrap().ino; o.lookup(d, f.as_bytes(), &cx()).is_ok() };
        let refused = |n: &str| o.lookup(o.root(), n.as_bytes(), &cx()).err();
        for (i, (v, e)) in bad.iter().enumerate() {
            // Where no redirect is followed, a path with dots is one like any other.
            assert_eq!(refused(&format!("bad{i}")), Some(if ux && *e == EACCES { EPERM } else { *e }), "{}", v.escape_ascii());
        }
        // An opaque directory has no lower part: its redirect does not matter.
        for n in ["opaque", "opaque2"] { assert!(!sees(n, "x") && !sees(n, "key"), "{n}"); }
        for n in ["abs", "rel", "none", "file", "dots", "gone"] {
            if ux { assert_eq!(refused(n), Some(EPERM), "{n}"); } else { assert_eq!(sees(n, "x"), n == "abs" || n == "rel", "{n}"); }
        }
        // `redirect_dir=nofollow` refuses as `userxattr` does.
        if !ux {
            let o = OvlFs::new(vec![Layer::new(up.clone(), up.root()), Layer::new(lo.clone(), lo.sub)], true, ux, cx()).unwrap();
            o.set_redirect(false, false);
            assert_eq!(o.lookup(o.root(), b"abs", &cx()).err(), Some(EPERM));
            assert!(o.lookup(o.root(), b"opaque", &cx()).is_ok());
        }
    }
}

struct Count(usize);
impl DirSink for Count { fn push(&mut self, _: &[u8], _: Ino, _: DirKind, _: u64, _: Option<Entry>) -> bool { self.0 += 1; true } }

#[test]
fn a_listing_that_never_ends_is_an_error() {
    for e in [Endless::Names, Endless::Dots, Endless::OneCall] {
        let lo = odd(e);
        let up = RamFs::new();
        let w = mk(&up, up.root(), "w", NewNode::Dir);
        let o = OvlFs::new_rw(vec![Layer::new(up.clone(), up.root()), Layer::new(lo.clone(), lo.sub)], false, cx(), Layer::new(up.clone(), w)).unwrap_or_else(|e| panic!("{e:?}"));
        let mut n = Count(0);
        assert_eq!(o.readdir(o.root(), 0, false, &mut n), Err(ENOMEM));
        assert_eq!(n.0, 0);
        assert!(lo.calls.load(Relaxed) < 1100);
        // rmdir asks whether the directory is empty
        assert_eq!(o.unlink(o.root(), b"d", true, &cx()), Err(ENOMEM));
        assert!(o.lookup(o.root(), b"d", &cx()).is_ok());
    }
}

/// The workdir is cleaned at mount: what a copy-up can have left goes, a deep tree does not take the kernel stack.
#[test]
fn a_deep_tree_in_the_workdir() {
    let (up, lo) = (RamFs::new(), RamFs::new());
    let w = mk(&up, up.root(), "w", NewNode::Dir);
    let work = mk(&up, w, "work", NewNode::Dir);
    mk(&up, work, "f", NewNode::Reg);
    let d = mk(&up, work, "d", NewNode::Dir);
    mk(&up, d, "wh", NewNode::Chr(0));
    let mut deep = mk(&up, work, "deep", NewNode::Dir);
    for _ in 0..20_000 { deep = mk(&up, deep, "x", NewNode::Dir); }
    std::thread::Builder::new().stack_size(256 << 10).spawn(move || {
        let _o = OvlFs::new_rw(vec![Layer::new(up.clone(), up.root()), Layer::new(lo.clone(), lo.root())], false, cx(), Layer::new(up.clone(), w)).unwrap_or_else(|e| panic!("{e:?}"));
        for n in ["f", "d"] { assert_eq!(up.lookup(work, n.as_bytes(), &cx()).err(), Some(ENOENT), "{n}"); }
        assert!(up.lookup(work, b"deep", &cx()).is_ok());
    }).unwrap().join().unwrap();
}
