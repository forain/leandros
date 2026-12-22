//! xfstrans: host driver for the log writer (lane xfstrans). Never touches a device: images are
//! regular files made by the caller.
//!   xfstrans prep BASE CYCLE BLK        format BASE's log clean at (cycle, blk) (start near the wrap)
//!   xfstrans events BASE SEED           run the seeded workload, print "events N commits C"
//!   xfstrans crash BASE OUT SEED K MODE RSEED   OUT = copy of BASE + the writes that survive a
//!                                       crash after K journal events; OUT.manifest = expected states
//!   xfstrans final BASE OUT SEED        workload + clean unmount applied to OUT (a copy of BASE)
//!   xfstrans state IMG MANIFEST [replay]   which snapshot of the manifest IMG matches (replay =
//!                                       through our in-memory log replay first); prints STATE line
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::FileExt;
use xfs_core::inode::Timestamp;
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

/// Core-trait view of an image, optionally through our log replay.
struct View {
    f: File,
    rec: Option<Recovered>,
}
struct Raw<'a>(&'a File);
impl BlockDev for Raw<'_> {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        buf.fill(0);
        self.0.read_at(buf, daddr * 512).map_err(|_| LogError::Io)?;
        Ok(())
    }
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

#[derive(Clone, PartialEq)]
struct St {
    mode: u16,
    uid: u32,
    at: Timestamp,
    mt: Timestamp,
    ct: Timestamp,
    cc: u64,
}
#[derive(Clone, PartialEq)]
struct Model {
    inodes: BTreeMap<u64, St>,
    label: [u8; 12],
    /// AGF 0 spare bytes (agf_spare64): `agfa` at 100..108 (chunk 0 of the buffer) and `agfb` at
    /// 132..140 (chunk 1): two chunks of one buffer that change independently.
    agfa: [u8; 8],
    agfb: [u8; 8],
}
impl Model {
    fn text(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .inodes
            .iter()
            .map(|(i, s)| {
                format!(
                    "I {} {:o} {} {}.{} {}.{} {}.{} {}",
                    i, s.mode, s.uid, s.at.sec, s.at.nsec, s.mt.sec, s.mt.nsec, s.ct.sec, s.ct.nsec, s.cc
                )
            })
            .collect();
        v.push(format!("L {}", self.label.iter().map(|b| format!("{:02x}", b)).collect::<String>()));
        v.push(format!("A {}", self.agfa.iter().map(|b| format!("{:02x}", b)).collect::<String>()));
        v.push(format!("B {}", self.agfb.iter().map(|b| format!("{:02x}", b)).collect::<String>()));
        v
    }
}

fn open_sb(f: &File) -> Superblock {
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    Superblock::open(&b).expect("superblock").0
}

fn read_state(img: &str, replay: bool, inos: &[u64]) -> Model {
    let f = File::open(img).unwrap();
    let sb = open_sb(&f);
    let rec = if replay { Some(recover(&Raw(&f), &sb).expect("our replay")) } else { None };
    let fs = Fs::open(View { f, rec }).expect("fs open");
    let mut m = Model { inodes: BTreeMap::new(), label: [0; 12], agfa: [0; 8], agfb: [0; 8] };
    for &i in inos {
        let d = fs.iget(i).expect("iget").d;
        m.inodes.insert(i, St { mode: d.mode, uid: d.uid, at: d.atime, mt: d.mtime, ct: d.ctime, cc: d.changecount });
    }
    let mut s = [0u8; 512];
    xfs_core::read::BlockDev::read(fs.dev(), 0, &mut s).unwrap();
    m.label.copy_from_slice(&s[108..120]);
    xfs_core::read::BlockDev::read(fs.dev(), 1, &mut s).unwrap();
    m.agfa.copy_from_slice(&s[100..108]);
    m.agfb.copy_from_slice(&s[132..140]);
    m
}

struct Run {
    journal: Vec<Ev>,
    snaps: Vec<Model>,
    /// (journal length when acked, commits acked)
    acks: Vec<(usize, usize)>,
    inos: Vec<u64>,
    final_dev: Option<SimDev>,
}

/// Set the permission bits of `ino` in the open transaction; returns the new model state.
fn chmod(xl: &mut XLog<SimDev>, tp: &mut Txn, ino: u64, perm: u16, cur: &St) -> St {
    let mut st = cur.clone();
    st.mode = (st.mode & 0o170000) | perm;
    st.cc += 1;
    let ip = xl.inode_mut(tp, ino).expect("inode");
    ip[2..4].copy_from_slice(&st.mode.to_be_bytes());
    ip[104..112].copy_from_slice(&st.cc.to_be_bytes());
    xl.log_inode(tp, ino).unwrap();
    st
}

/// Overwrite 8 spare bytes of AGF 0 at `off` (100 = chunk 0, 132 = chunk 1); logs them in `tp`.
fn agf_bytes(xl: &mut XLog<SimDev>, tp: &mut Txn, rng: &mut Rng, off: usize) -> [u8; 8] {
    let mut v = [0u8; 8];
    for b in v.iter_mut() {
        *b = 1 + rng.below(250) as u8;
    }
    let agf = xl.buf_get(tp, 1, 1, BLFT_AGF).expect("agf buf");
    agf[off..off + 8].copy_from_slice(&v);
    xl.log_buf(tp, 1, off, 8).unwrap();
    v
}

/// Overwrite 12 bytes of the sb buffer at `off` with letters; logs them in `tp`.
fn sb_bytes(xl: &mut XLog<SimDev>, tp: &mut Txn, rng: &mut Rng, off: usize) -> [u8; 12] {
    let mut v = [0u8; 12];
    for b in v.iter_mut() {
        *b = b'a' + rng.below(26) as u8;
    }
    let sbuf = xl.buf_get(tp, 0, 1, BLFT_SB).expect("sb buf");
    sbuf[off..off + 12].copy_from_slice(&v);
    xl.log_buf(tp, 0, off, 12).unwrap();
    v
}

fn workload(base: &str, seed: u64, unmount: bool, fail: Option<usize>) -> Run {
    let f = File::open(base).unwrap();
    let sb = open_sb(&f);
    // Targets: the first allocated inodes of AG 0 (regular files, dirs, symlinks all work).
    let fsv = Fs::open(View { f: File::open(base).unwrap(), rec: None }).unwrap();
    let lap = std::env::var("XFSTRANS_SCEN").map_or(false, |s| s == "lap");
    // bN[w]: N items in the AIL at one push, from two checkpoints of several records
    let batch: Option<usize> = std::env::var("XFSTRANS_SCEN").ok().and_then(|s| s.strip_prefix('b')?.trim_end_matches('w').parse().ok());
    let inos: Vec<u64> = if let Some(n) = batch {
        // two items are buffers (superblock, AGF 0)
        let v: Vec<u64> = (0..sb.agcount).flat_map(|ag| fsv.allocated_inodes(ag).unwrap()).take(n - 2).collect();
        assert_eq!(v.len(), n - 2, "the image has too few inodes");
        v
    } else if lap {
        (0..4).flat_map(|ag| fsv.allocated_inodes(ag).unwrap().into_iter().take(500)).collect()
    } else {
        fsv.allocated_inodes(0).unwrap().into_iter().take(40).collect()
    };
    let mut model = read_state(base, false, &inos);
    let mut dev = SimDev::new(f);
    dev.fail_write = fail;
    let mut xl = XLog::open(dev, sb.clone()).expect("open log");
    // a tiny cache: eviction and reloads run all the time
    if let Some(n) = std::env::var("XFS_CACHE_MAX").ok().and_then(|v| v.parse().ok()) {
        xl.cache_max = n;
    }
    if seed % 4 == 3 {
        xl.iclog_bytes = 1024;
    }
    // Scenarios (env XFSTRANS_SCEN) aimed at one review finding each; "" = the plain random workload.
    //   m1  buffer relogs with different chunks while another item is pushable (dirty-chunk map)
    //   m2  items modified by open transactions across an AIL push (explicit and via trans_alloc)
    //   m3  checkpoints of dozens of records (64-byte iclogs, rare forces)
    //   lap tiny log run for several laps without the unmount reserve: head laps onto the tail,
    //       stale valid records of the previous lap lie ahead of the head
    //   bN  N items in the AIL when it is pushed (the push works in batches of 512), then records with the moved
    //       tail; the script's suffix w starts the log just before its end: the first checkpoint wraps
    let scen = std::env::var("XFSTRANS_SCEN").unwrap_or_default();
    if scen == "m3" {
        xl.iclog_bytes = 64;
    }
    if scen == "lap" {
        xl.unmount_reserve = false;
    }
    let stress = seed % 6 == 5 && scen.is_empty();
    if stress {
        xl.space_limit_bb = 64;
    }
    let big = sb.features_ro_compat != u32::MAX; // bigtime is set on every image we make
    let _ = big;
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut snaps = vec![model.clone()];
    let mut acks = vec![(0usize, 0usize)];
    let mut commits = 0usize;
    let mut cpseen = 0u64;
    macro_rules! snap {
        () => {{
            commits += 1;
            snaps.push(model.clone());
        }};
    }
    macro_rules! ack {
        () => {{
            if xl.stats.checkpoints != cpseen {
                #[allow(unused_assignments)] // the last use of the macro
                { cpseen = xl.stats.checkpoints; }
                acks.push((xl.dev.journal.len(), commits));
            }
        }};
    }
    let mut nsteps = if stress { 500 + rng.below(300) as usize } else { 30 + rng.below(40) as usize };
    if scen == "lap" {
        nsteps = 1500 + rng.below(100) as usize;
    }
    if scen == "m1" || scen == "m2" || batch.is_some() {
        nsteps = 0;
    }
    if let Some(n) = batch {
        for half in 0..2 {
            let mut tp = xl.trans_alloc(2048 + 272 * n as u32).expect("alloc");
            for i in inos.iter().skip(half).step_by(2) {
                let st = chmod(&mut xl, &mut tp, *i, 0o701 + half as u16, &model.inodes[i]);
                model.inodes.insert(*i, st);
            }
            if half == 0 {
                model.agfa = agf_bytes(&mut xl, &mut tp, &mut rng, 100);
            } else {
                model.label = sb_bytes(&mut xl, &mut tp, &mut rng, 108);
            }
            xl.trans_commit(tp).unwrap();
            snap!();
            xl.log_force().unwrap();
            ack!();
        }
        assert_eq!(xl.ail_len(), n);
        for round in 0..2 {
            // the first inode is pinned by the CIL in round 1: it stays in the AIL
            xl.ail_push_all().unwrap();
            let mut tp = xl.trans_alloc(2048).expect("alloc");
            for i in &inos[..3] {
                let st = chmod(&mut xl, &mut tp, *i, 0o610 + round, &model.inodes[i]);
                model.inodes.insert(*i, st);
            }
            xl.trans_commit(tp).unwrap();
            snap!();
            if round == 0 {
                xl.log_force().unwrap();
                ack!();
                let st = {
                    let mut tp = xl.trans_alloc(512).expect("alloc");
                    let st = chmod(&mut xl, &mut tp, inos[0], 0o640, &model.inodes[&inos[0]]);
                    xl.trans_commit(tp).unwrap();
                    st
                };
                model.inodes.insert(inos[0], st);
                snap!();
            }
        }
        xl.log_force().unwrap();
        ack!();
    }
    if scen == "m1" {
        for round in 0..3 {
            let x = inos[round];
            // checkpoint 1 logs chunk 0 of the AGF
            let mut tp = xl.trans_alloc(512).expect("alloc");
            model.agfa = agf_bytes(&mut xl, &mut tp, &mut rng, 100);
            xl.trans_commit(tp).unwrap();
            snap!();
            xl.log_force().unwrap();
            ack!();
            // checkpoint 2 logs only chunk 1 of the AGF (plus an inode)
            let mut tp = xl.trans_alloc(512).expect("alloc");
            model.agfb = agf_bytes(&mut xl, &mut tp, &mut rng, 132);
            let st = chmod(&mut xl, &mut tp, x, 0o600 + round as u16, &model.inodes[&x]);
            model.inodes.insert(x, st);
            xl.trans_commit(tp).unwrap();
            snap!();
            xl.log_force().unwrap();
            ack!();
            // a third change keeps the AGF in the CIL (pinned) across an AIL push
            let mut tp = xl.trans_alloc(512).expect("alloc");
            model.agfb = agf_bytes(&mut xl, &mut tp, &mut rng, 132);
            xl.trans_commit(tp).unwrap();
            snap!();
            xl.ail_push_all().unwrap();
            ack!();
            xl.log_force().unwrap();
            ack!();
        }
    }
    if scen == "m2" {
        let (x, y, z) = (inos[0], inos[1], inos[2]);
        // explicit push while tp1 holds an uncommitted change of x
        let mut tp0 = xl.trans_alloc(512).expect("alloc");
        let st = chmod(&mut xl, &mut tp0, x, 0o644, &model.inodes[&x]);
        model.inodes.insert(x, st);
        xl.trans_commit(tp0).unwrap();
        snap!();
        xl.log_force().unwrap();
        ack!();
        let mut tp1 = xl.trans_alloc(512).expect("alloc");
        let st1 = chmod(&mut xl, &mut tp1, x, 0o777, &model.inodes[&x]);
        xl.ail_push_all().unwrap();
        ack!();
        let mut tp2 = xl.trans_alloc(512).expect("alloc");
        let st = chmod(&mut xl, &mut tp2, y, 0o600, &model.inodes[&y]);
        model.inodes.insert(y, st);
        xl.trans_commit(tp2).unwrap();
        snap!();
        xl.log_force().unwrap();
        ack!();
        model.inodes.insert(x, st1);
        xl.trans_commit(tp1).unwrap();
        snap!();
        xl.log_force().unwrap();
        ack!();
        // the same through trans_alloc pass 0: a tiny space limit makes the next alloc push the AIL
        let mut tp3 = xl.trans_alloc(512).expect("alloc");
        let st = chmod(&mut xl, &mut tp3, y, 0o640, &model.inodes[&y]);
        model.inodes.insert(y, st);
        xl.trans_commit(tp3).unwrap();
        snap!();
        xl.log_force().unwrap();
        ack!();
        let mut tp4 = xl.trans_alloc(512).expect("alloc");
        let st4 = chmod(&mut xl, &mut tp4, y, 0o700, &model.inodes[&y]);
        let lim = xl.space_limit_bb;
        xl.space_limit_bb = 9;
        let _ = xl.trans_alloc(1024); // LogFull after pushing; must not have written y home
        xl.space_limit_bb = lim;
        ack!();
        let mut tp5 = xl.trans_alloc(512).expect("alloc");
        let st = chmod(&mut xl, &mut tp5, z, 0o600, &model.inodes[&z]);
        model.inodes.insert(z, st);
        xl.trans_commit(tp5).unwrap();
        snap!();
        xl.log_force().unwrap();
        ack!();
        model.inodes.insert(y, st4);
        xl.trans_commit(tp4).unwrap();
        snap!();
        xl.log_force().unwrap();
        ack!();
    }
    let mut clock = 1_700_000_000i64 + seed as i64 * 1000;
    for _ in 0..nsteps {
        let mut r = rng.below(12);
        if scen == "m3" && r >= 9 {
            r = if rng.below(8) == 0 { 10 } else { 0 };
        }
        let cp_before = xl.stats.checkpoints;
        let mut committed = false;
        if r < 8 {
            // lap: big transactions (500..1500 inodes) burn the 64 MiB log in a few hundred checkpoints
            let n = if scen == "lap" { 500 + rng.below(1000) } else { 1 + rng.below(3) };
            // reserve honestly: every inode item logs its item headers + the 176-byte core (~250 bytes)
            let mut tp = xl.trans_alloc(1024 + 272 * n as u32).expect("alloc");
            for _ in 0..n {
                let ino = inos[rng.below(inos.len() as u64) as usize];
                clock += 1 + rng.below(50) as i64;
                let ts = Timestamp { sec: clock, nsec: rng.below(1_000_000_000) as u32 };
                let kind = rng.below(4);
                let ip = xl.inode_mut(&mut tp, ino).expect("inode");
                let bigtime = u64::from_be_bytes(ip[120..128].try_into().unwrap()) & xfs_core::inode::DIFLAG2_BIGTIME != 0;
                let st = model.inodes.get_mut(&ino).unwrap();
                match kind {
                    0 => {
                        st.mt = ts;
                        st.ct = ts;
                        ip[40..48].copy_from_slice(&ts.encode(bigtime).to_be_bytes());
                        ip[48..56].copy_from_slice(&ts.encode(bigtime).to_be_bytes());
                    }
                    1 => {
                        st.at = ts;
                        ip[32..40].copy_from_slice(&ts.encode(bigtime).to_be_bytes());
                    }
                    2 => {
                        let perm = (rng.below(0o7777 + 1)) as u16 & 0o7777;
                        st.mode = (st.mode & 0o170000) | perm;
                        ip[2..4].copy_from_slice(&st.mode.to_be_bytes());
                        st.ct = ts;
                        ip[48..56].copy_from_slice(&ts.encode(bigtime).to_be_bytes());
                    }
                    _ => {
                        st.uid = 1000 + rng.below(100) as u32;
                        ip[8..12].copy_from_slice(&st.uid.to_be_bytes());
                        st.ct = ts;
                        ip[48..56].copy_from_slice(&ts.encode(bigtime).to_be_bytes());
                    }
                }
                st.cc += 1;
                ip[104..112].copy_from_slice(&st.cc.to_be_bytes());
                xl.log_inode(&mut tp, ino).unwrap();
            }
            xl.trans_commit(tp).expect("commit");
            committed = true;
        } else if r == 8 {
            let mut tp = xl.trans_alloc(512).expect("alloc");
            let mut lab = [0u8; 12];
            let k = 1 + rng.below(11) as usize;
            for b in lab.iter_mut().take(k) {
                *b = b'a' + rng.below(26) as u8;
            }
            let sbuf = xl.buf_get(&mut tp, 0, 1, BLFT_SB).expect("sb buf");
            sbuf[108..120].copy_from_slice(&lab);
            model.label = lab;
            xl.log_buf(&mut tp, 0, 108, 12).unwrap();
            xl.trans_commit(tp).expect("commit");
            committed = true;
        } else if r == 9 || r == 10 {
            xl.log_force().expect("force");
        } else {
            xl.log_force().expect("force");
            xl.ail_push_all().expect("ail");
        }
        if committed {
            commits += 1;
            snaps.push(model.clone());
        }
        if xl.stats.checkpoints != cp_before {
            acks.push((xl.dev.journal.len(), commits));
        }
    }
    if unmount {
        xl.unmount().expect("unmount");
    }
    eprintln!("stats {:?} head {:?} tail {:?}", xl.stats, xl.head(), xl.tail());
    let journal = xl.dev.journal.clone();
    Run { journal, snaps, acks, inos, final_dev: Some(xl.dev) }
}

fn copy_sparse(src: &str, dst: &str) -> File {
    let _ = std::fs::remove_file(dst);
    let st = std::process::Command::new("cp").args(["--sparse=always", src, dst]).status().unwrap();
    assert!(st.success());
    OpenOptions::new().read(true).write(true).open(dst).unwrap()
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
            let r = workload(&a[2], num(3), num(3) % 3 == 1, None);
            println!("events {} commits {}", r.journal.len(), r.snaps.len() - 1);
        }
        Some("crash") => {
            let r = workload(&a[2], num(4), num(4) % 3 == 1, None); // seeds = 1 mod 3 also run the unmount inside the crash window
            let k = (num(5) as usize).min(r.journal.len());
            let out = copy_sparse(&a[2], &a[3]);
            let mut rng = Rng(num(7) | 1);
            crash_image(&out, &r.journal, k, num(6) as u32, &mut rng);
            out.sync_all().unwrap();
            let acked = r.acks.iter().filter(|(e, _)| *e <= k).map(|(_, c)| *c).max().unwrap_or(0);
            let mut m = File::create(format!("{}.manifest", a[3])).unwrap();
            writeln!(m, "inodes {}", r.inos.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(" ")).unwrap();
            writeln!(m, "acked {}", acked).unwrap();
            for (j, s) in r.snaps.iter().enumerate() {
                writeln!(m, "snap {}", j).unwrap();
                for l in s.text() {
                    writeln!(m, "{}", l).unwrap();
                }
            }
            println!("crash k={} of {} acked={} commits={}", k, r.journal.len(), acked, r.snaps.len() - 1);
        }
        Some("final") => {
            let r = workload(&a[2], num(4), true, None);
            let out = copy_sparse(&a[2], &a[3]);
            for e in &r.journal {
                if let Ev::W { daddr, data, .. } = e {
                    out.write_all_at(data, daddr * 512).unwrap();
                }
            }
            out.sync_all().unwrap();
            let _ = r.final_dev;
            println!("final events {} commits {}", r.journal.len(), r.snaps.len() - 1);
        }
        Some("state") => {
            let txt = std::fs::read_to_string(&a[3]).unwrap();
            let mut lines = txt.lines();
            let inos: Vec<u64> = lines.next().unwrap().split_whitespace().skip(1).map(|x| x.parse().unwrap()).collect();
            let acked: usize = lines.next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
            let mut snaps: Vec<Vec<String>> = Vec::new();
            for l in lines {
                if l.starts_with("snap ") {
                    snaps.push(Vec::new());
                } else {
                    snaps.last_mut().unwrap().push(l.to_string());
                }
            }
            let got = read_state(&a[2], a.get(4).map(String::as_str) == Some("replay"), &inos).text();
            let hash = got.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, l| l.bytes().fold(h, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3)));
            // The recovered state must be the state after j commits, acked <= j <= total.
            let j = (acked..snaps.len()).find(|j| snaps[*j] == got);
            match j {
                Some(j) => println!("STATE {:016x} j={} acked={} total={} OK", hash, j, acked, snaps.len() - 1),
                None => {
                    println!("STATE {:016x} j=none acked={} total={} MISMATCH", hash, acked, snaps.len() - 1);
                    let (bj, bd) = (0..snaps.len()).map(|j| (j, snaps[j].iter().zip(got.iter()).filter(|(x, y)| x != y).count())).min_by_key(|x| x.1).unwrap();
                    eprintln!("closest snapshot j={} ({} lines differ)", bj, bd);
                    for (x, y) in snaps[bj].iter().zip(got.iter()).filter(|(x, y)| x != y).take(6) {
                        eprintln!("  want {}\n  got  {}", x, y);
                    }
                    std::process::exit(1);
                }
            }
        }
        _ => eprintln!("usage: see the header of examples/xfstrans.rs"),
    }
}
