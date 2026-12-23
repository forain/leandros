use kvm::s2::*;
use std::cell::RefCell;
use std::rc::Rc;

const BASE: u64 = 0x8000_0000;
const FRAMES: usize = 4096;

#[derive(Default)]
struct Pool { mem: Vec<u64>, used: Vec<bool> }

#[derive(Clone)]
struct VecAlloc(Rc<RefCell<Pool>>);

impl VecAlloc {
    fn new() -> Self {
        let p = Pool { mem: vec![0u64; FRAMES * 512], used: vec![false; FRAMES] };
        VecAlloc(Rc::new(RefCell::new(p)))
    }
    fn live(&self) -> usize { self.0.borrow().used.iter().filter(|u| **u).count() }
}

impl FrameAlloc for VecAlloc {
    fn alloc_zeroed(&mut self) -> Option<(u64, *mut u64)> { self.alloc_zeroed_pages(1) }
    fn free(&mut self, pa: u64) { self.free_pages(pa, 1) }
    fn ptr(&self, pa: u64) -> *mut u64 {
        let idx = ((pa - BASE) / 4096) as usize;
        let mut p = self.0.borrow_mut();
        unsafe { p.mem.as_mut_ptr().add(idx * 512) }
    }
    fn alloc_zeroed_pages(&mut self, n: usize) -> Option<(u64, *mut u64)> {
        let mut p = self.0.borrow_mut();
        let mut i = 0;
        while i + n <= FRAMES {
            if p.used[i..i + n].iter().all(|u| !*u) {
                for u in &mut p.used[i..i + n] { *u = true; }
                for w in &mut p.mem[i * 512..(i + n) * 512] { *w = 0; }
                let ptr = unsafe { p.mem.as_mut_ptr().add(i * 512) };
                return Some((BASE + i as u64 * 4096, ptr));
            }
            i += n; // keeps n-alignment
        }
        None
    }
    fn free_pages(&mut self, pa: u64, n: usize) {
        let idx = ((pa - BASE) / 4096) as usize;
        let mut p = self.0.borrow_mut();
        for u in &mut p.used[idx..idx + n] { assert!(*u, "double free"); *u = false; }
    }
}

fn mk_with<F: PteFormat>(a: VecAlloc, bits: u32) -> Stage2<VecAlloc, F> {
    Stage2::new(a, bits).ok().unwrap()
}

fn mk(bits: u32) -> (Stage2<VecAlloc>, VecAlloc) {
    let a = VecAlloc::new();
    (mk_with(a.clone(), bits), a)
}

#[test]
fn geometry_roots() {
    let g = |b| Geometry::new(b).unwrap();
    assert_eq!((g(32).start_level, g(32).root_pages, g(32).sl0()), (2, 4, 0));
    assert_eq!((g(34).start_level, g(34).root_pages), (2, 16));
    assert_eq!((g(35).start_level, g(35).root_pages, g(35).sl0()), (1, 1, 1));
    assert_eq!((g(39).start_level, g(39).root_pages), (1, 1));
    assert_eq!((g(40).start_level, g(40).root_pages), (1, 2));
    assert_eq!((g(43).start_level, g(43).root_pages), (1, 16));
    assert_eq!((g(44).start_level, g(44).root_pages, g(44).sl0()), (0, 1, 2));
    assert_eq!((g(48).start_level, g(48).root_pages), (0, 1));
    assert_eq!(Geometry::new(31), Err(S2Err::BadIpaBits));
    assert_eq!(Geometry::new(49), Err(S2Err::BadIpaBits));
}

#[test]
fn vtcr_40bit() {
    let (s, _) = mk(40);
    let v = s.vtcr(2); // PARange 40 bits
    assert_eq!(v & 0x3f, 24); // T0SZ
    assert_eq!((v >> 6) & 3, 1); // SL0 = level 1
    assert_eq!((v >> 8) & 3, 1);
    assert_eq!((v >> 10) & 3, 1);
    assert_eq!((v >> 12) & 3, 3);
    assert_eq!((v >> 14) & 3, 0);
    assert_eq!((v >> 16) & 7, 2);
    assert_eq!((v >> 19) & 1, 0);
    assert_eq!(v >> 31 & 1, 1);
    assert_eq!(s.vtcr_with(2, true) >> 19 & 1, 1);
}

#[test]
fn root_alignment_and_vttbr() {
    let (s, _) = mk(40);
    assert_eq!(s.vttbr_baddr() % 8192, 0);
    assert_eq!(s.vttbr(0x1234) >> 48, 0x1234);
    assert_eq!(s.vttbr(7) & 0xFFFF_FFFF_FFFF, s.vttbr_baddr());
}

#[test]
fn descriptor_bits_normal() {
    let (mut s, _) = mk(40);
    s.map(0x4000_0000, 0x9000_1000, Perm::RW, Attr::Normal).unwrap();
    let d = s.walk_desc(0x4000_0000).unwrap();
    assert_eq!(d & 3, 3);
    assert_eq!((d >> 2) & 0xF, 0b1111);
    assert_eq!((d >> 6) & 3, 3);
    assert_eq!((d >> 8) & 3, 3);
    assert_eq!((d >> 10) & 1, 1);
    assert_eq!(d & DESC_XN, DESC_XN);
    assert_eq!(d & 0x0000_FFFF_FFFF_F000, 0x9000_1000);
    assert_eq!(s.walk(0x4000_0123), Some((0x9000_1123, Perm::RW)));
}

#[test]
fn descriptor_bits_device_ro_exec() {
    let (mut s, _) = mk(40);
    s.map(0x0900_0000, 0x0900_0000, Perm::RW, Attr::Device).unwrap();
    let d = s.walk_desc(0x0900_0000).unwrap();
    assert_eq!((d >> 2) & 0xF, 0b0001);
    assert_eq!((d >> 8) & 3, 0);
    s.map(0x5000_0000, 0xA000_0000, Perm::RO, Attr::Normal).unwrap();
    assert_eq!(s.walk(0x5000_0000).unwrap().1, Perm::RO);
    s.map(0x5000_1000, 0xA000_1000, Perm::RX, Attr::Normal).unwrap();
    let d = s.walk_desc(0x5000_1000).unwrap();
    assert_eq!(d & DESC_XN, 0);
    assert_eq!((d >> 6) & 3, 1);
    s.map(0x5000_2000, 0xA000_2000, Perm::RWX, Attr::Normal).unwrap();
    assert_eq!(s.walk(0x5000_2000).unwrap().1, Perm::RWX);
}

#[test]
fn concatenated_root_second_half() {
    // 40-bit: IPAs >= 2^39 land in the second concatenated root page.
    let (mut s, _) = mk(40);
    s.map(1 << 39, 0x8000_0000, Perm::RW, Attr::Normal).unwrap();
    assert_eq!(s.walk(1 << 39).unwrap().0, 0x8000_0000);
    assert_eq!(s.walk(0), None);
}

macro_rules! shared_s2_tests {
    ($m:ident, $fmt:ty, $roots:expr, $tables:expr, $swwp:expr) => {
        mod $m {
            use super::*;
            type F = $fmt;
            fn mk(bits: u32) -> (Stage2<VecAlloc, F>, VecAlloc) {
                let a = VecAlloc::new();
                (mk_with::<F>(a.clone(), bits), a)
            }
            #[test]
            fn map_errors() {
                let (mut s, _) = mk(40);
                let w = Perm { read: false, write: true, exec: false };
                assert_eq!(s.map(0x1001, 0x2000, Perm::RW, Attr::Normal), Err(S2Err::Unaligned));
                assert_eq!(s.map(0x1000, 0x2001, Perm::RW, Attr::Normal), Err(S2Err::Unaligned));
                assert_eq!(s.map(1 << 40, 0x2000, Perm::RW, Attr::Normal), Err(S2Err::IpaRange));
                assert_eq!(s.map(0x1000, 1u64 << F::PA_BITS, Perm::RW, Attr::Normal), Err(S2Err::PaRange));
                assert_eq!(s.map(0x1000, 0x2000, w, Attr::Normal), Err(S2Err::BadPerm));
                assert_eq!(s.map(0x1000, 0x2000, Perm::RWX, Attr::Device), Err(S2Err::BadPerm));
                s.map(0x1000, 0x2000, Perm::RW, Attr::Normal).unwrap();
                assert_eq!(s.map(0x1000, 0x3000, Perm::RW, Attr::Normal), Err(S2Err::Exists));
                // same pa: permission update
                s.map(0x1000, 0x2000, Perm::RO, Attr::Normal).unwrap();
                assert_eq!(s.walk(0x1000).unwrap().1, Perm::RO);
                assert_eq!(s.leaf_count(), 1);
            }

            #[test]
            fn roots_32_40_44_48_bit() {
                for (bits, top) in [(32u32, (1u64 << 32) - 4096), (40, (1 << 40) - 4096),
                                    (44, (1 << 44) - 4096), (48, (1 << 48) - 4096)] {
                    let (mut s, _) = mk(bits);
                    s.map(0, 0x8000_0000, Perm::RW, Attr::Normal).unwrap();
                    s.map(top, 0x8000_1000, Perm::RW, Attr::Normal).unwrap();
                    s.map(top / 2 & !0xFFF, 0x8000_2000, Perm::RX, Attr::Normal).unwrap();
                    assert_eq!(s.walk(0).unwrap().0, 0x8000_0000, "{bits}");
                    assert_eq!(s.walk(top).unwrap().0, 0x8000_1000, "{bits}");
                    assert_eq!(s.walk(top / 2 & !0xFFF).unwrap().1, Perm::RX, "{bits}");
                    assert_eq!(s.walk(0x1000), None);
                    assert_eq!(s.map(1u64 << bits, 0x8000_0000, Perm::RW, Attr::Normal), Err(S2Err::IpaRange));
                    assert_eq!(s.walk(1u64 << bits), None);
                }
            }

            #[test]
            fn unmap_reports_and_frees_tables() {
                let (mut s, a) = mk(40);
                let base_live = a.live(); // root pages
                assert_eq!(base_live, $roots);
                for i in 0..8u64 { s.map(0x4000_0000 + i * 4096, 0x9000_0000 + i * 4096, Perm::RW, Attr::Normal).unwrap(); }
                assert_eq!(a.live(), base_live + $tables); // intermediate tables below the root
                let mut got = vec![];
                let n = s.unmap(0x4000_0000, 8 * 4096, |pa| got.push(pa));
                assert_eq!(n, 8);
                got.sort();
                assert_eq!(got, (0..8).map(|i| 0x9000_0000 + i * 4096).collect::<Vec<_>>());
                assert_eq!(a.live(), base_live, "empty tables freed");
                assert_eq!(s.leaf_count(), 0);
                assert_eq!(s.walk(0x4000_0000), None);
            }

            #[test]
            fn empty_tables_stay_until_they_are_freed() {
                let (mut s, a) = mk(40);
                for i in 0..3u64 { s.map(0x4000_0000 + i * 0x20_0000, 0x9000_0000, Perm::RW, Attr::Normal).unwrap(); }
                let live = a.live();
                let (n, t) = s.unmap_keep(0, 1 << 40, |_| ());
                assert_eq!(n, 3);
                assert!(!t.is_empty());
                assert_eq!(a.live(), live, "a CPU may still walk them");
                // The next user of the tree does not get in the way.
                s.map(0x4000_0000, 0x9000_0000, Perm::RW, Attr::Normal).unwrap();
                s.free_tables(t);
                assert_eq!(a.live(), $roots + $tables);
                assert!(s.unmap_keep(0x8000_0000, 4096, |_| panic!()).1.is_empty());
                assert_eq!(s.walk(0x4000_0000), Some((0x9000_0000, Perm::RW)));
            }

            #[test]
            fn unmap_partial_keeps_neighbours() {
                let (mut s, a) = mk(40);
                for i in 0..4u64 { s.map(0x4000_0000 + i * 4096, 0x9000_0000 + i * 4096, Perm::RW, Attr::Normal).unwrap(); }
                let live = a.live();
                let mut got = vec![];
                assert_eq!(s.unmap(0x4000_1000, 2 * 4096, |pa| got.push(pa)), 2);
                assert_eq!(got.len(), 2);
                assert!(s.walk(0x4000_0000).is_some() && s.walk(0x4000_3000).is_some());
                assert!(s.walk(0x4000_1000).is_none() && s.walk(0x4000_2000).is_none());
                assert_eq!(a.live(), live, "tables still in use");
                // unmapping holes is a no-op
                assert_eq!(s.unmap(0x4000_1000, 2 * 4096, |_| panic!()), 0);
                assert_eq!(s.leaf_count(), 2);
            }

            #[test]
            fn unmap_huge_sparse_range_is_fast_and_clamped() {
                let (mut s, _) = mk(48);
                s.map(0x10_0000_0000, 0x8000_0000, Perm::RW, Attr::Normal).unwrap();
                s.map((1 << 48) - 4096, 0x8000_1000, Perm::RW, Attr::Normal).unwrap();
                let mut n = 0;
                assert_eq!(s.unmap(0, u64::MAX, |_| n += 1), 2);
                assert_eq!(n, 2);
                assert_eq!(s.leaf_count(), 0);
            }

            #[test]
            fn unmap_zero_len_and_unaligned() {
                let (mut s, _) = mk(40);
                s.map(0x1000, 0x8000_0000, Perm::RW, Attr::Normal).unwrap();
                assert_eq!(s.unmap(0x1000, 0, |_| panic!()), 0);
                assert_eq!(s.unmap(0x1001, 4096, |_| panic!()), 0);
                // unaligned length rounds up
                assert_eq!(s.unmap(0x1000, 1, |_| ()), 1);
            }

            #[test]
            fn protect_grants_exec_lazily() {
                let (mut s, _) = mk(40);
                s.map(0x4000_0000, 0x9000_0000, Perm::RW, Attr::Normal).unwrap();
                assert!(s.protect(0x4000_0000, Perm::RX));
                assert_eq!(s.walk(0x4000_0000).unwrap().1, Perm::RX);
                assert!(!s.protect(0x4000_1000, Perm::RX), "unmapped");
                s.map(0x0900_0000, 0x0900_0000, Perm::RW, Attr::Device).unwrap();
                assert!(!s.protect(0x0900_0000, Perm::RX), "no exec on device");
                assert!(!s.protect(0x4000_0000, Perm { read: false, write: true, exec: false }));
            }

            #[test]
            fn drop_frees_everything() {
                let a = VecAlloc::new();
                {
                    let mut s = mk_with::<F>(a.clone(), 44);
                    for i in 0..1000u64 { s.map(i * 0x20_0000, 0x8000_0000, Perm::RW, Attr::Normal).unwrap(); }
                    assert!(a.live() > 1000);
                }
                assert_eq!(a.live(), 0);
            }

            #[test]
            fn unmap_all_unpins() {
                let (mut s, a) = mk(40);
                for i in 0..600u64 { s.map(i * 4096, 0x8000_0000 + i * 4096, Perm::RW, Attr::Normal).unwrap(); }
                let mut n = 0;
                assert_eq!(s.unmap_all(|_| n += 1), 600);
                assert_eq!(n, 600);
                assert_eq!(a.live(), $roots);
            }

            #[test]
            fn nomem_is_reported_and_leaves_state_usable() {
                let a = VecAlloc::new();
                let mut s = mk_with::<F>(a.clone(), 40);
                // exhaust
                let mut hog = a.clone();
                while hog.alloc_zeroed().is_some() {}
                assert_eq!(s.map(0x4000_0000, 0x9000_0000, Perm::RW, Attr::Normal), Err(S2Err::NoMem));
                assert_eq!(s.walk(0x4000_0000), None);
            }

            #[test]
            fn leaves_lists_the_mapped_pages_in_steps() {
                let mut s = mk(40).0;
                let pages = [0x401f_f000u64, 0x4020_0000, 0x4020_1000, 0x8000_0000, 0x10_0000_0000];
                for (i, ipa) in pages.iter().enumerate() { s.map(*ipa, BASE + 0x10000 + i as u64 * 4096, Perm::RW, Attr::Normal).unwrap(); }
                let list = |from: u64, end: u64| {
                    let (mut at, mut got, mut buf) = (from, Vec::new(), [0u64; 2]);
                    while at < end { let (n, next) = s.leaves(at, end, &mut buf); assert!(next > at); got.extend_from_slice(&buf[..n]); at = next; }
                    got.iter().map(|pa| (pa - BASE - 0x10000) / 4096).collect::<Vec<_>>()
                };
                assert_eq!(list(0, 1 << 40), [0, 1, 2, 3, 4]);
                assert_eq!(list(0x4020_0000, 0x4020_1000), [1]);
                assert_eq!(list(0x4020_1000, 0x10_0000_0000), [2, 3]);
                assert_eq!(list(0x4020_2000, 0x8000_0000), []);
            }

            #[test]
            fn write_protect_range_downgrades_only_writable() {
                let mut s = mk(40).0;
                s.map(0x4000_0000, BASE + 0x10000, Perm::RW, Attr::Normal).unwrap();
                s.map(0x4000_1000, BASE + 0x11000, Perm::RO, Attr::Normal).unwrap();
                s.map(0x4000_2000, BASE + 0x12000, Perm::RWX, Attr::Normal).unwrap();
                assert_eq!(s.write_protect_range(0x4000_0000, 0x4000), 2);
                assert_eq!(s.walk(0x4000_0000).unwrap().1, Perm::RO);
                assert_eq!(s.walk(0x4000_2000).unwrap().1, Perm::RX);
                assert_eq!(s.write_protect_range(0x4000_0000, 0x4000), 0);
            }

            #[test]
            fn write_protect_tags_and_relax_restores_in_place() {
                let mut s = mk(40).0;
                s.map(0x4000_0000, BASE + 0x10000, Perm::RW, Attr::Normal).unwrap();
                s.map(0x4000_1000, BASE + 0x11000, Perm::RO, Attr::Normal).unwrap();
                assert_eq!(s.write_protect_range(0x4000_0000, 0x2000), 1);
                assert_ne!(s.walk_desc(0x4000_0000).unwrap() & $swwp, 0);
                assert_eq!(s.walk_desc(0x4000_1000).unwrap() & $swwp, 0, "a read-only leaf is not tagged");
                // never writable: no in-place upgrade (the frame may be CoW-shared)
                assert!(!s.relax_write(0x4000_1000));
                assert!(!s.relax_write(0x5000_0000), "unmapped");
                let pa = s.walk(0x4000_0000).unwrap().0;
                assert!(s.relax_write(0x4000_0000));
                assert_eq!(s.walk(0x4000_0000).unwrap(), (pa, Perm::RW), "same frame, writable again");
                assert_eq!(s.walk_desc(0x4000_0000).unwrap() & $swwp, 0);
                assert!(!s.relax_write(0x4000_0000), "tag is consumed");
                // protect() granting write also drops the tag
                s.write_protect_range(0x4000_0000, 0x1000);
                assert!(s.protect(0x4000_0000, Perm::RW));
                assert_eq!(s.walk_desc(0x4000_0000).unwrap() & $swwp, 0);
            }

            #[test]
            fn write_protect_range_walks_sparse_ranges_and_edges() {
                let mut s = mk(40).0;
                // pages around a 2 MiB table boundary and one far away
                for ipa in [0x401f_f000u64, 0x4020_0000, 0x4020_1000, 0x8000_0000, 0x10_0000_0000] {
                    s.map(ipa, BASE + 0x10000, Perm::RW, Attr::Normal).unwrap();
                }
                // a range that starts and ends mid-table covers exactly the pages inside it
                assert_eq!(s.write_protect_range(0x4020_0000, 0x1000), 1);
                assert_eq!(s.walk(0x401f_f000).unwrap().1, Perm::RW);
                assert_eq!(s.walk(0x4020_0000).unwrap().1, Perm::RO);
                assert_eq!(s.walk(0x4020_1000).unwrap().1, Perm::RW);
                // an unaligned start rounds down to its page
                assert_eq!(s.write_protect_range(0x4020_1800, 1), 1);
                // a huge range hits the rest, clamped to the IPA space, skipping empty subtrees
                assert_eq!(s.write_protect_range(0, u64::MAX), 3);
                assert_eq!(s.write_protect_range(0, u64::MAX), 0);
                assert_eq!(s.write_protect_range(0x4000_0000, 0), 0);
            }

        }
    };
}

shared_s2_tests!(arm64, Arm64S2, 2, 2, DESC_SW_WP);
shared_s2_tests!(npt4, Npt4, 1, 3, NPT_SW_WP);

mod npt_only {
    use super::*;

    fn mkn(bits: u32) -> (Stage2<VecAlloc, Npt4>, VecAlloc) {
        let a = VecAlloc::new();
        (mk_with::<Npt4>(a.clone(), bits), a)
    }

    #[test]
    fn geometry_is_always_four_levels_one_root() {
        for b in [32u32, 36, 39, 40, 47, 48] {
            let g = Npt4::geometry(b).unwrap();
            assert_eq!((g.start_level, g.root_pages), (0, 1), "{b}");
        }
        assert_eq!(Npt4::geometry(31), Err(S2Err::BadIpaBits));
        assert_eq!(Npt4::geometry(49), Err(S2Err::BadIpaBits), "48-bit GPA cap");
        assert!(Stage2::<VecAlloc, Npt4>::new(VecAlloc::new(), 52).is_err());
    }

    #[test]
    fn gpa_cap_48_bits() {
        let (mut s, _) = mkn(48);
        assert_eq!(s.map(1 << 48, 0x8000_0000, Perm::RW, Attr::Normal), Err(S2Err::IpaRange));
        s.map((1 << 48) - 4096, 0x8000_0000, Perm::RW, Attr::Normal).unwrap();
        assert_eq!(s.walk(1 << 48), None);
        assert!(s.walk((1 << 48) - 4096).is_some());
        // a 52-bit host PA is a valid NPT target, 53 bits is not
        s.map(0, (1 << 52) - 4096, Perm::RW, Attr::Normal).unwrap();
        assert_eq!(s.map(0x1000, 1 << 52, Perm::RW, Attr::Normal), Err(S2Err::PaRange));
    }

    #[test]
    fn entry_bits_follow_the_apm() {
        let (mut s, _) = mkn(40);
        // RW, no exec: P|RW|US|A, NX, write-back
        s.map(0x4000_0000, 0x9000_1000, Perm::RW, Attr::Normal).unwrap();
        let d = s.walk_desc(0x4000_0000).unwrap();
        assert_eq!(d & 0xFFF, NPT_P | NPT_RW | NPT_US | NPT_A);
        assert_eq!(d >> 63, 1, "NX");
        assert_eq!(d & 0x000F_FFFF_FFFF_F000, 0x9000_1000);
        assert_eq!(s.walk(0x4000_0123), Some((0x9000_1123, Perm::RW)));
        // read-only exec
        s.map(0x4000_1000, 0x9000_2000, Perm::RX, Attr::Normal).unwrap();
        let d = s.walk_desc(0x4000_1000).unwrap();
        assert_eq!(d & NPT_RW, 0);
        assert_eq!(d >> 63, 0);
        assert_eq!(s.walk(0x4000_1000).unwrap().1, Perm::RX);
        // device: uncached
        s.map(0x0900_0000, 0x0900_0000, Perm::RW, Attr::Device).unwrap();
        let d = s.walk_desc(0x0900_0000).unwrap();
        assert_eq!(d & (NPT_PWT | NPT_PCD), NPT_PWT | NPT_PCD);
        assert!(!s.protect(0x0900_0000, Perm::RX));
        // every table entry on the path is fully permissive: P|RW|US and no NX
        let root = s.root_pa();
        assert_eq!(root % 4096, 0);
        let p = s.allocator().ptr(root);
        let e = unsafe { p.add(0).read() };
        assert_eq!(e & 0xFFF & !NPT_A, NPT_P | NPT_RW | NPT_US);
        assert_eq!(e >> 63, 0);
    }

    #[test]
    fn blocks() {
        let (mut s, a) = mkn(40);
        let live = a.live();
        let (ipa, pa) = (0x4020_0000u64, 0x9000_0000u64);
        assert_eq!(s.map_block(ipa + 4096, pa, Perm::RW), Err(S2Err::Unaligned));
        assert_eq!(s.map_block(ipa, pa + 4096, Perm::RW), Err(S2Err::Unaligned));
        assert_eq!(s.map_block(1 << 40, pa, Perm::RW), Err(S2Err::IpaRange));
        assert!(s.block_free(ipa + 0x5123) && !s.block_free(1 << 40));
        s.map_block(ipa, pa, Perm::RW).unwrap();
        assert!(!s.block_free(ipa) && !s.block_free(ipa + BLOCK_SIZE - 1) && s.block_free(ipa + BLOCK_SIZE) && s.block_free(ipa - 1));
        assert_eq!(a.live(), live + 2, "no table of pages");
        assert_eq!(s.leaf_count(), BLOCK_PAGES);
        assert_eq!(s.walk(ipa + 0x12_3456), Some((pa + 0x12_3456, Perm::RW)));
        assert_eq!((s.walk(ipa - 1), s.walk(ipa + BLOCK_SIZE)), (None, None));
        assert_eq!(s.walk_desc(ipa).unwrap(), pa | NPT_P | NPT_RW | NPT_US | NPT_A | NPT_PS | NPT_NX);
        // Neither a page nor another block replaces it.
        assert_eq!(s.map(ipa + 0x3000, pa + 0x3000, Perm::RW, Attr::Normal), Err(S2Err::Exists));
        assert_eq!(s.map_block(ipa, pa, Perm::RW), Err(S2Err::Exists));
        let mut buf = [0u64; 4];
        assert_eq!(s.leaves(ipa + 0x1f_e000, 1 << 40, &mut buf).0, 2);
        assert_eq!(buf[..2], [pa + 0x1f_e000, pa + 0x1f_f000]);
        // The dirty log: one page of the range protects the block, and no page of it gets the right back alone.
        assert!(s.protect(ipa, Perm { read: true, write: true, exec: true }));
        assert_eq!(s.write_protect_range(ipa + 0x5000, 4096), 1);
        assert_eq!(s.walk(ipa).unwrap().1, Perm::RX);
        assert!(!s.relax_write(ipa + 0x5000));
        assert!(!s.protect(ipa + 0x5000, Perm::RW));
        assert!(s.protect(ipa + 0x5000, Perm::RO));
        // An unmap of one page takes all of it.
        let mut got = vec![];
        assert_eq!(s.unmap(ipa + 0x5000, 4096, |pa| got.push(pa)), BLOCK_PAGES);
        assert_eq!(got, [pa | BLOCK_TAG]);
        assert_eq!((s.leaf_count(), a.live()), (0, live));
        // Pages in the range: no block until they are gone.
        s.map(ipa + 0x7000, pa, Perm::RW, Attr::Normal).unwrap();
        assert!(!s.block_free(ipa));
        assert_eq!(s.map_block(ipa, pa, Perm::RW), Err(S2Err::Exists));
        s.unmap(ipa + 0x7000, 4096, |_| ());
        assert!(s.block_free(ipa));
        s.map_block(ipa, pa, Perm::RW).unwrap();
        assert_eq!(s.unmap_all(|_| ()), BLOCK_PAGES);
        assert_eq!(a.live(), live);
        // AArch64 has none.
        assert_eq!(mk(40).0.map_block(ipa, pa, Perm::RW), Err(S2Err::BadPerm));
    }

    #[test]
    fn read_only_slot_mapping_never_writable() {
        let (mut s, _) = mkn(40);
        s.map(0x1000, 0x8000_0000, Perm::RO, Attr::Normal).unwrap();
        assert_eq!(s.walk(0x1000).unwrap().1, Perm::RO);
        assert_eq!(s.write_protect_range(0, 0x10000), 0);
        assert!(!s.relax_write(0x1000));
    }

    #[test]
    fn npf_decode() {
        // not-present write at GPA 0x1234 during the final translation
        let n = Npf::decode(0b10 | (1 << 32), 0x1234);
        assert_eq!((n.gpa, n.write, n.exec, n.present, n.rsvd), (0x1234, true, false, false, false));
        assert_eq!(n.s1ptw(), None);
        // fetch permission violation
        let n = Npf::decode(0b1 | (1 << 4) | (1 << 32), 0x5000);
        assert!(n.exec && n.present && !n.write);
        // MMIO misconfig
        assert!(Npf::decode(0b1000, 0).rsvd);
        // the guest's own table walk: not present = translation fault, present = permission
        let n = Npf::decode(1 << 33, 0x9000);
        assert_eq!(n.s1ptw(), Some(true));
        let n = Npf::decode(0b11 | (1 << 33), 0x9000);
        assert_eq!(n.s1ptw(), Some(false));
    }
}
