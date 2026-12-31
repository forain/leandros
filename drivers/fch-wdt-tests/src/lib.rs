//! Host tests: `fch_wdt_logic.rs` included verbatim, driven against mock
//! register files that record every access, compared with the sequence of
//! Linux `sp5100_tco.c` (`sp5100_tco_setupdevice_mmio`, `sp5100_tco_timer_init`,
//! `tco_timer_start/stop/ping`).
#[path = "../../src/fch_wdt_logic.rs"]
pub mod logic;

#[cfg(test)]
mod tests {
    use super::logic::*;
    use std::collections::HashMap;

    #[derive(Default)]
    struct PmMock { regs: HashMap<usize, u8>, log: Vec<(char, usize, u8)>, stuck_tmren: bool }
    impl Pm8 for PmMock {
        fn r8(&mut self, i: usize) -> u8 { let v = *self.regs.get(&i).unwrap_or(&0); self.log.push(('r', i, v)); v }
        fn w8(&mut self, i: usize, v: u8) {
            self.log.push(('w', i, v));
            let v = if self.stuck_tmren && i == EFCH_PM_DECODEEN { v & !EFCH_PM_DECODEEN_WDT_TMREN } else { v };
            self.regs.insert(i, v);
        }
    }
    #[derive(Default)]
    struct WMock { regs: HashMap<usize, u32>, log: Vec<(char, usize, u32)> }
    impl Wdt32 for WMock {
        fn r(&mut self, o: usize) -> u32 { let v = *self.regs.get(&o).unwrap_or(&0); self.log.push(('r', o, v)); v }
        fn w(&mut self, o: usize, v: u32) { self.log.push(('w', o, v)); self.regs.insert(o, v); }
    }
    fn writes<T: Copy>(l: &[(char, usize, T)]) -> Vec<(usize, T)> { l.iter().filter(|e| e.0 == 'w').map(|e| (e.1, e.2)).collect() }

    #[test]
    fn detect_matches_linux_layout_table() {
        assert!(is_efch_mmio(0x1022, 0x790b, 0x51));
        assert!(is_efch_mmio(0x1022, 0x790b, 0x61));
        assert!(is_efch_mmio(0x1d94, 0x790b, 0x51)); // Hygon
        assert!(!is_efch_mmio(0x1022, 0x790b, 0x50)); // older KERNCZ: efch (I/O), not MMIO
        assert!(!is_efch_mmio(0x1002, 0x4385, 0x42)); // ATI SBx00
        assert!(!is_efch_mmio(0x8086, 0x790b, 0x51));
        assert!(!is_efch_mmio(0x1022, 0x780b, 0x51)); // Hudson2
        assert!(!is_efch_mmio(0xffff, 0xffff, 0xff)); // QEMU: no device
    }

    #[test]
    fn prepare_sets_tmren_when_clear_and_picks_windows() {
        let mut pm = PmMock::default();
        pm.regs.insert(EFCH_PM_DECODEEN, 0x03);
        let r = pm_prepare(&mut pm).unwrap();
        assert_eq!(r, (0xfeb0_0000, 0)); // ISACONTROL.MMIOEN clear: no alternate
        // read, update (read+write 0x83), read back, read ISACONTROL
        assert_eq!(pm.log, vec![('r', 0, 0x03), ('r', 0, 0x03), ('w', 0, 0x83), ('r', 0, 0x83), ('r', 4, 0)]);
    }

    #[test]
    fn prepare_leaves_tmren_alone_when_already_set_and_reports_alt() {
        let mut pm = PmMock::default();
        pm.regs.insert(EFCH_PM_DECODEEN, 0x80);
        pm.regs.insert(EFCH_PM_ISACONTROL, 0x02);
        assert_eq!(pm_prepare(&mut pm), Ok((0xfeb0_0000, 0xfed8_0b00)));
        assert!(writes(&pm.log).is_empty());
    }

    #[test]
    fn prepare_fails_when_tmren_does_not_stick() {
        let mut pm = PmMock { stuck_tmren: true, ..Default::default() };
        assert_eq!(pm_prepare(&mut pm), Err(Err::EnableFailed));
    }

    #[test]
    fn timer_enable_clears_disable_bits_and_sets_1s_resolution() {
        let mut pm = PmMock::default();
        pm.regs.insert(EFCH_PM_DECODEEN3, 0xfc);
        timer_enable(&mut pm);
        assert_eq!(pm.regs[&EFCH_PM_DECODEEN3], 0xf3);
        pm.regs.insert(EFCH_PM_DECODEEN3, 0x0c);
        timer_enable(&mut pm);
        assert_eq!(pm.regs[&EFCH_PM_DECODEEN3], 0x03);
    }

    #[test]
    fn timer_init_sequence() {
        let mut w = WMock::default();
        w.regs.insert(WDT_CONTROL, WDT_START_STOP | WDT_FIRED);
        assert_eq!(timer_init(&mut w, 30), Ok(true));
        // Linux: set ACTION_RESET, write COUNT, then stop (clear START_STOP).
        assert_eq!(writes(&w.log), vec![
            (WDT_CONTROL, WDT_START_STOP | WDT_FIRED | WDT_ACTION_RESET),
            (WDT_COUNT, 30),
            (WDT_CONTROL, WDT_FIRED | WDT_ACTION_RESET),
        ]);
    }

    #[test]
    fn timer_init_refuses_disabled_hardware() {
        let mut w = WMock::default();
        w.regs.insert(WDT_CONTROL, WDT_DISABLED);
        assert_eq!(timer_init(&mut w, 30), Err(Err::HwDisabled));
        assert!(writes(&w.log).is_empty());
    }

    #[test]
    fn start_is_two_distinct_writes_trigger_last() {
        let mut w = WMock::default();
        start(&mut w);
        assert_eq!(writes(&w.log), vec![(WDT_CONTROL, WDT_START_STOP), (WDT_CONTROL, WDT_START_STOP | WDT_TRIGGER)]);
    }

    #[test]
    fn ping_sets_trigger_and_stop_clears_start() {
        let mut w = WMock::default();
        w.regs.insert(WDT_CONTROL, WDT_START_STOP | WDT_ACTION_RESET);
        ping(&mut w);
        assert_eq!(w.regs[&WDT_CONTROL], WDT_START_STOP | WDT_ACTION_RESET | WDT_TRIGGER);
        stop(&mut w);
        assert_eq!(w.regs[&WDT_CONTROL], WDT_ACTION_RESET | WDT_TRIGGER);
    }

    #[test]
    fn full_arm_order_matches_linux() {
        let mut pm = PmMock::default();
        let mut w = WMock::default();
        pm.regs.insert(EFCH_PM_DECODEEN, 0x80);
        assert_eq!(arm(&mut pm, &mut w, 45), Ok(false));
        assert_eq!(writes(&pm.log), vec![(EFCH_PM_DECODEEN3, 0x03)]);
        assert_eq!(writes(&w.log), vec![
            (WDT_CONTROL, WDT_ACTION_RESET),
            (WDT_COUNT, 45),
            (WDT_CONTROL, WDT_ACTION_RESET),
            (WDT_CONTROL, WDT_ACTION_RESET | WDT_START_STOP),
            (WDT_CONTROL, WDT_ACTION_RESET | WDT_START_STOP | WDT_TRIGGER),
        ]);
        assert_eq!(time_left(&mut w), 45);
    }

    #[test]
    fn rearm_after_lost_state_enables_decoding_first() {
        // S3 cleared both blocks: decoding and the second resolution must come back before the timer starts.
        let mut pm = PmMock::default();
        let mut w = WMock::default();
        assert_eq!(rearm(&mut pm, &mut w, 30), Ok(()));
        assert_eq!(writes(&pm.log), vec![(EFCH_PM_DECODEEN, EFCH_PM_DECODEEN_WDT_TMREN), (EFCH_PM_DECODEEN3, 0x03)]);
        assert_eq!(writes(&w.log).last(), Some(&(WDT_CONTROL, WDT_ACTION_RESET | WDT_START_STOP | WDT_TRIGGER)));
        assert_eq!(time_left(&mut w), 30);
    }

    #[test]
    fn rearm_reports_a_block_that_stays_off() {
        let mut pm = PmMock::default();
        let mut w = WMock::default();
        w.regs.insert(WDT_CONTROL, WDT_DISABLED);
        assert_eq!(rearm(&mut pm, &mut w, 30), Err(Err::HwDisabled));
    }

    #[test]
    fn knob_parsing() {
        assert_eq!(parse(""), Config { timeout_s: 0, trial_deadline_min: 0 });
        assert_eq!(parse("quiet wdt.fch=30"), Config { timeout_s: 30, trial_deadline_min: 0 });
        assert_eq!(parse("wdt.fch=0 trial.deadline=20").timeout_s, 0);
        assert_eq!(parse("trial.deadline=20"), Config { timeout_s: 60, trial_deadline_min: 20 });
        assert_eq!(parse("wdt.fch=999999").timeout_s, 0xffff);
        assert_eq!(parse("wdt.fch=1").timeout_s, MIN_KNOB_TIMEOUT_S); // too short to get a panic log out
        assert_eq!(parse("wdt.fch=11").timeout_s, 11);
        assert_eq!(parse("wdt.fch=abc").timeout_s, 0);
        assert_eq!(parse("xwdt.fch=30").timeout_s, 0);
    }

    #[test]
    fn feed_policy() {
        let min = 60 * 1_000_000_000u64;
        assert!(may_feed(false, 0, false, 99 * min, 0)); // not a trial
        assert!(may_feed(false, 10, false, 9 * min, 0)); // before the deadline
        assert!(!may_feed(false, 10, false, 10 * min, 0)); // past it, unconfirmed
        assert!(may_feed(false, 10, true, 50 * min, 0)); // confirmed
        assert!(may_feed(false, 10, false, 11 * min, 12 * min)); // commit lease holds it
        assert!(!may_feed(false, 10, false, 13 * min, 12 * min));
        assert!(!may_feed(true, 0, true, 0, 0)); // panic always stops
    }
}
