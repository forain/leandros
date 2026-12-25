//! The client against the in-process server: normal operation, lost connections, server restarts, revoked state, hostile replies.
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nfs4::attr::{SetAttrs, SetTime};
use nfs4::client::*;
use nfs4::mock::*;
use nfs4::ops::Kind;
use nfs4::proto::*;
use nfs4::{Cred, FileHandle};

fn cfg() -> Config {
    Config { owner: b"test-1".to_vec(), verifier: *b"boot0001", machine: b"host".to_vec(), timeo_ns: 300_000_000, soft: None, rsize: 1 << 20, wsize: 1 << 20, leave_ns: 10_000_000_000 }
}
fn mount(s: &Arc<Server>) -> (Arc<Client>, FileHandle) { mount_cfg(s, cfg()) }
fn mount_cfg(s: &Arc<Server>, c: Config) -> (Arc<Client>, FileHandle) {
    let c = Client::start(s.env(), c).unwrap();
    let r = c.mount_root(b"/").unwrap().0;
    (c, r)
}
const ROOT: Cred = Cred::ROOT;
fn until(what: &str, f: impl Fn() -> bool) {
    let t = Instant::now();
    while !f() { assert!(t.elapsed() < Duration::from_secs(20), "timeout: {what}"); std::thread::sleep(Duration::from_millis(5)); }
}

#[test]
fn files_and_directories() {
    let s = Server::new();
    let (c, root) = mount(&s);
    assert_eq!((c.limits().rsize, c.limits().wsize), (65536, 65536));
    let d = c.create(&ROOT, &root, b"dir", Kind::Dir, &SetAttrs::mode(0o750)).unwrap();
    let a = d.attrs.unwrap();
    assert_eq!((a.ftype, a.mode, a.nlink), (ft::DIR, 0o750, 2));
    let o = c.open_create(&ROOT, &d.fh, b"file", 3, &SetAttrs::mode(0o640)).unwrap();
    let data: Vec<u8> = (0..200_000u32).map(|i| (i * 7) as u8).collect();
    c.write_stable(&o.open, &[(0, &data[..150_000]), (150_000, &data[150_000..])]).unwrap();
    assert_eq!(s.stable(s.find(s.find(ROOT_INO, b"dir").unwrap(), b"file").unwrap()), data);
    let mut got = vec![0; data.len() + 10];
    let mut at = 0;
    loop { let (n, eof) = c.read(&o.open, at as u64, &mut got[at..]).unwrap(); at += n; if eof { break; } }
    assert_eq!((at, &got[..at]), (data.len(), &data[..]));
    assert_eq!(c.open_create(&ROOT, &d.fh, b"file", 3, &SetAttrs::mode(0o640)).err(), Some(Error::Nfs(st::EXIST)));
    let a = c.setattr(&ROOT, &o.fh, Some(&o.open), &SetAttrs { size: Some(5), mtime: Some(SetTime::At(-1)), ..Default::default() }).unwrap().unwrap();
    assert_eq!((a.size, a.mtime_ns), (5, -1_000_000_000 + 5));
    c.link(&ROOT, &o.fh, &root, b"second").unwrap();
    c.rename(&ROOT, &root, b"second", &d.fh, b"moved").unwrap();
    assert_eq!(c.lookup(&ROOT, &d.fh, b"moved").unwrap().fh, o.fh);
    assert_eq!(c.getattr(&ROOT, &o.fh).unwrap().nlink, 2);
    let l = c.create(&ROOT, &root, b"lnk", Kind::Symlink(b"dir/file"), &SetAttrs::mode(0o777)).unwrap();
    assert_eq!(c.readlink(&ROOT, &l.fh).unwrap(), b"dir/file");
    let n = c.create(&ROOT, &root, b"dev", Kind::Chr(5, 1), &SetAttrs::mode(0o600)).unwrap().attrs.unwrap();
    assert_eq!((n.ftype, n.rawdev), (ft::CHR, (5, 1)));
    assert_eq!(c.remove(&ROOT, &root, b"dir").err(), Some(Error::Nfs(st::NOTEMPTY)));
    c.remove(&ROOT, &d.fh, b"moved").unwrap();
    assert_eq!(c.lookup(&ROOT, &d.fh, b"moved").err(), Some(Error::Nfs(st::NOENT)));
    for bad in [&b""[..], b".", b"..", b"a/b", b"a\0"] { assert_eq!(c.lookup(&ROOT, &root, bad).err(), Some(Error::Os(22))); }
    c.close(&o.open);
    assert_eq!(s.live_opens(), 0);
    c.stop();
    assert_eq!(s.live_clients(), 0, "the client ID is given back");
}

#[test]
fn listing_in_parts() {
    let s = Server::new();
    for i in 0..500 { s.put(ROOT_INO, format!("name-{i:04}").as_bytes(), ft::REG, 0o644, b""); }
    let (c, root) = mount(&s);
    let (mut names, mut cookie, mut verf, mut rounds) = (Vec::new(), 0, [0; 8], 0);
    loop {
        let r = c.readdir(&ROOT, &root, cookie, verf, 8192, &mut |e| { assert!(e.attrs.fh.is_some() && e.attrs.usable()); if names.len() == 7 && rounds == 0 { return false; } names.push(e.name.to_vec()); true }).unwrap();
        cookie = r.last;
        verf = r.verf;
        rounds += 1;
        if r.eof { break; }
    }
    assert_eq!(names.len(), 500);
    assert!(rounds > 5 && names.windows(2).all(|w| w[0] < w[1]));
    c.stop();
}

#[test]
fn permissions_belong_to_the_caller() {
    let s = Server::new();
    let f = s.put(ROOT_INO, b"f", ft::REG, 0o640, b"x");
    { let mut m = s.lock(); let f = m.files.get_mut(&f).unwrap(); f.uid = 1000; f.gid = 50; }
    let (c, root) = mount(&s);
    let fh = c.lookup(&ROOT, &root, b"f").unwrap().fh;
    let (own, grp, other) = (Cred::new(1000, 1000, &[]), Cred::new(7, 7, &[50]), Cred::new(7, 7, &[]));
    assert_eq!(c.access(&own, &fh, 0x3f).unwrap().0, acc::READ | acc::MODIFY | acc::EXTEND | acc::DELETE);
    assert_eq!(c.access(&grp, &fh, 0x3f).unwrap().0, acc::READ);
    assert_eq!(c.open_fh(&grp, &fh, 3).err(), Some(Error::Nfs(st::ACCESS)));
    assert!(c.open_fh(&grp, &fh, 1).is_ok());
    assert_eq!(c.open_fh(&other, &fh, 1).err(), Some(Error::Nfs(st::ACCESS)));
    c.stop();
}

#[test]
fn lost_replies_do_not_repeat_the_change() {
    let s = Server::new();
    let (c, root) = mount(&s);
    for (i, f) in [Fault::DropBefore, Fault::DropAfter, Fault::Silent].into_iter().enumerate() {
        let n = format!("d{i}");
        s.fault(op::CREATE, f);
        c.create(&ROOT, &root, n.as_bytes(), Kind::Dir, &SetAttrs::mode(0o755)).unwrap();
        s.fault(op::REMOVE, f);
        c.remove(&ROOT, &root, n.as_bytes()).unwrap();
        assert_eq!((s.count(op::CREATE), s.count(op::REMOVE)), (i as u64 + 1, i as u64 + 1));
        s.fault(op::LOOKUP, f);
        assert_eq!(c.lookup(&ROOT, &root, b"none").err(), Some(Error::Nfs(st::NOENT)));
    }
    s.fault(op::SEQUENCE, Fault::Status(st::DELAY));
    c.create(&ROOT, &root, b"later", Kind::Dir, &SetAttrs::mode(0o755)).unwrap();
    s.fault(op::CREATE, Fault::Status(st::DELAY));
    c.create(&ROOT, &root, b"later2", Kind::Dir, &SetAttrs::mode(0o755)).unwrap();
    // The attributes after the change may fail, the change is done.
    s.fault(op::GETATTR, Fault::Status(st::DELAY));
    assert!(c.create(&ROOT, &root, b"noattr", Kind::Dir, &SetAttrs::mode(0o755)).unwrap().attrs.is_none());
    assert_eq!(s.count(op::CREATE), 6);
    c.stop();
}

#[test]
fn killed_task_leaves_nothing_behind() {
    let s = Server::new();
    s.put(ROOT_INO, b"f", ft::REG, 0o644, b"x");
    let (c, root) = mount(&s);
    s.fault(op::OPEN, Fault::Silent);
    set_killed(true);
    assert_eq!(c.open_name(&ROOT, &root, b"f", 1).err(), Some(Error::Os(4)));
    set_killed(false);
    // The request is seen through and the file closed again, and its slot works.
    until("late open closed", || s.count(op::OPEN) == 1 && s.live_opens() == 0);
    let o = c.open_name(&ROOT, &root, b"f", 1).unwrap();
    set_killed(true);
    c.close(&o.open);
    set_killed(false);
    until("late close", || s.live_opens() == 0);
    for _ in 0..40 { c.getattr(&ROOT, &root).unwrap(); }
    c.stop();
}

/// The exit of a killed process waits for a server that answers, however slowly, and only `leave_ns` for one that does not; that
/// time counts once, not for each request. The server gets the data later from somebody else.
#[test]
fn leaving_task_waits_only_for_a_live_server() {
    let s = Server::new();
    for n in [&b"f"[..], b"g"] { s.put(ROOT_INO, n, ft::REG, 0o644, b"x"); }
    let (c, root) = mount_cfg(&s, Config { leave_ns: 600_000_000, ..cfg() });
    let (f, g) = (c.open_name(&ROOT, &root, b"f", 3).unwrap(), c.open_name(&ROOT, &root, b"g", 3).unwrap());
    let id = s.find(ROOT_INO, b"f").unwrap();
    set_leaving(true);
    s.lock().slow = 200;
    let t = Instant::now();
    for i in 0..8u8 { c.write_stable(&f.open, &[(i as u64, &[b'0' + i])]).unwrap(); }
    assert!(t.elapsed() > Duration::from_millis(1200), "the server was not slow");
    assert_eq!(s.stable(id), b"01234567");
    { let mut s = s.lock(); s.slow = 0; s.mute = true; }
    let t = Instant::now();
    assert_eq!(c.write_stable(&f.open, &[(0, b"new")]).err(), Some(Error::Os(4)));
    let first = t.elapsed();
    assert!(first >= Duration::from_millis(550) && first < Duration::from_secs(5), "{first:?}");
    let t = Instant::now();
    for _ in 0..20 { assert_eq!(c.write_stable(&g.open, &[(0, b"new")]).err(), Some(Error::Os(4))); }
    c.close(&g.open);
    assert!(t.elapsed() < Duration::from_millis(500), "each request waited again: {:?}", t.elapsed());
    set_leaving(false);
    assert_eq!(s.stable(id), b"01234567");
    s.lock().mute = false;
    // One that is not leaving waits, and the next that leaves gets its answers again.
    c.write_stable(&f.open, &[(0, b"new")]).unwrap();
    set_leaving(true);
    c.write_stable(&f.open, &[(3, b"er")]).unwrap();
    // It answers everybody but this one: bounded as well.
    for _ in 0..200 { s.fault(op::WRITE, Fault::Status(st::DELAY)); }
    let t = Instant::now();
    assert_eq!(c.write_stable(&f.open, &[(0, b"never")]).err(), Some(Error::Os(4)));
    assert!(t.elapsed() >= Duration::from_secs(3) && t.elapsed() < Duration::from_secs(20), "{:?}", t.elapsed());
    set_leaving(false);
    s.lock().faults.clear();
    until("close", || s.live_opens() == 1);
    c.close(&f.open);
    assert_eq!((s.live_opens(), s.stable(id)), (0, b"newer567".to_vec()));
    c.stop();
}

#[test]
fn server_restart_keeps_opens_and_data() {
    for no_grace in [false, true] {
        let s = Server::new();
        s.lock().no_grace = no_grace;
        let (c, root) = mount(&s);
        let o = c.open_create(&ROOT, &root, b"f", 3, &SetAttrs::mode(0o644)).unwrap();
        let ino = s.find(ROOT_INO, b"f").unwrap();
        c.write_stable(&o.open, &[(0, b"first")]).unwrap();
        s.restart();
        c.write_stable(&o.open, &[(5, b"second")]).unwrap();
        assert_eq!(s.stable(ino), b"firstsecond");
        // A restart between WRITE and COMMIT: the lost data is sent again.
        let big = vec![7u8; 100_000];
        s.fault(op::COMMIT, Fault::DropBefore);
        let (s2, t) = (s.clone(), Instant::now());
        let h = std::thread::spawn(move || { while s2.lock().faults.iter().any(|f| f.0 == op::COMMIT) { assert!(t.elapsed().as_secs() < 20); std::thread::yield_now(); } s2.restart(); });
        c.write_stable(&o.open, &[(0, &big)]).unwrap();
        h.join().unwrap();
        c.write_stable(&o.open, &[(100_000, b"end")]).unwrap();
        assert_eq!(s.stable(ino).len(), 100_003);
        assert_eq!(&s.stable(ino)[..100_000], &big[..]);
        c.close(&o.open);
        until("closed", || s.live_opens() == 0);
        c.stop();
    }
}

#[test]
fn verifier_change_repeats_the_writes() {
    let s = Server::new();
    let (c, root) = mount(&s);
    let o = c.open_create(&ROOT, &root, b"f", 3, &SetAttrs::mode(0o644)).unwrap();
    let (w1, w2) = (c.write(&o.open, 0, b"abc", false).unwrap(), c.write(&o.open, 0, b"abc", true).unwrap());
    assert!(!w1.stable && w2.stable);
    s.restart();
    assert_ne!(c.commit(&ROOT, &o.fh).unwrap().0, w1.verf);
    c.stop();
}

#[test]
fn revoked_and_forgotten_state_is_regained() {
    let s = Server::new();
    let f = s.put(ROOT_INO, b"f", ft::REG, 0o644, b"hello");
    let (c, root) = mount(&s);
    let o = c.open_name(&ROOT, &root, b"f", 3).unwrap();
    let mut b = [0; 5];
    s.revoke_opens();
    assert_eq!(c.read(&o.open, 0, &mut b).unwrap(), (5, true));
    s.forget_sessions();
    assert_eq!(c.read(&o.open, 0, &mut b).unwrap(), (5, true));
    // The file is gone when its open has to be regained: EIO at the end, not a hang.
    s.lock().files.remove(&f);
    s.revoke_opens();
    assert!(c.read(&o.open, 0, &mut b).is_err());
    c.close(&o.open);
    assert!(c.getattr(&ROOT, &root).is_ok());
    c.stop();
}

#[test]
fn delegations_are_returned() {
    let s = Server::new();
    s.put(ROOT_INO, b"f", ft::REG, 0o644, b"hello");
    s.lock().delegate = true;
    let (c, root) = mount(&s);
    let o = c.open_name(&ROOT, &root, b"f", 1).unwrap();
    assert_eq!(s.lock().delegs, 0);
    c.close(&o.open);
    c.stop();
}

/// A server that takes connections and closes them is not asked again and again; once it answers, it is asked at once.
#[test]
fn a_server_that_hangs_up_gets_a_pause() {
    let s = Server::new();
    let (c, root) = mount(&s);
    s.lock().hangup = true;
    s.drop_connections();
    let before = c.stats.connects.load(Ordering::Relaxed);
    let t = Instant::now();
    std::thread::scope(|x| {
        let h = x.spawn(|| c.getattr(&ROOT, &root));
        std::thread::sleep(Duration::from_millis(2500));
        let n = c.stats.connects.load(Ordering::Relaxed) - before;
        assert!((1..=3).contains(&n), "{n} connections");
        s.lock().hangup = false;
        assert!(h.join().unwrap().is_ok());
    });
    assert!(t.elapsed() < Duration::from_secs(10));
    let t = Instant::now();
    for _ in 0..5 { s.drop_connections(); c.getattr(&ROOT, &root).unwrap(); }
    assert!(t.elapsed() < Duration::from_millis(900), "{:?}", t.elapsed());
    c.stop();
}

/// After `finish_within` a request ends, also on a hard mount; one that is answered goes on.
#[test]
fn the_end_of_a_mount_has_a_limit() {
    let s = Server::new();
    let (c, root) = mount(&s);
    c.finish_within(500_000_000, 60_000_000_000);
    c.getattr(&ROOT, &root).unwrap();
    s.lock().refuse = true;
    s.drop_connections();
    let t = Instant::now();
    assert_eq!(c.getattr(&ROOT, &root).err(), Some(Error::Os(110)));
    assert_eq!(c.getattr(&ROOT, &root).err(), Some(Error::Os(110)));
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    s.lock().refuse = false;
    let (c, root) = mount(&s);
    c.finish_within(60_000_000_000, 0);
    assert_eq!(c.getattr(&ROOT, &root).err(), Some(Error::Os(110)));
}

/// The state thread sees a WRITE or a truncate through whose caller was killed or gave up. A newer change of the file waits until
/// that is done, or the old one would undo it.
#[test]
fn an_abandoned_change_comes_before_a_newer_one() {
    let s = Server::new();
    let ino = s.put(ROOT_INO, b"f", ft::REG, 0o644, b"");
    let (c, root) = mount(&s);
    let o = c.open_name(&ROOT, &root, b"f", 3).unwrap().open;
    let size = |n| SetAttrs { size: Some(n), ..SetAttrs::default() };
    let left = |op, f: &dyn Fn() -> Option<Error>| {
        let n = s.count(op);
        // The server never sees it before it is sent again.
        s.fault(op, Fault::DropBefore);
        set_killed(true);
        assert_eq!(f(), Some(Error::Os(4)));
        set_killed(false);
        n + 1
    };
    let n = left(op::WRITE, &|| c.write_stable(&o, &[(0, b"old old")]).err());
    c.write_stable(&o, &[(0, b"new")]).unwrap();
    until("both written", || s.count(op::WRITE) > n);
    assert_eq!(s.stable(ino), b"new old");

    let n = left(op::WRITE, &|| c.write_stable(&o, &[(0, b"old old")]).err());
    c.setattr(&ROOT, &o.fh, Some(&o), &size(2)).unwrap();
    until("the write is done", || s.count(op::WRITE) >= n);
    assert_eq!(s.stable(ino), b"ol");

    let n = left(op::SETATTR, &|| c.setattr(&ROOT, &o.fh, Some(&o), &size(0)).err());
    c.write_stable(&o, &[(0, b"newer")]).unwrap();
    until("the truncate is done", || s.count(op::SETATTR) >= n);
    assert_eq!(s.stable(ino), b"newer");
    c.stop();

    // A soft mount gives up by itself.
    let (c, root) = mount_cfg(&s, Config { owner: b"test-2".to_vec(), soft: Some(1), timeo_ns: 200_000_000, ..cfg() });
    let o = c.open_name(&ROOT, &root, b"f", 3).unwrap().open;
    let n = s.count(op::WRITE);
    s.lock().refuse = true;
    s.drop_connections();
    assert_eq!(c.write_stable(&o, &[(0, b"older")]).err(), Some(Error::Os(110)));
    // (The newer one waits for the older one no longer than for an answer of its own.)
    assert_eq!(c.write_stable(&o, &[(0, b"other")]).err(), Some(Error::Os(110)));
    s.lock().refuse = false;
    let t = Instant::now();
    while c.write_stable(&o, &[(0, b"NEWER")]).is_err() { assert!(t.elapsed() < Duration::from_secs(20)); }
    until("both written", || s.count(op::WRITE) >= n + 2);
    assert_eq!(s.stable(ino), b"NEWER");
    c.stop();
}

#[test]
fn soft_mounts_give_up() {
    let s = Server::new();
    let (c, root) = mount_cfg(&s, Config { soft: Some(1), timeo_ns: 100_000_000, ..cfg() });
    s.lock().refuse = true;
    s.drop_connections();
    assert_eq!(c.getattr(&ROOT, &root).err(), Some(Error::Os(110)));
    s.lock().refuse = false;
    until("back again", || c.getattr(&ROOT, &root).is_ok());
    c.stop();
    s.lock().refuse = true;
    assert!(Client::start(s.env(), cfg()).is_err());
}

#[test]
fn one_slot_is_enough() {
    let s = Server::new();
    s.lock().slots = 1;
    let (c, root) = mount(&s);
    let t: Vec<_> = (0..8).map(|i| { let c = c.clone(); std::thread::spawn(move || for k in 0..20 { c.create(&ROOT, &root, format!("{i}-{k}").as_bytes(), Kind::Dir, &SetAttrs::mode(0o755)).unwrap(); }) }).collect();
    for t in t { t.join().unwrap(); }
    s.restart();
    assert!(c.getattr(&ROOT, &root).is_ok());
    assert_eq!(s.count(op::CREATE), 160);
    c.stop();
}

#[test]
fn many_tasks_and_a_bad_network() {
    let s = Server::new();
    s.lock().short_io = Some(1000);
    let (c, root) = mount(&s);
    let t: Vec<_> = (0..12).map(|i| { let c = c.clone(); std::thread::spawn(move || {
        for k in 0..15u8 {
            let n = format!("f{i}-{k}");
            let o = c.open_create(&ROOT, &root, n.as_bytes(), 3, &SetAttrs::mode(0o644)).unwrap();
            let data = vec![k + 1; 3000 + i * 100];
            c.write_stable(&o.open, &[(0, &data)]).unwrap();
            let (mut b, mut at) = (vec![0; data.len()], 0);
            while at < b.len() { at += c.read(&o.open, at as u64, &mut b[at..]).unwrap().0; }
            assert_eq!(b, data);
            c.close(&o.open);
        }
    }) }).collect();
    for _ in 0..25 { std::thread::sleep(Duration::from_millis(8)); s.drop_connections(); }
    for t in t { t.join().unwrap(); }
    assert_eq!(s.lock().files.len(), 181);
    until("all closed", || s.live_opens() == 0);
    c.stop();
}

#[test]
fn version_4_2_operations() {
    let s = Server::new();
    let mut data = vec![1u8; 16384];
    data[4096..12288].fill(0);
    s.put(ROOT_INO, b"a", ft::REG, 0o644, &data);
    let (c, root) = mount(&s);
    let a = c.open_name(&ROOT, &root, b"a", 3).unwrap().open;
    let b = c.open_create(&ROOT, &root, b"b", 3, &SetAttrs::mode(0o644)).unwrap().open;
    assert_eq!((c.seek(&a, 0, true).unwrap(), c.seek(&a, 5000, false).unwrap(), c.seek(&a, 12288, true).unwrap()), (Some(4096), Some(12288), Some(16384)));
    assert_eq!(c.seek(&a, 99999, false).err(), Some(Error::Nfs(st::NXIO)));
    assert_eq!(c.copy(&a, 0, &b, 0, 5000).unwrap(), 5000);
    c.clone_range(&a, 8192, &b, 8192, 8192).unwrap();
    c.allocate(&b, 0, 20000, false).unwrap();
    c.allocate(&b, 0, 4096, true).unwrap();
    let f = s.stable(s.find(ROOT_INO, b"b").unwrap());
    assert_eq!((f.len(), f[0], f[12288], f[16384]), (20000, 0, 1, 0));
    c.setxattr(&ROOT, &a.fh, b"k", b"v", 1).unwrap();
    c.setxattr(&ROOT, &a.fh, b"l", b"", 0).unwrap();
    assert_eq!(c.setxattr(&ROOT, &a.fh, b"k", b"w", 1).err().map(|e| e.errno()), Some(17));
    assert_eq!(c.getxattr(&ROOT, &a.fh, b"k").unwrap(), b"v");
    assert_eq!(c.listxattr(&ROOT, &a.fh, b"user.").unwrap(), b"user.k\0user.l\0");
    c.removexattr(&ROOT, &a.fh, b"k").unwrap();
    assert_eq!(c.getxattr(&ROOT, &a.fh, b"k").err().map(|e| e.errno()), Some(61));
    c.stop();
}

/// Damaged replies end in an error or a repeated request, never in a panic, a hang or memory sized by the server.
#[test]
fn damaged_replies() {
    let s = Server::new();
    let ino = s.put(ROOT_INO, b"f", ft::REG, 0o644, &[5; 300]);
    s.put(ROOT_INO, b"l", ft::LNK, 0o777, b"target");
    let (c, root) = mount_cfg(&s, Config { soft: Some(2), timeo_ns: 40_000_000, ..cfg() });
    let l = c.lookup(&ROOT, &root, b"l").unwrap().fh;
    let mut x = 12345u64;
    for i in 0..400usize {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let f = if i % 4 == 0 { Fault::Cut((x >> 33) as usize % 200) } else { Fault::Flip((x >> 33) as usize) };
        let mut b = [0; 300];
        match i % 5 {
            0 => { s.fault(op::LOOKUP, f); let _ = c.lookup(&ROOT, &root, b"f"); }
            1 => { s.fault(op::READDIR, f); let _ = c.readdir(&ROOT, &root, 0, [0; 8], 4096, &mut |_| true); }
            2 => { s.fault(op::READLINK, f); let _ = c.readlink(&ROOT, &l); }
            3 => { s.fault(op::OPEN, f); if let Ok(o) = c.open_name(&ROOT, &root, b"f", 1) { let _ = c.read(&o.open, 0, &mut b); c.close(&o.open); } }
            _ => { s.fault(op::GETATTR, f); let _ = c.getattr(&ROOT, &root); }
        }
        s.lock().faults.clear();
    }
    until("works again", || c.lookup(&ROOT, &root, b"f").is_ok());
    assert_eq!(s.stable(ino).len(), 300);
    c.stop();
}

// ---- locks ----

use nfs4::lockmap::{Cover, EXCLUSIVE, SHARED};
use nfs4::{Locks, Open};
const END: u64 = u64::MAX;
fn none() -> Cover { Cover::default() }
fn cover(l: &[(u64, u64, bool)]) -> Cover { Cover::new(l).unwrap() }
fn locked_file(s: &Arc<Server>) -> (Arc<Client>, u64, Arc<Open>, Arc<Locks>) {
    let ino = s.put(ROOT_INO, b"db", ft::REG, 0o644, b"0123456789");
    let (c, root) = mount(s);
    let o = c.open_name(&ROOT, &root, b"db", 3).unwrap().open;
    let l = c.new_locks(&o.fh).unwrap();
    (c, ino, o, l)
}

#[test]
fn locks_reach_the_server() {
    let s = Server::new();
    let (c, ino, o, l) = locked_file(&s);
    assert_eq!(c.lock(&l, &o, 0, 100, SHARED, &none()), Ok(true));
    let first = cover(&[(0, 100, false)]);
    // Held already: no request.
    assert_eq!(c.lock(&l, &o, 10, 20, SHARED, &first), Ok(false));
    assert_eq!(c.lock(&l, &o, 50, END, EXCLUSIVE, &first), Ok(true));
    assert_eq!(s.locked(ino), [(0, 50, false), (50, END, true)]);
    // The second one is unlocked, the first still counts.
    c.settle_locks(&l, &first).unwrap();
    assert_eq!(s.locked(ino).iter().map(|l| (l.0, l.1)).fold(0, |at, r| { assert_eq!(r.0, at); r.1 }), 100);
    assert!(s.locked(ino).iter().all(|l| !l.2));
    s.foreign_lock(ino, 200, 300, false);
    assert_eq!(c.lock(&l, &o, 250, 260, SHARED, &first), Ok(true));
    assert_eq!(c.lock(&l, &o, 250, 260, EXCLUSIVE, &first), Err(Error::Nfs(st::DENIED)));
    assert_eq!(c.lock_test(&ROOT, &o.fh, 0, END, EXCLUSIVE), Ok(Some((200, 300, false))));
    assert_eq!(c.lock_test(&ROOT, &o.fh, 0, END, SHARED), Ok(None));
    assert!(c.locks_done(&l).is_none());
    c.settle_locks(&l, &none()).unwrap();
    assert_eq!(s.locked(ino), []);
    assert_eq!(c.locks_done(&l).unwrap().len(), 1);
    c.close(&o);
    c.stop();
    assert_eq!((s.live_opens(), s.live_clients()), (0, 0));
}

#[test]
fn a_reading_open_gets_help_for_an_exclusive_lock() {
    let s = Server::new();
    let (c, ino, rw, l) = locked_file(&s);
    let ro = c.open_fh(&ROOT, &rw.fh, 1).unwrap().open;
    c.lock(&l, &ro, 0, 10, SHARED, &none()).unwrap();
    c.lock(&l, &rw, 0, 10, EXCLUSIVE, &none()).unwrap();
    assert_eq!(s.locked(ino), [(0, 10, true)]);
    assert!(l.carries(&ro) && l.carries(&rw));
    c.settle_locks(&l, &none()).unwrap();
    assert_eq!(s.locked(ino), []);
    c.stop();
}

#[test]
fn locks_survive_a_server_restart() {
    let s = Server::new();
    let (c, ino, o, l) = locked_file(&s);
    c.lock(&l, &o, 0, 10, EXCLUSIVE, &none()).unwrap();
    c.lock(&l, &o, 20, 30, SHARED, &cover(&[(0, 10, true)])).unwrap();
    s.restart();
    c.getattr(&ROOT, &o.fh).unwrap();
    until("the locks are claimed", || s.locked(ino) == [(0, 10, true), (20, 30, false)]);
    assert!(!l.lost());
    // The new state works.
    c.settle_locks(&l, &cover(&[(20, 30, false)])).unwrap();
    assert_eq!(s.locked(ino), [(20, 30, false)]);
    // A server without a grace period gives nothing back.
    s.lock().no_grace = true;
    s.restart();
    c.getattr(&ROOT, &o.fh).unwrap();
    until("the locks are lost", || l.lost());
    assert_eq!(c.lock(&l, &o, 40, 50, SHARED, &none()), Err(Error::IO));
    c.settle_locks(&l, &none()).unwrap();
    assert!(c.locks_done(&l).is_some());
    c.stop();
}

#[test]
fn a_lost_lease_loses_the_locks() {
    for only_locks in [false, true] {
        let s = Server::new();
        let (c, ino, o, l) = locked_file(&s);
        c.lock(&l, &o, 0, 10, EXCLUSIVE, &none()).unwrap();
        if only_locks { s.revoke_locks(); } else { s.revoke_opens(); }
        // An unlock through state that is gone is no error; a new lock finds out.
        let r = c.lock(&l, &o, 20, 30, EXCLUSIVE, &cover(&[(0, 10, true)]));
        assert_eq!((r, l.lost()), (Err(Error::IO), true), "only_locks {only_locks}");
        c.settle_locks(&l, &none()).unwrap();
        c.locks_done(&l).unwrap();
        let l = c.new_locks(&o.fh).unwrap();
        c.lock(&l, &o, 0, 5, SHARED, &none()).unwrap();
        assert_eq!(s.locked(ino).iter().map(|l| l.1 - l.0).sum::<u64>(), 5);
        c.stop();
    }
}

#[test]
fn a_killed_caller_leaves_no_lock() {
    for fault in [Fault::Silent, Fault::DropAfter, Fault::DropBefore] {
        let s = Server::new();
        let (c, ino, o, l) = locked_file(&s);
        s.fault(op::LOCK, fault);
        let (c2, o2, l2) = (c.clone(), o.clone(), l.clone());
        std::thread::spawn(move || {
            // Killed while it waits: `killed` is per thread, so the wait ends at the next look.
            set_killed(true);
            assert!(c2.lock(&l2, &o2, 0, 10, EXCLUSIVE, &none()).is_err());
        }).join().unwrap();
        c.settle_locks(&l, &none()).unwrap();
        assert_eq!(s.locked(ino), [], "{fault:?}");
        assert!(c.locks_done(&l).is_some());
        c.lock(&c.new_locks(&o.fh).unwrap(), &o, 0, 10, EXCLUSIVE, &none()).unwrap();
        c.stop();
    }
}
