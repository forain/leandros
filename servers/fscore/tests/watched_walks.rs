//! `Host::walked`: a call whose walk comes to other inodes than the ones that were allowed changes nothing.
use fscore::proto::*;
use fscore::serve::{Host, Serve};
use fscore::testfs::RamFs;
use fscore::*;
use ipc::Message;
use std::sync::{Arc, Mutex};

/// `held` None: the last way is noted. Some: only these are allowed.
#[derive(Default)]
struct H { held: Mutex<Option<Vec<Vec<u64>>>>, last: Mutex<Vec<u64>>, names: Mutex<Option<(u64, Option<u64>)>> }
impl Host for H {
    fn cred(&self, _: u32) -> xattr::Cred { xattr::Cred::ROOT }
    fn cstr<'a>(&self, p: u64) -> &'a [u8] { unsafe { core::ffi::CStr::from_ptr(p as *const _).to_bytes() } }
    fn put(&self, _: u64, _: &[u8]) -> bool { true }
    fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
    fn write_statfs(&self, _: u64, _: &StatFs) {}
    fn now_ns(&self) -> u64 { 0 }
    fn strict_links(&self) -> bool { true }
    fn redirect(&self, _: &[u8], _: &[u8]) {}
    fn watched(&self) -> bool { true }
    fn walked(&self, _: u32, chain: &[u64], acts: bool) -> bool {
        match &*self.held.lock().unwrap() {
            None => { *self.last.lock().unwrap() = chain.to_vec(); true }
            Some(h) => !acts || h.iter().any(|w| w == chain),
        }
    }
    fn renames(&self, src: (u64, u32), dst: Option<(u64, u32)>) -> bool {
        self.names.lock().unwrap().map_or(true, |n| n == (src.0, dst.map(|d| d.0)))
    }
}

fn call(sv: &Serve, h: &H, tag: u64, args: &[u64]) -> i64 {
    let mut m = Message::empty();
    m.tag = tag;
    for (i, a) in args.iter().enumerate() { m.data[i * 8..i * 8 + 8].copy_from_slice(&a.to_le_bytes()); }
    i64::from_le_bytes(sv.handle(h, &m, 1).data[..8].try_into().unwrap())
}
fn c(s: &str) -> std::ffi::CString { std::ffi::CString::new(s).unwrap() }

/// The way to `p`, by a look at it.
fn way(sv: &Serve, h: &H, p: &str) -> Vec<u64> {
    *h.held.lock().unwrap() = None;
    let mut st = [0u8; 256];
    assert_eq!(call(sv, h, VFS_LSTAT, &[c(p).as_ptr() as u64, st.as_mut_ptr() as u64]), 0, "{p}");
    h.last.lock().unwrap().clone()
}

const MOVED: i64 = VFS_ELINKRACE as i64;
const EXCHANGE: u64 = 2;

struct T { fs: Arc<RamFs>, sv: Arc<Serve>, h: H, a: u64, b: u64 }
/// /mnt/a/f and /mnt/b/f, each with some data; /mnt/l is a link to b.
fn tree() -> T {
    let (fs, cx) = (RamFs::new(), Cx::root());
    let mk = |d: Ino, n: &[u8], k: NewNode| fs.create(d, n, k, 0o755, &cx).unwrap().ino;
    let (a, b) = (mk(fs.root(), b"a", NewNode::Dir), mk(fs.root(), b"b", NewNode::Dir));
    mk(fs.root(), b"l", NewNode::Symlink(b"b"));
    for d in [a, b] {
        let f = mk(d, b"f", NewNode::Reg);
        fs.setattr(f, &SetAttr { mask: sa::SIZE, size: 6, ..SetAttr::default() }, &cx).unwrap();
    }
    let sv = Serve::new(fs.clone(), "/mnt");
    T { fs, sv, h: H::default(), a: a.0, b: b.0 }
}
impl T {
    fn size(&self, dir: u64) -> Option<u64> { self.fs.lookup(Ino(dir), b"f", &Cx::root()).ok().map(|e| e.attr.size) }
    fn has(&self, dir: u64, n: &str) -> bool { self.fs.lookup(Ino(dir), n.as_bytes(), &Cx::root()).is_ok() }
    fn call(&self, tag: u64, args: &[u64]) -> i64 { call(&self.sv, &self.h, tag, args) }
    /// Every call on names below /mnt/a. The results.
    fn all(&self) -> Vec<i64> {
        let (f, new, sub, g, t) = (c("/mnt/a/f"), c("/mnt/a/new"), c("/mnt/a/sub"), c("/mnt/a/g"), c("target"));
        let p = |s: &std::ffi::CString| s.as_ptr() as u64;
        let open = |s, fl| { let r = self.call(VFS_OPEN, &[p(s), fl, 0o644]); if r >= 0 { self.call(VFS_CLOSE, &[r as u64]) } else { r } };
        vec![
            open(&f, 0), open(&f, 0o1001), open(&new, 0o102), self.call(VFS_UNLINK, &[p(&new)]),
            self.call(VFS_MKDIR, &[p(&sub), 0o755]), self.call(VFS_RMDIR, &[p(&sub)]),
            self.call(VFS_SYMLINK, &[p(&t), p(&sub)]), self.call(VFS_UNLINK, &[p(&sub)]),
            self.call(VFS_MKNOD, &[p(&sub), 0o644, 0o10, 0]), self.call(VFS_UNLINK, &[p(&sub)]),
            self.call(VFS_LINK, &[p(&f), p(&g), 0, 0]), self.call(VFS_UNLINK, &[p(&g)]),
            self.call(VFS_RENAME, &[p(&f), p(&g), 0]), self.call(VFS_RENAME, &[p(&g), p(&f), 0]),
        ]
    }
}

#[test]
fn the_allowed_way_works() {
    let t = tree();
    let (dir, f) = (way(&t.sv, &t.h, "/mnt/a"), way(&t.sv, &t.h, "/mnt/a/f"));
    assert_eq!(f[..f.len() - 1], dir[..]);
    *t.h.held.lock().unwrap() = Some(vec![dir, f]);
    assert_eq!(t.all(), vec![0; 14]);
    assert_eq!((t.size(t.a), t.size(t.b)), (Some(0), Some(6)));
}

#[test]
fn another_directory_under_the_name_is_left_alone() {
    for link in [false, true] {
        let t = tree();
        let (dir, f) = (way(&t.sv, &t.h, "/mnt/a"), way(&t.sv, &t.h, "/mnt/a/f"));
        *t.h.held.lock().unwrap() = None;
        let (a, other) = (c("/mnt/a"), c(if link { "/mnt/l" } else { "/mnt/b" }));
        let root = way(&t.sv, &t.h, "/mnt/a")[..1].to_vec();
        *t.h.held.lock().unwrap() = Some(vec![root]);
        assert_eq!(t.call(VFS_RENAME, &[a.as_ptr() as u64, other.as_ptr() as u64, EXCHANGE]), 0);
        *t.h.held.lock().unwrap() = Some(vec![dir, f]);
        assert_eq!(t.all(), vec![MOVED; 14], "link: {link}");
        assert_eq!((t.size(t.a), t.size(t.b)), (Some(6), Some(6)));
        for d in [t.a, t.b] { for n in ["new", "sub", "g"] { assert!(!t.has(d, n), "{n}"); } }
    }
}

#[test]
fn a_rename_of_another_file_is_refused() {
    let t = tree();
    let (dir, f) = (way(&t.sv, &t.h, "/mnt/a"), way(&t.sv, &t.h, "/mnt/a/f"));
    let ino = *f.last().unwrap();
    *t.h.held.lock().unwrap() = Some(vec![dir]);
    let (x, y) = (c("/mnt/a/f"), c("/mnt/a/g"));
    let go = || t.call(VFS_RENAME, &[x.as_ptr() as u64, y.as_ptr() as u64, 0]);
    *t.h.names.lock().unwrap() = Some((ino + 100, None));
    assert_eq!(go(), MOVED);
    *t.h.names.lock().unwrap() = Some((ino, Some(ino + 100)));
    assert_eq!(go(), MOVED);
    assert!(t.has(t.a, "f") && !t.has(t.a, "g"));
    *t.h.names.lock().unwrap() = Some((ino, None));
    assert_eq!(go(), 0);
}
