//! Allocator tests on a real image's geometry (XFS_TEST_IMG, 4 AGs: xs or xa); nothing is written to
//! the image, the simulated device keeps the writes in memory. The Linux side of the proof is
//! tests/xfs/xfsalloc-test.sh.
use std::fs::File;
use std::os::unix::fs::FileExt;
use xfs_core::allocfmt::*;
use xfs_core::sb::Superblock;
use xfs_log::*;

mod common;
use common::sim::*;

fn setup() -> Option<XLog<SimDev>> {
    let p = match std::env::var("XFS_TEST_IMG") {
        Ok(p) => p,
        Err(_) => {
            eprintln!("SKIP: XFS_TEST_IMG not set (run tests/xfs/xfsalloc-test.sh)");
            return None;
        }
    };
    let f = File::open(p).unwrap();
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    let sb = Superblock::open(&b).unwrap().0;
    assert!(sb.agcount >= 2);
    Some(XLog::open(SimDev::new(f), sb).unwrap())
}

fn req(len: u32, ino: u64, off: u64) -> Req {
    Req { minlen: 1, maxlen: len, near: None, exact: false, owner: Owner::File { ino, off, flags: 0 } }
}

/// freeblks + flcount + btreeblks over every AG: what the lazy superblock counter holds.
fn total_free(xl: &mut XLog<SimDev>) -> u64 {
    let mut tp = xl.trans_alloc(512).unwrap();
    let mut t = 0u64;
    for ag in 0..xl.sb.agcount {
        let v = Alloc::new(xl, &mut tp).verify_ag(ag).expect("ag verifies");
        t += v.freeblks as u64 + v.flcount as u64 + v.btreeblks as u64;
    }
    xl.trans_cancel(tp).unwrap();
    t
}

#[test]
fn alloc_and_free_many_extents_restores_the_free_space() {
    let Some(mut xl) = setup() else { return };
    let before = total_free(&mut xl);
    let mut got = Vec::new();
    for round in 0..40u64 {
        let mut tp = xl.trans_alloc(65536).unwrap();
        let mut d = Dfops::new();
        for k in 0..15u64 {
            let e = Alloc::new(&mut xl, &mut tp).alloc_vextent(&mut d, (round % 2) as u32, &req(1 + (k % 3) as u32, 900 + round, k * 1000)).unwrap().expect("space");
            got.push((e, 900 + round, k * 1000));
        }
        Alloc::new(&mut xl, &mut tp).finish(&mut d).unwrap();
        xl.trans_commit(tp).unwrap();
    }
    // the counters of the lazy sb total: blocks handed out are gone from free space, the trees
    // and AGFL took some more
    assert!(total_free(&mut xl) <= before - got.iter().map(|g| g.0.len as u64).sum::<u64>());
    // free every other one, then the rest
    for pass in 0..2 {
        let mut tp = xl.trans_alloc(65536).unwrap();
        let mut d = Dfops::new();
        for (i, (e, ino, off)) in got.iter().enumerate() {
            if i % 2 == pass {
                Alloc::new(&mut xl, &mut tp).free_extent(&mut d, *e, Owner::File { ino: *ino, off: *off, flags: 0 }).unwrap();
            }
        }
        Alloc::new(&mut xl, &mut tp).finish(&mut d).unwrap();
        xl.trans_commit(tp).unwrap();
    }
    xl.log_force().unwrap();
    // metadata blocks the trees took stay in the trees/AGFL: the counter total is what it was
    assert_eq!(total_free(&mut xl), before);
    xl.unmount().unwrap();
}

#[test]
fn ag_selection_skips_a_locked_ag_and_lock_order_is_enforced() {
    let Some(mut xl) = setup() else { return };
    let mut tp1 = xl.trans_alloc(65536).unwrap();
    let mut tp2 = xl.trans_alloc(65536).unwrap();
    let mut d1 = Dfops::new();
    let mut d2 = Dfops::new();
    let e1 = Alloc::new(&mut xl, &mut tp1).alloc_vextent(&mut d1, 0, &req(4, 77, 0)).unwrap().unwrap();
    assert_eq!(e1.agno, 0);
    // tp1 holds AG 0: tp2 asks for AG 0 first and gets another AG through the trylock pass
    let e2 = Alloc::new(&mut xl, &mut tp2).alloc_vextent(&mut d2, 0, &req(4, 78, 0)).unwrap().unwrap();
    assert_ne!(e2.agno, 0);
    assert_eq!(xl.lock_ag(&mut tp2, 0), Err(LogError::LockOrder));
    let mut tp3 = xl.trans_alloc(512).unwrap();
    assert_eq!(xl.lock_ag(&mut tp3, 0), Err(LogError::Busy));
    xl.trans_cancel(tp3).unwrap();
    Alloc::new(&mut xl, &mut tp1).finish(&mut d1).unwrap();
    xl.trans_commit(tp1).unwrap();
    Alloc::new(&mut xl, &mut tp2).finish(&mut d2).unwrap();
    xl.trans_commit(tp2).unwrap();
    // released at commit: AG 0 can be locked again
    let mut tp4 = xl.trans_alloc(512).unwrap();
    assert_eq!(xl.lock_ag(&mut tp4, 0), Ok(()));
    xl.trans_cancel(tp4).unwrap();
}

#[test]
fn a_double_free_and_an_unmapped_free_are_refused() {
    let Some(mut xl) = setup() else { return };
    let mut tp = xl.trans_alloc(65536).unwrap();
    let mut d = Dfops::new();
    let e = Alloc::new(&mut xl, &mut tp).alloc_vextent(&mut d, 1, &req(3, 55, 0)).unwrap().unwrap();
    Alloc::new(&mut xl, &mut tp).finish(&mut d).unwrap();
    xl.trans_commit(tp).unwrap();
    let mut tp = xl.trans_alloc(65536).unwrap();
    xl.lock_ag(&mut tp, e.agno).unwrap();
    // wrong owner: the rmap record does not match
    let r = Alloc::new(&mut xl, &mut tp).rmap_unmap(e.agno, e.agbno, e.len, 56, 0);
    assert!(matches!(r, Err(LogError::Corrupt(_))), "{:?}", r);
    // a block that is free already
    let free = {
        let mut a = Alloc::new(&mut xl, &mut tp);
        a.free_now(e.agno, e.agbno, e.len).unwrap();
        a.free_now(e.agno, e.agbno, e.len)
    };
    assert!(matches!(free, Err(LogError::Corrupt(_))), "{:?}", free);
    // the transaction is dirty and inconsistent: cancelling it shuts the log down, as it must
    assert!(xl.trans_cancel(tp).is_err());
    assert!(xl.is_shutdown());
}

#[test]
fn intents_and_cancel_items_reach_the_log() {
    let Some(mut xl) = setup() else { return };
    // many extents, then free them: trees shrink (blocks freed -> cancel items), intents with done items
    let mut got = Vec::new();
    let mut tp = xl.trans_alloc(262144).unwrap();
    let mut d = Dfops::new();
    for k in 0..700u64 {
        let e = Alloc::new(&mut xl, &mut tp).alloc_vextent(&mut d, 0, &req(1, 31, k * 10)).unwrap().unwrap();
        got.push((e, k * 10));
    }
    Alloc::new(&mut xl, &mut tp).finish(&mut d).unwrap();
    xl.trans_commit(tp).unwrap();
    let mut tp = xl.trans_alloc(262144).unwrap();
    let mut d = Dfops::new();
    for (e, off) in &got {
        Alloc::new(&mut xl, &mut tp).free_extent(&mut d, *e, Owner::File { ino: 31, off: *off, flags: 0 }).unwrap();
    }
    d.force_after_intents = true;
    Alloc::new(&mut xl, &mut tp).finish(&mut d).unwrap();
    xl.trans_commit(tp).unwrap();
    xl.log_force().unwrap();
    // an intent with no done item would pin the AIL: after the checkpoint holding the done items
    // the AIL holds no intent (the log can be covered and unmounted)
    xl.unmount().unwrap();
}



/// The flag bits against the on-disk format header (a reference only), when it is installed.
#[test]
fn rui_flag_bits_match_the_format_header() {
    assert_eq!((RUI_ATTR_FORK, RUI_BMBT, RUI_UNWRITTEN), (0x8000_0000, 0x4000_0000, 0x2000_0000));
    assert_eq!((RUI_MAP, RUI_UNMAP, RUI_ALLOC, RUI_FREE), (1, 3, 7, 8));
    if let Ok(h) = std::fs::read_to_string("/usr/include/xfs/xfs_log_format.h") {
        let val = |name: &str| -> u32 {
            let l = h.lines().find(|l| l.starts_with(&format!("#define {}", name))).unwrap_or_else(|| panic!("{}", name));
            let rest = l.split_whitespace().skip(2).collect::<Vec<_>>().join(" ").replace(['(', ')', 'U'], "");
            match rest.split_once("<<") {
                Some((x, y)) => x.trim().parse::<u32>().unwrap() << y.trim().parse::<u32>().unwrap(),
                None => rest.trim().parse().unwrap(),
            }
        };
        assert_eq!(val("XFS_RMAP_EXTENT_ATTR_FORK"), RUI_ATTR_FORK);
        assert_eq!(val("XFS_RMAP_EXTENT_BMBT_BLOCK"), RUI_BMBT);
        assert_eq!(val("XFS_RMAP_EXTENT_UNWRITTEN"), RUI_UNWRITTEN);
        assert_eq!(val("XFS_RMAP_EXTENT_MAP"), RUI_MAP);
        assert_eq!(val("XFS_RMAP_EXTENT_UNMAP"), RUI_UNMAP);
        assert_eq!(val("XFS_RMAP_EXTENT_ALLOC"), RUI_ALLOC);
        assert_eq!(val("XFS_RMAP_EXTENT_FREE"), RUI_FREE);
    }
}

