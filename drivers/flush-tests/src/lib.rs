extern crate alloc;
#[path = "../../src/flush_logic.rs"]
pub mod logic;
#[path = "../../src/blockdev.rs"]
pub mod blockdev;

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
