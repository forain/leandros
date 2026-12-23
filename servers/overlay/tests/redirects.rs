//! Redirects in lower layers: an overlay's upper layer, with directories renamed on it, is a lower layer of the next one.
use std::sync::Arc;
use fscore::stack::Layer;
use fscore::testfs::RamFs;
use fscore::*;
use overlay_server::OvlFs;

fn cx() -> Cx { Cx::root() }
/// Make `path` (its last name ends in `/` for a directory) with what is missing above it.
fn mk(fs: &Arc<RamFs>, path: &str) -> Ino {
    let mut d = fs.root();
    let dir = path.ends_with('/');
    let names: Vec<&str> = path.split('/').filter(|n| !n.is_empty()).collect();
    for (i, n) in names.iter().enumerate() {
        d = match fs.lookup(d, n.as_bytes(), &cx()) {
            Ok(e) => e.ino,
            Err(_) if dir || i + 1 < names.len() => fs.create(d, n.as_bytes(), NewNode::Dir, 0o755, &cx()).unwrap().ino,
            Err(_) => fs.create(d, n.as_bytes(), NewNode::Reg, 0o644, &cx()).unwrap().ino,
        };
    }
    d
}
fn put(fs: &Arc<RamFs>, path: &str, data: &[u8]) -> Ino {
    let i = mk(fs, path);
    let (fh, _) = fs.open(i, 1, &cx()).unwrap();
    assert_eq!(fs.write_file(i, fh, 0, data.as_ptr(), data.len(), &cx()).unwrap(), data.len());
    fs.release(i, fh);
    i
}
fn mark(fs: &Arc<RamFs>, path: &str, name: &str, v: &str) {
    let i = mk(fs, path);
    fs.xattr_set(i, XattrNs::Trusted, format!("overlay.{name}").as_bytes(), v.as_bytes(), 0).unwrap();
}
fn whiteout(fs: &Arc<RamFs>, name: &str) { fs.create(fs.root(), name.as_bytes(), NewNode::Whiteout, 0, &cx()).unwrap(); }
fn layer(fs: &Arc<RamFs>) -> Layer { Layer::new(fs.clone(), fs.root()) }
fn ro(layers: &[&Arc<RamFs>]) -> Arc<OvlFs> { OvlFs::new(layers.iter().map(|l| layer(l)).collect(), false, false, cx()).unwrap() }
fn at(o: &OvlFs, path: &str) -> R<Entry> {
    let mut e = Err(EINVAL);
    let mut d = o.root();
    for n in path.split('/') { e = o.lookup(d, n.as_bytes(), &cx()); d = e?.ino; }
    e
}
fn there(o: &OvlFs, path: &str) -> bool {
    match at(o, path) { Ok(_) => true, Err(e) => { assert_eq!(e, ENOENT, "{path}"); false } }
}
struct Names(Vec<String>);
impl DirSink for Names {
    fn push(&mut self, n: &[u8], _: Ino, _: DirKind, _: u64, _: Option<Entry>) -> bool { self.0.push(String::from_utf8_lossy(n).into()); true }
}
fn ls(o: &OvlFs, path: &str) -> Vec<String> {
    let mut n = Names(vec![]);
    o.readdir(at(o, path).unwrap().ino, 0, false, &mut n).unwrap();
    n.0.retain(|n| n != "." && n != "..");
    n.0.sort();
    n.0
}

/// What `redirect_dir=on` wrote is read the same way when the layer is a lower one.
#[test]
fn an_upper_layer_as_a_lower_one() {
    let (up, lo) = (RamFs::new(), RamFs::new());
    mk(&lo, "d/x"); mk(&lo, "d/sub/y"); mk(&lo, "p/q/z");
    let w = mk(&up, "w/");
    let o = OvlFs::new_rw(vec![layer(&up), layer(&lo)], false, cx(), Layer::new(up.clone(), w)).unwrap();
    o.set_redirect(true, true);
    let r = o.root();
    o.rename(r, b"d", r, b"e", RenameFlags(0), &cx()).unwrap();
    // below a renamed directory, and to another parent
    let e = at(&o, "e").unwrap().ino;
    o.rename(e, b"sub", e, b"sub2", RenameFlags(0), &cx()).unwrap();
    let p = at(&o, "p").unwrap().ino;
    o.rename(p, b"q", e, b"q2", RenameFlags(0), &cx()).unwrap();
    drop(o);
    let see = |o: &OvlFs| {
        assert_eq!(ls(o, "e"), ["q2", "sub2", "x"]);
        assert_eq!(ls(o, "e/sub2"), ["y"]);
        assert_eq!(ls(o, "e/q2"), ["z"]);
        assert_eq!(ls(o, "p"), [""; 0]);
        for n in ["d", "e/sub", "p/q"] { assert!(!there(o, n), "{n}"); }
    };
    see(&ro(&[&up, &lo]));
    // and renamed again on a new upper layer, over it
    let up2 = RamFs::new();
    let w = mk(&up2, "w/");
    let o = OvlFs::new_rw(vec![layer(&up2), layer(&up), layer(&lo)], false, cx(), Layer::new(up2.clone(), w)).unwrap();
    o.set_redirect(true, true);
    see(&o);
    let r = o.root();
    o.rename(r, b"e", r, b"f", RenameFlags(0), &cx()).unwrap();
    let f = at(&o, "f").unwrap().ino;
    o.rename(f, b"sub2", r, b"g", RenameFlags(0), &cx()).unwrap();
    let see = |o: &OvlFs| {
        assert_eq!(ls(o, "f"), ["q2", "x"]);
        assert_eq!(ls(o, "g"), ["y"]);
        for n in ["d", "e", "f/sub", "f/sub2"] { assert!(!there(o, n), "{n}"); }
    };
    see(&o);
    drop(o);
    see(&ro(&[&up2, &up, &lo]));
}

/// Each layer sends the search in the layers below it elsewhere, by a path or by a name.
#[test]
fn each_layer_redirects_those_below() {
    let l: Vec<Arc<RamFs>> = (0..4).map(|_| RamFs::new()).collect();
    mk(&l[0], "a/0"); mark(&l[0], "a/", "redirect", "/p/b");
    mk(&l[1], "p/b/1"); mark(&l[1], "p/b/", "redirect", "c"); // one name: next to it
    mk(&l[2], "p/c/2"); mark(&l[2], "p/", "redirect", "/q"); // of a directory on the way
    mk(&l[3], "q/c/3"); mk(&l[3], "p/c/no"); mk(&l[3], "a/no"); mk(&l[2], "a/no"); mk(&l[1], "a/no");
    // the lowest layer has nothing below it
    mark(&l[3], "q/c/", "redirect", "not/valid");
    assert_eq!(ls(&ro(&[&l[0], &l[1], &l[2], &l[3]]), "a"), ["0", "1", "2", "3"]);
}

/// A relative redirect below a merged directory goes by the copies of its parent, wherever these are.
#[test]
fn a_name_below_a_moved_parent() {
    let (a, b) = (RamFs::new(), RamFs::new());
    mk(&a, "new/"); mark(&a, "new/", "redirect", "/old");
    mk(&a, "new/k2/"); mark(&a, "new/k2/", "redirect", "k1");
    mk(&b, "old/k1/f"); mk(&b, "new/k1/no");
    assert_eq!(ls(&ro(&[&a, &b]), "new/k2"), ["f"]);
}

#[test]
fn opaque_directories_and_whiteouts() {
    let (a, b, c) = (RamFs::new(), RamFs::new(), RamFs::new());
    // An opaque directory ends the merge, and its redirect is not looked at.
    mk(&a, "o/a"); mark(&a, "o/", "opaque", "y"); mark(&a, "o/", "redirect", "/t");
    mk(&b, "o/no"); mk(&b, "t/no");
    // On the way of an absolute path it ends the search below ...
    mark(&a, "m/", "redirect", "/w/t"); mk(&b, "w/t/b"); mark(&b, "w/", "opaque", "y"); mk(&c, "w/t/no");
    // ... unless something further down it is said to be elsewhere, counted from the roots.
    mark(&a, "n/", "redirect", "/v/t"); mk(&b, "v/t/b"); mark(&b, "v/", "opaque", "y"); mark(&b, "v/t/", "redirect", "/z"); mk(&c, "z/c");
    // A name is not enough for that.
    mark(&a, "k/", "redirect", "/u/t"); mk(&b, "u/t/b"); mark(&b, "u/", "opaque", "y"); mark(&b, "u/t/", "redirect", "s"); mk(&c, "u/s/no");
    // A whiteout or a file on the way
    mark(&a, "h/", "redirect", "/gone/t"); whiteout(&b, "gone"); mk(&c, "gone/t/no");
    mark(&a, "i/", "redirect", "/file/t"); mk(&b, "file"); mk(&c, "file/t/no");
    // Nothing there: the layers further down are asked.
    mark(&a, "j/", "redirect", "/only/c"); mk(&c, "only/c/c");
    let o = ro(&[&a, &b, &c]);
    assert_eq!(ls(&o, "o"), ["a"]);
    assert_eq!(ls(&o, "m"), ["b"]);
    assert_eq!(ls(&o, "n"), ["b", "c"]);
    assert_eq!(ls(&o, "k"), ["b"]);
    for n in ["h", "i"] { assert_eq!(ls(&o, n), [""; 0], "{n}"); }
    assert_eq!(ls(&o, "j"), ["c"]);
}

#[test]
fn refused() {
    let (a, b, c) = (RamFs::new(), RamFs::new(), RamFs::new());
    mk(&c, "x/f");
    for (n, v) in [("empty", ""), ("slash", "/"), ("path", "x/f"), ("dots", "/../x"), ("dot", "."), ("good", "/x")] {
        mark(&b, &format!("{n}/"), "redirect", v);
        mk(&a, &format!("{n}/"));
    }
    // It becomes too long by what is put in front of it.
    let long = format!("/{}", ["d"; 2047].join("/"));
    mark(&a, "long/", "redirect", &long);
    let o = ro(&[&a, &b, &c]);
    for (n, e) in [("empty", EINVAL), ("slash", EINVAL), ("path", EINVAL), ("dots", EACCES), ("dot", EACCES)] { assert_eq!(at(&o, n).err(), Some(e), "{n}"); }
    assert_eq!(ls(&o, "good"), ["f"]);
    assert_eq!(ls(&o, "long"), [""; 0]);
    assert_eq!(o.lookup(o.root(), &[b'n'; 256], &cx()).err(), Some(ENAMETOOLONG));
    mark(&b, "d/", "redirect", &long);
    let o = ro(&[&a, &b, &c]);
    assert_eq!(at(&o, "long").err(), Some(ENAMETOOLONG));
    // Not followed: the directory of a lower layer is refused as one of the upper layer is, on every copy (tried on Linux 7.3).
    let o = ro(&[&a, &b, &c]);
    o.set_redirect(false, false);
    assert_eq!(at(&o, "good").err(), Some(EPERM));
    // In the lowest layer it means nothing.
    let o = ro(&[&a, &b]);
    o.set_redirect(false, false);
    assert!(at(&o, "good").is_ok());
}

/// The data of a metadata-only file, by way of a renamed directory and of redirects of its own in two layers.
#[test]
fn data_of_a_metadata_only_file() {
    let l: Vec<Arc<RamFs>> = (0..4).map(|_| RamFs::new()).collect();
    put(&l[3], "deep/data", b"the data"); put(&l[3], "d/f", b"not this"); put(&l[3], "d/g", b"next to!");
    for (i, n, to) in [(0, "d/f", Some("g")), (1, "d/g", Some("/s/h")), (2, "s/h", Some("/deep/data")), (0, "d/k", Some("g")), (0, "d/lost", None)] {
        let ino = put(&l[i], n, b"\0\0\0\0\0\0\0\0");
        l[i].xattr_set(ino, XattrNs::Trusted, b"overlay.metacopy", b"", 0).unwrap();
        if let Some(to) = to { mark(&l[i], n, "redirect", to); }
    }
    let read = |o: &OvlFs, p: &str| at(o, p).map(|e| {
        let mut b = [0u8; 16];
        let n = o.read_user(e.ino, 0, b.as_mut_ptr(), 16).unwrap();
        String::from_utf8_lossy(&b[..n]).into_owned()
    });
    let o = ro(&[&l[0], &l[1], &l[2], &l[3]]);
    o.set_metacopy(true);
    assert_eq!(read(&o, "d/f").unwrap(), "the data");
    assert_eq!(read(&o, "d/lost"), Err(EIO));
    let o = ro(&[&l[0], &l[3]]);
    o.set_metacopy(true);
    assert_eq!(read(&o, "d/k").unwrap(), "next to!");
    let o = ro(&[&l[0], &l[3]]);
    assert_eq!(read(&o, "d/k"), Err(EPERM));
}
