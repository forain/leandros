//! Host tests: `pvwatch.rs` included verbatim.
#[path = "../../src/pvwatch.rs"]
pub mod pvwatch;

#[cfg(test)]
mod tests {
    use super::pvwatch::*;

    /// 2.5 GHz: ns = cycles * 0.4 = ((cycles >> 1) * mul) >> 32 with mul = 0.8 * 2^32.
    const MUL: u32 = 3_435_973_837;
    const SHIFT: i8 = -1;
    const LIMIT: u64 = 25_000; // 10 us

    /// The record of a vCPU whose TSC runs `ahead` cycles before the BSP's, written at host time `ns`.
    fn rec(ns: u64, ahead: i64) -> Snap {
        Snap { ts: (ns / 2 * 5).wrapping_add(ahead as u64), st: ns, mul: MUL, shift: SHIFT, flags: FLAG_STABLE, ver: 2 }
    }

    #[test]
    fn records_written_minutes_apart_agree() {
        // The host refreshes them at least every 300 s.
        let s0 = rec(1_000_000_000, 0);
        for (ns, ahead) in [(1_000_000_000u64, 0i64), (301_000_000_000, 0), (301_000_000_000, 1_500), (0, -1_500)] {
            assert_eq!(judge(&s0, &rec(ns, ahead), LIMIT), Verdict::Coherent, "{ns} {ahead}");
        }
    }

    #[test]
    fn delta_has_the_sign_sync_ap_adds() {
        let s0 = rec(1_000_000_000, 0);
        assert!((delta(&s0, &rec(1_000_000_000, 100_000)) + 100_000).abs() <= 2);
        assert!((delta(&s0, &rec(2_000_000_000, -100_000)) - 100_000).abs() <= 10);
    }

    #[test]
    fn skew_and_lost_stable_flag_are_seen() {
        let s0 = rec(5_000_000_000, 0);
        assert_eq!(judge(&s0, &rec(5_000_000_000, 30_000), LIMIT), Verdict::Skewed);
        assert_eq!(judge(&s0, &rec(5_000_000_000, -30_000), LIMIT), Verdict::Skewed);
        let mut si = rec(5_000_000_000, 0);
        si.flags = 0;
        assert_eq!(judge(&s0, &si, LIMIT), Verdict::Unstable);
        assert_eq!(judge(&si, &s0, LIMIT), Verdict::Unstable);
    }

    #[test]
    fn rate_change_ignores_remeasuring() {
        assert!(!rate_changed((MUL, SHIFT), (MUL, SHIFT)));
        assert!(!rate_changed((MUL, SHIFT), (MUL + MUL / 5000, SHIFT)));
        assert!(rate_changed((MUL, SHIFT), (MUL - MUL / 1000, SHIFT)));
        // The same rate written with another shift.
        assert!(!rate_changed((1 << 31, 1), (1 << 30, 2)));
        assert!(!rate_changed((MUL, SHIFT), (0, 0)));
    }

    #[test]
    fn one_odd_check_changes_nothing() {
        let mut w = Watch::new();
        for _ in 0..10 {
            assert_eq!(w.step(Verdict::Skewed, || true), None);
            assert_eq!(w.step(Verdict::Skewed, || true), None);
            assert_eq!(w.step(Verdict::Coherent, || true), None);
        }
    }

    #[test]
    fn degrades_once_and_recovers_slowly() {
        let mut w = Watch::new();
        assert_eq!(w.step(Verdict::Skewed, || true), None);
        assert_eq!(w.step(Verdict::Skewed, || true), None);
        assert_eq!(w.step(Verdict::Skewed, || true), Some(true));
        assert_eq!(w.step(Verdict::Skewed, || true), None);
        for _ in 0..GOOD - 1 { assert_eq!(w.step(Verdict::Coherent, || true), None); }
        assert_eq!(w.step(Verdict::Skewed, || true), None); // counts from the start again
        for _ in 0..GOOD - 1 { assert_eq!(w.step(Verdict::Coherent, || true), None); }
        assert_eq!(w.step(Verdict::Coherent, || true), Some(false));
        // A lost promise counts at once.
        assert_eq!(w.step(Verdict::Unstable, || true), Some(true));
    }

    #[test]
    fn stays_degraded_until_the_plain_clock_has_caught_up() {
        let mut w = Watch::new();
        assert_eq!(w.step(Verdict::Unstable, || true), Some(true));
        for _ in 0..600 { assert_eq!(w.step(Verdict::Coherent, || false), None); }
        assert_eq!(w.step(Verdict::Coherent, || true), Some(false));
        // Being past it is not enough: the checks count as before.
        assert_eq!(w.step(Verdict::Unstable, || true), Some(true));
        for _ in 0..GOOD - 1 { assert_eq!(w.step(Verdict::Coherent, || true), None); }
        assert_eq!(w.step(Verdict::Skewed, || true), None);
        assert_eq!(w.step(Verdict::Coherent, || true), None);
    }
}
