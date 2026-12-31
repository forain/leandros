//! File data of a read-write mount (`xfs.rw_data=1`), through the calls the kernel makes, over fscore's heap page cache:
//! a byte model, many threads at once, a full disk, unnamed files, and a power loss at any request of a run.
//!
//! Needs an image that passes the read-write gate, as tests/names.rs does. It is only read. Run by tests/xfs/xfsdatasrv-test.sh.
use fscore::{sa, Cx, Entry, Fh, Fs, Ino, NewNode, RemapFlags, SetAttr};
use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use xfs_server::{get_tree_ex, holes_met, host, set_data_break, Knobs, DATA_BREAK_CONVERT_FIRST, DATA_BREAK_NO_TAIL_ZERO, DATA_BREAK_NO_UNSHARE, DATA_BREAK_SIZE_PAST_DIRTY};

const KEEP: u32 = 1;
const PUNCH: u32 = 2;
const ZERO: u32 = 16;

/// The faults are for the whole process: one test at a time.
static ONE: Mutex<()> = Mutex::new(());
fn alone() -> MutexGuard<'static, ()> { ONE.lock().unwrap_or_else(PoisonError::into_inner) }

fn image() -> Option<PathBuf> {
    let p = std::env::var("XFS_NAMES_IMG").map(PathBuf::from).or_else(|_| std::env::var("XFS_RWGATE_DIR").map(|d| PathBuf::from(d).join("ok.img")));
    if p.is_err() { eprintln!("SKIP: neither XFS_NAMES_IMG nor XFS_RWGATE_DIR set"); }
    p.ok()
}
fn env(name: &str, or: usize) -> usize { std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(or) }

struct Mnt { fs: Arc<dyn Fs>, cache: Arc<host::Cache>, dev: usize, img: PathBuf, share: bool }

/// `share`: with `xfs.rw_reflink=1`.
fn mount_dev(dev: usize, img: PathBuf, share: bool) -> Result<Mnt, i32> {
    let mut k = Knobs { rw: true, n_rw_uuid: 1, rw_data: true, rw_recover: true, rw_reflink: share, ..Knobs::DEFAULT };
    File::open(&img).unwrap().read_exact_at(&mut k.rw_uuid[0], 32).unwrap();
    let m = get_tree_ex(dev, false, k)?;
    assert!(!m.ro);
    let cache = host::Cache::attach(&m.fs, 16384);
    Ok(Mnt { fs: m.fs, cache, dev, img, share })
}
fn mount() -> Option<Mnt> { mount_as(false) }
fn mount_as(share: bool) -> Option<Mnt> {
    let img = image()?;
    let dev = host::add_disk(File::open(&img).unwrap());
    Some(mount_dev(dev, img, share).unwrap_or_else(|e| panic!("mount: {e}")))
}

impl Mnt {
    fn create(&self, name: &str) -> Ino { let e = self.fs.create(self.fs.root(), name.as_bytes(), NewNode::Reg, 0o644, &Cx::root()).unwrap(); self.open(&e); e.ino }
    fn open(&self, e: &Entry) { self.fs.open_gen(e.ino, 2, Some(e.gen.0), &Cx::root()).unwrap(); }
    fn close(&self, i: Ino) { self.fs.release(i, Fh(0)); }
    fn size(&self, i: Ino) -> u64 { self.fs.getattr(i).unwrap().size }
    fn write(&self, i: Ino, off: u64, d: &[u8]) -> Result<usize, i32> { self.fs.write_file(i, Fh(0), off, d.as_ptr(), d.len(), &Cx::root()).map_err(|e| e.0) }
    fn truncate(&self, i: Ino, size: u64) -> Result<(), i32> { self.fs.setattr(i, &SetAttr { mask: sa::SIZE, size, ..SetAttr::default() }, &Cx::root()).map(|_| ()).map_err(|e| e.0) }
    fn fallocate(&self, i: Ino, mode: u32, off: u64, len: u64) -> Result<(), i32> { self.fs.fallocate(i, mode, off, len).map_err(|e| e.0) }
    fn clone(&self, s: Ino, so: u64, d: Ino, doff: u64, len: u64) -> Result<u64, i32> {
        self.fs.remap().expect("the volume cannot share blocks").remap_range(s, so, d, doff, len, RemapFlags(RemapFlags::CLONE)).map_err(|e| e.0)
    }
    fn copy(&self, s: Ino, so: u64, d: Ino, doff: u64, len: u64) -> Result<u64, i32> { self.fs.copy_file_range(s, Fh(0), so, d, Fh(0), doff, len, &Cx::root()).map_err(|e| e.0) }
    fn dedupe(&self, s: Ino, so: u64, d: Ino, doff: u64, len: u64) -> Result<u64, i32> {
        self.fs.remap().expect("the volume cannot share blocks").remap_range(s, so, d, doff, len, RemapFlags(RemapFlags::DEDUPE)).map_err(|e| e.0)
    }
    fn free(&self) -> u64 { self.fs.statfs().unwrap().bfree }
    fn read(&self, i: Ino) -> Vec<u8> {
        let size = self.size(i);
        let mut b = vec![0xa5u8; size as usize];
        let n = self.cache.read(i.0, size, 0, &mut b);
        assert!(n >= 0, "read: {n}");
        b.truncate(n as usize);
        b
    }
    fn fsync(&self, i: Ino) -> Result<(), i32> {
        let d = self.cache.write_back(Some(i.0));
        let m = self.fs.fsync(i, Fh(0), false);
        d.and(m).map_err(|e| e.0)
    }
    fn sync(&self) { self.cache.write_back(None).unwrap(); self.fs.sync_fs(true).unwrap(); }

    /// End the mount. The disk passes xfs_repair, and a new mount shows `want`.
    fn end(self, want: &BTreeMap<String, Vec<u8>>) {
        self.cache.write_back(None).unwrap();
        self.fs.shutdown();
        assert_eq!(host::sections(), 0);
        let (dev, img, share) = (self.dev, self.img.clone(), self.share);
        drop(self);
        repair(dev, &img).unwrap();
        let m = mount_dev(dev, img, share).unwrap_or_else(|e| panic!("second mount: {e}"));
        for (n, w) in want {
            let e = m.fs.lookup(m.fs.root(), n.as_bytes(), &Cx::root()).unwrap_or_else(|e| panic!("{n}: {}", e.0));
            same(n, &m.read(e.ino), w);
        }
        m.fs.shutdown();
        drop(m);
        host::forget(dev);
    }
}

fn repair(dev: usize, img: &PathBuf) -> Result<(), String> {
    let out = std::env::temp_dir().join(format!("xfsdata-{}-{dev}.img", std::process::id()));
    assert!(std::process::Command::new("cp").args(["--sparse=always", "--no-preserve=mode"]).arg(img).arg(&out).status().unwrap().success());
    host::save(dev, &File::options().write(true).open(&out).unwrap()).unwrap();
    let r = match std::process::Command::new("xfs_repair").arg("-n").arg(&out).output() {
        Ok(r) if !r.status.success() => Err(format!("xfs_repair -n:\n{}", String::from_utf8_lossy(&r.stderr))),
        Ok(_) => Ok(()),
        Err(_) => { eprintln!("SKIP: no xfs_repair"); Ok(()) }
    };
    std::fs::remove_file(out).unwrap();
    r
}

fn same(what: &str, got: &[u8], want: &[u8]) {
    assert_eq!(got.len(), want.len(), "{what}: length");
    if let Some(i) = (0..got.len()).find(|&i| got[i] != want[i]) { panic!("{what}: byte {i} (block {}) is {:#x}, not {:#x}", i / 4096, got[i], want[i]); }
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17;
        (self.0 >> 11) % n
    }
}

/// One random change of file `i` and of its model; what it was. `val`: the bytes written.
fn change(m: &Mnt, i: Ino, model: &mut Vec<u8>, r: &mut Rng, val: u8, max: u64) -> String {
    let size = model.len() as u64;
    let put = |model: &mut Vec<u8>, off: u64, n: u64| {
        if model.len() < (off + n) as usize { model.resize((off + n) as usize, 0); }
        model[off as usize..(off + n) as usize].fill(val);
    };
    match r.below(10) {
        0..=3 => {
            let off = r.below(max);
            let n = 1 + if r.below(3) == 0 { r.below(300_000) } else { r.below(9000) };
            assert_eq!(m.write(i, off, &vec![val; n as usize]), Ok(n as usize));
            put(model, off, n);
            format!("write {off}+{n}")
        }
        4 => {
            let n = 1 + r.below(20_000);
            assert_eq!(m.fs.write_append(i, Fh(0), vec![val; n as usize].as_ptr(), n as usize, &Cx::root()).map_err(|e| e.0), Ok((n as usize, size)));
            put(model, size, n);
            format!("append {n}")
        }
        5 | 6 => {
            let to = if r.below(2) == 0 { r.below(size + 1) } else { r.below(max) };
            m.truncate(i, to).unwrap();
            model.resize(to as usize, 0);
            format!("truncate {to}")
        }
        k => {
            let (off, n) = (r.below(max), 1 + r.below(120_000));
            let (mode, name) = [(PUNCH | KEEP, "punch"), (ZERO, "zero"), (0, "allocate")][k as usize - 7];
            m.fallocate(i, mode, off, n).unwrap();
            let end = off + n;
            if mode & KEEP == 0 && end > size { model.resize(end as usize, 0); }
            if mode != 0 { let e = end.min(model.len() as u64); if off < e { model[off as usize..e as usize].fill(0); } }
            format!("{name} {off}+{n}")
        }
    }
}

#[test]
fn random_changes_agree_with_a_model() {
    let _g = alone();
    for seed in 1..=env("XFS_DATA_SEEDS", 6) as u64 {
        let Some(m) = mount() else { return };
        let mut r = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut files: Vec<(String, Ino, Vec<u8>)> = (0..4).map(|k| (format!("f{k}"), m.create(&format!("f{k}")), Vec::new())).collect();
        for step in 0..env("XFS_DATA_STEPS", 400) {
            let f = &mut files[r.below(4) as usize];
            let what = change(&m, f.1, &mut f.2, &mut r, 1 + (step % 250) as u8, 2 << 20);
            match r.below(8) {
                0 => m.fsync(f.1).unwrap(),
                1 => { m.cache.write_back(Some(f.1 .0)).unwrap(); m.cache.drop_clean(f.1 .0); }
                2 => m.fs.drop_block_caches(),
                3 => m.fs.sync_fs(false).unwrap(),
                4 => { m.close(f.1); let e = m.fs.lookup(m.fs.root(), f.0.as_bytes(), &Cx::root()).unwrap(); m.open(&e); }
                _ => {}
            }
            same(&format!("seed {seed} step {step} {} {what}", f.0), &m.read(f.1), &f.2);
        }
        for f in &files { m.close(f.1); }
        m.end(&files.into_iter().map(|f| (f.0, f.2)).collect());
    }
}

/// File `k` gets a part of one of the files, on the same blocks, as FICLONERANGE or copy_file_range does it.
fn clone_some(m: &Mnt, files: &[Ino], models: &mut [Vec<u8>], k: usize, r: &mut Rng) -> String {
    let s = r.below(files.len() as u64) as usize;
    let (ssize, dsize) = (models[s].len() as u64, models[k].len() as u64);
    let so = r.below(ssize / 4096 + 1) * 4096;
    let doff = r.below(dsize / 4096 + 4) * 4096;
    let mut n = ssize.saturating_sub(so);
    if r.below(2) == 0 { n = n.min((1 + r.below(40)) * 4096); }
    // a part of a block only at the end of both
    if n % 4096 != 0 && (so + n != ssize || doff + n < dsize) { n -= n % 4096; }
    let whole = n.div_ceil(4096) * 4096;
    if n == 0 || (s == k && so < doff + whole && doff < so + whole) { return String::from("nothing"); }
    let got = if r.below(2) == 0 { m.clone(files[s], so, files[k], doff, n) } else { m.copy(files[s], so, files[k], doff, n) };
    assert_eq!(got, Ok(n), "clone of {so}+{n} of file {s} to {doff} of file {k}");
    let part = models[s][so as usize..(so + n) as usize].to_vec();
    if models[k].len() < (doff + n) as usize { models[k].resize((doff + n) as usize, 0); }
    models[k][doff as usize..(doff + n) as usize].copy_from_slice(&part);
    format!("clone {so}+{n} of f{s} to {doff}")
}

/// A dedupe of a random part of two of the files, mostly at the same place of both: done exactly when the parts are equal. The
/// models do not change.
fn dedupe_some(m: &Mnt, files: &[Ino], models: &[Vec<u8>], k: usize, r: &mut Rng) -> String {
    let s = r.below(files.len() as u64) as usize;
    let (ssize, dsize) = (models[s].len() as u64, models[k].len() as u64);
    let so = r.below(ssize / 4096 + 1) * 4096;
    let doff = if r.below(3) > 0 { so } else { r.below(dsize / 4096 + 1) * 4096 };
    let mut n = ssize.saturating_sub(so).min(dsize.saturating_sub(doff));
    if r.below(3) > 0 { n = n.min((1 + r.below(12)) * 4096); }
    let whole = n.div_ceil(4096) * 4096;
    if n == 0 || (s == k && so < doff + whole && doff < so + whole) { return String::from("nothing"); }
    // a part of a block counts at the end of both only
    let cmp = if so + n == ssize && doff + n == dsize { n } else { n / 4096 * 4096 };
    let part = |k: usize, off: u64| &models[k][off as usize..(off + cmp) as usize];
    let want = if part(s, so) == part(k, doff) { Ok(n) } else { Err(52) };
    assert_eq!(m.dedupe(files[s], so, files[k], doff, n), want, "dedupe of {so}+{n} of file {s} and {doff} of file {k}");
    format!("dedupe {so}+{n} of f{s} and {doff}: {want:?}")
}

/// Files that share blocks stay what each of them was made: every file is compared after every change of one.
#[test]
fn files_that_share_blocks() {
    let _g = alone();
    set_data_break(0);
    for seed in 1..=env("XFS_DATA_SEEDS", 6) as u64 {
        let Some(m) = mount_as(true) else { return };
        let mut r = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let names: Vec<String> = (0..4).map(|k| format!("f{k}")).collect();
        let files: Vec<Ino> = names.iter().map(|n| m.create(n)).collect();
        let mut models = vec![Vec::new(); 4];
        for step in 0..env("XFS_DATA_STEPS", 400) {
            let k = r.below(4) as usize;
            let val = 1 + (step % 250) as u8;
            let what = match r.below(8) {
                6 | 7 => dedupe_some(&m, &files, &models, k, &mut r),
                0 | 1 => clone_some(&m, &files, &mut models, k, &mut r),
                2 if !models[k].is_empty() => {
                    let pg = r.below(models[k].len().div_ceil(4096) as u64);
                    assert!(m.cache.store_mapped(files[k].0, models[k].len() as u64, pg, val));
                    models[k][pg as usize * 4096] = val;
                    format!("store to page {pg}")
                }
                _ => change(&m, files[k], &mut models[k], &mut r, val, 1 << 20),
            };
            match r.below(8) {
                0 => m.fsync(files[k]).unwrap(),
                1 => for i in &files { m.cache.write_back(Some(i.0)).unwrap(); m.cache.drop_clean(i.0); },
                2 => m.fs.drop_block_caches(),
                3 => m.fs.sync_fs(false).unwrap(),
                4 => { m.close(files[k]); let e = m.fs.lookup(m.fs.root(), names[k].as_bytes(), &Cx::root()).unwrap(); m.open(&e); }
                _ => {}
            }
            for j in 0..4 { same(&format!("seed {seed} step {step} f{k} {what}: f{j}"), &m.read(files[j]), &models[j]); }
        }
        for i in &files { m.close(*i); }
        m.end(&names.into_iter().zip(models).collect());
    }
}

/// A clone takes no space and a write to it takes what it writes. A volume with shared blocks is refused without the option. Writing
/// shared blocks in place is noticed.
#[test]
fn a_clone_costs_nothing() {
    let _g = alone();
    set_data_break(0);
    let Some(m) = mount_as(true) else { return };
    let (a, b) = (m.create("a"), m.create("b"));
    const MIB: usize = 1 << 20;
    let data: Vec<u8> = (0..8 * MIB).map(|i| (i / 4096 % 251) as u8 + 1).collect();
    assert_eq!(m.write(a, 0, &data), Ok(data.len()));
    m.sync();
    let free = m.free();
    assert_eq!(m.clone(a, 0, b, 0, 0), Ok(data.len() as u64));
    m.sync();
    assert!(free - m.free() < 32, "the clone took {} blocks", free - m.free());
    same("b", &m.read(b), &data);
    // two blocks in the middle, one of them by half
    let mut changed = data.clone();
    changed[MIB..MIB + 6000].fill(0xff);
    assert_eq!(m.write(b, MIB as u64, &[0xff; 6000]), Ok(6000));
    m.sync();
    assert!(free - m.free() < 40, "a write of two blocks took {}", free - m.free());
    for i in [a, b] { m.cache.drop_clean(i.0); }
    same("a", &m.read(a), &data);
    same("b", &m.read(b), &changed);
    // the rules
    let blk = 4096;
    let end = data.len() as u64;
    assert_eq!(m.clone(a, 1, b, 0, blk), Err(22), "source offset");
    assert_eq!(m.clone(a, 0, b, 1, blk), Err(22), "destination offset");
    assert_eq!(m.clone(a, 0, b, 0, 100), Err(22), "a part of a block in the middle");
    assert_eq!(m.clone(a, end - blk, b, 0, 2 * blk), Err(22), "past the end of the source");
    assert_eq!(m.clone(a, end, b, 0, 0), Ok(0), "nothing at the end");
    assert_eq!(m.clone(a, end + blk, b, 0, 0), Err(22), "behind the end");
    assert_eq!(m.clone(a, 0, a, blk, 2 * blk), Err(22), "overlap");
    assert_eq!(m.clone(a, 0, b, (i64::MAX as u64 / 4096) * 4096, 2 * blk), Err(27), "too large");
    // a copy gets the whole blocks, never "0 bytes"
    assert_eq!(m.copy(a, 0, b, 0, 100), Err(95));
    assert_eq!(m.copy(a, 0, b, 0, 4196), Ok(4096));
    assert_eq!(m.copy(a, 1, b, 0, 4196), Err(95));
    changed[..4096].copy_from_slice(&data[..4096]);
    // the source goes, the clone stays
    m.truncate(a, 0).unwrap();
    m.sync();
    m.cache.drop_clean(b.0);
    same("b alone", &m.read(b), &changed);
    let c = m.create("c");
    assert_eq!(m.clone(b, 0, c, 0, 0), Ok(end));
    set_data_break(DATA_BREAK_NO_UNSHARE);
    m.write(c, 0, &[0xfe; 4096]).unwrap();
    m.sync();
    set_data_break(0);
    m.cache.drop_clean(b.0);
    assert_eq!(m.read(b)[0], 0xfe, "a write in place was not noticed");
    for i in [a, b, c] { m.close(i); }
    m.fs.shutdown();
    let (dev, img) = (m.dev, m.img.clone());
    drop(m);
    repair(dev, &img).unwrap();
    assert!(mount_dev(dev, img, false).is_err(), "mounted without the option");
    host::forget(dev);
}

/// A dedupe gives back what two equal files have twice, and only that. The rules are those of Linux.
#[test]
fn a_dedupe_gives_space_back() {
    let _g = alone();
    set_data_break(0);
    let Some(m) = mount_as(true) else { return };
    let (a, b, c) = (m.create("a"), m.create("b"), m.create("c"));
    const MIB: usize = 1 << 20;
    let end = 4 * MIB + 700;
    let data: Vec<u8> = (0..end).map(|i| (i / 4096 % 251) as u8 + 1).collect();
    let mut other = data.clone();
    other[3 * MIB + 5] ^= 1;
    for (i, d) in [(a, &data), (b, &data), (c, &other)] { assert_eq!(m.write(i, 0, d), Ok(end)); }
    m.sync();
    let free = m.free();
    let all = end as u64;
    assert_eq!(m.dedupe(a, 0, b, 0, all), Ok(all));
    m.sync();
    let got = m.free() - free;
    assert!((1000..=1025).contains(&got), "{got} blocks came back, not 1025");
    // again: nothing to do
    assert_eq!(m.dedupe(a, 0, b, 0, all), Ok(all));
    assert_eq!(m.dedupe(a, 0, c, 0, all), Err(52), "one bit differs");
    assert_eq!(m.dedupe(a, 0, c, 0, 2 * MIB as u64), Ok(2 * MIB as u64));
    // rules: whole blocks, inside both files, no overlap
    let blk = 4096;
    assert_eq!(m.dedupe(a, 1, b, 0, blk), Err(22), "source offset");
    assert_eq!(m.dedupe(a, 0, b, 1, blk), Err(22), "destination offset");
    assert_eq!(m.dedupe(a, 0, b, 0, all + 1), Err(22), "past the end");
    assert_eq!(m.dedupe(a, 0, a, blk, 2 * blk), Err(22), "overlap");
    assert_eq!(m.dedupe(a, 0, b, 0, 100), Ok(100), "a part of a block is left alone");
    assert_eq!(m.dedupe(a, 0, b, all, 0), Ok(0));
    // a write to one is none of the others
    let mut changed = data.clone();
    changed[MIB..MIB + 5000].fill(0xff);
    assert_eq!(m.write(b, MIB as u64, &[0xff; 5000]), Ok(5000));
    m.sync();
    for i in [a, b, c] { m.cache.drop_clean(i.0); }
    for (n, i, w) in [("a", a, &data), ("b", b, &changed), ("c", c, &other)] { same(n, &m.read(i), w); }
    for i in [a, b, c] { m.close(i); }
    m.end(&[("a".to_string(), data), ("b".to_string(), changed), ("c".to_string(), other)].into());
}

/// Blocks of one file moved along by a few: a dedupe with its own past, where old and new blocks lie next to each other.
#[test]
fn a_dedupe_inside_one_file() {
    let _g = alone();
    set_data_break(0);
    let Some(m) = mount_as(true) else { return };
    let i = m.create("same");
    let data = vec![0x3cu8; 64 * 4096];
    assert_eq!(m.write(i, 0, &data), Ok(data.len()));
    m.sync();
    let free = m.free();
    // block 0 for all the others, in runs that become longer
    let mut have = 1u64;
    while have < 64 {
        let n = have.min(64 - have) * 4096;
        assert_eq!(m.dedupe(i, 0, i, have * 4096, n), Ok(n));
        have *= 2;
    }
    m.sync();
    assert!(m.free() - free >= 60, "{} blocks came back, not 63", m.free() - free);
    m.cache.drop_clean(i.0);
    same("same", &m.read(i), &data);
    m.close(i);
    m.end(&[("same".to_string(), data)].into());
}

/// Dedupes while mappings store to both files and write-back runs: a store lands in one file only, and none is lost.
#[test]
fn dedupes_under_a_mapping() {
    let _g = alone();
    set_data_break(0);
    let Some(m) = mount_as(true) else { return };
    const PAGES: u64 = 16;
    let files = [m.create("x"), m.create("y")];
    for i in files { m.write(i, 0, &vec![0x11u8; PAGES as usize * 4096]).unwrap(); }
    let stop = AtomicBool::new(false);
    let (shared, last) = (std::sync::atomic::AtomicU64::new(0), Mutex::new([[0x11u8; PAGES as usize]; 2]));
    std::thread::scope(|s| {
        let (m, stop, shared, last, files) = (&m, &stop, &shared, &last, &files);
        for t in 0..2usize {
            s.spawn(move || {
                let mut r = Rng(0x7001 + 2 * t as u64);
                while !stop.load(Ordering::Relaxed) {
                    let (pg, v) = (r.below(PAGES), 0x11 + r.below(2) as u8);
                    if m.cache.store_mapped(files[t].0, PAGES * 4096, pg, v) { last.lock().unwrap()[t][pg as usize] = v; }
                    if r.below(8) == 0 { std::thread::sleep(std::time::Duration::from_micros(40)); }
                }
            });
        }
        s.spawn(move || while !stop.load(Ordering::Relaxed) { m.cache.write_back(None).unwrap(); });
        let p = s.spawn(move || {
            let mut r = Rng(0x8003);
            for _ in 0..3000 {
                let t = r.below(2) as usize;
                let b = r.below(PAGES);
                match m.dedupe(files[t], b * 4096, files[1 - t], b * 4096, 4096) {
                    Ok(_) => { shared.fetch_add(1, Ordering::Relaxed); }
                    Err(e) => assert_eq!(e, 52),
                }
            }
        }).join();
        stop.store(true, Ordering::Relaxed);
        assert!(p.is_ok(), "a dedupe failed");
    });
    assert!(shared.load(Ordering::Relaxed) > 100, "hardly a block was shared");
    m.sync();
    let last = last.into_inner().unwrap();
    let mut want = BTreeMap::new();
    for (t, i) in files.iter().enumerate() {
        m.cache.drop_clean(i.0);
        let got = m.read(*i);
        for pg in 0..PAGES as usize { assert_eq!(got[pg * 4096], last[t][pg], "file {t} page {pg}: a store was lost, or came from the other file"); }
        want.insert(["x", "y"][t].to_string(), got);
        m.close(*i);
    }
    m.end(&want);
}

/// Random single blocks written to a file that was cloned once, against one that was not: only the first write of a block copies it.
#[test]
fn random_writes_after_a_clone() {
    let _g = alone();
    set_data_break(0);
    let Some(m) = mount_as(true) else { return };
    let (a, b, plain) = (m.create("a"), m.create("b"), m.create("plain"));
    const BLOCKS: u64 = 4096;
    let data = vec![0x51u8; BLOCKS as usize * 4096];
    for i in [a, plain] { assert_eq!(m.write(i, 0, &data), Ok(data.len())); }
    m.sync();
    assert_eq!(m.clone(a, 0, b, 0, 0), Ok(data.len() as u64));
    let mut models = [data.clone(), data.clone(), data.clone()];
    let mut run = |i: Ino, k: usize, round: u8| {
        let mut r = Rng(0x9001 + round as u64);
        let t = std::time::Instant::now();
        for _ in 0..2 * BLOCKS {
            let at = r.below(BLOCKS) * 4096;
            m.write(i, at, &[0x60 + round; 4096]).unwrap();
            models[k][at as usize..][..4096].fill(0x60 + round);
        }
        m.fsync(i).unwrap();
        t.elapsed().as_micros() as u64 / (2 * BLOCKS)
    };
    for round in 0..3 {
        let t: Vec<u64> = [plain, a, b].into_iter().enumerate().map(|(k, i)| run(i, k, round)).collect();
        println!("round {round}: us per random 4 KiB write: not cloned {}, source {}, clone {}", t[0], t[1], t[2]);
    }
    for i in [a, b, plain] { m.cache.drop_clean(i.0); }
    for (k, i) in [plain, a, b].into_iter().enumerate() { same(["plain", "a", "b"][k], &m.read(i), &models[k]); }
    for i in [a, b, plain] { m.close(i); }
    let [p, a, b] = models;
    m.end(&[("plain".to_string(), p), ("a".to_string(), a), ("b".to_string(), b)].into());
}

/// Copies of shared blocks on a full disk: what does not fit is refused at the write, and what was accepted is written.
#[test]
fn shared_blocks_on_a_full_disk() {
    let _g = alone();
    set_data_break(0);
    let Some(m) = mount_as(true) else { return };
    let (a, b, f) = (m.create("a"), m.create("b"), m.create("filler"));
    let data = vec![0x31u8; 32 << 20];
    assert_eq!(m.write(a, 0, &data), Ok(data.len()));
    m.sync();
    let mut held = 0u64;
    while m.fallocate(f, 0, held, 8 << 20).is_ok() { held += 8 << 20; }
    m.truncate(f, held - (4 << 20)).unwrap();
    m.sync();
    assert_eq!(m.clone(a, 0, b, 0, 0), Ok(data.len() as u64));
    // single blocks, then runs, until nothing goes any more
    let mut want = data.clone();
    let mut full = false;
    for k in 0..data.len() as u64 / 8192 {
        match m.write(b, k * 8192, &[0x44; 4096]) {
            Ok(n) => want[k as usize * 8192..][..n].fill(0x44),
            Err(e) => { assert_eq!(e, 28); full = true; break }
        }
    }
    assert!(full, "the disk never became full");
    for pg in 0..64 { if m.cache.store_mapped(b.0, want.len() as u64, 2 * pg + 1, 0x45) { want[(2 * pg as usize + 1) * 4096] = 0x45; } }
    m.sync();
    for i in [a, b] { m.cache.drop_clean(i.0); }
    same("a", &m.read(a), &data);
    same("b", &m.read(b), &want);
    for i in [a, b, f] { m.close(i); }
    m.end(&[("a".to_string(), data), ("b".to_string(), want)].into());
}

/// Clones back and forth while mappings store to both files and write-back runs: a store lands in one file only.
#[test]
fn clones_under_a_mapping() {
    let _g = alone();
    set_data_break(0);
    let Some(m) = mount_as(true) else { return };
    const PAGES: u64 = 16;
    let files = [m.create("x"), m.create("y")];
    for (i, v) in files.iter().zip([0x11u8, 0x21]) { m.write(*i, 0, &vec![v; PAGES as usize * 4096]).unwrap(); }
    let stop = AtomicBool::new(false);
    let stored = std::sync::atomic::AtomicU64::new(0);
    std::thread::scope(|s| {
        let (m, stop, stored, files) = (&m, &stop, &stored, &files);
        for t in 0..2usize {
            s.spawn(move || {
                let mut r = Rng(0x5001 + 2 * t as u64);
                while !stop.load(Ordering::Relaxed) {
                    if m.cache.store_mapped(files[t].0, PAGES * 4096, r.below(PAGES), 0x30 + t as u8) { stored.fetch_add(1, Ordering::Relaxed); }
                }
            });
        }
        s.spawn(move || while !stop.load(Ordering::Relaxed) { m.cache.write_back(None).unwrap(); });
        let p = s.spawn(move || {
            let mut r = Rng(0x6003);
            for step in 0..1500 {
                if step % 4 == 0 { std::thread::sleep(std::time::Duration::from_micros(30)); }
                let t = r.below(2) as usize;
                let b = r.below(PAGES);
                let n = 1 + r.below(PAGES - b);
                assert_eq!(m.clone(files[t], b * 4096, files[1 - t], b * 4096, n * 4096), Ok(n * 4096));
            }
        }).join();
        stop.store(true, Ordering::Relaxed);
        assert!(p.is_ok(), "cloning failed");
    });
    assert!(stored.load(Ordering::Relaxed) > 100, "hardly a store went through");
    // what each file shows is what it has on the disk, and a change of one is none of the other
    m.sync();
    let old = files.map(|i| m.read(i));
    for i in files { m.cache.drop_clean(i.0); }
    for (i, o) in files.iter().zip(&old) { same("from the disk", &m.read(*i), o); }
    assert_eq!(m.write(files[0], 0, &vec![0x77; PAGES as usize * 4096]), Ok(PAGES as usize * 4096));
    m.sync();
    m.cache.drop_clean(files[1].0);
    same("y", &m.read(files[1]), &old[1]);
    for i in files { m.close(i); }
    m.end(&[("x".to_string(), vec![0x77; PAGES as usize * 4096]), ("y".to_string(), old[1].clone())].into());
}

/// Files whose last block holds a few bytes are read from the disk: less than a sector, a whole one, and one byte to each side. In one
/// write or two, alone in the file or behind whole blocks that lie somewhere else.
#[test]
fn short_ends_from_the_disk() {
    let _g = alone();
    set_data_break(0);
    let Some(m) = mount() else { return };
    let mut want = BTreeMap::new();
    for n in [1usize, 8, 511, 512, 513, 1023, 4095, 4096, 4097, 4096 + 511, 8192 + 8] {
        for parts in 1..=2 {
            let name = format!("n{n}-{parts}");
            let d: Vec<u8> = (0..n).map(|i| 1 + (i % 251) as u8).collect();
            let i = m.create(&name);
            let (a, b) = d.split_at(if parts == 1 { n } else { n / 2 });
            for (at, p) in [(0, a), (a.len(), b)] { if !p.is_empty() { assert_eq!(m.write(i, at as u64, p), Ok(p.len())); } }
            // a block of its own, away from the first ones: the read of it starts there
            let far = 40_960usize;
            m.write(i, far as u64, &d).unwrap();
            m.sync();
            m.cache.drop_clean(i.0);
            let mut w = d.clone();
            w.resize(far, 0);
            w.extend_from_slice(&d);
            same(&name, &m.read(i), &w);
            m.truncate(i, n as u64).unwrap();
            m.sync();
            m.cache.drop_clean(i.0);
            same(&name, &m.read(i), &d);
            m.close(i);
            want.insert(name, d);
        }
    }
    m.end(&want);
}

/// A file of many blocks is cut inside a block and made longer over block boundaries, each time by somebody who opens and closes it.
/// Every byte has a value of its own place, so that a block in a wrong place is noticed too.
#[test]
fn cut_then_longer() {
    let _g = alone();
    set_data_break(0);
    let Some(m) = mount() else { return };
    let mut r = Rng(0x6375_7421);
    let data: Vec<u8> = (0..3 << 20).flat_map(|_| r.below(1 << 53).to_le_bytes()).collect();
    let mut want = BTreeMap::new();
    let cuts = [(5_000_001u64, 9_000_000u64), (5_000_001, 5_003_000), (4096 * 1220, 9_000_000), (4096 * 1220 + 1, 4096 * 1221 + 1), (1, 9_000_000)];
    // when pages are written back: never, before the cut, between the two, after both, all the time by another thread
    for (k, (cut, to)) in cuts.into_iter().enumerate() {
        for when in 0..5 {
            let name = format!("cut{k}-{when}");
            let i = m.create(&name);
            let again = |i: Ino| { m.close(i); m.open(&m.fs.lookup(m.fs.root(), name.as_bytes(), &Cx::root()).unwrap()); };
            let back = |w: usize| if w == when { m.cache.write_back(Some(i.0)).unwrap(); m.cache.drop_clean(i.0); };
            let stop = AtomicBool::new(false);
            struct End<'a>(&'a AtomicBool);
            impl Drop for End<'_> { fn drop(&mut self) { self.0.store(true, Ordering::Relaxed); } }
            std::thread::scope(|s| {
                let _end = End(&stop); // also when a check fails: the other thread must not go on for ever
                if when == 4 { s.spawn(|| while !stop.load(Ordering::Relaxed) { m.cache.write_back(None).unwrap(); m.fs.sync_fs(false).unwrap(); }); }
                for (n, d) in data.chunks(16384).enumerate() { assert_eq!(m.write(i, n as u64 * 16384, d), Ok(d.len()), "{name} chunk {n}"); }
                again(i);
                back(1);
                m.truncate(i, cut).unwrap();
                again(i);
                back(2);
                m.truncate(i, to).unwrap();
                again(i);
                back(3);
            });
            let mut w = data[..cut as usize].to_vec();
            w.resize(to as usize, 0);
            same(&name, &m.read(i), &w);
            m.sync();
            m.cache.drop_clean(i.0);
            same(&format!("{name} from the disk"), &m.read(i), &w);
            m.cache.drop_clean(i.0); // the cache of these tests makes no room by itself
            m.close(i);
            if when % 2 == 0 { m.fs.unlink(m.fs.root(), name.as_bytes(), false, &Cx::root()).unwrap(); } else { want.insert(name, w); }
        }
    }
    m.end(&want);
}

/// The volume is filled to the last block, the filler goes, and a large file is written into the space at once, while pages of the
/// filler may still be on their way. What a new mount shows is what was written.
#[test]
fn a_large_file_after_a_full_disk() {
    let _g = alone();
    set_data_break(0);
    for busy in [false, true] {
        let Some(m) = mount() else { return };
        let mut r = Rng(0x6675_6c6c);
        let data: Vec<u8> = (0..3 << 20).flat_map(|_| (r.below(1 << 53) | 1).to_le_bytes()).collect();
        let put = |name: &str, d: &[u8]| {
            let i = m.create(name);
            for (n, c) in d.chunks(16384).enumerate() { assert_eq!(m.write(i, n as u64 * 16384, c), Ok(c.len()), "{name} chunk {n}"); }
            m.close(i);
            i
        };
        let clean = |i: Ino| { m.cache.write_back(Some(i.0)).unwrap(); m.cache.drop_clean(i.0); };
        let mut want = BTreeMap::new();
        clean(put("big", &data));
        want.insert("big".to_string(), data.clone());
        let stop = AtomicBool::new(false);
        struct End<'a>(&'a AtomicBool);
        impl Drop for End<'_> { fn drop(&mut self) { self.0.store(true, Ordering::Relaxed); } }
        std::thread::scope(|s| {
            let _end = End(&stop);
            if busy { s.spawn(|| while !stop.load(Ordering::Relaxed) { m.cache.write_back(None).unwrap(); m.fs.sync_fs(false).unwrap(); }); }
            for round in 0..3 {
                let f = m.create("fill");
                let block = vec![0xee_u8; 1 << 20];
                let mut len = 0u64;
                loop {
                    match m.write(f, len, &block) { Ok(n) => len += n as u64, Err(e) => { assert_eq!(e, 28); break } }
                    if len % (16 << 20) == 0 { clean(f); }
                }
                assert!(len > 32 << 20, "only {len} bytes fit");
                m.close(f);
                if round == 1 { m.sync(); }
                m.fs.unlink(m.fs.root(), b"fill", false, &Cx::root()).unwrap();
                if round != 2 { m.fs.sync_fs(true).unwrap(); }
                let name = format!("again{round}");
                let i = put(&name, &data);
                same(&name, &m.read(i), &data);
                clean(i);
                same(&format!("{name} from the disk"), &m.read(i), &data);
                m.cache.drop_clean(i.0);
                want.insert(name, data.clone());
            }
        });
        m.end(&want);
    }
}

/// Writers, truncates, holes, readers, write-back and sync at once. Every file has bytes of its own, so what a reader sees is right or not.
#[test]
fn many_at_once() {
    let _g = alone();
    let Some(m) = mount() else { return };
    const FILES: usize = 6;
    let files: Vec<Ino> = (0..FILES).map(|k| m.create(&format!("t{k}"))).collect();
    let stop = AtomicBool::new(false);
    let mut models = vec![Vec::new(); FILES];
    std::thread::scope(|s| {
        let (m, files, stop) = (&m, &files, &stop);
        let w: Vec<_> = models.iter_mut().enumerate().map(|(k, model)| s.spawn(move || {
            let mut r = Rng(0x1234_5678_9abc ^ (k as u64 + 1) << 20 | 1);
            for step in 0..env("XFS_DATA_STEPS", 400) {
                change(m, files[k], model, &mut r, (k * 32 + 1 + step % 31) as u8, 1 << 20);
                if r.below(16) == 0 { m.fsync(files[k]).unwrap(); }
                if r.below(8) == 0 { same(&format!("t{k} step {step}"), &m.read(files[k]), model); }
            }
        })).collect();
        for t in 0..2u64 {
            s.spawn(move || {
                let mut r = Rng(0xfeed_0001 + t * 2);
                while !stop.load(Ordering::Relaxed) {
                    let k = r.below(FILES as u64) as usize;
                    let mut b = vec![0u8; 65536];
                    let (size, off) = (m.size(files[k]), r.below(1 << 20));
                    let n = m.cache.read(files[k].0, size, off, &mut b);
                    assert!(n >= 0, "read: {n}");
                    if let Some(x) = b[..n as usize].iter().find(|x| **x != 0 && (**x as usize) / 32 != k) { panic!("t{k} shows {x:#x}, a byte of another file"); }
                }
            });
        }
        s.spawn(move || while !stop.load(Ordering::Relaxed) {
            m.cache.write_back(None).unwrap();
            for f in files { m.cache.drop_clean(f.0); }
            m.fs.sync_fs(false).unwrap();
            m.fs.drop_block_caches();
        });
        let bad = w.into_iter().map(|h| h.join()).filter(|r| r.is_err()).count();
        stop.store(true, Ordering::Relaxed);
        assert_eq!(bad, 0, "writers failed");
    });
    assert_eq!(holes_met(), 0, "a dirty page had no block");
    for f in &files { m.close(*f); }
    m.end(&models.into_iter().enumerate().map(|(k, v)| (format!("t{k}"), v)).collect());
}

/// What was accepted on a full disk is written; the rest is refused at once, not at write-back.
#[test]
fn a_full_disk() {
    let _g = alone();
    let Some(m) = mount() else { return };
    // a filler takes most of the volume without data; about 40 MiB stay
    let f = m.create("filler");
    let mut held = 0u64;
    while m.fallocate(f, 0, held, 8 << 20).is_ok() { held += 8 << 20; }
    m.truncate(f, held - (40 << 20)).unwrap();
    let (a, b) = (m.create("a"), m.create("b"));
    let block = vec![0x11u8; 1 << 20];
    let mut len = 0u64;
    loop {
        match m.write(a, len, &block) { Ok(n) => len += n as u64, Err(e) => { assert_eq!(e, 28); break } }
    }
    assert!(len > 1 << 20, "only {len} bytes fit");
    // small pieces with holes between them: every one needs space for its conversion
    let mut small = Vec::new();
    for k in 0..2000u64 {
        match m.write(b, k * 8192, &[0x22; 4096]) {
            Ok(n) => { small.resize((k * 8192) as usize, 0); small.extend(vec![0x22u8; n]); }
            Err(e) => { assert_eq!(e, 28); break }
        }
    }
    m.sync();
    let big = vec![0x11u8; len as usize];
    same("a", &m.read(a), &big);
    same("b", &m.read(b), &small);
    // space comes back
    m.truncate(a, 0).unwrap();
    m.sync();
    assert_eq!(m.write(b, 0, &block), Ok(block.len()));
    if small.len() < block.len() { small.resize(block.len(), 0); }
    small[..block.len()].copy_from_slice(&block);
    m.close(a);
    m.close(b);
    m.close(f);
    m.end(&[("a".to_string(), Vec::new()), ("b".to_string(), small)].into());
}

/// O_TMPFILE: written, linked, and one that never gets a name.
#[test]
fn unnamed_files() {
    let _g = alone();
    let Some(m) = mount() else { return };
    let tmp = || { let e = m.fs.create(m.fs.root(), b"", NewNode::Tmpfile, 0o600, &Cx::root()).unwrap(); assert_eq!(e.attr.nlink, 0); e };
    let e = tmp();
    // (the flusher may come between the creation and the open)
    m.fs.sync_fs(false).unwrap();
    m.open(&e);
    let f = tmp();
    m.open(&f);
    assert_eq!(m.write(e.ino, 0, b"named later"), Ok(11));
    assert_eq!(m.write(f.ino, 0, b"never"), Ok(5));
    m.fs.link(e.ino, m.fs.root(), b"named", &Cx::root()).unwrap();
    assert_eq!(m.fs.getattr(e.ino).unwrap().nlink, 1);
    m.close(e.ino);
    m.close(f.ino);
    assert!(m.fs.open_gen(f.ino, 2, Some(f.gen.0), &Cx::root()).is_err());
    m.end(&[("named".to_string(), b"named later".to_vec())].into());
}

/// An fsync that logs something ends with the commit record, which flushes the data before it: no flush of its own follows.
/// One with nothing to log (a write in place, the times already logged) must flush, or the data is only in the disk's cache.
#[test]
fn an_fsync_flushes_once() {
    let _one = alone();
    let Some(m) = mount() else { return };
    let i = m.create("f");
    let data = vec![7u8; 16384];
    m.write(i, 0, &data).unwrap();
    m.fsync(i).unwrap();
    host::record(m.dev);
    m.write(i, 16384, &data).unwrap();
    m.fsync(i).unwrap();
    assert_eq!(host::flushes_since(m.dev, 0), (0, true), "an append and fsync");
    let at = host::events(m.dev);
    m.fsync(i).unwrap();
    assert_eq!(host::flushes_since(m.dev, at), (1, false), "an fsync with nothing to log");
    m.close(i);
    m.end(&BTreeMap::from([("f".to_string(), vec![7u8; 32768])]));
}

/// The times: a write shows at once, a later utimes wins, and both are on the disk after a sync.
#[test]
fn times_of_writes() {
    let _g = alone();
    let Some(m) = mount() else { return };
    let f = m.create("f");
    let a0 = m.fs.getattr(f).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    m.write(f, 0, b"x").unwrap();
    let a1 = m.fs.getattr(f).unwrap();
    assert!(a1.mtime_ns > a0.mtime_ns && a1.ctime_ns > a0.ctime_ns);
    m.fs.setattr(f, &SetAttr { mask: sa::MTIME, mtime_ns: 5_000_000_000, ..SetAttr::default() }, &Cx::root()).unwrap();
    m.sync();
    let a2 = m.fs.getattr(f).unwrap();
    assert_eq!(a2.mtime_ns, 5_000_000_000);
    assert!(a2.ctime_ns >= a1.ctime_ns);
    m.close(f);
    m.end(&[("f".to_string(), b"x".to_vec())].into());
}

/// What a file may look like after a power loss: `synced`, the content at the last fsync that was done, unless it changed since.
#[derive(Clone)]
struct Point { at: usize, content: Vec<u8> }

/// One run with a journal, then a power loss at many places of it. Err: what was wrong.
fn power_losses(m: Mnt, seed: u64, cuts: usize) -> Result<(), String> {
    const FILES: usize = 4;
    let mut r = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    // the free space holds old bytes that are nobody's now: seeing one is a fault
    let old = m.create("old");
    for k in 0..24u64 { m.write(old, k << 20, &vec![0xeeu8; 1 << 20]).unwrap(); }
    m.sync();
    m.truncate(old, 0).unwrap();
    m.sync();
    let files: Vec<Ino> = (0..FILES).map(|k| m.create(&format!("c{k}"))).collect();
    m.sync();
    let from = host::record(m.dev);
    // per file: states known durable, and when the file changed (from the start of the call)
    let mut points = vec![vec![Point { at: 0, content: Vec::new() }]; FILES];
    let mut changes = vec![Vec::new(); FILES];
    let mut models = vec![Vec::new(); FILES];
    for step in 0..80 {
        let k = r.below(FILES as u64) as usize;
        changes[k].push(host::events(m.dev));
        if m.share && r.below(4) == 0 { dedupe_some(&m, &files, &models, k, &mut r); }
        else if m.share && r.below(2) == 0 { clone_some(&m, &files, &mut models, k, &mut r); }
        else { change(&m, files[k], &mut models[k], &mut r, (k * 32 + 1 + step % 31) as u8, 600_000); }
        match r.below(5) {
            0 | 1 => { m.fsync(files[k]).unwrap(); points[k].push(Point { at: host::events(m.dev), content: models[k].clone() }); }
            2 => { m.sync(); for k in 0..FILES { points[k].push(Point { at: host::events(m.dev), content: models[k].clone() }); } }
            3 => { let _ = m.cache.write_back(None); }
            _ => {}
        }
    }
    let (n, dev, img) = (host::events(m.dev), m.dev, m.img.clone());
    for c in 0..cuts {
        let cut = if c == 0 { n } else { r.below(n as u64 + 1) as usize };
        let kind = r.below(3);
        let mut luck = Rng(r.below(1 << 40) | 1);
        let d = host::power_loss(dev, from, cut, || match kind { 0 => true, 1 => false, _ => luck.below(2) == 0 });
        let at = |e: String| format!("seed {seed}, power loss after request {cut} of {n} (kind {kind}): {e}");
        let m2 = mount_dev(d, img.clone(), m.share).map_err(|e| at(format!("mount: {e}")))?;
        for k in 0..FILES {
            let e = m2.fs.lookup(m2.fs.root(), format!("c{k}").as_bytes(), &Cx::root()).map_err(|e| at(format!("c{k}: {}", e.0)))?;
            let got = m2.read(e.ino);
            if let Some(i) = got.iter().position(|x| *x != 0 && if m.share { *x as usize / 32 >= FILES } else { *x as usize / 32 != k }) { return Err(at(format!("c{k} byte {i} is {:#x}: not its own", got[i]))); }
            let p = points[k].iter().rev().find(|p| p.at <= cut).unwrap();
            // (the request at the cut may have landed: it can be the first one of a change)
            if !changes[k].iter().any(|c| *c >= p.at && *c <= cut) && got != p.content {
                let i = got.iter().zip(&p.content).position(|(a, b)| a != b);
                return Err(at(format!("c{k} is not what was synced: {} bytes, not {}, first difference {i:?}", got.len(), p.content.len())));
            }
        }
        m2.fs.shutdown();
        if c % 8 == 0 { repair(d, &img).map_err(at)?; }
        drop(m2);
        host::forget(d);
    }
    m.fs.shutdown();
    host::forget(from);
    host::forget(dev);
    Ok(())
}

#[test]
fn power_loss_at_any_request() {
    let _g = alone();
    set_data_break(0);
    for seed in 1..=env("XFS_DATA_SEEDS", 6) as u64 {
        let Some(m) = mount() else { return };
        if let Err(e) = power_losses(m, seed, env("XFS_DATA_CUTS", 60)) { panic!("{e}"); }
    }
}

/// The same with files that share blocks: a write to one, or the loss of it, never reaches another.
#[test]
fn power_loss_with_shared_blocks() {
    let _g = alone();
    set_data_break(0);
    for seed in 1..=env("XFS_DATA_SEEDS", 6) as u64 {
        let Some(m) = mount_as(true) else { return };
        if let Err(e) = power_losses(m, seed, env("XFS_DATA_CUTS", 60)) { panic!("{e}"); }
    }
}

/// A power loss at `cuts` places of a run that only made file `log` longer, never with zeros. `points`: what was synced (events so far,
/// length). The file ends in data, and what was synced is all there.
fn growing_file(m: &Mnt, from: usize, points: &[(usize, u64)], cuts: usize) -> Result<(), String> {
    let n = host::events(m.dev);
    let mut r = Rng(0x5eed_0001);
    for c in 0..cuts {
        let cut = if c == 0 { n } else { r.below(n as u64 + 1) as usize };
        let mut luck = Rng(r.below(1 << 40) | 1);
        let d = host::power_loss(m.dev, from, cut, || c % 3 == 0 || (c % 3 == 2 && luck.below(2) == 0));
        let at = |e: String| format!("power loss after request {cut} of {n}: {e}");
        let m2 = mount_dev(d, m.img.clone(), m.share).map_err(|e| at(format!("mount: {e}")))?;
        let e = m2.fs.lookup(m2.fs.root(), b"log", &Cx::root()).map_err(|e| at(format!("log: {}", e.0)))?;
        let got = m2.read(e.ino);
        let want = points.iter().filter(|p| p.0 <= cut).map(|p| p.1).max().unwrap_or(0);
        if got.last() == Some(&0) { return Err(at(format!("the file ends in zeros ({} bytes)", got.len()))); }
        if (got.len() as u64) < want { return Err(at(format!("{} bytes, but {want} were synced", got.len()))); }
        if let Some(i) = got[..want as usize].iter().position(|x| *x != 0x5a) { return Err(at(format!("synced byte {i} is {:#x}", got[i]))); }
        if got.iter().any(|x| *x != 0 && *x != 0x5a) { return Err(at("bytes of another file".into())); }
        m2.fs.shutdown();
        drop(m2);
        host::forget(d);
    }
    host::forget(from);
    Ok(())
}

/// Appends that come after the write-back of a sync and before it logs the size, one after the other.
fn appends_before_the_size() -> Option<Result<(), String>> {
    let m = mount()?;
    let i = m.create("log");
    m.sync();
    let from = host::record(m.dev);
    let (mut r, mut len, mut points) = (Rng(0xabcd_0123), 0u64, Vec::new());
    for step in 0..60 {
        let n = 1 + r.below(if step % 7 == 0 { 300_000 } else { 9000 });
        if step % 2 == 0 { m.cache.write_back(Some(i.0)).unwrap(); }
        assert_eq!(m.fs.write_append(i, Fh(0), vec![0x5a; n as usize].as_ptr(), n as usize, &Cx::root()).map_err(|e| e.0), Ok((n as usize, len)));
        let before = len;
        len += n;
        match step % 5 {
            0 => { m.fsync(i).unwrap(); points.push((host::events(m.dev), len)); }
            1 | 2 => m.fs.fsync(i, Fh(0), step % 5 == 2).unwrap(),
            _ => m.fs.sync_fs(true).unwrap(),
        }
        if step % 2 == 0 { points.push((host::events(m.dev), before)); }
    }
    let res = growing_file(&m, from, &points, env("XFS_DATA_CUTS", 60) * 2);
    m.close(i);
    m.sync();
    m.fs.shutdown();
    Some(res)
}

#[test]
fn a_growing_file_never_ends_in_zeros() {
    let _g = alone();
    set_data_break(0);
    if let Some(Err(e)) = appends_before_the_size() { panic!("{e}"); }
    set_data_break(DATA_BREAK_SIZE_PAST_DIRTY);
    let r = appends_before_the_size();
    set_data_break(0);
    if let Some(r) = r { assert!(r.is_err(), "a size ahead of its data was not noticed"); }
}

/// One thread appends, others sync, write back and drop pages all the time. Then a power loss.
#[test]
fn an_appender_during_syncs() {
    let _g = alone();
    set_data_break(0);
    for seed in 1..=env("XFS_DATA_SEEDS", 6) as u64 {
        let Some(m) = mount() else { return };
        let i = m.create("log");
        m.sync();
        let from = host::record(m.dev);
        let stop = AtomicBool::new(false);
        let points = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            let (m, stop, points) = (&m, &stop, &points);
            let w = s.spawn(move || {
                let mut r = Rng(seed << 32 | 0x77);
                for _ in 0..150 {
                    let most = if r.below(4) == 0 { 200_000 } else { 9000 };
                    let n = 1 + r.below(most) as usize;
                    assert_eq!(m.fs.write_append(i, Fh(0), vec![0x5a; n].as_ptr(), n, &Cx::root()).map(|w| w.0).map_err(|e| e.0), Ok(n));
                }
            });
            s.spawn(move || while !stop.load(Ordering::Relaxed) {
                let len = m.size(i);
                m.fsync(i).unwrap();
                points.lock().unwrap().push((host::events(m.dev), len));
            });
            s.spawn(move || while !stop.load(Ordering::Relaxed) {
                m.cache.write_back(None).unwrap();
                m.cache.drop_clean(i.0);
                m.fs.sync_fs(true).unwrap();
            });
            let r = w.join();
            stop.store(true, Ordering::Relaxed);
            assert!(r.is_ok(), "the appender failed");
        });
        let points = points.into_inner().unwrap();
        if let Err(e) = growing_file(&m, from, &points, env("XFS_DATA_CUTS", 60)) { panic!("seed {seed}: {e}"); }
        let len = m.size(i);
        m.close(i);
        m.end(&[("log".to_string(), vec![0x5a; len as usize])].into());
    }
}

/// Holes are punched while a mapping stores to the same pages and write-back runs: a dirty page always has its block.
#[test]
fn holes_under_a_mapping() {
    let _g = alone();
    set_data_break(0);
    let Some(m) = mount() else { return };
    let i = m.create("map");
    const PAGES: u64 = 16;
    m.write(i, 0, &vec![0x11u8; PAGES as usize * 4096]).unwrap();
    let stop = AtomicBool::new(false);
    let stored = std::sync::atomic::AtomicU64::new(0);
    let met = holes_met();
    std::thread::scope(|s| {
        let (m, stop, stored) = (&m, &stop, &stored);
        for t in 0..2u64 {
            s.spawn(move || {
                let mut r = Rng(0x3001 + 2 * t);
                while !stop.load(Ordering::Relaxed) {
                    if m.cache.store_mapped(i.0, PAGES * 4096, r.below(PAGES), 0x22) { stored.fetch_add(1, Ordering::Relaxed); }
                }
            });
        }
        s.spawn(move || while !stop.load(Ordering::Relaxed) { m.cache.write_back(Some(i.0)).unwrap(); });
        let p = s.spawn(move || {
            let mut r = Rng(0x4003);
            for step in 0.. {
                if step >= 2000 && (stored.load(Ordering::Relaxed) > 2000 || step > 100_000) { break; }
                // (the host's locks are not fair: without a pause the stores wait until their page is punched away)
                if step % 4 == 0 { std::thread::sleep(std::time::Duration::from_micros(30)); }
                let b = r.below(PAGES);
                let n = 1 + r.below((PAGES - b).min(4));
                m.fallocate(i, if r.below(4) == 0 { ZERO | KEEP } else { PUNCH | KEEP }, b * 4096, n * 4096).unwrap();
            }
        }).join();
        stop.store(true, Ordering::Relaxed);
        assert!(p.is_ok(), "punching failed");
    });
    assert!(stored.load(Ordering::Relaxed) > 100, "hardly a store went through");
    assert_eq!(holes_met(), met, "write-back found a dirty page without a block");
    let want = m.read(i);
    assert!(want.iter().enumerate().all(|(k, x)| *x == 0 || *x == 0x11 || (*x == 0x22 && k % 4096 == 0)));
    m.close(i);
    m.end(&[("map".to_string(), want)].into());
}

/// `power_losses` finds data that is made visible before it is written.
#[test]
fn a_wrong_order_is_noticed() {
    let _g = alone();
    for brk in [DATA_BREAK_CONVERT_FIRST, DATA_BREAK_NO_TAIL_ZERO] {
        let mut caught = false;
        for seed in 1..=8 {
            let Some(m) = mount() else { return };
            set_data_break(brk);
            caught = power_losses(m, seed, 200).is_err();
            set_data_break(0);
            if caught { break; }
        }
        assert!(caught, "fault {brk} was not noticed");
    }
}
