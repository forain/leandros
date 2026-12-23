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

#[cfg(test)]
mod tests {
    use super::*;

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
