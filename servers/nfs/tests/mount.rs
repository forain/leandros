//! The file system over the in-process server and a heap page store: what a program on the mount sees, and what the server gets.
use std::sync::Arc;
use std::time::{Duration, Instant};

use fscore::serve::Serve;
use fscore::*;
use nfs4::mock::{Fault, HostEnv, Server, ROOT_INO};
use nfs4::proto::{ft, op, st};
use nfs_client::{kenv, NfsFs, Opts};

fn opts(extra: &str) -> Opts {
    let p: Vec<(String, Option<String>)> = extra.split(',').filter(|s| !s.is_empty()).map(|s| match s.split_once('=') { Some((k, v)) => (k.into(), Some(v.into())), None => (s.into(), None) }).collect();
    Opts::parse("192.0.2.1:/", &p, false).unwrap()
}
/// A mount with the generic layer in front, as the kernel builds it. The `Serve` is kept for good: its address names the mount's pages.
struct M { fs: Arc<NfsFs>, sv: &'static Arc<Serve> }
impl std::ops::Deref for M { type Target = NfsFs; fn deref(&self) -> &NfsFs { &self.fs } }
fn mount(s: &Arc<Server>, extra: &str) -> M { mount_in(&s.env(), opts(extra)) }
fn mount_in(e: &Arc<HostEnv>, o: Opts) -> M {
    let fs = NfsFs::mount(e.clone(), o).unwrap();
    let sv = Serve::new(fs.clone(), "/");
    let w: std::sync::Weak<dyn std::any::Any + Send + Sync> = Arc::downgrade(&sv) as _;
    fs.bind_serve(w);
    M { fs, sv: Box::leak(Box::new(sv)) }
}
/// open(2) through the generic layer: a file number, a device code, or a negative errno.
fn sys_open(m: &M, path: &str, flags: u64) -> i64 {
    let p: &[u8] = path.as_bytes();
    let mut msg = ipc::Message::empty();
    msg.tag = proto::VFS_OPEN;
    msg.data[..8].copy_from_slice(&(&p as *const &[u8] as u64).to_le_bytes());
    msg.data[8..16].copy_from_slice(&flags.to_le_bytes());
    let r = m.sv.handle(kenv::host(), &msg, 1);
    i64::from_le_bytes(r.data[..8].try_into().unwrap())
}
fn sys_cat(m: &M, path: &str) -> Result<Vec<u8>, i64> {
    let fid = sys_open(m, path, 0);
    if fid < 0 { return Err(fid); }
    let (ino, _, fh, ..) = m.sv.file_info(fid as u64).unwrap();
    let r = read(m, Ino(ino), fh, 0, 100_000);
    m.sv.close(fid as u64);
    r.map_err(|e| e.neg())
}
fn root() -> Cx { Cx::root() }
fn user(uid: u32) -> Cx { Cx { fsuid: uid, fsgid: uid, ..Cx::default() } }
fn as_user<T>(uid: u32, f: impl FnOnce(&Cx) -> T) -> T {
    kenv::test::set_cred(xattr::Cred::new(uid, uid));
    let r = f(&user(uid));
    kenv::test::set_cred(xattr::Cred::new(0, 0));
    r
}
fn until(what: &str, f: impl Fn() -> bool) {
    let t = Instant::now();
    while !f() { assert!(t.elapsed() < Duration::from_secs(20), "timeout: {what}"); std::thread::sleep(Duration::from_millis(5)); }
}
fn read(fs: &NfsFs, ino: Ino, fh: Fh, off: u64, len: usize) -> R<Vec<u8>> {
    let mut b = vec![0u8; len];
    let n = fs.read_file(ino, fh, off, b.as_mut_ptr(), len, &root())?;
    b.truncate(n);
    Ok(b)
}
fn write(fs: &NfsFs, ino: Ino, fh: Fh, off: u64, d: &[u8]) -> R<usize> { fs.write_file(ino, fh, off, d.as_ptr(), d.len(), &root()) }
fn close(fs: &NfsFs, ino: Ino, fh: Fh) { fs.flush(ino, fh).unwrap(); fs.release(ino, fh); }
fn create(fs: &NfsFs, dir: Ino, name: &[u8]) -> (Ino, Fh) { let (e, h) = fs.create_open(dir, name, 0o644, 2, &root()).unwrap(); (e.ino, h.unwrap().0) }
/// All of a file through a new open, as another program would read it.
fn cat(fs: &NfsFs, name: &[u8]) -> Vec<u8> {
    let e = fs.lookup(fs.root(), name, &root()).unwrap();
    let (fh, _) = fs.open(e.ino, 0, &root()).unwrap();
    let (mut out, mut b) = (Vec::new(), vec![0u8; 100_000]);
    loop { let n = fs.read_file(e.ino, fh, out.len() as u64, b.as_mut_ptr(), b.len(), &root()).unwrap(); if n == 0 { break; } out.extend_from_slice(&b[..n]); }
    fs.release(e.ino, fh);
    out
}
fn pattern(n: usize) -> Vec<u8> { (0..n).map(|i| (i * 31 + i / 4096) as u8).collect() }

struct Names { v: Vec<(Vec<u8>, u64)>, last: u64, room: usize }
impl DirSink for Names {
    fn push(&mut self, name: &[u8], ino: Ino, _k: DirKind, next: u64, _p: Option<Entry>) -> bool {
        if self.room == 0 { return false; }
        self.room -= 1;
        self.v.push((name.to_vec(), ino.0));
        self.last = next;
        true
    }
    fn room(&self) -> usize { self.room }
}

fn lock(m: &M, who: u32, ino: Ino, fh: Fh, start: u64, end: u64, want: Option<bool>) -> R<bool> {
    let mut r = kenv::test::Req { port: kenv::port_of(m.sv), ino: ino.0, who, start, end, want };
    m.set_lock(ino, fh, start, end, want, &mut r)
}

#[test]
fn locks_between_machines() {
    let s = Server::new();
    let (a, b) = (mount(&s, ""), mount(&s, ""));
    let (ia, fa) = create(&a, a.root(), b"db");
    write(&a, ia, fa, 0, b"0000").unwrap();
    a.flush(ia, fa).unwrap();
    let id = s.find(ROOT_INO, b"db").unwrap();
    let ib = b.lookup(b.root(), b"db", &root()).unwrap().ino;
    let (fb, _) = b.open(ib, 2, &root()).unwrap();
    const END: u64 = u64::MAX;
    assert_eq!(lock(&a, 1001, ia, fa, 0, END, Some(true)), Ok(true));
    assert_eq!(lock(&b, 1002, ib, fb, 0, 1, Some(false)), Ok(false));
    assert_eq!(b.test_lock(ib, fb, 0, 1, false), Ok(Some((0, END, true))));
    // What was written under the lock is seen by the next holder, although his copy is still fresh by its age.
    assert_eq!(read(&b, ib, fb, 0, 4).unwrap(), b"0000");
    write(&a, ia, fa, 0, b"1111").unwrap();
    assert_eq!(lock(&a, 1001, ia, fa, 0, END, None), Ok(true));
    assert_eq!(s.locked(id), []);
    assert_eq!(lock(&b, 1002, ib, fb, 0, END, Some(true)), Ok(true));
    assert_eq!(read(&b, ib, fb, 0, 4).unwrap(), b"1111");
    // The close of the program that holds it gives it back at once.
    kenv::test::drop_locks(1002);
    close(&b, ib, fb);
    assert_eq!(s.locked(id), []);
    assert_eq!(lock(&a, 1001, ia, fa, 0, 1, Some(true)), Ok(true));
    // The end of a program without a close: the flush thread does it.
    kenv::test::drop_locks(1001);
    a.locks_dropped(ia);
    until("the lock is given back", || s.locked(id).is_empty());
    close(&a, ia, fa);
    a.shutdown();
    b.shutdown();
    assert_eq!((s.live_opens(), s.live_clients()), (0, 0));
}

#[test]
fn any_close_writes_the_data_before_the_lock_goes() {
    let s = Server::new();
    let (a, b) = (mount(&s, ""), mount(&s, ""));
    let (ia, fa) = create(&a, a.root(), b"db");
    write(&a, ia, fa, 0, b"0000").unwrap();
    a.flush(ia, fa).unwrap();
    let id = s.find(ROOT_INO, b"db").unwrap();
    let ib = b.lookup(b.root(), b"db", &root()).unwrap().ino;
    let (fb, _) = b.open(ib, 2, &root()).unwrap();
    assert_eq!(read(&b, ib, fb, 0, 4).unwrap(), b"0000");
    assert_eq!(lock(&a, 4001, ia, fa, 0, u64::MAX, Some(true)), Ok(true));
    write(&a, ia, fa, 0, b"1111").unwrap();
    // The program opens the file a second time, only to read, and closes that: its fcntl(2) locks are gone, the first descriptor
    // with the new data is still open.
    let (ro, _) = a.open(ia, 0, &root()).unwrap();
    kenv::test::drop_locks(4001);
    close(&a, ia, ro);
    assert_eq!(s.locked(id), []);
    assert_eq!(lock(&b, 4002, ib, fb, 0, u64::MAX, Some(true)), Ok(true));
    assert_eq!(read(&b, ib, fb, 0, 4).unwrap(), b"1111");
    kenv::test::drop_locks(4002);
    close(&b, ib, fb);
    close(&a, ia, fa);
    a.shutdown();
    b.shutdown();
}

#[test]
fn a_shared_lock_outlives_the_file_it_came_through() {
    let s = Server::new();
    let m = mount(&s, "");
    let (ino, f1) = create(&m, m.root(), b"db");
    let id = s.find(ROOT_INO, b"db").unwrap();
    let (f2, _) = m.open(ino, 0, &root()).unwrap();
    assert_eq!(lock(&m, 2001, ino, f1, 0, 10, Some(false)), Ok(true));
    assert_eq!(lock(&m, 2002, ino, f2, 0, 10, Some(false)), Ok(true));
    kenv::test::drop_locks(2001);
    close(&m, ino, f1);
    assert_eq!(s.locked(id), [(0, 10, false)]);
    // A weaker lock in place of a stronger one reaches the server as well.
    let (f3, _) = m.open(ino, 2, &root()).unwrap();
    assert_eq!(lock(&m, 2003, ino, f3, 20, 30, Some(true)), Ok(true));
    assert_eq!(lock(&m, 2003, ino, f3, 20, 30, Some(false)), Ok(true));
    assert!(s.locked(id).iter().all(|l| !l.2), "{:?}", s.locked(id));
    kenv::test::drop_locks(2002);
    kenv::test::drop_locks(2003);
    close(&m, ino, f2);
    close(&m, ino, f3);
    assert_eq!(s.locked(id), []);
    until("every open is closed", || s.live_opens() == 0);
    m.shutdown();
}

#[test]
fn lost_locks_stop_reads_and_writes() {
    let s = Server::new();
    let m = mount(&s, "");
    let (ino, fh) = create(&m, m.root(), b"db");
    write(&m, ino, fh, 0, b"data").unwrap();
    assert_eq!(lock(&m, 3001, ino, fh, 0, 10, Some(true)), Ok(true));
    s.lock().no_grace = true;
    s.restart();
    m.statfs().unwrap();
    until("the loss is known", || read(&m, ino, fh, 0, 4).is_err());
    assert_eq!(write(&m, ino, fh, 0, b"late"), Err(EIO));
    assert_eq!(lock(&m, 3001, ino, fh, 20, 30, Some(true)), Err(EIO));
    // After the unlock the file is usable again.
    assert_eq!(lock(&m, 3001, ino, fh, 0, u64::MAX, None), Ok(true));
    assert_eq!(read(&m, ino, fh, 0, 4).unwrap(), b"data");
    assert_eq!(lock(&m, 3001, ino, fh, 0, 10, Some(true)), Ok(true));
    kenv::test::drop_locks(3001);
    close(&m, ino, fh);
    m.shutdown();
}

#[test]
fn write_close_read() {
    let s = Server::new();
    let fs = mount(&s, "");
    let data = pattern(300_001);
    let (ino, fh) = create(&fs, fs.root(), b"f");
    for (i, c) in data.chunks(10_007).enumerate() { assert_eq!(write(&fs, ino, fh, i as u64 * 10_007, c).unwrap(), c.len()); }
    assert_eq!(fs.getattr(ino).unwrap().size, data.len() as u64);
    assert_eq!(read(&fs, ino, fh, 299_999, 100).unwrap(), &data[299_999..]);
    close(&fs, ino, fh);
    // After close everything is on the server's stable storage.
    let id = s.find(ROOT_INO, b"f").unwrap();
    assert_eq!(s.stable(id), data);
    assert_eq!(cat(&fs, b"f"), data);
    // A second look at an unchanged file needs no READ.
    let n = s.count(op::READ);
    assert_eq!(cat(&fs, b"f"), data);
    assert_eq!(s.count(op::READ), n);
    fs.shutdown();
    assert_eq!((s.live_opens(), s.live_clients()), (0, 0));
}

#[test]
fn overwrite_append_truncate() {
    let s = Server::new();
    let fs = mount(&s, "");
    s.put(ROOT_INO, b"f", ft::REG, 0o644, &pattern(10_000));
    let ino = fs.lookup(fs.root(), b"f", &root()).unwrap().ino;
    let (fh, _) = fs.open(ino, 2, &root()).unwrap();
    let mut want = pattern(10_000);
    write(&fs, ino, fh, 5_000, b"middle").unwrap();
    want[5_000..5_006].copy_from_slice(b"middle");
    assert_eq!(fs.write_append(ino, fh, b"end".as_ptr(), 3, &root()).unwrap(), (3, 10_000));
    want.extend_from_slice(b"end");
    // A hole.
    write(&fs, ino, fh, 20_000, b"x").unwrap();
    want.resize(20_000, 0);
    want.push(b'x');
    assert_eq!(read(&fs, ino, fh, 0, 30_000).unwrap(), want);
    let a = fs.setattr_fh(ino, fh, &SetAttr { mask: sa::SIZE, size: 6_000, ..SetAttr::default() }, &root()).unwrap();
    assert_eq!(a.size, 6_000);
    fs.setattr_fh(ino, fh, &SetAttr { mask: sa::SIZE, size: 7_000, ..SetAttr::default() }, &root()).unwrap();
    want.truncate(6_000);
    want.resize(7_000, 0);
    assert_eq!(read(&fs, ino, fh, 0, 30_000).unwrap(), want);
    fs.fsync(ino, fh, false).unwrap();
    assert_eq!(s.stable(s.find(ROOT_INO, b"f").unwrap()), want);
    close(&fs, ino, fh);
    fs.shutdown();
}

#[test]
fn close_to_open() {
    let s = Server::new();
    let id = s.put(ROOT_INO, b"f", ft::REG, 0o644, b"first");
    let fs = mount(&s, "");
    assert_eq!(cat(&fs, b"f"), b"first");
    // Another client changes it: the next open sees that although the attributes were still valid.
    s.write_file(id, b"second one");
    assert_eq!(cat(&fs, b"f"), b"second one");
    // Two mounts: what one closed, the other one reads.
    let other = mount(&s, "");
    let ino = other.lookup(other.root(), b"f", &root()).unwrap().ino;
    let (fh, _) = other.open(ino, 1, &root()).unwrap();
    write(&other, ino, fh, 0, b"THIRD").unwrap();
    close(&other, ino, fh);
    assert_eq!(cat(&fs, b"f"), b"THIRDd one");
    fs.shutdown();
    other.shutdown();
}

#[test]
fn replaced_by_name() {
    let s = Server::new();
    s.put(ROOT_INO, b"f", ft::REG, 0o644, b"old");
    let fs = mount(&s, "");
    let old = fs.lookup(fs.root(), b"f", &root()).unwrap().ino;
    // On the server another file takes the name. Opening through the stale entry must not return the old file.
    s.lock().files.get_mut(&ROOT_INO).unwrap().entries.remove(&b"f"[..]);
    s.put(ROOT_INO, b"f", ft::REG, 0o644, b"new");
    assert_eq!(fs.open(old, 0, &root()).err(), Some(ESTALE));
    assert_eq!(cat(&fs, b"f"), b"new");
    fs.shutdown();
    assert_eq!(s.live_opens(), 0);
}

#[test]
fn removed_while_open() {
    let s = Server::new();
    let fs = mount(&s, "");
    let (ino, fh) = create(&fs, fs.root(), b"f");
    write(&fs, ino, fh, 0, b"still here").unwrap();
    fs.unlink(fs.root(), b"f", false, &root()).unwrap();
    assert_eq!(fs.lookup(fs.root(), b"f", &root()).err(), Some(ENOENT));
    assert_eq!(read(&fs, ino, fh, 0, 100).unwrap(), b"still here");
    fs.fsync(ino, fh, false).unwrap();
    // The server would forget the file, so it still has a name there until the last close.
    assert_eq!(s.lock().files[&ROOT_INO].entries.len(), 1);
    close(&fs, ino, fh);
    until("the renamed file is removed", || s.lock().files[&ROOT_INO].entries.is_empty());
    // The same when a rename replaces an open file.
    let (a, ah) = create(&fs, fs.root(), b"a");
    write(&fs, a, ah, 0, b"replaced").unwrap();
    let (b, bh) = create(&fs, fs.root(), b"b");
    close(&fs, b, bh);
    fs.rename(fs.root(), b"b", fs.root(), b"a", RenameFlags(0), &root()).unwrap();
    assert_eq!(read(&fs, a, ah, 0, 100).unwrap(), b"replaced");
    assert_eq!(fs.lookup(fs.root(), b"a", &root()).unwrap().ino, b);
    close(&fs, a, ah);
    until("only one name is left", || s.lock().files[&ROOT_INO].entries.len() == 1);
    fs.shutdown();
}

#[test]
fn permissions_are_the_servers() {
    let s = Server::new();
    let d = s.put(ROOT_INO, b"private", ft::DIR, 0o700, b"");
    s.put(d, b"f", ft::REG, 0o600, b"secret");
    s.put(ROOT_INO, b"exe", ft::REG, 0o711, b"program");
    s.put(ROOT_INO, b"tty", ft::CHR, 0o600, b"");
    let fs = mount(&s, "");
    let dir = fs.lookup(fs.root(), b"private", &root()).unwrap();
    assert_ne!(dir.attr.attributes & ATTR_GATED, 0);
    let f = fs.lookup(dir.ino, b"f", &root()).unwrap().ino;
    assert_eq!(cat(&fs, b"exe"), b"program");
    let exe = fs.lookup(fs.root(), b"exe", &root()).unwrap().ino;
    let tty = fs.lookup(fs.root(), b"tty", &root()).unwrap();
    assert_ne!(tty.attr.attributes & ATTR_GATED, 0);
    as_user(1000, |cx| {
        // Names and data that root brought into the caches are not for everybody.
        assert_eq!(fs.gate(dir.ino, Access::Search, cx), Err(EACCES));
        assert_eq!(fs.lookup(dir.ino, b"f", cx).err(), Some(EACCES));
        assert_eq!(fs.open(f, 0, cx).err(), Some(EACCES));
        assert_eq!(fs.open(dir.ino, 0, cx).err(), Some(EACCES));
        assert_eq!(fs.remote_access(f, 4, cx), Err(EACCES));
        assert_eq!(fs.remote_access(tty.ino, 6, cx), Err(EACCES));
        assert_eq!(fs.create_open(dir.ino, b"new", 0o644, 2, cx).err(), Some(EACCES));
        assert_eq!(fs.unlink(dir.ino, b"f", false, cx), Err(EACCES));
        fs.remote_access(exe, 1, cx).unwrap();
        assert_eq!(fs.remote_access(exe, 4, cx), Err(EACCES));
    });
    assert_eq!(fs.gate(dir.ino, Access::Search, &root()), Ok(()));
    fs.shutdown();
}

/// truncate(2) by path asks the server whether the caller may write: that it takes a new size from the owner is not enough.
#[test]
fn truncate_needs_the_right_to_write() {
    let s = Server::new();
    let (ro, rw) = (s.put(ROOT_INO, b"ro", ft::REG, 0o444, b"read only"), s.put(ROOT_INO, b"rw", ft::REG, 0o644, b"read write"));
    for i in [ro, rw] { s.lock().files.get_mut(&i).unwrap().uid = 1000; }
    let m = mount(&s, "");
    let cut = |path: &str, size: u64| {
        let p: &[u8] = path.as_bytes();
        let mut msg = ipc::Message::empty();
        msg.tag = proto::VFS_TRUNCATE;
        for (i, x) in [&p as *const &[u8] as u64, size, u64::MAX].into_iter().enumerate() { msg.data[i * 8..i * 8 + 8].copy_from_slice(&x.to_le_bytes()); }
        i64::from_le_bytes(m.sv.handle(kenv::host(), &msg, 1).data[..8].try_into().unwrap())
    };
    as_user(1000, |_| assert_eq!((cut("/ro", 0), cut("/rw", 4)), (-13, 0)));
    as_user(1001, |_| assert_eq!((cut("/ro", 0), cut("/rw", 0)), (-13, -13)));
    assert_eq!((sys_cat(&m, "/ro").unwrap(), sys_cat(&m, "/rw").unwrap()), (b"read only".to_vec(), b"read".to_vec()));
    assert_eq!(cut("/ro", 4), 0);
    assert_eq!(sys_cat(&m, "/ro").unwrap(), b"read");
    m.shutdown();
    assert_eq!(s.live_opens(), 0);
}

/// Whole paths, with the generic layer's name and attribute caches filled by root before anybody else comes.
#[test]
fn paths_through_the_generic_layer() {
    let s = Server::new();
    let d = s.put(ROOT_INO, b"private", ft::DIR, 0o700, b"");
    s.put(d, b"f", ft::REG, 0o644, b"in a closed directory");
    s.put(ROOT_INO, b"secret", ft::REG, 0o600, b"secret");
    s.put(ROOT_INO, b"open", ft::REG, 0o644, b"open");
    s.put(ROOT_INO, b"tty", ft::CHR, 0o600, b"");
    s.put(ROOT_INO, b"pipe", ft::FIFO, 0o600, b"");
    let m = mount(&s, "");
    for _ in 0..2 {
        assert_eq!(sys_cat(&m, "/private/f").unwrap(), b"in a closed directory");
        assert_eq!(sys_cat(&m, "/secret").unwrap(), b"secret");
        assert!(sys_open(&m, "/pipe", 0) < -4096);
    }
    as_user(1000, |_| {
        assert_eq!(sys_cat(&m, "/open").unwrap(), b"open");
        assert_eq!(sys_cat(&m, "/private/f"), Err(-13));
        assert_eq!(sys_cat(&m, "/secret"), Err(-13));
        // The generic layer opens these itself; the server's answer counts all the same.
        assert_eq!(sys_open(&m, "/tty", 0), -13);
        assert_eq!(sys_open(&m, "/pipe", 0), -13);
    });
    // Another client replaces a file: the cached name leads to the old one, and open notices.
    s.lock().files.get_mut(&ROOT_INO).unwrap().entries.remove(&b"open"[..]);
    s.put(ROOT_INO, b"open", ft::REG, 0o644, b"replaced");
    assert_eq!(sys_cat(&m, "/open").unwrap(), b"replaced");
    m.shutdown();
    assert_eq!(s.live_opens(), 0);
}

#[test]
fn write_only_file() {
    let s = Server::new();
    let id = s.put(ROOT_INO, b"drop", ft::REG, 0o622, b"0123456789");
    let fs = mount(&s, "");
    as_user(1000, |cx| {
        let ino = fs.lookup(fs.root(), b"drop", cx).unwrap().ino;
        assert_eq!(fs.open(ino, 2, cx).err(), Some(EACCES));
        let (fh, _) = fs.open(ino, 1, cx).unwrap();
        write(&fs, ino, fh, 3, b"abc").unwrap();
        close(&fs, ino, fh);
    });
    assert_eq!(s.stable(id), b"012abc6789");
    fs.shutdown();
}

#[test]
fn listing() {
    let s = Server::new();
    let d = s.put(ROOT_INO, b"d", ft::DIR, 0o755, b"");
    let mut want: Vec<Vec<u8>> = (0..500).map(|i| format!("entry-{i:04}").into_bytes()).collect();
    for n in &want { s.put(d, n, ft::REG, 0o644, b""); }
    let fs = mount(&s, "");
    let dir = fs.lookup(fs.root(), b"d", &root()).unwrap().ino;
    let (mut all, mut at) = (Vec::new(), 0);
    loop {
        let mut n = Names { v: Vec::new(), last: at, room: 37 };
        fs.readdir(dir, at, false, &mut n).unwrap();
        if n.v.is_empty() { break; }
        at = n.last;
        all.extend(n.v);
    }
    assert_eq!((&all[0], &all[1]), (&(b".".to_vec(), dir.0), &(b"..".to_vec(), fs.root().0)));
    let mut got: Vec<Vec<u8>> = all[2..].iter().map(|x| x.0.clone()).collect();
    got.sort();
    want.sort();
    assert_eq!(got, want);
    // The listing told what the names are: the same numbers as a lookup.
    assert_eq!(all.iter().find(|x| x.0 == b"entry-0007").unwrap().1, fs.lookup(dir, b"entry-0007", &root()).unwrap().ino.0);
    fs.shutdown();
}

#[test]
fn namespace() {
    let s = Server::new();
    let fs = mount(&s, "");
    let r = fs.root();
    let d = fs.create(r, b"d", NewNode::Dir, 0o750 | 0o027 << 16, &root()).unwrap();
    assert_eq!(d.attr.mode, S_IFDIR | 0o750);
    assert_eq!(fs.create(r, b"d", NewNode::Dir, 0o755, &root()).err(), Some(EEXIST));
    let l = fs.create(r, b"l", NewNode::Symlink(b"d/f"), 0o777, &root()).unwrap();
    let mut t = Vec::new();
    fs.readlink(l.ino, &mut t).unwrap();
    assert_eq!(t, b"d/f");
    let c = fs.create(r, b"null", NewNode::Chr(kenv::makedev(1, 3)), 0o666, &root()).unwrap();
    assert_eq!(kenv::splitdev(c.attr.rdev), (1, 3));
    let f = fs.create(d.ino, b"f", NewNode::Reg, 0o644, &root()).unwrap();
    let h = fs.link(f.ino, r, b"hard", &root()).unwrap();
    assert_eq!((h.ino, h.attr.nlink), (f.ino, 2));
    fs.unlink(d.ino, b"f", false, &root()).unwrap();
    assert_eq!(fs.getattr(f.ino).unwrap().nlink, 1);
    fs.rename(r, b"hard", d.ino, b"moved", RenameFlags(0), &root()).unwrap();
    assert_eq!(fs.unlink(r, b"d", true, &root()), Err(ENOTEMPTY));
    fs.unlink(d.ino, b"moved", false, &root()).unwrap();
    fs.unlink(r, b"d", true, &root()).unwrap();
    let a = fs.setattr(c.ino, &SetAttr { mask: sa::MODE | sa::UID, mode: 0o600, uid: 7, ..SetAttr::default() }, &root()).unwrap();
    assert_eq!((a.mode & 0o7777, a.uid), (0o600, 7));
    let long = [b'x'; 256];
    assert_eq!(fs.lookup(r, &long, &root()).err(), Some(ENAMETOOLONG));
    fs.shutdown();
}

#[test]
fn server_restart_loses_nothing() {
    let s = Server::new();
    let fs = mount(&s, "timeo=5");
    let (ino, fh) = create(&fs, fs.root(), b"f");
    let data = pattern(150_000);
    write(&fs, ino, fh, 0, &data[..100_000]).unwrap();
    s.restart();
    write(&fs, ino, fh, 100_000, &data[100_000..]).unwrap();
    // The restart also hits between the write and the commit of it.
    s.fault(op::COMMIT, Fault::DropBefore);
    fs.fsync(ino, fh, false).unwrap();
    assert_eq!(s.stable(s.find(ROOT_INO, b"f").unwrap()), data);
    s.restart();
    close(&fs, ino, fh);
    assert_eq!(cat(&fs, b"f"), data);
    fs.shutdown();
}

#[test]
fn write_errors_reach_the_program() {
    let s = Server::new();
    let fs = mount(&s, "");
    let (ino, fh) = create(&fs, fs.root(), b"f");
    let (other, _) = fs.open(ino, 2, &root()).unwrap();
    write(&fs, ino, fh, 0, b"data").unwrap();
    s.fault(op::WRITE, Fault::Status(st::NOSPC));
    // Once for each open file.
    for h in [fh, other] {
        assert_eq!(fs.fsync(ino, h, false), Err(ENOSPC));
        assert_eq!(fs.fsync(ino, h, false), Ok(()));
    }
    fs.release(ino, fh);
    fs.release(ino, other);
    // `sync`: the write itself answers.
    let sy = mount(&s, "sync");
    let (ino, fh) = create(&sy, sy.root(), b"g");
    s.fault(op::WRITE, Fault::Status(st::DQUOT));
    assert_eq!(write(&sy, ino, fh, 0, b"data"), Err(EDQUOT));
    sy.release(ino, fh);
    fs.shutdown();
    sy.shutdown();
}

#[test]
fn unmount_writes_back() {
    let s = Server::new();
    let fs = mount(&s, "");
    let (ino, fh) = create(&fs, fs.root(), b"f");
    write(&fs, ino, fh, 0, b"not closed").unwrap();
    // The periodic round does not wait, sync(2) does.
    fs.sync_fs(false).unwrap();
    let id = s.find(ROOT_INO, b"f").unwrap();
    until("the flush thread wrote it", || s.stable(id) == b"not closed");
    write(&fs, ino, fh, 0, b"NOT").unwrap();
    fs.sync_fs(true).unwrap();
    assert_eq!(s.stable(id), b"NOT closed");
    write(&fs, ino, fh, 4, b"CLOSED").unwrap();
    fs.shutdown();
    assert_eq!(s.stable(id), b"NOT CLOSED");
    assert_eq!((s.live_opens(), s.live_clients()), (0, 0));
}

/// The server is gone and the mount is hard: the end of the mount gives up what it cannot write, and says so.
#[test]
fn unmount_without_a_server() {
    let s = Server::new();
    let mut o = opts("timeo=5");
    o.last = (1_000_000_000, 60_000_000_000);
    let env = s.env();
    let fs = NfsFs::mount(env.clone(), o).unwrap();
    let sv = Serve::new(fs.clone(), "/");
    let w: std::sync::Weak<dyn std::any::Any + Send + Sync> = Arc::downgrade(&sv) as _;
    fs.bind_serve(w);
    let _ = Box::leak(Box::new(sv));
    for i in 0..20u8 {
        let (ino, fh) = create(&fs, fs.root(), &[b'a' + i]);
        write(&fs, ino, fh, 0, b"never written").unwrap();
    }
    s.lock().refuse = true;
    s.drop_connections();
    let t = std::time::Instant::now();
    fs.shutdown();
    assert!(t.elapsed().as_secs() < 40, "{:?}", t.elapsed());
    assert!(env.logs.lock().unwrap().iter().any(|l| l.contains("not all data")));
}

/// Data that the server refuses: sync says so, and so does the end of the mount, also when the flush thread met it before.
#[test]
fn a_refused_write_is_told() {
    let s = Server::new();
    let logged = |by_thread: bool, refuse: bool| {
        let env = s.env();
        let fs = NfsFs::mount(env.clone(), opts("")).unwrap();
        let sv = Serve::new(fs.clone(), "/");
        let w: std::sync::Weak<dyn std::any::Any + Send + Sync> = Arc::downgrade(&sv) as _;
        fs.bind_serve(w);
        let _ = Box::leak(Box::new(sv));
        let name = [b'0' + by_thread as u8 * 2 + refuse as u8];
        let (ino, fh) = create(&fs, fs.root(), &name);
        write(&fs, ino, fh, 0, b"data").unwrap();
        if refuse { s.fault(op::WRITE, Fault::Status(st::NOSPC)); }
        if by_thread {
            fs.sync_fs(false).unwrap();
            until("the flush thread tried", || s.lock().faults.is_empty() && s.lock().done.get(&op::WRITE).is_some());
            // One thread writes everything: when a later file is there, it is done with this one.
            let after = [b'a' + refuse as u8];
            let (i2, f2) = create(&fs, fs.root(), &after);
            write(&fs, i2, f2, 0, b"after").unwrap();
            fs.sync_fs(false).unwrap();
            until("the flush thread wrote on", || s.stable(s.find(ROOT_INO, &after).unwrap()) == b"after");
        }
        fs.shutdown();
        let l = env.logs.lock().unwrap().iter().any(|l| l.contains("not all data"));
        l
    };
    assert!(!logged(false, false));
    assert!(logged(false, true));
    assert!(!logged(true, false));
    assert!(logged(true, true));
    let fs = mount(&s, "");
    let (ino, fh) = create(&fs, fs.root(), b"sync");
    write(&fs, ino, fh, 0, b"data").unwrap();
    s.fault(op::WRITE, Fault::Status(st::NOSPC));
    assert_eq!(fs.sync_fs(true), Err(Errno(28)));
    fs.sync_fs(true).unwrap();
    fs.shutdown();
}

#[test]
fn two_writers_one_append() {
    let s = Server::new();
    let fs = mount(&s, "");
    let (ino, fh) = create(&fs, fs.root(), b"log");
    std::thread::scope(|t| for id in 0..4u8 {
        let fs = &fs;
        t.spawn(move || for _ in 0..200 { assert_eq!(fs.write_append(ino, fh, [id; 100].as_ptr(), 100, &root()).unwrap().0, 100); });
    });
    close(&fs, ino, fh);
    let d = s.stable(s.find(ROOT_INO, b"log").unwrap());
    assert_eq!(d.len(), 80_000);
    // No record is torn or lost.
    let mut n = [0; 4];
    for r in d.chunks(100) { assert!(r.iter().all(|b| *b == r[0])); n[r[0] as usize] += 1; }
    assert_eq!(n, [200; 4]);
    fs.shutdown();
}

/// A directory without an end does not fill the memory; directories are forgotten as well.
#[test]
fn many_names() {
    let s = Server::new();
    let n = 3 * kenv::MAX_NODES;
    for i in 0..n { s.put(ROOT_INO, format!("n{i:06}").as_bytes(), if i % 2 == 0 { ft::DIR } else { ft::REG }, 0o755, b""); }
    let m = mount(&s, "");
    let mut seen = 0;
    let mut at = 0;
    loop {
        let mut l = Names { v: Vec::new(), last: at, room: 200 };
        m.readdir(m.root(), at, true, &mut l).unwrap();
        if l.v.is_empty() { break; }
        at = l.last;
        seen += l.v.len();
        assert!(m.node_count() <= kenv::MAX_NODES + 512, "{}", m.node_count());
    }
    assert_eq!(seen, n + 2);
    assert!(m.lookup(m.root(), b"n000000", &root()).is_ok());
}

/// Below an overlay more nodes are kept, and drop_caches forgets none, but there is an end to it. The root of the layer always stays.
#[test]
fn many_names_below_an_overlay() {
    const PORT: u32 = 0x7f00_0001;
    let s = Server::new();
    let n = 5 * kenv::MAX_NODES;
    s.put(ROOT_INO, b"layer", ft::DIR, 0o755, b"");
    for i in 0..n { s.put(ROOT_INO, format!("n{i:06}").as_bytes(), if i % 2 == 0 { ft::DIR } else { ft::REG }, 0o755, b""); }
    let m = mount(&s, "");
    let layer = m.lookup(m.root(), b"layer", &root()).unwrap().ino;
    fscore::serve::register(PORT, m.sv.clone());
    fscore::stack::pin_port(PORT, layer);
    let (mut at, mut most) = (0, 0);
    loop {
        let mut l = Names { v: Vec::new(), last: at, room: 200 };
        m.readdir(m.root(), at, true, &mut l).unwrap();
        if l.v.is_empty() { break; }
        at = l.last;
        most = most.max(m.node_count());
    }
    assert!(most > kenv::MAX_NODES + 512 && most <= 2 * kenv::MAX_NODES + 512, "{most}");
    m.getattr(layer).unwrap();
    let had = m.node_count();
    m.drop_caches(3);
    assert_eq!(m.node_count(), had);
    fscore::stack::unpin_port(PORT, layer);
    m.drop_caches(3);
    assert!(m.node_count() < had);
    fscore::serve::unregister(PORT);
}

/// Two clients append in turn: nothing is overwritten.
#[test]
fn two_clients_append() {
    let s = Server::new();
    let (a, b) = (mount(&s, ""), mount(&s, ""));
    let (ia, ha) = create(&a, a.root(), b"log");
    let ib = b.lookup(b.root(), b"log", &root()).unwrap().ino;
    let (hb, _) = b.open(ib, 1, &root()).unwrap();
    let mut want = Vec::new();
    for i in 0..20u32 {
        let l = format!("line {i}\n");
        let (fs, ino, fh) = if i % 2 == 0 { (&a, ia, ha) } else { (&b, ib, hb) };
        assert_eq!(fs.write_append(ino, fh, l.as_ptr(), l.len(), &root()).unwrap(), (l.len(), want.len() as u64));
        fs.fsync(ino, fh, false).unwrap();
        want.extend_from_slice(l.as_bytes());
    }
    close(&a, ia, ha);
    close(&b, ib, hb);
    assert_eq!(cat(&a, b"log"), want);
}

/// sync(2) and syncfs(2) reach the server, by the generic layer; an error is told.
#[test]
fn sync_writes_back() {
    let s = Server::new();
    let m = mount(&s, "");
    let (ino, fh) = create(&m, m.root(), b"f");
    write(&m, ino, fh, 0, b"data").unwrap();
    let id = s.find(ROOT_INO, b"f").unwrap();
    assert_eq!(s.stable(id), b"");
    let mut msg = ipc::Message::empty();
    msg.tag = proto::VFS_FSYNC;
    msg.data[8..16].copy_from_slice(&proto::FSYNC_KIND_SYNC.to_le_bytes());
    let r = m.sv.handle(kenv::host(), &msg, 1);
    assert_eq!(i64::from_le_bytes(r.data[..8].try_into().unwrap()), 0);
    assert_eq!(s.stable(id), b"data");
    close(&m, ino, fh);
}

#[test]
fn options() {
    let p = |src: &str, o: &str| {
        let v: Vec<(String, Option<String>)> = o.split(',').filter(|s| !s.is_empty()).map(|s| match s.split_once('=') { Some((k, v)) => (k.into(), Some(v.into())), None => (s.into(), None) }).collect();
        Opts::parse(src, &v, false)
    };
    // What mount.nfs of nfs-utils passes.
    let o = p("server:/srv/data", "vers=4.2,addr=192.0.2.7,clientaddr=192.0.2.9,rsize=65536,soft,timeo=50,retrans=3").unwrap();
    assert_eq!((o.addr, o.port, &o.path[..], o.rsize, o.soft, o.timeo_ns, o.retrans), ("192.0.2.7".parse().unwrap(), 2049, &b"/srv/data"[..], 65536, true, 5_000_000_000, 3));
    let o = p("[2001:db8::1]:/", "noac,noresvport,ro").unwrap();
    assert_eq!((o.addr, o.acreg, o.sync, o.resvport, o.rdonly), ("2001:db8::1".parse().unwrap(), (0, 0), true, false, true));
    for (src, opt, e) in [("server:/x", "", 22), ("/x", "addr=192.0.2.1", 22), ("h:x", "addr=192.0.2.1", 22), ("h:/a/../b", "addr=192.0.2.1", 22), ("192.0.2.1:/", "vers=4.1", 93), ("192.0.2.1:/", "vers=3", 93),
                          ("192.0.2.1:/", "proto=udp", 93), ("192.0.2.1:/", "sec=krb5", 22), ("192.0.2.1:/", "xprtsec=tls", 22), ("192.0.2.1:/", "nosuchoption", 22), ("192.0.2.1:/", "port=70000", 22), ("192.0.2.1:/", "actimeo=x", 22)] {
        assert_eq!(p(src, opt).err(), Some(Errno(e)), "{src} {opt}");
    }
    // The mount API's table knows every option the parser takes.
    for o in ["addr", "clientaddr", "vers", "minorversion", "proto", "sec", "rsize", "hard", "soft", "softerr", "noac", "lookupcache", "nolock", "local_lock", "nconnect", "resvport", "_netdev"] {
        assert!(mountapi::NFS.iter().any(|x| x.name == o), "{o}");
    }
}

/// Somebody else has taken a dirty page to write it. Before he does, it is written, dropped, and written again with newer data:
/// the older bytes may not reach the server last.
#[test]
fn an_older_write_does_not_overtake_a_newer_one() {
    let s = Server::new();
    let a = mount(&s, "");
    let (ino, fh) = create(&a, a.root(), b"f");
    write(&a, ino, fh, 0, &[1; 4096]).unwrap();
    let key = fscore::fast::key_of(kenv::sb_of(a.sv).unwrap(), ino.0).unwrap();
    let fs = a.fs.clone();
    kenv::heap_store().after_live.lock().push((key, Box::new(move || {
        fs.flush(ino, fh).unwrap();
        kenv::store().invalidate_clean_range(key, 0, u64::MAX);
        write(&fs, ino, fh, 0, &[2; 4096]).unwrap();
        fs.flush(ino, fh).unwrap();
    })));
    a.flush_pages(ino);
    assert!(kenv::heap_store().after_live.lock().iter().all(|h| h.0 != key));
    kenv::store().invalidate_clean_range(key, 0, u64::MAX);
    assert_eq!(cat(&a, b"f"), [2; 4096]);
    a.fs.release(ino, fh);
    a.shutdown();
}

/// `rm -r` removes what it has listed before it asks for more: every name comes, and none twice.
#[test]
fn listing_while_removing() {
    let s = Server::new();
    let d = s.put(ROOT_INO, b"d", ft::DIR, 0o755, b"");
    for i in 0..300 { s.put(d, format!("entry-{i:03}").as_bytes(), ft::REG, 0o644, b""); }
    let fs = mount(&s, "");
    let dir = fs.lookup(fs.root(), b"d", &root()).unwrap().ino;
    let mut at = 2;
    loop {
        let mut n = Names { v: Vec::new(), last: at, room: 20 };
        fs.readdir(dir, at, false, &mut n).unwrap();
        if n.v.is_empty() { break; }
        at = n.last;
        for (name, _) in &n.v { fs.unlink(dir, name, false, &root()).unwrap(); }
    }
    fs.unlink(fs.root(), b"d", true, &root()).unwrap();
    assert_eq!(s.find(ROOT_INO, b"d"), None);
    fs.shutdown();
}

/// A killed program has unsaved data in several files and a lock, and the server says nothing: its exit is over soon, the data is
/// not taken for written, and the server gets it, and the lock back, when it answers again.
#[test]
fn a_killed_programs_exit_does_not_wait_for_a_silent_server() {
    let s = Server::new();
    let mut o = opts("timeo=5");
    o.leave_ns = 700_000_000;
    let fs = NfsFs::mount(s.env(), o).unwrap();
    let sv: &'static Arc<Serve> = Box::leak(Box::new(Serve::new(fs.clone(), "/")));
    fs.bind_serve(Arc::downgrade(sv) as _);
    let files: Vec<(Ino, Fh)> = (0..12u8).map(|i| create(&fs, fs.root(), &[b'u', b'a' + i])).collect();
    for (ino, fh) in &files { write(&fs, *ino, *fh, 0, b"unsaved").unwrap(); }
    s.lock().mute = true;
    nfs4::mock::set_leaving(true);
    let t = Instant::now();
    for (ino, fh) in &files { assert!(fs.flush(*ino, *fh).is_err(), "taken for written"); fs.release(*ino, *fh); }
    let took = t.elapsed();
    nfs4::mock::set_leaving(false);
    assert!(took >= Duration::from_millis(600) && took < Duration::from_secs(5), "{took:?}");
    let ids: Vec<u64> = (0..12u8).map(|i| s.find(ROOT_INO, &[b'u', b'a' + i]).unwrap()).collect();
    assert!(ids.iter().all(|i| s.stable(*i).is_empty()));
    s.lock().mute = false;
    until("the data arrives", || ids.iter().all(|i| s.stable(*i) == b"unsaved") && s.live_opens() == 0);
    fs.shutdown();
}

/// Programs are killed in the middle of their calls while replies get lost, as in `killed_in_a_call` of /bin/nfstest. The mount goes
/// on, and when it ends nothing of them is left on the server.
#[test]
fn killed_programs_leave_nothing_on_the_server() {
    let s = Server::new();
    let m = mount(&s, "timeo=5");
    for i in 0..6u64 {
        let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        std::thread::scope(|t| {
            for k in 0..4u8 {
                let (m, killed) = (&m, killed.clone());
                t.spawn(move || {
                    let dead = killed.clone();
                    nfs4::mock::in_process(killed);
                    let name = [b'k', b'0' + k];
                    while !dead.load(std::sync::atomic::Ordering::Acquire) {
                        if let Ok((e, Some((fh, _)))) = m.create_open(m.root(), &name, 0o644, 1, &root()) {
                            let _ = m.write_append(e.ino, fh, [7u8; 5000].as_ptr(), 5000, &root());
                            let _ = m.flush(e.ino, fh);
                            m.release(e.ino, fh);
                            let _ = m.getattr(e.ino);
                        }
                        let _ = m.unlink(m.root(), &name, false, &root());
                    }
                });
            }
            std::thread::sleep(Duration::from_millis(100));
            for o in [op::OPEN, op::GETATTR, op::WRITE] { s.fault(o, Fault::Silent); }
            std::thread::sleep(Duration::from_millis(20 + 70 * i));
            killed.store(true, std::sync::atomic::Ordering::Release);
        });
        let (ino, fh) = create(&m, m.root(), format!("after-{i}").as_bytes());
        write(&m, ino, fh, 0, b"alive").unwrap();
        close(&m, ino, fh);
    }
    m.shutdown();
    assert_eq!((s.live_opens(), s.live_clients()), (0, 0));
}

/// The flush thread is in the middle of a WRITE of a file when the mount ends: the end waits for it and writes the rest.
#[test]
fn unmount_waits_for_the_write_of_the_flush_thread() {
    let s = Server::new();
    let env = s.env();
    let a = mount_in(&env, opts(""));
    let (ino, fh) = create(&a, a.root(), b"f");
    write(&a, ino, fh, 0, &[1; 4096]).unwrap();
    let key = fscore::fast::key_of(kenv::sb_of(a.sv).unwrap(), ino.0).unwrap();
    let (held, is_held) = std::sync::mpsc::channel();
    {
        // The last one is run first: by the pass that takes the page. The other one by the WRITE, which nobody can overtake by then.
        let mut h = kenv::heap_store().after_live.lock();
        h.push((key, Box::new(move || { held.send(()).unwrap(); std::thread::sleep(Duration::from_millis(300)); })));
        h.push((key, Box::new(|| ())));
    }
    a.sync_fs(false).unwrap();
    is_held.recv_timeout(Duration::from_secs(20)).unwrap();
    write(&a, ino, fh, 4096, &[2; 4096]).unwrap();
    a.shutdown();
    assert_eq!(s.stable(s.find(ROOT_INO, b"f").unwrap()), [[1; 4096], [2; 4096]].concat());
    assert_eq!(*env.logs.lock().unwrap(), [""; 0]);
}

/// The same with a server that is gone: the end of the mount does not wait for ever for the flush thread, which waits for the server.
#[test]
fn unmount_without_a_server_while_the_flush_thread_writes() {
    let s = Server::new();
    let env = s.env();
    let mut o = opts("timeo=5");
    o.last = (1_000_000_000, 60_000_000_000);
    let a = mount_in(&env, o);
    let (ino, fh) = create(&a, a.root(), b"f");
    write(&a, ino, fh, 0, b"never written").unwrap();
    let key = fscore::fast::key_of(kenv::sb_of(a.sv).unwrap(), ino.0).unwrap();
    let (held, is_held) = std::sync::mpsc::channel();
    {
        let mut h = kenv::heap_store().after_live.lock();
        h.push((key, Box::new(move || held.send(()).unwrap())));
        h.push((key, Box::new(|| ())));
    }
    s.lock().refuse = true;
    s.drop_connections();
    a.sync_fs(false).unwrap();
    is_held.recv_timeout(Duration::from_secs(20)).unwrap();
    let t = Instant::now();
    a.shutdown();
    assert!(t.elapsed().as_secs() < 20, "{:?}", t.elapsed());
    assert!(env.logs.lock().unwrap().iter().any(|l| l.contains("not all data")));
}
