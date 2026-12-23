//! LEANDROS: initial TCP sequence numbers (RFC 6528): a keyed hash of the
//! connection's addresses and ports plus a clock. A peer learns only the
//! numbers of its own connections; those of others need the key, which the
//! net server takes from the kernel's random generator at boot. The clock
//! makes a new connection between the same endpoints start above the old one.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::time::Instant;
use crate::wire::{IpAddress, IpEndpoint, TcpSeqNumber};

static KEY: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// Set the key: once, before the first connection.
pub fn set_key(key: [u64; 2]) {
    KEY[0].store(key[0], Ordering::Relaxed);
    KEY[1].store(key[1], Ordering::Relaxed);
}

fn key() -> [u64; 2] {
    [KEY[0].load(Ordering::Relaxed), KEY[1].load(Ordering::Relaxed)]
}

/// A value under the boot key for other identifiers a peer must not guess.
pub fn keyed(words: &[u64]) -> u64 {
    siphash(key(), words)
}

/// SipHash-2-4 of whole little-endian words.
fn siphash(key: [u64; 2], words: &[u64]) -> u64 {
    let mut v = [
        key[0] ^ 0x736f6d6570736575,
        key[1] ^ 0x646f72616e646f6d,
        key[0] ^ 0x6c7967656e657261,
        key[1] ^ 0x7465646279746573,
    ];
    fn round(v: &mut [u64; 4]) {
        v[0] = v[0].wrapping_add(v[1]);
        v[1] = v[1].rotate_left(13) ^ v[0];
        v[0] = v[0].rotate_left(32);
        v[2] = v[2].wrapping_add(v[3]);
        v[3] = v[3].rotate_left(16) ^ v[2];
        v[0] = v[0].wrapping_add(v[3]);
        v[3] = v[3].rotate_left(21) ^ v[0];
        v[2] = v[2].wrapping_add(v[1]);
        v[1] = v[1].rotate_left(17) ^ v[2];
        v[2] = v[2].rotate_left(32);
    }
    let end = (words.len() as u64 * 8) << 56;
    for &m in words.iter().chain(core::iter::once(&end)) {
        v[3] ^= m;
        round(&mut v);
        round(&mut v);
        v[0] ^= m;
    }
    v[2] ^= 0xff;
    for _ in 0..4 {
        round(&mut v);
    }
    v[0] ^ v[1] ^ v[2] ^ v[3]
}

fn addr_words(a: IpAddress) -> [u64; 2] {
    match a {
        #[cfg(feature = "proto-ipv4")]
        // The IPv4-mapped form: no IPv6 connection has such addresses.
        IpAddress::Ipv4(a) => [0, 0xffff << 32 | u32::from_be_bytes(a.0) as u64],
        #[cfg(feature = "proto-ipv6")]
        IpAddress::Ipv6(a) => {
            let n = u128::from_be_bytes(a.0);
            [(n >> 64) as u64, n as u64]
        }
    }
}

/// The initial sequence number of the connection `local` - `remote` at `now`
/// in network namespace `ns`: the same addresses in another namespace, where
/// somebody else may choose them, tell nothing about this one's numbers.
/// The clock steps once in 64 ns, as Linux's.
pub fn initial(ns: u16, local: IpEndpoint, remote: IpEndpoint, now: Instant) -> TcpSeqNumber {
    let (l, r) = (addr_words(local.addr), addr_words(remote.addr));
    let ports = (ns as u64) << 32 | (local.port as u64) << 16 | remote.port as u64;
    let clock = (now.total_micros() as u64).wrapping_mul(1000) >> 6;
    TcpSeqNumber((keyed(&[l[0], l[1], r[0], r[1], ports]) as u32).wrapping_add(clock as u32) as i32)
}

/// Segment sizes a SYN cookie can stand for.
const COOKIE_MSS: [u16; 8] = [48, 536, 1220, 1300, 1400, 1440, 1460, 8940];
/// A cookie is good in the minute it was made and in the next one, as Linux's.
const COOKIE_MINUTES: u32 = 2;
/// How long after the last cookie one can still come back.
pub const COOKIE_LIFE_MS: u64 = COOKIE_MINUTES as u64 * 60_000;
/// Until when (ms) cookies are on their way.
static COOKIES_UNTIL: AtomicU64 = AtomicU64::new(0);

/// Was a cookie sent that can still come back at `now`?
#[inline]
pub fn cookies_out(now: Instant) -> bool {
    (now.total_millis() as u64) < COOKIES_UNTIL.load(Ordering::Relaxed)
}

fn cookie_hash(ns: u16, local: IpEndpoint, remote: IpEndpoint, what: u64) -> u32 {
    let (l, r) = (addr_words(local.addr), addr_words(remote.addr));
    let ports = (ns as u64) << 32 | (local.port as u64) << 16 | remote.port as u64;
    keyed(&[l[0], l[1], r[0], r[1], ports, what]) as u32
}

fn minute(now: Instant) -> u32 {
    (now.total_millis() / 60_000) as u32
}

/// What hides the segment size. With their number in it, a cookie does not fit a segment that comes after the first one.
fn cookie_low(ns: u16, local: IpEndpoint, remote: IpEndpoint, theirs: TcpSeqNumber, minute: u32) -> u32 {
    cookie_hash(ns, local, remote, (theirs.0 as u32 as u64) << 32 | 1 << 31 | minute as u64)
}
/// Where the size is in the low 24 bits: the bits below are 0, so a number near a cookie is not one.
const COOKIE_SIZE_AT: u32 = 21;

/// The sequence number that answers the SYN `theirs` of `remote` without keeping anything of it (Linux
/// `secure_tcp_syn_cookie`): a keyed hash, the minute in the top byte, and the largest known
/// segment size up to `mss` (in other bits than Linux's).
pub fn cookie(ns: u16, local: IpEndpoint, remote: IpEndpoint, theirs: TcpSeqNumber, mss: u16, now: Instant) -> TcpSeqNumber {
    COOKIES_UNTIL.fetch_max(now.total_millis() as u64 + COOKIE_LIFE_MS, Ordering::Relaxed);
    let m = minute(now);
    let size = COOKIE_MSS.iter().rposition(|&s| s <= mss).unwrap_or(0) as u32;
    let low = cookie_low(ns, local, remote, theirs, m).wrapping_add(size << COOKIE_SIZE_AT) & 0xff_ffff;
    let v = cookie_hash(ns, local, remote, 0).wrapping_add(theirs.0 as u32).wrapping_add(m << 24).wrapping_add(low);
    TcpSeqNumber(v as i32)
}

/// The segment size of `cookie` if this system sent it to `remote` a short time ago for the SYN `theirs`.
pub fn check_cookie(ns: u16, local: IpEndpoint, remote: IpEndpoint, theirs: TcpSeqNumber, cookie: TcpSeqNumber, now: Instant) -> Option<u16> {
    let v = (cookie.0 as u32).wrapping_sub(cookie_hash(ns, local, remote, 0)).wrapping_sub(theirs.0 as u32);
    let age = minute(now).wrapping_sub(v >> 24) & 0xff;
    if age >= COOKIE_MINUTES {
        return None;
    }
    let made = minute(now).wrapping_sub(age);
    let size = v.wrapping_sub(cookie_low(ns, local, remote, theirs, made)) & 0xff_ffff;
    if size & ((1 << COOKIE_SIZE_AT) - 1) != 0 {
        return None;
    }
    COOKIE_MSS.get((size >> COOKIE_SIZE_AT) as usize).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(feature = "proto-ipv4")]
    fn test_cookie() {
        let l = IpEndpoint::new(IpAddress::v4(10, 0, 0, 1), 22);
        let r = IpEndpoint::new(IpAddress::v4(10, 0, 0, 2), 4000);
        let at = |s: i64| Instant::from_millis(s * 1000);
        for (seq, mss, got) in [(0, 1460, 1460), (-1, 1459, 1440), (i32::MIN, 20, 48), (77, 65495, 8940)] {
            let seq = TcpSeqNumber(seq);
            let c = cookie(1, l, r, seq, mss, at(59));
            assert!(cookies_out(at(178)) && !cookies_out(at(10_000)));
            for s in [59, 60, 119] {
                assert_eq!(check_cookie(1, l, r, seq, c, at(s)), Some(got), "after {s} s");
            }
            assert_eq!(check_cookie(1, l, r, seq, c, at(121)), None);
            assert_eq!(check_cookie(2, l, r, seq, c, at(60)), None);
            assert_eq!(check_cookie(1, r, l, seq, c, at(60)), None);
            assert_eq!(check_cookie(1, l, r, seq + 1, c, at(60)), None);
            for d in [1, 2, 100, 100_000] {
                assert_eq!(check_cookie(1, l, r, seq, c + d, at(60)), None);
            }
        }
    }

    /// The reference implementation's vectors: key 00..0f, input 00, 01, ...
    #[test]
    fn test_siphash_vectors() {
        let key = [0x0706050403020100, 0x0f0e0d0c0b0a0908];
        let m = [0x0706050403020100, 0x0f0e0d0c0b0a0908];
        assert_eq!(siphash(key, &[]), 0x726fdb47dd0e0e31);
        assert_eq!(siphash(key, &m[..1]), 0x93f5f5799a932462);
        assert_eq!(siphash(key, &m), 0x3f2acc7f57c29bdb);
    }
}
