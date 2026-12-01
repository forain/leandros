#[path = "../../src/flush_logic.rs"]
pub mod logic;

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
}
