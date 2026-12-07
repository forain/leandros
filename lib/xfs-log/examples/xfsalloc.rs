//! xfsalloc: host driver for the allocator (lane xfsalloc). Never touches a device: images are
//! regular files made by the caller (tests/xfs/allocimg.sh makes xa.img).
//!   xfsalloc events BASE SEED               run the seeded alloc/free workload, print "events N commits C"
//!   xfsalloc crash BASE OUT SEED K MODE RSEED   OUT = BASE + the writes that survive a crash after K
//!                                           journal events; OUT.manifest = the expected file states
//!   xfsalloc final BASE OUT SEED            workload + clean unmount applied to OUT
//!   xfsalloc state IMG MANIFEST [replay]    which snapshot of the manifest IMG matches
//!   xfsalloc freesp IMG                     our view of every AG's free space (compare with xfs_db)
//!   xfsalloc selftest BASE SEED             workload that verifies every AG after every operation
//!   xfsalloc prep BASE CYCLE BLK            format the log clean at (cycle, blk)
//! The workload: ~240 empty files, extents allocated to them (one transaction: AG selection, free
//! space btrees, the file's extent list, intents for the rmap record) and freed again (partly or
//! whole), fragmenting the free space until the trees split and merge. Env XFSALLOC_SCEN:
//! "" mixed, "frag" fill only (no frees), "tiny" small log space (constant AIL pushing).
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
    rec: Option<Recovered>,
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

fn open_sb(f: &File) -> Superblock {
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    Superblock::open(&b).expect("superblock").0
}

/// (file offset, fs block, length)
type Ext = (u64, u64, u32);

#[derive(Clone, PartialEq)]
struct Model {
    files: BTreeMap<u64, Vec<Ext>>,
}
impl Model {
    fn text(&self) -> Vec<String> {
        let mut v = Vec::new();
        for (i, es) in &self.files {
            v.push(format!("F {} {}", i, es.iter().map(|(o, b, l)| format!("{}:{}:{}", o, b, l)).collect::<Vec<_>>().join(",")));
        }
        v
    }
}

fn read_state(img: &str, replay: bool, inos: &[u64]) -> Vec<String> {
    let f = File::open(img).unwrap();
    let sb = open_sb(&f);
    let rec = if replay { Some(recover(&Raw(&f), &sb).expect("our replay")) } else { None };
    let fs = Fs::open(View { f, rec }).expect("fs open");
    let mut m = Model { files: BTreeMap::new() };
    for &i in inos {
        let ip = fs.iget(i).expect("iget");
        let map = fs.fork_map(&ip, false).expect("fork map");
        m.files.insert(i, map.recs.iter().map(|r| (r.startoff, r.startblock, r.blockcount)).collect());
    }
    m.text()
}

fn bmbt(off: u64, fsb: u64, len: u32) -> [u8; 16] {
    let l0: u64 = (off << 9) | (fsb >> 43);
    let l1: u64 = ((fsb & ((1 << 43) - 1)) << 21) | len as u64;
    let mut r = [0u8; 16];
    r[..8].copy_from_slice(&l0.to_be_bytes());
    r[8..].copy_from_slice(&l1.to_be_bytes());
    r
}

struct Run {
    journal: Vec<Ev>,
    snaps: Vec<Model>,
    acks: Vec<(usize, usize)>,
    inos: Vec<u64>,
}

struct Cfg {
    unmount: bool,
    verify: bool,
}

/// Rewrite the data fork of `ino` from `es` (sorted), adjusting di_nblocks by `dblocks`.
fn set_fork(xl: &mut XLog<SimDev>, tp: &mut Txn, ino: u64, es: &[Ext], dblocks: i64) {
    let ip = xl.inode_mut(tp, ino).expect("inode");
    let nr64 = u64::from_be_bytes(ip[120..128].try_into().unwrap()) & xfs_core::inode::DIFLAG2_NREXT64 != 0;
    for (i, (o, b, l)) in es.iter().enumerate() {
        ip[176 + 16 * i..192 + 16 * i].copy_from_slice(&bmbt(*o, *b, *l));
    }
    if nr64 {
        ip[24..32].copy_from_slice(&(es.len() as u64).to_be_bytes());
    } else {
        ip[76..80].copy_from_slice(&(es.len() as u32).to_be_bytes());
    }
    let nb = u64::from_be_bytes(ip[64..72].try_into().unwrap()) as i64 + dblocks;
    ip[64..72].copy_from_slice(&(nb as u64).to_be_bytes());
    xl.log_inode_fork(tp, ino).expect("log fork");
}

fn workload(base: &str, seed: u64, cfg: &Cfg) -> Run {
    let f = File::open(base).unwrap();
    let sb = open_sb(&f);
    let fsv = Fs::open(View { f: File::open(base).unwrap(), rec: None }).unwrap();
    let mut inos = Vec::new();
    for ag in 0..sb.agcount {
        for i in fsv.allocated_inodes(ag).unwrap() {
            let ip = fsv.iget(i).unwrap();
            if i > sb.rsumino && ip.d.is_reg() && ip.d.nextents == 0 && ip.d.format == 2 && ip.d.size == 0 && ip.d.data_fork_size(&sb) / 16 >= 8 {
                inos.push(i);
            }
        }
    }
    inos.truncate(240);
    assert!(inos.len() >= 40, "image needs empty regular files (tests/xfs/allocimg.sh)");
    let caps: BTreeMap<u64, usize> = inos.iter().map(|&i| (i, fsv.iget(i).unwrap().d.data_fork_size(&sb) / 16)).collect();
    let mut model = Model { files: inos.iter().map(|&i| (i, Vec::new())).collect() };
    let mut dev = SimDev::new(f);
    dev.fail_write = None;
    let mut xl = XLog::open(dev, sb.clone()).expect("open log");
    let scen = std::env::var("XFSALLOC_SCEN").unwrap_or_default();
    if seed % 4 == 3 {
        xl.iclog_bytes = 2048;
    }
    if scen == "tiny" {
        xl.space_limit_bb = 4096;
    }
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut snaps = vec![model.clone()];
    let mut acks = vec![(0usize, 0usize)];
    let mut commits = 0usize;
    let mut cpseen = 0u64;
    let capt: usize = caps.values().map(|c| c - 2).sum();
    let nmix = 150 + rng.below(150) as usize;
    let frag_only = scen == "frag";
    let mut next_off = 0u64;
    let agblklog = sb.agblklog;
    // phases: 0 fill to 85 % of the forks' room, 1 free down to 40 % (every free leaves a hole:
    // thousands of free extents, the trees split), 2 mixed, 3 drain to 5 % (the trees merge)
    let mut maxlev = [0u32; 3];
    let mut phase = 0;
    let mut mixleft = nmix;
    let mut step = 0usize;
    loop {
        step += 1;
        let cur: usize = model.files.values().map(|v| v.len()).sum();
        match phase {
            0 if cur * 100 >= capt * 85 => phase = 1,
            1 if cur * 100 <= capt * 40 => phase = if frag_only { 4 } else { 2 },
            2 if mixleft == 0 => phase = 3,
            3 if cur * 100 <= capt * 5 => phase = 4,
            _ => {}
        }
        if phase == 4 || step > 20000 {
            break;
        }
        if phase == 2 {
            mixleft -= 1;
        }
        let r = rng.below(100);
        let do_alloc = match phase {
            0 => r < 92,
            1 => r < 8,
            2 => r < 50,
            _ => r < 8,
        };
        let cp_before = xl.stats.checkpoints;
        let mut tp = xl.trans_alloc(65536).expect("trans_alloc");
        let mut d = Dfops::new();
        d.force_after_intents = rng.below(4) == 0;
        let mut changed = false;
        if do_alloc {
            let cands: Vec<u64> = inos.iter().copied().filter(|i| model.files[i].len() + 2 <= caps[i]).collect();
            if !cands.is_empty() {
                let ino = cands[rng.below(cands.len() as u64) as usize];
                let pref = if phase == 0 { rng.below(2) as u32 } else { rng.below(sb.agcount as u64) as u32 };
                let len = if rng.below(10) == 0 { 1 + rng.below(64) as u32 } else { 1 + rng.below(3) as u32 };
                let near = if rng.below(3) == 0 { Some(rng.below(sb.ag_blocks(pref) as u64) as u32) } else { None };
                let req = Req { minlen: 1, maxlen: len, near, exact: near.is_some() && rng.below(2) == 0, owner: Owner::File { ino, off: next_off, flags: 0 } };
                let ext = Alloc::new(&mut xl, &mut tp).alloc_vextent(&mut d, pref, &req).expect("alloc");
                if let Some(e) = ext {
                    let fsb = ((e.agno as u64) << agblklog) | e.agbno as u64;
                    let off = next_off;
                    next_off += 1000;
                    let es = model.files.get_mut(&ino).unwrap();
                    es.push((off, fsb, e.len));
                    set_fork(&mut xl, &mut tp, ino, es, e.len as i64);
                    changed = true;
                }
            }
        } else {
            let cands: Vec<u64> = inos.iter().copied().filter(|i| !model.files[i].is_empty() && model.files[i].len() + 1 <= caps[i]).collect();
            if !cands.is_empty() {
                let ino = cands[rng.below(cands.len() as u64) as usize];
                let es = model.files.get_mut(&ino).unwrap();
                let k = rng.below(es.len() as u64) as usize;
                let (off, fsb, len) = es[k];
                // whole extent, its tail, or a hole in the middle
                let (fo, fl) = match if len >= 3 { rng.below(3) } else { 0 } {
                    0 => (0u32, len),
                    1 => (len / 2, len - len / 2),
                    _ => (1u32, len - 2),
                };
                es.remove(k);
                if fo > 0 {
                    es.push((off, fsb, fo));
                }
                let end = fo + fl;
                if end < len {
                    es.push((off + end as u64, fsb + end as u64, len - end));
                }
                es.sort();
                let e = Extent { agno: (fsb >> agblklog) as u32, agbno: (fsb & ((1 << agblklog) - 1)) as u32 + fo, len: fl };
                set_fork(&mut xl, &mut tp, ino, es, -(fl as i64));
                Alloc::new(&mut xl, &mut tp).free_extent(&mut d, e, Owner::File { ino, off: off + fo as u64, flags: 0 });
                changed = true;
            }
        }
        Alloc::new(&mut xl, &mut tp).finish(&mut d).expect("finish");
        xl.trans_commit(tp).expect("commit");
        if changed {
            commits += 1;
            snaps.push(model.clone());
        }
        if cfg.verify {
            let mut tp = xl.trans_alloc(512).unwrap();
            for ag in 0..sb.agcount {
                match Alloc::new(&mut xl, &mut tp).verify_ag(ag) {
                    Ok(v) => {
                        for k in 0..3 {
                            maxlev[k] = maxlev[k].max(v.levels[k]);
                        }
                    }
                    Err(e) => panic!("step {} ag {}: {:?}", step, ag, e),
                }
            }
            xl.trans_cancel(tp).unwrap();
        }
        match rng.below(14) {
            0 => xl.log_force().expect("force"),
            1 => {
                xl.log_force().expect("force");
                xl.ail_push_all().expect("ail");
            }
            _ => {}
        }
        if xl.stats.checkpoints != cp_before || cpseen != xl.stats.checkpoints {
            cpseen = xl.stats.checkpoints;
            acks.push((xl.dev.journal.len(), commits));
        }
    }
    if cfg.verify {
        eprintln!("max levels seen: bno {} cnt {} rmap {}", maxlev[0], maxlev[1], maxlev[2]);
    }
    if cfg.unmount {
        xl.unmount().expect("unmount");
    }
    eprintln!("stats {:?} head {:?} tail {:?}", xl.stats, xl.head(), xl.tail());
    let journal = xl.dev.journal.clone();
    Run { journal, snaps, acks, inos }
}

fn copy_sparse(src: &str, dst: &str) -> File {
    let _ = std::fs::remove_file(dst);
    let st = std::process::Command::new("cp").args(["--sparse=always", src, dst]).status().unwrap();
    assert!(st.success());
    OpenOptions::new().read(true).write(true).open(dst).unwrap()
}

fn print_freesp(img: &str) {
    let f = File::open(img).unwrap();
    let sb = open_sb(&f);
    let dev = Raw(&f);
    let mut bad = false;
    for ag in 0..sb.agcount {
        let v = AgView::read(&dev, &sb, ag).expect("view");
        let chk = v.verify();
        let blocks: u64 = v.bno.iter().map(|x| x.1 as u64).sum();
        println!(
            "AG {} freeblks {} longest {} btreeblks {} flcount {} extents {} blocks {} rmaprecs {}{}",
            ag,
            v.freeblks,
            v.longest,
            v.btreeblks,
            v.flcount,
            v.bno.len(),
            blocks,
            v.rmap.len(),
            match chk {
                Ok(()) => String::new(),
                Err(e) => {
                    bad = true;
                    format!(" CHECK-FAILED {}", e)
                }
            }
        );
    }
    if bad {
        std::process::exit(1);
    }
}

fn write_manifest(path: &str, r: &Run, acked: usize, all: bool) {
    let mut m = File::create(format!("{}.manifest", path)).unwrap();
    writeln!(m, "inodes {}", r.inos.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(" ")).unwrap();
    writeln!(m, "acked {}", acked).unwrap();
    for (j, s) in r.snaps.iter().enumerate() {
        if !all && j + 1 != r.snaps.len() {
            continue;
        }
        writeln!(m, "snap {}", j).unwrap();
        for l in s.text() {
            writeln!(m, "{}", l).unwrap();
        }
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let num = |i: usize| a[i].parse::<u64>().unwrap();
    match a.get(1).map(String::as_str) {
        Some("prep") => {
            let f = OpenOptions::new().read(true).write(true).open(&a[2]).unwrap();
            let sb = open_sb(&f);
            let mut d = RwFile(f);
            format_clean_log(&mut d, &sb, num(3) as u32, num(4) as u32).expect("format");
            println!("prepped cycle {} blk {}", a[3], a[4]);
        }
        Some("events") => {
            let r = workload(&a[2], num(3), &Cfg { unmount: num(3) % 3 == 1, verify: false });
            println!("events {} commits {}", r.journal.len(), r.snaps.len() - 1);
        }
        Some("selftest") => {
            let r = workload(&a[2], num(3), &Cfg { unmount: true, verify: true });
            println!("selftest OK events {} commits {}", r.journal.len(), r.snaps.len() - 1);
        }
        Some("crash") => {
            let r = workload(&a[2], num(4), &Cfg { unmount: num(4) % 3 == 1, verify: false });
            let k = (num(5) as usize).min(r.journal.len());
            let out = copy_sparse(&a[2], &a[3]);
            let mut rng = Rng(num(7) | 1);
            let sb = open_sb(&out);
            let l0 = sb.fsb_daddr(sb.logstart);
            crash_image_unit(&out, &r.journal, k, num(6) as u32, &mut rng, (l0, l0 + sb.logblocks as u64 * (sb.blocksize as u64 / 512)), (sb.blocksize / 512) as usize);
            out.sync_all().unwrap();
            if let Ok(w) = std::env::var("XFSALLOC_WATCH") {
                let w: u64 = w.parse().unwrap();
                let (dur, pend) = classify(&r.journal, k);
                for (i, ev) in r.journal.iter().enumerate().take(k + 1) {
                    if let Ev::W { daddr, data, .. } = ev {
                        if *daddr <= w && w < *daddr + (data.len() / 512) as u64 {
                            let o = (w - *daddr) as usize * 512;
                            let crc_ok = data.len() >= o + 1024 && xfs_core::crc::verify_cksum(&data[o..o + 1024], 52);
                            eprintln!("W#{} daddr {} len {} lsn {:x} crc_ok {} durable {} pending {}", i, daddr, data.len() / 512, u64::from_be_bytes(data[o + 24..o + 32].try_into().unwrap()), crc_ok, dur.contains(&i), pend.contains(&i));
                        }
                    }
                }
            }
            let acked = r.acks.iter().filter(|(e, _)| *e <= k).map(|(_, c)| *c).max().unwrap_or(0);
            write_manifest(&a[3], &r, acked, true);
            println!("crash k={} of {} acked={} commits={}", k, r.journal.len(), acked, r.snaps.len() - 1);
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
            write_manifest(&a[3], &r, r.snaps.len() - 1, false);
            println!("final events {} commits {}", r.journal.len(), r.snaps.len() - 1);
        }
        Some("freesp") => print_freesp(&a[2]),
        Some("state") => {
            let txt = std::fs::read_to_string(&a[3]).unwrap();
            let mut lines = txt.lines();
            let inos: Vec<u64> = lines.next().unwrap().split_whitespace().skip(1).map(|x| x.parse().unwrap()).collect();
            let acked: usize = lines.next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
            let mut snaps: Vec<(usize, Vec<String>)> = Vec::new();
            for l in lines {
                if let Some(n) = l.strip_prefix("snap ") {
                    snaps.push((n.parse().unwrap(), Vec::new()));
                } else {
                    snaps.last_mut().unwrap().1.push(l.to_string());
                }
            }
            let got = read_state(&a[2], a.get(4).map(String::as_str) == Some("replay"), &inos);
            let hash = got.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, l| l.bytes().fold(h, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3)));
            let total = snaps.last().map_or(0, |s| s.0);
            match snaps.iter().find(|(j, s)| *j >= acked && *s == got) {
                Some((j, _)) => println!("STATE {:016x} j={} acked={} total={} OK", hash, j, acked, total),
                None => {
                    println!("STATE {:016x} j=none acked={} total={} MISMATCH", hash, acked, total);
                    std::process::exit(1);
                }
            }
        }
        _ => eprintln!("usage: see the header of examples/xfsalloc.rs"),
    }
}
