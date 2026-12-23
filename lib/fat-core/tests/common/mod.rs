#![allow(dead_code)]
//! Shared helpers for the host tests: tool lookup (a missing tool fails, or prints SKIP with
//! FATCORE_SKIP_MISSING=1), image devices, trees, a tiny seeded RNG.
use fat_core::{BlockDev, Error, Fs, Result, Stream};
use std::collections::BTreeMap;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub mod exfat_build;
pub mod rwsim;

pub fn have(tool: &str) -> bool {
    let found = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(tool).is_file()))
        .unwrap_or(false);
    if !found {
        if std::env::var("FATCORE_SKIP_MISSING").as_deref() == Ok("1") {
            eprintln!("SKIP: tool `{}` is missing, test not run", tool);
            return false;
        }
        panic!("tool `{}` is missing (set FATCORE_SKIP_MISSING=1 to skip such tests visibly)", tool);
    }
    true
}
pub fn have_all(tools: &[&str]) -> bool {
    tools.iter().all(|t| have(t))
}

pub fn work(name: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("fatcore-{}", name));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("mkdir");
    d
}

pub fn run(c: &mut Command) -> String {
    let o = c.output().expect("spawn");
    let out = String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success(), "{:?} failed: {}", c, out);
    out
}
pub fn run_rc(c: &mut Command) -> (i32, String) {
    let o = c.output().expect("spawn");
    let out = String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr);
    (o.status.code().unwrap_or(-1), out)
}

pub struct FileDev(pub std::fs::File, pub u64);
impl FileDev {
    pub fn open(p: &Path) -> FileDev {
        let f = std::fs::File::open(p).expect("open image");
        let n = f.metadata().unwrap().len();
        FileDev(f, n)
    }
}
impl BlockDev for FileDev {
    fn len_bytes(&self) -> u64 {
        self.1
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        if off.checked_add(buf.len() as u64).map_or(true, |e| e > self.1) {
            return Err(Error::Io);
        }
        self.0.read_exact_at(buf, off).map_err(|_| Error::Io)
    }
}

/// A read-only base with byte patches on top (cheap mutated copies of big images).
pub struct Patched<'a> {
    pub base: &'a [u8],
    pub patches: BTreeMap<u64, u8>,
    pub reads: std::cell::Cell<u64>,
}
impl<'a> Patched<'a> {
    pub fn new(base: &'a [u8]) -> Self {
        Patched { base, patches: BTreeMap::new(), reads: Default::default() }
    }
    pub fn get(&self, off: u64) -> u8 {
        self.patches.get(&off).copied().unwrap_or_else(|| self.base.get(off as usize).copied().unwrap_or(0))
    }
    pub fn set(&mut self, off: u64, v: u8) {
        if (off as usize) < self.base.len() {
            self.patches.insert(off, v);
        }
    }
    pub fn get_range(&self, off: u64, n: usize) -> Vec<u8> {
        (0..n as u64).map(|i| self.get(off + i)).collect()
    }
    pub fn set_range(&mut self, off: u64, v: &[u8]) {
        for (i, b) in v.iter().enumerate() {
            self.set(off + i as u64, *b);
        }
    }
    pub fn u32(&self, off: u64) -> u32 {
        u32::from_le_bytes(self.get_range(off, 4).try_into().unwrap())
    }
}
impl<'a> BlockDev for Patched<'a> {
    fn len_bytes(&self) -> u64 {
        self.base.len() as u64
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        self.reads.set(self.reads.get() + 1);
        self.base.read_at(off, buf)?;
        if !self.patches.is_empty() {
            for (k, v) in self.patches.range(off..off + buf.len() as u64) {
                buf[(*k - off) as usize] = *v;
            }
        }
        Ok(())
    }
}

/// Image of `len` bytes that is zero except for a given prefix (for synthetic boot sectors).
pub struct ZeroDev {
    pub head: Vec<u8>,
    pub len: u64,
}
impl BlockDev for ZeroDev {
    fn len_bytes(&self) -> u64 {
        self.len
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        if off.checked_add(buf.len() as u64).map_or(true, |e| e > self.len) {
            return Err(Error::Io);
        }
        for (i, b) in buf.iter_mut().enumerate() {
            *b = self.head.get(off as usize + i).copied().unwrap_or(0);
        }
        Ok(())
    }
}

pub struct Rng(pub u64);
impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next() % n
        }
    }
}
pub fn pattern(seed: u64, len: usize) -> Vec<u8> {
    let mut r = Rng::new(seed);
    (0..len).map(|_| r.next() as u8).collect()
}

/// path -> contents (None for a directory).
pub type Tree = BTreeMap<String, Option<Vec<u8>>>;

pub fn read_all<F: Fs>(fs: &F, s: &Stream) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 65536];
    let mut off = 0u64;
    let mut hint = fat_core::Hint::default();
    loop {
        let n = fs.read_hint(s, off, &mut buf, &mut hint)?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        off += n as u64;
    }
    Ok(out)
}

/// Walk the whole file system through the library. Depth and entry count are bounded by the caller's budget.
pub fn tree_of_fs<F: Fs>(fs: &F) -> Result<Tree> {
    let mut t = Tree::new();
    let mut budget = 200_000u32;
    walk(fs, &fs.root(), "", 0, &mut t, &mut budget)?;
    Ok(t)
}
fn walk<F: Fs>(fs: &F, dir: &Stream, prefix: &str, depth: u32, t: &mut Tree, budget: &mut u32) -> Result<()> {
    if depth > 12 {
        return Err(Error::TooLarge);
    }
    for e in fs.read_dir(dir) {
        let e = e?;
        if e.is_dot() {
            continue;
        }
        *budget = budget.checked_sub(1).ok_or(Error::TooLarge)?;
        let path = format!("{}/{}", prefix, e.name_lossy());
        if e.is_dir {
            t.insert(path.clone(), None);
            let s = fs.dir_stream(&e)?;
            walk(fs, &s, &path, depth + 1, t, budget)?;
        } else {
            let s = fs.file_stream(&e);
            t.insert(path, Some(read_all(fs, &s)?));
        }
    }
    Ok(())
}

pub fn tree_of_host(root: &Path) -> Tree {
    fn rec(base: &Path, dir: &Path, t: &mut Tree) {
        let mut ents: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap()).collect();
        ents.sort_by_key(|e| e.file_name());
        for e in ents {
            let p = e.path();
            let rel = format!("/{}", p.strip_prefix(base).unwrap().to_string_lossy());
            if p.is_dir() {
                t.insert(rel, None);
                rec(base, &p, t);
            } else {
                t.insert(rel, Some(std::fs::read(&p).unwrap()));
            }
        }
    }
    let mut t = Tree::new();
    rec(root, root, &mut t);
    t
}

pub fn diff_trees(a: &Tree, b: &Tree) -> String {
    let mut s = String::new();
    for (k, v) in a {
        match b.get(k) {
            None => s += &format!("only in A: {}\n", k),
            Some(w) if w != v => s += &format!("differs: {}\n", k),
            _ => {}
        }
    }
    for k in b.keys() {
        if !a.contains_key(k) {
            s += &format!("only in B: {}\n", k);
        }
    }
    s
}

/// Names (and sizes) the FAT tests put on the image: long names, mixed case, 8.3 collisions, dots,
/// spaces, non-ASCII BMP, many entries, files around the cluster size, a fragmented file.
pub fn source_tree(root: &Path, cluster: usize) {
    let w = |rel: &str, data: Vec<u8>| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, data).unwrap();
    };
    w("hello.txt", b"hello\n".to_vec());
    w("README", pattern(1, 100));
    w("Long File Name With Spaces.TXT", pattern(2, 777));
    w("MixedCase.Dat", pattern(3, 5));
    w("UPPER.TXT", pattern(4, 1));
    w("lower.txt", Vec::new());
    w("a.b.c.d.txt", pattern(5, 33));
    w("longfilename_one.text", pattern(6, 10));
    w("longfilename_two.text", pattern(7, 10));
    w("longfilename_three.text", pattern(8, 10));
    w("caf\u{e9} cr\u{e8}me \u{20ac}.txt", pattern(9, 20));
    w("\u{43f}\u{440}\u{438}\u{432}\u{435}\u{442}.txt", pattern(10, 20));
    w("\u{65e5}\u{672c}\u{8a9e}\u{30d5}\u{30a1}\u{30a4}\u{30eb}.txt", pattern(11, 20));
    w(&format!("{}.txt", "x".repeat(251)), pattern(12, 9)); // 255 characters
    w("size_cm1.bin", pattern(13, cluster - 1));
    w("size_c.bin", pattern(14, cluster));
    w("size_cp1.bin", pattern(15, cluster + 1));
    w("size_5c.bin", pattern(16, cluster * 5));
    w("deep/er/est/file.txt", pattern(17, 123));
    w("sub dir/inner file.txt", pattern(18, 60));
    for i in 0..300 {
        w(&format!("many/entry_with_a_long_name_{:03}.dat", i), pattern(100 + i, (i as usize * 7) % 90));
    }
}

// ---- FAT images made with mkfs.vfat + mtools
use fat_core::fat::FatType;
pub struct Img {
    pub path: std::path::PathBuf,
    pub dir: std::path::PathBuf,
    pub cluster: usize,
}

/// Make an image: type `ft`, logical sector size `sec`, sectors per cluster `spc`, with the source tree on it.
pub fn make_fat(tag: &str, ft: u32, sec: u32, spc: u32) -> Img {
    let dir = work(tag);
    let cluster = (sec * spc) as usize;
    let src = dir.join("src");
    source_tree(&src, cluster);
    let clusters: u64 = match ft {
        12 => 3500,
        16 => 20000,
        _ => 67000,
    };
    let size = clusters * cluster as u64 + 100 * sec as u64;
    let path = dir.join("img");
    let f = std::fs::File::create(&path).unwrap();
    f.set_len(size).unwrap();
    drop(f);
    let mut c = Command::new("mkfs.vfat");
    c.args(["-F", &ft.to_string(), "-S", &sec.to_string(), "-s", &spc.to_string(), "-n", "FATCORE", "-r", "512"])
        .arg(&path);
    run(&mut c);
    let mt = |c: &mut Command| {
        run(c.env("MTOOLS_SKIP_CHECK", "1").env("LANG", "C.UTF-8"));
    };
    let mut mmd = Command::new("mmd");
    mt(mmd.arg("-i").arg(&path).arg("::/t").arg("::/frag"));
    let mut ents: Vec<_> = std::fs::read_dir(&src).unwrap().map(|e| e.unwrap().path()).collect();
    // a 255 character name needs 21 slots in a row; give it the directory while it is still empty
    ents.sort_by_key(|p| std::cmp::Reverse(p.file_name().unwrap().len()));
    for p in ents {
        mt(Command::new("mcopy").arg("-i").arg(&path).arg("-s").arg(&p).arg("::/t/"));
    }
    // a fragmented file: fill a directory with small files, delete every other one, then write a big one
    for i in 0..12 {
        let f = dir.join(format!("fill{}", i));
        std::fs::write(&f, pattern(500 + i, cluster * 3)).unwrap();
        mt(Command::new("mcopy").arg("-i").arg(&path).arg(&f).arg(format!("::/frag/fill{}", i)));
    }
    for i in (1..12).step_by(2) {
        mt(Command::new("mdel").arg("-i").arg(&path).arg(format!("::/frag/fill{}", i)));
    }
    let big = dir.join("big");
    std::fs::write(&big, pattern(777, cluster * 13 + 5)).unwrap();
    mt(Command::new("mcopy").arg("-i").arg(&path).arg(&big).arg("::/frag/big.bin"));
    Img { path, dir, cluster }
}


// ---- synthetic FAT images (no tools)
pub fn make_boot(ft: u32, bps: u32, spc: u32, count: u32, fat_override: Option<u32>) -> (Vec<u8>, u64) {
    let reserved: u64 = if ft == 32 { 32 } else { 1 };
    let root_entries: u64 = if ft == 32 { 0 } else { 512 };
    let root_sectors = (root_entries * 32).div_ceil(bps as u64);
    let ent_bytes = match ft {
        12 => (count as u64 + 2) * 3 / 2 + 1,
        16 => (count as u64 + 2) * 2,
        _ => (count as u64 + 2) * 4,
    };
    let fatsz = fat_override.map(|x| x as u64).unwrap_or(ent_bytes.div_ceil(bps as u64));
    let total = reserved + 2 * fatsz + root_sectors + count as u64 * spc as u64;
    let mut b = vec![0u8; 512];
    b[0] = 0xeb;
    b[1] = 0x3c;
    b[2] = 0x90;
    b[3..11].copy_from_slice(b"MSWIN4.1");
    b[11..13].copy_from_slice(&(bps as u16).to_le_bytes());
    b[13] = spc as u8;
    b[14..16].copy_from_slice(&(reserved as u16).to_le_bytes());
    b[16] = 2;
    b[17..19].copy_from_slice(&(root_entries as u16).to_le_bytes());
    if total < 65536 && ft != 32 {
        b[19..21].copy_from_slice(&(total as u16).to_le_bytes());
    } else {
        b[32..36].copy_from_slice(&(total as u32).to_le_bytes());
    }
    b[21] = 0xf8;
    if ft == 32 {
        b[36..40].copy_from_slice(&(fatsz as u32).to_le_bytes());
        b[44..48].copy_from_slice(&2u32.to_le_bytes());
        b[48..50].copy_from_slice(&1u16.to_le_bytes());
        b[50..52].copy_from_slice(&6u16.to_le_bytes());
    } else {
        b[22..24].copy_from_slice(&(fatsz as u16).to_le_bytes());
    }
    b[510] = 0x55;
    b[511] = 0xaa;
    (b, total * bps as u64)
}
pub fn ftype(ft: u32) -> FatType {
    match ft {
        12 => FatType::Fat12,
        16 => FatType::Fat16,
        _ => FatType::Fat32,
    }
}

/// A real in-memory FAT16 (512 bytes per sector, 4096 clusters at 1 sector) with an empty root, for hand-made entries.
pub fn synth_fat16() -> Vec<u8> {
    let (b, total) = make_boot(16, 512, 1, 4100, None);
    let mut img = vec![0u8; total as usize];
    img[..512].copy_from_slice(&b);
    img[512..516].copy_from_slice(&[0xf8, 0xff, 0xff, 0xff]);
    img
}
/// Byte offset of the fixed root of `synth_fat16`.
pub fn synth_root(img: &[u8]) -> usize {
    let v = fat_core::fat::FatVolume::open(img).unwrap();
    v.geometry().root_off as usize
}
