//! A directory of numbers (the descriptors of a process) that is listed again and again: what is kept from the listing before is given
//! only while it is what a new listing would say. One test alone in its file: a node retired in another tree of the program also ends
//! the use of what is kept, which the counts below would see.
use fscore::serve::{Host, Serve};
use fscore::proto::*;
use fscore::synth::{DirEnt, DirProvider, Spec, Synth, NUMBERS_FULL};
use fscore::*;
use ipc::Message;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

/// The memory of the reader: its address 0 is the first byte.
struct H { mem: Mutex<Vec<u8>>, fail: AtomicBool }
impl Host for H {
    fn cred(&self, _: u32) -> xattr::Cred { xattr::Cred::ROOT }
    fn cstr<'a>(&self, _: u64) -> &'a [u8] { b"/fd" }
    fn put(&self, at: u64, b: &[u8]) -> bool {
        if self.fail.load(SeqCst) { return false; }
        self.mem.lock().unwrap()[at as usize..at as usize + b.len()].copy_from_slice(b);
        true
    }
    fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
    fn write_statfs(&self, _: u64, _: &StatFs) {}
    fn now_ns(&self) -> u64 { 0 }
    fn strict_links(&self) -> bool { false }
    fn redirect(&self, _: &[u8], _: &[u8]) {}
}

/// The open numbers; those in `dirs` are directories, whose identity is `tok`.
#[derive(Default)]
struct Fds { open: Mutex<BTreeSet<usize>>, dirs: Mutex<BTreeSet<usize>>, tok: AtomicU64 }
struct FdDir(Arc<Fds>);
fn num(name: &[u8]) -> Option<usize> { std::str::from_utf8(name).ok()?.parse().ok() }
impl DirProvider for FdDir {
    fn per_caller(&self) -> bool { true }
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        let n = num(name)?;
        if !self.0.open.lock().unwrap().contains(&n) { return None; }
        Some(if self.0.dirs.lock().unwrap().contains(&n) { Spec::dir(0o555) } else { Spec::text("x") }.per_caller())
    }
    fn entry(&self, i: usize) -> Option<(Vec<u8>, Spec)> {
        let n = self.0.open.lock().unwrap().iter().nth(i)?.to_string().into_bytes();
        let s = self.lookup(&n)?;
        Some((n, s))
    }
    fn token(&self, name: &[u8]) -> u64 { if num(name).is_some_and(|n| self.0.dirs.lock().unwrap().contains(&n)) { self.0.tok.load(SeqCst) } else { 0 } }
    fn full_batches(&self) -> bool { true }
    fn numbers(&self, cursor: u64, out: &mut [usize; 64]) -> Option<usize> {
        let o = self.0.open.lock().unwrap();
        Some(out[..NUMBERS_FULL].iter_mut().zip(o.range(cursor as usize..)).map(|(o, n)| *o = *n).count())
    }
    fn dir_ents(&self, cursor: u64, max: usize, _: &dyn Fn(&[u8]) -> Option<u64>, out: &mut Vec<DirEnt>) {
        let o: Vec<usize> = self.0.open.lock().unwrap().range(cursor as usize..).take(max).copied().collect();
        for n in o {
            let name = n.to_string().into_bytes();
            out.push(DirEnt { next: n as u64 + 1, spec: self.lookup(&name), tok: self.token(&name), name: name.into(), ino: 0 });
        }
    }
}

/// Takes ready records, and says whether it was given any.
struct Ready(bool);
impl DirSink for Ready {
    fn push(&mut self, _: &[u8], _: Ino, _: DirKind, _: u64, _: Option<Entry>) -> bool { true }
    fn blob(&mut self, _: &[u8], _: u64) -> bool { self.0 = true; true }
}

type List = Vec<(usize, u64, u8)>;
struct T { fs: Arc<Synth>, dir: Ino, sv: Arc<Serve>, h: H, f: Arc<Fds> }
impl T {
    fn open(&self) -> usize {
        let mut m = Message::empty();
        m.tag = VFS_OPEN;
        m.data[8..16].copy_from_slice(&0o200000u64.to_le_bytes()); // O_DIRECTORY
        let fd = i64::from_le_bytes(self.sv.handle(&self.h, &m, 1).data[0..8].try_into().unwrap());
        assert!(fd >= 0, "open: {fd}");
        fd as usize
    }
    fn read(&self, fd: usize, size: usize) -> Result<List, i64> {
        let n = self.sv.getdents_direct(&self.h, fd, 0, size).unwrap();
        if n < 0 { return Err(n); }
        let (m, mut at, mut l) = (self.h.mem.lock().unwrap(), 0, vec![]);
        while at < n as usize {
            let e = &m[at..];
            let len = u16::from_le_bytes(e[16..18].try_into().unwrap()) as usize;
            let name = e[19..len].split(|&b| b == 0).next().unwrap();
            if name[0] != b'.' { l.push((num(name).unwrap(), u64::from_le_bytes(e[..8].try_into().unwrap()), e[18])); }
            at += len;
        }
        assert_eq!(at, n as usize);
        Ok(l)
    }
    /// A whole listing, `size` bytes at a time.
    fn list(&self, size: usize) -> List {
        let (fd, mut all) = (self.open(), vec![]);
        loop {
            let l = self.read(fd, size).unwrap();
            if l.is_empty() { return all; }
            all.extend(l);
        }
    }
    /// Is a listing kept that would be given now?
    fn kept(&self) -> bool { let mut r = Ready(false); self.fs.readdir(self.dir, 0, false, &mut r).unwrap(); r.0 }
    /// What the listing has to say: the numbers open now, each as a lookup finds it.
    fn check(&self, l: &List) {
        assert_eq!(l.iter().map(|e| e.0).collect::<Vec<_>>(), self.f.open.lock().unwrap().iter().copied().collect::<Vec<_>>());
        for (n, ino, kind) in l {
            let e = self.fs.lookup(self.dir, n.to_string().as_bytes(), &Cx::root()).unwrap();
            assert_eq!((e.ino.0, DirKind::from_mode(e.attr.mode) as u8), (*ino, *kind), "{n}");
        }
    }
}

#[test]
fn a_kept_listing_says_what_a_new_one_would() {
    let f = Arc::new(Fds::default());
    f.open.lock().unwrap().extend([0, 1, 2, 7, 10]);
    let fs = Synth::new("proc");
    let dir = Ino(fs.add_path("fd", Spec::dir_with(Arc::new(FdDir(f.clone())))).unwrap());
    let sv = Serve::new(fs.clone(), "/");
    sv.set_direct_open(true);
    let h = H { mem: Mutex::new(vec![0; 8192]), fail: AtomicBool::new(false) };
    let t = T { fs, dir, sv, h, f };
    for _ in 0..4 { t.check(&t.list(4096)); }
    assert!(t.kept());
    // Too small a buffer for all, but not for one: the same in pieces, with and without a listing that is kept.
    for size in [24, 48, 100, 4096] { t.check(&t.list(size)); }
    // The reader's memory is not there: nothing was read, and the next read gives all.
    let fd = t.open();
    assert_eq!(t.read(fd, 8), Err(-22));
    t.h.fail.store(true, SeqCst);
    assert_eq!(t.read(fd, 4096), Err(-14));
    t.h.fail.store(false, SeqCst);
    t.check(&t.read(fd, 4096).unwrap());
    // Numbers come and go, also between two reads with one descriptor.
    t.f.open.lock().unwrap().extend([3, 11]);
    assert_eq!(t.read(fd, 4096).unwrap().iter().map(|e| e.0).collect::<Vec<_>>(), [11]);
    t.check(&t.list(4096));
    t.f.open.lock().unwrap().remove(&1);
    assert!(!t.kept() && t.kept());
    for _ in 0..3 { t.check(&t.list(4096)); }
    // One that was found gone and came back, and one that became another kind of file.
    let seven = t.fs.lookup(t.dir, b"7", &Cx::root()).unwrap().ino;
    t.f.open.lock().unwrap().remove(&7);
    assert!(t.fs.getattr(seven).is_err());
    t.f.open.lock().unwrap().insert(7);
    t.fs.lookup(t.dir, b"7", &Cx::root()).unwrap();
    assert!(!t.kept() && t.kept());
    for _ in 0..3 { t.check(&t.list(4096)); }
    t.f.dirs.lock().unwrap().insert(2);
    t.fs.lookup(t.dir, b"2", &Cx::root()).unwrap();
    let old = t.list(4096);
    t.check(&old);
    // The same number for another object (another token): another inode number, though the numbers are the same.
    t.f.tok.store(5, SeqCst);
    t.fs.lookup(t.dir, b"2", &Cx::root()).unwrap();
    assert!(!t.kept());
    let new = t.list(4096);
    t.check(&new);
    assert_ne!(old.iter().find(|e| e.0 == 2), new.iter().find(|e| e.0 == 2));
    // More than one batch.
    t.f.open.lock().unwrap().extend(20..200);
    for size in [100, 4096, 8192] { t.check(&t.list(size)); }
}
