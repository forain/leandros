//! `fscore.pattr`: the parent's (and victim's) cached attributes are replaced in place with the filesystem's post-op
//! attributes after create/mkdir/mknod/symlink/link/unlink/rmdir/rename; the answer to the next stat must equal a fresh `getattr`.
use fscore::proto::*;
use fscore::serve::{pattr_stats, set_pattr_mode, Host, Serve};
use fscore::testfs::RamFs;
use fscore::*;
use ipc::Message;
use std::sync::{Arc, Mutex};
/// The pattr mode and counters are process-global: the tests of this file must not overlap.
static SERIAL: Mutex<()> = Mutex::new(());

struct H { paths: Mutex<Vec<Vec<u8>>>, last: Mutex<Option<Attr>> }
impl H {
    fn new() -> H { H { paths: Mutex::new(vec![]), last: Mutex::new(None) } }
    fn p(&self, s: &str) -> u64 { let mut v = self.paths.lock().unwrap(); v.push(s.as_bytes().to_vec()); v.len() as u64 }
}
impl Host for H {
    fn cred(&self, _: u32) -> xattr::Cred { xattr::Cred::ROOT }
    fn cstr<'a>(&self, p: u64) -> &'a [u8] { let v = self.paths.lock().unwrap()[p as usize - 1].clone(); Box::leak(v.into_boxed_slice()) }
    fn put(&self, _: u64, _: &[u8]) -> bool { true }
    fn write_stat(&self, _: u64, _: u64, a: &Attr) { *self.last.lock().unwrap() = Some(*a); }
    fn write_statfs(&self, _: u64, _: &StatFs) {}
    fn now_ns(&self) -> u64 { 0 }
    fn strict_links(&self) -> bool { false }
    fn redirect(&self, _: &[u8], _: &[u8]) {}
}

fn call(sv: &Serve, h: &H, tag: u64, args: &[u64]) -> i64 {
    let mut m = Message::empty();
    m.tag = tag;
    for (i, a) in args.iter().enumerate() { m.data[i * 8..i * 8 + 8].copy_from_slice(&a.to_le_bytes()); }
    let r = sv.handle(h, &m, 1);
    i64::from_le_bytes(r.data[0..8].try_into().unwrap())
}

struct T { sv: Arc<Serve>, fs: Arc<RamFs>, h: H }
impl T {
    fn new() -> T { let fs = RamFs::new(); T { sv: Serve::new(fs.clone(), "/"), fs, h: H::new() } }
    fn op(&self, tag: u64, paths: &[&str], extra: &[u64]) -> i64 {
        let mut a: Vec<u64> = paths.iter().map(|p| self.h.p(p)).collect();
        a.extend_from_slice(extra);
        call(&self.sv, &self.h, tag, &a)
    }
    fn stat(&self, path: &str) -> Attr {
        let r = call(&self.sv, &self.h, VFS_STAT, &[self.h.p(path), 0]);
        assert_eq!(r, 0, "stat {path}");
        self.h.last.lock().unwrap().take().unwrap()
    }
    /// The cached (served) attributes of directory `path` must equal the filesystem's own.
    fn same(&self, path: &str, ino: Ino, what: &str) {
        let got = self.stat(path);
        let want = self.fs.getattr(ino).unwrap();
        assert_eq!((got.nlink, got.mtime_ns, got.ctime_ns, got.size), (want.nlink, want.mtime_ns, want.ctime_ns, want.size), "{what}: {path}");
    }
}

#[test]
fn parent_attrs_follow_every_namespace_op() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for mode in [1u8, 2] {
        set_pattr_mode(mode);
        let before = pattr_stats();
        let t = T::new();
        assert_eq!(t.op(VFS_MKDIR, &["/d"], &[0o755]), 0);
        assert_eq!(t.op(VFS_MKDIR, &["/e"], &[0o755]), 0);
        let d = Ino(t.stat("/d").ino_or(&t, "/d"));
        let e = Ino(t.stat("/e").ino_or(&t, "/e"));
        let root = t.fs.root();
        t.same("/d", d, "warm"); t.same("/e", e, "warm"); t.same("/", root, "warm");
        // create (open O_CREAT), mkdir, symlink, mknod, link: mtime/ctime move, mkdir bumps nlink.
        assert!(t.op(VFS_OPEN, &["/d/f"], &[0o102, 0o644]) >= 0);
        t.same("/d", d, "create");
        assert_eq!(t.op(VFS_MKDIR, &["/d/sub"], &[0o755]), 0);
        t.same("/d", d, "mkdir");
        assert_eq!(t.op(VFS_SYMLINK, &["/x", "/d/sl"], &[]), 0);
        t.same("/d", d, "symlink");
        assert_eq!(t.op(VFS_MKNOD, &["/d/fifo"], &[0o644, (S_IFIFO >> 12) as u64, 0]), 0);
        t.same("/d", d, "mknod");
        assert_eq!(t.op(VFS_LINK, &["/d/f", "/d/f2"], &[]), 0);
        t.same("/d", d, "link");
        let f = t.stat("/d/f");
        assert_eq!(f.nlink, 2, "link count of the source");
        assert_eq!(t.op(VFS_LINK, &["/d/f", "/e/f3"], &[]), 0);
        t.same("/e", e, "link other dir");
        assert_eq!(t.stat("/d/f").nlink, 3);
        // unlink: parent mtime/ctime, victim nlink.
        assert_eq!(t.op(VFS_UNLINK, &["/d/f2"], &[]), 0);
        t.same("/d", d, "unlink");
        assert_eq!(t.stat("/d/f").nlink, 2, "victim keeps its other names");
        // rmdir: parent nlink.
        assert_eq!(t.stat("/d").nlink, 3);
        assert_eq!(t.op(VFS_RMDIR, &["/d/sub"], &[]), 0);
        t.same("/d", d, "rmdir");
        assert_eq!(t.stat("/d").nlink, 2);
        // rename: same dir, cross dir (file), cross dir (directory moves nlink), replacing.
        assert_eq!(t.op(VFS_RENAME, &["/d/f", "/d/g"], &[0]), 0);
        t.same("/d", d, "rename same dir");
        assert_eq!(t.op(VFS_RENAME, &["/d/g", "/e/g"], &[0]), 0);
        t.same("/d", d, "rename out"); t.same("/e", e, "rename in");
        assert_eq!(t.op(VFS_MKDIR, &["/d/m"], &[0o755]), 0);
        assert_eq!(t.op(VFS_RENAME, &["/d/m", "/e/m"], &[0]), 0);
        t.same("/d", d, "dir rename out"); t.same("/e", e, "dir rename in");
        assert_eq!(t.stat("/e").nlink, 3);
        assert_eq!(t.op(VFS_RENAME, &["/e/g", "/e/f3"], &[0]), 0);
        t.same("/e", e, "rename over");
        // Failed ops publish nothing and change nothing.
        let (p0, ..) = pattr_stats();
        assert!(t.op(VFS_MKDIR, &["/d"], &[0o755]) < 0);
        assert!(t.op(VFS_UNLINK, &["/d/nope"], &[]) < 0);
        t.same("/d", d, "after failures"); t.same("/", root, "root");
        let (p1, _raced, ver, bad) = pattr_stats();
        assert_eq!(p1, p0, "failed ops publish no attributes");
        let _ = ver;
        assert_eq!(bad, before.3, "verify-mode mismatches");
        assert!(p1 > before.0, "attributes were published in place (mode {mode})");
        if mode == 2 { assert!(ver > before.2, "verify mode compared"); }
    }
    // Off: the old drop-and-refetch path still gives the same answers and publishes nothing.
    set_pattr_mode(0);
    let (p0, ..) = pattr_stats();
    let t = T::new();
    assert_eq!(t.op(VFS_MKDIR, &["/d"], &[0o755]), 0);
    let d = Ino(t.stat("/d").ino_or(&t, "/d"));
    assert!(t.op(VFS_OPEN, &["/d/f"], &[0o102, 0o644]) >= 0);
    t.same("/d", d, "create (pattr=0)");
    assert_eq!(t.op(VFS_UNLINK, &["/d/f"], &[]), 0);
    t.same("/d", d, "unlink (pattr=0)");
    assert_eq!(pattr_stats().0, p0);
    set_pattr_mode(1);
}

/// The unlink hook reports a different inode than the one fscore resolved (a rename put it over the name before the
/// unlink): its attributes must not replace the cached entry of `child`; the entry is dropped and re-read instead.
#[test]
fn unlink_victim_of_another_inode_is_not_published() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for mode in [1u8, 2] {
        set_pattr_mode(mode);
        let t = T::new();
        assert_eq!(t.op(VFS_MKDIR, &["/d"], &[0o755]), 0);
        assert!(t.op(VFS_OPEN, &["/d/f"], &[0o102, 0o644]) >= 0);
        assert!(t.op(VFS_OPEN, &["/d/g"], &[0o102, 0o644]) >= 0);
        assert_eq!(t.op(VFS_LINK, &["/d/f", "/d/f2"], &[]), 0);
        assert_eq!(t.op(VFS_LINK, &["/d/g", "/d/g2"], &[]), 0);
        assert_eq!(t.op(VFS_LINK, &["/d/g", "/d/g3"], &[]), 0);
        let gi = t.stat("/d/g").ino_or(&t, "/d/g");
        assert_eq!(t.stat("/d/f").nlink, 2);
        assert_eq!(t.stat("/d/g").nlink, 3);
        t.fs.fake_victim.store(gi, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(t.op(VFS_UNLINK, &["/d/f2"], &[]), 0);
        t.fs.fake_victim.store(0, std::sync::atomic::Ordering::Relaxed);
        let f = Ino(t.stat("/d/f").ino_or(&t, "/d/f"));
        assert_eq!(t.fs.getattr(f).unwrap().nlink, 1);
        assert_eq!(t.stat("/d/f").nlink, 1, "cached entry of the unlinked name's inode was replaced by another inode's attributes (mode {mode})");
        assert_eq!(t.stat("/d/g").nlink, 3);
    }
    set_pattr_mode(1);
}

trait InoOr { fn ino_or(&self, t: &T, path: &str) -> u64; }
impl InoOr for Attr {
    // Attr carries no inode number; resolve it through the filesystem's own lookup.
    fn ino_or(&self, t: &T, path: &str) -> u64 {
        let mut cur = t.fs.root();
        for c in path.split('/').filter(|c| !c.is_empty()) { cur = t.fs.lookup(cur, c.as_bytes(), &Cx::root()).unwrap().ino; }
        cur.0
    }
}
