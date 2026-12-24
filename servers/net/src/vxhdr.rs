//! VXLAN (RFC 7348), the part without the kernel: the header, and the table of who is behind which machine. See `vxlan`.
use alloc::vec::Vec;

pub(crate) const HDR: usize = 8;
/// What VXLAN over IPv4 adds to a packet: IPv4, UDP, VXLAN and the inner Ethernet header.
pub(crate) const OVERHEAD: u32 = 20 + 8 + HDR as u32 + 14;

pub(crate) fn header(vni: u32) -> [u8; HDR] {
    let v = vni.to_be_bytes();
    [8, 0, 0, 0, v[1], v[2], v[3], 0]
}

/// The network number and the frame in datagram `d`.
pub(crate) fn parse(d: &[u8]) -> Option<(u32, &[u8])> {
    if d.len() < HDR + 14 || d[0] & 8 == 0 { return None; }
    Some((u32::from_be_bytes([0, d[4], d[5], d[6]]), &d[HDR..]))
}

/// Which machine a MAC address was seen behind, and when (ms).
pub(crate) struct Seen(Vec<([u8; 6], [u8; 4], u64)>);
const CAP: usize = 256;
const AGE_MS: u64 = 300_000;

impl Seen {
    pub(crate) const fn new() -> Seen { Seen(Vec::new()) }
    pub(crate) fn learn(&mut self, mac: [u8; 6], at: [u8; 4], now: u64) {
        if mac[0] & 1 != 0 || mac == [0; 6] { return; }
        if let Some(e) = self.0.iter_mut().find(|e| e.0 == mac) { (e.1, e.2) = (at, now); return; }
        if self.0.len() >= CAP {
            let Some(old) = (0..self.0.len()).min_by_key(|&i| self.0[i].2) else { return };
            self.0.swap_remove(old);
        }
        if self.0.try_reserve(1).is_ok() { self.0.push((mac, at, now)); }
    }
    /// Where a frame to `mac` goes: the machine it was seen behind, else the `default` one.
    pub(crate) fn to(&self, mac: &[u8], default: Option<[u8; 4]>, now: u64) -> Option<[u8; 4]> {
        self.0.iter().find(|e| e.0[..] == *mac && now.saturating_sub(e.2) < AGE_MS).map(|e| e.1).or(default)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_there_and_back() {
        let mut d = header(0x123456).to_vec();
        assert_eq!(d, [8, 0, 0, 0, 0x12, 0x34, 0x56, 0]);
        d.extend_from_slice(&[7; 14]);
        assert_eq!(parse(&d), Some((0x123456, &[7u8; 14][..])));
        assert_eq!(parse(&d[..HDR + 13]), None);
        d[0] = 0; // no network number in it
        assert_eq!(parse(&d), None);
    }

    #[test]
    fn learned_addresses() {
        let mut s = Seen::new();
        let (m, a, b) = ([2, 0, 0, 0, 0, 1], [10, 0, 0, 1], [10, 0, 0, 2]);
        assert_eq!(s.to(&m, None, 0), None);
        s.learn(m, a, 5);
        assert_eq!((s.to(&m, Some(b), 6), s.to(&[2; 6], Some(b), 6)), (Some(a), Some(b)));
        assert_eq!(s.to(&m, Some(b), 5 + AGE_MS), Some(b));
        s.learn([1, 0, 0x5e, 0, 0, 1], a, 6); // a group is nobody's address
        assert_eq!(s.to(&[1, 0, 0x5e, 0, 0, 1], None, 6), None);
        for i in 0..2 * CAP { s.learn([2, 1, 0, 0, (i >> 8) as u8, i as u8], a, 10 + i as u64); }
        assert_eq!((s.0.len(), s.to(&m, None, 10)), (CAP, None));
        s.learn([2, 1, 0, 0, 1, 255], b, 999);
        assert_eq!(s.to(&[2, 1, 0, 0, 1, 255], None, 999), Some(b));
    }
}
