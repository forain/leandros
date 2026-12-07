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
    let mut m = Model { inodes: BTreeMap::new(), label: [0; 12] };
    for &i in inos {
        let d = fs.iget(i).expect("iget").d;
        m.inodes.insert(i, St { mode: d.mode, uid: d.uid, at: d.atime, mt: d.mtime, ct: d.ctime, cc: d.changecount });
    }
    let mut s = [0u8; 512];
    xfs_core::read::BlockDev::read(fs.dev(), 0, &mut s).unwrap();
    m.label.copy_from_slice(&s[108..120]);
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

fn workload(base: &str, seed: u64, unmount: bool, fail: Option<usize>) -> Run {
    let f = File::open(base).unwrap();
    let sb = open_sb(&f);
    // Targets: the first allocated inodes of AG 0 (regular files, dirs, symlinks all work).
    let fsv = Fs::open(View { f: File::open(base).unwrap(), rec: None }).unwrap();
    let inos: Vec<u64> = fsv.allocated_inodes(0).unwrap().into_iter().take(40).collect();
    let mut model = read_state(base, false, &inos);
    let mut dev = SimDev::new(f);
    dev.fail_write = fail;
    let mut xl = XLog::open(dev, sb.clone()).expect("open log");
    if seed % 4 == 3 {
        xl.iclog_bytes = 1024;
    }
    let stress = seed % 6 == 5;
    if stress {
        xl.space_limit_bb = 64;
    }
    let big = sb.features_ro_compat != u32::MAX; // bigtime is set on every image we make
    let _ = big;
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut snaps = vec![model.clone()];
    let mut acks = vec![(0usize, 0usize)];
    let mut commits = 0usize;
    let nsteps = if stress { 500 + rng.below(300) as usize } else { 30 + rng.below(40) as usize };
    let mut clock = 1_700_000_000i64 + seed as i64 * 1000;
    for _ in 0..nsteps {
        let r = rng.below(12);
        let cp_before = xl.stats.checkpoints;
        let mut committed = false;
        if r < 8 {
            let n = 1 + rng.below(3);
            let mut tp = xl.trans_alloc(1024).expect("alloc");
            for _ in 0..n {
                let ino = inos[rng.below(inos.len() as u64) as usize];
                clock += 1 + rng.below(50) as i64;
                let ts = Timestamp { sec: clock, nsec: rng.below(1_000_000_000) as u32 };
                let kind = rng.below(4);
                let ip = xl.inode_mut(ino).expect("inode");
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
            let sbuf = xl.buf_get(0, 1, BLFT_SB).expect("sb buf");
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
