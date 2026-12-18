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
    assert_eq!(h.verdict(1, false, true, 3600, false), Verdict::Settle { ms: 4000 });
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
