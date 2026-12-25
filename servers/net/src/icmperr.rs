//! ICMP errors about translated flows: such an error quotes the start of the packet it is about, so its own addresses and
//! those of the quoted packet are translated together. For whole Ethernet frames with IPv4 (`N` = 4) or IPv6 (`N` = 16)
//! without extension headers. Free of the kernel: servers/net/host-tests builds it, too.

const ICMP: u8 = 1;
const TCP: u8 = 6;
const UDP: u8 = 17;
const ICMP6: u8 = 58;

/// An IPv4 protocol without ports whose packets stay valid with another address: neither its checksum covers the addresses
/// (UDP-Lite, DCCP), nor does it speak about them (ICMP, IGMP, AH).
pub(crate) const fn plain(proto: u8) -> bool { !matches!(proto, 0 | ICMP | 2 | TCP | UDP | 33 | 51 | ICMP6 | 136) }

/// Where an error goes from and to, and the packet it quotes: protocol, sender and receiver with their ports.
/// An echo request has its id in place of both, a `plain` protocol 0.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Error<const N: usize> { pub src: [u8; N], pub dst: [u8; N], pub proto: u8, pub from: ([u8; N], u16), pub to: ([u8; N], u16) }

/// Where things are: the ICMP header, the quoted IP header and what follows it, the end of the packet.
struct At { icmp: usize, ip: usize, l4: usize, end: usize }

fn be16(f: &[u8], o: usize) -> u16 { u16::from_be_bytes([f[o], f[o + 1]]) }

fn at<const N: usize>(f: &[u8]) -> Option<At> {
    if f.len() < if N == 4 { 34 } else { 54 } { return None; }
    let (icmp, end) = if N == 4 {
        let hl = (f[14] & 15) as usize * 4;
        // Of a fragmented error only the first part has headers, and the checksum covers all.
        if hl < 20 || f[23] != ICMP || be16(f, 20) & 0x3fff != 0 { return None; }
        (14 + hl, 14 + be16(f, 16) as usize)
    } else {
        if f[20] != ICMP6 { return None; }
        (54, 54 + be16(f, 18) as usize)
    };
    let ip = icmp + 8;
    if end > f.len() || end < ip + 20 || f[ip] >> 4 != if N == 4 { 4 } else { 6 } { return None; }
    // The quoted packet may be a fragment, but has to be the first one.
    if N == 4 && be16(f, ip + 6) & 0x1fff != 0 { return None; }
    let l4 = ip + if N == 4 { (f[ip] & 15) as usize * 4 } else { 40 };
    (l4 >= ip + 20 && end >= l4 + 8).then_some(At { icmp, ip, l4, end })
}

/// Where the source address is in the frame and in the quoted header at `ip`; the destination follows.
const fn addrs<const N: usize>() -> usize { if N == 4 { 12 } else { 8 } }

/// Read the error in the frame `f`. None if it quotes nothing that is translated.
pub(crate) fn read<const N: usize>(f: &[u8]) -> Option<Error<N>> {
    let a = at::<N>(f)?;
    let o = addrs::<N>();
    let ip = |o: usize| -> [u8; N] { let mut a = [0; N]; a.copy_from_slice(&f[o..o + N]); a };
    let proto = f[a.ip + if N == 4 { 9 } else { 6 }];
    let (sp, dp) = match proto {
        TCP | UDP => (be16(f, a.l4), be16(f, a.l4 + 2)),
        ICMP if N == 4 && f[a.l4] == 8 => (be16(f, a.l4 + 4), be16(f, a.l4 + 4)),
        ICMP6 if N == 16 && f[a.l4] == 128 => (be16(f, a.l4 + 4), be16(f, a.l4 + 4)),
        _ if N == 4 && plain(proto) => (0, 0),
        _ => return None,
    };
    Some(Error { src: ip(14 + o), dst: ip(14 + o + N), proto, from: (ip(a.ip + o), sp), to: (ip(a.ip + o + N), dp) })
}

/// Make the error in `f` say what `e` does (`e.proto` and the port of `e.to` of an echo don't count), one hop further on.
/// The frame ends with the packet then. False for a frame that `read` would not take; it is not changed then.
pub(crate) fn write<const N: usize>(f: &mut alloc::vec::Vec<u8>, e: &Error<N>) -> bool {
    let Some(a) = at::<N>(f) else { return false };
    let o = addrs::<N>();
    f.truncate(a.end);
    let ttl = &mut f[if N == 4 { 22 } else { 21 }];
    *ttl = ttl.saturating_sub(1);
    for (o, ip) in [(14 + o, &e.src), (14 + o + N, &e.dst), (a.ip + o, &e.from.0), (a.ip + o + N, &e.to.0)] { f[o..o + N].copy_from_slice(ip); }
    let proto = f[a.ip + if N == 4 { 9 } else { 6 }];
    if matches!(proto, TCP | UDP) {
        f[a.l4..a.l4 + 2].copy_from_slice(&e.from.1.to_be_bytes());
        f[a.l4 + 2..a.l4 + 4].copy_from_slice(&e.to.1.to_be_bytes());
    } else if N == 16 || !plain(proto) { f[a.l4 + 4..a.l4 + 6].copy_from_slice(&e.from.1.to_be_bytes()); }
    // The quoted IP header, the ICMP message, which covers it, and the outer header.
    if N == 4 { put(f, a.ip + 10, a.ip..a.l4, 0); }
    let pseudo = if N == 4 { 0 } else { sum(&f[22..54]) + (a.end - 54) as u32 + ICMP6 as u32 };
    put(f, a.icmp + 2, a.icmp..a.end, pseudo);
    if N == 4 { put(f, 24, 14..a.icmp, 0); }
    true
}

fn sum(d: &[u8]) -> u32 { d.chunks(2).map(|c| (c[0] as u32) << 8 | c.get(1).map_or(0, |&b| b as u32)).sum() }

/// Put the checksum over `r` and `more` at `o`.
fn put(f: &mut [u8], o: usize, r: core::ops::Range<usize>, more: u32) {
    f[o..o + 2].fill(0);
    let mut s = sum(&f[r]) + more;
    while s >> 16 != 0 { s = (s & 0xffff) + (s >> 16); }
    f[o..o + 2].copy_from_slice(&(!(s as u16)).to_be_bytes());
}
