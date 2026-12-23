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

/// Does message `msg` name the server it is for? A Request and a Renew are for one server. An Information-Request is for any:
/// with the name of the server that answered last, every other one must ignore it (RFC 8415 16.12), and a server that was
/// replaced would never be missed.
pub(crate) fn names_server(msg: u8) -> bool { matches!(msg, REQUEST | RENEW) }

/// Is a message with these options (code, value) one that a client with identifier `duid` takes from a server: it names both
/// the client, with exactly this identifier, and the server (RFC 8415 16.3 and 16.10).
pub(crate) fn for_client(options: &[(u16, &[u8])], duid: &[u8]) -> bool {
    let first = |code| options.iter().find(|o| o.0 == code).map(|o| o.1);
    first(1) == Some(duid) && first(2).map_or(false, |s| !s.is_empty() && s.len() <= DUID_MAX)
}
/// Longest DUID (RFC 8415 11.1).
const DUID_MAX: usize = 130;

/// T1 and T2 in seconds from the values of the IA_NA; 0 = the client picks 0.5 and 0.8 of `base`, the lifetime. No renewal at
/// once, and after a `renewed` lease none for 10 s: a server cannot keep the client sending without a pause.
pub(crate) fn renew_times(t1: u32, t2: u32, base: u32, renewed: bool) -> (u64, u64) {
    let t1 = if t1 == 0 { base as u64 / 2 } else { t1 as u64 };
    let t2 = if t2 == 0 { base as u64 * 4 / 5 } else { t2 as u64 };
    let t1 = t1.max(if renewed { 10 } else { 1 });
    (t1, t2.max(t1))
}

/// Value of the Elapsed Time option (RFC 8415 21.9): hundredths of a second since the first transmission of the exchange. A
/// backup server answers only when it sees that the first one does not.
pub(crate) fn elapsed(began: u64, now: u64) -> u16 { (now.saturating_sub(began) / 10_000_000).min(0xffff) as u16 }

/// `t` with the random factor of RFC 8415 15: 90 to 110 % for `r` from 0 to 255, for the first Solicit never less than `t`. So
/// hosts that start together do not repeat together.
pub(crate) fn spread(t: u64, r: u8, msg: u8, sent: u8) -> u64 {
    let r = if msg == SOLICIT && sent <= 1 { 128 + r as u64 / 2 } else { r as u64 };
    t - t / 10 + t / 5 / 255 * r
}

/// Time to wait for an answer to transmission number `sent` (1 = the first) of message `msg`: the
/// initial time, doubled each time up to the maximum (RFC 8415 7.6 and 15; the random factor is [`spread`]).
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
