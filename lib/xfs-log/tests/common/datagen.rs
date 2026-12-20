//! Lane xfsw5: the seeded file-data workload, its byte model and the crash verdicts, shared by
//! tests/data.rs and examples/xfsdata.rs (which includes it with #[path]). The including crate root
//! must have `mod sim` (tests/common/sim.rs).
//!
//! A script runs on a `SimDev` over a base image: a setup (files f0..fN, a "victim" file whose data is
//! written, synced and freed again, so stale tagged blocks lie in the free space the files then reuse),
//! then random operations on the files through `DataIo`. The model keeps, per file, the content after
//! every operation ("versions"). A crash after journal event k may show, for each file, any version from
//! the last fsynced one up to the last one started (`window`): the size must be the size of one of them
//! and every 512-byte sector of the content must equal the sector of one of them (a sector is the unit
//! the disk writes atomically). A stale or foreign block matches none of them: every byte is tagged by
//! (file, generation, offset).
#![allow(dead_code)]
use crate::sim::*;
use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use xfs_core::sb::Superblock;
use xfs_log::ops_data::{DBrk, DataIo, FALLOC_KEEP_SIZE, FALLOC_PUNCH_HOLE, FALLOC_ZERO_RANGE};
use xfs_log::*;

pub const NOW: (i64, u32) = (1_700_000_000, 5);
pub const NFILES: usize = 3;

pub fn pat(f: usize, gen: u64, off: u64) -> u8 {
    let mut x = (f as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ gen.wrapping_mul(0xbf58_476d_1ce4_e5b9) ^ off.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    x = x.wrapping_mul(0xd6e8_feb8_6659_fd93);
    x ^= x >> 29;
    (x as u8) | 0x80
}

pub fn tagged(f: usize, gen: u64, off: u64, len: usize) -> Vec<u8> {
    (0..len as u64).map(|i| pat(f, gen, off + i)).collect()
}

#[derive(Clone, Debug)]
pub struct OpRec {
    pub jstart: usize,
    pub jend: usize,
    pub f: usize,
    /// Version index after the operation.
    pub vlast: usize,
    /// For a successful fsync: the version it made durable.
    pub ack: Option<usize>,
    pub desc: String,
}

pub struct Run {
    pub journal: Vec<Ev>,
    pub setup_len: usize,
    pub inos: Vec<u64>,
    pub vers: Vec<Vec<Vec<u8>>>,
    pub ops: Vec<OpRec>,
    pub log: (u64, u64),
    /// First failure seen while running (a read that disagrees with the model, an unexpected error).
    pub err: Option<String>,
}

fn apply_zero(cur: &mut Vec<u8>, off: u64, end: u64) {
    let n = cur.len() as u64;
    for p in off..end.min(n) {
        cur[p as usize] = 0;
    }
}

/// The content of the file on the device as the fork says (the cache is not looked at).
pub fn disk_content(xl: &XLog<SimDev>, ino: u64) -> Result<Vec<u8>> {
    let (fk, sz) = load_ro(xl, ino)?;
    let bs = xl.sb.blocksize as u64;
    let mut out = vec![0u8; sz as usize];
    for e in &fk.exts {
        if e.unw {
            continue;
        }
        for i in 0..e.len as u64 {
            let fbs = (e.off + i) * bs;
            if fbs >= sz {
                break;
            }
            let mut b = vec![0u8; bs as usize];
            xl.dev.read(xl.sb.fsb_daddr(e.fsb + i), &mut b)?;
            let n = (sz - fbs).min(bs) as usize;
            out[fbs as usize..fbs as usize + n].copy_from_slice(&b[..n]);
        }
    }
    Ok(out)
}

pub fn run_script(base: &File, sb: &Superblock, seed: u64, nops: usize, brk: DBrk, maxblocks: u64) -> Run {
    let mut xl = XLog::open(SimDev::new(base.try_clone().unwrap()), sb.clone()).expect("open");
    let bs = sb.blocksize as u64;
    let maxsize = maxblocks * bs;
    let mut io = DataIo::new(&xl);
    let root = sb.rootino;
    let mut inos = Vec::new();
    for i in 0..NFILES {
        inos.push(create(&mut xl, root, format!("f{i}").as_bytes(), 0o100644, 0, 0, None, NOW).expect("create"));
    }
    // the victim: tagged data written, synced, freed again
    let victim = create(&mut xl, root, b"victim", 0o100644, 0, 0, None, NOW).expect("create victim");
    let vd = tagged(9, 77, 0, (64 * bs) as usize);
    assert_eq!(io.write(&mut xl, victim, 0, &vd).expect("victim write"), vd.len());
    io.fsync(&mut xl, victim, false).expect("victim fsync");
    io.truncate(&mut xl, victim, 0).expect("victim truncate");
    io.fsync(&mut xl, victim, false).expect("victim fsync 2");
    xl.log_force().unwrap();
    xl.dev.flush().unwrap();
    io.brk = brk;
    let setup_len = xl.dev.journal.len();
    let log = (sb.fsb_daddr(sb.logstart), sb.fsb_daddr(sb.logstart) + sb.logblocks as u64 * bs / 512);
    let mut run = Run { journal: Vec::new(), setup_len, inos: inos.clone(), vers: vec![vec![Vec::new()]; NFILES], ops: Vec::new(), log, err: None };
    let mut model: Vec<Vec<u8>> = vec![Vec::new(); NFILES];
    let mut rng = Rng(seed.wrapping_mul(0x2545_f491_4f6c_dd1d) | 1);
    for _ in 0..4 {
        rng.next();
    }
    for step in 0..nops {
        let f = rng.below(NFILES as u64) as usize;
        let ino = inos[f];
        let r = rng.below(100);
        let jstart = xl.dev.journal.len();
        let gen = step as u64 + 1;
        let cur = &mut model[f];
        let len0 = cur.len() as u64;
        let mut ack = false;
        let (desc, res): (String, Result<()>) = if r < 52 {
            let off = match rng.below(10) {
                0..=3 => rng.below(len0 + 1),
                4..=5 => len0,
                6..=7 => rng.below(maxsize),
                _ => (len0 + rng.below(2 * bs)).min(maxsize - 1),
            };
            let len = (1 + rng.below(2 * bs + 200)).min(maxsize - off);
            let d = tagged(f, gen, off, len as usize);
            let res = io.write(&mut xl, ino, off, &d).and_then(|n| if n == d.len() { Ok(()) } else { Err(LogError::Invalid("short write")) });
            if res.is_ok() {
                if off > cur.len() as u64 {
                    cur.resize(off as usize, 0);
                }
                let e = (off + len) as usize;
                if e > cur.len() {
                    cur.resize(e, 0);
                }
                cur[off as usize..e].copy_from_slice(&d);
            }
            (format!("write f{f} off {off} len {len}"), res)
        } else if r < 62 {
            let n = if rng.below(3) == 0 { rng.below(maxblocks + 1) * bs } else { rng.below(maxsize + 1) };
            let res = io.truncate(&mut xl, ino, n);
            if res.is_ok() {
                cur.resize(n as usize, 0);
            }
            (format!("truncate f{f} to {n}"), res)
        } else if r < 70 {
            let off = rng.below(maxsize);
            let len = 1 + rng.below(3 * bs);
            let res = io.fallocate(&mut xl, ino, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, off, len);
            if res.is_ok() {
                apply_zero(cur, off, off + len);
            }
            (format!("punch f{f} off {off} len {len}"), res)
        } else if r < 82 {
            let mode = [0, FALLOC_KEEP_SIZE, FALLOC_ZERO_RANGE, FALLOC_ZERO_RANGE | FALLOC_KEEP_SIZE][rng.below(4) as usize];
            let off = rng.below(maxsize);
            let len = (1 + rng.below(3 * bs)).min(maxsize - off);
            let res = io.fallocate(&mut xl, ino, mode, off, len);
            if res.is_ok() {
                if mode & FALLOC_ZERO_RANGE != 0 {
                    apply_zero(cur, off, off + len);
                }
                if mode & FALLOC_KEEP_SIZE == 0 && off + len > cur.len() as u64 {
                    cur.resize((off + len) as usize, 0);
                }
            }
            (format!("fallocate f{f} mode {mode:#x} off {off} len {len}"), res)
        } else if r < 94 {
            let ds = rng.below(2) == 0;
            let res = io.fsync(&mut xl, ino, ds);
            ack = res.is_ok();
            (format!("{} f{f}", if ds { "fdatasync" } else { "fsync" }), res)
        } else {
            let res = io.trim_eof(&mut xl, ino).map(|_| ());
            (format!("trim_eof f{f}"), res)
        };
        let jend = xl.dev.journal.len();
        let mut fail = res.err().map(|e| format!("{desc}: error {e:?}"));
        if fail.is_none() {
            // what a reader sees equals the model
            let got = io.read(&xl, ino, 0, usize::MAX >> 4);
            match got {
                Ok(g) if g == *cur => {}
                Ok(g) => fail = Some(format!("{desc}: read differs from the model (got {} bytes, model {}; first diff at {:?})", g.len(), cur.len(), g.iter().zip(cur.iter()).position(|(a, b)| a != b))),
                Err(e) => fail = Some(format!("{desc}: read error {e:?}")),
            }
        }
        if fail.is_none() && ack {
            match disk_content(&xl, ino) {
                Ok(d) if d == *cur => {}
                Ok(d) => fail = Some(format!("{desc}: after fsync the device content differs from the model ({} vs {} bytes)", d.len(), cur.len())),
                Err(e) => fail = Some(format!("{desc}: device read {e:?}")),
            }
        }
        if let Some(m) = fail {
            run.err = Some(m);
            run.journal = std::mem::take(&mut xl.dev.journal);
            return run;
        }
        if run.vers[f].last() != Some(&*cur) {
            run.vers[f].push(cur.clone());
        }
        let vlast = run.vers[f].len() - 1;
        run.ops.push(OpRec { jstart, jend, f, vlast, ack: if ack { Some(vlast) } else { None }, desc });
    }
    // a clean end: everything written back, the model equals the device after a remount
    for f in 0..NFILES {
        if let Err(e) = io.fsync(&mut xl, inos[f], false) {
            run.err = Some(format!("final fsync f{f}: {e:?}"));
        }
    }
    let jend = xl.dev.journal.len();
    for f in 0..NFILES {
        let vlast = run.vers[f].len() - 1;
        run.ops.push(OpRec { jstart: jend, jend, f, vlast, ack: Some(vlast), desc: "final fsync".into() });
    }
    run.journal = std::mem::take(&mut xl.dev.journal);
    // journal indexes of the run start at the setup length: the SimDev journal holds the setup first
    run
}

/// The journal of `run` includes the setup events first; ops carry absolute indexes.
pub fn window(run: &Run, f: usize, k: usize) -> (usize, usize) {
    let mut lo = 0;
    for o in &run.ops {
        if o.f == f && o.jend <= k {
            if let Some(a) = o.ack {
                lo = lo.max(a);
            }
        }
    }
    let mut hi = lo;
    for o in &run.ops {
        if o.f == f && o.jstart <= k {
            hi = hi.max(o.vlast);
        }
    }
    (lo, hi)
}

/// Verdict for one file: `size` and `data` (the whole content) as the volume shows them after the crash.
pub fn verdict(run: &Run, f: usize, k: usize, size: u64, data: &[u8]) -> std::result::Result<(), String> {
    let (lo, hi) = window(run, f, k);
    let vs = &run.vers[f][lo..=hi];
    if !vs.iter().any(|v| v.len() as u64 == size) {
        return Err(format!("f{f} size {size} is not one of the sizes {:?} of versions {lo}..={hi}", vs.iter().map(|v| v.len()).collect::<Vec<_>>()));
    }
    if data.len() as u64 != size {
        return Err(format!("f{f}: read {} bytes of size {size}", data.len()));
    }
    let mut s = 0usize;
    while s < data.len() {
        let e = (s + 512).min(data.len());
        let d = &data[s..e];
        let ok = vs.iter().any(|v| {
            (s..e).all(|i| d[i - s] == v.get(i).copied().unwrap_or(0))
        });
        if !ok {
            let vb: Vec<String> = vs.iter().enumerate().map(|(i, v)| format!("v{}:{:02x?}", lo + i, v.get(s..(s + 4).min(v.len())).unwrap_or(&[]))).collect();
            return Err(format!("f{f} bytes {s}..{e} match none of versions {lo}..={hi} (acked {lo}): stale or lost data; disk {:02x?} versions {} firstdiff-vs-last {:?}", &d[..d.len().min(4)], vb.join(" "), (s..e).find(|&i| d[i - s] != vs[vs.len() - 1].get(i).copied().unwrap_or(0)).map(|i| (i, d[i - s], vs[vs.len() - 1].get(i).copied()))));
        }
        s = e;
    }
    Ok(())
}

// ---- crash images ---------------------------------------------------------------------------------

/// The sectors a crash after `k` events leaves, as an overlay over the base image (same rules as
/// `crash_image_unit`).
pub fn crash_ov(journal: &[Ev], k: usize, mode: u32, rng: &mut Rng, log: (u64, u64), unit: usize) -> BTreeMap<u64, [u8; 512]> {
    let (mut durable, mut pending) = classify(journal, k);
    let mut inflight = k < journal.len();
    // the write in flight carries PREFLUSH: any sector of it that landed proves the flush before it completed
    if let Some(Ev::W { pre: true, .. }) = journal.get(k) {
        if rng.below(2) == 0 {
            durable.append(&mut pending);
        } else {
            inflight = false;
        }
    }
    let mut all: Vec<(usize, u8)> = durable.iter().map(|i| (*i, 0u8)).collect();
    for i in pending {
        match mode {
            0 => all.push((i, 0)),
            1 => match rng.below(3) {
                0 => {}
                1 => all.push((i, 0)),
                _ => all.push((i, 1)),
            },
            _ => {}
        }
    }
    if inflight {
        all.push((k, 1));
    }
    all.sort();
    let mut ov: BTreeMap<u64, [u8; 512]> = BTreeMap::new();
    for (i, torn) in all {
        if let Ev::W { daddr, data, .. } = &journal[i] {
            let u = if *daddr >= log.0 && *daddr < log.1 { 1 } else { unit.max(1) };
            let mut dec: BTreeMap<usize, bool> = BTreeMap::new();
            let mut r = Rng(rng.next() | 1);
            for (s, c) in data.chunks(512).enumerate() {
                let keep = torn == 0 || *dec.entry(s / u).or_insert_with(|| r.below(2) == 0);
                if keep {
                    let mut sec = [0u8; 512];
                    sec[..c.len()].copy_from_slice(c);
                    ov.insert(daddr + s as u64, sec);
                }
            }
        }
    }
    ov
}

pub struct Raw<'a> {
    pub base: &'a File,
    pub ov: &'a BTreeMap<u64, [u8; 512]>,
}
impl BlockDev for Raw<'_> {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        for (i, c) in buf.chunks_mut(512).enumerate() {
            let d = daddr + i as u64;
            if let Some(s) = self.ov.get(&d) {
                c.copy_from_slice(&s[..c.len()]);
            } else {
                c.fill(0);
                self.base.read_at(c, d * 512).map_err(|_| LogError::Io)?;
            }
        }
        Ok(())
    }
}

/// Our own replay in memory, then the files read through xfs-core. `Err` is a verdict text.
pub fn check_ours(run: &Run, base: &File, sb: &Superblock, k: usize, ov: &BTreeMap<u64, [u8; 512]>) -> std::result::Result<(), String> {
    struct View<'a> {
        raw: Raw<'a>,
        rec: Recovered,
    }
    impl xfs_core::read::BlockDev for View<'_> {
        fn read(&self, daddr: u64, buf: &mut [u8]) -> xfs_core::Result<()> {
            self.rec.read(&self.raw, daddr, buf).map_err(|_| xfs_core::Error::Io)
        }
    }
    let raw = Raw { base, ov };
    let rec = recover(&raw, sb).map_err(|e| format!("our replay refused the log: {e:?}"))?;
    let fs = xfs_core::read::Fs::open(View { raw, rec }).map_err(|e| format!("fs open after replay: {e:?}"))?;
    for f in 0..NFILES {
        let ip = fs.iget(run.inos[f]).map_err(|e| format!("iget f{f}: {e:?}"))?;
        let size = ip.d.size;
        if size > (1 << 30) {
            return Err(format!("f{f}: size {size} out of range"));
        }
        let mut data = vec![0u8; size as usize];
        let n = fs.read_file(&ip, 0, &mut data).map_err(|e| format!("read f{f}: {e:?}"))?;
        data.truncate(n);
        verdict(run, f, k, size, &data)?;
    }
    Ok(())
}

/// Files read from a mounted directory (Linux after its replay).
pub fn check_dir(run: &Run, k: usize, dir: &std::path::Path) -> std::result::Result<(), String> {
    for f in 0..NFILES {
        let p = dir.join(format!("f{f}"));
        let data = std::fs::read(&p).map_err(|e| format!("read {}: {e}", p.display()))?;
        verdict(run, f, k, data.len() as u64, &data)?;
    }
    Ok(())
}
