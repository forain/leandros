//! The check of the configuration descriptor at enumeration.

use crate::cfgdesc::{clean, ep0_packet, Speed};

/// A configuration header (lengths and counts filled in) and its descriptors.
fn cfg(ifaces: u8, parts: &[&[u8]]) -> Vec<u8> {
    let mut v = vec![9, 2, 0, 0, ifaces, 1, 0, 0x80, 50];
    for p in parts { v.extend_from_slice(p); }
    let n = v.len() as u16;
    v[2..4].copy_from_slice(&n.to_le_bytes());
    v
}

fn iface(n: u8, alt: u8, eps: u8, class: u8) -> [u8; 9] { [9, 4, n, alt, eps, class, 1, 1, 0] }

fn ep(addr: u8, attr: u8, mps: u16, ival: u8) -> [u8; 7] {
    [7, 5, addr, attr, mps as u8, (mps >> 8) as u8, ival]
}

/// (interface, alternate setting, endpoint address, packet size, interval).
fn eps(c: &[u8]) -> Vec<(u8, u8, u8, u16, u8)> {
    let (mut v, mut i, mut cur) = (Vec::new(), 0, (0, 0));
    while i < c.len() {
        let d = &c[i..i + c[i] as usize];
        if d[1] == 4 { cur = (d[2], d[3]); }
        if d[1] == 5 { v.push((cur.0, cur.1, d[2], u16::from_le_bytes([d[4], d[5]]), d[6])); }
        i += d.len();
    }
    v
}

/// The lengths and counts of a result agree with its content.
fn consistent(c: &[u8]) {
    assert_eq!(u16::from_le_bytes([c[2], c[3]]) as usize, c.len());
    let (mut i, mut want, mut have) = (0, 0, 0);
    while i < c.len() {
        assert!(c[i] >= 2 && i + c[i] as usize <= c.len());
        match c[i + 1] {
            4 => { assert_eq!(want, have); want = c[i + 4]; have = 0; }
            5 => have += 1,
            _ => {}
        }
        i += c[i] as usize;
    }
    assert_eq!(want, have);
}

fn one(addr: u8, attr: u8, mps: u16, ival: u8, speed: Speed) -> Option<(u8, u16, u8)> {
    let c = clean(&cfg(1, &[&iface(0, 1, 1, 0xFF), &ep(addr, attr, mps, ival)]), speed).unwrap();
    consistent(&c);
    eps(&c).first().map(|e| (e.2, e.3, e.4))
}

#[test]
fn correct_descriptors_are_unchanged() {
    // Keyboard and mouse.
    let hid = cfg(2, &[
        &iface(0, 0, 1, 3), &[9, 0x21, 0x11, 1, 0, 1, 0x22, 65, 0], &ep(0x81, 3, 8, 10),
        &iface(1, 0, 1, 3), &[9, 0x21, 0x11, 1, 0, 1, 0x22, 90, 0], &ep(0x82, 3, 8, 10),
    ]);
    assert_eq!(clean(&hid, Speed::Full).unwrap(), hid);
    // Mass storage with a second alternate setting on the same endpoints.
    let comp: [u8; 6] = [6, 0x30, 15, 0, 0, 0];
    let msc = cfg(1, &[
        &iface(0, 0, 2, 8), &ep(0x81, 2, 1024, 0), &comp, &ep(0x02, 2, 1024, 0), &comp,
        &iface(0, 1, 2, 8), &ep(0x81, 2, 1024, 0), &comp, &[4, 0x24, 3, 0], &ep(0x02, 2, 1024, 0), &comp,
    ]);
    assert_eq!(clean(&msc, Speed::Super).unwrap(), msc);
    // Camera: association, alternate settings, 3 transactions per microframe.
    let cam = cfg(2, &[
        &[8, 0x0B, 0, 2, 14, 3, 0, 0], &iface(0, 0, 1, 14), &ep(0x83, 3, 16, 6), &[5, 0x25, 3, 16, 0],
        &iface(1, 0, 0, 14), &iface(1, 1, 1, 14), &ep(0x81, 5, 0x0080, 1), &iface(1, 2, 1, 14), &ep(0x81, 5, 0x1400, 1),
    ]);
    assert_eq!(clean(&cam, Speed::High).unwrap(), cam);
    // Audio: 9-byte endpoint descriptors, empty alternate setting 0 endpoint.
    let snd = cfg(1, &[
        &iface(1, 0, 1, 1), &ep(0x01, 1, 0, 1),
        &iface(1, 1, 1, 1), &[9, 5, 0x01, 9, 192, 0, 1, 0, 0], &[7, 0x25, 1, 1, 0, 0, 0],
    ]);
    assert_eq!(clean(&snd, Speed::Full).unwrap(), snd);
}

#[test]
fn an_address_belongs_to_one_interface() {
    let c = clean(&cfg(2, &[
        &iface(0, 0, 1, 3), &ep(0x81, 3, 1024, 4),
        &iface(1, 0, 2, 3), &ep(0x81, 3, 512, 4), &[4, 0x25, 9, 9], &ep(0x82, 3, 8, 4),
    ]), Speed::High).unwrap();
    consistent(&c);
    assert_eq!(eps(&c), [(0, 0, 0x81, 1024, 4), (1, 0, 0x82, 8, 4)]);
    assert!(!c.windows(4).any(|w| w == [4, 0x25, 9, 9])); // went with its endpoint
    // Any alternate setting of the other interface counts; reserved bits do not.
    let c = clean(&cfg(2, &[
        &iface(0, 0, 0, 3), &iface(0, 1, 1, 3), &ep(0x81, 3, 8, 4), &iface(1, 0, 1, 3), &ep(0xF1, 3, 8, 4),
    ]), Speed::High).unwrap();
    assert_eq!(eps(&c), [(0, 1, 0x81, 8, 4)]);
    // Twice in one alternate setting; IN and OUT of one number are two.
    let c = clean(&cfg(1, &[
        &iface(0, 0, 3, 8), &ep(0x81, 2, 512, 0), &ep(0x81, 2, 64, 0), &ep(0x01, 2, 512, 0),
    ]), Speed::High).unwrap();
    consistent(&c);
    assert_eq!(eps(&c), [(0, 0, 0x81, 512, 0), (0, 0, 0x01, 512, 0)]);
    // A control endpoint takes both directions of its number.
    let c = clean(&cfg(1, &[&iface(0, 0, 2, 8), &ep(0x01, 0, 64, 0), &ep(0x81, 2, 512, 0)]), Speed::High).unwrap();
    assert_eq!(eps(&c), [(0, 0, 0x01, 64, 0)]);
}

#[test]
fn endpoint_zero_is_no_data_endpoint() {
    for a in [0x00, 0x80, 0x90, 0xF0] { assert_eq!(one(a, 3, 8, 4, Speed::High), None); }
    assert_eq!(one(0xF1, 3, 8, 4, Speed::High), Some((0x81, 8, 4)));
}

#[test]
fn endpoint_count_is_a_limit() {
    let c = clean(&cfg(1, &[&iface(0, 0, 1, 8), &ep(0x81, 2, 512, 0), &ep(0x02, 2, 512, 0)]), Speed::High).unwrap();
    consistent(&c);
    assert_eq!(eps(&c).len(), 1);
    // An endpoint before the first interface belongs to nobody.
    let c = clean(&cfg(1, &[&ep(0x81, 2, 512, 0), &iface(0, 0, 0, 8)]), Speed::High).unwrap();
    assert!(eps(&c).is_empty());
}

#[test]
fn packet_size_follows_speed_and_type() {
    use Speed::*;
    let size = |attr, mps, speed| one(0x81, attr, mps, 1, speed).map(|e| e.1);
    assert_eq!(size(3, 1024, Full), Some(64));
    assert_eq!(size(3, 0xFFFF, High), Some(0x1800 | 1024));
    assert_eq!(size(2, 0x1FFF, High), Some(512));
    assert_eq!(size(2, 0x0C00, Full), Some(64));
    assert_eq!(size(1, 0x7FF, Full), Some(1023));
    assert_eq!(size(2, 0xFFFF, Super), Some(1024));
    assert_eq!(size(3, 0, High), None);
    assert_eq!(size(1, 0x0800, High), None); // size 0 in alternate setting 1
    assert_eq!(size(1, 8, Low), None);
    // Low speed has no bulk endpoints: used as interrupt endpoints.
    assert_eq!(one(0x81, 2, 64, 0, Low), Some((0x81, 8, 1)));
}

#[test]
fn interval_is_in_range() {
    use Speed::*;
    let ival = |attr, i, speed| one(0x81, attr, 8, i, speed).unwrap().2;
    assert_eq!(ival(3, 0, Full), 32);
    assert_eq!(ival(3, 255, Full), 255);
    assert_eq!(ival(3, 0, High), 7);
    assert_eq!(ival(3, 32, High), 9); // 32 ms written as for full speed
    assert_eq!(ival(3, 255, Super), 11);
    assert_eq!(ival(1, 17, High), 7);
    assert_eq!(ival(1, 0, Full), 4);
    assert_eq!(ival(2, 200, High), 200); // no meaning for bulk IN
}

#[test]
fn companion_fits_its_endpoint() {
    let run = |attr: u8, comp: [u8; 6]| {
        let c = clean(&cfg(1, &[&iface(0, 1, 1, 14), &ep(0x81, attr, 1024, 1), &comp]), Speed::Super).unwrap();
        c[c.len() - 6..].to_vec()
    };
    assert_eq!(run(3, [6, 0x30, 200, 0, 0xFF, 0xFF]), [6, 0x30, 15, 0, 0x00, 0x40]);
    assert_eq!(run(1, [6, 0x30, 15, 3, 0xFF, 0xFF]), [6, 0x30, 15, 2, 0x00, 0xC0]);
    assert_eq!(run(1, [6, 0x30, 0, 0, 0x00, 0x08]), [6, 0x30, 0, 0, 0x00, 0x04]);
    // Only the one directly behind an endpoint counts.
    let c = clean(&cfg(1, &[
        &iface(0, 0, 1, 8), &[6, 0x30, 9, 0, 0, 0], &ep(0x81, 2, 1024, 0), &[6, 0x30, 1, 0, 0, 0], &[6, 0x30, 2, 0, 0, 0],
    ]), Speed::Super).unwrap();
    assert_eq!(c.len(), 9 + 9 + 7 + 6);
}

#[test]
fn interfaces_are_unique_and_limited() {
    let c = clean(&cfg(1, &[
        &iface(0, 0, 1, 3), &ep(0x81, 3, 8, 4), &iface(0, 0, 1, 3), &[4, 0x21, 7, 7], &ep(0x82, 3, 8, 4), &iface(1, 0, 0, 3),
    ]), Speed::High).unwrap();
    consistent(&c);
    assert_eq!((c[4], c.len()), (2, 9 + 9 + 7 + 9));
    let many: Vec<[u8; 9]> = (0..=255u8).map(|n| iface(n, 0, 0, 3)).collect();
    let parts: Vec<&[u8]> = many.iter().map(|x| &x[..]).collect();
    let c = clean(&cfg(255, &parts), Speed::High).unwrap();
    assert_eq!((c[4], c.len()), (32, 9 + 32 * 9));
}

#[test]
fn lengths_end_the_walk() {
    let good = cfg(1, &[&iface(0, 0, 2, 8), &ep(0x81, 2, 512, 0), &ep(0x02, 2, 512, 0)]);
    // Every shorter answer of the device, and every smaller wTotalLength.
    for n in 0..good.len() {
        let mut short = good.clone();
        short[2..4].copy_from_slice(&(n as u16).to_le_bytes());
        for v in [clean(&good[..n], Speed::High), clean(&short, Speed::High)] {
            assert_eq!(v.is_some(), n >= 9);
            if let Some(c) = v { consistent(&c); assert!(c.len() <= n); }
        }
    }
    // A bLength of 0 or 1, or behind the end.
    for l in [0u8, 1, 8, 200] {
        let mut v = good.clone();
        let at = v.len() - 7;
        v[at] = l;
        let c = clean(&v, Speed::High).unwrap();
        consistent(&c);
        assert_eq!(eps(&c).len(), 1);
    }
    // Interface and endpoint descriptors that are too short for their fields.
    let c = clean(&cfg(1, &[&[8, 4, 0, 0, 1, 3, 1, 1], &ep(0x81, 3, 8, 4)]), Speed::High).unwrap();
    assert_eq!(c.len(), 9);
    let c = clean(&cfg(1, &[&iface(0, 0, 1, 3), &[6, 5, 0x81, 3, 8, 0]]), Speed::High).unwrap();
    assert_eq!(c.len(), 18);
    // Not a configuration descriptor at all.
    let mut v = good.clone();
    v[1] = 1;
    assert_eq!(clean(&v, Speed::High), None);
}

#[test]
fn any_bytes_give_a_consistent_result() {
    // xorshift: descriptors with plausible types and lengths, random content.
    let mut s = 0x9E37_79B9_7F4A_7C15u64;
    let mut r = || { s ^= s << 13; s ^= s >> 7; s ^= s << 17; (s >> 32) as u8 };
    for _ in 0..20_000 {
        let mut v = vec![9, 2, 0xFF, 1, r(), 1, 0, 0x80, 50];
        for _ in 0..r() % 24 {
            let ty = [4, 5, 5, 5, 0x30, 0x0B, 0x24, 1, 2][r() as usize % 9];
            let len = match ty { 4 => 9, 5 => 7, 0x30 => 6, _ => 2 + r() % 8 };
            let len = if r() < 8 { r() } else { len };
            v.extend_from_slice(&[len, ty]);
            for _ in 2..len.max(2) { v.push(if ty == 5 || ty == 4 { r() & 0x93 } else { r() }); }
        }
        for speed in [Speed::Low, Speed::Full, Speed::High, Speed::Super] {
            let c = clean(&v, speed).unwrap();
            consistent(&c);
            assert_eq!(clean(&c, speed).unwrap(), c);
            let e = eps(&c);
            for (i, a) in e.iter().enumerate() {
                assert!(a.2 & 0x0F != 0 && a.2 & 0x70 == 0);
                assert!(!e[..i].iter().any(|b| b.2 == a.2 && (b.0 != a.0 || b.1 == a.1)));
            }
        }
    }
}

#[test]
fn endpoint_zero_packet_size() {
    assert_eq!(ep0_packet(Speed::Super, 9), Some(512));
    assert_eq!(ep0_packet(Speed::Super, 6), Some(64));
    for s in [Speed::Full, Speed::High] {
        for b in [8, 16, 32, 64] { assert_eq!(ep0_packet(s, b), Some(b as u16)); }
    }
    assert_eq!(ep0_packet(Speed::Low, 8), Some(8));
    for (s, b) in [(Speed::Low, 64), (Speed::Full, 0), (Speed::Full, 9), (Speed::High, 255), (Speed::Super, 16), (Speed::Super, 64)] { assert_eq!(ep0_packet(s, b), None); }
}

/// Two settings use the same address with different packet sizes; another
/// interface follows.
#[test]
fn endpoints_of_one_setting_or_of_all() {
    let mut c = vec![9u8, 2, 0, 0, 2, 1, 0, 0x80, 50];
    let iface = |n: u8, alt: u8| [9u8, 4, n, alt, 1, 0xff, 0, 0, 0];
    let ep = |a: u8, mps: u16| [7u8, 5, a, 2, mps as u8, (mps >> 8) as u8, 0];
    for (n, alt, a, mps) in [(0u8, 0u8, 0x81u8, 64u16), (0, 1, 0x81, 512), (1, 0, 0x82, 32)] {
        c.extend(iface(n, alt));
        c.extend(ep(a, mps));
    }
    let get = |n, alt| crate::cfgdesc::scan_eps(&c, n, alt).iter().map(|e| (e.addr, e.mps)).collect::<Vec<_>>();
    assert_eq!(get(0, Some(0)), [(0x81, 64)]);
    assert_eq!(get(0, Some(1)), [(0x81, 512)]);
    assert_eq!(get(0, None), [(0x81, 64), (0x81, 512)]);
    assert_eq!(get(1, None), [(0x82, 32)]);
    assert_eq!(get(0, Some(2)), []);
    assert_eq!([0, 1, 2].map(|n| crate::cfgdesc::alt_settings(&c, n)), [2, 1, 0]);
}
