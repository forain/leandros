//! `fscore.fillg` seed guards: the attribute and dentry a create/link seeds must not outlive a mutation that reached
//! the new name between the filesystem call and the seed, nor a `bump_ns_gen` made during the call.
use fscore::proto::*;
use fscore::serve::{set_fillg_mode, Host, Serve};
use fscore::testfs::RamFs;
use fscore::*;
use ipc::Message;
use std::sync::{Arc, Mutex};

struct H { paths: Mutex<Vec<Vec<u8>>>, last: Mutex<Option<Attr>>, ino: Mutex<u64>, mounts: Mutex<Vec<&'static str>>, out: Mutex<Vec<u8>> }
impl H {
    fn new() -> H { H { paths: Mutex::new(vec![]), last: Mutex::new(None), ino: Mutex::new(0), mounts: Mutex::new(vec![]), out: Mutex::new(vec![]) } }
    fn p(&self, s: &str) -> u64 { let mut v = self.paths.lock().unwrap(); v.push(s.as_bytes().to_vec()); v.len() as u64 }
}
impl Host for H {
    fn cred(&self, _: u32) -> xattr::Cred { xattr::Cred::ROOT }
    fn cstr<'a>(&self, p: u64) -> &'a [u8] { let v = self.paths.lock().unwrap()[p as usize - 1].clone(); Box::leak(v.into_boxed_slice()) }
    fn put(&self, _: u64, b: &[u8]) -> bool { *self.out.lock().unwrap() = b.to_vec(); true }
    fn write_stat(&self, _: u64, ino: u64, a: &Attr) { *self.last.lock().unwrap() = Some(*a); *self.ino.lock().unwrap() = ino; }
    fn write_statfs(&self, _: u64, _: &StatFs) {}
    fn now_ns(&self) -> u64 { 0 }
    fn strict_links(&self) -> bool { false }
    fn redirect(&self, _: &[u8], _: &[u8]) {}
    fn mounted_on(&self, p: &[u8]) -> bool { self.mounts.lock().unwrap().iter().any(|m| m.as_bytes() == p) }
}

struct T { sv: Arc<Serve>, fs: Arc<RamFs>, h: H }
impl T {
    fn new() -> T { set_fillg_mode(1); let fs = RamFs::new(); T { sv: Serve::new(fs.clone(), "/"), fs, h: H::new() } }
    fn op(&self, tag: u64, paths: &[&str], extra: &[u64]) -> i64 {
        let mut a: Vec<u64> = paths.iter().map(|p| self.h.p(p)).collect();
        a.extend_from_slice(extra);
        let mut m = Message::empty();
        m.tag = tag;
        for (i, x) in a.iter().enumerate() { m.data[i * 8..i * 8 + 8].copy_from_slice(&x.to_le_bytes()); }
        let r = self.sv.handle(&self.h, &m, 1);
        i64::from_le_bytes(r.data[0..8].try_into().unwrap())
    }
    fn stat(&self, path: &str) -> Result<Attr, i64> {
        let r = self.op(VFS_STAT, &[path], &[0]);
        if r != 0 { return Err(r); }
        Ok(self.h.last.lock().unwrap().take().unwrap())
    }
    fn hook(&self, f: impl Fn(u64) + Send + Sync + 'static) { *self.fs.after_create.lock() = Some(Arc::new(f)); }
    fn unhook(&self) { *self.fs.after_create.lock() = None; }
}

fn grow(fs: &RamFs, sv: &Serve, ino: u64) {
    let sa = SetAttr { mask: sa::SIZE, size: 4096, ..Default::default() };
    fs.setattr(Ino(ino), &sa, &Cx::root()).unwrap();
    sv.drop_inode(ino);
}

/// A setattr + drop_inode of the new inode lands between create_x and the seed: the attribute seed must be skipped.
#[test]
fn create_seed_skips_attr_after_concurrent_setattr() {
    let t = T::new();
    let (fs, sv) = (t.fs.clone(), t.sv.clone());
    t.hook(move |ino| grow(&fs, &sv, ino));
    assert_eq!(t.op(VFS_MKNOD, &["/f"], &[0o644, (S_IFREG >> 12) as u64, 0]), 0);
    t.unhook();
    assert_eq!(t.stat("/f").unwrap().size, 4096, "stale size=0 attribute seeded by the create");
}

/// The source of a LINK is reachable before the call: a setattr + drop_inode during link_x must kill the attribute seed.
#[test]
fn link_seed_skips_attr_after_concurrent_setattr() {
    let t = T::new();
    assert_eq!(t.op(VFS_MKNOD, &["/s"], &[0o644, (S_IFREG >> 12) as u64, 0]), 0);
    assert_eq!(t.stat("/s").unwrap().size, 0);
    let (fs, sv) = (t.fs.clone(), t.sv.clone());
    t.hook(move |ino| grow(&fs, &sv, ino));
    assert_eq!(t.op(VFS_LINK, &["/s", "/d"], &[]), 0);
    t.unhook();
    assert_eq!(t.stat("/d").unwrap().size, 4096, "stale attribute seeded by the link");
    assert_eq!(t.stat("/s").unwrap().size, 4096);
}

/// bump_ns_gen moves only inval_seq and the epoch: a seed made after it must carry the epoch read before the call,
/// so the dentry of a name the filesystem has since lost is not served.
#[test]
fn seed_epoch_read_before_the_call() {
    let t = T::new();
    let (fs, sv) = (t.fs.clone(), t.sv.clone());
    t.hook(move |_| {
        fs.unlink(fs.root(), b"g", false, &Cx::root()).unwrap();
        sv.bump_ns_gen();
    });
    assert_eq!(t.op(VFS_MKNOD, &["/g"], &[0o644, (S_IFREG >> 12) as u64, 0]), 0);
    t.unhook();
    for _ in 0..3 { assert!(t.stat("/g").is_err(), "dentry seeded under a stale epoch was served"); }
}

/// A fill (READDIRPLUS reply) carries the epoch read before its request: a bump_ns_gen that ran meanwhile makes the
/// seeded dentry a miss even when the caller's `seq` was refreshed, so a name the filesystem lost is not served.
#[test]
fn seed_fill_uses_epoch_from_before_the_request() {
    let t = T::new();
    let root = t.fs.root();
    let e = t.fs.create(root, b"h", NewNode::Reg, 0o644, &Cx::root()).unwrap();
    let ep = t.sv.fill_epoch();
    t.fs.unlink(root, b"h", false, &Cx::root()).unwrap();
    t.sv.bump_ns_gen();
    let seq = t.sv.fill_seq();
    t.sv.seed_fill_ep(&t.h, root.0, b"h", &e, seq, ep);
    for _ in 0..3 { assert!(t.stat("/h").is_err(), "fill seeded under the epoch read after the request"); }
}

/// A listing that raced an unlink (token read before the unlink, entries applied after it) must not put the name back:
/// the unlink moves `inval_seq`, so the fill is dropped. The `fill_seq` + `fill_epoch` pair is the module token's content.
#[test]
fn fill_token_from_before_an_unlink_is_dropped() {
    let t = T::new();
    assert_eq!(t.op(VFS_MKNOD, &["/u"], &[0o644, (S_IFREG >> 12) as u64, 0]), 0);
    let ent = t.fs.lookup(t.fs.root(), b"u", &Cx::root()).unwrap();
    let (seq, ep) = (t.sv.fill_seq(), t.sv.fill_epoch());
    assert_eq!(t.op(VFS_UNLINK, &["/u"], &[]), 0);
    t.sv.seed_fill_ep(&t.h, t.fs.root().0, b"u", &ent, seq, ep);
    for _ in 0..3 { assert!(t.stat("/u").is_err(), "unlinked name resurrected by a stale fill"); }
}

/// `inval_inode_nocb` drops the generic attribute cache like `inval_inode` (the module already dropped its own).
#[test]
fn inval_inode_nocb_drops_generic_caches() {
    let t = T::new();
    assert_eq!(t.op(VFS_MKNOD, &["/n"], &[0o644, (S_IFREG >> 12) as u64, 0]), 0);
    let ino = t.fs.lookup(t.fs.root(), b"n", &Cx::root()).unwrap().ino;
    assert_eq!(t.stat("/n").unwrap().size, 0);
    let sa = SetAttr { mask: sa::SIZE, size: 4096, ..Default::default() };
    t.fs.setattr(ino, &sa, &Cx::root()).unwrap();
    t.sv.inval_inode_nocb(ino.0, 0, 0);
    assert_eq!(t.stat("/n").unwrap().size, 4096);
}

/// A missing name asked for twice is kept per CPU; every way a name can come into being ends that entry, and an unlink makes the
/// name missing again.
#[test]
fn a_kept_missing_name_ends_with_every_kind_of_create() {
    let t = T::new();
    let root = t.fs.root().0;
    let reg = (S_IFREG >> 12) as u64;
    assert_eq!(t.op(VFS_MKNOD, &["/src"], &[0o644, reg, 0]), 0);
    let make: [(&str, &dyn Fn(&str) -> i64); 6] = [
        ("mknod", &|p| t.op(VFS_MKNOD, &[p], &[0o644, reg, 0])),
        ("mkdir", &|p| t.op(VFS_MKDIR, &[p], &[0o755])),
        ("symlink", &|p| t.op(VFS_SYMLINK, &["src", p], &[])),
        ("link", &|p| t.op(VFS_LINK, &["/src", p], &[])),
        ("rename", &|p| { assert_eq!(t.op(VFS_MKNOD, &["/tmpname"], &[0o644, reg, 0]), 0); t.op(VFS_RENAME, &["/tmpname", p], &[0]) }),
        ("open", &|p| t.op(VFS_OPEN, &[p], &[0o102, 0o644]).min(0)),
    ];
    for (what, f) in make {
        let path = format!("/n-{what}");
        let name = &path.as_bytes()[1..];
        for _ in 0..4 { assert_eq!(t.stat(&path).err(), Some(-2), "{what}: missing"); }
        assert!(t.sv.__test_lc_neg(root, name), "{what}: kept per CPU");
        assert_eq!(f(&path), 0, "{what}");
        assert!(!t.sv.__test_lc_neg(root, name), "{what}: ended by the create");
        assert!(t.stat(&path).is_ok(), "{what}: found");
        let rm = if what == "mkdir" { VFS_RMDIR } else { VFS_UNLINK };
        assert_eq!(t.op(rm, &[&path], &[]), 0, "{what}: removed");
        for _ in 0..4 { assert_eq!(t.stat(&path).err(), Some(-2), "{what}: missing again"); }
    }
}

/// The name an unlink leaves behind is asked for once by the create that follows: no per-CPU entry is made for that.
#[test]
fn a_missing_name_is_not_kept_at_its_first_hit() {
    let t = T::new();
    let root = t.fs.root().0;
    let reg = (S_IFREG >> 12) as u64;
    for _ in 0..3 {
        assert_eq!(t.op(VFS_MKNOD, &["/c"], &[0o644, reg, 0]), 0);
        assert_eq!(t.op(VFS_UNLINK, &["/c"], &[]), 0);
        assert!(!t.sv.__test_lc_neg(root, b"c"));
    }
    assert_eq!(t.stat("/c").err(), Some(-2));
    assert!(!t.sv.__test_lc_neg(root, b"c"));
}

/// A name with a mount on it stays, by the path the walk ends on; the checks Linux makes before have their own answers.
#[test]
fn a_mounted_on_name_is_busy() {
    let t = T::new();
    for d in ["/d", "/d/m", "/d/n"] { assert_eq!(t.op(VFS_MKDIR, &[d], &[0o755]), 0); }
    assert_eq!(t.op(VFS_MKNOD, &["/d/f"], &[0o644, (S_IFREG >> 12) as u64, 0]), 0);
    assert_eq!(t.op(VFS_SYMLINK, &["d", "/l"], &[]), 0);
    *t.h.mounts.lock().unwrap() = vec!["/d/m", "/d/f"];
    for m in ["/d/m", "/l/m", "/d/n/../m"] {
        assert_eq!(t.op(VFS_RMDIR, &[m], &[]), -16, "{m}");
        assert_eq!(t.op(VFS_UNLINK, &[m], &[]), -21, "{m}");
        assert_eq!(t.op(VFS_RENAME, &[m, "/d/x"], &[0]), -16, "{m}");
        assert_eq!(t.op(VFS_RENAME, &["/d/n", m], &[0]), -16, "{m}");
    }
    assert_eq!(t.op(VFS_UNLINK, &["/l/f"], &[]), -16);
    assert_eq!(t.op(VFS_RMDIR, &["/l/f"], &[]), -20);
    t.h.mounts.lock().unwrap().clear();
    assert_eq!(t.op(VFS_RENAME, &["/l/m", "/l/x"], &[0]), 0);
    assert_eq!(t.op(VFS_UNLINK, &["/l/f"], &[]), 0);
}

/// A file made under the name of one that is just being unlinked stays findable: the unlink drops the new name from the
/// cache with the old one, and must not note it as missing.
#[test]
fn a_name_made_again_during_its_unlink_is_found() {
    let t = Arc::new(T::new());
    let make = |t: &T| t.op(VFS_OPEN, &["/r"], &[0o100 | 2, 0o644]);
    // (closed: an open file outlives its name)
    assert_eq!(t.op(VFS_CLOSE, &[], &[make(&t) as u64]), 0);
    let old = t.fs.lookup(t.fs.root(), b"r", &Cx::root()).unwrap().ino;
    let t2 = t.clone();
    // Without its cached attributes the old name leads nowhere, and the open makes a new file.
    *t.fs.after_unlink.lock() = Some(Arc::new(move |_| { t2.sv.drop_inode(old.0); assert!(make(&t2) >= 0) }));
    assert_eq!(t.op(VFS_UNLINK, &["/r"], &[]), 0);
    *t.fs.after_unlink.lock() = None;
    let new = t.fs.lookup(t.fs.root(), b"r", &Cx::root()).unwrap().ino;
    assert_ne!(new, old);
    for _ in 0..3 { assert_eq!(t.stat("/r").map(|a| a.nlink), Ok(1), "the new file is not found"); }
}
/// A door leads to the same files as the volume's own path, an open file keeps the way it was opened by, and a rename or an unlink made one
/// way reaches the files opened the other way.
#[test]
fn both_ways_into_a_volume() {
    for own in ["/", "/a"] {
        set_fillg_mode(1);
        let fs = RamFs::new();
        let t = T { sv: Serve::new(fs.clone(), own), fs, h: H::new() };
        t.sv.expect_doors("/d/5-");
        let a = |n: &str| if own == "/" { format!("/{n}") } else { format!("{own}/{n}") };
        let d = |n: &str| format!("/d/5-1/{n}");
        assert_eq!(t.op(VFS_MKNOD, &[&a("f")], &[0o644, (S_IFREG >> 12) as u64, 0]), 0);
        assert_eq!(t.op(VFS_MKNOD, &[&d("g")], &[0o644, (S_IFREG >> 12) as u64, 0]), 0);
        assert_eq!(t.op(VFS_MKDIR, &[&d("k")], &[0o755]), 0);
        assert_eq!(t.op(VFS_MKDIR, &["/d/5-1"], &[0o755]), -17);
        let ino = |p: &str| { t.stat(p).unwrap(); *t.h.ino.lock().unwrap() };
        for n in ["f", "g", "k"] { assert_eq!(ino(&a(n)), ino(&d(n))); }
        assert_ne!(ino(&a("f")), ino(&a("g")));
        assert_eq!(ino("/d/5-1"), ino(own));
        let path = |fid: i64| {
            let n = t.op(VFS_FD_PATH, &[], &[fid as u64, 0, 4096]);
            assert!(n > 0);
            String::from_utf8(t.h.out.lock().unwrap().clone()).unwrap()
        };
        let (fa, fd) = (t.op(VFS_OPEN, &[&a("f")], &[0, 0]), t.op(VFS_OPEN, &[&d("f")], &[0, 0]));
        assert!(fa >= 0 && fd >= 0 && path(fa) == a("f") && path(fd) == d("f"));
        assert_eq!(t.op(VFS_RENAME, &[&d("f"), &d("k/h")], &[0]), 0);
        assert_eq!((path(fa), path(fd)), (a("k/h"), d("k/h")));
        assert_eq!(t.op(VFS_RENAME, &[&a("k"), &a("m")], &[0]), 0);
        assert_eq!((path(fa), path(fd)), (a("m/h"), d("m/h")));
        // Two ways in are two mounts.
        assert_eq!(t.op(VFS_RENAME, &[&d("g"), &a("g2")], &[0]), -18);
        assert_eq!(t.op(VFS_LINK, &[&a("g"), &d("g2")], &[]), -18);
        t.sv.door_closed("/d/5-1", own);
        assert_eq!(path(fd), a("m/h"));
        assert_eq!(t.op(VFS_UNLINK, &["/d/5-2/m/h"], &[0]), 0);
        assert_eq!(path(fa), a("m/h (deleted)"));
        assert!(t.stat(&a("m/h")).is_err());
    }
}

/// Every walk of the mount reads the generation of the whole-path entries, so a change of names writes to it once before and once
/// after, however many cached things it touches. And no path that was kept before the change is served after it.
#[test]
fn a_change_of_names_moves_the_path_generation_twice() {
    let t = T::new();
    let reg = (S_IFREG >> 12) as u64;
    for d in ["/d", "/e"] { assert_eq!(t.op(VFS_MKDIR, &[d], &[0o755]), 0); }
    let warm = |p: &[&str]| for _ in 0..4 { for p in p { let _ = t.stat(p); } };
    let moved = |what: &str, seen: &[&str], f: &dyn Fn() -> i64| {
        warm(&["/d", "/e"]);
        warm(seen);
        let g = t.sv.__test_cgen();
        assert!(f() >= 0, "{what}");
        assert_eq!(t.sv.__test_cgen() - g, 2, "{what}");
    };
    moved("mknod", &["/d/a"], &|| t.op(VFS_MKNOD, &["/d/a"], &[0o644, reg, 0]));
    moved("mkdir", &["/d/k"], &|| t.op(VFS_MKDIR, &["/d/k"], &[0o755]));
    moved("symlink", &["/d/s"], &|| t.op(VFS_SYMLINK, &["a", "/d/s"], &[]));
    moved("open", &["/d/o"], &|| t.op(VFS_OPEN, &["/d/o"], &[0o302, 0o644]));
    for p in ["/d/a", "/d/k", "/d/s", "/d/o"] { assert!(t.stat(p).is_ok(), "{p}"); }
    moved("link", &["/d/a", "/e/l"], &|| t.op(VFS_LINK, &["/d/a", "/e/l"], &[]));
    assert_eq!((t.stat("/d/a").unwrap().nlink, t.stat("/e/l").unwrap().nlink), (2, 2));
    moved("rename to a new name", &["/d/o", "/d/p"], &|| t.op(VFS_RENAME, &["/d/o", "/d/p"], &[0]));
    assert_eq!(t.stat("/d/o").err(), Some(-2));
    assert!(t.stat("/d/p").is_ok());
    moved("rename over a name elsewhere", &["/d/p", "/e/l", "/d/a"], &|| t.op(VFS_RENAME, &["/d/p", "/e/l"], &[0]));
    assert_eq!(t.stat("/d/p").err(), Some(-2));
    assert_eq!((t.stat("/d/a").unwrap().nlink, t.stat("/e/l").unwrap().nlink), (1, 1));
    moved("exchange", &["/d/a", "/e/l"], &|| t.op(VFS_RENAME, &["/d/a", "/e/l"], &[RenameFlags::EXCHANGE as u64]));
    moved("rename of a directory", &["/d/k", "/e/k"], &|| t.op(VFS_RENAME, &["/d/k", "/e/k"], &[0]));
    assert_eq!(t.stat("/d/k").err(), Some(-2));
    assert!(t.stat("/e/k").is_ok());
    moved("unlink", &["/d/a"], &|| t.op(VFS_UNLINK, &["/d/a"], &[]));
}

/// drop_caches leaves the names of files in memory (Linux: tmpfs holds its dentries); those of a disk go. Short memory frees both.
#[test]
fn drop_caches_keeps_the_names_of_files_in_memory() {
    for disk in [false, true] {
        let fs = RamFs::new();
        fs.probe.back.store(disk, std::sync::atomic::Ordering::Relaxed);
        let t = T { sv: Serve::new(fs.clone(), "/"), fs: fs.clone(), h: H::new() };
        assert_eq!(t.op(VFS_MKDIR, &["/d"], &[0o755]), 0);
        assert!(t.stat("/d").is_ok());
        assert_eq!(t.sv.drop_names() != 0, disk);
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = asked.clone();
        *fs.probe.on_lookup.lock() = Some(Arc::new(move |_: &[u8]| { n.fetch_add(1, std::sync::atomic::Ordering::SeqCst); }));
        assert!(t.stat("/d").is_ok());
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), disk as usize);
        assert!(t.sv.shrink_names() != 0);
        assert!(t.stat("/d").is_ok());
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1 + disk as usize);
    }
}
