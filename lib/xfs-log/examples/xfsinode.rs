//! xfsinode: host driver for the inode allocator (lane xfsinode). Never touches a device: images
//! are regular files made by the caller (tests/xfs/allocimg.sh makes xa.img, sparseimg.sh xp.img).
//!   xfsinode events BASE SEED                  run the seeded workload, print "events N commits C"
//!   xfsinode crash BASE OUT SEED K MODE RSEED  OUT = BASE + the writes that survive a crash after K
//!                                              journal events; OUT.manifest = the expected states
//!   xfsinode final BASE OUT SEED               workload + clean unmount applied to OUT
//!   xfsinode state IMG MANIFEST [replay]       does IMG match a state of the manifest
//!   xfsinode counts IMG [replay]               per AG inode counters + checks (compare with xfs_db)
//! The workload creates inodes the way O_TMPFILE does (allocated with link count 0 and put on the
//! AGI unlinked list in the same transaction) and removes them again (off the list, freed), in
//! three phases: grow to a peak, mixed, drain to none. Chunks are created and released on the way;
//! on the fragmented image xp the chunks are sparse. Linux's recovery frees every inode still on a
//! list, so after Linux's replay the image must equal the base again; our own replay (no unlinked
//! processing yet) must show exactly the live set of one of the states since the last durable
//! commit, with the lists holding exactly those inodes.
//! Env XFSINODE_SCEN: "" mixed, "tiny" small log space, "sparse" (use with the xp image);
//! XFSINODE_BREAK=n turns on a deliberately broken allocator variant (see ialloc.rs).
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::FileExt;
use xfs_core::allocfmt::rmap_pack;
use xfs_core::feature::*;
use xfs_core::inode::*;
use xfs_core::inofmt::*;
use xfs_core::read::Fs;
use xfs_core::sb::Superblock;
use xfs_log::*;

#[path = "../tests/common/sim.rs"]
mod sim;
use sim::*;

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

fn open_sb(f: &File) -> Superblock {
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    Superblock::open(&b).expect("superblock").0
}
fn scen() -> String {
    std::env::var("XFSINODE_SCEN").unwrap_or_default()
}
fn brk() -> u32 {
    std::env::var("XFSINODE_BREAK").ok().and_then(|v| v.parse().ok()).unwrap_or(0)
}
fn fnv(h: u64, s: &str) -> u64 {
    s.bytes().fold(h, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

/// Allocated inodes of every AG and a hash of every chunk record of the inode btrees.
fn base_info(dev: &OvR, sb: &Superblock, fs: &Fs<View>) -> (Vec<u64>, u64) {
    let mut alloc = Vec::new();
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for ag in 0..sb.agcount {
        alloc.extend(fs.allocated_inodes(ag).expect("allocated inodes"));
        let v = InoView::read(dev, sb, ag).expect("ino view");
        for r in &v.recs {
            h = fnv(h, &format!("{} {:?}", ag, r));
        }
        h = fnv(h, &format!("{} {} {}", ag, v.agi.count, v.agi.freecount));
    }
    (alloc, h)
}

fn mixh(i: u64) -> u64 {
    let mut z = i.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}
/// Order-independent hash of a live set.
fn set_hash(s: &BTreeSet<u64>) -> u64 {
    s.iter().fold(0u64, |h, &i| h.wrapping_add(mixh(i)))
}

struct Run {
    journal: Vec<Ev>,
    snaps: Vec<Vec<u64>>,
    /// Set hash after every commit (the big scenarios keep these instead of the sets).
    hsnaps: Vec<u64>,
    hashonly: bool,
    acks: Vec<(usize, usize)>,
    base: Vec<u64>,
    base_hash: u64,
}
struct Cfg {
    unmount: bool,
}

fn workload(base: &str, seed: u64, cfg: &Cfg) -> Run {
    let f = File::open(base).unwrap();
    let sb = open_sb(&f);
    let (base_alloc, base_hash) = {
        let fs = Fs::open(View { f: f.try_clone().unwrap(), rec: None }).expect("fs");
        base_info(&OvR { f: f.try_clone().unwrap(), rec: None }, &sb, &fs)
    };
    let mut xl = XLog::open(SimDev::new(File::open(base).unwrap()), sb.clone()).expect("open log");
    // a tiny cache: eviction and reloads run all the time
    if let Some(n) = std::env::var("XFS_CACHE_MAX").ok().and_then(|v| v.parse().ok()) {
        xl.cache_max = n;
    }
    xl.ino_break = brk();
    xl.wr_break = std::env::var("XFSWR_BREAK").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let scen = scen();
    let hashonly = scen == "big" || scen == "full";
    let leaf_max = (sb.blocksize as u64 - 56) / 16;
    if seed % 4 == 3 {
        xl.iclog_bytes = 2048;
    }
    if scen == "tiny" {
        xl.space_limit_bb = 4096;
    }
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut nmax = if scen == "sparse" { 70 + rng.below(90) } else { 60 + rng.below(200) } as usize;
    // big: more chunk records than an inobt (and finobt) leaf holds, in one AG, and then again
    // after a drain and a log force (the freed space is reused for tree blocks)
    if scen == "big" {
        nmax = ((leaf_max + 4) * 64 + rng.below(300)) as usize;
    }
    // full: the AG fills up while the trees are at the edge of a split
    if scen == "full" {
        nmax = ((leaf_max + 3) * 64 + rng.below(200)) as usize;
    }
    let mut round = 0;
    let mut consumed = scen != "full";
    let mut mixleft = if hashonly { 300 + rng.below(300) } else { 80 + rng.below(120) };
    let mut live: Vec<u64> = Vec::new();
    let mut snaps = vec![Vec::new()];
    let mut hsnaps = vec![0u64];
    let mut hcur = 0u64;
    let mut acks = vec![(0usize, 0usize)];
    let (mut commits, mut cpseen) = (0usize, 0u64);
    let mut phase = 0;
    let ags = sb.agcount as u64;
    loop {
        match phase {
            0 if live.len() >= nmax => phase = 1,
            1 if mixleft == 0 => phase = 2,
            2 if live.is_empty() => {
                if scen == "big" && round == 0 {
                    round = 1;
                    mixleft = 100;
                    xl.log_force().expect("force");
                    phase = 0;
                    nmax = ((leaf_max + 2) * 64) as usize;
                    continue;
                }
                break;
            }
            _ => {}
        }
        if !consumed && live.len() > ((leaf_max - 1) * 64) as usize {
            consumed = true;
            consume(&mut xl, &sb, &base_alloc, 0, g_keep(&sb) + if sb.blocksize >= 4096 { 3000 } else { (seed % 2) as u32 * 4 });
        }
        let create = match phase {
            0 => true,
            1 => {
                mixleft -= 1;
                live.is_empty() || rng.below(100) < 48
            }
            _ => false,
        };
        let mut tp = xl.trans_alloc(65536).expect("trans_alloc");
        if create {
            let pref = if hashonly { 0 } else if seed % 2 == 1 { 1 % ags } else { rng.below(ags) } as u32;
            let now = (1_700_000_000 + commits as i64, rng.below(1_000_000_000) as u32);
            let mut a = Alloc::new(&mut xl, &mut tp);
            let ino = a.ialloc(pref, 0o100600, 1000 + (rng.below(3) as u32), 100, 0, now).expect("ialloc").expect("no inode space");
            a.iunlink_insert(ino).expect("iunlink insert");
            live.push(ino);
            hcur = hcur.wrapping_add(mixh(ino));
        } else {
            let ino = live.remove(rng.below(live.len() as u64) as usize);
            hcur = hcur.wrapping_sub(mixh(ino));
            let mut a = Alloc::new(&mut xl, &mut tp);
            a.iunlink_remove(ino).expect("iunlink remove");
            a.ifree(ino).expect("ifree");
        }
        if xl.stats.checkpoints != cpseen {
            // the allocator forced the log (busy extents) before this operation committed
            cpseen = xl.stats.checkpoints;
            acks.push((xl.dev.journal.len(), commits));
        }
        xl.trans_commit(tp).expect("commit");
        commits += 1;
        if commits % 500 == 0 && std::env::var("XFSINODE_PROGRESS").is_ok() {
            eprintln!("commits {} live {} t {:?}", commits, live.len(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis());
        }
        if hashonly {
            snaps.push(Vec::new());
        } else {
            let mut s = live.clone();
            s.sort();
            snaps.push(s);
        }
        hsnaps.push(hcur);
        match rng.below(14) {
            0 => xl.log_force().expect("force"),
            1 if !hashonly => {
                xl.log_force().expect("force");
                xl.ail_push_all().expect("ail");
            }
            _ => {}
        }
        if cpseen != xl.stats.checkpoints {
            cpseen = xl.stats.checkpoints;
            acks.push((xl.dev.journal.len(), commits));
        }
    }
    if hashonly {
        eprintln!("rounds {}", round);
    }
    if cfg.unmount {
        xl.unmount().expect("unmount");
    }
    eprintln!("stats {:?} head {:?} tail {:?}", xl.stats, xl.head(), xl.tail());
    Run { journal: xl.dev.journal.clone(), snaps, hsnaps, hashonly, acks, base: base_alloc, base_hash }
}

/// Blocks of one inode chunk.
fn g_keep(sb: &Superblock) -> u32 {
    64 * sb.inodesize as u32 / sb.blocksize
}

/// Give an empty regular file of the base image every block of AG `agno` but `keep` (as one
/// transaction chain: mapped extents with their rmap records), so that the AG is full.
fn consume(xl: &mut XLog<SimDev>, sb: &Superblock, base: &[u64], agno: u32, keep: u32) {
    let ino = *base.iter().find(|&&i| {
        if i <= sb.rsumino { return false; }
        let v = xl.inode_view(i).unwrap();
        v[2] >> 4 == 0o10 && v[5] == 2 && be64(&v, 56) == 0 && be32(&v, 76) == 0
    }).expect("an empty regular file");
    let mut tp = xl.trans_alloc(1 << 20).expect("trans_alloc");
    let mut d = Dfops::new();
    let mut fk = load(xl, &mut tp, ino).expect("load");
    let mut a = Alloc::new(xl, &mut tp);
    a.xl.lock_ag(a.tp, agno).expect("lock");
    let (mut off, mut added) = (0u64, 0i64);
    loop {
        let free = a.agf_get(agno, 52).expect("agf");
        if free <= keep {
            break;
        }
        let req = Req { minlen: 1, maxlen: (free - keep).min(MAXEXTLEN), near: None, exact: false, owner: Owner::None };
        let Some(e) = a.alloc_in_ag(agno, &req).expect("alloc") else { break };
        d.rmap(RmapOp::Map, e, ino, rmap_pack(off, 0)).unwrap();
        fk.insert(Ext { off, fsb: ((e.agno as u64) << sb.agblklog) | e.agbno as u64, len: e.len, unw: false }).expect("insert");
        off += e.len as u64;
        added += e.len as i64;
    }
    eprintln!("consumed {} blocks of AG {}, {} extents, {} left", added, agno, fk.exts.len(), a.agf_get(agno, 52).unwrap());
    store(&mut a, &mut d, ino, &mut fk, added).expect("store");
    a.finish(&mut d).expect("finish");
    drop(a);
    xl.trans_commit(tp).expect("commit");
}

fn write_manifest(path: &str, r: &Run, acked: usize, all: bool) {
    let mut m = File::create(format!("{}.manifest", path)).unwrap();
    writeln!(m, "base {}", r.base.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(" ")).unwrap();
    writeln!(m, "hash {:016x}", r.base_hash).unwrap();
    writeln!(m, "acked {}", acked).unwrap();
    for (j, s) in r.snaps.iter().enumerate() {
        if !all && j + 1 != r.snaps.len() {
            continue;
        }
        if r.hashonly {
            if j >= acked {
                writeln!(m, "snaph {} {:016x}", j, r.hsnaps[j]).unwrap();
            }
            continue;
        }
        writeln!(m, "snap {} {}", j, s.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(" ")).unwrap();
    }
}

fn copy_sparse(src: &str, dst: &str) -> File {
    let _ = std::fs::remove_file(dst);
    assert!(std::process::Command::new("cp").args(["--sparse=always", src, dst]).status().unwrap().success());
    OpenOptions::new().read(true).write(true).open(dst).unwrap()
}

/// Per-AG counters and structural checks; the text compared with `xfs_db`.
fn counts(img: &str, replay: bool) -> (Vec<String>, bool) {
    let f = File::open(img).unwrap();
    let sb = open_sb(&f);
    let rec = if replay { Some(std::rc::Rc::new(recover(&Raw(&f), &sb).expect("our replay"))) } else { None };
    let dev = OvR { f: f.try_clone().unwrap(), rec };
    let (mut out, mut ok) = (Vec::new(), true);
    let (mut ic, mut fr) = (0u64, 0u64);
    for ag in 0..sb.agcount {
        match InoView::read(&dev, &sb, ag) {
            Ok(v) => {
                let chk = v.verify(&sb);
                ic += v.agi.count as u64;
                fr += v.agi.freecount as u64;
                out.push(format!("AG {} icount {} ifree {} iblocks {} fblocks {} level {} root {} flevel {} froot {} recs {}{}", ag, v.agi.count, v.agi.freecount, v.agi.iblocks, v.agi.fblocks, v.agi.level, v.agi.root, v.agi.free_level, v.agi.free_root, v.recs.len(), match chk {
                    Ok(()) => String::new(),
                    Err(e) => {
                        ok = false;
                        format!(" CHECK-FAILED {}", e)
                    }
                }));
            }
            Err(e) => {
                ok = false;
                out.push(format!("AG {} VIEW-FAILED {}", ag, e));
            }
        }
    }
    out.push(format!("TOTAL icount {} ifree {}", ic, fr));
    (out, ok)
}

/// What the image shows: Ok(live set of the unlinked lists) after checking the lists, or an error.
fn read_live(img: &str, replay: bool) -> std::result::Result<(BTreeSet<u64>, Vec<u64>, bool), String> {
    let f = File::open(img).unwrap();
    let sb = open_sb(&f);
    let rec = if replay { Some(std::rc::Rc::new(recover(&Raw(&f), &sb).expect("our replay"))) } else { None };
    let dev = OvR { f: f.try_clone().unwrap(), rec: rec.clone() };
    let fs = Fs::open(View { f: f.try_clone().unwrap(), rec }).expect("fs open");
    let mut alloc = Vec::new();
    let mut listed = BTreeSet::new();
    let flags2 = new_diflags2(&sb);
    for ag in 0..sb.agcount {
        let v = InoView::read(&dev, &sb, ag)?;
        v.verify(&sb)?;
        alloc.extend(fs.allocated_inodes(ag).map_err(|e| format!("allocated inodes {:?}", e))?);
        for b in 0..UNLINKED_BUCKETS as usize {
            let mut cur = v.agi.unlinked[b];
            let mut n = 0;
            while cur != NULLAGINO {
                n += 1;
                if n > 10_000 {
                    return Err(format!("AG {} bucket {} loops", ag, b));
                }
                if unlinked_bucket(cur) as usize != b {
                    return Err(format!("AG {} inode {} sits in bucket {}", ag, cur, b));
                }
                let ino = sb.make_ino(ag, cur);
                let (agbno, slot) = (sb.ino_agbno(ino), sb.ino_slot(ino));
                let mut s = vec![0u8; 512];
                dev.read(sb.agb_daddr(ag, agbno) + (slot as u64 * sb.inodesize as u64) / 512, &mut s).map_err(|e| format!("{:?}", e))?;
                if be16(&s, 0) != DINODE_MAGIC || be64(&s, 152) != ino {
                    return Err(format!("listed inode {} is not an inode", ino));
                }
                if be16(&s, 2) & S_IFMT != S_IFREG || be32(&s, 16) != 0 {
                    return Err(format!("listed inode {} is not an unlinked regular file", ino));
                }
                if be64(&s, 120) != flags2 {
                    return Err(format!("listed inode {} has di_flags2 {:x}, want {:x}", ino, be64(&s, 120), flags2));
                }
                if sb.features_incompat & INCOMPAT_BIGTIME != 0 && Timestamp::decode(be64(&s, 144), true).sec < 1_600_000_000 {
                    return Err(format!("listed inode {} has a bad bigtime stamp", ino));
                }
                if !listed.insert(ino) {
                    return Err(format!("inode {} listed twice", ino));
                }
                cur = be32(&s, 96);
            }
        }
    }
    Ok((listed, alloc, true))
}

fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}
fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes(b[o..o + 4].try_into().unwrap())
}
fn be64(b: &[u8], o: usize) -> u64 {
    u64::from_be_bytes(b[o..o + 8].try_into().unwrap())
}

fn main() {
    INFLIGHT_PREFLUSH.store(true, std::sync::atomic::Ordering::Relaxed);
    let a: Vec<String> = std::env::args().collect();
    let num = |i: usize| a[i].parse::<u64>().unwrap();
    match a.get(1).map(String::as_str) {
        Some("events") => {
            let r = workload(&a[2], num(3), &Cfg { unmount: num(3) % 3 == 1 });
            println!("events {} commits {}", r.journal.len(), r.snaps.len() - 1);
        }
        Some("crash") => {
            let r = workload(&a[2], num(4), &Cfg { unmount: num(4) % 3 == 1 });
            let k = (num(5) as usize).min(r.journal.len());
            let out = copy_sparse(&a[2], &a[3]);
            let mut rng = Rng(num(7) | 1);
            let sb = open_sb(&out);
            let l0 = sb.fsb_daddr(sb.logstart);
            crash_image_unit(&out, &r.journal, k, num(6) as u32, &mut rng, (l0, l0 + sb.logblocks as u64 * (sb.blocksize as u64 / 512)), (sb.blocksize / 512) as usize);
            out.sync_all().unwrap();
            let acked = r.acks.iter().filter(|(e, _)| *e <= k).map(|(_, c)| *c).max().unwrap_or(0);
            write_manifest(&a[3], &r, acked, true);
            println!("crash k={} of {} acked={} commits={}", k, r.journal.len(), acked, r.snaps.len() - 1);
        }
        Some("final") => {
            let r = workload(&a[2], num(4), &Cfg { unmount: true });
            let out = copy_sparse(&a[2], &a[3]);
            for e in &r.journal {
                if let Ev::W { daddr, data, .. } = e {
                    out.write_all_at(data, daddr * 512).unwrap();
                }
            }
            out.sync_all().unwrap();
            write_manifest(&a[3], &r, r.snaps.len() - 1, false);
            println!("final events {} commits {}", r.journal.len(), r.snaps.len() - 1);
        }
        Some("apply") => {
            // debugging: write our in-memory replay into the image (xfs_db can then look at it)
            let f = OpenOptions::new().read(true).write(true).open(&a[2]).unwrap();
            let sb = open_sb(&f);
            let rec = recover(&Raw(&f), &sb).expect("our replay");
            for (d, s) in &rec.sectors {
                f.write_all_at(&s[..], d * 512).unwrap();
            }
            println!("applied {} sectors", rec.sectors.len());
        }
        Some("counts") => {
            let (out, ok) = counts(&a[2], a.get(3).map(String::as_str) == Some("replay"));
            for l in out {
                println!("{}", l);
            }
            if !ok {
                std::process::exit(1);
            }
        }
        Some("state") => {
            let txt = std::fs::read_to_string(&a[3]).unwrap();
            let mut base: Vec<u64> = Vec::new();
            let mut hash = String::new();
            let mut acked = 0usize;
            let mut snaps: Vec<(usize, BTreeSet<u64>)> = Vec::new();
            let mut hsn: Vec<(usize, u64)> = Vec::new();
            for l in txt.lines() {
                let mut w = l.split_whitespace();
                match w.next() {
                    Some("base") => base = w.map(|x| x.parse().unwrap()).collect(),
                    Some("hash") => hash = w.next().unwrap().to_string(),
                    Some("acked") => acked = w.next().unwrap().parse().unwrap(),
                    Some("snaph") => {
                        let j = w.next().unwrap().parse().unwrap();
                        hsn.push((j, u64::from_str_radix(w.next().unwrap(), 16).unwrap()));
                    }
                    Some("snap") => {
                        let j = w.next().unwrap().parse().unwrap();
                        snaps.push((j, w.map(|x| x.parse().unwrap()).collect()));
                    }
                    _ => {}
                }
            }
            let replay = a.get(4).map(String::as_str) == Some("replay");
            let total = snaps.last().map_or(0, |s| s.0).max(hsn.last().map_or(0, |s| s.0));
            let fail = |why: String| -> ! {
                println!("STATE j=none acked={} total={} MISMATCH {}", acked, total, why);
                std::process::exit(1)
            };
            let (listed, alloc, _) = match read_live(&a[2], replay) {
                Ok(x) => x,
                Err(e) => fail(e),
            };
            let base_set: BTreeSet<u64> = base.iter().copied().collect();
            let alloc_set: BTreeSet<u64> = alloc.iter().copied().collect();
            if replay {
                // our replay does not process the unlinked lists: the live set of some state
                // since the last durable commit is allocated and listed, nothing else is
                let live: BTreeSet<u64> = alloc_set.difference(&base_set).copied().collect();
                if !base_set.is_subset(&alloc_set) {
                    fail("a base inode vanished".into());
                }
                if live != listed {
                    fail(format!("allocated-not-base {} inodes, listed {}", live.len(), listed.len()));
                }
                let lh = set_hash(&live);
                let found = snaps.iter().find(|(j, s)| *j >= acked && *s == live).map(|x| x.0).or_else(|| hsn.iter().find(|(j, h)| *j >= acked && *h == lh).map(|x| x.0));
                match found {
                    Some(j) => println!("STATE j={} acked={} total={} live={} OK", j, acked, total, live.len()),
                    None => fail(format!("live set of {} inodes is no state since commit {}", live.len(), acked)),
                }
            } else {
                // Linux processed the lists: every listed inode was freed
                if !listed.is_empty() {
                    fail(format!("{} inodes still listed", listed.len()));
                }
                if alloc_set != base_set {
                    fail(format!("allocated set differs from the base: {} extra, {} missing", alloc_set.difference(&base_set).count(), base_set.difference(&alloc_set).count()));
                }
                let f = File::open(&a[2]).unwrap();
                let sb = open_sb(&f);
                let fs = Fs::open(View { f: f.try_clone().unwrap(), rec: None }).expect("fs");
                let (_, h) = base_info(&OvR { f: f.try_clone().unwrap(), rec: None }, &sb, &fs);
                if format!("{:016x}", h) != hash {
                    fail(format!("inode records differ from the base ({:016x} vs {})", h, hash));
                }
                println!("STATE j=base acked={} total={} OK", acked, total);
            }
        }
        _ => eprintln!("usage: see the header of examples/xfsinode.rs"),
    }
}
