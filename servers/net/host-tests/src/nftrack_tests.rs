//! `ct state` for what is routed from bridge to bridge (`nftrack.rs`).

use crate::nfeval::{Ifc, Pkt, CT_EST, CT_INVALID, CT_REL, H_FWD};
use crate::nfnl::forget;
use crate::nfnl_tests::*;
use crate::nftrack::{between, forget_port};

const SEC: u64 = 1_000_000_000;
const FIN: u8 = 1;
const SYN: u8 = 2;
const RST: u8 = 4;
const ACK: u8 = 16;

/// An IP packet; the hosts are 10.89.1.n or fd00::n.
fn ip(v6: bool, from: u8, to: u8, l4: u8, body: &[u8]) -> Vec<u8> {
    let mut p;
    if v6 {
        p = vec![0x60, 0, 0, 0];
        p.extend_from_slice(&(body.len() as u16).to_be_bytes());
        p.extend_from_slice(&[l4, 64]);
        for n in [from, to] { p.push(0xfd); p.extend_from_slice(&[0; 14]); p.push(n); }
    } else {
        p = vec![0x45, 0];
        p.extend_from_slice(&(20 + body.len() as u16).to_be_bytes());
        p.extend_from_slice(&[0, 7, 0, 0, 64, l4, 0, 0, 10, 89, 1, from, 10, 89, 1, to]);
    }
    p.extend_from_slice(body);
    p
}
fn l4(sport: u16, dport: u16, n: usize) -> Vec<u8> {
    let mut b = [sport.to_be_bytes(), dport.to_be_bytes()].concat();
    b.resize(n, 0);
    b
}
fn tcp(v6: bool, from: (u8, u16), to: (u8, u16), flags: u8) -> Vec<u8> {
    let mut b = l4(from.1, to.1, 20);
    b[13] = flags;
    ip(v6, from.0, to.0, 6, &b)
}
fn udp(v6: bool, from: (u8, u16), to: (u8, u16)) -> Vec<u8> { ip(v6, from.0, to.0, 17, &l4(from.1, to.1, 10)) }
fn icmp(v6: bool, from: u8, to: u8, ty: u8, rest: &[u8]) -> Vec<u8> {
    let mut b = [&[ty, 0, 0, 0], rest].concat();
    b.resize(b.len().max(8), 0);
    ip(v6, from, to, if v6 { 58 } else { 1 }, &b)
}
/// From the container on port `by`.
fn go(by: u8, now: u64, p: &[u8]) -> bool {
    let Some(mut m) = Pkt::of(p) else { return false };
    between(&mut m, by, Ifc::new(b"podman2", 18), now * SEC)
}

fn state(s: u32, v: i32) -> Vec<Vec<u8>> {
    vec![load("ct", 0), expr("bitwise", &[n32(1, 1), n32(2, 1), n32(3, 4), at(4 | NEST, &at(1, &host(s))), at(5 | NEST, &at(1, &host(0)))]),
         cmp(1, &host(0)), verdict(v, None)]
}

#[test]
fn flows_between_bridges() {
    let _one = NS0.lock();
    // Answers and port 22 pass, the rest does not.
    let ssh = [dport(22), vec![verdict(1, None)]].concat();
    assert_eq!(batch(0, &[table(), base_policy("f", H_FWD, 0), rule("f", &state(CT_EST | CT_REL, 1)), rule("f", &ssh)]), 0);
    let (a, b) = (1, 2);
    for v6 in [false, true] {
        // A segment that answers nothing is not established, whatever its flags.
        for flags in [0, FIN, RST, ACK, SYN | ACK, ACK | FIN, ACK | RST, SYN | FIN, 0x3f] { assert!(!go(b, 1, &tcp(v6, (4, 80), (3, 4000), flags)), "{flags:x}"); }
        assert!(!go(a, 1, &tcp(v6, (3, 4000), (4, 80), SYN)));
        assert!(!go(b, 1, &tcp(v6, (4, 80), (3, 4000), SYN | ACK)));
        // A connection.
        assert!(go(a, 1, &tcp(v6, (3, 4000), (4, 22), SYN)));
        assert!(go(b, 1, &tcp(v6, (4, 22), (3, 4000), SYN | ACK)));
        assert!(go(a, 1, &tcp(v6, (3, 4000), (4, 22), ACK)));
        assert!(!go(b, 1, &tcp(v6, (4, 22), (3, 4001), ACK)));
        assert!(!go(b, 1, &tcp(v6, (5, 22), (3, 4000), ACK)));
        // Days later still; after a reset not.
        assert!(go(b, 400_000, &tcp(v6, (4, 22), (3, 4000), ACK)));
        assert!(go(b, 400_000, &tcp(v6, (4, 22), (3, 4000), RST)));
        assert!(!go(b, 400_011, &tcp(v6, (4, 22), (3, 4000), ACK)));
        // Datagrams: the answer passes, for half a minute, then for two.
        assert!(!go(b, 1, &udp(v6, (4, 22), (3, 5000))));
        assert!(go(a, 1, &udp(v6, (3, 5000), (4, 22))));
        assert!(go(b, 30, &udp(v6, (4, 22), (3, 5000))));
        assert!(go(b, 140, &udp(v6, (4, 22), (3, 5000))));
        assert!(!go(b, 261, &udp(v6, (4, 22), (3, 5000))));
        // An error about it passes too, one about something else does not.
        let sent = udp(v6, (3, 6000), (4, 22));
        assert!(go(a, 300, &sent));
        let ty = if v6 { 1 } else { 3 };
        assert!(go(b, 300, &icmp(v6, 4, 3, ty, &[&[0; 4], &sent[..]].concat())));
        assert!(!go(b, 300, &icmp(v6, 4, 3, ty, &[&[0; 4], &udp(v6, (3, 6001), (4, 22))[..]].concat())));
    }
    // Echoes: the answer to the one that was let out.
    let ping = [load("meta", 16), cmp(0, &[1]), expr("payload", &[n32(1, 1), n32(2, 2), n32(3, 0), n32(4, 1)]), cmp(0, &[8]), verdict(1, None)];
    assert_eq!(batch(0, &[rule("f", &ping)]), 0);
    assert!(!go(b, 1, &icmp(false, 4, 3, 0, &[0, 9])));
    assert!(go(a, 1, &icmp(false, 3, 4, 8, &[0, 9])));
    assert!(go(b, 1, &icmp(false, 4, 3, 0, &[0, 9])));
    assert!(!go(b, 1, &icmp(false, 4, 3, 0, &[0, 10])));
    // Later fragments go the way of the first.
    let frag = |id: u8, port: u16, first: bool| {
        let mut p = udp(false, (3, 7000), (4, port));
        p[5] = id;
        (p[6], p[7]) = if first { (0x20, 0) } else { (0, 1) };
        p
    };
    assert!(go(a, 1, &frag(1, 22, true)) && go(a, 1, &frag(1, 22, false)));
    assert!(!go(a, 1, &frag(2, 80, true)) && !go(a, 1, &frag(2, 80, false)));
    assert!(!go(a, 1, &frag(3, 22, false)));

    // What cannot begin anything is invalid, not new.
    forget(0);
    assert_eq!(batch(0, &[table(), base_policy("f", H_FWD, 1), rule("f", &state(CT_INVALID, 0))]), 0);
    for flags in [0, FIN, RST, SYN | ACK, ACK | FIN, SYN | FIN] { assert!(!go(b, 1, &tcp(false, (4, 80), (3, 4000), flags)), "{flags:x}"); }
    for flags in [SYN, ACK] { assert!(go(b, 1, &tcp(false, (4, 80), (3, 4000 + flags as u16), flags)), "{flags:x}"); }

    // One container has its share of the flows; the others have room, and it has again when its flows are over or it is gone.
    forget(0);
    assert_eq!(batch(0, &[table(), base("f", H_FWD)]), 0);
    let some = |by: u8, now: u64, n: u32| (0..n).filter(|&i| go(by, now, &udp(false, (by, (i >> 8) as u16 + 1), (200, i as u16)))).count();
    assert_eq!(some(7, 1, 6000), 4096);
    assert_eq!(some(8, 1, 1000), 1000);
    assert_eq!(some(7, 40, 100), 100);
    assert_eq!(some(7, 40, 6000), 4096);
    forget_port(7);
    assert_eq!(some(7, 40, 6000), 4096);
    forget(0);
}
