//! IP packets as the packet filter reads them: where the transport header is
//! and what it says. A packet that does not hold the headers its own fields
//! promise is no packet here, so a rule never compares bytes that are something
//! else; a fragment after the first has no transport header.

use crate::nfeval::Pkt;

const ICMP: u8 = 1;
const TCP: u8 = 6;
const UDP: u8 = 17;
const ICMP6: u8 = 58;

pub(crate) struct Ip {
    pub v6: bool, pub l4: u8, pub l4off: usize, pub sport: u16, pub dport: u16,
    /// Length from the IP header on.
    pub len: usize,
    pub tcp_flags: u8,
    /// A fragment: which datagram it belongs to, and whether it is the first.
    pub frag: Option<(u32, bool)>,
}

fn be16(b: &[u8], o: usize) -> u16 { u16::from_be_bytes([b[o], b[o + 1]]) }

/// Read the packet that begins with an IP header at `p[0]`; bytes after it are allowed.
pub(crate) fn parse(p: &[u8]) -> Option<Ip> {
    let mut i = match p.first()? >> 4 {
        4 => {
            if p.len() < 20 { return None; }
            let (ihl, len, fr) = ((p[0] & 15) as usize * 4, be16(p, 2) as usize, be16(p, 6));
            if ihl < 20 || len < ihl || len > p.len() { return None; }
            // As Linux: the second eight bytes of a TCP header do not come in a fragment of their own.
            if fr & 0x1fff == 1 && p[9] == TCP { return None; }
            let frag = (fr & 0x3fff != 0).then(|| ((be16(p, 4) as u32) << 8 | p[9] as u32, fr & 0x1fff == 0));
            Ip { v6: false, l4: p[9], l4off: ihl, sport: 0, dport: 0, len, tcp_flags: 0, frag }
        }
        6 => {
            if p.len() < 40 { return None; }
            let len = 40 + be16(p, 4) as usize;
            if len > p.len() { return None; }
            let (mut nh, mut o, mut frag, mut left) = (p[6], 40, None, 8);
            while matches!(nh, 0 | 43 | 44 | 51 | 60) && frag.map_or(true, |(_, first)| first) {
                left -= 1;
                if left == 0 || o + 8 > len { return None; }
                let n = match nh { 44 => 8, 51 => (p[o + 1] as usize + 2) * 4, _ => (p[o + 1] as usize + 1) * 8 };
                if nh == 44 && be16(p, o + 2) & 0xfff9 != 0 {
                    frag = Some((u32::from_be_bytes([p[o + 4], p[o + 5], p[o + 6], p[o + 7]]), be16(p, o + 2) & 0xfff8 == 0));
                }
                nh = p[o];
                o += n;
                if o > len { return None; }
            }
            Ip { v6: true, l4: nh, l4off: o, sport: 0, dport: 0, len, tcp_flags: 0, frag }
        }
        _ => return None,
    };
    if i.frag.map_or(true, |(_, first)| first) {
        let min = match i.l4 { TCP => 20, UDP | ICMP | ICMP6 => 8, _ => 0 };
        if i.len < i.l4off + min { return None; }
        if matches!(i.l4, TCP | UDP) { (i.sport, i.dport) = (be16(p, i.l4off), be16(p, i.l4off + 2)); }
        if i.l4 == TCP { i.tcp_flags = p[i.l4off + 13]; }
    }
    Some(i)
}

impl<'a> Pkt<'a> {
    /// The packet that begins with an IP header at `p[0]`, as a new one without interfaces.
    pub(crate) fn of(p: &'a [u8]) -> Option<Pkt<'a>> {
        let i = parse(p)?;
        let wide = |o: usize| { let mut a = [0u8; 16]; a.copy_from_slice(&p[o..o + 16]); a };
        let mut m = Pkt { l4: i.l4, sport: i.sport, dport: i.dport, raw: &p[..i.len], l4off: i.l4off,
            frag: matches!(i.frag, Some((_, false))), ..Pkt::BLANK };
        if i.v6 { m.v6 = Some((wide(8), wide(24))); } else {
            m.src.copy_from_slice(&p[12..16]);
            m.dst.copy_from_slice(&p[16..20]);
        }
        Some(m)
    }
}
