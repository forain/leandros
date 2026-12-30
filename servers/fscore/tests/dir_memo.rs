//! Opening a directory of a synthetic tree again (`Serve::open_dir_memo`): without a walk while the tree's key stands, never past a
//! gate, and not after anything the first open rested on has changed.
use fscore::proto::VFS_OPEN;
use fscore::serve::{Host, Serve};
use fscore::synth::{DirProvider, Gate, Spec, Synth, ROOT};
use fscore::*;
use ipc::Message;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst};
use std::sync::Arc;

/// Counts the credentials asked for: an open from memory needs none.
struct H { creds: AtomicU32, watch: AtomicBool, now: AtomicU64 }
impl Host for H {
    fn cred(&self, _: u32) -> xattr::Cred { self.creds.fetch_add(1, SeqCst); xattr::Cred::ROOT }
    fn cstr<'a>(&self, p: u64) -> &'a [u8] { unsafe { &*(p as *const Vec<u8>) } }
    fn put(&self, _: u64, _: &[u8]) -> bool { true }
    fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
    fn write_statfs(&self, _: u64, _: &StatFs) {}
    fn now_ns(&self) -> u64 { self.now.load(SeqCst) }
    fn strict_links(&self) -> bool { false }
    fn watched(&self) -> bool { self.watch.load(SeqCst) }
    fn redirect(&self, _: &[u8], _: &[u8]) {}
}
static KEY: AtomicU64 = AtomicU64::new(1);

/// `/1` and in it `fd`, both while `up`; `fd` opens when `may` says so.
#[derive(Clone)]
struct Pids { top: bool, up: Arc<AtomicBool>, gate: Gate }
impl DirProvider for Pids {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        if !self.up.load(SeqCst) { return None; }
        match (self.top, name) {
            (true, b"1") => Some(Spec::dir_with(Arc::new(Pids { top: false, ..self.clone() })).with_mode(0o555)),
            (false, b"fd") => Some(Spec::dir(0o500).gated(self.gate.clone()).gate_decides()),
            _ => None,
        }
    }
    fn fresh(&self, name: &[u8], _: u64, _: u32, _: u32) -> Option<bool> { Some(self.lookup(name).is_some()) }
    fn entry(&self, i: usize) -> Option<(Vec<u8>, Spec)> { let n: &[u8] = if self.top { b"1" } else { b"fd" }; if i == 0 { Some((n.to_vec(), self.lookup(n)?)) } else { None } }
}

#[test]
fn a_directory_opens_from_memory_only_while_nothing_changed() {
    let (up, may) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicBool::new(true)));
    let m = may.clone();
    let gate: Gate = Arc::new(move |_, _| if m.load(SeqCst) { Ok(1) } else { Err(EACCES) });
    let s = Synth::new("proc");
    s.set_memo_key(|| Some(KEY.load(SeqCst)));
    let p = s.add_path("p", Spec::dir_with(Arc::new(Pids { top: true, up: up.clone(), gate })).with_mode(0o555)).unwrap();
    s.add(ROOT, b"self", Spec::link(b"p/1")).unwrap();
    let sv = Serve::new(s.clone(), "/proc");
    sv.canon.store(true, SeqCst);
    sv.walk_memo_ns.store(1 << 40, SeqCst);
    sv.set_direct_open(true);
    let h = H { creds: AtomicU32::new(0), watch: AtomicBool::new(false), now: AtomicU64::new(0) };
    let shut = |v: i64| { if v >= 0 { sv.close_direct(v as u64); 0 } else { v } };
    let send = |path: &str, fl: u64| {
        let p = path.as_bytes().to_vec();
        let mut m = Message::empty();
        m.tag = VFS_OPEN;
        for (i, x) in [&p as *const Vec<u8> as u64, fl].into_iter().enumerate() { m.data[i * 8..i * 8 + 8].copy_from_slice(&x.to_le_bytes()); }
        shut(i64::from_le_bytes(sv.handle(&h, &m, 1).data[0..8].try_into().unwrap()))
    };
    // Some(result) when it was answered from memory.
    let known = |path: &str, fl: u64, pid: u32| {
        let n = h.creds.load(SeqCst);
        let r = sv.open_direct(&h, path.as_bytes(), fl, pid).map(shut);
        if h.creds.load(SeqCst) == n { r } else { None }
    };
    const DIR: u64 = 0o200000;
    for path in ["/proc/self/fd", "/proc/p/1/fd"] {
        assert_eq!(known(path, DIR, 1), None, "{path}: never opened");
        for _ in 0..2 { assert_eq!(send(path, DIR), 0); }
        assert_eq!(known(path, DIR, 1), Some(0), "{path}");
        assert_eq!(known(path, DIR | 0o2004000, 1), Some(0), "{path}: O_CLOEXEC, O_NONBLOCK");
        let (v, dir) = sv.open_dir_memo(&h, path.as_bytes(), DIR, 1).unwrap();
        assert_eq!((shut(v), dir.name()), (0, &b"/proc/p/1/fd"[..]), "{path}: the name without links");
        assert_eq!(known(path, DIR, 2), None, "{path}: another caller");
        for fl in [1, 2, 0o1000, 0o10000000] { assert_eq!(known(path, fl, 1), None, "{path}: flags {fl:o}"); }
        // The gate is asked every time.
        may.store(false, SeqCst);
        assert_eq!(known(path, DIR, 1), Some(EACCES.neg()), "{path}");
        may.store(true, SeqCst);
        assert_eq!(known(path, DIR, 1), Some(0), "{path}");
        h.watch.store(true, SeqCst);
        assert_eq!(known(path, DIR, 1), None, "{path}: watched");
        h.watch.store(false, SeqCst);
        // The key moves: a task ended, or the caller's rights changed.
        KEY.fetch_add(1, SeqCst);
        assert_eq!(known(path, DIR, 1), None, "{path}: another key");
        for _ in 0..2 { assert_eq!(send(path, DIR), 0); }
        assert_eq!(known(path, DIR, 1), Some(0), "{path}");
        // A directory above it is closed to others: remembered neither now nor later.
        let mode = |m| { s.setattr(Ino(p), &SetAttr { mask: sa::MODE, mode: m, ..Default::default() }, &Cx::root()).unwrap(); };
        mode(0o700);
        assert_eq!(known(path, DIR, 1), None, "{path}: chmod");
        assert_eq!(send(path, DIR), 0);
        assert_eq!(known(path, DIR, 1), None, "{path}: closed above");
        mode(0o555);
    }
    for _ in 0..2 { assert_eq!(send("/proc/self/fd", DIR), 0); }
    up.store(false, SeqCst);
    KEY.fetch_add(1, SeqCst);
    assert_eq!(known("/proc/self/fd", DIR, 1), None, "it is gone");
    assert_eq!(send("/proc/self/fd", DIR), ENOENT.neg());
    assert_eq!(sv.open_files(), 0);
}

/// `/1` and in it `text`, a file of [`BIG`] bytes made in pieces, and `shut`, the same behind a gate; all while `up`. `/1/in` is behind the
/// gate, `same` in it names that rule as its own, `other` has the gate but does not say so.
#[derive(Clone)]
struct Files { at: u8, up: Arc<AtomicBool>, gate: Gate }
const BIG: usize = 10_000;
fn piece(c: &mut fscore::synth::SeqCur, o: &mut Vec<u8>) -> R<bool> {
    let from = c.pos as usize;
    let to = (from + 3000).min(BIG);
    o.extend((from..to).map(|i| (i % 251) as u8));
    c.pos = to as u64;
    Ok(to < BIG)
}
impl DirProvider for Files {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        if !self.up.load(SeqCst) { return None; }
        let next: fscore::synth::SeqNext = Arc::new(|c: &mut _, o: &mut _, _: &Cx, _| piece(c, o));
        match (self.at, name) {
            (0, n) if n.iter().all(u8::is_ascii_digit) => Some(Spec::dir_with(Arc::new(Files { at: 1, ..self.clone() })).with_mode(0o555)),
            (1, b"text") => Some(Spec::seq(next).with_mode(0o444)),
            (1, b"shut") => Some(Spec::seq(next).with_mode(0o444).gated(self.gate.clone())),
            (1, b"in") => Some(Spec::dir_with(Arc::new(Files { at: 2, ..self.clone() })).with_mode(0o555).gated(self.gate.clone())),
            (2, b"same") => Some(Spec::seq(next).with_mode(0o444).gated(self.gate.clone()).gate_of_dir()),
            (2, b"other") => Some(Spec::seq(next).with_mode(0o444).gated(self.gate.clone())),
            _ => None,
        }
    }
    fn fresh(&self, name: &[u8], _: u64, _: u32, _: u32) -> Option<bool> { Some(self.lookup(name).is_some()) }
    fn entry(&self, i: usize) -> Option<(Vec<u8>, Spec)> {
        let n: &[u8] = [&[&b"1"[..]][..], &[b"text", b"shut", b"in"], &[b"same", b"other"]][self.at as usize].get(i)?;
        Some((n.to_vec(), self.lookup(n)?))
    }
}

#[test]
fn a_file_behind_a_link_opens_from_memory_and_reads_the_same() {
    let (up, may) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicBool::new(true)));
    let m = may.clone();
    let gate: Gate = Arc::new(move |_, _| if m.load(SeqCst) { Ok(1) } else { Err(EACCES) });
    let s = Synth::new("proc");
    s.set_memo_key(|| Some(1));
    s.add_path("p", Spec::dir_with(Arc::new(Files { at: 0, up: up.clone(), gate })).with_mode(0o555)).unwrap();
    s.add(ROOT, b"self", Spec::link(b"p/1")).unwrap();
    s.add(ROOT, b"me", Spec::link(b"p")).unwrap();
    let sv = Serve::new(s.clone(), "/proc");
    sv.canon.store(true, SeqCst);
    sv.walk_memo_ns.store(1 << 40, SeqCst);
    sv.set_direct_open(true);
    let h = H { creds: AtomicU32::new(0), watch: AtomicBool::new(false), now: AtomicU64::new(0) };
    let send = |path: &str, fl: u64| {
        let p = path.as_bytes().to_vec();
        let mut m = Message::empty();
        m.tag = VFS_OPEN;
        for (i, x) in [&p as *const Vec<u8> as u64, fl].into_iter().enumerate() { m.data[i * 8..i * 8 + 8].copy_from_slice(&x.to_le_bytes()); }
        let v = i64::from_le_bytes(sv.handle(&h, &m, 1).data[0..8].try_into().unwrap());
        if v >= 0 { sv.close_direct(v as u64); 0 } else { v }
    };
    let memo = |path: &str, fl: u64| sv.open_dir_memo(&h, path.as_bytes(), fl, 1).map(|(v, e)| {
        if v >= 0 { assert_eq!(e.name(), path.replace("self", "p/1").replace("/me/", "/p/").as_bytes()); sv.close_direct(v as u64); 0 } else { v }
    });
    const DIR: u64 = 0o200000;
    for path in ["/proc/self/text", "/proc/self/shut"] {
        assert_eq!(memo(path, 0), None, "{path}: never opened");
        for _ in 0..2 { assert_eq!(send(path, 0), 0); }
        assert_eq!(memo(path, 0), Some(0), "{path}");
        assert_eq!(memo(path, DIR), None, "{path}: O_DIRECTORY goes the general way");
        assert_eq!(send(path, DIR), ENOTDIR.neg(), "{path}");
        for fl in [1, 2, 0o1000, 0o10000000] { assert_eq!(memo(path, fl), None, "{path}: flags {fl:o}"); }
    }
    for path in ["/proc/me/1/in/same", "/proc/me/1/in/other"] { for _ in 0..2 { assert_eq!(send(path, 0), 0); } }
    assert_eq!(memo("/proc/me/1/in/same", 0), Some(0), "its gate stands for that of its directory");
    assert_eq!(memo("/proc/me/1/in/other", 0), None, "the gate of the directory was not asked");
    may.store(false, SeqCst);
    for path in ["/proc/self/shut", "/proc/me/1/in/same"] { assert_eq!(memo(path, 0), Some(EACCES.neg()), "{path}: the gate is asked every time"); }
    may.store(true, SeqCst);
    // Without a link and not by number, the walk memory serves the file: no slot here.
    for _ in 0..3 { assert_eq!(send("/proc/p/1/text", 0), 0); }
    assert_eq!(memo("/proc/p/1/text", 0), None);
    // More handles than spare read states, each at its own place, over and over: no text of another handle, every offset right.
    let ino = [&b"p"[..], b"1", b"text"].iter().fold(Ino(ROOT), |d, n| s.lookup(d, n, &Cx::root()).unwrap().ino);
    for round in 0..3 {
        let fhs: Vec<Fh> = (0..7).map(|_| s.open(ino, 0, &Cx::root()).unwrap().0).collect();
        for (off, len) in [(0, 100), (100, 5000), (9000, 4000), (BIG, 10), (4095, 2), (0, 4096)] {
            for (k, fh) in fhs.iter().enumerate() {
                let (off, mut b) = (off + k, vec![0u8; len]);
                let n = s.read_direct(ino, *fh, off as u64, &mut b).unwrap();
                assert_eq!(n, len.min(BIG.saturating_sub(off)), "round {round}, {off}+{len}");
                assert!(b[..n].iter().enumerate().all(|(i, x)| *x == ((off + i) % 251) as u8), "round {round}, {off}+{len}");
            }
        }
        for fh in fhs { s.release(ino, fh); }
    }
    // Closed to others: the file itself.
    s.setattr(ino, &SetAttr { mask: sa::MODE, mode: 0o400, ..Default::default() }, &Cx::root()).unwrap();
    assert_eq!(send("/proc/self/text", 0), 0);
    assert_eq!(memo("/proc/self/text", 0), None, "chmod of the file");
    up.store(false, SeqCst);
    for path in ["/proc/self/shut", "/proc/me/1/in/same"] { assert_eq!(memo(path, 0), None, "{path}: it is gone"); }
    assert_eq!(send("/proc/self/shut", 0), ENOENT.neg());
    assert_eq!(sv.open_files(), 0);
}

#[test]
fn a_file_by_number_opens_from_memory_once_it_was_opened_again() {
    static NOW: AtomicU64 = AtomicU64::new(1);
    let (up, may) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicBool::new(true)));
    let m = may.clone();
    let gate: Gate = Arc::new(move |_, _| if m.load(SeqCst) { Ok(1) } else { Err(EACCES) });
    let s = Synth::new("proc");
    s.set_memo_key(|| Some(NOW.load(SeqCst)));
    s.add_path("sys", Spec::dir_with(Arc::new(Files { at: 1, up: up.clone(), gate: gate.clone() })).with_mode(0o555)).unwrap();
    s.set_provider(ROOT, Arc::new(Files { at: 0, up: up.clone(), gate })).unwrap();
    let sv = Serve::new(s.clone(), "/proc");
    sv.canon.store(true, SeqCst);
    sv.walk_memo_ns.store(1 << 40, SeqCst);
    sv.set_direct_open(true);
    let h = H { creds: AtomicU32::new(0), watch: AtomicBool::new(false), now: AtomicU64::new(0) };
    let send = |path: &str| {
        let p = path.as_bytes().to_vec();
        let mut m = Message::empty();
        m.tag = VFS_OPEN;
        m.data[..8].copy_from_slice(&(&p as *const Vec<u8> as u64).to_le_bytes());
        let v = i64::from_le_bytes(sv.handle(&h, &m, 1).data[0..8].try_into().unwrap());
        if v >= 0 { sv.close_direct(v as u64); 0 } else { v }
    };
    let memo = |path: &str| sv.open_dir_memo(&h, path.as_bytes(), 0, 1).map(|(v, e)| {
        if v >= 0 { assert_eq!(e.name(), path.as_bytes()); sv.close_direct(v as u64); 0 } else { v }
    });
    // The first walks fill the caches of names, which moves the count that a remembered walk is checked against.
    for p in ["/proc/7/text", "/proc/7/shut", "/proc/8/text", "/proc/sys/text"] { send(p); }
    NOW.store(2, SeqCst);
    // A message, then opens that the remembered walk answers.
    let opens = |path: &str| {
        assert_eq!(send(path), 0);
        assert_eq!(memo(path), None, "{path}: one open does not take a slot");
        (1..=5).find(|_| { if let Some(v) = sv.open_direct(&h, path.as_bytes(), 0, 1) { assert!(v >= 0); sv.close_direct(v as u64); } memo(path).is_some() })
    };
    assert_eq!(opens("/proc/7/text"), Some(1));
    assert_eq!(memo("/proc/7/text"), Some(0));
    assert_eq!(opens("/proc/sys/text"), None, "not a process");
    assert!(opens("/proc/7/shut").is_some());
    may.store(false, SeqCst);
    assert_eq!(memo("/proc/7/shut"), Some(EACCES.neg()), "the gate is asked every time");
    assert_eq!(memo("/proc/8/shut"), None);
    may.store(true, SeqCst);
    NOW.store(3, SeqCst);
    assert_eq!(memo("/proc/7/text"), None, "something ended or changed");
    up.store(false, SeqCst);
    assert_eq!(send("/proc/7/text"), ENOENT.neg());
    assert_eq!(memo("/proc/7/text"), None);
    assert_eq!(sv.open_files(), 0);
}

/// A program that opens the same path of a process by its number over and over, in the order the kernel asks: how many opens each way
/// answers, with the lifetime of a remembered walk that /proc has.
#[test]
fn a_path_by_number_opened_over_and_over_is_answered_from_memory() {
    static NOW: AtomicU64 = AtomicU64::new(1);
    let up = Arc::new(AtomicBool::new(true));
    let gate: Gate = Arc::new(|_, _| Ok(1));
    let s = Synth::new("proc");
    s.set_memo_key(|| Some(NOW.load(SeqCst)));
    s.set_provider(ROOT, Arc::new(Files { at: 0, up: up.clone(), gate })).unwrap();
    let sv = Serve::new(s.clone(), "/proc");
    sv.canon.store(true, SeqCst);
    sv.walk_memo_ns.store(20_000_000, SeqCst);
    sv.set_direct_open(true);
    let h = H { creds: AtomicU32::new(0), watch: AtomicBool::new(false), now: AtomicU64::new(0) };
    // 0: the open memory, 1: the walk memory, 2: a message.
    let open = |path: &str, fl: u64| -> (usize, i64) {
        h.now.fetch_add(15_000, SeqCst);
        let (way, v) = if let Some((v, e)) = sv.open_dir_memo(&h, path.as_bytes(), fl, 1) { assert_eq!(e.name(), path.as_bytes()); (0, v) }
            else if let Some(v) = sv.open_direct(&h, path.as_bytes(), fl, 1) { (1, v) }
            else {
                let p = path.as_bytes().to_vec();
                let mut m = Message::empty();
                m.tag = VFS_OPEN;
                for (i, x) in [&p as *const Vec<u8> as u64, fl].into_iter().enumerate() { m.data[i * 8..i * 8 + 8].copy_from_slice(&x.to_le_bytes()); }
                (2, i64::from_le_bytes(sv.handle(&h, &m, 1).data[0..8].try_into().unwrap()))
            };
        if v >= 0 { sv.close_direct(v as u64); }
        (way, v.min(0))
    };
    for (path, fl) in [("/proc/7/text", 0), ("/proc/7", 0o200000)] {
        let mut n = [0; 3];
        for _ in 0..20_000 { let (way, v) = open(path, fl); assert_eq!(v, 0); n[way] += 1; }
        println!("{path}: memory {} walk {} message {}", n[0], n[1], n[2]);
        assert!(n[0] > 19_000, "{path}: {n:?}");
        // A program that looks at every process once takes no slot from it.
        for i in 100..400 { for (p, fl) in [(format!("/proc/{i}"), 0o200000), (format!("/proc/{i}/text"), 0)] { assert_ne!(open(&p, fl).0, 0); } }
        // (Another directory may have taken the place of its stamp: then one walk, and what was remembered counts again.)
        if fl != 0 { open(path, fl); }
        assert_eq!(open(path, fl), (0, 0), "{path}: after a look at every process");
        // The key moves when a task ends or rights change: what was remembered under the old one, by either memory, takes no slot.
        assert_ne!(open("/proc/7/shut", 0).0, 0);
        NOW.fetch_add(1, SeqCst);
        assert_ne!(open(path, fl).0, 0, "{path}: another key");
        open("/proc/7/shut", 0);
        assert!(sv.open_dir_memo(&h, b"/proc/7/shut", 0, 1).is_none(), "walked under the old key");
    }
    // The process ends. (The walks remembered under the old key serve until their time is up.)
    h.now.fetch_add(20_000_000, SeqCst);
    for (path, fl) in [("/proc/7/text", 0), ("/proc/7", 0o200000)] {
        for _ in 0..3 { open(path, fl); }
        assert_eq!(open(path, fl), (0, 0));
    }
    up.store(false, SeqCst);
    NOW.fetch_add(1, SeqCst);
    for (path, fl) in [("/proc/7/text", 0), ("/proc/7", 0o200000)] { assert_eq!(open(path, fl).1, ENOENT.neg(), "{path}: it is gone"); }
    assert_eq!(sv.open_files(), 0);
}
