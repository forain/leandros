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
struct H { creds: AtomicU32, watch: AtomicBool }
impl Host for H {
    fn cred(&self, _: u32) -> xattr::Cred { self.creds.fetch_add(1, SeqCst); xattr::Cred::ROOT }
    fn cstr<'a>(&self, p: u64) -> &'a [u8] { unsafe { &*(p as *const Vec<u8>) } }
    fn put(&self, _: u64, _: &[u8]) -> bool { true }
    fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
    fn write_statfs(&self, _: u64, _: &StatFs) {}
    fn now_ns(&self) -> u64 { 0 }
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
    let h = H { creds: AtomicU32::new(0), watch: AtomicBool::new(false) };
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
