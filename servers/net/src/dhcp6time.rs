//! DHCPv6 information refresh time (option 32). Pure logic, compiled into the host tests in
//! `servers/net/host-tests` via `#[path]`.

const SEC: u64 = 1_000_000_000;
/// OPTION_INFORMATION_REFRESH_TIME default and floor (RFC 8415 21.23, RFC 4242).
const REFRESH_DEFAULT: u64 = 86400;
const REFRESH_MIN: u64 = 600;

/// Absolute time of the next stateless refresh from option 32 (`opt`, none = default), floored at 600 s.
/// 0xffffffff means infinity (never refresh).
pub(crate) fn refresh_time(opt: Option<u32>, now: u64) -> u64 {
    let r = opt.map(|v| v as u64).unwrap_or(REFRESH_DEFAULT);
    if r == u32::MAX as u64 { u64::MAX } else { now.saturating_add(r.max(REFRESH_MIN) * SEC) }
}
