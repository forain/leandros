//! Per-netns interface table: the dynamic stacks (sids >= `FIRST_DYN`) and
//! the per-netns routing state that goes with them.
//!
//! netns 0 keeps its fixed layout (sid 0 = lo, sids 1..=MAX_NETIF = NICs, see
//! `iface`). Every other stack is a dynamic sid owned by one netns: its `lo`
//! and, later, tun/tap and veth ends. Nothing creates a dynamic sid yet; this
//! is the bookkeeping the next lanes build on.
//!
//! Locks: `VIFS` and `NETNS` are leaves. Neither is held while a stack lock
//! is taken, and a stack lock is never held while taking either (stack lock
//! -> nothing). The namespace-death hook only sets a bit (it can run under
//! the run queue); the daemon reaps in `daemon_pass`.
#![allow(dead_code)]

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use spin::Mutex;

use crate::iface::{Sid, FIRST_DYN};
pub(crate) use crate::vifsel::*;

/// `route_select` for a namespace other than 0: its own dynamic stacks only.
pub(crate) fn route_in_ns(ns: u16, dst: [u8; 4]) -> Option<Sid> {
    let n = NETNS.lock();
    let st = n.get(&ns)?;
    let v = VIFS.lock();
    select(st, &v, dst)
}

/// Does namespace `ns` have a route to `dst` over `sid`?
pub(crate) fn route_via(ns: u16, dst: [u8; 4], sid: Sid) -> bool {
    let n = NETNS.lock();
    let Some(st) = n.get(&ns) else { return false };
    let v = VIFS.lock();
    select_via(st, &v, dst, Some(sid)).is_some()
}

/// A namespace has or had a policy rule.
static RULES: AtomicBool = AtomicBool::new(false);

pub(crate) fn has_rules(ns: u16) -> bool {
    RULES.load(Ordering::Acquire) && NETNS.lock().get(&ns).is_some_and(|st| !st.rules.is_empty())
}

pub(crate) fn rules_of(ns: u16) -> Vec<crate::rules::Rule> { NETNS.lock().get(&ns).map_or(Vec::new(), |st| st.rules.clone()) }

/// Change the policy rules of `ns`. The caller is in `ns` or has claimed it.
pub(crate) fn with_rules(ns: u16, f: impl FnOnce(&mut Vec<crate::rules::Rule>) -> i32) -> i32 {
    let mut n = NETNS.lock();
    let r = f(&mut n.entry(ns).or_insert_with(|| NetNsState::new(ns)).rules);
    RULES.store(true, Ordering::Release);
    r
}

/// NIC `sid` is gone, its routes in the tables go with it.
pub(crate) fn forget_routes(sid: Sid) {
    if let Some(st) = NETNS.lock().get_mut(&0) { st.routes.retain(|r| r.oif != sid); }
}

/// Is `d` an address or a broadcast address of an interface of `ns` in the table?
pub(crate) fn own(ns: u16, d: [u8; 4]) -> bool {
    let n = NETNS.lock();
    let Some(st) = n.get(&ns) else { return false };
    let v = VIFS.lock();
    let is = |&(a, p): &([u8; 4], u8)| a == d || p < 31 && crate::rules::covers(a, p, d) && u32::from_be_bytes(d) | (u32::MAX << (32 - p.max(1) as u32)) == u32::MAX;
    st.sids.iter().any(|&s| v[s as usize].as_ref().is_some_and(|x| x.addrs.iter().any(is)))
}

/// The main table's route of `ns` to `d` over `sid`.
pub(crate) fn main_look(ns: u16, d: [u8; 4], sid: Sid) -> Option<(u8, Hop)> {
    let n = NETNS.lock();
    look(n.get(&ns)?, &VIFS.lock(), crate::rules::TABLE_MAIN, d, Some(sid), 0)
}

/// The best route of `ns` to `d` in its main table: the prefix length and the interface.
pub(crate) fn main_best(ns: u16, d: [u8; 4]) -> Option<(u8, Sid)> {
    let n = NETNS.lock();
    look(n.get(&ns)?, &VIFS.lock(), crate::rules::TABLE_MAIN, d, None, 0).map(|(p, h)| (p, h.sid))
}

/// Ask the rules of `ns`. `main`: for netns 0 what the main table says, as most of that is in `iface`.
pub(crate) fn ask(ns: u16, f: &crate::rules::Flow, main: Option<(u8, Hop)>, only: Option<Sid>) -> Option<Hop> {
    let nics = if ns == 0 { crate::iface::nics_usable() } else { 0 };
    let n = NETNS.lock();
    let st = n.get(&ns)?;
    let v = VIFS.lock();
    crate::rules::walk(&st.rules, f, |t| if ns == 0 && t == crate::rules::TABLE_MAIN { main } else { look(st, &v, t, f.dst, only, nics) })
}

/// The dynamic sids of `ns` (empty until something creates one).
pub(crate) fn ns_sids_dyn(ns: u16) -> Vec<Sid> {
    let n = NETNS.lock();
    let Some(s) = n.get(&ns) else { return Vec::new() };
    let v = VIFS.lock();
    // Bridge ports own no stack.
    s.sids.iter().copied().filter(|&q| v[q as usize].as_ref().map_or(true, |x| x.master == NO_PEER)).collect()
}

/// The dynamic sid of `ns` with interface index `index`, lo included.
pub(crate) fn sid_by_index(ns: u16, index: u32) -> Option<Sid> {
    let n = NETNS.lock();
    let st = n.get(&ns)?;
    let v = VIFS.lock();
    st.sids.iter().copied().find(|&s| v[s as usize].as_ref().map_or(false, |x| x.ifindex == index))
}

/// The interface index of a dynamic sid in its namespace.
pub(crate) fn index_of(sid: Sid) -> Option<u32> { VIFS.lock().get(sid as usize)?.as_ref().map(|x| x.ifindex) }

/// The interface index of any stack in its namespace; 0 when a dynamic one is gone. Takes VIFS for a dynamic one.
pub(crate) fn ifindex(sid: Sid) -> u32 {
    if (FIRST_DYN as usize..crate::iface::SHARD_BASE).contains(&(sid as usize)) { index_of(sid).unwrap_or(0) } else { crate::iface::ifindex(sid) }
}

/// Every live dynamic sid, any namespace (for lookups by listener id, /proc).
pub(crate) fn all_dyn_sids() -> Vec<Sid> {
    let v = VIFS.lock();
    (FIRST_DYN as usize..crate::iface::SHARD_BASE).filter(|&i| v[i].as_ref().map_or(false, |x| x.master == NO_PEER)).map(|i| i as Sid).collect()
}

/// The namespace of stack `sid` and its interface as packet filter rules see it.
pub(crate) fn rule_if(sid: Sid) -> Option<(u16, crate::nfnl::Ifc)> {
    if crate::iface::is_lo0(sid) { return Some((0, crate::nfnl::Ifc::LO)); }
    if sid < FIRST_DYN { return Some((0, crate::fwd::nic_if(sid - 1))); }
    let v = VIFS.lock();
    let x = v[sid as usize].as_ref()?;
    Some((x.netns, if x.kind == VifKind::Lo { crate::nfnl::Ifc::LO } else { crate::nfnl::Ifc::new(&x.name, x.ifindex) }))
}

/// Is `ip` an address of namespace `ns` (not the initial one)?
pub(crate) fn is_addr_in(ns: u16, ip: smoltcp::wire::IpAddress) -> bool {
    use smoltcp::wire::IpAddress::*;
    if crate::iface::is_loopback(ip) { return true; }
    VIFS.lock().iter().flatten().any(|x| x.netns == ns && match ip {
        Ipv4(a) => x.addrs.iter().any(|&(b, _)| b == a.0),
        Ipv6(a) => x.addrs6.iter().any(|&(b, _)| b == a.0),
    })
}

/// The user namespace that owns `ns`, for the CAP_NET_ADMIN check
/// (`ns_capable(CAP_NET_ADMIN, owner_userns(netns))`). 0 for the initial one.
pub(crate) fn owner_userns(ns: u16) -> u16 { sched::ns::owner_userns(1, ns) }

// ---- namespace death ------------------------------------------------------

pub(crate) static VIFS: Mutex<VifTable> = Mutex::new([const { None }; MAX_STACKS]);
pub(crate) static NETNS: Mutex<BTreeMap<u16, NetNsState>> = Mutex::new(BTreeMap::new());

/// Traffic counters of the dynamic stacks by sid (frames with their Ethernet
/// header, for a tun device the bare packets). `lo` is not counted.
pub(crate) static VSTATS: [crate::iface::Stats; SHARD_BASE] = [const { crate::iface::Stats::new() }; SHARD_BASE];

/// One bit per namespace id that died and is not reaped yet.
static GONE: [AtomicU64; sched::ns::NS_MAX / 64] = [const { AtomicU64::new(0) }; sched::ns::NS_MAX / 64];
/// Set after a bit of `GONE`: the daemon looks at the words only then.
static ANY_GONE: AtomicBool = AtomicBool::new(false);
/// Held while the state kept under a dead id is removed, together with taking its `GONE` bit: a new owner of
/// the id (`claim`) either does that itself or waits until the daemon has. Taken before every other lock here.
static REAP: Mutex<()> = Mutex::new(());

/// `sched::ns` hook: the last reference to flat namespace `id` dropped. Runs
/// in any context, so it only records the id.
fn on_ns_gone(id: sched::ns::NsId) {
    GONE[id as usize / 64].fetch_or(1 << (id % 64), Ordering::AcqRel);
    ANY_GONE.store(true, Ordering::Release);
}

/// Install the hook (once, from the daemon's start).
pub(crate) fn init() {
    sched::ns::add_ns_gone_hook(on_ns_gone);
    sched::ns::set_new_net_hook(claim);
    sched::ns::set_lo_hook(set_lo);
    sched::ns::set_ifnames_hook(ifnames);
}

/// `sched::ns` hook: the `idx`-th non-loopback link of `ns` (0 = none), for /proc/sys/net/*/conf/<if>.
fn ifnames(ns: u16, idx: usize, out: &mut [u8; 16]) -> usize {
    // The initial namespace's links are the NICs, then its dynamic ones.
    let mut idx = idx;
    if ns == 0 {
        let nics = drivers::netdev::count().min(drivers::netdev::MAX_NETIF);
        if idx < nics {
            let Some(n) = drivers::netdev::iter().nth(idx) else { return 0 };
            let name = n.name();
            let l = name.len().min(15);
            out[..l].copy_from_slice(&name.as_bytes()[..l]);
            return l;
        }
        idx -= nics;
    }
    let v = VIFS.lock();
    let mut n = 0;
    for x in v.iter().flatten() {
        if x.netns != ns || x.kind == VifKind::Lo { continue; }
        let l = x.name.iter().position(|&c| c == 0).unwrap_or(16);
        if l == 0 { continue; }
        if n == idx { out[..l].copy_from_slice(&x.name[..l]); return l; }
        n += 1;
    }
    0
}

/// The sid of `ns`'s loopback stack when its lo is up (never for ns 0).
pub(crate) fn lo_up_sid(ns: u16) -> Option<Sid> {
    if ns == 0 { return None; }
    let n = NETNS.lock();
    let l = n.get(&ns)?.lo?;
    let v = VIFS.lock();
    v[l as usize].as_ref().filter(|x| x.admin_up).map(|_| l)
}

/// A previous owner of namespace id `ns` may not have been reaped yet: do it
/// now, before the new owner creates or looks up any state under the id. Runs
/// when a namespace is created (the daemon can take up to a second).
pub(crate) fn claim(ns: u16) {
    if reap(ns) { finish_dying(false); }
}

/// Bring `ns`'s `lo` up or down. The first up allocates its stack (127.0.0.1/8,
/// the same `LoopDev` as sid 0); later ups and downs only flip the admin bit,
/// the stack and its sockets stay.
pub(crate) fn set_lo(ns: u16, up: bool) {
    if ns == 0 { return; }
    claim(ns);
    // Existing lo: flip the bit.
    let there = {
        let n = NETNS.lock();
        if let Some(l) = n.get(&ns).and_then(|s| s.lo) {
            let mut v = VIFS.lock();
            if let Some(x) = v[l as usize].as_mut() { x.admin_up = up; }
            Some(l)
        } else { None }
    };
    if let Some(l) = there {
        // A UDP server bound while it was down has no socket on it.
        if up { let _ = crate::udpany::adopt(l); }
        return;
    }
    if !up { return; }
    // Slots exhausted: namespaces that died since the daemon's last pass.
    if !VIFS.lock()[FIRST_DYN as usize..crate::iface::SHARD_BASE].iter().any(|x| x.is_none()) { daemon_pass(); }
    // Still full: dead namespaces in their drain grace give their sids up now.
    if !VIFS.lock()[FIRST_DYN as usize..crate::iface::SHARD_BASE].iter().any(|x| x.is_none()) { finish_dying(true); }
    let sid = {
        let mut n = NETNS.lock();
        let mut v = VIFS.lock();
        let Some(sid) = (FIRST_DYN as usize..crate::iface::SHARD_BASE).find(|&i| v[i].is_none()) else { return };
        let st = n.entry(ns).or_insert_with(|| NetNsState::new(ns));
        let mut name = [0u8; 16];
        name[..2].copy_from_slice(b"lo");
        v[sid] = Some(Vif {
            netns: ns, ifindex: 1, name, kind: VifKind::Lo, admin_up: true, mtu: 65536, mac: [0; 6],
            addrs: alloc::vec![([127, 0, 0, 1], 8)], addrs6: Vec::new(), routes6: Vec::new(), rxq: Default::default(), rxsrc: Default::default(), own: Default::default(), tun: NO_TUN, pending: false, peer: NO_PEER, master: NO_PEER, persist: None, report: crate::vifsel::Report::LO,
        });
        st.lo = Some(sid as Sid);
        st.sids.insert(0, sid as Sid);
        sid as Sid
    };
    let mut st = crate::make_loopback_stack();
    st.interface.set_pmtu_scope(sid as u16);
    if let Some(d) = st.loopback_dev.as_mut() { d.set_ns(ns); }
    st.interface.set_net_ns(ns);
    smoltcp::pmtu::clear_scope(sid as u16);
    crate::bump_stack_gen();
    *crate::STACKS[sid as usize].lock() = Some(st);
    crate::bump_stack_gen();
    // Wildcard UDP servers and raw ICMP sockets made before belong on it too: the first stack of the
    // namespace becomes the primary of one that had none.
    let _ = (crate::udpany::adopt(sid), crate::icmpany::adopt(sid));
}

/// Daemon pass: free the vifs and stacks of every namespace that died. A
/// reused id cannot race: its new owner calls `claim` before it creates any
/// state, and `REAP` makes that wait for a removal already under way.
pub(crate) fn daemon_pass() {
    // A closed or exited process's netlink socket still holds its netns.
    crate::nlsock::prune();
    crate::packet::prune();
    crate::tunbe::rx_all_sync();
    if ANY_GONE.swap(false, Ordering::AcqRel) {
        for (w, word) in GONE.iter().enumerate() {
            let mut bits = word.load(Ordering::Acquire);
            while bits != 0 {
                reap((w * 64) as u16 + bits.trailing_zeros() as u16);
                bits &= bits - 1;
            }
        }
    }
    finish_dying(false);
}

/// Free the given (netns, sid) vifs wherever they live: drop them from their
/// Take link `sid` of `ns` out of its namespace: nobody finds it by name or index then. Only who gets true may free it
/// ([`free_taken`]), so it is freed once.
pub(crate) fn take(n: &mut BTreeMap<u16, NetNsState>, ns: u16, sid: Sid) -> bool {
    let Some(st) = n.get_mut(&ns) else { return false };
    let Some(i) = st.sids.iter().position(|&s| s == sid) else { return false };
    st.sids.remove(i);
    st.routes.retain(|r| r.oif != sid);
    true
}

/// [`take`] the links of `kinds` on the interfaces `below`.
pub(crate) fn take_above(below: &[Sid], kinds: impl Fn(VifKind) -> bool) -> Vec<(u16, Sid)> {
    let mut n = NETNS.lock();
    take_above_in(&mut n, &VIFS.lock(), below, kinds)
}

/// [`take_above`] for a caller that has the tables, because another thread could free `below`.
pub(crate) fn take_above_in(n: &mut BTreeMap<u16, NetNsState>, v: &VifTable, below: &[Sid], kinds: impl Fn(VifKind) -> bool) -> Vec<(u16, Sid)> {
    let mut up = Vec::new();
    for (i, x) in v.iter().enumerate() {
        let Some(x) = x.as_ref().filter(|x| x.kind.on_another() && kinds(x.kind) && below.contains(&x.peer)) else { continue };
        if take(n, x.netns, i as Sid) { up.push((x.netns, i as Sid)); }
    }
    up
}

/// Free link `sid`, if it still is number `ifindex` of `ns` and nobody else has taken it.
pub(crate) fn free_vif(ns: u16, sid: Sid, ifindex: u32) {
    let mine = {
        let mut n = NETNS.lock();
        let v = VIFS.lock();
        v[sid as usize].as_ref().is_some_and(|x| x.netns == ns && x.ifindex == ifindex) && take(&mut n, ns, sid)
    };
    if mine { free_taken(&[(ns, sid)]); }
}

/// Free the (netns, sid) links that the caller has taken, and those on them: the stack, then the table slot.
pub(crate) fn free_taken(list: &[(u16, Sid)]) {
    if list.is_empty() { return; }
    // Nobody finds them by name or index now, so no VLAN can come to them any more: those there are go first.
    let mut on: Vec<Sid> = Vec::new();
    on.extend(list.iter().map(|x| x.1));
    free_taken(&take_above(&on, |_| true));
    // Also one whose link another thread is freeing: its socket is on a stack that goes now.
    for &sid in &on { crate::vxlan::forget_on(sid); }
    for &(_, sid) in list { crate::l2::forget(sid); }
    // No table lock is held: the stack locks are taken alone.
    for &(ns, sid) in list {
        crate::bump_stack_gen();
        let mut st = crate::STACKS[sid as usize].lock().take();
        crate::bump_stack_gen();
        if let Some(s) = st.as_mut() { crate::procstat::leave(ns, s); }
    }
    for &(_, sid) in list { crate::mcast::forget_sid(sid, false); }
    // The VIFS slot (the sid allocator's "taken" mark) is released only after
    // the stack is gone: freeing it first let a new veth reuse the sid and have
    // its fresh stack wiped by this late `= None`.
    let mut gone: Vec<(u16, [u8; 16])> = Vec::new();
    {
        let mut v = VIFS.lock();
        for &(_, sid) in list { if let Some(x) = v[sid as usize].take() { gone.push((x.netns, x.name)); } }
        // What still waits to be freed must not know them: a new link may get the slot.
        for x in v.iter_mut().flatten() { if on.contains(&x.peer) { x.peer = NO_PEER; } }
        // A bridge may have lost its last port.
        crate::vifsel::sync_carriers(&mut v);
    }
    for (ns, name) in gone { forget_ifctl(ns, &name); }
}

/// Addresses of 127.0.0.0/8 that `lo` got besides 127.0.0.1/8, by namespace. Its stack takes the whole network anyway: this is
/// what netlink lists. A leaf lock.
static LO_MORE: Mutex<Vec<(u16, [u8; 4], u8)>> = Mutex::new(Vec::new());
/// Most of them in one namespace.
const LO_MORE_MAX: usize = 64;

pub(crate) fn lo_more(ns: u16) -> Vec<([u8; 4], u8)> { LO_MORE.lock().iter().filter(|x| x.0 == ns).map(|x| (x.1, x.2)).collect() }

/// Give `ns`'s lo one more address. 0 or a positive errno.
pub(crate) fn lo_add(ns: u16, addr: [u8; 4], prefix: u8, excl: bool) -> i32 {
    if addr[0] != 127 { return 95; }
    if (addr, prefix) == ([127, 0, 0, 1], 8) { return if excl { 17 } else { 0 }; }
    let mut t = LO_MORE.lock();
    if t.iter().any(|&x| x == (ns, addr, prefix)) { return if excl { 17 } else { 0 }; }
    if t.iter().filter(|x| x.0 == ns).count() >= LO_MORE_MAX || t.try_reserve(1).is_err() { return 105; } // ENOBUFS
    t.push((ns, addr, prefix));
    0
}

pub(crate) fn lo_del(ns: u16, addr: [u8; 4], prefix: u8) -> i32 {
    let mut t = LO_MORE.lock();
    match t.iter().position(|&x| x == (ns, addr, prefix)) { Some(i) => { t.remove(i); 0 } None => 99 } // EADDRNOTAVAIL
}

/// Drop the per-interface sysctl state of a deleted link (no table lock may be held: IFCTL takes VIFS).
pub(crate) fn forget_ifctl(ns: u16, name: &[u8; 16]) {
    let n = name.iter().position(|&c| c == 0).unwrap_or(16);
    sched::ns::ifctl_forget(ns, &name[..n]);
}

/// Remove what is kept under id `ns` if its owner died (its `GONE` bit is set). True when stacks were
/// handed to `finish_dying`.
fn reap(ns: u16) -> bool {
    let bit = 1u64 << (ns % 64);
    let _r = REAP.lock();
    if GONE[ns as usize / 64].fetch_and(!bit, Ordering::AcqRel) & bit == 0 { return false; }
    crate::nfnl::forget(ns);
    LO_MORE.lock().retain(|x| x.0 != ns);
    let Some(st) = NETNS.lock().remove(&ns) else { return false };
    // Veth ends in this namespace take their peers (any namespace) with them.
    let mut peers: Vec<(u16, Sid)> = Vec::new();
    let mut names: Vec<[u8; 16]> = Vec::new();
    {
        let mut v = VIFS.lock();
        for &sid in st.sids.iter() {
            // A VLAN or the like lets go of the interface below at once: its id there is free for a new one while this one's stack waits.
            if let Some(x) = v[sid as usize].as_mut().filter(|x| x.kind.on_another()) { x.peer = NO_PEER; }
            if let Some(x) = v[sid as usize].as_ref() {
                if x.kind == VifKind::Veth && x.peer != NO_PEER {
                    if let Some(p) = v[x.peer as usize].as_ref() {
                        if p.netns != ns { peers.push((p.netns, x.peer)); }
                    }
                }
            }
        }
        // The links leave the id at once: its next owner must not find them in its lists.
        for &sid in st.sids.iter() {
            if let Some(x) = v[sid as usize].as_mut() { names.push(x.name); x.netns = sched::ns::NETNS_DEAD; }
        }
    }
    for name in names { forget_ifctl(ns, &name); }
    for &sid in st.sids.iter() { crate::vxlan::forget(sid); }
    if let Some(l) = st.lo {
        if let Some(d) = crate::STACKS[l as usize].lock().as_mut().and_then(|s| s.loopback_dev.as_mut()) { d.set_ns(sched::ns::NETNS_DEAD); }
    }
    // Nothing is kept under the namespace id any more (its NETNS entry is
    // gone); its stacks and those of the veth peers it takes along live on
    // in DYING until their TCP traffic has drained (`finish_dying`).
    DYING.lock().push(Dying { sids: st.sids, peers, deadline: sched::ticks() + REAP_GRACE_TICKS, hard: sched::ticks() + REAP_HARD_TICKS, mark: usize::MAX });
    true
}

/// A dead namespace whose stacks are not freed yet.
struct Dying { sids: Vec<Sid>, peers: Vec<(u16, Sid)>, deadline: u64, hard: u64, mark: usize }
static DYING: Mutex<Vec<Dying>> = Mutex::new(Vec::new());

/// Longest a dead namespace's stacks wait for their TCP traffic (2 s at
/// 100 ticks/s): bounded, so a veth end still goes within seconds.
const REAP_GRACE_TICKS: u64 = 200;

/// Hard cap on a dead namespace's life while its TCP data keeps draining:
/// the 2 s grace restarts whenever the queued bytes change (a loaded host can
/// stretch a 192 KiB stream past a flat 2 s and the tail was dropped), but a
/// stalled peer still frees the stacks 2 s after the last progress.
const REAP_HARD_TICKS: u64 = 3000;

/// Whether stack `sid` still carries TCP data in flight: an orphaned
/// connection of the exited process whose reply or FIN is not yet acked, or a
/// live socket (on a veth peer in another namespace) holding bytes its owner
/// has not read yet. Freeing the stack then would drop them: the process's
/// last write() before exit never reached the peer, and the peer's read()
/// lost bytes already delivered. Linux keeps such sockets (and their netns)
/// alive past the owner's exit; this keeps the stacks for a bounded grace.
/// `Some(queued bytes)` while stack `sid` is busy (a live connection holding unsent, unacked or unread bytes), else `None`.
fn tcp_progress(sid: Sid) -> Option<usize> {
    use smoltcp::socket::{tcp, udp, AnySocket};
    let st = crate::STACKS[sid as usize].lock();
    let s = st.as_ref()?;
    let mut busy = false;
    let mut bytes = 0usize;
    for (_, sock) in s.socket_set.iter() {
        let Some(t) = tcp::Socket::downcast(sock) else {
            // A datagram the owner sent just before exiting (a UDP server's last reply) is still queued
            // for the daemon's next pass: Linux transmits at sendto time, so it must not be lost.
            if udp::Socket::downcast(sock).map_or(false, |u| u.send_pending()) { busy = true; bytes += 1; }
            continue
        };
        match t.state() {
            tcp::State::Closed | tcp::State::Listen | tcp::State::TimeWait => {}
            tcp::State::FinWait1 | tcp::State::Closing | tcp::State::LastAck => {
                busy = true;
                bytes += t.send_queue() + t.recv_queue();
            }
            _ => {
                if t.send_queue() > 0 || t.recv_queue() > 0 {
                    busy = true;
                    bytes += t.send_queue() + t.recv_queue();
                }
            }
        }
    }
    if busy { Some(bytes) } else { None }
}

/// Whether stack `sid` holds a live TCP connection with bytes its owner has not read yet. Such
/// bytes are lost with the stack, and a reader that is merely starved makes no "progress": the
/// no-progress grace must not apply to them (only the hard cap does).
fn has_unread(sid: Sid) -> bool {
    use smoltcp::socket::{tcp, AnySocket};
    let st = crate::STACKS[sid as usize].lock();
    let Some(s) = st.as_ref() else { return false };
    let mut unread = false;
    for (_, sock) in s.socket_set.iter() {
        if let Some(t) = tcp::Socket::downcast(sock) {
            if !matches!(t.state(), tcp::State::Closed | tcp::State::Listen | tcp::State::TimeWait) && t.recv_queue() > 0 { unread = true; }
        }
    }
    unread
}

fn x_sids_peers(x: &Dying) -> Vec<Sid> {
    x.sids.iter().copied().chain(x.peers.iter().map(|&(_, s)| s)).collect()
}

/// Frames queued for stack-less port `sid` (a bridge port whose container end just sent them) that
/// the daemon has not switched yet: freeing the port first would drop the exited process's last
/// datagrams.
fn port_rx_busy(sid: Sid) -> bool {
    VIFS.lock()[sid as usize].as_ref().map_or(false, |x| !x.rxq.is_empty())
}

/// Free every dead namespace whose stacks have drained or whose grace ran
/// out (`force`: all of them, for an exhausted sid table).
fn finish_dying(force: bool) {
    let now = sched::ticks();
    let ready: Vec<Dying> = {
        let mut d = DYING.lock();
        if d.is_empty() { return; }
        let mut out = Vec::new();
        let mut i = 0;
        while i < d.len() {
            // Stack locks are leaves: taking them under DYING is safe.
            let mut busy = false;
            if !force {
                let mut sum = 0usize;
                let mut any = false;
                for p in x_sids_peers(&d[i]) {
                    if let Some(b) = tcp_progress(p) { any = true; sum = sum.wrapping_add(b).wrapping_add(1); }
                }
                // A bridge peer port with received frames still queued for the daemon keeps the stack alive too, but queued
                // frames are not progress (a flow with no conntrack retransmits FINs forever): they stay out of `sum`.
                for &(_, s) in d[i].peers.iter() {
                    if port_rx_busy(s) { any = true; }
                }
                // Progress (the queued bytes moved) restarts the grace, up to the hard cap.
                if any && sum != d[i].mark && now < d[i].hard {
                    d[i].mark = sum;
                    d[i].deadline = (now + REAP_GRACE_TICKS).min(d[i].hard);
                }
                // A reader that has not drained its bytes keeps the stacks to the hard cap.
                let unread = x_sids_peers(&d[i]).into_iter().any(has_unread);
                busy = any && (now < d[i].deadline || (unread && now < d[i].hard));
            }
            if busy { i += 1; } else { out.push(d.swap_remove(i)); }
        }
        out
    };
    for x in ready {
        // The other ends, unless they were deleted meanwhile: a slot may have a new link by now, and only an old one's peer
        // is one of ours.
        let peers: Vec<(u16, Sid)> = {
            let mut n = NETNS.lock();
            let v = VIFS.lock();
            x.peers.iter().filter_map(|&(_, p)| {
                let e = v[p as usize].as_ref().filter(|e| e.kind == VifKind::Veth && x.sids.contains(&e.peer))?;
                take(&mut n, e.netns, p).then_some((e.netns, p))
            }).collect()
        };
        free_taken(&peers);
        // VLANs on them, in this namespace or another.
        free_taken(&take_above(&x.sids, |_| true));
        for &sid in x.sids.iter() { crate::l2::forget(sid); }
        // No stack lock is held here (VIFS/NETNS are released).
        for &sid in x.sids.iter() { crate::bump_stack_gen(); *crate::STACKS[sid as usize].lock() = None; crate::bump_stack_gen(); }
        for &sid in x.sids.iter() { crate::mcast::forget_sid(sid, false); }
        // Release the sids only now (see free_taken): a reused sid must not lose its new stack.
        let gone: Vec<Option<Vif>> = {
            let mut v = VIFS.lock();
            // As in free_taken: what waits with another dead namespace must not know them.
            for y in v.iter_mut().flatten() { if x.sids.contains(&y.peer) { y.peer = NO_PEER; } }
            x.sids.iter().map(|&sid| v[sid as usize].take()).collect()
        };
        drop(gone); // with the table unlocked
    }
}
