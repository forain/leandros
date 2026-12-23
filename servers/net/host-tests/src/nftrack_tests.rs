//! `ct state` for what is routed from bridge to bridge (`nftrack.rs`).

use crate::nfeval::{Ifc, Nat, Pkt, CT_EST, CT_INVALID, CT_REL, H_FWD, H_POST};
use crate::nfnl::forget;
use crate::nfnl_tests::*;
use crate::nftrack::{self, between, count, forget_port, Key, Way};

const SEC: u64 = 1_000_000_000;
const FIN: u8 = 1;
pub(crate) const SYN: u8 = 2;
const RST: u8 = 4;
pub(crate) const ACK: u8 = 16;

/// Packet `i` of a protocol without ports, each from another address.
pub(crate) fn other(to: u8, i: u32) -> Vec<u8> {
    let mut p = ip(false, 0, to, 253, &[0; 8]);
    p[13..16].copy_from_slice(&i.to_be_bytes()[1..]);
    p
}
/// An IP packet; the hosts are 10.89.1.n or fd00::n.
pub(crate) fn ip(v6: bool, from: u8, to: u8, l4: u8, body: &[u8]) -> Vec<u8> {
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
pub(crate) fn l4(sport: u16, dport: u16, n: usize) -> Vec<u8> {
    let mut b = [sport.to_be_bytes(), dport.to_be_bytes()].concat();
    b.resize(n, 0);
    b
}
pub(crate) fn tcp(v6: bool, from: (u8, u16), to: (u8, u16), flags: u8) -> Vec<u8> {
    let mut b = l4(from.1, to.1, 20);
    b[13] = flags;
    ip(v6, from.0, to.0, 6, &b)
}
pub(crate) fn udp(v6: bool, from: (u8, u16), to: (u8, u16)) -> Vec<u8> { ip(v6, from.0, to.0, 17, &l4(from.1, to.1, 10)) }
pub(crate) fn icmp(v6: bool, from: u8, to: u8, ty: u8, rest: &[u8]) -> Vec<u8> {
    let mut b = [&[ty, 0, 0, 0], rest].concat();
    b.resize(b.len().max(8), 0);
    ip(v6, from, to, if v6 { 58 } else { 1 }, &b)
}
/// From the container on port `by`.
fn go(by: u8, now: u64, p: &[u8]) -> bool { way(by, now, p, false) == Way::Plain }
/// `can`: its source could be translated.
fn way(by: u8, now: u64, p: &[u8], can: bool) -> Way {
    let Some(mut m) = Pkt::of(p) else { return Way::Drop };
    between(&mut m, by, Ifc::new(b"podman2", 18), now * SEC, can)
}

pub(crate) fn state(s: u32, v: i32) -> Vec<Vec<u8>> {
    vec![load("ct", 0), expr("bitwise", &[n32(1, 1), n32(2, 1), n32(3, 4), at(4 | NEST, &at(1, &host(s))), at(5 | NEST, &at(1, &host(0)))]),
         cmp(1, &host(0)), verdict(v, None)]
}

/// A masquerade is asked for with the first packet of a flow, and the flow is the caller's then.
#[test]
fn masquerade_between_bridges() {
    let _one = NS0.lock();
    forget(0);
    let post = nat_base("post", H_POST);
    assert_eq!(batch(0, &[table(), base("f", H_FWD), post, rule("post", &[expr("masq", &[])])]), 0);
    for v6 in [false, true] {
        let sent = udp(v6, (3, 5000), (4, 53));
        for _ in 0..2 { assert_eq!(way(1, 1, &sent, true), Way::From(Nat::Masq)); }
        assert_eq!(count(1), 0);
        // One that can't be translated goes on as it is, and so does the rest of its flow.
        assert_eq!(way(1, 1, &sent, false), Way::Plain);
        assert_eq!((way(1, 1, &sent, true), way(2, 1, &udp(v6, (4, 53), (3, 5000)), true)), (Way::Plain, Way::Plain));
        // What belongs to no flow is not translated.
        assert_eq!(way(1, 1, &tcp(v6, (3, 4000), (4, 80), RST), true), Way::Plain);
        forget(0);
        let post = nat_base("post", H_POST);
        assert_eq!(batch(0, &[table(), base("f", H_FWD), post, rule("post", &[expr("masq", &[])])]), 0);
    }
    assert_eq!(batch(0, &[rule("f", &[verdict(0, None)])]), 0);
    assert_eq!(way(1, 1, &udp(false, (3, 5000), (4, 53)), true), Way::Drop);
    forget(0);
}

/// The translated flows of a namespace: what is over goes when there is no room, then what nobody answered, and one
/// sender can't have them all.
#[test]
fn translated_flows_have_a_limit() {
    let t = nftrack::of(77);
    // From host `from`, its connection `n`, to port 8080 that is port 80 here. True: it goes on.
    let sent = |v6: bool, now: u64, from: u8, n: u32| {
        let p = tcp(v6, (from, 1024 + n as u16), (200, 8080), SYN);
        let (i, mut m) = (crate::nfpkt::parse(&p).unwrap(), Pkt::of(&p).unwrap());
        let k = Key::of(&i, &p).unwrap();
        t.judge(now * SEC, 1, &i, &p, None, &mut m, |_| true) && t.move_to(now * SEC, &k, k.sent_to((k.to().0, 80)))
    };
    // It is answered, and the opener goes on.
    let talk = |now: u64, from: u8, n: u32| {
        let me = (from, 1024 + n as u16);
        for (p, by) in [(tcp(false, (200, 80), me, SYN | ACK), 0), (tcp(false, me, (200, 8080), ACK), 1)] {
            let (i, mut m) = (crate::nfpkt::parse(&p).unwrap(), Pkt::of(&p).unwrap());
            let alias = if by == 0 { t.unmoved(now * SEC, &Key::of(&i, &p).unwrap()) } else { None };
            assert!(t.judge(now * SEC, by, &i, &p, alias, &mut m, |_| true));
        }
    };
    let there = |now: u64, from: u8, n: u32| {
        let p = tcp(false, (from, 1024 + n as u16), (200, 8080), ACK);
        t.moved(now * SEC, &Key::of(&crate::nfpkt::parse(&p).unwrap(), &p).unwrap()).is_some()
    };
    // Open connections of one host.
    for n in 0..100 { assert!(sent(false, 1, 3, n)); talk(1, 3, n); }
    // Another host begins any number that nobody answers: it has its share, and each new one finds room.
    assert!((0..5000).all(|n| sent(false, 2, 4, n)));
    let (all, most) = t.translated();
    assert!(most <= 256 && (300..=356).contains(&all), "{all} {most}");
    // So do many hosts together; what is open stays, and a new host gets in.
    assert!((0..8000).all(|n| sent(false, 3, 10 + (n % 100) as u8, n / 100)));
    assert!((900..=1024).contains(&t.translated().0));
    assert!(sent(false, 3, 5, 0) && (0..100).all(|n| there(3, 3, n)));
    // The addresses of one IPv6 network count as one host.
    assert!((0..1000).all(|n| sent(true, 4, 10 + (n % 100) as u8, n)));
    assert!(t.translated().1 <= 256);
    // Open ones are never given up, so their number ends at the share; when they are over there is room again.
    let open = (100..400).filter(|&n| { let ok = sent(false, 5 + n as u64, 3, n); if ok { talk(5 + n as u64, 3, n); } ok }).count();
    assert!((100..=156).contains(&open), "{open}");
    assert!(!sent(false, 1000, 3, 500) && there(1000, 3, 0));
    assert!((0..300).all(|n| sent(false, 600_000, 3, n)));
    nftrack::forget(77);
    // The table itself: one sender's open flows leave half of it to the others (each has eight places it can be in).
    let t = nftrack::of(78);
    let open = |from: u32, n: u32| {
        let me = |p: &mut Vec<u8>, at: usize| p[at + 1..at + 4].copy_from_slice(&from.to_be_bytes()[1..]);
        let mut p = [tcp(false, (1, n as u16), (200, 80), SYN), tcp(false, (200, 80), (1, n as u16), SYN | ACK), tcp(false, (1, n as u16), (200, 80), ACK)];
        for (i, p) in p.iter_mut().enumerate() { me(p, if i == 1 { 16 } else { 12 }); }
        p.iter().enumerate().all(|(n, p)| {
            let (i, mut m) = (crate::nfpkt::parse(p).unwrap(), Pkt::of(p).unwrap());
            t.judge(SEC, (n != 1) as u8, &i, p, None, &mut m, |_| true)
        })
    };
    let one = (0..5000).filter(|&n| open(1, n)).count();
    assert!((1900..=2048).contains(&one), "{one}");
    assert!((0..200).filter(|&n| open(2, n)).count() >= 170);
    nftrack::forget(78);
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
        // Datagrams: the answer passes, for half a minute, and for two after an exchange of some length.
        assert!(!go(b, 1, &udp(v6, (4, 22), (3, 5000))));
        assert!(go(a, 1, &udp(v6, (3, 5000), (4, 22))));
        assert!(go(b, 30, &udp(v6, (4, 22), (3, 5000))));
        assert!(go(b, 140, &udp(v6, (4, 22), (3, 5000))));
        assert!(go(a, 1000, &udp(v6, (3, 5001), (4, 22))) && go(b, 1001, &udp(v6, (4, 22), (3, 5001))));
        assert!(!go(b, 1032, &udp(v6, (4, 22), (3, 5001))));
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

    // Flows outlive the rules: flushed and loaded again.
    forget(0);
    let rules = || assert_eq!(batch(0, &[table(), base_policy("f", H_FWD, 0), rule("f", &state(CT_EST | CT_REL, 1)), rule("f", &ssh)]), 0);
    rules();
    assert!(go(a, 1, &tcp(false, (3, 4000), (4, 22), SYN)) && go(b, 1, &tcp(false, (4, 22), (3, 4000), SYN | ACK)));
    assert_eq!(batch(0, &[del_table()]), 0);
    rules();
    assert!(go(b, 2, &tcp(false, (4, 22), (3, 4000), ACK)));
    // The other side cannot open it once more.
    assert!(!go(b, 2, &tcp(false, (4, 22), (3, 4000), SYN)));
    // An error goes to who sent the packet it quotes, and to nobody else.
    let live = tcp(false, (3, 4000), (4, 22), ACK);
    let quote = [&[0; 4], &live[..]].concat();
    assert!(go(b, 2, &icmp(false, 4, 3, 3, &quote)));
    assert!(!go(b, 2, &icmp(false, 4, 5, 3, &quote)) && !go(b, 2, &icmp(false, 4, 4, 3, &quote)));
    // Fragments of others do not push out the verdict.
    assert!(go(a, 2, &frag(5, 22, true)));
    for id in 0..100 { go(9, 2, &frag(id, 80, true)); }
    assert!(go(a, 2, &frag(5, 22, false)));

    // One container has its share of the flows, and the others have room.
    forget(0);
    assert_eq!(batch(0, &[table(), base("f", H_FWD)]), 0);
    let conn = |by: u8, now: u64, i: u32, flags: &[u8]| {
        let (me, to) = ((by, (i >> 8) as u16 + 1), (200, i as u16));
        flags.iter().enumerate().all(|(n, &f)| if n % 2 == 0 { go(by, now, &tcp(false, me, to, f)) } else { go(99, now, &tcp(false, to, me, f)) })
    };
    let open = [SYN, SYN | ACK, ACK];
    let all = [SYN, SYN | ACK, ACK | FIN, ACK | FIN, ACK];
    // Short connections and questions in any number: closed and unanswered flows make room.
    assert!((0..20_000).all(|i| conn(7, 1, i, &all)));
    assert_eq!(count(7), 4096);
    assert!((0..20_000u32).all(|i| go(6, 1, &udp(false, (6, (i >> 8) as u16 + 1), (200, i as u16)))));
    assert_eq!(count(6), 4096);
    // Open ones keep their place, so there is an end to them.
    let held: Vec<u32> = (0..5000).filter(|&i| conn(7, 1 + i as u64, 100_000 + i, &open)).map(|i| 100_000 + i).collect();
    assert_eq!(held.len(), 4096);
    assert!((0..1000).all(|i| conn(8, 1, i, &open)));
    assert!(held.iter().all(|&i| conn(7, 6000, i, &[ACK])));
    // One closes, one more opens.
    assert!(conn(7, 6000, held[0], &[RST]));
    assert!((0..64).any(|t| conn(7, 6001 + t, 200_000, &open)));
    // Answered pings of many containers fill the table and give way; what is open stays.
    let mut lost = 0;
    for by in 20..36u8 {
        for i in 0..4000u32 {
            let id = [i as u8, (i >> 8) as u8];
            if !(go(by, 9000, &icmp(false, by, 200, 8, &id)) && go(99, 9000, &icmp(false, 200, by, 0, &id))) { lost += 1; }
        }
    }
    assert_eq!(lost, 0);
    assert!((0..1000).all(|i| conn(10, 9000, i, &open)));
    assert!((0..1000).all(|i| conn(8, 9000, i, &[ACK])) && (0..1000).all(|i| conn(10, 9000, i, &[ACK])));
    assert_eq!((count(8), count(10)), (1000, 1000));
    // Flows of other protocols live long, and give way too.
    assert!((0..40_000).all(|i| go(40 + (i / 4000) as u8, 9100, &other(200, i))));
    assert!((40..50).map(count).sum::<u32>() > 20_000);
    assert!((0..1000).all(|i| conn(11, 9100, i, &open)));
    assert!((0..1000).all(|i| conn(8, 9100, i, &[ACK])) && (0..1000).all(|i| conn(10, 9100, i, &[ACK])));
    forget_port(7);
    assert_eq!((count(7), count(8)), (0, 1000));
    assert!(conn(7, 1, 300_000, &open));
    forget(0);
}
