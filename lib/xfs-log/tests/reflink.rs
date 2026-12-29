//! Files that share blocks: `DataIo::clone_range` and every change of such a file, against a byte model; the
//! refcount and reverse-mapping trees checked against each other after each step, `xfs_repair -n` at the end;
//! a crash at every journal event. XFS_DATA_IMG is an image with reflink=1 (`tests/xfs/mkimg.sh xg`).
use std::fs::File;
use std::os::unix::fs::FileExt;
use xfs_core::sb::Superblock;
use xfs_log::ops_data::*;
use xfs_log::reflink::*;
use xfs_log::space::*;
use xfs_log::*;

#[path = "common/sim.rs"]
mod sim;
use sim::*;
#[path = "common/datagen.rs"]
mod datagen;
use datagen::*;

fn image() -> Option<(String, File, Superblock)> {
    let Ok(p) = std::env::var("XFS_DATA_IMG") else {
        eprintln!("SKIP: XFS_DATA_IMG not set (run tests/xfs/xfsdata-test.sh)");
        return None;
    };
    let f = File::open(&p).unwrap();
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    let sb = Superblock::open(&b).unwrap().0;
    Some((p, f, sb))
}

fn fresh(base: &File, sb: &Superblock, n: usize) -> (XLog<SimDev>, DataIo, Vec<u64>) {
    let mut xl = XLog::open(SimDev::new(base.try_clone().unwrap()), sb.clone()).unwrap();
    let io = DataIo::new(&xl);
    let inos = (0..n).map(|i| create(&mut xl, sb.rootino, format!("f{i}").as_bytes(), 0o100644, 0, 0, None, NOW).unwrap()).collect();
    (xl, io, inos)
}

fn create(xl: &mut XLog<SimDev>, dp: u64, name: &[u8], mode: u16, uid: u32, gid: u32, ag: Option<u32>, now: (i64, u32)) -> Result<u64> {
    xfs_log::ns::create(xl, dp, name, mode, uid, gid, ag, now)
}

/// Every AG: free space, reverse mappings and refcounts agree with each other.
fn sound(xl: &XLog<SimDev>, what: &str) {
    assert!(!xl.is_shutdown(), "{what}: shutdown");
    for ag in 0..xl.sb.agcount {
        AgView::read(&CacheDev(xl), &xl.sb, ag).and_then(|v| v.verify()).unwrap_or_else(|e| panic!("{what}: AG {ag}: {e}"));
    }
}

/// Blocks of `ino` that another mapping uses too.
fn shared(xl: &XLog<SimDev>, ino: u64) -> u64 {
    let mut n = 0;
    for e in load_ro(xl, ino).unwrap().0.exts {
        for i in 0..e.len as u64 {
            let (ag, b) = (xl.sb.fsb_agno(e.fsb + i), xl.sb.fsb_agbno(e.fsb + i));
            n += (refc_at(xl, ag, b).unwrap().0 > 1) as u64;
        }
    }
    n
}

#[test]
fn a_clone_shares_and_a_write_separates() {
    let Some((p, f, sb)) = image() else { return };
    let (mut xl, mut io, i) = fresh(&f, &sb, 3);
    let bs = io.bs;
    let len = 40 * bs + 100;
    let d = tagged(0, 1, 0, len);
    assert_eq!(io.write(&mut xl, i[0], 0, &d).unwrap(), len);
    io.fsync(&mut xl, i[0], false).unwrap();
    let free = free_blocks(&xl);
    io.clone_range(&mut xl, i[0], 0, i[1], 0, 0).unwrap();
    io.clone_range(&mut xl, i[1], 0, i[2], 0, 0).unwrap();
    assert_eq!(shared(&xl, i[0]), 41);
    assert!(free - free_blocks(&xl) < 8, "a clone takes no data blocks");
    sound(&xl, "clone");
    let mut m = d.clone();
    let w = tagged(1, 2, 0, 3 * bs);
    assert_eq!(io.write(&mut xl, i[1], 5 * bs as u64 + 7, &w).unwrap(), w.len());
    m[5 * bs + 7..][..w.len()].copy_from_slice(&w);
    io.fsync(&mut xl, i[1], false).unwrap();
    assert_eq!((shared(&xl, i[0]), shared(&xl, i[1])), (41, 37));
    for (ino, want) in [(i[0], &d), (i[1], &m), (i[2], &d)] {
        assert!(disk_content(&xl, ino).unwrap() == *want, "inode {ino}");
    }
    sound(&xl, "write");
    // the last user of a block frees it
    for n in [&b"f0"[..], b"f2", b"f1"] {
        let (ino, last) = xfs_log::ns::unlink(&mut xl, sb.rootino, n, NOW).unwrap();
        assert!(last);
        io.forget(ino);
        xfs_log::ns::inactivate(&mut xl, ino).unwrap();
        sound(&xl, "unlink");
    }
    assert!(free_blocks(&xl) >= free + 41 - 8);
    xl.unmount().unwrap();
    repair_clean(&xl, &p, "reflink-basic");
}

#[test]
fn refusals() {
    let Some((_, f, sb)) = image() else { return };
    let (mut xl, mut io, i) = fresh(&f, &sb, 2);
    let bs = io.bs as u64;
    io.write(&mut xl, i[0], 0, &tagged(0, 1, 0, 8 * bs as usize + 9)).unwrap();
    io.write(&mut xl, i[1], 0, &tagged(1, 1, 0, 20 * bs as usize)).unwrap();
    let inv = |r: Result<()>| assert!(matches!(r, Err(LogError::Invalid(_))), "{r:?}");
    inv(io.clone_range(&mut xl, i[0], 1, i[1], 0, bs));
    inv(io.clone_range(&mut xl, i[0], 0, i[1], 1, bs));
    inv(io.clone_range(&mut xl, i[0], 0, i[1], 0, bs + 1));
    inv(io.clone_range(&mut xl, i[0], 0, i[1], 0, 10 * bs));
    // a last block in part, in the middle of the target
    inv(io.clone_range(&mut xl, i[0], 0, i[1], 0, 0));
    inv(io.clone_range(&mut xl, i[1], 0, i[1], 2 * bs, 4 * bs));
    inv(io.clone_range(&mut xl, sb.rootino, 0, i[1], 0, bs));
    assert_eq!(shared(&xl, i[0]) + shared(&xl, i[1]), 0);
}

/// Every other block shared: a refcount tree of several levels grows and shrinks to an empty leaf.
#[test]
fn a_refcount_tree_of_many_records() {
    let Some((p, f, sb)) = image() else { return };
    let (mut xl, mut io, i) = fresh(&f, &sb, 2);
    let bs = io.bs as u64;
    const N: u64 = 1500;
    let d = tagged(0, 1, 0, (2 * N * bs) as usize);
    io.write(&mut xl, i[0], 0, &d).unwrap();
    io.fsync(&mut xl, i[0], false).unwrap();
    let mut m = vec![0u8; ((2 * N - 1) * bs) as usize];
    // (not in order: inserts in the middle of the tree)
    for k in 0..N {
        let o = (k * 7 % N) * 2 * bs;
        io.clone_range(&mut xl, i[0], o, i[1], o, bs).unwrap();
        m[o as usize..][..bs as usize].copy_from_slice(&d[o as usize..][..bs as usize]);
    }
    assert_eq!(shared(&xl, i[0]), N);
    let levels = (0..sb.agcount).map(|ag| {
        let mut b = [0u8; 512];
        BlockDev::read(&CacheDev(&xl), sb.agb_daddr(ag, 0) + 1, &mut b).unwrap();
        u32::from_be_bytes(b[92..96].try_into().unwrap())
    });
    assert!(levels.max().unwrap() > 1);
    sound(&xl, "comb");
    assert!(io.read(&xl, i[1], 0, m.len()).unwrap() == m);
    let w = tagged(1, 2, 0, (600 * bs) as usize);
    io.write(&mut xl, i[1], 300 * bs, &w).unwrap();
    m[(300 * bs) as usize..][..w.len()].copy_from_slice(&w);
    io.fsync(&mut xl, i[1], false).unwrap();
    sound(&xl, "comb written");
    assert!(disk_content(&xl, i[0]).unwrap() == d && disk_content(&xl, i[1]).unwrap() == m);
    let (ino, _) = xfs_log::ns::unlink(&mut xl, sb.rootino, b"f0", NOW).unwrap();
    io.forget(ino);
    xfs_log::ns::inactivate(&mut xl, ino).unwrap();
    assert!(disk_content(&xl, i[1]).unwrap() == m);
    assert_eq!(shared(&xl, i[1]), 0);
    sound(&xl, "comb unlinked");
    xl.unmount().unwrap();
    repair_clean(&xl, &p, "reflink-comb");
}

/// Random operations on three files; every read equals the model.
fn random_run(base: &File, sb: &Superblock, seed: u64, nops: usize, brk: DBrk) -> std::result::Result<XLog<SimDev>, String> {
    let (mut xl, mut io, inos) = fresh(base, sb, 3);
    io.brk = brk;
    let bs = io.bs as u64;
    let max = 48 * bs;
    let mut m: Vec<Vec<u8>> = vec![Vec::new(); 3];
    let mut r = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    for op in 0..nops {
        let (a, b) = (r.below(3) as usize, r.below(3) as usize);
        let (off, len) = (r.below(max), 1 + r.below(9 * bs));
        let (o, l) = (off as usize, len as usize);
        let kind = r.below(12);
        match kind {
            0..=3 => {
                let d = tagged(a, op as u64 + 1, off, l);
                if io.write(&mut xl, inos[a], off, &d).map_err(|e| format!("op {op} write: {e:?}"))? != l {
                    return Err(format!("op {op}: short write"));
                }
                if m[a].len() < o + l {
                    m[a].resize(o + l, 0);
                }
                m[a][o..o + l].copy_from_slice(&d);
            }
            4..=7 => {
                let (so, dof) = (r.below(24) * bs, r.below(24) * bs);
                let n = (1 + r.below(16)) * bs;
                let ssz = m[a].len() as u64;
                if so >= ssz {
                    continue;
                }
                let n = if so + n > ssz { if dof + ssz - so < m[b].len() as u64 { continue } else { ssz - so } } else { n };
                if a == b && so < dof + n && dof < so + n {
                    continue;
                }
                io.clone_range(&mut xl, inos[a], so, inos[b], dof, n).map_err(|e| format!("op {op} clone: {e:?}"))?;
                let d = m[a][so as usize..(so + n) as usize].to_vec();
                let e = dof as usize + d.len();
                if m[b].len() < e {
                    m[b].resize(e, 0);
                }
                m[b][dof as usize..e].copy_from_slice(&d);
            }
            8 => {
                io.truncate(&mut xl, inos[a], off).map_err(|e| format!("op {op} truncate: {e:?}"))?;
                m[a].resize(o, 0);
            }
            9 | 10 => {
                let mode = if kind == 9 { FALLOC_PUNCH_HOLE } else { FALLOC_ZERO_RANGE } | FALLOC_KEEP_SIZE;
                io.fallocate(&mut xl, inos[a], mode, off, len).map_err(|e| format!("op {op} fallocate: {e:?}"))?;
                let e = (o + l).min(m[a].len());
                if o < e {
                    m[a][o..e].fill(0);
                }
            }
            _ => io.fsync(&mut xl, inos[a], false).map_err(|e| format!("op {op} fsync: {e:?}"))?,
        }
        for f in 0..3 {
            let got = io.read(&xl, inos[f], 0, max as usize * 2).map_err(|e| format!("op {op} read: {e:?}"))?;
            if got != m[f] {
                let at = got.iter().zip(&m[f]).position(|(x, y)| x != y);
                return Err(format!("op {op} kind {kind} on {a}/{b}: file {f} differs at {at:?}, sizes {} {}", got.len(), m[f].len()));
            }
        }
        if op % 5 == 0 {
            sound(&xl, &format!("seed {seed} op {op} kind {kind}"));
        }
    }
    for f in 0..3 {
        io.fsync(&mut xl, inos[f], false).map_err(|e| format!("last fsync: {e:?}"))?;
        if disk_content(&xl, inos[f]).unwrap() != m[f] {
            return Err(format!("file {f} differs on the disk"));
        }
    }
    sound(&xl, "end");
    Ok(xl)
}

#[test]
fn random_operations_match_the_model() {
    let Some((p, f, sb)) = image() else { return };
    let seeds = std::env::var("XFS_DATA_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(8);
    for seed in 1..=seeds {
        let mut xl = random_run(&f, &sb, seed, 120, DBrk::default()).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        let any = (0..xl.sb.agcount).any(|ag| !AgView::read(&CacheDev(&xl), &xl.sb, ag).unwrap().refc.is_empty());
        xl.unmount().unwrap();
        // the gate takes shared blocks only when it is asked to
        let allow = xfs_log::rwgate::Allow { parent: false, reflink: true };
        xfs_log::rwgate::rw_gate_with(&xl.dev, allow).unwrap_or_else(|e| panic!("seed {seed}: {}", e.message()));
        assert_eq!(xfs_log::rwgate::rw_gate(&xl.dev).err().map(|e| e.rule), any.then_some("reflink-shared"), "seed {seed}");
        repair_clean(&xl, &p, &format!("reflink-{seed}"));
    }
}

/// Negative control: a write in place into a shared block changes the other file, and the model sees it.
#[test]
fn control_write_in_place_is_caught() {
    let Some((_, f, sb)) = image() else { return };
    let brk = DBrk { write_shared: true, ..Default::default() };
    let caught = (1..=4).filter(|&s| random_run(&f, &sb, s, 120, brk).is_err_and(|e| e.contains("differs"))).count();
    assert!(caught > 0);
}

/// f0 is on the disk and never written again. f1 is cloned from it, written, cut and removed: at every crash
/// cut f0 has its data, recovery ends in sound AGs, and f1 holds only its own or f0's bytes or zeros.
#[test]
fn a_crash_never_changes_the_source() {
    let Some((p, f, sb)) = image() else { return };
    let (mut xl, mut io, i) = fresh(&f, &sb, 2);
    let bs = io.bs;
    let d = tagged(0, 1, 0, 12 * bs);
    io.write(&mut xl, i[0], 0, &d).unwrap();
    io.fsync(&mut xl, i[0], false).unwrap();
    io.fsync(&mut xl, i[1], false).unwrap();
    let start = xl.dev.journal.len();
    io.clone_range(&mut xl, i[0], 0, i[1], 0, 0).unwrap();
    xl.log_force().unwrap();
    let w = tagged(1, 2, 2 * bs as u64, 3 * bs);
    io.write(&mut xl, i[1], 2 * bs as u64, &w).unwrap();
    io.fsync(&mut xl, i[1], false).unwrap();
    let done = xl.dev.journal.len();
    io.fallocate(&mut xl, i[1], FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 7 * bs as u64, 2 * bs as u64).unwrap();
    xl.log_force().unwrap();
    io.truncate(&mut xl, i[1], 6 * bs as u64).unwrap();
    xl.log_force().unwrap();
    let (ino, _) = xfs_log::ns::unlink(&mut xl, sb.rootino, b"f1", NOW).unwrap();
    xl.log_force().unwrap();
    io.forget(ino);
    xfs_log::ns::inactivate(&mut xl, ino).unwrap();
    xl.unmount().unwrap();
    let mut m = d.clone();
    m[2 * bs..5 * bs].copy_from_slice(&w);
    let log = (sb.fsb_daddr(sb.logstart), sb.fsb_daddr(sb.logstart) + sb.logblocks as u64 * (sb.blocksize as u64 / 512));
    // (volumes with shared blocks pass the gate only so)
    let allow = xfs_log::rwgate::Allow { parent: false, reflink: true };
    let mut cases = 0;
    for k in start..=xl.dev.journal.len() {
        for mode in 0..3u32 {
            let what = format!("cut {k} mode {mode}");
            let mut rng = Rng((k as u64 * 3 + mode as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            let mut dev = SimDev::new(f.try_clone().unwrap());
            // (at `done` nothing is in flight: the next change may be there otherwise)
            let j = if k == done { &xl.dev.journal[..k] } else { &xl.dev.journal[..] };
            dev.ov = crash_ov(j, k, mode, &mut rng, log, 8);
            let mut x = match xfs_log::recover::plan_with(&dev, &Limits::default(), allow).unwrap_or_else(|e| panic!("{what}: {}", e.message())) {
                Some(p) => p.run(dev).unwrap_or_else(|e| panic!("{what}: recovery: {e:?}")).0,
                None => XLog::open(dev, sb.clone()).unwrap(),
            };
            assert!(disk_content(&x, i[0]).unwrap() == d, "{what}: the source changed");
            sound(&x, &what);
            if k <= done && xfs_log::ops_ns::inode_allocated(&x, i[1]).unwrap() {
                let c = disk_content(&x, i[1]).unwrap();
                for (b, x) in c.chunks(512).enumerate() {
                    let o = b * 512;
                    assert!(x == &d[o..o + 512] || x == &m[o..o + 512] || x.iter().all(|&z| z == 0), "{what}: foreign bytes at {o}");
                }
                if k == done {
                    assert!(c == m, "{what}: fsynced data lost");
                }
            }
            cases += 1;
            if k % 16 == 0 {
                x.unmount().unwrap();
                repair_clean(&x, &p, &format!("reflink-cut{k}-{mode}"));
            }
        }
    }
    println!("reflink crash matrix: {cases} crash images");
}

/// A dedupe never changes what either file reads: at every cut both have their data, and at the end they share their blocks.
#[test]
fn a_crash_in_a_dedupe_changes_nothing() {
    let Some((p, f, sb)) = image() else { return };
    let (mut xl, mut io, i) = fresh(&f, &sb, 2);
    let bs = io.bs;
    let d = tagged(0, 1, 0, 12 * bs);
    io.write(&mut xl, i[0], 0, &d).unwrap();
    // in pieces of its own
    for b in [1, 0, 3, 2, 5, 4, 8, 7, 6, 11, 10, 9] {
        io.write(&mut xl, i[1], (b * bs) as u64, &d[b * bs..(b + 1) * bs]).unwrap();
    }
    for k in 0..2 { io.fsync(&mut xl, i[k], false).unwrap(); }
    let start = xl.dev.journal.len();
    let mut at = 0;
    while at < 12 {
        at += dedupe_piece(&mut xl, i[0], at, i[1], at, 12 - at).unwrap();
        xl.log_force().unwrap();
        assert!(disk_content(&xl, i[1]).unwrap() == d, "after {at} blocks");
    }
    assert_eq!((shared(&xl, i[0]), shared(&xl, i[1])), (12, 12));
    sound(&xl, "after the dedupe");
    xl.unmount().unwrap();
    let log = (sb.fsb_daddr(sb.logstart), sb.fsb_daddr(sb.logstart) + sb.logblocks as u64 * (sb.blocksize as u64 / 512));
    let allow = xfs_log::rwgate::Allow { parent: false, reflink: true };
    for k in start..=xl.dev.journal.len() {
        for mode in 0..3u32 {
            let what = format!("dedupe cut {k} mode {mode}");
            let mut rng = Rng((k as u64 * 3 + mode as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            let mut dev = SimDev::new(f.try_clone().unwrap());
            dev.ov = crash_ov(&xl.dev.journal, k, mode, &mut rng, log, 8);
            let mut x = match xfs_log::recover::plan_with(&dev, &Limits::default(), allow).unwrap_or_else(|e| panic!("{what}: {}", e.message())) {
                Some(p) => p.run(dev).unwrap_or_else(|e| panic!("{what}: recovery: {e:?}")).0,
                None => XLog::open(dev, sb.clone()).unwrap(),
            };
            for n in i.iter() { assert!(disk_content(&x, *n).unwrap() == d, "{what}: file {n} changed"); }
            sound(&x, &what);
            if k % 16 == 0 {
                x.unmount().unwrap();
                repair_clean(&x, &p, &format!("dedupe-cut{k}-{mode}"));
            }
        }
    }
}

/// A full disk refuses the write to a shared block; both files keep their data.
#[test]
fn full_disk_refuses_the_copy() {
    let Some((p, f, sb)) = image() else { return };
    let (mut xl, mut io, i) = fresh(&f, &sb, 3);
    let bs = io.bs;
    let d = tagged(0, 1, 0, 30 * bs);
    io.write(&mut xl, i[0], 0, &d).unwrap();
    io.clone_range(&mut xl, i[0], 0, i[1], 0, 0).unwrap();
    fill_fs(&mut xl, i[2], 0, 0);
    let r = io.write(&mut xl, i[1], 0, &tagged(1, 2, 0, 30 * bs));
    println!("write on the full disk: {r:?}");
    assert!(matches!(r, Err(LogError::NoSpace)) || r.as_ref().is_ok_and(|n| *n < 30 * bs), "{r:?}");
    assert!(disk_content(&xl, i[0]).unwrap() == d);
    sound(&xl, "full");
    // removing the filler makes room again
    let (ino, _) = xfs_log::ns::unlink(&mut xl, sb.rootino, b"f2", NOW).unwrap();
    xfs_log::ns::inactivate(&mut xl, ino).unwrap();
    let w = tagged(1, 3, 0, 30 * bs);
    assert_eq!(io.write(&mut xl, i[1], 0, &w).unwrap(), w.len());
    io.fsync(&mut xl, i[1], false).unwrap();
    assert!(disk_content(&xl, i[0]).unwrap() == d && disk_content(&xl, i[1]).unwrap() == w);
    xl.unmount().unwrap();
    repair_clean(&xl, &p, "reflink-full");
}
