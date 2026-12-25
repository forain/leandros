// KVM pvclock ABI: record layout, scale normalisation, the guest-side formula against exact arithmetic, version protocol,
// the masterclock, TSC write sync and the +-250 ppm SET_TSC_KHZ window.
use kvm::x86::pvclock::*;

#[test]
fn time_info_layout_is_the_pvclock_abi() {
    let t = PvClockTimeInfo { version: 0x0102_0304, tsc_timestamp: 0x1111_2222_3333_4444, system_time: 0x5555_6666_7777_8888,
                              tsc_to_system_mul: 0x9999_aaaa, tsc_shift: -3, flags: 3 };
    let b = t.to_bytes();
    assert_eq!(b.len(), 32);
    assert_eq!(&b[0..4], &[4, 3, 2, 1]);
    assert_eq!(&b[4..8], &[0; 4]);
    assert_eq!(u64::from_le_bytes(b[8..16].try_into().unwrap()), 0x1111_2222_3333_4444);
    assert_eq!(u64::from_le_bytes(b[16..24].try_into().unwrap()), 0x5555_6666_7777_8888);
    assert_eq!(u32::from_le_bytes(b[24..28].try_into().unwrap()), 0x9999_aaaa);
    assert_eq!(b[28], 0xfd);
    assert_eq!(b[29], 3);
    assert_eq!(&b[30..32], &[0, 0]);
    assert_eq!(PvClockTimeInfo::from_bytes(&b), t);
    assert_eq!((OFF_VERSION, OFF_TSC_TIMESTAMP, OFF_SYSTEM_TIME, OFF_MUL, OFF_SHIFT, OFF_FLAGS), (0, 8, 16, 24, 28, 29));
    assert_eq!((PVCLOCK_TSC_STABLE_BIT, PVCLOCK_GUEST_STOPPED), (1, 2));
}

#[test]
fn wall_clock_layout() {
    let b = wall_clock_bytes(2, 0x6000_0000, 999_999_999);
    assert_eq!(b.len(), 12);
    assert_eq!(&b[0..4], &[2, 0, 0, 0]);
    assert_eq!(u32::from_le_bytes(b[4..8].try_into().unwrap()), 0x6000_0000);
    assert_eq!(u32::from_le_bytes(b[8..12].try_into().unwrap()), 999_999_999);
}

#[test]
fn scale_vectors() {
    // Computed independently with Python integers: mul = 10^6 * 2^(32 - shift) / khz, normalised to [2^31, 2^32).
    for (khz, mul, shift) in [(100_000u32, 2_684_354_560u32, 4i8), (1_000_000, 2_147_483_648, 1), (2_000_000, 2_147_483_648, 0),
                              (2_400_000, 3_579_139_413, -1), (2_995_200, 2_867_900_170, -1), (3_000_000, 2_863_311_530, -1),
                              (4_500_000, 3_817_748_707, -2), (5_700_000, 3_014_012_137, -2)] {
        assert_eq!(scale_for_khz(khz), Some((mul, shift)), "khz {khz}");
    }
    assert_eq!(scale_for_khz(0), None);
}

#[test]
fn scale_is_normalised_and_accurate() {
    let mut khz = 200_000u32;
    while khz < 6_000_000 {
        let (mul, shift) = scale_for_khz(khz).unwrap();
        assert!(mul >= 1 << 31, "khz {khz}");
        // Within 2^-30 of exact for deltas up to a day of ticks.
        for secs in [1u64, 60, 3600, 86_400] {
            let delta = secs * khz as u64 * 1000;
            let exact = ticks_to_ns(delta, khz);
            let got = scale_delta(delta, mul, shift);
            let err = exact.abs_diff(got);
            assert!(err <= exact / (1 << 30) + 1, "khz {khz} secs {secs}: exact {exact} got {got}");
        }
        khz += 137_777;
    }
}

#[test]
fn version_protocol() {
    for v in [0u32, 2, 100, 0xffff_fffe] {
        let b = version_begin(v);
        assert_eq!(b & 1, 1, "begin is odd");
        let e = version_end(b);
        assert_eq!(e & 1, 0, "end is even");
        assert_ne!(e, v, "a reader of the old version retries");
    }
    // An odd version left behind by a torn update still ends even.
    assert_eq!(version_end(version_begin(7)) & 1, 0);
}

#[test]
fn master_clock_is_linear_and_settable() {
    let mut m = Master { tsc0: 1_000_000, ns0: 0, khz: 3_000_000 };
    assert_eq!(m.ns_at(1_000_000), 0);
    assert_eq!(m.ns_at(1_000_000 + 3_000_000_000), 1_000_000_000);
    m.set(5_000_000_000, 7_000_000_000);
    assert_eq!(m.ns_at(7_000_000_000), 5_000_000_000);
    assert_eq!(m.ns_at(7_000_000_000 + 3_000_000), 5_001_000_000);
}

#[test]
fn record_reads_back_the_masterclock() {
    let m = Master { tsc0: 123_456_789, ns0: 42_000_000_000, khz: 2_995_200 };
    let off = 0u64.wrapping_sub(m.tsc0);
    let host_now = m.tsc0 + 9_000_000;
    let r = m.record(host_now, off, PVCLOCK_TSC_STABLE_BIT, 2).unwrap();
    assert_eq!(r.flags, 1);
    assert_eq!(r.tsc_timestamp, host_now.wrapping_add(off));
    // A guest TSC reading 10 seconds later: the record and the masterclock agree to well under a microsecond.
    let later = host_now + 10 * 2_995_200_000;
    let want = m.ns_at(later);
    let got = r.read_ns(later.wrapping_add(off));
    assert!(want.abs_diff(got) < 100, "want {want} got {got}");
    assert_eq!(Master { khz: 0, ..m }.record(host_now, off, 0, 2), None);
}

#[test]
fn tsc_sync_shares_the_offset_inside_the_window() {
    let khz = 3_000_000u32;
    let mut s = TscSync::default();
    let (o0, m0) = s.write(0, 1_000, 5_000_000_000, khz);
    assert!(!m0);
    assert_eq!(o0, 0u64.wrapping_sub(5_000_000_000));
    // The second vCPU's reset write of 0, 3 ms later: matched, same offset (so both read the same guest TSC).
    let (o1, m1) = s.write(0, 1_000 + 3_000_000, 5_000_000_000 + 9_000_000, khz);
    assert!(m1);
    assert_eq!(o1, o0);
    // A value one ms of ticks past what the elapsed time implies is still a match.
    let (o2, m2) = s.write(9_000_000 + 3_000, 1_000 + 3_000_000, 5_009_003_000, khz);
    assert!(m2 && o2 == o0);
    // A write far from the expected value starts a new base.
    let (o3, m3) = s.write(50_000_000_000, 1_000 + 4_000_000, 5_012_000_000, khz);
    assert!(!m3);
    assert_eq!(o3, 50_000_000_000u64.wrapping_sub(5_012_000_000));
    // Outside the one-second window even an agreeing value is a new base.
    let (_, m4) = s.write(50_000_000_000 + 4_500_000_000, 1_000 + 1_500_000_000 + 4_000_000, 9_000_000_000, khz);
    assert!(!m4);
}

#[test]
fn set_tsc_khz_window_is_250_ppm() {
    let host = 2_995_200u32;
    assert!(tsc_khz_ok(host, host));
    assert!(tsc_khz_ok(host + 748, host));   // 249.7 ppm
    assert!(!tsc_khz_ok(host + 750, host));  // 250.4 ppm
    assert!(tsc_khz_ok(host - 748, host));
    assert!(!tsc_khz_ok(host - 750, host));
    assert!(!tsc_khz_ok(0, host) && !tsc_khz_ok(host, 0));
    assert!(!tsc_khz_ok(2_000_000, host));
}

/// A host whose TSCs differ from CPU to CPU: each line is made from the monotonic clock and agrees with it.
#[test]
fn clock_without_a_common_tsc() {
    let mut b = MonoBase { mono0: 1_000 };
    let (cpu0, cpu1) = (b.line(5_000_000, 3_000, 2_000_000), b.line(77, 4_000, 2_000_000));
    assert_eq!((cpu0.ns_at(5_000_000), cpu1.ns_at(77)), (2_000, 3_000));
    assert_eq!(cpu1.ns_at(77 + 2_000), 4_000, "1000 ns at 2 GHz");
    b.set(1_000_000, 10_000);
    assert_eq!(b.line(9, 10_500, 2_000_000).ns_at(9), 1_000_500);
}

#[test]
fn tsc_scaling() {
    let host = 3_000_000;
    assert_eq!(tsc_ratio(host, host), Some(RATIO_ONE));
    assert_eq!(tsc_ratio(1_500_000, host), Some(RATIO_ONE / 2));
    assert_eq!(tsc_ratio(host, 0), None);
    assert_eq!(tsc_ratio(0, host), None);
    assert_eq!(tsc_ratio(u32::MAX, 1_000), None, "more than eight bits before the point");
    assert_eq!(scale_tsc(1000, RATIO_ONE / 2), 500);
    assert_eq!(scale_tsc(u64::MAX, RATIO_ONE), u64::MAX);
    // A guest at half the rate reads the same time from its record as the host has.
    let m = Master { tsc0: 1_000, ns0: 7, khz: host };
    let r = tsc_ratio(1_500_000, host).unwrap();
    let rec = m.record_scaled(3_001_000, scale_tsc(3_001_000, r), 1_500_000, 0, 1).unwrap();
    let later = 3_001_000 + 3_000_000_000;
    assert!(rec.read_ns(scale_tsc(later, r)).abs_diff(m.ns_at(later)) < 10);
    // Two vCPUs at different rates do not share an offset.
    let mut s = TscSync::default();
    s.write(5_000, 10, 1_000, host);
    assert!(s.write(5_000, 11, 1_000, host).1);
    assert!(!s.write(5_000, 12, 500, 1_500_000).1);
}

#[test]
fn stable_flag_needs_one_rate_and_one_offset() {
    // Same rate, same offset: one clock. Absent vCPUs (rate 0) do not count.
    assert!(one_clock(&[2_000_000, 2_000_000, 0], &[5, 5, 99]));
    // Same rate, different offsets (a guest wrote one vCPU's TSC or TSC_ADJUST): not one clock.
    assert!(!one_clock(&[2_000_000, 2_000_000], &[5, 6]));
    // Different rates.
    assert!(!one_clock(&[2_000_000, 1_000_000], &[5, 5]));
    assert!(one_clock(&[0, 0], &[1, 2]));
}
