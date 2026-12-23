//! DHCPv6 information refresh time: default, 600 s floor, infinity (RFC 8415 21.23);
//! retransmission times and counts (RFC 8415 7.6).
use crate::dhcp6time::{elapsed, exhausted, for_client, names_server, refresh_time, renew_times, rexmit_after, spread, INFO_REQUEST, REBIND, RENEW, REQUEST, SOLICIT};

const SEC: u64 = 1_000_000_000;
const NOW: u64 = 1_000;

#[test]
fn absent_gives_default_86400() {
    assert_eq!(refresh_time(None, NOW), NOW + 86400 * SEC);
}

#[test]
fn below_floor_is_600() {
    for v in [0u32, 1, 30, 599] {
        assert_eq!(refresh_time(Some(v), NOW), NOW + 600 * SEC, "v={v}");
    }
    assert_eq!(refresh_time(Some(600), NOW), NOW + 600 * SEC);
}

#[test]
fn large_value_passes_through() {
    assert_eq!(refresh_time(Some(5000), NOW), NOW + 5000 * SEC);
    assert_eq!(refresh_time(Some(601), NOW), NOW + 601 * SEC);
    assert_eq!(refresh_time(Some(u32::MAX - 1), NOW), NOW + (u32::MAX as u64 - 1) * SEC);
}

#[test]
fn all_ones_is_infinity() {
    assert_eq!(refresh_time(Some(u32::MAX), NOW), u64::MAX);
}

#[test]
fn near_max_now_saturates() {
    assert_eq!(refresh_time(None, u64::MAX - 5), u64::MAX);
}

fn secs(msg: u8, n: u8) -> Vec<u64> { (1..=n).map(|i| rexmit_after(msg, i) / SEC).collect() }

#[test]
fn retransmission_doubles_up_to_the_maximum() {
    for m in [SOLICIT, INFO_REQUEST] {
        assert_eq!(secs(m, 14), [1, 2, 4, 8, 16, 32, 64, 128, 256, 512, 1024, 2048, 3600, 3600]);
    }
    assert_eq!(secs(REQUEST, 7), [1, 2, 4, 8, 16, 30, 30]);
    for m in [RENEW, REBIND] { assert_eq!(secs(m, 8), [10, 20, 40, 80, 160, 320, 600, 600]); }
    // The transmission counter saturates: the interval stays at the maximum.
    assert_eq!(rexmit_after(SOLICIT, u8::MAX), 3600 * SEC);
}

#[test]
fn only_a_request_is_given_up() {
    for m in [SOLICIT, INFO_REQUEST, RENEW, REBIND] { assert!(!exhausted(m, u8::MAX)); }
    assert!(!exhausted(REQUEST, 9));
    assert!(exhausted(REQUEST, 10));
}

/// The random factor: 90 to 110 %, and the first Solicit is never repeated early.
#[test]
fn spread_of_the_repeat_times() {
    for t in [SEC, 30 * SEC, 3600 * SEC] {
        let (lo, hi) = (spread(t, 0, REQUEST, 1), spread(t, 255, REQUEST, 1));
        assert_eq!(lo, t - t / 10);
        assert!(hi > t + t / 11 && hi <= t + t / 10, "{hi}");
        assert!(spread(t, 0, SOLICIT, 1) >= t);
        assert!(spread(t, 255, SOLICIT, 1) <= t + t / 10);
        assert_eq!(spread(t, 0, SOLICIT, 2), lo);
    }
}

/// Elapsed Time counts from the first transmission and stops at its largest value.
#[test]
fn elapsed_time() {
    assert_eq!(elapsed(5 * SEC, 5 * SEC), 0);
    assert_eq!(elapsed(5 * SEC, 8 * SEC), 300);
    assert_eq!(elapsed(5 * SEC, 5000 * SEC), 0xffff);
    assert_eq!(elapsed(5 * SEC, 0), 0);
}

/// Only messages for one server name it.
#[test]
fn server_identifier() {
    let named: Vec<u8> = (0..=11).filter(|m| names_server(*m)).collect();
    assert_eq!(named, [REQUEST, RENEW]);
}

/// An answer names this client and its server.
#[test]
fn whose_answer() {
    let (me, server, long) = ([0u8, 3, 0, 1, 2, 0, 0, 0, 0, 5], [0u8, 3, 0, 1, 2, 0xaa, 0, 0, 0, 0x77], [1u8; 131]);
    let (c, s) = ((1u16, &me[..]), (2u16, &server[..]));
    assert!(for_client(&[c, s], &me));
    assert!(for_client(&[(23, &[0; 16]), s, c], &me));
    for bad in [&[][..], &[c], &[s], &[(1, &server[..]), s], &[(1, &me[..9]), s], &[(1, &[][..]), s], &[c, (2, &[][..])], &[c, (2, &long[..])]] {
        assert!(!for_client(bad, &me), "{bad:?}");
    }
}

#[test]
fn renewal_times() {
    // As given, or from the lifetime; T2 never before T1.
    assert_eq!(renew_times(2, 5, 3600, false), (2, 5));
    assert_eq!(renew_times(1800, 2880, 3600, true), (1800, 2880));
    assert_eq!(renew_times(0, 0, 3600, false), (1800, 2880));
    assert_eq!(renew_times(100, 50, 3600, false), (100, 100));
    // Never at once, and not again and again.
    assert_eq!(renew_times(0, 0, 1, false), (1, 1));
    for t in [0, 1, 9] { assert_eq!(renew_times(t, t, 1, true), (10, 10)); }
    assert_eq!(renew_times(u32::MAX, u32::MAX, u32::MAX, true), (u32::MAX as u64, u32::MAX as u64));
}
