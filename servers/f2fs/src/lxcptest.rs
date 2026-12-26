//! Checkpoints in Linux's form (`durable::lxcp`) on the RAM disk: the power goes after any write, with any choice of the writes since
//! the last flush on the disk. Every such volume must be sound for `fsck.f2fs`, for `fsck-f2fs.py`, and for a mount of ours, and
//! have what an fsync promised. `F2FS_CUTS=n` checks n states for each seed and `F2FS_SEEDS=n` takes n seeds, for longer runs.
use super::*;
use durable::lxcp::AS_LINUX;
use std::collections::BTreeMap;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; self.0 }
    fn below(&mut self, n: usize) -> usize { (self.next() >> 11) as usize % n.max(1) }
}

fn env(name: &str, or: usize) -> usize { std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(or) }

/// What file `id` holds from `off` on: no block of any file is like another one.
fn text(id: u64, off: usize, n: usize) -> Vec<u8> {
    (off / 8..(off + n).div_ceil(8)).flat_map(|w| ((id << 40 | w as u64 | 1 << 63).wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_le_bytes()).collect::<Vec<u8>>()[off % 8..][..n].to_vec()
}

/// The size of file `log<id>`, when all it has is its text; a hole or bytes of others are neither.
fn log_size(f: &F2fsFs, id: u64) -> R<usize> {
    let i = f.lookup(f.root(), format!("log{id}").as_bytes(), &cx())?.ino;
    let n = f.getattr(i)?.size as usize;
    let h = f.open(i, 0, &cx())?.0;
    let mut b = vec![0u8; n];
    let mut at = 0;
    while at < n { let k = f.read_file(i, h, at as u64, b[at..].as_mut_ptr(), n - at, &cx())?; if k == 0 { return Err(EIO); } at += k; }
    f.release(i, h);
    let t = text(id, 0, n);
    if let Some(k) = (0..n).find(|&k| b[k] != t[k]) {
        std::eprintln!("log{id}: size {n}, wrong from {k} on, {} bytes of it", (k..n).filter(|&k| b[k] != t[k]).count());
        return Err(EIO);
    }
    Ok(n)
}

/// fsync promised: file `id` has at least `size` bytes once `at` blocks were written.
#[derive(Clone, Copy)]
struct Promise { at: usize, id: u64, size: usize }

/// Files that only grow (`log<id>`), some of them with fsync, beside every kind of change to other names.
struct Work { rng: Rng, logs: BTreeMap<u64, usize>, dirs: Vec<Ino>, promises: Vec<Promise>, held: Vec<(Ino, Fh)>, n: u64 }
impl Work {
    fn new(seed: u64, f: &F2fsFs) -> Work {
        let dirs = vec![f.root(), mk(f, f.root(), "d0", true)];
        Work { rng: Rng(seed * 2 + 1), logs: BTreeMap::new(), dirs, promises: Vec::new(), held: Vec::new(), n: 0 }
    }
    fn some_file(&mut self, f: &F2fsFs) -> Option<(Ino, String, Ino)> {
        for _ in 0..8 {
            let d = self.dirs[self.rng.below(self.dirs.len())];
            let n = format!("f{}", self.rng.below(self.n as usize + 1));
            if let Some(i) = lk(f, d, &n) { return Some((d, n, i)); }
        }
        None
    }
    fn step(&mut self, f: &F2fsFs, disk: &Disk) { self.step_with(f, disk, false) }
    /// `faults`: a checkpoint may fail, and with it an fsync, which then promised nothing.
    fn step_with(&mut self, f: &F2fsFs, disk: &Disk, faults: bool) {
        let c = cx();
        match self.rng.below(24) {
            0..=6 => {
                let id = if self.logs.len() < 12 && self.rng.below(3) == 0 { self.logs.len() as u64 } else { self.rng.below(self.logs.len().max(1)) as u64 };
                let size = *self.logs.entry(id).or_insert(0);
                let i = lk(f, f.root(), &format!("log{id}")).unwrap_or_else(|| mk(f, f.root(), &format!("log{id}"), false));
                let b = text(id, size, 1 + self.rng.below(3 * BLOCK_SIZE));
                let h = f.open(i, 2, &c).unwrap().0;
                match f.write_file(i, h, size as u64, b.as_ptr(), b.len(), &c) {
                    Ok(n) => { self.logs.insert(id, size + n); }
                    Err(e) => assert_eq!(e, ENOSPC),
                }
                if self.rng.below(2) == 0 {
                    let r = f.fsync(i, h, self.rng.below(2) == 0);
                    assert!(r.is_ok() || faults, "{r:?}");
                    if r.is_ok() { self.promises.push(Promise { at: disk.written(), id, size: self.logs[&id] }); }
                }
                f.release(i, h);
            }
            7..=10 => {
                let d = self.dirs[self.rng.below(self.dirs.len())];
                self.n += 1;
                let n = format!("f{}", self.n);
                let kind = match self.rng.below(8) { 0 => NewNode::Dir, _ => NewNode::Reg };
                let dir = matches!(kind, NewNode::Dir);
                match f.create(d, n.as_bytes(), kind, 0o755, &c) {
                    Ok(e) if dir => self.dirs.push(e.ino),
                    Ok(_) => {}
                    Err(e) => assert_eq!(e, ENOSPC),
                }
            }
            11..=14 => if let Some((_, _, i)) = self.some_file(f) {
                if f.getattr(i).unwrap().mode & 0o170000 != 0o100000 { return; }
                let h = f.open(i, 2, &c).unwrap().0;
                let b = vec![self.n as u8 | 1; 1 + self.rng.below(5 * BLOCK_SIZE)];
                let at = self.rng.below(40 * BLOCK_SIZE) as u64 * if self.rng.below(6) == 0 { 40 } else { 1 };
                match self.rng.below(5) {
                    0 => { let _ = f.fallocate_fh(i, h, self.rng.below(2) as u32 * 3, at & !4095, 8192, &c); }
                    1 => { let _ = f.setattr(i, &SetAttr { mask: sa::SIZE, size: at / 2, ..SetAttr::default() }, &c); }
                    _ => { let _ = f.write_file(i, h, at, b.as_ptr(), b.len(), &c); }
                }
                if self.rng.below(6) == 0 { let r = f.fsync(i, h, false); assert!(r.is_ok() || faults, "{r:?}"); }
                f.release(i, h);
            },
            15..=17 => if let Some((d, n, i)) = self.some_file(f) {
                let dir = self.dirs.contains(&i);
                // Now and then the file stays open: an orphan.
                let h = if !dir && self.held.len() < 5 && self.rng.below(2) == 0 { Some(f.open(i, 0, &c).unwrap().0) } else { None };
                if f.unlink(d, n.as_bytes(), dir, &c).is_ok() { if dir { self.dirs.retain(|x| *x != i); } }
                if let Some(h) = h { self.held.push((i, h)); }
            },
            18 => if let Some((i, h)) = self.held.pop() { f.release(i, h); },
            19 | 20 => if let Some((d, n, i)) = self.some_file(f) {
                // (not a directory into itself: nobody above is here to refuse that)
                let to = if self.dirs.contains(&i) { d } else { self.dirs[self.rng.below(self.dirs.len())] };
                self.n += 1;
                let _ = f.rename_x(d, n.as_bytes(), to, format!("f{}", self.n).as_bytes(), RenameFlags(0), &c);
            },
            21 => { let _ = f.create(f.root(), format!("s{}", self.rng.below(30)).as_bytes(), NewNode::Symlink(b"where/to"), 0o777, &c); }
            _ => { let r = f.sync_fs(true); assert!(r.is_ok() || faults, "{r:?}"); }
        }
    }
}

/// `fsck.f2fs --dry-run`: what it says is wrong. None: the tool is not here.
fn linux_fsck(tmp: &Tmp, img: &[u8]) -> Option<Vec<String>> {
    let p = tmp.0.join("img");
    std::fs::write(&p, img).unwrap();
    let o = Command::new("fsck.f2fs").arg("--dry-run").arg(&p).output().ok()?;
    let t = String::from_utf8_lossy(&o.stdout).into_owned();
    let mut bad: Vec<String> = t.lines().filter(|l| l.contains("[Fail]") || l.contains("ASSERT") || l.contains("[FIX]")).map(String::from).collect();
    if !t.contains("[Ok..]") || !o.status.success() { bad.push(format!("{:?} {}", o.status, t.chars().rev().take(300).collect::<String>().chars().rev().collect::<String>())); }
    Some(bad)
}

pub(super) fn sound(tmp: &Tmp, img: &[u8], what: &str) {
    if let Some(bad) = linux_fsck(tmp, img) { if !bad.is_empty() { keep(img); std::panic!("{what}: fsck.f2fs: {bad:#?}"); } }
    let p = tmp.0.join("img");
    std::fs::write(&p, img).unwrap();
    let o = Command::new("python3").arg(repo().join("scripts/fsck-f2fs.py")).arg(&p).args(["--strict-links", "--strict-leaks", "--linux"]).output().unwrap();
    if !o.status.success() { keep(img); std::panic!("{what}: {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)); }
}
/// `F2FS_SAVE=dir`: every volume a power cut left, to be mounted by Linux.
fn save(img: &[u8], name: &str) { if let Ok(d) = std::env::var("F2FS_SAVE") { std::fs::write(format!("{d}/{}.img", name.replace(' ', "_")), img).unwrap(); } }
/// `F2FS_KEEP=path`: the volume that failed.
fn keep(img: &[u8]) { if let Ok(p) = std::env::var("F2FS_KEEP") { let _ = std::fs::write(p, img); } }

/// Mount `img` in a child with `opts`: every promise holds, no file has bytes that are not its own, and the volume can be written.
/// Its image after that.
fn mounted(tmp: &Tmp, img: &[u8], opts: &str, promises: &[Promise], what: &str) -> Vec<u8> {
    let out = tmp.0.join("after");
    let r = in_child(|| {
        let (disk, f, port) = mount_opts(img.to_vec(), opts);
        if lock_vol(port).unwrap().read_only { return 2; }
        for p in promises {
            match log_size(&f, p.id) { Ok(n) if n >= p.size => {} r => { std::eprintln!("log{}: {r:?}, promised {}", p.id, p.size); return 3; } }
        }
        for id in 0..12 { match log_size(&f, id) { Ok(_) | Err(ENOENT) => {} Err(e) => { std::eprintln!("log{id}: {e:?}"); return 4; } } }
        // New nodes, and changes to old ones: the root and what is below it.
        for i in 0..30 { let _ = f.create(f.root(), format!("g{i}").as_bytes(), NewNode::Reg, 0o644, &cx()); }
        for i in 0..99 { let _ = f.unlink(f.root(), format!("f{i}").as_bytes(), false, &cx()); }
        if f.sync_fs(true).is_err() { return 5; }
        std::fs::write(&out, disk.image()).unwrap();
        0
    });
    if r != 0 { keep(img); }
    assert_eq!(r, 0, "{what}, mounted with \"{opts}\"");
    std::fs::read(out).unwrap()
}

/// The states a power cut can leave: after `n` writes, those before the last flush and `pick` of the others.
pub(super) fn cut(base: &[u8], log: &[(usize, Vec<u8>)], flushes: &[usize], n: usize, mut pick: impl FnMut() -> bool) -> Vec<u8> {
    let sure = flushes.iter().rev().find(|&&x| x <= n).copied().unwrap_or(0);
    let mut img = base.to_vec();
    for (k, (at, b)) in log[..n].iter().enumerate() { if k < sure || pick() { img[*at..*at + b.len()].copy_from_slice(b); } }
    img
}

/// `F2FS_WHY=1`: which write after the last flush damages the volume by itself.
fn why(tmp: &Tmp, base: &[u8], log: &[(usize, Vec<u8>)], flushes: &[usize], n: usize) {
    let ok = |img: &[u8]| linux_fsck(tmp, img).is_some_and(|b| b.is_empty());
    let sure = flushes.iter().rev().find(|&&x| x <= n).copied().unwrap_or(0);
    let mut img = cut(base, log, flushes, sure, || true);
    if !ok(&img) {
        let first = (0..=sure).find(|&k| !ok(&cut(base, log, flushes, k, || true)));
        std::eprintln!("bad from write {first:?} on; flushes {flushes:?}");
        let k = first.unwrap_or(0);
        for (i, (at, b)) in log.iter().enumerate().take(k + 4).skip(k.saturating_sub(40)) { std::eprintln!("  {i}: block {} nid {} ino {}", at / 4096, r32(b, 4076), r32(b, 4080)); }
        keep(&cut(base, log, flushes, k, || true));
    }
    std::eprintln!("writes {sure}..{n}; without them {}", ok(&img));
    for k in sure..n {
        let (at, b) = &log[k];
        let old = img[*at..*at + b.len()].to_vec();
        img[*at..*at + b.len()].copy_from_slice(b);
        if !ok(&img) { std::eprintln!("write {k} to block {} (footer nid {}, ino {}; before {} {})", at / 4096, r32(b, 4076), r32(b, 4080), r32(&old, 4076), r32(&old, 4080)); }
        img[*at..*at + b.len()].copy_from_slice(&old);
    }
}

/// Is the newest finished checkpoint one that Linux can read? (Ours in the old form are not, as long as the power cut can have come
/// before their journal was home.)
fn for_linux(img: &[u8]) -> bool {
    let at = |k: usize| -> &[u8; BLOCK_SIZE] { img[k * BLOCK_SIZE..][..BLOCK_SIZE].try_into().unwrap() };
    let sb = SbInfo::parse(at(0)).unwrap();
    let packs = [0, 1].map(|k| (sb.cp_blkaddr + k * (sb.seg_cnt_ckpt / 2 * sb.blocks_per_seg)) as usize);
    // (with large bitmaps our own fields are in the last block only)
    let own = |p: usize| if sb.big_cp() { at(p + r32(at(p), CP_PACK_TOTAL) as usize - 1) } else { at(p) };
    let newest = packs.into_iter().filter(|&p| {
        let (c, total) = (at(p), r32(at(p), CP_PACK_TOTAL) as usize);
        let whole = || (3..=512).contains(&total) && durable::cp_block_valid(at(p + total - 1)) && r64(at(p + total - 1), CP_VER) == r64(c, CP_VER);
        durable::cp_block_valid(c) && (!(sb.big_cp() || cp_is_foreign(&sb, c)) || whole())
    }).max_by_key(|&p| r64(at(p), CP_VER)).unwrap();
    cp_is_foreign(&sb, own(newest))
}

/// One history of a volume, and power cuts in the second half of it.
struct Case<'a> { name: &'a str, start: &'a [u8], opts: &'a str, seed: u64, /** Cuts from the first write of the mount on. */ early: bool, full: bool, faults: bool, /** From the 50th step on nothing can move. */ no_room: bool, /** The disk is told about free blocks. */ trim: bool }

fn case<'a>(name: &'a str, start: &'a [u8], opts: &'a str, seed: u64) -> Case<'a> { Case { name, start, opts, seed, early: false, full: false, faults: false, no_room: false, trim: false } }

pub(super) fn run() {
    let tmp = Tmp::new();
    let new = tmp.mkfs();
    let first = env("F2FS_SEED0", 1) as u64;
    costs(&new);
    for opts in ["lxcp", "nolxcp"] { reservation(&tmp, &new, opts); }
    stale_mark(&new);
    emptied_segment(&new);
    controls(&tmp, &new);
    clean(&tmp, &new);
    broken_disk(&tmp, &new);
    many_files(&tmp, &new);
    for opts in ["lxcp", "nolxcp"] { for reserve in [false, true] { linux_room(&new, opts, reserve); } }
    for seed in 0..env("F2FS_FULL_SEEDS", 2) as u64 { apart(|| always_room(&tmp, &new, first + seed), "full many times"); }
    // Bitmaps over the place of the private area, and the SIT's in blocks of its own.
    let (big, mut payload) = (wide(&tmp), new.clone());
    for at in [0, 1] { w32(&mut payload, at * BLOCK_SIZE + 1024 + 1664, 1); }
    for (name, start) in [("large bitmaps", &big), ("cp_payload", &payload)] {
        cuts(&tmp, &case(name, start, "lxcp", first));
        let lx = crashed(start, "lxcp", first);
        cuts(&tmp, &Case { early: true, ..case(name, &lx, "nolxcp", first) });
    }
    // Made by Linux, with a checksum in every inode and other places for its addresses.
    if let Some(ext) = tmp.linux_mkfs("extra_attr,inode_checksum,flexible_inline_xattr", 64) {
        for seed in first..first + env("F2FS_SEEDS", 1) as u64 { for opts in ["lxcp", "nolxcp"] { cuts(&tmp, &case("extra area", &ext, opts, seed)); } }
    }
    for seed in first..first + env("F2FS_SEEDS", 1) as u64 {
        cuts(&tmp, &case("new volume", &new, "lxcp", seed));
        cuts(&tmp, &Case { full: true, ..case("full volume", &new, "lxcp", seed) });
        cuts(&tmp, &Case { faults: true, ..case("failed checkpoints", &new, "lxcp", seed) });
        cuts(&tmp, &Case { trim: true, ..case("discard", &new, "lxcp", seed) });
        cuts(&tmp, &Case { trim: true, full: true, ..case("discard on a full volume", &new, "lxcp", seed) });
        cuts(&tmp, &Case { no_room: true, ..case("no room", &new, "lxcp", seed) });
        cuts(&tmp, &Case { no_room: true, faults: true, ..case("no room after a commit that may have failed", &new, "lxcp", seed) });
        // From the old form to the new one after a crash, and back.
        let old = crashed(&new, "nolxcp", seed);
        cuts(&tmp, &Case { early: true, ..case("old form before", &old, "lxcp", seed) });
        let lx = crashed(&new, "lxcp", seed);
        cuts(&tmp, &Case { early: true, ..case("back to the old form", &lx, "nolxcp", seed) });
        cuts(&tmp, &Case { early: true, ..case("mounted after a crash", &lx, "lxcp", seed) });
        // A tool of Linux wrote its own checkpoint on ours.
        if let Some(linux) = by_linux(&tmp, &new, seed) {
            for opts in ["lxcp", "nolxcp"] { cuts(&tmp, &Case { early: true, ..case("Linux before", &linux, opts, seed) }); }
        }
    }
}

/// With one rule switched off ([`Break`]) these tests must fail, and without that the same case passes.
fn controls(tmp: &Tmp, new: &[u8]) {
    use durable::lxcp::{Break, BREAK};
    let random = |s| cuts(tmp, &case("new volume", new, "lxcp", s));
    let failed = |s| cuts(tmp, &Case { faults: true, ..case("failed checkpoints", new, "lxcp", s) });
    let unknown = |s| cuts(tmp, &Case { no_room: true, faults: true, ..case("no room after a commit that may have failed", new, "lxcp", s) });
    let cases: [(Break, &dyn Fn(u64)); 13] = [
        (Break::Node, &random), (Break::Dir, &random), (Break::Copy, &random), (Break::Orphans, &random), (Break::Commit, &random),
        (Break::Seal, &failed), (Break::Unknown, &failed), (Break::Fallback, &unknown),
        (Break::Room, &|s| always_room(tmp, new, s)), (Break::Limit, &|_| linux_room(new, "lxcp", false)),
        (Break::Kind, &|_| emptied_segment(new)), (Break::Mark, &|_| stale_mark(new)), (Break::Fallocate, &|_| reservation(tmp, new, "nolxcp")),
    ];
    let fails = |b: Break, f: &dyn Fn(u64), seed: u64| { let f = std::panic::AssertUnwindSafe(f); in_child(move || {
        let f = &f;
        std::panic::set_hook(std::boxed::Box::new(|_| {}));
        std::env::remove_var("F2FS_KEEP");
        std::env::remove_var("F2FS_SAVE");
        std::env::set_var("F2FS_CUTS", "24");
        BREAK.store(b as u32, core::sync::atomic::Ordering::Relaxed);
        f.0(seed);
        0
    }) != 0 };
    for (b, f) in cases {
        assert!((1..4).any(|seed| fails(b, f, seed)), "{b:?} is off, and no test notices it");
        assert!(!fails(Break::None, f, 1), "the case for {b:?} fails with every rule on");
    }
}

/// `fallocate` changes nodes and tables only: whatever part of the next checkpoint is on the disk, the last one is whole.
fn reservation(tmp: &Tmp, new: &[u8], opts: &str) {
    let (disk, f, _) = mount_opts(new.to_vec(), opts);
    let i = mk(&f, f.root(), "log0", false);
    let h = f.open(i, 2, &cx()).unwrap().0;
    let b = text(0, 0, 4096);
    // (the second one past the addresses in the inode, so there is a node more)
    for at in [0, 1000 * 4096] { f.write_file(i, h, at, b.as_ptr(), b.len(), &cx()).unwrap(); }
    f.sync_fs(true).unwrap();
    let base = disk.image();
    disk.record();
    f.fallocate_fh(i, h, 0, 0, 1000 * 4096, &cx()).unwrap();
    f.sync_fs(true).unwrap();
    let (log, flushes) = disk.recorded();
    for n in 0..=log.len() {
        let (img, what) = (cut(&base, &log, &flushes, n, || true), format!("\"{opts}\", fallocate, {n} of {} writes", log.len()));
        if opts == "lxcp" { sound(tmp, &img, &what); } else { tmp.fsck(&img, &what); }
    }
    f.release(i, h);
}

/// A segment emptied since the last checkpoint still is what that one says: no log of the other class begins in it.
fn emptied_segment(new: &[u8]) {
    let (_, f, port) = mount_opts(new.to_vec(), "lxcp");
    let i = mk(&f, f.root(), "log0", false);
    let h = f.open(i, 2, &cx()).unwrap().0;
    let b = text(0, 0, 8 << 20);
    f.write_file(i, h, 0, b.as_ptr(), b.len(), &cx()).unwrap();
    f.release(i, h);
    f.sync_fs(true).unwrap();
    f.unlink(f.root(), b"log0", false, &cx()).unwrap();
    let mut m = lock_vol(port).unwrap();
    let segs = m.sb.seg_cnt_main;
    let seg = (0..segs).find(|&s| {
        let (blk, o) = crate::sit_entry_loc(&m, s);
        let dev = m.dev;
        r16(m.cache.read(dev, blk), o) & crate::SIT_VBLOCKS_MASK == 0 && crate::prot_any(&m, s)
    }).expect("an emptied segment");
    let others: Vec<u32> = (0..segs).filter(|&s| s != seg).collect();
    let none = [(u32::MAX, 0); 6];
    assert_eq!(crate::lx_ssr_head(&mut m, &none, 4, &others), None);
}

/// A tool that changes a checkpoint of ours keeps the bytes it does not know, and gives the block a new checksum: the mark does not count.
fn stale_mark(new: &[u8]) {
    let img = crashed(new, "lxcp", 1);
    let sb = SbInfo::parse(img[..BLOCK_SIZE].try_into().unwrap()).unwrap();
    let mut b: [u8; BLOCK_SIZE] = img[sb.cp_blkaddr as usize * BLOCK_SIZE..][..BLOCK_SIZE].try_into().unwrap();
    assert!(durable::lxcp::mark(&b).is_some());
    let ver = r64(&b, CP_VER) + 1;
    w64(&mut b, CP_VER, ver);
    durable::cp_seal(&mut b);
    assert!(durable::lxcp::mark(&b).is_none());
}

/// The volume after a history that ends in the middle of its writes.
fn crashed(new: &[u8], opts: &str, seed: u64) -> Vec<u8> {
    let (disk, f, _) = mount_opts(new.to_vec(), opts);
    let mut w = Work::new(seed ^ 0x77, &f);
    for _ in 0..100 { w.step(&f, disk); }
    let base = disk.image();
    disk.record();
    for _ in 0..60 { w.step(&f, disk); }
    let (log, flushes) = disk.recorded();
    cut(&base, &log, &flushes, log.len() * 2 / 3, || true)
}

/// A volume of ours in the new form that a tool of Linux wrote on: `sload.f2fs` adds files and a checkpoint of its own.
fn by_linux(tmp: &Tmp, new: &[u8], seed: u64) -> Option<Vec<u8>> {
    let (disk, f, port) = mount_opts(new.to_vec(), "lxcp");
    let mut w = Work::new(seed ^ 0x99, &f);
    for _ in 0..200 { w.step(&f, disk); }
    for (i, h) in core::mem::take(&mut w.held) { f.release(i, h); }
    assert!(write_checkpoint(&mut lock_vol(port).unwrap(), true));
    let (p, dir) = (tmp.0.join("linux"), tmp.0.join("add"));
    let img = disk.image();
    std::fs::write(&p, &img).unwrap();
    for d in 0..3 {
        std::fs::create_dir_all(dir.join(format!("sub{d}"))).unwrap();
        for i in 0..70 { std::fs::write(dir.join(format!("sub{d}/l{i}")), text(99, 0, 777 * i)).unwrap(); }
    }
    let o = Command::new("sload.f2fs").arg("-f").arg(&dir).arg(&p).output().ok()?;
    let after = std::fs::read(&p).unwrap();
    let bad = linux_fsck(tmp, &after)?;
    assert!(o.status.success() && bad.is_empty() && for_linux(&after), "sload.f2fs: {} {bad:?}", String::from_utf8_lossy(&o.stdout));
    let sb = SbInfo::parse(after[..BLOCK_SIZE].try_into().unwrap()).unwrap();
    assert!(!lxcp_mark(&after, &sb), "a checkpoint of Linux is taken for ours");
    Some(after)
}

/// A volume with 62 NAT segments, so that the version bitmaps have 2 KiB: as on one of several TiB.
fn wide(tmp: &Tmp) -> Vec<u8> {
    let (src, p) = (repo().join("scripts/mkfs-f2fs-home.py"), tmp.0.join("wide"));
    let run = "import sys; p = sys.argv[1]; sys.path.insert(0, p.rsplit('/', 1)[0]); t = open(p).read(); a = 'ckpt_segs, nat_segs = 2, 2'; \
               assert t.count(a) == 1; sys.argv[1:] = ['create', sys.argv[2], '--size', '196M']; \
               exec(compile(t.replace(a, 'ckpt_segs, nat_segs = 2, 62'), p, 'exec'), {'__name__': '__main__', '__file__': p})";
    let o = Command::new("python3").arg("-c").arg(run).arg(&src).arg(&p).output().unwrap();
    assert!(o.status.success(), "{o:?}");
    let img = std::fs::read(p).unwrap();
    assert!(SbInfo::parse(img[..BLOCK_SIZE].try_into().unwrap()).unwrap().big_cp());
    img
}

/// More changed nodes than the cache may hold, without a sync: whatever it does then, no table and no node is written in place.
fn many_files(tmp: &Tmp, new: &[u8]) {
    let (disk, f, _) = mount_opts(new.to_vec(), "lxcp");
    let dirs: Vec<Ino> = (0..8).map(|k| mk(&f, f.root(), &format!("d{k}"), true)).collect();
    let files: Vec<Ino> = (0..2600).map(|k| mk(&f, dirs[k % 8], &format!("a{k}"), false)).collect();
    f.sync_fs(true).unwrap();
    let base = disk.image();
    disk.record();
    for (k, i) in files.iter().enumerate() {
        f.setattr(*i, &SetAttr { mask: sa::MODE, mode: 0o600 | (k as u32 & 0o77), ..SetAttr::default() }, &cx()).unwrap();
    }
    f.sync_fs(true).unwrap();
    let (log, flushes) = disk.recorded();
    std::eprintln!("LXCOST many files: {} blocks, {} flushes", log.len(), flushes.len());
    let mut rng = Rng(77);
    for k in 0..10 {
        let n = if k < 3 { log.len() - k } else { rng.below(log.len() + 1) };
        let share = rng.below(5);
        let img = cut(&base, &log, &flushes, n, || rng.below(4) < share);
        sound(tmp, &img, &format!("many files, {n} of {} writes", log.len()));
    }
}

/// Appends with fsync only, from about the limit on that Linux has for a volume. It counts what it recovers after the checkpoint
/// against `user_block_count`, and what has no room there is lost. `reserve`: blocks of fallocate instead of written ones.
fn linux_room(new: &[u8], opts: &str, reserve: bool) {
    let (disk, f, port) = mount_opts(new.to_vec(), opts);
    let append = |i: Ino, id: u64, at: usize, n: usize, sync: bool| {
        let h = f.open(i, 2, &cx()).unwrap().0;
        let b = text(id, at, n);
        assert_eq!(f.write_file(i, h, at as u64, b.as_ptr(), n, &cx()).unwrap(), n);
        if sync { f.fsync(i, h, false).unwrap(); }
        f.release(i, h);
    };
    let main = lock_vol(port).unwrap().sb.seg_cnt_main;
    let (limit, fill) = ((main as usize - 14) * 512, mk(&f, f.root(), "fill", false));
    for k in 0..(limit - 300) / 256 { append(fill, 9, k << 20, 1 << 20, false); }
    let log = mk(&f, f.root(), "log0", false);
    f.sync_fs(true).unwrap();
    for k in 0..20 {
        if reserve {
            let h = f.open(log, 2, &cx()).unwrap().0;
            f.fallocate_fh(log, h, 0, (k * 70 * BLOCK_SIZE) as u64, (70 * BLOCK_SIZE) as u64, &cx()).unwrap();
            f.fsync(log, h, false).unwrap();
            f.release(log, h);
        } else { append(log, 0, k * 70 * BLOCK_SIZE, 70 * BLOCK_SIZE, true); }
        let img = disk.image();
        // (some of them: all would be gigabytes)
        if [0, 13, 14, 19].contains(&k) { save(&img, &format!("{}-{opts}-{}", if reserve { "reserved" } else { "room" }, k + 1)); }
        AS_LINUX.store(true, core::sync::atomic::Ordering::Relaxed);
        let r = in_child(|| {
            let (_, f, port) = mount_opts(img.clone(), "nolxcp");
            let (has, user) = { let m = lock_vol(port).unwrap(); (m.valid_blocks + m.reserved_blocks, user_blocks(&img)) };
            if has > user { std::eprintln!("fsync {k}: {has} blocks after the recovery, but Linux may use {user}"); return 6; }
            let size = if reserve { Ok(f.getattr(lk(&f, f.root(), "log0").unwrap()).unwrap().size as usize) } else { log_size(&f, 0) };
            if size != Ok((k + 1) * 70 * BLOCK_SIZE) { return 7; }
            0
        });
        AS_LINUX.store(false, core::sync::atomic::Ordering::Relaxed);
        assert_eq!(r, 0, "\"{opts}\", fallocate: {reserve}, fsync {k}");
    }
}

/// Full to the last block again and again, by files, by data and by reservations, with all inodes and directories changed in between:
/// every checkpoint finds places for what it moves, and what is deleted can be used again.
fn always_room(tmp: &Tmp, new: &[u8], seed: u64) {
    let (disk, f, port) = mount_opts(new.to_vec(), "lxcp");
    let (r, c) = (f.root(), cx());
    let mut rng = Rng(seed * 2 + 1);
    let free = || { f.sync_fs(true).unwrap(); f.sync_fs(true).unwrap(); f.statfs().unwrap().bfree };
    let all = free();
    let dirs: Vec<Ino> = (0..40).map(|k| mk(&f, r, &format!("d{k}"), true)).collect();
    let buf = vec![0x77u8; 64 * BLOCK_SIZE];
    let mut files: Vec<(usize, u32, Ino)> = Vec::new();
    let mut n = 0;
    let what = |port| { let m = lock_vol(port).unwrap(); format!("{} segments empty, {} blocks reserved, {} nodes in {} segments", m.dur.ext_free, m.reserved_blocks, m.valid_nodes, m.node_segs) };
    for round in 0..60 {
        for _ in 0..rng.below(4) {
            match rng.below(6) {
                0 => for _ in 0..rng.below(1500) {
                    let d = rng.below(dirs.len());
                    n += 1;
                    match f.create(dirs[d], format!("f{n}").as_bytes(), NewNode::Reg, 0o644, &c) { Ok(e) => files.push((d, n, e.ino)), Err(e) => { assert_eq!(e, ENOSPC); break; } }
                },
                1 | 2 => if !files.is_empty() {
                    let i = files[rng.below(files.len())].2;
                    let h = f.open(i, 2, &c).unwrap().0;
                    let mut at = f.getattr(i).unwrap().size;
                    if rng.below(3) == 0 { let _ = f.fallocate_fh(i, h, 0, at, (rng.below(40) as u64) << 20, &c); }
                    while let Ok(k) = f.write_file(i, h, at, buf.as_ptr(), buf.len(), &c) { at += k as u64; if k < buf.len() || rng.below(60) == 0 { break; } }
                    f.release(i, h);
                },
                3 => for (k, (_, _, i)) in files.iter().enumerate() { let _ = f.setattr(*i, &SetAttr { mask: sa::MODE, mode: 0o600 | (k as u32 + round) & 0o77, ..SetAttr::default() }, &c); },
                4 => for _ in 0..rng.below(files.len() + 1) { let k = rng.below(files.len()); let (d, n, _) = files.swap_remove(k); f.unlink(dirs[d], format!("f{n}").as_bytes(), false, &c).unwrap(); },
                _ => for x in files.iter_mut() { if rng.below(4) == 0 { let to = rng.below(dirs.len()); if f.rename_x(dirs[x.0], format!("f{}", x.1).as_bytes(), dirs[to], format!("f{}", x.1).as_bytes(), RenameFlags(0), &c).is_ok() { x.0 = to; } } },
            }
        }
        if let Err(e) = f.sync_fs(true) { std::panic!("round {round}, seed {seed}: a checkpoint found no room: {e:?}; {}", what(port)); }
    }
    assert!(lock_vol(port).unwrap().dur.lx.is_some(), "seed {seed}: fell back to the old form");
    sound(tmp, &disk.image(), "after it was full many times");
    save(&disk.image(), &format!("full_many_times-{seed}"));
    for (d, n, _) in files { f.unlink(dirs[d], format!("f{n}").as_bytes(), false, &c).unwrap(); }
    for k in 0..40 { f.unlink(r, format!("d{k}").as_bytes(), true, &c).unwrap(); }
    // (the root directory keeps the blocks its names took)
    let now = free();
    assert!(now + 4 >= all, "{now} blocks free, {all} at first; {}", what(port));
    sound(tmp, &disk.image(), "emptied");
}

/// Unmounted: clean, for Linux, for us, and for a server that does not know the form (it reads what Linux reads).
fn clean(tmp: &Tmp, new: &[u8]) {
    let (disk, f, port) = mount_opts(new.to_vec(), "lxcp");
    let mut w = Work::new(3, &f);
    for _ in 0..200 { w.step(&f, disk); }
    for (i, h) in core::mem::take(&mut w.held) { f.release(i, h); }
    assert!(write_checkpoint(&mut lock_vol(port).unwrap(), true));
    let img = disk.image();
    sound(tmp, &img, "unmounted");
    let all: Vec<Promise> = w.logs.iter().map(|(&id, &size)| Promise { at: 0, id, size }).collect();
    let old = mounted(tmp, &img, "nolxcp", &all, "unmounted");
    tmp.fsck(&old, "unmounted, back to the old form");
    AS_LINUX.store(true, core::sync::atomic::Ordering::Relaxed);
    let other = mounted(tmp, &img, "nolxcp", &all, "unmounted, for a server that does not know the form");
    AS_LINUX.store(false, core::sync::atomic::Ordering::Relaxed);
    tmp.fsck(&other, "unmounted, written by a server that does not know the form");
    // A read-only mount writes nothing, and can be made writable in either form.
    for opts in ["lxcp", "nolxcp"] {
        let crash = crashed(new, "lxcp", 5);
        let d = Disk::new(crash.clone());
        let port = crate::mount_with_opts(drivers::blkdev::register(d).unwrap(), "/m", 0, true, opts).expect("mount");
        let f = F2fsFs::new(port, false);
        assert!(f.getattr(f.root()).is_ok() && d.image() == crash, "a read-only mount wrote");
        assert_eq!(remount_by_port(port, false, None), 0);
        mk(&f, f.root(), "after", false);
        f.sync_fs(true).unwrap();
        if opts == "lxcp" { sound(tmp, &d.image(), "remounted"); } else { tmp.fsck(&d.image(), "remounted"); }
    }
}

/// The disk fails for good at some write: what is on it is a volume as after a power cut.
fn broken_disk(tmp: &Tmp, new: &[u8]) {
    for left in [0, 1, 3, 8, 20, 35, 60, 90] {
        let (disk, f, _) = mount_opts(new.to_vec(), "lxcp");
        let id = 1;
        let i = mk(&f, f.root(), "log1", false);
        let h = f.open(i, 2, &cx()).unwrap().0;
        let mut size = 0;
        let mut promised = 0;
        for k in 0..60 {
            if k == 10 { disk.writes_left.store(left, core::sync::atomic::Ordering::Relaxed); }
            let b = text(id, size, 5000);
            match f.write_file(i, h, size as u64, b.as_ptr(), b.len(), &cx()) { Ok(n) => size += n, Err(_) => break }
            let _ = f.create(f.root(), format!("x{k}").as_bytes(), NewNode::Reg, 0o644, &cx());
            if k % 3 == 2 { if f.sync_fs(true).is_err() { break; } promised = size; }
            else { if f.fsync(i, h, false).is_err() { break; } promised = size; }
        }
        assert!(promised < 60 * 5000, "the disk did not fail");
        let img = disk.image();
        let what = format!("a disk that fails after {left} writes");
        sound(tmp, &img, &what);
        sound(tmp, &mounted(tmp, &img, "lxcp", &[Promise { at: 0, id, size: promised }], &what), &what);
    }
}

/// Blocks written and flushes for one checkpoint and one fsync, in both forms (shown with `--nocapture`).
fn costs(new: &[u8]) {
    for opts in ["nolxcp", "lxcp"] {
        let (disk, f, _) = mount_opts(new.to_vec(), opts);
        let r = f.root();
        let dirs: Vec<Ino> = (0..20).map(|k| mk(&f, r, &format!("d{k}"), true)).collect();
        let files: Vec<Ino> = (0..400).map(|k| mk(&f, dirs[k % 20], &format!("f{k}"), false)).collect();
        let b = vec![0x33u8; 8 * BLOCK_SIZE];
        for i in &files { let h = f.open(*i, 2, &cx()).unwrap().0; f.write_file(*i, h, 0, b.as_ptr(), b.len(), &cx()).unwrap(); f.release(*i, h); }
        f.sync_fs(true).unwrap();
        f.sync_fs(true).unwrap();
        let measure = |what: &str, go: &dyn Fn()| {
            disk.record();
            go();
            let (log, flushes) = disk.recorded();
            // (a flush right after a flush costs nothing: FUA and PREFLUSH together)
            let mut n = flushes.clone();
            n.dedup();
            std::eprintln!("LXCOST {opts:6} {what:45} {:4} blocks, {} flushes", log.len(), n.len());
        };
        measure("sync, one file created", &|| { mk(&f, dirs[0], "one", false); f.sync_fs(true).unwrap(); });
        measure("sync, 1 block changed in each of 10 files", &|| {
            for i in &files[..10] { let h = f.open(*i, 2, &cx()).unwrap().0; f.write_file(*i, h, 0, b.as_ptr(), BLOCK_SIZE, &cx()).unwrap(); f.release(*i, h); }
            f.sync_fs(true).unwrap();
        });
        measure("sync, 1 block appended to each of 200 files", &|| {
            for i in &files[..200] { let h = f.open(*i, 2, &cx()).unwrap().0; f.write_file(*i, h, 8 * 4096, b.as_ptr(), BLOCK_SIZE, &cx()).unwrap(); f.release(*i, h); }
            f.sync_fs(true).unwrap();
        });
        measure("fsync after one block appended", &|| {
            let h = f.open(files[300], 2, &cx()).unwrap().0;
            f.write_file(files[300], h, 8 * 4096, b.as_ptr(), BLOCK_SIZE, &cx()).unwrap();
            f.fsync(files[300], h, false).unwrap();
            f.release(files[300], h);
        });
    }
}

fn cuts(tmp: &Tmp, c: &Case) { apart(|| cut_all(tmp, c), c.name) }

/// In a process of its own: a RAM disk stays in memory until the process ends.
fn apart(f: impl Fn(), what: &str) {
    let f = std::panic::AssertUnwindSafe(f);
    assert_eq!(in_child(move || { let f = &f; f.0(); 0 }), 0, "{what} failed, see above");
}

fn cut_all(tmp: &Tmp, c: &Case) {
    let (seed, relaxed) = (c.seed, core::sync::atomic::Ordering::Relaxed);
    let (disk, f, port) = {
        let d = Disk::new(c.start.to_vec());
        if c.early { d.record(); }
        let port = crate::mount_with_opts(drivers::blkdev::register(d).unwrap(), "/m", 0, false, c.opts).expect("mount");
        (d, F2fsFs::new(port, false), port)
    };
    let dev = lock_vol(port).unwrap().dev;
    let mut w = if c.early { Work { rng: Rng(seed * 2 + 9), logs: BTreeMap::new(), dirs: vec![f.root()], promises: Vec::new(), held: Vec::new(), n: 100 } } else { Work::new(seed, &f) };
    if c.early {
        // The files of the history before it, as they are now.
        for id in 0..12 { if let Ok(n) = log_size(&f, id) { w.logs.insert(id, n); } }
        w.logs = (0..w.logs.len() as u64).map_while(|id| w.logs.get(&id).map(|n| (id, *n))).collect();
    }
    if c.full {
        // Up to the last few blocks, with holes left by files that went.
        let i = mk(&f, f.root(), "fill", false);
        let h = f.open(i, 2, &cx()).unwrap().0;
        for k in 0..900 { let _ = f.create(f.root(), format!("n{k}").as_bytes(), NewNode::Reg, 0o644, &cx()); }
        let b = vec![0x5Au8; 64 * BLOCK_SIZE];
        let mut at = 0;
        while let Ok(n) = f.write_file(i, h, at, b.as_ptr(), b.len(), &cx()) { at += n as u64; if n < b.len() { break; } }
        for k in (0..900).filter(|k| k % 7 == 0) { let _ = f.unlink(f.root(), format!("n{k}").as_bytes(), false, &cx()); }
        f.sync_fs(true).unwrap();
        f.release(i, h);
    }
    if !c.early { for _ in 0..150 { w.step(&f, disk); } }
    if c.faults && !c.no_room { durable::test_faults(dev, true, 3); }
    // FITRIM, and the `discard` option without its thread. What was discarded reads as something else (`Disk::discard`).
    let mut trimmed = 0;
    if c.trim { lock_vol(port).unwrap().trim_queue = crate::trim_scan::Queue::new(4096); }
    let mut window = 0..0;
    let base = if c.early { c.start.to_vec() } else { disk.image() };
    for p in &mut w.promises { p.at = 0; }
    if !c.early { disk.record(); }
    for k in 0..if c.early { 40 } else { 150 } {
        if c.faults && c.no_room {
            // All cuts from that commit on until the next one is through.
            if k == 49 {
                mk(&f, f.root(), "unknown", false);
                durable::test_faults(dev, false, 1);
                assert!(f.sync_fs(true).is_err() && lock_vol(port).unwrap().dur.commit_unknown);
                durable::test_faults(dev, false, 0);
                durable::lxcp::NO_ROOM.store(true, relaxed);
                window.start = disk.written();
                f.sync_fs(true).unwrap();
                window.end = disk.written() + 1;
            }
        } else if c.faults && k % 20 == 19 { durable::test_faults(dev, true, 1 + k as u64 / 20 % 3); }
        if c.no_room && k == 50 { durable::lxcp::NO_ROOM.store(true, relaxed); }
        w.step_with(&f, disk, c.faults);
        if c.trim {
            assert!(crate::trim::online(port));
            if k % 12 == 5 {
                let (lock, end) = { let m = lock_vol(port).unwrap(); (m.trim_lock.clone(), m.sb.main_blkaddr as u64 + m.sb.seg_cnt_main as u64 * m.sb.blocks_per_seg as u64) };
                trimmed += crate::trim::trim_volume(port, dev, &lock, (0, end), 1).unwrap();
            }
        }
    }
    assert_eq!(trimmed > 0, c.trim);
    durable::lxcp::NO_ROOM.store(false, relaxed);
    durable::test_faults(dev, false, 0);
    assert_eq!(lock_vol(port).unwrap().dur.lx.is_some(), c.opts == "lxcp" && !c.no_room, "{}", c.name);
    let (log, flushes) = disk.recorded();
    assert!(flushes.len() > 5, "{}: {}", c.name, flushes.len());
    let mut rng = Rng(seed ^ 0x5DEE_CE66_D1CE_4E5B);
    let mut window = window.map(Some);
    for k in 0..env("F2FS_CUTS", 5) + window.len() {
        // Half of them next to a flush, where a promise is youngest.
        let n = if let Some(n) = window.next().flatten() { n } else if k % 2 == 0 { flushes[rng.below(flushes.len())] } else { rng.below(log.len() + 1) };
        let share = rng.below(5);
        let img = cut(&base, &log, &flushes, n, || rng.below(4) < share);
        let what = format!("{}, seed {seed}, {n} of {} writes, {share}/4 of the last", c.name, log.len());
        // The promise was given after the flush that ended at `at`.
        let held: Vec<Promise> = w.promises.iter().filter(|p| p.at <= n).copied().collect();
        let linux = for_linux(&img);
        save(&img, &format!("{}-{}-{seed}-{k}{}", c.name, c.opts, if linux { "" } else { "-old" }));
        assert!(linux || c.early || c.no_room || c.opts == "nolxcp", "{what}: not in Linux's form");
        lxcp_mark(&img, &SbInfo::parse(img[..BLOCK_SIZE].try_into().unwrap()).unwrap());
        if linux && std::env::var("F2FS_WHY").is_ok() && linux_fsck(tmp, &img).is_some_and(|b| !b.is_empty()) { why(tmp, &base, &log, &flushes, n); }
        check(c, tmp, &img, &what);
        let back = k % 4 == 3;
        let after = mounted(tmp, &img, if back { "nolxcp" } else { "lxcp" }, &held, &what);
        assert!(back || for_linux(&after));
        check(c, tmp, &after, &format!("{what}, mounted and written"));
        // As Linux reads it: the bitmaps, and the chain of nodes instead of our records. (Its fsync does not vouch for data written
        // since the last flush of a cut that dropped some of it.)
        if share == 4 && linux {
            AS_LINUX.store(true, relaxed);
            let r = in_child(|| {
                let (_, f, port) = mount_opts(img.clone(), "nolxcp");
                // What Linux recovers has room within the limit that the checkpoint gives.
                let (has, user) = { let m = lock_vol(port).unwrap(); (m.valid_blocks + m.reserved_blocks, user_blocks(&img)) };
                if has > user { std::eprintln!("{has} blocks after the recovery, but Linux may use {user}"); return 6; }
                for p in &held { match log_size(&f, p.id) { Ok(n) if n >= p.size => {} r => { std::eprintln!("log{}: {r:?}, promised {}", p.id, p.size); return 3; } } }
                0
            });
            AS_LINUX.store(false, relaxed);
            if r != 0 { keep(&img); }
            assert_eq!(r, 0, "{what}, read as Linux does");
        }
    }
}

/// Every checker that can read it.
fn check(c: &Case, tmp: &Tmp, img: &[u8], what: &str) {
    // (`fsck-f2fs.py` knows neither Linux's inline files nor its journals)
    let ours = c.name != "Linux before";
    match (for_linux(img), ours) {
        (true, true) => sound(tmp, img, what),
        (true, false) => if let Some(bad) = linux_fsck(tmp, img) { if !bad.is_empty() { keep(img); std::panic!("{what}: fsck.f2fs: {bad:#?}"); } },
        (false, true) => tmp.fsck(img, what),
        (false, false) => {}
    }
}
fn lxcp_mark(img: &[u8], sb: &SbInfo) -> bool {
    let at = |k: u32| -> [u8; BLOCK_SIZE] { img[(sb.cp_blkaddr + k * (sb.seg_cnt_ckpt / 2 * sb.blocks_per_seg)) as usize * BLOCK_SIZE..][..BLOCK_SIZE].try_into().unwrap() };
    let (a, b) = (at(0), at(1));
    let has = [&a, &b].map(|b| durable::lxcp::mark(b).is_some());
    // Linux tells the fsync chains of two checkpoints apart by this, too.
    assert!(has != [true; 2] || r32(&a, BLOCK_SIZE - 4) != r32(&b, BLOCK_SIZE - 4), "two checkpoints with the same checksum");
    has[(r64(&a, CP_VER) <= r64(&b, CP_VER)) as usize]
}
