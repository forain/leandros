//! Simulated block device for the write-side tests: reads see the base image plus every write
//! issued so far; writes and cache flushes are journaled so a crash can be rebuilt at any point
//! with the volatile-cache rules of `LogDev` (see `crash_image`).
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
    pub nwrites: usize,
    /// Journal positions right after the data writes of a new extent (lane xfsbmap).
    pub marks: Vec<usize>,
}

impl SimDev {
    pub fn new(base: File) -> SimDev {
        SimDev { base, ov: BTreeMap::new(), journal: Vec::new(), fail_write: None, nwrites: 0, marks: Vec::new() }
    }
}

impl BlockDev for SimDev {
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

impl LogDev for SimDev {
    fn write(&mut self, daddr: u64, data: &[u8], pre: bool, fua: bool) -> Result<()> {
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
