//! `rxcheck.rs`: ports of a frame, neighbour discovery messages, domain lists.

use crate::frames;
use crate::rxcheck::{domain_list, l4_ports, nd_message};

fn ip4(ihl: u8, proto: u8, frag: u16, l4: &[u8]) -> Vec<u8> {
    let mut f = vec![0u8; 14 + ihl as usize * 4];
    f[12] = 8;
    f[14] = 0x40 | ihl;
    f[20..22].copy_from_slice(&frag.to_be_bytes());
    f[23] = proto;
    f.extend_from_slice(l4);
    f
}

#[test]
fn ports_of_a_frame() {
    let l4 = [0x12, 0x34, 0, 80, 9, 9, 9, 9];
    assert_eq!(l4_ports(&ip4(5, 17, 0, &l4)), Some((0x1234, 80)));
    // Behind IP options, and in a first fragment.
    assert_eq!(l4_ports(&ip4(7, 6, 0x2000, &l4)), Some((0x1234, 80)));
    // No header there: later fragment, other protocol, frame that ends before.
    assert_eq!(l4_ports(&ip4(5, 17, 185, &l4)), None);
    assert_eq!(l4_ports(&ip4(5, 1, 0, &l4)), None);
    for n in 0..4 { assert_eq!(l4_ports(&ip4(5, 17, 0, &l4[..n])), None); }
    assert_eq!(l4_ports(&ip4(4, 17, 0, &l4)), None);
    let whole = ip4(15, 6, 0, &l4);
    for n in 0..whole.len() { let _ = l4_ports(&whole[..n]); }
}

#[test]
fn neighbour_discovery_messages() {
    let ra = frames::ipv6_router_advert();
    let ip = &ra[14..];
    let m = nd_message(ip).expect("a valid advertisement");
    assert_eq!((m[0], m.len()), (134, ip.len() - 40));
    // Padding behind the packet does not count.
    let mut padded = ip.to_vec();
    padded.extend_from_slice(&[0; 6]);
    assert_eq!(nd_message(&padded).map(|m| m.len()), Some(ip.len() - 40));
    // Every single changed byte that the checks cover is noticed.
    for i in (4..8).chain(8..ip.len()) {
        let mut bad = ip.to_vec();
        bad[i] ^= 0x10;
        assert!(nd_message(&bad).is_none(), "byte {i}");
    }
    for n in 0..ip.len() { assert!(nd_message(&ip[..n]).is_none()); }
}

fn wire(names: &[&[&[u8]]]) -> Vec<u8> {
    let mut v = Vec::new();
    for n in names {
        for l in *n { v.push(l.len() as u8); v.extend_from_slice(l); }
        v.push(0);
    }
    v
}

#[test]
fn domain_lists() {
    let l = wire(&[&[b"lan", b"example"], &[b"x_1", b"or-g"]]);
    assert_eq!(domain_list(&l, 8), vec![b"lan.example".to_vec(), b"x_1.or-g".to_vec()]);
    // Padding ends the list; the limit holds; a repeated name counts once.
    let mut p = l.clone();
    p.extend_from_slice(&[0, 0, 0]);
    assert_eq!(domain_list(&p, 8).len(), 2);
    assert_eq!(domain_list(&l, 1).len(), 1);
    assert_eq!(domain_list(&wire(&[&[b"a"], &[b"a"]]), 8).len(), 1);
    // Any other character leaves the name out, not the ones after it.
    for c in (0u8..=255).filter(|c| !(c.is_ascii_alphanumeric() || *c == b'-' || *c == b'_')) {
        let label = [b'a', c, b'b'];
        assert_eq!(domain_list(&wire(&[&[&label, b"com"], &[b"ok"]]), 8), vec![b"ok".to_vec()], "{c:#x}");
    }
    let long = [b'a'; 63];
    assert!(domain_list(&wire(&[&[&long, &long, &long, &long]]), 8).is_empty());
    // Cut anywhere, and lengths past the end: what was whole stays.
    for n in 0..l.len() { assert!(domain_list(&l[..n], 8).len() <= 1); }
    assert!(domain_list(&[64, b'a'], 8).is_empty());
    assert!(domain_list(&[0xc0, 0x0c], 8).is_empty());
}
