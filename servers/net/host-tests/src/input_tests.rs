//! The vendored smoltcp fed with well-formed, odd and randomly changed frames: IPv6 options as
//! RFC 8200 and Linux handle them, fragments, neighbour entries, leases, and a seeded run of
//! changed packets of every protocol (this suite builds with overflow checks).

use std::collections::VecDeque;

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium};
use smoltcp::socket::{dhcpv4, icmp, raw, tcp, udp};
use smoltcp::time::Instant;
use smoltcp::wire::*;

use crate::frames;

const ME: [u8; 6] = [2, 0, 0, 0, 0x10, 3];
const PEER: [u8; 6] = [2, 0xaa, 0, 0, 0, 0x77];
const ME4: [u8; 4] = [192, 168, 1, 50];
const PEER4: [u8; 4] = [192, 168, 1, 1];
const ME6: [u8; 16] = [0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x50];
const PEER6: [u8; 16] = [0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
const ALL_NODES: [u8; 16] = [0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];

#[derive(Default)]
struct Wire { rx: VecDeque<Vec<u8>>, tx: Vec<Vec<u8>> }
struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut Vec<Vec<u8>>);
impl smoltcp::phy::RxToken for Rx {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(mut self, f: F) -> R { f(&mut self.0) }
}
impl smoltcp::phy::TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        assert!(len <= 1514, "a frame of {len} bytes");
        let mut b = vec![0u8; len];
        let r = f(&mut b);
        self.0.push(b);
        r
    }
}
impl Device for Wire {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;
    fn receive(&mut self, _t: Instant) -> Option<(Rx, Tx<'_>)> {
        let f = self.rx.pop_front()?;
        Some((Rx(f), Tx(&mut self.tx)))
    }
    fn transmit(&mut self, _t: Instant) -> Option<Tx<'_>> { Some(Tx(&mut self.tx)) }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet;
        c.max_transmission_unit = 1514;
        c
    }
}

struct Host { iface: Interface, set: SocketSet<'static>, wire: Wire, now: i64 }

impl Host {
    fn new() -> Host {
        let mut cfg = Config::new(HardwareAddress::Ethernet(EthernetAddress(ME)));
        cfg.random_seed = 0x5eed;
        let mut wire = Wire::default();
        let mut iface = Interface::new(cfg, &mut wire, Instant::from_millis(0));
        iface.update_ip_addrs(|v| {
            v.push(IpCidr::new(IpAddress::Ipv4(Ipv4Address(ME4)), 24)).unwrap();
            v.push(IpCidr::new(IpAddress::Ipv6(Ipv6Address(ME6)), 64)).unwrap();
        });
        let mut h = Host { iface, set: SocketSet::new(vec![]), wire, now: 1000 };
        for g in [IpAddress::v4(224, 0, 0, 251), IpAddress::Ipv6(Ipv6Address(ALL_NODES))] {
            let _ = h.iface.join_multicast_group(&mut h.wire, g, Instant::from_millis(h.now));
        }
        h.poll();
        h
    }
    fn poll(&mut self) -> Vec<Vec<u8>> {
        self.now += 1;
        self.iface.poll(Instant::from_millis(self.now), &mut self.wire, &mut self.set);
        std::mem::take(&mut self.wire.tx)
    }
    /// The frames sent in answer to `f`.
    fn feed(&mut self, f: Vec<u8>) -> Vec<Vec<u8>> {
        self.wire.rx.push_back(f);
        self.poll()
    }
    fn udp(&mut self, port: u16) -> SocketHandle {
        let b = |n| udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 16], vec![0; n]);
        let mut s = udp::Socket::new(b(70_000), b(70_000));
        s.bind(port).unwrap();
        self.set.add(s)
    }
    fn received(&mut self, h: SocketHandle) -> Vec<Vec<u8>> {
        let s = self.set.get_mut::<udp::Socket>(h);
        let mut v = Vec::new();
        while let Ok((d, _)) = s.recv() { v.push(d.to_vec()); }
        v
    }
}

fn sum(b: &[u8]) -> u32 { b.chunks(2).map(|c| u32::from(c[0]) << 8 | u32::from(*c.get(1).unwrap_or(&0))).sum() }
fn fold(mut s: u32) -> u16 { while s >> 16 != 0 { s = (s & 0xffff) + (s >> 16); } !(s as u16) }

fn eth(ty: u16, p: &[u8]) -> Vec<u8> {
    let mut f = [ME, PEER].concat();
    f.extend_from_slice(&ty.to_be_bytes());
    f.extend_from_slice(p);
    f
}

/// An IPv4 packet, its header checksum and that of the whole message in it filled in.
fn ip4(src: [u8; 4], dst: [u8; 4], proto: u8, id: u16, frag: u16, l4: &[u8]) -> Vec<u8> {
    let mut p = vec![0x45, 0];
    p.extend_from_slice(&((20 + l4.len()) as u16).to_be_bytes());
    p.extend_from_slice(&id.to_be_bytes());
    p.extend_from_slice(&frag.to_be_bytes());
    p.extend_from_slice(&[64, proto, 0, 0]);
    p.extend_from_slice(&src);
    p.extend_from_slice(&dst);
    p.extend_from_slice(l4);
    fix_sums(&mut p);
    p
}
fn ip6(src: [u8; 16], dst: [u8; 16], next: u8, hop: u8, p: &[u8]) -> Vec<u8> {
    let mut v = vec![0x60, 0, 0, 0];
    v.extend_from_slice(&(p.len() as u16).to_be_bytes());
    v.extend_from_slice(&[next, hop]);
    v.extend_from_slice(&src);
    v.extend_from_slice(&dst);
    v.extend_from_slice(p);
    fix_sums(&mut v);
    v
}

/// Fill in the checksums of a packet as far as its (maybe changed) headers allow it.
fn fix_sums(p: &mut [u8]) {
    if p.len() < 20 { return; }
    let (proto, at, pseudo) = if p[0] >> 4 == 4 {
        let ihl = (p[0] & 15) as usize * 4;
        if ihl < 20 || p.len() < ihl { return; }
        p[10] = 0; p[11] = 0;
        let c = fold(sum(&p[..ihl]));
        p[10..12].copy_from_slice(&c.to_be_bytes());
        if u16::from_be_bytes([p[6], p[7]]) & 0x3fff != 0 { return; }
        (p[9], ihl, sum(&p[12..20]))
    } else {
        if p.len() < 40 { return; }
        // Behind extension headers too.
        let (mut next, mut at) = (p[6], 40);
        while matches!(next, 0 | 43 | 60) && p.len() >= at + 8 {
            next = p[at];
            at += 8 + p[at + 1] as usize * 8;
        }
        if at > p.len() { return; }
        (next, at, sum(&p[8..40]))
    };
    let end = if p[0] >> 4 == 4 { u16::from_be_bytes([p[2], p[3]]) as usize } else { 40 + u16::from_be_bytes([p[4], p[5]]) as usize };
    let end = end.min(p.len());
    if end < at { return; }
    let l4 = &mut p[at..end];
    let (off, ph) = match proto {
        1 | 2 => (2, 0),
        6 => (16, pseudo + 6 + l4.len() as u32),
        17 => (6, pseudo + 17 + l4.len() as u32),
        58 => (2, pseudo + 58 + l4.len() as u32),
        _ => return,
    };
    if l4.len() < off + 2 { return; }
    l4[off] = 0; l4[off + 1] = 0;
    let c = fold(ph + sum(l4));
    l4[off..off + 2].copy_from_slice(&c.to_be_bytes());
}

fn udp_msg(sport: u16, dport: u16, data: &[u8]) -> Vec<u8> {
    let mut u = Vec::new();
    for v in [sport, dport, 8 + data.len() as u16, 0] { u.extend_from_slice(&v.to_be_bytes()); }
    u.extend_from_slice(data);
    u
}
fn tcp_msg(sport: u16, dport: u16, seq: u32, ack: u32, flags: u8, opts: &[u8], data: &[u8]) -> Vec<u8> {
    let mut t = Vec::new();
    t.extend_from_slice(&sport.to_be_bytes());
    t.extend_from_slice(&dport.to_be_bytes());
    t.extend_from_slice(&seq.to_be_bytes());
    t.extend_from_slice(&ack.to_be_bytes());
    t.extend_from_slice(&[((20 + opts.len()) / 4 * 16) as u8, flags, 0x20, 0, 0, 0, 0, 0]);
    t.extend_from_slice(opts);
    t.extend_from_slice(data);
    t
}
/// A hop-by-hop header with `opts` (padded to a multiple of 8) before `p`.
fn hbh(next: u8, opts: &[u8], p: &[u8]) -> Vec<u8> {
    let mut v = vec![next, 0];
    v.extend_from_slice(opts);
    while v.len() % 8 != 0 { v.push(0); }
    v[1] = (v.len() / 8 - 1) as u8;
    v.extend_from_slice(p);
    v
}
fn na(target: [u8; 16], flags: u8, mac: [u8; 6]) -> Vec<u8> {
    let mut m = vec![136, 0, 0, 0, flags, 0, 0, 0];
    m.extend_from_slice(&target);
    m.extend_from_slice(&[2, 1]);
    m.extend_from_slice(&mac);
    m
}
fn ns(target: [u8; 16], mac: [u8; 6]) -> Vec<u8> {
    let mut m = na(target, 0, mac);
    m[0] = 135; m[24] = 1;
    m
}
const ECHO: [u8; 8] = [128, 0, 0, 0, 7, 7, 0, 1];

/// A host that knows PEER's addresses.
fn acquainted() -> Host {
    let mut h = Host::new();
    let sol = Ipv6Address(ME6).solicited_node().0;
    assert_eq!(h.feed(eth(0x86dd, &ip6(PEER6, sol, 58, 255, &ns(ME6, PEER)))).len(), 1, "NS answered");
    let mut arp = vec![0, 1, 8, 0, 6, 4, 0, 1];
    for b in [&PEER[..], &PEER4, &[0; 6], &ME4] { arp.extend_from_slice(b); }
    assert_eq!(h.feed(eth(0x0806, &arp)).len(), 1, "ARP answered");
    h
}

/// Every option type, alone and behind others, to this host and to a group.
#[test]
fn every_ipv6_option_type() {
    for lead in [&[][..], &[5, 2, 0, 0], &[1, 1, 0, 0x1e, 1, 9]] {
        for ty in 2u8..=255 {
            for dst in [ME6, ALL_NODES] {
                let mut h = acquainted();
                let mut opts = lead.to_vec();
                opts.extend_from_slice(&[ty, 2, 0xaa, 0xbb]);
                let out = h.feed(eth(0x86dd, &ip6(PEER6, dst, 0, 64, &hbh(58, &opts, &ECHO))));
                let kind: Vec<u8> = out.iter().map(|f| f[54]).collect();
                let what = format!("option {ty} behind {} to {:x?}", lead.len(), &dst[..2]);
                match ty >> 6 {
                    0 => assert_eq!(kind, [129], "{what}: skipped"),
                    2 => assert_eq!(kind, [4], "{what}: reported"),
                    3 if dst == ME6 => assert_eq!(kind, [4], "{what}: reported"),
                    _ => assert!(kind.is_empty(), "{what}: dropped"),
                }
                if kind == [4] {
                    let f = &out[0];
                    assert_eq!(f[55], 2, "{what}: unrecognised option");
                    let at = u32::from_be_bytes(f[58..62].try_into().unwrap()) as usize;
                    assert_eq!(at, 40 + 2 + lead.len(), "{what}: pointer");
                    assert_eq!(f[62 + at], ty, "{what}: the quoted packet at the pointer");
                }
            }
        }
    }
}

#[test]
fn malformed_ipv6_options_are_dropped() {
    let mut h = acquainted();
    for opts in [&[0x1e][..], &[0x1e, 200], &[1, 255], &[0x1e, 3, 0, 0, 0, 1]] {
        for len in 0..4u8 {
            let mut p = hbh(58, opts, &ECHO);
            p[1] = len;
            h.feed(eth(0x86dd, &ip6(PEER6, ME6, 0, 64, &p)));
        }
    }
    assert_eq!(h.feed(eth(0x86dd, &ip6(PEER6, ME6, 58, 64, &ECHO))).len(), 1);
}

#[test]
fn unknown_next_header_to_a_group_gets_no_answer() {
    let mut h = acquainted();
    assert_eq!(h.feed(eth(0x86dd, &ip6(PEER6, ME6, 200, 64, &[0; 8])))[0][54], 4);
    assert!(h.feed(eth(0x86dd, &ip6(PEER6, ALL_NODES, 200, 64, &[0; 8]))).is_empty());
}

#[test]
fn tcp_needs_two_unicast_ends() {
    let mut h = acquainted();
    let b = || tcp::SocketBuffer::new(vec![0; 4096]);
    let mut s = tcp::Socket::new(b(), b());
    s.listen(80).unwrap();
    let s = h.set.add(s);
    let syn = tcp_msg(4000, 80, 1, 0, 2, &[], &[]);
    for (src, dst) in [([0; 4], ME4), ([255; 4], ME4), ([224, 0, 0, 1], ME4), ([192, 168, 1, 255], ME4),
                       (PEER4, [192, 168, 1, 255]), (PEER4, [255; 4]), (PEER4, [224, 0, 0, 251])] {
        assert!(h.feed(eth(0x0800, &ip4(src, dst, 6, 1, 0, &syn))).is_empty(), "{src:?} {dst:?}");
        assert_eq!(h.set.get::<tcp::Socket>(s).state(), tcp::State::Listen);
    }
    assert!(h.feed(eth(0x86dd, &ip6(PEER6, ALL_NODES, 6, 64, &syn))).is_empty());
    assert_eq!(h.set.get::<tcp::Socket>(s).state(), tcp::State::Listen);
    assert_eq!(h.feed(eth(0x0800, &ip4(PEER4, ME4, 6, 1, 0, &syn))).len(), 1);
    assert_eq!(h.set.get::<tcp::Socket>(s).state(), tcp::State::SynReceived);
}

/// A reset ends a connection only at the next expected sequence number; elsewhere in the window it is
/// asked back about, once a second, and outside the window it is dropped.
#[test]
fn a_reset_must_name_the_next_byte() {
    for v6 in [false, true] {
        let mut h = acquainted();
        let b = || tcp::SocketBuffer::new(vec![0; 4096]);
        let mut s = tcp::Socket::new(b(), b());
        s.listen(80).unwrap();
        let s = h.set.add(s);
        let seg = |seq: u32, ack: u32, flags: u8, data: &[u8]| {
            let t = tcp_msg(4000, 80, seq, ack, flags, &[], data);
            if v6 { eth(0x86dd, &ip6(PEER6, ME6, 6, 64, &t)) } else { eth(0x0800, &ip4(PEER4, ME4, 6, 1, 0, &t)) }
        };
        let at = if v6 { 54 } else { 34 };
        let word = |f: &[u8], o: usize| u32::from_be_bytes(f[at + o..at + o + 4].try_into().unwrap());
        let out = h.feed(seg(999, 0, 2, &[]));
        assert_eq!(out.len(), 1);
        let mine = word(&out[0], 4).wrapping_add(1);
        h.feed(seg(1000, mine, 16, b"0123456789"));
        assert_eq!(h.set.get::<tcp::Socket>(s).state(), tcp::State::Established);
        for _ in 0..3 { h.now += 200; h.poll(); }
        for seq in [0, 999, 1000, 1009, 1000 + 4096, 0x9000_0000] {
            assert!(h.feed(seg(seq, 0, 4, &[])).is_empty(), "v6 {v6}: outside, {seq}");
        }
        for round in 0..3 {
            let out = h.feed(seg(1011 + round, 0, 4, &[]));
            assert_eq!(out.len(), 1, "v6 {v6}: in the window");
            assert_eq!((out[0][at + 13], word(&out[0], 8)), (16, 1010), "v6 {v6}: an ACK of what is expected");
            for seq in 1011..1060 { assert!(h.feed(seg(seq, 0, 4, &[])).is_empty(), "v6 {v6}: one a second"); }
            h.now += 1000;
        }
        assert_eq!(h.set.get::<tcp::Socket>(s).state(), tcp::State::Established);
        assert_eq!(h.set.get::<tcp::Socket>(s).recv_queue(), 10, "the data is still there");
        assert!(h.feed(seg(1010, 0, 4, &[])).is_empty());
        assert_eq!(h.set.get::<tcp::Socket>(s).state(), tcp::State::Closed);
    }
}

/// Fragments of `msg` as (offset, end) ranges, the last one marked by `end == msg.len()`.
fn frags(v6: bool, src: u8, id: u16, msg: &[u8], ranges: &[(usize, usize)]) -> Vec<Vec<u8>> {
    ranges.iter().map(|&(a, b)| {
        let more = (b != msg.len()) as u16;
        if v6 {
            let mut p = vec![17, 0];
            p.extend_from_slice(&(a as u16 | more).to_be_bytes());
            p.extend_from_slice(&[0, 0]);
            p.extend_from_slice(&id.to_be_bytes());
            p.extend_from_slice(&msg[a..b]);
            let mut from = PEER6; from[15] = src;
            eth(0x86dd, &ip6(from, ME6, 44, 64, &p))
        } else {
            eth(0x0800, &ip4([192, 168, 1, src], ME4, 17, id, (a / 8) as u16 | more << 13, &msg[a..b]))
        }
    }).collect()
}
/// A UDP message whose checksum is right for the sender ending in `src`.
fn whole(v6: bool, src: u8, data: &[u8]) -> Vec<u8> {
    let m = udp_msg(4000, 7000, data);
    if v6 { let mut from = PEER6; from[15] = src; ip6(from, ME6, 17, 64, &m)[40..].to_vec() }
    else { ip4([192, 168, 1, src], ME4, 17, 0, 0, &m)[20..].to_vec() }
}

#[test]
fn fragments_repeated_overlapping_and_out_of_order() {
    let data: Vec<u8> = (0..56).collect(); // 64 bytes with the UDP header
    for v6 in [false, true] {
        let m = whole(v6, 1, &data);
        let cases: [(&str, &[(usize, usize)], bool); 9] = [
            ("in order", &[(0, 24), (24, 48), (48, 64)], true),
            ("out of order", &[(48, 64), (24, 48), (0, 24)], true),
            ("one repeated", &[(0, 24), (0, 24), (24, 48), (48, 64)], true),
            ("last repeated", &[(48, 64), (48, 64), (24, 48), (0, 24)], true),
            ("part of one repeated", &[(0, 24), (8, 16), (24, 64)], true),
            ("overlap behind", &[(0, 24), (16, 48), (48, 64)], false),
            ("overlap before", &[(24, 48), (0, 32), (48, 64)], false),
            ("covering another", &[(24, 48), (16, 56), (0, 16), (56, 64)], false),
            ("hole", &[(0, 24), (48, 64)], false),
        ];
        for (id, (what, ranges, good)) in cases.into_iter().enumerate() {
            let mut h = acquainted();
            let s = h.udp(7000);
            for f in frags(v6, 1, id as u16, &m, ranges) { h.feed(f); }
            assert_eq!(h.received(s), if good { vec![data.clone()] } else { vec![] }, "v6 {v6}: {what}");
        }
        if v6 {
            // A datagram in one fragment needs no other (RFC 6946), whatever waits under its number.
            let mut h = acquainted();
            let s = h.udp(7000);
            for f in frags(v6, 1, 7, &m, &[(24, 48), (0, 64), (0, 24), (48, 64)]) { h.feed(f); }
            assert_eq!(h.received(s), [data.clone(), data.clone()]);
        }
        // Data past the end that the last fragment gave, or a last fragment before data.
        for ranges in [&[(24, 40), (40, 56)][..], &[(40, 56), (24, 40)]] {
            let mut h = acquainted();
            let s = h.udp(7000);
            let short = whole(v6, 1, &data[..32]);
            for &(a, b) in ranges {
                let from = if b == 40 { &short } else { &m };
                for f in frags(v6, 1, 9, from, &[(a, b)]) { h.feed(f); }
            }
            for f in frags(v6, 1, 9, &m, &[(0, 24)]) { h.feed(f); }
            assert!(h.received(s).is_empty(), "v6 {v6}: {ranges:?}");
        }
    }
}

#[test]
fn reassembly_is_shared_between_senders() {
    let data = [7u8; 56];
    for v6 in [false, true] {
        let mut h = acquainted();
        let s = h.udp(7000);
        let m9 = whole(v6, 9, &data);
        for id in 0..100 { for f in frags(v6, 9, id, &m9, &[(0, 24)]) { h.feed(f); } }
        for src in [3, 4, 5] {
            let m = whole(v6, src, &data);
            for f in frags(v6, src, 500, &m, &[(0, 24), (24, 64)]) { h.feed(f); }
            assert_eq!(h.received(s).len(), 1, "v6 {v6}: sender {src}");
        }
        // The busy sender keeps its newest (the first 16 it began): one of them still completes.
        for f in frags(v6, 9, 15, &m9, &[(24, 64)]) { h.feed(f); }
        assert_eq!(h.received(s).len(), 1, "v6 {v6}");
        // Everything expires.
        h.now += 120_000;
        h.poll();
        for id in 200..216 { for f in frags(v6, 9, id, &m9, &[(0, 24), (24, 64)]) { h.feed(f); } }
        assert_eq!(h.received(s).len(), 16, "v6 {v6}");
    }
}

/// Replies that leave in fragments, a shorter one behind a longer one: each is whole and has its own checksum.
#[test]
fn replies_in_fragments() {
    let mut h = acquainted();
    // The path takes 552 bytes.
    let mut m = vec![3, 4, 0, 0, 0, 0, 2, 40];
    m.extend_from_slice(&ip4(ME4, PEER4, 17, 3, 0, &udp_msg(7000, 9, &[0; 100])));
    h.feed(eth(0x0800, &ip4(PEER4, ME4, 1, 0, 0, &m)));
    let mut whole = |f: Vec<u8>| {
        let mut out = h.feed(f);
        for _ in 0..5 { out.extend(h.poll()); }
        let mut msg = Vec::new();
        for f in &out {
            let (len, at) = (u16::from_be_bytes([f[16], f[17]]) as usize, u16::from_be_bytes([f[20], f[21]]));
            assert!(len <= 552);
            assert_eq!((at & 0x1fff) as usize * 8, msg.len());
            msg.extend_from_slice(&f[34..14 + len]);
        }
        assert_eq!(fold(sum(&msg)), 0, "checksum of {} bytes", msg.len());
        (out.len(), msg)
    };
    for n in [1400, 1000, 600, 100] {
        let mut echo = vec![8, 0, 0, 0, 1, 1, 0, 1];
        echo.resize(8 + n, 0x5a);
        let (frames, msg) = whole(eth(0x0800, &ip4(PEER4, ME4, 1, 0, 0, &echo)));
        assert_eq!((frames, msg.len(), msg[0]), ((8 + n).div_ceil(528), 8 + n, 0));
    }
    // Port unreachable, with as much of the datagram as fits 576 bytes.
    let (frames, msg) = whole(eth(0x0800, &ip4(PEER4, ME4, 17, 0, 0, &udp_msg(5, 9, &[7; 1000]))));
    assert_eq!((frames, msg.len(), msg[0], msg[1]), (2, 556, 3, 3));
}

/// Only an answer to a request adds a neighbour.
#[test]
fn neighbour_answers() {
    let other6 = { let mut a = PEER6; a[15] = 0x33; a };
    let send = |h: &mut Host, s, to: IpEndpoint| {
        h.set.get_mut::<udp::Socket>(s).send_slice(b"x", to).unwrap();
        h.now += 1500;
        h.poll()
    };
    let to6 = IpEndpoint::new(IpAddress::Ipv6(Ipv6Address(other6)), 9);
    let to4 = IpEndpoint::new(IpAddress::v4(192, 168, 1, 0x33), 9);
    let reply = |ip: [u8; 4]| {
        let mut a = vec![0, 1, 8, 0, 6, 4, 0, 2];
        for b in [&PEER[..], &ip, &ME, &ME4] { a.extend_from_slice(b); }
        eth(0x0806, &a)
    };
    let mut h = Host::new();
    let s = h.udp(7000);
    h.feed(eth(0x86dd, &ip6(other6, ME6, 58, 255, &na(other6, 0x60, PEER))));
    h.feed(reply([192, 168, 1, 0x33]));
    // Nothing learned: both are asked for.
    assert_eq!(send(&mut h, s, to6)[0][54], 135);
    // Answers that count: from another address (a proxy), then the datagram goes out.
    let out = h.feed(eth(0x86dd, &ip6(PEER6, ME6, 58, 255, &na(other6, 0x60, PEER))));
    assert_eq!(out.iter().filter(|f| f[20] == 17).count(), 1);
    let out = send(&mut h, s, to4);
    assert_eq!(out[0][12..14], [8, 6]);
    let out = h.feed(reply([192, 168, 1, 0x33]));
    assert_eq!(out.iter().filter(|f| f[12..14] == [8, 0]).count(), 1);
    // An entry there is follows a changed address.
    let new = [2, 0xbb, 0, 0, 0, 1];
    h.feed(eth(0x86dd, &ip6(other6, ALL_NODES, 58, 255, &na(other6, 0x20, new))));
    assert_eq!(send(&mut h, s, to6)[0][..6], new);
}

/// A DHCP server's message for the client's last request.
fn dhcp(xid: &[u8], src: [u8; 4], ty: u8, opts: &[u8]) -> Vec<u8> {
    let mut d = vec![2, 1, 6, 0];
    d.extend_from_slice(xid);
    d.resize(240, 0);
    d[16..20].copy_from_slice(&[192, 168, 1, 60]);
    d[28..34].copy_from_slice(&ME);
    d[236..240].copy_from_slice(&[99, 130, 83, 99]);
    d.extend_from_slice(&[53, 1, ty, 54, 4, 192, 168, 1, 1, 1, 4, 255, 255, 255, 0]);
    d.extend_from_slice(opts);
    d.push(255);
    eth(0x0800, &ip4(src, [255; 4], 17, 0, 0, &udp_msg(67, 68, &d)))
}
fn xid(out: &[Vec<u8>]) -> Vec<u8> {
    out.iter().rev().find(|f| f.len() > 60 && f[12..14] == [8, 0] && f[23] == 17 && f[36..38] == [0, 67]).expect("a DHCP request")[46..50].to_vec()
}
fn time_opt(code: u8, secs: u32) -> Vec<u8> { let mut o = vec![code, 4]; o.extend_from_slice(&secs.to_be_bytes()); o }

#[test]
fn lease_times_and_router() {
    let t = [0, 1, 5, 19, 100, 3599, 3600, 3601, u32::MAX];
    for lease in [0, 1, 60, 3600, u32::MAX] {
        for t1 in t.iter().map(|&x| Some(x)).chain([None]) {
            for t2 in t.iter().map(|&x| Some(x)).chain([None]) {
                let mut h = Host::new();
                let d = h.set.add(dhcpv4::Socket::new());
                let x = xid(&h.poll());
                let x = xid(&h.feed(dhcp(&x, PEER4, 2, &[])));
                let mut o = time_opt(51, lease);
                if let Some(v) = t1 { o.extend(time_opt(58, v)); }
                if let Some(v) = t2 { o.extend(time_opt(59, v)); }
                h.feed(dhcp(&x, PEER4, 5, &o));
                assert!(matches!(h.set.get_mut::<dhcpv4::Socket>(d).poll(), Some(dhcpv4::Event::Configured(_))));
                // The next request is not at once.
                let wait = h.iface.poll_delay(Instant::from_millis(h.now), &h.set).unwrap();
                assert!(wait.total_millis() >= 9_000, "lease {lease} T1 {t1:?} T2 {t2:?}: {wait}");
            }
        }
    }
    for (router, taken) in [([192, 168, 1, 1], true), ([0; 4], false), ([255; 4], false), ([224, 0, 0, 1], false)] {
        let mut h = Host::new();
        let d = h.set.add(dhcpv4::Socket::new());
        let x = xid(&h.poll());
        let x = xid(&h.feed(dhcp(&x, PEER4, 2, &[])));
        let mut o = vec![3, 4];
        o.extend_from_slice(&router);
        h.feed(dhcp(&x, PEER4, 5, &o));
        let Some(dhcpv4::Event::Configured(c)) = h.set.get_mut::<dhcpv4::Socket>(d).poll() else { panic!() };
        assert_eq!(c.router.is_some(), taken, "{router:?}");
    }
    // An offer from no address is none.
    let mut h = Host::new();
    h.set.add(dhcpv4::Socket::new());
    let x = xid(&h.poll());
    assert!(h.feed(dhcp(&x, [0; 4], 2, &[])).is_empty());
}

/// A route over something that is no host carries nothing (and stops nothing).
#[test]
fn routes_over_odd_routers() {
    for r in [Ipv4Address([0; 4]), Ipv4Address([224, 0, 0, 1]), Ipv4Address([255; 4])] {
        let mut h = acquainted();
        let _ = h.iface.routes_mut().add_default_ipv4_route(r);
        let s = h.udp(7000);
        h.set.get_mut::<udp::Socket>(s).send_slice(b"x", IpEndpoint::new(IpAddress::v4(10, 9, 9, 9), 9)).unwrap();
        for _ in 0..5 { h.now += 1000; assert!(h.poll().is_empty()); }
        assert_eq!(h.feed(eth(0x0800, &ip4(PEER4, ME4, 1, 0, 0, &[8, 0, 0, 0, 1, 1, 0, 1]))).len(), 1);
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 16
    }
    fn below(&mut self, n: usize) -> usize { (self.next() % n.max(1) as u64) as usize }
    fn one_in(&mut self, n: usize) -> bool { self.below(n) == 0 }
}

/// Frames of every protocol the stack parses.
fn templates(r: &mut Rng) -> Vec<Vec<u8>> {
    let quoted4 = ip4(ME4, PEER4, 17, 3, 0, &udp_msg(7000, 9, b"quoted data"));
    let quoted6 = ip6(ME6, PEER6, 17, 64, &udp_msg(7000, 9, b"quoted data"));
    let mut quoted_tcp = ip4(ME4, PEER4, 6, 3, 0, &tcp_msg(80, 4000, r.next() as u32, 0, 16, &[], &[]));
    quoted_tcp.truncate(28);
    let err = |ty: u8, code: u8, arg: u32, q: &[u8]| {
        let mut m = vec![ty, code, 0, 0];
        m.extend_from_slice(&arg.to_be_bytes());
        m.extend_from_slice(q);
        m
    };
    let opts: [&[u8]; 6] = [&[], &[2, 4, 5, 0xb4], &[2, 4, 0, 1, 3, 3, 14, 4, 2, 0, 0, 0],
        &[1, 1, 5, 10, 0, 0, 0, 9, 0, 0, 0, 99], &[1, 1, 8, 10, 0, 0, 0, 1, 0, 0, 0, 0], &[3, 3, 255, 1, 2, 4, 0, 0]];
    let o = opts[r.below(6)];
    let port = [80, 81, 82, 9999][r.below(4)];
    let seq = r.below(5000) as u32;
    let data = vec![0x5a; r.below(1400)];
    let flags = [2, 16, 24, 17, 4, 18, 0, 20][r.below(8)];
    let seg = tcp_msg(4000 + r.below(3) as u16, port, seq, r.next() as u32, flags, o, &data);
    let sol = Ipv6Address(ME6).solicited_node().0;
    let src4 = [PEER4, [0; 4], [10, 1, 2, 3], ME4, [192, 168, 1, 255]][r.below(5)];
    let src6 = [PEER6, ME6, [0; 16], ALL_NODES, { let mut a = PEER6; a[0] = 0x20; a }][r.below(5)];
    let dst6 = [ME6, ALL_NODES, sol][r.below(3)];
    let id = r.below(20) as u16;
    let off = r.below(9000) as u16;
    let mut fr6 = vec![[17, 6, 58, 0][r.below(4)], 0];
    fr6.extend_from_slice(&((off & !7) | r.below(2) as u16).to_be_bytes());
    fr6.extend_from_slice(&[0, 0, 0, id as u8]);
    fr6.extend_from_slice(&data[..data.len() & !7]);
    let mut query6 = vec![130, 0, 0, 0, 0x27, 0x10, 0, 0];
    query6.extend_from_slice(&[0; 16]);
    query6.extend_from_slice(&[2, 125, 0, 0]);
    let mut redirect = vec![137, 0, 0, 0, 0, 0, 0, 0];
    redirect.extend_from_slice(&PEER6);
    redirect.extend_from_slice(&PEER6);
    redirect.extend_from_slice(&[4, (8 + quoted6.len() as u8 + 7) / 8, 0, 0, 0, 0, 0, 0]);
    redirect.extend_from_slice(&quoted6);
    while redirect.len() % 8 != 0 { redirect.push(0); }
    let mut arp = vec![0, 1, 8, 0, 6, 4, 0, 1 + r.below(2) as u8];
    for b in [&PEER[..], &src4, &ME, &ME4] { arp.extend_from_slice(b); }
    let hopts: Vec<u8> = (0..r.below(30)).map(|_| r.next() as u8).collect();
    let mut v = vec![
        eth(0x0806, &arp),
        eth(0x0800, &ip4(src4, ME4, 6, id, 0, &seg)),
        eth(0x86dd, &ip6(src6, dst6, 6, 64, &seg)),
        eth(0x0800, &ip4(src4, ME4, 17, id, 0, &udp_msg(5, 7000, &data))),
        eth(0x86dd, &ip6(src6, dst6, 17, 64, &udp_msg(5, 7000, &data))),
        eth(0x0800, &ip4(src4, ME4, 17, id, (off / 8) | (r.below(2) as u16) << 13, &data)),
        eth(0x86dd, &ip6(src6, ME6, 44, 64, &fr6)),
        eth(0x0800, &ip4(src4, ME4, 1, id, 0, &err(8, 0, 1, &data))),
        eth(0x86dd, &ip6(src6, dst6, 58, 64, &err(128, 0, 1, &data))),
        eth(0x0800, &ip4(src4, ME4, 1, id, 0, &err([3, 11, 12, 5][r.below(4)], r.below(17) as u8, 600, &quoted4))),
        eth(0x0800, &ip4(src4, ME4, 1, id, 0, &err(3, r.below(5) as u8, 100, &quoted_tcp))),
        eth(0x86dd, &ip6(src6, ME6, 58, 64, &err(1 + r.below(4) as u8, r.below(8) as u8, 1200, &quoted6))),
        eth(0x86dd, &ip6(src6, dst6, 58, 255, &ns(ME6, PEER))),
        eth(0x86dd, &ip6(src6, dst6, 58, 255, &na(PEER6, 0x60, PEER))),
        eth(0x86dd, &ip6(src6, dst6, 58, 255, &redirect)),
        eth(0x86dd, &ip6(PEER6, ALL_NODES, 0, 1, &hbh(58, &[5, 2, 0, 0, 1, 0], &query6))),
        eth(0x86dd, &ip6(src6, dst6, 0, 64, &hbh(58, &hopts, &ECHO))),
        eth(0x86dd, &ip6(src6, dst6, [43, 60, 50, 51, 59, 200][r.below(6)], 64, &data)),
        eth(0x0800, &ip4(PEER4, [224, 0, 0, 1], 2, id, 0, &[0x11, 100, 0, 0, 0, 0, 0, 0])),
        eth(0x0800, &ip4(PEER4, [224, 0, 0, 251], 2, id, 0, &[0x11, r.next() as u8, 0, 0, 224, 0, 0, 251, 0, 0, 0, 1, 1, 2, 3, 4])),
        eth(0x0800, &ip4(src4, ME4, 200, id, 0, &data)),
        frames::ipv6_router_advert(),
    ];
    v.extend(frames::ap_burst());
    v
}

/// Change `f` at random places; most of the time its checksums are made right again, so that
/// the change gets past them.
fn change(r: &mut Rng, f: &mut Vec<u8>) {
    for _ in 0..r.below(4) {
        if f.is_empty() { break; }
        // More often in the headers than in the data.
        let end = if r.one_in(4) { f.len() } else { f.len().min(110) };
        let i = r.below(end);
        match r.below(6) {
            0 => f[i] = [0, 1, 2, 4, 0x7f, 0x80, 0xfe, 0xff][r.below(8)],
            1 => f[i] ^= 1 << r.below(8),
            2 => f[i] = r.next() as u8,
            3 => f.truncate(i),
            4 => f.extend(std::iter::repeat(r.next() as u8).take(r.below(40))),
            _ => { let j = r.below(end); f[i] = f[j]; }
        }
    }
    if f.len() < 14 { return; }
    let body = f.len() - 14;
    if !r.one_in(4) && body >= 40 {
        // Lengths that fit the frame again.
        match f[14] >> 4 {
            4 => f[16..18].copy_from_slice(&(body as u16).to_be_bytes()),
            6 => f[18..20].copy_from_slice(&((body - 40) as u16).to_be_bytes()),
            _ => {}
        }
    }
    if !r.one_in(8) { fix_sums(&mut f[14..]); }
}

/// Changed frames of every protocol, in a fixed pseudo-random order: the stack goes on.
#[test]
fn changed_packets() {
    let mut r = Rng(0x1ead_0005_eed5_eed5);
    for round in 0..40 {
        let mut h = if round % 4 == 0 { Host::new() } else { acquainted() };
        let u = h.udp(7000);
        let buf = |n: usize| tcp::SocketBuffer::new(vec![0; n]);
        let mut tcps = Vec::new();
        for port in [80, 80, 81, 82] {
            let mut s = tcp::Socket::new(buf([4096, 300, 70_000][r.below(3)]), buf(4096));
            s.listen(port).unwrap();
            tcps.push((port, h.set.add(s)));
        }
        let ib = || icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 8], vec![0; 4096]);
        let mut ic = icmp::Socket::new(ib(), ib());
        ic.bind(icmp::Endpoint::Udp(IpListenEndpoint::from(7000))).unwrap();
        let mut ic2 = icmp::Socket::new(ib(), ib());
        ic2.bind(icmp::Endpoint::Raw).unwrap();
        let ics = [h.set.add(ic), h.set.add(ic2)];
        let rb = || raw::PacketBuffer::new(vec![raw::PacketMetadata::EMPTY; 8], vec![0; 4096]);
        let raws = [(IpVersion::Ipv4, IpProtocol::Icmp), (IpVersion::Ipv6, IpProtocol::Icmpv6)]
            .map(|(v, p)| h.set.add(raw::Socket::new(v, p, rb(), rb())));
        let d = h.set.add(dhcpv4::Socket::new());
        // One connection past its handshake, so that data and its options are looked at.
        if round % 4 != 0 {
            let out = h.feed(eth(0x0800, &ip4(PEER4, ME4, 6, 1, 0, &tcp_msg(4000, 80, 99, 0, 2, &[2, 4, 5, 0xb4, 4, 2, 0, 0], &[]))));
            let sa = out.iter().find(|f| f[12..14] == [8, 0] && f[23] == 6).expect("SYN-ACK");
            let iss = u32::from_be_bytes(sa[38..42].try_into().unwrap());
            h.feed(eth(0x0800, &ip4(PEER4, ME4, 6, 1, 0, &tcp_msg(4000, 80, 100, iss.wrapping_add(1), 16, &[], &[]))));
            for &(_, s) in &tcps {
                let s = h.set.get_mut::<tcp::Socket>(s);
                if s.may_send() { s.send_slice(&[1; 3000]).unwrap(); }
            }
            // Segments of this connection, changed.
            for _ in 0..600 {
                let ack = iss.wrapping_add(1).wrapping_add(r.below(3100) as u32);
                let n = r.below(1300);
                let seg = tcp_msg(4000, 80, 100 + r.below(6000) as u32, ack, [16, 24, 17, 16][r.below(4)],
                    [&[][..], &[1, 1, 5, 10, 0, 0, 0, 9, 0, 0, 0, 99], &[1, 1, 5, 18, 255, 255, 255, 255, 0, 0, 0, 0, 1, 1, 1, 1, 9, 9, 9, 9]][r.below(3)], &vec![3; n]);
                let mut f = eth(0x0800, &ip4(PEER4, ME4, 6, 1, 0, &seg));
                if r.one_in(3) { change(&mut r, &mut f); }
                h.now += r.below(400) as i64;
                h.feed(f);
                if r.one_in(5) {
                    for &(_, s) in &tcps { let _ = h.set.get_mut::<tcp::Socket>(s).recv(|b| (b.len(), ())); }
                }
            }
        }
        let mut last = Vec::new();
        for _ in 0..60 {
            for mut f in templates(&mut r) {
                if r.one_in(3) { continue; }
                change(&mut r, &mut f);
                last.extend(h.feed(f));
            }
            // The DHCP server's side, for the request that is out.
            if last.iter().any(|f| f.len() > 60 && f[12..14] == [8, 0] && f[23] == 17 && f[36..38] == [0, 67]) {
                let x = xid(&last);
                let mut o = Vec::new();
                for code in [51, 58, 59, 3, 6, 1, 61, 55] {
                    if r.one_in(3) { o.extend(time_opt(code, [0, 1, 100, 86400, u32::MAX, r.next() as u32][r.below(6)])); }
                }
                let ty = [2, 5, 6, 2, 5][r.below(5)];
                let mut f = dhcp(&x, PEER4, ty, &o);
                if r.one_in(2) { change(&mut r, &mut f); }
                last = h.feed(f);
            }
            if let Some(dhcpv4::Event::Configured(c)) = h.set.get_mut::<dhcpv4::Socket>(d).poll() {
                if let Some(g) = c.router { let _ = h.iface.routes_mut().add_default_ipv4_route(g); }
            }
            // The programs' side: read, answer, close and listen again.
            let us = h.set.get_mut::<udp::Socket>(u);
            while let Ok((b, m)) = us.recv() { let b = b.to_vec(); let _ = h.set.get_mut::<udp::Socket>(u).send_slice(&b, m.endpoint); break; }
            for i in ics { while h.set.get_mut::<icmp::Socket>(i).recv().is_ok() {} }
            for w in raws { while h.set.get_mut::<raw::Socket>(w).recv().is_ok() {} }
            for &(port, s) in &tcps {
                let s = h.set.get_mut::<tcp::Socket>(s);
                let _ = s.recv(|b| (b.len(), ()));
                if s.may_send() && r.one_in(2) { let _ = s.send_slice(&[9; 700]); }
                if r.one_in(10) { s.close(); }
                if !s.is_open() || r.one_in(20) { s.abort(); let _ = s.listen(port); }
            }
            h.now += [0, 10, 300, 5_000, 90_000][r.below(5)];
            h.poll();
        }
        // Still answers.
        let sol = Ipv6Address(ME6).solicited_node().0;
        let out = h.feed(eth(0x86dd, &ip6(PEER6, sol, 58, 255, &ns(ME6, PEER))));
        assert!(out.iter().any(|f| f.len() > 54 && f[20] == 58 && f[54] == 136), "round {round}");
    }
}
