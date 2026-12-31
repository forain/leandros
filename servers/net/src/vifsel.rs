//! The pure part of the per-netns interface table (see `vif`): types and the
//! route lookup over a fake-able table, so the host tests can include it.
#![allow(dead_code)]

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::rules::{covers, Rule, TABLE_MAIN};

pub(crate) type Sid = u8;
/// Size of the stack table: lo + the NICs + dynamic per-netns stacks.
pub(crate) const MAX_STACKS: usize = SHARD_BASE + MAX_SHARDS;
/// First netns-0 loopback shard sid (`shard`); the dynamic vif stacks end below it.
pub(crate) const SHARD_BASE: usize = 64;
/// Most shards (`/proc/sys/net/core/loshard` is clamped to this).
pub(crate) const MAX_SHARDS: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum VifKind {
    Lo, Tap, Tun, Veth, Bridge,
    /// Holds addresses; what is sent out of it is gone.
    Dummy,
    /// 802.1Q: frames with this VLAN id on the interface `peer`.
    Vlan(u16),
    /// Another MAC address on the interface `peer`, in this mode (`MACVLAN_*`).
    Macvlan(u32),
    /// Frames in UDP datagrams, through the interface `peer` (`vxlan`).
    Vxlan,
}

/// MACVLAN modes. Private: the links on one interface never hear each other. VEPA: only by way of a switch outside that
/// sends their frames back. Bridge: directly.
pub(crate) const MACVLAN_PRIVATE: u32 = 1;
pub(crate) const MACVLAN_VEPA: u32 = 2;
pub(crate) const MACVLAN_BRIDGE: u32 = 4;

impl VifKind {
    /// It lives on the interface `Vif::peer` and goes with it.
    pub(crate) fn on_another(self) -> bool { matches!(self, VifKind::Vlan(_) | VifKind::Macvlan(_) | VifKind::Vxlan) }
}

/// The MACVLAN links on `low`: sid, mode, address.
fn macvlans(v: &VifTable, low: Sid) -> impl Iterator<Item = (Sid, u32, [u8; 6])> + '_ {
    v.iter().take(SHARD_BASE).enumerate().filter_map(move |(i, x)| {
        let x = x.as_ref().filter(|x| x.peer == low)?;
        if let VifKind::Macvlan(m) = x.kind { Some((i as Sid, m, x.mac)) } else { None }
    })
}

/// Has a MACVLAN link on `low` this address?
pub(crate) fn macvlan_has(v: &VifTable, low: Sid, mac: [u8; 6]) -> bool { macvlans(v, low).any(|x| x.2 == mac) }

/// Frame `f` arrived on `low`: the MACVLAN links that get it (a bit for each sid), and whether it is theirs alone.
pub(crate) fn macvlan_rx(v: &VifTable, low: Sid, f: &[u8]) -> (u64, bool) {
    if f.len() < 14 { return (0, false); }
    // One of them sent it and the switch outside gave it back.
    let back = macvlans(v, low).find(|x| x.2[..] == f[6..12]);
    // The bridge links have had what one of theirs sent, but not what a VEPA one did.
    let ok = |x: &(Sid, u32, [u8; 6])| back.is_none_or(|b| b.0 != x.0 && b.1 != MACVLAN_PRIVATE && (x.1 == MACVLAN_VEPA || x.1 == MACVLAN_BRIDGE && b.1 == MACVLAN_VEPA));
    if f[0] & 1 != 0 { return (macvlans(v, low).filter(ok).fold(0, |m, x| m | 1 << x.0), false); }
    match macvlans(v, low).find(|x| x.2[..] == f[..6]) {
        Some(x) => (if back.is_none_or(|b| b.0 != x.0 && b.1 != MACVLAN_PRIVATE && x.1 != MACVLAN_PRIVATE) { 1 << x.0 } else { 0 }, true),
        None => (0, false),
    }
}

/// MACVLAN link `sid` on `low` sends `f`: the links beside it that get it at once, and whether it stays there.
pub(crate) fn macvlan_tx(v: &VifTable, sid: Sid, low: Sid, mode: u32, f: &[u8]) -> (u64, bool) {
    if mode != MACVLAN_BRIDGE || f.len() < 14 { return (0, false); }
    let others = || macvlans(v, low).filter(|x| x.0 != sid && x.1 == MACVLAN_BRIDGE);
    if f[0] & 1 != 0 { return (others().fold(0, |m, x| m | 1 << x.0), false); }
    others().find(|x| x.2[..] == f[..6]).map_or((0, false), |x| (1 << x.0, true))
}

pub(crate) struct Vif {
    pub netns: u16,
    pub ifindex: u32,
    pub name: [u8; 16],
    pub kind: VifKind,
    pub admin_up: bool,
    pub mtu: u32,
    pub mac: [u8; 6],
    /// Addresses mirrored from the smoltcp Interface: (addr, prefix).
    pub addrs: Vec<([u8; 4], u8)>,
    /// Static IPv6 addresses (netlink); the link-local one is derived from `mac` while up.
    pub addrs6: Vec<([u8; 16], u8)>,
    /// Static v6 gateway routes of a netns vif: (dst, plen, gateway, metric).
    pub routes6: Vec<([u8; 16], u8, [u8; 16], u32)>,
    /// Frames waiting to enter the stack (cap `RXQ_CAP`).
    pub rxq: VecDeque<Vec<u8>>,
    /// Bridge only: the port sid each `rxq` frame entered on, parallel to `rxq` (`NO_PEER` = unknown).
    pub rxsrc: VecDeque<Sid>,
    /// Frames the stack sent to its own address, for its next poll (cap `RXQ_CAP`): the only ones
    /// that may carry its own source address.
    pub own: VecDeque<Vec<u8>>,
    /// Tap/Tun: the tundev handle of the attached fd (`NO_TUN` = detached persistent).
    pub tun: u32,
    /// Tap/Tun without an fd: persistent, and who may attach it again.
    pub persist: Option<Owner>,
    /// rxq non-empty or a timer is due: poll this pass.
    pub pending: bool,
    /// Veth: the other end's sid (`NO_PEER` = none). The ends may live in different netns.
    /// Vlan, Macvlan, Vxlan: the interface below, also a NIC (which has no entry in the table).
    pub peer: Sid,
    /// Veth: the bridge this end is enslaved to (`NO_PEER` = none). A port owns no stack.
    pub master: Sid,
    pub report: Report,
}

/// What netlink and `/sys/class/net` tell about a link and nothing here depends on.
#[derive(Clone, Copy)]
pub(crate) struct Report {
    /// NET_NAME_*: 1 a name the kernel numbered, 2 fixed, 3 given by the user, 4 renamed.
    pub name_type: u8,
    /// NET_ADDR_*: 0 permanent, 1 made up, 3 set.
    pub addr_type: u8,
    /// A bridge port's number in its bridge, from 1.
    pub port_no: u8,
    /// Bridge: it has had a port or got an address. Until then Linux gives it a carrier whose state it doesn't know.
    pub settled: bool,
    pub carrier: bool,
    /// How often the carrier came and went.
    pub changes: [u32; 2],
}

impl Report {
    pub(crate) const LO: Report = Report { name_type: 2, addr_type: 0, port_no: 0, settled: false, carrier: true, changes: [0; 2] };
    /// `named`, `mac`: the user gave a name, an address.
    pub(crate) fn new(kind: VifKind, named: bool, mac: bool) -> Report {
        let on = matches!(kind, VifKind::Bridge | VifKind::Dummy | VifKind::Vxlan);
        Report { name_type: if named { 3 } else { 1 }, addr_type: if mac { 3 } else { 1 }, port_no: 0, settled: mac,
                 carrier: on, changes: [0, !on as u32] }
    }
}

/// Bring every link's carrier up to date and count what changed. Called after each change that can move one.
pub(crate) fn sync_carriers(v: &mut VifTable) {
    // The bridges after their ports, and the links on another after that one.
    let rank = |k| match k { VifKind::Vlan(_) | VifKind::Macvlan(_) => 2, VifKind::Bridge => 1, _ => 0 };
    for r in 0..3 {
        for i in 0..v.len() {
            let Some(x) = v[i].as_ref() else { continue };
            if rank(x.kind) != r { continue; }
            let on = match x.kind {
                VifKind::Lo | VifKind::Dummy | VifKind::Vxlan => true,
                VifKind::Vlan(_) | VifKind::Macvlan(_) => x.peer != NO_PEER && v.get(x.peer as usize).and_then(|p| p.as_ref()).is_none_or(|p| p.running()),
                VifKind::Tap | VifKind::Tun => x.tun != NO_TUN,
                VifKind::Veth => x.admin_up && v.get(x.peer as usize).and_then(|p| p.as_ref()).is_some_and(|p| p.admin_up),
                VifKind::Bridge => !x.report.settled || v.iter().flatten().any(|p| p.master as usize == i && p.report.carrier),
            };
            let Some(x) = v[i].as_mut() else { continue };
            if x.report.carrier != on {
                x.report.carrier = on;
                let n = &mut x.report.changes[!on as usize];
                *n = n.wrapping_add(1);
            }
        }
    }
}

/// The lowest port number that is free in bridge `b`.
pub(crate) fn free_port_no(v: &VifTable, b: Sid) -> u8 {
    (1..=u8::MAX).find(|&n| !v.iter().flatten().any(|p| p.master == b && p.report.port_no == n)).unwrap_or(0)
}

/// IF_OPER_*, as Linux reports them.
pub(crate) const OPER_UNKNOWN: u8 = 0;
pub(crate) const OPER_DOWN: u8 = 2;
pub(crate) const OPER_LOWER_DOWN: u8 = 3;
pub(crate) const OPER_UP: u8 = 6;

impl Vif {
    pub(crate) fn running(&self) -> bool { self.admin_up && self.report.carrier }
    pub(crate) fn oper(&self) -> u8 {
        if !self.admin_up { OPER_DOWN }
        else if !self.report.carrier { if matches!(self.kind, VifKind::Veth | VifKind::Vlan(_) | VifKind::Macvlan(_)) && self.peer != NO_PEER { OPER_LOWER_DOWN } else { OPER_DOWN } }
        else if matches!(self.kind, VifKind::Lo | VifKind::Dummy | VifKind::Vxlan) || self.kind == VifKind::Bridge && !self.report.settled { OPER_UNKNOWN }
        else { OPER_UP }
    }
}

/// Who may re-attach a persistent interface without CAP_NET_ADMIN; `u32::MAX`
/// is not set. Kept with the interface while it has no fd ([`Vif::persist`]), so
/// it goes where the interface goes: a new name, another namespace, away.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Owner { pub uid: u32, pub gid: u32 }

impl Owner {
    /// Linux tun_not_capable: what is set must fit, the owner and the group.
    /// With neither set Linux lets everybody in; here that needs CAP_NET_ADMIN.
    pub(crate) fn admits(&self, euid: u32, groups: &[u32]) -> bool {
        const UNSET: u32 = u32::MAX;
        (self.uid != UNSET || self.gid != UNSET)
            && (self.uid == UNSET || self.uid == euid)
            && (self.gid == UNSET || groups.contains(&self.gid))
    }
}

pub(crate) const NO_PEER: Sid = 255;
pub(crate) const NO_TUN: u32 = u32::MAX;
pub(crate) const RXQ_CAP: usize = 512;
pub(crate) const MAX_NS_SIDS: usize = 8;
/// netns 0 also hosts the bridge-side ends of every container's veth.
pub(crate) const MAX_NS0_SIDS: usize = 24;
pub(crate) fn ns_sid_cap(ns: u16) -> usize { if ns == 0 { MAX_NS0_SIDS } else { MAX_NS_SIDS } }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Route { pub dst: [u8; 4], pub prefix: u8, pub gw: Option<[u8; 4]>, pub oif: Sid, pub metric: u32, pub table: u32 }

/// Where a packet goes: the interface and the next hop, None when it is on the link.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Hop { pub sid: Sid, pub gw: Option<[u8; 4]> }

pub(crate) struct NetNsState {
    /// This namespace's loopback stack, created lazily (netns 0 uses `LO`).
    pub lo: Option<Sid>,
    /// Every dynamic sid of the namespace (lo first).
    pub sids: Vec<Sid>,
    /// The routes of all tables.
    pub routes: Vec<Route>,
    /// The policy rules beside the fixed ones, by priority.
    pub rules: Vec<Rule>,
    /// Next interface index: ns != 0 starts at 2 (lo is 1); ns 0 at 16.
    pub next_ifindex: u32,
}

impl NetNsState {
    pub(crate) fn new(ns: u16) -> Self {
        NetNsState { lo: None, sids: Vec::new(), routes: Vec::new(), rules: Vec::new(), next_ifindex: if ns == 0 { 16 } else { 2 } }
    }
}

pub(crate) type VifTable = [Option<Vif>; MAX_STACKS];

#[inline]
fn mask(a: [u8; 4], prefix: u8) -> u32 {
    let m = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix.min(32) as u32) };
    u32::from_be_bytes(a) & m
}

/// Route lookup in one namespace's own table: 127/8 to its lo when that is
/// up, else longest prefix over the explicit routes and the connected routes
/// of up interfaces. `None` = no route. Pure over its inputs.
pub(crate) fn select(st: &NetNsState, vifs: &VifTable, dst: [u8; 4]) -> Option<Sid> { select_via(st, vifs, dst, None) }

/// `select` among the routes over interface `only` (a socket bound to it), when one is given.
pub(crate) fn select_via(st: &NetNsState, vifs: &VifTable, dst: [u8; 4], only: Option<Sid>) -> Option<Sid> {
    let up = |sid: Sid| vifs.get(sid as usize).and_then(|v| v.as_ref()).map_or(false, |v| v.admin_up);
    if dst[0] == 127 {
        return st.lo.filter(|&l| up(l));
    }
    look(st, vifs, TABLE_MAIN, dst, only, 0).map(|(_, h)| h.sid)
}

/// The best route of one table and its prefix length. The connected routes are in the main one. `nics`: a bit for the sid of
/// each NIC that can be used; NICs are not in `vifs`, and a route over one is in other tables than main only.
pub(crate) fn look(st: &NetNsState, vifs: &VifTable, table: u32, dst: [u8; 4], only: Option<Sid>, nics: u64) -> Option<(u8, Hop)> {
    let up = |sid: Sid| sid < 64 && nics >> sid & 1 != 0 || vifs.get(sid as usize).and_then(|v| v.as_ref()).map_or(false, |v| v.admin_up);
    let mut best: Option<(u8, u32, Hop)> = None;
    let mut consider = |prefix: u8, metric: u32, sid: Sid, gw: Option<[u8; 4]>| {
        let better = match best { None => true, Some((p, m, _)) => prefix > p || (prefix == p && metric < m) };
        if better && only.map_or(true, |o| o == sid) { best = Some((prefix, metric, Hop { sid, gw })); }
    };
    for &sid in st.sids.iter().filter(|&&s| table == TABLE_MAIN && Some(s) != st.lo) {
        let Some(v) = vifs[sid as usize].as_ref() else { continue };
        if !v.admin_up { continue; }
        for &(a, p) in v.addrs.iter() {
            if mask(a, p) == mask(dst, p) { consider(p, 0, sid, None); }
        }
    }
    for r in st.routes.iter().filter(|r| r.table == table) {
        if up(r.oif) && mask(r.dst, r.prefix) == mask(dst, r.prefix) { consider(r.prefix, r.metric, r.oif, r.gw); }
    }
    best.map(|(p, _, h)| (p, h))
}

/// Netns 0 keeps the subnets of the NICs apart from the other routes: which of the two best ones holds, each with its prefix
/// length? A NIC keeps its subnet when a dynamic interface has the same one.
pub(crate) fn longer(nic: Option<(u8, Sid)>, dynamic: Option<(u8, Sid)>) -> Option<Sid> {
    match (nic, dynamic) {
        (Some((n, _)), Some((d, sid))) if d > n => Some(sid),
        (Some((_, sid)), _) | (None, Some((_, sid))) => Some(sid),
        (None, None) => None,
    }
}

/// The routes one stack holds, of both families (`iface-max-route-count` in Cargo.toml).
pub(crate) const STACK_ROUTES: usize = 64;

/// The IPv4 routes the stack of `sid`, which has the addresses `addrs`, takes from the list of its namespace: first those
/// through a gateway, the main table's before the others (one that is in two tables counts once; `clash`), then those without
/// one, one for each prefix. A gateway of another table for a part of one of the link's own subnets is left out: the stack
/// picks by the destination alone, and would send what the main table has on the link to that gateway.
pub(crate) fn stack_routes(routes: &[Route], sid: Sid, addrs: &[([u8; 4], u8)]) -> Vec<Route> {
    let on = || routes.iter().filter(|r| r.oif == sid);
    let main = |r: &&Route| r.table == TABLE_MAIN;
    let twice = |r: &Route| on().any(|q| main(&q) && (q.dst, q.prefix, q.gw) == (r.dst, r.prefix, r.gw));
    let shadows = |r: &Route| addrs.iter().any(|&(a, p)| p < r.prefix && crate::rules::covers(a, p, r.dst));
    let others = on().filter(|r| !main(r) && !twice(r) && !shadows(r));
    let mut out: Vec<Route> = on().filter(main).chain(others).filter(|r| r.gw.is_some()).copied().collect();
    for r in on().filter(|r| r.gw.is_none()) {
        if !out.iter().any(|q| (q.dst, q.prefix) == (r.dst, r.prefix)) { out.push(*r); }
    }
    out
}

/// A stack finds the next hop by the destination alone. Would route `new` give it two for one address, of different tables?
/// `direct`: a route to addresses that are on the link of its interface, for which it asks no route.
pub(crate) fn clash(routes: &[Route], new: &Route, direct: impl Fn(&Route) -> bool) -> bool {
    !direct(new) && routes.iter().any(|r| r.table != new.table && r.oif == new.oif && r.gw != new.gw && !direct(r)
        && covers(r.dst, r.prefix.min(new.prefix), new.dst))
}

#[cfg(test)]
mod tests {
    use super::*;
    const FIRST: Sid = 5;

    fn vif(up: bool, addrs: &[([u8; 4], u8)]) -> Vif {
        Vif { netns: 1, ifindex: 2, name: [0; 16], kind: VifKind::Lo, admin_up: up, mtu: 1500, mac: [0; 6],
              addrs: addrs.to_vec(), addrs6: Vec::new(), routes6: Vec::new(), rxq: VecDeque::new(), rxsrc: VecDeque::new(), own: VecDeque::new(), tun: NO_TUN, pending: false, peer: NO_PEER, master: NO_PEER, persist: None, report: Report::LO }
    }

    #[test]
    fn owner_and_group_of_a_tun() {
        let o = |uid, gid| Owner { uid, gid };
        const NO: u32 = u32::MAX;
        assert!(!o(NO, NO).admits(5, &[7]) && !o(NO, NO).admits(NO, &[NO]));
        assert!(o(5, NO).admits(5, &[]) && !o(5, NO).admits(6, &[5]));
        assert!(o(NO, 7).admits(6, &[8, 7]) && !o(NO, 7).admits(7, &[8]));
        assert!(o(5, 7).admits(5, &[7]));
        assert!(!o(5, 7).admits(5, &[8]) && !o(5, 7).admits(6, &[7]));
    }

    #[test]
    fn what_a_stack_takes() {
        let sid = FIRST;
        let route = |dst, prefix, gw, table| Route { dst, prefix, gw, oif: sid, metric: 0, table };
        let addrs = [([10, 0, 1, 2], 24)];
        let (g, h) = (Some([10, 0, 1, 1]), Some([10, 0, 1, 9]));
        let routes = [
            route([10, 8, 0, 0], 16, None, TABLE_MAIN),
            route([0; 4], 0, g, TABLE_MAIN),
            route([0; 4], 0, g, 100),                  // in two tables
            route([10, 0, 1, 50], 32, h, TABLE_MAIN),  // a part of the link's subnet
            route([10, 0, 1, 60], 32, h, 100),         // the same of another table: not taken
            route([10, 8, 0, 0], 16, None, 100),       // one for each prefix
            Route { oif: sid + 1, ..route([10, 9, 0, 0], 16, None, TABLE_MAIN) },
        ];
        assert_eq!(stack_routes(&routes, sid, &addrs), [routes[1], routes[3], routes[0]]);
    }

    #[test]
    fn carriers_and_ports() {
        let mut v: VifTable = [const { None }; MAX_STACKS];
        let (br, a, b) = (5u8, 6u8, 7u8);
        let mk = |kind, peer| Vif { kind, peer, report: Report::new(kind, true, false), ..vif(false, &[]) };
        v[br as usize] = Some(mk(VifKind::Bridge, NO_PEER));
        v[a as usize] = Some(mk(VifKind::Veth, b));
        v[b as usize] = Some(mk(VifKind::Veth, a));
        fn at(v: &mut VifTable, s: Sid) -> &mut Vif { v[s as usize].as_mut().unwrap() }
        let see = |v: &mut VifTable, s: Sid| { sync_carriers(v); let x = at(v, s); (x.running(), x.oper(), x.report.changes) };
        assert_eq!(see(&mut v, a), (false, OPER_DOWN, [0, 1]));
        // Up without ever having had a port.
        at(&mut v, br).admin_up = true;
        assert_eq!(see(&mut v, br), (true, OPER_UNKNOWN, [0, 0]));
        at(&mut v, a).admin_up = true;
        assert_eq!(see(&mut v, a), (false, OPER_LOWER_DOWN, [0, 1]));
        let n = free_port_no(&v, br);
        (at(&mut v, a).master, at(&mut v, a).report.port_no, at(&mut v, br).report.settled) = (br, n, true);
        assert_eq!((n, free_port_no(&v, br)), (1, 2));
        assert_eq!(see(&mut v, br), (false, OPER_DOWN, [0, 1]));
        at(&mut v, b).admin_up = true;
        assert_eq!(see(&mut v, br), (true, OPER_UP, [1, 1]));
        assert_eq!(see(&mut v, a), (true, OPER_UP, [1, 1]));
        at(&mut v, a).master = NO_PEER;
        assert_eq!(see(&mut v, br), (false, OPER_DOWN, [1, 2]));
    }

    #[test]
    fn carriers_of_dummy_and_vlan() {
        let mut v: VifTable = [const { None }; MAX_STACKS];
        let mk = |kind, peer| Vif { kind, peer, report: Report::new(kind, true, false), ..vif(true, &[]) };
        let (low, up, nic) = (7usize, 5usize, 6usize);
        v[low] = Some(mk(VifKind::Dummy, NO_PEER));
        v[up] = Some(mk(VifKind::Vlan(10), low as Sid));
        v[nic] = Some(mk(VifKind::Vlan(10), 1)); // below it is a NIC
        let mut see = |s: usize, low_up: bool| { v[low].as_mut().unwrap().admin_up = low_up; sync_carriers(&mut v); let x = v[s].as_ref().unwrap(); (x.running(), x.oper()) };
        assert_eq!(see(low, true), (true, OPER_UNKNOWN));
        assert_eq!(see(up, true), (true, OPER_UP));
        assert_eq!(see(up, false), (false, OPER_LOWER_DOWN));
        assert_eq!(see(nic, false), (true, OPER_UP));
        assert_eq!(see(low, false), (false, OPER_DOWN));
        // One of a dead namespace has nothing below it any more.
        v[nic].as_mut().unwrap().peer = NO_PEER;
        sync_carriers(&mut v);
        assert!(!v[nic].as_ref().unwrap().running());
    }

    #[test]
    fn macvlan_links() {
        let mut v: VifTable = [const { None }; MAX_STACKS];
        let mac = |n: u8| [2, 0, 0, 0, 0, n];
        let mut add = |sid: Sid, low: Sid, mode| v[sid as usize] = Some(Vif { kind: VifKind::Macvlan(mode), peer: low, mac: mac(sid), ..vif(true, &[]) });
        for (sid, low, mode) in [(10, 1, MACVLAN_BRIDGE), (11, 1, MACVLAN_BRIDGE), (12, 1, MACVLAN_VEPA), (13, 1, MACVLAN_PRIVATE), (14, 2, MACVLAN_BRIDGE)] { add(sid, low, mode); }
        let f = |dst: [u8; 6], src: [u8; 6]| [&dst[..], &src, &[8, 0]].concat();
        let (all, out) = ([0xff; 6], mac(99));
        let bits = |l: &[u8]| l.iter().fold(0u64, |m, s| m | 1 << s);
        // From outside.
        assert_eq!(macvlan_rx(&v, 1, &f(mac(10), out)), (bits(&[10]), true));
        assert_eq!(macvlan_rx(&v, 1, &f(mac(14), out)), (0, false));
        assert_eq!(macvlan_rx(&v, 1, &f(all, out)), (bits(&[10, 11, 12, 13]), false));
        assert_eq!(macvlan_rx(&v, 1, &[0xff; 13]), (0, false));
        // Given back by the switch: the bridge ones had it already, the private one never gets it.
        assert_eq!(macvlan_rx(&v, 1, &f(all, mac(10))), (bits(&[12]), false));
        assert_eq!(macvlan_rx(&v, 1, &f(all, mac(12))), (bits(&[10, 11]), false));
        assert_eq!(macvlan_rx(&v, 1, &f(all, mac(13))), (0, false));
        assert_eq!(macvlan_rx(&v, 1, &f(mac(12), mac(10))), (bits(&[12]), true));
        assert_eq!(macvlan_rx(&v, 1, &f(mac(13), mac(10))), (0, true));
        assert_eq!(macvlan_rx(&v, 1, &f(mac(10), mac(13))), (0, true));
        // Sent by one of them.
        assert_eq!(macvlan_tx(&v, 10, 1, MACVLAN_BRIDGE, &f(mac(11), mac(10))), (bits(&[11]), true));
        assert_eq!(macvlan_tx(&v, 10, 1, MACVLAN_BRIDGE, &f(mac(12), mac(10))), (0, false));
        assert_eq!(macvlan_tx(&v, 10, 1, MACVLAN_BRIDGE, &f(all, mac(10))), (bits(&[11]), false));
        assert_eq!(macvlan_tx(&v, 12, 1, MACVLAN_VEPA, &f(mac(10), mac(12))), (0, false));
        assert!(macvlan_has(&v, 2, mac(14)) && !macvlan_has(&v, 2, mac(10)));
    }

    #[test]
    fn route_select_fake_table() {
        let mut vifs: VifTable = [const { None }; MAX_STACKS];
        let (lo, tap) = (FIRST, FIRST + 1);
        vifs[lo as usize] = Some(vif(false, &[([127, 0, 0, 1], 8)]));
        vifs[tap as usize] = Some(vif(true, &[([10, 0, 2, 15], 24)]));
        let mut st = NetNsState::new(1);
        st.lo = Some(lo);
        st.sids = alloc::vec![lo, tap];
        // lo down: void, as today.
        assert_eq!(select(&st, &vifs, [127, 0, 0, 1]), None);
        assert_eq!(select(&st, &vifs, [10, 0, 2, 9]), Some(tap));
        assert_eq!(select(&st, &vifs, [8, 8, 8, 8]), None);
        st.routes.push(Route { dst: [0; 4], prefix: 0, gw: Some([10, 0, 2, 2]), oif: tap, metric: 0, table: TABLE_MAIN });
        assert_eq!(select(&st, &vifs, [8, 8, 8, 8]), Some(tap));
        vifs[lo as usize].as_mut().unwrap().admin_up = true;
        assert_eq!(select(&st, &vifs, [127, 0, 0, 1]), Some(lo));
        // A socket bound to an interface: its routes only.
        assert_eq!(select_via(&st, &vifs, [10, 0, 2, 9], Some(tap)), Some(tap));
        assert_eq!(select_via(&st, &vifs, [10, 0, 2, 9], Some(lo)), None);
        vifs[tap as usize].as_mut().unwrap().admin_up = false;
        assert_eq!(select(&st, &vifs, [8, 8, 8, 8]), None);
    }

    #[test]
    fn longest_prefix_of_nic_and_dynamic() {
        let (nic, tun) = (1, FIRST);
        assert_eq!(longer(None, None), None);
        assert_eq!(longer(Some((24, nic)), None), Some(nic));
        assert_eq!(longer(None, Some((0, tun))), Some(tun));
        assert_eq!(longer(Some((24, nic)), Some((32, tun))), Some(tun));
        assert_eq!(longer(Some((24, nic)), Some((24, tun))), Some(nic));
        assert_eq!(longer(Some((24, nic)), Some((0, tun))), Some(nic));
    }

    #[test]
    fn tables_and_next_hops() {
        use crate::rules::{name, walk, Flow};
        let mut vifs: VifTable = [const { None }; MAX_STACKS];
        let (a, b, nic) = (FIRST, FIRST + 1, 2);
        vifs[a as usize] = Some(vif(true, &[([10, 0, 1, 2], 24)]));
        vifs[b as usize] = Some(vif(true, &[([10, 0, 2, 2], 24)]));
        let mut st = NetNsState::new(1);
        st.sids = alloc::vec![a, b];
        let (ga, gb) = ([10, 0, 1, 1], [10, 0, 2, 1]);
        let dflt = |gw, oif, table| Route { dst: [0; 4], prefix: 0, gw: Some(gw), oif, metric: 0, table };
        st.routes = alloc::vec![dflt(ga, a, TABLE_MAIN), dflt(gb, b, 100), dflt([192, 168, 0, 1], nic, 101)];
        let far = [8, 8, 8, 8];
        // The main table is as before, whatever the others hold.
        assert_eq!(select(&st, &vifs, far), Some(a));
        assert_eq!(select_via(&st, &vifs, far, Some(b)), None);
        let rules = [Rule { prio: 1, from: ([10, 0, 2, 2], 32), table: 100, ..Rule::ANY }];
        let go = |src, dst| walk(&rules, &Flow { src, dst, iif: name(b"lo"), oif: [0; 16] }, |t| look(&st, &vifs, t, dst, None, 0));
        assert_eq!(go([0; 4], far), Some(Hop { sid: a, gw: Some(ga) }));
        assert_eq!(go([10, 0, 2, 2], far), Some(Hop { sid: b, gw: Some(gb) }));
        // A NIC that is down has no routes, and connected routes are in main only.
        assert_eq!(look(&st, &vifs, 101, far, None, 0), None);
        assert_eq!(look(&st, &vifs, 101, far, None, 1 << nic), Some((0, Hop { sid: nic, gw: Some([192, 168, 0, 1]) })));
        assert_eq!(look(&st, &vifs, 101, [10, 0, 1, 9], None, 0), None);
        // Two gateways on one interface: refused, unless it is one table, one gateway or the link itself.
        let direct = |r: &Route| r.gw.is_none() && r.dst == [10, 0, 1, 0];
        assert!(clash(&st.routes, &dflt([10, 0, 1, 9], a, 100), direct));
        assert!(!clash(&st.routes, &dflt([10, 0, 1, 9], a, TABLE_MAIN), direct));
        assert!(!clash(&st.routes, &dflt(ga, a, 100), direct));
        assert!(!clash(&st.routes, &Route { dst: [10, 0, 1, 0], prefix: 24, gw: None, oif: a, metric: 0, table: 100 }, direct));
        assert!(clash(&st.routes, &Route { dst: [10, 9, 0, 0], prefix: 16, gw: None, oif: a, metric: 0, table: 100 }, direct));
    }
}
