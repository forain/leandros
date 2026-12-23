//! Parsers of router-advertisement options (RFC 8106, RFC 4861): bytes in, values out, nothing of the kernel, so that
//! servers/net/host-tests can include this file and run its tests.
use alloc::vec::Vec;

const DEV_MTU: u32 = 1500;

/// The MTU option's value if Linux would take it: at least IPV6_MIN_MTU, at most the device's.
pub fn ra_mtu_ok(v: u32) -> Option<u32> { if (1280..=DEV_MTU).contains(&v) { Some(v) } else { None } }

/// Parse an RDNSS option body (`o` = the whole option, length already checked to be a multiple
/// of 8): (lifetime, addresses). None when malformed (RFC 8106: length >= 3 and odd).
pub fn parse_rdnss(o: &[u8]) -> Option<(u32, Vec<[u8; 16]>)> {
    if o.len() < 24 || (o.len() / 8) % 2 == 0 { return None; }
    let life = u32::from_be_bytes(o[4..8].try_into().unwrap());
    Some((life, o[8..].chunks_exact(16).map(|c| c.try_into().unwrap()).collect()))
}

/// Parse a DNSSL option: (lifetime, dotted domains). Compression is not allowed in DNSSL, a
/// malformed name ends the list.
pub fn parse_dnssl(o: &[u8]) -> Option<(u32, Vec<Vec<u8>>)> {
    if o.len() < 16 { return None; }
    let life = u32::from_be_bytes(o[4..8].try_into().unwrap());
    let mut out = Vec::new();
    let mut p = 8;
    while p < o.len() && o[p] != 0 {
        let mut name = Vec::new();
        loop {
            let l = *o.get(p)? as usize;
            if l == 0 { p += 1; break; }
            if l > 63 || p + 1 + l > o.len() { return Some((life, out)); }
            if !name.is_empty() { name.push(b'.'); }
            name.extend_from_slice(&o[p + 1..p + 1 + l]);
            p += 1 + l;
        }
        if !name.is_empty() { out.push(name); }
    }
    Some((life, out))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rdnss_dnssl_parse() {
        let mut o = alloc::vec![25u8, 3, 0, 0, 0, 0, 0x0e, 0x10];
        let mut a = [0u8; 16]; a[0] = 0xfe; a[1] = 0xc0; a[15] = 3;
        o.extend_from_slice(&a);
        o.extend_from_slice(&[0x20, 1, 0xd, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9]);
        let (l, v) = parse_rdnss(&o).unwrap();
        assert_eq!((l, v.len(), v[0]), (3600, 2, a));
        assert!(parse_rdnss(&o[..16]).is_none());
        assert!(parse_rdnss(&o[..8]).is_none());
        // DNSSL "lan.example" + "x.org", padded to 8.
        let mut d = alloc::vec![31u8, 0, 0, 0, 0, 0, 0, 60];
        d.extend_from_slice(b"\x03lan\x07example\x00\x01x\x03org\x00");
        while d.len() % 8 != 0 { d.push(0); }
        d[1] = (d.len() / 8) as u8;
        let (l, v) = parse_dnssl(&d).unwrap();
        assert_eq!(l, 60);
        assert_eq!(v, alloc::vec![b"lan.example".to_vec(), b"x.org".to_vec()]);
    }
    #[test]
    fn ra_mtu_bounds() {
        assert_eq!(ra_mtu_ok(1279), None);
        assert_eq!(ra_mtu_ok(1280), Some(1280));
        assert_eq!(ra_mtu_ok(1492), Some(1492));
        assert_eq!(ra_mtu_ok(1500), Some(1500));
        assert_eq!(ra_mtu_ok(1501), None);
    }
}
