//! The packet filter of a stack (`nfhook.rs`): which frames pass. The flow table
//! itself is tested in `nftrack_tests`.

use crate::nfeval::{Ifc, Pkt, CT_EST, CT_NEW, CT_REL, CT_UNTRACKED, H_FWD, H_IN, H_OUT, H_POST, H_PRE};
use crate::nfhook::Gate;
use crate::nfnl::{forget, forward, handle};
use crate::nfnl_tests::*;
use crate::nftrack_tests::{icmp, ip, l4, other, state, tcp, udp, ACK, SYN};

const SEC: u64 = 1_000_000_000;
const ME: u8 = 1;
const PEER: u8 = 9;

fn addr(v6: bool, n: u8) -> (bool, [u8; 16]) {
    let mut a = [0; 16];
    if v6 { a[0] = 0xfd; a[15] = n; } else { a[..4].copy_from_slice(&[10, 89, 1, n]); }
    (v6, a)
}
/// The packet in an Ethernet frame.
fn eth(p: &[u8]) -> Vec<u8> {
    let mut f = vec![2; 12];
    f.extend_from_slice(if p[0] >> 4 == 6 { &[0x86, 0xdd] } else { &[8, 0] });
    f.extend_from_slice(p);
    f
}
/// The gate of eth0 of `ns` at a time.
fn gate(ns: u16, now: u64) -> Option<Gate> { Gate::new(ns, Ifc::new(b"eth0", 2), || vec![addr(false, ME), addr(true, ME)], now * SEC) }
fn rx(ns: u16, now: u64, p: &[u8]) -> bool { gate(ns, now).unwrap().rx(&mut eth(p), None) }
fn tx(ns: u16, now: u64, p: &[u8]) -> bool { gate(ns, now).unwrap().tx(&mut eth(p)) }

fn then(mut m: Vec<Vec<u8>>, v: i32) -> Vec<Vec<u8>> { m.push(verdict(v, None)); m }
/// The usual firewall: answers and port 22 come in, everything goes out.
fn firewall(ns: u16, hook: u32) {
    assert_eq!(batch(ns, &[table(), base_policy("in", hook, 0), rule("in", &state(CT_EST | CT_REL, 1)), rule("in", &then(dport(22), 1))]), 0);
}

/// Neighbour discovery has no flow: it is neither new nor related, and passes only by a rule of its own.
#[test]
fn neighbour_discovery_needs_a_rule() {
    let _one = NS0.lock();
    for ns in [0, 141] {
        for (more, passes) in [(0, false), (CT_UNTRACKED, true)] {
            assert_eq!(batch(ns, &[table(), base_policy("out", H_OUT, 0), rule("out", &state(CT_NEW | CT_EST | CT_REL | more, 1))]), 0);
            for ty in [135, 136] { assert_eq!(tx(ns, 1, &icmp(true, ME, PEER, ty, &[0; 20])), passes); }
            assert!(tx(ns, 1, &udp(true, (ME, 4000), (PEER, 53))));
            forget(ns);
        }
    }
}

#[test]
fn a_firewall_lets_answers_in() {
    let _one = NS0.lock();
    for ns in [0, 140] {
        for hook in [H_IN, H_PRE] {
            firewall(ns, hook);
            for v6 in [false, true] {
                assert!(!rx(ns, 1, &tcp(v6, (PEER, 5000), (ME, 80), SYN)));
                assert!(rx(ns, 1, &tcp(v6, (PEER, 5000), (ME, 22), SYN)));
                assert!(!rx(ns, 1, &udp(v6, (PEER, 5000), (ME, 80))));
                // Out, and the answers; not to another port, nor from another host.
                assert!(!rx(ns, 1, &tcp(v6, (PEER, 80), (ME, 4000), SYN | ACK)));
                assert!(tx(ns, 1, &tcp(v6, (ME, 4000), (PEER, 80), SYN)));
                assert!(rx(ns, 1, &tcp(v6, (PEER, 80), (ME, 4000), SYN | ACK)));
                assert!(!rx(ns, 1, &tcp(v6, (PEER, 80), (ME, 4001), ACK)));
                assert!(!rx(ns, 1, &tcp(v6, (8, 80), (ME, 4000), ACK)));
                let sent = udp(v6, (ME, 4000), (PEER, 53));
                assert!(tx(ns, 1, &sent) && rx(ns, 1, &udp(v6, (PEER, 53), (ME, 4000))));
                let (ask, answer, error) = if v6 { (128, 129, 1) } else { (8, 0, 3) };
                assert!(tx(ns, 1, &icmp(v6, ME, PEER, ask, &[0, 7])) && rx(ns, 1, &icmp(v6, PEER, ME, answer, &[0, 7])));
                assert!(!rx(ns, 1, &icmp(v6, PEER, ME, ask, &[0, 7])));
                // A router on the way about the datagram.
                assert!(rx(ns, 1, &icmp(v6, 7, ME, error, &[&[0; 4], &sent[..]].concat())));
                // A connection from before the rules is known again once this side sent.
                assert!(!rx(ns, 1, &tcp(v6, (PEER, 443), (ME, 4002), ACK)));
                assert!(tx(ns, 1, &tcp(v6, (ME, 4002), (PEER, 443), ACK)) && rx(ns, 1, &tcp(v6, (PEER, 443), (ME, 4002), ACK)));
            }
            // Not IP is not the filter's; cut off, or not what the frame says, is nothing.
            let mut g = gate(ns, 1).unwrap();
            let mut f = eth(&tcp(false, (PEER, 1), (ME, 22), SYN));
            assert!(g.rx(&mut f, None) && !g.rx(&mut f[..40], None) && !g.rx(&mut f[..10], None));
            f[12..14].copy_from_slice(&[0x86, 0xdd]);
            assert!(!g.rx(&mut f, None));
            f[12..14].copy_from_slice(&[8, 6]);
            assert!(g.rx(&mut f, None));
            // The net server's DHCPv4 client, in the initial namespace only.
            assert_eq!(rx(ns, 1, &udp(false, (PEER, 67), (ME, 68))), ns == 0);
            assert!(!rx(ns, 1, &udp(false, (PEER, 67), (ME, 69))));
            forget(ns);
        }
    }
}

#[test]
fn output_rules_hold_back_what_is_sent() {
    let _one = NS0.lock();
    for ns in [0, 141] {
        for hook in [H_OUT, H_POST] {
            assert_eq!(batch(ns, &[table(), base("out", hook), rule("out", &then(dport(25), 0))]), 0);
            for v6 in [false, true] {
                assert!(!tx(ns, 1, &tcp(v6, (ME, 4000), (PEER, 25), SYN)));
                assert!(tx(ns, 1, &tcp(v6, (ME, 4000), (PEER, 26), SYN)));
                assert!(rx(ns, 1, &tcp(v6, (PEER, 4000), (ME, 25), SYN)));
            }
            forget(ns);
        }
    }
}

#[test]
fn own_traffic_is_on_lo() {
    let ns = 142;
    let lo = |key: u32| then(vec![load("meta", key), cmp(0, b"lo\0")], 1);
    assert_eq!(batch(ns, &[table(), base_policy("in", H_IN, 0), rule("in", &lo(6)), base_policy("out", H_OUT, 0), rule("out", &lo(7))]), 0);
    for v6 in [false, true] {
        let (own, other) = (tcp(v6, (ME, 4000), (ME, 80), SYN), tcp(v6, (PEER, 4000), (ME, 80), SYN));
        // The frame of this host itself, and one with the same addresses that came through eth0.
        assert!(gate(ns, 1).unwrap().rx(&mut eth(&own), Some(Ifc::LO)) && tx(ns, 1, &own));
        assert!(!rx(ns, 1, &own));
        // Another sender is not on lo, whoever hands the frame over.
        assert!(!gate(ns, 1).unwrap().rx(&mut eth(&other), Some(Ifc::LO)));
        assert!(!rx(ns, 1, &other) && !tx(ns, 1, &tcp(v6, (ME, 80), (PEER, 4000), SYN)));
    }
    forget(ns);
}

/// What arrives on eth1 for the address of eth0 is in the stack of eth0 and came through eth1; the same on the way through
/// the host, and for the stack of a bridge.
#[test]
fn the_input_interface_is_where_a_frame_arrived() {
    let ns = 149;
    let (eth0, eth1, br) = (Ifc::new(b"eth0", 2), Ifc::new(b"eth1", 3), Ifc::new(b"podman0", 9));
    let refuse = |name: &[u8]| rule("c", &then(vec![load("meta", 6), cmp(0, name)], 0));
    for v6 in [false, true] {
        let mut f = eth(&tcp(v6, (PEER, 4000), (ME, 80), SYN));
        let mut own = eth(&tcp(v6, (ME, 4000), (ME, 80), SYN));
        for hook in [H_PRE, H_IN] {
            assert_eq!(batch(ns, &[table(), base("c", hook), refuse(b"eth1\0")]), 0);
            let mut g = gate(ns, 1).unwrap();
            assert!(!g.rx(&mut f, Some(eth1)) && g.rx(&mut f, None));
            // Also with addresses of this host; only what it sent itself is on lo.
            assert!(!g.rx(&mut own, Some(eth1)) && g.rx(&mut own, None) && g.rx(&mut own, Some(Ifc::LO)));
            assert!(g.tx(&mut eth(&tcp(v6, (ME, 80), (PEER, 4000), SYN | ACK))));
            forget(ns);
            assert_eq!(batch(ns, &[table(), base("c", hook), refuse(b"podman0\0")]), 0);
            let mut b = Gate::new(ns, br, || vec![addr(v6, ME)], SEC).unwrap();
            assert!(!b.rx(&mut f, None) && b.rx(&mut f, Some(eth1)) && b.rx(&mut own, Some(Ifc::LO)));
            forget(ns);
        }
        for hook in [H_PRE, H_FWD] {
            assert_eq!(batch(ns, &[table(), base("c", hook), refuse(b"eth1\0")]), 0);
            let through = |iif, oif| forward(ns, &mut Pkt { iif, ..Pkt::of(&f[14..]).unwrap() }, oif).is_some();
            assert!(!through(eth1, eth0) && through(eth0, eth1) && !through(eth1, br) && through(br, eth1));
            forget(ns);
        }
    }
}

#[test]
fn only_rules_that_do_something_make_a_gate() {
    let ns = 143;
    assert!(gate(ns, 1).is_none());
    // Accepting, translating and forwarding rules do not concern a stack.
    assert_eq!(batch(ns, &[table(), base("in", H_IN), rule("in", &then(dport(53), 1)), base_policy("fwd", H_FWD, 0)]), 0);
    assert!(gate(ns, 1).is_none());
    assert_eq!(batch(ns, &[rule("in", &[expr("counter", &[])])]), 0);
    assert!(gate(ns, 1).is_some());
    forget(ns);
    // Nor does what netavark loads in the initial namespace, whose translations are the forwarder's; in others the
    // stacks translate.
    let _one = NS0.lock();
    for ns in [0, ns] {
        forget(ns);
        for b in crate::netavark21::TWO { assert_eq!(errno(&handle(ns, 1, true, &hex(b))), 0); }
        assert_eq!(gate(ns, 1).is_some(), ns != 0);
        forget(ns);
    }
}

#[test]
fn fragments_follow_the_first() {
    let ns = 144;
    firewall(ns, H_IN);
    // Behind an IPv6 fragment header: offset in units of 8, more to come.
    let frag = |id: u8, port: u16, first: bool| ip(true, PEER, ME, 44, &[&[17, 0, 0, if first { 1 } else { 8 }, 0, 0, 0, id], &l4(5000, port, 16)[..]].concat());
    assert!(rx(ns, 1, &frag(1, 22, true)) && rx(ns, 1, &frag(1, 22, false)));
    assert!(!rx(ns, 1, &frag(2, 80, true)) && !rx(ns, 1, &frag(2, 80, false)));
    assert!(!rx(ns, 1, &frag(3, 22, false)));
    forget(ns);
}

#[test]
fn a_flood_does_not_displace_answered_flows() {
    let ns = 145;
    // Counting only: everything passes.
    assert_eq!(batch(ns, &[table(), base("in", H_IN), rule("in", &[expr("counter", &[])])]), 0);
    let mut g = gate(ns, 1).unwrap();
    let answer = |p| udp(false, (PEER, 7), (ME, p));
    for p in 0..100 { assert!(g.tx(&mut eth(&udp(false, (ME, p), (PEER, 7)))) && g.rx(&mut eth(&answer(p)), None)); }
    for p in 0..20_000 { assert!(g.rx(&mut eth(&udp(false, (PEER, p), (ME, 9000))), None)); }
    assert!((2000..=4096).contains(&g.track().flows()), "{}", g.track().flows());
    for p in 0..100 { assert!(g.track().known(SEC, &answer(p))); }
    forget(ns);
}

#[test]
fn short_flows_give_way_to_new_ones() {
    let _one = NS0.lock();
    for ns in [0, 148] { for ping in [true, false] { give_way(ns, ping); } }
}
/// 40,000 answered pings, or packets of a protocol without ports, then new connections.
fn give_way(ns: u16, ping: bool) {
    // Counting only: everything passes.
    assert_eq!(batch(ns, &[table(), base("in", H_IN), rule("in", &[expr("counter", &[])])]), 0);
    let open = |p| {
        let mut g = gate(ns, 1).unwrap();
        g.tx(&mut eth(&tcp(false, (ME, p), (PEER, 80), SYN))) && g.rx(&mut eth(&tcp(false, (PEER, 80), (ME, p), SYN | ACK)), None) && g.tx(&mut eth(&tcp(false, (ME, p), (PEER, 80), ACK)))
    };
    assert!((0..500).all(open));
    for i in 0..40_000u32 {
        let id = [(i >> 8) as u8, i as u8];
        if ping { assert!(rx(ns, 1, &icmp(false, PEER, ME, 8, &id)) && tx(ns, 1, &icmp(false, ME, PEER, 0, &id)), "{i}"); }
        else { assert!(rx(ns, 1, &other(ME, i)), "{i}"); }
    }
    assert!((1000..1100).all(open));
    let g = gate(ns, 1).unwrap();
    assert!((0..500).all(|p| g.track().known(SEC, &tcp(false, (PEER, 80), (ME, p), ACK))));
    drop(g);
    forget(ns);
}

#[test]
fn a_poll_ends_when_its_budget_is_used() {
    let ns = 146;
    let long: Vec<Vec<u8>> = vec![load("ct", 0); 100];
    let mut m = vec![table(), base("in", H_IN), rule("in", &[expr("counter", &[])])];
    m.extend(vec![rule("in", &long); 20]);
    assert_eq!(batch(ns, &m), 0);
    let mut f = eth(&udp(false, (PEER, 1), (ME, 2)));
    let mut g = gate(ns, 1).unwrap();
    let n = (0..100_000).take_while(|_| g.rx(&mut f, None)).count();
    assert!((200..300).contains(&n), "{n}");
    // The next poll has a new one.
    assert!(gate(ns, 1).unwrap().rx(&mut f, None));
    forget(ns);
}

/// The IP and the transport checksum of the frame hold (`set`: write them).
fn sums(f: &mut [u8], set: bool) -> bool {
    fn sum(b: &[u8], mut s: u32) -> u32 {
        for c in b.chunks(2) { s += u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)]) as u32; }
        while s >> 16 != 0 { s = (s & 0xffff) + (s >> 16); }
        s
    }
    let p = &mut f[14..];
    let v6 = p[0] >> 4 == 6;
    let (hl, l4, from) = if v6 { (40, p[6], 8) } else { (20, p[9], 12) };
    let c = hl + if l4 == 17 { 6 } else { 16 };
    let pseudo = l4 as u32 + (p.len() - hl) as u32;
    if set {
        if !v6 { p[10..12].fill(0); let s = !sum(&p[..20], 0) as u16; p[10..12].copy_from_slice(&s.to_be_bytes()); }
        p[c..c + 2].fill(0);
        let s = !sum(&p[from..], pseudo) as u16;
        p[c..c + 2].copy_from_slice(&s.to_be_bytes());
    }
    (v6 || sum(&p[..20], 0) == 0xffff) && sum(&p[from..], pseudo) == 0xffff
}
/// Rules that translate the destination to this address and port.
fn dnat_to(a: &[u8], port: u16) -> Vec<Vec<u8>> {
    let imm = |r: u32, v: &[u8]| expr("immediate", &[n32(1, r), at(2 | NEST, &at(1, v))]);
    vec![imm(1, a), imm(2, &port.to_be_bytes()), expr("nat", &[n32(1, 1), n32(2, if a.len() == 16 { 10 } else { 2 }), n32(3, 1), n32(5, 2)])]
}

/// Prerouting of a namespace other than the first one translates to an address of the interface, and the answers back.
#[test]
fn a_namespace_translates_to_itself() {
    let _one = NS0.lock();
    let ns = 150;
    for v6 in [false, true] {
        let me = addr(v6, ME).1;
        let len = if v6 { 16 } else { 4 };
        let make = |to: &[u8]| assert_eq!(batch(ns, &[table(), nat_base("pre", H_PRE),
            rule("pre", &[dport(8080), dnat_to(to, 80)].concat())]), 0);
        make(&me[..len]);
        for t in [tcp as fn(bool, (u8, u16), (u8, u16), u8) -> Vec<u8>, |v6, a, b, _| udp(v6, a, b)] {
            // The same ports a second time are the same flow.
            for (n, flags) in [(1, SYN), (1, SYN), (2, ACK)] {
                let mut f = eth(&t(v6, (PEER, 5000), (ME, 8080), flags));
                sums(&mut f, true);
                assert!(gate(ns, n).unwrap().rx(&mut f, None));
                assert!(sums(&mut f, false));
                let mut want = eth(&t(v6, (PEER, 5000), (ME, 80), flags));
                sums(&mut want, true);
                assert_eq!(f, want);
                let mut f = eth(&t(v6, (ME, 80), (PEER, 5000), SYN | ACK));
                sums(&mut f, true);
                assert!(gate(ns, n).unwrap().tx(&mut f));
                let mut want = eth(&t(v6, (ME, 8080), (PEER, 5000), SYN | ACK));
                sums(&mut want, true);
                assert_eq!(f, want);
            }
            // Another port and another peer are left alone, and so is what this side sends from that port itself.
            for p in [t(v6, (PEER, 5000), (ME, 8081), SYN), t(v6, (PEER, 5001), (ME, 81), SYN)] {
                let mut f = eth(&p);
                assert!(gate(ns, 2).unwrap().rx(&mut f, None));
                assert_eq!(f, eth(&p));
            }
            let own = eth(&t(v6, (ME, 80), (PEER, 5002), SYN));
            let mut f = own.clone();
            assert!(gate(ns, 2).unwrap().tx(&mut f));
            assert_eq!(f, own);
            // That connection is there already: the translated one can't have the same ports.
            assert!(!rx(ns, 2, &t(v6, (PEER, 5002), (ME, 8080), SYN)));
        }
        forget(ns);
        // To another host it would have to be forwarded.
        make(&addr(v6, 7).1[..len]);
        assert!(!rx(ns, 1, &tcp(v6, (PEER, 5000), (ME, 8080), SYN)) && rx(ns, 1, &tcp(v6, (PEER, 5000), (ME, 80), SYN)));
        forget(ns);
    }
    // The first namespace translates in `fwd.rs`.
    assert_eq!(batch(0, &[table(), nat_base("pre", H_PRE), rule("pre", &dnat_to(&[10, 89, 1, ME], 80))]), 0);
    assert!(gate(0, 1).is_none());
    forget(0);
}
