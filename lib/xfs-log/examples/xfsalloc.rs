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
//! Scenarios of lane xfsalloc2 (data pattern per (inode, file block, generation) written into every
//! new extent through the device WITHOUT a flush, content compared after the crash):
//!   "data"      the mixed workload with data; "datameta" adds an allocate-only phase after the
//!               drain (blocks freed by tree merges come back as data); "busy" strictly alternates
//!               free and reallocate by size (the freed extent is the best fit);
//!   "enospc"    fill AG 0 to zero free blocks, then free and allocate one block at a time there;
//!   "fault"     one free whose work transaction cannot get log space: shutdown, no clean log;
//!   "flags"     owners with the unwritten, bmbt-block and attr-fork rmap flags (image xf).
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::FileExt;
use xfs_core::allocfmt::*;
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

/// (file offset, fs block, length, data generation (0 without data))
type Ext = (u64, u64, u32, u64);

fn scen() -> String {
    std::env::var("XFSALLOC_SCEN").unwrap_or_default()
}
fn data_on() -> bool {
    matches!(scen().as_str(), "data" | "datameta" | "busy")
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

#[derive(Clone, PartialEq)]
struct Model {
    files: BTreeMap<u64, Vec<Ext>>,
    /// rmap records without a file behind them (attr-fork and bmbt-block flags): (agno, start,
    /// len, owner, packed offset).
    phantoms: std::collections::BTreeSet<(u32, u32, u32, u64, u64)>,
}
impl Model {
    fn text(&self) -> Vec<String> {
        let mut v = Vec::new();
        for (i, es) in &self.files {
            let d = data_on();
            v.push(format!("F {} {}", i, es.iter().map(|(o, b, l, g)| if d { format!("{}:{}:{}:{}", o, b, l, g) } else { format!("{}:{}:{}", o, b, l) }).collect::<Vec<_>>().join(",")));
        }
        for (ag, s, l, o, off) in &self.phantoms {
            v.push(format!("P {} {} {} {} {:x}", ag, s, l, o, off));
        }
        v
    }
}

fn read_state(img: &str, replay: bool, inos: &[u64]) -> Vec<String> {
    let f = File::open(img).unwrap();
    let dfile = File::open(img).unwrap();
    let sb = open_sb(&f);
    let recd = if replay { Some(std::rc::Rc::new(recover(&Raw(&f), &sb).expect("our replay"))) } else { None };
    let fs = Fs::open(View { f: f.try_clone().unwrap(), rec: recd.clone() }).expect("fs open");
    let mut m = Model { files: BTreeMap::new(), phantoms: Default::default() };
    for &i in inos {
        let ip = fs.iget(i).expect("iget");
        let map = fs.fork_map(&ip, false).expect("fork map");
        m.files.insert(
            i,
            map.recs
                .iter()
                .map(|r| {
                    let mut g = 0;
                    if data_on() {
                        // the generation the blocks carry; u64::MAX = blocks of mixed or foreign content
                        let bs = sb.blocksize as usize;
                        let mut first = None;
                        g = u64::MAX;
                        for b in 0..r.blockcount as u64 {
                            let mut buf = vec![0u8; bs];
                            dfile.read_at(&mut buf, sb.fsb_daddr(r.startblock + b) * 512).expect("data read");
                            let gen = u64::from_le_bytes(buf[16..24].try_into().unwrap());
                            let ok = buf == pat(i, r.startoff + b, gen, bs);
                            match (first, ok) {
                                (None, true) => {
                                    first = Some(gen);
                                    g = gen;
                                }
                                (Some(f), true) if f == gen => {}
                                _ => {
                                    g = u64::MAX;
                                    break;
                                }
                            }
                        }
                    }
                    (r.startoff, r.startblock, r.blockcount, g)
                })
                .collect(),
        );
    }
    if scen() == "flags" && !replay {
        let f = File::open(img).unwrap();
        for ag in 0..sb.agcount {
            let v = match &recd {
                Some(r) => AgView::read(&Ov { f: &f, rec: r }, &sb, ag),
                None => AgView::read(&Raw(&f), &sb, ag),
            }
            .expect("ag view");
            for r in &v.rmap {
                let (o, off) = (u64::from_be_bytes(r[8..16].try_into().unwrap()), u64::from_be_bytes(r[16..24].try_into().unwrap()));
                if !special_owner(o) && off & (RMAP_ATTR_FORK | RMAP_BMBT_BLOCK) != 0 {
                    m.phantoms.insert((ag, u32::from_be_bytes(r[0..4].try_into().unwrap()), u32::from_be_bytes(r[4..8].try_into().unwrap()), o, off));
                }
            }
        }
    }
    m.text()
}

struct Ov<'a> {
    f: &'a File,
    rec: &'a Recovered,
}
impl BlockDev for Ov<'_> {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        self.rec.read(&Raw(self.f), daddr, buf)
    }
}

fn bmbt(off: u64, fsb: u64, len: u32, unwritten: bool) -> [u8; 16] {
    let l0: u64 = ((unwritten as u64) << 63) | (off << 9) | (fsb >> 43);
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
    /// Journal positions right after the data writes of a new extent (crash points of interest).
    marks: Vec<usize>,
}

struct Cfg {
    unmount: bool,
    verify: bool,
}

/// Rewrite the data fork of `ino` from `es` (sorted), adjusting di_nblocks by `dblocks`.
fn set_fork(xl: &mut XLog<SimDev>, tp: &mut Txn, ino: u64, es: &[Ext], dblocks: i64) {
    let ip = xl.inode_mut(tp, ino).expect("inode");
    let nr64 = u64::from_be_bytes(ip[120..128].try_into().unwrap()) & xfs_core::inode::DIFLAG2_NREXT64 != 0;
    for (i, (o, b, l, g)) in es.iter().enumerate() {
        // scenario flags: generation 1 marks an unwritten extent
        ip[176 + 16 * i..192 + 16 * i].copy_from_slice(&bmbt(*o, *b, *l, scen() == "flags" && *g == 1));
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

/// The base image's empty regular files (the workload's files) and the room of their forks.
fn prelude(base: &str) -> (File, Superblock, Vec<u64>, BTreeMap<u64, usize>) {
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
    (f, sb, inos, caps)
}

fn workload(base: &str, seed: u64, cfg: &Cfg) -> Run {
    match scen().as_str() {
        "enospc" => return enospc(base, seed, cfg),
        "flags" => return flags(base, seed, cfg),
        _ => {}
    }
    let (f, sb, inos, caps) = prelude(base);
    let mut model = Model { files: inos.iter().map(|&i| (i, Vec::new())).collect(), phantoms: Default::default() };
    let mut dev = SimDev::new(f);
    dev.fail_write = None;
    let mut xl = XLog::open(dev, sb.clone()).expect("open log");
    // a tiny cache: eviction and reloads run all the time
    if let Some(n) = std::env::var("XFS_CACHE_MAX").ok().and_then(|v| v.parse().ok()) {
        xl.cache_max = n;
    }
    let scen = scen();
    let mut gen = 0u64;
    let mut marks: Vec<usize> = Vec::new();
    let mut fault_at = if scen == "fault" { 30 + (seed * 37 % 200) as usize } else { usize::MAX };
    let mut faulted = false;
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
    let busy_scen = scen == "busy";
    let mut left5 = 120usize;
    let mut last_free: Option<(u32, u32)> = None;
    loop {
        step += 1;
        let cur: usize = model.files.values().map(|v| v.len()).sum();
        match phase {
            0 if busy_scen && cur * 100 >= capt * 25 => phase = 2,
            0 if cur * 100 >= capt * 85 => phase = 1,
            1 if cur * 100 <= capt * 40 => phase = if frag_only { 4 } else { 2 },
            2 if mixleft == 0 => phase = 3,
            3 if cur * 100 <= capt * 5 => phase = if scen == "datameta" { 5 } else { 4 },
            5 if left5 == 0 => phase = 4,
            _ => {}
        }
        if phase == 4 || step > 20000 {
            break;
        }
        if phase == 2 {
            mixleft -= 1;
        }
        if phase == 5 {
            left5 -= 1;
        }
        let r = rng.below(100);
        let do_alloc = match phase {
            0 => r < 92,
            1 => r < 8,
            2 if busy_scen => step % 2 == 0,
            2 => r < 50,
            5 => true,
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
                let mut pref = if phase == 0 { rng.below(2) as u32 } else { rng.below(sb.agcount as u64) as u32 };
                let mut len = if rng.below(10) == 0 { 1 + rng.below(64) as u32 } else { 1 + rng.below(3) as u32 };
                let mut near = if rng.below(3) == 0 { Some(rng.below(sb.ag_blocks(pref) as u64) as u32) } else { None };
                if let (true, Some((a, l))) = (busy_scen && phase == 2, last_free) {
                    // the extent just freed is the best fit by size
                    (pref, len, near) = (a, l, None);
                }
                let req = Req { minlen: 1, maxlen: len, near, exact: near.is_some() && rng.below(2) == 0, owner: Owner::File { ino, off: next_off, flags: 0 } };
                let ext = Alloc::new(&mut xl, &mut tp).alloc_vextent(&mut d, pref, &req).expect("alloc");
                if let Some(e) = ext {
                    let fsb = ((e.agno as u64) << agblklog) | e.agbno as u64;
                    let off = next_off;
                    next_off += 1000;
                    let mut g = 0;
                    if data_on() {
                        // the data goes to the new blocks right away, no flush: only a log force
                        // (PREFLUSH) makes it durable
                        gen += 1;
                        g = gen;
                        let bs = sb.blocksize as usize;
                        for b in 0..e.len as u64 {
                            xl.dev.write(sb.fsb_daddr(fsb + b), &pat(ino, off + b, g, bs), false, false).expect("data write");
                        }
                        marks.push(xl.dev.journal.len());
                    }
                    let es = model.files.get_mut(&ino).unwrap();
                    es.push((off, fsb, e.len, g));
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
                let (off, fsb, len, g) = es[k];
                // whole extent, its tail, or a hole in the middle
                let (fo, fl) = match if len >= 3 { rng.below(3) } else { 0 } {
                    0 => (0u32, len),
                    1 => (len / 2, len - len / 2),
                    _ => (1u32, len - 2),
                };
                es.remove(k);
                if fo > 0 {
                    es.push((off, fsb, fo, g));
                }
                let end = fo + fl;
                if end < len {
                    es.push((off + end as u64, fsb + end as u64, len - end, g));
                }
                es.sort();
                let e = Extent { agno: (fsb >> agblklog) as u32, agbno: (fsb & ((1 << agblklog) - 1)) as u32 + fo, len: fl };
                set_fork(&mut xl, &mut tp, ino, es, -(fl as i64));
                Alloc::new(&mut xl, &mut tp).free_extent(&mut d, e, Owner::File { ino, off: off + fo as u64, flags: 0 }).unwrap();
                last_free = Some((e.agno, e.len));
                changed = true;
                if step >= fault_at && !faulted {
                    // the transaction after the intents' commit cannot get log space: whatever the
                    // fs does next, a clean log must not hide the intents from recovery
                    faulted = true;
                    d.force_after_intents = true;
                    xl.fault_trans_alloc = Some(0);
                }
            }
        }
        if faulted && xl.fault_trans_alloc.is_some() {
            let r = Alloc::new(&mut xl, &mut tp).finish(&mut d);
            let _ = xl.trans_cancel(tp);
            if r.is_ok() {
                panic!("fault not hit");
            }
            commits += 1;
            snaps.push(model.clone());
            acks.push((xl.dev.journal.len(), commits));
            let u = xl.unmount();
            eprintln!("after the fault: finish {:?}, unmount {:?}", r, u);
            if u.is_ok() {
                eprintln!("UNMOUNT-ACCEPTED");
            }
            let journal = xl.dev.journal.clone();
            return Run { journal, snaps, acks, inos, marks };
        }
        if xl.stats.checkpoints != cpseen {
            // the allocator forced the log (busy extents) before this operation committed
            cpseen = xl.stats.checkpoints;
            acks.push((xl.dev.journal.len(), commits));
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
        if cpseen != xl.stats.checkpoints {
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
    Run { journal, snaps, acks, inos, marks }
}

/// A workload run in steps: one transaction (plus its deferred work) per `op`.
struct St {
    xl: XLog<SimDev>,
    sb: Superblock,
    model: Model,
    snaps: Vec<Model>,
    acks: Vec<(usize, usize)>,
    commits: usize,
    cpseen: u64,
    rng: Rng,
    next_off: u64,
    inos: Vec<u64>,
}

type OpArgs<'a> = (&'a mut XLog<SimDev>, &'a mut Txn, &'a mut Dfops, &'a mut Model, &'a mut u64, &'a Superblock);

impl St {
    fn new(base: &str, seed: u64) -> (St, BTreeMap<u64, usize>) {
        let (f, sb, inos, caps) = prelude(base);
        let model = Model { files: inos.iter().map(|&i| (i, Vec::new())).collect(), phantoms: Default::default() };
        let mut xl = XLog::open(SimDev::new(f), sb.clone()).expect("open log");
        if seed % 4 == 3 {
            xl.iclog_bytes = 2048;
        }
        let st = St {
            xl,
            sb,
            snaps: vec![model.clone()],
            model,
            acks: vec![(0, 0)],
            commits: 0,
            cpseen: 0,
            rng: Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1),
            next_off: 0,
            inos,
        };
        (st, caps)
    }

    fn op(&mut self, f: impl FnOnce(OpArgs) -> bool) {
        let cp_before = self.xl.stats.checkpoints;
        let mut tp = self.xl.trans_alloc(65536).expect("trans_alloc");
        let mut d = Dfops::new();
        d.force_after_intents = self.rng.below(4) == 0;
        let changed = f((&mut self.xl, &mut tp, &mut d, &mut self.model, &mut self.next_off, &self.sb));
        if self.xl.stats.checkpoints != self.cpseen {
            // the allocator forced the log (busy extents) before this operation committed
            self.cpseen = self.xl.stats.checkpoints;
            self.acks.push((self.xl.dev.journal.len(), self.commits));
        }
        let _ = cp_before;
        Alloc::new(&mut self.xl, &mut tp).finish(&mut d).expect("finish");
        self.xl.trans_commit(tp).expect("commit");
        if changed {
            self.commits += 1;
            self.snaps.push(self.model.clone());
        }
        match self.rng.below(14) {
            0 => self.xl.log_force().expect("force"),
            1 => {
                self.xl.log_force().expect("force");
                self.xl.ail_push_all().expect("ail");
            }
            _ => {}
        }
        if self.cpseen != self.xl.stats.checkpoints {
            self.cpseen = self.xl.stats.checkpoints;
            self.acks.push((self.xl.dev.journal.len(), self.commits));
        }
    }

    fn done(mut self, cfg: &Cfg) -> Run {
        if cfg.unmount {
            self.xl.unmount().expect("unmount");
        }
        eprintln!("stats {:?} head {:?} tail {:?}", self.xl.stats, self.xl.head(), self.xl.tail());
        Run { journal: self.xl.dev.journal.clone(), snaps: self.snaps, acks: self.acks, inos: self.inos, marks: Vec::new() }
    }
}

/// Allocate; no space is an answer (the transaction may be dirty then: the caller commits).
fn alloc1(xl: &mut XLog<SimDev>, tp: &mut Txn, d: &mut Dfops, pref: u32, minlen: u32, maxlen: u32, owner: Owner) -> Option<Extent> {
    let req = Req { minlen, maxlen, near: None, exact: false, owner };
    match Alloc::new(xl, tp).alloc_vextent(d, pref, &req) {
        Ok(e) => e,
        Err(LogError::NoSpace) => None,
        Err(e) => panic!("alloc: {:?}", e),
    }
}

fn add_ext(xl: &mut XLog<SimDev>, tp: &mut Txn, sb: &Superblock, m: &mut Model, ino: u64, off: u64, e: Extent, g: u64) {
    let fsb = ((e.agno as u64) << sb.agblklog) | e.agbno as u64;
    let es = m.files.get_mut(&ino).unwrap();
    es.push((off, fsb, e.len, g));
    set_fork(xl, tp, ino, es, e.len as i64);
}

/// (free blocks, AGFL count) of an AG as the allocator sees it.
fn ag_free(xl: &mut XLog<SimDev>, ag: u32) -> (u32, u32) {
    let mut tp = xl.trans_alloc(512).unwrap();
    let mut a = Alloc::new(xl, &mut tp);
    let r = (a.agf_get(ag, 52).unwrap(), a.agf_get(ag, 48).unwrap());
    xl.trans_cancel(tp).unwrap();
    r
}

/// MF2: an AG without a free block. Victims of three blocks, everything else of AG 0 taken, then
/// cycles of "free the middle block of a victim, allocate one block for it" that split the rmapbt
/// leaves while the AG has no free space. Freeing must work in a full AG.
fn enospc(base: &str, seed: u64, cfg: &Cfg) -> Run {
    let (mut st, _caps) = St::new(base, seed);
    let inos = st.inos.clone();
    let agblklog = st.sb.agblklog;
    for &ino in &inos[..160] {
        st.op(|(xl, tp, d, m, no, sb)| {
            let off = *no;
            *no += 1000;
            match alloc1(xl, tp, d, 0, 3, 3, Owner::File { ino, off, flags: 0 }) {
                Some(e) => {
                    add_ext(xl, tp, sb, m, ino, off, e, 0);
                    true
                }
                None => false,
            }
        });
    }
    let mut fi = 160;
    while fi < inos.len() && ag_free(&mut st.xl, 0).0 > 0 {
        let ino = inos[fi];
        fi += 1;
        let mut got = false;
        st.op(|(xl, tp, d, m, no, sb)| {
            let off = *no;
            *no += 1000;
            match alloc1(xl, tp, d, 0, 1, 2_000_000, Owner::File { ino, off, flags: 0 }) {
                Some(e) => {
                    add_ext(xl, tp, sb, m, ino, off, e, 0);
                    got = true;
                    true
                }
                None => false,
            }
        });
        if !got {
            break;
        }
    }
    eprintln!("ag 0 free/flcount after the fill: {:?}", ag_free(&mut st.xl, 0));
    for k in 0..160 {
        let ino = inos[k];
        let v = st.model.files[&ino].iter().find(|e| e.2 == 3 && (e.1 >> agblklog) == 0).cloned();
        let (off, fsb, _, g) = match v {
            Some(v) => v,
            None => continue,
        };
        st.op(|(xl, tp, d, m, _no, sb)| {
            let es = m.files.get_mut(&ino).unwrap();
            let k = es.iter().position(|e| e.1 == fsb && e.0 == off).unwrap();
            es.remove(k);
            es.push((off, fsb, 1, g));
            es.push((off + 2, fsb + 2, 1, g));
            es.sort();
            set_fork(xl, tp, ino, es, -1);
            let e = Extent { agno: 0, agbno: (fsb & ((1 << sb.agblklog) - 1)) as u32 + 1, len: 1 };
            Alloc::new(xl, tp).free_extent(d, e, Owner::File { ino, off: off + 1, flags: 0 }).unwrap();
            true
        });
        st.op(|(xl, tp, d, m, no, sb)| {
            let off = *no;
            *no += 1000;
            match alloc1(xl, tp, d, 0, 1, 1, Owner::File { ino, off, flags: 0 }) {
                Some(e) => {
                    add_ext(xl, tp, sb, m, ino, off, e, 0);
                    true
                }
                None => false,
            }
        });
    }
    eprintln!("ag 0 free/flcount at the end: {:?}", ag_free(&mut st.xl, 0));
    st.done(cfg)
}

/// MF3: rmap flags. Unwritten extents of real files; attr-fork and bmbt-block mappings with no
/// inode behind them (owners are unused inodes), freed again by the end. After a crash the
/// mappings Linux's replay leaves must be exactly the model's.
fn flags(base: &str, seed: u64, cfg: &Cfg) -> Run {
    let (mut st, _caps) = St::new(base, seed);
    let inos = st.inos.clone();
    let nag = st.sb.agcount;
    let pino: Vec<u64> = inos[200..208].to_vec();
    let mut unwritten: Vec<(u64, u64, Extent)> = Vec::new();
    let mut phantoms: Vec<(Extent, u64, u64)> = Vec::new(); // extent, owner, packed offset
    for i in 0..120usize {
        let nino = inos[40 + i % 160];
        let pref = (i as u32) % nag;
        let len = 1 + (st.rng.below(3) as u32);
        st.op(|(xl, tp, d, m, no, sb)| {
            let off = *no;
            *no += 1000;
            match alloc1(xl, tp, d, pref, 1, len, Owner::File { ino: nino, off, flags: 0 }) {
                Some(e) => {
                    add_ext(xl, tp, sb, m, nino, off, e, 0);
                    true
                }
                None => false,
            }
        });
        let owner = pino[i % 8];
        match i % 3 {
            0 => {
                let ino = inos[(i / 3) % 40];
                let len = 1 + st.rng.below(6) as u32;
                let mut rec = None;
                st.op(|(xl, tp, d, m, no, sb)| {
                    let off = *no;
                    *no += 1000;
                    match alloc1(xl, tp, d, pref, 1, len, Owner::File { ino, off, flags: RMAP_UNWRITTEN }) {
                        Some(e) => {
                            add_ext(xl, tp, sb, m, ino, off, e, 1);
                            rec = Some((ino, off, e));
                            true
                        }
                        None => false,
                    }
                });
                unwritten.extend(rec);
            }
            k => {
                let (fl, l, off) = if k == 1 { (RMAP_ATTR_FORK, 3, 1000 * i as u64) } else { (RMAP_BMBT_BLOCK, 1, 0) };
                let mut rec = None;
                st.op(|(xl, tp, d, m, _no, _sb)| match alloc1(xl, tp, d, pref, l, l, Owner::File { ino: owner, off, flags: fl }) {
                    Some(e) => {
                        m.phantoms.insert((e.agno, e.agbno, e.len, owner, rmap_pack(off, fl)));
                        rec = Some((e, owner, rmap_pack(off, fl)));
                        true
                    }
                    None => false,
                });
                phantoms.extend(rec);
            }
        }
    }
    // free: every other unwritten extent, then every phantom (the attr ones with a hole in the middle)
    for (n, (ino, off, e)) in unwritten.into_iter().enumerate() {
        if n % 2 == 0 {
            continue;
        }
        st.op(|(xl, tp, d, m, _no, sb)| {
            let es = m.files.get_mut(&ino).unwrap();
            let k = es.iter().position(|x| x.0 == off).unwrap();
            es.remove(k);
            set_fork(xl, tp, ino, es, -(e.len as i64));
            let _ = sb;
            Alloc::new(xl, tp).free_extent(d, e, Owner::File { ino, off, flags: RMAP_UNWRITTEN }).unwrap();
            true
        });
    }
    for (e, owner, packed) in phantoms {
        let (off, fl) = (packed & RMAP_OFF_MASK, packed & RMAP_FLAGS);
        let hole = fl == RMAP_ATTR_FORK && e.len == 3;
        let pieces: Vec<Extent> = if hole {
            vec![Extent { len: 1, ..e }, Extent { agbno: e.agbno + 2, len: 1, ..e }]
        } else {
            vec![e]
        };
        if hole {
            st.op(|(xl, tp, d, m, _no, _sb)| {
                m.phantoms.remove(&(e.agno, e.agbno, e.len, owner, packed));
                m.phantoms.insert((e.agno, e.agbno, 1, owner, packed));
                m.phantoms.insert((e.agno, e.agbno + 2, 1, owner, rmap_pack(off + 2, fl)));
                Alloc::new(xl, tp).free_extent(d, Extent { agbno: e.agbno + 1, len: 1, ..e }, Owner::File { ino: owner, off: off + 1, flags: fl }).unwrap();
                true
            });
        }
        for (pi, x) in pieces.into_iter().enumerate() {
            let po = if hole && pi == 1 { off + 2 } else { off };
            st.op(|(xl, tp, d, m, _no, _sb)| {
                let key = if hole { (x.agno, x.agbno, 1, owner, rmap_pack(po, fl)) } else { (e.agno, e.agbno, e.len, owner, packed) };
                m.phantoms.remove(&key);
                Alloc::new(xl, tp).free_extent(d, x, Owner::File { ino: owner, off: po, flags: fl }).unwrap();
                true
            });
        }
    }
    st.done(cfg)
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
    INFLIGHT_PREFLUSH.store(true, std::sync::atomic::Ordering::Relaxed);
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
            println!("events {} commits {} marks {}", r.journal.len(), r.snaps.len() - 1, r.marks.len());
        }
        Some("selftest") => {
            let r = workload(&a[2], num(3), &Cfg { unmount: true, verify: true });
            println!("selftest OK events {} commits {}", r.journal.len(), r.snaps.len() - 1);
        }
        Some("crash") => {
            let r = workload(&a[2], num(4), &Cfg { unmount: num(4) % 3 == 1, verify: false });
            // K >= 1000000: the crash point right after the data writes of the (K - 1000000)-th new extent
            let k = if num(5) >= 1_000_000 { r.marks[(num(5) - 1_000_000) as usize % r.marks.len().max(1)] } else { (num(5) as usize).min(r.journal.len()) };
            let out = copy_sparse(&a[2], &a[3]);
            let mut rng = Rng(num(7) | 1);
            let sb = open_sb(&out);
            let l0 = sb.fsb_daddr(sb.logstart);
            crash_image_unit(&out, &r.journal, k, num(6) as u32, &mut rng, (l0, l0 + sb.logblocks as u64 * (sb.blocksize as u64 / 512)), (sb.blocksize / 512) as usize);
            out.sync_all().unwrap();
            if let Ok(rg) = std::env::var("XFSALLOC_EV") {
                let (lo, hi) = rg.split_once(':').unwrap();
                for i in lo.parse::<usize>().unwrap()..hi.parse::<usize>().unwrap().min(r.journal.len()) {
                    match &r.journal[i] {
                        Ev::F => eprintln!("EV {} flush", i),
                        Ev::W { daddr, data, pre, fua } => eprintln!("EV {} W daddr {} len {} pre {} fua {}", i, daddr, data.len() / 512, pre, fua),
                    }
                }
            }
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
        Some("rmaps") => {
            // rmaps IMG [replay] [AG]: the rmap records (start len owner packed-offset) of the image, with our replay applied
            let f = File::open(&a[2]).unwrap();
            let sb = open_sb(&f);
            let rec = if a.get(3).map(String::as_str) == Some("replay") { Some(std::rc::Rc::new(recover(&Raw(&f), &sb).expect("our replay"))) } else { None };
            let dev = OvR { f: f.try_clone().unwrap(), rec };
            for ag in 0..sb.agcount {
                if a.get(4).map_or(false, |x| x.parse::<u32>().unwrap() != ag) {
                    continue;
                }
                let v = AgView::read(&dev, &sb, ag).expect("view");
                for r in &v.rmap {
                    println!("ag {} start {} len {} owner {} off {:#x}", ag, u32::from_be_bytes(r[0..4].try_into().unwrap()), u32::from_be_bytes(r[4..8].try_into().unwrap()), u64::from_be_bytes(r[8..16].try_into().unwrap()), u64::from_be_bytes(r[16..24].try_into().unwrap()));
                }
            }
        }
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
            let replay = a.get(4).map(String::as_str) == Some("replay");
            let got = read_state(&a[2], replay, &inos);
            if replay {
                // our recovery collects intents but does not finish them: the mappings of
                // attr-fork / bmbt-block owners are only Linux's to show
                for (_, sn) in snaps.iter_mut() {
                    sn.retain(|l| !l.starts_with("P "));
                }
            }
            let hash = got.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, l| l.bytes().fold(h, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3)));
            let total = snaps.last().map_or(0, |s| s.0);
            match snaps.iter().find(|(j, s)| *j >= acked && *s == got) {
                Some((j, _)) => println!("STATE {:016x} j={} acked={} total={} OK", hash, j, acked, total),
                None => {
                    if std::env::var("XFSALLOC_DIFF").is_ok() {
                        for (j, sn) in snaps.iter().filter(|(j, _)| *j >= acked).take(3) {
                            eprintln!("-- vs snapshot {}", j);
                            for (g, w) in got.iter().zip(sn.iter()) {
                                if g != w {
                                    eprintln!("got  {}\nwant {}", g, w);
                                }
                            }
                            if got.len() != sn.len() {
                                eprintln!("lines got {} want {}", got.len(), sn.len());
                            }
                        }
                    }
                    println!("STATE {:016x} j=none acked={} total={} MISMATCH", hash, acked, total);
                    std::process::exit(1);
                }
            }
        }
        _ => eprintln!("usage: see the header of examples/xfsalloc.rs"),
    }
}
