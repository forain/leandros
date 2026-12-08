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

#[test]
fn inactivate_refuses_inodes_with_blocks() {
    let Some((mut xl, root, base)) = open("XFS_FIX_IMG") else { return };
    for n in [&b"rs"[..], b"fa", b"fb"] {
        let (ino, gone) = unlink(&mut xl, root, n, NOW).unwrap();
        assert!(gone);
        let r = inactivate(&mut xl, ino);
        assert!(r.is_err(), "{}: an inode that still owns blocks was freed", String::from_utf8_lossy(n));
    }
    // a plain file and a directory without blocks are freed
    let (ino, _) = unlink(&mut xl, root, b"plain", NOW).unwrap();
    inactivate(&mut xl, ino).unwrap();
    // crash after the force: Linux replays the log and frees what is on the unlinked lists
    finish(xl, &base, "unlink", false);
}
