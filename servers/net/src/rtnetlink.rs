//! Minimal NETLINK_ROUTE: the message encoding and the SIOCGIF* ioctls.
//!
//! Firefox's nICEr (WebRTC ICE gathering), musl `getifaddrs`/`if_nameindex`
//! and glibc's `getifaddrs` learn the local addresses through an
//! `RTM_GETLINK`/`RTM_GETADDR` dump (or `SIOCGIFCONF`). This file is the pure
//! part: it turns a list of `Link`s into the reply datagrams and answers the
//! `struct ifreq` ioctls. The socket plumbing (bind/send/recv/poll) is in
//! `lib.rs`. No kernel dependency here, so `rustc --test rtnetlink.rs` runs
//! the unit tests on the host.

use alloc::string::String;
use alloc::vec::Vec;
use crate::addrcheck;
use crate::rules::{self, Action, Rule, Sel};

#[cfg(test)]
extern crate alloc;

pub const AF_NETLINK: usize = 16;
pub const NETLINK_ROUTE: usize = 0;

const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const RTM_NEWLINK: u16 = 16;
const RTM_GETLINK: u16 = 18;
const RTM_NEWADDR: u16 = 20;
const RTM_SETLINK: u16 = 19;
const RTM_DELLINK: u16 = 17;
const IFLA_LINK: u16 = 5;
const IFLA_AF_SPEC: u16 = 26;
const IFLA_INET6_FLAGS: u16 = 1;
const IFLA_INET6_ADDR_GEN_MODE: u16 = 8;
const IFLA_NET_NS_PID: u16 = 19;
const IFLA_NET_NS_FD: u16 = 28;
const IFLA_INFO_DATA: u16 = 2;
const VETH_INFO_PEER: u16 = 1;
const RTM_DELADDR: u16 = 21;
const RTM_DELROUTE: u16 = 25;
const IFLA_TXQLEN: u16 = 13;
const IFLA_LINKINFO: u16 = 18;
const IFLA_MASTER: u16 = 10;
const IFLA_BR_FORWARD_DELAY: u16 = 1;
const IFLA_BR_AGEING_TIME: u16 = 4;
const IFLA_BR_STP_STATE: u16 = 5;
const IFLA_BR_VLAN_FILTERING: u16 = 7;
const NLA_F_NESTED: u16 = 0x8000;
const IFLA_INFO_KIND: u16 = 1;
const IFLA_VLAN_ID: u16 = 1;
const IFLA_VLAN_PROTOCOL: u16 = 5;
const ETH_P_8021Q: u16 = 0x8100;
const IFLA_MACVLAN_MODE: u16 = 1;
const IFLA_MACVLAN_FLAGS: u16 = 2;
const IFLA_VXLAN_ID: u16 = 1;
const IFLA_VXLAN_GROUP: u16 = 2;
const IFLA_VXLAN_LINK: u16 = 3;
const IFLA_VXLAN_LOCAL: u16 = 4;
const IFLA_VXLAN_TTL: u16 = 5;
const IFLA_VXLAN_LEARNING: u16 = 7;
const IFLA_VXLAN_AGEING: u16 = 8;
const IFLA_VXLAN_PORT: u16 = 15;
const IFLA_VXLAN_UDP_CSUM: u16 = 18;
const IFLA_VXLAN_GROUP6: u16 = 16;
const IFLA_VXLAN_LOCAL6: u16 = 17;
const IFLA_VXLAN_COLLECT_METADATA: u16 = 25;
const IFF_NOARP: u32 = 0x80;
const RTA_DST: u16 = 1;
const NLM_F_REPLACE: u16 = 0x100;
const NLM_F_CREATE: u16 = 0x400;
const RTM_GETADDR: u16 = 22;
const RTM_GETROUTE: u16 = 26;
const RTM_NEWROUTE: u16 = 24;
const RTM_GETNEIGH: u16 = 30;
const RTM_NEWNEIGH: u16 = 28;
const NDA_DST: u16 = 1;
const NDA_LLADDR: u16 = 2;
const NDA_IFINDEX: u16 = 8;
const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;
const RTA_PREFSRC: u16 = 7;
const RTA_PRIORITY: u16 = 6;
const RTA_TABLE: u16 = 15;
const RTM_NEWRULE: u16 = 32;
const RTM_DELRULE: u16 = 33;
const RTM_GETRULE: u16 = 34;
const FRA_DST: u16 = 1;
const FRA_SRC: u16 = 2;
const FRA_IIFNAME: u16 = 3;
const FRA_PRIORITY: u16 = 6;
const FRA_SUPPRESS_PREFIXLEN: u16 = 14;
const FRA_TABLE: u16 = 15;
const FRA_OIFNAME: u16 = 17;
const FRA_PAD: u16 = 18;
const FRA_PROTOCOL: u16 = 21;
const FIB_RULE_INVERT: u32 = 2;
/// Linux takes and drops it.
const FIB_RULE_FOUND: u32 = 0x10000;
const NLM_F_ACK: u16 = 0x4;
const NLM_F_EXCL: u16 = 0x200;
const RT_SCOPE_LINK: u8 = 253;
const RTPROT_KERNEL: u8 = 2;
const RTPROT_BOOT: u8 = 3;
const RT_TABLE_MAIN: u8 = 254;
const RTN_UNICAST: u8 = 1;

const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_MULTI: u16 = 0x2;
const NLM_F_DUMP: u16 = 0x300;
const AF_INET6: u8 = 10;
const IFA_CACHEINFO: u16 = 6;
const IFA_FLAGS: u16 = 8;
pub const IFA_F_NODAD: u32 = 0x02;
pub const IFA_F_PERMANENT: u32 = 0x80;
pub const IFA_F_NOPREFIXROUTE: u32 = 0x200;

const IFLA_ADDRESS: u16 = 1;
const IFLA_BROADCAST: u16 = 2;
const IFLA_IFNAME: u16 = 3;
const IFLA_MTU: u16 = 4;
const IFLA_OPERSTATE: u16 = 16;
const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const IFA_LABEL: u16 = 3;
const IFA_BROADCAST: u16 = 4;

pub const IFF_UP: u32 = 0x1;
pub const IFF_BROADCAST: u32 = 0x2;
pub const IFF_LOOPBACK: u32 = 0x8;
pub const IFF_RUNNING: u32 = 0x40;
pub const IFF_MULTICAST: u32 = 0x1000;
pub const IFF_LOWER_UP: u32 = 0x10000;

const AF_UNSPEC: u8 = 0;
const AF_INET: u8 = 2;
const ARPHRD_ETHER: u16 = 1;
const ARPHRD_LOOPBACK: u16 = 772;
const RT_SCOPE_UNIVERSE: u8 = 0;
const RT_SCOPE_HOST: u8 = 254;

/// Datagrams are kept under nICEr's 4 KiB read buffer.
const MAX_DGRAM: usize = 3584;

/// A MACVLAN link with its mode (MACVLAN_MODE_*), or a VXLAN one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Over { Macvlan(u32), Vxlan(VxOpts) }

/// What a VXLAN link is made with. `remote`: where a frame goes whose receiver is not known; `ttl` 0: the default.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VxOpts { pub vni: u32, pub remote: Option<[u8; 4]>, pub local: Option<[u8; 4]>, pub ttl: u8, pub learning: bool, pub port: u16 }

/// A link without a pair or ports; the others are with the index of the interface below (VXLAN: 0 if none is named).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Plain { Dummy, Vlan(u32, u16), Macvlan(u32, u32), Vxlan(u32, VxOpts) }

/// One network interface as the netlink and ioctl layers see it.
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub index: u32,
    pub name: String,
    pub mac: [u8; 6],
    pub mtu: u32,
    pub up: bool,
    pub running: bool,
    /// IFLA_OPERSTATE (IF_OPER_*).
    pub oper: u8,
    pub loopback: bool,
    /// A tun/tap device (IFLA_INFO_KIND "tun").
    pub tap: bool,
    /// A veth end (IFLA_INFO_KIND "veth"; also `tap`, i.e. dynamic and writable).
    pub veth: bool,
    /// Veth: the other end's ifindex (IFLA_LINK), else 0.
    pub peer: u32,
    /// The ifindex of the bridge this link is enslaved to (IFLA_MASTER), else 0.
    pub master: u32,
    /// A bridge (IFLA_INFO_KIND "bridge"): (ageing, forward_delay, stp_state, vlan_filtering).
    pub br: Option<(u32, u32, u32, u8)>,
    /// A VLAN (IFLA_INFO_KIND "vlan"): its id; `peer` is the interface below.
    pub vlan: Option<u16>,
    /// A dummy interface (IFLA_INFO_KIND "dummy").
    pub dummy: bool,
    /// One of the other kinds on the interface `peer`.
    pub over: Option<Over>,
    /// IPv4 address and prefix length, when configured.
    pub addr: Option<([u8; 4], u8)>,
    /// The addresses after the first.
    pub more: Vec<([u8; 4], u8)>,
}

impl Link {
    pub fn addrs(&self) -> impl Iterator<Item = ([u8; 4], u8)> + '_ { self.addr.into_iter().chain(self.more.iter().copied()) }
    /// Linux's IFA_F_SECONDARY: an address before this one is in the same network.
    fn secondary(&self, a: [u8; 4], p: u8) -> bool {
        let net = |x: [u8; 4]| u32::from_be_bytes(x) & u32::from_be_bytes(mask(p));
        self.addrs().take_while(|&x| x != (a, p)).any(|(b, q)| q == p && net(a) == net(b))
    }
    /// `ifi_flags` / `SIOCGIFFLAGS` bits.
    pub fn flags(&self) -> u32 {
        let mut f = 0;
        if self.up { f |= IFF_UP; }
        if self.running { f |= IFF_RUNNING | IFF_LOWER_UP; }
        if self.loopback { f |= IFF_LOOPBACK; } else if self.dummy { f |= IFF_BROADCAST | IFF_NOARP; } else { f |= IFF_BROADCAST | IFF_MULTICAST; }
        f
    }
    fn arphrd(&self) -> u16 { if self.loopback { ARPHRD_LOOPBACK } else { ARPHRD_ETHER } }
    fn broadcast(&self) -> Option<[u8; 4]> { self.addr.and_then(|(a, p)| self.broadcast_of(a, p)) }
    fn broadcast_of(&self, a: [u8; 4], p: u8) -> Option<[u8; 4]> {
        if self.loopback { return None; }
        let m = mask(p);
        Some([a[0] | !m[0], a[1] | !m[1], a[2] | !m[2], a[3] | !m[3]])
    }
}

pub fn mask(prefix: u8) -> [u8; 4] {
    let m = if prefix == 0 { 0u32 } else { u32::MAX << (32 - prefix.min(32) as u32) };
    m.to_be_bytes()
}

fn put16(v: &mut Vec<u8>, x: u16) { v.extend_from_slice(&x.to_ne_bytes()); }
fn put32(v: &mut Vec<u8>, x: u32) { v.extend_from_slice(&x.to_ne_bytes()); }
fn rd16(b: &[u8], o: usize) -> u16 { u16::from_ne_bytes([b[o], b[o + 1]]) }
fn rd32(b: &[u8], o: usize) -> u32 { u32::from_ne_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }

fn pad4(v: &mut Vec<u8>) { while v.len() % 4 != 0 { v.push(0); } }

fn attr(v: &mut Vec<u8>, ty: u16, data: &[u8]) {
    put16(v, (4 + data.len()) as u16);
    put16(v, ty);
    v.extend_from_slice(data);
    pad4(v);
}

fn attr_str(v: &mut Vec<u8>, ty: u16, s: &str) {
    let mut d = Vec::from(s.as_bytes());
    d.push(0);
    attr(v, ty, &d);
}

/// Start a message: header with a length to be patched by `end_msg`.
fn begin_msg(v: &mut Vec<u8>, ty: u16, flags: u16, seq: u32, pid: u32) -> usize {
    let start = v.len();
    put32(v, 0);
    put16(v, ty);
    put16(v, flags);
    put32(v, seq);
    put32(v, pid);
    start
}

fn end_msg(v: &mut Vec<u8>, start: usize) {
    pad4(v);
    let len = (v.len() - start) as u32;
    v[start..start + 4].copy_from_slice(&len.to_ne_bytes());
}

pub fn link_msg(l: &Link, f6: u32, seq: u32, pid: u32) -> Vec<u8> {
    let mut v = Vec::new();
    let s = begin_msg(&mut v, RTM_NEWLINK, NLM_F_MULTI, seq, pid);
    v.push(AF_UNSPEC);
    v.push(0);
    put16(&mut v, l.arphrd());
    put32(&mut v, l.index);
    put32(&mut v, l.flags());
    put32(&mut v, 0);
    attr_str(&mut v, IFLA_IFNAME, &l.name);
    attr(&mut v, IFLA_ADDRESS, &l.mac);
    attr(&mut v, IFLA_BROADCAST, if l.loopback { &[0u8; 6] } else { &[0xff; 6] });
    attr(&mut v, IFLA_MTU, &l.mtu.to_ne_bytes());
    attr(&mut v, IFLA_OPERSTATE, &[l.oper]);
    attr(&mut v, IFLA_TXQLEN, &1000u32.to_ne_bytes());
    if (l.veth || l.vlan.is_some() || matches!(l.over, Some(Over::Macvlan(_)))) && l.peer != 0 { attr(&mut v, IFLA_LINK, &l.peer.to_ne_bytes()); }
    {
        // IFLA_AF_SPEC { AF_INET6 { IFLA_INET6_FLAGS, IFLA_INET6_ADDR_GEN_MODE } }:
        // IF_READY / IF_RA_RCVD from `inet6_flags`, IN6_ADDR_GEN_MODE_EUI64.
        let mut i6 = Vec::new();
        attr(&mut i6, IFLA_INET6_FLAGS, &f6.to_ne_bytes());
        attr(&mut i6, IFLA_INET6_ADDR_GEN_MODE, &[0u8]);
        let mut spec = Vec::new();
        attr(&mut spec, AF_INET6 as u16 | NLA_F_NESTED, &i6);
        attr(&mut v, IFLA_AF_SPEC | NLA_F_NESTED, &spec);
    }
    if l.master != 0 { attr(&mut v, IFLA_MASTER, &l.master.to_ne_bytes()); }
    if l.tap {
        let mut li = Vec::new();
        attr_str(&mut li, IFLA_INFO_KIND, if l.br.is_some() { "bridge" } else if l.veth { "veth" } else if l.vlan.is_some() { "vlan" } else if l.dummy { "dummy" } else {
            match l.over { Some(Over::Macvlan(_)) => "macvlan", Some(Over::Vxlan(_)) => "vxlan", None => "tun" }
        });
        if let Some(id) = l.vlan {
            let mut d = Vec::new();
            attr(&mut d, IFLA_VLAN_PROTOCOL, &ETH_P_8021Q.to_be_bytes());
            attr(&mut d, IFLA_VLAN_ID, &id.to_ne_bytes());
            attr(&mut li, IFLA_INFO_DATA | NLA_F_NESTED, &d);
        }
        if let Some(o) = l.over {
            let mut d = Vec::new();
            match o {
                Over::Macvlan(mode) => {
                    attr(&mut d, IFLA_MACVLAN_MODE, &mode.to_ne_bytes());
                    attr(&mut d, IFLA_MACVLAN_FLAGS, &0u16.to_ne_bytes());
                }
                Over::Vxlan(x) => {
                    attr(&mut d, IFLA_VXLAN_ID, &x.vni.to_ne_bytes());
                    if let Some(a) = x.remote { attr(&mut d, IFLA_VXLAN_GROUP, &a); }
                    if l.peer != 0 { attr(&mut d, IFLA_VXLAN_LINK, &l.peer.to_ne_bytes()); }
                    if let Some(a) = x.local { attr(&mut d, IFLA_VXLAN_LOCAL, &a); }
                    attr(&mut d, IFLA_VXLAN_TTL, &[x.ttl]);
                    attr(&mut d, IFLA_VXLAN_LEARNING, &[x.learning as u8]);
                    attr(&mut d, IFLA_VXLAN_PORT, &x.port.to_be_bytes());
                }
            }
            attr(&mut li, IFLA_INFO_DATA | NLA_F_NESTED, &d);
        }
        if let Some((ageing, fwd, stp, vlan)) = l.br {
            let mut d = Vec::new();
            attr(&mut d, IFLA_BR_FORWARD_DELAY, &fwd.to_ne_bytes());
            attr(&mut d, IFLA_BR_AGEING_TIME, &ageing.to_ne_bytes());
            attr(&mut d, IFLA_BR_STP_STATE, &stp.to_ne_bytes());
            attr(&mut d, IFLA_BR_VLAN_FILTERING, &[vlan]);
            attr(&mut li, IFLA_INFO_DATA | NLA_F_NESTED, &d);
        }
        attr(&mut v, IFLA_LINKINFO, &li);
    }
    end_msg(&mut v, s);
    v
}

pub fn addr_msg(l: &Link, a: [u8; 4], prefix: u8, seq: u32, pid: u32) -> Vec<u8> {
    let mut v = Vec::new();
    let s = begin_msg(&mut v, RTM_NEWADDR, NLM_F_MULTI, seq, pid);
    v.push(AF_INET);
    v.push(prefix);
    v.push(0x80 | l.secondary(a, prefix) as u8); // IFA_F_PERMANENT, IFA_F_SECONDARY
    v.push(if l.loopback { RT_SCOPE_HOST } else { RT_SCOPE_UNIVERSE });
    put32(&mut v, l.index);
    attr(&mut v, IFA_ADDRESS, &a);
    attr(&mut v, IFA_LOCAL, &a);
    attr_str(&mut v, IFA_LABEL, &l.name);
    if let Some(b) = l.broadcast_of(a, prefix) { attr(&mut v, IFA_BROADCAST, &b); }
    end_msg(&mut v, s);
    v
}

const IF_RS_SENT: u32 = 0x10;
const IF_RA_RCVD: u32 = 0x20;
const IF_READY: u32 = 0x8000_0000;

/// IFLA_INET6_FLAGS of link `index`: IF_READY once it has a non-tentative
/// link-local address (Linux sets it when the device is up and addrconf ran),
/// IF_RA_RCVD after a router advertisement arrived on it.
pub fn inet6_flags(addrs: &[A6], index: u32) -> u32 {
    let mut f = 0;
    if addrs.iter().any(|a| a.index == index && a.addr[0] == 0xfe && a.addr[1] & 0xc0 == 0x80 && a.flags & 0x40 == 0) { f |= IF_READY; }
    #[cfg(not(test))]
    if index >= 2 && super::ip6::ra_rcvd((index - 2) as usize) { f |= IF_RA_RCVD; }
    #[cfg(not(test))]
    if index >= 2 && super::ip6::rs_was_sent((index - 2) as usize) { f |= IF_RS_SENT; }
    f
}

pub fn addr6_msg(a: &A6, name: &str, seq: u32, pid: u32) -> Vec<u8> {
    let mut v = Vec::new();
    let s = begin_msg(&mut v, RTM_NEWADDR, NLM_F_MULTI, seq, pid);
    v.push(AF_INET6);
    v.push(a.prefix);
    v.push(a.flags as u8);
    v.push(a.scope);
    put32(&mut v, a.index);
    attr(&mut v, IFA_ADDRESS, &a.addr);
    attr(&mut v, IFA_LABEL, name.as_bytes());
    let mut ci = [0u8; 16]; // ifa_cacheinfo: forever
    ci[0..4].copy_from_slice(&u32::MAX.to_ne_bytes());
    ci[4..8].copy_from_slice(&u32::MAX.to_ne_bytes());
    attr(&mut v, IFA_CACHEINFO, &ci);
    attr(&mut v, IFA_FLAGS, &a.flags.to_ne_bytes());
    end_msg(&mut v, s);
    v
}

pub fn route6_msg(r: &R6, seq: u32, pid: u32, multi: bool, dst128: Option<[u8; 16]>) -> Vec<u8> {
    let mut v = Vec::new();
    let s = begin_msg(&mut v, RTM_NEWROUTE, if multi { NLM_F_MULTI } else { 0 }, seq, pid);
    let (dst, plen) = match dst128 { Some(d) => (d, 128), None => (r.dst, r.plen) };
    v.extend_from_slice(&[AF_INET6, plen, 0, 0, RT_TABLE_MAIN, r.proto, RT_SCOPE_UNIVERSE, RTN_UNICAST]);
    put32(&mut v, 0);
    attr(&mut v, RTA_TABLE, &(RT_TABLE_MAIN as u32).to_ne_bytes());
    if plen != 0 { attr(&mut v, RTA_DST, &dst); }
    attr(&mut v, RTA_PRIORITY, &r.metric.to_ne_bytes());
    attr(&mut v, RTA_OIF, &r.oif.to_ne_bytes());
    if let Some(g) = r.gw { attr(&mut v, RTA_GATEWAY, &g); }
    end_msg(&mut v, s);
    v
}

fn req_dst6(msg: &[u8]) -> Option<[u8; 16]> {
    if msg.len() < 28 || msg[16] != AF_INET6 { return None; }
    a16(find_attr(msg, 12, RTA_DST))
}

fn done_msg(seq: u32, pid: u32) -> Vec<u8> {
    let mut v = Vec::new();
    let s = begin_msg(&mut v, NLMSG_DONE, NLM_F_MULTI, seq, pid);
    put32(&mut v, 0);
    end_msg(&mut v, s);
    v
}

/// NLMSG_ERROR: `errno` is a positive error number, 0 is an ACK. Echoes the
/// request header.
fn error_msg(errno: i32, req: &[u8], seq: u32, pid: u32) -> Vec<u8> {
    let mut v = Vec::new();
    let s = begin_msg(&mut v, NLMSG_ERROR, 0, seq, pid);
    v.extend_from_slice(&(-errno).to_ne_bytes());
    v.extend_from_slice(&req[..16.min(req.len())]);
    end_msg(&mut v, s);
    v
}

/// Pack `msgs` into datagrams of at most `MAX_DGRAM` bytes.
fn pack(msgs: Vec<Vec<u8>>, out: &mut Vec<Vec<u8>>) {
    let mut cur: Vec<u8> = Vec::new();
    for m in msgs {
        if !cur.is_empty() && cur.len() + m.len() > MAX_DGRAM {
            out.push(core::mem::take(&mut cur));
        }
        cur.extend_from_slice(&m);
    }
    if !cur.is_empty() { out.push(cur); }
}

/// Answer the netlink request(s) in `req`: the reply datagrams, in order.
/// `pid` is the socket's nl_pid, echoed as `nlmsg_pid`.
pub fn handle_request(req: &[u8], links: &[Link], pid: u32) -> Vec<Vec<u8>> {
    handle_request_r(req, links, pid, &|_| None)
}

/// Route lookup result: output ifindex and the gateway when off-link.
pub type RouteHit = (u32, Option<[u8; 4]>);

/// RTM_GETROUTE reply: one RTM_NEWROUTE for `dst` via `hit`.
fn route_msg(dst: [u8; 4], hit: RouteHit, links: &[Link], seq: u32, pid: u32) -> Vec<u8> {
    let mut v = Vec::new();
    let s = begin_msg(&mut v, RTM_NEWROUTE, 0, seq, pid);
    v.extend_from_slice(&[AF_INET, 32, 0, 0, RT_TABLE_MAIN, if hit.1.is_some() { 4 } else { 2 },
                          RT_SCOPE_UNIVERSE, RTN_UNICAST]);
    put32(&mut v, 0); // rtm_flags
    attr(&mut v, RTA_TABLE, &(RT_TABLE_MAIN as u32).to_ne_bytes());
    attr(&mut v, RTA_DST, &dst);
    attr(&mut v, RTA_OIF, &hit.0.to_ne_bytes());
    if let Some(a) = links.iter().find(|l| l.index == hit.0).and_then(|l| l.addr) {
        attr(&mut v, RTA_PREFSRC, &a.0);
    }
    if let Some(g) = hit.1 { attr(&mut v, RTA_GATEWAY, &g); }
    end_msg(&mut v, s);
    v
}

/// The RTA_DST of an rtmsg request body, for AF_INET.
fn req_dst(msg: &[u8]) -> Option<[u8; 4]> {
    if msg.len() < 28 || msg[16] != AF_INET { return None; }
    let mut o = 28;
    while o + 4 <= msg.len() {
        let l = rd16(msg, o) as usize;
        if l < 4 || o + l > msg.len() { break; }
        if rd16(msg, o + 2) & 0x3fff == RTA_DST && l >= 8 {
            return Some([msg[o + 4], msg[o + 5], msg[o + 6], msg[o + 7]]);
        }
        o += (l + 3) & !3;
    }
    None
}

/// One IPv6 address of an interface, as the GETADDR dump exports it.
#[derive(Clone, Debug, PartialEq)]
pub struct A6 { pub index: u32, pub addr: [u8; 16], pub prefix: u8, pub scope: u8, pub flags: u32 }

/// One IPv6 route of the main table.
#[derive(Clone, Debug, PartialEq)]
pub struct R6 { pub dst: [u8; 16], pub plen: u8, pub gw: Option<[u8; 16]>, pub oif: u32, pub metric: u32, pub proto: u8 }

/// One entry of a routing table, as the GETROUTE dump exports it.
#[derive(Clone, Debug, PartialEq)]
pub struct RouteEnt {
    pub dst: [u8; 4],
    pub prefix: u8,
    pub gw: Option<[u8; 4]>,
    pub oif: u32,
    pub prefsrc: Option<[u8; 4]>,
    pub table: u32,
}

/// Everything a request is answered from. `lo_set(up)` applies an admin
/// up/down to the caller namespace's loopback and returns false when the
/// namespace cannot change it (the initial one).
pub struct Env<'a> {
    pub addrs6: &'a [A6],
    pub routes6: &'a [R6],
    /// Longest-match IPv6 lookup: (oif, gateway).
    pub route6: &'a dyn Fn([u8; 16]) -> Option<(u32, Option<[u8; 16]>)>,
    pub links: &'a [Link],
    pub routes: &'a [RouteEnt],
    pub route: &'a dyn Fn([u8; 4]) -> Option<RouteHit>,
    /// The policy rules beside the fixed ones.
    pub rules: &'a dyn Fn() -> Vec<Rule>,
    pub lo_set: &'a dyn Fn(bool) -> bool,
    /// The neighbours, None without memory for them.
    pub neighs: &'a dyn Fn() -> Option<Vec<Neigh>>,
    /// Applies a parsed write to an interface of the caller's namespace;
    /// 0 or a positive errno.
    pub apply: &'a dyn Fn(RtOp) -> i32,
    /// The caller holds CAP_NET_ADMIN over the namespace (D7).
    pub admin: bool,
}

/// A neighbour of interface `index`. An IPv4 address is in the first four bytes. Without `mac`: asked for,
/// no answer yet; `fresh`: confirmed a short time ago.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Neigh { pub index: u32, pub v6: bool, pub addr: [u8; 16], pub mac: Option<[u8; 6]>, pub fresh: bool }

impl Neigh {
    fn dst(&self) -> &[u8] { if self.v6 { &self.addr } else { &self.addr[..4] } }
}

/// RTM_NEWNEIGH: struct ndmsg, NDA_DST, NDA_LLADDR.
fn neigh_msg(n: &Neigh, flags: u16, seq: u32, pid: u32) -> Vec<u8> {
    const NUD_INCOMPLETE: u16 = 1;
    const NUD_REACHABLE: u16 = 2;
    const NUD_STALE: u16 = 4;
    let mut v = Vec::new();
    let s = begin_msg(&mut v, RTM_NEWNEIGH, flags, seq, pid);
    v.extend_from_slice(&[if n.v6 { AF_INET6 } else { AF_INET }, 0, 0, 0]);
    put32(&mut v, n.index);
    put16(&mut v, if n.mac.is_none() { NUD_INCOMPLETE } else if n.fresh { NUD_REACHABLE } else { NUD_STALE });
    v.extend_from_slice(&[0, RTN_UNICAST]);
    attr(&mut v, NDA_DST, n.dst());
    if let Some(m) = &n.mac { attr(&mut v, NDA_LLADDR, m); }
    end_msg(&mut v, s);
    v
}

/// RTM_GETNEIGH: the neighbours, of one family or one interface if the request says so, or the one asked for.
fn get_neigh(msg: &[u8], dump: bool, env: &Env, seq: u32, pid: u32, out: &mut Vec<Vec<u8>>) -> Result<(), i32> {
    const NTF_PROXY: u8 = 8;
    // Old programs send a shorter header with a dump.
    let (fam, index) = (msg.get(16).copied().unwrap_or(AF_UNSPEC), if msg.len() >= 28 { rd32(msg, 20) } else { 0 });
    let proxy = msg.len() >= 28 && msg[26] & NTF_PROXY != 0;
    if dump {
        let index = find_attr(msg, 12, NDA_IFINDEX).filter(|a| a.len() >= 4).map_or(index, |a| rd32(a, 0));
        if !proxy {
            let list = (env.neighs)().ok_or(105)?;
            pack(list.iter().filter(|n| (index == 0 || n.index == index) && (fam == AF_UNSPEC || fam == if n.v6 { AF_INET6 } else { AF_INET }))
                .map(|n| neigh_msg(n, NLM_F_MULTI, seq, pid)).collect(), out);
        }
        out.push(done_msg(seq, pid));
        return Ok(());
    }
    let dst = find_attr(msg, 12, NDA_DST).ok_or(22)?;
    if msg.len() < 28 || index == 0 || dst.len() != if fam == AF_INET6 { 16 } else { 4 } { return Err(22); }
    if !env.links.iter().any(|l| l.index == index) { return Err(19); }
    let n = (env.neighs)().ok_or(105)?.into_iter().find(|n| !proxy && n.index == index && n.v6 == (fam == AF_INET6) && n.dst() == dst).ok_or(2)?;
    out.push(neigh_msg(&n, 0, seq, pid));
    Ok(())
}

/// A rtnetlink write, parsed and validated by [`parse_write`].
#[derive(Clone, Debug, PartialEq)]
pub enum RtOp {
    SetLink { index: u32, up: Option<bool>, mtu: Option<u32>, mac: Option<[u8; 6]>, name: Option<String>, master: Option<u32>, ns: PeerNs },
    AddAddr { index: u32, addr: [u8; 4], prefix: u8, excl: bool },
    DelAddr { index: u32, addr: [u8; 4], prefix: u8 },
    /// RTM_NEWLINK kind=veth with VETH_INFO_PEER.
    NewVeth { name: Option<String>, mtu: Option<u32>, mac: Option<[u8; 6]>, up: bool, master: Option<u32>, peer: VethPeer },
    /// RTM_NEWLINK kind=bridge.
    NewBridge { name: Option<String>, mtu: Option<u32>, mac: Option<[u8; 6]>, up: bool, opts: BrOpts },
    /// RTM_NEWLINK of the kinds in [`Plain`].
    NewPlain { name: Option<String>, mtu: Option<u32>, mac: Option<[u8; 6]>, up: bool, what: Plain, ns: PeerNs },
    /// RTM_DELLINK: a veth goes with its other end.
    DelLink { index: u32 },
    AddRoute { dst: [u8; 4], prefix: u8, gw: Option<[u8; 4]>, oif: u32, metric: u32, table: u32, excl: bool, replace: bool },
    DelRoute { dst: [u8; 4], prefix: u8, gw: Option<[u8; 4]>, oif: u32, metric: Option<u32>, table: u32 },
    /// RTM_NEWRULE, without `prio` before the first one.
    NewRule { rule: Rule, prio: Option<u32>, excl: bool },
    DelRule(Sel),
    AddAddr6 { index: u32, addr: [u8; 16], prefix: u8, flags: u32, excl: bool, replace: bool },
    DelAddr6 { index: u32, addr: [u8; 16], prefix: u8 },
    AddRoute6 { dst: [u8; 16], plen: u8, gw: Option<[u8; 16]>, oif: u32, metric: u32, excl: bool, replace: bool },
    DelRoute6 { dst: [u8; 16], plen: u8, gw: Option<[u8; 16]>, oif: u32, metric: Option<u32> },
}

/// Where a veth peer end goes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PeerNs { Same, Fd(i32), Pid(u32) }

#[derive(Clone, Debug, PartialEq)]
pub struct VethPeer { pub name: Option<String>, pub mtu: Option<u32>, pub mac: Option<[u8; 6]>, pub up: bool, pub ns: PeerNs, pub master: Option<u32> }

/// IFLA_BR_* options of a bridge create request.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BrOpts { pub ageing: Option<u32>, pub fwd_delay: Option<u32>, pub stp: Option<u32>, pub vlan: Option<u8> }

fn a4(a: Option<&[u8]>) -> Option<[u8; 4]> {
    let a = a?;
    if a.len() == 4 { Some([a[0], a[1], a[2], a[3]]) } else { None }
}

/// Parse an `RTM_NEWADDR/DELADDR/NEWROUTE/DELROUTE` message into a [`RtOp`].
/// `Err` is a positive errno.
fn a16(a: Option<&[u8]>) -> Option<[u8; 16]> {
    let a = a?;
    if a.len() != 16 { return None; }
    let mut o = [0u8; 16];
    o.copy_from_slice(a);
    Some(o)
}

fn clamp6(a: [u8; 16], plen: u8) -> [u8; 16] {
    let mut o = a;
    for (i, b) in o.iter_mut().enumerate() {
        let lo = (i * 8) as u32;
        let keep = (plen as u32).saturating_sub(lo).min(8);
        *b &= if keep == 0 { 0 } else { 0xffu8 << (8 - keep) };
    }
    o
}

fn parse_write6(msg: &[u8], ty: u16, flags: u16) -> Result<RtOp, i32> {
    match ty {
        RTM_NEWADDR | RTM_DELADDR => {
            if msg.len() < 24 { return Err(22); }
            let addr = a16(find_attr(msg, 8, IFA_LOCAL)).or_else(|| a16(find_attr(msg, 8, IFA_ADDRESS))).ok_or(22)?;
            let (prefix, index) = (msg[17], rd32(msg, 20));
            if prefix > 128 { return Err(22); }
            let fl = find_attr(msg, 8, IFA_FLAGS).filter(|f| f.len() == 4).map_or(msg[18] as u32, |f| rd32(f, 0));
            Ok(if ty == RTM_NEWADDR {
                RtOp::AddAddr6 { index, addr, prefix, flags: fl, excl: flags & NLM_F_EXCL != 0, replace: flags & NLM_F_REPLACE != 0 }
            } else { RtOp::DelAddr6 { index, addr, prefix } })
        }
        _ => {
            if msg.len() < 28 { return Err(22); }
            let plen = msg[17];
            if plen > 128 { return Err(22); }
            let table = find_attr(msg, 12, RTA_TABLE).filter(|t| t.len() == 4).map_or(msg[20] as u32, |t| rd32(t, 0));
            if table != RT_TABLE_MAIN as u32 && table != 0 { return Err(95); }
            if msg[23] != RTN_UNICAST && ty == RTM_NEWROUTE { return Err(95); }
            let dst = if plen == 0 { [0; 16] } else { clamp6(a16(find_attr(msg, 12, RTA_DST)).ok_or(22)?, plen) };
            let gw = a16(find_attr(msg, 12, RTA_GATEWAY));
            let gw = if ty == RTM_NEWROUTE { addrcheck::v6_gateway(gw)? } else { gw };
            let oif = find_attr(msg, 12, RTA_OIF).filter(|o| o.len() == 4).map_or(0, |o| rd32(o, 0));
            let prio = find_attr(msg, 12, RTA_PRIORITY).filter(|o| o.len() == 4).map(|o| rd32(o, 0));
            Ok(if ty == RTM_NEWROUTE {
                RtOp::AddRoute6 { dst, plen, gw, oif, metric: prio.unwrap_or(1024), excl: flags & NLM_F_EXCL != 0, replace: flags & NLM_F_REPLACE != 0 }
            } else { RtOp::DelRoute6 { dst, plen, gw, oif, metric: prio } })
        }
    }
}

pub fn parse_write(msg: &[u8], ty: u16, flags: u16) -> Result<RtOp, i32> {
    if msg.len() > 16 && msg[16] == AF_INET6 { return parse_write6(msg, ty, flags); }
    match ty {
        RTM_NEWADDR | RTM_DELADDR => {
            if msg.len() < 24 { return Err(22); }
            if msg[16] != AF_INET { return Err(97); }
            let addr = a4(find_attr(msg, 8, IFA_LOCAL)).or_else(|| a4(find_attr(msg, 8, IFA_ADDRESS))).ok_or(22)?;
            let (prefix, index) = (msg[17], rd32(msg, 20));
            if prefix > 32 { return Err(22); }
            Ok(if ty == RTM_NEWADDR { RtOp::AddAddr { index, addr: addrcheck::v4_addr(addr)?, prefix, excl: flags & NLM_F_EXCL != 0 } }
               else { RtOp::DelAddr { index, addr, prefix } })
        }
        _ => {
            if msg.len() < 28 { return Err(22); }
            if msg[16] != AF_INET { return Err(97); }
            let prefix = msg[17];
            if prefix > 32 { return Err(22); }
            let table = find_attr(msg, 12, RTA_TABLE).filter(|t| t.len() == 4).map_or(msg[20] as u32, |t| rd32(t, 0));
            let table = if table == 0 { rules::TABLE_MAIN } else { table };
            if table == rules::TABLE_LOCAL { return Err(95); }
            if msg[23] != RTN_UNICAST && ty == RTM_NEWROUTE { return Err(95); }
            let dst = if prefix == 0 { [0; 4] } else { a4(find_attr(msg, 12, RTA_DST)).ok_or(22)? };
            let m = mask(prefix);
            let dst = [dst[0] & m[0], dst[1] & m[1], dst[2] & m[2], dst[3] & m[3]];
            let gw = a4(find_attr(msg, 12, RTA_GATEWAY));
            let gw = if ty == RTM_NEWROUTE { addrcheck::v4_gateway(gw)? } else { gw };
            let oif = find_attr(msg, 12, RTA_OIF).filter(|o| o.len() == 4).map_or(0, |o| rd32(o, 0));
            let prio = find_attr(msg, 12, RTA_PRIORITY).filter(|o| o.len() == 4).map(|o| rd32(o, 0));
            Ok(if ty == RTM_NEWROUTE {
                RtOp::AddRoute { dst, prefix, gw, oif, metric: prio.unwrap_or(0), table,
                                 excl: flags & NLM_F_EXCL != 0, replace: flags & NLM_F_REPLACE != 0 }
            } else { RtOp::DelRoute { dst, prefix, gw, oif, metric: prio, table } })
        }
    }
}

/// A table number in a byte: RT_TABLE_COMPAT for one that does not fit.
fn table8(t: u32) -> u8 { u8::try_from(t).unwrap_or(252) }

/// The selectors and the action of a RTM_NEWRULE or RTM_DELRULE. What rules here don't have is refused (95).
fn parse_rule(msg: &[u8]) -> Result<Sel, i32> {
    if msg.len() < 28 { return Err(22); }
    if msg[16] != AF_INET { return Err(if msg[16] == AF_INET6 { 95 } else { 97 }); }
    let flags = rd32(msg, 24);
    if msg[19] != 0 || flags & !(FIB_RULE_INVERT | FIB_RULE_FOUND) != 0 { return Err(95); }
    let action = match msg[23] {
        0 => None,
        1 => Some(Action::Table),
        6 => Some(Action::Blackhole),
        7 => Some(Action::Unreachable),
        8 => Some(Action::Prohibit),
        _ => return Err(95),
    };
    let mut s = Sel { action, invert: flags & FIB_RULE_INVERT != 0, table: Some(msg[20] as u32).filter(|&t| t != 0), ..Sel::default() };
    let (mut from, mut to) = (None, None);
    let (mut o, end) = (28, msg.len());
    while o + 4 <= end {
        let l = rd16(msg, o) as usize;
        if l < 4 || o + l > end { return Err(22); }
        let b = &msg[o + 4..o + l];
        let word = || if b.len() == 4 { Ok(rd32(b, 0)) } else { Err(22) };
        match rd16(msg, o + 2) & 0x3fff {
            FRA_DST => to = Some(a4(Some(b)).ok_or(22)?),
            FRA_SRC => from = Some(a4(Some(b)).ok_or(22)?),
            FRA_IIFNAME => s.iif = Some(rules::name(b)),
            FRA_OIFNAME => s.oif = Some(rules::name(b)),
            FRA_PRIORITY => s.prio = Some(word()?),
            FRA_TABLE => s.table = Some(word()?).filter(|&t| t != 0),
            // All ones: none.
            FRA_SUPPRESS_PREFIXLEN => s.suppress = match word()? { u32::MAX => None, n if n <= 32 => Some(n as u8), _ => return Err(22) },
            FRA_PROTOCOL | FRA_PAD => {}
            _ => return Err(95),
        }
        o += (l + 3) & !3;
    }
    let net = |a: Option<[u8; 4]>, len: u8| match (a, len) {
        (_, 0) => Ok(None),
        (Some(a), 1..=32) => { let m = mask(len); Ok(Some(([a[0] & m[0], a[1] & m[1], a[2] & m[2], a[3] & m[3]], len))) }
        _ => Err(22),
    };
    (s.to, s.from) = (net(to, msg[17])?, net(from, msg[18])?);
    Ok(s)
}

fn write_rule(msg: &[u8], ty: u16, flags: u16) -> Result<RtOp, i32> {
    let s = parse_rule(msg)?;
    if ty == RTM_DELRULE { return Ok(RtOp::DelRule(s)); }
    let action = s.action.unwrap_or(Action::Table);
    // Linux: a rule to a table names it, and priority 0 is that of the local table.
    if action == Action::Table && s.table.is_none() { return Err(22); }
    if s.table == Some(rules::TABLE_LOCAL) { return Err(95); }
    let any = ([0; 4], 0);
    let rule = Rule { prio: 0, invert: s.invert, from: s.from.unwrap_or(any), to: s.to.unwrap_or(any), iif: s.iif.unwrap_or_default(), oif: s.oif.unwrap_or_default(),
        action, table: s.table.unwrap_or(0), suppress: s.suppress, proto: find_attr(msg, 12, FRA_PROTOCOL).and_then(|b| b.first().copied()).unwrap_or(0) };
    Ok(RtOp::NewRule { rule, prio: s.prio, excl: flags & NLM_F_EXCL != 0 })
}

/// One rule of a RTM_GETRULE dump.
fn rule_msg(r: &Rule, seq: u32, pid: u32) -> Vec<u8> {
    let mut v = Vec::new();
    let s = begin_msg(&mut v, RTM_NEWRULE, NLM_F_MULTI, seq, pid);
    let act = match r.action { Action::Table => 1, Action::Blackhole => 6, Action::Unreachable => 7, Action::Prohibit => 8 };
    v.extend_from_slice(&[AF_INET, r.to.1, r.from.1, 0, table8(r.table), 0, 0, act]);
    put32(&mut v, if r.invert { FIB_RULE_INVERT } else { 0 });
    attr(&mut v, FRA_TABLE, &r.table.to_ne_bytes());
    attr(&mut v, FRA_SUPPRESS_PREFIXLEN, &r.suppress.map_or(u32::MAX, |n| n as u32).to_ne_bytes());
    attr(&mut v, FRA_PROTOCOL, &[r.proto]);
    attr(&mut v, FRA_PRIORITY, &r.prio.to_ne_bytes());
    if r.to.1 != 0 { attr(&mut v, FRA_DST, &r.to.0); }
    if r.from.1 != 0 { attr(&mut v, FRA_SRC, &r.from.0); }
    for (ty, n) in [(FRA_IIFNAME, &r.iif), (FRA_OIFNAME, &r.oif)] {
        if *n != [0; 16] { attr(&mut v, ty, &n[..=n.iter().position(|&c| c == 0).unwrap_or(15)]); }
    }
    end_msg(&mut v, s);
    v
}

/// The rules of a namespace with the fixed ones, in order.
fn all_rules(own: &[Rule]) -> Vec<Rule> {
    // RTPROT_KERNEL.
    let fixed = [(0, rules::TABLE_LOCAL), (rules::PRIO_MAIN, rules::TABLE_MAIN), (rules::PRIO_DEFAULT, rules::TABLE_DEFAULT)];
    let mut v: Vec<Rule> = fixed.iter().map(|&(prio, table)| Rule { prio, table, proto: RTPROT_KERNEL, ..Rule::ANY }).chain(own.iter().copied()).collect();
    v.sort_by_key(|r| r.prio); // stable: a fixed one is before others of its priority, as `rules::walk` has main and default
    v
}

pub fn route_ent_msg(r: &RouteEnt, seq: u32, pid: u32) -> Vec<u8> {
    let mut v = Vec::new();
    let s = begin_msg(&mut v, RTM_NEWROUTE, NLM_F_MULTI, seq, pid);
    v.extend_from_slice(&[AF_INET, r.prefix, 0, 0, table8(r.table),
        if r.gw.is_some() { RTPROT_BOOT } else { RTPROT_KERNEL },
        if r.gw.is_some() { RT_SCOPE_UNIVERSE } else { RT_SCOPE_LINK }, RTN_UNICAST]);
    put32(&mut v, 0);
    attr(&mut v, RTA_TABLE, &r.table.to_ne_bytes());
    if r.prefix != 0 { attr(&mut v, RTA_DST, &r.dst); }
    if let Some(g) = r.gw { attr(&mut v, RTA_GATEWAY, &g); }
    attr(&mut v, RTA_OIF, &r.oif.to_ne_bytes());
    attr(&mut v, RTA_PRIORITY, &0u32.to_ne_bytes());
    if let Some(p) = r.prefsrc { attr(&mut v, RTA_PREFSRC, &p); }
    end_msg(&mut v, s);
    v
}

/// The attribute `ty` of `msg` (an rtnl message whose fixed part is `fixed`
/// bytes after the 16-byte header).
fn find_attr(msg: &[u8], fixed: usize, ty: u16) -> Option<&[u8]> {
    nla_find(msg.get(16 + fixed..)?, ty)
}

/// The attribute `ty` in a bare attribute list (a nested attribute's body).
fn nla_find(b: &[u8], ty: u16) -> Option<&[u8]> {
    let mut o = 0;
    while o + 4 <= b.len() {
        let l = rd16(b, o) as usize;
        if l < 4 || o + l > b.len() { break; }
        if rd16(b, o + 2) & 0x3fff == ty { return Some(&b[o + 4..o + l]); }
        o += (l + 3) & !3;
    }
    None
}

/// Is `f` true for an attribute of the bare list `b`?
fn nla_any(b: &[u8], f: impl Fn(u16, &[u8]) -> bool) -> bool {
    let mut o = 0;
    while o + 4 <= b.len() {
        let l = rd16(b, o) as usize;
        if l < 4 || o + l > b.len() { break; }
        if f(rd16(b, o + 2) & 0x3fff, &b[o + 4..o + l]) { return true; }
        o += (l + 3) & !3;
    }
    false
}

/// An option that is on: a flag without a value, or a value that is not 0.
fn set_opt(b: &[u8]) -> bool { b.is_empty() || b.iter().any(|&x| x != 0) }

fn nla_name(a: Option<&[u8]>) -> Option<String> {
    let n = a?;
    let n = &n[..n.iter().position(|&b| b == 0).unwrap_or(n.len())];
    core::str::from_utf8(n).ok().map(String::from)
}

/// The end-specific attributes of a veth request (the main message or the
/// VETH_INFO_PEER body after its ifinfomsg): (name, mtu, mac, up, ns).
fn veth_end(b: &[u8], ifi_flags: u32, ifi_change: u32) -> Result<VethPeer, i32> {
    let mtu = match nla_find(b, IFLA_MTU) { Some(m) if m.len() >= 4 => Some(rd32(m, 0)), Some(_) => return Err(22), None => None };
    let mac = addrcheck::link_mac(nla_find(b, IFLA_ADDRESS))?;
    let ns = if let Some(f) = nla_find(b, IFLA_NET_NS_FD) {
        if f.len() < 4 { return Err(22); }
        PeerNs::Fd(rd32(f, 0) as i32)
    } else if let Some(p) = nla_find(b, IFLA_NET_NS_PID) {
        if p.len() < 4 { return Err(22); }
        PeerNs::Pid(rd32(p, 0))
    } else { PeerNs::Same };
    let master = match nla_find(b, IFLA_MASTER) { Some(m) if m.len() >= 4 => Some(rd32(m, 0)), Some(_) => return Err(22), None => None };
    Ok(VethPeer { name: nla_name(nla_find(b, IFLA_IFNAME)), mtu, mac, up: ifi_change & IFF_UP != 0 && ifi_flags & IFF_UP != 0, ns, master })
}

/// RTM_NEWLINK with NLM_F_CREATE naming a link kind. `None` = not a create
/// request for a kind handled here; `Some(errno)` = handled.
fn create_link(msg: &[u8], flags: u16, env: &Env) -> Option<i32> {
    if flags & NLM_F_CREATE == 0 { return None; }
    let li = find_attr(msg, 16, IFLA_LINKINFO)?;
    let kind = nla_find(li, IFLA_INFO_KIND)?;
    let is_br = cstr_eq(kind, "bridge");
    let plain = ["dummy", "vlan", "macvlan", "vxlan"].iter().position(|k| cstr_eq(kind, k));
    if !cstr_eq(kind, "veth") && !is_br && plain.is_none() { return None; }
    let name = nla_name(find_attr(msg, 16, IFLA_IFNAME));
    if let Some(n) = name.as_ref() { if env.links.iter().any(|l| l.name == *n) { return Some(17); } }
    let (f, c) = (rd32(msg, 24), rd32(msg, 28));
    if let Some(k) = plain {
        let me = match veth_end(&msg[16 + 16..], f, c) { Ok(e) => e, Err(e) => return Some(e) };
        if me.master.is_some_and(|m| m != 0) { return Some(95); } // only a veth can be a bridge port
        let what = match k { 0 => Ok(Plain::Dummy), 1 => vlan_of(msg, li), 2 => macvlan_of(msg, li), _ => vxlan_of(li) };
        let what = match what { Ok(w) => w, Err(e) => return Some(e) };
        return Some((env.apply)(RtOp::NewPlain { name, mtu: me.mtu, mac: me.mac, up: me.up, what, ns: me.ns }));
    }
    if is_br {
        let me = match veth_end(&msg[16 + 16..], f, c) { Ok(e) => e, Err(e) => return Some(e) };
        let mut opts = BrOpts::default();
        if let Some(d) = nla_find(li, IFLA_INFO_DATA) {
            let u32a = |t: u16| nla_find(d, t).filter(|a| a.len() == 4).map(|a| rd32(a, 0));
            opts.ageing = u32a(IFLA_BR_AGEING_TIME);
            opts.fwd_delay = u32a(IFLA_BR_FORWARD_DELAY);
            opts.stp = u32a(IFLA_BR_STP_STATE);
            opts.vlan = nla_find(d, IFLA_BR_VLAN_FILTERING).filter(|a| a.len() == 1).map(|a| a[0]);
        }
        return Some((env.apply)(RtOp::NewBridge { name, mtu: me.mtu, mac: me.mac, up: me.up, opts }));
    }
    let me = match veth_end(&msg[16 + 16..], f, c) { Ok(e) => e, Err(e) => return Some(e) };
    // VETH_INFO_PEER: a full ifinfomsg, then the peer's attributes.
    let Some(data) = nla_find(li, IFLA_INFO_DATA) else { return Some(22) };
    let peer = match nla_find(data, VETH_INFO_PEER) {
        Some(p) if p.len() >= 16 => match veth_end(&p[16..], rd32(p, 8), rd32(p, 12)) { Ok(e) => e, Err(e) => return Some(e) },
        Some(_) => return Some(22),
        None => VethPeer { name: None, mtu: None, mac: None, up: false, ns: PeerNs::Same, master: None },
    };
    if let (Some(a), PeerNs::Same) = (name.as_ref(), peer.ns) { if peer.name.as_ref() == Some(a) { return Some(17); } }
    Some((env.apply)(RtOp::NewVeth { name, mtu: me.mtu, mac: me.mac, up: me.up, master: me.master, peer }))
}

/// The interface below and the id of a VLAN to create (Linux vlan_validate, vlan_newlink).
fn vlan_of(msg: &[u8], li: &[u8]) -> Result<Plain, i32> {
    let d = nla_find(li, IFLA_INFO_DATA).ok_or(22)?;
    if nla_find(d, IFLA_VLAN_PROTOCOL).is_some_and(|p| p != ETH_P_8021Q.to_be_bytes()) { return Err(93); } // EPROTONOSUPPORT
    let id = nla_find(d, IFLA_VLAN_ID).filter(|a| a.len() >= 2).map(|a| rd16(a, 0)).ok_or(22)?;
    if id >= 4095 { return Err(34); } // ERANGE
    Ok(Plain::Vlan(link_of(msg)?, id))
}

/// The interface below a link to create.
fn link_of(msg: &[u8]) -> Result<u32, i32> {
    match find_attr(msg, 16, IFLA_LINK).filter(|a| a.len() >= 4).map(|a| rd32(a, 0)) {
        None => Err(22),
        Some(0) => Err(19),
        Some(1) => Err(95),
        Some(low) => Ok(low),
    }
}

/// A MACVLAN link to create (Linux macvlan_validate, macvlan_common_newlink).
fn macvlan_of(msg: &[u8], li: &[u8]) -> Result<Plain, i32> {
    const PRIVATE: u32 = 1;
    const VEPA: u32 = 2;
    const BRIDGE: u32 = 4;
    const PASSTHRU: u32 = 8;
    const SOURCE: u32 = 16;
    let extra = |t, b: &[u8]| t != IFLA_MACVLAN_MODE && set_opt(b);
    if nla_find(li, IFLA_INFO_DATA).is_some_and(|d| nla_any(d, extra)) { return Err(95); }
    let mode = match nla_find(li, IFLA_INFO_DATA).and_then(|d| nla_find(d, IFLA_MACVLAN_MODE)) {
        None => VEPA,
        Some(m) if m.len() >= 4 => rd32(m, 0),
        Some(_) => return Err(22),
    };
    match mode { PRIVATE | VEPA | BRIDGE => Ok(Plain::Macvlan(link_of(msg)?, mode)), PASSTHRU | SOURCE => Err(95), _ => Err(22) }
}

/// A VXLAN link to create: over IPv4, between this machine and others that are named or have sent something.
fn vxlan_of(li: &[u8]) -> Result<Plain, i32> {
    let d = nla_find(li, IFLA_INFO_DATA).ok_or(22)?;
    let num = |t| nla_find(d, t).filter(|a| a.len() >= 4).map(|a| rd32(a, 0));
    let flag = |t| nla_find(d, t).and_then(|a| a.first().copied());
    let vni = num(IFLA_VXLAN_ID).ok_or(22)?;
    if vni >= 1 << 24 { return Err(34); }
    let set = |t| a4(nla_find(d, t)).filter(|a| *a != [0; 4]);
    let (remote, local) = (set(IFLA_VXLAN_GROUP), set(IFLA_VXLAN_LOCAL));
    if local.is_some_and(|a| a[0] >= 224) { return Err(22); }
    let port = nla_find(d, IFLA_VXLAN_PORT).filter(|a| a.len() >= 2).map_or(8472, |a| u16::from_be_bytes([a[0], a[1]]));
    if port == 0 { return Err(22); }
    // What is asked for and not done is refused; some of it would change the format. Checksums are always sent.
    if nla_any(d, |t, b| match t {
        IFLA_VXLAN_ID | IFLA_VXLAN_GROUP | IFLA_VXLAN_LINK | IFLA_VXLAN_LOCAL | IFLA_VXLAN_TTL | IFLA_VXLAN_LEARNING | IFLA_VXLAN_PORT | IFLA_VXLAN_UDP_CSUM => false,
        IFLA_VXLAN_AGEING => b.len() < 4 || rd32(b, 0) != 300,
        _ => set_opt(b),
    }) { return Err(95); }
    // Not done: a multicast group in place of the other machines, IPv6 between them, and one link for all networks.
    let other = [IFLA_VXLAN_GROUP6, IFLA_VXLAN_LOCAL6].iter().any(|&t| nla_find(d, t).is_some()) || flag(IFLA_VXLAN_COLLECT_METADATA).is_some_and(|v| v != 0);
    let low = num(IFLA_VXLAN_LINK).unwrap_or(0);
    if remote.is_some_and(|a| a[0] >= 224) || other || low == 1 || low == 0 && remote.is_none() { return Err(95); }
    Ok(Plain::Vxlan(low, VxOpts { vni, remote, local, ttl: flag(IFLA_VXLAN_TTL).unwrap_or(0), learning: flag(IFLA_VXLAN_LEARNING) != Some(0), port }))
}

fn cstr_eq(a: &[u8], name: &str) -> bool {
    let n = a.iter().position(|&b| b == 0).unwrap_or(a.len());
    &a[..n] == name.as_bytes()
}

/// The link a GETLINK/NEWLINK request names (ifi_index, else IFLA_IFNAME).
fn target_link<'a>(msg: &[u8], links: &'a [Link]) -> Option<&'a Link> {
    if msg.len() < 32 { return None; }
    let idx = rd32(msg, 20);
    if idx != 0 { return links.iter().find(|l| l.index == idx); }
    let n = find_attr(msg, 16, IFLA_IFNAME)?;
    links.iter().find(|l| cstr_eq(n, &l.name))
}

/// RTM_NEWLINK change request. 0 = acked, else a positive errno.
fn new_link(msg: &[u8], flags_nl: u16, env: &Env) -> i32 {
    if let Some(e) = create_link(msg, flags_nl, env) { return e; }
    let Some(t) = target_link(msg, env.links) else { return 19 }; // ENODEV
    let flags = rd32(msg, 24);
    let change = rd32(msg, 28);
    if t.tap {
        // The options of these are for ever.
        if t.over.is_some() && find_attr(msg, 16, IFLA_LINKINFO).and_then(|l| nla_find(l, IFLA_INFO_DATA)).is_some_and(|d| !d.is_empty()) { return 95; }
        let up = if change & IFF_UP != 0 { Some(flags & IFF_UP != 0) } else { None };
        let mtu = match find_attr(msg, 16, IFLA_MTU) {
            Some(m) if m.len() >= 4 => Some(rd32(m, 0)), Some(_) => return 22, None => None,
        };
        let mac = match addrcheck::link_mac(find_attr(msg, 16, IFLA_ADDRESS)) { Ok(m) => m, Err(e) => return e };
        let name = find_attr(msg, 16, IFLA_IFNAME).and_then(|n| {
            let n = &n[..n.iter().position(|&b| b == 0).unwrap_or(n.len())];
            core::str::from_utf8(n).ok().map(String::from)
        }).filter(|n| *n != t.name);
        let master = match find_attr(msg, 16, IFLA_MASTER) { Some(m) if m.len() >= 4 => Some(rd32(m, 0)), Some(_) => return 22, None => None };
        let ns = if let Some(f) = find_attr(msg, 16, IFLA_NET_NS_FD) {
            if f.len() < 4 { return 22; }
            PeerNs::Fd(rd32(f, 0) as i32)
        } else if let Some(p) = find_attr(msg, 16, IFLA_NET_NS_PID) {
            if p.len() < 4 { return 22; }
            PeerNs::Pid(rd32(p, 0))
        } else { PeerNs::Same };
        return (env.apply)(RtOp::SetLink { index: t.index, up, mtu, mac, name, master, ns });
    }
    if let Some(m) = find_attr(msg, 16, IFLA_MTU) {
        if m.len() < 4 || rd32(m, 0) != t.mtu { return 95; }
    }
    if let Some(n) = find_attr(msg, 16, IFLA_IFNAME) {
        if !cstr_eq(n, &t.name) { return 95; }
    }
    if let Some(a) = find_attr(msg, 16, IFLA_ADDRESS) {
        if a != &t.mac[..] { return 95; }
    }
    if change & IFF_UP != 0 {
        let want = flags & IFF_UP != 0;
        if want != t.up {
            if !(t.loopback && (env.lo_set)(want)) { return 95; }
        }
    }
    0
}

/// RTM_NEWADDR: a NIC accepts the address it already carries, lo any more of 127.0.0.0/8 (its stack answers for all of them).
fn new_addr(msg: &[u8], flags: u16, env: &Env) -> i32 {
    if msg.len() < 24 || msg[16] != AF_INET { return 97; } // EAFNOSUPPORT
    let idx = rd32(msg, 20);
    let Some(t) = env.links.iter().find(|l| l.index == idx) else { return 19 };
    if t.tap {
        return match parse_write(msg, RTM_NEWADDR, flags) { Ok(op) => (env.apply)(op), Err(e) => e };
    }
    let a = find_attr(msg, 8, IFA_LOCAL).or_else(|| find_attr(msg, 8, IFA_ADDRESS));
    match (a, t.addr) {
        (Some(a), Some((cur, p))) if a.len() == 4 && a == &cur[..] && msg[17] == p => {
            if flags & NLM_F_EXCL != 0 { 17 } else { 0 } // EEXIST
        }
        // A fresh netns has a DOWN lo without its address; bwrap adds 127.0.0.1/8
        // first and raises the link second. The address appears with IFF_UP.
        (Some(a), None) if t.loopback && a == &[127, 0, 0, 1][..] && msg[17] == 8 => 0,
        (Some(&[127, _, _, _]), _) if t.loopback => match parse_write(msg, RTM_NEWADDR, flags) { Ok(op) => (env.apply)(op), Err(e) => e },
        _ => 95,
    }
}

/// [`handle_request`] with a route lookup for non-dump RTM_GETROUTE.
pub fn handle_request_r(req: &[u8], links: &[Link], pid: u32,
                        route: &dyn Fn([u8; 4]) -> Option<RouteHit>) -> Vec<Vec<u8>> {
    handle_request_env(req, pid, &Env { addrs6: &[], routes6: &[], route6: &|_| None, rules: &|| Vec::new(), links, routes: &[], route, lo_set: &|_| false, neighs: &|| Some(Vec::new()), apply: &|_| 95, admin: true })
}

/// Answer the netlink request(s) in `req` from `env`.
pub fn handle_request_env(req: &[u8], pid: u32, env: &Env) -> Vec<Vec<u8>> {
    let links = env.links;
    let mut out: Vec<Vec<u8>> = Vec::new();
    let mut off = 0usize;
    while off + 16 <= req.len() {
        let len = rd32(req, off) as usize;
        if len < 16 || off + len > req.len() { break; }
        let ty = rd16(req, off + 4);
        let flags = rd16(req, off + 6);
        let seq = rd32(req, off + 8);
        let msg = &req[off..off + len];
        // Linux: ROOT or MATCH alone is a dump, but only for GET requests (RTM_GET* = 2 mod 4);
        // on NEW/DEL the same bits are REPLACE/EXCL and must not read as a dump.
        let dump = flags & NLM_F_DUMP != 0 && ty >= 16 && ty & 3 == 2;
        let fam = if len > 16 { msg[16] } else { AF_UNSPEC };
        let mut ack = flags & NLM_F_ACK != 0 && !dump;
        match ty {
            RTM_GETLINK if dump => {
                // IFLA_MASTER filter: only the links enslaved to that bridge.
                let filt = if len >= 32 { find_attr(msg, 16, IFLA_MASTER).filter(|m| m.len() >= 4).map(|m| rd32(m, 0)) } else { None };
                let msgs = links.iter().filter(|l| filt.map_or(true, |m| l.master == m)).map(|l| link_msg(l, inet6_flags(env.addrs6, l.index), seq, pid)).collect();
                pack(msgs, &mut out);
                out.push(done_msg(seq, pid));
            }
            RTM_GETLINK => match target_link(msg, links) {
                Some(l) => {
                    let mut m = link_msg(l, inet6_flags(env.addrs6, l.index), seq, pid);
                    m[6..8].copy_from_slice(&0u16.to_ne_bytes()); // not multipart
                    out.push(m);
                }
                None => { out.push(error_msg(19, msg, seq, pid)); ack = false; } // ENODEV
            },
            RTM_GETADDR if dump => {
                let want_idx = if len >= 24 { rd32(msg, 20) } else { 0 };
                let mut msgs: Vec<Vec<u8>> = links.iter()
                    .filter(|l| want_idx == 0 || l.index == want_idx)
                    .filter(|_| fam == AF_UNSPEC || fam == AF_INET)
                    .flat_map(|l| l.addrs().map(move |(a, p)| addr_msg(l, a, p, seq, pid)))
                    .collect();
                if fam == AF_UNSPEC || fam == AF_INET6 {
                    for a in env.addrs6.iter().filter(|a| want_idx == 0 || a.index == want_idx) {
                        let name = links.iter().find(|l| l.index == a.index).map_or("", |l| l.name.as_str());
                        msgs.push(addr6_msg(a, name, seq, pid));
                    }
                }
                pack(msgs, &mut out);
                out.push(done_msg(seq, pid));
            }
            RTM_GETROUTE if dump => {
                let mut msgs: Vec<Vec<u8>> = env.routes.iter()
                    .filter(|_| fam == AF_UNSPEC || fam == AF_INET)
                    .map(|r| route_ent_msg(r, seq, pid)).collect();
                if fam == AF_UNSPEC || fam == AF_INET6 {
                    for r in env.routes6 { msgs.push(route6_msg(r, seq, pid, true, None)); }
                }
                pack(msgs, &mut out);
                out.push(done_msg(seq, pid));
            }
            RTM_GETROUTE if fam == AF_INET6 => match req_dst6(msg).and_then(|d| (env.route6)(d).map(|h| (d, h))) {
                Some((d, (oif, gw))) => {
                    let r = R6 { dst: d, plen: 128, gw, oif, metric: 0, proto: RTPROT_KERNEL };
                    out.push(route6_msg(&r, seq, pid, false, Some(d)));
                }
                None => { out.push(error_msg(101, msg, seq, pid)); ack = false; }
            },
            RTM_GETROUTE => match req_dst(msg).and_then(|d| (env.route)(d).map(|h| (d, h))) {
                Some((d, h)) => out.push(route_msg(d, h, links, seq, pid)),
                None => { out.push(error_msg(101, msg, seq, pid)); ack = false; } // ENETUNREACH
            },
            RTM_GETRULE if dump => {
                let own = if fam == AF_INET6 { None } else { Some((env.rules)()) };
                pack(own.map_or(Vec::new(), |r| all_rules(&r).iter().map(|r| rule_msg(r, seq, pid)).collect()), &mut out);
                out.push(done_msg(seq, pid));
            }
            RTM_GETNEIGH => if let Err(e) = get_neigh(msg, dump, env, seq, pid, &mut out) {
                out.push(error_msg(e, msg, seq, pid));
                ack = false;
            },
            RTM_NEWLINK | RTM_SETLINK | RTM_DELLINK | RTM_NEWADDR | RTM_DELADDR | RTM_NEWROUTE | RTM_DELROUTE | RTM_NEWRULE | RTM_DELRULE
                if flags & NLM_F_REQUEST != 0 && !env.admin => {
                out.push(error_msg(1, msg, seq, pid)); ack = false; // EPERM
            }
            RTM_NEWADDR | RTM_DELADDR | RTM_NEWROUTE | RTM_DELROUTE if flags & NLM_F_REQUEST != 0 && fam == AF_INET6 => {
                let e = match parse_write(msg, ty, flags) { Ok(op) => (env.apply)(op), Err(e) => e };
                if e != 0 { out.push(error_msg(e, msg, seq, pid)); ack = false; }
            }
            RTM_DELLINK if flags & NLM_F_REQUEST != 0 => {
                let e = if len < 32 { 22 } else {
                    match target_link(msg, links) { Some(t) if t.veth || t.br.is_some() || t.vlan.is_some() || t.dummy || t.over.is_some() => (env.apply)(RtOp::DelLink { index: t.index }), Some(_) => 95, None => 19 }
                };
                if e != 0 { out.push(error_msg(e, msg, seq, pid)); ack = false; }
            }
            RTM_NEWLINK | RTM_SETLINK if flags & NLM_F_REQUEST != 0 => {
                let e = if len < 32 { 22 } else { new_link(msg, flags, env) };
                if e != 0 { out.push(error_msg(e, msg, seq, pid)); ack = false; }
            }
            RTM_NEWADDR if flags & NLM_F_REQUEST != 0 => {
                let e = new_addr(msg, flags, env);
                if e != 0 { out.push(error_msg(e, msg, seq, pid)); ack = false; }
            }
            RTM_DELADDR if flags & NLM_F_REQUEST != 0 => {
                let e = match parse_write(msg, ty, flags) {
                    Ok(op @ RtOp::DelAddr { index, .. }) if links.iter().any(|l| l.index == index && l.tap) => (env.apply)(op),
                    Ok(op @ RtOp::DelAddr { index, addr, .. }) if addr != [127, 0, 0, 1] && links.iter().any(|l| l.index == index && l.loopback) => (env.apply)(op),
                    Ok(RtOp::DelAddr { index, .. }) if !links.iter().any(|l| l.index == index) => 19,
                    Ok(_) => 95,
                    Err(e) => e,
                };
                if e != 0 { out.push(error_msg(e, msg, seq, pid)); ack = false; }
            }
            RTM_NEWROUTE | RTM_DELROUTE if flags & NLM_F_REQUEST != 0 => {
                let e = match parse_write(msg, ty, flags) { Ok(op) => (env.apply)(op), Err(e) => e };
                if e != 0 { out.push(error_msg(e, msg, seq, pid)); ack = false; }
            }
            RTM_NEWRULE | RTM_DELRULE if flags & NLM_F_REQUEST != 0 => {
                let e = match write_rule(msg, ty, flags) { Ok(op) => (env.apply)(op), Err(e) => e };
                if e != 0 { out.push(error_msg(e, msg, seq, pid)); ack = false; }
            }
            // Control messages (NLMSG_NOOP..DONE) are ignored, as in Linux.
            t if t < 16 => ack = false,
            _ if flags & NLM_F_REQUEST != 0 => { out.push(error_msg(95, msg, seq, pid)); ack = false; } // EOPNOTSUPP
            _ => ack = false,
        }
        if ack { out.push(error_msg(0, msg, seq, pid)); }
        off += (len + 3) & !3;
    }
    out
}

/// A `struct sockaddr_nl` (12 bytes).
pub fn sockaddr_nl(pid: u32, groups: u32) -> [u8; 12] {
    let mut sa = [0u8; 12];
    sa[0..2].copy_from_slice(&(AF_NETLINK as u16).to_ne_bytes());
    sa[4..8].copy_from_slice(&pid.to_ne_bytes());
    sa[8..12].copy_from_slice(&groups.to_ne_bytes());
    sa
}

// ── ioctls on a `struct ifreq` (40 bytes: name[16] + 24-byte union) ──────────

pub const SIOCGIFNAME: u32 = 0x8910;
pub const SIOCGIFCONF: u32 = 0x8912;
pub const SIOCGIFFLAGS: u32 = 0x8913;
pub const SIOCSIFFLAGS: u32 = 0x8914;
pub const SIOCGIFADDR: u32 = 0x8915;
pub const SIOCGIFBRDADDR: u32 = 0x8919;
pub const SIOCGIFNETMASK: u32 = 0x891b;
pub const SIOCGIFMTU: u32 = 0x8921;
pub const SIOCGIFHWADDR: u32 = 0x8927;
pub const SIOCGIFINDEX: u32 = 0x8933;
pub const SIOCETHTOOL: u32 = 0x8946;
pub const SIOCGIWRATE: u32 = 0x8b21;

pub const IFREQ_LEN: usize = 40;

/// True for the ioctls `ifreq_ioctl` / `ifconf` answer (including the ones
/// answered EOPNOTSUPP).
pub fn is_if_ioctl(cmd: u32) -> bool {
    matches!(cmd, SIOCGIFNAME | SIOCGIFCONF | SIOCGIFFLAGS | SIOCSIFFLAGS | 0x8916 | 0x891c | 0x8922 | SIOCGIFADDR | SIOCGIFBRDADDR
        | SIOCGIFNETMASK | SIOCGIFMTU | SIOCGIFHWADDR | SIOCGIFINDEX | SIOCETHTOOL | SIOCGIWRATE)
}

fn sockaddr_in(ifr: &mut [u8; IFREQ_LEN], ip: [u8; 4]) {
    ifr[16..40].fill(0);
    ifr[16..18].copy_from_slice(&(AF_INET as u16).to_ne_bytes());
    ifr[20..24].copy_from_slice(&ip);
}

/// Answer one SIOCGIF* request in place. 0 or a negative errno.
pub fn ifreq_ioctl(cmd: u32, ifr: &mut [u8; IFREQ_LEN], links: &[Link]) -> i32 {
    if cmd == SIOCETHTOOL || cmd == SIOCGIWRATE { return -95; } // EOPNOTSUPP
    let link = if cmd == SIOCGIFNAME {
        let idx = i32::from_ne_bytes([ifr[16], ifr[17], ifr[18], ifr[19]]);
        links.iter().find(|l| l.index as i32 == idx)
    } else {
        let n = ifr[..16].iter().position(|&b| b == 0).unwrap_or(16);
        links.iter().find(|l| l.name.as_bytes() == &ifr[..n])
    };
    let Some(l) = link else { return -19 }; // ENODEV
    match cmd {
        SIOCGIFNAME => {
            ifr[..16].fill(0);
            let nb = l.name.as_bytes();
            let n = nb.len().min(15);
            ifr[..n].copy_from_slice(&nb[..n]);
        }
        SIOCGIFINDEX => {
            ifr[16..40].fill(0);
            ifr[16..20].copy_from_slice(&(l.index as i32).to_ne_bytes());
        }
        SIOCGIFFLAGS => {
            ifr[16..40].fill(0);
            ifr[16..18].copy_from_slice(&((l.flags() & 0xffff) as u16).to_ne_bytes());
        }
        SIOCGIFMTU => {
            ifr[16..40].fill(0);
            ifr[16..20].copy_from_slice(&(l.mtu as i32).to_ne_bytes());
        }
        SIOCGIFHWADDR => {
            ifr[16..40].fill(0);
            ifr[16..18].copy_from_slice(&l.arphrd().to_ne_bytes());
            ifr[18..24].copy_from_slice(&l.mac);
        }
        SIOCGIFADDR => match l.addr {
            Some((a, _)) => sockaddr_in(ifr, a),
            None => return -99, // EADDRNOTAVAIL
        },
        SIOCGIFNETMASK => match l.addr {
            Some((_, p)) => sockaddr_in(ifr, mask(p)),
            None => return -99,
        },
        SIOCGIFBRDADDR => match l.broadcast() {
            Some(b) => sockaddr_in(ifr, b),
            None => return -99,
        },
        _ => return -25,
    }
    0
}

/// SIOCGIFCONF: one `ifreq` (name + AF_INET address) per configured IPv4
/// address, the link's first address and then its further ones under the same
/// name (as Linux lists unlabelled addresses), at most `cap` bytes' worth
/// (whole entries only).
pub fn ifconf(links: &[Link], cap: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for l in links {
        let first = l.addr.into_iter().map(|(a, _)| a);
        for a in first.chain(l.more.iter().map(|&(a, _)| a)) {
            if out.len() + IFREQ_LEN > cap { return out; }
            let mut ifr = [0u8; IFREQ_LEN];
            let nb = l.name.as_bytes();
            let n = nb.len().min(15);
            ifr[..n].copy_from_slice(&nb[..n]);
            sockaddr_in(&mut ifr, a);
            out.extend_from_slice(&ifr);
        }
    }
    out
}

/// The interface table, as `/proc/net/dev` sees it: lo, then every netif
/// (`ifindex = id + 2`).
#[cfg(not(test))]
pub fn route_lookup(d: [u8; 4]) -> Option<RouteHit> {
    use smoltcp::wire::{IpAddress, Ipv4Address};
    if let Some(h) = super::iface::policy(0, [0; 4], d, None) { return h.map(|h| (super::vif::ifindex(h.sid), h.gw)); }
    let sid = super::iface::route_select(0, IpAddress::Ipv4(Ipv4Address::from_bytes(&d)))?;
    if sid >= super::iface::FIRST_DYN {
        return Some((super::vif::ifindex(sid), super::vif::main_look(0, d, sid).and_then(|(_, h)| h.gw)));
    }
    let gw = super::iface::snapshot().into_iter().find(|s| s.id as u32 + 1 == sid as u32)
        .and_then(|s| match (s.addr, s.gateway) {
            (Some((a, p)), Some(g)) if !super::iface::IfCfg { addr: a, prefix: p, gateway: None }.on_link(d) => Some(g),
            _ => None,
        });
    Some((sid as u32 + 1, gw))
}

/// The links `ns` sees. The initial namespace has `lo` and every NIC; any
/// other has only its own `lo`, whose admin state is recorded by
/// `RTM_NEWLINK` (no stack behind it yet).
#[cfg(not(test))]
pub fn current_links(ns: u16) -> Vec<Link> {
    let mut v = Vec::new();
    if ns != 0 {
        let up = sched::ns::lo_admin_up(ns);
        v.push(Link {
            index: 1, name: String::from("lo"), mac: [0; 6], mtu: 65536,
            up, running: up, oper: if up { 0 } else { 2 }, tap: false, veth: false, peer: 0, master: 0, br: None, vlan: None, dummy: false, over: None, loopback: true,
            addr: if up { Some(([127, 0, 0, 1], 8)) } else { None }, more: super::vif::lo_more(ns),
        });
        v.extend(super::tunbe::links(ns));
        return v;
    }
    v.push(Link {
        index: 1, name: String::from("lo"), mac: [0; 6], mtu: 65536,
        up: true, running: true, oper: 0, tap: false, veth: false, peer: 0, master: 0, br: None, vlan: None, dummy: false, over: None, loopback: true, addr: Some(([127, 0, 0, 1], 8)), more: super::vif::lo_more(ns),
    });
    for s in super::iface::snapshot() {
        v.push(Link {
            index: s.id as u32 + 2,
            name: s.name.clone(),
            mac: s.mac.unwrap_or([0; 6]),
            mtu: 1500,
            up: s.admin_up,
            running: s.carrier && s.admin_up, oper: if s.carrier && s.admin_up { 6 } else { 2 },
            tap: false, veth: false, peer: 0, master: 0, br: None, vlan: None, dummy: false, over: None, loopback: false,
            addr: if s.admin_up { s.addr } else { None }, more: Vec::new(),
        });
    }
    v.extend(super::tunbe::links(0));
    v
}

/// The main routing table `ns` exports: per configured NIC its connected
/// route and, when set, the default route. Other namespaces have none.
#[cfg(not(test))]
pub fn current_routes(ns: u16) -> Vec<RouteEnt> {
    let mut v = Vec::new();
    if ns != 0 { return super::tunbe::routes(ns); }
    for s in super::iface::snapshot() {
        let Some((a, p)) = s.addr else { continue };
        if !s.admin_up { continue; }
        let m = mask(p);
        let net = [a[0] & m[0], a[1] & m[1], a[2] & m[2], a[3] & m[3]];
        let oif = s.id as u32 + 2;
        v.push(RouteEnt { dst: net, prefix: p, gw: None, oif, prefsrc: Some(a), table: rules::TABLE_MAIN });
        if let Some(g) = s.gateway {
            v.push(RouteEnt { dst: [0; 4], prefix: 0, gw: Some(g), oif, prefsrc: None, table: rules::TABLE_MAIN });
        }
    }
    v.extend(super::tunbe::routes(0));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn links() -> Vec<Link> {
        alloc::vec![
            Link { index: 1, name: "lo".into(), mac: [0; 6], mtu: 65536, up: true, running: true, oper: 6,
                   tap: false, veth: false, peer: 0, master: 0, br: None, vlan: None, dummy: false, over: None, loopback: true, addr: Some(([127, 0, 0, 1], 8)), more: Vec::new() },
            Link { index: 2, name: "eth0".into(), mac: [0x52, 0x54, 0, 0x12, 0x34, 0x56], mtu: 1500,
                   up: true, running: true, oper: 6, tap: false, veth: false, peer: 0, master: 0, br: None, vlan: None, dummy: false, over: None, loopback: false, addr: Some(([10, 0, 2, 15], 24)), more: Vec::new() },
            Link { index: 3, name: "wifi0".into(), mac: [2; 6], mtu: 1500, up: true, running: false, oper: 2,
                   tap: false, veth: false, peer: 0, master: 0, br: None, vlan: None, dummy: false, over: None, loopback: false, addr: None, more: Vec::new() },
        ]
    }

    fn req(ty: u16, flags: u16, seq: u32) -> Vec<u8> {
        let mut v = Vec::new();
        put32(&mut v, 20);
        put16(&mut v, ty);
        put16(&mut v, flags);
        put32(&mut v, seq);
        put32(&mut v, 0);
        v.extend_from_slice(&[0, 0, 0, 0]);
        v
    }

    /// Split a datagram into (type, payload) pairs, checking lengths.
    fn split(d: &[u8]) -> Vec<(u16, Vec<u8>)> {
        let mut o = 0;
        let mut r = Vec::new();
        while o < d.len() {
            let l = rd32(d, o) as usize;
            assert!(l >= 16 && o + l <= d.len() && l % 4 == 0);
            r.push((rd16(d, o + 4), d[o + 16..o + l].to_vec()));
            o += l;
        }
        r
    }

    fn attrs(p: &[u8]) -> Vec<(u16, Vec<u8>)> {
        let mut o = 0;
        let mut r = Vec::new();
        while o + 4 <= p.len() {
            let l = rd16(p, o) as usize;
            r.push((rd16(p, o + 2), p[o + 4..o + l].to_vec()));
            o += (l + 3) & !3;
        }
        r
    }

    #[test]
    fn getaddr_dump() {
        let out = handle_request(&req(RTM_GETADDR, 0x301, 7), &links(), 42);
        assert_eq!(out.len(), 2);
        let m = split(&out[0]);
        assert_eq!(m.len(), 2); // lo + eth0; wifi0 has no address
        assert_eq!(m[1].0, RTM_NEWADDR);
        assert_eq!(&m[1].1[..8], &[2, 24, 0x80, 0, 2, 0, 0, 0]);
        let a = attrs(&m[1].1[8..]);
        assert_eq!(a[0], (IFA_ADDRESS, alloc::vec![10, 0, 2, 15]));
        assert_eq!(a[1], (IFA_LOCAL, alloc::vec![10, 0, 2, 15]));
        assert_eq!(a[2], (IFA_LABEL, b"eth0\0".to_vec()));
        assert_eq!(a[3], (IFA_BROADCAST, alloc::vec![10, 0, 2, 255]));
        assert_eq!(m[0].1[3], RT_SCOPE_HOST);
        let d = split(&out[1]);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].0, NLMSG_DONE);
        assert_eq!(rd32(&out[1], 8), 7); // seq echoed
        assert_eq!(rd32(&out[1], 12), 42); // pid
    }

    #[test]
    fn getlink_dump() {
        let out = handle_request(&req(RTM_GETLINK, 0x301, 1), &links(), 1);
        let m = split(&out[0]);
        assert_eq!(m.len(), 3);
        let eth = &m[1].1;
        assert_eq!(rd16(eth, 2), ARPHRD_ETHER);
        assert_eq!(rd32(eth, 4), 2);
        let fl = rd32(eth, 8);
        assert!(fl & IFF_UP != 0 && fl & IFF_RUNNING != 0 && fl & IFF_BROADCAST != 0 && fl & IFF_LOOPBACK == 0);
        let a = attrs(&eth[16..]);
        assert_eq!(a[0], (IFLA_IFNAME, b"eth0\0".to_vec()));
        assert_eq!(a[1].0, IFLA_ADDRESS);
        assert_eq!(a[3], (IFLA_MTU, 1500u32.to_ne_bytes().to_vec()));
        assert_eq!(a[4], (IFLA_OPERSTATE, alloc::vec![6]));
        assert_eq!(rd32(&m[0].1, 8) & IFF_LOOPBACK, IFF_LOOPBACK);
        assert_eq!(rd16(&m[0].1, 2), ARPHRD_LOOPBACK);
        // wifi0: no carrier
        assert_eq!(rd32(&m[2].1, 8) & IFF_RUNNING, 0);
    }

    fn route_req(dst: [u8; 4]) -> Vec<u8> {
        let mut v = Vec::new();
        put32(&mut v, 0);
        put16(&mut v, RTM_GETROUTE);
        put16(&mut v, 1);
        put32(&mut v, 11);
        put32(&mut v, 0);
        v.extend_from_slice(&[AF_INET, 32, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        attr(&mut v, RTA_DST, &dst);
        let l = v.len() as u32;
        v[0..4].copy_from_slice(&l.to_ne_bytes());
        v
    }

    #[test]
    fn getaddr_root_request_flags_is_a_dump() {
        let out = handle_request(&req(RTM_GETADDR, 0x101, 3), &links(), 4);
        assert_eq!(split(&out[0])[0].0, RTM_NEWADDR);
    }

    #[test]
    fn getroute_single_reply_and_neigh_done() {
        let hit = |d: [u8; 4]| if d[0] == 8 { Some((2u32, Some([192, 168, 2, 1]))) } else { None };
        let out = handle_request_r(&route_req([8, 8, 8, 8]), &links(), 42, &hit);
        assert_eq!(out.len(), 1);
        let m = split(&out[0]);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].0, RTM_NEWROUTE);
        assert_eq!(rd16(&out[0], 6), 0);
        assert_eq!(rd32(&out[0], 8), 11);
        assert_eq!(rd32(&out[0], 12), 42);
        let a = attrs(&m[0].1[12..]);
        let get = |t| a.iter().find(|x| x.0 == t).map(|x| x.1.clone());
        assert_eq!(get(RTA_OIF).unwrap(), 2u32.to_ne_bytes());
        assert_eq!(get(RTA_GATEWAY).unwrap(), vec![192, 168, 2, 1]);
        assert_eq!(get(RTA_DST).unwrap(), vec![8, 8, 8, 8]);
        assert!(get(RTA_PREFSRC).is_some() && get(RTA_TABLE).is_some());
        let e = handle_request_r(&route_req([9, 9, 9, 9]), &links(), 42, &hit);
        let m = split(&e[0]);
        assert_eq!(m[0].0, NLMSG_ERROR);
        assert_eq!(i32::from_ne_bytes(m[0].1[..4].try_into().unwrap()), -101);
        let n = handle_request(&req(RTM_GETNEIGH, 0x301, 5), &links(), 1);
        assert_eq!(split(&n[0])[0].0, NLMSG_DONE);
    }

    #[test]
    fn unknown_request_is_error() {
        let out = handle_request(&req(60, 1, 9), &links(), 5);
        assert_eq!(out.len(), 1);
        let m = split(&out[0]);
        assert_eq!(m[0].0, NLMSG_ERROR);
        assert_eq!(i32::from_ne_bytes(m[0].1[..4].try_into().unwrap()), -95);
        assert_eq!(rd32(&m[0].1, 4 + 8), 9); // echoed request seq
    }

    #[test]
    fn dummy_and_vlan() {
        let ask = |kind: &str, low: Option<u32>, data: &[(u16, &[u8])]| {
            let mut v = Vec::new();
            let s = begin_msg(&mut v, RTM_NEWLINK, NLM_F_REQUEST | NLM_F_CREATE, 1, 0);
            v.extend_from_slice(&[0; 16]);
            attr_str(&mut v, IFLA_IFNAME, "x0");
            if let Some(l) = low { attr(&mut v, IFLA_LINK, &l.to_ne_bytes()); }
            let (mut li, mut d) = (Vec::new(), Vec::new());
            attr_str(&mut li, IFLA_INFO_KIND, kind);
            for (t, b) in data { attr(&mut d, *t, b); }
            if !data.is_empty() { attr(&mut li, IFLA_INFO_DATA | NLA_F_NESTED, &d); }
            attr(&mut v, IFLA_LINKINFO, &li);
            end_msg(&mut v, s);
            let got = core::cell::RefCell::new(None);
            let e = create_link(&v, NLM_F_REQUEST | NLM_F_CREATE, &Env { links: &links(), addrs6: &[], routes6: &[], route6: &|_| None, rules: &|| Vec::new(), routes: &[], route: &|_| None, admin: true,
                apply: &|op| { *got.borrow_mut() = Some(op); 0 }, lo_set: &|_| false, neighs: &|| None }).unwrap();
            (e, got.into_inner().map(|op| match op { RtOp::NewPlain { what, .. } => what, _ => panic!() }))
        };
        let id = |n: u16| n.to_ne_bytes();
        assert_eq!(ask("dummy", None, &[]), (0, Some(Plain::Dummy)));
        assert_eq!(ask("vlan", Some(2), &[(IFLA_VLAN_ID, &id(10))]), (0, Some(Plain::Vlan(2, 10))));
        assert_eq!(ask("vlan", Some(2), &[(IFLA_VLAN_ID, &id(4095))]), (34, None));
        assert_eq!(ask("vlan", Some(2), &[]), (22, None));
        assert_eq!(ask("vlan", None, &[(IFLA_VLAN_ID, &id(1))]), (22, None));
        assert_eq!(ask("vlan", Some(1), &[(IFLA_VLAN_ID, &id(1))]), (95, None));
        assert_eq!(ask("vlan", Some(2), &[(IFLA_VLAN_PROTOCOL, &[0x88, 0xa8]), (IFLA_VLAN_ID, &id(1))]), (93, None));
        let n4 = |n: u32| n.to_ne_bytes();
        assert_eq!(ask("macvlan", Some(2), &[]), (0, Some(Plain::Macvlan(2, 2))));
        assert_eq!(ask("macvlan", Some(2), &[(IFLA_MACVLAN_MODE, &n4(4))]), (0, Some(Plain::Macvlan(2, 4))));
        for (low, mode, e) in [(Some(2), 8, 95), (Some(2), 3, 22), (None, 4, 22), (Some(1), 4, 95)] {
            assert_eq!(ask("macvlan", low, &[(IFLA_MACVLAN_MODE, &n4(mode))]), (e, None));
        }
        let x = VxOpts { vni: 42, remote: Some([10, 0, 0, 2]), local: None, ttl: 0, learning: true, port: 4789 };
        let (vni, to, port) = ((IFLA_VXLAN_ID, &n4(42)[..]), (IFLA_VXLAN_GROUP, &[10, 0, 0, 2][..]), (IFLA_VXLAN_PORT, &[0x12, 0xb5][..]));
        assert_eq!(ask("vxlan", None, &[vni, to, port]), (0, Some(Plain::Vxlan(0, x))));
        assert_eq!(ask("vxlan", None, &[vni, (IFLA_VXLAN_LINK, &n4(2)), port, (IFLA_VXLAN_LEARNING, &[0]), (IFLA_VXLAN_TTL, &[9])]),
                   (0, Some(Plain::Vxlan(2, VxOpts { remote: None, learning: false, ttl: 9, ..x }))));
        assert_eq!(ask("vxlan", None, &[vni, to]).1, Some(Plain::Vxlan(0, VxOpts { port: 8472, ..x })));
        for (d, e) in [(&[to][..], 22), (&[vni], 95), (&[(IFLA_VXLAN_ID, &n4(1 << 24)), to], 34), (&[vni, (IFLA_VXLAN_GROUP, &[239, 0, 0, 1])], 95),
                       (&[vni, to, (IFLA_VXLAN_PORT, &[0, 0])], 22), (&[vni, to, (IFLA_VXLAN_LOCAL6, &[1; 16])], 95), (&[vni, to, (IFLA_VXLAN_COLLECT_METADATA, &[1])], 95)] {
            assert_eq!(ask("vxlan", None, d), (e, None));
        }
        // An option that is off or the default is no matter; one that would do nothing is refused.
        for (t, b, e) in [(8, &n4(300)[..], 0), (8, &n4(9), 95), (6, &[0], 0), (6, &[4], 95), (9, &n4(10), 95), (18, &[1], 0), (23, &[], 95), (27, &[], 95)] {
            assert_eq!(ask("vxlan", None, &[vni, to, (t, b)]).0, e, "option {t}");
        }
        assert_eq!(ask("macvlan", Some(2), &[(IFLA_MACVLAN_FLAGS, &[0, 0])]).0, 0);
        assert_eq!(ask("macvlan", Some(2), &[(IFLA_MACVLAN_FLAGS, &[1, 0])]).0, 95);
        let told = |o| {
            let m = split(&link_msg(&Link { tap: true, over: Some(o), peer: 2, ..links()[1].clone() }, 0, 1, 0))[0].1.clone();
            let a = attrs(&m[16..]);
            let li = attrs(&a.iter().find(|x| x.0 == IFLA_LINKINFO).unwrap().1);
            (li[0].1.clone(), attrs(&li[1].1), a.iter().any(|x| x.0 == IFLA_LINK))
        };
        let (kind, d, link) = told(Over::Macvlan(4));
        assert_eq!((&kind[..], &d[0], link), (&b"macvlan\0"[..], &(IFLA_MACVLAN_MODE, n4(4).to_vec()), true));
        let (kind, d, link) = told(Over::Vxlan(x));
        assert_eq!((&kind[..], link), (&b"vxlan\0"[..], false));
        for e in [(IFLA_VXLAN_ID, n4(42).to_vec()), (IFLA_VXLAN_GROUP, alloc::vec![10, 0, 0, 2]), (IFLA_VXLAN_LINK, n4(2).to_vec()), (IFLA_VXLAN_PORT, alloc::vec![0x12, 0xb5])] {
            assert!(d.contains(&e));
        }
        let l = Link { tap: true, vlan: Some(10), peer: 2, ..links()[1].clone() };
        let m = &split(&link_msg(&l, 0, 1, 0))[0].1;
        let a = attrs(&m[16..]);
        assert!(a.iter().any(|x| x.0 == IFLA_LINK && x.1 == [2, 0, 0, 0]));
        let li = attrs(&a.iter().find(|x| x.0 == IFLA_LINKINFO).unwrap().1);
        assert_eq!(li[0].1, b"vlan\0");
        assert_eq!(attrs(&li[1].1), [(IFLA_VLAN_PROTOCOL, alloc::vec![0x81, 0]), (IFLA_VLAN_ID, alloc::vec![10, 0])]);
        assert_eq!(Link { dummy: true, ..l }.flags() & (IFF_NOARP | IFF_MULTICAST), IFF_NOARP);
    }

    #[test]
    fn options_of_a_link_stay() {
        let set = |over, with: bool| {
            let mut v = Vec::new();
            let s = begin_msg(&mut v, RTM_NEWLINK, NLM_F_REQUEST, 1, 0);
            v.extend_from_slice(&[0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            let (mut li, mut d) = (Vec::new(), Vec::new());
            attr_str(&mut li, IFLA_INFO_KIND, "macvlan");
            attr(&mut d, IFLA_MACVLAN_MODE, &1u32.to_ne_bytes());
            if with { attr(&mut li, IFLA_INFO_DATA | NLA_F_NESTED, &d); }
            attr(&mut v, IFLA_LINKINFO, &li);
            end_msg(&mut v, s);
            let mut ls = links();
            (ls[1].tap, ls[1].over) = (true, over);
            new_link(&v, NLM_F_REQUEST, &Env { links: &ls, addrs6: &[], routes6: &[], route6: &|_| None, rules: &|| Vec::new(), routes: &[], route: &|_| None, admin: true,
                apply: &|_| 0, lo_set: &|_| false, neighs: &|| None })
        };
        assert_eq!((set(Some(Over::Macvlan(4)), true), set(Some(Over::Macvlan(4)), false), set(None, true)), (95, 0, 0));
    }

    #[test]
    fn many_links_split_datagrams() {
        let mut ls = Vec::new();
        for i in 0..100 {
            ls.push(Link { index: i + 1, name: alloc::format!("eth{}", i), mac: [1; 6], mtu: 1500,
                           up: true, running: true, oper: 6, tap: false, veth: false, peer: 0, master: 0, br: None, vlan: None, dummy: false, over: None, loopback: false, addr: Some(([10, 0, 0, 1], 24)), more: Vec::new() });
        }
        let out = handle_request(&req(RTM_GETLINK, 0x301, 1), &ls, 1);
        assert!(out.len() > 2);
        assert!(out.iter().all(|d| d.len() <= MAX_DGRAM + 128));
        let total: usize = out.iter().map(|d| split(d).len()).sum();
        assert_eq!(total, 101);
    }

    #[test]
    fn ioctls() {
        let ls = links();
        let mut ifr = [0u8; IFREQ_LEN];
        ifr[..4].copy_from_slice(b"eth0");
        assert_eq!(ifreq_ioctl(SIOCGIFADDR, &mut ifr, &ls), 0);
        assert_eq!(&ifr[20..24], &[10, 0, 2, 15]);
        assert_eq!(ifreq_ioctl(SIOCGIFNETMASK, &mut ifr, &ls), 0);
        assert_eq!(&ifr[20..24], &[255, 255, 255, 0]);
        assert_eq!(ifreq_ioctl(SIOCGIFINDEX, &mut ifr, &ls), 0);
        assert_eq!(rd32(&ifr, 16), 2);
        assert_eq!(ifreq_ioctl(SIOCGIFFLAGS, &mut ifr, &ls), 0);
        assert!(rd16(&ifr, 16) as u32 & IFF_UP != 0);
        assert_eq!(ifreq_ioctl(SIOCGIFMTU, &mut ifr, &ls), 0);
        assert_eq!(rd32(&ifr, 16), 1500);
        assert_eq!(ifreq_ioctl(SIOCGIFHWADDR, &mut ifr, &ls), 0);
        assert_eq!(&ifr[18..24], &[0x52, 0x54, 0, 0x12, 0x34, 0x56]);
        let mut ifr2 = [0u8; IFREQ_LEN];
        ifr2[16] = 3;
        assert_eq!(ifreq_ioctl(SIOCGIFNAME, &mut ifr2, &ls), 0);
        assert_eq!(&ifr2[..6], b"wifi0\0");
        ifr2[..5].copy_from_slice(b"nope0");
        assert_eq!(ifreq_ioctl(SIOCGIFFLAGS, &mut ifr2, &ls), -19);
        assert_eq!(ifreq_ioctl(SIOCETHTOOL, &mut ifr2, &ls), -95);
        let c = ifconf(&ls, 4096);
        assert_eq!(c.len(), 2 * IFREQ_LEN);
        assert_eq!(&c[..3], b"lo\0");
        assert_eq!(ifconf(&ls, 40).len(), 40);
        // A second address of a link is listed under its name too.
        let mut ls2 = links();
        ls2[1].more.push(([10, 0, 3, 15], 24));
        let c = ifconf(&ls2, 4096);
        assert_eq!(c.len(), 3 * IFREQ_LEN);
        assert_eq!(&c[2 * IFREQ_LEN..2 * IFREQ_LEN + 5], b"eth0\0");
        assert_eq!(&c[2 * IFREQ_LEN + 20..2 * IFREQ_LEN + 24], &[10, 0, 3, 15]);
    }
    fn ifinfo_req(ty: u16, flags: u16, index: u32, ifflags: u32, change: u32) -> Vec<u8> {
        let mut v = Vec::new();
        put32(&mut v, 32);
        put16(&mut v, ty);
        put16(&mut v, flags);
        put32(&mut v, 7);
        put32(&mut v, 0);
        v.extend_from_slice(&[0, 0, 0, 0]);
        put32(&mut v, index);
        put32(&mut v, ifflags);
        put32(&mut v, change);
        v
    }

    fn neighs() -> Vec<Neigh> {
        let mut six = [0; 16];
        (six[0], six[15]) = (0xfd, 1);
        let mut four = [0; 16];
        four[..4].copy_from_slice(&[10, 0, 2, 2]);
        alloc::vec![Neigh { index: 2, v6: false, addr: four, mac: Some([2; 6]), fresh: true }, Neigh { index: 3, v6: false, addr: four, mac: None, fresh: false },
                    Neigh { index: 2, v6: true, addr: six, mac: Some([4; 6]), fresh: false }]
    }

    #[test]
    fn neighbours_are_listed() {
        let ask = |flags: u16, fam: u8, index: u32, dst: &[u8]| {
            let mut v = Vec::new();
            let s = begin_msg(&mut v, RTM_GETNEIGH, flags, 5, 0);
            v.extend_from_slice(&[fam, 0, 0, 0]);
            put32(&mut v, index);
            put32(&mut v, 0);
            if !dst.is_empty() { attr(&mut v, NDA_DST, dst); }
            end_msg(&mut v, s);
            run(&v, &links(), &[], false)
        };
        let all = ask(0x301, AF_UNSPEC, 0, &[]);
        assert_eq!(all.iter().map(|m| m.0).collect::<Vec<_>>(), [RTM_NEWNEIGH, RTM_NEWNEIGH, RTM_NEWNEIGH, NLMSG_DONE]);
        // Family, interface, state; the address and the MAC.
        assert_eq!(all[0].1, [&[AF_INET, 0, 0, 0, 2, 0, 0, 0, 2, 0, 0, 1, 8, 0, 1, 0, 10, 0, 2, 2, 10, 0, 2, 0][..], &[2; 6], &[0, 0]].concat());
        assert_eq!((all[1].1[8], all[1].1.len(), all[2].1[8], all[2].1.len()), (1, 20, 4, 12 + 20 + 12));
        assert_eq!((ask(0x301, AF_INET6, 0, &[]).len(), ask(0x301, AF_INET, 2, &[]).len(), ask(0x301, 7, 0, &[]).len()), (2, 2, 1));
        assert_eq!(ask(1, AF_INET, 2, &[10, 0, 2, 2])[0].0, RTM_NEWNEIGH);
        for (index, dst, e) in [(2, &[10, 0, 2, 9][..], 2), (9, &[10, 0, 2, 2], 19), (2, &[], 22), (2, &[10], 22), (0, &[10, 0, 2, 2], 22)] {
            let m = ask(1, AF_INET, index, dst);
            assert_eq!((m[0].0, rd32(&m[0].1, 0) as i32), (NLMSG_ERROR, -e));
        }
    }

    fn run(req: &[u8], ls: &[Link], routes: &[RouteEnt], lo: bool) -> Vec<(u16, Vec<u8>)> {
        let env = Env { addrs6: &[], routes6: &[], route6: &|_| None, rules: &|| Vec::new(), links: ls, routes, route: &|_| None, lo_set: &|_| lo, neighs: &|| Some(neighs()), apply: &|_| 95, admin: true };
        split(&handle_request_env(req, 1, &env).concat())
    }

    #[test]
    fn policy_rules_and_tables() {
        let req = |ty, flags, head: &[u8], attrs: &[(u16, &[u8])]| {
            let mut v = Vec::new();
            let s = begin_msg(&mut v, ty, flags | NLM_F_REQUEST, 1, 0);
            v.extend_from_slice(head);
            for (t, b) in attrs { attr(&mut v, *t, b); }
            end_msg(&mut v, s);
            v
        };
        let n = |x: u32| x.to_ne_bytes();
        // ip rule add from 10.1.2.0/24 iif br0 lookup 1000 pref 9
        let head = |act, flags: u32| [&[AF_INET, 0, 24, 0, 252, 0, 0, act][..], &n(flags)].concat();
        let attrs: [(u16, &[u8]); 4] = [(FRA_SRC, &[10, 1, 2, 3]), (FRA_IIFNAME, b"br0\0"), (FRA_TABLE, &n(1000)), (FRA_PRIORITY, &n(9))];
        let rule = Rule { from: ([10, 1, 2, 0], 24), iif: rules::name(b"br0"), table: 1000, ..Rule::ANY };
        assert_eq!(write_rule(&req(RTM_NEWRULE, NLM_F_EXCL, &head(1, 0), &attrs), RTM_NEWRULE, NLM_F_EXCL), Ok(RtOp::NewRule { rule, prio: Some(9), excl: true }));
        assert_eq!(write_rule(&req(RTM_NEWRULE, 0, &head(6, FIB_RULE_INVERT), &attrs[..1]), RTM_NEWRULE, 0),
                   Ok(RtOp::NewRule { rule: Rule { invert: true, action: Action::Blackhole, iif: [0; 16], table: 252, ..rule }, prio: None, excl: false }));
        let sel = Sel { prio: Some(9), ..Sel::default() };
        assert_eq!(write_rule(&req(RTM_DELRULE, 0, &[AF_INET, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], &attrs[3..]), RTM_DELRULE, 0), Ok(RtOp::DelRule(sel)));
        // A mark, a port, goto, IPv6, the local table, a cut off attribute.
        let e = |head: &[u8], attrs: &[(u16, &[u8])]| write_rule(&req(RTM_NEWRULE, 0, head, attrs), RTM_NEWRULE, 0).unwrap_err();
        assert_eq!((e(&head(1, 0), &[(10, &n(1))]), e(&head(1, 0), &[(24, &n(1))]), e(&head(2, 0), &attrs)), (95, 95, 95));
        assert_eq!((e(&[AF_INET6, 0, 0, 0, 100, 0, 0, 1, 0, 0, 0, 0], &[]), e(&head(1, 0), &[(FRA_SRC, &[10, 1, 2, 3]), (FRA_TABLE, &n(255))])), (95, 95));
        assert_eq!((e(&head(1, 0), &[]), e(&head(1, 0), &[(FRA_SRC, &[10])]), e(&[AF_INET; 3], &[])), (22, 22, 22));

        // The dump: the fixed ones around it, and what it says is read back as the same rule.
        let own = [Rule { prio: 9, suppress: Some(0), proto: 3, ..rule }];
        let env = Env { addrs6: &[], routes6: &[], route6: &|_| None, rules: &|| own.to_vec(), links: &[], routes: &[], route: &|_| None, lo_set: &|_| false,
                        neighs: &|| None, apply: &|_| 7, admin: false };
        let out = handle_request_env(&req(RTM_GETRULE, NLM_F_DUMP, &[AF_INET, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], &[]), 5, &env).concat();
        let (mut o, mut got) = (0, Vec::new());
        while rd16(&out, o + 4) == RTM_NEWRULE {
            let l = rd32(&out, o) as usize;
            let RtOp::NewRule { mut rule, prio, .. } = write_rule(&[&out[o..o + 20], &[0], &out[o + 21..o + l]].concat(), RTM_NEWRULE, 0)
                .unwrap_or(RtOp::NewRule { rule: Rule { table: rules::TABLE_LOCAL, ..Rule::ANY }, prio: Some(0), excl: false }) else { panic!() };
            rule.prio = prio.unwrap();
            got.push(rule);
            o += l;
        }
        assert_eq!(rd16(&out, o + 4), NLMSG_DONE);
        assert_eq!(got.iter().map(|r| (r.prio, r.table)).collect::<Vec<_>>(), [(0, 255), (9, 1000), (32766, 254), (32767, 253)]);
        assert_eq!(got[1], own[0]);
        // Writing needs the capability, and gets the answer of the table.
        let add = req(RTM_NEWRULE, 0, &head(1, 0), &attrs);
        let errno = |admin| i32::from_ne_bytes(handle_request_env(&add, 5, &Env { admin, ..env })[0][16..20].try_into().unwrap());
        assert_eq!((errno(false), errno(true)), (-1, -7));

        // A route of another table: parsed with it, dumped with it.
        let r = req(RTM_NEWROUTE, 0, &[AF_INET, 0, 0, 0, 252, 3, 0, RTN_UNICAST, 0, 0, 0, 0], &[(RTA_TABLE, &n(1000)), (RTA_GATEWAY, &[10, 0, 2, 2]), (RTA_OIF, &n(2))]);
        assert!(matches!(parse_write(&r, RTM_NEWROUTE, 0), Ok(RtOp::AddRoute { table: 1000, gw: Some([10, 0, 2, 2]), .. })));
        let m = route_ent_msg(&RouteEnt { dst: [0; 4], prefix: 0, gw: None, oif: 2, prefsrc: None, table: 1000 }, 1, 0);
        assert_eq!((m[20], find_attr(&m, 12, RTA_TABLE).map(|b| rd32(b, 0))), (252, Some(1000)));
    }

    #[test]
    fn route_dump_lists_connected_and_default() {
        let routes = alloc::vec![
            RouteEnt { dst: [10, 0, 2, 0], prefix: 24, gw: None, oif: 2, prefsrc: Some([10, 0, 2, 15]), table: rules::TABLE_MAIN },
            RouteEnt { dst: [0; 4], prefix: 0, gw: Some([10, 0, 2, 2]), oif: 2, prefsrc: None, table: rules::TABLE_MAIN },
        ];
        let m = run(&req(RTM_GETROUTE, NLM_F_REQUEST | NLM_F_DUMP, 1), &links(), &routes, false);
        assert_eq!(m.len(), 3);
        assert_eq!(m[0].0, RTM_NEWROUTE);
        assert_eq!(m[2].0, NLMSG_DONE);
        assert_eq!(m[1].1[1], 0); // default: dst_len 0
        assert_eq!(&attrs(&m[1].1[12..]).iter().find(|a| a.0 == RTA_GATEWAY).unwrap().1[..], &[10, 0, 2, 2]);
        // AF_INET6 dump: DONE only
        let mut r6 = req(RTM_GETROUTE, NLM_F_REQUEST | NLM_F_DUMP, 1);
        r6[16] = AF_INET6;
        assert_eq!(run(&r6, &links(), &routes, false).len(), 1);
    }

    #[test]
    fn getlink_by_index_and_ack() {
        let ls = links();
        let m = run(&ifinfo_req(RTM_GETLINK, NLM_F_REQUEST | NLM_F_ACK, 3, 0, 0), &ls, &[], false);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].0, RTM_NEWLINK);
        assert_eq!(rd32(&m[0].1, 4), 3);
        assert_eq!(m[1].0, NLMSG_ERROR);
        assert_eq!(rd32(&m[1].1, 0), 0);
        let m = run(&ifinfo_req(RTM_GETLINK, NLM_F_REQUEST, 9, 0, 0), &ls, &[], false);
        assert_eq!((m.len(), m[0].0, rd32(&m[0].1, 0) as i32), (1, NLMSG_ERROR, -19));
    }

    #[test]
    fn newlink_lo_up_acked_only_when_allowed() {
        let mut ls = links();
        ls[0].up = false;
        let up = ifinfo_req(RTM_NEWLINK, NLM_F_REQUEST | NLM_F_ACK, 1, IFF_UP, IFF_UP);
        let m = run(&up, &ls, &[], true);
        assert_eq!((m.len(), rd32(&m[0].1, 0)), (1, 0));
        let m = run(&up, &ls, &[], false);
        assert_eq!(rd32(&m[0].1, 0) as i32, -95);
        // already up: no-op ack even where lo cannot be changed
        let m = run(&up, &links(), &[], false);
        assert_eq!(rd32(&m[0].1, 0), 0);
    }
}
