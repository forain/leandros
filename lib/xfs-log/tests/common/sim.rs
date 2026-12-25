//! Simulated block device for the write-side tests: reads see the base image plus every write
//! issued so far; writes and cache flushes are journaled so a crash can be rebuilt at any point
//! with the volatile-cache rules of `LogDev` (see `crash_image`).
#![allow(dead_code)] // every test program includes this file and uses a part of it
use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use xfs_log::*;

#[derive(Clone)]
pub enum Ev {
    W { daddr: u64, data: Vec<u8>, pre: bool, fua: bool },
    F,
}

/// Model the PREFLUSH of the write in flight at the crash (see `crash_image_unit`); on for the allocator
/// matrix, whose data writes need it, off for the log writer's older matrix.
pub static INFLIGHT_PREFLUSH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub struct SimDev {
    pub base: File,
    pub ov: BTreeMap<u64, [u8; 512]>,
    pub journal: Vec<Ev>,
    /// Fail the n-th write (0 based) with an I/O error.
    pub fail_write: Option<usize>,
    /// Fail the n-th cache flush (0 based): nothing written before it is known to be durable.
    pub fail_flush: Option<usize>,
    pub nflushes: usize,
    /// Reads that touch this sector fail.
    pub fail_read: Option<u64>,
    pub nwrites: usize,
    /// Journal positions right after the data writes of a new extent (lane xfsbmap).
    pub marks: Vec<usize>,
}

impl SimDev {
    pub fn new(base: File) -> SimDev {
        SimDev { base, ov: BTreeMap::new(), journal: Vec::new(), fail_write: None, fail_flush: None, nflushes: 0, fail_read: None, nwrites: 0, marks: Vec::new() }
    }
}

impl BlockDev for SimDev {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        for (i, c) in buf.chunks_mut(512).enumerate() {
            let d = daddr + i as u64;
            if self.fail_read == Some(d) {
                return Err(LogError::Io);
            }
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

thread_local! {
    /// Set while the simulated device runs a write: the allocations of the device itself (its journal copies the data) are the block
    /// layer's, not the file system's (tests/oom.rs leaves them out of the sweep; the audit of the real block layer is owed).
    #[allow(dead_code)]
    pub static IN_DEV: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
struct DevGuard;
impl DevGuard {
    fn new() -> DevGuard {
        let _ = IN_DEV.try_with(|d| d.set(true));
        DevGuard
    }
}
impl Drop for DevGuard {
    fn drop(&mut self) {
        let _ = IN_DEV.try_with(|d| d.set(false));
    }
}

impl LogDev for SimDev {
    fn write(&mut self, daddr: u64, data: &[u8], pre: bool, fua: bool) -> Result<()> {
        let _dev = DevGuard::new();
        if self.fail_write == Some(self.nwrites) {
            return Err(LogError::Io);
        }
        self.nwrites += 1;
        for (i, c) in data.chunks(512).enumerate() {
            let mut s = [0u8; 512];
            s[..c.len()].copy_from_slice(c);
            self.ov.insert(daddr + i as u64, s);
        }
        self.journal.push(Ev::W { daddr, data: data.to_vec(), pre, fua });
        Ok(())
    }
    fn flush(&mut self) -> Result<()> {
        if self.fail_flush == Some(self.nflushes) {
            return Err(LogError::Io);
        }
        self.nflushes += 1;
        self.journal.push(Ev::F);
        Ok(())
    }
    fn mark(&mut self) {
        self.marks.push(self.journal.len());
    }
}

pub struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x >> 11
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Which journal writes are durable when the machine dies after events `0..k` were issued, and
/// which are merely cached. Durable: followed by a flush, followed by a write that carried
/// PREFLUSH, or itself FUA. Returns (durable write indexes, cached write indexes).
pub fn classify(journal: &[Ev], k: usize) -> (Vec<usize>, Vec<usize>) {
    let mut durable = Vec::new();
    let mut pending: Vec<usize> = Vec::new();
    for (i, e) in journal[..k.min(journal.len())].iter().enumerate() {
        match e {
            Ev::F => durable.append(&mut pending),
            Ev::W { pre, fua, .. } => {
                if *pre {
                    durable.append(&mut pending);
                }
                if *fua {
                    durable.push(i);
                } else {
                    pending.push(i);
                }
            }
        }
    }
    (durable, pending)
}

/// Apply `mode` (0 = every cached write survives, 1 = random subset of cached writes, each
/// possibly torn at a sector boundary, 2 = none survive) to `out`, plus a torn in-flight write
/// k. `out` must already be a copy of the base image.
pub fn crash_image(out: &File, journal: &[Ev], k: usize, mode: u32, rng: &mut Rng) {
    crash_image_unit(out, journal, k, mode, rng, (0, 0), 1)
}

/// `crash_image` with a tear unit: writes outside the log range `log` = (first daddr, daddr past
/// the end) land in groups of `unit` sectors, each group whole or not at all (a metadata block is
/// written atomically, which is what recovery by LSN assumes of the device: a block whose header
/// carries the new LSN but whose body is stale would be skipped by replay). Log writes tear per
/// sector.
pub fn crash_image_unit(out: &File, journal: &[Ev], k: usize, mode: u32, rng: &mut Rng, log: (u64, u64), unit: usize) {
    let (mut durable, mut pending) = classify(journal, k);
    // The write in flight at the crash: when it carries PREFLUSH, any sector of it that landed
    // proves the flush before it completed, so every earlier cached write is durable then.
    let mut inflight = k < journal.len();
    if let (Some(Ev::W { pre: true, .. }), true) = (journal.get(k), INFLIGHT_PREFLUSH.load(std::sync::atomic::Ordering::Relaxed)) {
        if rng.below(2) == 0 {
            durable.append(&mut pending);
        } else {
            inflight = false;
        }
    }
    let put = |i: usize, keep: &mut dyn FnMut(usize) -> bool| {
        if let Ev::W { daddr, data, .. } = &journal[i] {
            let u = if *daddr >= log.0 && *daddr < log.1 { 1 } else { unit.max(1) };
            for (s, c) in data.chunks(512).enumerate() {
                if keep(s / u) {
                    out.write_all_at(c, (daddr + s as u64) * 512).unwrap();
                }
            }
        }
    };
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
    for (i, torn) in all {
        if torn == 0 {
            put(i, &mut |_| true);
        } else {
            // torn: a random subset of sectors landed
            let seed = rng.next();
            let mut r = Rng(seed | 1);
            let mut dec: BTreeMap<usize, bool> = BTreeMap::new();
            put(i, &mut |g| *dec.entry(g).or_insert_with(|| r.below(2) == 0));
        }
    }
}

/// The disk of an unmounted `xl` is clean for `xfs_repair -n`, on a copy of the image `base`. Says so and skips without the program.
pub fn repair_clean(xl: &XLog<SimDev>, base: &str, tag: &str) {
    if std::process::Command::new("xfs_repair").arg("-V").output().is_err() {
        eprintln!("SKIP the Linux read-back: xfs_repair missing");
        return;
    }
    let out = std::env::temp_dir().join(format!("xfs-{tag}-{}.img", std::process::id()));
    std::fs::copy(base, &out).unwrap();
    let o = File::options().write(true).open(&out).unwrap();
    for (d, s) in &xl.dev.ov {
        o.write_at(s, d * 512).unwrap();
    }
    drop(o);
    let rep = std::process::Command::new("xfs_repair").arg("-n").arg(&out).output().unwrap();
    if !rep.status.success() && std::env::var_os("XFS_KEEP_IMG").is_some() {
        eprintln!("kept {}", out.display());
    } else {
        let _ = std::fs::remove_file(&out);
    }
    assert!(rep.status.success(), "{tag}: xfs_repair -n: {}{}", String::from_utf8_lossy(&rep.stdout), String::from_utf8_lossy(&rep.stderr));
}

/// Free blocks of the filesystem as the AG headers in the cache count them (freeblks + flcount + btreeblks).
#[allow(dead_code)]
pub fn free_blocks(xl: &XLog<SimDev>) -> u64 {
    let mut b = vec![0u8; 512];
    let mut n = 0u64;
    for ag in 0..xl.sb.agcount {
        xl.read_cached(xl.sb.agb_daddr(ag, 0) + 1, &mut b).expect("agf");
        let g = |o: usize| u32::from_be_bytes(b[o..o + 4].try_into().unwrap()) as u64;
        n += g(52) + g(48) + g(60);
    }
    n
}

/// Fill the free space with unwritten blocks of the regular file `ino` from file block `off0` on (one transaction per
/// call of the allocator, at most `CHUNK` blocks each), then unmap the last `left` blocks again so about `left` blocks
/// stay free, in one piece. Returns the free blocks after it.
#[allow(dead_code)]
pub fn fill_fs(xl: &mut XLog<SimDev>, ino: u64, off0: u64, left: u64) -> u64 {
    const CHUNK: u64 = 1 << 16;
    let mut off = off0;
    loop {
        let res = fork_res(xl, ino, 1 << 17, 64).expect("fill res");
        let mut tp = xl.trans_alloc(res).expect("fill trans");
        let mut d = Dfops::new();
        let mut fk = load(xl, &mut tp, ino).expect("fill load");
        let mut a = Alloc::new(xl, &mut tp);
        lock_fork_ags(&mut a, ino, &fk, &[]).expect("fill lock");
        let (added, partial) = alloc_range_p(&mut a, &mut d, ino, &mut fk, off, CHUNK, true).expect("fill alloc");
        if added == 0 {
            drop(a);
            xl.trans_cancel(tp).expect("fill cancel");
            break;
        }
        store(&mut a, &mut d, ino, &mut fk, added).expect("fill store");
        a.finish(&mut d).expect("fill finish");
        drop(a);
        xl.trans_commit(tp).expect("fill commit");
        off += added as u64;
        if partial {
            break;
        }
    }
    // give back the tail: the last extent only gets shorter (no bmbt split needs a block)
    let (fk0, _) = load_ro(xl, ino).expect("fill load_ro");
    let last = fk0.exts.iter().max_by_key(|e| e.off).copied().expect("fill: nothing mapped");
    let n = left.min(last.len as u64);
    let res = fork_res(xl, ino, 1 << 17, 8).expect("punch res");
    let mut tp = xl.trans_alloc(res).expect("punch trans");
    let mut d = Dfops::new();
    let mut fk = load(xl, &mut tp, ino).expect("punch load");
    let mut a = Alloc::new(xl, &mut tp);
    lock_fork_ags(&mut a, ino, &fk, &[]).expect("punch lock");
    let removed = unmap_range(&mut a, &mut d, ino, &mut fk, last.end() - n, n).expect("punch");
    store(&mut a, &mut d, ino, &mut fk, removed).expect("punch store");
    a.finish(&mut d).expect("punch finish");
    drop(a);
    xl.trans_commit(tp).expect("punch commit");
    free_blocks(xl)
}

/// Take the free space of every AG down to `keep` blocks, the floors too.
#[allow(dead_code)]
pub fn raw_full(xl: &mut XLog<SimDev>, keep: u32) -> Vec<Extent> {
    let mut held = Vec::new();
    for ag in 0..xl.sb.agcount {
        loop {
            let free = xl.ag_free(ag).unwrap();
            if free <= keep {
                break;
            }
            let mut tp = xl.trans_alloc(1 << 17).unwrap();
            let mut a = Alloc::new(xl, &mut tp);
            a.xl.lock_ag(a.tp, ag).unwrap();
            let got = a.alloc_in_ag(ag, &Req { minlen: 1, maxlen: free - keep, near: None, exact: false, owner: Owner::None }).unwrap();
            drop(a);
            xl.trans_commit(tp).unwrap();
            match got {
                Some(e) => held.push(e),
                None => break,
            }
        }
    }
    held
}
