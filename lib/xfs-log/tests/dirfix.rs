//! Fixes after the review of the dir2 writer (lane xfsdirfix). Needs images made by
//! tests/xfs/xfsdirfix-test.sh (XFS_FIX_IMG: a no-parent-pointer 4 KiB image with a directory `xd` that has a
//! local xattr, a remote symlink `rs` and files with attribute fork blocks `fa`, `fb`; XFS_WIDE_IMG: a
//! 4 TiB image whose AGs 2..4 have inode numbers above 2^32; XFS_FIX_OUT: where the resulting images
//! go, for the Linux side: mount, getfattr, xfs_repair -n). Skips loudly without them. Nothing is
//! written to the base images.
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use xfs_core::inode::DINODE_CORE_SIZE;
use xfs_core::sb::Superblock;
use xfs_log::*;

mod common;
use common::sim::*;

const NOW: (i64, u32) = (1_700_000_000, 5);

fn open(var: &str) -> Option<(XLog<SimDev>, u64, String)> {
    let p = match std::env::var(var) {
        Ok(p) => p,
        Err(_) => {
            eprintln!("SKIP: {} not set (run tests/xfs/xfsdirfix-test.sh)", var);
            return None;
        }
    };
    let f = File::open(&p).unwrap();
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    let sb = Superblock::open(&b).unwrap().0;
    let root = sb.rootino;
    Some((XLog::open(SimDev::new(f), sb).unwrap(), root, p))
}

/// The base image plus everything the log writer wrote; `clean`: unmount first, else only force the
/// log (a crash after the force: Linux replays and processes the unlinked lists on mount).
fn finish(mut xl: XLog<SimDev>, base: &str, name: &str, clean: bool) {
    if clean {
        xl.unmount().unwrap();
    } else {
        xl.log_force().unwrap();
    }
    let out = format!("{}/{}.img", std::env::var("XFS_FIX_OUT").expect("XFS_FIX_OUT"), name);
    let _ = std::fs::remove_file(&out);
    assert!(std::process::Command::new("cp").args(["--sparse=always", base, &out]).status().unwrap().success());
    let f = OpenOptions::new().write(true).open(&out).unwrap();
    for e in &xl.dev.journal {
        if let Ev::W { daddr, data, .. } = e {
            f.write_all_at(data, daddr * 512).unwrap();
        }
    }
    f.sync_all().unwrap();
}

fn i8count_of(xl: &XLog<SimDev>, ino: u64) -> (u8, u8) {
    let ip = xl.inode_view(ino).unwrap();
    assert_eq!(ip[5], 1, "not a short form directory");
    (ip[DINODE_CORE_SIZE], ip[DINODE_CORE_SIZE + 1])
}

#[test]
fn wide_inode_numbers_i8count() {
    let Some((mut xl, root, base)) = open("XFS_WIDE_IMG") else { return };
    let wd = create(&mut xl, root, b"wd", 0o040755, 0, 0, Some(2), NOW).unwrap();
    assert!(wd > u32::MAX as u64, "the directory is not in a high AG: {}", wd);
    // children: narrow, wide, wide, narrow -> i8count 2 (the parent `root` is narrow)
    let mut want = 0u8;
    for (i, ag) in [0u32, 3, 2, 0].into_iter().enumerate() {
        let c = create(&mut xl, wd, format!("c{}", i).as_bytes(), 0o100644, 0, 0, Some(ag), NOW).unwrap();
        want += (c > u32::MAX as u64) as u8;
        assert_eq!(i8count_of(&xl, wd), (i as u8 + 1, want), "after child {}", i);
    }
    // a subdirectory of a wide directory has a wide parent: i8count 1 whatever the children
    let sub = create(&mut xl, wd, b"sub", 0o040755, 0, 0, Some(0), NOW).unwrap();
    assert!(sub < u32::MAX as u64);
    for i in 0..3 {
        create(&mut xl, sub, format!("s{}", i).as_bytes(), 0o100644, 0, 0, Some(1), NOW).unwrap();
    }
    assert_eq!(i8count_of(&xl, sub), (3, 1));
    // unlink the wide children again: the count follows
    for n in [&b"c1"[..], b"c2"] {
        let (ino, gone) = unlink(&mut xl, wd, n, NOW).unwrap();
        assert!(gone);
        inactivate(&mut xl, ino).unwrap();
    }
    assert_eq!(i8count_of(&xl, wd).1, 0, "no wide inode left");
    finish(xl, &base, "wide", true);
}

#[test]
fn short_form_cycles() {
    let Some((mut xl, root, base)) = open("XFS_FIX_IMG") else { return };
    let d = create(&mut xl, root, b"cyc", 0o040755, 0, 0, None, NOW).unwrap();
    let mut live = std::collections::VecDeque::new();
    for i in 0..1000 {
        let n = format!("cycle_file_{:06}", i).into_bytes();
        create(&mut xl, d, &n, 0o100644, 0, 0, None, NOW).unwrap();
        live.push_back(n);
        if live.len() > 4 {
            let o = live.pop_front().unwrap();
            let (ino, gone) = unlink(&mut xl, d, &o, NOW).unwrap();
            assert!(gone);
            inactivate(&mut xl, ino).unwrap();
        }
    }
    assert_eq!(Dir::load(&xl, d).unwrap().form, Form::Sf);
    // the offsets of the short form stay inside one block
    let ip = xl.inode_view(d).unwrap();
    let (count, mut p) = (ip[DINODE_CORE_SIZE] as usize, DINODE_CORE_SIZE + 2 + 4);
    let mut end = 0usize;
    for _ in 0..count {
        let nl = ip[p] as usize;
        let off = u16::from_be_bytes([ip[p + 1], ip[p + 2]]) as usize;
        end = (off + 8 + 1 + nl + 1 + 2 + 7) & !7;
        p += 3 + nl + 1 + 4;
    }
    assert!(end + (count + 2) * 8 + 8 <= 4096, "short form offsets ran away: end {}", end);
    finish(xl, &base, "cycles", true);
}

#[test]
fn xattr_survives_short_form_growth() {
    let Some((mut xl, root, base)) = open("XFS_FIX_IMG") else { return };
    let xd = match dir_lookup(&xl, root, b"xd").unwrap() {
        Some(e) => e.ino,
        None => panic!("no xd"),
    };
    let before = xl.inode_view(xd).unwrap();
    let fo = before[82] as usize;
    assert!(fo != 0, "xd has no attribute fork");
    for i in 0..60 {
        create(&mut xl, xd, format!("grow_{:03}_{}", i, "g".repeat(20)).as_bytes(), 0o100644, 0, 0, None, NOW).unwrap();
    }
    assert_ne!(Dir::load(&xl, xd).unwrap().form, Form::Sf);
    let after = xl.inode_view(xd).unwrap();
    assert_eq!(&after[DINODE_CORE_SIZE + fo * 8..], &before[DINODE_CORE_SIZE + fo * 8..], "the attribute fork changed");
    finish(xl, &base, "xattr", true);
}

/// Unlink and inactivate the inodes that own blocks the data-fork-of-a-regular-file path used to leave
/// alone (remote symlink, attribute fork extents), then a plain file.
fn unlink_all(clean: bool, name: &str) {
    let Some((mut xl, root, base)) = open("XFS_FIX_IMG") else { return };
    for n in [&b"rs"[..], b"fa", b"fb", b"plain"] {
        let (ino, gone) = unlink(&mut xl, root, n, NOW).unwrap();
        assert!(gone);
        inactivate(&mut xl, ino).unwrap_or_else(|e| panic!("{}: {:?}", String::from_utf8_lossy(n), e));
        let ip = xl.inode_view(ino).unwrap();
        assert_eq!(be64(&ip, 64), 0, "{}: blocks left on a freed inode", String::from_utf8_lossy(n));
    }
    finish(xl, &base, name, clean);
}

fn be32_set(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_be_bytes());
}

fn be64(b: &[u8], o: usize) -> u64 {
    u64::from_be_bytes(b[o..o + 8].try_into().unwrap())
}

/// Linux processes the unlinked lists only in log recovery, so after a CLEAN unmount the blocks of an
/// inode we left on the list would leak: all of them must be freed by `inactivate` itself.
#[test]
fn inactivate_frees_symlink_and_attr_blocks_clean() {
    unlink_all(true, "unlink");
}

/// The same, crashed after the force (Linux replays the log).
#[test]
fn inactivate_frees_symlink_and_attr_blocks_crash() {
    unlink_all(false, "unlinkcrash");
}

/// A directory that grew to the leaf form and shrank back, removed with rmdir, then freed clean.
#[test]
fn rmdir_of_a_grown_directory_clean() {
    let Some((mut xl, root, base)) = open("XFS_FIX_IMG") else { return };
    let d = create(&mut xl, root, b"bd", 0o040755, 0, 0, None, NOW).unwrap();
    for i in 0..300 {
        create(&mut xl, d, format!("bigdir_entry_{:04}_{}", i, "z".repeat(30)).as_bytes(), 0o100644, 0, 0, None, NOW).unwrap();
    }
    assert_ne!(Dir::load(&xl, d).unwrap().form, Form::Sf);
    for i in 0..300 {
        let (ino, gone) = unlink(&mut xl, d, format!("bigdir_entry_{:04}_{}", i, "z".repeat(30)).as_bytes(), NOW).unwrap();
        assert!(gone);
        inactivate(&mut xl, ino).unwrap();
    }
    let ino = rmdir(&mut xl, root, b"bd", NOW).unwrap();
    inactivate(&mut xl, ino).unwrap();
    assert_eq!(be64(&xl.inode_view(ino).unwrap(), 64), 0);
    finish(xl, &base, "rmdirclean", true);
}

/// A 2 KiB-inode image (lane xfsdirfix2): the fork holds ~169 short names, more than a block
/// directory may have; the writer must go to the block form at the limit of Linux (a directory kept
/// short past it fails xfs_dir2_sf_verify and cannot be listed).
#[test]
fn short_form_respects_block_limit_with_large_inodes() {
    let Some((mut xl, root, base)) = open("XFS_BIG_IMG") else { return };
    // (the allocator only does 512 byte inodes: the directory and the file come from the Linux side
    // of the script, the names are hard links to that file)
    let d = dir_lookup(&xl, root, b"bigd").unwrap().expect("no bigd").ino;
    let f = dir_lookup(&xl, root, b"f").unwrap().expect("no f").ino;
    assert_eq!(xl.inode_view(d).unwrap()[82], 0, "bigd has an attribute fork: the data fork is not the whole literal area");
    for i in 0..168 {
        link(&mut xl, d, format!("{:03}", i).as_bytes(), f, NOW).unwrap();
    }
    assert_ne!(Dir::load(&xl, d).unwrap().form, Form::Sf, "168 three-letter names must not stay short form");
    finish(xl, &base, "bigino", true);
}

/// Freeing a file with many extents: no EFI carries more than 16, and a crash at any of the log
/// forces between the intents and the end is recovered by Linux (EFIs replayed) to a clean fs.
#[test]
fn efi_chunks_and_crash_recovery() {
    let Some((mut xl, root, base)) = open("XFS_FIX_IMG") else { return };
    let f = create(&mut xl, root, b"frag", 0o100644, 0, 0, None, NOW).unwrap();
    {
        let n = 90u64;
        let mut tp = xl.trans_alloc(fork_res(&xl, f, 4096, n as usize).unwrap()).unwrap();
        let mut d = Dfops::new();
        let mut fk = load(&mut xl, &mut tp, f).unwrap();
        let mut a = Alloc::new(&mut xl, &mut tp);
        lock_fork_ags(&mut a, f, &fk, &[]).unwrap();
        let mut added = 0;
        for i in 0..n {
            added += alloc_range(&mut a, &mut d, f, &mut fk, 2 * i, 1, false).unwrap();
        }
        store(&mut a, &mut d, f, &mut fk, added).unwrap();
        a.finish(&mut d).unwrap();
        drop(a);
        xl.trans_commit(tp).unwrap();
    }
    assert!(load_ro(&xl, f).unwrap().0.exts.len() >= 64);
    let (ino, gone) = unlink(&mut xl, root, b"frag", NOW).unwrap();
    assert!(gone);
    xl.log_force().unwrap();
    let j0 = xl.dev.journal.len();
    // the unmap of inactivate, with the log forced after the intents so that a crash can fall between
    // the intents and the work, and small work batches (many rolls)
    {
        let mut tp = xl.trans_alloc(fork_res(&xl, ino, 4096, 8).unwrap()).unwrap();
        let mut d = Dfops::new();
        d.force_after_intents = true;
        d.batch = 8;
        let mut fk = load(&mut xl, &mut tp, ino).unwrap();
        let mut a = Alloc::new(&mut xl, &mut tp);
        lock_fork_ags(&mut a, ino, &fk, &[(0, u64::MAX)]).unwrap();
        let removed = unmap_range(&mut a, &mut d, ino, &mut fk, 0, u64::MAX >> 1).unwrap();
        store(&mut a, &mut d, ino, &mut fk, removed).unwrap();
        a.finish(&mut d).unwrap();
        drop(a);
        xl.trans_commit(tp).unwrap();
    }
    inactivate(&mut xl, ino).unwrap();
    xl.log_force().unwrap();
    // every EFI in what the inactivation logged: [0x1236 LE, size, nextents u32]
    let (mut efis, mut most) = (0, 0u32);
    for e in &xl.dev.journal[j0..] {
        if let Ev::W { data, .. } = e {
            for w in data.windows(8) {
                if w[0] == 0x36 && w[1] == 0x12 && w[2] == 1 && w[3] == 0 {
                    let n = u32::from_le_bytes(w[4..8].try_into().unwrap());
                    if n <= 4096 {
                        efis += 1;
                        most = most.max(n);
                    }
                }
            }
        }
    }
    assert!(efis >= 4, "expected several EFIs, saw {}", efis);
    assert!(most <= 16, "an EFI with {} extents (limit 16)", most);
    // crash images: a handful of them (prefixes of the writes) spread over the inactivation
    let forces: Vec<usize> = (j0..xl.dev.journal.len()).filter(|&i| matches!(xl.dev.journal[i], Ev::W { .. })).collect();
    assert!(forces.len() >= 4, "too few log writes: {}", forces.len());
    let out_dir = std::env::var("XFS_FIX_OUT").expect("XFS_FIX_OUT");
    for (c, k) in (0..5).map(|c| forces[c * (forces.len() - 1) / 4] + 1).enumerate() {
        let out = format!("{}/efi{}.img", out_dir, c);
        let _ = std::fs::remove_file(&out);
        assert!(std::process::Command::new("cp").args(["--sparse=always", &base, &out]).status().unwrap().success());
        let fo = OpenOptions::new().write(true).open(&out).unwrap();
        for e in &xl.dev.journal[..k] {
            if let Ev::W { daddr, data, .. } = e {
                fo.write_all_at(data, daddr * 512).unwrap();
            }
        }
        fo.sync_all().unwrap();
    }
    finish(xl, &base, "efifull", true);
}

/// A file of `n` one-block extents (every other block of its range): btree format once n is large.
fn fragmented(xl: &mut XLog<SimDev>, root: u64, name: &[u8], n: u64) -> u64 {
    let f = create(xl, root, name, 0o100644, 0, 0, None, NOW).unwrap();
    let mut i = 0;
    while i < n {
        let k = (n - i).min(100);
        let mut tp = xl.trans_alloc(fork_res(xl, f, 4096, k as usize).unwrap()).unwrap();
        let mut d = Dfops::new();
        let mut fk = load(xl, &mut tp, f).unwrap();
        let mut a = Alloc::new(xl, &mut tp);
        lock_fork_ags(&mut a, f, &fk, &[]).unwrap();
        let mut added = 0;
        for j in i..i + k {
            added += alloc_range(&mut a, &mut d, f, &mut fk, 2 * j, 1, false).unwrap();
        }
        store(&mut a, &mut d, f, &mut fk, added).unwrap();
        a.finish(&mut d).unwrap();
        drop(a);
        xl.trans_commit(tp).unwrap();
        i += k;
    }
    f
}

/// Unlinking and inactivating a file with 2000 extents in a btree format fork: the intents of the
/// chain are logged again at every roll and must fit the reservation (lane xfsdirfix3).
fn many_extents(clean: bool, name: &str) {
    let Some((mut xl, root, base)) = open("XFS_FIX_IMG") else { return };
    let f = fragmented(&mut xl, root, b"manyext", 2000);
    assert_eq!(xl.inode_view(f).unwrap()[5], 3, "the fork is not in btree format");
    assert!(load_ro(&xl, f).unwrap().0.exts.len() >= 700);
    let (ino, gone) = unlink(&mut xl, root, b"manyext", NOW).unwrap();
    assert!(gone);
    inactivate(&mut xl, ino).unwrap();
    let ip = xl.inode_view(ino).unwrap();
    assert_eq!(be64(&ip, 64), 0, "blocks left on a freed inode");
    finish(xl, &base, name, clean);
}

#[test]
fn inactivate_many_extents_clean() {
    many_extents(true, "manyext");
}

#[test]
fn inactivate_many_extents_crash() {
    many_extents(false, "manyextcrash");
}

/// A remote symlink of two blocks on a 1 KiB image: its buffers are cancelled as one extent of
/// BTOBB(blockcount) = 4 basic blocks, as Linux logs them. Directories of a 1 KiB image have 4 KiB
/// blocks (mkfs offers no smaller), which the dir2 writer refuses, so the last link is dropped by hand
/// (nlink 0, onto the unlinked list); the directory entry is left behind, so xfs_repair is not run on
/// these two, Linux has to mount (and replay) them.
fn remote_symlink_1k(clean: bool, name: &str) {
    let Some((mut xl, root, base)) = open("XFS_K1_IMG") else { return };
    let _ = root;
    let ino: u64 = std::env::var("XFS_K1_INO").unwrap().parse().unwrap();
    {
        let mut tp = xl.trans_alloc(1 << 17).unwrap();
        xl.lock_ag(&mut tp, xl.sb.ino_agno(ino)).unwrap();
        be32_set(xl.inode_mut(&mut tp, ino).unwrap(), 16, 0);
        let mut a = Alloc::new(&mut xl, &mut tp);
        a.iunlink_insert(ino).unwrap();
        drop(a);
        xl.trans_commit(tp).unwrap();
    }
    let exts = load_ro(&xl, ino).unwrap().0.exts.clone();
    assert_eq!(exts.len(), 1);
    assert_eq!(exts[0].len, 2);
    let j0 = xl.dev.journal.len();
    inactivate(&mut xl, ino).unwrap();
    xl.log_force().unwrap();
    // buf log format items: [0x123c LE, size, flags (2), len (2), blkno (8)]; XFS_BLF_CANCEL = 2
    let daddr = xl.sb.fsb_daddr(exts[0].fsb);
    let mut seen = false;
    for e in &xl.dev.journal[j0..] {
        if let Ev::W { data, .. } = e {
            for w in data.windows(16) {
                if w[0] == 0x3c && w[1] == 0x12 {
                    let flags = u16::from_le_bytes([w[4], w[5]]);
                    let len = u16::from_le_bytes([w[6], w[7]]);
                    let blk = u64::from_le_bytes(w[8..16].try_into().unwrap());
                    if flags & 2 != 0 && blk == daddr {
                        assert_eq!(len, 4, "the cancel of the symlink extent is {} BBs", len);
                        seen = true;
                    }
                }
            }
        }
    }
    assert!(seen, "no buffer cancel item for the symlink extent at {}", daddr);
    finish(xl, &base, name, clean);
}

#[test]
fn remote_symlink_1k_clean() {
    remote_symlink_1k(true, "sym1k");
}

#[test]
fn remote_symlink_1k_crash() {
    remote_symlink_1k(false, "sym1kcrash");
}
