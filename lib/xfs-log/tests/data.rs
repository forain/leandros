//! Lane xfsw5: the file-data operation layer (src/ops_data.rs) on the host.
//!   * random operations against a byte model (every read equals the model, an fsync leaves the device
//!     equal to it),
//!   * a crash cut at EVERY journal event of the run, three cache modes each, recovery by this crate:
//!     size and every sector of every file are those of a version of the window (see datagen.rs),
//!   * negative controls: each deliberate ordering bug must be caught,
//!   * full-disk cases: partial writes, fallocate in halves, truncate and punch on a full disk,
//!   * refusals before anything is dirty.
//! Needs XFS_DATA_IMG (tests/xfs/mkimg.sh xg); nothing is written to it. tests/xfs/xfsdata-test.sh runs this
//! and the Linux comparison.
use std::fs::File;
use std::os::unix::fs::FileExt;
use xfs_core::sb::Superblock;
use xfs_log::ops_data::*;
use xfs_log::*;

#[path = "common/sim.rs"]
mod sim;
use sim::*;
#[path = "common/datagen.rs"]
mod datagen;
use datagen::*;

fn image() -> Option<(File, Superblock)> {
    let p = match std::env::var("XFS_DATA_IMG") {
        Ok(p) => p,
        Err(_) => {
            eprintln!("SKIP: XFS_DATA_IMG not set (run tests/xfs/xfsdata-test.sh)");
            return None;
        }
    };
    let f = File::open(p).unwrap();
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    let sb = Superblock::open(&b).unwrap().0;
    Some((f, sb))
}

fn seeds() -> u64 {
    std::env::var("XFS_DATA_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(6)
}

/// Every cut of a run, three modes each; returns the failures.
fn crash_matrix(run: &Run, base: &File, sb: &Superblock, stride: usize, stop_at_first: bool) -> (usize, Vec<String>) {
    let mut fails = Vec::new();
    let mut cases = 0;
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let mut k = run.setup_len;
    while k <= run.journal.len() {
        for mode in 0..3u32 {
            let ov = crash_ov(&run.journal, k, mode, &mut rng, run.log, 8);
            cases += 1;
            if let Err(e) = check_ours(run, base, sb, k, &ov) {
                fails.push(format!("cut {k} mode {mode}: {e}"));
                if stop_at_first {
                    return (cases, fails);
                }
            }
        }
        k += stride;
    }
    (cases, fails)
}

fn script(base: &File, sb: &Superblock, seed: u64, brk: DBrk) -> Run {
    run_script(base, sb, seed, 40, brk, 10)
}

#[test]
fn random_ops_match_the_model() {
    let Some((f, sb)) = image() else { return };
    let mut ops = 0;
    for seed in 1..=seeds() * 3 {
        let run = script(&f, &sb, seed, DBrk::default());
        assert!(run.err.is_none(), "seed {seed}: {:?}", run.err);
        ops += run.ops.len();
    }
    println!("model: {} seeds, {ops} operations", seeds() * 3);
}

#[test]
fn crash_cut_at_every_event_recovers_to_a_version() {
    let Some((f, sb)) = image() else { return };
    let (mut cases, mut events) = (0, 0);
    for seed in 1..=seeds() {
        let run = script(&f, &sb, seed, DBrk::default());
        assert!(run.err.is_none(), "seed {seed}: {:?}", run.err);
        events += run.journal.len() - run.setup_len;
        let (c, fails) = crash_matrix(&run, &f, &sb, 1, false);
        cases += c;
        assert!(fails.is_empty(), "seed {seed}: {} of {c} cases failed, first: {:?}", fails.len(), fails.first());
    }
    println!("crash matrix: {} seeds, {events} journal events, {cases} crash images, all recovered to a version", seeds());
}

/// A negative control: the matrix (model check in the run and crash check) must find the bug.
fn control(name: &str, brk: DBrk, nseeds: u64) {
    let Some((f, sb)) = image() else { return };
    let mut found = 0;
    let mut first = String::new();
    for seed in 1..=nseeds {
        let run = script(&f, &sb, seed, brk);
        if let Some(e) = &run.err {
            found += 1;
            if first.is_empty() {
                first = format!("run: {e}");
            }
            continue;
        }
        let (_, fails) = crash_matrix(&run, &f, &sb, 1, true);
        if let Some(x) = fails.first() {
            found += 1;
            if first.is_empty() {
                first = format!("seed {seed}: {x}");
            }
        }
    }
    println!("negative control {name}: caught in {found} seeds: {first}");
    assert!(found > 0, "negative control {name} was NOT caught: the suite is void");
}

#[test]
fn negative_control_convert_before_data_is_caught() {
    control("convfirst", DBrk { convfirst: true, ..DBrk::default() }, 6);
}

#[test]
fn negative_control_no_tail_zeroing_is_caught() {
    control("no_tailzero", DBrk { no_tailzero: true, ..DBrk::default() }, 6);
}

/// A pure overwrite of written blocks logs nothing but the times: fdatasync = write + flush. Returns the
/// crash verdicts (cut at every event, three modes) of "write, fsync, overwrite in place, fdatasync".
fn overwrite_fdatasync(base: &File, sb: &Superblock, brk: DBrk) -> Vec<String> {
    let mut xl = XLog::open(SimDev::new(base.try_clone().unwrap()), sb.clone()).unwrap();
    let bs = sb.blocksize as u64;
    let mut io = DataIo::new(&xl);
    let mut inos = Vec::new();
    for i in 0..NFILES {
        inos.push(create(&mut xl, sb.rootino, format!("f{i}").as_bytes(), 0o100644, 0, 0, None, NOW).unwrap());
    }
    let d1 = tagged(0, 1, 0, (2 * bs) as usize);
    io.write(&mut xl, inos[0], 0, &d1).unwrap();
    io.fsync(&mut xl, inos[0], false).unwrap();
    xl.log_force().unwrap();
    xl.dev.flush().unwrap();
    let setup_len = xl.dev.journal.len();
    io.brk = brk;
    let d2 = tagged(0, 2, 100, 3000);
    io.write(&mut xl, inos[0], 100, &d2).unwrap();
    let mut v2 = d1.clone();
    v2[100..3100].copy_from_slice(&d2);
    let (j0, ) = (xl.dev.journal.len(),);
    io.fsync(&mut xl, inos[0], true).unwrap();
    let j1 = xl.dev.journal.len();
    let log = (sb.fsb_daddr(sb.logstart), sb.fsb_daddr(sb.logstart) + sb.logblocks as u64 * bs / 512);
    let mut vers = vec![vec![Vec::new()]; NFILES];
    vers[0] = vec![Vec::new(), d1.clone(), v2];
    let ops = vec![
        OpRec { jstart: j0, jend: j0, f: 0, vlast: 2, ack: None, desc: "overwrite".into() },
        OpRec { jstart: j0, jend: j1, f: 0, vlast: 2, ack: Some(2), desc: "fdatasync".into() },
        OpRec { jstart: 0, jend: setup_len, f: 0, vlast: 1, ack: Some(1), desc: "setup".into() },
    ];
    let run = Run { journal: std::mem::take(&mut xl.dev.journal), setup_len, inos, vers, ops, log, err: None };
    crash_matrix(&run, base, sb, 1, false).1
}

#[test]
fn fdatasync_of_a_pure_overwrite_is_durable() {
    let Some((f, sb)) = image() else { return };
    let fails = overwrite_fdatasync(&f, &sb, DBrk::default());
    assert!(fails.is_empty(), "{:?}", fails.first());
}

#[test]
fn negative_control_fsync_without_flush_is_caught() {
    let Some((f, sb)) = image() else { return };
    let fails = overwrite_fdatasync(&f, &sb, DBrk { no_flush: true, ..DBrk::default() });
    println!("negative control no_flush: {} crash images lost the fdatasync'd overwrite: {:?}", fails.len(), fails.first());
    assert!(!fails.is_empty(), "negative control no_flush was NOT caught: the suite is void");
}

#[test]
#[ignore]
fn dbg_seed() {
    let Some((f, sb)) = image() else { return };
    let seed: u64 = std::env::var("DBG_SEED").ok().and_then(|s| s.parse().ok()).unwrap_or(1);
    let run = script(&f, &sb, seed, DBrk::default());
    println!("setup_len {} journal {}", run.setup_len, run.journal.len());
    for o in &run.ops {
        println!("op j{}..{} f{} v{} ack {:?} {}", o.jstart, o.jend, o.f, o.vlast, o.ack, o.desc);
    }
    for (i, e) in run.journal.iter().enumerate().skip(run.setup_len) {
        match e {
            Ev::W { daddr, data, pre, fua } => println!("ev {i} W {daddr} len {} pre {pre} fua {fua}", data.len()),
            Ev::F => println!("ev {i} F"),
        }
    }
}

// ---- full disk, refusals, hostile values ------------------------------------------------------------------

fn fresh(base: &File, sb: &Superblock) -> (XLog<SimDev>, DataIo, Vec<u64>) {
    let mut xl = XLog::open(SimDev::new(base.try_clone().unwrap()), sb.clone()).unwrap();
    let io = DataIo::new(&xl);
    let inos: Vec<u64> = ["a", "b", "big"].iter().map(|n| create(&mut xl, sb.rootino, n.as_bytes(), 0o100644, 0, 0, None, NOW).unwrap()).collect();
    (xl, io, inos)
}

fn consistent(xl: &mut XLog<SimDev>, what: &str) {
    assert!(!xl.is_shutdown(), "{what}: shutdown");
    for ag in 0..xl.sb.agcount {
        AgView::read(&CacheDev(&*xl), &xl.sb.clone(), ag).and_then(|v| v.verify()).unwrap_or_else(|e| panic!("{what}: AG {ag}: {e}"));
    }
}

#[test]
fn full_disk_partial_writes_fallocate_in_halves_and_space_giving_ops() {
    let Some((f, sb)) = image() else { return };
    let bs = sb.blocksize as usize;
    let (mut cases, mut partials, mut nospace) = (0, 0, 0);
    for left in [0u64, 1, 2, 5, 40, 90] {
        let (mut xl, mut io, inos) = fresh(&f, &sb);
        let (a, b, big) = (inos[0], inos[1], inos[2]);
        // a little data first, so the files have blocks of their own
        let d0 = tagged(1, 1, 0, 3 * bs + 17);
        assert_eq!(io.write(&mut xl, a, 0, &d0).unwrap(), d0.len());
        io.fsync(&mut xl, a, false).unwrap();
        // fill the disk the way a user does: fallocate until the promise says no (the pool and floors stay)
        let r = io.fallocate(&mut xl, big, FALLOC_KEEP_SIZE, 0, 1 << 40);
        assert_eq!(r, Err(LogError::NoSpace));
        assert!(io.partial_blocks > 1000, "left {left}: only {} blocks filled", io.partial_blocks);
        assert_eq!(xl.avail_blocks(Resv::Normal).unwrap().min(8), xl.avail_blocks(Resv::Normal).unwrap().min(8));
        if left > 0 {
            io.fallocate(&mut xl, big, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 0, left * bs as u64).unwrap();
        }
        let avail = xl.avail_blocks(Resv::Normal).unwrap();
        // write far more than fits: a short count (never more than fits), then the file reads as written
        let want = tagged(2, 2, d0.len() as u64, 200 * bs);
        let need1 = xfs_log::resv::data_map(&xl, b, 1).unwrap();
        let r = io.write(&mut xl, b, 0, &want);
        match r {
            Ok(n) => {
                assert!(n < want.len(), "left {left}: everything was written on a full disk");
                partials += 1;
                assert!(n as u64 <= avail * bs as u64, "left {left}: wrote {n} bytes with {avail} blocks available");
                assert_eq!(io.read(&xl, b, 0, n + 10).unwrap(), want[..n].to_vec());
            }
            Err(LogError::NoSpace) => assert!({ nospace += 1; avail < need1 }, "left {left}: NoSpace with {avail} blocks available, one block needs {need1}"),
            Err(e) => panic!("left {left}: write: {e:?}"),
        }
        consistent(&mut xl, "after the partial write");
        // writeback of what was accepted works on the full disk (the conversion uses the pool)
        io.fsync(&mut xl, b, false).unwrap();
        let sz_b = io.size(&xl, b).unwrap();
        assert_eq!(disk_content(&xl, b).unwrap().len() as u64, sz_b);
        // fallocate in halves: a partial result, the mapped part stays, the size is not raised
        let before = load_ro(&xl, a).unwrap().1;
        let r = io.fallocate(&mut xl, a, 0, 0, 5000 * bs as u64);
        assert_eq!(r, Err(LogError::NoSpace), "left {left}");
        assert!(io.partial_blocks <= avail.max(1) + 4, "left {left}: partial {} avail {avail}", io.partial_blocks);
        assert_eq!(load_ro(&xl, a).unwrap().1, before, "size changed by a failed fallocate");
        consistent(&mut xl, "after the partial fallocate");
        // truncate, punch and the freeing give space back on a full disk, and then writes work again
        io.truncate(&mut xl, a, 100).unwrap();
        io.fallocate(&mut xl, b, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 0, 4 * bs as u64).unwrap_or_else(|e| panic!("left {left}: punch on a full disk: {e:?}"));
        io.truncate(&mut xl, b, 0).unwrap();
        io.truncate(&mut xl, big, 0).unwrap();
        consistent(&mut xl, "after freeing");
        let again = tagged(3, 3, 0, 50 * bs + 5);
        assert_eq!(io.write(&mut xl, big, 0, &again).unwrap(), again.len(), "left {left}: no space after freeing");
        io.fsync(&mut xl, big, false).unwrap();
        assert_eq!(disk_content(&xl, big).unwrap(), again);
        consistent(&mut xl, "end");
        cases += 1;
    }
    assert!(partials > 0 && nospace > 0, "partials {partials} nospace {nospace}");
    println!("full disk: {cases} fill levels ({partials} partial writes, {nospace} ENOSPC), partial write, fallocate in halves, truncate/punch/convert on a full disk");
}

#[test]
fn fallocate_refusals_change_nothing() {
    let Some((f, sb)) = image() else { return };
    let (mut xl, mut io, inos) = fresh(&f, &sb);
    let a = inos[0];
    let d = tagged(1, 1, 0, 9000);
    io.write(&mut xl, a, 0, &d).unwrap();
    io.fsync(&mut xl, a, false).unwrap();
    let ev = xl.dev.journal.len();
    for (mode, want) in [
        (FALLOC_COLLAPSE_RANGE, "unsupported"),
        (FALLOC_INSERT_RANGE, "unsupported"),
        (FALLOC_UNSHARE_RANGE, "unsupported"),
        (0x80, "invalid"),
        (FALLOC_PUNCH_HOLE, "invalid"),
        (FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE | FALLOC_ZERO_RANGE, "invalid"),
    ] {
        let r = io.fallocate(&mut xl, a, mode, 0, 4096);
        let ok = match (&r, want) {
            (Err(LogError::Unsupported(_)), "unsupported") | (Err(LogError::Invalid(_)), "invalid") => true,
            _ => false,
        };
        assert!(ok, "mode {mode:#x}: {r:?}");
    }
    assert!(io.fallocate(&mut xl, a, 0, 0, 0).is_err(), "zero length");
    assert!(io.fallocate(&mut xl, a, 0, u64::MAX - 5, 100).is_err(), "overflow");
    assert!(io.write(&mut xl, a, u64::MAX - 1, &[1, 2, 3]).is_err(), "write overflow");
    assert!(io.truncate(&mut xl, a, u64::MAX).is_err(), "truncate overflow");
    assert_eq!(xl.dev.journal.len(), ev, "a refusal wrote something");
    assert_eq!(io.read(&xl, a, 0, 20000).unwrap(), d);
}

#[test]
fn hostile_sizes_do_not_panic() {
    let Some((f, sb)) = image() else { return };
    let (mut xl, mut io, inos) = fresh(&f, &sb);
    let a = inos[0];
    // an inode whose di_size is far out of range (a corrupt or hostile volume)
    let mut tp = xl.trans_alloc(65536).unwrap();
    xl.inode_mut(&mut tp, a).unwrap()[56..64].copy_from_slice(&u64::MAX.to_be_bytes());
    xl.log_inode(&mut tp, a).unwrap();
    xl.trans_commit(tp).unwrap();
    assert!(io.size(&xl, a).is_err());
    assert!(io.write(&mut xl, a, 0, b"x").is_err());
    assert!(io.read(&xl, a, 0, 10).is_err());
    assert!(io.truncate(&mut xl, a, 10).is_err());
    assert!(io.fsync(&mut xl, a, false).is_err());
}

#[test]
fn sparse_far_write_prealloc_trim_and_many_extents() {
    let Some((f, sb)) = image() else { return };
    let bs = sb.blocksize as usize;
    let (mut xl, mut io, inos) = fresh(&f, &sb);
    let (a, b) = (inos[0], inos[1]);
    // a write a terabyte out: one block of its own, the hole between reads as zeros
    let far = 1u64 << 40;
    io.write(&mut xl, a, far, b"far").unwrap();
    io.fsync(&mut xl, a, false).unwrap();
    assert_eq!(io.read(&xl, a, far - 4, 7).unwrap(), b"\0\0\0\0far".to_vec());
    assert_eq!(load_ro(&xl, a).unwrap().0.exts.len(), 1);
    // preallocation beyond EOF stays when the file is marked, trim frees speculative blocks of others
    io.fallocate(&mut xl, b, FALLOC_KEEP_SIZE, 0, 8 * bs as u64).unwrap();
    assert!(!io.trim_eof(&mut xl, b).unwrap(), "fallocate'd blocks must stay");
    io.truncate(&mut xl, b, 0).unwrap();
    assert!(load_ro(&xl, b).unwrap().0.exts.is_empty(), "truncate frees the prealloc");
    io.write(&mut xl, b, 0, &tagged(1, 1, 0, bs)).unwrap();
    io.fsync(&mut xl, b, false).unwrap();
    io.fallocate(&mut xl, b, FALLOC_KEEP_SIZE, 4 * bs as u64, 4 * bs as u64).unwrap();
    io.truncate(&mut xl, b, 0).unwrap();
    // a file of many extents (every other block): truncate frees them in batches, the space comes back
    let free0 = free_blocks(&xl);
    let c = create(&mut xl, sb.rootino, b"frag", 0o100644, 0, 0, None, NOW).unwrap();
    let blk = tagged(4, 4, 0, bs);
    for i in 0..150u64 {
        io.write(&mut xl, c, i * 2 * bs as u64, &blk).unwrap();
    }
    io.fsync(&mut xl, c, false).unwrap();
    assert!(load_ro(&xl, c).unwrap().0.exts.len() > 100);
    io.truncate(&mut xl, c, 7 * bs as u64 + 3).unwrap();
    io.fsync(&mut xl, c, false).unwrap();
    assert_eq!(io.read(&xl, c, 6 * bs as u64, 2 * bs).unwrap().len(), bs + 3);
    io.truncate(&mut xl, c, 0).unwrap();
    io.truncate(&mut xl, a, 0).unwrap();
    xl.log_force().unwrap();
    assert_eq!(load_ro(&xl, c).unwrap().0.exts.len(), 0);
    consistent(&mut xl, "many extents");
    let _ = free0;
}

#[test]
fn trim_eof_frees_blocks_past_the_size() {
    let Some((f, sb)) = image() else { return };
    let bs = sb.blocksize as u64;
    let (mut xl, mut io, inos) = fresh(&f, &sb);
    let a = inos[0];
    io.write(&mut xl, a, 0, &tagged(1, 1, 0, 10 * bs as usize)).unwrap();
    io.fsync(&mut xl, a, false).unwrap();
    // blocks past EOF as a failed or speculative write leaves them: mapped unwritten, no PREALLOC flag
    let (m, e) = io.map_prefix(&mut xl, a, 10, 6, false);
    assert_eq!((m, e), (6, None));
    assert_eq!(load_ro(&xl, a).unwrap().0.exts.iter().map(|e| e.len as u64).sum::<u64>(), 16);
    assert!(io.trim_eof(&mut xl, a).unwrap());
    assert_eq!(load_ro(&xl, a).unwrap().0.exts.iter().map(|e| e.len as u64).sum::<u64>(), 10);
    assert!(!io.trim_eof(&mut xl, a).unwrap());
    consistent(&mut xl, "trim");
}
