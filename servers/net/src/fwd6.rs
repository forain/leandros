//! IPv6 NAT66 for a bridge -> NIC path (design-ipv6 L9, phase 1: outbound masquerade).
//!
//! Mirrors `fwd.rs`: a container behind an ns-0 bridge sends an IPv6 frame to the bridge MAC with a
//! destination off the bridge's prefixes. Gated by `ipv6/conf/{all,<bridge>}/forwarding`
//! (`sched::ns::forwarding6`), it is source-translated to the NIC's global address and a reserved
//! port (TCP/UDP) or echo id (ICMPv6), and queued for the NIC pass (`fwd::FWD.txq`). Replies are
//! matched in the NIC rx hook and handed to the bridge switch through `fwd::FWD.inq`.
//! Never forwarded: link-local, multicast, unspecified and any address of this host. Neighbor
//! resolution on the NIC is a small NS/NA cache (`Nd`). ICMPv6 errors for forwarded flows and
//! extension headers are not handled (design-ipv6 D13).
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::ctshare::{self, Holder, Talk};
use crate::fwd::{self, FWD, PROTO_TCP, PROTO_UDP};
use crate::icmperr;
use crate::nfnl;
use crate::nftrack::Way;
use crate::tcptrack::Track;
use crate::vifsel::Sid;

const PROTO_ICMP6: u8 = 58;

pub(crate) struct Ct6 {
    pub(crate) proto: u8, pub(crate) nat: u16,
    cip: [u8; 16], cport: u16, cmac: [u8; 6], pub(crate) br: Sid, pub(crate) port: Sid, bmac: [u8; 6],
    rip: [u8; 16], rport: u16,
    nic: u8, nicip: [u8; 16], pub(crate) last: u64, replied: bool, tcp: Track, talk: Talk,
    /// 0 = outbound SNAT flow, 1 = inbound DNAT flow (peer -> published port), 2 = from one container to another with the
    /// source translated (hairpin: a host address, DNAT + masquerade; or routed between bridges, `tip` == `rip`),
    /// 3 = hairpin without masquerade (cross-network, source kept).
    kind: u8,
    /// Hairpin target: container ip/port, its bridge and port, its MAC and the bridge MAC.
    tip: [u8; 16], tport: u16, pub(crate) tbr: Sid, pub(crate) tps: Sid, tmac: [u8; 6], tbmac: [u8; 6],
    /// `ct mark`.
    mark: u32,
    /// Kind 1 with its source translated: the address and port the container sees as its peer. Port 0: the peer itself.
    via: ([u8; 16], u16),
}
impl Ct6 {
    /// The peer of an inbound flow as its container sees it.
    fn seen_peer(&self) -> ([u8; 16], u16) { if self.via.1 != 0 { self.via } else { (self.rip, self.rport) } }
    /// The entry as the limits see it.
    pub(crate) fn row(&self) -> ctshare::Row {
        ctshare::Row { assured: ctshare::assured(self.proto, self.replied, self.tcp.st, self.talk), last: self.last,
            holder: if self.kind == 1 { Holder::out6(&self.rip) } else { Holder::Port(self.port) } }
    }
    const BLANK: Ct6 = Ct6 { proto: 0, nat: 0, cip: [0; 16], cport: 0, cmac: [0; 6], br: crate::vifsel::NO_PEER, port: crate::vifsel::NO_PEER, bmac: [0; 6],
        rip: [0; 16], rport: 0, nic: 0, nicip: [0; 16], last: 0, replied: false, tcp: Track::NEW, talk: Talk::new(0),
        kind: 0, tip: [0; 16], tport: 0, tbr: crate::vifsel::NO_PEER, tps: crate::vifsel::NO_PEER, tmac: [0; 6], tbmac: [0; 6], mark: 0, via: ([0; 16], 0) };
}
struct Lrn6 { br: Sid, ip: [u8; 16], mac: [u8; 6], port: Sid, t: u64 }
struct Park6 { br: Sid, sbr: Sid, ip: [u8; 16], t: u64, port: Sid, frame: Vec<u8> }
pub(crate) struct L6 { lrn: Vec<Lrn6>, park: Vec<Park6> }
impl L6 { pub(crate) const fn new() -> L6 { L6 { lrn: Vec::new(), park: Vec::new() } }
    pub(crate) fn forget(&mut self, sid: Sid) {
        self.lrn.retain(|l| l.br != sid && l.port != sid);
        self.park.retain(|q| q.br != sid && q.sbr != sid && q.port != sid);
    }
    pub(crate) fn lrn_len(&self) -> usize { self.lrn.len() }
    pub(crate) fn park_len(&self) -> usize { self.park.len() } }
pub(crate) struct Nd { nic: u8, ip: [u8; 16], mac: [u8; 6], t: u64 }
impl Nd {
    /// NIC, IPv6, address, MAC and when it was heard of.
    pub(crate) fn entry(&self) -> (u8, bool, [u8; 16], [u8; 6], u64) { (self.nic, true, self.ip, self.mac, self.t) }
}
pub(crate) struct Pend6 { nic: u8, ip: [u8; 16], t: u64, frames: Vec<Vec<u8>> }

static USED6: AtomicBool = AtomicBool::new(false);

pub(crate) fn ttl(e: &Ct6) -> u64 {
    match e.proto {
        PROTO_UDP => if e.replied { fwd::UDP_REPLIED_NS } else { fwd::UDP_NS },
        PROTO_TCP => match e.tcp.st { 0 | 1 => fwd::TCP_SYN_NS, 2 => fwd::TCP_EST_NS, 3 => fwd::TCP_FIN_NS, _ => fwd::TCP_TW_NS },
        _ => fwd::ICMP_NS,
    }
}

pub(crate) fn sweep6(st: &mut fwd::St, now: u64) {
    st.ct6.retain(|e| now.saturating_sub(e.last) < ttl(e));
    st.pend6.retain(|q| now.saturating_sub(q.t) < fwd::PEND_NS);
    st.nd.retain(|a| now.saturating_sub(a.t) < fwd::ARP_NS);
    let mut i = 0;
    while i < st.l6.park.len() {
        if now.saturating_sub(st.l6.park[i].t) >= fwd::PEND_NS * 2 {
            let q = st.l6.park.remove(i);
            if st.expired6.len() < 16 { st.expired6.push((q.sbr, q.port, q.frame)); }
        } else { i += 1; }
    }
}

fn sum(d: &[u8], mut acc: u32) -> u32 {
    let mut i = 0;
    while i + 1 < d.len() { acc += u16::from_be_bytes([d[i], d[i + 1]]) as u32; i += 2; }
    if i < d.len() { acc += (d[i] as u32) << 8; }
    acc
}
fn fold(mut a: u32) -> u16 { while a >> 16 != 0 { a = (a & 0xffff) + (a >> 16); } !(a as u16) }

/// Upper-layer checksum with the IPv6 pseudo-header (src, dst, length, next header) over `f[54..54+len]`.
fn csum6(f: &mut [u8], proto: u8, len: usize) {
    let off = match proto { PROTO_TCP => 16, PROTO_UDP => 6, _ => 2 };
    f[54 + off] = 0; f[54 + off + 1] = 0;
    let mut a = sum(&f[22..54], 0) + len as u32 + proto as u32;
    a = sum(&f[54..54 + len], a);
    let mut c = fold(a);
    if c == 0 && proto == PROTO_UDP { c = 0xffff; }
    f[54 + off..54 + off + 2].copy_from_slice(&c.to_be_bytes());
}

struct P6 { proto: u8, flags: u8, src: [u8; 16], dst: [u8; 16], sport: u16, dport: u16, l4len: usize }

/// A well-formed IPv6 TCP/UDP segment or ICMPv6 echo (request or reply per `reply`), no extension headers.
fn parse(f: &mut Vec<u8>, reply: bool) -> Option<P6> {
    if f.len() < 54 || f[12] != 0x86 || f[13] != 0xdd || f[14] >> 4 != 6 { return None; }
    let plen = u16::from_be_bytes([f[18], f[19]]) as usize;
    if 54 + plen > f.len() { return None; }
    f.truncate(54 + plen);
    let proto = f[20];
    let o = 54;
    let (sport, dport) = match proto {
        PROTO_UDP => {
            if plen < 8 { return None; }
            let ul = u16::from_be_bytes([f[o + 4], f[o + 5]]) as usize;
            if ul < 8 || ul > plen { return None; }
            (u16::from_be_bytes([f[o], f[o + 1]]), u16::from_be_bytes([f[o + 2], f[o + 3]]))
        }
        PROTO_TCP => {
            if plen < 20 { return None; }
            let doff = (f[o + 12] >> 4) as usize * 4;
            if doff < 20 || doff > plen { return None; }
            (u16::from_be_bytes([f[o], f[o + 1]]), u16::from_be_bytes([f[o + 2], f[o + 3]]))
        }
        PROTO_ICMP6 => {
            if plen < 8 || f[o] != if reply { 129 } else { 128 } || f[o + 1] != 0 { return None; }
            let id = u16::from_be_bytes([f[o + 4], f[o + 5]]);
            (id, id)
        }
        _ => return None,
    };
    let flags = if proto == PROTO_TCP { f[o + 13] } else { 0 };
    Some(P6 { proto, flags, src: f[22..38].try_into().unwrap(), dst: f[38..54].try_into().unwrap(), sport, dport, l4len: plen })
}

fn prefix_match(a: &[u8; 16], b: &[u8; 16], len: u8) -> bool {
    let full = (len / 8) as usize;
    if a[..full] != b[..full] { return false; }
    let rem = len % 8;
    rem == 0 || (a[full] ^ b[full]) >> (8 - rem) == 0
}

fn finish(f: &mut [u8], p: &P6) { csum6(f, p.proto, p.l4len); }

/// Bridge `br`, port `port`: an IPv6 frame addressed to the bridge MAC. `Some(frame)` = leave it to the
/// bridge's stack (on-link, ND, host-local, non-forwardable); `None` = consumed (forwarded or dropped).

/// `again`: it waited for a neighbour, so the rules have seen it.
pub(crate) fn divert(br: Sid, port: Sid, bmac: [u8; 6], mut f: Vec<u8>, again: bool) -> Option<Vec<u8>> {
    let dst: [u8; 16] = f[38..54].try_into().unwrap();
    let src: [u8; 16] = f[22..38].try_into().unwrap();
    if dst[0] == 0xff || (dst[0] == 0xfe && dst[1] & 0xc0 == 0x80) || dst == [0; 16] { return Some(f); }
    let addrs = crate::tunbe::addrs6_of(br);
    if nfnl::has_tables(0) && (f[20] == PROTO_TCP || f[20] == PROTO_UDP)
        && addrs.iter().any(|&(a, pl)| a[0] != 0xfe && a != src && prefix_match(&a, &src, pl)) {
        if let Some(p) = parse(&mut f, false) {
            if reply_in6(br, port, &mut f, &p) || hair6(br, port, bmac, &mut f, &p, again) { return None; }
        }
    }
    if f[20] == PROTO_ICMP6 && f.len() >= 62 && nfnl::has_tables(0) {
        // An echo of a flow whose source is translated, or an error about such a flow; others go on below.
        if matches!(f[54], 1..=4) && (hair_icmp_err6(br, &f) || in_icmp_err6(br, port, &f)) { return None; }
        let answer = f[54] == 129;
        if let Some(p) = parse(&mut f, answer) { if hair6(br, port, bmac, &mut f, &p, again) { return None; } }
    }
    if crate::ip6::is_host6(&dst) { return Some(f); }
    if addrs.iter().any(|&(a, p)| prefix_match(&a, &dst, p)) { return Some(f); }
    // Anti-spoof: a global source inside one of the bridge's prefixes, never the bridge itself.
    if !addrs.iter().any(|&(a, p)| a[0] != 0xfe && a != src && prefix_match(&a, &src, p)) { return None; }
    let Some(p) = parse(&mut f, false) else { return None };
    // Another ns-0 bridge's prefix: route as an IPv6 router (forwarding on both sides).
    let rt = bridge_for6(p.dst).filter(|t| t.br != br);
    if let Some(t) = &rt {
        let n = t.ifc.name.iter().position(|&c| c == 0).unwrap_or(16);
        if !sched::ns::forwarding6(0, &t.ifc.name[..n]) { return None; }
    }
    if f[21] <= 1 {
        if let Some(&(ba, _)) = addrs.iter().find(|&&(a, pl)| a[0] != 0xfe && a != src && prefix_match(&a, &src, pl)) { time_exceeded(br, port, bmac, ba, &f); }
        return None;
    }
    if let Some(t) = rt { route6_l3(br, port, bmac, &p, &t, f, again); return None; }
    let Some((nic, nh, nicip)) = crate::ip6::nic_route6(p.dst) else { fwd::stat6(fwd::S6_NOROUTE); return None };
    let Some(nicmac) = drivers::netdev::get(nic as usize).and_then(|n| n.mac()) else { fwd::stat6(fwd::S6_NOMAC); return None };
    let now = sched::monotonic_ns();
    let cmac: [u8; 6] = f[6..12].try_into().unwrap();
    let rport = if p.proto == PROTO_ICMP6 { 0 } else { p.dport };
    let tables = nfnl::has_tables(0);
    let Some(mut m) = fwd::rule_pkt(&f, fwd::br_if(br), again) else { return None };
    let mut st = FWD.lock();
    USED6.store(true, Ordering::Relaxed);
    fwd::USED.store(true, Ordering::Relaxed);
    fwd::sweep_pub(&mut st, now);
    let key = |e: &Ct6| e.kind == 0 && e.proto == p.proto && e.br == br && e.port == port && e.cip == p.src && e.cport == p.sport
        && e.rip == p.dst && e.rport == rport;
    fwd::reopen(&mut st.ct6, p.proto, p.flags, key);
    let found = st.ct6.iter().position(key);
    let (nat, snat) = match found {
        Some(i) => {
            { let e = &mut st.ct6[i]; e.last = now; e.talk.packet(now, true); e.cmac = cmac; }
            let rep = st.ct6[i].replied;
            // Established flows go past the rules too, so one added mid-flow bites.
            if tables {
                (m.ct, m.ctmark) = (nfnl::ct_state(rep), st.ct6[i].mark);
                let ok = nfnl::follow(0, &mut m, None, fwd::nic_if(nic));
                st.ct6[i].mark = m.ctmark;
                if !ok { return None; }
            }
            (st.ct6[i].nat, st.ct6[i].nicip)
        }
        None => {
            if p.proto == PROTO_TCP && p.flags & 0x12 != 0x02 { return None; }
            drop(st);
            // Tables are loaded and no postrouting rule masquerades the packet: Linux forwards it unchanged with the
            // container source address if FORWARD accepts, and conntrack still tracks the flow, so it gets an identity
            // entry (nicip = container address, nat = container port) that the reverse path (replies, ICMPv6 errors as
            // `ct state related`) matches like a NAT66 one, with nothing to rewrite.
            let nomasq = tables && match nfnl::forward(0, &mut m, fwd::nic_if(nic)) {
                None => return None,
                Some(nfnl::Nat::Masq) => false,
                // The NIC's own address is the one replies come back to.
                Some(nfnl::Nat::Snat6(a)) => if a == nicip { false } else { return None },
                Some(_) => true,
            };
            let mark = m.ctmark;
            if nomasq {
                let mut g = FWD.lock();
                if !fwd::make_room(&mut g, Holder::Port(port)) { return None; }
                g.ct6.push(Ct6 { proto: p.proto, nat: p.sport, cip: p.src, cport: p.sport, cmac, br, port, bmac, rip: p.dst, rport,
                    nic, nicip: p.src, last: now, replied: false, tcp: Track::NEW, talk: Talk::new(now), mark, ..Ct6::BLANK });
                st = g;
                fwd::stat6(fwd::S_NONAT);
                (p.sport, p.src)
            } else {
            let mut pick = None;
            let claimed = nfnl::dnat_ports(0);
            for _ in 0..16 {
                let mut g = FWD.lock();
                if !fwd::make_room(&mut g, Holder::Port(port)) { return None; }
                let Some(c) = free_nat(&mut g, p.proto, &claimed) else { return None };
                g.ct6.push(Ct6 { proto: p.proto, nat: c, cip: p.src, cport: p.sport, cmac, br, port, bmac, rip: p.dst, rport,
                    nic, nicip, last: now, replied: false, tcp: Track::NEW, talk: Talk::new(now), mark, ..Ct6::BLANK });
                drop(g);
                if p.proto == PROTO_ICMP6 || !crate::host_port_busy(p.proto == PROTO_TCP, c) { pick = Some(c); break; }
                let mut g = FWD.lock();
                if let Some(i) = g.ct6.iter().position(|e| e.nat == c && e.proto == p.proto && e.cip == p.src && e.cport == p.sport) { g.ct6.swap_remove(i); }
            }
            let Some(n) = pick else { return None };
            st = FWD.lock();
            (n, nicip)
            }
        }
    };
    if p.proto == PROTO_TCP {
        if let Some(e) = st.ct6.iter_mut().find(|e| e.nat == nat && e.proto == PROTO_TCP && e.kind == 0 && e.cip == p.src && e.cport == p.sport) { fwd::tcp_step(&mut e.tcp, &f[54..], true); }
    }
    if snat != p.src { fwd::stat6(fwd::S6_NAT); }
    f[21] -= 1;
    f[22..38].copy_from_slice(&snat);
    if p.proto != PROTO_ICMP6 { f[54..56].copy_from_slice(&nat.to_be_bytes()); } else { f[58..60].copy_from_slice(&nat.to_be_bytes()); }
    finish(&mut f, &p);
    f[6..12].copy_from_slice(&nicmac);
    emit(&mut st, now, nic, nh, nicip, nicmac, f);
    drop(st);
    drivers::netdev::kick();
    None
}

/// A port (or echo id) for a translated source that no other flow of the protocol and none of the DNAT rules (`claimed`) has.
fn free_nat(st: &mut fwd::St, proto: u8, claimed: &[(u16, u16)]) -> Option<u16> {
    for _ in 0..fwd::NAT_SPAN {
        let c = fwd::NAT_BASE + st.next % fwd::NAT_SPAN;
        st.next = st.next.wrapping_add(1);
        let v4 = fwd::v4_nat_busy(st, c, if proto == PROTO_ICMP6 { 1 } else { proto });
        if !v4 && !st.ct6.iter().any(|e| (e.nat == c || e.via.1 == c) && e.proto == proto) && !claimed.iter().any(|&(a, b)| c >= a && c <= b) { return Some(c); }
    }
    None
}

fn emit(st: &mut fwd::St, now: u64, nic: u8, nh: [u8; 16], nicip: [u8; 16], nicmac: [u8; 6], mut f: Vec<u8>) {
    fwd::stat6(fwd::S6_EMIT);
    match st.nd.iter().find(|a| a.nic == nic && a.ip == nh && now.saturating_sub(a.t) < fwd::ARP_NS).map(|a| a.mac) {
        Some(m) => { fwd::stat6(fwd::S6_ND_HIT); f[0..6].copy_from_slice(&m); fwd::push_tx(st, nic, f); }
        None => {
            fwd::stat6(fwd::S6_ND_MISS);
            let first = match st.pend6.iter_mut().find(|q| q.nic == nic && q.ip == nh) {
                Some(q) => { if q.frames.len() < 4 && q.frames.try_reserve(1).is_ok() { q.frames.push(f); } false }
                None => {
                    let mut frames = Vec::new();
                    if frames.try_reserve(1).is_ok() && st.pend6.try_reserve(1).is_ok() {
                        frames.push(f);
                        st.pend6.push(Pend6 { nic, ip: nh, t: now, frames });
                    }
                    true
                }
            };
            if first {
                let src = if nh[0] == 0xfe { crate::ip6::ll_of(nic).unwrap_or(nicip) } else { nicip };
                if let Some(r) = ns_frame(nicmac, src, nh) { fwd::push_tx(st, nic, r); }
            }
        }
    }
}

/// Routed forward of an IPv6 frame from one ns-0 bridge into another's prefix: FORWARD hook, hop limit,
/// then the destination's learned MAC; a miss parks the packet (a few per next hop) and sends an NS, `fwd::divert`
/// replays it on the NA and `sweep6` answers the sender with address unreachable after the timeout. The source is kept
/// unless postrouting translates it.
fn route6_l3(sbr: Sid, sport: Sid, bmac: [u8; 6], p: &P6, t: &Tgt6, mut f: Vec<u8>, again: bool) {
    // The source postrouting asks for, for the first packet of a flow whose source can be translated.
    let mut from = None;
    if nfnl::has_tables(0) {
        let can = p.proto == PROTO_ICMP6 || is_new_flow(p);
        let Some(mut m) = fwd::rule_pkt(&f, fwd::br_if(sbr), again) else { return };
        let way = crate::nftrack::between(&mut m, sport, t.ifc, sched::monotonic_ns(), can);
        from = match way {
            Way::Drop => return,
            Way::Plain => None,
            Way::From(nfnl::Nat::Snat6(a)) => Some((a, m.ctmark)),
            Way::From(_) => Some((t.addr, m.ctmark)),
        };
    }
    let mut rules = nfnl::DnatPorts::NONE; // before the guard, so that it goes after it
    let mut st = FWD.lock();
    USED6.store(true, Ordering::Relaxed);
    fwd::USED.store(true, Ordering::Relaxed);
    let Some((tmac, tport)) = st.l6.lrn.iter().find(|l| l.br == t.br && l.ip == p.dst).map(|l| (l.mac, l.port)) else {
        if st.l6.park.iter().filter(|q| q.br == t.br && q.ip == p.dst).count() < fwd::PARK_PER_IP && st.l6.park.len() < 16 {
            st.l6.park.push(Park6 { br: t.br, sbr, ip: p.dst, t: sched::monotonic_ns(), port: sport, frame: f });
        }
        ns_into(&mut st, t, p.dst);
        drop(st);
        drivers::netdev::kick();
        return;
    };
    if let Some((addr, mark)) = from {
        let now = sched::monotonic_ns();
        if !fwd::make_room(&mut st, Holder::Port(sport)) { return; }
        let Some(nat) = free_nat(&mut st, p.proto, rules.ask(0)) else { return };
        // `hair6` finds the rest of the flow, both ways.
        st.ct6.push(Ct6 { proto: p.proto, nat, cip: p.src, cport: p.sport, cmac: f[6..12].try_into().unwrap(), br: sbr, port: sport, bmac,
            rip: p.dst, rport: p.dport, nicip: addr, last: now, talk: Talk::new(now), kind: 2,
            tip: p.dst, tport: if p.proto == PROTO_ICMP6 { nat } else { p.dport }, tbr: t.br, tps: tport, tmac, tbmac: t.mac, mark, ..Ct6::BLANK });
        let i = st.ct6.len() - 1;
        turn6(&mut st, i, &mut f, p, false, now);
        drop(st);
        drivers::netdev::kick();
        return;
    }
    f[21] -= 1;
    f[0..6].copy_from_slice(&tmac);
    f[6..12].copy_from_slice(&t.mac);
    fwd::push_in(&mut st, t.br, tport, f, 256);
    drop(st);
    drivers::netdev::kick();
}

/// Neighbor solicitation for `target`, to its solicited-node group.
fn ns_frame(mac: [u8; 6], src: [u8; 16], target: [u8; 16]) -> Option<Vec<u8>> {
    let mut f = crate::try_zeroed_vec(14 + 40 + 32)?;
    f[0..6].copy_from_slice(&[0x33, 0x33, 0xff, target[13], target[14], target[15]]);
    f[6..12].copy_from_slice(&mac);
    f[12] = 0x86; f[13] = 0xdd;
    f[14] = 0x60; f[18..20].copy_from_slice(&32u16.to_be_bytes()); f[20] = PROTO_ICMP6; f[21] = 255;
    f[22..38].copy_from_slice(&src);
    f[38] = 0xff; f[39] = 0x02; f[49] = 1; f[50] = 0xff; f[51..54].copy_from_slice(&target[13..16]);
    f[54] = 135;
    f[62..78].copy_from_slice(&target);
    f[78] = 1; f[79] = 1; f[80..86].copy_from_slice(&mac);
    csum6(&mut f, PROTO_ICMP6, 32);
    Some(f)
}

/// `new`: an address not asked for gets an entry too (else only an entry there is or a waiting
/// packet is served).
fn learn(st: &mut fwd::St, nic: u8, ip: [u8; 16], mac: [u8; 6], now: u64, new: bool) {
    if mac[0] & 1 != 0 || ip[0] == 0xff || ip == [0; 16] { return; }
    if !new && !st.nd.iter().any(|a| a.nic == nic && a.ip == ip) && !st.pend6.iter().any(|q| q.nic == nic && q.ip == ip) { return; }
    fwd::stat6(fwd::S6_ND_LEARN);
    if let Some(a) = st.nd.iter_mut().find(|a| a.nic == nic && a.ip == ip) { a.mac = mac; a.t = now; }
    else if st.nd.len() < 64 { st.nd.push(Nd { nic, ip, mac, t: now }); }
    if let Some(i) = st.pend6.iter().position(|q| q.nic == nic && q.ip == ip) {
        let q = st.pend6.swap_remove(i);
        for mut f in q.frames { f[0..6].copy_from_slice(&mac); fwd::push_tx(st, nic, f); }
    }
}

/// NIC rx hook for IPv6 frames. True = taken (a reply of a forwarded flow).
/// `again`: it waited for a neighbour, so the rules have seen it.
pub(crate) fn nic_rx(nic: u8, buf: &[u8], again: bool) -> bool {
    fwd::stat6(fwd::S6_RX);
    if !USED6.load(Ordering::Relaxed) && !nfnl::has_tables(0) { return false; }
    let plen = u16::from_be_bytes([buf[18], buf[19]]) as usize;
    if buf[20] == PROTO_ICMP6 && plen >= 24 && buf.len() >= 54 + 24 {
        let ty = buf[54];
        if ty == 136 || ty == 135 {
            if crate::rxcheck::nd_message(&buf[14..]).is_none() { return false; }
            let tgt: [u8; 16] = buf[62..78].try_into().unwrap();
            // Linux takes a sender's address from a request for an address of its own only.
            let for_us = ty == 135 && crate::ip6::is_host6(&tgt);
            let now = sched::monotonic_ns();
            let mut st = FWD.lock();
            if ty == 136 {
                let mac = if plen >= 32 && buf.len() >= 86 && buf[78] == 2 && buf[79] == 1 { buf[80..86].try_into().unwrap() } else { buf[6..12].try_into().unwrap() };
                learn(&mut st, nic, tgt, mac, now, false);
            } else if plen >= 32 && buf.len() >= 86 && buf[78] == 1 && buf[79] == 1 && buf[22..38] != [0; 16] {
                learn(&mut st, nic, buf[22..38].try_into().unwrap(), buf[80..86].try_into().unwrap(), now, for_us);
            }
            drop(st);
            drivers::netdev::kick();
            return false;
        }
        if (1..=4).contains(&ty) { return icmp6_err_rx(nic, buf); }
        if ty != 129 { return false; }
    } else if buf[20] == PROTO_ICMP6 {
        // Short ICMPv6 (plen < 24): only an echo reply (8-byte header + <16 bytes of data, e.g. a bare ping) is of interest.
        if plen < 8 || buf.len() < 54 + 8 || buf[54] != 129 { return false; }
    } else if buf[20] != PROTO_TCP && buf[20] != PROTO_UDP { return false; }
    fwd::stat6(fwd::S6_RX_L4);
    let mut rules = nfnl::DnatPorts::NONE; // before the guard, so that it goes after it
    let mut st = FWD.lock();
    if st.ct6.is_empty() && !nfnl::has_tables(0) { return false; }
    let Some(mut f) = crate::try_copy(buf) else { return true }; // no memory: the frame is lost
    let Some(p) = parse(&mut f, buf[20] == PROTO_ICMP6) else { return false };
    let now = sched::monotonic_ns();
    let key = |e: &Ct6| e.nic == nic && e.proto == p.proto && e.nicip == p.dst && e.nat == p.dport
        && e.rip == p.src && (p.proto == PROTO_ICMP6 || e.rport == p.sport) && e.kind < 2;
    fwd::reopen(&mut st.ct6, p.proto, p.flags, key);
    let first = p.proto != PROTO_ICMP6 && !st.ct6.iter().any(|e| key(e));
    if first {
        match new_in6(&mut st, nic, &p, now, &f, again, &mut rules) { 0 => return false, 1 => return true, _ => {} }
    }
    let Some(e) = st.ct6.iter_mut().find(|e| key(e)) else { fwd::stat6(fwd::S6_RX_MISS); return false };
    fwd::stat6(fwd::S6_RX_HIT);
    e.last = now; e.talk.packet(now, e.kind == 1); e.replied |= e.kind == 0; // the container answers an inbound flow (`reply_in6`)
    if p.proto == PROTO_TCP { fwd::tcp_step(&mut e.tcp, &f[54..], e.kind == 1); }
    let (cip, cport, cmac, bmac, br, port, via) = (e.cip, e.cport, e.cmac, e.bmac, e.br, e.port, e.via);
    if f[21] <= 1 { return true; }
    // `new_in6` has asked the rules about the first packet.
    if !first && nfnl::has_tables(0) {
        let Some(mut m) = fwd::rule_pkt(&f, fwd::nic_if(nic), again) else { return true };
        (m.ct, m.reply, m.ctmark, m.local) = (nfnl::ct_state(e.replied), e.kind == 0, e.mark, crate::ip6::is_host6(&p.dst));
        let ok = nfnl::follow(0, &mut m, Some(nfnl::Nat::Dnat6(cip, cport)), fwd::br_if(br));
        e.mark = m.ctmark;
        if !ok { return true; }
    }
    f[21] -= 1;
    if via.1 != 0 { put_src(&mut f, p.proto, via.0, via.1); }
    put_dst(&mut f, p.proto, cip, cport);
    finish(&mut f, &p);
    f[0..6].copy_from_slice(&cmac);
    f[6..12].copy_from_slice(&bmac);
    fwd::push_in(&mut st, br, port, f, 256);
    drop(st);
    drivers::netdev::kick();
    true
}

// ---- DNAT66: published ports (design-ipv6 L9 phase 2) --------------------------------

/// Learn the IP -> (MAC, port) of whoever sent an IPv6 frame into bridge `br`.
pub(crate) fn learn_c(br: Sid, port: Sid, bmac: [u8; 6], f: &[u8]) -> Option<[u8; 16]> {
    if f.len() < 54 || f[12] != 0x86 || f[13] != 0xdd { return None; }
    let ip: [u8; 16] = f[22..38].try_into().unwrap();
    let mac: [u8; 6] = f[6..12].try_into().unwrap();
    if ip == [0; 16] || ip[0] == 0xff || mac[0] & 1 != 0 || mac == bmac { return None; }
    let now = sched::monotonic_ns();
    let mut st = FWD.lock();
    if let Some(l) = st.l6.lrn.iter_mut().find(|l| l.br == br && l.ip == ip) { l.mac = mac; l.port = port; l.t = now; }
    else { if st.l6.lrn.len() >= 256 { st.l6.lrn.remove(0); } st.l6.lrn.push(Lrn6 { br, ip, mac, port, t: now }); }
    Some(ip)
}

/// Frames parked on a learn miss for `ip` on `br`, oldest first.
pub(crate) fn unpark(br: Sid, ip: [u8; 16]) -> Vec<(Sid, Sid, Vec<u8>)> {
    let now = sched::monotonic_ns();
    let mut st = FWD.lock();
    st.l6.park.retain(|q| now.saturating_sub(q.t) < fwd::PEND_NS * 2);
    fwd::take_npark(&mut st, br, ip, true, now);
    let mut out = Vec::new();
    let mut i = 0;
    while i < st.l6.park.len() {
        if st.l6.park[i].br == br && st.l6.park[i].ip == ip { let q = st.l6.park.remove(i); out.push((q.sbr, q.port, q.frame)); } else { i += 1; }
    }
    drop(st);
    if !out.is_empty() { drivers::netdev::kick(); }
    out
}

struct Tgt6 { br: Sid, mac: [u8; 6], ifc: nfnl::Ifc, addr: [u8; 16] }

/// The ns-0 bridge whose global IPv6 prefix holds `ip`.
fn bridge_for6(ip: [u8; 16]) -> Option<Tgt6> {
    let n = crate::vif::VIFS.lock().len();
    for i in 0..n {
        let (mac, ifc) = {
            let v = crate::vif::VIFS.lock();
            match v[i].as_ref().filter(|b| b.kind == crate::vifsel::VifKind::Bridge && b.netns == 0) { Some(b) => (b.mac, nfnl::Ifc::new(&b.name, b.ifindex)), None => continue }
        };
        let addrs = crate::tunbe::addrs6_of(i as Sid);
        if let Some(&(a, _)) = addrs.iter().find(|&&(a, pl)| a[0] != 0xfe && a != ip && prefix_match(&a, &ip, pl)) {
            return Some(Tgt6 { br: i as Sid, mac, ifc, addr: a });
        }
    }
    None
}

impl fwd::Tracked for Ct6 { fn tcp(&self) -> &crate::tcptrack::Track { &self.tcp } }

fn is_new_flow(p: &P6) -> bool { p.proto == PROTO_UDP || (p.proto == PROTO_TCP && p.flags & 0x12 == 0x02) }

/// Give the packet another source. An echo has one id for both sides.
fn put_src(f: &mut [u8], proto: u8, ip: [u8; 16], port: u16) {
    f[22..38].copy_from_slice(&ip);
    let o = if proto == PROTO_ICMP6 { 58 } else { 54 };
    f[o..o + 2].copy_from_slice(&port.to_be_bytes());
}

/// Give the packet another destination.
fn put_dst(f: &mut [u8], proto: u8, ip: [u8; 16], port: u16) {
    f[38..54].copy_from_slice(&ip);
    let o = if proto == PROTO_ICMP6 { 58 } else { 56 };
    f[o..o + 2].copy_from_slice(&port.to_be_bytes());
}

fn ns_into(st: &mut fwd::St, t: &Tgt6, target: [u8; 16]) {
    let Some(r) = ns_frame(t.mac, t.addr, target) else { return };
    fwd::add_probe(st, t.br, target, &r);
    fwd::push_in(st, t.br, crate::vifsel::NO_PEER, r, usize::MAX);
}

/// A new packet from the NIC to an address of this host: PREROUTING DNAT, then FORWARD must accept.
/// 0 = not ours (pass to the stack), 1 = dropped, 2 = entry created.
fn new_in6(st: &mut fwd::St, nic: u8, p: &P6, now: u64, frame: &[u8], again: bool, rules: &mut nfnl::DnatPorts) -> u8 {
    if !is_new_flow(p) || p.dst[0] == 0xff || !crate::ip6::is_host6(&p.dst) { return 0; }
    let Some(mut m) = fwd::rule_pkt(frame, fwd::nic_if(nic), again) else { return 1 };
    m.local = true;
    let Some(asked) = nfnl::publish(0, &mut m) else { return 0 };
    let (true, nfnl::Nat::Dnat6(cip, _)) = asked else { return 1 };
    let cport = m.dport;
    let Some(t) = bridge_for6(cip) else { return 1 };
    if frame[21] <= 1 { return 1; }
    let from = match nfnl::routed(0, &mut m, t.ifc) {
        None => return 1,
        Some(nfnl::Nat::Masq) => Some(t.addr),
        Some(nfnl::Nat::Snat6(a)) => Some(a),
        Some(_) => None,
    };
    let Some((cmac, port)) = st.l6.lrn.iter().find(|l| l.br == t.br && l.ip == cip).map(|l| (l.mac, l.port)) else {
        fwd::park_nic(st, t.br, cip, true, nic, now, frame);
        ns_into(st, &t, cip);
        return 1;
    };
    USED6.store(true, Ordering::Relaxed);
    fwd::USED.store(true, Ordering::Relaxed);
    if !fwd::make_room(st, Holder::out6(&p.src)) { return 1; }
    let via = match from {
        None => ([0; 16], 0),
        Some(a) => match free_nat(st, p.proto, rules.ask(0)) { Some(c) => (a, c), None => return 1 },
    };
    st.ct6.push(Ct6 { proto: p.proto, nat: p.dport, cip, cport, cmac, br: t.br, port, bmac: t.mac, rip: p.src, rport: p.sport,
        nic, nicip: p.dst, last: now, replied: false, tcp: Track::NEW, talk: Talk::new(now), kind: 1, mark: m.ctmark, via, ..Ct6::BLANK });
    2
}

/// A container's packet answering an inbound flow: source becomes nicip:H, out of the NIC.
fn reply_in6(br: Sid, port: Sid, f: &mut Vec<u8>, p: &P6) -> bool {
    let mut st = FWD.lock();
    let now = sched::monotonic_ns();
    let key = |e: &Ct6| e.kind == 1 && e.proto == p.proto && e.br == br && e.port == port
        && e.cip == p.src && e.cport == p.sport && e.seen_peer() == (p.dst, p.dport);
    fwd::reopen(&mut st.ct6, p.proto, p.flags, key);
    let Some(e) = st.ct6.iter_mut().find(|e| key(e)) else { return false };
    e.last = now; e.talk.packet(now, false); e.replied = true;
    if p.proto == PROTO_TCP { fwd::tcp_step(&mut e.tcp, &f[54..], false); }
    let (nic, nicip, nat, peer) = (e.nic, e.nicip, e.nat, (e.rip, e.rport));
    let back = (e.via.1 != 0).then_some(nfnl::Nat::Dnat6(peer.0, peer.1));
    if f[21] <= 1 { return true; }
    if nfnl::has_tables(0) {
        let Some(mut m) = fwd::rule_pkt(f, fwd::br_if(br), false) else { return true };
        (m.ct, m.reply, m.ctmark, m.local) = (nfnl::CT_EST, true, e.mark, back.is_some());
        let ok = nfnl::follow(0, &mut m, back, fwd::nic_if(nic));
        e.mark = m.ctmark;
        if !ok { return true; }
    }
    let Some((_, nh, _)) = crate::ip6::nic_route6(peer.0) else { return true };
    let Some(nicmac) = drivers::netdev::get(nic as usize).and_then(|n| n.mac()) else { return true };
    f[21] -= 1;
    put_src(f, p.proto, nicip, nat);
    put_dst(f, p.proto, peer.0, peer.1);
    finish(f, p);
    f[6..12].copy_from_slice(&nicmac);
    fwd::USED.store(true, Ordering::Relaxed);
    emit(&mut st, now, nic, nh, nicip, nicmac, core::mem::take(f));
    drop(st);
    drivers::netdev::kick();
    true
}

/// Hairpin: container -> an address of this host with a DNAT rule. The target gets the packet from the
/// egress bridge's own address (masquerade) and a NAT port, or, when no rule asks for that, from the client itself.
/// Also every later packet of a flow from container to container that is translated, both ways.
fn hair6(br: Sid, port: Sid, bmac: [u8; 6], f: &mut Vec<u8>, p: &P6, again: bool) -> bool {
    let now = sched::monotonic_ns();
    let mut rules = nfnl::DnatPorts::NONE; // before the guard, so that it goes after it
    let mut st = FWD.lock();
    // An echo tells its direction itself: both sides use the same id.
    let (ask, answer) = if p.proto == PROTO_ICMP6 { (f[54] == 128, f[54] == 129) } else { (true, true) };
    let there = |e: &Ct6| ask && (e.kind == 2 || e.kind == 3) && e.proto == p.proto && e.br == br && e.port == port
        && e.cip == p.src && e.cport == p.sport && e.rip == p.dst && e.rport == p.dport;
    let back = |e: &Ct6| answer && e.proto == p.proto && e.tbr == br && e.tip == p.src && e.tport == p.sport
        && ((e.kind == 2 && e.nicip == p.dst && e.nat == p.dport) || (e.kind == 3 && e.cip == p.dst && e.cport == p.dport));
    fwd::reopen(&mut st.ct6, p.proto, p.flags, |e| there(e) || back(e));
    let mut hit = st.ct6.iter().position(there);
    let mut rev = false;
    if hit.is_none() {
        hit = st.ct6.iter().position(back);
        rev = hit.is_some();
    }
    if let Some(i) = hit {
        if f[21] <= 1 {
            drop(st);
            let src = p.src;
            if let Some(&(ba, _)) = crate::tunbe::addrs6_of(br).iter().find(|&&(a, pl)| a[0] != 0xfe && a != src && prefix_match(&a, &src, pl)) { time_exceeded(br, port, bmac, ba, f); }
            return true;
        }
        if nfnl::has_tables(0) {
            // Established hairpin flows go past the rules too (in FORWARD with the translated destination).
            let e = &mut st.ct6[i];
            let Some(mut m) = fwd::rule_pkt(f, fwd::br_if(br), again) else { return true };
            m.ctmark = e.mark;
            let (to, oif) = if !rev {
                (m.ct, m.local) = (nfnl::ct_state(e.replied), e.tip != e.rip);
                (nfnl::Nat::Dnat6(e.tip, e.tport), e.tbr)
            } else {
                (m.ct, m.reply, m.local) = (nfnl::CT_EST, true, e.kind == 2);
                (nfnl::Nat::Dnat6(e.cip, e.cport), e.br)
            };
            let ok = nfnl::follow(0, &mut m, Some(to), fwd::br_if(oif));
            e.mark = m.ctmark;
            if !ok { return true; }
        }
    }
    if hit.is_none() {
        if !is_new_flow(p) || !crate::ip6::is_host6(&p.dst) { return false; }
        let Some(mut m) = fwd::rule_pkt(f, fwd::br_if(br), again) else { return true };
        m.local = true;
        let Some(asked) = nfnl::publish(0, &mut m) else { return false };
        let (true, nfnl::Nat::Dnat6(cip, _)) = asked else { return true };
        let (cport, Some(t)) = (m.dport, bridge_for6(cip)) else { return true };
        if f[21] <= 1 { return true; }
        let masq = match nfnl::routed(0, &mut m, t.ifc) {
            None => return true,
            // Also for another address of this host (podman's outbound_addr): the target answers to the bridge's.
            Some(nfnl::Nat::Masq | nfnl::Nat::Snat6(_)) => true,
            Some(_) => false,
        };
        let mark = m.ctmark;
        let Some((tmac, tps)) = st.l6.lrn.iter().find(|l| l.br == t.br && l.ip == cip).map(|l| (l.mac, l.port)) else {
            if st.l6.park.iter().filter(|q| q.br == t.br && q.ip == cip).count() < fwd::PARK_PER_IP && st.l6.park.len() < 16 {
                // Hold the SYN until the NA teaches us the MAC; `fwd::divert` replays it (also across bridges).
                let fr = core::mem::take(f);
                st.l6.park.push(Park6 { br: t.br, sbr: br, ip: cip, t: now, port, frame: fr });
            }
            ns_into(&mut st, &t, cip);
            return true;
        };
        if !fwd::make_room(&mut st, Holder::Port(port)) { return true; }
        let nat = if !masq { 0 } else { match free_nat(&mut st, p.proto, rules.ask(0)) { Some(c) => c, None => return true } };
        let cmac: [u8; 6] = f[6..12].try_into().unwrap();
        st.ct6.push(Ct6 { proto: p.proto, nat, cip: p.src, cport: p.sport, cmac, br, port, bmac, rip: p.dst, rport: p.dport,
            nic: 0, nicip: t.addr, last: now, replied: false, tcp: Track::NEW, talk: Talk::new(now),
            kind: if masq { 2 } else { 3 }, tip: cip, tport: cport, tbr: t.br, tps, tmac, tbmac: t.mac, mark, via: ([0; 16], 0) });
        hit = Some(st.ct6.len() - 1);
    }
    USED6.store(true, Ordering::Relaxed);
    fwd::USED.store(true, Ordering::Relaxed);
    turn6(&mut st, hit.unwrap(), f, p, rev, now);
    drop(st);
    drivers::netdev::kick();
    true
}

/// Translate a packet of entry `i` (kind 2 or 3), `rev` one of its answers, and hand it to the other side's bridge.
fn turn6(st: &mut fwd::St, i: usize, f: &mut Vec<u8>, p: &P6, rev: bool, now: u64) {
    f[21] -= 1;
    let e = &mut st.ct6[i];
    e.last = now; e.talk.packet(now, !rev);
    if p.proto == PROTO_TCP { fwd::tcp_step(&mut e.tcp, &f[54..], !rev); }
    let (dbr, dsid);
    if !rev {
        if e.kind == 2 { put_src(f, p.proto, e.nicip, e.nat); }
        put_dst(f, p.proto, e.tip, e.tport);
        f[0..6].copy_from_slice(&e.tmac); f[6..12].copy_from_slice(&e.tbmac);
        dbr = e.tbr; dsid = e.tps;
    } else {
        e.replied = true;
        put_src(f, p.proto, e.rip, e.rport);
        put_dst(f, p.proto, e.cip, e.cport);
        f[0..6].copy_from_slice(&e.cmac); f[6..12].copy_from_slice(&e.bmac);
        dbr = e.br; dsid = e.port;
    }
    finish(f, p);
    fwd::push_in(st, dbr, dsid, core::mem::take(f), 256);
}

// ---- ICMPv6 errors for forwarded flows (design-ipv6 L9 phase 2, B) ----------------------

/// Hop limit exhausted on `f` (the container's packet): Time Exceeded back to it from the bridge address `ba`.
fn time_exceeded(br: Sid, port: Sid, bmac: [u8; 6], ba: [u8; 16], f: &[u8]) { icmp6_err(br, port, bmac, ba, f, 3, 0) }

/// A parked IPv6 packet whose next hop never answered the NS: ICMPv6 destination unreachable, address unreachable.
pub(crate) fn unreach6(sbr: Sid, port: Sid, f: &[u8]) {
    if f.len() < 54 || f[20] == PROTO_ICMP6 { return; }
    let mac = { let v = crate::vif::VIFS.lock(); v[sbr as usize].as_ref().filter(|b| b.kind == crate::vifsel::VifKind::Bridge && b.netns == 0).map(|b| b.mac) };
    let Some(mac) = mac else { return };
    let src: [u8; 16] = f[22..38].try_into().unwrap();
    let Some(&(a, _)) = crate::tunbe::addrs6_of(sbr).iter().find(|&&(a, pl)| a[0] != 0xfe && a != src && prefix_match(&a, &src, pl)) else { return };
    icmp6_err(sbr, port, mac, a, f, 1, 3);
}

fn icmp6_err(br: Sid, port: Sid, bmac: [u8; 6], ba: [u8; 16], f: &[u8], ty: u8, code: u8) {
    let inv = &f[14..f.len().min(14 + 1232)];
    let Some(mut r) = crate::try_zeroed_vec(14 + 40 + 8 + inv.len()) else { return };
    r[0..6].copy_from_slice(&f[6..12]);
    r[6..12].copy_from_slice(&bmac);
    r[12] = 0x86; r[13] = 0xdd;
    r[14] = 0x60;
    r[18..20].copy_from_slice(&((8 + inv.len()) as u16).to_be_bytes());
    r[20] = PROTO_ICMP6; r[21] = 64;
    r[22..38].copy_from_slice(&ba);
    r[38..54].copy_from_slice(&f[22..38]);
    r[54] = ty; r[55] = code;
    r[62..].copy_from_slice(inv);
    let n = 8 + inv.len();
    csum6(&mut r, PROTO_ICMP6, n);
    // A locally generated error leaves through the OUTPUT hook as `ct state related` (Linux icmp6_send).
    if nfnl::has_tables(0) {
        let Some(mut m) = fwd::rule_pkt(&r, nfnl::Ifc::NONE, false) else { return };
        (m.ct, m.reply, m.tracked, m.oif) = (nfnl::CT_REL, true, true, fwd::br_if(br));
        if !(nfnl::eval(0, nfnl::H_OUT, &mut m).0 && nfnl::eval(0, nfnl::H_POST, &mut m).0) { return; }
    }
    let mut st = FWD.lock();
    fwd::push_in(&mut st, br, port, r, 256);
    drop(st);
    drivers::netdev::kick();
}

/// An ICMPv6 error (1 unreachable, 2 too big, 3 time exceeded, 4 parameter) from the NIC about a forwarded flow:
/// the embedded packet is rewritten back to the container's addresses and the error handed to the bridge.
fn icmp6_err_rx(nic: u8, buf: &[u8]) -> bool {
    if buf.len() < 54 + 8 + 40 + 8 { return false; }
    let ip = 62;
    let proto = buf[ip + 6];
    if proto != PROTO_TCP && proto != PROTO_UDP { return false; }
    let isrc: [u8; 16] = buf[ip + 8..ip + 24].try_into().unwrap();
    let idst: [u8; 16] = buf[ip + 24..ip + 40].try_into().unwrap();
    let isp = u16::from_be_bytes([buf[ip + 40], buf[ip + 41]]);
    let idp = u16::from_be_bytes([buf[ip + 42], buf[ip + 43]]);
    let mut st = FWD.lock();
    let Some(e) = st.ct6.iter_mut().find(|e| e.kind < 2 && e.nic == nic && e.proto == proto && e.nicip == isrc && e.nat == isp
        && e.rip == idst && e.rport == idp && buf[38..54] == e.nicip) else { return false };
    let (cip, cport, cmac, bmac, br, port, via) = (e.cip, e.cport, e.cmac, e.bmac, e.br, e.port, e.via);
    if buf[21] <= 1 { return true; }
    if nfnl::has_tables(0) {
        let Some(mut m) = fwd::rule_pkt(buf, fwd::nic_if(nic), false) else { return true };
        // As Linux: an error about a packet goes the other way than the packet.
        (m.ct, m.reply, m.ctmark, m.local) = (nfnl::CT_REL, e.kind == 0, e.mark, crate::ip6::is_host6(&isrc));
        let ok = nfnl::follow(0, &mut m, Some(nfnl::Nat::Dnat6(cip, 0)), fwd::br_if(br));
        e.mark = m.ctmark;
        if !ok { return true; }
    }
    let Some(mut f) = crate::try_copy(buf) else { return true };
    // Through a masquerade the container knows the peer by another address, and as Linux the error itself comes from there, too.
    let (src, to) = if via.1 != 0 { (via.0, via) } else { (buf[22..38].try_into().unwrap(), (idst, idp)) };
    if !icmperr::write(&mut f, &icmperr::Error { src, dst: cip, proto, from: (cip, cport), to }) { return false; }
    f[0..6].copy_from_slice(&cmac);
    f[6..12].copy_from_slice(&bmac);
    fwd::push_in(&mut st, br, port, f, 256);
    drop(st);
    drivers::netdev::kick();
    true
}

/// An ICMPv6 error from the target side of a flow of kind 2 or 3 (`fwd::hair_icmp_err` for IPv6): the packet it quotes
/// gets the addresses its sender used, and the error goes there. True: taken (also when dropped).
fn hair_icmp_err6(br: Sid, buf: &[u8]) -> bool {
    let plen = u16::from_be_bytes([buf[18], buf[19]]) as usize;
    if plen < 8 + 40 + 8 || buf.len() < 54 + plen { return false; }
    let q = 62; // the quoted packet
    let proto = buf[q + 6];
    let two = |o: usize| u16::from_be_bytes([buf[o], buf[o + 1]]);
    let (qsp, qdp) = match proto {
        PROTO_TCP | PROTO_UDP => (two(q + 40), two(q + 42)),
        // An echo by its id; only a request was translated.
        PROTO_ICMP6 if buf[q + 40] == 128 => (two(q + 44), two(q + 44)),
        _ => return false,
    };
    let at = |o: usize| -> [u8; 16] { buf[o..o + 16].try_into().unwrap() };
    let (osrc, odst, qsrc, qdst) = (at(22), at(38), at(q + 8), at(q + 24));
    let mut st = FWD.lock();
    let Some(e) = st.ct6.iter_mut().find(|e| (e.kind == 2 || e.kind == 3) && e.proto == proto && e.tbr == br && e.tip == qdst && e.tport == qdp && odst == qsrc
        && if e.kind == 2 { e.nicip == qsrc && e.nat == qsp } else { e.cip == qsrc && e.cport == qsp }) else { return false };
    let (cip, cport, cmac, bmac, cbr, port, rip, rport, tip) = (e.cip, e.cport, e.cmac, e.bmac, e.br, e.port, e.rip, e.rport, e.tip);
    if buf[21] <= 1 { return true; }
    if nfnl::has_tables(0) {
        let Some(mut m) = fwd::rule_pkt(buf, fwd::br_if(br), false) else { return true };
        (m.ct, m.reply, m.ctmark, m.local) = (nfnl::CT_REL, true, e.mark, e.kind == 2);
        let ok = nfnl::follow(0, &mut m, Some(nfnl::Nat::Dnat6(cip, 0)), fwd::br_if(cbr));
        e.mark = m.ctmark;
        if !ok { return true; }
    }
    let Some(mut f) = crate::try_copy(&buf[..54 + plen]) else { return true };
    let src = if osrc == tip { rip } else { osrc };
    if !icmperr::write(&mut f, &icmperr::Error { src, dst: cip, proto, from: (cip, cport), to: (rip, rport) }) { return true; }
    f[0..6].copy_from_slice(&cmac);
    f[6..12].copy_from_slice(&bmac);
    fwd::push_in(&mut st, cbr, port, f, 256);
    drop(st);
    drivers::netdev::kick();
    true
}

/// `fwd::in_icmp_err` for IPv6.
fn in_icmp_err6(br: Sid, port: Sid, buf: &[u8]) -> bool {
    let Some(q) = icmperr::read::<16>(buf) else { return false };
    let now = sched::monotonic_ns();
    let mut st = FWD.lock();
    let Some(e) = st.ct6.iter_mut().find(|e| e.kind == 1 && e.proto == q.proto && e.br == br && e.port == port && (e.cip, e.cport) == q.to
        && e.seen_peer() == q.from && q.dst == q.from.0) else { return false };
    let (nic, nicip, nat, rip, rport) = (e.nic, e.nicip, e.nat, e.rip, e.rport);
    if buf[21] <= 1 { return true; }
    if nfnl::has_tables(0) {
        let Some(mut m) = fwd::rule_pkt(buf, fwd::br_if(br), false) else { return true };
        (m.ct, m.reply, m.ctmark, m.local) = (nfnl::CT_REL, true, e.mark, e.via.1 != 0);
        let ok = nfnl::follow(0, &mut m, (e.via.1 != 0).then_some(nfnl::Nat::Dnat6(rip, 0)), fwd::nic_if(nic));
        e.mark = m.ctmark;
        if !ok { return true; }
    }
    let Some((_, nh, _)) = crate::ip6::nic_route6(rip) else { return true };
    let Some(nicmac) = drivers::netdev::get(nic as usize).and_then(|n| n.mac()) else { return true };
    let Some(mut f) = crate::try_copy(buf) else { return true };
    if !icmperr::write(&mut f, &icmperr::Error { src: nicip, dst: rip, proto: q.proto, from: (rip, rport), to: (nicip, nat) }) { return true; }
    f[6..12].copy_from_slice(&nicmac);
    emit(&mut st, now, nic, nh, nicip, nicmac, f);
    drop(st);
    drivers::netdev::kick();
    true
}

/// /proc/net/nic: the NAT66 conntrack table and the NIC neighbour cache.
pub(crate) fn dump6(w: &mut dyn core::fmt::Write, g: &fwd::St, now: u64) {
    use core::fmt::Write as _;
    let h = |a: &[u8; 16]| { let mut s = alloc::string::String::new(); for i in 0..8 { let _ = write!(s, "{}{:x}", if i > 0 { ":" } else { "" }, u16::from_be_bytes([a[2 * i], a[2 * i + 1]])); } s };
    for e in g.ct6.iter() {
        let _ = writeln!(w, "fwd_ct6: proto {} nat {} cip {} cport {} rip {} rport {} nicip {} nic {} kind {} replied {} age_ms {}",
            e.proto, e.nat, h(&e.cip), e.cport, h(&e.rip), e.rport, h(&e.nicip), e.nic, e.kind, e.replied as u8, now.saturating_sub(e.last) / 1_000_000);
    }
    for a in g.nd.iter() {
        let _ = writeln!(w, "fwd_nd: nic {} {} {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} age_ms {}", a.nic, h(&a.ip),
            a.mac[0], a.mac[1], a.mac[2], a.mac[3], a.mac[4], a.mac[5], now.saturating_sub(a.t) / 1_000_000);
    }
}
