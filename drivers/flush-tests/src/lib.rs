extern crate alloc;
#[path = "../../src/flush_logic.rs"]
pub mod logic;
#[path = "../../src/blockdev.rs"]
pub mod blockdev;
#[path = "../../src/discard.rs"]
pub mod discard;
#[path = "../../src/batch.rs"]
pub mod batch;

#[cfg(test)]
mod tests {
    use super::logic::*;

    #[test]
    fn nvme_after_shutdown_is_committed_not_a_failure() {
        // kexec/poweroff: nvme::shutdown_all runs in the prepare phase, the
        // disk flush later in machine_prepare. Used to report "1 failed".
        assert_eq!(nvme_flush_plan(false, true, true), NvmeFlushPlan::AlreadyCommitted);
    }

    #[test]
    fn nvme_plans() {
        assert_eq!(nvme_flush_plan(false, true, false), NvmeFlushPlan::Send);
        assert_eq!(nvme_flush_plan(true, true, false), NvmeFlushPlan::Skip);
        assert_eq!(nvme_flush_plan(false, false, true), NvmeFlushPlan::Skip);
        assert_eq!(nvme_flush_plan(true, true, true), NvmeFlushPlan::Skip);
    }

    #[test]
    fn tally_separates_unsupported_from_failed() {
        let mut t = FlushTally::default();
        for r in [FlushResult::Ok, FlushResult::Unsupported, FlushResult::Ok, FlushResult::Failed] { t.add(r); }
        assert_eq!(t, FlushTally { ok: 2, unsupported: 1, failed: 1 });
    }

    #[test]
    fn empty_slot_is_not_a_failure() {
        // rpi5 SD table: slot 0 is intentionally empty, 1..3 are devices.
        // (present, flush ok)
        let slots = [(false, false), (true, true), (true, true), (true, true)];
        let mut t = FlushTally::default();
        for (present, ok) in slots {
            if let Some(r) = slot_flush_result(present, ok) { t.add(r); }
        }
        assert_eq!(t, FlushTally { ok: 3, unsupported: 0, failed: 0 });
        assert_eq!(slot_flush_result(true, false), Some(FlushResult::Failed));
    }

    #[test]
    fn sd_prog_states() {
        // tran(4)<<9 | READY_FOR_DATA
        assert_eq!(sd_prog_state((4 << 9) | (1 << 8)), SdProg::Done);
        // prg(7), ready bit clear
        assert_eq!(sd_prog_state(7 << 9), SdProg::Busy);
        // prg with ready set is still programming
        assert_eq!(sd_prog_state((7 << 9) | (1 << 8)), SdProg::Busy);
        // tran but READY clear
        assert_eq!(sd_prog_state(4 << 9), SdProg::Busy);
        // ERROR bit (19)
        assert_eq!(sd_prog_state((4 << 9) | (1 << 8) | (1 << 19)), SdProg::Error);
    }

    #[test]
    fn sd_answers_to_requests() {
        const TRAN: u32 = 4 << 9 | 1 << 8;
        // Each kind of error fails the request; what is told about an earlier command, the state and an app command do not.
        for bit in [31, 30, 29, 26, 21, 20, 19] {
            assert!(sd_io_error(TRAN | 1 << bit), "bit {bit}");
            assert_eq!(sd_write_state(TRAN | 1 << bit), SdProg::Error, "bit {bit}");
        }
        for bit in [23, 22, 25, 5] {
            assert!(!sd_io_error(TRAN | 1 << bit), "bit {bit}");
            assert_eq!(sd_write_state(TRAN | 1 << bit), SdProg::Done, "bit {bit}");
        }
        assert_eq!(sd_write_state(4 << 9), SdProg::Busy);
        assert_eq!(sd_write_state(7 << 9), SdProg::Busy);
        // The card waits for more data: the write did not end.
        assert_eq!(sd_write_state(6 << 9 | 1 << 8), SdProg::Error);
    }

    #[test]
    fn sd_answer_to_the_controllers_own_stop() {
        assert!(sd_stop_error(true, 6 << 9 | 1 << 19) && sd_stop_error(false, 5 << 9 | 1 << 21));
        assert!(!sd_stop_error(true, 6 << 9 | 1 << 8) && !sd_stop_error(false, 5 << 9));
        // Read ahead over the end of the card.
        assert!(!sd_stop_error(false, 5 << 9 | 1 << 31));
        // Not an answer to this stop.
        assert!(!sd_stop_error(true, u32::MAX) && !sd_stop_error(false, 6 << 9 | 1 << 19) && !sd_stop_error(true, 0));
    }

    // ---- BlockDevice durability contract (default write_sectors_flags) ----
    use super::blockdev::*;
    use std::cell::RefCell;

    /// Model of a device with a volatile cache: `write` lands in `cache`, `flush` moves
    /// everything completed so far to `media`. `crash()` drops the cache.
    struct Model { cache: RefCell<Vec<u64>>, media: RefCell<Vec<u64>>, log: RefCell<Vec<&'static str>>, volatile: bool, fua: bool }
    impl Model {
        fn new(volatile: bool, fua: bool) -> Self { Model { cache: Default::default(), media: Default::default(), log: Default::default(), volatile, fua } }
        fn crash(&self) -> Vec<u64> { self.media.borrow().clone() }
    }
    unsafe impl Sync for Model {}
    unsafe impl Send for Model {}
    impl BlockDevice for Model {
        fn sector_size(&self) -> u32 { 512 }
        fn capacity_sectors(&self) -> u64 { 100 }
        fn read_sectors(&self, _: u64, _: &mut [u8]) -> Result<(), BlkErr> { Ok(()) }
        fn write_sectors(&self, lba: u64, _: &[u8]) -> Result<(), BlkErr> {
            self.log.borrow_mut().push("w");
            if self.volatile { self.cache.borrow_mut().push(lba) } else { self.media.borrow_mut().push(lba) }
            Ok(())
        }
        fn flush(&self) -> Result<(), BlkErr> {
            self.log.borrow_mut().push("f");
            let mut c = self.cache.borrow_mut();
            self.media.borrow_mut().extend(c.drain(..));
            Ok(())
        }
        fn has_volatile_cache(&self) -> bool { self.volatile }
        fn supports_fua(&self) -> bool { self.fua }
        fn removable(&self) -> bool { false }
        fn name_class(&self) -> &'static str { "vd" }
    }

    #[test]
    fn plain_write_is_not_durable_on_volatile_device() {
        let d = Model::new(true, false);
        d.write_sectors_flags(1, &[0; 512], 0).unwrap();
        assert!(d.crash().is_empty());
    }

    #[test]
    fn fua_emulated_with_write_then_flush() {
        let d = Model::new(true, false);
        d.write_sectors_flags(7, &[0; 512], WRITE_FUA).unwrap();
        assert_eq!(*d.log.borrow(), vec!["w", "f"]);
        assert_eq!(d.crash(), vec![7]);
    }

    #[test]
    fn preflush_makes_earlier_completed_writes_durable_first() {
        let d = Model::new(true, false);
        d.write_sectors(1, &[0; 512]).unwrap();
        d.write_sectors_flags(2, &[0; 512], WRITE_PREFLUSH).unwrap();
        assert_eq!(*d.log.borrow(), vec!["w", "f", "w"]);
        assert_eq!(d.crash(), vec![1]); // the PREFLUSH write itself is not yet durable
    }

    #[test]
    fn preflush_fua_commit_record_pattern() {
        let d = Model::new(true, false);
        d.write_sectors(1, &[0; 512]).unwrap();
        d.write_sectors_flags(2, &[0; 512], WRITE_PREFLUSH | WRITE_FUA).unwrap();
        assert_eq!(*d.log.borrow(), vec!["w", "f", "w", "f"]);
        assert_eq!(d.crash(), vec![1, 2]);
    }

    #[test]
    fn native_fua_device_gets_no_extra_flush_from_the_default() {
        // A device with native FUA overrides write_sectors_flags; the default must still
        // not double-flush if it reports supports_fua (it assumes the override handled it).
        let d = Model::new(true, true);
        d.write_sectors_flags(3, &[0; 512], WRITE_FUA).unwrap();
        assert_eq!(*d.log.borrow(), vec!["w"]);
    }

    #[test]
    fn write_through_device_never_flushes() {
        let d = Model::new(false, false);
        d.write_sectors_flags(4, &[0; 512], WRITE_PREFLUSH | WRITE_FUA).unwrap();
        assert_eq!(*d.log.borrow(), vec!["w"]);
        assert_eq!(d.crash(), vec![4]); // durable on completion
    }

    #[test]
    fn flush_covers_every_completed_write() {
        let d = Model::new(true, false);
        for i in 0..5 { d.write_sectors(i, &[0; 512]).unwrap(); }
        d.flush().unwrap();
        assert_eq!(d.crash(), vec![0, 1, 2, 3, 4]);
    }
}

#[cfg(test)]
mod batch_tests {
    use super::batch::*;
    use super::blockdev::*;
    use std::sync::Mutex;

    const SS: usize = 512;

    #[derive(Debug, PartialEq, Clone)]
    enum Ev { W(u64, usize), Batch(Vec<(u64, usize, usize)>), Flush }

    struct Mock {
        queued: bool,
        vwc: bool,
        max: usize,
        log: Mutex<Vec<Ev>>,
        /// Fail requests whose range contains this lba.
        fail_lba: Option<u64>,
        media: Mutex<Vec<u8>>,
    }
    impl Mock {
        fn new(queued: bool, vwc: bool, max: usize) -> Self {
            Mock { queued, vwc, max, log: Mutex::new(vec![]), fail_lba: None, media: Mutex::new(vec![0; 1 << 20]) }
        }
        fn put(&self, lba: u64, b: &[u8]) -> Result<(), BlkErr> {
            let n = b.len() / SS;
            if let Some(f) = self.fail_lba { if f >= lba && f < lba + n as u64 { return Err(BlkErr::Io); } }
            let o = lba as usize * SS;
            self.media.lock().unwrap()[o..o + b.len()].copy_from_slice(b);
            Ok(())
        }
    }
    impl BlockDevice for Mock {
        fn sector_size(&self) -> u32 { SS as u32 }
        fn capacity_sectors(&self) -> u64 { 2048 }
        fn read_sectors(&self, _l: u64, _b: &mut [u8]) -> Result<(), BlkErr> { Ok(()) }
        fn write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), BlkErr> {
            self.log.lock().unwrap().push(Ev::W(lba, buf.len()));
            self.put(lba, buf)
        }
        fn submit_batch(&self, reqs: &mut [BlkReq<'_>]) -> Vec<Result<(), BlkErr>> {
            let mut ev = vec![];
            let mut out = vec![];
            for r in reqs.iter() {
                let (nseg, len) = match &r.buf { BlkBuf::WriteV(v) => (v.len(), r.buf.len()), _ => (1, r.buf.len()) };
                ev.push((r.lba, len, nseg));
                out.push(match &r.buf {
                    BlkBuf::Write(b) => self.put(r.lba, b),
                    BlkBuf::WriteV(v) => {
                        let all: Vec<u8> = v.iter().flat_map(|s| s.iter().copied()).collect();
                        self.put(r.lba, &all)
                    }
                    BlkBuf::Read(_) => Ok(()),
                });
            }
            self.log.lock().unwrap().push(Ev::Batch(ev));
            out
        }
        fn flush(&self) -> Result<(), BlkErr> { self.log.lock().unwrap().push(Ev::Flush); Ok(()) }
        fn has_volatile_cache(&self) -> bool { self.vwc }
        fn max_transfer(&self) -> usize { self.max }
        fn queued(&self) -> bool { self.queued }
        fn removable(&self) -> bool { false }
        fn name_class(&self) -> &'static str { "nvme" }
    }

    fn blk(n: u8) -> Vec<u8> { vec![n; 4096] }

    #[test]
    fn merger_back_front_and_boundaries() {
        let mut m: Merger<u8> = Merger::new(SS, 64 * 1024, 16 << 20, 1024);
        assert_eq!(m.add(100, 8, 0, 0), Add::New);
        assert_eq!(m.add(108, 8, 1, 1), Add::Merged); // back
        assert_eq!(m.add(92, 8, 2, 2), Add::Merged); // front
        assert_eq!(m.reqs.len(), 1);
        assert_eq!((m.reqs[0].lba, m.reqs[0].nsec), (92, 24));
        let order: Vec<usize> = m.reqs[0].segs.iter().map(|s| s.0).collect();
        assert_eq!(order, vec![2, 0, 1]); // LBA order
        // A gap of one sector does not merge.
        assert_eq!(m.add(117, 8, 3, 3), Add::New);
        assert_eq!(m.reqs.len(), 2);
    }

    #[test]
    fn merger_caps_at_max_transfer() {
        let mut m: Merger<u8> = Merger::new(SS, 16 * 1024, 16 << 20, 1024); // 32 sectors
        for i in 0..4u64 { assert_eq!(m.add(i * 8, 8, i as usize, 0), if i == 0 { Add::New } else { Add::Merged }); }
        assert_eq!(m.reqs[0].nsec, 32);
        assert_eq!(m.add(32, 8, 4, 0), Add::New); // would exceed: new request
        assert_eq!(m.reqs.len(), 2);
    }

    #[test]
    fn merger_overlap_is_full() {
        let mut m: Merger<u8> = Merger::new(SS, 64 * 1024, 16 << 20, 1024);
        m.add(100, 8, 0, 0);
        assert_eq!(m.add(104, 8, 1, 0), Add::Full); // partial overlap
        assert_eq!(m.add(100, 8, 1, 0), Add::Full); // same range
        assert_eq!(m.add(96, 8, 1, 0), Add::Full); // overlaps the front
        assert_eq!(m.add(90, 100, 1, 0), Add::Full); // covers
    }

    #[test]
    fn merger_bounds() {
        let mut m: Merger<u8> = Merger::new(SS, 4096, 8192, 2);
        assert_eq!(m.add(0, 8, 0, 0), Add::New);
        assert_eq!(m.add(100, 8, 1, 0), Add::New);
        assert_eq!(m.add(200, 8, 2, 0), Add::Full); // byte bound (3*4096 > 8192)
        let mut m: Merger<u8> = Merger::new(SS, 4096, 1 << 20, 2);
        m.add(0, 8, 0, 0);
        m.add(100, 8, 1, 0);
        assert_eq!(m.add(200, 8, 2, 0), Add::Full); // request-count bound
        assert_eq!(m.take().len(), 2);
        assert!(m.is_empty());
    }

    #[test]
    fn merged_write_lands_in_order_one_command() {
        let d = Mock::new(true, true, 64 * 1024);
        let bufs: Vec<Vec<u8>> = (1..=4).map(blk).collect();
        let mut b = Core::new(&d, 16 << 20);
        // Out of order adds: 2, 0, 1, 3 (blocks of 8 sectors).
        for &i in &[2usize, 0, 1, 3] { b.write(i as u64 * 8, &bufs[i]); }
        assert!(b.finish().is_ok());
        let log = d.log.lock().unwrap().clone();
        assert_eq!(log, vec![Ev::Batch(vec![(0, 4 * 4096, 4)])]);
        let m = d.media.lock().unwrap();
        for i in 0..4 { assert!(m[i * 4096..(i + 1) * 4096].iter().all(|&x| x == i as u8 + 1)); }
        assert_eq!(b.counts, Counts { ios: 1, bytes: 4 * 4096, merges: 3 });
    }

    #[test]
    fn no_memory_for_the_tables_writes_everything_anyway() {
        // Every other block, then the gaps: requests, segments and bridges, none of whose tables may grow.
        let d = Mock::new(true, true, 64 * 1024);
        let bufs: Vec<Vec<u8>> = (0..240).map(|i| blk(i as u8 + 1)).collect();
        let mut b = Core::new(&d, 16 << 20);
        b.set_nomem(|| true);
        for i in (0..240usize).step_by(2).chain((1..240).step_by(2)) { assert!(b.write(i as u64 * 8, &bufs[i]).is_some()); }
        assert!(b.finish().is_ok());
        let m = d.media.lock().unwrap();
        for i in 0..240 { assert!(m[i * 4096..(i + 1) * 4096].iter().all(|&x| x == i as u8 + 1), "block {i}"); }
        assert_eq!(b.counts.bytes, 240 * 4096);
    }

    #[test]
    fn short_submits_when_only_the_long_tables_do_not_fit() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static NOMEM: AtomicBool = AtomicBool::new(false);
        let d = Mock::new(true, true, 64 * 1024);
        let bufs: Vec<Vec<u8>> = (0..120).map(|i| blk(i as u8 + 1)).collect();
        let mut b = Core::new(&d, 16 << 20);
        b.set_nomem(|| NOMEM.load(Ordering::Relaxed));
        for i in 0..120usize { b.write(i as u64 * 16, &bufs[i]); }
        NOMEM.store(true, Ordering::Relaxed);
        assert!(b.finish().is_ok());
        let sizes: Vec<usize> = d.log.lock().unwrap().iter().map(|e| match e { Ev::Batch(v) => v.len(), _ => 0 }).collect();
        assert_eq!(sizes, vec![32, 32, 32, 24]);
        let m = d.media.lock().unwrap();
        for i in 0..120 { assert!(m[i * 8192..i * 8192 + 4096].iter().all(|&x| x == i as u8 + 1), "block {i}"); }
    }

    #[test]
    fn flush_barrier_batch_never_spans_flush() {
        // The caller pattern: batch, finish, flush, batch, finish. The flush must see the whole
        // first batch complete before it, and nothing of the second before it.
        let d = Mock::new(true, true, 64 * 1024);
        let a = blk(1); let c = blk(2);
        let mut b1 = Core::new(&d, 16 << 20);
        b1.write(0, &a);
        b1.write(1000, &a);
        b1.finish().unwrap();
        d.flush().unwrap();
        let mut b2 = Core::new(&d, 16 << 20);
        b2.write(16, &c);
        b2.finish().unwrap();
        let log = d.log.lock().unwrap().clone();
        let fi = log.iter().position(|e| *e == Ev::Flush).unwrap();
        assert!(matches!(&log[fi - 1], Ev::Batch(v) if v.len() == 2));
        assert!(matches!(&log[fi + 1], Ev::Batch(v) if v == &vec![(16, 4096, 1)]));
    }

    #[test]
    fn no_vwc_stays_serial_in_order() {
        let d = Mock::new(true, false, 64 * 1024);
        let bufs: Vec<Vec<u8>> = (1..=3).map(blk).collect();
        let mut b = Core::new(&d, 16 << 20);
        assert!(b.is_serial());
        for (i, x) in [2usize, 0, 1].iter().enumerate() { let _ = i; b.write(*x as u64 * 8, &bufs[*x]); }
        // Each already completed before the next write was issued.
        assert_eq!(d.log.lock().unwrap().clone(), vec![Ev::W(16, 4096), Ev::W(0, 4096), Ev::W(8, 4096)]);
        assert!(b.finish().is_ok());
        assert_eq!(b.submits(), 0);
    }

    #[test]
    fn unqueued_device_stays_serial() {
        let d = Mock::new(false, true, 64 * 1024);
        let a = blk(1);
        let mut b = Core::new(&d, 16 << 20);
        assert!(b.is_serial());
        b.write(0, &a); b.write(8, &a);
        assert_eq!(d.log.lock().unwrap().len(), 2);
    }

    #[test]
    fn overlap_auto_finishes_before_the_later_write() {
        let d = Mock::new(true, true, 64 * 1024);
        let a = blk(1); let c = blk(9);
        let mut b = Core::new(&d, 16 << 20);
        b.write(0, &a);
        b.write(0, &c); // same block: first goes out before the second is queued
        b.finish().unwrap();
        let log = d.log.lock().unwrap().clone();
        assert_eq!(log.len(), 2, "two batches, never one with the overlap");
        assert!(d.media.lock().unwrap()[..4096].iter().all(|&x| x == 9), "later write wins");
    }

    #[test]
    fn error_fans_out_to_every_merged_origin() {
        let mut d = Mock::new(true, true, 64 * 1024);
        d.fail_lba = Some(9); // inside the second block of the merged request
        let bufs: Vec<Vec<u8>> = (1..=3).map(blk).collect();
        let ok = blk(7);
        let mut b = Core::new(&d, 16 << 20);
        for i in 0..3 { b.write(i as u64 * 8, &bufs[i]); }
        // A separate non-adjacent request that succeeds.
        b.write(500, &ok);
        let r = b.finish();
        assert_eq!(r, Err((0, 3)));
        let mut f = b.failed.clone(); f.sort();
        assert_eq!(f, vec![0, 1, 2], "all three merged writes fail, the separate one does not");
        assert_eq!(b.counts.ios, 1);
    }

    #[test]
    fn drop_finishes() {
        let d = Mock::new(true, true, 64 * 1024);
        let a = blk(5);
        { let mut b = Core::new(&d, 16 << 20); b.write(64, &a); }
        assert_eq!(d.log.lock().unwrap().clone(), vec![Ev::Batch(vec![(64, 4096, 1)])]);
        assert!(d.media.lock().unwrap()[64 * SS..64 * SS + 4096].iter().all(|&x| x == 5));
    }

    #[test]
    fn drop_with_failure_is_counted_not_silent() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let mut d = Mock::new(true, true, 64 * 1024);
        d.fail_lba = Some(0);
        let (a, ok) = (blk(1), blk(2));
        // Counters of its own: the other tests of this process drop batches too.
        static UNFINISHED: AtomicU64 = AtomicU64::new(0);
        static ERRORS: AtomicU64 = AtomicU64::new(0);
        let batch = || { let mut b = Core::new(&d, 16 << 20); b.dropped = (&UNFINISHED, &ERRORS); b };
        let counted = || (UNFINISHED.load(Ordering::Relaxed), ERRORS.load(Ordering::Relaxed));
        { let mut b = batch(); b.write(0, &a); }
        assert_eq!(counted(), (1, 1));
        // An explicit finish is not counted as a drop.
        { let mut b = batch(); b.write(0, &a); assert!(b.finish().is_err()); }
        assert_eq!(counted(), (1, 1));
        // A drop that hides no failure is one all the same.
        { let mut b = batch(); b.write(64, &ok); }
        assert_eq!(counted(), (2, 1));
        // Without that a batch counts for the whole system.
        let b = Core::new(&d, 16 << 20);
        assert!(core::ptr::eq(b.dropped.0, &DROPPED_UNFINISHED) && core::ptr::eq(b.dropped.1, &DROPPED_ERRORS));
    }

    #[test]
    fn bad_buffer_refused_and_max_transfer_respected() {
        let d = Mock::new(true, true, 8192); // two blocks per command
        let a = blk(1);
        let mut b = Core::new(&d, 16 << 20);
        assert!(b.write(0, &[]).is_none());
        assert!(b.write(0, &a[..100]).is_none());
        for i in 0..4u64 { b.write(i * 8, &a); }
        b.finish().unwrap();
        let log = d.log.lock().unwrap().clone();
        assert_eq!(log, vec![Ev::Batch(vec![(0, 8192, 2), (16, 8192, 2)])]);
    }

    #[test]
    fn fan_out_counts_missing_result_as_failure() {
        let m = vec![Merged { lba: 0, nsec: 8, segs: vec![(0usize, 8u64, ())] }, Merged { lba: 9, nsec: 8, segs: vec![(1, 8, ())] }];
        let mut f = vec![];
        fan_out(&m, &[Ok(())], |o| f.push(o));
        assert_eq!(f, vec![1]);
    }
}

#[cfg(test)]
mod discard_tests {
    use super::blockdev::DiscardLimits;
    use super::discard::*;

    fn lim(granularity: u32, alignment: u32, max: u32) -> DiscardLimits { DiscardLimits { granularity, alignment, max } }

    /// Every small case against a model that looks at single sectors: a command holds whole units only, stays inside the
    /// request and the maximum, and all whole units of the request are covered once.
    #[test]
    fn pieces_against_a_sector_model() {
        for g in 1..=9u32 { for a in 0..g { for max in [1, g - 1, g, g + 1, 3 * g + 2, 1000] { for start in 0..22u64 { for n in 0..40u64 {
            let mut hit = vec![0u32; 80];
            let l = lim(g, a, max);
            for (at, c) in pieces(start, n, l, 512) {
                assert!(c > 0 && c <= max && at >= start && at + c as u64 <= start + n, "{l:?} {start}+{n}: {at}+{c}");
                assert!(at >= a as u64 && (at - a as u64) % g as u64 == 0 && c % g == 0, "{l:?} {start}+{n}: {at}+{c}");
                for s in at..at + c as u64 { hit[s as usize] += 1; }
            }
            for u in 0..8u64 {
                let (s, e) = (a as u64 + u * g as u64, a as u64 + (u + 1) * g as u64);
                let want = (max >= g && s >= start && e <= start + n) as u32;
                for x in s..e { assert_eq!(hit[x as usize], want, "{l:?} {start}+{n} sector {x}"); }
            }
            assert!(hit[..a as usize].iter().all(|&h| h == 0));
        }}}}}
    }

    #[test]
    fn pieces_ends_of_the_number_range() {
        assert_eq!(pieces(u64::MAX - 5, 10, lim(1, 0, 8), 512).count(), 0);
        assert_eq!(pieces(u64::MAX - 5, 5, lim(8, 0, 8), 512).count(), 0);
        assert_eq!(pieces(0, 100, lim(0, 0, 8), 512).count(), 0);
        assert_eq!(pieces(0, 100, lim(8, 0, 0), 512).count(), 0);
        // An unlimited device still gets at most 1 GiB, in whole units.
        let v: Vec<_> = pieces(1, 1 << 23, lim(3, 1, u32::MAX), 512).collect();
        assert!(v.iter().all(|&(_, c)| c as u64 * 512 <= MAX_BYTES && c % 3 == 0) && v.len() == 5);
        // A unit larger than the cap is never sent.
        assert_eq!(pieces(0, 1 << 23, lim(1 << 22, 0, u32::MAX), 512).count(), 0);
        assert_eq!(pieces(0, 1 << 20, lim(1, 0, u32::MAX), 4096).next(), Some((0, 1 << 18)));
    }

    #[test]
    fn virtio_configuration() {
        assert_eq!(virtio_limits(4096, 1, 8, Some(512)), Some(lim(8, 0, 4096)));
        assert_eq!(virtio_limits(4096, 254, 0, None), Some(lim(1, 0, 4096)));
        assert_eq!(virtio_limits(4096, 1, 1, Some(4096)), Some(lim(8, 0, 4096)));
        assert_eq!(virtio_limits(4096, 1, 12, Some(4096)), Some(lim(24, 0, 4096)));
        for bad in [virtio_limits(0, 1, 8, None), virtio_limits(4096, 0, 8, None), virtio_limits(4, 1, 8, None),
                    virtio_limits(4096, 1, 8, Some(0)), virtio_limits(4096, 1, 8, Some(700)),
                    virtio_limits(u32::MAX, 1, u32::MAX, Some(4096))] { assert_eq!(bad, None); }
    }
}

#[cfg(test)]
mod eject_tests {
    use super::blockdev::{start_stop_op, Claims};

    #[test]
    fn a_power_condition_is_no_stop() {
        for op in 0..4 { assert_eq!(start_stop_op(&[0x1B, 0, 0, 0, op, 0]), Some(op)); }
        // ACTIVE, IDLE, STANDBY, FORCE_STANDBY_0, also with START or LOEJ
        for pc in [0x10, 0x20, 0x30, 0xB0, 0x11, 0x12] { assert_eq!(start_stop_op(&[0x1B, 0, 0, 0, pc, 0]), None, "{pc:#x}"); }
        // NO_FLUSH (bit 2) is not a power condition; the cache is flushed anyway.
        assert_eq!(start_stop_op(&[0x1B, 0, 0, 0, 0x04, 0]), Some(0));
        assert_eq!(start_stop_op(&[0x35, 0, 0, 0, 0, 0]), None);
    }

    #[test]
    fn a_disk_is_mounted_or_ejected_never_both() {
        let mut c = Claims::new();
        c.mount(3).unwrap();
        c.mount(3).unwrap();
        assert!(c.eject(3).is_err());
        c.eject(4).unwrap(); // another disk
        assert!(c.mount(4).is_err() && c.eject(4).is_err());
        c.done(3);
        assert!(c.eject(3).is_err(), "the second mount still runs");
        c.done(3);
        c.eject(3).unwrap();
        assert!(c.mount(3).is_err());
        c.done(3);
        c.done(4);
        c.mount(3).unwrap();
        c.mount(4).unwrap();
    }

    #[test]
    fn a_full_table_refuses_and_comes_back() {
        let mut c = Claims::new();
        for d in 0..32 { c.mount(d).unwrap(); }
        assert!(c.mount(99).is_err() && c.eject(99).is_err());
        c.mount(7).unwrap();
        c.done(8);
        c.eject(99).unwrap();
    }
}
