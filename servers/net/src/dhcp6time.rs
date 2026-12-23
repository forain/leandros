//! DHCPv6 timers: information refresh time (option 32) and message retransmission. Pure logic, compiled into the host tests in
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

/// Message types the client sends.
pub(crate) const SOLICIT: u8 = 1;
pub(crate) const REQUEST: u8 = 3;
pub(crate) const RENEW: u8 = 5;
pub(crate) const REBIND: u8 = 6;
pub(crate) const INFO_REQUEST: u8 = 11;

/// Wait before discovery starts over after a server refused (the client must limit its rate then,
/// RFC 8415 18.2.10.1).
#[allow(dead_code)] // shared source: only the kernel build uses it
pub(crate) const REFUSED_WAIT: u64 = 60 * SEC;

/// Time to wait for an answer to transmission number `sent` (1 = the first) of message `msg`: the
/// initial time, doubled each time up to the maximum (RFC 8415 7.6 and 15, without the random factor).
pub(crate) fn rexmit_after(msg: u8, sent: u8) -> u64 {
    let (irt, mrt) = match msg {
        REQUEST => (1, 30),
        RENEW | REBIND => (10, 600),
        _ => (1, 3600),
    };
    (irt << sent.saturating_sub(1).min(12)).min(mrt) * SEC
}

/// True when message `msg` was sent `sent` times without an answer and is given up. Only a Request
/// is (REQ_MAX_RC); Solicit and Information-Request go on until a server answers, and a lease's own
/// times end Renew and Rebind.
pub(crate) fn exhausted(msg: u8, sent: u8) -> bool { msg == REQUEST && sent >= 10 }
