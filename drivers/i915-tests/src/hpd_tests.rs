//! Host tests for `drivers/src/kms_hpd.rs`: pulse decode, debounce/settle verdicts, storm gate, epoch.

use crate::kms_hpd::*;

#[test]
fn decode_every_port_pattern() {
    for b in 0..4u32 { for c in 0..4u32 { for d in 0..4u32 {
        let s = b | c << 8 | d << 16;
        let r = decode(s);
        let e = |v: u32| match v { 0 => Pulse::None, 1 => Pulse::Short, _ => Pulse::Long };
        assert_eq!(r, [e(b), e(c), e(d)], "status {s:#x}");
    }}}
}

#[test]
fn decode_ignores_other_bits_and_port_e() {
    assert_eq!(decode(1 << 31 | 1 << 4), [Pulse::None; 3]);
    assert_eq!(decode_e(2), Pulse::Long);
    assert_eq!(decode_e(1), Pulse::Short);
    assert_eq!(decode_e(0xfc), Pulse::None);
}

#[test]
fn unplug_is_immediate_without_own_modeset() {
    let mut h = Hpd::new(Params::DEFAULT);
    assert_eq!(h.verdict(1, false, true, 5000, false), Verdict::Reprobe);
    assert_eq!(h.verdict(1, true, false, 5000, false), Verdict::Reprobe);
}

#[test]
fn settle_only_after_own_modeset() {
    let mut h = Hpd::new(Params::DEFAULT);
    h.note_modeset(1, 1000);
    assert_eq!(h.verdict(1, false, true, 3600, false), Verdict::Settle { ms: 200 });
    // another port is unaffected
    assert_eq!(h.verdict(2, false, true, 3600, false), Verdict::Reprobe);
    // old modeset (> 10 s) no longer counts
    assert_eq!(h.verdict(1, false, true, 11_001, false), Verdict::Reprobe);
    // came back during the settle: absorbed; still low: real unplug
    h.note_modeset(1, 20_000);
    assert_eq!(h.verdict(1, true, true, 24_100, true), Verdict::Absorbed);
    assert_eq!(h.verdict(1, false, true, 24_100, true), Verdict::Reprobe);
}

#[test]
fn storm_masks_after_limit_and_rearms() {
    let mut h = Hpd::new(Params::DEFAULT);
    for i in 0..50 { assert_eq!(h.pulse(2, 100 + i), Storm::No); }
    assert_eq!(h.pulse(2, 200), Storm::Masked);
    assert!(h.masked(2) && !h.masked(1));
    assert_eq!(h.pulse(2, 201), Storm::Ignored);
    assert_eq!(h.storms(2), 1);
    assert_eq!(h.rearm_due(100_000), 0);
    assert_eq!(h.rearm_due(120_200), 1 << 2);
    assert!(!h.masked(2));
    assert_eq!(h.pulse(2, 121_000), Storm::No);
}

#[test]
fn slow_pulses_never_storm() {
    let mut h = Hpd::new(Params::DEFAULT);
    for i in 0..500u64 { assert_eq!(h.pulse(1, i * 100), Storm::No); }
}

#[test]
fn masked_pin_polls_every_10s() {
    let mut h = Hpd::new(Params::DEFAULT);
    for i in 0..51 { h.pulse(3, i); }
    assert!(h.masked(3));
    assert_eq!(h.poll_due(5000), 0);
    assert_eq!(h.poll_due(10_100), 1 << 3);
    assert_eq!(h.poll_due(11_000), 0);
    assert_eq!(h.poll_due(20_200), 1 << 3);
}

#[test]
fn epoch_moves_on_edid_swap_with_same_mode_count() {
    let a = ConnSig { connected: true, edid_hash: fnv1a(&[1, 2, 3]), nmodes: 5, dp_khz: 0 };
    let b = ConnSig { edid_hash: fnv1a(&[1, 2, 4]), ..a };
    assert!(!epoch_changed(&a, &a));
    assert!(epoch_changed(&a, &b));
    assert!(epoch_changed(&a, &ConnSig { connected: false, ..a }));
    assert!(epoch_changed(&a, &ConnSig { nmodes: 6, ..a }));
    assert!(epoch_changed(&a, &ConnSig { dp_khz: 540_000, ..a }));
    assert_eq!(fnv1a(&[]), 0);
}

#[test]
fn storm_counts_raw_pulses_merged_into_one_wake() {
    // The thread wakes once per 100 ms debounce; 8 raw pulses per wake is 80/s, over the 50/s gate.
    let mut h = Hpd::new(Params::DEFAULT);
    let mut masked = false;
    for w in 0..10u64 { if h.pulse_n(2, 8, 100 + w * 100) == Storm::Masked { masked = true; break; } }
    assert!(masked, "a storm of merged pulses must reach the gate");
    // One merged pulse per wake (the old count) at 10 wakes/s never would.
    let mut h = Hpd::new(Params::DEFAULT);
    for w in 0..100u64 { assert_eq!(h.pulse_n(2, 1, 100 + w * 100), Storm::No); }
}

#[test]
fn flap_window_is_short_and_persisting_low_is_an_unplug() {
    let p = Params::DEFAULT;
    assert!(p.settle_ms + p.debounce_ms <= 500, "unplug latency inside the post-modeset window");
    let mut h = Hpd::new(p);
    h.note_modeset(1, 1000);
    // Unplug 3 s after the plug: low inside the post-modeset window waits only the flap window.
    let Verdict::Settle { ms } = h.verdict(1, false, true, 4000, false) else { panic!("settle") };
    assert_eq!(ms, p.settle_ms);
    // Still low after it: real unplug, reported at once.
    assert_eq!(h.verdict(1, false, true, 4000 + ms, true), Verdict::Reprobe);
    // A monitor flap that returns high within the window is absorbed.
    assert_eq!(h.verdict(1, true, true, 4000 + ms, true), Verdict::Absorbed);
}

#[test]
fn edid_retry_backoff_is_100_200_400_800() {
    let d: Vec<u64> = (1..=4).map(edid_retry_delay_ms).collect();
    assert_eq!(d, [100, 200, 400, 800]);
    assert_eq!(edid_retry_delay_ms(9), 800);
}

#[test]
fn failed_edid_with_hpd_high_keeps_previous_state_until_retries_run_out() {
    for f in 1..PROBE_ATTEMPTS { assert!(keep_previous(true, false, true, f), "fail {f}"); }
    // Last attempt fails too: believe it.
    assert!(!keep_previous(true, false, true, PROBE_ATTEMPTS));
    // Clean read, HPD low, or never connected: report normally.
    assert!(!keep_previous(true, true, true, 1));
    assert!(!keep_previous(false, false, true, 1));
    assert!(!keep_previous(true, false, false, 1));
}

#[test]
fn kept_state_raises_no_epoch_and_a_new_edid_or_hpd_low_does() {
    let prev = ConnSig { connected: true, edid_hash: 0xabcd, nmodes: 12, dp_khz: 0 };
    // Kept: the signature is the previous one, so no uevent.
    assert!(!epoch_changed(&prev, &prev));
    // Retry succeeds with the same EDID: still nothing to report.
    assert!(!epoch_changed(&prev, &ConnSig { ..prev }));
    // Different EDID, or HPD low (disconnected), is reported.
    assert!(epoch_changed(&prev, &ConnSig { edid_hash: 0x1234, ..prev }));
    assert!(epoch_changed(&prev, &ConnSig { connected: false, edid_hash: 0, nmodes: 0, dp_khz: 0 }));
}
