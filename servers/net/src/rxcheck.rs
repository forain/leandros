//! Checks of received bytes that more than one part of the net server needs.
//! No kernel dependency: the host suite runs this file too.

use alloc::vec::Vec;

/// Ports of the TCP or UDP header in an Ethernet + IPv4 frame. None for another
/// protocol, for a later fragment (it has no such header) and for a frame that
/// ends before them.
pub(crate) fn l4_ports(f: &[u8]) -> Option<(u16, u16)> {
    if f.len() < 34 || f[12] != 0x08 || f[13] != 0 || !matches!(f[23], 6 | 17) { return None; }
    if u16::from_be_bytes([f[20], f[21]]) & 0x1fff != 0 { return None; }
    let ihl = (f[14] & 15) as usize * 4;
    if ihl < 20 { return None; }
    let p = f.get(14 + ihl..14 + ihl + 4)?;
    Some((u16::from_be_bytes([p[0], p[1]]), u16::from_be_bytes([p[2], p[3]])))
}

/// A frame from outside that no other host may send: an IPv4 or IPv6 packet from or to a loopback
/// address, or from one of the receiver's own (`own4`, `own6`). Linux's `ip_route_input` drops
/// them as martians, `ip6_rcv` the loopback ones. Neighbour discovery may name an own address:
/// that is how a duplicate is found.
pub(crate) fn from_itself(f: &[u8], own4: &[[u8; 4]], own6: &[[u8; 16]]) -> bool {
    const LO6: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
    match f.get(12..14) {
        Some([0x08, 0x00]) => match f.get(26..34) {
            Some(a) => a[0] == 127 || a[4] == 127 || (a[..4] != [0; 4] && own4.iter().any(|o| a[..4] == o[..])),
            None => false,
        },
        Some([0x86, 0xdd]) => match f.get(22..54) {
            Some(a) => a[..16] == LO6 || a[16..] == LO6
                || (own6.iter().any(|o| a[..16] == o[..]) && !(f[20] == 58 && f[21] == 255)),
            None => false,
        },
        _ => false,
    }
}

/// The ICMPv6 message of `ip` (a whole IPv6 packet, maybe with padding behind it) when it is a
/// valid neighbour discovery one: directly behind the header, hop limit 255, code 0, right
/// checksum (RFC 4861 6.1, 7.1).
pub(crate) fn nd_message(ip: &[u8]) -> Option<&[u8]> {
    if ip.len() < 44 || ip[0] >> 4 != 6 || ip[6] != 58 || ip[7] != 255 { return None; }
    let m = ip.get(40..40 + u16::from_be_bytes([ip[4], ip[5]]) as usize)?;
    if m.len() < 8 || m[1] != 0 { return None; }
    let add = |b: &[u8]| -> u32 { b.chunks(2).map(|c| u32::from(c[0]) << 8 | u32::from(*c.get(1).unwrap_or(&0))).sum() };
    let mut s = add(&ip[8..40]) + m.len() as u32 + 58 + add(m);
    while s >> 16 != 0 { s = (s & 0xffff) + (s >> 16); }
    if s == 0xffff { Some(m) } else { None }
}

/// Domain names in DNS wire form without compression (DNSSL, DHCPv6 option 24) as dotted names.
/// A malformed end of the list is left out, and so is a name with other characters than letters,
/// digits, `-`, `_` in a label, a name over 253 bytes and everything past `max` names.
pub(crate) fn domain_list(mut b: &[u8], max: usize) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    while out.len() < max && b.first().map_or(false, |&l| l != 0) {
        let mut name = Vec::new();
        let mut good = true;
        loop {
            let Some((&l, rest)) = b.split_first() else { return out };
            let l = l as usize;
            if l == 0 { b = rest; break; }
            if l > 63 || l > rest.len() { return out; }
            let (label, rest) = rest.split_at(l);
            good &= label.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'));
            if !name.is_empty() { name.push(b'.'); }
            name.extend_from_slice(label);
            b = rest;
        }
        if good && name.len() <= 253 && !out.contains(&name) { out.push(name); }
    }
    out
}
