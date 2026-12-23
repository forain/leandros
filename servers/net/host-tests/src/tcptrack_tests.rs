//! Translated TCP connections as their packets show them.

use crate::tcptrack::{Seg, Track};

const FIN: u8 = 1;
const SYN: u8 = 2;
const RST: u8 = 4;
const ACK: u8 = 16;
/// The initial numbers, near the wrap.
const C: u32 = 0xffff_ff00;
const S: u32 = 0x7fff_fff0;

fn seg(flags: u8, seq: u32, ack: u32, len: u32) -> Seg { Seg { flags, seq, ack, win: 1000, len, ws: None } }
fn c(n: u32) -> u32 { C.wrapping_add(n) }
fn s(n: u32) -> u32 { S.wrapping_add(n) }
/// After the handshake, with a window of 1000 << `ws` on both sides.
fn open_ws(ws: Option<u8>) -> Track {
    let mut t = Track::NEW;
    t.step(&Seg { ws, ..seg(SYN, C, 0, 0) }, true);
    assert_eq!(t.st, 0);
    t.step(&Seg { ws, ..seg(SYN | ACK, S, c(1), 0) }, false);
    assert_eq!(t.st, 1);
    t.step(&seg(ACK, c(1), s(1), 0), true);
    assert_eq!(t.st, 2);
    t
}
fn open() -> Track { open_ws(None) }

#[test]
fn a_connection_from_syn_to_the_last_fin() {
    let mut t = open();
    t.step(&seg(ACK, c(1), s(1), 300), true);
    t.step(&seg(ACK, s(1), c(301), 500), false);
    t.step(&seg(FIN | ACK, c(301), s(501), 0), true);
    assert_eq!((t.st, t.fins()), (3, 1));
    t.step(&seg(ACK, s(501), c(302), 100), false);
    assert_eq!(t.st, 3);
    t.step(&seg(FIN | ACK, s(601), c(302), 0), false);
    assert_eq!((t.st, t.fins()), (4, 3));
    // The same addresses and ports again.
    t.step(&seg(SYN, c(9000), 0, 0), true);
    assert_eq!((t.st, t.fins()), (0, 0));
    t.step(&seg(SYN | ACK, s(77), c(9001), 0), false);
    t.step(&seg(ACK, c(9001), s(78), 0), true);
    assert_eq!(t.st, 2);
}

/// Like the endpoints, RFC 5961 3.2: in the window is not enough.
#[test]
fn a_reset_counts_at_the_next_number_only() {
    for opener in [false, true] {
        let (me, other) = if opener { (C, S) } else { (S, C) };
        let at = |n: u32| seg(RST, me.wrapping_add(n), 0, 0);
        let mut t = open();
        t.step(&seg(ACK, other.wrapping_add(1), me.wrapping_add(1), 0), !opener);
        for n in [0, 2, 500, 999, 1001, 5000, 0x8000_0000] {
            t.step(&at(n), opener);
            assert_eq!(t.st, 2, "{n}");
            t.step(&Seg { flags: RST | ACK, ack: other.wrapping_add(1), ..at(n) }, opener);
            assert_eq!(t.st, 2, "{n}");
        }
        t.step(&at(1), opener);
        assert_eq!(t.st, 4);
    }
}

/// Data and a reset right behind it, before any acknowledgment.
#[test]
fn a_reset_behind_the_last_data() {
    let mut t = open();
    t.step(&seg(ACK, s(1), c(1), 400), false);
    t.step(&seg(ACK, s(401), c(1), 200), false);
    t.step(&seg(RST, s(401), 0, 0), false);
    assert_eq!(t.st, 2);
    t.step(&seg(RST, s(601), 0, 0), false);
    assert_eq!(t.st, 4);
    // The other side answers with a reset at what it was asked for.
    let mut t = open();
    t.step(&seg(ACK, s(1), c(1), 400), false);
    t.step(&seg(RST, c(1), 0, 0), true);
    assert_eq!(t.st, 4);
}

/// The answer to a SYN: only with the number of that SYN.
#[test]
fn a_refused_connection() {
    let mut t = Track::NEW;
    t.step(&seg(SYN, C, 0, 0), true);
    for r in [seg(RST, 0, 0, 0), seg(RST, 0, c(1), 0), seg(RST | ACK, 0, c(0), 0), seg(RST | ACK, 0, c(2), 0), seg(RST | ACK, c(1), 0, 0)] {
        t.step(&r, false);
        assert_eq!(t.st, 0, "{r:?}");
    }
    t.step(&seg(RST | ACK, 0, c(1), 0), false);
    assert_eq!(t.st, 4);
    // Data in the SYN: all or none of it is acknowledged.
    for ack in [1, 101] {
        let mut t = Track::NEW;
        t.step(&seg(SYN, C, 0, 100), true);
        t.step(&seg(SYN | ACK, S, c(102), 0), false);
        assert_eq!(t.st, 0);
        t.step(&seg(SYN | ACK, S, c(ack), 0), false);
        assert_eq!(t.st, 1);
    }
}

#[test]
fn a_handshake_needs_the_right_numbers() {
    let mut t = Track::NEW;
    t.step(&seg(SYN, C, 0, 0), true);
    t.step(&seg(SYN, C, 0, 0), true);
    t.step(&seg(SYN | ACK, S, c(5), 0), false);
    assert_eq!(t.st, 0);
    t.step(&seg(SYN | ACK, S, c(1), 0), false);
    for ack in [s(0), s(2), 0] { t.step(&seg(ACK, c(1), ack, 0), true); assert_eq!(t.st, 1); }
    // Early data, the SYN-ACK once more, then the last step of the handshake.
    t.step(&seg(ACK, s(1), c(1), 50), false);
    t.step(&seg(SYN | ACK, S, c(1), 0), false);
    t.step(&seg(ACK, c(1), s(51), 0), true);
    assert_eq!(t.st, 2);
    // A SYN on an open connection changes nothing.
    for opener in [false, true] { t.step(&seg(SYN, c(700), 0, 0), opener); t.step(&seg(SYN | ACK, c(700), s(1), 0), opener); }
    assert_eq!(t.st, 2);
}

/// A segment outside of the window doesn't move where a reset or a FIN counts.
#[test]
fn segments_that_do_not_fit() {
    let mut t = open();
    for x in [seg(ACK, s(5000), c(1), 1), seg(FIN | ACK, s(5000), c(1), 0), seg(FIN | ACK, s(1).wrapping_sub(0x1_0000), c(1), 0),
              seg(FIN | ACK, s(1), c(2), 0), seg(FIN, s(1), c(1), 0), seg(ACK, s(1), c(1), 1001 + 1)] {
        t.step(&x, false);
        assert_eq!(t.st, 2, "{x:?}");
        t.step(&seg(RST, x.seq.wrapping_add(x.len), 0, 0), false);
        assert_eq!(t.st, if x.seq.wrapping_add(x.len) == s(1) { 4 } else { 2 }, "{x:?}");
        t = open();
    }
    // One byte behind a full window, as a probe; and a segment sent again.
    t.step(&seg(ACK, s(1), c(1), 1000), false);
    t.step(&seg(ACK, s(1001), c(1), 1), false);
    t.step(&seg(ACK, s(1), c(1), 1000), false);
    t.step(&seg(RST, s(1002), 0, 0), false);
    assert_eq!(t.st, 4);
}

#[test]
fn windows_are_scaled_when_both_sides_say_so() {
    let far = seg(ACK, s(1 + 7000), c(1), 900);
    for (a, b, fits) in [(Some(3), Some(3), true), (Some(3), None, false), (None, Some(3), false)] {
        let mut t = Track::NEW;
        t.step(&Seg { ws: a, ..seg(SYN, C, 0, 0) }, true);
        t.step(&Seg { ws: b, ..seg(SYN | ACK, S, c(1), 0) }, false);
        t.step(&seg(ACK, c(1), s(1), 0), true);
        t.step(&far, false);
        t.step(&seg(RST, s(1 + 7900), 0, 0), false);
        assert_eq!(t.st == 4, fits, "{a:?} {b:?}");
    }
    // 1 GiB of data in full windows, across the wrap.
    let mut t = open_ws(Some(14));
    let mut n = 1u32;
    while n < 1 << 30 {
        t.step(&seg(ACK, s(n), c(1), 1000 << 14), false);
        n += 1000 << 14;
        t.step(&seg(ACK, c(1), s(n), 0), true);
    }
    t.step(&seg(FIN | ACK, s(n), c(1), 0), false);
    assert_eq!(t.st, 3);
}

#[test]
fn only_a_syn_after_the_end_opens_again() {
    let mut t = Track::NEW;
    for (st, open) in [(0, false), (1, false), (2, false), (3, false), (4, true)] {
        t.st = st;
        assert_eq!(t.reopened(SYN), open);
        for f in [ACK, FIN | ACK, RST, SYN | ACK, SYN | RST, 0] { assert!(!t.reopened(f)); }
    }
}

#[test]
fn reading_a_segment() {
    let mut b = vec![0u8; 20];
    b[4..8].copy_from_slice(&7u32.to_be_bytes());
    b[8..12].copy_from_slice(&9u32.to_be_bytes());
    (b[12], b[13], b[15]) = (5 << 4, SYN, 200);
    let x = Seg::of(&b).unwrap();
    assert_eq!((x.flags, x.seq, x.ack, x.win, x.len, x.ws), (SYN, 7, 9, 200, 0, None));
    let with = |o: &[u8], data: usize| {
        let mut f = b.clone();
        f.extend_from_slice(o);
        f.resize(20 + o.len().next_multiple_of(4), 0);
        f[12] = ((f.len() / 4) as u8) << 4;
        f.resize(f.len() + data, 0xaa);
        Seg::of(&f).unwrap()
    };
    assert_eq!(with(&[2, 4, 5, 0xb4, 1, 3, 3, 7], 3).ws, Some(7));
    assert_eq!(with(&[2, 4, 5, 0xb4, 1, 3, 3, 7], 3).len, 3);
    assert_eq!(with(&[3, 3, 99], 0).ws, Some(14));
    // Broken options end the search.
    for o in [&[0, 3, 3, 7][..], &[8, 0, 3, 3, 7], &[8, 1, 3, 3, 7], &[8, 200, 3, 3], &[1, 1, 1, 3], &[1, 1, 3, 3]] { assert_eq!(with(o, 8).ws, None, "{o:?}"); }
    b[12] = 6 << 4;
    assert!(Seg::of(&b).is_none() && Seg::of(&b[..19]).is_none());
    b[12] = 4 << 4;
    assert!(Seg::of(&b).is_none());
}
