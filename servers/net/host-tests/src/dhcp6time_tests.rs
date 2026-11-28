//! DHCPv6 information refresh time: default, 600 s floor, infinity (RFC 8415 21.23).
use crate::dhcp6time::refresh_time;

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
