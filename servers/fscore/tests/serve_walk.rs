//! Host tests for `serve::Serve::walk`: chroot jail floor and fail-closed ACL loading.
use fscore::serve::{Host, Serve, Wr};
use fscore::testfs::RamFs;
use fscore::proto::VFS_LINK;
use fscore::*;
use ipc::Message;
use std::sync::{Arc, Mutex};

struct FakeHost { jail: Vec<u8>, redirects: Mutex<Vec<(Vec<u8>, Vec<u8>)>> }
impl FakeHost { fn new(j: &str) -> FakeHost { FakeHost { jail: j.as_bytes().to_vec(), redirects: Mutex::new(vec![]) } } }
impl Host for FakeHost {
    fn cred(&self, _: u32) -> xattr::Cred { xattr::Cred::ROOT }
    fn cstr<'a>(&self, _: u64) -> &'a [u8] { b"" }
    fn put(&self, _: u64, _: &[u8]) -> bool { true }
    fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
    fn write_statfs(&self, _: u64, _: &StatFs) {}
    fn now_ns(&self) -> u64 { 0 }
    fn strict_links(&self) -> bool { false }
    fn redirect(&self, w: &[u8], to: &[u8]) { self.redirects.lock().unwrap().push((w.to_vec(), to.to_vec())); }
    fn jail_root(&self) -> Vec<u8> { self.jail.clone() }
}

fn tree() -> (Arc<RamFs>, u64, u64) {
    let fs = RamFs::new();
    let cx = Cx::root();
    let root = fs.root();
    let mk = |d: Ino, n: &[u8], k: NewNode| fs.create(d, n, k, 0o755, &cx).unwrap().ino;
    let etc = mk(root, b"etc", NewNode::Dir);
    let host_shadow = mk(etc, b"shadow", NewNode::Reg).0;
    let jail = mk(root, b"jail", NewNode::Dir);
    let jetc = mk(jail, b"etc", NewNode::Dir);
    let jail_shadow = mk(jetc, b"shadow", NewNode::Reg).0;
    mk(jail, b"l", NewNode::Symlink(b"/etc/shadow"));
    mk(jail, b"up", NewNode::Symlink(b"../../../etc/shadow"));
    mk(jail, b"dd", NewNode::Symlink(b"/../../etc/shadow"));
    (fs, host_shadow, jail_shadow)
}

fn go(sv: &Serve, h: &FakeHost, prefix: &str, rel: &str) -> Result<u64, Wr> {
    let full = format!("{}{}", if prefix == "/" { "" } else { prefix }, rel);
    let c = xattr::Cred::ROOT;
    sv.walk(h, rel.as_bytes(), full.as_bytes(), true, &c, &Cx::root()).map(|n| n.ino)
}

#[test]
fn jail_in_volume_stays_inside() {
    for prefix in ["/mnt", "/"] {
        let (fs, _host_shadow, jail_shadow) = tree();
        let sv = Serve::new(fs, if prefix == "/" { "/" } else { "/mnt" });
        let jroot = if prefix == "/" { "/jail".to_string() } else { "/mnt/jail".to_string() };
        let h = FakeHost::new(&jroot);
        for l in ["/jail/l", "/jail/up", "/jail/dd"] {
            let r = go(&sv, &h, prefix, l);
            assert!(matches!(r, Ok(i) if i == jail_shadow), "{prefix} {l}");
        }
        assert!(h.redirects.lock().unwrap().is_empty());
        // Not jailed: the absolute link leaves via a redirect (the VFS re-resolves it at "/").
        let h2 = FakeHost::new("");
        assert!(matches!(go(&sv, &h2, prefix, "/jail/l"), Err(Wr::Redirect)));
    }
}

#[test]
fn jail_above_volume_prefixes_redirect() {
    let (fs, _, _) = tree();
    let sv = Serve::new(fs, "/mnt/xfs");
    let h = FakeHost::new("/mnt");
    assert!(matches!(go(&sv, &h, "/mnt/xfs", "/jail/l"), Err(Wr::Redirect)));
    let r = h.redirects.lock().unwrap();
    assert_eq!(r[0].1, b"/mnt/etc/shadow".to_vec());
}

#[test]
fn dotdot_needs_exec_on_dir_being_left() {
    let fs = RamFs::new();
    let cx = Cx::root();
    let root = fs.root();
    let b = fs.create(root, b"b", NewNode::Dir, 0o000, &cx).unwrap().ino;
    let _ = b;
    let sv = Serve::new(fs, "/");
    let h = FakeHost::new("");
    let user = xattr::Cred::new(1000, 1000);
    let r = sv.walk(&h, b"/b/..", b"/b/..", true, &user, &Cx::root());
    assert!(matches!(r, Err(Wr::E(e)) if e == EACCES));
}

/// Delegates to a RamFs but advertises ACL support and answers the ACL xattr as configured.
struct AclFs { inner: Arc<RamFs>, acl: R<Vec<u8>> }
impl SuperOps for AclFs {
    fn info(&self) -> FsInfo { let mut i = self.inner.info(); i.features = FsFeatures(FsFeatures::XATTR | FsFeatures::ACL); i }
    fn root(&self) -> Ino { self.inner.root() }
    fn statfs(&self) -> R<StatFs> { self.inner.statfs() }
    fn sync_fs(&self, w: bool) -> R<()> { self.inner.sync_fs(w) }
    fn iget(&self, i: Ino, g: Gen) -> R<Attr> { self.inner.iget(i, g) }
}
impl InodeOps for AclFs {
    fn lookup(&self, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { self.inner.lookup(d, n, cx) }
    fn getattr(&self, i: Ino) -> R<Attr> { self.inner.getattr(i) }
    fn setattr(&self, i: Ino, s: &SetAttr, cx: &Cx) -> R<Attr> { self.inner.setattr(i, s, cx) }
    fn readdir(&self, d: Ino, c: u64, p: bool, s: &mut dyn DirSink) -> R<()> { self.inner.readdir(d, c, p, s) }
    fn readlink(&self, i: Ino, o: &mut Vec<u8>) -> R<()> { self.inner.readlink(i, o) }
    fn create(&self, d: Ino, n: &[u8], k: NewNode<'_>, m: u32, cx: &Cx) -> R<Entry> { self.inner.create(d, n, k, m, cx) }
    fn link(&self, i: Ino, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { self.inner.link(i, d, n, cx) }
    fn unlink(&self, d: Ino, n: &[u8], r: bool, cx: &Cx) -> R<()> { self.inner.unlink(d, n, r, cx) }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> { self.inner.rename(od, on, nd, nn, f, cx) }
    fn xattr_get(&self, i: Ino, ns: XattrNs, n: &[u8], out: &mut Vec<u8>) -> R<usize> {
        if ns == XattrNs::System && n == b"posix_acl_access" {
            return match &self.acl { Ok(v) => { out.extend_from_slice(v); Ok(v.len()) } Err(e) => Err(*e) };
        }
        self.inner.xattr_get(i, ns, n, out)
    }
}
impl FileOps for AclFs { fn fsync(&self, i: Ino, f: Fh, d: bool) -> R<()> { self.inner.fsync(i, f, d) } }
impl AddressSpaceOps for AclFs {}

fn acl_walk(acl: R<Vec<u8>>) -> Result<u64, Wr> {
    let inner = RamFs::new();
    inner.create(inner.root(), b"f", NewNode::Reg, 0o644, &Cx::root()).unwrap();
    let sv = Serve::new(Arc::new(AclFs { inner, acl }), "/");
    sv.walk(&FakeHost::new(""), b"/f", b"/f", true, &xattr::Cred::new(1000, 1000), &Cx::root()).map(|n| n.ino)
}

#[test]
fn acl_fail_closed() {
    assert!(acl_walk(Err(ENODATA)).is_ok());          // no ACL: mode bits decide
    assert!(acl_walk(Err(EOPNOTSUPP)).is_ok());
    assert!(matches!(acl_walk(Err(EINVAL)), Err(Wr::E(e)) if e == EIO)); // undecodable
    assert!(matches!(acl_walk(Err(EIO)), Err(Wr::E(e)) if e == EIO));    // unreadable
}

// A gated directory is asked on every walk, also when its children are cached (R1: no dcache bypass).
#[test]
fn gated_dir_checked_on_cached_lookup() {
    use fscore::synth::{Gate, Spec, Synth};
    let fs = Synth::new("proc");
    let g: Gate = Arc::new(|a, cx| { assert!(matches!(a, Access::Search)); if cx.pid == 1 { Ok(0) } else { Err(EACCES) } });
    let d = fs.add(fscore::synth::ROOT, b"fd", Spec::dir(0o555).gated(g)).unwrap();
    fs.add(d, b"0", Spec::text("x")).unwrap();
    let sv = Serve::new(fs, "/");
    let h = FakeHost::new("");
    let walk = |pid: u32| { let mut cx = Cx::root(); cx.pid = pid; sv.walk(&h, b"/fd/0", b"/fd/0", true, &xattr::Cred::ROOT, &cx).map(|n| n.ino) };
    assert!(walk(1).is_ok());
    assert!(walk(1).is_ok()); // now cached
    assert!(matches!(walk(2), Err(Wr::E(e)) if e == EACCES));
    assert!(walk(1).is_ok());
}

/// The gate is asked once for each walk through its directory, its error is the walk's, and a changed answer counts at once.
#[test]
fn a_gate_is_asked_once_per_walk() {
    use fscore::synth::{Gate, Spec, Synth};
    use std::sync::atomic::{AtomicI32, AtomicU32, Ordering::SeqCst};
    let (asked, answer) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicI32::new(0)));
    let (a2, n2) = (asked.clone(), answer.clone());
    let g: Gate = Arc::new(move |_a, _cx| { a2.fetch_add(1, SeqCst); if n2.load(SeqCst) == 0 { Ok(0) } else { Err(ENOENT) } });
    let fs = Synth::new("proc");
    let d = fs.add(fscore::synth::ROOT, b"fd", Spec::dir(0o555).gated(g)).unwrap();
    let e = fs.add(d, b"sub", Spec::dir(0o555)).unwrap();
    fs.add(e, b"0", Spec::text("x")).unwrap();
    let sv = Serve::new(fs, "/");
    let h = FakeHost::new("");
    let walk = || sv.walk(&h, b"/fd/sub/0", b"/fd/sub/0", true, &xattr::Cred::ROOT, &Cx::root()).map(|n| n.ino);
    for i in 1..5 {
        assert!(walk().is_ok());
        assert_eq!(asked.load(SeqCst), i);
    }
    answer.store(1, SeqCst);
    assert!(matches!(walk(), Err(Wr::E(e)) if e == ENOENT));
    answer.store(0, SeqCst);
    assert!(walk().is_ok());
}

/// The links of `/proc/<pid>/fd`: the gate of the folder lets in whom the mode keeps out and keeps out whom the mode lets in; the
/// links have a mode and a size of their own, and a text that may be refused.
#[test]
fn a_gate_that_decides_and_a_link_that_refuses() {
    use fscore::synth::{Gate, Spec, Synth};
    let fs = Synth::new("proc");
    let g: Gate = Arc::new(|_a, cx| if cx.pid == 1 { Ok(0) } else { Err(EACCES) });
    let d = fs.add(fscore::synth::ROOT, b"fd", Spec::dir(0o500).gated(g).gate_decides()).unwrap();
    fs.add(d, b"0", Spec::link_try(Arc::new(|o, _cx| { o.extend_from_slice(b"pipe:[7]"); Ok(()) }), 64).with_mode(0o300)).unwrap();
    fs.add(d, b"1", Spec::link_try(Arc::new(|_o, _cx| Err(EACCES)), 0)).unwrap();
    let sv = Serve::new(fs.clone(), "/");
    let h = FakeHost::new("");
    let user = xattr::Cred::new(1000, 1000);
    for (pid, c) in [(1, &user), (2, &xattr::Cred::ROOT), (1, &user)] {
        let mut cx = Cx::root();
        cx.pid = pid;
        let walk = |p: &str| sv.walk(&h, p.as_bytes(), p.as_bytes(), false, c, &cx);
        for p in ["/fd/0", "/fd/../fd/0"] {
            match walk(p) {
                Ok(n) => assert_eq!((pid, n.v.attr.mode, n.v.attr.size), (1, S_IFLNK | 0o300, 64), "{p}"),
                Err(Wr::E(e)) => assert_eq!((pid, e), (2, EACCES), "{p}"),
                Err(_) => panic!("{p}"),
            }
        }
        assert!(walk("/fd").is_ok());
    }
    let mut t = vec![];
    assert_eq!(fs.readlink(Ino(fs.child(d, b"0").unwrap()), &mut t), Ok(()));
    assert_eq!(t, b"pipe:[7]");
    assert_eq!(fs.readlink(Ino(fs.child(d, b"1").unwrap()), &mut t), Err(EACCES));
}

/// `/7` is another process for a caller with a pid namespace of its own: neither finds what the walk of the other one left behind,
/// each object keeps its node and start token, and a name that is the same for everybody is cached for both.
#[test]
fn a_root_name_of_ones_own_is_not_cached_for_others() {
    use fscore::synth::{DirProvider, Spec, Synth};
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    static INNER: AtomicBool = AtomicBool::new(false);
    struct Pids;
    impl DirProvider for Pids {
        fn per_caller(&self) -> bool { true }
        fn lookup(&self, name: &[u8]) -> Option<Spec> { self.lookup_key(self.key(name).as_deref().unwrap_or(name)) }
        fn key(&self, name: &[u8]) -> Option<Vec<u8>> { INNER.load(SeqCst).then(|| [&[1u8][..], name].concat()) }
        fn lookup_key(&self, key: &[u8]) -> Option<Spec> {
            match key { b"7" => Some(Spec::dir(0o555).owned(1, 1)), [1, b'7'] => Some(Spec::dir(0o555).owned(2, 2)), _ => None }
        }
        fn token(&self, key: &[u8]) -> u64 { key.len() as u64 }
        fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> { if idx == 0 { Some((b"7".to_vec(), self.lookup(b"7")?)) } else { None } }
    }
    let fs = Synth::new("proc");
    fs.add(fscore::synth::ROOT, b"stat", Spec::text("x")).unwrap();
    fs.set_provider(fscore::synth::ROOT, Arc::new(Pids)).unwrap();
    let mut sv = Serve::new(fs.clone(), "/");
    Arc::get_mut(&mut sv).unwrap().set_own_names(|| INNER.load(SeqCst));
    let h = FakeHost::new("");
    let walk = |p: &str| match sv.walk(&h, p.as_bytes(), p.as_bytes(), true, &xattr::Cred::ROOT, &Cx::root()) { Ok(n) => (n.ino, n.v.attr.uid), Err(_) => panic!("{p}") };
    let outer = walk("/7");
    let stat = walk("/stat");
    INNER.store(true, SeqCst);
    let inner = walk("/7");
    assert_eq!((outer.1, inner.1), (1, 2));
    assert_ne!(outer.0, inner.0);
    assert_eq!(walk("/stat"), stat);
    INNER.store(false, SeqCst);
    assert_eq!(walk("/7"), outer);
    // Whoever asks: both nodes are what they were.
    for on in [false, true] {
        INNER.store(on, SeqCst);
        assert_eq!(fs.getattr(Ino(outer.0)).unwrap().uid, 1);
        assert_eq!(fs.getattr(Ino(inner.0)).unwrap().uid, 2);
    }
    INNER.store(false, SeqCst);
}

// Lane cu4: the per-CPU component cache is validated by dentry/inode shard generations. An unlink that
// invalidates `(dir, name)` must kill that entry (and only that), and a create of the same name afterwards
// must be seen by the next walk, with the old inode never answered again.
#[test]
fn component_cache_follows_unlink_and_create() {
    let fs = RamFs::new();
    let cx = Cx::root();
    let root = fs.root();
    let d = fs.create(root, b"d", NewNode::Dir, 0o755, &cx).unwrap().ino;
    let a = fs.create(d, b"a", NewNode::Reg, 0o644, &cx).unwrap().ino;
    let b = fs.create(d, b"b", NewNode::Reg, 0o644, &cx).unwrap().ino;
    let sv = Serve::new(fs.clone(), "/");
    let h = FakeHost::new("");
    let walk = |p: &str| sv.walk(&h, p.as_bytes(), p.as_bytes(), true, &xattr::Cred::ROOT, &cx).map(|n| n.ino);
    let ok = |p: &str| match walk(p) { Ok(i) => i, Err(_) => panic!("walk {} failed", p) };
    for _ in 0..3 { assert_eq!(ok("/d/a"), a.0); assert_eq!(ok("/d/b"), b.0); } // fills lc
    // unlink a: the layer above the fs call invalidates the entry and the parent's attributes
    fs.unlink(d, b"a", false, &cx).unwrap();
    sv.inval_entry(d.0, b"a");
    sv.drop_inode(d.0);
    sv.drop_inode(a.0);
    assert!(matches!(walk("/d/a"), Err(Wr::E(e)) if e == ENOENT));
    assert!(matches!(walk("/d/a"), Err(Wr::E(e)) if e == ENOENT)); // negative dentry
    assert_eq!(ok("/d/b"), b.0); // untouched sibling still answers
    // create the name again: new inode, the negative entry must not survive
    let a2 = fs.create(d, b"a", NewNode::Reg, 0o644, &cx).unwrap();
    sv.inval_entry(d.0, b"a");
    sv.drop_inode(d.0);
    sv.seed_at(&h, d.0, b"a", &a2, sv.seed_tk(d.0, b"a"));
    for _ in 0..3 { assert_eq!(ok("/d/a"), a2.ino.0); }
    assert_ne!(a2.ino.0, a.0);
}

/// A lookup's negative fill (made from a pre-create filesystem answer) must never replace the positive dentry a
/// create seeded, nor land after the create's invalidation: the stale-negative-forever race of the mount storm.
#[test]
fn negative_fill_never_overwrites_a_create() {
    let fs = RamFs::new();
    let cx = Cx::root();
    let root = fs.root();
    let sv = Serve::new(fs.clone(), "/");
    let h = FakeHost::new("");
    let walk = |p: &str| sv.walk(&h, p.as_bytes(), p.as_bytes(), true, &xattr::Cred::ROOT, &cx).map(|n| n.ino);
    // Case 1: the fill read its seq before the create; the create invalidates, the fill arrives after.
    let seq = sv.__test_tk(root.0, b"x");
    let x = fs.create(root, b"x", NewNode::Reg, 0o644, &cx).unwrap();
    sv.inval_entry(root.0, b"x");
    sv.drop_inode(root.0);
    sv.__test_fill_neg(&h, root.0, b"x", seq);
    assert!(matches!(walk("/x"), Ok(i) if i == x.ino.0), "stale negative fill survived an invalidation");
    // Case 2 (tests the overwrite POLICY of fills, not a linearizable interleaving): seq unchanged since the fill read it, but a seeded positive dentry is already there.
    let y = fs.create(root, b"y", NewNode::Reg, 0o644, &cx).unwrap();
    let seq = sv.__test_tk(root.0, b"y");
    sv.seed_at(&h, root.0, b"y", &y, seq);
    sv.__test_fill_neg(&h, root.0, b"y", seq);
    for _ in 0..3 { assert!(matches!(walk("/y"), Ok(i) if i == y.ino.0), "negative fill overwrote a seeded dentry"); }
}

/// unlink vs create of the same name: unlink's negative dentry (checked at seq0 + 3 under the bucket lock) must not
/// replace the positive dentry a concurrent create seeded after unlink's own three invalidations.
#[test]
fn unlink_negative_never_overwrites_a_create() {
    let fs = RamFs::new();
    let cx = Cx::root();
    let root = fs.root();
    let sv = Serve::new(fs.clone(), "/");
    let h = FakeHost::new("");
    let walk = |p: &str| sv.walk(&h, p.as_bytes(), p.as_bytes(), true, &xattr::Cred::ROOT, &cx).map(|n| n.ino);
    let a = fs.create(root, b"u", NewNode::Reg, 0o644, &cx).unwrap();
    let seq0 = sv.__test_tk(root.0, b"u");
    fs.unlink(root, b"u", false, &cx).unwrap();
    sv.inval_entry(root.0, b"u"); sv.drop_inode(root.0); sv.drop_inode(a.ino.0); // seq0 + 3
    // the create of the same name runs now: fs.create, drop_inode, seed
    let sq = sv.__test_tk(root.0, b"u");
    let b = fs.create(root, b"u", NewNode::Reg, 0o644, &cx).unwrap();
    sv.drop_inode(root.0);
    sv.seed_at(&h, root.0, b"u", &b, sv.__test_exp(sq, 1, 0));
    // unlink resumes: its negative insert must be refused (seq moved past seq0 + 3)
    sv.__test_unlink_neg(&h, root.0, b"u", seq0);
    for _ in 0..3 { assert!(matches!(walk("/u"), Ok(i) if i == b.ino.0), "unlink's negative dentry overwrote a create"); }
}

/// The same when the create's seed is refused at its last check, because unlink invalidated the name after the first one:
/// the refused seed must still keep unlink from noting the name as missing.
#[test]
fn unlink_negative_is_refused_after_a_refused_seed() {
    let fs = RamFs::new();
    let cx = Cx::root();
    let root = fs.root();
    let sv = Serve::new(fs.clone(), "/");
    let h = FakeHost::new("");
    let walk = |p: &str| sv.walk(&h, p.as_bytes(), p.as_bytes(), true, &xattr::Cred::ROOT, &cx).map(|n| n.ino);
    let a = fs.create(root, b"w", NewNode::Reg, 0o644, &cx).unwrap();
    let was = sv.__test_gone_tk(root.0, b"w");
    fs.unlink(root, b"w", false, &cx).unwrap();
    let sq = sv.__test_tk(root.0, b"w");
    let b = fs.create(root, b"w", NewNode::Reg, 0o644, &cx).unwrap();
    sv.inval_entry(root.0, b"w"); sv.drop_inode(root.0); sv.drop_inode(a.ino.0);
    sv.__test_seed_last(root.0, b"w", &b, sv.__test_exp(sq, 1, 0));
    sv.__test_unlink_neg_at(&h, root.0, b"w", was);
    for _ in 0..3 { assert!(matches!(walk("/w"), Ok(i) if i == b.ino.0), "the new file is noted as missing"); }
}

/// create vs unlink of the new name: the create's seed (carrying the seq it expected) must not cache a positive
/// dentry for an inode a complete unlink retired in between.
#[test]
fn create_seed_skipped_after_unlink() {
    let fs = RamFs::new();
    let cx = Cx::root();
    let root = fs.root();
    let sv = Serve::new(fs.clone(), "/");
    let h = FakeHost::new("");
    let walk = |p: &str| sv.walk(&h, p.as_bytes(), p.as_bytes(), true, &xattr::Cred::ROOT, &cx).map(|n| n.ino);
    let sq = sv.__test_tk(root.0, b"z");
    let e = fs.create(root, b"z", NewNode::Reg, 0o644, &cx).unwrap();
    sv.drop_inode(root.0); // create's own bump: sq + 1
    // a whole unlink of the new name completes before the create's seed
    fs.unlink(root, b"z", false, &cx).unwrap();
    sv.inval_entry(root.0, b"z"); sv.drop_inode(root.0); sv.drop_inode(e.ino.0);
    sv.seed_at(&h, root.0, b"z", &e, sv.__test_exp(sq, 1, 0));
    for _ in 0..3 { assert!(matches!(walk("/z"), Err(Wr::E(en)) if en == ENOENT), "seed cached an unlinked inode"); }
}

/// READDIRPLUS-style fill: a listing read before an unlink must not re-cache the unlinked name afterwards.
#[test]
fn seed_fill_dropped_after_unlink() {
    let fs = RamFs::new();
    let cx = Cx::root();
    let root = fs.root();
    let sv = Serve::new(fs.clone(), "/");
    let h = FakeHost::new("");
    let walk = |p: &str| sv.walk(&h, p.as_bytes(), p.as_bytes(), true, &xattr::Cred::ROOT, &cx).map(|n| n.ino);
    let e = fs.create(root, b"w", NewNode::Reg, 0o644, &cx).unwrap();
    let seq = sv.fill_seq(); // before the listing request
    fs.unlink(root, b"w", false, &cx).unwrap();
    sv.inval_entry(root.0, b"w"); sv.drop_inode(root.0); sv.drop_inode(e.ino.0);
    sv.seed_fill(&h, root.0, b"w", &e, seq); // the stale listing arrives
    for _ in 0..3 { assert!(matches!(walk("/w"), Err(Wr::E(en)) if en == ENOENT), "stale listing re-cached an unlinked name"); }
}

/// A create whose seed loses the race against an unrelated invalidation must still retire the stale negative
/// dentry an earlier lookup left for the name (ostree "opendir staging-N: ENOENT").
#[test]
fn lost_create_seed_retires_stale_negative() {
    let fs = RamFs::new();
    let cx = Cx::root();
    let root = fs.root();
    let sv = Serve::new(fs.clone(), "/");
    let h = FakeHost::new("");
    let walk = |p: &str| sv.walk(&h, p.as_bytes(), p.as_bytes(), true, &xattr::Cred::ROOT, &cx).map(|n| n.ino);
    assert!(walk("/s").is_err()); // caches a negative dentry
    let sq = sv.__test_tk(root.0, b"s");
    let e = fs.create(root, b"s", NewNode::Reg, 0o644, &cx).unwrap();
    sv.drop_inode(root.0);
    sv.drop_inode(12345); // unrelated concurrent invalidation (moves the mount-wide counter, not the name's shard)
    sv.inval_entry(root.0, b"s"); // the name's own shard moves: this seed is lost in both modes
    sv.seed_at(&h, root.0, b"s", &e, sv.__test_exp(sq, 1, 0));
    assert!(matches!(walk("/s"), Ok(i) if i == e.ino.0), "stale negative dentry survived a lost seed");
}

/// N parallel creates in one directory after negative lookups: no ENOENT for any created name, and lost seeds do not
/// cascade (retiring does not move inval_seq).
#[test]
fn parallel_creates_never_enoent() {
    let fs = RamFs::new();
    let root = fs.root();
    let sv = std::sync::Arc::new(Serve::new(fs.clone(), "/"));
    let names: Vec<String> = (0..64).map(|i| format!("n{i}")).collect();
    {
        let h = FakeHost::new("");
        let cx = Cx::root();
        for n in &names { let p = format!("/{n}"); assert!(sv.walk(&h, p.as_bytes(), p.as_bytes(), true, &xattr::Cred::ROOT, &cx).is_err()); }
    }
    let mut th = vec![];
    for t in 0..4 {
        let (fs, sv, names) = (fs.clone(), sv.clone(), names.clone());
        th.push(std::thread::spawn(move || {
            let (h, cx) = (FakeHost::new(""), Cx::root());
            for n in names.iter().skip(t).step_by(4) {
                let sq = sv.__test_tk(root.0, n.as_bytes());
                let e = fs.create(root, n.as_bytes(), NewNode::Reg, 0o644, &cx).unwrap();
                sv.drop_inode(root.0);
                sv.seed_at(&h, root.0, n.as_bytes(), &e, sv.__test_exp(sq, 1, 0));
                let p = format!("/{n}");
                let r = sv.walk(&h, p.as_bytes(), p.as_bytes(), true, &xattr::Cred::ROOT, &cx).map(|x| x.ino);
                assert!(matches!(r, Ok(i) if i == e.ino.0), "ENOENT/stale for {n}");
            }
        }));
    }
    for t in th { t.join().unwrap(); }
    // inval_seq moved only by the creators' own drop_inode calls (one each): retiring added nothing.
    assert_eq!(sv.__test_inval_seq(), 64);
}

/// Per-shard fill guards: a mutation of an unrelated name no longer cancels a fill or a create's seed (it did with the
/// mount-wide counter), while a mutation of the SAME name still does.
#[test]
fn unrelated_mutations_do_not_cancel_fills() {
    if !Serve::__test_fillg() { return; }
    let fs = RamFs::new();
    let cx = Cx::root();
    let root = fs.root();
    let sv = Serve::new(fs.clone(), "/");
    let h = FakeHost::new("");
    let walk = |p: &str| sv.walk(&h, p.as_bytes(), p.as_bytes(), true, &xattr::Cred::ROOT, &cx).map(|n| n.ino);
    let sq = sv.__test_tk(root.0, b"k");
    let e = fs.create(root, b"k", NewNode::Reg, 0o644, &cx).unwrap();
    sv.drop_inode(root.0);
    // unrelated names churn between the create and its seed: collect names in other shards
    for i in 0..8 { let n = format!("other{i}"); sv.inval_entry(root.0, n.as_bytes()); sv.drop_inode(root.0); }
    let before = sv.__test_tk(root.0, b"k");
    sv.seed_at(&h, root.0, b"k", &e, sv.__test_exp(sq, 1, 0));
    assert_eq!(before, sq, "unrelated names moved this name's shard");
    assert!(matches!(walk("/k"), Ok(i) if i == e.ino.0));
    assert_eq!(sv.stats.get(fscore::serve::Stat::DMiss), 0, "the seed was lost, the walk had to ask the filesystem");
}

/// Negative lookups vs concurrent unlink/create, same and different directories, 4 threads: after every create returns
/// the name resolves (never a stale negative); after every unlink returns it does not (never a stale positive).
#[test]
fn negative_lookup_vs_unlink_create_threads() {
    let fs = RamFs::new();
    let cx0 = Cx::root();
    let root = fs.root();
    let d1 = fs.create(root, b"d1", NewNode::Dir, 0o755, &cx0).unwrap();
    let d2 = fs.create(root, b"d2", NewNode::Dir, 0o755, &cx0).unwrap();
    let sv = std::sync::Arc::new(Serve::new(fs.clone(), "/"));
    let mut th = vec![];
    for t in 0..4u64 {
        let (fs, sv) = (fs.clone(), sv.clone());
        // threads 0,1 share d1 and the name "shared"; threads 2,3 use d2 with private names plus the shared one
        let dir = if t < 2 { d1.ino } else { d2.ino };
        th.push(std::thread::spawn(move || {
            let (h, cx) = (FakeHost::new(""), Cx::root());
            let dn = if t < 2 { "d1" } else { "d2" };
            for i in 0..300 {
                for nm in [format!("p{t}"), "shared".to_string()] {
                    let p = format!("/{dn}/{nm}");
                    let w = |p: &str| sv.walk(&h, p.as_bytes(), p.as_bytes(), true, &xattr::Cred::ROOT, &cx).map(|n| n.ino);
                    let own = nm != "shared";
                    let _ = w(&p); // maybe caches a negative
                    let tk = sv.__test_tk(dir.0, nm.as_bytes());
                    match fs.create(dir, nm.as_bytes(), NewNode::Reg, 0o644, &cx) {
                        Ok(e) => {
                            sv.drop_inode(dir.0);
                            sv.seed_at(&h, dir.0, nm.as_bytes(), &e, sv.__test_exp(tk, 1, 0));
                            if own { assert!(w(&p).is_ok(), "stale negative for own name {p} iter {i}"); }
                            let g0 = sv.__test_tk(dir.0, nm.as_bytes());
                            if fs.unlink(dir, nm.as_bytes(), false, &cx).is_ok() {
                                sv.inval_entry(dir.0, nm.as_bytes()); sv.drop_inode(dir.0); sv.drop_inode(e.ino.0);
                                let _ = g0;
                                if own { assert!(w(&p).is_err(), "stale positive for own name {p} iter {i}"); }
                            }
                        }
                        Err(_) => { // the other thread holds it: just look it up (either answer is legal, no panic)
                            let _ = w(&p);
                        }
                    }
                }
            }
        }));
    }
    for t in th { t.join().unwrap(); }
}

/// The device node and the path it really has come from one walk; anything else is no answer.
#[test]
fn device_at_tells_where_the_node_is() {
    let fs = RamFs::new();
    let cx = Cx::root();
    let root = fs.root();
    let mk = |d: Ino, n: &[u8], k: NewNode| fs.create(d, n, k, 0o666, &cx).unwrap().ino;
    let s = mk(root, b"s", NewNode::Dir);
    mk(s, b"in", NewNode::Chr(0x103));
    mk(root, b"out", NewNode::Chr(0x105));
    mk(s, b"file", NewNode::Reg);
    mk(s, b"up", NewNode::Symlink(b"../out"));
    mk(s, b"stay", NewNode::Symlink(b"in"));
    mk(s, b"abs", NewNode::Symlink(b"/s/in"));
    for prefix in ["/", "/mnt"] {
        let sv = Serve::new(fs.clone(), prefix);
        let h = FakeHost::new("");
        let p = if prefix == "/" { "" } else { prefix };
        let at = |n: &str, fl: u64| sv.device_at(&h, format!("{p}/s/{n}").as_bytes(), fl, 1).map(|(c, l, _)| ((-c - (1 << 40)) as u32, String::from_utf8(l).unwrap()));
        assert_eq!(at("in", 0), Some((0x103, format!("{p}/s/in"))));
        assert_eq!(at("stay", 0), Some((0x103, format!("{p}/s/in"))));
        assert_eq!(at("up", 0), Some((0x105, format!("{p}/out"))));
        for (n, fl) in [("file", 0), ("none", 0), ("abs", 0), ("up", 0o400000), ("in", 0o10000000)] { assert_eq!(at(n, fl), None, "{n}"); }
    }
}

/// Behind a link or `..` the walk asks at every step whether something is mounted there, goes on there with the rest of the path as it
/// is, and has checked the directories up to it.
#[test]
fn links_over_mount_points_redirect() {
    struct H { base: FakeHost, asked: Mutex<Vec<(String, String)>>, user: bool }
    impl Host for H {
        fn cred(&self, _: u32) -> xattr::Cred { if self.user { xattr::Cred::new(1000, 1000) } else { xattr::Cred::ROOT } }
        fn cstr<'a>(&self, _: u64) -> &'a [u8] { b"" }
        fn put(&self, _: u64, _: &[u8]) -> bool { true }
        fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
        fn write_statfs(&self, _: u64, _: &StatFs) {}
        fn now_ns(&self) -> u64 { 0 }
        fn strict_links(&self) -> bool { false }
        fn redirect(&self, w: &[u8], to: &[u8]) { self.base.redirect(w, to) }
        // Mounted: /mnt/d/m, and /mnt/d/plain has a file system `z`. The name of `up` is another one than the parent's.
        fn may_lead(&self, name: &[u8]) -> bool { name == b"m" || name == b"z" }
        fn step_leads(&self, _: &[u8], dir: &[u8], name: &[u8]) -> Option<Vec<u8>> {
            let s = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap();
            self.asked.lock().unwrap().push((s(dir), s(name)));
            let p = [dir, b"/", name].concat();
            if p == b"/mnt/d/m" || p == b"/mnt/d/plain/z" { Some(p) } else { None }
        }
    }
    let fs = RamFs::new();
    let cx = Cx::root();
    let root = fs.root();
    let mk = |d: Ino, n: &[u8], k: NewNode, m: u32| fs.create(d, n, k, m, &cx).unwrap().ino;
    let d = mk(root, b"d", NewNode::Dir, 0o755);
    for n in [&b"m"[..], b"plain"] { let x = mk(d, n, NewNode::Dir, 0o755); mk(x, b"f", NewNode::Reg, 0o644); mk(x, b"z", NewNode::Dir, 0o755); }
    let deep = mk(d, b"deep", NewNode::Dir, 0o755);
    let low = mk(deep, b"low", NewNode::Dir, 0o755);
    mk(deep, b"f", NewNode::Reg, 0o644);
    mk(low, b"m", NewNode::Dir, 0o755);
    let shut = mk(d, b"shut", NewNode::Dir, 0o700);
    mk(shut, b"in", NewNode::Dir, 0o755);
    for (n, to) in [(&b"over"[..], &b"m"[..]), (b"beside", b"plain"), (b"cur", b"deep/low"), (b"back", b"cur/../f"), (b"far", b"cur/../../m/a/../b"), (b"trap", b"shut/in/../../m")] { mk(d, n, NewNode::Symlink(to), 0o777); }
    let sv = Serve::new(fs, "/mnt");
    let run = |r: &str, user: bool| {
        let h = H { base: FakeHost::new(""), asked: Mutex::new(vec![]), user };
        let e = match sv.walk(&h, r.as_bytes(), format!("/mnt{r}").as_bytes(), true, &h.cred(1), &if user { Cx::default() } else { Cx::root() }) {
            Ok(n) => format!("{}", n.ino),
            Err(Wr::Redirect) => { let v = h.base.redirects.lock().unwrap(); assert_eq!(v.len(), 1); format!("{} -> {}", String::from_utf8_lossy(&v[0].0), String::from_utf8_lossy(&v[0].1)) }
            Err(Wr::E(e)) => format!("errno {}", e.0),
        };
        (e, h.asked.into_inner().unwrap().len())
    };
    let ino = |r: &str| run(r, false).0;
    // Without a link the path is what it says, and nothing is asked.
    assert!(run("/d/m/f", false).1 == 0 && ino("/d/m/f").parse::<u64>().is_ok());
    assert_eq!(run("/d/beside/f", false), (ino("/d/plain/f"), 0));
    assert_eq!(ino("/d/over/f"), "/mnt/d/over/f -> /mnt/d/m/f");
    // A mount below the place where the link leads.
    assert_eq!(ino("/d/beside/z/f"), "/mnt/d/beside/z/f -> /mnt/d/plain/z/f");
    // `..` is taken from where the link before it leads, and what follows the mount point stays as it is.
    assert_eq!(ino("/d/back"), ino("/d/deep/f"));
    assert_eq!(ino("/d/cur/m"), ino("/d/deep/low/m"));
    assert_eq!(ino("/d/far"), "/mnt/d/far -> /mnt/d/m/a/../b");
    // The directories on the way count.
    assert_eq!(run("/d/trap", true).0, "errno 13");
    assert_eq!(ino("/d/trap"), "/mnt/d/trap -> /mnt/d/m");
    // The directory a path leads to, for a `..` behind it.
    let h = H { base: FakeHost::new(""), asked: Mutex::new(vec![]), user: true };
    let dir = |r: &str| sv.resolve_dir(&h, format!("/mnt{r}").as_bytes(), 1).map(|p| String::from_utf8(p.0).unwrap()).map_err(|e| e.map(|e| e.0));
    assert_eq!(dir("/d/cur"), Ok("/mnt/d/deep/low".into()));
    assert_eq!(dir("/d/shut"), Err(Some(13)));
    assert_eq!(dir("/d/back"), Err(Some(20)));
    assert_eq!(dir("/d/none"), Err(Some(2)));
    assert_eq!(dir("/d/over"), Err(None));
    let links = |r: &str| sv.resolve_dir(&h, format!("/mnt{r}").as_bytes(), 1).map(|p| p.1).ok();
    assert_eq!((links("/d/cur"), links("/d/deep/low")), (Some(1), Some(0)));
}

/// A walk that goes on after a redirect goes on with its count of links.
#[test]
fn links_count_over_redirects() {
    struct H { base: FakeHost, used: u32, after: Mutex<Vec<u32>> }
    impl Host for H {
        fn cred(&self, p: u32) -> xattr::Cred { self.base.cred(p) }
        fn cstr<'a>(&self, p: u64) -> &'a [u8] { self.base.cstr(p) }
        fn put(&self, d: u64, s: &[u8]) -> bool { self.base.put(d, s) }
        fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
        fn write_statfs(&self, p: u64, s: &StatFs) { self.base.write_statfs(p, s) }
        fn now_ns(&self) -> u64 { 0 }
        fn strict_links(&self) -> bool { false }
        fn redirect(&self, w: &[u8], to: &[u8]) { self.base.redirect(w, to) }
        fn redirect_after(&self, _: &[u8], _: &[u8], n: u32) { self.after.lock().unwrap().push(n); }
        fn links_used(&self, _: &[u8]) -> u32 { self.used }
    }
    let fs = RamFs::new();
    let (root, cx) = (fs.root(), Cx::root());
    fs.create(root, b"dir", NewNode::Dir, 0o755, &cx).unwrap();
    for (n, t) in [(&b"l1"[..], &b"dir"[..]), (b"l2", b"./l1"), (b"out", b"/else")] { fs.create(root, n, NewNode::Symlink(t), 0o777, &cx).unwrap(); }
    let sv = Serve::new(fs, "/mnt");
    let run = |used, p: &str| { let h = H { base: FakeHost::new(""), used, after: Mutex::new(vec![]) }; let r = sv.resolve_dir(&h, p.as_bytes(), 1).map(|r| r.1).map_err(|e| e.map(|e| e.0)); (r, h.after.into_inner().unwrap()) };
    assert_eq!(run(0, "/mnt/l2"), (Ok(2), vec![]));
    assert_eq!(run(38, "/mnt/l2"), (Ok(40), vec![]));
    assert_eq!(run(39, "/mnt/l2"), (Err(Some(40)), vec![]));
    assert_eq!(run(5, "/mnt/out"), (Err(None), vec![6]));
}

/// Each path of a call with two starts with its own count: the walk hands the path on as it got it.
#[test]
fn two_paths_have_two_counts() {
    struct H { base: FakeHost, used: Mutex<Vec<(usize, u32)>> }
    impl Host for H {
        fn cred(&self, p: u32) -> xattr::Cred { self.base.cred(p) }
        fn cstr<'a>(&self, p: u64) -> &'a [u8] { unsafe { core::ffi::CStr::from_ptr(p as *const _).to_bytes() } }
        fn put(&self, d: u64, s: &[u8]) -> bool { self.base.put(d, s) }
        fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
        fn write_statfs(&self, p: u64, s: &StatFs) { self.base.write_statfs(p, s) }
        fn now_ns(&self) -> u64 { 0 }
        fn strict_links(&self) -> bool { false }
        fn redirect(&self, w: &[u8], to: &[u8]) { self.base.redirect(w, to) }
        fn links_used(&self, full: &[u8]) -> u32 { self.used.lock().unwrap().iter().find(|u| u.0 == full.as_ptr() as usize).map_or(99, |u| u.1) }
    }
    let fs = RamFs::new();
    let (root, cx) = (fs.root(), Cx::root());
    let dir = fs.create(root, b"dir", NewNode::Dir, 0o755, &cx).unwrap().ino;
    fs.create(dir, b"f", NewNode::Reg, 0o644, &cx).unwrap();
    for (n, t) in [(&b"l1"[..], &b"dir"[..]), (b"l2", b"l1"), (b"l3", b"l2")] { fs.create(root, n, NewNode::Symlink(t), 0o777, &cx).unwrap(); }
    let sv = Serve::new(fs, "/mnt");
    let (from, to) = (c"/mnt/l1/f", c"/mnt/l3/g");
    let run = |a: u32, b: u32| {
        let h = H { base: FakeHost::new(""), used: Mutex::new(vec![(from.as_ptr() as usize, a), (to.as_ptr() as usize, b)]) };
        let mut m = Message::empty();
        m.tag = VFS_LINK;
        m.data[..8].copy_from_slice(&(from.as_ptr() as u64).to_le_bytes());
        m.data[8..16].copy_from_slice(&(to.as_ptr() as u64).to_le_bytes());
        i64::from_le_bytes(sv.handle(&h, &m, 1).data[..8].try_into().unwrap())
    };
    assert_eq!((run(40, 0), run(0, 38)), (-40, -40));
    assert_eq!(run(39, 37), 0);
}

/// With a nosymfollow mount somewhere the typed calls answer paths without a link and leave every link to the general path.
#[test]
fn typed_calls_leave_links_to_the_vfs_while_some_mount_refuses_them() {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    struct H { base: FakeHost, on: AtomicBool }
    impl Host for H {
        fn cred(&self, p: u32) -> xattr::Cred { self.base.cred(p) }
        fn cstr<'a>(&self, p: u64) -> &'a [u8] { self.base.cstr(p) }
        fn put(&self, d: u64, s: &[u8]) -> bool { self.base.put(d, s) }
        fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
        fn write_statfs(&self, p: u64, s: &StatFs) { self.base.write_statfs(p, s) }
        fn now_ns(&self) -> u64 { 0 }
        fn strict_links(&self) -> bool { false }
        fn redirect(&self, w: &[u8], to: &[u8]) { self.base.redirect(w, to) }
        fn links_checked(&self) -> bool { self.on.load(Relaxed) }
    }
    let fs = RamFs::new();
    let cx = Cx::root();
    let mk = |d: Ino, n: &[u8], k: NewNode| fs.create(d, n, k, 0o755, &cx).unwrap().ino;
    let d = mk(fs.root(), b"d", NewNode::Dir);
    let x = mk(d, b"x", NewNode::Dir);
    mk(x, b"f", NewNode::Reg);
    mk(d, b"l", NewNode::Symlink(b"x"));
    mk(x, b"lf", NewNode::Symlink(b"f"));
    for canon in [false, true] {
        let sv = Serve::new(fs.clone(), "/mnt");
        if canon { sv.canon.store(true, Relaxed); sv.walk_memo_ns.store(1 << 40, Relaxed); sv.set_direct_open(true); }
        let h = H { base: FakeHost::new(""), on: AtomicBool::new(false) };
        let full = |n: &str| format!("/mnt/d/{n}").into_bytes();
        // The general path's walks: a canonical-path mount remembers them, and opens only those directly.
        // (A walk that fills a cache is not remembered yet, and forgets the others: hence the rounds.)
        let warm = || if canon { for _ in 0..3 { for n in ["x/f", "l/f", "x/lf"] {
            let p = full(n);
            sv.walk_inner(&h, &p[4..], &p, true, &xattr::Cred::ROOT, &Cx { pid: 1, ..Cx::root() }, None, Some(&mut Vec::new())).ok().unwrap();
        } } };
        let open = |n: &str, fl: u64| sv.open_direct(&h, &full(n), fl, 1).map(|v| { assert!(v >= 0, "{n}: {v}"); sv.close_direct(v as u64) });
        let stat = |n: &str, follow: bool| sv.stat_direct(&h, &full(n), follow, 1, 0);
        for on in [false, true, false] {
            h.on.store(on, Relaxed);
            warm();
            let link = if on { None } else { Some(0) };
            assert_eq!((open("x/f", 0), open("l/f", 0), open("x/lf", 0)), (Some(0), link, link), "canon {canon} on {on}");
            assert_eq!((stat("x/f", true), stat("l/f", true), stat("x/lf", true), stat("x/lf", false)), (Some(0), link, link, Some(0)), "canon {canon} on {on}");
        }
    }
}

/// fs.protected_symlinks, protected_regular and protected_fifos in a sticky directory everyone may write to.
#[test]
fn sticky_directories_guard_links_and_creating_opens() {
    const O_CREAT: u64 = 0o100;
    let fs = RamFs::new();
    let cx = Cx::root();
    let mk = |d: Ino, n: &str, k: NewNode, mode: u32, uid: u32| {
        let i = fs.create(d, n.as_bytes(), k, 0o777, &cx).unwrap().ino;
        fs.setattr(i, &SetAttr { mask: sa::MODE | sa::UID, mode, uid, ..SetAttr::default() }, &cx).unwrap();
        i
    };
    let s = mk(fs.root(), "s", NewNode::Dir, 0o1777, 0);
    let p = mk(fs.root(), "p", NewNode::Dir, 0o777, 0);
    let g = mk(fs.root(), "g", NewNode::Dir, 0o1775, 0);
    for d in [s, p, g] {
        for (who, uid) in [("r", 0), ("u", 1000), ("o", 1001)] {
            mk(d, &format!("{who}f"), NewNode::Reg, 0o666, uid);
            mk(d, &format!("{who}l"), NewNode::Symlink(b"rf"), 0o777, uid);
            mk(d, &format!("{who}d"), NewNode::Symlink(b"."), 0o777, uid);
            mk(d, &format!("{who}n"), NewNode::Symlink(b"../p/none"), 0o777, uid);
        }
    }
    let sv = Serve::new(fs.clone(), "/mnt");
    let h = FakeHost::new("");
    let go = |uid: u32, path: &str, flags: u64| {
        let (c, full) = (xattr::Cred::new(uid, uid), format!("/mnt{path}"));
        match sv.walk_open(&h, full.as_bytes(), true, flags, &c, &Cx::root(), None) { Ok(_) => 0, Err(Wr::E(e)) => e.0, Err(_) => -1 }
    };
    // Twice: the second time from the caches.
    for _ in 0..2 {
        for uid in [0, 1000] {
            assert_eq!(go(uid, "/s/ol", 0), EACCES.0, "uid {uid}");
            assert_eq!(go(uid, "/s/on", O_CREAT), EACCES.0, "uid {uid}");
            assert_eq!(go(uid, "/s/of", O_CREAT), EACCES.0, "uid {uid}");
            assert_eq!(go(uid, "/g/of", O_CREAT), EACCES.0, "uid {uid}");
            for ok in ["/s/rl", "/s/of", "/s/od/rf", "/p/ol", "/g/ol"] { assert_eq!(go(uid, ok, 0), 0, "uid {uid} {ok}"); }
            for ok in ["/s/rf", "/p/of"] { assert_eq!(go(uid, ok, O_CREAT), 0, "uid {uid} {ok}"); }
        }
        assert_eq!(go(1000, "/s/ul", 0), 0);
        assert_eq!(go(1000, "/s/uf", O_CREAT), 0);
        assert_eq!(go(0, "/s/ul", 0), EACCES.0);
    }
}

/// What was found behind a gate is not remembered: the gate may refuse the same caller the next time.
#[test]
fn a_walk_through_a_gate_is_not_remembered() {
    use fscore::synth::{Gate, Spec, Synth, ROOT};
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let s = Synth::new("proc");
    let may = Arc::new(AtomicBool::new(true));
    let m = may.clone();
    let gate: Gate = Arc::new(move |_, _| if m.load(SeqCst) { Ok(1) } else { Err(EACCES) });
    let d = s.add(ROOT, b"d", Spec::dir(0o555).gated(gate)).unwrap();
    s.add(d, b"f", Spec::text("x")).unwrap();
    let sv = Serve::new(s, "/proc");
    sv.canon.store(true, SeqCst);
    sv.walk_memo_ns.store(1 << 40, SeqCst);
    let h = FakeHost::new("");
    let go = || match sv.walk_inner(&h, b"/d/f", b"/proc/d/f", true, &xattr::Cred::ROOT, &Cx { pid: 1, ..Cx::root() }, None, Some(&mut Vec::new())) {
        Ok(_) => 0, Err(Wr::E(e)) => e.0, Err(_) => -1,
    };
    for _ in 0..2 {
        may.store(true, SeqCst);
        for _ in 0..3 { assert_eq!(go(), 0); }
        may.store(false, SeqCst);
        assert_eq!(go(), EACCES.0);
    }
}
