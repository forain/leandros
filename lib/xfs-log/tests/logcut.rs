//! Review of lane xfslogstream: the crash and error points the streamed checkpoint and the AIL batches add.
//!  1. ail_push with 511, 512, 513 and 1030 items: one flush per batch, before its items leave the AIL; a crash at every
//!     device write and flush of the run (all / some / none of the cached writes survive) recovers to a committed state
//!     that holds everything acknowledged; a failed flush or home write leaves the batch in the AIL.
//!  2. a device error at every write of a checkpoint of several records: shut down, nothing written after it, the AIL, the
//!     busy list and the tail as before, and recovery sees nothing of the partial checkpoint.
//!  3. the busy bound: no force at BUSY_FORCE entries, one force above it, durable before `trans_alloc` returns; a crash
//!     at every event of it; a failing one hands out no transaction and keeps the extents busy.
//! Needs XFS_TEST_IMG (populated xs.img); nothing is written to it.
use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use xfs_core::read::Fs;
use xfs_core::sb::Superblock;
use xfs_log::*;

mod common;
use common::sim::*;

struct Img(File);
impl xfs_core::read::BlockDev for Img {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> xfs_core::Result<()> {
        buf.fill(0);
        self.0.read_at(buf, daddr * 512).map_err(|_| xfs_core::Error::Io)?;
        Ok(())
    }
}

fn setup() -> Option<(SimDev, Superblock)> {
    let Ok(p) = std::env::var("XFS_TEST_IMG") else {
        eprintln!("SKIP: XFS_TEST_IMG not set (run tests/xfs/xfstrans-test.sh)");
        return None;
    };
    let f = File::open(p).unwrap();
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    Some((SimDev::new(f), Superblock::open(&b).unwrap().0))
}

/// `n` allocated inodes, from all AGs.
fn inodes(sb: &Superblock, n: usize) -> Vec<u64> {
    let fs = Fs::open(Img(File::open(std::env::var("XFS_TEST_IMG").unwrap()).unwrap())).unwrap();
    let v: Vec<u64> = (0..sb.agcount).flat_map(|ag| fs.allocated_inodes(ag).unwrap()).take(n).collect();
    assert_eq!(v.len(), n, "the image has too few inodes");
    v
}

type Modes = BTreeMap<u64, u16>;

/// One transaction that sets the permission bits of `inos`.
fn chmod<D: LogDev>(xl: &mut XLog<D>, inos: &[u64], perm: u16, model: &mut Modes) {
    let mut tp = xl.trans_alloc(1024 + 272 * inos.len() as u32).unwrap();
    for &i in inos {
        let ip = xl.inode_mut(&mut tp, i).unwrap();
        let m = u16::from_be_bytes([ip[2], ip[3]]) & 0o170000 | perm;
        ip[2..4].copy_from_slice(&m.to_be_bytes());
        xl.log_inode(&mut tp, i).unwrap();
        model.insert(i, m);
    }
    xl.trans_commit(tp).unwrap();
}

/// The sectors a crash left over the device the run started from (which can hold a whole formatted log: not copied per cut).
struct Crashed<'a> {
    start: &'a SimDev,
    ov: BTreeMap<u64, [u8; 512]>,
}
impl BlockDev for Crashed<'_> {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        self.start.read(daddr, buf)?;
        for (d, s) in self.ov.range(daddr..daddr + buf.len().div_ceil(512) as u64) {
            let o = (d - daddr) as usize * 512;
            let e = buf.len().min(o + 512);
            buf[o..e].copy_from_slice(&s[..e - o]);
        }
        Ok(())
    }
}

/// The device after a crash at event `k`: `mode` 0 = every cached write survives, 1 = some, torn per sector, 2 = none;
/// the write in flight lands torn.
fn crashed<'a>(start: &'a SimDev, journal: &[Ev], k: usize, mode: u32, rng: &mut Rng) -> Crashed<'a> {
    let mut d = Crashed { start, ov: BTreeMap::new() };
    let (durable, pending) = classify(journal, k);
    let mut all: Vec<(usize, bool)> = durable.into_iter().map(|i| (i, false)).collect();
    for i in pending {
        match (mode, rng.below(3)) {
            (0, _) | (1, 0) => all.push((i, false)),
            (1, 1) => all.push((i, true)),
            _ => {}
        }
    }
    if k < journal.len() {
        all.push((k, true));
    }
    all.sort();
    for (i, torn) in all {
        if let Ev::W { daddr, data, .. } = &journal[i] {
            for (s, c) in data.chunks(512).enumerate() {
                if !torn || rng.below(2) == 0 {
                    d.ov.insert(daddr + s as u64, c.try_into().unwrap());
                }
            }
        }
    }
    d
}

fn modes_of<D: BlockDev>(dev: &D, sb: &Superblock, inos: &[u64]) -> Modes {
    let rec = recover(dev, sb).unwrap_or_else(|e| panic!("recovery: {e:?}, log {:?}", Log::new(dev, sb).unwrap().locate().map(|l| (l.head, l.tail))));
    inos.iter()
        .map(|&i| {
            let (ag, bno, off) = xfs_core::inode::inode_location(sb, i);
            let mut s = [0u8; 512];
            rec.read(dev, sb.agb_daddr(ag, bno) + off as u64 / 512, &mut s).unwrap();
            let o = off as usize % 512;
            assert_eq!(&s[o..o + 2], b"IN");
            (i, u16::from_be_bytes([s[o + 2], s[o + 3]]))
        })
        .collect()
}

/// A run whose AIL holds exactly `n` pushable items (plus one pinned by the CIL when `pin`) when `ail_push_all` is called.
/// With `wrap` the log starts that many blocks before its end: the first checkpoint runs over it.
fn batch_case(n: usize, pin: bool, iclog: usize, wrap: Option<u32>) {
    let Some((mut dev, sb)) = setup() else { return };
    if let Some(w) = wrap {
        let blocks = Log::new(&dev, &sb).unwrap().blocks;
        format_clean_log(&mut dev, &sb, 7, blocks - w).unwrap();
        dev.journal.clear();
    }
    let inos = inodes(&sb, n + pin as usize);
    let start = SimDev { ov: dev.ov.clone(), ..SimDev::new(dev.base.try_clone().unwrap()) };
    let mut model = modes_of(&dev, &sb, &inos);
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    xl.iclog_bytes = iclog;
    let mut snaps = vec![model.clone()];
    let mut acks = vec![(0usize, 0usize)];
    macro_rules! commit {
        ($v:expr, $p:expr) => {{
            chmod(&mut xl, $v, $p, &mut model);
            snaps.push(model.clone());
        }};
    }
    macro_rules! force {
        () => {{
            xl.log_force().unwrap();
            acks.push((xl.dev.journal.len(), snaps.len() - 1));
        }};
    }
    // two checkpoints with interleaved inodes: the batches cut across inode clusters
    let (even, odd): (Vec<(usize, u64)>, Vec<(usize, u64)>) = inos.iter().copied().enumerate().partition(|(k, _)| k % 2 == 0);
    let (even, odd): (Vec<u64>, Vec<u64>) = (even.iter().map(|x| x.1).collect(), odd.iter().map(|x| x.1).collect());
    commit!(&even, 0o701);
    force!();
    commit!(&odd, 0o702);
    force!();
    assert_eq!(xl.ail_len(), n + pin as usize);
    if pin {
        commit!(&[inos[0]], 0o703); // committed, not logged: stays in the AIL at its old position
    }
    let (at, f0, t0) = (xl.dev.journal.len(), xl.stats.flushes, xl.tail());
    xl.ail_push_all().unwrap();
    assert_eq!(xl.stats.flushes - f0, n.div_ceil(AIL_BATCH) as u64, "one flush per batch for {n} items");
    assert!(matches!(xl.dev.journal.last(), Some(Ev::F)), "the push ends with a flush");
    assert!(xl.dev.journal[at..].iter().all(|e| !matches!(e, Ev::W { pre: true, .. } | Ev::W { fua: true, .. })));
    assert_eq!(xl.ail_len(), pin as usize, "only the pinned item stays");
    assert!(xl.tail() >= t0);
    let push_end = xl.dev.journal.len();
    // the next records carry the moved tail: a checkpoint of several, so that a crash can leave the first of them (with
    // the new tail) without the commit; the pinned item's old state is then still needed from the log
    xl.iclog_bytes = 2048;
    commit!(&inos[..60], 0o704);
    force!();
    commit!(&inos[1..2], 0o705);
    xl.ail_push_all().unwrap();
    force!();
    xl.ail_push_all().unwrap();
    assert_eq!((xl.ail_len(), xl.cil_len()), (0, 0));
    let journal = &xl.dev.journal;
    let mut rng = Rng(n as u64 * 77 + 5);
    let mut cuts = 0;
    for k in 0..=journal.len() {
        let acked = acks.iter().filter(|a| a.0 <= k).map(|a| a.1).max().unwrap();
        // where the log wraps, which sectors of the torn record land decides what the head search sees: more draws
        for draw in 0..if wrap.is_none() || k >= at { 3 } else { 60 } {
            let mode = draw % 3;
            let got = modes_of(&crashed(&start, journal, k, mode, &mut rng), &sb, &inos);
            assert!((acked..snaps.len()).any(|j| snaps[j] == got), "{n} items, pin {pin}, wrap {wrap:?}: cut at event {k} of {} (push {at}..{push_end}), mode {mode}: not a state after commit {acked} or later", journal.len());
            cuts += 1;
        }
    }
    println!("LOGCUT items={n} pin={pin} iclog={iclog} wrap={wrap:?} events={} push={at}..{push_end} cuts={cuts}", journal.len());
}

#[test]
fn a_crash_at_every_event_of_a_batched_push_loses_nothing() {
    for n in [AIL_BATCH - 1, AIL_BATCH, AIL_BATCH + 1, 2 * AIL_BATCH + 6] {
        batch_case(n, false, 32768, None);
        batch_case(n, true, 32768, None);
    }
    batch_case(AIL_BATCH + 1, true, 2048, None);
}

/// The head search had refused such logs (Linux recovers them): a torn record that crosses the end of the log, alone, or
/// lost with a later record of the same checkpoint on the disk, when the record before it ends short of the end.
#[test]
fn a_crash_in_a_checkpoint_that_crosses_the_end_of_the_log_is_recovered() {
    for w in [3, 12, 40, 90] {
        batch_case(AIL_BATCH + 1, true, 32768, Some(w));
    }
}

#[test]
fn a_crash_in_a_crossing_checkpoint_of_many_records_is_recovered() {
    batch_case(AIL_BATCH + 1, false, 2048, Some(12));
}

#[test]
fn a_failed_batch_stays_in_the_ail() {
    let n = AIL_BATCH + 1;
    let Some((_, sb)) = setup() else { return };
    let inos = inodes(&sb, n);
    let run = |fail_flush: Option<usize>, fail_write: Option<usize>| {
        let mut model = Modes::new();
        let mut xl = XLog::open(setup().unwrap().0, sb.clone()).unwrap();
        chmod(&mut xl, &inos, 0o711, &mut model);
        xl.log_force().unwrap();
        let (tail, w0) = (xl.tail(), xl.dev.nwrites);
        xl.dev.fail_flush = fail_flush.map(|f| xl.dev.nflushes + f);
        xl.dev.fail_write = fail_write.map(|f| w0 + f);
        let r = xl.ail_push_all();
        assert_eq!(modes_of(&xl.dev, &sb, &inos), model);
        (r.is_err(), xl.is_shutdown(), xl.ail_len(), xl.tail() == tail, xl.dev.nwrites - w0)
    };
    let ok = run(None, None);
    assert_eq!((ok.0, ok.1, ok.2), (false, false, 0));
    assert_eq!(run(Some(0), None), (true, true, n, true, ok.4 - 1), "first batch not flushed: every item stays, no second batch");
    let r = run(Some(1), None);
    assert_eq!((r.0, r.1, r.2), (true, true, 1), "second flush failed: its item stays");
    for w in 0..ok.4 {
        let r = run(None, Some(w));
        assert_eq!((r.0, r.1, r.2, r.4), (true, true, if w == ok.4 - 1 { 1 } else { n }, w), "home write {w} failed");
    }
}

/// Start near the end of the log when `wrap`, so that the checkpoint under test runs over it.
fn open_at(wrap: bool, iclog: usize) -> Option<(XLog<SimDev>, Superblock)> {
    let (mut dev, sb) = setup()?;
    if wrap {
        let n = Log::new(&dev, &sb).unwrap().blocks;
        format_clean_log(&mut dev, &sb, 7, n - 40).unwrap();
        dev.journal.clear();
        dev.nwrites = 0;
        dev.nflushes = 0;
    }
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    xl.iclog_bytes = iclog;
    Some((xl, sb))
}

#[test]
fn an_error_inside_a_checkpoint_leaves_it_uncommitted() {
    for (wrap, iclog, n) in [(false, 2048, 60), (true, 2048, 60), (true, 32768, 400)] {
        let mut total = None;
        let mut w = 0;
        loop {
            let Some((mut xl, sb)) = open_at(wrap, iclog) else { return };
            let inos = inodes(&sb, n);
            let mut model = modes_of(&xl.dev, &sb, &inos);
            chmod(&mut xl, &inos[..4], 0o640, &mut model);
            xl.log_force().unwrap();
            let acked = model.clone();
            // committed, then lost with the failed checkpoint; it also freed blocks
            chmod(&mut xl, &inos, 0o604, &mut model);
            let mut tp = xl.trans_alloc(512).unwrap();
            xl.busy_add(&mut tp, 0, 5000, 3).unwrap();
            xl.inode_mut(&mut tp, inos[0]).unwrap();
            xl.log_inode(&mut tp, inos[0]).unwrap();
            xl.trans_commit(tp).unwrap();
            let before = (xl.ail_len(), xl.tail(), xl.busy_len(), xl.stats.checkpoints);
            let (w0, j0) = (xl.dev.nwrites, xl.dev.journal.len());
            if total.is_none() {
                xl.log_force().unwrap();
                total = Some(xl.dev.nwrites - w0);
                assert!(total.unwrap() >= 3, "want several records, got {}", total.unwrap());
                assert_eq!(xl.head().cycle == 8, wrap, "the checkpoint wraps");
                assert_eq!(xl.busy_len(), 0);
                assert_eq!(modes_of(&xl.dev, &sb, &inos), model);
                continue;
            }
            if w == total.unwrap() {
                break;
            }
            xl.dev.fail_write = Some(w0 + w);
            assert!(xl.log_force().is_err());
            assert!(xl.is_shutdown());
            assert_eq!((xl.ail_len(), xl.tail(), xl.busy_len(), xl.stats.checkpoints), before, "write {w}");
            xl.dev.fail_write = None;
            assert!(xl.log_force().is_err() && xl.ail_push_all().is_err() && xl.trans_alloc(512).is_err() && xl.unmount().is_err());
            assert_eq!(xl.dev.journal.len(), j0 + w, "nothing is written after the failed write");
            assert_eq!(modes_of(&xl.dev, &sb, &inos), acked, "wrap {wrap}, write {w}: the partial checkpoint is not replayed");
            w += 1;
        }
        println!("LOGCUT error wrap={wrap} iclog={iclog} device writes={}", total.unwrap());
    }
}

/// One committed transaction that changes `ino` and frees `n` extents.
fn free_some(xl: &mut XLog<SimDev>, ino: u64, perm: u16, n: usize, model: &mut Modes) {
    let mut tp = xl.trans_alloc(512).unwrap();
    for k in 0..n {
        xl.busy_add(&mut tp, 0, 5000 + 2 * k as u32, 1).unwrap();
    }
    let ip = xl.inode_mut(&mut tp, ino).unwrap();
    let m = u16::from_be_bytes([ip[2], ip[3]]) & 0o170000 | perm;
    ip[2..4].copy_from_slice(&m.to_be_bytes());
    xl.log_inode(&mut tp, ino).unwrap();
    xl.trans_commit(tp).unwrap();
    model.insert(ino, m);
}

#[test]
fn the_busy_bound_forces_the_log_once_and_before_the_transaction() {
    let Some((dev, sb)) = setup() else { return };
    let inos = inodes(&sb, 3);
    let mut model = modes_of(&dev, &sb, &inos);
    let start = SimDev::new(dev.base.try_clone().unwrap());
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    xl.iclog_bytes = 64; // several records
    let before = model.clone();
    free_some(&mut xl, inos[0], 0o610, BUSY_FORCE, &mut model);
    // another transaction is open with an unlogged change: the force must not touch or wait for it
    let mut other = xl.trans_alloc(512).unwrap();
    xl.inode_mut(&mut other, inos[2]).unwrap()[2..4].copy_from_slice(&0o100777u16.to_be_bytes());
    xl.log_inode(&mut other, inos[2]).unwrap();
    let tp = xl.trans_alloc(512).unwrap();
    xl.trans_cancel(tp).unwrap();
    assert_eq!((xl.busy_len(), xl.stats.checkpoints), (BUSY_FORCE, 0), "exactly at the bound: no force");
    free_some(&mut xl, inos[1], 0o620, 1, &mut model);
    assert_eq!((xl.busy_len(), xl.stats.checkpoints), (BUSY_FORCE + 1, 0));
    let tp = xl.trans_alloc(512).unwrap();
    assert_eq!((xl.busy_len(), xl.stats.checkpoints), (0, 1), "above the bound: one force");
    assert!(matches!(xl.dev.journal.last(), Some(Ev::W { pre: true, fua: true, .. })), "the commit record is durable before the blocks can be used again");
    let tp2 = xl.trans_alloc(512).unwrap();
    assert_eq!(xl.stats.checkpoints, 1, "no second force");
    xl.trans_cancel(tp).unwrap();
    xl.trans_cancel(tp2).unwrap();
    let j = xl.dev.journal.clone();
    assert!(j.len() >= 4, "several records");
    let mut rng = Rng(99);
    for k in 0..=j.len() {
        for mode in 0..3 {
            let got = modes_of(&crashed(&start, &j, k, mode, &mut rng), &sb, &inos);
            assert!(got == model || (k < j.len() && got == before), "cut at {k} of {}, mode {mode}", j.len());
        }
    }
    xl.trans_commit(other).unwrap();
    assert_eq!(xl.leak_stats(), (0, 0, 0));
}

#[test]
fn a_failed_busy_force_hands_out_no_transaction() {
    let Some((dev, sb)) = setup() else { return };
    let inos = inodes(&sb, 1);
    let mut xl = XLog::open(dev, sb.clone()).unwrap();
    let mut model = Modes::new();
    free_some(&mut xl, inos[0], 0o610, BUSY_FORCE + 1, &mut model);
    xl.dev.fail_write = Some(xl.dev.nwrites);
    assert!(xl.trans_alloc_blocks(512, 1, Resv::Normal).is_err());
    assert!(xl.is_shutdown());
    assert_eq!(xl.busy_len(), BUSY_FORCE + 1, "the extents stay busy");
    assert_eq!((xl.leak_stats(), xl.reserved_blocks()), ((0, 0, 0), 0));
}

/// Crash inside the first checkpoint (nothing committed: the log opens as clean), mount again, commit other changes, crash again.
#[test]
fn two_crashes_in_a_row() {
    let mut rng = Rng(4242);
    let (mut runs, mut skipped, mut bad) = (0, 0, BTreeMap::<String, usize>::new());
    for wrap in [None, Some(12u32), Some(90)] {
        for iclog in [2048usize, 32768] {
            let Some((mut dev, sb)) = setup() else { return };
            let blocks = Log::new(&dev, &sb).unwrap().blocks;
            format_clean_log(&mut dev, &sb, 7, wrap.map_or(300, |w| blocks - w)).unwrap();
            dev.journal.clear();
            let inos = inodes(&sb, 513);
            let start = SimDev { ov: dev.ov.clone(), ..SimDev::new(dev.base.try_clone().unwrap()) };
            let old = modes_of(&dev, &sb, &inos);
            let mut xl = XLog::open(dev, sb.clone()).unwrap();
            xl.iclog_bytes = iclog;
            let mut m = old.clone();
            chmod(&mut xl, &inos, 0o711, &mut m);
            xl.log_force().unwrap();
            let j1 = xl.dev.journal.clone();
            for k in 1..j1.len().min(12) {
                for draw in 0..3 {
                    let ov1 = crashed(&start, &j1, k, 1, &mut rng).ov;
                    let mut d2 = SimDev { ov: start.ov.clone(), ..SimDev::new(start.base.try_clone().unwrap()) };
                    d2.ov.extend(ov1);
                    let start2 = SimDev { ov: d2.ov.clone(), ..SimDev::new(start.base.try_clone().unwrap()) };
                    let Ok(mut xl) = XLog::open(d2, sb.clone()) else { skipped += 1; continue };
                    xl.iclog_bytes = iclog;
                    let mut model = old.clone();
                    let mut snaps = vec![old.clone()];
                    let mut acks = vec![(0usize, 0usize)];
                    for (round, cnt) in [(0, if draw == 0 { 513 } else { 5 * draw }), (1, 9), (2, 2)] {
                        chmod(&mut xl, &inos[..cnt], 0o620 + round, &mut model);
                        snaps.push(model.clone());
                        xl.log_force().unwrap();
                        acks.push((xl.dev.journal.len(), snaps.len() - 1));
                    }
                    let j2 = xl.dev.journal.clone();
                    for k2 in 0..=j2.len() {
                        if j2.len() > 40 && k2 > 12 && k2 + 8 < j2.len() { continue; }
                        let acked = acks.iter().filter(|a| a.0 <= k2).map(|a| a.1).max().unwrap();
                        let c = crashed(&start2, &j2, k2, 1, &mut rng);
                        runs += 1;
                        let e = match recover(&c, &sb) {
                            Err(e) => format!("{e:?}").split(" {").next().unwrap().to_string(),
                            Ok(_) => { let got = modes_of(&c, &sb, &inos); if (acked..snaps.len()).any(|j| snaps[j] == got) { continue } else { "LOST".into() } }
                        };
                        *bad.entry(format!("wrap {wrap:?} iclog {iclog} first-cut {} : {e}", if k2 == 0 { "0" } else if acked == 0 { "in-1st" } else { "after" })).or_default() += 1;
                    }
                }
            }
        }
    }
    println!("LOGCUT two crashes: runs={runs}, not opened (records of the lost checkpoint on the disk: dirty log)={skipped}");
    assert!(runs > 300);
    assert!(bad.is_empty(), "{bad:#?}");
}
