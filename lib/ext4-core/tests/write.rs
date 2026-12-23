//! The write side against e2fsck, which is the judge of every image here: images by mkfs.ext4, random operations next to a model, and power cuts at
//! any point of the write sequence. After a cut the volume is recovered twice, by our own replay and by e2fsck's, and both must be clean and
//! show a state the volume had between the last sync and the cut.
mod common;
use common::walk;
use ext4_core::fs::{Fs, Options, ROOT_INO};
use ext4_core::inode::Time;
use ext4_core::rw::{New, RwFs, Seg, Set};
use ext4_core::sb::Kind;
use ext4_core::{xattr, BlockDev, BlockDevMut, Error, Result};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;

#[derive(Clone)]
enum Io {
    Write(u64, Vec<u8>),
    Flush,
}
#[derive(Default)]
struct DiskIn {
    img: RefCell<Vec<u8>>,
    log: RefCell<Vec<Io>>,
    record: Cell<bool>,
    /// Writes until the device fails.
    fail: Cell<Option<u32>>,
}
#[derive(Clone)]
struct Disk(Rc<DiskIn>);
impl Disk {
    fn new(img: Vec<u8>) -> Disk { Disk(Rc::new(DiskIn { img: RefCell::new(img), ..Default::default() })) }
    fn image(&self) -> Vec<u8> { self.0.img.borrow().clone() }
}
impl BlockDev for Disk {
    fn len_bytes(&self) -> u64 { self.0.img.borrow().len() as u64 }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        buf.copy_from_slice(self.0.img.borrow().get(off as usize..off as usize + buf.len()).ok_or(Error::Io)?);
        Ok(())
    }
}
impl BlockDevMut for Disk {
    fn write_at(&self, off: u64, buf: &[u8]) -> Result<()> {
        if let Some(n) = self.0.fail.get() {
            if n == 0 { return Err(Error::Io); }
            self.0.fail.set(Some(n - 1));
        }
        self.0.img.borrow_mut().get_mut(off as usize..off as usize + buf.len()).ok_or(Error::Io)?.copy_from_slice(buf);
        if self.0.record.get() { self.0.log.borrow_mut().push(Io::Write(off, buf.to_vec())); }
        Ok(())
    }
    fn flush(&self) -> Result<()> {
        if self.0.record.get() { self.0.log.borrow_mut().push(Io::Flush); }
        Ok(())
    }
}

fn tools() -> bool {
    let ok = ["mkfs.ext4", "debugfs", "e2fsck"].iter().all(|t| Command::new(t).arg("-V").output().is_ok());
    if !ok {
        assert!(std::env::var_os("EXT4CORE_NEED_TOOLS").is_none(), "e2fsprogs missing");
        eprintln!("SKIP: e2fsprogs is not installed");
    }
    ok
}
fn tool(name: &str, args: &[&str]) -> (i32, String) {
    let o = Command::new(name).args(args).env("LC_ALL", "C").output().unwrap();
    (o.status.code().unwrap_or(99), String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr))
}
fn dir(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}
fn mkfs(d: &Path, size: &str, args: &[&str]) -> Vec<u8> {
    let p = d.join("mk");
    let _ = std::fs::remove_file(&p);
    let mut a = vec!["-q", "-F", "-E", "root_owner=0:0,lazy_itable_init=1"];
    a.extend_from_slice(args);
    a.extend([p.to_str().unwrap(), size]);
    let (c, t) = tool("mkfs.ext4", &a);
    assert_eq!(c, 0, "{t}");
    std::fs::read(&p).unwrap()
}
/// `e2fsck -fn` finds nothing at all.
#[track_caller]
fn clean(d: &Path, img: &[u8], what: &str) {
    let p = d.join("chk");
    std::fs::write(&p, img).unwrap();
    let (c, t) = tool("e2fsck", &["-fn", p.to_str().unwrap()]);
    // "could be shorter": advice about the shape of an extent tree, Linux leaves such trees too
    if c != 0 || t.lines().any(|l| l.contains("? no") && !l.contains("could be shorter") && !l.contains("could be narrower")) || t.contains("WARNING") || t.contains("skipping journal") {
        let keep = d.join("bad");
        std::fs::write(&keep, img).unwrap();
        panic!("{what}: e2fsck -fn says {c} ({}): {t}", keep.display());
    }
}
const T0: Time = Time { sec: 1_700_000_000, nsec: 5 };
fn open(d: &Disk) -> RwFs<Disk> { RwFs::open(d.clone(), T0).unwrap_or_else(|e| panic!("open: {e}")) }
fn reader(img: Vec<u8>) -> Fs<Disk> { Fs::open(Disk::new(img), Options { kind: Kind::Ext4, noload: false }).unwrap() }

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 >> 8
    }
    fn below(&mut self, n: u64) -> u64 { self.next() % n.max(1) }
}

#[derive(Clone, PartialEq, Debug)]
struct Obj {
    mode: u16,
    ino: u32,
    data: Rc<Vec<u8>>,
}
type Model = BTreeMap<String, Obj>;

fn reg(mode: u16) -> New<'static> { New { mode, uid: 7, gid: 70_000, rdev: (0, 0), target: b"", xattrs: &[] } }

/// What a kernel does for `write` and the write-back that follows.
fn write(v: &mut RwFs<Disk>, disk: &Disk, ino: u32, pos: u64, data: &[u8]) -> Result<usize> {
    let n = v.begin_write(ino, pos, data.len() as u64)?;
    v.end_write(ino, Some(pos + n))?;
    let bs = v.fs().sb.block_size() as u64;
    let (a, end) = (pos / bs * bs, pos + n);
    // whole blocks, zeros behind the end of the file: what the page cache holds
    let mut buf = vec![0u8; ((end - a) as usize).next_multiple_of(bs as usize)];
    read(v, disk, ino, a, &mut buf);
    buf[(pos - a) as usize..(end - a) as usize].copy_from_slice(&data[..n as usize]);
    let mut done = 0u64;
    while done < buf.len() as u64 {
        let mut seg = [Seg::default(); 4];
        let k = v.map(ino, a + done, buf.len() as u64 - done, true, &mut seg)?;
        assert!(k > 0, "no place for data");
        for s in &seg[..k] {
            disk.write_at(s.dev.unwrap(), &buf[done as usize..(done + s.len) as usize])?;
            done += s.len;
        }
    }
    v.wrote(ino, a, end)?;
    Ok(n as usize)
}
fn read(v: &RwFs<Disk>, disk: &Disk, ino: u32, off: u64, buf: &mut [u8]) {
    let mut done = 0u64;
    loop {
        let mut seg = [Seg::default(); 4];
        let k = v.map(ino, off + done, buf.len() as u64 - done, false, &mut seg).unwrap();
        if k == 0 { break; }
        for s in &seg[..k] {
            if let Some(p) = s.dev { disk.read_at(p, &mut buf[done as usize..(done + s.len) as usize]).unwrap(); }
            done += s.len;
        }
    }
}

struct World {
    v: RwFs<Disk>,
    disk: Disk,
    m: Model,
    /// Open files: inode, and its content once it has no name any more.
    open: Vec<u32>,
    r: Rng,
    n: u32,
    longest: usize,
}
fn parent(p: &str) -> &str { p.rsplit_once('/').unwrap().0 }
fn base(p: &str) -> &[u8] { p.rsplit_once('/').unwrap().1.as_bytes() }

impl World {
    fn new(img: Vec<u8>, seed: u64, longest: usize) -> World {
        let disk = Disk::new(img);
        let v = open(&disk);
        let mut m = Model::new();
        m.insert(String::new(), Obj { mode: 0o040755, ino: ROOT_INO, data: Rc::default() });
        World { v, disk, m, open: vec![], r: Rng(seed | 1), n: 0, longest }
    }
    fn pick(&mut self, f: impl Fn(&str, &Obj) -> bool) -> Option<String> {
        let c: Vec<&String> = self.m.iter().filter(|(k, o)| f(k, o)).map(|e| e.0).collect();
        if c.is_empty() { None } else { let i = self.r.below(c.len() as u64) as usize; Some(c[i].clone()) }
    }
    fn is_dir(o: &Obj) -> bool { o.mode & 0o170000 == 0o040000 }
    fn is_reg(o: &Obj) -> bool { o.mode & 0o170000 == 0o100000 }
    fn name(&mut self) -> String {
        let d = self.pick(|_, o| World::is_dir(o)).unwrap();
        self.n += 1;
        let pad = "x".repeat(self.r.below(40) as usize);
        format!("{d}/n{}{pad}", self.n)
    }
    fn set(&mut self, ino: u32, data: Vec<u8>) {
        let d = Rc::new(data);
        for o in self.m.values_mut().filter(|o| o.ino == ino) { o.data = d.clone(); }
    }
    /// One random operation on the volume and the model.
    fn step(&mut self) {
        self.v.set_caller(Time { sec: T0.sec + self.n as i64, nsec: 1 }, true);
        let full = |r: &Result<u32>| matches!(r, Err(Error::NoSpace));
        match self.r.below(100) {
            0..=24 => {
                let p = self.name();
                let d = self.m[parent(&p)].ino;
                let r = self.v.create(d, base(&p), &reg(0o100640));
                if full(&r) { return; }
                self.m.insert(p, Obj { mode: 0o100640, ino: r.unwrap(), data: Rc::default() });
            }
            25..=32 => {
                let p = self.name();
                let d = self.m[parent(&p)].ino;
                let r = self.v.create(d, base(&p), &reg(0o042755));
                if full(&r) { return; }
                self.m.insert(p, Obj { mode: 0o042755, ino: r.unwrap(), data: Rc::default() });
            }
            33..=36 => {
                let p = self.name();
                let t = "t".repeat(1 + self.r.below(200) as usize);
                let d = self.m[parent(&p)].ino;
                let r = self.v.create(d, base(&p), &New { target: t.as_bytes(), ..reg(0o120777) });
                if full(&r) { return; }
                self.m.insert(p, Obj { mode: 0o120777, ino: r.unwrap(), data: Rc::new(t.into_bytes()) });
            }
            37..=60 => {
                let Some(p) = self.pick(|_, o| World::is_reg(o)) else { return };
                let o = self.m[&p].clone();
                let old = o.data.len() as u64;
                let pos = match self.r.below(4) { 0 => old, 1 => self.r.below(old + 1), 2 => old + self.r.below(60_000), _ => 0 };
                let len = 1 + self.r.below(self.longest as u64) as usize;
                let c = self.r.next() as u8 | 1;
                let data: Vec<u8> = (0..len).map(|i| c.wrapping_add((i / 7) as u8) | 1).collect();
                let held = self.open.contains(&o.ino);
                if !held { self.v.get(o.ino).unwrap(); }
                let n = match write(&mut self.v, &self.disk, o.ino, pos, &data) { Err(Error::NoSpace) => 0, x => x.unwrap() };
                if !held { self.v.put_user(o.ino).unwrap(); }
                if n > 0 {
                    let mut d = (*o.data).clone();
                    d.resize(d.len().max(pos as usize + n), 0);
                    d[pos as usize..pos as usize + n].copy_from_slice(&data[..n]);
                    self.set(o.ino, d);
                }
            }
            61..=66 => {
                let Some(p) = self.pick(|_, o| World::is_reg(o)) else { return };
                let o = self.m[&p].clone();
                let size = if self.r.below(3) == 0 { o.data.len() as u64 + self.r.below(20_000) } else { self.r.below(o.data.len() as u64 + 1) };
                self.v.truncate(o.ino, size).unwrap();
                let mut d = (*o.data).clone();
                d.resize(size as usize, 0);
                self.set(o.ino, d);
            }
            67..=80 => {
                let Some(p) = self.pick(|k, o| !k.is_empty() && !World::is_dir(o)) else { return };
                let d = self.m[parent(&p)].ino;
                assert_eq!(self.v.unlink(d, base(&p), true), Err(Error::NotDir));
                assert_eq!(self.v.unlink(d, base(&p), false), Ok(self.m[&p].ino));
                self.m.remove(&p);
            }
            81..=83 => {
                let Some(p) = self.pick(|k, o| !k.is_empty() && World::is_dir(o)) else { return };
                let d = self.m[parent(&p)].ino;
                let empty = !self.m.keys().any(|k| parent_is(k, &p));
                let r = self.v.unlink(d, base(&p), true);
                if empty { r.unwrap(); self.m.remove(&p); } else { assert_eq!(r, Err(Error::NotEmpty)); }
            }
            84..=86 => {
                let Some(p) = self.pick(|_, o| !World::is_dir(o)) else { return };
                let q = self.name();
                let (o, d) = (self.m[&p].clone(), self.m[parent(&q)].ino);
                match self.v.link(o.ino, d, base(&q)) { Err(Error::NoSpace) => {} r => { r.unwrap(); self.m.insert(q, o); } }
            }
            87..=93 => self.rename(),
            94..=95 => {
                let Some(p) = self.pick(|k, _| !k.is_empty()) else { return };
                let ino = self.m[&p].ino;
                let perm = self.r.below(0o1000) as u16;
                if self.m[&p].mode & 0o170000 == 0o120000 { return; }
                self.v.set_attr(ino, &Set { mode: Some(perm), uid: Some(100_000), ..Set::default() }).unwrap();
                for o in self.m.values_mut().filter(|o| o.ino == ino) { o.mode = o.mode & 0o170000 | perm; }
            }
            96..=97 => {
                let Some(p) = self.pick(|k, _| !k.is_empty()) else { return };
                let val = vec![b'v'; self.r.below(600) as usize];
                let name = format!("a{}", self.r.below(4));
                let val = (self.r.below(3) > 0).then_some(&val[..]);
                match self.v.set_xattr(self.m[&p].ino, xattr::USER, name.as_bytes(), val, false, false) { Ok(()) | Err(Error::NoData | Error::NoSpace) => {} e => e.unwrap() }
            }
            _ => {
                if self.open.len() > 3 {
                    let i = self.r.below(self.open.len() as u64) as usize;
                    let ino = self.open.swap_remove(i);
                    self.v.put_user(ino).unwrap();
                } else if let Some(p) = self.pick(|_, o| World::is_reg(o)) {
                    let ino = self.m[&p].ino;
                    if !self.open.contains(&ino) { self.v.get(ino).unwrap(); self.open.push(ino); }
                }
            }
        }
    }
    fn rename(&mut self) {
        let Some(a) = self.pick(|k, _| !k.is_empty()) else { return };
        let b = if self.r.below(2) == 0 { self.name() } else { self.pick(|k, _| !k.is_empty()).unwrap() };
        let exchange = self.r.below(4) == 0;
        let (x, y) = (self.m[&a].clone(), self.m.get(&b).cloned());
        let r = self.v.rename(self.m[parent(&a)].ino, base(&a), self.m[parent(&b)].ino, base(&b), false, exchange);
        let inside = |p: &str, q: &str| q == p || q.starts_with(&format!("{p}/"));
        let busy = self.m.keys().any(|k| parent_is(k, &b));
        let want = match &y {
            None if exchange => Some(Error::NotFound),
            Some(y) if y.ino == x.ino => None,
            _ if World::is_dir(&x) && inside(&a, parent(&b)) || exchange && y.as_ref().is_some_and(World::is_dir) && inside(&b, parent(&a)) => Some(Error::Invalid),
            Some(y) if !exchange && World::is_dir(y) != World::is_dir(&x) => Some(if World::is_dir(y) { Error::IsDir } else { Error::NotDir }),
            Some(y) if !exchange && World::is_dir(y) && busy => Some(Error::NotEmpty),
            _ => None,
        };
        if r == Err(Error::NoSpace) { return; }
        assert_eq!(r.err(), want, "rename {a} -> {b} exchange {exchange}");
        if want.is_some() || y.as_ref().is_some_and(|y| y.ino == x.ino) { return; }
        let mut take = |p: &str| -> Vec<(String, Obj)> {
            let k: Vec<String> = self.m.keys().filter(|k| inside(p, k)).cloned().collect();
            k.into_iter().map(|k| (k[p.len()..].to_string(), self.m.remove(&k).unwrap())).collect()
        };
        let (ta, tb) = (take(&a), take(&b));
        for (s, o) in ta { self.m.insert(format!("{b}{s}"), o); }
        if exchange { for (s, o) in tb { self.m.insert(format!("{a}{s}"), o); } }
    }
    fn close(&mut self) {
        for i in std::mem::take(&mut self.open) { self.v.put_user(i).unwrap(); }
        self.v.close().unwrap();
    }
}
fn parent_is(k: &str, p: &str) -> bool { !k.is_empty() && parent(k) == p }

type Tree = BTreeMap<String, (u16, u64, Vec<u8>)>;
fn show(m: &Model) -> Tree {
    m.iter().filter(|e| !e.0.is_empty()).map(|(k, o)| (k.clone(), (o.mode, if World::is_dir(o) { 0 } else { o.data.len() as u64 }, (*o.data).clone()))).collect()
}
fn tree(img: Vec<u8>) -> Tree {
    let mut t = walk(&reader(img)).unwrap();
    t.retain(|k, _| k != "/lost+found");
    t
}

const SETS: [(&str, &str, &[&str]); 6] = [
    ("1k", "24M", &["-b", "1024", "-J", "size=1"]),
    ("4k", "40M", &["-b", "4096", "-J", "size=4"]),
    ("1k-32-uninit", "24M", &["-b", "1024", "-J", "size=1", "-O", "^metadata_csum,uninit_bg,^64bit"]),
    ("1k-nocsum", "24M", &["-b", "1024", "-J", "size=1", "-O", "^metadata_csum,^uninit_bg", "-I", "128"]),
    ("meta_bg", "40M", &["-b", "1024", "-J", "size=1", "-O", "meta_bg,^resize_inode"]),
    ("seed-2k", "40M", &["-b", "2048", "-J", "size=2", "-O", "metadata_csum_seed,^flex_bg,^orphan_file", "-U", "random"]),
];

#[test]
fn random_operations() {
    if !tools() { return; }
    let d = dir("w-random");
    for (i, (name, size, args)) in SETS.into_iter().enumerate() {
        let mut w = World::new(mkfs(&d, size, args), 77 + i as u64, 90_000);
        for round in 0..4 {
            for _ in 0..500 { w.step(); }
            if round % 2 == 0 { w.v.commit().unwrap(); }
            // what the running mount shows
            let mut now = walk(w.v.fs()).unwrap();
            now.retain(|k, _| k != "/lost+found");
            assert!(now == show(&w.m), "{name}: live tree differs in round {round}");
            w.close();
            let img = w.disk.image();
            clean(&d, &img, name);
            assert!(tree(img) == show(&w.m), "{name}: tree differs in round {round}");
            w.v = open(&w.disk);
        }
        // and the same through debugfs, which shares no code with us
        w.close();
        std::fs::write(d.join("img"), w.disk.image()).unwrap();
        let mut seen = 0;
        for (k, o) in w.m.iter().filter(|(_, o)| World::is_reg(o)).take(40) {
            let f = d.join("out");
            let (c, t) = tool("debugfs", &["-R", &format!("dump {k} {}", f.display()), d.join("img").to_str().unwrap()]);
            assert!(c == 0 && std::fs::read(&f).unwrap() == *o.data, "{name}: debugfs reads {k} differently: {t}");
            seen += 1;
        }
        assert!(seen > 5);
    }
}

/// The disk after a cut behind the first `k` requests: everything before the last flush, and of the later blocks a random part.
fn cut(start: &[u8], log: &[Io], k: usize, bs: usize, r: &mut Rng) -> Vec<u8> {
    let sync = log[..k].iter().rposition(|i| matches!(i, Io::Flush)).unwrap_or(0);
    let mut img = start.to_vec();
    let some = r.below(3); // none, all or a random part of what was not flushed
    for (n, i) in log[..k].iter().enumerate() {
        let Io::Write(off, b) = i else { continue };
        for (j, c) in b.chunks(bs).enumerate() {
            if n < sync || some == 1 || (some == 2 && r.below(2) == 0) {
                let o = *off as usize + j * bs;
                img[o..o + c.len()].copy_from_slice(c);
            }
        }
    }
    img
}

/// Is `t` the state `m`? File content may be that of any state in `all` (data does not go through the log), or zeros.
fn matches_state(t: &Tree, m: &Model, all: &[Model], bs: usize) -> bool {
    let want = show(m);
    t.len() == want.len() && t.iter().all(|(k, (mode, size, data))| {
        let Some(w) = want.get(k) else { return false };
        if (w.0, w.1) != (*mode, *size) { return false; }
        if w.2 == *data { return true; }
        let ino = m[k].ino;
        let vers: Vec<&Rc<Vec<u8>>> = all.iter().flat_map(|s| s.values().filter(|o| o.ino == ino)).map(|o| &o.data).collect();
        data.chunks(bs).enumerate().all(|(i, c)| {
            let at = i * bs;
            // zeros only where the state at the last sync had no data
            let zero_ok = all[0].values().find(|o| o.ino == ino).is_none_or(|o| o.data.len() < at + c.len());
            (zero_ok && c.iter().all(|x| *x == 0)) || vers.iter().any(|v| {
                let v = v.get(at..).unwrap_or(&[]);
                let n = v.len().min(c.len());
                v[..n] == c[..n] && c[n..].iter().all(|x| *x == 0)
            })
        })
    })
}

#[test]
fn power_cuts() {
    if !tools() { return; }
    let d = dir("w-cuts");
    let cuts: usize = std::env::var("EXT4CORE_CUTS").ok().and_then(|v| v.parse().ok()).unwrap_or(60);
    for (i, (name, size, args)) in SETS.into_iter().enumerate() {
        let mut w = World::new(mkfs(&d, size, args), 1234 + i as u64, 30_000);
        let bs = w.v.fs().sb.block_size();
        for _ in 0..200 { w.step(); }
        w.v.commit().unwrap();
        let start = w.disk.image();
        w.disk.0.record.set(true);
        // (requests so far, state, is it synced)
        let mut states = vec![(0usize, w.m.clone(), true)];
        for n in 0..260 {
            w.step();
            let sync = n % 23 == 22;
            // a write-back that reaches the disk before its commit belongs to the state after it
            states.push((w.disk.0.log.borrow().len(), w.m.clone(), false));
            if sync {
                w.v.commit().unwrap();
                states.push((w.disk.0.log.borrow().len(), w.m.clone(), true));
            }
        }
        w.close();
        let log = w.disk.0.log.borrow().clone();
        states.push((log.len(), w.m.clone(), true));
        let mut r = Rng(99 + i as u64);
        for c in 0..cuts {
            // the last requests are those of the unmount
            let k = if c < 12 { log.len() - c } else { r.below(log.len() as u64) as usize };
            let img = cut(&start, &log, k, bs, &mut r);
            let last = states.iter().rposition(|s| s.2 && s.0 <= k).unwrap();
            let next = states.iter().position(|s| s.0 >= k && s.0 > 0).unwrap_or(states.len() - 1).max(last);
            let window: Vec<Model> = states[last..=next].iter().map(|s| s.1.clone()).collect();
            let what = format!("{name}, cut {k} of {}", log.len());

            // our recovery, itself cut in the middle and started again
            let disk = Disk::new(img.clone());
            disk.0.record.set(true);
            open(&disk).close().unwrap_or_else(|e| panic!("{what}: {e}"));
            let ours = disk.image();
            clean(&d, &ours, &what);
            let t = tree(ours);
            if !window.iter().any(|m| matches_state(&t, m, &window, bs)) {
                std::fs::write(d.join("bad"), &img).unwrap();
                panic!("{what}: a state the volume never had (window {last}..={next})");
            }
            let l2 = disk.0.log.borrow().clone();
            let again = Disk::new(cut(&img, &l2, r.below(l2.len() as u64 + 1) as usize, bs, &mut r));
            open(&again).close().unwrap();
            clean(&d, &again.image(), &format!("{what}, second cut"));
            assert!(tree(again.image()) == t, "{what}: the second recovery differs");

            // e2fsck's recovery
            let p = d.join("fsck");
            std::fs::write(&p, &img).unwrap();
            let (code, out) = tool("e2fsck", &["-fy", p.to_str().unwrap()]);
            if code > 1 || out.contains("? yes") {
                std::fs::write(d.join("bad"), &img).unwrap();
                panic!("{what}: e2fsck had to repair ({code}): {out}");
            }
            let img = std::fs::read(&p).unwrap();
            clean(&d, &img, &what);
            assert!(tree(img) == t, "{what}: e2fsck's recovery differs from ours");
        }
    }
}

#[test]
fn full_volume_and_fragments() {
    if !tools() { return; }
    let d = dir("w-full");
    for (name, _, args) in [SETS[0], SETS[1]] {
        let disk = Disk::new(mkfs(&d, "12M", args));
        let mut v = open(&disk);
        let bs = v.fs().sb.block_size();
        // two files grow in turns, so that their extents cannot join: trees of more than one level
        let a = v.create(ROOT_INO, b"a", &reg(0o100600)).unwrap();
        let b = v.create(ROOT_INO, b"b", &reg(0o100600)).unwrap();
        for i in [a, b] { v.get(i).unwrap(); }
        let mut n = 0u64;
        let full = loop {
            // every second block stays a hole
            let r = write(&mut v, &disk, if n % 2 == 0 { a } else { b }, n / 2 * 2 * bs as u64, &vec![1 + (n % 250) as u8; bs]);
            match r { Ok(k) if k == bs => n += 1, r => break r }
        };
        assert!(matches!(full, Err(Error::NoSpace)), "{full:?}");
        assert!(n * bs as u64 > 4 << 20, "{name}: full after {n} blocks");
        v.commit().unwrap();
        let mut got = vec![0u8; bs];
        for i in 0..n {
            read(&v, &disk, if i % 2 == 0 { a } else { b }, i / 2 * 2 * bs as u64, &mut got);
            assert!(got.iter().all(|x| *x == 1 + (i % 250) as u8), "{name}: block {i}");
        }
        // unwritten blocks turn into data in the middle of a full volume
        v.unlink(ROOT_INO, b"b", false).unwrap();
        v.put_user(b).unwrap();
        v.fallocate(a, 0, n / 2 * bs as u64, false).unwrap();
        for i in (1..n / 2).step_by(3) { write(&mut v, &disk, a, i * bs as u64, &vec![0xEE; bs]).unwrap(); }
        v.commit().unwrap();
        let free = v.fs().counts(true).unwrap().free;
        v.truncate(a, 3 * bs as u64 + 5).unwrap();
        v.put_user(a).unwrap();
        v.commit().unwrap();
        assert!(v.fs().counts(true).unwrap().free > free + 1000);
        v.unlink(ROOT_INO, b"a", false).unwrap();
        v.close().unwrap();
        clean(&d, &disk.image(), name);
    }
}

#[test]
fn big_directories() {
    if !tools() { return; }
    let d = dir("w-dirs");
    for (name, _, args) in [SETS[0], SETS[1], SETS[3]] {
        let mut a = args.to_vec();
        a.extend(["-N", "9000"]);
        let disk = Disk::new(mkfs(&d, "40M", &a));
        let mut v = open(&disk);
        let dirs = v.create(ROOT_INO, b"dir", &reg(0o040755)).unwrap();
        let file = v.create(ROOT_INO, b"file", &reg(0o100600)).unwrap();
        // names of one inode, so that only the directory grows; long ones, for two index levels
        let nm = |i: u32| format!("{i}-{}", "ü".repeat(20 + i as usize % 60)).into_bytes();
        let count = if name == "4k" { 20_000 } else { 9_000 };
        for i in 0..count { v.link(file, dirs, &nm(i)).unwrap_or_else(|e| panic!("{name}: name {i}: {e}")); }
        assert_eq!(v.link(file, dirs, &nm(5)), Err(Error::Exists));
        v.commit().unwrap();
        let check = |v: &RwFs<Disk>, gone: &dyn Fn(u32) -> bool| {
            let dp = v.fs().inode(dirs).unwrap();
            for i in 0..count { assert_eq!(v.fs().lookup(&dp, &nm(i)), if gone(i) { Err(Error::NotFound) } else { Ok(file) }, "{name}: {i}"); }
        };
        check(&v, &|_| false);
        for i in (0..count).filter(|i| i % 3 != 0) { v.unlink(dirs, &nm(i), false).unwrap(); }
        for i in (0..count).filter(|i| i % 3 == 1) { v.link(file, dirs, &nm(i)).unwrap(); }
        check(&v, &|i| i % 3 == 2);
        // subdirectories: the link count and the group counters
        for i in 0..1500 { v.create(dirs, format!("s{i}").as_bytes(), &reg(0o040700)).unwrap(); }
        for i in 0..700 { v.unlink(dirs, format!("s{i}").as_bytes(), true).unwrap(); }
        assert_eq!(v.stat(dirs).unwrap().nlink, 802);
        v.close().unwrap();
        clean(&d, &disk.image(), name);
    }
}

#[test]
fn attributes_and_nodes() {
    if !tools() { return; }
    let d = dir("w-attr");
    let disk = Disk::new(mkfs(&d, "16M", SETS[0].2));
    let mut v = open(&disk);
    let acl = ext4_core::rw::acl_from_posix(&{
        let mut a = 2u32.to_le_bytes().to_vec();
        for (t, p, id) in [(1u16, 6u16, u32::MAX), (2, 4, 1000), (4, 4, u32::MAX), (0x10, 4, u32::MAX), (0x20, 0, u32::MAX)] {
            a.extend(t.to_le_bytes());
            a.extend(p.to_le_bytes());
            a.extend(id.to_le_bytes());
        }
        a
    }).unwrap();
    let f = v.create(ROOT_INO, b"f", &New { xattrs: &[(xattr::ACL_ACCESS, b"", &acl)], ..reg(0o100640) }).unwrap();
    let get = |v: &RwFs<Disk>, i: u32, idx: u8, n: &[u8]| {
        let ip = v.stat(i).unwrap();
        let x = v.fs().xattrs(&ip).unwrap().into_iter().find(|x| x.index == idx && x.name == n)?;
        Some(v.fs().xattr_value(&ip, &x).unwrap())
    };
    assert_eq!(get(&v, f, xattr::ACL_ACCESS, b""), Some(acl));
    for (n, len) in [("small", 5), ("empty", 0), ("large", 700), ("odd", 13)] { v.set_xattr(f, xattr::USER, n.as_bytes(), Some(&vec![b'q'; len]), true, false).unwrap(); }
    assert_eq!(v.set_xattr(f, xattr::USER, b"small", Some(b"x"), true, false), Err(Error::Exists));
    assert_eq!(v.set_xattr(f, xattr::USER, b"none", Some(b"x"), false, true), Err(Error::NoData));
    assert_eq!(v.set_xattr(f, xattr::USER, b"huge", Some(&[1; 2000]), false, false), Err(Error::NoSpace));
    v.set_xattr(f, xattr::USER, b"small", Some(b"other value"), false, true).unwrap();
    v.set_xattr(f, xattr::USER, b"odd", None, false, false).unwrap();
    assert_eq!(get(&v, f, xattr::USER, b"small"), Some(b"other value".to_vec()));
    assert_eq!(get(&v, f, xattr::USER, b"large"), Some(vec![b'q'; 700]));
    assert_eq!(get(&v, f, xattr::USER, b"odd"), None);
    for (n, mode, rdev) in [("c", 0o020600, (300, 1000)), ("b", 0o060600, (8, 1)), ("p", 0o010600, (0, 0)), ("s", 0o140600, (0, 0))] {
        let i = v.create(ROOT_INO, n.as_bytes(), &New { rdev, ..reg(mode) }).unwrap();
        if rdev.0 != 0 { assert_eq!(v.stat(i).unwrap().rdev(), rdev); }
    }
    // times before 1970 and after 2038
    for t in [Time { sec: -5, nsec: 999_999_999 }, Time { sec: 5_000_000_000, nsec: 0 }, Time { sec: 0, nsec: 1 }] {
        v.set_attr(f, &Set { atime: Some(t), mtime: Some(t), ..Set::default() }).unwrap();
        let s = v.stat(f).unwrap();
        assert_eq!((s.atime, s.mtime), (t, t));
    }
    v.close().unwrap();
    clean(&d, &disk.image(), "attributes");
}

/// The set-id bits go from the mode the file has, whatever the caller knew of it.
#[test]
fn a_new_owner_gets_no_set_id_bits() {
    if !tools() { return; }
    let d = dir("w-setid");
    let disk = Disk::new(mkfs(&d, "16M", SETS[0].2));
    let mut v = open(&disk);
    let chown = Set { uid: Some(1), gid: Some(2), kill: 0o6000, kill_caps: true, ..Set::default() };
    for (i, (mode, want)) in [(0o6755u16, 0o755u16), (0o4711, 0o711), (0o2755, 0o755), (0o2745, 0o2745), (0o6640, 0o2640), (0o1777, 0o1777), (0o644, 0o644)].into_iter().enumerate() {
        let f = v.create(ROOT_INO, format!("f{i}").as_bytes(), &reg(0o100600)).unwrap();
        v.set_xattr(f, xattr::SECURITY, b"capability", Some(&[2; 20]), false, false).unwrap();
        v.set_xattr(f, xattr::USER, b"kept", Some(b"x"), false, false).unwrap();
        v.set_attr(f, &Set { mode: Some(mode), ..Set::default() }).unwrap();
        v.set_attr(f, &chown).unwrap();
        let ip = v.stat(f).unwrap();
        assert_eq!((ip.mode, ip.uid, ip.gid), (0o100000 | want, 1, 2), "{mode:o}");
        let left: Vec<_> = v.fs().xattrs(&ip).unwrap().iter().map(|x| x.name.to_vec()).collect();
        assert_eq!(left, [b"kept".to_vec()], "{mode:o}");
    }
    // only the bits named, and no capabilities with them
    let f = v.create(ROOT_INO, b"w", &reg(0o106755)).unwrap();
    v.set_attr(f, &Set { kill: 0o4000, ..Set::default() }).unwrap();
    assert_eq!(v.stat(f).unwrap().mode, 0o102755);
    // a directory keeps them
    let g = v.create(ROOT_INO, b"d", &reg(0o042755)).unwrap();
    v.set_attr(g, &chown).unwrap();
    let ip = v.stat(g).unwrap();
    assert_eq!((ip.mode, ip.uid), (0o042755, 1));
    v.close().unwrap();
    clean(&d, &disk.image(), "set-id bits");
}

#[test]
fn refused_volumes_are_not_touched() {
    if !tools() { return; }
    let d = dir("w-gate");
    let try_open = |img: Vec<u8>, what: &str| {
        let disk = Disk::new(img.clone());
        let r = RwFs::open(disk.clone(), T0);
        assert!(matches!(r.as_ref().err(), Some(Error::Unsupported(_))), "{what}: {:?}", r.err());
        assert!(disk.image() == img, "{what}: a refused volume was written");
    };
    for (what, args) in [
        ("ext2", &["-t", "ext2"][..]), ("ext3", &["-t", "ext3"]), ("no journal", &["-O", "^has_journal"]), ("bigalloc", &["-O", "bigalloc"]), ("inline", &["-O", "inline_data"]),
        ("quota", &["-O", "quota"]), ("project", &["-O", "project,quota"]), ("ea_inode", &["-O", "ea_inode"]), ("encrypt", &["-O", "encrypt"]), ("verity", &["-O", "verity"]),
        ("large_dir", &["-O", "large_dir"]), ("mmp", &["-O", "mmp"]), ("fast_commit", &["-O", "fast_commit"]), ("stable_inodes", &["-O", "stable_inodes"]),
    ] { try_open(mkfs(&d, "16M", args), what); }
    // single bits nobody knows, in a volume without checksums
    let good = mkfs(&d, "16M", SETS[3].2);
    open(&Disk::new(good.clone()));
    for (what, off, bit) in [("compat", 0x5C, 1u32 << 20), ("ro_compat", 0x64, 1 << 20), ("error state", 0x3A, 2)] {
        let mut b = good.clone();
        let o = 1024 + off;
        let x = u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) | bit;
        b[o..o + 4].copy_from_slice(&x.to_le_bytes());
        try_open(b, what);
    }
}

#[test]
fn a_failed_write_stops_the_volume() {
    if !tools() { return; }
    let d = dir("w-fail");
    let img = mkfs(&d, "24M", SETS[0].2);
    for n in (0..90).step_by(7) {
        let mut w = World::new(img.clone(), 5, 20_000);
        for _ in 0..60 { w.step(); }
        w.v.commit().unwrap();
        let before = show(&w.m);
        w.v.create(ROOT_INO, b"last", &reg(0o100600)).unwrap();
        for i in 0..80 { w.v.create(ROOT_INO, format!("last{i}").as_bytes(), &reg(0o040700)).unwrap(); }
        w.disk.0.fail.set(Some(n % 12));
        assert!(w.v.commit().is_err());
        assert!(w.v.is_dead());
        assert_eq!(w.v.create(ROOT_INO, b"more", &reg(0o100600)), Err(Error::ReadOnly));
        w.disk.0.fail.set(None);
        // the device works again: the volume is whole after a replay, with or without the last transaction
        let t = tree(w.disk.image());
        assert!(t == before || t.contains_key("/last"), "failure at {n}");
        let p = d.join("fsck");
        std::fs::write(&p, w.disk.image()).unwrap();
        let (code, out) = tool("e2fsck", &["-fy", p.to_str().unwrap()]);
        assert!(code <= 1 && !out.contains("? yes"), "{out}");
    }
}

#[test]
fn a_file_held_open_outlives_its_name() {
    if !tools() { return; }
    let d = dir("w-open");
    let disk = Disk::new(mkfs(&d, "16M", SETS[1].2));
    let mut v = open(&disk);
    let f = v.create(ROOT_INO, b"f", &reg(0o100600)).unwrap();
    v.get(f).unwrap();
    write(&mut v, &disk, f, 0, &[7; 9000]).unwrap();
    v.unlink(ROOT_INO, b"f", false).unwrap();
    v.commit().unwrap();
    // a crash now frees it
    let crashed = Disk::new(disk.image());
    open(&crashed).close().unwrap();
    clean(&d, &crashed.image(), "orphan after a crash");
    write(&mut v, &disk, f, 9000, &[8; 9000]).unwrap();
    let mut b = vec![0; 18_000];
    read(&v, &disk, f, 0, &mut b);
    assert!(b[..9000] == [7; 9000] && b[9000..] == [8; 9000]);
    assert!(v.take_gone().is_empty());
    v.put_user(f).unwrap();
    assert_eq!(v.take_gone(), [f]);
    assert!(v.stat(f).is_err());
    v.close().unwrap();
    clean(&d, &disk.image(), "after the last close");
}

/// Without the flushes the cuts must find damage; else the test above proves nothing.
#[test]
fn cuts_notice_missing_flushes() {
    if !tools() { return; }
    let d = dir("w-control");
    let mut w = World::new(mkfs(&d, SETS[3].1, SETS[3].2), 4321, 20_000);
    let bs = w.v.fs().sb.block_size();
    let start = w.disk.image();
    w.disk.0.record.set(true);
    for n in 0..200 {
        w.step();
        if n % 10 == 9 { w.v.commit().unwrap(); }
    }
    let log: Vec<Io> = w.disk.0.log.borrow().iter().filter(|i| matches!(i, Io::Write(..))).cloned().collect();
    let mut r = Rng(3);
    let mut bad = 0;
    for _ in 0..40 {
        let k = r.below(log.len() as u64) as usize;
        let disk = Disk::new(cut(&start, &log, k, bs, &mut r));
        let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| RwFs::open(disk.clone(), T0).and_then(|mut v| v.close()).is_ok()));
        std::fs::write(d.join("img"), disk.image()).unwrap();
        bad += (ok.ok() != Some(true) || tool("e2fsck", &["-fn", d.join("img").to_str().unwrap()]).0 != 0) as u32;
    }
    assert!(bad > 0);
}

/// A block that held a directory and then file data: the copy of the directory in the log must not come back.
#[test]
fn a_replay_does_not_bring_back_freed_metadata() {
    if !tools() { return; }
    let d = dir("w-revoke");
    for set in [SETS[0], SETS[3]] {
        let disk = Disk::new(mkfs(&d, "16M", set.2));
        let mut v = open(&disk);
        let bs = v.fs().sb.block_size() as u64;
        let x = v.create(ROOT_INO, b"dir", &reg(0o040700)).unwrap();
        v.commit().unwrap();
        let ip = v.stat(x).unwrap();
        let ext4_core::map::Kind::Data(old) = v.fs().map(&ip, 0, 1).unwrap().kind else { panic!() };
        v.unlink(ROOT_INO, b"dir", true).unwrap();
        v.commit().unwrap();
        // files until one has the block
        let mut hit = false;
        let mut n = 0u32;
        let data = |n: u32| vec![(n % 251) as u8 + 1; 20 * bs as usize];
        while !hit {
            let f = v.create(ROOT_INO, format!("f{n}").as_bytes(), &reg(0o100600)).unwrap();
            v.get(f).unwrap();
            write(&mut v, &disk, f, 0, &data(n)).unwrap();
            let ip = v.stat(f).unwrap();
            hit = (0..20).any(|l| v.fs().map(&ip, l, 1).unwrap().kind == ext4_core::map::Kind::Data(old));
            n += 1;
        }
        v.commit().unwrap();
        let img = disk.image();
        let again = Disk::new(img.clone());
        let r = open(&again);
        assert!(r.recovered() >= 3, "{}", r.recovered());
        drop(r);
        std::fs::write(d.join("img"), &img).unwrap();
        assert!(tool("e2fsck", &["-fy", d.join("img").to_str().unwrap()]).0 <= 1);
        for t in [tree(img), tree(again.image()), tree(std::fs::read(d.join("img")).unwrap())] {
            for i in 0..n { assert!(t[&format!("/f{i}")].2 == data(i), "{}: file {i}", set.0); }
        }
    }
}

#[test]
fn a_resting_volume_is_clean_and_wakes_up() {
    if !tools() { return; }
    let d = dir("w-rest");
    let disk = Disk::new(mkfs(&d, "16M", SETS[0].2));
    let mut v = open(&disk);
    let f = v.create(ROOT_INO, b"f", &reg(0o100600)).unwrap();
    v.get(f).unwrap();
    v.truncate(f, 50_000).unwrap();
    v.rest().unwrap();
    clean(&d, &disk.image(), "resting");
    // pages of a mapping over a hole
    v.fill(f, 8192, 12_288).unwrap();
    let mut s = [Seg::default(); 4];
    assert_eq!(v.map(f, 8192, 4096, true, &mut s), Ok(1));
    disk.write_at(s[0].dev.unwrap(), &[9; 4096]).unwrap();
    v.wrote(f, 8192, 12_288).unwrap();
    v.commit().unwrap();
    let t = tree(disk.image());
    let c = &t["/f"].2;
    assert!(c.len() == 50_000 && c[8192..12_288] == [9; 4096] && c[..8192].iter().chain(&c[12_288..]).all(|x| *x == 0));
    v.rest().unwrap();
    v.rest().unwrap();
    v.close().unwrap();
    clean(&d, &disk.image(), "closed");
}

/// A number that has a new owner is not the file somebody looked up before, and a file that is held keeps its number.
#[test]
fn a_number_with_a_new_owner_is_stale() {
    if !tools() { return; }
    let d = dir("w-gen");
    let disk = Disk::new(mkfs(&d, "16M", SETS[0].2));
    let mut v = open(&disk);
    let f = v.create(ROOT_INO, b"f", &reg(0o100600)).unwrap();
    let old = v.stat(f).unwrap().generation;
    v.unlink(ROOT_INO, b"f", false).unwrap();
    assert_eq!(v.get_same(f, old), Err(Error::Stale));
    v.commit().unwrap();
    let g = v.create(ROOT_INO, b"g", &reg(0o100600)).unwrap();
    assert_eq!(f, g, "the number is not used again: this test proves nothing");
    let new = v.stat(g).unwrap().generation;
    assert_ne!(old, new);
    assert_eq!(v.get_same(g, old), Err(Error::Stale));
    // refused: no user was added, the last put is not missing
    v.get_same(g, new).unwrap();
    v.unlink(ROOT_INO, b"g", false).unwrap();
    v.commit().unwrap();
    assert_eq!(v.is_unlinked(g), Ok(true));
    let h = v.create(ROOT_INO, b"h", &reg(0o100600)).unwrap();
    assert_ne!(g, h, "a held number was given away");
    v.put_user(g).unwrap();
    assert_eq!(v.is_unlinked(h), Ok(false));
    v.close().unwrap();
    clean(&d, &disk.image(), "generations");
}

/// The last transaction of the log was committed and its commit block is damaged now: older copies of its blocks must not go over the homes.
#[test]
fn a_damaged_last_commit_is_not_replayed() {
    if !tools() { return; }
    let d = dir("w-commit");
    let disk = Disk::new(mkfs(&d, "16M", SETS[0].2));
    let mut v = open(&disk);
    let bs = v.fs().sb.block_size();
    let mut img = Vec::new();
    // (offset of the block, its kind) of the log blocks of the last transaction; 1 descriptor, 2 commit
    let mut log = Vec::new();
    for i in 0..4 {
        v.create(ROOT_INO, format!("f{i}").as_bytes(), &reg(0o100600)).unwrap();
        disk.0.log.borrow_mut().clear();
        disk.0.record.set(true);
        v.commit().unwrap();
        disk.0.record.set(false);
        img = disk.image();
        log.clear();
        for io in disk.0.log.borrow().iter() {
            let Io::Write(off, b) = io else { continue };
            for (j, c) in b.chunks(bs).enumerate() {
                if c.len() >= 12 && c[..4] == [0xC0, 0x3B, 0x39, 0x98] && c[4..7] == [0; 3] && (c[7] == 1 || c[7] == 2) { log.push((*off as usize + j * bs, c[7])); }
            }
        }
    }
    drop(v);
    let (desc, commit) = (log.iter().find(|l| l.1 == 1).unwrap().0, log.iter().rfind(|l| l.1 == 2).unwrap().0);
    let all = open(&Disk::new(img.clone())).recovered();
    assert!(all >= 4);
    let hurt = |at: &[(usize, u8)]| {
        let mut b = img.clone();
        for (o, x) in at { b[*o] ^= x; }
        let k = Disk::new(b.clone());
        k.0.record.set(true);
        let r = RwFs::open(k.clone(), T0).map(|v| v.recovered());
        if r.is_err() { assert!(k.0.log.borrow().is_empty() && k.image() == b, "a refused volume was written"); }
        (r, b)
    };
    // the commit block, in its header; with a damaged descriptor as well
    for at in [&[(commit + 40, 1)][..], &[(commit + 40, 1), (desc + bs - 1, 1)]] {
        let (r, b) = hurt(at);
        assert!(matches!(r, Err(Error::Unsupported(_))), "{r:?}");
        // reading is possible, without that transaction
        let r = reader(b);
        assert!(r.replay_cut());
    }
    assert!(matches!(hurt(&[(desc + bs - 1, 1)]).0, Err(Error::BadCrc(_))));
    // Behind the header: a commit block of which only the first sector was written. It counts.
    assert_eq!(hurt(&[(commit + bs - 1, 1)]).0, Ok(all));
    // an older time: a block of an older round, where the log ended (big endian seconds at 0x30)
    let (r, _) = hurt(&[(commit + 0x34, img[commit + 0x34]), (commit + 0x35, img[commit + 0x35])]);
    assert_eq!(r, Ok(all - 1));
}

/// Leaves of a hashed directory with nothing but unused entries, each too short for the new name.
#[test]
fn a_hashed_leaf_of_short_unused_entries() {
    if !tools() { return; }
    let d = dir("w-short");
    let disk = Disk::new(mkfs(&d, "16M", SETS[3].2));
    let mut v = open(&disk);
    let bs = v.fs().sb.block_size();
    let x = v.create(ROOT_INO, b"dir", &reg(0o040700)).unwrap();
    let nm = |i: u32| format!("{i}-{}", "y".repeat(200)).into_bytes();
    for i in 0..40 { v.create(x, &nm(i), &reg(0o100600)).unwrap(); }
    for i in 0..40 { v.unlink(x, &nm(i), false).unwrap(); }
    let ip = v.stat(x).unwrap();
    let leaves: Vec<u64> = (1..ip.size / bs as u64).map(|l| match v.fs().map(&ip, l, 1).unwrap().kind { ext4_core::map::Kind::Data(b) => b, _ => panic!() }).collect();
    assert!(leaves.len() > 4);
    v.close().unwrap();
    drop(v);
    let mut img = disk.image();
    for b in leaves {
        let leaf = &mut img[b as usize * bs..(b as usize + 1) * bs];
        leaf.fill(0);
        let mut o = 0;
        while o < bs {
            let n = if bs - o < 32 { bs - o } else { 16 };
            leaf[o + 4..o + 6].copy_from_slice(&(n as u16).to_le_bytes());
            o += n;
        }
    }
    let disk = Disk::new(img);
    let mut v = open(&disk);
    for i in 100..160 { v.create(x, &nm(i), &reg(0o100600)).unwrap(); }
    let ip = v.stat(x).unwrap();
    for i in 100..160 { v.fs().lookup(&ip, &nm(i)).unwrap(); }
    v.close().unwrap();
    clean(&d, &disk.image(), "short entries");
}

/// Damaged metadata is an error and no panic. (Without checksums: with them nothing damaged gets this far.)
#[test]
fn damaged_metadata_does_not_panic() {
    if !tools() { return; }
    let d = dir("w-fuzz");
    let disk = Disk::new(mkfs(&d, "16M", SETS[3].2));
    let mut v = open(&disk);
    let bs = v.fs().sb.block_size();
    let nm = |i: u32| format!("{i}-{}", "z".repeat(150)).into_bytes();
    let x = v.create(ROOT_INO, b"dir", &reg(0o040700)).unwrap();
    for i in 0..60 { v.create(x, &nm(i), &reg(0o100600)).unwrap(); }
    // a file of many extents: every second block
    let f = v.create(ROOT_INO, b"f", &reg(0o100600)).unwrap();
    v.get(f).unwrap();
    for i in 0..120 { write(&mut v, &disk, f, i * 2 * bs as u64, &vec![1; bs]).unwrap(); }
    v.put_user(f).unwrap();
    v.set_xattr(f, xattr::USER, b"a", Some(&[b'v'; 500]), false, false).unwrap();
    v.commit().unwrap();
    // what to damage: every block a commit writes, which is metadata
    disk.0.record.set(true);
    for i in 0..60 { v.set_attr(x + 1 + i, &Set { mode: Some(0o600), ..Set::default() }).unwrap(); }
    v.unlink(x, &nm(0), false).unwrap();
    v.close().unwrap();
    drop(v);
    disk.0.record.set(false);
    let img = disk.image();
    let mut spots: Vec<usize> = disk.0.log.borrow().iter().filter_map(|i| if let Io::Write(o, _) = i { Some(*o as usize) } else { None }).collect();
    let r = reader(img.clone());
    for i in [x, f] {
        let ip = r.inode(i).unwrap();
        for l in 0..ip.size / bs as u64 { if let ext4_core::map::Kind::Data(b) = r.map(&ip, l, 1).unwrap().kind { if i == x { spots.push(b as usize * bs); } } }
        let e = u32::from_le_bytes(ip.block[16..20].try_into().unwrap()) as usize; // the first child, when the root is an index
        if i == f { assert!(ip.block[6] > 0, "the tree has no index"); spots.push(e * bs); }
    }
    spots.sort_unstable();
    spots.dedup();
    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    let mut errors = 0;
    for round in 0..400 {
        let mut b = img.clone();
        for _ in 0..1 + rng.below(6) {
            // half of them near the start, where the headers are
            let span = bs as u64 / if rng.below(2) == 0 { 16 } else { 1 };
            let o = spots[rng.below(spots.len() as u64) as usize] + rng.below(span) as usize;
            b[o] = [0, 0xFF, 1, rng.next() as u8][rng.below(4) as usize];
        }
        let k = Disk::new(b.clone());
        let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> u32 {
            let mut v = match RwFs::open(k.clone(), T0) { Ok(v) => v, Err(_) => return 1 };
            let mut n = 0;
            for i in 60..75 { n += v.create(x, &nm(i), &reg(0o100600)).is_err() as u32; }
            for i in 1..40 { n += v.unlink(x, &nm(i), false).is_err() as u32; }
            n += v.set_xattr(f, xattr::USER, b"b", Some(&[b'w'; 90]), false, false).is_err() as u32;
            n += v.set_xattr(f, xattr::USER, b"a", None, false, false).is_err() as u32;
            if v.get(f).is_ok() {
                for i in 0..20 {
                    let mut seg = [Seg::default(); 4];
                    let at = (i * 14 + 1) * bs as u64;
                    n += v.begin_write(f, at, bs as u64).and_then(|_| v.map(f, at, bs as u64, true, &mut seg)).is_err() as u32;
                }
                n += v.truncate(f, 30 * bs as u64).is_err() as u32;
                n += v.put_user(f).is_err() as u32;
            }
            n += v.rename(ROOT_INO, b"f", x, b"g", false, false).is_err() as u32;
            n += v.unlink(x, b"g", false).is_err() as u32;
            n + v.close().is_err() as u32
        }));
        let Ok(n) = ok else { std::fs::write(d.join("bad"), &b).unwrap(); panic!("round {round}: a panic, image in {}", d.join("bad").display()) };
        errors += (n > 0) as u32;
    }
    assert!(errors > 50, "only {errors} rounds met the damage");
}
