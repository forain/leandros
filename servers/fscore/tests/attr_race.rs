//! chmod, chown, the set-id kill of a write and the set-gid rule of an ACL act on the inode that the caller's rights were checked with: what happens
//! between the check and the change makes them look again.
use fscore::proto::*;
use fscore::serve::{Host, Serve};
use fscore::testfs::RamFs;
use fscore::*;
use ipc::Message;
use std::sync::{Arc, Mutex};

/// The process number is the user: 0 is root.
struct Users;
impl Host for Users {
    fn cred(&self, pid: u32) -> xattr::Cred { if pid == 0 { xattr::Cred::ROOT } else { xattr::Cred::new(pid, pid) } }
    fn cstr<'a>(&self, p: u64) -> &'a [u8] { unsafe { core::ffi::CStr::from_ptr(p as *const _).to_bytes() } }
    fn put(&self, _: u64, _: &[u8]) -> bool { true }
    fn get(&self, p: u64, n: usize) -> Option<Vec<u8>> { Some(unsafe { std::slice::from_raw_parts(p as *const u8, n) }.to_vec()) }
    fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
    fn write_statfs(&self, _: u64, _: &StatFs) {}
    fn now_ns(&self) -> u64 { 0 }
    fn strict_links(&self) -> bool { false }
    fn redirect(&self, _: &[u8], _: &[u8]) {}
}

/// A file system that lets another change in before the next `setattr` or (not with `late`) `xattr_change`. An `old` one does not
/// know `sa::ACL_SGID`.
struct Between { inner: Arc<RamFs>, first: Mutex<Option<SetAttr>>, late: bool, old: bool }
impl Between {
    fn other(&self, i: Ino) {
        let first = self.first.lock().unwrap().take();
        if let Some(f) = first { self.inner.setattr(i, &f, &Cx::root()).unwrap(); }
    }
}
impl SuperOps for Between {
    fn info(&self) -> FsInfo { self.inner.info() }
    fn root(&self) -> Ino { self.inner.root() }
    fn statfs(&self) -> R<StatFs> { self.inner.statfs() }
    fn sync_fs(&self, w: bool) -> R<()> { self.inner.sync_fs(w) }
    fn iget(&self, i: Ino, g: Gen) -> R<Attr> { self.inner.iget(i, g) }
    fn trait_mutations(&self) -> bool { true }
}
impl InodeOps for Between {
    fn lookup(&self, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { self.inner.lookup(d, n, cx) }
    fn getattr(&self, i: Ino) -> R<Attr> { self.inner.getattr(i) }
    fn setattr(&self, i: Ino, s: &SetAttr, cx: &Cx) -> R<Attr> {
        self.other(i);
        self.inner.setattr(i, s, cx)
    }
    fn xattr_change(&self, i: Ino, ns: XattrNs, n: &[u8], v: Option<&[u8]>, f: u32, seen: &SetAttr) -> R<()> {
        if !self.late { self.other(i); }
        let seen = SetAttr { mask: if self.old { seen.mask & !sa::ACL_SGID } else { seen.mask }, ..*seen };
        self.inner.xattr_change(i, ns, n, v, f, &seen)
    }
    fn readdir(&self, d: Ino, c: u64, p: bool, s: &mut dyn DirSink) -> R<()> { self.inner.readdir(d, c, p, s) }
    fn readlink(&self, i: Ino, o: &mut Vec<u8>) -> R<()> { self.inner.readlink(i, o) }
    fn create(&self, d: Ino, n: &[u8], k: NewNode<'_>, m: u32, cx: &Cx) -> R<Entry> { self.inner.create(d, n, k, m, cx) }
    fn link(&self, i: Ino, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { self.inner.link(i, d, n, cx) }
    fn unlink(&self, d: Ino, n: &[u8], r: bool, cx: &Cx) -> R<()> { self.inner.unlink(d, n, r, cx) }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> { self.inner.rename(od, on, nd, nn, f, cx) }
    fn xattr_get(&self, i: Ino, ns: XattrNs, n: &[u8], out: &mut Vec<u8>) -> R<usize> { self.inner.xattr_get(i, ns, n, out) }
    fn xattr_set(&self, i: Ino, ns: XattrNs, n: &[u8], v: &[u8], f: u32) -> R<()> { self.inner.xattr_set(i, ns, n, v, f) }
}
impl FileOps for Between { fn fsync(&self, i: Ino, f: Fh, d: bool) -> R<()> { self.inner.fsync(i, f, d) } }
impl AddressSpaceOps for Between {}

/// A file of `uid` with `mode`; `first` is what comes in between; then (result of `op`, owner, group, mode).
fn race(uid: u32, mode: u32, first: SetAttr, op: impl Fn(&Serve, u64, Ino) -> i64) -> (i64, u32, u32, u32) {
    race_in(uid, uid, mode, first, op)
}
fn race_in(uid: u32, gid: u32, mode: u32, first: SetAttr, op: impl Fn(&Serve, u64, Ino) -> i64) -> (i64, u32, u32, u32) {
    let ram = RamFs::new();
    let f = ram.create(ram.root(), b"f", NewNode::Reg, 0o644, &Cx::root()).unwrap().ino;
    ram.setattr(f, &SetAttr { mask: sa::UID | sa::GID, uid, gid, ..SetAttr::default() }, &Cx::root()).unwrap();
    ram.setattr(f, &SetAttr { mask: sa::MODE, mode, ..SetAttr::default() }, &Cx::root()).unwrap();
    let fs = Arc::new(Between { inner: ram.clone(), first: Mutex::new(Some(first)), late: false, old: false });
    let sv = Serve::new(fs, "/mnt");
    let name = std::ffi::CString::new("/mnt/f").unwrap();
    let r = op(&sv, name.as_ptr() as u64, f);
    let a = ram.getattr(f).unwrap();
    (r, a.uid, a.gid, a.mode & 0o7777)
}
fn call(sv: &Serve, pid: u32, tag: u64, args: &[u64]) -> i64 {
    let mut m = Message::empty();
    m.tag = tag;
    for (i, a) in args.iter().enumerate() { m.data[i * 8..i * 8 + 8].copy_from_slice(&a.to_le_bytes()); }
    i64::from_le_bytes(sv.handle(&Users, &m, pid).data[..8].try_into().unwrap())
}
fn owner(uid: u32) -> SetAttr { SetAttr { mask: sa::UID | sa::GID, uid, gid: uid, ..SetAttr::default() } }
fn mode(mode: u32) -> SetAttr { SetAttr { mask: sa::MODE, mode, ..SetAttr::default() } }

#[test]
fn chmod_is_refused_when_the_file_was_given_away() {
    for to in [0, 2] {
        assert_eq!(race(1, 0o755, owner(to), |sv, f, _| call(sv, 1, VFS_CHMOD, &[f, 0o4755])), (-1, to, to, 0o755));
        assert_eq!(race(1, 0o755, owner(to), |sv, f, _| call(sv, 1, VFS_CHOWN, &[f, u32::MAX as u64, 1])), (-1, to, to, 0o755));
    }
    // root may still; the new owner may where the old one was in the way
    assert_eq!(race(1, 0o755, owner(2), |sv, f, _| call(sv, 0, VFS_CHMOD, &[f, 0o700])), (0, 2, 2, 0o700));
}

#[test]
fn chmod_asks_for_the_group_of_that_moment() {
    let group = SetAttr { mask: sa::GID, gid: 5, ..SetAttr::default() };
    assert_eq!(race(1, 0o755, group, |sv, f, _| call(sv, 1, VFS_CHMOD, &[f, 0o2755])), (0, 1, 5, 0o755));
}

#[test]
fn chown_keeps_a_chmod_that_came_first() {
    let give = |sv: &Serve, f, _| call(sv, 0, VFS_CHOWN, &[f, 2, 2]);
    assert_eq!(race(1, 0o4755, mode(0o600), give), (0, 2, 2, 0o600));
    assert_eq!(race(1, 0o755, mode(0o6750), give), (0, 2, 2, 0o750));
}

#[test]
fn a_write_keeps_a_chmod_that_came_first() {
    let kill = |sv: &Serve, _, i: Ino| sv.kill_priv(&Users, i.0, &xattr::Cred::new(3, 3), &Cx::root()).map_or_else(|e| -(e.0 as i64), |_| 0);
    assert_eq!(race(1, 0o4777, mode(0o600), kill), (0, 1, 1, 0o600));
    assert_eq!(race(1, 0o4777, mode(0o4722), kill), (0, 1, 1, 0o722));
}

#[test]
fn times_and_acls_of_a_file_given_away_are_refused() {
    const EXPLICIT: u64 = UTIMENS_EXPLICIT;
    let times = |sv: &Serve, f, _| call(sv, 1, VFS_UTIMENS, &[f, 5, 0, 5, 0, EXPLICIT]);
    assert_eq!(race(1, 0o644, owner(2), times).0, -1);
    assert_eq!(race(1, 0o644, owner(1), times).0, 0);
    // user::rw- group::r-- other::r--
    let mut acl = 2u32.to_le_bytes().to_vec();
    for (tag, perm) in [(1u16, 6u16), (4, 4), (0x20, 4)] {
        acl.extend_from_slice(&tag.to_le_bytes());
        acl.extend_from_slice(&perm.to_le_bytes());
        acl.extend_from_slice(&u32::MAX.to_le_bytes());
    }
    let name = c"system.posix_acl_access".as_ptr() as u64;
    let set = |sv: &Serve, f, _| call(sv, 1, VFS_SETXATTR, &[f, name, acl.as_ptr() as u64, acl.len() as u64, 0]);
    assert_eq!(race(1, 0o644, owner(2), set).0, -1);
    assert_eq!(race(1, 0o644, owner(1), set).0, 0);
    let remove = |sv: &Serve, f, _| call(sv, 1, VFS_REMOVEXATTR, &[f, name]);
    assert_eq!(race(1, 0o644, owner(2), remove).0, -1);
    let user = c"user.a".as_ptr() as u64;
    assert_eq!(race(1, 0o600, owner(2), |sv, f, _| call(sv, 1, VFS_SETXATTR, &[f, user, 0, 0, 0])).0, -13);
}

/// Setting an ACL takes set-gid from a file whose group the caller is not in. A change that comes between the two steps of an older
/// module stays, and
/// the ACL is not set twice (XATTR_CREATE would find the first).
#[test]
fn the_set_gid_step_of_an_acl_keeps_a_change_that_came_first() {
    let mut acl = 2u32.to_le_bytes().to_vec();
    for (tag, perm) in [(1u16, 7u16), (4, 5), (0x20, 5)] {
        acl.extend_from_slice(&tag.to_le_bytes());
        acl.extend_from_slice(&perm.to_le_bytes());
        acl.extend_from_slice(&u32::MAX.to_le_bytes());
    }
    let go = |start: u32, first: SetAttr, old: bool| {
        let ram = RamFs::new();
        let f = ram.create(ram.root(), b"f", NewNode::Reg, 0o644, &Cx::root()).unwrap().ino;
        ram.setattr(f, &SetAttr { mask: sa::UID | sa::GID, uid: 1, gid: 9, ..SetAttr::default() }, &Cx::root()).unwrap();
        ram.setattr(f, &mode(start), &Cx::root()).unwrap();
        let sv = Serve::new(Arc::new(Between { inner: ram.clone(), first: Mutex::new(Some(first)), late: true, old }), "/mnt");
        let (path, name) = (c"/mnt/f".as_ptr() as u64, c"system.posix_acl_access".as_ptr() as u64);
        let r = call(&sv, 1, VFS_SETXATTR, &[path, name, acl.as_ptr() as u64, acl.len() as u64, 1]);
        let a = ram.getattr(f).unwrap();
        (r, a.uid, a.gid, a.mode & 0o7777)
    };
    // A file system that does it with the ACL needs no second step, before which something could come.
    assert_eq!(go(0o2755, mode(0o600), false), (0, 1, 9, 0o755));
    assert_eq!(go(0o6711, mode(0o600), false), (0, 1, 9, 0o4711));
    let run = |start, first| go(start, first, true);
    assert_eq!(run(0o2755, mode(0o2755)), (0, 1, 9, 0o755), "nothing came between");
    assert_eq!(run(0o2755, mode(0o600)), (0, 1, 9, 0o600));
    assert_eq!(run(0o2755, mode(0o2700)), (0, 1, 9, 0o700));
    // The chown itself takes the bit only from a file that the group may execute.
    assert_eq!(run(0o2744, SetAttr { mask: sa::UID, uid: 2, ..SetAttr::default() }), (0, 2, 9, 0o2744), "the new owner's file");
}

/// A sender that checked the rights itself is told that the file changed, and nothing is done.
#[test]
fn a_change_for_another_state_is_refused() {
    let nothing = SetAttr { mask: sa::MODE, mode: 0o644, ..SetAttr::default() };
    let r = race(1, 0o644, nothing, |sv, f, i| {
        let was = sv.fs.getattr(i).unwrap();
        let send = |tag, args: &[u64], a: &Attr| {
            let mut m = Message::empty();
            m.tag = tag;
            for (i, v) in args.iter().enumerate() { m.data[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes()); }
            fscore::serve::put_seen(&mut m, &SetAttr::default().if_same(a));
            i64::from_le_bytes(sv.handle(&Users, &m, 0).data[..8].try_into().unwrap())
        };
        let other = Attr { uid: 9, ..was };
        assert_eq!(send(VFS_LCHMOD, &[f, 0o600], &other), -11);
        assert_eq!(send(VFS_LCHOWN, &[f, 3, 3], &other), -11);
        assert_eq!(send(VFS_LUTIMENS, &[f, 5, 0, 5, 0, UTIMENS_EXPLICIT], &other), -11);
        assert_eq!(send(VFS_LREMOVEXATTR, &[f, c"user.a".as_ptr() as u64], &other), -11);
        send(VFS_LCHMOD, &[f, 0o600], &was)
    });
    assert_eq!(r, (0, 1, 1, 0o600));
}

/// The set-gid bit goes when the owner, not in the file's group, sets an access ACL.
#[test]
fn an_acl_drops_set_gid_from_the_mode_of_that_moment() {
    let mut acl = 2u32.to_le_bytes().to_vec();
    for (tag, perm) in [(1u16, 7u16), (4, 5), (0x20, 5)] {
        acl.extend([tag.to_le_bytes(), perm.to_le_bytes(), [0xff; 2], [0xff; 2]].concat());
    }
    let set = |sv: &Serve, f, _| call(sv, 1, VFS_SETXATTR, &[f, c"system.posix_acl_access".as_ptr() as u64, acl.as_ptr() as u64, acl.len() as u64, 0]);
    let first = SetAttr { mask: sa::MODE, mode: 0o2755, ..SetAttr::default() };
    assert_eq!(race_in(1, 5, 0o2755, first, set), (0, 1, 5, 0o755)); // nothing in between
    assert_eq!(race_in(1, 5, 0o2755, mode(0o600), set), (0, 1, 5, 0o600));
    assert_eq!(race_in(1, 5, 0o2755, mode(0o2700), set), (0, 1, 5, 0o700));
    assert_eq!(race_in(1, 5, 0o2744, owner(2), set), (-1, 2, 2, 0o2744)); // given away; the chown leaves the bit without group execute
}

/// A file system that lets something happen after it has answered a lookup and before the answer is used. Once.
struct After { inner: Arc<RamFs>, then: Mutex<Option<Box<dyn FnOnce() + Send>>>, made: Mutex<Option<Box<dyn FnOnce() + Send>>> }
impl SuperOps for After {
    fn info(&self) -> FsInfo { self.inner.info() }
    fn root(&self) -> Ino { self.inner.root() }
    fn statfs(&self) -> R<StatFs> { self.inner.statfs() }
    fn sync_fs(&self, w: bool) -> R<()> { self.inner.sync_fs(w) }
    fn iget(&self, i: Ino, g: Gen) -> R<Attr> { self.inner.iget(i, g) }
    fn trait_mutations(&self) -> bool { true }
}
impl InodeOps for After {
    fn lookup(&self, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> {
        let e = self.inner.lookup(d, n, cx);
        let then = self.then.lock().unwrap().take();
        if let Some(f) = then { f(); }
        e
    }
    fn getattr(&self, i: Ino) -> R<Attr> { self.inner.getattr(i) }
    fn setattr(&self, i: Ino, s: &SetAttr, cx: &Cx) -> R<Attr> { self.inner.setattr(i, s, cx) }
    fn readdir(&self, d: Ino, c: u64, p: bool, s: &mut dyn DirSink) -> R<()> { self.inner.readdir(d, c, p, s) }
    fn readlink(&self, i: Ino, o: &mut Vec<u8>) -> R<()> { self.inner.readlink(i, o) }
    fn create(&self, d: Ino, n: &[u8], k: NewNode<'_>, m: u32, cx: &Cx) -> R<Entry> { self.inner.create(d, n, k, m, cx) }
    fn create_x(&self, d: Ino, n: &[u8], k: NewNode<'_>, m: u32, cx: &Cx) -> R<(Entry, PostAttrs)> {
        let e = self.inner.create_x(d, n, k, m, cx);
        let made = self.made.lock().unwrap().take();
        if let Some(f) = made { f(); }
        e
    }
    fn link(&self, i: Ino, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { self.inner.link(i, d, n, cx) }
    fn unlink(&self, d: Ino, n: &[u8], r: bool, cx: &Cx) -> R<()> { self.inner.unlink(d, n, r, cx) }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> { self.inner.rename(od, on, nd, nn, f, cx) }
}
impl FileOps for After { fn fsync(&self, i: Ino, f: Fh, d: bool) -> R<()> { self.inner.fsync(i, f, d) } }
impl AddressSpaceOps for After {}

/// What the attribute cache says of a file whose owner changed between the answer to a lookup and its use. `tell`: what the
/// change moves. Returns (owner by number, owner by name).
fn change_after_lookup(set_up: impl Fn(&mut Serve), tell: impl Fn(&Serve, u64) + Send + 'static) -> (u32, u32) {
    let inner = RamFs::new();
    let cx = Cx::root();
    let ino = inner.create(inner.root(), b"f", NewNode::Reg, 0o644, &cx).unwrap().ino;
    let fs = Arc::new(After { inner: inner.clone(), then: Mutex::new(None), made: Mutex::new(None) });
    let mut sv = Serve::new(fs.clone(), "/");
    set_up(Arc::get_mut(&mut sv).unwrap());
    let weak = Arc::downgrade(&sv);
    *fs.then.lock().unwrap() = Some(Box::new(move || {
        inner.setattr(ino, &owner(1000), &Cx::root()).unwrap();
        tell(&weak.upgrade().unwrap(), ino.0);
    }));
    let walk = || sv.walk(&Users, b"/f", b"/f", true, &xattr::Cred::ROOT, &cx).unwrap_or_else(|_| panic!("walk"));
    let n0 = fscore::serve::attr_overtaken();
    walk();
    assert!(fscore::serve::attr_overtaken() > n0, "not counted");
    let by_number = sv.iview(&Users, ino.0).unwrap().attr.uid;
    (by_number, walk().v.attr.uid)
}

/// /proc: the owner of a process directory follows the credentials of the process, which move the epoch and tell nobody.
#[test]
fn a_lookup_overtaken_by_the_epoch_is_not_remembered() {
    static CRED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    fn gen() -> u64 { CRED.load(std::sync::atomic::Ordering::SeqCst) }
    let r = change_after_lookup(|sv| sv.set_ext_epoch(gen), |_, _| { CRED.fetch_add(1, std::sync::atomic::Ordering::SeqCst); });
    assert_eq!(r, (1000, 1000));
}

/// A chown that ends between the answer and its use.
#[test]
fn a_lookup_overtaken_by_a_chown_is_not_remembered() {
    assert_eq!(change_after_lookup(|_| (), |sv, ino| sv.drop_inode(ino)), (1000, 1000));
}

/// The attributes of the directory that a mkdir reports, when the epoch moved meanwhile and the cache has newer ones already.
#[test]
fn a_mkdir_overtaken_by_the_epoch_leaves_the_newer_owner() {
    let inner = RamFs::new();
    let root = inner.root();
    let fs = Arc::new(After { inner: inner.clone(), then: Mutex::new(None), made: Mutex::new(None) });
    let sv = Serve::new(fs.clone(), "/");
    sv.iview(&Users, root.0).unwrap();
    let weak = Arc::downgrade(&sv);
    *fs.made.lock().unwrap() = Some(Box::new(move || {
        inner.setattr(root, &owner(1000), &Cx::root()).unwrap();
        let sv = weak.upgrade().unwrap();
        sv.bump_ns_gen();
        assert_eq!(sv.iview(&Users, root.0).unwrap().attr.uid, 1000);
    }));
    assert_eq!(call(&sv, 0, VFS_MKDIR, &[b"/d\0".as_ptr() as u64, 0o755]), 0);
    assert_eq!(sv.iview(&Users, root.0).unwrap().attr.uid, 1000);
}
