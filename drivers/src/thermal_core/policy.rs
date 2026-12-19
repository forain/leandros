//! Critical-temperature policy of the thermal core (lane thermcrit, orch/designs/lapthermal.md section 5.1).
//!
//! Pure decision rules (host-testable) and the polling thread `kthermald` that applies them. A zone with a valid
//! critical trip is sampled every `poll_ms` (default 5 s), every second once it is within 5 C of the trip or has
//! a pending over-temperature sample. The reading must be valid and >= crit on two consecutive samples 1 s apart
//! (one glitching EC read must not power the machine off); a single reading >= crit + 10 C (and <= 200 C) acts at once. The
//! action is `hw_protection_poweroff` (orderly SIGUSR2 to init plus a kernel fallback), once.
//! Knobs: `thermal.crit_action=poweroff|log` (default poweroff).

pub const IMMEDIATE_MARGIN_MC: i32 = 10_000;
pub const NEAR_MARGIN_MC: i32 = 5_000;
pub const SECOND_SAMPLE_MS: u64 = 1_000;
pub const DEFAULT_POLL_MS: u64 = 5_000;
/// A critical trip outside 0 < T <= 200 C is firmware garbage (`_CRT` = 0, 0xffffffff) and is ignored.
pub const MAX_CRIT_MC: i32 = 200_000;

pub fn valid_crit(mc: i32) -> bool { mc > 0 && mc <= MAX_CRIT_MC }

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Verdict { Ok, Pending, Trip }

/// Feed one sample (`Err` = invalid reading). `streak` counts consecutive samples at or above `crit`.
pub fn judge(crit: i32, reading: Result<i32, i32>, streak: &mut u32) -> Verdict {
    if !valid_crit(crit) { *streak = 0; return Verdict::Ok; }
    match reading {
        // A reading above any plausible silicon temperature is a bus glitch (all-ones MMIO, EC garbage): invalid.
        Ok(t) if t > MAX_CRIT_MC => { *streak = 0; Verdict::Ok }
        Ok(t) if t >= crit.saturating_add(IMMEDIATE_MARGIN_MC) => Verdict::Trip,
        Ok(t) if t >= crit => { *streak += 1; if *streak >= 2 { Verdict::Trip } else { Verdict::Pending } }
        _ => { *streak = 0; Verdict::Ok }
    }
}

/// Next sampling delay for a zone after a sample.
pub fn next_delay_ms(crit: i32, reading: Result<i32, i32>, streak: u32, poll_ms: u32) -> u64 {
    let near = matches!(reading, Ok(t) if t >= crit.saturating_sub(NEAR_MARGIN_MC));
    if streak > 0 || near { SECOND_SAMPLE_MS } else if poll_ms > 0 { poll_ms as u64 } else { DEFAULT_POLL_MS }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum CritAction { Poweroff, Log }

pub fn parse_action(cmdline: &str) -> CritAction {
    let w = cmdline.split_ascii_whitespace().filter_map(|t| t.strip_prefix("thermal.crit_action=")).last();
    if w == Some("log") { CritAction::Log } else { CritAction::Poweroff }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn two_samples() {
        let mut s = 0;
        assert_eq!(judge(95_000, Ok(96_000), &mut s), Verdict::Pending);
        assert_eq!(judge(95_000, Ok(96_000), &mut s), Verdict::Trip);
    }
    #[test]
    fn glitch_resets() {
        let mut s = 0;
        assert_eq!(judge(95_000, Ok(96_000), &mut s), Verdict::Pending);
        assert_eq!(judge(95_000, Ok(50_000), &mut s), Verdict::Ok);
        assert_eq!(judge(95_000, Ok(96_000), &mut s), Verdict::Pending);
        assert_eq!(judge(95_000, Err(-5), &mut s), Verdict::Ok);
        assert_eq!(s, 0);
    }
    #[test]
    fn immediate_and_below() {
        let mut s = 0;
        assert_eq!(judge(95_000, Ok(94_999), &mut s), Verdict::Ok);
        assert_eq!(judge(95_000, Ok(105_000), &mut s), Verdict::Trip);
    }
    #[test]
    fn implausible_reading_is_a_glitch() {
        let mut s = 1;
        assert_eq!(judge(95_000, Ok(205_500), &mut s), Verdict::Ok);
        assert_eq!(s, 0);
        assert_eq!(judge(95_000, Ok(i32::MAX), &mut s), Verdict::Ok);
        assert_eq!(judge(95_000, Ok(200_000), &mut s), Verdict::Trip);
    }
    #[test]
    fn invalid_crit_ignored() {
        let mut s = 0;
        for c in [0, -1, i32::MIN, 250_000, 0x7fff_ffff] { assert_eq!(judge(c, Ok(120_000), &mut s), Verdict::Ok); }
    }
    #[test]
    fn cadence_and_knob() {
        assert_eq!(next_delay_ms(95_000, Ok(40_000), 0, 0), 5_000);
        assert_eq!(next_delay_ms(95_000, Ok(91_000), 0, 0), 1_000);
        assert_eq!(next_delay_ms(95_000, Ok(40_000), 1, 0), 1_000);
        assert_eq!(parse_action("a thermal.crit_action=log"), CritAction::Log);
        assert_eq!(parse_action("a"), CritAction::Poweroff);
    }
}
