//! xfsspace: host driver for the block reservations (lane xfsw4). Never touches a device: images are regular
//! files made by the caller (tests/xfs/mkimg.sh xg, no parent pointers), tests/xfs/xfsspace-test.sh mounts the
//! results through a loop device and compares with Linux.
//!   xfsspace fill BASE OUT   build a tree, fill the disk until the reservation says no, then keep working on the
//!                            full disk (create, mkdir, link, attributes, rename, unlink, punch, truncate, inactivate):
//!                            every refusal must be NoSpace on an unchanged filesystem, never a shutdown. A clean
//!                            unmount is applied to OUT. Prints "RESULT ..." and "STAT ..." lines.
//!   xfsspace linuxfull IMG OUT   IMG was filled by Linux: the counters, then remove every file of /w on the full disk
//!                            (never NoSpace), then a create and a mapping must work. Clean unmount applied to OUT.
//!   xfsspace statfs IMG      our counters: per AG free blocks, floor, AGFL, btree blocks, and the pool
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use xfs_core::sb::Superblock;
use xfs_log::resv;
use xfs_log::*;

#[path = "../tests/common/ops.rs"]
mod ops;
#[path = "../tests/common/sim.rs"]
mod sim;
use ops::*;
use sim::*;

fn open_sb(f: &File) -> Superblock {
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    Superblock::open(&b).expect("superblock").0
}

fn counts(xl: &XLog<SimDev>) -> (u64, u64, u64) {
    let sb = xl.sb.clone();
    let (mut free, mut fl, mut bt) = (0, 0, 0);
    for ag in 0..sb.agcount {
        let v = AgView::read(&CacheDev(xl), &sb, ag).expect("ag");
        v.verify().expect("ag verifies");
        free += v.freeblks as u64;
        fl += v.flcount as u64;
        bt += v.btreeblks as u64;
    }
    (free, fl, bt)
}

struct Tally {
    ok: u32,
    nospace: u32,
}

/// Run one operation: it must succeed or answer NoSpace with the filesystem usable and the AG counters unchanged.
fn step<T>(xl: &mut XLog<SimDev>, t: &mut Tally, what: &str, f: impl FnOnce(&mut XLog<SimDev>) -> Result<T>) -> Option<T> {
    let before = counts(xl);
    match f(xl) {
        Ok(v) => {
            t.ok += 1;
            Some(v)
        }
        Err(LogError::NoSpace) => {
            t.nospace += 1;
            assert!(!xl.is_shutdown(), "{what}: NoSpace shut the filesystem down");
            assert_eq!(counts(xl), before, "{what}: NoSpace but the counters changed");
            assert_eq!(xl.reserved_blocks(), 0, "{what}: promise left behind");
            None
        }
        Err(e) => panic!("{what}: {e:?} (shutdown={})", xl.is_shutdown()),
    }
}

fn fill(base: &str, out: &str) {
    let f = File::open(base).unwrap();
    let sb = open_sb(&f);
    let mut xl = XLog::open(SimDev::new(f), sb.clone()).unwrap();
    let root = sb.rootino;
    let mut t = Tally { ok: 0, nospace: 0 };
    let w = mkdir(&mut xl, root, "work");
    let a = mkdir(&mut xl, w, "a");
    let b = mkdir(&mut xl, w, "b");
    let mut files = Vec::new();
    for i in 0..40 {
        let ino = mkfile(&mut xl, if i % 2 == 0 { a } else { b }, &format!("f{i}"));
        if i % 5 == 0 {
            attr_set(&mut xl, ino, 0, b"user.k", &vec![i as u8; 3000], SetMode::Any, NOW).unwrap();
        }
        files.push((i, ino));
    }
    // a fragmented file and a filler that takes the disk
    let frag = mkfile(&mut xl, b, "frag");
    map_blocks(&mut xl, frag, 0, 2, 60).unwrap();
    let filler = mkfile(&mut xl, a, "filler");
    let (mut off, mut chunk) = (0u64, 1u64 << 20);
    while chunk > 0 {
        match step(&mut xl, &mut t, "filler", |xl| data_map_op(xl, filler, off, chunk)) {
            Some(()) => off += chunk,
            None => chunk /= 2,
        }
        if chunk == 0 {
            break;
        }
    }
    let avail = xl.avail_blocks(Resv::Normal).unwrap();
    println!("STAT filler_blocks {off} avail_normal {avail} avail_pool {}", xl.avail_blocks(Resv::Pool).unwrap());
    // on the full disk
    let mut refused = 0;
    for i in 0..30 {
        if step(&mut xl, &mut t, "create", |xl| create(xl, a, format!("new{i}").as_bytes(), 0o100644, 0, 0, None, NOW)).is_none() {
            refused += 1;
        }
    }
    step(&mut xl, &mut t, "mkdir", |xl| create(xl, b, b"newdir", 0o040755, 0, 0, None, NOW));
    step(&mut xl, &mut t, "link", |xl| link(xl, b, b"hl", files[1].1, NOW));
    step(&mut xl, &mut t, "attr big", |xl| attr_set(xl, files[3].1, 0, b"user.big", &vec![5u8; 40000], SetMode::Any, NOW));
    step(&mut xl, &mut t, "map more", |xl| data_map_op(xl, frag, 500, 64));
    // unlink, rename and attribute removal work on a full disk (the pool)
    for &(i, ino) in files.iter().take(12) {
        let dp = if i % 2 == 0 { a } else { b };
        let _ = step(&mut xl, &mut t, "rename", |xl| rename(xl, dp, format!("f{i}").as_bytes(), if dp == a { b } else { a }, format!("m{i}").as_bytes(), false, NOW));
        // (rename may need a directory block: ENOSPC is its answer on a full disk)
        let _ = ino;
    }
    for &(i, _) in files.iter().skip(20).take(10) {
        let dp = if i % 2 == 0 { a } else { b };
        let (ino, last) = step(&mut xl, &mut t, "unlink", |xl| unlink(xl, dp, format!("f{i}").as_bytes(), NOW)).expect("unlink on a full disk");
        assert!(last);
        step(&mut xl, &mut t, "inactivate", |xl| inactivate(xl, ino)).expect("inactivate on a full disk");
    }
    step(&mut xl, &mut t, "attr remove", |xl| attr_remove(xl, files[0].1, 0, b"user.k", NOW)).expect("attr remove on a full disk");
    // free space comes back: punch holes in the filler, then the creates work again
    step(&mut xl, &mut t, "punch", |xl| data_unmap_op(xl, filler, 1000, 3000)).expect("punch on a full disk");
    let mut ok_after = 0;
    for i in 0..30 {
        if step(&mut xl, &mut t, "create after punch", |xl| create(xl, a, format!("again{i}").as_bytes(), 0o100644, 0, 0, None, NOW)).is_some() {
            ok_after += 1;
        }
    }
    step(&mut xl, &mut t, "map after punch", |xl| data_map_op(xl, frag, 500, 64)).expect("map into the space a punch gave back");
    step(&mut xl, &mut t, "convert", |xl| data_convert_op(xl, frag, 500, 8)).expect("convert on a full disk");
    step(&mut xl, &mut t, "truncate frag", |xl| data_unmap_op(xl, frag, 0, u64::MAX / 2)).expect("truncate on a full disk");
    println!("RESULT ok {} nospace {} refused_creates {refused} creates_after_punch {ok_after}", t.ok, t.nospace);
    assert!(refused > 0 && t.nospace > 0, "the disk never filled up");
    assert!(ok_after > 0, "space freed by a punch was not usable");
    assert!(!xl.is_shutdown());
    xl.unmount().unwrap();
    let (free, fl, bt) = counts(&xl);
    println!("STAT sum_free_fl_bt {}", free + fl + bt);
    apply(&xl, base, out);
}

/// The writes of the simulated device over a copy of `base`.
fn apply(xl: &XLog<SimDev>, base: &str, out: &str) {
    let _ = std::fs::remove_file(out);
    assert!(std::process::Command::new("cp").args(["--sparse=always", base, out]).status().unwrap().success());
    let o = OpenOptions::new().read(true).write(true).open(out).unwrap();
    for e in &xl.dev.journal {
        if let Ev::W { daddr, data, .. } = e {
            o.write_all_at(data, daddr * 512).unwrap();
        }
    }
    o.sync_all().unwrap();
}

fn linuxfull(img: &str, out: &str) {
    let f = File::open(img).unwrap();
    let sb = open_sb(&f);
    let mut xl = XLog::open(SimDev::new(f), sb.clone()).unwrap();
    let below = (0..sb.agcount).filter(|&ag| xl.ag_free(ag).unwrap() < xl.ag_floor(ag).unwrap()).count();
    println!("STAT linux-full avail_normal {} avail_pool {} avail_free {} AGs below the floor {below} of {}", xl.avail_blocks(Resv::Normal).unwrap(), xl.avail_blocks(Resv::Pool).unwrap(), xl.avail_blocks(Resv::Free).unwrap(), sb.agcount);
    let mut t = Tally { ok: 0, nospace: 0 };
    let w = readdir(&xl, sb.rootino).unwrap().iter().find(|e| e.name == b"w").expect("/w").ino;
    let names = readdir(&xl, w).unwrap();
    let mut n = 0;
    for e in names.iter().filter(|e| e.name != b"." && e.name != b".." && e.name != b"keep") {
        let (ino, last) = step(&mut xl, &mut t, "unlink", |xl| unlink(xl, w, &e.name, NOW)).expect("unlink on a disk Linux filled");
        if last {
            step(&mut xl, &mut t, "inactivate", |xl| inactivate(xl, ino)).expect("inactivate on a disk Linux filled");
        }
        n += 1;
    }
    let i = step(&mut xl, &mut t, "create", |xl| create(xl, w, b"after", 0o100644, 0, 0, None, NOW)).expect("create after the removals");
    step(&mut xl, &mut t, "map", |xl| data_map_op(xl, i, 0, 256)).expect("map after the removals");
    println!("RESULT linux-full removed {n} files, avail_normal {} afterwards", xl.avail_blocks(Resv::Normal).unwrap());
    xl.unmount().unwrap();
    apply(&xl, img, out);
}

fn statfs(img: &str) {
    let f = File::open(img).unwrap();
    let sb = open_sb(&f);
    let xl = XLog::open(SimDev::new(f), sb.clone()).unwrap();
    let (mut free, mut fl, mut bt, mut floors) = (0u64, 0u64, 0u64, 0u64);
    for ag in 0..sb.agcount {
        let v = AgView::read(&CacheDev(&xl), &sb, ag).unwrap();
        let floor = xl.ag_floor(ag).unwrap() as u64;
        println!("AG {ag} free {} flcount {} btreeblks {} floor {floor}", v.freeblks, v.flcount, v.btreeblks);
        free += v.freeblks as u64;
        fl += v.flcount as u64;
        bt += v.btreeblks as u64;
        floors += floor;
    }
    println!("TOTAL free {free} flcount {fl} btreeblks {bt} floors {floors} pool {} avail_normal {} avail_pool {}", resv::pool_blocks(&sb), xl.avail_blocks(Resv::Normal).unwrap(), xl.avail_blocks(Resv::Pool).unwrap());
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    match a.get(1).map(|s| s.as_str()) {
        Some("fill") => fill(&a[2], &a[3]),
        Some("linuxfull") => linuxfull(&a[2], &a[3]),
        Some("statfs") => statfs(&a[2]),
        _ => eprintln!("usage: xfsspace fill BASE OUT | linuxfull IMG OUT | statfs IMG"),
    }
}
