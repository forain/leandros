//! Host tests for the f2fs server's checkpoint-flag module (included verbatim).
#[path = "../../f2fs/src/cpflags.rs"]
pub mod cpflags;
#[path = "../../f2fs/src/lxchain.rs"]
pub mod lxchain;
#[path = "../../f2fs/src/slotmag.rs"]
pub mod slotmag;
#[cfg(test)]
#[path = "../../f2fs/src/errdevs.rs"]
mod errdevs;
#[cfg(test)]
extern crate alloc;
#[cfg(test)]
#[path = "../../f2fs/src/trim_scan.rs"]
mod trim_scan;

#[cfg(test)]
mod trim_tests {
    use super::trim_scan::*;
    use std::collections::BTreeMap;

    const A: Area = Area { main: 1000, segs: 100, bps: 512 };

    #[test]
    fn marked_blocks_are_counted_once() {
        let mut m = BTreeMap::new();
        mark(A, &mut m, 1000 + 500, 20); // over a segment's end
        assert_eq!((m.len(), count(&m)), (2, 20));
        mark(A, &mut m, 1000 + 510, 20);
        assert_eq!(count(&m), 30);
        mark(A, &mut m, 990, 10); // in front of the main area
        assert_eq!(count(&m), 30);
    }
    const ALL: (u64, u64) = (0, u64::MAX);
    const FREE: [u64; 8] = [0; 8];

    fn run(seg: u32, range: (u64, u64), min: u32, take: u32, map: impl FnMut(u32) -> Seg) -> (Option<Next>, Vec<(u32, u32)>, BTreeMap<u32, [u64; 8]>) {
        let (mut runs, mut hold) = (Vec::with_capacity(1024), BTreeMap::new());
        // Something of the batch before: must never survive.
        runs.push((1, 1));
        hold.insert(99, [!0; 8]);
        let n = collect(A, seg, range, min, take, 1024, &mut runs, &mut hold, map);
        (n, runs, hold)
    }

    /// The runs and the held blocks are the same set, and none of them is busy or outside the range.
    fn check(runs: &[(u32, u32)], hold: &BTreeMap<u32, [u64; 8]>, range: (u64, u64), busy: impl Fn(u32, u32) -> bool) {
        let mut named = BTreeMap::new();
        for &(at, n) in runs {
            for b in at..at + n {
                assert!((range.0..range.1).contains(&(b as u64)), "block {b} is outside the range");
                let o = b - A.main as u32;
                assert!(o / 512 < A.segs && !busy(o / 512, o % 512), "block {b} is in use");
                named.entry(o / 512).or_insert([0u64; 8])[(o % 512) as usize / 64] |= 1 << (o % 64);
            }
        }
        assert_eq!(&named, hold);
    }

    #[test]
    fn an_unreadable_map_ends_the_batch_with_nothing() {
        for bad in [0u32, 1, 54, 55, 63] {
            let (n, runs, hold) = run(0, ALL, 1, 64, |s| if s == bad { Seg::Unread } else { Seg::Busy(FREE) });
            assert!(n.is_none() && runs.is_empty() && hold.is_empty(), "segment {bad}");
        }
    }

    #[test]
    fn only_free_blocks_in_the_range_are_named() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = || { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x };
        for round in 0..300u64 {
            let maps: Vec<[u64; 8]> = (0..100).map(|_| core::array::from_fn(|_| match round % 3 { 0 => rnd(), 1 => rnd() & rnd() & rnd(), _ => rnd() | rnd() | rnd() })).collect();
            let lo = rnd() % 60_000;
            let range = (lo, lo + rnd() % 60_000);
            let min = 1 + (rnd() % 20) as u32;
            let busy = |s: u32, b: u32| s % 7 == 3 || maps[s as usize][b as usize / 64] >> (b % 64) & 1 != 0;
            let mut seg = 0;
            loop {
                let (n, runs, hold) = run(seg, range, min, 64, |s| if s % 7 == 3 { Seg::Skip } else { Seg::Busy(maps[s as usize]) });
                check(&runs, &hold, range, busy);
                assert!(runs.iter().all(|r| r.1 >= min) && runs.len() <= 1024);
                let n = n.unwrap();
                if n.end { break; }
                assert!(n.seg > seg);
                seg = n.seg;
            }
        }
    }

    #[test]
    fn neighbours_join_and_the_batch_is_bounded() {
        let (n, runs, hold) = run(2, ALL, 1, 3, |_| Seg::Busy(FREE));
        assert_eq!((runs, hold.len(), n.unwrap().seg), (vec![(1000 + 2 * 512, 3 * 512)], 3, 5));
    }

    #[test]
    fn mark_covers_exactly_the_blocks_of_the_area() {
        let mut m = BTreeMap::new();
        mark(A, &mut m, 1000 + 510, 4);
        assert_eq!(m, BTreeMap::from([(0, [0, 0, 0, 0, 0, 0, 0, 3 << 62]), (1, [3, 0, 0, 0, 0, 0, 0, 0])]));
        mark(A, &mut m, 998, 2); // before the area
        mark(A, &mut m, 1000 + 100 * 512, 9); // behind it
        assert_eq!(m.len(), 2);
    }
}

#[cfg(test)]
mod errdevs_tests {
    use super::errdevs::*;

    #[test]
    fn every_device_id_can_be_marked() {
        for dev in [0, 1, 31, 32, 33, 63, 64, 255, 4095, 4096, 70_000, u32::MAX as usize] {
            let e = ErrDevs::new();
            assert!(!e.has(dev));
            assert!(e.mark(dev), "first mark of {dev}");
            assert!(e.has(dev), "device {dev} keeps writing after an error");
            assert!(!e.mark(dev), "second mark of {dev}");
        }
    }

    #[test]
    fn a_mark_leaves_the_other_devices_alone() {
        let e = ErrDevs::new();
        e.mark(40);
        assert!((0..BITS).all(|d| e.has(d) == (d == 40)));
        assert!(e.has(40 + BITS)); // shares the bit: stops, never the other way round
    }

    #[test]
    fn a_fresh_mount_clears_only_its_own_mark() {
        let e = ErrDevs::new();
        for d in [7, 8, 200] { e.mark(d); }
        e.clear(7, [8usize, 200].into_iter());
        assert!(!e.has(7) && e.has(8) && e.has(200));
        assert!(e.mark(7), "the next error counts as new");
        // A mounted volume whose id shares the bit may be the one with the error.
        e.clear(7, [7 + BITS].into_iter());
        assert!(e.has(7 + BITS));
        e.clear(7, core::iter::empty());
        assert!(!e.has(7 + BITS));
    }
}

#[path = "../../f2fs/src/resv.rs"]
pub mod resv;

#[cfg(test)]
mod resv_tests {
    use super::resv::*;

    fn cp(ver: u64) -> [u8; 4096] {
        let mut b = [0u8; 4096];
        b[..8].copy_from_slice(&ver.to_le_bytes());
        b
    }

    #[test]
    fn mark_round_trip() {
        for n in [0, 1, 256, u32::MAX as u64 + 7] {
            let mut b = cp(9);
            set_mark(&mut b, n);
            assert_eq!(mark(&b), Some(n));
        }
    }

    /// Linux writes the commit block back with a new version and what it loaded in the private area.
    #[test]
    fn linux_carries_the_count_on() {
        let mut b = cp(9);
        assert!(linux_keeps_it(&b), "LeandrOS never wrote this volume");
        b[2048..2056].copy_from_slice(&9u64.to_le_bytes());
        b[2056] = 7; // own signature
        let mut old = b;
        set_mark(&mut b, 5);
        for b in [&mut b, &mut old] { b[..8].copy_from_slice(&12u64.to_le_bytes()); }
        assert!(mark(&b).is_none() && linux_keeps_it(&b), "the last kernel vouched for it");
        assert!(!linux_keeps_it(&old), "a kernel from before the mark");
        b[CP_RESV_CNT] ^= 1;
        assert!(!linux_keeps_it(&b));
    }

    #[test]
    fn slots_and_runs() {
        let mut b = [0u8; 4096];
        b[360..364].fill(0xff);
        b[368..372].fill(0xff);
        b[4072..4096].fill(0xff);
        assert_eq!(new_slots(&b, 360, 4072), 2);
        assert_eq!(new_slots(&b, 364, 368), 0);
        assert_eq!(new_slots(&b, 360, 360), 0);
        let n = |a: &[u64]| a.iter().map(|&a| (a, 1)).collect::<Vec<_>>();
        assert_eq!(run_len(&n(&[10]), 4, 32), 1);
        assert_eq!(run_len(&n(&[10, 11, 16, 22]), 4, 32), 3);
        assert_eq!(run_len(&n(&(0..100).collect::<Vec<_>>()), 4, 32), 32);
        assert_eq!(run_len(&n(&[0, 5, 10, 15, 20, 25, 30, 32]), 4, 32), 7);
    }

    #[test]
    fn same_mark_as_the_image_tools() {
        // scripts/f2fslx.py `mark_resv` for version 9 and 5 reservations.
        let mut b = cp(9);
        set_mark(&mut b, 5);
        assert_eq!(b[CP_RESV_SIG..CP_RESV_SIG + 4], 0x5b06_0130u32.to_le_bytes());
    }

    #[test]
    fn no_mark_from_an_older_kernel() {
        for ver in [0, 1, 77] { assert_eq!(mark(&cp(ver)), None); }
    }

    #[test]
    fn linux_carries_a_stale_mark_over() {
        let mut b = cp(9);
        set_mark(&mut b, 5);
        b[..8].copy_from_slice(&10u64.to_le_bytes());
        assert_eq!(mark(&b), None);
    }

    #[test]
    fn a_changed_count_breaks_the_mark() {
        let mut b = cp(9);
        set_mark(&mut b, 5);
        b[CP_RESV_CNT] = 6;
        assert_eq!(mark(&b), None);
    }

    #[test]
    fn mark_stays_in_the_private_area() {
        let mut b = cp(9);
        set_mark(&mut b, u64::MAX);
        assert!(b[8..2060].iter().chain(&b[2076..]).all(|&x| x == 0));
    }

    #[test]
    fn surplus_range() {
        assert_eq!(surplus(100, 100, 1000), Some(0));
        assert_eq!(surplus(140, 100, 1000), Some(40));
        assert_eq!(surplus(1000, 100, 1000), Some(900));
        assert_eq!(surplus(99, 100, 1000), None);
        assert_eq!(surplus(1001, 100, 1000), None);
        assert_eq!(surplus(u64::MAX, 100, 1000), None);
    }

    #[test]
    fn only_a_vouched_for_surplus_is_a_seed() {
        assert!(seed_ok(Some(40), Some(40)));
        assert!(seed_ok(Some(0), Some(0)));
        // A kernel that left the reservations out: a plausible count, no mark.
        assert!(!seed_ok(Some(0), None));
        // fsck.f2fs changed the block count in place, version kept.
        assert!(!seed_ok(Some(41), Some(40)));
        assert!(!seed_ok(None, Some(40)));
        assert!(!seed_ok(None, None));
    }
}

#[cfg(test)]
mod tests {
    use super::cpflags::*;

    #[test]
    fn constants_match_linux_f2fs_fs_h() {
        assert_eq!(CP_UMOUNT_FLAG, 0x1);
        assert_eq!(CP_FSCK_FLAG, 0x10);
        assert_eq!(CP_ERROR_FLAG, 0x8);
        assert_eq!(CP_CRC_RECOVERY_FLAG, 0x40);
        assert_eq!(CP_NOCRC_RECOVERY_FLAG, 0x200);
        assert_eq!(CP_LARGE_NAT_BITMAP_FLAG, 0x400);
        assert_eq!(CP_QUOTA_NEED_FSCK_FLAG, 0x800);
        assert_eq!(CP_DISABLED_FLAG, 0x1000);
    }

    #[test]
    fn nocrc_is_not_a_layout_problem_or_fsck_request() {
        assert!(!cp_large_nat_bitmap(CP_NOCRC_RECOVERY_FLAG));
        assert!(!cp_needs_fsck(CP_NOCRC_RECOVERY_FLAG | CP_CRC_RECOVERY_FLAG | CP_UMOUNT_FLAG));
    }

    #[test]
    fn large_nat_bitmap_is_layout_not_quota() {
        assert!(cp_large_nat_bitmap(CP_LARGE_NAT_BITMAP_FLAG));
        assert!(!cp_needs_fsck(CP_LARGE_NAT_BITMAP_FLAG));
    }

    #[test]
    fn quota_need_fsck_is_detected() {
        assert!(cp_needs_fsck(CP_QUOTA_NEED_FSCK_FLAG));
        assert!(!cp_large_nat_bitmap(CP_QUOTA_NEED_FSCK_FLAG));
        for f in [CP_FSCK_FLAG, CP_ERROR_FLAG, CP_DISABLED_FLAG] { assert!(cp_needs_fsck(f)); }
    }

    #[test]
    fn own_volume_flags_unchanged() {
        // LeandrOS writes only 0 or UMOUNT (and later 0x40): none ask for fsck or a bitmap layout.
        for f in [0, CP_UMOUNT_FLAG, CP_CRC_RECOVERY_FLAG, CP_CRC_RECOVERY_FLAG | CP_UMOUNT_FLAG] {
            assert!(!cp_needs_fsck(f) && !cp_large_nat_bitmap(f));
        }
    }

    #[test]
    fn chain_stamp_modes() {
        let (ver, crc) = (0x1_0000_0007u64, 0xdead_beefu32);
        assert_eq!(chain_want(ver, None, 0), Some(ver));
        assert_eq!(chain_want(ver, None, CP_CRC_RECOVERY_FLAG), None);
        assert_eq!(chain_want(ver, Some(crc), CP_CRC_RECOVERY_FLAG), Some(ver | (crc as u64) << 32));
        // NOCRC: no crc needed, full ver kept, low 32 bits compared.
        let f = CP_CRC_RECOVERY_FLAG | CP_NOCRC_RECOVERY_FLAG;
        assert_eq!(chain_want(ver, None, f), Some(ver));
    }

    #[test]
    fn chain_match_crc_vs_nocrc() {
        let want = 0xdead_beef_0000_0007u64;
        let crc = CP_CRC_RECOVERY_FLAG;
        assert!(chain_matches(want, want, crc));
        assert!(!chain_matches(want, 0x0000_0000_0000_0007, crc));
        let nocrc = crc | CP_NOCRC_RECOVERY_FLAG;
        assert!(chain_matches(0x1_0000_0007, 0xdead_beef_0000_0007, nocrc));
        assert!(!chain_matches(0x1_0000_0007, 0xdead_beef_0000_0008, nocrc));
        // without the CRC flag it is exact
        assert!(!chain_matches(0x1_0000_0007, 0x0000_0007, 0));
    }

    #[test]
    fn only_fsync_bit_marks_a_chain_node() {
        assert!(node_is_fsync_mark(0x2));
        assert!(node_is_fsync_mark(0x1 | 0x2 | 0x4 | (7 << 3)));
        assert!(!node_is_fsync_mark(0x4));
        assert!(!node_is_fsync_mark(0x1 | 0x4 | (3 << 3)));
        assert!(!node_is_fsync_mark(0));
    }

    #[test]
    fn large_nat_bitmap_detected_with_other_flags() {
        assert!(cp_large_nat_bitmap(CP_LARGE_NAT_BITMAP_FLAG | CP_UMOUNT_FLAG | CP_CRC_RECOVERY_FLAG));
    }

    mod lx {
        use super::super::lxchain::*;

        #[test]
        fn footer_flag_table() {
            assert_eq!(footer_flag(0, true, true), 0x7);   // new inode: COLD|FSYNC|DENT
            assert_eq!(footer_flag(0, true, false), 0x3);  // old inode
            assert_eq!(footer_flag(5, false, true), (5 << 3) | 0x3); // dnode never DENT
            assert_eq!(footer_flag(0x1FFF_FFFF >> 3, false, false) & 7, 3); // xattr-like
        }

        #[test]
        fn indirect_predicate() {
            assert!(lx_ofs_indirect(OFS_IND1) && lx_ofs_indirect(OFS_IND2) && lx_ofs_indirect(OFS_DIND));
            assert!(lx_ofs_indirect(OFS_DIND + 1)); // first node under DIND is an indirect
            assert!(!lx_ofs_indirect(OFS_DIND + 2)); // a dnode under it
            assert!(!lx_ofs_indirect(0) && !lx_ofs_indirect(1) && !lx_ofs_indirect(2));
            assert!(!lx_ofs_indirect(0x1FFF_FFFF)); // xattr node
            assert!(lx_ofs_indirect(OFS_DIND + 1 + (LX_N + 1)));
        }

        #[test]
        fn stamp_layout() {
            let mut b = [0u8; BLOCK];
            b[FT_NID..FT_NID + 4].copy_from_slice(&7u32.to_le_bytes());
            b[FT_INO..FT_INO + 4].copy_from_slice(&9u32.to_le_bytes());
            stamp_copy(&mut b, 0x1122_3344_5566_7788, 0xAABB_CCDD, 0x17);
            assert_eq!(&b[4080..4084], &0x17u32.to_le_bytes());
            assert_eq!(&b[4084..4092], &0x1122_3344_5566_7788u64.to_le_bytes());
            assert_eq!(&b[4092..4096], &0xAABB_CCDDu32.to_le_bytes());
            assert_eq!(&b[4072..4076], &7u32.to_le_bytes());
            assert_eq!(&b[4076..4080], &9u32.to_le_bytes());
        }

        #[test]
        fn head_crc_big_differs_and_validates() {
            let mut cp = [0u8; BLOCK];
            for (i, x) in cp.iter_mut().enumerate().take(CP_CRC_OFF) { *x = (i * 7 + 1) as u8; }
            seal(&mut cp);
            assert_eq!(head_crc(&cp, false), u32::from_le_bytes(cp[CP_CRC_OFF..].try_into().unwrap()));
            assert_ne!(head_crc(&cp, true), head_crc(&cp, false));
            let h = head_block(&cp, true);
            assert!(h[CP_OWN_VER..CP_CRC_OFF].iter().all(|&x| x == 0));
            assert_eq!(linux_crc(&h[..CP_CRC_OFF]), u32::from_le_bytes(h[CP_CRC_OFF..].try_into().unwrap()));
            // zero private area: big and !big agree
            let mut z = cp; z[CP_OWN_VER..CP_CRC_OFF].fill(0); seal(&mut z);
            assert_eq!(head_crc(&z, true), head_crc(&z, false));
        }
    }
}

/// Host tests of the open-slot magazine (lane f2fsmag): the state machine, the cap, the port guard, and a threaded
/// model of the kernel's locked claim / lock-free close / unmount-reset protocol.
#[cfg(test)]
mod slotmag_tests {
    use super::slotmag::*;
    use std::sync::atomic::{AtomicU32, AtomicU8, Ordering::*};
    use std::sync::{Arc, Mutex};

    struct Cell { st: AtomicU8, ino: AtomicU32 }
    fn cells(n: usize) -> Vec<Cell> { (0..n).map(|_| Cell { st: AtomicU8::new(ST_NONE), ino: AtomicU32::new(0) }).collect() }

    #[test]
    fn full_cycle() {
        let c = &cells(1)[0];
        let mut g = Mag::new();
        g.reset(7);
        assert!(park(&c.st, &c.ino) && g.park(7, 0));
        assert_eq!((g.len(), g.parked()), (1, 1));
        assert_eq!(g.peek(), Some(0));
        assert!(g.remove(0) && take(&c.st));
        assert!(publish(&c.st, &c.ino, 42));
        assert_eq!(c.st.load(SeqCst), ST_OWNED);
        assert_eq!(release(&c.st, &c.ino), Some(42));
        assert!(give_back(&c.st) && g.give_back(7, 0));
        assert_eq!((g.len(), g.parked(), c.st.load(SeqCst)), (1, 1, ST_IN_MAG));
    }

    #[test]
    fn double_close_and_double_park_fail() {
        let c = &cells(1)[0];
        let mut g = Mag::new();
        g.reset(1);
        assert!(park(&c.st, &c.ino));
        assert!(!park(&c.st, &c.ino), "park of an IN_MAG slot");
        assert!(g.park(1, 0) && take(&c.st) && g.remove(0));
        assert!(publish(&c.st, &c.ino, 5));
        assert!(!publish(&c.st, &c.ino, 6), "publish of an OWNED slot");
        assert_eq!(release(&c.st, &c.ino), Some(5));
        assert_eq!(release(&c.st, &c.ino), None, "second close");
        assert!(!take(&c.st), "take of a TRANSIT slot");
        assert!(give_back(&c.st));
        assert!(!give_back(&c.st), "second give_back");
        assert_eq!(release(&c.st, &c.ino), None, "close of an IN_MAG slot");
    }

    #[test]
    fn cap_bounds_parks_and_a_push_never_overflows() {
        let mut g = Mag::new();
        g.reset(3);
        for s in 0..PARKED_MAX as u16 { assert!(g.park(3, s)); }
        assert!(!g.can_park() && !g.park(3, 999));
        // pop all, give them back: capacity equals the cap, so no push fails
        let mut held = vec![];
        while let Some(s) = g.pop() { held.push(s); }
        assert_eq!((g.len(), g.parked()), (0, PARKED_MAX));
        for s in held { assert!(g.give_back(3, s)); }
        assert_eq!(g.len(), PARKED_MAX);
        assert!(!g.give_back(3, 1), "more pushes than parked slots");
    }

    #[test]
    fn convert_frees_the_parked_count() {
        let c = &cells(1)[0];
        let mut g = Mag::new();
        g.reset(2);
        assert!(park(&c.st, &c.ino) && g.park(2, 0));
        assert!(g.remove(0) && take(&c.st) && unpark(&c.st, &c.ino));
        g.forget_one();
        assert_eq!((g.len(), g.parked(), c.st.load(SeqCst)), (0, 0, ST_NONE));
        assert!(g.can_park());
    }

    #[test]
    fn port_guard_after_unmount_and_remount() {
        let mut g = Mag::new();
        g.reset(10);
        assert!(g.park(10, 1));
        g.reset(0); // unmount
        assert!(!g.give_back(10, 1) && !g.park(10, 2), "stale port after unmount");
        g.reset(11); // remount at the same index, new port
        assert!(!g.give_back(10, 1), "a close that resolved the old port cannot push into the new mount");
        assert_eq!((g.len(), g.parked()), (0, 0));
        assert!(g.park(11, 1));
    }

    #[test]
    fn remove_finds_a_slot_under_a_newer_push() {
        let mut g = Mag::new();
        g.reset(1);
        for s in [4u16, 5, 6] { assert!(g.park(1, s)); }
        assert_eq!(g.peek(), Some(6));
        assert!(g.remove(5));
        assert_eq!(g.len(), 2);
        assert!(!g.remove(5));
        assert!(g.listed().contains(&4) && g.listed().contains(&6));
    }

    /// Model of the kernel protocol. `lock` plays both F2FS_MOUNTS (claims and refills) and the magazine spinlock
    /// (closes); holders[s] counts the open files that believe they own slot s and must never exceed 1.
    #[test]
    fn threaded_claim_close_unmount_model() {
        const N: usize = 96;
        struct World { cells: Vec<Cell>, mag: Mutex<Mag>, holders: Vec<AtomicU32>, bad: AtomicU32, port: AtomicU32 }
        let w = Arc::new(World {
            cells: cells(N), mag: Mutex::new(Mag::new()),
            holders: (0..N).map(|_| AtomicU32::new(0)).collect(), bad: AtomicU32::new(0), port: AtomicU32::new(1),
        });
        w.mag.lock().unwrap().reset(1);
        let mounts_lock = Arc::new(Mutex::new(())); // F2FS_MOUNTS
        let stop = Arc::new(AtomicU32::new(0));
        let mut ts = vec![];
        for t in 0..4u32 {
            let (w, ml, stop) = (w.clone(), mounts_lock.clone(), stop.clone());
            ts.push(std::thread::spawn(move || {
                let mut mine: Vec<(usize, u32)> = vec![]; // (slot, port it was opened on)
                let mut x = 0x9e3779b9u32 ^ t;
                let mut ops = 0u64;
                while stop.load(Relaxed) == 0 {
                    ops += 1;
                    x ^= x << 13; x ^= x >> 17; x ^= x << 5;
                    match x % 5 {
                        0 | 1 => { // locked open: refill when short, claim the peeked slot
                            let _g = ml.lock().unwrap();
                            let port = w.port.load(SeqCst);
                            let mut m = w.mag.lock().unwrap();
                            if m.port != port { continue; }
                            if m.len() < REFILL_LOW && m.can_park() {
                                let mut want = REFILL_BATCH.min(PARKED_MAX - m.parked());
                                for s in 0..N {
                                    if want == 0 { break; }
                                    if w.cells[s].st.load(SeqCst) != ST_NONE { continue; }
                                    if park(&w.cells[s].st, &w.cells[s].ino) && m.park(port, s as u16) { want -= 1; }
                                }
                            }
                            if let Some(s) = m.peek() {
                                let s = s as usize;
                                if m.remove(s as u16) && take(&w.cells[s].st) {
                                    drop(m);
                                    if publish(&w.cells[s].st, &w.cells[s].ino, 100 + s as u32) {
                                        if w.holders[s].fetch_add(1, SeqCst) != 0 { w.bad.fetch_add(1, SeqCst); }
                                        mine.push((s, port));
                                    }
                                }
                            }
                        }
                        _ if !mine.is_empty() => { // lock-free close
                            let i = (x as usize >> 8) % mine.len();
                            let (s, port) = mine.swap_remove(i);
                            let mut m = w.mag.lock().unwrap();
                            if m.port != port { continue; } // the mount went away (and maybe came back)
                            if release(&w.cells[s].st, &w.cells[s].ino).is_some() {
                                w.holders[s].fetch_sub(1, SeqCst);
                                if !(give_back(&w.cells[s].st) && m.give_back(port, s as u16)) { w.bad.fetch_add(1, SeqCst); }
                            }
                        }
                        _ => {}
                    }
                }
                ops
            }));
        }
        // the "unmount/mount" thread: reset all tables under both locks, new port
        let unm = {
            let (w, ml, stop) = (w.clone(), mounts_lock.clone(), stop.clone());
            std::thread::spawn(move || {
                for round in 0..200u32 {
                    std::thread::sleep(std::time::Duration::from_micros(300));
                    let _g = ml.lock().unwrap();
                    w.port.store(0, SeqCst);
                    let mut m = w.mag.lock().unwrap();
                    m.reset(0);
                    for (s, c) in w.cells.iter().enumerate() { reset(&c.st, &c.ino); w.holders[s].store(0, SeqCst); }
                    let p = 2 + round;
                    m.reset(p);
                    w.port.store(p, SeqCst);
                }
                stop.store(1, SeqCst);
            })
        };
        unm.join().unwrap();
        let total: u64 = ts.into_iter().map(|t| t.join().unwrap()).sum();
        assert!(total > 1000);
        assert_eq!(w.bad.load(SeqCst), 0, "a slot was owned twice or a push failed");
        let m = w.mag.lock().unwrap();
        assert!(m.len() <= m.parked() && m.parked() <= PARKED_MAX);
    }
}
