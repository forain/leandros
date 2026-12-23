//! Host tests: `wdtcore.rs` included verbatim.
#[path = "../../src/wdtcore.rs"]
pub mod core_;

#[cfg(test)]
mod tests {
    use super::core_::*;

    #[test]
    fn ioctl_numbers_match_linux() {
        assert_eq!(WDIOC_GETSUPPORT, 0x8028_5700);
        assert_eq!(WDIOC_GETSTATUS, 0x8004_5701);
        assert_eq!(WDIOC_GETBOOTSTATUS, 0x8004_5702);
        assert_eq!(WDIOC_SETOPTIONS, 0x8004_5704);
        assert_eq!(WDIOC_KEEPALIVE, 0x8004_5705);
        assert_eq!(WDIOC_SETTIMEOUT, 0xC004_5706);
        assert_eq!(WDIOC_GETTIMEOUT, 0x8004_5707);
        assert_eq!(WDIOC_GETTIMELEFT, 0x8004_570A);
    }

    #[test]
    fn idle_dog_never_blocks_kernel_feeding() {
        let d = Dog::new();
        assert!(!d.is_armed());
        assert!(d.kernel_may_feed(u64::MAX));
        assert!(!d.expired(u64::MAX));
    }

    #[test]
    fn open_arms_and_is_exclusive() {
        let mut d = Dog::new();
        d.open(1000).unwrap();
        assert!(d.is_armed());
        assert_eq!(d.open(1001), Err(EBUSY));
        assert!(d.kernel_may_feed(1000 + 59_999));
        assert!(!d.kernel_may_feed(1000 + 60_000));
    }

    #[test]
    fn write_pings_and_defers_the_deadline() {
        let mut d = Dog::new();
        d.open(0).unwrap();
        d.write(b"\0", 50_000);
        assert!(d.kernel_may_feed(100_000));
        assert!(!d.kernel_may_feed(110_000));
        d.write(b"", 109_000); // empty write is not a ping
        assert!(!d.kernel_may_feed(110_000));
    }

    #[test]
    fn magic_close_disarms() {
        let mut d = Dog::new();
        d.open(0).unwrap();
        d.write(b"x", 10);
        d.write(b"V", 20);
        assert_eq!(d.release(30), Release::Stopped);
        assert!(!d.is_armed());
        assert!(d.kernel_may_feed(10_000_000));
        d.open(40).unwrap(); // reopenable
    }

    #[test]
    fn a_write_after_the_magic_char_cancels_it() {
        let mut d = Dog::new();
        d.open(0).unwrap();
        d.write(b"V", 1);
        d.write(b"x", 2);
        assert_eq!(d.release(3), Release::Unclean);
        assert!(d.is_armed());
    }

    #[test]
    fn unclean_close_keeps_the_deadline_running() {
        let mut d = Dog::new();
        d.open(0).unwrap();
        assert_eq!(d.release(5_000), Release::Unclean);
        assert!(d.is_armed() && !d.is_held());
        assert!(d.kernel_may_feed(64_999));
        assert!(!d.kernel_may_feed(65_000)); // 5 s ping at release + 60 s
        // a successor feeder takes over in time
        d.open(60_000).unwrap();
        assert!(d.kernel_may_feed(100_000));
    }

    #[test]
    fn settimeout_range_and_ping() {
        let mut d = Dog::new();
        d.open(0).unwrap();
        assert_eq!(d.set_timeout(0, 10), Err(EINVAL));
        assert_eq!(d.set_timeout(-5, 10), Err(EINVAL));
        assert_eq!(d.set_timeout(70_000, 10), Err(EINVAL));
        assert_eq!(d.set_timeout(2, 10_000), Ok(2));
        assert!(d.kernel_may_feed(11_999));
        assert!(d.expired(12_000));
        assert_eq!(d.time_left_s(10_500), 1);
    }

    #[test]
    fn setoptions_disable_enable() {
        let mut d = Dog::new();
        d.open(0).unwrap();
        d.options(WDIOS_DISABLECARD, 1).unwrap();
        assert!(d.kernel_may_feed(u64::MAX));
        d.options(WDIOS_ENABLECARD, 100).unwrap();
        assert!(d.is_armed());
        assert_eq!(d.options(0x40, 0), Err(EINVAL));
    }

    #[test]
    fn support_struct_layout() {
        let b = support(b"Software Watchdog");
        assert_eq!(u32::from_le_bytes(b[0..4].try_into().unwrap()), 0x8000 | 0x100 | 0x80);
        assert_eq!(&b[8..25], b"Software Watchdog");
        assert_eq!(b[25], 0);
    }

    #[test]
    fn a_shutdown_deadline_replaces_the_feeders() {
        // no shutdown: only an armed, overdue feeder stops the feed
        assert!(may_feed(false, 0, 0, u64::MAX));
        assert!(may_feed(true, 60_000, 0, 59_999));
        assert!(!may_feed(true, 60_000, 0, 60_000));
        // the feeder closed the device before reboot(2): the shutdown is still bounded
        assert!(may_feed(false, 0, 300_000, 299_999));
        assert!(!may_feed(false, 0, 300_000, 300_000));
        // a feeder that still pings cannot extend it, a killed one cannot shorten it
        assert!(!may_feed(true, 900_000, 300_000, 300_000));
        assert!(may_feed(true, 10_000, 300_000, 200_000));
    }

    const S: u64 = 1_000_000_000;

    #[test]
    fn backstop_trips_only_for_an_armed_unconfirmed_trial_past_its_time() {
        // deadline 900 s + 60 s grace = backstop 960 s
        assert!(!backstop_due(false, false, 960, 0, 5000 * S), "not a trial");
        assert!(!backstop_due(true, true, 960, 0, 5000 * S), "confirmed");
        assert!(!backstop_due(true, false, 0, 0, 5000 * S), "no backstop set");
        assert!(!backstop_due(true, false, 960, 0, 959 * S));
        assert!(backstop_due(true, false, 960, 0, 960 * S));
    }

    #[test]
    fn backstop_waits_for_a_commit_lease_plus_grace() {
        // a commit holds the deadline until t=1000 s; backstop waits for 1060 s
        assert!(!backstop_due(true, false, 960, 1000 * S, 1059 * S));
        assert!(backstop_due(true, false, 960, 1000 * S, 1060 * S));
    }
}
