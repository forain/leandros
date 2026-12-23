//! `InodeOps::pin_inode`: every change of an inode that `Serve` knows by number from a path walk runs between a pin with the
//! walked generation and its unpin; a refused pin keeps the change away from the filesystem. And the set-gid rule of an access ACL.
use fscore::proto::*;
use fscore::serve::{Host, Serve};
use fscore::testfs::RamFs;
use fscore::*;
use ipc::Message;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

struct H { args: Mutex<Vec<Vec<u8>>>, cred: Mutex<xattr::Cred> }
impl H {
    fn p(&self, s: &[u8]) -> u64 { let mut v = self.args.lock().unwrap(); v.push(s.to_vec()); v.len() as u64 }
}
impl Host for H {
    fn cred(&self, _: u32) -> xattr::Cred { *self.cred.lock().unwrap() }
    fn cstr<'a>(&self, p: u64) -> &'a [u8] { let v = self.args.lock().unwrap()[p as usize - 1].clone(); Box::leak(v.into_boxed_slice()) }
    fn get(&self, p: u64, n: usize) -> Option<Vec<u8>> { Some(self.args.lock().unwrap()[p as usize - 1][..n].to_vec()) }
    fn put(&self, _: u64, _: &[u8]) -> bool { true }
    fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
    fn write_statfs(&self, _: u64, _: &StatFs) {}
    fn now_ns(&self) -> u64 { 0 }
    fn strict_links(&self) -> bool { false }
    fn redirect(&self, _: &[u8], _: &[u8]) {}
}

/// A RamFs whose inodes must be pinned while they are changed by number.
/// `refuse`: how many pins of each call are refused. `reused`: this number belongs to another file by now (its generation moved).
struct PinFs { ram: Arc<RamFs>, pins: Mutex<Vec<u64>>, refuse: AtomicUsize, left: AtomicUsize, reused: Mutex<Option<u64>>, changes: AtomicUsize }
impl PinFs {
    fn is_reused(&self, i: Ino) -> bool { *self.reused.lock().unwrap() == Some(i.0) }
    fn need(&self, inos: &[Ino]) {
        let p = self.pins.lock().unwrap();
        for i in inos {
            assert!(p.contains(&i.0), "inode {} changed without a pin", i.0);
            assert!(!self.is_reused(*i), "a change reached the new owner of number {}", i.0);
        }
        self.changes.fetch_add(1, SeqCst);
    }
}
impl SuperOps for PinFs {
    fn info(&self) -> FsInfo { self.ram.info() }
    fn root(&self) -> Ino { self.ram.root() }
    fn statfs(&self) -> R<StatFs> { self.ram.statfs() }
    fn sync_fs(&self, w: bool) -> R<()> { self.ram.sync_fs(w) }
    fn iget(&self, i: Ino, g: Gen) -> R<Attr> { self.ram.iget(i, g) }
    fn trait_mutations(&self) -> bool { true }
}
impl InodeOps for PinFs {
    fn pin_inode(&self, ino: Ino, gen: Gen) -> R<bool> {
        if self.left.load(SeqCst) > 0 {
            self.left.fetch_sub(1, SeqCst);
            return Err(ESTALE);
        }
        if self.getattr(ino)?.gen != gen.0 { return Err(ESTALE); }
        self.pins.lock().unwrap().push(ino.0);
        Ok(true)
    }
    fn unpin_inode(&self, ino: Ino) {
        let mut p = self.pins.lock().unwrap();
        let i = p.iter().position(|x| *x == ino.0).expect("unpin without a pin");
        p.remove(i);
    }
    fn lookup(&self, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { self.ram.lookup(d, n, cx) }
    fn getattr(&self, i: Ino) -> R<Attr> {
        if !self.is_reused(i) { return self.ram.getattr(i); }
        // somebody else's file, readable and writable for all
        let mut a = self.ram.getattr(self.root())?;
        (a.gen, a.mode) = (a.gen.wrapping_add(1000), S_IFREG | 0o666);
        Ok(a)
    }
    fn setattr(&self, i: Ino, s: &SetAttr, cx: &Cx) -> R<Attr> { self.need(&[i]); self.ram.setattr(i, s, cx) }
    fn readdir(&self, d: Ino, c: u64, p: bool, s: &mut dyn DirSink) -> R<()> { self.ram.readdir(d, c, p, s) }
    fn readlink(&self, i: Ino, o: &mut Vec<u8>) -> R<()> { self.ram.readlink(i, o) }
    fn create(&self, d: Ino, n: &[u8], k: NewNode<'_>, m: u32, cx: &Cx) -> R<Entry> { self.need(&[d]); self.ram.create(d, n, k, m, cx) }
    fn link(&self, i: Ino, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { self.need(&[i, d]); self.ram.link(i, d, n, cx) }
    fn unlink(&self, d: Ino, n: &[u8], r: bool, cx: &Cx) -> R<()> { self.need(&[d]); self.ram.unlink(d, n, r, cx) }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> { self.need(&[od, nd]); self.ram.rename(od, on, nd, nn, f, cx) }
    fn xattr_get(&self, i: Ino, ns: XattrNs, n: &[u8], o: &mut Vec<u8>) -> R<usize> { self.ram.xattr_get(i, ns, n, o) }
    fn xattr_set(&self, i: Ino, ns: XattrNs, n: &[u8], v: &[u8], f: u32) -> R<()> { self.need(&[i]); self.ram.xattr_set(i, ns, n, v, f) }
    fn xattr_remove(&self, i: Ino, ns: XattrNs, n: &[u8]) -> R<()> { self.need(&[i]); self.ram.xattr_remove(i, ns, n) }
}
impl FileOps for PinFs { fn fsync(&self, i: Ino, f: Fh, d: bool) -> R<()> { self.ram.fsync(i, f, d) } }
impl AddressSpaceOps for PinFs {}

struct T { sv: Arc<Serve>, fs: Arc<PinFs>, h: H }
impl T {
    fn new() -> T {
        let fs = Arc::new(PinFs { ram: RamFs::new(), pins: Mutex::new(vec![]), refuse: AtomicUsize::new(0), left: AtomicUsize::new(0), reused: Mutex::new(None), changes: AtomicUsize::new(0) });
        T { sv: Serve::new(fs.clone(), "/"), fs, h: H { args: Mutex::new(vec![]), cred: Mutex::new(xattr::Cred::ROOT) } }
    }
    fn op(&self, tag: u64, paths: &[&str], extra: &[u64]) -> i64 {
        let mut m = Message::empty();
        m.tag = tag;
        let a = paths.iter().map(|p| self.h.p(p.as_bytes())).chain(extra.iter().copied()).collect::<Vec<u64>>();
        for (i, a) in a.iter().enumerate() { m.data[i * 8..i * 8 + 8].copy_from_slice(&a.to_le_bytes()); }
        self.fs.left.store(self.fs.refuse.load(SeqCst), SeqCst);
        let r = i64::from_le_bytes(self.sv.handle(&self.h, &m, 1).data[0..8].try_into().unwrap());
        assert!(self.fs.pins.lock().unwrap().is_empty(), "a pin is left after call {tag:#x}");
        r
    }
    fn setx(&self, path: &str, name: &str, v: &[u8]) -> i64 { let p = self.h.p(v); self.op(VFS_SETXATTR, &[path, name], &[p, v.len() as u64, 0]) }
    fn ops(&self) -> Vec<(&'static str, i64)> {
        vec![
            ("mkdir", self.op(VFS_MKDIR, &["/d/sub"], &[0o755])),
            ("create", self.op(VFS_OPEN, &["/d/new"], &[0o102, 0o644]).min(0)),
            ("symlink", self.op(VFS_SYMLINK, &["/x", "/d/sl"], &[])),
            ("mknod", self.op(VFS_MKNOD, &["/d/fifo"], &[0o644, (S_IFIFO >> 12) as u64, 0])),
            ("link", self.op(VFS_LINK, &["/d/f", "/e/f2"], &[])),
            ("chmod", self.op(VFS_CHMOD, &["/d/f"], &[0o600])),
            ("chown", self.op(VFS_CHOWN, &["/d/f"], &[5, 5])),
            ("setxattr", self.setx("/d/f", "user.a", b"1")),
            ("removexattr", self.op(VFS_REMOVEXATTR, &["/d/f", "user.a"], &[])),
            ("rename", self.op(VFS_RENAME, &["/d/f", "/e/g"], &[0])),
            ("unlink", self.op(VFS_UNLINK, &["/e/g"], &[])),
            ("rmdir", self.op(VFS_RMDIR, &["/d/sub"], &[])),
        ]
    }
}

#[test]
fn every_change_by_path_is_pinned() {
    let t = T::new();
    assert_eq!(t.op(VFS_MKDIR, &["/d"], &[0o755]), 0);
    assert_eq!(t.op(VFS_MKDIR, &["/e"], &[0o755]), 0);
    assert!(t.op(VFS_OPEN, &["/d/f"], &[0o102, 0o644]) >= 0);
    for (what, r) in t.ops() { assert_eq!(r, 0, "{what}"); }
}

#[test]
fn a_stale_inode_is_not_changed() {
    let t = T::new();
    for d in ["/d", "/e", "/d/sub"] { assert_eq!(t.op(VFS_MKDIR, &[d], &[0o755]), 0); }
    for f in ["/d/f", "/e/g"] { assert!(t.op(VFS_OPEN, &[f], &[0o102, 0o644]) >= 0); }
    assert_eq!(t.setx("/d/f", "user.a", b"1"), 0);
    let before = t.fs.changes.load(SeqCst);
    t.fs.refuse.store(usize::MAX / 2, SeqCst);
    for (what, r) in t.ops() {
        // (its name exists: refused before the pin)
        let want = if what == "mkdir" { EEXIST } else { ESTALE };
        assert_eq!(r, want.neg(), "{what}");
    }
    assert_eq!(t.fs.changes.load(SeqCst), before, "no change reached the filesystem");
}

/// A file that went between the walk and the change: the path is walked again, once.
#[test]
fn a_refused_pin_walks_again() {
    let t = T::new();
    for d in ["/d", "/e"] { assert_eq!(t.op(VFS_MKDIR, &[d], &[0o755]), 0); }
    assert!(t.op(VFS_OPEN, &["/d/f"], &[0o102, 0o644]) >= 0);
    t.fs.refuse.store(1, SeqCst);
    for (what, r) in t.ops() { assert_eq!(r, 0, "{what}"); }
}

/// The name was removed behind the cached dentry, its number given to another file and the name to a new one: a change goes to
/// what the name is now. The same for a parent directory.
#[test]
fn a_cached_name_does_not_lead_to_the_new_owner_of_its_number() {
    let t = T::new();
    assert_eq!(t.op(VFS_MKDIR, &["/d"], &[0o755]), 0);
    assert!(t.op(VFS_OPEN, &["/d/f"], &[0o102, 0o644]) >= 0);
    let (cx, ram) = (Cx::root(), t.fs.ram.clone());
    let find = |d: Ino, n: &[u8]| ram.lookup(d, n, &cx).unwrap().ino;
    let d = find(ram.root(), b"d");
    let f = find(d, b"f");
    // (cached by the calls above; only the attributes go)
    ram.unlink(d, b"f", false, &cx).unwrap();
    ram.create(d, b"f", NewNode::Reg, 0o644, &cx).unwrap();
    let new = find(d, b"f");
    assert_ne!(f.0, new.0);
    *t.fs.reused.lock().unwrap() = Some(f.0);
    t.sv.drop_inode(f.0);
    assert_eq!(t.op(VFS_CHMOD, &["/d/f"], &[0o600]), 0);
    assert_eq!(ram.getattr(new).unwrap().mode & 0o777, 0o600);
    assert_eq!(t.setx("/d/f", "user.a", b"1"), 0);

    ram.rename(ram.root(), b"d", ram.root(), b"old", RenameFlags(0), &cx).unwrap();
    ram.create(ram.root(), b"d", NewNode::Dir, 0o755, &cx).unwrap();
    *t.fs.reused.lock().unwrap() = Some(d.0);
    t.sv.drop_inode(d.0);
    assert!(t.op(VFS_OPEN, &["/d/in"], &[0o102, 0o644]) >= 0);
    find(find(ram.root(), b"d"), b"in");
}

#[test]
fn an_access_acl_takes_setgid_from_a_caller_outside_the_group() {
    // USER_OBJ rwx, GROUP_OBJ r-x, OTHER r-x
    let mut acl = 2u32.to_le_bytes().to_vec();
    for (tag, perm) in [(1u16, 7u16), (4, 5), (0x20, 5)] {
        acl.extend_from_slice(&tag.to_le_bytes());
        acl.extend_from_slice(&perm.to_le_bytes());
        acl.extend_from_slice(&u32::MAX.to_le_bytes());
    }
    let mode = |t: &T| t.fs.ram.lookup(t.fs.root(), b"f", &Cx::root()).unwrap().attr.mode & 0o7777;
    let mut member = xattr::Cred::new(1000, 1000);
    member.groups[0] = 44;
    member.ngroups = 1;
    for (cred, m, want) in [
        (xattr::Cred::new(1000, 1000), 0o2755, 0o755),
        (xattr::Cred::new(1000, 1000), 0o2745, 0o745),
        (xattr::Cred::new(1000, 1000), 0o4755, 0o4755),
        (member, 0o2755, 0o2755),
        (xattr::Cred::ROOT, 0o2755, 0o2755),
    ] {
        let t = T::new();
        assert!(t.op(VFS_OPEN, &["/f"], &[0o102, 0o644]) >= 0);
        assert_eq!(t.op(VFS_CHOWN, &["/f"], &[1000, 44]), 0);
        assert_eq!(t.op(VFS_CHMOD, &["/f"], &[m]), 0);
        *t.h.cred.lock().unwrap() = cred;
        assert_eq!(t.setx("/f", "user.a", b"1"), 0);
        assert_eq!(mode(&t), m as u32, "another attribute leaves the mode alone");
        assert_eq!(t.setx("/f", "system.posix_acl_access", &acl), 0);
        assert_eq!(mode(&t), want, "mode {m:o}");
    }
}

const CAPS: &str = "security.capability";

/// /f of user 1000 with this mode and file capabilities, open for writing (its descriptor).
fn file_with_caps(t: &T, mode: u64) -> u64 {
    let fd = t.op(VFS_OPEN, &["/f"], &[0o102, 0o644]);
    assert!(fd >= 0);
    assert_eq!(t.op(VFS_CHOWN, &["/f"], &[1000, 1000]), 0);
    assert_eq!(t.op(VFS_CHMOD, &["/f"], &[mode]), 0);
    assert_eq!(t.setx("/f", CAPS, b"12345678901234567890"), 0);
    fd as u64
}
/// (mode, has file capabilities)
fn state(t: &T) -> (u32, bool) {
    let e = t.fs.ram.lookup(t.fs.root(), b"f", &Cx::root()).unwrap();
    (e.attr.mode & 0o7777, t.fs.ram.xattr_get(e.ino, XattrNs::Security, b"capability", &mut Vec::new()).is_ok())
}

#[test]
fn a_change_of_the_data_drops_file_capabilities() {
    // changes through an open file need no pin
    let mut t = T::new();
    t.sv = Serve::new(t.fs.ram.clone(), "/");
    let fd = file_with_caps(&t, 0o755);
    assert_eq!(state(&t), (0o755, true));
    let set = |t: &T| assert_eq!(t.setx("/f", CAPS, b"12345678901234567890"), 0);
    let trunc = |t: &T| assert_eq!(t.op(VFS_FTRUNCATE, &[], &[fd, 10]), 0);
    // root too
    trunc(&t);
    assert_eq!(state(&t), (0o755, false));
    // a file known to have none, that gets them
    trunc(&t);
    set(&t);
    assert_eq!(state(&t), (0o755, true));
    trunc(&t);
    assert_eq!(state(&t), (0o755, false));
    // open(O_TRUNC), and a caller that is not the owner
    set(&t);
    assert_eq!(t.op(VFS_CHMOD, &["/f"], &[0o6777]), 0);
    *t.h.cred.lock().unwrap() = xattr::Cred::new(2000, 2000);
    assert!(t.op(VFS_OPEN, &["/f"], &[0o1001, 0]) >= 0);
    assert_eq!(state(&t), (0o777, false));
    // reading leaves them
    *t.h.cred.lock().unwrap() = xattr::Cred::ROOT;
    set(&t);
    assert!(t.op(VFS_OPEN, &["/f"], &[0, 0]) >= 0);
    assert_eq!(state(&t), (0o777, true));
}

#[test]
fn a_chown_drops_set_id_bits_and_file_capabilities_whatever_it_names() {
    let none = u32::MAX as u64;
    let (owner, other) = (xattr::Cred::new(1000, 1000), xattr::Cred::new(2000, 2000));
    for (cred, ids, mode, r, want) in [
        (xattr::Cred::ROOT, [5, 5], 0o6755, 0, (0o755, false)),
        (xattr::Cred::ROOT, [none, none], 0o6755, 0, (0o755, false)),
        (owner, [none, none], 0o6755, 0, (0o755, false)),
        (owner, [none, none], 0o755, 0, (0o755, false)),
        (owner, [none, 1000], 0o2745, 0, (0o2745, false)),
        (other, [none, none], 0o4755, EPERM.neg(), (0o4755, true)),
        (other, [none, none], 0o755, 0, (0o755, true)),
        (other, [none, 2000], 0o755, EPERM.neg(), (0o755, true)),
    ] {
        let t = T::new();
        file_with_caps(&t, mode);
        *t.h.cred.lock().unwrap() = cred;
        assert_eq!(t.op(VFS_CHOWN, &["/f"], &ids), r, "{ids:?} {mode:o}");
        assert_eq!(state(&t), want, "{ids:?} {mode:o}");
    }
    let t = T::new();
    assert_eq!(t.op(VFS_MKDIR, &["/f"], &[0o755]), 0);
    assert_eq!(t.op(VFS_CHMOD, &["/f"], &[0o2755]), 0);
    assert_eq!(t.op(VFS_CHOWN, &["/f"], &[none, none]), 0);
    assert_eq!(state(&t).0, 0o2755, "a directory keeps set-gid");
}
