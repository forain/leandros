//! Lane xfsw5-rv: the data layer beyond the small model files of data.rs.
use std::fs::File;
use std::os::unix::fs::FileExt;
use xfs_core::inode::DINODE_CORE_SIZE;
use xfs_core::btree::BmbtRec;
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
    let Ok(p) = std::env::var("XFS_DATA_IMG") else {
        eprintln!("SKIP: XFS_DATA_IMG not set (run tests/xfs/xfsdata-test.sh)");
        return None;
    };
    let f = File::open(p).unwrap();
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    let sb = Superblock::open(&b).unwrap().0;
    Some((f, sb))
}

fn fresh(base: &File, sb: &Superblock, n: usize) -> (XLog<SimDev>, DataIo, Vec<u64>) {
    let mut xl = XLog::open(SimDev::new(base.try_clone().unwrap()), sb.clone()).unwrap();
    let io = DataIo::new(&xl);
    let inos = (0..n).map(|i| create(&mut xl, sb.rootino, format!("f{i}").as_bytes(), 0o100644, 0, 0, None, NOW).unwrap()).collect();
    (xl, io, inos)
}

fn sound(xl: &XLog<SimDev>, what: &str) {
    assert!(!xl.is_shutdown(), "{what}: shutdown");
    for ag in 0..xl.sb.agcount {
        AgView::read(&CacheDev(xl), &xl.sb, ag).and_then(|v| v.verify()).unwrap_or_else(|e| panic!("{what}: AG {ag}: {e}"));
    }
}

/// Blocks 0, 2, 4 .. of `ino`, one extent each.
fn comb(xl: &mut XLog<SimDev>, io: &mut DataIo, ino: u64, n: u64) {
    let bs = io.bs;
    for i in 0..n {
        let d = tagged(1, 1, i * 2 * bs as u64, bs);
        assert_eq!(io.write(xl, ino, i * 2 * bs as u64, &d).unwrap(), bs);
    }
}

/// One fsync of thousands of separate unwritten extents: no single transaction can hold it.
#[test]
fn fsync_of_thousands_of_extents() {
    let Some((f, sb)) = image() else { return };
    let (mut xl, mut io, inos) = fresh(&f, &sb, 1);
    comb(&mut xl, &mut io, inos[0], 3000);
    io.fsync(&mut xl, inos[0], false).unwrap();
    let d = disk_content(&xl, inos[0]).unwrap();
    assert_eq!(d, io.read(&xl, inos[0], 0, d.len()).unwrap());
    assert!(load_ro(&xl, inos[0]).unwrap().0.exts.iter().all(|e| !e.unw));
    sound(&xl, "convert");
}

/// fallocate and zero range over thousands of holes and written extents.
#[test]
fn fallocate_and_zero_over_thousands_of_extents() {
    let Some((f, sb)) = image() else { return };
    let (mut xl, mut io, inos) = fresh(&f, &sb, 1);
    let bs = io.bs as u64;
    let a = inos[0];
    comb(&mut xl, &mut io, a, 3000);
    io.fsync(&mut xl, a, false).unwrap();
    io.fallocate(&mut xl, a, 0, 0, 6000 * bs).unwrap();
    assert!(load_ro(&xl, a).unwrap().0.holes(0, 6000).is_empty());
    sound(&xl, "fallocate");
    io.fallocate(&mut xl, a, FALLOC_ZERO_RANGE, 5, 6000 * bs - 10).unwrap();
    assert_eq!(io.read(&xl, a, 5, 6000 * bs as usize - 10).unwrap().iter().filter(|&&b| b != 0).count(), 0);
    io.fsync(&mut xl, a, false).unwrap();
    sound(&xl, "zero range");
}

/// fallocate over free space that is all single blocks: the extents of one hole need several transactions.
#[test]
fn fallocate_on_shattered_free_space() {
    let Some((f, sb)) = image() else { return };
    let (mut xl, mut io, inos) = fresh(&f, &sb, 2);
    let bs = io.bs as u64;
    assert_eq!(io.fallocate(&mut xl, inos[0], FALLOC_KEEP_SIZE, 0, 1 << 40), Err(LogError::NoSpace));
    for i in 0..9000u64 {
        io.punch(&mut xl, inos[0], (100 + i * 2) * bs, bs).unwrap();
    }
    io.fallocate(&mut xl, inos[1], 0, 0, 8000 * bs).unwrap();
    assert!(load_ro(&xl, inos[1]).unwrap().0.exts.len() > 1000);
    sound(&xl, "shattered");
}

/// A truncate that crashed after its size was logged leaves a long written range past EOF: the file
/// must still grow, and what was cut must read as zeros.
#[test]
fn grow_over_a_long_written_range_past_eof() {
    let Some((f, sb)) = image() else { return };
    let bs = sb.blocksize as u64;
    for how in 0..3 {
        let (mut xl, mut io, inos) = fresh(&f, &sb, 1);
        let a = inos[0];
        io.write(&mut xl, a, 0, &tagged(1, 1, 0, 6000 * bs as usize)).unwrap();
        io.fsync(&mut xl, a, false).unwrap();
        // di_size goes down, the blocks stay (the state between the size and the first batch)
        let mut tp = xl.trans_alloc(65536).unwrap();
        xl.inode_mut(&mut tp, a).unwrap()[56..64].copy_from_slice(&100u64.to_be_bytes());
        xl.log_inode(&mut tp, a).unwrap();
        xl.trans_commit(tp).unwrap();
        let mut io = DataIo::new(&xl);
        match how {
            0 => io.truncate(&mut xl, a, 5999 * bs + 7).unwrap(),
            1 => drop(io.write(&mut xl, a, 5999 * bs, b"1234567").unwrap()),
            _ => io.fallocate(&mut xl, a, 0, 5000 * bs, 999 * bs + 7).unwrap(),
        }
        io.fsync(&mut xl, a, false).unwrap();
        let d = disk_content(&xl, a).unwrap();
        assert_eq!(d.len() as u64, 5999 * bs + 7);
        assert!(d[100..5999 * bs as usize].iter().all(|&b| b == 0), "how {how}: old data visible again");
        sound(&xl, "grow");
    }
}

/// A zero range that runs out of space must not lose unsaved data it did not zero.
#[test]
fn failed_zero_range_keeps_dirty_data() {
    let Some((f, sb)) = image() else { return };
    let (mut xl, mut io, inos) = fresh(&f, &sb, 2);
    let bs = io.bs as u64;
    let a = inos[0];
    io.write(&mut xl, a, 0, &tagged(1, 1, 0, 4 * bs as usize)).unwrap();
    io.fsync(&mut xl, a, false).unwrap();
    let d2 = tagged(1, 2, 0, 4 * bs as usize);
    io.write(&mut xl, a, 0, &d2).unwrap();
    assert_eq!(io.fallocate(&mut xl, inos[1], FALLOC_KEEP_SIZE, 0, 1 << 40), Err(LogError::NoSpace));
    assert!(io.fallocate(&mut xl, a, FALLOC_ZERO_RANGE, 0, 1 << 32).is_err());
    let got = io.read(&xl, a, 0, d2.len()).unwrap();
    assert!(got.chunks(512).zip(d2.chunks(512)).all(|(g, w)| g == w || g.iter().all(|&b| b == 0)), "older data came back");
}

/// Data writes that fail: no conversion, no size, an error from fsync; the data stays dirty and the next
/// fsync writes it. A conversion that cannot start keeps the pages dirty as well.
#[test]
fn failed_data_write_or_conversion_is_not_forgotten() {
    let Some((f, sb)) = image() else { return };
    for conv in [false, true] {
        let (mut xl, mut io, inos) = fresh(&f, &sb, 1);
        let a = inos[0];
        let d = tagged(1, 1, 0, 20000);
        io.write(&mut xl, a, 0, &d).unwrap();
        xl.log_force().unwrap();
        if conv {
            xl.fault_trans_alloc = Some(0);
        } else {
            xl.dev.fail_write = Some(xl.dev.nwrites);
        }
        assert!(io.fsync(&mut xl, a, false).is_err());
        xl.dev.fail_write = None;
        let (fk, sz) = load_ro(&xl, a).unwrap();
        assert!(sz == 0 && fk.exts.iter().all(|e| e.unw), "converted or sized without its data");
        io.fsync(&mut xl, a, false).unwrap();
        assert_eq!(disk_content(&xl, a).unwrap(), d, "conv {conv}: fsync said ok, the data is not there");
    }
}

/// After a shutdown nothing is written any more.
#[test]
fn no_data_write_after_shutdown() {
    let Some((f, sb)) = image() else { return };
    let (mut xl, mut io, inos) = fresh(&f, &sb, 1);
    io.write(&mut xl, inos[0], 0, &tagged(1, 1, 0, 20000)).unwrap();
    xl.shutdown("test");
    let ev = xl.dev.journal.len();
    assert!(io.fsync(&mut xl, inos[0], false).is_err());
    assert_eq!(xl.dev.journal.len(), ev, "wrote after the shutdown");
}

/// Extents out of order or outside the volume are refused: no endless truncate, no write elsewhere.
#[test]
fn hostile_extents_are_refused() {
    let Some((f, sb)) = image() else { return };
    let bs = sb.blocksize as usize;
    for case in 0..4 {
        let (mut xl, mut io, inos) = fresh(&f, &sb, 1);
        let a = inos[0];
        comb(&mut xl, &mut io, a, 2);
        io.fsync(&mut xl, a, false).unwrap();
        let mut tp = xl.trans_alloc(65536).unwrap();
        let ip = xl.inode_mut(&mut tp, a).unwrap();
        let (x, y) = (DINODE_CORE_SIZE, DINODE_CORE_SIZE + 16);
        let mut r = BmbtRec::parse(&ip[x..y]);
        match case {
            0 => {
                let (p, q) = (ip[x..y].to_vec(), ip[y..y + 16].to_vec());
                ip[x..y].copy_from_slice(&q);
                ip[y..y + 16].copy_from_slice(&p);
            }
            1 => r.startblock = 0,
            2 => r.startblock = (1 << 51) + 5,
            _ => r.blockcount = 0,
        }
        if case > 0 {
            ip[x..y].copy_from_slice(&r.pack());
        }
        xl.log_inode_fork(&mut tp, a).unwrap();
        xl.trans_commit(tp).unwrap();
        let mut io = DataIo::new(&xl);
        let ev = xl.dev.journal.len();
        assert!(io.write(&mut xl, a, 0, &vec![7u8; bs]).and_then(|_| io.fsync(&mut xl, a, false)).is_err(), "case {case}: write");
        assert!(io.truncate(&mut xl, a, 0).is_err(), "case {case}: truncate");
        assert_eq!(xl.dev.journal.len(), ev, "case {case}: something was written");
    }
}

/// The last byte of the largest file.
#[test]
fn maximum_file_size() {
    let Some((f, sb)) = image() else { return };
    let (mut xl, mut io, inos) = fresh(&f, &sb, 1);
    let a = inos[0];
    let m = MAX_FILE_SIZE;
    io.write(&mut xl, a, 0, b"start").unwrap();
    assert_eq!(io.write(&mut xl, a, m - 3, b"end").unwrap(), 3);
    assert!(io.write(&mut xl, a, m - 3, b"endx").is_err());
    io.fsync(&mut xl, a, false).unwrap();
    assert_eq!(io.read(&xl, a, m - 4, 10).unwrap(), b"\0end");
    io.punch(&mut xl, a, 100, u64::MAX - 100).unwrap();
    assert_eq!(io.read(&xl, a, m - 4, 10).unwrap(), b"\0\0\0\0");
    io.fallocate(&mut xl, a, FALLOC_ZERO_RANGE, m - 5000, 5000).unwrap();
    io.truncate(&mut xl, a, 3).unwrap();
    io.truncate(&mut xl, a, m).unwrap();
    io.fsync(&mut xl, a, true).unwrap();
    assert_eq!(io.size(&xl, a).unwrap(), m);
    assert_eq!(io.read(&xl, a, 0, 5).unwrap(), b"sta\0\0");
    sound(&xl, "max");
}

/// A disk whose free blocks are nearly gone, the reserve pool too (conversions of other files took it).
/// Data that write(2) accepted must reach the disk: the blocks for its conversion were set aside.
/// Returns (writes accepted, writes refused, accepted data whose fsync ran out of space).
fn accepted_on_a_drained_pool(base: &File, sb: &Superblock, brk: DBrk) -> (usize, usize, usize) {
    let (mut ok, mut refused, mut lost) = (0, 0, 0);
    for left in (0..200).step_by(8) {
        let (mut xl, mut io, inos) = fresh(base, sb, 4);
        let bs = io.bs;
        for &i in &inos[..3] {
            io.fallocate(&mut xl, i, 0, 0, 400 * bs as u64).unwrap();
        }
        fill_fs(&mut xl, inos[3], 0, left);
        io.brk = brk;
        // every other block: each is an extent of its own, the fork goes from the inode to a tree
        let mut want = vec![vec![0u8; 400 * bs]; 3];
        for n in 0..150usize {
            for f in 0..3 {
                let off = n * 2 * bs;
                let d = tagged(f, 1, off as u64, bs);
                match io.write(&mut xl, inos[f], off as u64, &d) {
                    Ok(w) => {
                        want[f][off..off + w].copy_from_slice(&d[..w]);
                        ok += 1;
                    }
                    Err(LogError::NoSpace) => refused += 1,
                    Err(e) => panic!("left {left}: write: {e:?}"),
                }
            }
        }
        for f in 0..3 {
            match io.fsync(&mut xl, inos[f], false) {
                Ok(()) => assert!(disk_content(&xl, inos[f]).unwrap() == want[f], "left {left} f{f}: content"),
                Err(LogError::NoSpace) => lost += 1,
                Err(e) => panic!("left {left}: fsync: {e:?}"),
            }
        }
        sound(&xl, "drained pool");
        // freeing works at any level, and gives the space back
        io.truncate(&mut xl, inos[3], 0).unwrap();
        for &i in &inos[..3] {
            io.fsync(&mut xl, i, false).unwrap();
            io.truncate(&mut xl, i, 0).unwrap();
        }
        assert_eq!(xl.set_aside, 0);
    }
    (ok, refused, lost)
}

#[test]
fn accepted_data_converts_on_a_drained_pool() {
    let Some((f, sb)) = image() else { return };
    let (ok, refused, lost) = accepted_on_a_drained_pool(&f, &sb, DBrk::default());
    println!("drained pool: {ok} writes accepted, {refused} refused, {lost} files lost accepted data");
    assert!(ok > 0 && refused > 0 && lost == 0);
    let (_, _, lost) = accepted_on_a_drained_pool(&f, &sb, DBrk { no_aside: true, ..DBrk::default() });
    println!("negative control no_aside: {lost} files could not write back accepted data");
    assert!(lost > 0, "negative control no_aside was NOT caught");
}
