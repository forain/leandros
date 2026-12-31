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

/// `disk0` with a file in it; the disk is pulled while its folder is asked for the file.
struct Disks { there: AtomicU64, pull: Arc<dyn Fn() + Send + Sync> }
struct DiskDir(Arc<dyn Fn() + Send + Sync>);
impl DirProvider for Disks {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        (name == b"disk0" && self.there.load(Ordering::Relaxed) == 1).then(|| Spec::dir_with(Arc::new(DiskDir(self.pull.clone()))))
    }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> { if idx == 0 { self.lookup(b"disk0").map(|s| (b"disk0".to_vec(), s)) } else { None } }
}
impl DirProvider for DiskDir {
    fn lookup(&self, name: &[u8]) -> Option<Spec> { (name == b"size").then(|| { (self.0)(); Spec::text("1\n") }) }
    fn entry(&self, _idx: usize) -> Option<(Vec<u8>, Spec)> { None }
}

#[test]
fn a_folder_that_goes_away_during_a_lookup_in_it() {
    let s = Synth::new("sysfs");
    type Hook = Box<dyn Fn() + Send + Sync>;
    let hook: Arc<Mutex<Option<Hook>>> = Arc::new(Mutex::new(None));
    let h = hook.clone();
    let disks = Arc::new(Disks { there: AtomicU64::new(1), pull: Arc::new(move || { if let Some(f) = h.lock().unwrap().take() { f() } }) });
    let d = s.add_path("block", Spec::dir_with(disks.clone())).unwrap();
    let cx = Cx::root();
    let disk = s.lookup(Ino(d), b"disk0", &cx).unwrap().ino;
    assert!(s.lookup(disk, b"size", &cx).is_ok());
    let (s2, disks2) = (s.clone(), disks.clone());
    *hook.lock().unwrap() = Some(Box::new(move || {
        disks2.there.store(0, Ordering::Relaxed);
        assert!(matches!(s2.getattr(disk), Err(e) if e == ESTALE)); // notices that the disk is gone and drops its folder
    }));
    assert!(matches!(s.lookup(disk, b"size", &cx), Err(e) if e == ENOENT));
    assert!(hook.lock().unwrap().is_none());
    disks.there.store(1, Ordering::Relaxed);
    let again = s.lookup(Ino(d), b"disk0", &cx).unwrap().ino;
    assert!(s.lookup(again, b"size", &cx).is_ok());
}

/// A name that only some callers see is remembered for nobody, found or not; an ordinary provider's names may be.
struct Mine(AtomicU64);
impl DirProvider for Mine {
    fn lookup(&self, name: &[u8]) -> Option<Spec> { (name == b"eth0" && self.0.load(Ordering::Relaxed) == 1).then(|| Spec::text("x").per_caller()) }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> { if idx == 0 { self.lookup(b"eth0").map(|s| (b"eth0".to_vec(), s)) } else { None } }
    fn per_caller(&self) -> bool { true }
}
#[test]
fn per_caller_names_are_not_cached() {
    let s = Synth::new("proc");
    let who = Arc::new(Mine(AtomicU64::new(1)));
    let d = s.add_path("conf", Spec::dir_with(who.clone())).unwrap();
    s.add(d, b"lo", Spec::text("l")).unwrap();
    let e = s.add_path("devs", Spec::dir_with(Arc::new(Devs(Mutex::new(vec!["a"]))))).unwrap();
    let cx = Cx::root();
    let ttl = |dir: u64, n: &[u8]| match s.lookup2(Ino(dir), n, &cx).unwrap() { Lookup::Pos(e) => (true, Some(e.entry_ttl_ns.max(e.attr_ttl_ns))), Lookup::Neg(t) => (false, t) };
    assert_eq!(ttl(d, b"eth0"), (true, Some(0)));
    assert_eq!(list(&s, d).len(), 2);
    who.0.store(2, Ordering::Relaxed);
    assert_eq!(ttl(d, b"eth0"), (false, Some(0)));
    assert_eq!(list(&s, d).len(), 1);
    assert!(ttl(d, b"lo").0);
    who.0.store(1, Ordering::Relaxed);
    assert_eq!(ttl(d, b"eth0"), (true, Some(0)));
    assert!(ttl(e, b"a").1.unwrap() > 0 && ttl(e, b"b").1.unwrap() > 0);
}

/// Two callers see different objects under one name: each has its node, and an open one stays what it is whoever uses it.
struct Links { caller: AtomicU64, up: [AtomicU64; 3] }
impl DirProvider for Links {
    fn lookup(&self, name: &[u8]) -> Option<Spec> { self.lookup_key(&self.key(name)?) }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> { if idx == 0 { self.lookup(b"eth0").map(|s| (b"eth0".to_vec(), s)) } else { None } }
    fn per_caller(&self) -> bool { true }
    fn key(&self, name: &[u8]) -> Option<Vec<u8>> { let mut k = vec![self.caller.load(Ordering::Relaxed) as u8]; k.extend_from_slice(name); Some(k) }
    fn lookup_key(&self, key: &[u8]) -> Option<Spec> {
        let ns = key[0];
        if &key[1..] != b"eth0" || self.up[ns as usize].load(Ordering::Relaxed) == 0 { return None; }
        Some(Spec::dir_with(Arc::new(Link(ns))).per_caller())
    }
}
struct Link(u8);
impl DirProvider for Link {
    fn lookup(&self, name: &[u8]) -> Option<Spec> { (name == b"mtu").then(|| Spec::text(&format!("{}\n", self.0)).per_caller()) }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> { if idx == 0 { Some((b"mtu".to_vec(), self.lookup(b"mtu")?)) } else { None } }
}
#[test]
fn one_name_two_callers_two_nodes() {
    let s = Synth::new("proc");
    let l = Arc::new(Links { caller: AtomicU64::new(1), up: [AtomicU64::new(0), AtomicU64::new(1), AtomicU64::new(1)] });
    let d = s.add_path("conf", Spec::dir_with(l.clone())).unwrap();
    // Something that makes many short-lived names, so that the sweep runs.
    let devs = Arc::new(Devs(Mutex::new(vec![])));
    let e = s.add_path("devs", Spec::dir_with(devs.clone())).unwrap();
    let cx = Cx::root();
    let sweep = |s: &Synth| for round in 0..20 {
        for i in 0..32 { let n: &'static str = format!("d{round}_{i}").leak(); *devs.0.lock().unwrap() = vec![n]; let f = s.lookup(Ino(e), n.as_bytes(), &cx).unwrap().ino; let (h, _) = s.open(f, 0, &cx).unwrap(); s.release(f, h); }
    };
    let read = |ino: Ino, fh: Fh| { let mut b = [0u8; 8]; s.read_file(ino, fh, 0, b.as_mut_ptr(), 8, &cx).map(|n| b[..n].to_vec()) };
    let d1 = s.lookup(Ino(d), b"eth0", &cx).unwrap().ino;
    let f1 = s.lookup(d1, b"mtu", &cx).unwrap().ino;
    let (h1, _) = s.open(f1, 0, &cx).unwrap();
    l.caller.store(2, Ordering::Relaxed);
    let d2 = s.lookup(Ino(d), b"eth0", &cx).unwrap().ino;
    assert_ne!(d1, d2);
    assert_eq!(list(&s, d).iter().map(|x| (x.0.clone(), x.1)).collect::<Vec<_>>(), vec![(b"eth0".to_vec(), d2.0)]);
    assert_eq!(read(f1, h1).unwrap(), b"1\n");
    // A caller without any link: neither its lookup nor the sweep it does ends the open file of the first one.
    l.caller.store(0, Ordering::Relaxed);
    assert_eq!(s.lookup(Ino(d), b"eth0", &cx).err(), Some(ENOENT));
    sweep(&s);
    assert_eq!(read(f1, h1).unwrap(), b"1\n");
    assert!(s.getattr(f1).is_ok() && s.getattr(d1).is_ok());
    // Gone for everybody: the open file ends, and its node goes with the last handle.
    l.up[1].store(0, Ordering::Relaxed);
    assert!(read(f1, h1).is_err());
    s.release(f1, h1);
    assert!(s.getattr(d1).is_err());
    assert!(s.getattr(d2).is_ok());
}

/// A directory whose open files go on without it.
struct Kept(Arc<AtomicU64>, bool);
impl DirProvider for Kept {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        if self.1 {
            let show: ShowTok = Arc::new(|o, _cx, tok| { o.extend_from_slice(format!("{tok}").as_bytes()); Ok(()) });
            let gate: Gate = Arc::new(|_a, _cx| Ok(7));
            return (name == b"f").then(|| Spec::attr_tok(show).gated(gate));
        }
        (name == b"d" && self.0.load(Ordering::Relaxed) == 1).then(|| Spec::dir_with(Arc::new(Kept(self.0.clone(), true))))
    }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> { let n: &[u8] = if self.1 { b"f" } else { b"d" }; if idx == 0 { Some((n.to_vec(), self.lookup(n)?)) } else { None } }
    fn outlived(&self) -> bool { self.1 }
}
#[test]
fn an_open_file_outlives_its_directory() {
    let s = Synth::new("proc");
    let up = Arc::new(AtomicU64::new(1));
    let top = s.add_path("top", Spec::dir_with(Arc::new(Kept(up.clone(), false)))).unwrap();
    let cx = Cx::root();
    let d = s.lookup(Ino(top), b"d", &cx).unwrap().ino;
    let f = s.lookup(d, b"f", &cx).unwrap().ino;
    let (h, _) = s.open(f, 0, &cx).unwrap();
    up.store(0, Ordering::Relaxed);
    let mut b = [0u8; 8];
    for _ in 0..2 { assert_eq!(s.read_file(f, h, 0, b.as_mut_ptr(), 8, &cx).unwrap(), 1); assert_eq!(b[0], b'7'); }
    assert!(s.lookup(d, b"f", &cx).is_err());
    s.release(f, h);
    assert!(s.getattr(f).is_err() && s.getattr(d).is_err());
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

/// Records "<i>:xxxx\n" of different lengths; one page of them per call, whole records only.
fn records(n: u64) -> (SeqNext, Vec<u8>, Arc<AtomicU64>) {
    let rec = |i: u64| format!("{i}:{}\n", "x".repeat((i * 37 % 211) as usize)).into_bytes();
    let all: Vec<u8> = (0..n).flat_map(rec).collect();
    let calls = Arc::new(AtomicU64::new(0));
    let c = calls.clone();
    let next: SeqNext = Arc::new(move |cur, out, _cx, _tok| {
        c.fetch_add(1, Ordering::SeqCst);
        while cur.pos < n {
            let r = rec(cur.pos);
            if !out.is_empty() && out.len() + r.len() > 4096 { return Ok(true); }
            out.extend_from_slice(&r);
            cur.pos += 1;
        }
        Ok(false)
    });
    (next, all, calls)
}

/// A file of [`Kind::Live`]: who may open it is decided once, for reading too; every read and write goes to the place it names.
#[test]
fn a_live_file_is_read_and_written_in_place() {
    // Pages 1 and 2 are there, page 3 fails, everything after is the end.
    type Mem = Mutex<Vec<u8>>;
    let s = Synth::new("proc");
    let opens = Arc::new(AtomicU64::new(0));
    let o2 = opens.clone();
    let mem: Arc<Mem> = Arc::new(Mutex::new((0..8192u32).map(|i| (i / 7) as u8).collect()));
    let m2 = mem.clone();
    let open: OpenBy = Arc::new(move |_f, cx: &Cx| { o2.fetch_add(1, Ordering::SeqCst); if cx.pid == 7 { Ok(m2.clone() as Arc<dyn std::any::Any + Send + Sync>) } else { Err(EACCES) } });
    fn at(off: u64, n: usize) -> R<Option<std::ops::Range<usize>>> {
        assert!(off / 4096 == (off + (n as u64 - 1)) / 4096, "a piece stays within a page");
        match off / 4096 { 1 | 2 => Ok(Some(off as usize - 4096..off as usize - 4096 + n)), 0 | 3 => Err(EIO), _ => Ok(None) }
    }
    let read: LiveRead = Arc::new(|by, off, b| { let m = by.downcast_ref::<Mem>().unwrap().lock().unwrap(); Ok(match at(off, b.len())? { Some(r) => { b.copy_from_slice(&m[r]); b.len() } None => 0 }) });
    let write: LiveWrite = Arc::new(|by, off, b| { let mut m = by.downcast_ref::<Mem>().unwrap().lock().unwrap(); Ok(match at(off, b.len())? { Some(r) => { m[r].copy_from_slice(b); b.len() } None => 0 }) });
    let ino = s.add(ROOT, b"mem", Spec::live(open, read, write)).unwrap();
    assert_eq!(s.getattr(Ino(ino)).unwrap().mode & 0o7777, 0o600);
    let mut cx = Cx::root(); cx.pid = 9;
    assert!(matches!(s.open(Ino(ino), 0, &cx), Err(e) if e == EACCES), "reading is asked too");
    cx.pid = 7;
    let (ro, _) = s.open(Ino(ino), 0, &cx).unwrap();
    let (rw, _) = s.open(Ino(ino), 2, &cx).unwrap();
    assert_eq!(opens.load(Ordering::SeqCst), 3);
    let whole = mem.lock().unwrap().clone();
    assert_eq!(rd(&s, ino, ro, 4096, 8192).unwrap(), whole);
    assert_eq!(rd(&s, ino, ro, 5000, 6000).unwrap(), whole[904..6904]);
    assert_eq!(rd(&s, ino, ro, 12000, 9000).unwrap(), whole[7904..], "up to the page that fails");
    assert!(matches!(rd(&s, ino, ro, 12288, 1), Err(e) if e == EIO));
    assert!(matches!(rd(&s, ino, ro, 0, 9000), Err(e) if e == EIO), "nothing before the first page");
    assert_eq!(rd(&s, ino, ro, 1 << 46, 100).unwrap(), b"");
    assert_eq!(rd(&s, ino, ro, u64::MAX, 100).unwrap(), b"");
    let new = vec![0xa5u8; 5000];
    assert!(matches!(s.write_file(Ino(ino), ro, 4096, new.as_ptr(), 5000, &cx), Err(e) if e == EBADF), "opened for reading");
    assert_eq!(s.write_file(Ino(ino), rw, 8000, new.as_ptr(), 5000, &cx).unwrap(), 12288 - 8000);
    assert!(mem.lock().unwrap()[3904..].iter().all(|&b| b == 0xa5));
    assert_eq!(mem.lock().unwrap()[..3904], whole[..3904]);
    assert_eq!(rd(&s, ino, ro, 8000, 1).unwrap(), [0xa5], "no snapshot");
    assert_eq!(opens.load(Ordering::SeqCst), 3, "reads and writes do not ask again");
    let mut b = [0u8; 4];
    assert!(matches!(s.read_user(Ino(ino), 4096, b.as_mut_ptr(), 4), Err(e) if e == EACCES));
}

/// An open live file outlasts what it was opened by: it is written to and says itself that nothing is left. By name it is gone.
#[test]
fn an_open_live_file_outlasts_its_name() {
    struct One(Arc<AtomicU64>);
    impl DirProvider for One {
        fn lookup(&self, name: &[u8]) -> Option<Spec> {
            if name != b"7" || self.0.load(Ordering::SeqCst) == 0 { return None; }
            let left = self.0.clone();
            let open: OpenBy = Arc::new(|_f, _cx: &Cx| Ok(Arc::new(()) as Arc<dyn std::any::Any + Send + Sync>));
            let read: LiveRead = Arc::new(|_, _, _| Ok(0));
            let write: LiveWrite = Arc::new(move |_, _, b| Ok(if left.load(Ordering::SeqCst) != 0 { b.len() } else { 0 }));
            Some(Spec::live(open, read, write))
        }
        fn entry(&self, i: usize) -> Option<(Vec<u8>, Spec)> { if i > 0 { return None; } Some((b"7".to_vec(), self.lookup(b"7")?)) }
    }
    let there = Arc::new(AtomicU64::new(1));
    let s = Synth::new("proc");
    let d = s.add_path("d", Spec::dir_with(Arc::new(One(there.clone())))).unwrap();
    let sv = fscore::serve::Serve::new(s.clone(), "/");
    sv.set_fastw(true);
    let cx = Cx::root();
    let ino = s.lookup(Ino(d), b"7", &cx).unwrap().ino;
    let (fh, _) = s.open(ino, 2, &cx).unwrap();
    let put = || { sv.kill_priv_at_w(ino.0, &xattr::Cred::ROOT, &cx, 0, false, 0)?; s.write_file(ino, fh, 0, b"abc".as_ptr(), 3, &cx) };
    assert_eq!(put().unwrap(), 3);
    there.store(0, Ordering::SeqCst);
    sv.drop_inode(ino.0);
    assert!(matches!(s.lookup(Ino(d), b"7", &cx), Err(e) if e == ENOENT));
    assert_eq!(put().unwrap(), 0);
    s.release(ino, fh);
    assert!(s.getattr(ino).is_err(), "closed, it is gone");
}

fn rd(s: &Synth, ino: u64, fh: Fh, off: u64, len: usize) -> R<Vec<u8>> {
    let mut b = vec![0u8; len];
    let n = s.read_file(Ino(ino), fh, off, b.as_mut_ptr(), len, &Cx::root())?;
    b.truncate(n);
    Ok(b)
}

#[test]
fn seq_reads_equal_the_whole_text_for_every_read_size() {
    let s = Synth::new("proc");
    let (next, all, calls) = records(700);
    let ino = s.add(ROOT, b"maps", Spec::seq(next)).unwrap();
    for size in [1usize, 7, 100, 4095, 4096, 4097, 65536, 1 << 20] {
        let (fh, _) = s.open(Ino(ino), 0, &Cx::root()).unwrap();
        calls.store(0, Ordering::SeqCst);
        let mut got = Vec::new();
        loop { let b = rd(&s, ino, fh, got.len() as u64, size).unwrap(); if b.is_empty() { break; } got.extend(b); }
        assert!(got == all, "read size {size}");
        assert!(calls.load(Ordering::SeqCst) <= all.len() as u64 / 3000 + 2, "a sequential pass makes every piece once (size {size})");
        // pread at any offset, backwards and forwards, also past the end
        for off in [0usize, 5, 9000, 4096, 1, all.len() - 1, 12345, all.len(), all.len() + 50, 77] {
            let want = &all[off.min(all.len())..(off + 300).min(all.len())];
            assert_eq!(rd(&s, ino, fh, off as u64, 300).unwrap(), want, "pread at {off}");
        }
        s.release(Ino(ino), fh);
    }
    let mut b = vec![0u8; 50];
    let n = s.read_user(Ino(ino), 4090, b.as_mut_ptr(), 50).unwrap();
    assert_eq!(&b[..n], &all[4090..4140]);
}

#[test]
fn window_file_is_computed_for_what_is_read() {
    let s = Synth::new("proc");
    // 5000 words, each its own index; whole words only.
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let gone = Arc::new(AtomicU64::new(0));
    let (c, g) = (calls.clone(), gone.clone());
    let read: fscore::synth::WinRead = Arc::new(move |off, len, out, _cx, tok| {
        c.lock().unwrap().push((off, len, tok));
        if off % 8 != 0 || len % 8 != 0 { return Err(fscore::errno::EINVAL); }
        if g.load(Ordering::SeqCst) != 0 && off >= 4096 { return Err(ENOMEM); }
        for i in (off / 8..5000).take(len.min(4096) / 8) { out.extend_from_slice(&i.to_ne_bytes()); }
        Ok(())
    });
    let ino = s.add(ROOT, b"pagemap", Spec::window(read).gated(Arc::new(|_a, _cx: &Cx| Ok(77)))).unwrap();
    let all: Vec<u8> = (0..5000u64).flat_map(|i| i.to_ne_bytes()).collect();
    let (fh, _) = s.open(Ino(ino), 0, &Cx::root()).unwrap();
    // The first read may be anywhere, and costs only its own window.
    assert_eq!(rd(&s, ino, fh, 39_000, 8).unwrap(), &all[39_000..39_008]);
    assert_eq!(*calls.lock().unwrap(), [(39_000, 8, 77)]);
    assert!(rd(&s, ino, fh, 0, 1 << 20).unwrap() == all);
    assert_eq!(rd(&s, ino, fh, 32, 8192).unwrap(), &all[32..8224]);
    for off in [40_000u64, 48_000, 1 << 40] { assert!(rd(&s, ino, fh, off, 64).unwrap().is_empty()); }
    assert!(rd(&s, ino, fh, 16, 0).unwrap().is_empty());
    for (off, len) in [(4, 8), (0, 12), (8, 4097)] { assert!(matches!(rd(&s, ino, fh, off, len), Err(e) if e == fscore::errno::EINVAL)); }
    // An error behind the first piece ends the read there; the next read reports it.
    gone.store(1, Ordering::SeqCst);
    assert_eq!(rd(&s, ino, fh, 0, 8192).unwrap().len(), 4096);
    assert!(matches!(rd(&s, ino, fh, 4096, 8), Err(e) if e == ENOMEM));
    assert_eq!(s.getattr(Ino(ino)).unwrap().size, 0);
    // Without a handle there is no token: refused.
    let mut b = [0u8; 8];
    assert!(s.read_user(Ino(ino), 0, b.as_mut_ptr(), 8).is_err());
    s.release(Ino(ino), fh);
}

#[test]
fn seq_errors_and_changes_during_the_read() {
    let s = Synth::new("proc");
    // Keys that come and go; the position is the next key wanted.
    let keys = Arc::new(std::sync::Mutex::new((0u64..5000).step_by(10).collect::<std::collections::BTreeSet<_>>()));
    let fail = Arc::new(AtomicU64::new(0));
    let (k, f) = (keys.clone(), fail.clone());
    let next: SeqNext = Arc::new(move |cur, out, _cx, _tok| {
        if f.load(Ordering::SeqCst) == 1 { out.extend_from_slice(b"half a rec"); return Err(ENOMEM); }
        let want: Vec<u64> = k.lock().unwrap().range(cur.pos..).take(300).copied().collect();
        for (n, i) in want.iter().enumerate() {
            if f.load(Ordering::SeqCst) == 2 && n == 7 { return Err(ENOMEM); } // whole records made, the position moved
            if out.len() + 16 > 4096 { return Ok(true); }
            out.extend_from_slice(format!("{i:015}\n").as_bytes());
            cur.pos = i + 1;
        }
        Ok(want.len() == 300)
    });
    let ino = s.add(ROOT, b"maps", Spec::seq(next)).unwrap();
    let (fh, _) = s.open(Ino(ino), 0, &Cx::root()).unwrap();
    fail.store(1, Ordering::SeqCst);
    assert!(matches!(rd(&s, ino, fh, 0, 100), Err(e) if e == ENOMEM));
    fail.store(0, Ordering::SeqCst);
    let mut got = rd(&s, ino, fh, 0, 4096).unwrap();
    assert_eq!(got.len(), 4096);
    // In the middle: an error is an error, and the read after it goes on where the last good one ended.
    fail.store(1, Ordering::SeqCst);
    assert!(matches!(rd(&s, ino, fh, 4096, 100), Err(e) if e == ENOMEM));
    fail.store(2, Ordering::SeqCst);
    assert!(matches!(rd(&s, ino, fh, 4096, 100), Err(e) if e == ENOMEM));
    fail.store(0, Ordering::SeqCst);
    { let mut k = keys.lock().unwrap(); for i in (0..5000).step_by(20) { k.remove(&i); } k.insert(4999); }
    loop { let b = rd(&s, ino, fh, got.len() as u64, 100).unwrap(); if b.is_empty() { break; } got.extend(b); }
    let seen: Vec<u64> = String::from_utf8(got).unwrap().lines().map(|l| l.parse().unwrap()).collect();
    assert!(seen.windows(2).all(|w| w[0] < w[1]), "in order, nothing twice, no torn line");
    assert!((10..5000).step_by(20).all(|i| seen.contains(&i)), "what was there all the time is listed");
    assert!(seen.contains(&4999) && !seen.contains(&4980));
    // An error at offset 0 after some records: the next read has them all.
    fail.store(2, Ordering::SeqCst);
    assert!(matches!(rd(&s, ino, fh, 0, 100), Err(e) if e == ENOMEM));
    fail.store(0, Ordering::SeqCst);
    assert_eq!(rd(&s, ino, fh, 0, 16).unwrap(), b"000000000000010\n");
}

#[test]
fn requests_written_to_a_uevent_file() {
    assert_eq!(uevent_action(b"add"), Some(("add", "0")));
    assert_eq!(uevent_action(b"change\n"), Some(("change", "0")));
    let u = "fe4d7c9d-b8c6-4a70-9ef1-3d8a58d18eed";
    assert_eq!(uevent_action(format!("add {u} A=1 B=abc\n").as_bytes()), Some(("add", u)));
    for bad in [&b""[..], b"\n", b"plug", b"add x", b"add fe4d7c9d-b8c6-4a70-9ef1-3d8a58d18eeg", b"\xff"] { assert_eq!(uevent_action(bad), None); }
}

#[test]
fn a_mount_event_is_reported_once_per_open_file() {
    // the token is the namespace here; each has its own version
    static VER: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    static OPEN_AS: AtomicU64 = AtomicU64::new(0);
    let change = |s: &Synth, ns: usize| { VER[ns].fetch_add(1, Ordering::Relaxed); s.notify_pages() };
    let s = Synth::new("proc");
    s.set_page_events(|tok| VER[tok as usize].load(Ordering::Relaxed));
    let ino = s.add(ROOT, b"mountinfo", Spec::pages(Arc::new(|t, _cx, _tok| { t.push_str("x"); Ok(()) }))
        .gated(Arc::new(|_, _| Ok(OPEN_AS.load(Ordering::Relaxed))))).unwrap();
    let other = s.add(ROOT, b"comm", Spec::attr(Arc::new(|o: &mut Vec<u8>| o.push(b'c')))).unwrap();
    let (a, _) = s.open(Ino(ino), 0, &Cx::root()).unwrap();
    let ev = |fh| s.poll(Ino(ino), fh, POLLIN | POLLOUT).unwrap();
    assert_eq!(ev(a), POLLIN, "nothing changed since the open");
    change(&s, 0);
    let (b, _) = s.open(Ino(ino), 0, &Cx::root()).unwrap();
    assert_eq!(ev(b), POLLIN, "opened after the change");
    assert_eq!(ev(a), POLLIN | POLLPRI | POLLERR);
    assert_eq!(ev(a), POLLIN, "the poll took the event, no read is needed");
    change(&s, 0);
    change(&s, 0);
    assert_eq!((ev(a), ev(b)), (POLLIN | POLLPRI | POLLERR, POLLIN | POLLPRI | POLLERR));
    assert_eq!((ev(a), ev(b)), (POLLIN, POLLIN));
    assert!(s.poll_edge(Ino(ino), a, POLLIN).is_some());
    let (c, _) = s.open(Ino(other), 0, &Cx::root()).unwrap();
    assert!(s.poll_edge(Ino(other), c, POLLIN).is_none(), "no source of events: the caller treats it as always ready");
    // another namespace: its change is no event here, and this one's is none there
    OPEN_AS.store(1, Ordering::Relaxed);
    let (d, _) = s.open(Ino(ino), 0, &Cx::root()).unwrap();
    let seq = |fh| s.poll_edge(Ino(ino), fh, POLLIN).unwrap().2;
    let (sa, sd) = (seq(a), seq(d));
    change(&s, 1);
    assert_eq!((ev(a), ev(d)), (POLLIN, POLLIN | POLLPRI | POLLERR));
    assert_eq!((seq(a), seq(d)), (sa, sd + 1), "no new edge for EPOLLET either");
    change(&s, 0);
    rd(&s, ino, a, 0, 16).unwrap();
    assert_eq!((ev(a), ev(d)), (POLLIN | POLLPRI | POLLERR, POLLIN), "a read does not take the event");
}

/// The mount table changes while the poll looks at it: the answer that has the event has the number of the change.
#[test]
fn pages_event_and_its_edge_are_of_one_moment() {
    static VER: AtomicU64 = AtomicU64::new(1);
    static MOVE: AtomicU64 = AtomicU64::new(0);
    let s = Synth::new("proc");
    // Every look finds the version that was there and is followed by a change, as long as MOVE lasts.
    s.set_page_events(|_| {
        let v = VER.load(Ordering::Relaxed);
        if MOVE.load(Ordering::Relaxed) != 0 { MOVE.fetch_sub(1, Ordering::Relaxed); VER.fetch_add(1, Ordering::Relaxed); }
        v
    });
    let ino = s.add(ROOT, b"mountinfo", Spec::pages(Arc::new(|t, _cx, _tok| { t.push_str("x"); Ok(()) }))).unwrap();
    let (fh, _) = s.open(Ino(ino), 0, &Cx::root()).unwrap();
    let mut last = None;
    // What an EPOLLET registration would report.
    let mut take = || {
        let (ev, _, seq) = s.poll_edge(Ino(ino), fh, POLLIN | POLLOUT).unwrap();
        if last == Some(seq) { return 0; }
        last = Some(seq);
        ev
    };
    assert_eq!(take(), POLLIN);
    MOVE.store(1, Ordering::Relaxed);
    // The change falls into the first of these; one of them reports it.
    assert!((0..3).fold(0, |e, _| e | take()) & POLLPRI != 0, "the event was taken with the number of the version before");
    assert_eq!(take(), 0);
}

#[test]
fn pages_snapshot_and_bin() {
    let s = Synth::new("proc");
    let n = Arc::new(AtomicU64::new(3000));
    let m = n.clone();
    let show: ShowPages = Arc::new(move |t, _cx, _tok| { for i in 0..m.load(Ordering::SeqCst) { t.extend_from_slice(format!("line {i}\n").as_bytes()); } Ok(()) });
    let all: Vec<u8> = (0..3000).flat_map(|i| format!("line {i}\n").into_bytes()).collect();
    let ino = s.add(ROOT, b"mounts", Spec::pages(show)).unwrap();
    let (fh, _) = s.open(Ino(ino), 0, &Cx::root()).unwrap();
    assert_eq!(rd(&s, ino, fh, 0, 10).unwrap(), &all[..10]);
    n.store(5, Ordering::SeqCst); // the snapshot of offset 0 stays
    assert_eq!(rd(&s, ino, fh, 4000, 9000).unwrap(), &all[4000..13000]);
    assert_eq!(rd(&s, ino, fh, all.len() as u64 - 3, 100).unwrap(), &all[all.len() - 3..]);
    assert_eq!(rd(&s, ino, fh, 0, 1000).unwrap().len(), 35);
    let oom: ShowPages = Arc::new(|t, _cx, _tok| { t.push_str("part"); t.set_oom(); Ok(()) });
    let i2 = s.add(ROOT, b"oom", Spec::pages(oom)).unwrap();
    let (f2, _) = s.open(Ino(i2), 0, &Cx::root()).unwrap();
    assert!(matches!(rd(&s, i2, f2, 0, 10), Err(e) if e == ENOMEM));
    let table: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
    let i3 = s.add(ROOT, b"DSDT", Spec::bin(&table, 0o400)).unwrap();
    let (f3, _) = s.open(Ino(i3), 0, &Cx::root()).unwrap();
    assert!(rd(&s, i3, f3, 0, 300_000).unwrap() == table);
    assert_eq!(rd(&s, i3, f3, 199_990, 100).unwrap(), &table[199_990..]);
}

/// A directory has one provider: a second one is refused and the first one's entries stay.
#[test]
fn second_provider_is_refused() {
    struct One(&'static str);
    impl DirProvider for One {
        fn lookup(&self, n: &[u8]) -> Option<Spec> { (n == self.0.as_bytes()).then(|| Spec::text("x")) }
        fn entry(&self, i: usize) -> Option<(Vec<u8>, Spec)> { (i == 0).then(|| (self.0.into(), Spec::text("x"))) }
    }
    let s = Synth::new("sysfs");
    let d = s.add_path("devices/platform", Spec::dir(0o755)).unwrap();
    s.set_provider(d, Arc::new(One("usb1"))).unwrap();
    assert_eq!(s.set_provider(d, Arc::new(One("nic.0"))), Err(EEXIST));
    // The other way to give a directory a provider.
    assert_eq!(s.add_path("devices/platform", Spec::dir_with(Arc::new(One("nic.0")))), Err(EEXIST));
    assert!(s.lookup(Ino(d), b"usb1", &Cx::root()).is_ok());
    assert!(s.lookup(Ino(d), b"nic.0", &Cx::root()).is_err());
}

/// Numbered gated directories whose token and owner the test sets; counts how often one is built.
struct Nums { n: AtomicU64, tok: AtomicU64, uid: AtomicU64, built: AtomicU64, asked: AtomicU64, gone: AtomicU64, key: AtomicU64 }
struct NumDir(Arc<Nums>);
impl NumDir {
    fn num(name: &[u8]) -> Option<u64> { std::str::from_utf8(name).ok()?.parse().ok() }
}
impl DirProvider for NumDir {
    fn per_caller(&self) -> bool { true }
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        if Self::num(name)? >= self.0.n.load(Ordering::SeqCst) { return None; }
        self.0.built.fetch_add(1, Ordering::SeqCst);
        let gate: Gate = Arc::new(|_a, cx| if cx.pid == 7 { Ok(1) } else { Err(EACCES) });
        let uid = self.0.uid.load(Ordering::SeqCst) as u32;
        Some(Spec::dir(0o555).owned(uid, uid).gated(gate))
    }
    fn token(&self, _key: &[u8]) -> u64 { self.0.tok.load(Ordering::SeqCst) }
    fn fresh(&self, name: &[u8], tok: u64, uid: u32, _gid: u32) -> Option<bool> {
        Some(Self::num(name)? < self.0.n.load(Ordering::SeqCst) && tok == self.0.tok.load(Ordering::SeqCst) && uid as u64 == self.0.uid.load(Ordering::SeqCst))
    }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> { let n = idx.to_string().into_bytes(); let s = self.lookup(&n)?; Some((n, s)) }
    fn full_batches(&self) -> bool { true }
    fn listing_key(&self) -> Option<u64> { Some(self.0.key.load(Ordering::SeqCst)).filter(|k| *k != 0) }
    fn dir_ents(&self, cursor: u64, max: usize, known: &dyn Fn(&[u8]) -> Option<u64>, out: &mut Vec<DirEnt>) {
        self.0.asked.fetch_add(1, Ordering::SeqCst);
        let tok = self.0.tok.load(Ordering::SeqCst);
        for i in (cursor..self.0.n.load(Ordering::SeqCst)).take(max) {
            let name = i.to_string().into_bytes();
            let spec = if known(&name) == Some(tok) || self.0.gone.load(Ordering::SeqCst) == i { None } else { self.lookup(&name) };
            out.push(DirEnt { next: i + 1, name: name.into(), spec, tok, ino: 0 });
        }
    }
}
fn nums(n: u64) -> (Arc<Synth>, u64, Arc<Nums>) {
    let a = |v| AtomicU64::new(v);
    let c = Arc::new(Nums { n: a(n), tok: a(1), uid: a(5), built: a(0), asked: a(0), gone: a(u64::MAX), key: a(0) });
    let s = Synth::new("proc");
    let d = s.add_path("d", Spec::dir_with(Arc::new(NumDir(c.clone())))).unwrap();
    (s, d, c)
}

/// A child that is as it was is not built again; one whose token or owner changed is, one that ended is not found, and the gate of a
/// kept child is asked at every open.
#[test]
fn a_fresh_gated_child_is_kept_and_its_gate_still_asked() {
    let (s, d, c) = nums(3);
    let mut cx = Cx::root();
    cx.pid = 7;
    let built = || c.built.load(Ordering::SeqCst);
    let first = s.lookup(Ino(d), b"1", &cx).unwrap();
    assert_eq!((built(), first.attr.uid), (1, 5));
    for _ in 0..3 { assert_eq!(s.lookup(Ino(d), b"1", &cx).unwrap().ino, first.ino); }
    assert_eq!(built(), 1);
    let mut other = Cx::root();
    other.pid = 9;
    for _ in 0..2 {
        assert_eq!(s.gate(first.ino, Access::Search, &cx).err(), None);
        assert_eq!(s.gate(first.ino, Access::Search, &other).err(), Some(EACCES));
        assert_eq!(s.open(first.ino, 0, &other).err(), Some(EACCES));
        let (h, _) = s.open(first.ino, 0, &cx).unwrap();
        s.release(first.ino, h);
    }
    c.uid.store(6, Ordering::SeqCst);
    assert_eq!(s.lookup(Ino(d), b"1", &cx).unwrap().attr.uid, 6);
    c.tok.store(2, Ordering::SeqCst);
    let b = built();
    s.lookup(Ino(d), b"1", &cx).unwrap();
    assert!(built() > b);
    c.n.store(1, Ordering::SeqCst);
    assert_eq!(s.lookup(Ino(d), b"1", &cx).err(), Some(ENOENT));
}

/// Every name once and in order at the edges of a batch, without building known children again; a name whose node is missing is
/// looked up, and no empty batch is asked for after a short one.
#[test]
fn a_listing_in_full_batches_is_complete() {
    for n in [0u64, 1, 63, 64, 65, 128, 150] {
        let (s, d, c) = nums(n);
        let names = |s: &Synth| list(s, d).into_iter().map(|e| e.0).filter(|e| e != b"." && e != b"..").collect::<Vec<_>>();
        let want: Vec<Vec<u8>> = (0..n).map(|i| i.to_string().into_bytes()).collect();
        c.gone.store(n / 2, Ordering::SeqCst);
        assert_eq!(names(&s), want, "{n}");
        assert_eq!(c.asked.load(Ordering::SeqCst), n / 64 + 1, "{n}");
        let b = c.built.load(Ordering::SeqCst);
        assert_eq!(names(&s), want, "{n}");
        assert_eq!(c.built.load(Ordering::SeqCst), b, "{n}");
    }
}

/// A remembered listing gives the names again without asking; one with attributes asks, for an owner may have changed.
#[test]
fn a_listing_with_attributes_shows_those_of_now() {
    struct Uids(Vec<u32>);
    impl DirSink for Uids {
        fn push(&mut self, name: &[u8], _: Ino, _: DirKind, _: u64, e: Option<Entry>) -> bool {
            if name[0] != b'.' { self.0.push(e.unwrap().attr.uid); }
            true
        }
    }
    let (s, d, c) = nums(3);
    c.key.store(1, Ordering::SeqCst);
    list(&s, d);
    let asked = c.asked.load(Ordering::SeqCst);
    assert_eq!(list(&s, d).len(), 3);
    assert_eq!(c.asked.load(Ordering::SeqCst), asked);
    for uid in [5, 6, 7] {
        c.uid.store(uid, Ordering::SeqCst);
        let mut u = Uids(vec![]);
        s.readdir(Ino(d), 0, true, &mut u).unwrap();
        assert_eq!(u.0, [uid as u32; 3]);
    }
}

/// One process directory `1` with a gated `ns` in it: counts the questions, and the test ends the process or changes its owner.
struct Proc { alive: AtomicU64, uid: AtomicU64, asked: AtomicU64, gate: AtomicU64, lasting: bool }
impl Proc {
    fn ask(&self, uid: u32) -> Option<bool> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        Some(self.alive.load(Ordering::SeqCst) == 1 && self.uid.load(Ordering::SeqCst) == uid as u64)
    }
    fn own(&self, s: Spec) -> Option<Spec> { let u = self.uid.load(Ordering::SeqCst) as u32; (self.alive.load(Ordering::SeqCst) == 1).then(|| s.owned(u, u)) }
}
struct ProcDir(Arc<Proc>);
impl DirProvider for ProcDir {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        let p = self.0.clone();
        let gate: Gate = Arc::new(move |_a, cx| { p.gate.fetch_add(1, Ordering::SeqCst); if cx.pid == 7 { Ok(0) } else { Err(EACCES) } });
        if name != b"ns" { return None; }
        self.0.own(Spec::dir_with(Arc::new(ProcLinks(self.0.clone()))).with_mode(0o511).gated(gate).gate_decides())
    }
    fn entry(&self, i: usize) -> Option<(Vec<u8>, Spec)> { if i == 0 { Some((b"ns".to_vec(), self.lookup(b"ns")?)) } else { None } }
    fn fresh(&self, _n: &[u8], _t: u64, uid: u32, _g: u32) -> Option<bool> { self.0.ask(uid) }
}
struct ProcLinks(Arc<Proc>);
impl DirProvider for ProcLinks {
    fn lookup(&self, name: &[u8]) -> Option<Spec> { if name == b"net" { self.0.own(Spec::text("x")) } else { None } }
    fn entry(&self, i: usize) -> Option<(Vec<u8>, Spec)> { if i == 0 { Some((b"net".to_vec(), self.lookup(b"net")?)) } else { None } }
    fn fresh(&self, _n: &[u8], _t: u64, uid: u32, _g: u32) -> Option<bool> { self.0.ask(uid) }
    fn lasting(&self) -> bool { self.0.lasting }
}
fn proc_tree(lasting: bool, key: fn() -> Option<u64>) -> (Arc<Synth>, u64, Arc<Proc>) {
    let a = |v| AtomicU64::new(v);
    let p = Arc::new(Proc { alive: a(1), uid: a(5), asked: a(0), gate: a(0), lasting });
    let s = Synth::new("proc");
    s.set_memo_key(key);
    let d = s.add_path("1", Spec::dir_with(Arc::new(ProcDir(p.clone())))).unwrap();
    (s, d, p)
}

/// A directory with a gate is checked once per key, not at every step of a listing; its gate is asked at every open, for whoever
/// opens; and a new key asks for the directory again.
#[test]
fn a_gated_directory_is_checked_once_per_key_and_its_gate_every_time() {
    static K: AtomicU64 = AtomicU64::new(1);
    let (s, d, p) = proc_tree(false, || Some(K.load(Ordering::SeqCst)));
    let (mut me, mut other) = (Cx::root(), Cx::root());
    (me.pid, other.pid) = (7, 9);
    let ns = s.lookup(Ino(d), b"ns", &me).unwrap().ino;
    let round = || {
        assert_eq!(s.lookup(Ino(d), b"ns", &me).unwrap().ino, ns);
        assert!(s.open_dir_fast(ns).is_none()); // the short way asks no gate, so it is not for this directory
        let (h, _) = s.open(ns, 0, &me).unwrap();
        for _ in 0..2 { assert_eq!(list(&s, ns.0).len(), 1); }
        s.release(ns, h);
    };
    round();
    let (asked, gate) = (p.asked.load(Ordering::SeqCst), p.gate.load(Ordering::SeqCst));
    for i in 1..4 {
        round();
        assert_eq!(s.open(ns, 0, &other).err(), Some(EACCES));
        assert_eq!(p.gate.load(Ordering::SeqCst), gate + 2 * i);
    }
    assert_eq!(p.asked.load(Ordering::SeqCst), asked);
    // The owner changes: seen at the next key.
    p.uid.store(6, Ordering::SeqCst);
    K.store(2, Ordering::SeqCst);
    assert_eq!(s.lookup(Ino(d), b"ns", &me).unwrap().attr.uid, 6);
    assert_eq!(s.getattr(ns).unwrap().uid, 6);
    // The process ends.
    round();
    p.alive.store(0, Ordering::SeqCst);
    K.store(3, Ordering::SeqCst);
    assert!(s.open(ns, 0, &me).is_err());
    assert!(s.readdir(ns, 0, false, &mut Collect { v: vec![] }).is_err());
    assert_eq!(s.lookup(Ino(d), b"ns", &me).err(), Some(ENOENT));
}

/// A child behind a gated directory is current with it only where the provider says so, and only at the same key.
#[test]
fn a_child_lasts_with_its_gated_directory_only_when_told() {
    static K: AtomicU64 = AtomicU64::new(1);
    for lasting in [true, false] {
        let (s, d, p) = proc_tree(lasting, || Some(K.load(Ordering::SeqCst)));
        let cx = Cx::root();
        let ns = s.lookup(Ino(d), b"ns", &cx).unwrap().ino;
        let net = s.lookup(ns, b"net", &cx).unwrap().ino;
        s.lookup(Ino(d), b"ns", &cx).unwrap();
        let asked = p.asked.load(Ordering::SeqCst);
        assert_eq!(s.lookup(ns, b"net", &cx).unwrap().ino, net);
        let looked = p.asked.load(Ordering::SeqCst);
        s.getattr(net).unwrap();
        assert_eq!((looked == asked, p.asked.load(Ordering::SeqCst) == looked), (lasting, lasting));
        p.alive.store(0, Ordering::SeqCst);
        K.fetch_add(1, Ordering::SeqCst);
        assert!(s.getattr(net).is_err());
        assert!(s.lookup(ns, b"net", &cx).is_err());
    }
}

/// Descriptors: links called by the numbers in the set, and how often a listing had to go the long way.
struct Fds { open: Mutex<std::collections::BTreeSet<usize>>, long: AtomicU64, looks: AtomicU64 }
struct FdDir(Arc<Fds>);
impl DirProvider for FdDir {
    fn per_caller(&self) -> bool { true }
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        let n: usize = std::str::from_utf8(name).ok()?.parse().ok()?;
        self.0.open.lock().unwrap().contains(&n).then(|| Spec::text("x").per_caller())
    }
    fn entry(&self, i: usize) -> Option<(Vec<u8>, Spec)> { let n = *self.0.open.lock().unwrap().iter().nth(i)?; Some((n.to_string().into(), Spec::text("x"))) }
    fn full_batches(&self) -> bool { true }
    fn numbers(&self, cursor: u64, out: &mut [usize; 64]) -> Option<usize> {
        self.0.looks.fetch_add(1, Ordering::SeqCst);
        let o = self.0.open.lock().unwrap();
        Some(out[..NUMBERS_FULL].iter_mut().zip(o.range(cursor as usize..)).map(|(o, n)| *o = *n).count())
    }
    fn dir_ents(&self, cursor: u64, max: usize, known: &dyn Fn(&[u8]) -> Option<u64>, out: &mut Vec<DirEnt>) {
        self.0.long.fetch_add(1, Ordering::SeqCst);
        let o: Vec<usize> = self.0.open.lock().unwrap().range(cursor as usize..).take(max).copied().collect();
        for n in o {
            let name = n.to_string().into_bytes();
            let spec = if known(&name).is_some() { None } else { self.lookup(&name) };
            out.push(DirEnt { next: n as u64 + 1, name: name.into(), spec, tok: 0, ino: 0 });
        }
    }
}

/// A directory of numbers whose children are all known is listed from the numbers alone: names in order, each with the inode number
/// that a lookup gives, also at the edges of a batch.
#[test]
fn known_numbers_are_listed_without_the_long_way() {
    for n in [0usize, 1, 60, 61, 62, 122, 130] {
        let f = Arc::new(Fds { open: Mutex::new((0..n).map(|i| i * 3).collect()), long: AtomicU64::new(0), looks: AtomicU64::new(0) });
        let s = Synth::new("proc");
        let d = s.add_path("fd", Spec::dir_with(Arc::new(FdDir(f.clone())))).unwrap();
        let first = list(&s, d);
        let long = f.long.swap(0, Ordering::SeqCst);
        assert_eq!(long > 0, n > 0, "{n}");
        f.looks.store(0, Ordering::SeqCst);
        assert_eq!(list(&s, d), first, "{n}");
        assert_eq!((f.long.load(Ordering::SeqCst), f.looks.load(Ordering::SeqCst)), (0, n as u64 / 61 + 1), "{n}");
        let names: Vec<Vec<u8>> = first.iter().filter(|e| e.0[0] != b'.').map(|e| e.0.clone()).collect();
        assert_eq!(names, (0..n).map(|i| (i * 3).to_string().into_bytes()).collect::<Vec<_>>());
        for (name, ino, ..) in first.iter().filter(|e| e.0[0] != b'.') { assert_eq!(s.lookup(Ino(d), name, &Cx::root()).unwrap().ino.0, *ino); }
    }
}

/// Descriptors that are opened and closed between two reads of the directory: the next read goes on after the last name given, with
/// what is open then; a number that comes back has the inode number that a lookup gives.
#[test]
fn numbers_that_come_and_go_between_two_reads() {
    struct Two(Vec<(Vec<u8>, u64)>, u64, usize);
    impl DirSink for Two {
        fn push(&mut self, name: &[u8], ino: Ino, _: DirKind, next: u64, _: Option<Entry>) -> bool {
            if self.2 == 0 { return false; }
            if name[0] != b'.' { self.0.push((name.to_vec(), ino.0)); self.2 -= 1; }
            self.1 = next;
            true
        }
    }
    let f = Arc::new(Fds { open: Mutex::new((0..6).collect()), long: AtomicU64::new(0), looks: AtomicU64::new(0) });
    let s = Synth::new("proc");
    let d = s.add_path("fd", Spec::dir_with(Arc::new(FdDir(f.clone())))).unwrap();
    list(&s, d);
    for _ in 0..2 {
        f.open.lock().unwrap().extend([0, 1, 2, 3, 4, 5]);
        f.open.lock().unwrap().remove(&9);
        let mut t = Two(vec![], 0, 3);
        s.readdir(Ino(d), 0, false, &mut t).unwrap();
        { let mut o = f.open.lock().unwrap(); o.remove(&1); o.remove(&3); o.insert(9); }
        assert!(s.lookup(Ino(d), b"3", &Cx::root()).is_err());
        t.2 = 10;
        s.readdir(Ino(d), t.1, false, &mut t).unwrap();
        let names: Vec<&[u8]> = t.0.iter().map(|e| &e.0[..]).collect();
        assert_eq!(names, [b"0", b"1", b"2", b"4", b"5", b"9"]);
        for n in [&b"0"[..], b"2", b"4", b"5", b"9"] {
            let ino = t.0.iter().find(|e| e.0 == n).unwrap().1;
            assert_eq!(s.lookup(Ino(d), n, &Cx::root()).unwrap().ino.0, ino);
        }
    }
}
