//! ICMP errors about translated flows (`icmperr.rs`): a translated one is byte for byte the one that a sender with the
//! other addresses would have made.

use crate::icmperr::{read, write, Error};

fn csum(d: &[u8]) -> [u8; 2] {
    let mut s: u32 = d.chunks(2).map(|c| u32::from(c[0]) << 8 | c.get(1).map_or(0, |&b| u32::from(b))).sum();
    while s >> 16 != 0 { s = (s & 0xffff) + (s >> 16); }
    (!(s as u16)).to_be_bytes()
}

/// An IP packet; `opts` go into an IPv4 header.
fn ip<const N: usize>(src: [u8; N], dst: [u8; N], proto: u8, ttl: u8, opts: &[u8], body: &[u8]) -> Vec<u8> {
    let mut p;
    if N == 4 {
        p = vec![0x45 + opts.len() as u8 / 4, 0];
        p.extend_from_slice(&((20 + opts.len() + body.len()) as u16).to_be_bytes());
        p.extend_from_slice(&[0, 7, 0, 0, ttl, proto, 0, 0]);
    } else {
        p = vec![0x60, 0, 0, 0];
        p.extend_from_slice(&(body.len() as u16).to_be_bytes());
        p.extend_from_slice(&[proto, ttl]);
    }
    p.extend_from_slice(&src);
    p.extend_from_slice(&dst);
    if N == 4 {
        p.extend_from_slice(opts);
        let c = csum(&p);
        p[10..12].copy_from_slice(&c);
    }
    p.extend_from_slice(body);
    p
}

/// The frame of a port unreachable that says `e`.
fn frame<const N: usize>(e: &Error<N>, ttl: u8, opts: &[u8]) -> Vec<u8> {
    let mut l4 = vec![0u8; 13];
    if matches!(e.proto, 6 | 17) {
        l4[..2].copy_from_slice(&e.from.1.to_be_bytes());
        l4[2..4].copy_from_slice(&e.to.1.to_be_bytes());
    } else {
        l4[0] = if N == 4 { 8 } else { 128 };
        l4[4..6].copy_from_slice(&e.from.1.to_be_bytes());
    }
    l4[8..].copy_from_slice(b"hello"); // an odd length
    let mut m = if N == 4 { vec![3, 3, 0, 0, 0, 0, 0, 0] } else { vec![1, 4, 0, 0, 0, 0, 0, 0] };
    m.extend(ip(e.from.0, e.to.0, e.proto, 63, opts, &l4));
    let proto = if N == 4 { 1 } else { 58 };
    let mut over = vec![];
    if N == 16 { over = [&e.src[..], &e.dst, &(m.len() as u32).to_be_bytes(), &[0, 0, 0, 58]].concat(); }
    over.extend_from_slice(&m);
    m[2..4].copy_from_slice(&csum(&over));
    let mut f = vec![2; 12];
    f.extend_from_slice(if N == 4 { &[8, 0] } else { &[0x86, 0xdd] });
    f.extend(ip(e.src, e.dst, proto, ttl, opts, &m));
    f
}

fn both_ways<const N: usize>(a: impl Fn(u8) -> [u8; N]) {
    let (peer, host, inside, bridge) = (a(9), a(1), a(20), a(21));
    let echo = if N == 4 { 1 } else { 58 };
    for opts in [&[][..], &[1, 1, 1, 0]] {
        if N == 16 && !opts.is_empty() { continue; }
        for proto in [6, 17] {
            // The container refuses what a published port sent it. The peer sent that to the host, and the container saw
            // the peer itself or, when its source is translated, the bridge.
            for (seen, port) in [(peer, 5000), (bridge, 40000)] {
                let had = Error { src: inside, dst: seen, proto, from: (seen, port), to: (inside, 80) };
                let gets = Error { src: host, dst: peer, proto, from: (peer, 5000), to: (host, 8080) };
                let mut f = frame(&had, 64, opts);
                assert_eq!(read::<N>(&f), Some(had));
                f.extend_from_slice(&[0; 9]); // padding of the frame
                assert!(write(&mut f, &gets));
                assert_eq!(f, frame(&gets, 63, opts));
            }
            // A router on the way to the peer complains about an answer of the container.
            let router = a(77);
            let had = Error { src: router, dst: host, proto, from: (host, 8080), to: (peer, 5000) };
            let gets = Error { src: bridge, dst: inside, proto, from: (inside, 80), to: (bridge, 40000) };
            let mut f = frame(&had, 9, opts);
            assert_eq!(read::<N>(&f), Some(had));
            assert!(write(&mut f, &gets));
            assert_eq!(f, frame(&gets, 8, opts));
        }
        // An echo request has an id only.
        let had = Error { src: a(77), dst: host, proto: echo, from: (host, 700), to: (peer, 700) };
        let gets = Error { src: a(77), dst: inside, proto: echo, from: (inside, 33), to: (peer, 33) };
        let mut f = frame(&had, 64, opts);
        assert_eq!(read::<N>(&f), Some(had));
        assert!(write(&mut f, &gets));
        assert_eq!(f, frame(&gets, 63, opts));
    }
}

#[test]
fn errors_are_translated_with_what_they_quote() {
    both_ways(|n| [10, 0, n, n]);
    both_ways(|n| { let mut a = [0; 16]; (a[0], a[15]) = (0xfd, n); a });
}

/// A frame that ends early or whose lengths are wrong is refused and stays as it is.
#[test]
fn a_damaged_error_is_refused() {
    fn go<const N: usize>(a: [u8; N], ihl: Option<usize>) {
        let e = Error { src: a, dst: a, proto: 17, from: (a, 1), to: (a, 2) };
        let whole = frame(&e, 64, &[]);
        for n in 0..whole.len() {
            let mut f = whole[..n].to_vec();
            assert_eq!(read::<N>(&f), None);
            assert!(!write(&mut f, &e) && f == whole[..n]);
        }
        // The first bytes of both headers, with every length and version.
        let quoted = if N == 4 { 42 } else { 62 };
        for at in [Some(quoted), ihl].into_iter().flatten() {
            for b in 0..=255 {
                let mut f = whole.clone();
                f[at] = b;
                let ok = read::<N>(&f).is_some();
                assert!(b != whole[at] || ok);
                assert!(write(&mut f, &e) || !ok);
            }
        }
        // Another protocol, and an echo reply.
        let mut f = whole.clone();
        f[quoted + if N == 4 { 9 } else { 6 }] = 2;
        assert_eq!(read::<N>(&f), None);
        let mut f = frame(&Error { proto: if N == 4 { 1 } else { 58 }, ..e }, 64, &[]);
        f[quoted + if N == 4 { 20 } else { 40 }] = if N == 4 { 0 } else { 129 };
        assert_eq!(read::<N>(&f), None);
    }
    go([10, 0, 0, 1], Some(14));
    go([0xfd; 16], None);
}

/// An error in fragments is refused, and one that quotes a later fragment, which has no ports. A first fragment has them.
#[test]
fn an_error_with_fragments() {
    let e = Error { src: [10, 0, 0, 1], dst: [10, 0, 0, 2], proto: 17, from: ([10, 0, 0, 2], 1), to: ([10, 0, 0, 3], 2) };
    let whole = frame(&e, 64, &[]);
    for (at, v, ok) in [(20, 0x2000u16, false), (20, 1, false), (20, 0x4000, true), (48, 1, false), (48, 0x2001, false), (48, 0x2000, true)] {
        let mut f = whole.clone();
        f[at..at + 2].copy_from_slice(&v.to_be_bytes());
        assert_eq!(read::<4>(&f).is_some(), ok, "{at} {v:x}");
    }
}

/// A protocol without ports: only the addresses change, not the bytes where TCP has its ports.
#[test]
fn an_error_about_another_protocol() {
    let e = Error { src: [10, 0, 0, 1], dst: [10, 0, 0, 2], proto: 17, from: ([10, 0, 0, 2], 0x1234), to: ([10, 0, 0, 3], 0x5678) };
    let mut f = frame(&e, 64, &[]);
    f[42 + 9] = 47;
    let q = read::<4>(&f).unwrap();
    assert_eq!((q.proto, q.from, q.to), (47, ([10, 0, 0, 2], 0), ([10, 0, 0, 3], 0)));
    let l4 = f[62..].to_vec();
    assert!(write(&mut f, &Error { src: q.src, dst: [172, 17, 0, 2], proto: 47, from: ([172, 17, 0, 2], 0), to: q.to }));
    assert_eq!((&f[30..34], &f[54..58], &f[62..]), (&[172, 17, 0, 2][..], &[172, 17, 0, 2][..], &l4[..]));
}
