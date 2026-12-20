//! xfsbmap: host driver for the file data path (lane xfsbmap): write / writeback / fsync, truncate,
//! punch and fallocate over the block mapping (extents <-> btree, unwritten extents) with the
//! page-cache model of `xfs_log::Files`. Images are regular files made by tests/xfs/allocimg.sh.
//!   xfsbmap events BASE SEED                 run the seeded workload, print "events N commits C marks M"
//!   xfsbmap crash BASE OUT SEED K MODE RSEED  OUT = BASE + the writes that survive a crash after K
//!                                            journal events (K >= 1000000: right after the data writes of the
//!                                            (K - 1000000)-th new extent); OUT.manifest = expected states
//!   xfsbmap final BASE OUT SEED              workload + clean unmount applied to OUT
//!   xfsbmap state IMG MANIFEST [replay]      which snapshot IMG matches (extents, sizes) and whether the
//!                                            content of every written extent is data that file ever had
//!   xfsbmap selftest BASE SEED               workload that verifies every AG and the files after every op
//! Env XFSBMAP_SCEN: "" mixed, "btree" sparse writes (extent list <-> btree), "deep" two-level tree,
//! "unwr" preallocation and conversion, "stale" free then reuse of blocks that hold other files' data.
//! Env XFSBMAP_BUI (scenario "bui"): move (default) = block moves between files by BUI unmap + BUI map;
//! punch | both add punches by BUI unmap + EFI free, which Linux's recovery refuses in a few crash states
//! (open, see tests/xfs/README.md).
//! Env XFSBMAP_BREAK: written | convfirst | noconv | noroot | normap | nobud (deliberate bugs, see xfs_log::Brk).
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::FileExt;
use xfs_core::read::Fs;
use xfs_core::sb::Superblock;
use xfs_log::*;

#[path = "../tests/common/sim.rs"]
mod sim;
use sim::*;

fn scen() -> String {
    std::env::var("XFSBMAP_SCEN").unwrap_or_default()
}

/// The bytes of block `off` of file `ino` written in generation `gen`.
fn pat(ino: u64, off: u64, gen: u64, bs: usize) -> Vec<u8> {
    let mut v = vec![0u8; bs];
    v[0..8].copy_from_slice(&ino.to_le_bytes());
    v[8..16].copy_from_slice(&off.to_le_bytes());
    v[16..24].copy_from_slice(&gen.to_le_bytes());
    let mut r = Rng((ino ^ off.rotate_left(17) ^ gen.rotate_left(33)) | 1);
    for c in v[24..].chunks_mut(8) {
        let x = r.next().to_le_bytes();
        c.copy_from_slice(&x[..c.len()]);
    }
    v
}

struct RwFile(File);
impl BlockDev for RwFile {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        buf.fill(0);
        self.0.read_at(buf, daddr * 512).map_err(|_| LogError::Io)?;
        Ok(())
    }
}
impl LogDev for RwFile {
    fn write(&mut self, daddr: u64, data: &[u8], _p: bool, _f: bool) -> Result<()> {
        self.0.write_all_at(data, daddr * 512).map_err(|_| LogError::Io)
    }
    fn flush(&mut self) -> Result<()> {
        self.0.sync_data().map_err(|_| LogError::Io)
    }
}
struct Raw<'a>(&'a File);
impl BlockDev for Raw<'_> {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        buf.fill(0);
        self.0.read_at(buf, daddr * 512).map_err(|_| LogError::Io)?;
        Ok(())
    }
}
struct View {
    f: File,
    rec: Option<std::rc::Rc<Recovered>>,
}
impl xfs_core::read::BlockDev for View {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> xfs_core::Result<()> {
        match &self.rec {
            Some(r) => r.read(&Raw(&self.f), daddr, buf).map_err(|_| xfs_core::Error::Io),
            None => {
                buf.fill(0);
                self.f.read_at(buf, daddr * 512).map_err(|_| xfs_core::Error::Io)?;
                Ok(())
            }
        }
    }
}

struct OvR {
    f: File,
    rec: Option<std::rc::Rc<Recovered>>,
}
impl BlockDev for OvR {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        match &self.rec {
            Some(r) => r.read(&Raw(&self.f), daddr, buf),
            None => Raw(&self.f).read(daddr, buf),
        }
    }
}

static BSZ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1024);
fn open_sb(f: &File) -> Superblock {
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    let sb = Superblock::open(&b).expect("superblock").0;
    BSZ.store(sb.blocksize as u64, std::sync::atomic::Ordering::Relaxed);
    sb
}

/// An op that ran out of space is not a failure in the scenarios that fill the fs: the dirty
/// pages of the file are dropped (its mapped part stays).
fn nsp<T>(r: Result<T>, fs: &mut Files, xl: &XLog<SimDev>, ino: u64, hits: &mut u32) -> Option<T> {
    match r {
        Ok(v) => Some(v),
        Err(LogError::NoSpace) => {
            *hits += 1;
            fs.drop_dirty(xl, ino).expect("drop_dirty");
            None
        }
        Err(e) => panic!("{:?}", e),
    }
}



/// The text form of a state. Linux trims unwritten blocks beyond EOF of an inode without the
/// PREALLOC flag when it inactivates it (speculative preallocation), which a mount of a crash
/// image can do: those extents are left out on both sides.
fn snap_lines(s: &Snap) -> Vec<String> {
    s.files
        .iter()
        .map(|(i, (sz, fl, es))| {
            let bs = BSZ.load(std::sync::atomic::Ordering::Relaxed);
            let es: Vec<&Ext> = es.iter().filter(|e| !(e.unw && fl & DIFLAG_PREALLOC == 0 && e.off * bs >= *sz)).collect();
            format!("F {} {} {} {}", i, sz, fl & DIFLAG_PREALLOC, es.iter().map(|e| format!("{}:{}:{}:{}", e.off, e.fsb, e.len, e.unw as u8)).collect::<Vec<_>>().join(","))
        })
        .collect()
}

struct Run {
    journal: Vec<Ev>,
    files: Files,
    acks: Vec<(usize, usize)>,
    inos: Vec<u64>,
    marks: Vec<usize>,
}

struct Cfg {
    unmount: bool,
    verify: bool,
}

/// The base image's empty regular files (the workload's files): 12 of them.
fn prelude(base: &str) -> (File, Superblock, Vec<u64>) {
    let f = File::open(base).unwrap();
    let sb = open_sb(&f);
    let fsv = Fs::open(View { f: File::open(base).unwrap(), rec: None }).unwrap();
    let mut inos = Vec::new();
    for ag in 0..sb.agcount {
        for i in fsv.allocated_inodes(ag).unwrap() {
            let ip = fsv.iget(i).unwrap();
            if i > sb.rsumino && ip.d.is_reg() && ip.d.nextents == 0 && ip.d.format == 2 && ip.d.size == 0 && ip.d.data_fork_size(&sb) / 16 >= 4 {
                inos.push(i);
            }
        }
    }
    inos.truncate(12);
    assert!(inos.len() >= 12, "image needs empty regular files (tests/xfs/allocimg.sh)");
    (f, sb, inos)
}

fn brk() -> Brk {
    let b = std::env::var("XFSBMAP_BREAK").unwrap_or_default();
    Brk { written: b == "written", convfirst: b == "convfirst", noconv: b == "noconv" }
}

fn workload(base: &str, seed: u64, cfg: &Cfg) -> Run {
    let (f, sb, inos) = prelude(base);
    let mut dev = SimDev::new(f);
    dev.fail_write = None;
    let mut xl = XLog::open(dev, sb.clone()).expect("open log");
    // a tiny cache: eviction and reloads run all the time
    if let Some(n) = std::env::var("XFS_CACHE_MAX").ok().and_then(|v| v.parse().ok()) {
        xl.cache_max = n;
    }
    xl.wr_break = std::env::var("XFSWR_BREAK").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let b = std::env::var("XFSBMAP_BREAK").unwrap_or_default();
    BROKEN_NO_ROOT.store(b == "noroot", std::sync::atomic::Ordering::Relaxed);
    BROKEN_NO_BMBT_RMAP.store(b == "normap", std::sync::atomic::Ordering::Relaxed);
    BROKEN_NO_BUD.store(b == "nobud", std::sync::atomic::Ordering::Relaxed);
    if seed % 4 == 3 {
        xl.iclog_bytes = 2048;
    }
    let sc = scen();
    let dn: u64 = std::env::var("XFSBMAP_DEEP_N").ok().and_then(|v| v.parse().ok()).unwrap_or(1400);
    let mut nospace = 0u32;
    if sc == "multiag" {
        ALLOC_PREF.store(ALLOC_DESCEND, std::sync::atomic::Ordering::Relaxed);
    }
    let mut fs = Files::new(&mut xl, &inos, pat).expect("files");
    fs.brk = brk();
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut acks = vec![(0usize, 0usize)];
    let mut gen = 0u64;
    let mut cpseen = 0u64;
    // blocks of file offsets the ops draw from
    let range: u64 = match sc.as_str() {
        "btree" => 1500,
        "deep" => 3 * dn + 200,
        "unwr" => 160,
        "multiag" => 400,
        "full" => 300,
        "bui" => 24,
        _ => 48,
    };
    let steps: usize = match sc.as_str() {
        "btree" => 420,
        "deep" => dn as usize + 350,
        "stale" => 220,
        "multiag" => 260,
        "full" => 200,
        "bui" => 200,
        _ => 160,
    };
    let ack = |xl: &XLog<SimDev>, fs: &Files, acks: &mut Vec<(usize, usize)>| acks.push((xl.dev.journal.len(), fs.snaps.len() - 1));
    for step in 0..steps {
        let c0 = fs.snaps.len() - 1;
        let ino = match sc.as_str() {
            "deep" => inos[0],
            "btree" | "bui" => inos[rng.below(3) as usize],
            _ => inos[rng.below(inos.len() as u64) as usize],
        };
        fs.force_intents = rng.below(4) == 0;
        let r = rng.below(100);
        let (fb, len) = (rng.below(range), 1 + rng.below(4));
        let phase_stale = sc == "stale";
        // scenario drivers
        let op = match sc.as_str() {
            "deep" => {
                if step < dn as usize {
                    10 // isolated single blocks, every third block: one extent each
                } else if step < dn as usize + 100 {
                    60
                } else {
                    r
                }
            }
            "btree" => match r {
                0..=59 => 10,
                60..=69 => 45,
                70..=79 => 60,
                80..=84 => 70,
                _ => r,
            },
            "bui" => match r {
                0..=39 => 10,
                55..=72 => 200,
                73..=90 => 201,
                _ => r,
            },
            "multiag" => match r {
                0..=59 => 10,
                60..=64 => 60,
                _ => r,
            },
            "full" => {
                if step == 0 {
                    300
                } else if step < 6 {
                    60
                } else {
                    match r {
                        0..=69 => 10,
                        70..=79 => 60,
                        _ => r,
                    }
                }
            }
            "unwr" => match r {
                0..=29 => 75, // fallocate
                30..=69 => 10,
                _ => r,
            },
            "stale" => {
                if step < 60 {
                    10
                } else if step < 100 {
                    if step % 3 == 0 { 70 } else { 60 }
                } else if step == 100 {
                    90
                } else {
                    r
                }
            }
            _ => r,
        };
        let _ = phase_stale;
        let (fb, len) = if sc == "deep" && step < dn as usize { (3 * step as u64, 1) } else { (fb, len) };
        match op {
            0..=39 => {
                for k in 0..len {
                    gen += 1;
                    fs.write(ino, (fb + k) % range, gen);
                }
                if (sc == "deep" && step < dn as usize && step % 20 == 19) || (sc != "deep" && rng.below(3) == 0) {
                    let r = fs.writeback(&mut xl, ino);
                    nsp(r, &mut fs, &xl, ino, &mut nospace);
                }
            }
            40..=54 => {
                let r = fs.fsync(&mut xl, ino);
                if nsp(r, &mut fs, &xl, ino, &mut nospace).is_some() {
                    ack(&xl, &fs, &mut acks);
                }
            }
            55..=64 => fs.punch(&mut xl, ino, fb, len * 2).expect("punch"),
            65..=71 => {
                let cur = fs.size[&ino];
                fs.truncate(&mut xl, ino, if cur == 0 { 0 } else { rng.below(cur + 1) }).expect("truncate");
            }
            72..=81 => {
                let r = fs.fallocate(&mut xl, ino, fb, len * 3, rng.below(2) == 0);
                nsp(r, &mut fs, &xl, ino, &mut nospace);
            }
            82..=87 => {
                let r = fs.writeback(&mut xl, ino);
                nsp(r, &mut fs, &xl, ino, &mut nospace);
            }
            300 => {
                // fill the file system: one file takes all but a few blocks
                let mut tp = xl.trans_alloc(512).unwrap();
                let mut free = 0u64;
                for ag in 0..sb.agcount {
                    free += Alloc::new(&mut xl, &mut tp).agf_get(ag, 52).unwrap() as u64;
                }
                xl.trans_cancel(tp).unwrap();
                // Linux refuses to mount (ENOSPC) a filesystem whose AGs have less free space than their
                // metadata reserve (rmapbt, refcountbt: ~3000 blocks per 256 MiB AG at 4 KiB, which the
                // writer does not account yet), so the oracle could not replay a crash image taken after
                // the fill: leave that reserve free on the 4 KiB-block image.
                let margin = if sb.blocksize >= 4096 { 4000 * sb.agcount as u64 } else { 0 };
                let want = free.saturating_sub(300 + 8 * sb.agcount as u64 + margin);
                let r = fs.fallocate(&mut xl, inos[0], 0, want, true);
                nsp(r, &mut fs, &xl, inos[0], &mut nospace);
            }
            88..=91 => {
                xl.log_force().expect("force");
                ack(&xl, &fs, &mut acks);
            }
            92..=95 => {
                xl.log_force().expect("force");
                ack(&xl, &fs, &mut acks);
                xl.ail_push_all().expect("ail");
            }
            201 if std::env::var("XFSBMAP_BUI").map_or(true, |v| v != "punch") => {
                let dst = inos[rng.below(3) as usize];
                if dst != ino {
                    fs.move_bui(&mut xl, ino, fb, dst, rng.below(range)).expect("move_bui");
                }
            }
            200 | 201 => {}
            _ => {
                let c = fs.size[&ino];
                fs.truncate(&mut xl, ino, c / 2).expect("truncate");
            }
        }
        if cfg.verify {
            let mut tp = xl.trans_alloc(512).unwrap();
            for ag in 0..sb.agcount {
                if let Err(e) = Alloc::new(&mut xl, &mut tp).verify_ag(ag) {
                    panic!("step {} ag {}: {:?}", step, ag, e);
                }
            }
            xl.trans_cancel(tp).unwrap();
        }
        if cpseen != xl.stats.checkpoints {
            // a checkpoint written during the step holds every commit made before the step began
            // (the later ones of the step may or may not be in it)
            cpseen = xl.stats.checkpoints;
            acks.push((xl.dev.journal.len(), c0));
        }
    }
    // every file synced at the end: the device holds exactly what the page cache has
    for &i in &inos {
        let r = fs.fsync(&mut xl, i);
        nsp(r, &mut fs, &xl, i, &mut nospace);
    }
    fs.verify(&xl).expect("verify");
    ack(&xl, &fs, &mut acks);
    if cfg.unmount {
        xl.unmount().expect("unmount");
    }
    if std::env::var("XFSBMAP_DBG").is_ok() {
        eprintln!("DBG ail {} cil {}", xl.ail_len(), xl.cil_len());
        for &i in &inos {
            let (daddr, len, off) = xl.inode_cluster(i);
            let mut last_w: Option<Vec<u8>> = None;
            for e in &xl.dev.journal {
                if let Ev::W { daddr: d, data, .. } = e {
                    if *d <= daddr && daddr + len as u64 <= *d + (data.len() / 512) as u64 {
                        last_w = Some(data[((daddr - *d) as usize) * 512..][..len as usize * 512].to_vec());
                    }
                }
            }
            let iv = xl.inode_view(i).unwrap();
            match last_w {
                Some(b) => {
                    let disk = &b[off as usize..off as usize + iv.len()];
                    if disk[176..] != iv[176..] || disk[..100] != iv[..100] {
                        eprintln!("DBG ino {} home copy differs from the cache: fork {} core {}", i, disk[176..] != iv[176..], disk[..100] != iv[..100]);
                    }
                }
                None => eprintln!("DBG ino {} never written home", i),
            }
        }
        let last = fs.snaps.last().unwrap();
        for &i in &inos {
            let (fk, sz) = load_ro(&xl, i).unwrap();
            if last.files[&i].0 != sz || last.files[&i].2 != fk.exts {
                eprintln!("DBG ino {} snapshot {:?} cache {:?} {:?}", i, last.files[&i], sz, fk.exts);
            }
        }
    }
    {
        use std::sync::atomic::Ordering::Relaxed;
        let st = &xfs_log::STATS;
        eprintln!("nospace {}", nospace);
        eprintln!("bmap max_extents {} max_levels {} tree_stores {} tree_to_extents {}", st[0].load(Relaxed), st[1].load(Relaxed), st[2].load(Relaxed), st[3].load(Relaxed));
    }
    eprintln!("stats {:?} head {:?} tail {:?}", xl.stats, xl.head(), xl.tail());
    let journal = xl.dev.journal.clone();
    let marks = xl.dev.marks.clone();
    Run { journal, files: fs, acks, inos, marks }
}

fn copy_sparse(src: &str, dst: &str) -> File {
    let _ = std::fs::remove_file(dst);
    let st = std::process::Command::new("cp").args(["--sparse=always", src, dst]).status().unwrap();
    assert!(st.success());
    OpenOptions::new().read(true).write(true).open(dst).unwrap()
}

fn write_manifest(path: &str, r: &Run, acked: usize, all: bool) {
    let mut m = File::create(format!("{}.manifest", path)).unwrap();
    writeln!(m, "inodes {}", r.inos.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(" ")).unwrap();
    writeln!(m, "acked {}", acked).unwrap();
    for (j, s) in r.files.snaps.iter().enumerate() {
        if !all && j + 1 != r.files.snaps.len() {
            continue;
        }
        writeln!(m, "snap {}", j).unwrap();
        for l in snap_lines(s) {
            writeln!(m, "{}", l).unwrap();
        }
    }
    for w in &r.files.writes {
        writeln!(m, "W {} {} {} {} {} {} {}", w.ino, w.fb, w.fsb, w.gen, w.w, w.pino, w.pfb).unwrap();
    }
}

/// The recovered image's files in the manifest's text form.
fn read_state(img: &str, replay: bool, inos: &[u64]) -> (Vec<String>, Snap) {
    let f = File::open(img).unwrap();
    let sb = open_sb(&f);
    let recd = if replay { Some(std::rc::Rc::new(recover(&Raw(&f), &sb).expect("our replay"))) } else { None };
    let fs = Fs::open(View { f: f.try_clone().unwrap(), rec: recd }).expect("fs open");
    let mut s = Snap::default();
    for &i in inos {
        let ip = fs.iget(i).expect("iget");
        let map = fs.fork_map(&ip, false).expect("fork map");
        let es = map.recs.iter().map(|r| Ext { off: r.startoff, fsb: r.startblock, len: r.blockcount, unw: r.unwritten }).collect();
        s.files.insert(i, (ip.d.size, ip.d.flags, es));
    }
    (snap_lines(&s), s)
}

fn main() {
    INFLIGHT_PREFLUSH.store(true, std::sync::atomic::Ordering::Relaxed);
    let a: Vec<String> = std::env::args().collect();
    let num = |i: usize| a[i].parse::<u64>().unwrap();
    match a.get(1).map(String::as_str) {
        Some("events") => {
            let r = workload(&a[2], num(3), &Cfg { unmount: num(3) % 3 == 1, verify: false });
            println!("events {} commits {} marks {}", r.journal.len(), r.files.snaps.len() - 1, r.marks.len());
        }
        Some("selftest") => {
            let r = workload(&a[2], num(3), &Cfg { unmount: true, verify: true });
            println!("selftest OK events {} commits {}", r.journal.len(), r.files.snaps.len() - 1);
        }
        Some("crash") => {
            let r = workload(&a[2], num(4), &Cfg { unmount: num(4) % 3 == 1, verify: false });
            let k = if num(5) >= 1_000_000 { r.marks[(num(5) - 1_000_000) as usize % r.marks.len().max(1)] } else { (num(5) as usize).min(r.journal.len()) };
            let out = copy_sparse(&a[2], &a[3]);
            let mut rng = Rng(num(7) | 1);
            let sb = open_sb(&out);
            let l0 = sb.fsb_daddr(sb.logstart);
            crash_image_unit(&out, &r.journal, k, num(6) as u32, &mut rng, (l0, l0 + sb.logblocks as u64 * (sb.blocksize as u64 / 512)), (sb.blocksize / 512) as usize);
            out.sync_all().unwrap();
            let acked = r.acks.iter().filter(|(e, _)| *e <= k).map(|(_, c)| *c).max().unwrap_or(0);
            write_manifest(&a[3], &r, acked, true);
            println!("crash k={} of {} acked={} commits={}", k, r.journal.len(), acked, r.files.snaps.len() - 1);
        }
        Some("final") => {
            let r = workload(&a[2], num(4), &Cfg { unmount: true, verify: false });
            let out = copy_sparse(&a[2], &a[3]);
            for e in &r.journal {
                if let Ev::W { daddr, data, .. } = e {
                    out.write_all_at(data, daddr * 512).unwrap();
                }
            }
            out.sync_all().unwrap();
            write_manifest(&a[3], &r, r.files.snaps.len() - 1, false);
            println!("final events {} commits {}", r.journal.len(), r.files.snaps.len() - 1);
        }
        Some("dump") => {
            // dump IMG MANIFEST DIR [replay]: the content each file should have (what a reader of the
            // recovered image sees: written extents from the device, holes and unwritten as zeros)
            let txt = std::fs::read_to_string(&a[3]).unwrap();
            let inos: Vec<u64> = txt.lines().next().unwrap().split_whitespace().skip(1).map(|x| x.parse().unwrap()).collect();
            let (_, gs) = read_state(&a[2], a.get(5).map(String::as_str) == Some("replay"), &inos);
            let dfile = File::open(&a[2]).unwrap();
            let sb = open_sb(&dfile);
            let bs = sb.blocksize as usize;
            for (ino, (size, _, es)) in &gs.files {
                let mut out = vec![0u8; *size as usize];
                for e in es.iter().filter(|e| !e.unw) {
                    for b in 0..e.len as u64 {
                        let o = ((e.off + b) as usize) * bs;
                        if o >= out.len() {
                            continue;
                        }
                        let n = bs.min(out.len() - o);
                        dfile.read_at(&mut out[o..o + n], sb.fsb_daddr(e.fsb + b) * 512).expect("data read");
                    }
                }
                std::fs::write(format!("{}/{}", a[4], ino), out).unwrap();
            }
        }
        Some("state") => {
            let txt = std::fs::read_to_string(&a[3]).unwrap();
            let mut inos: Vec<u64> = Vec::new();
            let mut acked = 0usize;
            let mut snaps: Vec<(usize, Vec<String>)> = Vec::new();
            let mut writes: Vec<(u64, u64, u64, u64, usize, u64, u64)> = Vec::new();
            for l in txt.lines() {
                if let Some(n) = l.strip_prefix("snap ") {
                    snaps.push((n.parse().unwrap(), Vec::new()));
                } else if let Some(n) = l.strip_prefix("inodes ") {
                    inos = n.split_whitespace().map(|x| x.parse().unwrap()).collect();
                } else if let Some(n) = l.strip_prefix("acked ") {
                    acked = n.parse().unwrap();
                } else if let Some(w) = l.strip_prefix("W ") {
                    let v: Vec<u64> = w.split_whitespace().map(|x| x.parse().unwrap()).collect();
                    writes.push((v[0], v[1], v[2], v[3], v[4] as usize, v[5], v[6]));
                } else {
                    snaps.last_mut().unwrap().1.push(l.to_string());
                }
            }
            let replay = a.get(4).map(String::as_str) == Some("replay");
            let (got, gs) = read_state(&a[2], replay, &inos);
            let hash = got.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, l| l.bytes().fold(h, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3)));
            let total = snaps.last().map_or(0, |s| s.0);
            let Some((j, _)) = snaps.iter().find(|(j, s)| *j >= acked && *s == got) else {
                if std::env::var("XFSBMAP_DIFF").is_ok() {
                    for (j, sn) in snaps.iter().filter(|(j, _)| *j >= acked).take(3) {
                        eprintln!("-- vs snapshot {}", j);
                        for (g, w) in got.iter().zip(sn.iter()) {
                            if g != w {
                                eprintln!("got  {}\nwant {}", g, w);
                            }
                        }
                    }
                }
                println!("STATE {:016x} j=none acked={} total={} MISMATCH", hash, acked, total);
                std::process::exit(1);
            };
            // content: every block of a written extent is a version of that block this file had
            let dfile = File::open(&a[2]).unwrap();
            let sb = open_sb(&dfile);
            let bs = sb.blocksize as usize;
            let mut by_loc: BTreeMap<(u64, u64, u64), Vec<(u64, usize, u64, u64)>> = BTreeMap::new();
            for &(ino, fb, fsb, gen, w, pino, pfb) in &writes {
                by_loc.entry((ino, fb, fsb)).or_default().push((gen, w, pino, pfb));
            }
            for (ino, (_, _, es)) in &gs.files {
                for e in es.iter().filter(|e| !e.unw) {
                    for b in 0..e.len as u64 {
                        let (fb, fsb) = (e.off + b, e.fsb + b);
                        let mut buf = vec![0u8; bs];
                        dfile.read_at(&mut buf, sb.fsb_daddr(fsb) * 512).expect("data read");
                        let ws = by_loc.get(&(*ino, fb, fsb)).cloned().unwrap_or_default();
                        // the last write issued before this snapshot, and every later one
                        let last = ws.iter().rev().find(|x| x.1 <= *j).copied();
                        let ok = ws.iter().any(|&(g, w, pi, pf)| (Some((g, w, pi, pf)) == last || w > *j) && buf == pat(pi, pf, g, bs));
                        if !ok {
                            let kind = if buf.iter().all(|&x| x == 0) {
                                "zeros".to_string()
                            } else {
                                let (fi, fo, g) = (u64::from_le_bytes(buf[0..8].try_into().unwrap()), u64::from_le_bytes(buf[8..16].try_into().unwrap()), u64::from_le_bytes(buf[16..24].try_into().unwrap()));
                                if buf == pat(fi, fo, g, bs) { format!("data of ino {} block {} gen {}", fi, fo, g) } else { "garbage".to_string() }
                            };
                            println!("STATE {:016x} j={} acked={} total={} CONTENT-VIOLATION ino {} fb {} fsb {} holds {}", hash, j, acked, total, ino, fb, fsb, kind);
                            std::process::exit(1);
                        }
                    }
                }
            }
            println!("STATE {:016x} j={} acked={} total={} OK", hash, j, acked, total);
        }
        _ => eprintln!("usage: see the header of examples/xfsbmap.rs"),
    }
}
