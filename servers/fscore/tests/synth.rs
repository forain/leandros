//! Host tests of `fscore::synth`.
use fscore::synth::*;
use fscore::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

struct Collect { v: Vec<(Vec<u8>, u64, DirKind, u64)> }
impl DirSink for Collect {
    fn push(&mut self, name: &[u8], ino: Ino, k: DirKind, next: u64, _e: Option<Entry>) -> bool { self.v.push((name.to_vec(), ino.0, k, next)); true }
}
fn list(fs: &Synth, d: u64) -> Vec<(Vec<u8>, u64, DirKind, u64)> {
    let mut c = Collect { v: vec![] };
    fs.readdir(Ino(d), 0, false, &mut c).unwrap();
    c.v
}
fn read_all(fs: &Synth, ino: u64) -> Vec<u8> {
    let (fh, _) = fs.open(Ino(ino), 0, &Cx::root()).unwrap();
    let mut out = vec![];
    let mut off = 0u64;
    loop {
        let mut b = [0u8; 7];
        let n = fs.read_file(Ino(ino), fh, off, b.as_mut_ptr(), b.len(), &Cx::root()).unwrap();
        if n == 0 { break; }
        out.extend_from_slice(&b[..n]);
        off += n as u64;
    }
    fs.release(Ino(ino), fh);
    out
}

struct Devs(Mutex<Vec<&'static str>>);
impl DirProvider for Devs {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        let v = self.0.lock().unwrap();
        v.iter().find(|n| n.as_bytes() == name).map(|n| Spec::text(&format!("{n}\n")))
    }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        let v = self.0.lock().unwrap();
        v.get(idx).map(|n| (n.as_bytes().to_vec(), Spec::text(&format!("{n}\n"))))
    }
}

#[test]
fn static_tree_links_and_inodes() {
    let s = Synth::new("sysfs");
    let dev = s.add_path("devices/pci0000:00/0000:00:04.0/drm/card0", Spec::dir(0o755)).unwrap();
    s.add(dev, b"dev", Spec::text("226:0\n")).unwrap();
    s.add_path("class/drm/card0", Spec::link(b"../../devices/pci0000:00/0000:00:04.0/drm/card0")).unwrap();
    let cx = Cx::root();
    let cls = s.resolve("class/drm").unwrap();
    let e = s.lookup(Ino(cls), b"card0", &cx).unwrap();
    assert_eq!(e.attr.kind(), S_IFLNK);
    let mut t = vec![];
    s.readlink(e.ino, &mut t).unwrap();
    assert_eq!(t, b"../../devices/pci0000:00/0000:00:04.0/drm/card0");
    assert_eq!(e.attr.size, t.len() as u64);
    // stable inode numbers
    assert_eq!(s.lookup(Ino(cls), b"card0", &cx).unwrap().ino, e.ino);
    assert_eq!(read_all(&s, s.child(dev, b"dev").unwrap()), b"226:0\n");
    assert!(matches!(s.lookup(Ino(cls), b"nope", &cx), Err(e) if e == ENOENT));
    // nlink = 2 + subdirs
    assert_eq!(s.getattr(Ino(ROOT)).unwrap().nlink, 2 + 2);
    assert_eq!(s.create(Ino(ROOT), b"x", NewNode::Reg, 0o644, &cx).err(), Some(EPERM));
}

#[test]
fn attr_show_store_and_offsets() {
    let s = Synth::new("sysfs");
    let val = Arc::new(AtomicU64::new(7));
    let (v1, v2) = (val.clone(), val.clone());
    let ino = s.add_path("a/b", Spec::attr_rw(
        Arc::new(move |o| o.extend_from_slice(format!("{}\n", v1.load(Ordering::SeqCst)).as_bytes())),
        Arc::new(move |d, _| { v2.store(std::str::from_utf8(d).unwrap().trim().parse().unwrap(), Ordering::SeqCst); Ok(d.len()) }))).unwrap();
    assert_eq!(read_all(&s, ino), b"7\n");
    let (fh, _) = s.open(Ino(ino), 1, &Cx::root()).unwrap();
    assert_eq!(s.write_file(Ino(ino), fh, 0, b"4200\n".as_ptr(), 5, &Cx::root()), Ok(5));
    assert_eq!(read_all(&s, ino), b"4200\n");
    // read-only attribute refuses write opens
    let ro = s.add_path("a/ro", Spec::text("x\n")).unwrap();
    assert_eq!(s.open(Ino(ro), 1, &Cx::root()).err(), Some(EACCES));
    // one snapshot per read window: changing the value mid-read does not tear it
    let (fh, _) = s.open(Ino(ino), 0, &Cx::root()).unwrap();
    let mut b = [0u8; 2];
    s.read_file(Ino(ino), fh, 0, b.as_mut_ptr(), 2, &Cx::root()).unwrap();
    val.store(99999, Ordering::SeqCst);
    let mut c = [0u8; 8];
    let n = s.read_file(Ino(ino), fh, 2, c.as_mut_ptr(), 8, &Cx::root()).unwrap();
    assert_eq!(&b, b"42"); assert_eq!(&c[..n], b"00\n");
}

#[test]
fn poll_notify() {
    let s = Synth::new("sysfs");
    let ino = s.add_path("x", Spec::text("1\n")).unwrap();
    let (fh, _) = s.open(Ino(ino), 0, &Cx::root()).unwrap();
    let mut b = [0u8; 8];
    s.read_file(Ino(ino), fh, 0, b.as_mut_ptr(), 8, &Cx::root()).unwrap();
    assert_eq!(s.poll(Ino(ino), fh, POLLIN).unwrap() & (POLLPRI | POLLERR), 0);
    s.notify(ino);
    assert_eq!(s.poll(Ino(ino), fh, POLLIN).unwrap() & (POLLPRI | POLLERR), POLLPRI | POLLERR);
    s.read_file(Ino(ino), fh, 0, b.as_mut_ptr(), 8, &Cx::root()).unwrap();
    assert_eq!(s.poll(Ino(ino), fh, POLLIN).unwrap() & (POLLPRI | POLLERR), 0);
}

#[test]
fn provider_hotplug_and_cookies() {
    let s = Synth::new("sysfs");
    let devs = Arc::new(Devs(Mutex::new(vec!["event0", "event1"])));
    let d = s.add_path("class/input", Spec::dir_with(devs.clone())).unwrap();
    s.add(d, b"static", Spec::text("s\n")).unwrap();
    let names: Vec<_> = list(&s, d).into_iter().map(|e| e.0).collect();
    assert_eq!(names, vec![b"static".to_vec(), b"event0".to_vec(), b"event1".to_vec()]);
    let cx = Cx::root();
    let e1 = s.lookup(Ino(d), b"event1", &cx).unwrap().ino.0;
    // resuming from a cookie
    let all = list(&s, d);
    let mut c = Collect { v: vec![] };
    s.readdir(Ino(d), all[1].3, false, &mut c).unwrap();
    assert_eq!(c.v.len(), 1);
    assert_eq!(c.v[0].0, b"event1");
    // hotplug: add + remove are visible at once, inode numbers stay stable
    devs.0.lock().unwrap().push("event2");
    assert!(s.lookup(Ino(d), b"event2", &cx).is_ok());
    assert_eq!(s.lookup(Ino(d), b"event1", &cx).unwrap().ino, Ino(e1));
    devs.0.lock().unwrap().retain(|n| *n != "event1");
    assert!(matches!(s.lookup(Ino(d), b"event1", &cx), Err(e) if e == ENOENT));
    assert!(matches!(s.getattr(Ino(e1)), Err(e) if e == ESTALE));
}

#[test]
fn remove_static_and_chmod() {
    let s = Synth::new("sysfs");
    let f = s.add_path("d/f", Spec::text("z")).unwrap();
    let cx = Cx::root();
    let sa = SetAttr { mask: sa::MODE | sa::UID, mode: 0o640, uid: 5, ..Default::default() };
    let a = s.setattr(Ino(f), &sa, &cx).unwrap();
    assert_eq!((a.mode & 0o7777, a.uid), (0o640, 5));
    s.remove_path("d").unwrap();
    assert!(matches!(s.getattr(Ino(f)), Err(e) if e == ESTALE));
}

#[test]
fn gate_runs_once_per_open_and_token_reaches_reads() {
    let s = Synth::new("proc");
    let calls = Arc::new(AtomicU64::new(0));
    let c2 = calls.clone();
    // Allowed only for pid 7; the token names the opener.
    let g: Gate = Arc::new(move |a, cx| { c2.fetch_add(1, Ordering::SeqCst); if cx.pid == 7 { let _ = a; Ok(1000 + cx.pid as u64) } else { Err(EACCES) } });
    let show: ShowTok = Arc::new(|o, _cx, tok| { o.extend_from_slice(format!("tok={tok}\n").as_bytes()); Ok(()) });
    let ino = s.add(ROOT, b"environ", Spec::attr_tok(show).gated(g)).unwrap();
    let mut cx = Cx::root(); cx.pid = 7;
    let (fh, _) = s.open(Ino(ino), 0, &cx).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // The reader is another process (an fd passed over a socket): the open-time decision still holds.
    let mut other = Cx::root(); other.pid = 9;
    for off in [0u64, 3, 0, 5] {
        let mut b = [0u8; 4];
        let n = s.read_file(Ino(ino), fh, off, b.as_mut_ptr(), 4, &other).unwrap();
        assert!(n > 0);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1, "reads never re-run the gate");
    let mut b = [0u8; 16];
    let n = s.read_file(Ino(ino), fh, 0, b.as_mut_ptr(), 16, &other).unwrap();
    assert_eq!(&b[..n], b"tok=1007\n");
    assert!(matches!(s.open(Ino(ino), 0, &other), Err(e) if e == EACCES));
    // A read without a handle (page fault, exec) is refused on a gated node.
    assert!(matches!(s.read_user(Ino(ino), 0, b.as_mut_ptr(), 16), Err(e) if e == EACCES));
    assert_eq!(s.getattr(Ino(ino)).unwrap().attributes & ATTR_GATED, ATTR_GATED);
}
