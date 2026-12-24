//! Host tests for the GPU-UAPI logic the kernel runs. The modules under test
//! are included verbatim, so these exercise exactly the kernel's code.

extern crate alloc;

#[path = "../../src/syncobj_core.rs"]
pub mod syncobj_core;

#[path = "../../nvidia/src/uapi_vm.rs"]
pub mod uapi_vm;

#[path = "../../src/sync_file_core.rs"]
pub mod sync_file_core;

#[path = "../../src/hostvis_core.rs"]
pub mod hostvis_core;

#[path = "../../src/v3d_va_core.rs"]
pub mod v3d_va_core;

#[path = "../../src/drm_fmt.rs"]
pub mod drm_fmt;

#[path = "../../src/vgpu_replay.rs"]
pub mod vgpu_replay;

#[cfg(test)]
mod vgpu_replay_tests;

#[path = "../../src/flip_fence.rs"]
pub mod flip_fence;
#[cfg(test)]
mod flip_fence_tests;

#[path = "../../src/drm_quota.rs"]
pub mod drm_quota;

#[cfg(test)]
mod drm_quota_tests;

#[path = "../../src/uapi_window.rs"]
pub mod uapi_window;

#[cfg(test)]
mod uapi_window_tests;

#[cfg(test)]
mod drm_fmt_tests;

#[cfg(test)]
mod v3d_va_tests {
    use super::v3d_va_core::*;
    use alloc::collections::BTreeMap;
    const BASE: u64 = 0x1000;
    const TOP: u64 = 0x1_0000_0000;
    const G: u64 = 4096;

    fn place(m: &mut BTreeMap<u64, u64>, bytes: u64) -> Option<u64> {
        let need = round_up(bytes, G)?;
        let at = first_fit(m, need, BASE, TOP)?;
        m.insert(at, need);
        Some(at)
    }

    /// The 1024-live-BO cap is gone: 8192 spans place, none at page 0, none overlapping.
    #[test]
    fn many_live_spans_have_no_count_cap() {
        let mut m = BTreeMap::new();
        for _ in 0..8192 { assert!(place(&mut m, 4096).is_some()); }
        assert_eq!(m.len(), 8192);
        assert!(!m.contains_key(&0));
        let mut end = 0;
        for (&o, &l) in &m { assert!(o >= end && o >= BASE); end = o + l; }
    }

    /// Only the window limits: exhaustion gives None (CREATE_BO turns that into ENOMEM), and
    /// freeing makes room again.
    #[test]
    fn window_exhaustion_is_none_then_recovers() {
        let mut m = BTreeMap::new();
        let mut first = None;
        let mut n = 0u64;
        while let Some(at) = place(&mut m, 1 << 30) { first.get_or_insert(at); n += 1; assert!(n < 8); }
        assert_eq!(n, 3, "4 GiB window minus the guard page holds three 1 GiB spans");
        m.remove(&first.unwrap());
        assert_eq!(place(&mut m, 1 << 30), first);
    }

    /// Reserving the requested pages (not the power of two) saves address space.
    #[test]
    fn requested_size_reservation() {
        let mut m = BTreeMap::new();
        let a = place(&mut m, 8_294_400 + 64).unwrap(); // a 1080p XRGB buffer + readahead
        let b = place(&mut m, 4096).unwrap();
        assert_eq!(b - a, round_up(8_294_400 + 64, G).unwrap());
        assert!(b - a < 16 << 20);
        assert_eq!(round_up(0, G), None);
        assert_eq!(round_up(u64::MAX, G), None);
    }
}

#[cfg(test)]
mod hostvis_tests {
    use super::hostvis_core::*;
    const G: u64 = 64 * 1024;
    const W: u64 = 1 << 30;

    #[test]
    fn unmapped_blob_frees_at_once_and_offset_is_reused() {
        let mut t = SpanTable::new(G, 256);
        let a = t.alloc(G, W).unwrap();
        assert_eq!(t.owner_gone(a, 16), OwnerGone::FreeNow);
        assert_eq!(t.alloc(G, W), Some(a));
    }

    #[test]
    fn mapped_dead_blob_keeps_its_offset_until_last_unmap() {
        let mut t = SpanTable::new(G, 256);
        let a = t.alloc(G, W).unwrap();
        assert!(t.pin_map(a, G));
        assert!(t.retain_map(a + 4096)); // fork alias
        assert_eq!(t.owner_gone(a, 17), OwnerGone::Deferred);
        let b = t.alloc(G, W).unwrap();
        assert_ne!(a, b, "new blob placed over a still-mapped dead blob");
        assert!(!t.pin_map(a, 4096), "zombie span accepted a new mmap");
        assert!(t.release_map(a));
        assert!(t.take_ready().is_empty(), "reaped while the fork alias still maps it");
        assert!(t.release_map(a));
        assert_eq!(t.take_ready(), vec![(a, 17)]);
        assert!(t.take_ready().is_empty(), "handed to the reaper twice");
        assert!(t.alloc(G, W) != Some(a), "offset reused before the host unmap");
        t.remove(a);
        assert_eq!(t.spans.len(), 2);
    }

    #[test]
    fn pin_checks_bounds_and_liveness() {
        let mut t = SpanTable::new(G, 256);
        let a = t.alloc(3 * 4096, W).unwrap(); // rounds up to one grain
        assert!(t.pin_map(a + 4096, G - 4096));
        assert!(!t.pin_map(a, G + 4096), "mapping past the span end");
        assert!(!t.pin_map(a + G, 4096), "no span there");
        assert!(!t.pin_map(a, 0));
        assert!(!t.release_map(a + G));
        assert!(t.release_map(a));
        assert!(!t.release_map(a), "count went negative");
        assert_eq!(t.owner_gone(a, 16), OwnerGone::FreeNow);
        assert_eq!(t.owner_gone(a, 16), OwnerGone::Unknown);
    }
}

#[cfg(test)]
mod syncobj_tests {
    use super::syncobj_core::*;

    #[test]
    fn fences_that_finish_out_of_order() {
        let s: SeqFences<3> = SeqFences::new();
        assert!(s.is_done(0) && !s.is_done(1));
        for f in 1..=3 { assert!(s.start(f)); }
        s.finish(3);
        assert!(s.is_done(3) && !s.is_done(1) && !s.is_done(2) && !s.is_done(4));
        s.finish(1);
        assert!(s.is_done(1) && !s.is_done(2));
        // Its place is free again.
        assert!(s.start(4) && s.start(5) && !s.start(6));
        let e = s.epoch();
        s.finish(2);
        assert!(s.is_done(2) && !s.is_done(4) && s.epoch() != e);
    }

    #[test]
    fn a_fence_finds_its_place_taken() {
        let s: SeqFences<4> = SeqFences::new();
        // 5 and 9 belong where 1 is.
        for f in [1, 5, 9] { assert!(s.start(f)); }
        s.finish(9);
        assert!(!s.is_done(1) && !s.is_done(5) && s.is_done(9) && s.is_done(4));
        s.finish(1);
        assert!(s.is_done(1) && !s.is_done(5));
        s.finish(5);
        assert!(s.is_done(5));
        for f in 10..=13 { assert!(s.start(f)); }
        assert!(!s.start(14));
        for f in 10..=13 { s.finish(f); assert!(s.is_done(f)); }
    }

    #[test]
    fn fences_never_announced_retire_with_a_later_one() {
        let s: SeqFences<2> = SeqFences::new();
        s.finish(7);
        assert!((0..=7).all(|f| s.is_done(f)) && !s.is_done(8));
    }
    use std::cell::RefCell;
    use std::collections::BTreeSet;

    /// A fence oracle: the set of signalled ids.
    struct Done(RefCell<BTreeSet<u64>>);
    impl Done {
        fn new() -> Self { Done(RefCell::new(BTreeSet::new())) }
        fn signal(&self, f: u64) { self.0.borrow_mut().insert(f); }
        fn f(&self) -> impl Fn(u64) -> bool + '_ { move |x| self.0.borrow().contains(&x) }
    }

    #[test]
    fn binary_lifecycle() {
        let d = Done::new();
        let mut p = Payload::null();
        assert!(p.is_null());
        assert_eq!(p.wait_state(0, 0, &d.f()), WaitState::Invalid);
        assert_eq!(p.wait_state(0, WAIT_FOR_SUBMIT, &d.f()), WaitState::Pending);
        p.replace(Fence::One(7));
        assert_eq!(p.wait_state(0, 0, &d.f()), WaitState::Pending);
        d.signal(7);
        assert_eq!(p.wait_state(0, 0, &d.f()), WaitState::Signaled);
        p.reset();
        assert_eq!(p.wait_state(0, 0, &d.f()), WaitState::Invalid);
        p.replace(Fence::Signaled);
        assert_eq!(p.wait_state(0, 0, &d.f()), WaitState::Signaled);
        assert_eq!(Payload::signaled().wait_state(0, 0, &d.f()), WaitState::Signaled);
        // A binary payload queries as 0 and is never collected.
        p.gc(&d.f());
        assert_eq!(p.query(&d.f()), 0);
        assert!(!p.is_null());
    }

    #[test]
    fn timeline_points_and_query() {
        let d = Done::new();
        let mut p = Payload::null();
        p.add_point(1, Fence::One(101));
        p.add_point(2, Fence::One(102));
        p.add_point(5, Fence::One(105));
        assert_eq!(p.last_point(), 5);
        assert_eq!(p.query(&d.f()), 0);
        // Out-of-order retirement: point 2 done, 1 not -> still 0.
        d.signal(102);
        assert_eq!(p.query(&d.f()), 0);
        assert_eq!(p.wait_state(2, 0, &d.f()), WaitState::Pending);
        d.signal(101);
        assert_eq!(p.query(&d.f()), 2);
        assert_eq!(p.wait_state(2, 0, &d.f()), WaitState::Signaled);
        // Point 3 is satisfied by point 5's link (the first >= 3).
        assert_eq!(p.wait_state(3, 0, &d.f()), WaitState::Pending);
        d.signal(105);
        assert_eq!(p.wait_state(3, 0, &d.f()), WaitState::Signaled);
        assert_eq!(p.query(&d.f()), 5);
        // Beyond the last point.
        assert_eq!(p.wait_state(6, 0, &d.f()), WaitState::Invalid);
        assert_eq!(p.wait_state(6, WAIT_FOR_SUBMIT, &d.f()), WaitState::Pending);
        assert_eq!(p.wait_state(6, WAIT_AVAILABLE, &d.f()), WaitState::Pending);
        p.add_point(6, Fence::One(106));
        // Available but not signalled.
        assert_eq!(p.wait_state(6, WAIT_AVAILABLE, &d.f()), WaitState::Signaled);
        assert_eq!(p.wait_state(6, WAIT_FOR_SUBMIT, &d.f()), WaitState::Pending);
    }

    #[test]
    fn timeline_gc_keeps_answers() {
        let d = Done::new();
        let mut p = Payload::null();
        for i in 1..=40u64 {
            p.add_point(i, Fence::One(1000 + i));
        }
        for i in 1..=30u64 {
            d.signal(1000 + i);
        }
        let q = p.query(&d.f());
        p.gc(&d.f());
        assert_eq!(p.len(), 10);
        assert_eq!(p.base(), 30);
        assert_eq!(p.query(&d.f()), q);
        assert_eq!(p.wait_state(12, 0, &d.f()), WaitState::Signaled);
        assert_eq!(p.lookup(12, &d.f()), Lookup::Ready(Fence::Signaled));
        assert_eq!(p.last_point(), 40);
        // Everything signalled and collected: head is still a signalled fence.
        for i in 31..=40u64 {
            d.signal(1000 + i);
        }
        p.gc(&d.f());
        assert_eq!(p.len(), 0);
        assert_eq!(p.head(), Some(Fence::Signaled));
        assert_eq!(p.wait_state(0, 0, &d.f()), WaitState::Signaled);
        assert_eq!(p.query(&d.f()), 40);
    }

    #[test]
    fn lookup_takes_the_whole_prefix() {
        let d = Done::new();
        let mut p = Payload::null();
        p.add_point(1, Fence::One(11));
        p.add_point(2, Fence::One(12));
        p.add_point(3, Fence::One(13));
        // A transfer of point 2 must stand for points 1 and 2.
        assert_eq!(p.lookup(2, &d.f()), Lookup::Ready(Fence::All(vec![11, 12])));
        d.signal(11);
        assert_eq!(p.lookup(2, &d.f()), Lookup::Ready(Fence::One(12)));
        d.signal(12);
        assert_eq!(p.lookup(2, &d.f()), Lookup::Ready(Fence::Signaled));
        // Point 0 = the head (binary view of a timeline).
        assert_eq!(p.lookup(0, &d.f()), Lookup::Ready(Fence::One(13)));
        // A transferred All fence into a binary payload.
        let mut b = Payload::null();
        if let Lookup::Ready(f) = p.lookup(3, &d.f()) { b.replace(f); }
        assert_eq!(b.wait_state(0, 0, &d.f()), WaitState::Pending);
        d.signal(13);
        assert_eq!(b.wait_state(0, 0, &d.f()), WaitState::Signaled);
    }

    #[test]
    fn cpu_signal_and_out_of_order_add() {
        let d = Done::new();
        let mut p = Payload::null();
        p.add_point(4, Fence::Signaled);
        assert_eq!(p.query(&d.f()), 4);
        p.add_point(2, Fence::One(52)); // late, lower point
        assert_eq!(p.query(&d.f()), 0);
        d.signal(52);
        assert_eq!(p.query(&d.f()), 4);
        // Re-signalling an existing point replaces its fence.
        p.add_point(4, Fence::One(54));
        assert_eq!(p.query(&d.f()), 2);
    }

    #[test]
    fn fence_helpers() {
        let d = Done::new();
        assert_eq!(Fence::from_ids(vec![]), Fence::Signaled);
        assert_eq!(Fence::from_ids(vec![0, 3, 3]), Fence::One(3));
        assert_eq!(Fence::from_ids(vec![5, 3]), Fence::All(vec![3, 5]));
        d.signal(3);
        assert_eq!(Fence::All(vec![3, 5]).pending(&d.f()), vec![5]);
        assert_eq!(Fence::All(vec![3, 5]).as_single(&d.f()), 5);
        assert_eq!(Fence::One(3).as_single(&d.f()), 3);
        assert_eq!(Fence::Signaled.as_single(&d.f()), 0);
    }
}

#[cfg(test)]
mod vm_tests {
    use super::uapi_vm::*;

    /// Records RM calls; mappings/regions are ids.
    #[derive(Default)]
    struct Fake {
        next: u32,
        live: Vec<(u32, u64, u64, Backing, Option<u32>)>,
        regions: Vec<(u32, u64, u64)>,
        log: Vec<String>,
        fail_map_at: Option<u64>,
    }

    impl VmOps for Fake {
        type Map = u32;
        type Sparse = u32;
        fn map(&mut self, start: u64, len: u64, b: Backing, sparse: Option<&u32>) -> Result<u32, i32> {
            if self.fail_map_at == Some(start) { return Err(12); }
            self.next += 1;
            self.live.push((self.next, start, len, b, sparse.copied()));
            self.log.push(format!("map {:#x}+{:#x} bo{}@{:#x} k{} s{:?}", start, len, b.bo, b.offset, b.kind, sparse));
            Ok(self.next)
        }
        fn unmap(&mut self, m: u32, sparse: Option<&u32>) {
            let i = self.live.iter().position(|e| e.0 == m).expect("unmap of a live mapping");
            assert_eq!(self.live[i].4, sparse.copied(), "unmap with the sparse parent it was mapped in");
            let e = self.live.remove(i);
            self.log.push(format!("unmap {:#x}+{:#x}", e.1, e.2));
        }
        fn sparse_new(&mut self, start: u64, len: u64) -> Result<u32, i32> {
            self.next += 1;
            self.regions.push((self.next, start, len));
            Ok(self.next)
        }
        fn sparse_free(&mut self, s: u32) {
            let i = self.regions.iter().position(|e| e.0 == s).unwrap();
            self.regions.remove(i);
        }
    }

    const K0: u64 = 1 << 39;
    const K1: u64 = 1 << 40;

    fn vm() -> VmState<u32, u32> {
        VmState::new(0x10_0000, 1 << 48, K0, K1)
    }

    fn b(bo: u32, off: u64) -> Backing { Backing { bo, offset: off, kind: 0 } }

    /// Every live RM mapping matches the bookkeeping, and nothing overlaps.
    fn consistent(v: &VmState<u32, u32>, f: &Fake) {
        assert_eq!(v.maps.len(), f.live.len());
        let mut prev_end = 0;
        for (s, m) in &v.maps {
            assert!(*s >= prev_end, "overlap at {:#x}", s);
            prev_end = m.end;
            let e = f.live.iter().find(|e| e.0 == m.tok).expect("RM mapping");
            assert_eq!((e.1, e.2, e.3), (*s, m.end - s, m.back));
        }
    }

    #[test]
    fn map_unmap_simple() {
        let (mut v, mut f) = (vm(), Fake::default());
        v.op_map(&mut f, 0x4000_0000, 0x10000, b(1, 0)).unwrap();
        v.op_map(&mut f, 0x4001_0000, 0x10000, b(2, 0x2000)).unwrap();
        consistent(&v, &f);
        v.op_unmap(&mut f, 0x4000_0000, 0x20000).unwrap();
        assert!(v.maps.is_empty() && f.live.is_empty());
    }

    #[test]
    fn partial_unmap_splits() {
        let (mut v, mut f) = (vm(), Fake::default());
        v.op_map(&mut f, 0x10_0000, 0x10000, b(7, 0x1000)).unwrap();
        // Punch a hole in the middle.
        v.op_unmap(&mut f, 0x10_4000, 0x2000).unwrap();
        consistent(&v, &f);
        let pieces: Vec<_> = v.maps.iter().map(|(s, m)| (*s, m.end, m.back.offset)).collect();
        assert_eq!(pieces, vec![(0x10_0000, 0x10_4000, 0x1000), (0x10_6000, 0x11_0000, 0x7000)]);
        // Trim the head of the second piece.
        v.op_unmap(&mut f, 0x10_6000, 0x1000).unwrap();
        consistent(&v, &f);
        assert_eq!(v.maps.get(&0x10_7000).unwrap().back.offset, 0x8000);
    }

    #[test]
    fn map_replaces_overlap() {
        let (mut v, mut f) = (vm(), Fake::default());
        v.op_map(&mut f, 0x20_0000, 0x8000, b(1, 0)).unwrap();
        v.op_map(&mut f, 0x20_4000, 0x8000, b(2, 0)).unwrap();
        consistent(&v, &f);
        let starts: Vec<_> = v.maps.keys().copied().collect();
        assert_eq!(starts, vec![0x20_0000, 0x20_4000]);
        assert_eq!(v.maps[&0x20_0000].end, 0x20_4000);
        assert_eq!(v.maps[&0x20_4000].back.bo, 2);
    }

    #[test]
    fn validation() {
        let (mut v, mut f) = (vm(), Fake::default());
        assert_eq!(v.op_map(&mut f, 0x20_0001, 0x1000, b(1, 0)), Err(EINVAL));
        assert_eq!(v.op_map(&mut f, 0x20_0000, 0, b(1, 0)), Err(EINVAL));
        assert_eq!(v.op_map(&mut f, 0x20_0000, 0x1000, b(1, 0x10)), Err(EINVAL));
        assert_eq!(v.op_map(&mut f, 0x1000, 0x1000, b(1, 0)), Err(EINVAL)); // below lo
        assert_eq!(v.op_map(&mut f, K0 - 0x1000, 0x2000, b(1, 0)), Err(EINVAL)); // into the kernel window
        assert_eq!(v.op_map(&mut f, K0 + 0x10000, 0x1000, b(1, 0)), Err(EINVAL));
        assert!(f.live.is_empty());
        // Unmapping nothing is fine.
        v.op_unmap(&mut f, 0x30_0000, 0x1000).unwrap();
    }

    #[test]
    fn sparse_regions() {
        let (mut v, mut f) = (vm(), Fake::default());
        v.op_sparse_map(&mut f, 0x100_0000, 0x10_0000).unwrap();
        // Overlapping region refused; a map crossing its boundary refused.
        assert_eq!(v.op_sparse_map(&mut f, 0x10F_0000, 0x2_0000), Err(EINVAL));
        assert_eq!(v.op_map(&mut f, 0x10F_0000, 0x2_0000, b(1, 0)), Err(EINVAL));
        // A bind inside lives in the region.
        v.op_map(&mut f, 0x100_0000, 0x1_0000, b(3, 0)).unwrap();
        assert_eq!(f.live[0].4, Some(f.regions[0].0));
        // Partial unbind inside the region re-binds the rest in the region.
        v.op_unmap(&mut f, 0x100_8000, 0x8000).unwrap();
        consistent(&v, &f);
        assert!(f.live.iter().all(|e| e.4 == Some(f.regions[0].0)));
        // NVK's va_free: plain UNMAP of the range, then UNMAP|SPARSE.
        v.op_unmap(&mut f, 0x100_0000, 0x10_0000).unwrap();
        v.op_sparse_unmap(&mut f, 0x100_0000, 0x10_0000).unwrap();
        assert!(f.regions.is_empty() && f.live.is_empty());
        // Destroying a region that is not there.
        assert_eq!(v.op_sparse_unmap(&mut f, 0x100_0000, 0x10_0000), Err(ENOENT));
    }

    #[test]
    fn sparse_unmap_drops_leftovers_and_region_over_maps_refused() {
        let (mut v, mut f) = (vm(), Fake::default());
        v.op_map(&mut f, 0x200_0000, 0x1000, b(1, 0)).unwrap();
        assert_eq!(v.op_sparse_map(&mut f, 0x200_0000, 0x10000), Err(EINVAL));
        v.op_unmap(&mut f, 0x200_0000, 0x1000).unwrap();
        v.op_sparse_map(&mut f, 0x200_0000, 0x10000).unwrap();
        v.op_map(&mut f, 0x200_4000, 0x1000, b(1, 0)).unwrap();
        v.op_sparse_unmap(&mut f, 0x200_0000, 0x10000).unwrap();
        assert!(v.maps.is_empty() && f.live.is_empty() && f.regions.is_empty());
    }

    #[test]
    fn forget_bo_and_clear() {
        let (mut v, mut f) = (vm(), Fake::default());
        v.op_map(&mut f, 0x30_0000, 0x1000, b(1, 0)).unwrap();
        v.op_map(&mut f, 0x30_1000, 0x1000, b(2, 0)).unwrap();
        v.op_map(&mut f, 0x30_2000, 0x1000, b(1, 0x1000)).unwrap();
        v.forget_bo(&mut f, 1);
        consistent(&v, &f);
        assert_eq!(v.maps.len(), 1);
        v.op_sparse_map(&mut f, 0x400_0000, 0x10000).unwrap();
        v.clear(&mut f);
        assert!(v.maps.is_empty() && v.regions.is_empty() && f.live.is_empty() && f.regions.is_empty());
    }

    #[test]
    fn failed_remap_reports_error() {
        let (mut v, mut f) = (vm(), Fake::default());
        v.op_map(&mut f, 0x50_0000, 0x4000, b(1, 0)).unwrap();
        f.fail_map_at = Some(0x50_0000);
        assert_eq!(v.op_unmap(&mut f, 0x50_2000, 0x1000), Err(12));
        consistent(&v, &f);
    }

    #[test]
    fn pseudo_random_ops_stay_consistent() {
        let (mut v, mut f) = (vm(), Fake::default());
        let mut x: u64 = 0x1234_5678;
        let mut rnd = || { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x };
        for _ in 0..2000 {
            let start = 0x100_0000 + (rnd() % 64) * 0x1000;
            let len = (1 + rnd() % 8) * 0x1000;
            if rnd() % 3 == 0 {
                v.op_unmap(&mut f, start, len).unwrap();
            } else {
                v.op_map(&mut f, start, len, b((rnd() % 4) as u32, (rnd() % 4) * 0x1000)).unwrap();
            }
            consistent(&v, &f);
        }
        // Page-granular truth check: every page maps to bo/offset of the
        // mapping that covers it.
        for (s, m) in &v.maps {
            let mut a = *s;
            while a < m.end {
                assert_eq!(v.maps.range(..=a).next_back().unwrap().0, s);
                a += 0x1000;
            }
        }
    }
}

#[cfg(test)]
mod sync_file_tests {
    use super::sync_file_core::*;
    use super::syncobj_core::*;
    use std::cell::RefCell;
    use std::collections::BTreeSet;

    struct Done(RefCell<BTreeSet<u64>>);
    impl Done {
        fn new() -> Self { Done(RefCell::new(BTreeSet::new())) }
        fn signal(&self, f: u64) { self.0.borrow_mut().insert(f); }
        fn f(&self) -> impl Fn(u64) -> bool + '_ { move |x| self.0.borrow().contains(&x) }
    }

    #[test]
    fn flags() {
        assert!(!resv_flags_valid(0));
        assert!(resv_flags_valid(DMA_BUF_SYNC_READ));
        assert!(resv_flags_valid(DMA_BUF_SYNC_WRITE));
        assert!(resv_flags_valid(DMA_BUF_SYNC_RW));
        assert!(!resv_flags_valid(4));
        assert!(!resv_flags_valid(DMA_BUF_SYNC_READ | 8));
    }

    #[test]
    fn resv_reader_waits_for_writers_writer_for_all() {
        let d = Done::new();
        let mut r = Resv::new();
        assert_eq!(r.export(DMA_BUF_SYNC_READ, &d.f()), Fence::Signaled);
        assert_eq!(r.export(DMA_BUF_SYNC_RW, &d.f()), Fence::Signaled);
        r.add(&Fence::One(10), DMA_BUF_SYNC_WRITE, &d.f());
        r.add(&Fence::One(20), DMA_BUF_SYNC_READ, &d.f());
        r.add(&Fence::All(vec![21, 22]), DMA_BUF_SYNC_READ, &d.f());
        assert_eq!(r.export(DMA_BUF_SYNC_READ, &d.f()), Fence::One(10));
        assert_eq!(r.export(DMA_BUF_SYNC_WRITE, &d.f()), Fence::All(vec![10, 20, 21, 22]));
        assert_eq!(r.export(DMA_BUF_SYNC_RW, &d.f()), Fence::All(vec![10, 20, 21, 22]));
        d.signal(10);
        assert_eq!(r.export(DMA_BUF_SYNC_READ, &d.f()), Fence::Signaled);
        assert_eq!(r.export(DMA_BUF_SYNC_WRITE, &d.f()), Fence::All(vec![20, 21, 22]));
        d.signal(20); d.signal(21); d.signal(22);
        r.gc(&d.f());
        assert!(r.is_empty());
    }

    #[test]
    fn resv_import_skips_signalled_and_dedups() {
        let d = Done::new();
        d.signal(5);
        let mut r = Resv::new();
        r.add(&Fence::One(5), DMA_BUF_SYNC_WRITE, &d.f());
        r.add(&Fence::Signaled, DMA_BUF_SYNC_WRITE, &d.f());
        assert!(r.is_empty());
        r.add(&Fence::One(6), DMA_BUF_SYNC_RW, &d.f());
        r.add(&Fence::One(6), DMA_BUF_SYNC_WRITE, &d.f());
        assert_eq!(r.write, vec![6]);
        assert!(r.read.is_empty());
    }

    #[test]
    fn merge_flattens() {
        let d = Done::new();
        d.signal(1);
        assert_eq!(merge(&Fence::Signaled, &Fence::Signaled, &d.f()), Fence::Signaled);
        assert_eq!(merge(&Fence::One(1), &Fence::One(2), &d.f()), Fence::One(2));
        assert_eq!(merge(&Fence::One(3), &Fence::All(vec![2, 3, 4]), &d.f()), Fence::All(vec![2, 3, 4]));
    }

    #[test]
    fn syncobj_export_semantics() {
        let d = Done::new();
        let mut p = Payload::null();
        assert_eq!(syncobj_export(p.links(), p.base(), &d.f()), None);
        p.replace(Fence::Signaled);
        assert_eq!(syncobj_export(p.links(), p.base(), &d.f()), Some(Fence::Signaled));
        p.replace(Fence::One(9));
        assert_eq!(syncobj_export(p.links(), p.base(), &d.f()), Some(Fence::One(9)));
        d.signal(9);
        assert_eq!(syncobj_export(p.links(), p.base(), &d.f()), Some(Fence::Signaled));
        // timeline: every pending point
        let mut t = Payload::null();
        t.add_point(1, Fence::One(11));
        t.add_point(2, Fence::One(12));
        assert_eq!(syncobj_export(t.links(), t.base(), &d.f()), Some(Fence::All(vec![11, 12])));
        d.signal(11); d.signal(12);
        t.gc(&d.f());
        assert_eq!(syncobj_export(t.links(), t.base(), &d.f()), Some(Fence::Signaled));
    }
}

#[path = "../../nvidia/src/mmap_tokens.rs"]
pub mod mmap_tokens;

#[cfg(test)]
mod mmap_tokens_tests {
    //! L11.9: an NVIDIA mmap must lie wholly inside one live buffer the
    //! caller's ioctl authorized, whatever the length or the timing.
    use super::mmap_tokens::*;
    const B: u64 = 0x1_0000_0000; // buffer base
    const S: u64 = 16 * PAGE; // buffer size

    fn one() -> Tokens {
        let mut t = Tokens::new();
        t.insert(B, S);
        t
    }

    #[test]
    fn whole_buffer_and_inner_ranges_accepted() {
        let t = one();
        assert_eq!(t.check(B, S), Range::Ok { start: B, pages: 16 });
        assert_eq!(t.check(B, 1), Range::Ok { start: B, pages: 1 });
        assert_eq!(t.check(B + 15 * PAGE, PAGE), Range::Ok { start: B + 15 * PAGE, pages: 1 });
        assert_eq!(t.check(B + 4 * PAGE, 8 * PAGE - 5), Range::Ok { start: B + 4 * PAGE, pages: 8 });
    }

    #[test]
    fn overlong_ranges_rejected() {
        let t = one();
        assert_eq!(t.check(B, S + 1), Range::Bad);
        assert_eq!(t.check(B + PAGE, S), Range::Bad);
        assert_eq!(t.check(B + 15 * PAGE, PAGE + 1), Range::Bad);
    }

    #[test]
    fn empty_misaligned_and_overflowing_rejected() {
        let t = one();
        assert_eq!(t.check(B, 0), Range::Bad);
        assert_eq!(t.check(B + 8, PAGE), Range::Bad);
        assert_eq!(t.check(B, u64::MAX), Range::Bad);
        assert_eq!(t.check(B, u64::MAX - PAGE + 2), Range::Bad);
        assert_eq!(t.check(B + PAGE, u64::MAX - B), Range::Bad);
        // A buffer at the top of the address space: every end overflows, no wrap.
        let mut t = Tokens::new();
        t.insert(u64::MAX - PAGE + 1, PAGE);
        assert_eq!(t.check(u64::MAX - PAGE + 1, 2 * PAGE), Range::Bad);
        assert_eq!(t.check(u64::MAX - PAGE + 1, PAGE), Range::Bad); // its end is not representable
    }

    #[test]
    fn outside_every_buffer_is_not_ours() {
        let t = one();
        assert_eq!(t.check(B - PAGE, PAGE), Range::NotOurs);
        assert_eq!(t.check(B + S, PAGE), Range::NotOurs);
        assert_eq!(t.check(0, PAGE), Range::NotOurs);
    }

    #[test]
    fn neighbour_buffer_not_reachable_by_length() {
        let mut t = one();
        t.insert(B + S, S); // adjacent, another client's
        assert_eq!(t.check(B, 2 * S), Range::Bad);
        assert_eq!(t.check(B + S - PAGE, 2 * PAGE), Range::Bad);
    }

    #[test]
    fn authorized_then_freed_is_refused_not_fallthrough() {
        let mut t = one();
        assert!(t.authorize(B));
        t.remove(B); // GEM_CLOSE on another thread between ioctl and pin
        assert_eq!(t.claim(B, S), Range::Bad);
        assert_eq!(t.pending(), 0);
    }

    #[test]
    fn authorized_then_freed_and_reused_is_refused() {
        let mut t = one();
        assert!(t.authorize(B));
        t.remove(B);
        t.insert(B, 4 * S); // the pages went to a new (other client's) buffer
        assert_eq!(t.claim(B, PAGE), Range::Bad);
        assert_eq!(t.pending(), 0);
    }

    #[test]
    fn claim_consumes_one_authorization_and_checks_length() {
        let mut t = one();
        assert!(t.authorize(B + PAGE));
        assert!(t.authorize(B + PAGE));
        assert_eq!(t.claim(B + PAGE, S), Range::Bad);
        assert_eq!(t.claim(B + PAGE, S - PAGE), Range::Ok { start: B + PAGE, pages: 15 });
        assert_eq!(t.pending(), 0);
        assert!(!t.authorize(B + S)); // nothing live there
    }

    #[test]
    fn authorizations_are_bounded() {
        let mut t = one();
        for _ in 0..5000 { t.authorize(B); }
        for i in 0..2000u64 { t.insert(B + S + i * PAGE, PAGE); t.authorize(B + S + i * PAGE); }
        assert!(t.pending() <= 5000 + 1024);
    }

    // openbugs #96: a buffer with no CPU mapping (vidmem: no BAR1 user
    // mappings exist; or sysmem whose fake offset could not be minted) used
    // to get map_handle 0 -- the DRM firmware-framebuffer token, so a card0
    // master's mmap of it mapped the live scanout behind BAR1.
    #[test]
    fn unmappable_buffer_handle_is_not_the_framebuffer_token() {
        assert_ne!(map_handle(None), 0);
        assert_ne!(map_handle(Some(0)), 0);
    }

    #[test]
    fn unmappable_handle_never_resolves() {
        let h = map_handle(None);
        assert_eq!(h & (PAGE - 1), 0);
        assert!(!(h >= 1 << 44 && h < 1 << 45), "inside drm_offset FAKE window");
        assert!(!(h >= 0xE000_0000 && h < 0xF000_0000), "inside drm_offset FAKE32 window");
        // Not something the 0x1007 ioctl could take as a buffer token either.
        assert_eq!(one().containing(h), None);
        assert_eq!(one().check(h, PAGE), Range::NotOurs);
    }

    #[test]
    fn mappable_buffer_keeps_its_fake_offset() {
        assert_eq!(map_handle(Some(1 << 44)), 1 << 44);
        assert_eq!(map_handle(Some((1 << 44) + 5 * PAGE)), (1 << 44) + 5 * PAGE);
    }
}

/// Stand-in for `mm::buddy` under `mm/src/pageref.rs`: records frees.
pub mod buddy {
    pub const PAGE_SIZE: usize = 4096;
    pub static FREED: spin::Mutex<alloc::vec::Vec<(usize, usize)>> = spin::Mutex::new(alloc::vec::Vec::new());
    pub fn free(phys: usize, order: usize) {
        FREED.lock().push((phys, order));
    }
    /// The real one is a "maybe tracked" filter; `true` is its conservative answer.
    pub fn track_maybe(_phys: usize) -> bool { true }
    pub fn track_set(_phys: usize, _on: bool) {}
    pub fn alloc(_order: usize) -> Option<usize> { None }
    pub fn dbg_str(_s: &[u8]) {}
    pub fn dbg_dec(_n: usize) {}
}

/// Stand-in for `mm::lockprof`: no profiling, plain lock.
pub mod lockprof {
    pub const PAGE_REFS: usize = 1;
    pub const S_REF_INC: usize = 4;
    pub const S_UNREF: usize = 7;
    pub const S_REF_DEC: usize = 10;
    pub fn lock<T>(m: &spin::Mutex<T>, _id: usize) -> spin::MutexGuard<'_, T> { m.lock() }
    pub fn t0() -> u64 { 0 }
    pub fn done(_id: usize, _t: u64, _pages: usize) {}
}

pub fn phys_to_virt(p: usize) -> usize { p }

#[path = "../../../mm/src/pageref.rs"]
pub mod pageref;

#[cfg(test)]
mod pageref_tests {
    //! bomapref (0b341556): a mapping pins every mapped frame; the BO's
    //! teardown (`free_block_pinned`, NVIDIA `free_run`) must not free a pinned
    //! page, and each page is freed exactly once, by its last holder.
    //! Each test uses its own physical range (PAGE_REFS is global).
    use super::{buddy, pageref};
    const P: usize = 4096;

    fn freed_in(lo: usize, hi: usize) -> alloc::vec::Vec<(usize, usize)> {
        let mut v: alloc::vec::Vec<_> = buddy::FREED.lock().iter().copied().filter(|&(p, _)| p >= lo && p < hi).collect();
        v.sort();
        v
    }

    #[test]
    fn unmapped_block_frees_whole() {
        let b = 0x10_0000_0000;
        assert!(!pageref::free_block_pinned(b, 3));
        assert_eq!(freed_in(b, b + 8 * P), [(b, 3)]);
    }

    #[test]
    fn first_tracked_finds_the_lowest_held_page() {
        let b = 0x28_0000_0000;
        assert_eq!(pageref::first_tracked(b, 8 * P), None);
        pageref::inc_many(&[b + 5 * P, b + 3 * P]);
        assert_eq!(pageref::first_tracked(b, 8 * P), Some(3 * P));
        assert_eq!(pageref::first_tracked(b + 4 * P, 4 * P), Some(P));
        assert_eq!(pageref::first_tracked(b, 3 * P), None);
        for p in [b + 5 * P, b + 3 * P] { pageref::unref_or_free(p, 0); }
        assert!(!pageref::any_tracked(b, 8 * P));
    }

    #[test]
    fn mapping_outlives_buffer_then_last_unmap_frees() {
        let b = 0x20_0000_0000;
        let pins: alloc::vec::Vec<usize> = (0..8).map(|i| b + i * P).collect();
        pageref::inc_many(&pins); // mmap of the whole BO
        assert!(pageref::free_block_pinned(b, 3)); // GEM_CLOSE / RM free while mapped
        assert!(freed_in(b, b + 8 * P).is_empty(), "pinned pages were freed under a live mapping");
        for &p in &pins { assert_eq!(pageref::get(p), 1); }
        for &p in &pins { pageref::unref_or_free(p, 0); } // munmap
        let want: alloc::vec::Vec<_> = pins.iter().map(|&p| (p, 0)).collect();
        assert_eq!(freed_in(b, b + 8 * P), want);
        assert!(!pageref::any_tracked(b, 8 * P));
    }

    #[test]
    fn partial_mapping_and_partial_munmap() {
        let b = 0x30_0000_0000;
        let pins: alloc::vec::Vec<usize> = (2..6).map(|i| b + i * P).collect();
        pageref::inc_many(&pins); // mmap of pages 2..6 only
        assert!(pageref::free_block_pinned(b, 3));
        // Unpinned pages go at once, the mapped ones stay.
        let mut want: alloc::vec::Vec<_> = [0, 1, 6, 7].iter().map(|&i| (b + i * P, 0)).collect();
        assert_eq!(freed_in(b, b + 8 * P), want);
        pageref::unref_or_free(pins[0], 0); // partial munmap of page 2
        want.push((pins[0], 0));
        want.sort();
        assert_eq!(freed_in(b, b + 8 * P), want);
        for &p in &pins[1..] { pageref::unref_or_free(p, 0); }
        assert_eq!(freed_in(b, b + 8 * P).len(), 8);
    }

    #[test]
    fn unmap_before_close_leaves_owner_to_free_once() {
        let b = 0x40_0000_0000;
        let pins: alloc::vec::Vec<usize> = (0..4).map(|i| b + i * P).collect();
        pageref::inc_many(&pins);
        for &p in &pins { pageref::unref_or_free(p, 0); } // munmap first
        assert!(freed_in(b, b + 4 * P).is_empty());
        assert!(!pageref::free_block_pinned(b, 2));
        assert_eq!(freed_in(b, b + 4 * P), [(b, 2)]);
    }

    #[test]
    fn two_mappings_of_one_page() {
        let b = 0x50_0000_0000;
        pageref::inc_many(&[b]);
        pageref::inc_many(&[b]); // fork / second mmap
        assert!(pageref::free_block_pinned(b, 0));
        pageref::unref_or_free(b, 0);
        assert!(freed_in(b, b + P).is_empty());
        pageref::unref_or_free(b, 0);
        assert_eq!(freed_in(b, b + P), [(b, 0)]);
    }
}

#[path = "../../src/device_mmap_policy.rs"]
pub mod device_mmap_policy;

#[cfg(test)]
mod device_mmap_policy_tests {
    //! L1.14 (openbugs #94): a DRM mmap whose pin finds no live buffer must
    //! never become an unreferenced device mapping of RAM.
    use super::device_mmap_policy::*;

    #[test]
    fn freed_between_ioctl_and_pin_is_refused() {
        // GEM_CLOSE on another thread after the ioctl: the pin finds nothing,
        // the token is a physical address of (now free) RAM.
        assert_eq!(decide(Pin::NotGuestRam, Window::NotWindow, true), Decision::Refuse);
    }

    #[test]
    fn pinned_buffer_maps_its_frames() {
        assert_eq!(decide(Pin::Pinned, Window::NotWindow, true), Decision::MapPinned);
    }

    #[test]
    fn refusals_win() {
        assert_eq!(decide(Pin::Refused, Window::NotWindow, true), Decision::Refuse);
        assert_eq!(decide(Pin::NotGuestRam, Window::Refused, false), Decision::Refuse);
        assert_eq!(decide(Pin::Refused, Window::NotWindow, false), Decision::Refuse);
    }

    #[test]
    fn apertures_and_windows_keep_device_mappings() {
        // Firmware framebuffer, i915 GTT aperture, NVIDIA BAR: not RAM.
        assert_eq!(decide(Pin::NotGuestRam, Window::NotWindow, false), Decision::MapDevice);
        // virtio-gpu host-visible blob: a held window span.
        assert_eq!(decide(Pin::NotGuestRam, Window::Held, false), Decision::MapDevice);
    }

    #[test]
    fn non_drm_device_ram_token_is_refused() {
        // openbugs #95: any device server (audio, input, net control, a future
        // one) whose mmap token is unpinned RAM -- freed on close/stop/realloc
        // while the mapping lives -- is refused, not just a DRM node.
        assert_eq!(decide(Pin::NotGuestRam, Window::NotWindow, true), Decision::Refuse);
    }
}
