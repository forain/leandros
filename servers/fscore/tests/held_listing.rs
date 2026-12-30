//! A directory of numbers (the descriptors of a process), and one with a key for its listing, that is held open and listed again and again: the open file gives the listing it
//! holds, without the provider, only while that is what a new one would say. One test alone in its file, as in `number_listing.rs`.
use fscore::serve::{Host, Serve};
use fscore::proto::*;
use fscore::synth::{DirEnt, DirProvider, Spec, Synth, Watch, NUMBERS_FULL};
use fscore::*;
use ipc::Message;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

/// The memory of the reader: its address 0 is the first byte.
struct H { mem: Mutex<Vec<u8>>, fail: AtomicBool, path: &'static [u8] }
impl Host for H {
    fn cred(&self, _: u32) -> xattr::Cred { xattr::Cred::ROOT }
    fn cstr<'a>(&self, _: u64) -> &'a [u8] { self.path }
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
struct Fds { open: Mutex<BTreeSet<usize>>, dirs: Mutex<BTreeSet<usize>>, tok: AtomicU64, gen: Arc<AtomicU64>, asked: AtomicU64 }
impl Fds {
    fn edit(&self, f: impl FnOnce(&mut BTreeSet<usize>)) { let mut o = self.open.lock().unwrap(); f(&mut o); self.gen.fetch_add(1, SeqCst); }
}
/// The state of the tasks; 0: a listing depends on the reader.
static KEY: AtomicU64 = AtomicU64::new(1);
fn key() -> Option<u64> { Some(KEY.load(SeqCst)).filter(|&k| k != 0) }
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
    fn watch(&self) -> Option<Watch> { Some(Watch { at: key()?, seen: self.0.gen.load(SeqCst), gen: Some(self.0.gen.clone()), key }) }
    fn numbers(&self, cursor: u64, out: &mut [usize; 64]) -> Option<usize> {
        self.0.asked.fetch_add(1, SeqCst);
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

/// The same numbers as names: the listing is kept with the directory while [`KEY`] stands.
struct NameDir(Arc<Fds>);
impl DirProvider for NameDir {
    fn lookup(&self, name: &[u8]) -> Option<Spec> { FdDir(self.0.clone()).lookup(name) }
    fn entry(&self, i: usize) -> Option<(Vec<u8>, Spec)> { FdDir(self.0.clone()).entry(i) }
    fn listing_key(&self) -> Option<u64> { self.0.asked.fetch_add(1, SeqCst); key() }
    fn listing_now(&self) -> Option<fn() -> Option<u64>> { Some(key) }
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
    /// lseek(fd, 0, SEEK_SET)
    fn rewind(&self, fd: usize) { self.seek(fd, 0); }
    fn seek(&self, fd: usize, to: u64) {
        let mut m = Message::empty();
        m.tag = VFS_LSEEK;
        m.data[0..8].copy_from_slice(&(fd as u64).to_le_bytes());
        m.data[8..16].copy_from_slice(&to.to_le_bytes());
        assert_eq!(i64::from_le_bytes(self.sv.handle(&self.h, &m, 1).data[0..8].try_into().unwrap()), to as i64);
    }
    /// The listing from the start to the end, and how often the provider was asked for it.
    fn again(&self, fd: usize, size: usize) -> (List, u64) {
        let (n, mut all) = (self.f.asked.load(SeqCst), vec![]);
        self.rewind(fd);
        loop {
            let l = self.read(fd, size).unwrap();
            if l.is_empty() { return (all, self.f.asked.load(SeqCst) - n); }
            all.extend(l);
        }
    }
    /// It is listed right each time, and soon without the provider.
    fn settles(&self, fd: usize) {
        for _ in 0..4 { self.check(&self.again(fd, 4096).0); }
        let (l, asked) = self.again(fd, 4096);
        self.check(&l);
        assert_eq!(asked, 0);
    }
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
fn a_held_listing_says_what_a_new_one_would() {
    let f = Arc::new(Fds::default());
    f.edit(|o| o.extend([0, 1, 2, 7, 10]));
    let fs = Synth::new("proc");
    let dir = Ino(fs.add_path("fd", Spec::dir_with(Arc::new(FdDir(f.clone())))).unwrap());
    let sv = Serve::new(fs.clone(), "/");
    sv.set_direct_open(true);
    let h = H { mem: Mutex::new(vec![0; 8192]), fail: AtomicBool::new(false), path: b"/fd" };
    let t = T { fs, dir, sv, h, f };
    let fd = t.open();
    t.settles(fd);
    // A number comes, goes, or both; also behind the part that was read, where the end was seen already.
    t.f.edit(|o| { o.insert(3); });
    t.settles(fd);
    t.f.edit(|o| { o.remove(&1); });
    t.settles(fd);
    t.f.edit(|o| { o.remove(&2); o.insert(4); });
    t.settles(fd);
    assert_eq!(t.read(fd, 4096).unwrap(), []);
    t.f.edit(|o| { o.insert(12); });
    assert_eq!(t.read(fd, 4096).unwrap().iter().map(|e| e.0).collect::<Vec<_>>(), [12]);
    t.settles(fd);
    // The tasks changed, and then a listing that depends on the reader: the provider is asked each time.
    KEY.store(2, SeqCst);
    assert_ne!(t.again(fd, 4096).1, 0);
    t.settles(fd);
    KEY.store(0, SeqCst);
    for _ in 0..4 { let (l, asked) = t.again(fd, 4096); t.check(&l); assert_ne!(asked, 0); }
    KEY.store(3, SeqCst);
    t.settles(fd);
    // Too small a buffer for all of it, one for nothing, and a reader without memory. What is held stays right.
    for size in [24, 48, 100, 4096] { t.check(&t.again(fd, size).0); }
    t.settles(fd);
    t.rewind(fd);
    assert_eq!(t.read(fd, 8), Err(-22));
    t.h.fail.store(true, SeqCst);
    assert_eq!(t.read(fd, 4096), Err(-14));
    t.h.fail.store(false, SeqCst);
    t.check(&t.read(fd, 4096).unwrap());
    // From the middle: a cookie that a reader was given.
    t.rewind(fd);
    let part = t.read(fd, 48).unwrap();
    let mut whole = part.clone();
    whole.extend(t.read(fd, 4096).unwrap());
    t.check(&whole);
    // Another object under the same number, without a word from the numbers: another inode number.
    t.f.dirs.lock().unwrap().insert(7);
    t.fs.lookup(t.dir, b"7", &Cx::root()).unwrap();
    t.settles(fd);
    t.f.tok.store(5, SeqCst);
    t.fs.lookup(t.dir, b"7", &Cx::root()).unwrap();
    t.settles(fd);
    // A second open file holds its own; one that is listed once asks as before.
    let two = t.open();
    assert_ne!(t.again(two, 4096).1, 0);
    t.settles(two);
    t.settles(fd);
    // More than one batch is never held.
    t.f.edit(|o| o.extend(20..200));
    for size in [100, 4096, 8192] { for _ in 0..3 { let (l, asked) = t.again(fd, size); t.check(&l); assert_ne!(asked, 0); } }
    names(t.fs);
}

fn names(fs: Arc<Synth>) {
    let f = Arc::new(Fds::default());
    f.edit(|o| o.extend([0, 1, 2, 7]));
    let dir = Ino(fs.add_path("ns", Spec::dir_with(Arc::new(NameDir(f.clone())))).unwrap());
    let sv = Serve::new(fs.clone(), "/");
    sv.set_direct_open(true);
    let t = T { fs, dir, sv, h: H { mem: Mutex::new(vec![0; 8192]), fail: AtomicBool::new(false), path: b"/ns" }, f };
    let fd = t.open();
    t.settles(fd);
    // Other names come with another key, also behind the end that was read already.
    t.f.edit(|o| { o.remove(&1); o.insert(9); });
    KEY.fetch_add(1, SeqCst);
    t.settles(fd);
    // Read in parts, and without memory: the next read gives all of it.
    for size in [24, 48, 4096] { t.check(&t.again(fd, size).0); }
    t.rewind(fd);
    t.h.fail.store(true, SeqCst);
    assert_eq!(t.read(fd, 4096), Err(-14));
    t.h.fail.store(false, SeqCst);
    t.check(&t.read(fd, 4096).unwrap());
    // No key: the reader is asked for. A long listing is not held.
    let k = KEY.swap(0, SeqCst);
    for _ in 0..4 { let (l, asked) = t.again(fd, 4096); t.check(&l); assert_ne!(asked, 0); }
    KEY.store(k + 1, SeqCst);
    t.settles(fd);
    t.f.edit(|o| o.extend(20..250));
    KEY.fetch_add(1, SeqCst);
    for _ in 0..4 { let (l, asked) = t.again(fd, 8192); t.check(&l); assert_ne!(asked, 0); }
}
