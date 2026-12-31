//! The net server's side of `/dev/net/tun` (see `tundev`): tap/tun
//! interfaces as dynamic vifs of the opener's network namespace, each with
//! its own smoltcp stack.
//!
//! Packet flow (design-podnet.md section 3):
//! * the stack transmits into `TapDev.tx`, a Vec filled during `poll_stack`;
//!   the frames are handed to `tundev::deliver` after the stack lock is
//!   released (stack lock -> nothing);
//! * `tundev` write -> `input` pushes onto the vif's `rxq` (leaf `VIFS`
//!   lock), sets `pending` and kicks the daemon; the next pass drains `rxq`
//!   before taking the stack lock.
//!
//! The stack always runs Ethernet. IFF_TUN (L3) mode adds/strips the
//! Ethernet header at the fd boundary and answers the stack's ARP for the
//! peer itself.

use super::*;
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use tundev::TunHandle;
use vif::{VIFS, NETNS, VSTATS};
use vifsel::{sync_carriers, NetNsState, Report, Vif, VifKind, NO_TUN, NO_PEER, RXQ_CAP, ns_sid_cap};
use iface::FIRST_DYN;

const CAP_NET_ADMIN: u32 = 12;

static BACKEND: tundev::TunBackend = tundev::TunBackend { attach, input, detach };

pub(crate) fn init() { tundev::set_backend(&BACKEND); }

fn peer_mac(mac: [u8; 6]) -> [u8; 6] { let mut m = mac; m[5] ^= 0x80; m }

fn name_len(n: &[u8; 16]) -> usize { n.iter().position(|&b| b == 0).unwrap_or(16) }

/// The link layer that packet sockets see on an interface of this kind.
pub(crate) fn hat(k: VifKind) -> crate::packet::Hat {
    match k {
        VifKind::Lo => crate::packet::Hat::Loopback,
        VifKind::Tun => crate::packet::Hat::None,
        _ => crate::packet::Hat::Ether,
    }
}

/// `x` as the interface of a tapped frame.
pub(crate) fn at(x: &Vif) -> crate::packet::At {
    crate::packet::At { ns: x.netns, ifindex: x.ifindex, hat: hat(x.kind), mac: x.mac, port: x.master != NO_PEER }
}

/// Why [`xmit`] didn't take a frame.
pub(crate) enum Xmit { Full, Gone }

/// Send `f`, which has an Ethernet header, out of interface `sid`, if that still is `ifindex` of namespace `ns`: a
/// packet socket's way around the stack. As on Linux the frame is dropped without an error if the other end is down or
/// can't take its size.
pub(crate) fn xmit(sid: Sid, ns: u16, ifindex: u32, mut f: Vec<u8>) -> Result<(), Xmit> {
    let (kind, tun, peer) = {
        let mut v = VIFS.lock();
        let x = v[sid as usize].as_ref().filter(|x| x.netns == ns && x.ifindex == ifindex).ok_or(Xmit::Gone)?;
        let (kind, tun, peer) = (x.kind, x.tun, x.peer);
        if kind == VifKind::Veth && peer != NO_PEER {
            let full = v[peer as usize].as_ref().is_some_and(|p| p.admin_up && p.rxq.len() >= RXQ_CAP);
            if full { return Err(Xmit::Full); }
        }
        VSTATS[sid as usize].tx(if kind == VifKind::Tun { f.len().saturating_sub(14) } else { f.len() });
        if kind == VifKind::Veth && peer != NO_PEER {
            crate::l2::push(&mut v, peer, &f, NO_PEER);
        }
        if kind == VifKind::Bridge { crate::l2::forward_in(&mut v, sid, sid, alloc::vec![core::mem::take(&mut f)]); }
        (kind, tun, peer)
    };
    match kind {
        VifKind::Vlan(id) => vlan_out(peer, id, f),
        VifKind::Macvlan(mode) => macvlan_out(sid, peer, mode, f),
        VifKind::Vxlan => crate::vxlan::out(sid, &f),
        VifKind::Tap if tun != NO_TUN => tundev::deliver(tun, f),
        VifKind::Tun if tun != NO_TUN => { f.drain(..14.min(f.len())); tundev::deliver(tun, f) }
        _ => {}
    }
    drivers::netdev::kick();
    Ok(())
}

fn is_tun_kind(k: VifKind) -> bool { matches!(k, VifKind::Tap | VifKind::Tun | VifKind::Veth | VifKind::Bridge | VifKind::Dummy) || k.on_another() }

/// The other end of a veth `x`, the interface below a VLAN and the like; 0 without one.
pub(crate) fn link_below(v: &vifsel::VifTable, x: &Vif) -> u32 {
    if !(x.kind == VifKind::Veth || x.kind.on_another()) || x.peer == NO_PEER { return 0; }
    if x.peer < FIRST_DYN { return crate::iface::ifindex(x.peer); }
    v.get(x.peer as usize).and_then(|p| p.as_ref()).map_or(0, |p| p.ifindex)
}

// ── VLANs ────────────────────────────────────────────────────────────────────

const TAG: usize = 4;

/// `f` arrived on interface `low`. If it has the tag of a VLAN there, it goes to that one without the tag; true then.
pub(crate) fn vlan_in(low: Sid, f: &[u8]) -> bool {
    if f.len() < 14 + TAG || f[12..14] != [0x81, 0] { return false; }
    let id = u16::from_be_bytes([f[14], f[15]]) & 0xfff;
    {
        let mut v = VIFS.lock();
        let Some(to) = v.iter().position(|x| x.as_ref().is_some_and(|x| x.kind == VifKind::Vlan(id) && x.peer == low)) else { return false };
        crate::l2::queue(&mut v, to as Sid, f.len() - TAG, NO_PEER, || {
            let mut g = crate::try_copy(&f[TAG..])?;
            g[..12].copy_from_slice(&f[..12]);
            Some(g)
        }, false);
    }
    drivers::netdev::kick();
    true
}

/// A tag with VLAN id 0 carries a priority only: take it out of `f`, unless there is a VLAN 0 on `low`. The new length.
pub(crate) fn untag(low: Sid, f: &mut [u8]) -> usize {
    let n = f.len();
    if n < 14 + TAG || f[12..14] != [0x81, 0] || u16::from_be_bytes([f[14], f[15]]) & 0xfff != 0 { return n; }
    if VIFS.lock().iter().flatten().any(|x| x.kind == VifKind::Vlan(0) && x.peer == low) { return n; }
    f.copy_within(12 + TAG.., 12);
    n - TAG
}

/// Send `f` of VLAN `id` out of interface `low`. It is lost if that is down or has no room.
fn vlan_out(low: Sid, id: u16, mut f: Vec<u8>) {
    if f.len() < 14 || f.try_reserve(TAG).is_err() { return; }
    let n = f.len();
    f.resize(n + TAG, 0);
    f.copy_within(12..n, 12 + TAG);
    f[12..14].copy_from_slice(&[0x81, 0]);
    f[14..16].copy_from_slice(&id.to_be_bytes());
    low_out(low, f);
}

/// Send `f` out of interface `low`, for a link on it.
fn low_out(low: Sid, f: Vec<u8>) {
    if low < FIRST_DYN {
        if low != crate::iface::LO { crate::packet::send_nic(low - 1, f); }
        return;
    }
    let at = VIFS.lock().get(low as usize).and_then(|x| x.as_ref()).filter(|x| x.admin_up).map(at);
    let Some(at) = at else { return };
    if crate::packet::on(at.ns) { crate::packet::tap(&at, &f, true); }
    let _ = xmit(low, at.ns, at.ifindex, f);
}

// ── MACVLAN ──────────────────────────────────────────────────────────────────

/// There was a MACVLAN link: until then a frame costs one load.
static MACVLAN: AtomicBool = AtomicBool::new(false);

/// Is there a MACVLAN link with address `mac` on `low`?
pub(crate) fn macvlan_at(v: &vifsel::VifTable, low: Sid, mac: [u8; 6]) -> bool {
    MACVLAN.load(Ordering::Relaxed) && vifsel::macvlan_has(v, low, mac)
}

/// Queue `f` on each interface with a bit in `to`.
fn copies(v: &mut vifsel::VifTable, mut to: u64, f: &[u8]) {
    while to != 0 {
        crate::l2::push(v, to.trailing_zeros() as Sid, f, NO_PEER);
        to &= to - 1;
    }
}

/// `f` arrived on interface `low`: the MACVLAN links there get what is for them. True if it is not for `low` itself.
pub(crate) fn macvlan_in(low: Sid, f: &[u8]) -> bool {
    if !MACVLAN.load(Ordering::Relaxed) { return false; }
    let (to, theirs) = {
        let mut v = VIFS.lock();
        let r = vifsel::macvlan_rx(&v, low, f);
        copies(&mut v, r.0, f);
        r
    };
    if to != 0 { drivers::netdev::kick(); }
    theirs
}

/// Send `f` of MACVLAN link `sid` out of interface `low`, or to the links beside it.
fn macvlan_out(sid: Sid, low: Sid, mode: u32, f: Vec<u8>) {
    let (to, stays) = {
        let mut v = VIFS.lock();
        let r = vifsel::macvlan_tx(&v, sid, low, mode, &f);
        copies(&mut v, r.0, &f);
        r
    };
    if to != 0 { drivers::netdev::kick(); }
    if !stays { low_out(low, f); }
}

/// The NICs that were asked for the frames of every address, one bit for each.
static RX_ALL: AtomicU32 = AtomicU32::new(0);

/// Make NIC `n` hand over frames for other addresses than its own. A real one only does with the boot option `net.rxall=1`,
/// until that is tested on the hardware. The caller holds `VIFS`, as `rx_all_sync` does.
fn takes_all(n: &drivers::netdev::Netif) -> bool {
    if n.driver() != "virtio-net" && drivers::nvidia_probe::cmdline_opt("net.rxall") != Some(1) { return false; }
    if !n.rx_all(true) { return false; }
    RX_ALL.fetch_or(1 << n.id, Ordering::Relaxed);
    true
}

/// The network thread: a NIC without a MACVLAN link takes its own frames only again.
pub(crate) fn rx_all_sync() {
    if RX_ALL.load(Ordering::Relaxed) == 0 { return; }
    let v = VIFS.lock();
    for id in 0..drivers::netdev::MAX_NETIF as u8 {
        let low = crate::iface::sid_of(id);
        if RX_ALL.load(Ordering::Relaxed) & 1 << id == 0 || v.iter().flatten().any(|x| matches!(x.kind, VifKind::Macvlan(_)) && x.peer == low) { continue; }
        RX_ALL.fetch_and(!(1 << id), Ordering::Relaxed);
        if let Some(n) = drivers::netdev::get(id as usize) { n.rx_all(false); }
    }
}

// ── hooks ────────────────────────────────────────────────────────────────────

fn attach(ns: u16, name: &[u8; 16], tap: bool, h: TunHandle, by: tundev::Caller) -> Result<([u8; 16], Option<tundev::Owner>), i32> {
    let n = name_len(name);
    let kind = if tap { VifKind::Tap } else { VifKind::Tun };
    crate::vif::claim(ns);
    let base: Vec<u8> = if n == 0 { (if tap { b"tap%d" } else { b"tun%d" }).to_vec() } else { name[..n].to_vec() }; // bounded: IFNAMSIZ
    // Re-attach of a persistent interface by exact name: found, checked and
    // taken in one hold.
    if !base.windows(2).any(|w| w == b"%d") {
        let nss = NETNS.lock();
        let mut v = VIFS.lock();
        let sid = nss.get(&ns).and_then(|st| st.sids.iter().copied().find(|&s| {
            v[s as usize].as_ref().map_or(false, |x| x.name[..name_len(&x.name)] == base[..])
        }));
        if let Some(x) = sid.and_then(|s| v[s as usize].as_mut()) {
            if x.kind != kind { return Err(22); } // not a tun, or the other sort
            if !by.capable && !x.persist.is_some_and(|o| o.admits(by.euid, &by.groups[..by.ngroups])) { return Err(1); }
            if x.tun != NO_TUN { return Err(16); } // EBUSY
            x.tun = h;
            let r = (x.name, x.persist.take());
            sync_carriers(&mut v);
            return Ok(r);
        }
    }
    if !by.capable { return Err(1); }
    // A new interface: a free name, a free sid, an ifindex.
    let (sid, fin, mac) = {
        let mut nss = NETNS.lock();
        let mut v = VIFS.lock();
        let st = nss.entry(ns).or_insert_with(|| NetNsState::new(ns));
        if st.sids.len() >= ns_sid_cap(ns) { return Err(23); }
        let taken = |s: &NetNsState, v: &vifsel::VifTable, nm: &[u8]| {
            s.sids.iter().any(|&q| v[q as usize].as_ref().map_or(false, |x| x.name[..name_len(&x.name)] == *nm))
            || (nm == b"lo")
        };
        let mut fin = [0u8; 16];
        if let Some(p) = base.windows(2).position(|w| w == b"%d") {
            let mut found = false;
            for i in 0..64u32 {
                let mut s = Vec::new();
                s.extend_from_slice(&base[..p]);
                s.extend_from_slice(alloc::format!("{}", i).as_bytes());
                s.extend_from_slice(&base[p + 2..]);
                if s.len() > 15 { return Err(22); }
                if !taken(st, &v, &s) { fin[..s.len()].copy_from_slice(&s); found = true; break; }
            }
            if !found { return Err(17); }
        } else {
            if taken(st, &v, &base) { return Err(17); } // EEXIST
            fin[..base.len()].copy_from_slice(&base);
        }
        let Some(sid) = (FIRST_DYN as usize..crate::iface::SHARD_BASE).find(|&i| v[i].is_none()) else { return Err(23) };
        let ifindex = st.next_ifindex;
        st.next_ifindex += 1;
        let mac = [0x02, 0x00, 0x5e, 0x10, (sid as u8), 0x01];
        VSTATS[sid].reset();
        v[sid] = Some(Vif { netns: ns, ifindex, name: fin, kind, admin_up: false, mtu: 1500, mac,
                            addrs: Vec::new(), addrs6: Vec::new(), routes6: Vec::new(), rxq: VecDeque::new(), rxsrc: VecDeque::new(), own: VecDeque::new(), tun: h, pending: false, peer: NO_PEER, master: NO_PEER, persist: None,
                            report: Report { name_type: 0, ..Report::new(kind, true, false) } });
        sync_carriers(&mut v);
        st.sids.push(sid as Sid);
        (sid as Sid, fin, mac)
    };
    make_stack(sid, mac);
    Ok((fin, None))
}

fn detach(h: TunHandle, keep: Option<tundev::Owner>) {
    let (ns, sid) = {
        // Found and let go of in one hold: in between, a move could take it to another namespace, where it stayed with a
        // handle that is gone.
        let mut nss = NETNS.lock();
        let mut v = VIFS.lock();
        let found = nss.iter().find_map(|(&ns, st)| {
            let sid = st.sids.iter().copied().find(|&s| v[s as usize].as_ref().is_some_and(|x| x.tun == h && is_tun_kind(x.kind)))?;
            Some((ns, sid))
        });
        let Some((ns, sid)) = found else {
            // Its namespace is gone and the reaper has it: no more frames for the handle.
            for x in v.iter_mut().flatten() { if x.tun == h && is_tun_kind(x.kind) { x.tun = NO_TUN; } }
            return;
        };
        // Out of its namespace first: whoever takes it from there frees it (the reaper of a dead namespace, or this).
        if keep.is_none() { crate::vif::take(&mut nss, ns, sid); }
        if let Some(x) = v[sid as usize].as_mut() {
            x.tun = NO_TUN;
            if keep.is_some() { x.persist = keep; x.rxq.clear(); x.rxsrc.clear(); x.own.clear(); }
        }
        if keep.is_some() { sync_carriers(&mut v); }
        (ns, sid)
    };
    if keep.is_some() { crate::nlsock::poll_notify(); return; }
    crate::vif::free_taken(&[(ns, sid)]);
    crate::nlsock::poll_notify(); // DELLINK for the vanished tap
}

fn input(h: TunHandle, frame: &[u8]) -> Result<(), i32> {
    let (sid, _ns) = find_sid(h).ok_or(77)?;
    let mut v = VIFS.lock();
    let x = v[sid as usize].as_mut().ok_or(77)?;
    if !x.admin_up { return Err(5); } // EIO: link down
    let f = if x.kind == VifKind::Tun {
        if frame.is_empty() { return Err(22); }
        let et: u16 = if frame[0] >> 4 == 6 { 0x86dd } else { 0x0800 };
        let mut f = Vec::new();
        f.try_reserve_exact(14 + frame.len()).map_err(|_| 12)?;
        f.resize(14, 0);
        f[0..6].copy_from_slice(&x.mac);
        f[6..12].copy_from_slice(&peer_mac(x.mac));
        f[12..14].copy_from_slice(&et.to_be_bytes());
        f.extend_from_slice(frame);
        f
    } else {
        if frame.len() < 14 { return Err(22); }
        crate::try_copy(frame).ok_or(12)?
    };
    let st = &VSTATS[sid as usize];
    if x.rxq.len() < RXQ_CAP {
        if x.rxq.try_reserve(1).is_err() { st.rx_drop.fetch_add(1, Ordering::Relaxed); return Err(12); }
        st.rx(frame.len());
        x.rxq.push_back(f);
    } else { st.rx_drop.fetch_add(1, Ordering::Relaxed); }
    x.pending = true;
    drop(v);
    drivers::netdev::kick();
    Ok(())
}

fn find_sid(h: TunHandle) -> Option<(Sid, u16)> {
    let nss = NETNS.lock();
    let v = VIFS.lock();
    nss.iter().find_map(|(&ns, st)| st.sids.iter().copied()
        .find(|&s| v[s as usize].as_ref().map_or(false, |x| x.tun == h && is_tun_kind(x.kind)))
        .map(|s| (s, ns)))
}

// ── the stack's device ───────────────────────────────────────────────────────

pub(crate) use framedev::FrameDev as TapDev;

fn make_stack(sid: Sid, mac: [u8; 6]) {
    let mut dev = TapDev::new(VecDeque::new(), 0, 1500);
    let mut config = Config::new(HardwareAddress::Ethernet(EthernetAddress(mac)));
    config.random_seed = crate::random_seed();
    let mut interface = Interface::new(config, &mut dev, stack_now());
    interface.set_igmp_v3(true);
    interface.set_pmtu_scope(sid as u16);
    smoltcp::pmtu::clear_scope(sid as u16);
    let mut slot = stack_for(sid);
    // Read with the slot held: `move_link` changes the interface first and then the stack, if there is one.
    interface.set_net_ns(VIFS.lock()[sid as usize].as_ref().map_or(0, |x| x.netns));
    *slot = Some(NetStack {
        rdy: Default::default(),
        interface,
        socket_set: SocketSet::new(alloc::vec![]),
        dhcp_handle: None,
        loopback_dev: None,
        orphans: Vec::new(),
        resets: crate::resetq::ResetQ::new(),
        pinned_dead: Vec::new(),
        icmp_peeked: alloc::collections::BTreeMap::new(),
        listens: Vec::new(),
        lo_tap: crate::lotap::Tap::new(),
    });
    drop(slot); // the adopters take it
    // Host wildcard listeners set up before this stack existed (httpd on
    // 0.0.0.0 before podman0 is created) belong on it too: Linux delivers to
    // them on every host address. `adopt` skips stacks of other namespaces
    // (listen::stacks_for) and is a no-op with none.
    let _ = crate::listen::adopt(sid);
    let _ = (crate::udpany::adopt(sid), crate::icmpany::adopt(sid));
}

/// Take from `tx` the frames a stack built for one of its own interface
/// addresses and queue them on its own receive side (`Vif::own`): an ARP request for an
/// own address is answered (with the interface MAC) and an IPv4 frame
/// addressed to the interface's own MAC is received as sent, so a connect()
/// to the netns's own address reaches its listener or an RST from it.
fn loop_own(sid: Sid, mac: [u8; 6], tx: &mut Vec<Vec<u8>>) {
    if tx.is_empty() { return; }
    let addrs: Vec<[u8; 4]> = {
        let v = VIFS.lock();
        match v[sid as usize].as_ref() { Some(x) => x.addrs.iter().map(|&(a, _)| a).collect(), None => return }
    };
    let mut back: Vec<Vec<u8>> = Vec::new();
    tx.retain(|f| {
        if f.len() < 14 { return true; }
        let et = u16::from_be_bytes([f[12], f[13]]);
        if et == 0x0806 && f.len() >= 42 && f[20..22] == [0, 1] && addrs.iter().any(|a| a[..] == f[38..42]) {
            let Some(mut r) = crate::try_zeroed_vec(42) else { return false }; // lost, like the request on a wire
            r[0..6].copy_from_slice(&f[6..12]);
            r[6..12].copy_from_slice(&mac);
            r[12..14].copy_from_slice(&[0x08, 0x06]);
            r[14..20].copy_from_slice(&f[14..20]);
            r[20..22].copy_from_slice(&[0, 2]);
            r[22..28].copy_from_slice(&mac);
            r[28..32].copy_from_slice(&f[38..42]);
            r[32..38].copy_from_slice(&f[22..28]);
            r[38..42].copy_from_slice(&f[28..32]);
            back.push(r);
            return false;
        }
        if et == 0x0800 && f[0] & 1 == 0 && f[0..6] == mac {
            if let Some(f) = crate::try_copy(f) { back.push(f); }
            return false;
        }
        true
    });
    if back.is_empty() { return; }
    {
        let mut v = VIFS.lock();
        if let Some(x) = v[sid as usize].as_mut() {
            for f in back { if x.own.len() < RXQ_CAP { x.own.push_back(f); } }
            x.pending = true;
        }
    }
    drivers::netdev::kick();
}

/// The addresses no frame from outside may carry as its source on `sid`: the interface's own, and
/// for a bridge of the initial namespace every other IPv4 one of the host.
fn own_addrs(sid: Sid) -> (Vec<[u8; 4]>, Vec<[u8; 16]>) {
    let mut own4 = Vec::new();
    let host = {
        let v = VIFS.lock();
        let Some(x) = v[sid as usize].as_ref() else { return (own4, Vec::new()) };
        own4.extend(x.addrs.iter().map(|&(a, _)| a));
        x.netns == 0 && x.kind == VifKind::Bridge
    };
    if host { crate::iface::nic_addrs(&mut own4); host_vif_addrs(&mut own4); }
    (own4, addrs6_of(sid).into_iter().map(|(a, _)| a).collect())
}

/// Append the IPv4 addresses of the initial namespace's virtual interfaces to `out`.
pub(crate) fn host_vif_addrs(out: &mut Vec<[u8; 4]>) {
    for x in VIFS.lock().iter().flatten() {
        if x.netns == 0 && x.kind != VifKind::Lo { out.extend(x.addrs.iter().map(|&(a, _)| a)); }
    }
}

/// Poll every up tun/tap stack once. Called from the daemon pass.
pub(crate) fn poll_all(timestamp: Instant, keys: &mut sched::WakeKeys,
                       changed: &mut bool, mask: &mut u64, next: &mut Option<smoltcp::time::Duration>) {
    let mut sids: Vec<Sid> = Vec::new();
    {
        let v = VIFS.lock();
        for i in FIRST_DYN as usize..crate::iface::SHARD_BASE {
            if let Some(x) = v[i].as_ref() { if is_tun_kind(x.kind) && x.admin_up { sids.push(i as Sid); } }
        }
    }
    let mut dad_next: Option<u64> = None;
    for sid in sids {
        // Drain the vif's queue before the stack lock is taken.
        let (mut rx, mut rxsrc, mut own, mtu, h, l3, mac, peer, kind, master, at) = {
            let mut v = VIFS.lock();
            let Some(x) = v[sid as usize].as_mut() else { continue };
            x.pending = false;
            let peer = (x.kind == VifKind::Veth || x.kind.on_another()).then_some(x.peer);
            (core::mem::take(&mut x.rxq), core::mem::take(&mut x.rxsrc), core::mem::take(&mut x.own), x.mtu as usize, x.tun, x.kind == VifKind::Tun, x.mac, peer, x.kind, x.master, at(x))
        };
        if crate::packet::on(at.ns) { for f in &rx { crate::packet::tap(&at, f, false); } }
        // What belongs to a VLAN or MACVLAN on this interface leaves the queue (and a bridge's list of ports beside it).
        let mut i = 0;
        while i < rx.len() {
            if !vlan_in(sid, &rx[i]) && !macvlan_in(sid, &rx[i]) {
                // A bridge passes the frames of its ports on as they are.
                if master == NO_PEER { let n = untag(sid, &mut rx[i]); rx[i].truncate(n); }
                i += 1;
                continue;
            }
            rx.remove(i);
            if i < rxsrc.len() { rxsrc.remove(i); }
        }
        // Frames to the bridge MAC for another network may be forwarded (fwd.rs).
        let rx = if kind == VifKind::Bridge { crate::fwd::divert(sid, rx, rxsrc) } else { rx };
        // A bridge port has no stack: what its peer sent goes into the switch.
        if kind == VifKind::Veth && master != NO_PEER {
            if !rx.is_empty() { crate::l2::forward(master, sid, rx.into_iter().collect()); }
            continue;
        }
        let local = own.len();
        // What others sent must not carry an address of this end (rxcheck.rs).
        if !rx.is_empty() {
            let (own4, own6) = own_addrs(sid);
            own.extend(rx.into_iter().filter(|f| !crate::rxcheck::from_itself(f, &own4, &own6)));
        }
        let rx = own;
        let (dadtx, dad_ch) = dad_step(sid, mac, &rx, sched::monotonic_ns() / 1_000_000, &mut dad_next);
        if dad_ch { resync(sid); }
        if let Some(w) = dad_next.take() { let d = smoltcp::time::Duration::from_millis(w); *next = Some(next.map_or(d, |n| n.min(d))); }
        let mut dev = TapDev::new(rx, local, mtu);
        {
            let mut g = stack_for(sid);
            if let Some(ref mut s) = *g {
                let (c, m) = poll_stack(s, &mut dev, timestamp, sid, keys);
                *changed |= c; *mask |= m;
                reap_orphans(s);
                if let Some(d) = s.interface.poll_delay(stack_now(), &s.socket_set) {
                    *next = Some(next.map_or(d, |n| n.min(d)));
                }
            }
        }
        // A stack talking to its own interface address: Linux delivers it
        // locally (the `local` table); here the frames loop back to its own
        // receive queue instead of waiting on a neighbour that is itself.
        let mut dev = dev;
        loop_own(sid, mac, &mut dev.tx);
        dev.tx.extend(dadtx);
        // A tun device's neighbour discovery stays inside: its frames are shown where they leave.
        if !l3 && crate::packet::on(at.ns) { for f in &dev.tx { crate::packet::tap(&at, f, true); } }
        // Stack lock released: the bridge's own frames enter the switch.
        if kind == VifKind::Bridge {
            for f in &dev.tx { VSTATS[sid as usize].tx(f.len()); }
            if !dev.tx.is_empty() { crate::l2::forward(sid, sid, dev.tx); }
            continue;
        }
        if let (VifKind::Vlan(id), Some(low)) = (kind, peer) {
            for f in dev.tx { VSTATS[sid as usize].tx(f.len()); vlan_out(low, id, f); }
            continue;
        }
        if let (VifKind::Macvlan(mode), Some(low)) = (kind, peer) {
            for f in dev.tx { VSTATS[sid as usize].tx(f.len()); macvlan_out(sid, low, mode, f); }
            continue;
        }
        if kind == VifKind::Vxlan {
            for f in &dev.tx { VSTATS[sid as usize].tx(f.len()); crate::vxlan::out(sid, f); }
            continue;
        }
        if kind == VifKind::Dummy {
            for f in &dev.tx { VSTATS[sid as usize].tx(f.len()); }
            continue;
        }
        // A veth end hands its frames to the other end.
        if let Some(p) = peer {
            if dev.tx.is_empty() { continue; }
            for f in &dev.tx { VSTATS[sid as usize].tx(f.len()); }
            let mut v = VIFS.lock();
            let mtu_ok = |f: &Vec<u8>, m: usize| f.len() <= m + 14;
            if let Some(x) = v.get_mut(p as usize).and_then(|x| x.as_mut()) {
                if x.admin_up && x.kind == VifKind::Veth {
                    let m = x.mtu as usize;
                    for f in dev.tx {
                        let st = &VSTATS[p as usize];
                        if x.rxq.len() < RXQ_CAP && mtu_ok(&f, m) && x.rxq.try_reserve(1).is_ok() { st.rx(f.len()); x.rxq.push_back(f); }
                        else { st.rx_drop.fetch_add(1, Ordering::Relaxed); }
                    }
                    x.pending = true;
                    drop(v);
                    drivers::netdev::kick();
                }
            }
            continue;
        }
        // Stack lock released: hand the frames to tundev.
        if h == NO_TUN { continue; }
        for f in dev.tx {
            if f.len() < 14 { continue; }
            if !l3 { VSTATS[sid as usize].tx(f.len()); tundev::deliver(h, f); continue; }
            let et = u16::from_be_bytes([f[12], f[13]]);
            if let Some(na) = if et == 0x86dd { tun_ns_proxy(&f, peer_mac(mac)) } else { None } {
                if !na.is_empty() {
                    let mut v = VIFS.lock();
                    if let Some(x) = v[sid as usize].as_mut() { if x.rxq.len() < RXQ_CAP { x.rxq.push_back(na); x.pending = true; } }
                    drop(v);
                    drivers::netdev::kick();
                }
            } else if et == 0x0806 && f.len() >= 42 && f[20..22] == [0, 1] {
                // ARP request for the peer: the fd's reader never sees L2.
                let pm = peer_mac(mac);
                let Some(mut r) = crate::try_zeroed_vec(42) else { continue };
                r[0..6].copy_from_slice(&f[22..28]);
                r[6..12].copy_from_slice(&pm);
                r[12..14].copy_from_slice(&[0x08, 0x06]);
                r[14..20].copy_from_slice(&f[14..20]);
                r[20..22].copy_from_slice(&[0, 2]);
                r[22..28].copy_from_slice(&pm);
                r[28..32].copy_from_slice(&f[38..42]);
                r[32..38].copy_from_slice(&f[22..28]);
                r[38..42].copy_from_slice(&f[28..32]);
                let mut v = VIFS.lock();
                if let Some(x) = v[sid as usize].as_mut() { if x.rxq.len() < RXQ_CAP { x.rxq.push_back(r); x.pending = true; } }
                drop(v);
                drivers::netdev::kick();
            } else if et == 0x0800 || et == 0x86dd {
                if crate::packet::on(at.ns) { crate::packet::tap(&at, &f, true); }
                VSTATS[sid as usize].tx(f.len() - 14);
                let mut f = f;
                f.drain(..14); // the reader gets the IP packet: no second buffer
                tundev::deliver(h, f);
            }
        }
    }
    crate::vxlan::rx();
}

// ── SIOCSIF* on an interface of the caller's namespace ──────────────────────

/// SIOCSIFFLAGS/ADDR/NETMASK/MTU for a tun/tap named in `ifr` in `ns`.
/// `None` = no such tun/tap here (the caller falls through to `lo` / ENODEV).
pub fn sock_set(ns: u16, cmd: u32, ifr: &[u8; 40]) -> Option<i32> {
    let mut nm = [0u8; 16];
    nm[..15].copy_from_slice(&ifr[..15]);
    let n = name_len(&nm);
    let sid = {
        let nss = NETNS.lock();
        let v = VIFS.lock();
        let st = nss.get(&ns)?;
        st.sids.iter().copied().find(|&s| v[s as usize].as_ref()
            .map_or(false, |x| is_tun_kind(x.kind) && x.name[..name_len(&x.name)] == nm[..n]))?
    };
    if !sched::caps::ns_capable_in(sched::ns::owner_userns(1, ns), CAP_NET_ADMIN) { return Some(-1); }
    let mut new_addr: Option<Vec<([u8; 4], u8)>> = None;
    {
        let mut v = VIFS.lock();
        let most = v[sid as usize].as_ref().map_or(65535, |x| mtu_most(&v, x.kind, x.peer));
        let x = v[sid as usize].as_mut()?;
        match cmd {
            0x8914 => { // SIFFLAGS
                let f = u16::from_ne_bytes([ifr[16], ifr[17]]);
                x.admin_up = f & 1 != 0;
                if !x.admin_up { x.rxq.clear(); x.rxsrc.clear(); x.own.clear(); }
            }
            0x8916 | 0x891c => { // SIFADDR / SIFNETMASK
                let a = [ifr[20], ifr[21], ifr[22], ifr[23]];
                if cmd == 0x8916 && u16::from_ne_bytes([ifr[16], ifr[17]]) != 2 { return Some(-97); }
                let cur = x.addrs.first().copied().unwrap_or(([0; 4], 24));
                let new = if cmd == 0x8916 { crate::addrcheck::v4_addr(a).map(|a| (a, cur.1)) }
                          else { crate::addrcheck::v4_mask(a).map(|p| (cur.0, p)) };
                let new = match new { Ok(n) => n, Err(e) => return Some(-e) };
                x.addrs.clear();
                // 0.0.0.0 takes the address away (Linux inet_insert_ifa).
                if cmd != 0x8916 || a != [0; 4] { x.addrs.push(new); }
                new_addr = Some(x.addrs.clone());
            }
            0x8922 => { // SIFMTU
                let m = i32::from_ne_bytes([ifr[16], ifr[17], ifr[18], ifr[19]]);
                if !(68..=65535).contains(&m) { return Some(-22); }
                if m as u32 > most { return Some(-mtu_errno(&v, sid)); }
                x.mtu = m as u32;
                mtu_above(&mut v, sid);
            }
            _ => return Some(-95),
        }
        sync_carriers(&mut v);
    }
    // VIFS released: stack lock alone.
    if let Some(a) = new_addr { sync_addrs(sid, &a); }
    drivers::netdev::kick();
    crate::nlsock::poll_notify(); // NEWLINK / NEWADDR / DELADDR before the ioctl returns
    Some(0)
}

/// Does `ns` have any tun/tap interface?
pub(crate) fn has_vifs(ns: u16) -> bool {
    let nss = NETNS.lock();
    let v = VIFS.lock();
    nss.get(&ns).map_or(false, |st| st.sids.iter().any(|&s| v[s as usize].as_ref().map_or(false, |x| is_tun_kind(x.kind))))
}

/// The tun/tap interfaces of `ns` as netlink/ioctl links.
pub(crate) fn links(ns: u16) -> Vec<rtnetlink::Link> {
    let nss = NETNS.lock();
    let v = VIFS.lock();
    let mut out = Vec::new();
    if let Some(st) = nss.get(&ns) {
        for &s in st.sids.iter() {
            let Some(x) = v[s as usize].as_ref() else { continue };
            if !is_tun_kind(x.kind) { continue; }
            out.push(rtnetlink::Link {
                index: x.ifindex,
                name: alloc::string::String::from(core::str::from_utf8(&x.name[..name_len(&x.name)]).unwrap_or("?")),
                mac: x.mac, mtu: x.mtu, up: x.admin_up,
                running: x.running(), oper: x.oper(),
                tap: true, loopback: false,
                addr: if x.admin_up { x.addrs.first().copied() } else { None },
                more: if x.admin_up { x.addrs.iter().skip(1).copied().collect() } else { Vec::new() },
                veth: x.kind == VifKind::Veth,
                master: if x.master != NO_PEER { v.get(x.master as usize).and_then(|m| m.as_ref()).map_or(0, |m| m.ifindex) } else { 0 },
                br: if x.kind == VifKind::Bridge { let c = crate::l2::cfg_get(s); Some((c.ageing, c.fwd_delay, c.stp, c.vlan)) } else { None },
                peer: link_below(&v, x),
                vlan: if let VifKind::Vlan(id) = x.kind { Some(id) } else { None }, dummy: x.kind == VifKind::Dummy,
                over: match x.kind {
                    VifKind::Macvlan(m) => Some(rtnetlink::Over::Macvlan(m)),
                    VifKind::Vxlan => crate::vxlan::opts(s).map(rtnetlink::Over::Vxlan),
                    _ => None,
                },
            });
        }
    }
    out
}

// ── rtnetlink writes on an interface of the caller's namespace ──────────────

use rtnetlink::RtOp;

fn net_of(a: [u8; 4], p: u8) -> u32 {
    let m = if p == 0 { 0 } else { u32::MAX << (32 - p.min(32) as u32) };
    u32::from_be_bytes(a) & m
}

/// Push the vif's address list into its smoltcp stack (VIFS released).
fn sync_addrs(sid: Sid, addrs: &[([u8; 4], u8)]) {
    let v6 = addrs6_of(sid);
    if let Some(s) = stack_for(sid).as_mut() {
        s.interface.update_ip_addrs(|v| {
            v.clear();
            for &(a, p) in addrs { let _ = v.push(IpCidr::new(IpAddress::v4(a[0], a[1], a[2], a[3]), p)); }
            for &(a, p) in &v6 { let _ = v.push(IpCidr::new(IpAddress::Ipv6(smoltcp::wire::Ipv6Address(a)), p)); }
        });
    }
}

/// The modified EUI-64 link-local address of a MAC.
pub(crate) fn ll_from_mac(m: [u8; 6]) -> [u8; 16] {
    [0xfe, 0x80, 0, 0, 0, 0, 0, 0, m[0] ^ 2, m[1], m[2], 0xff, 0xfe, m[3], m[4], m[5]]
}

/// Every v6 address a vif holds (DAD state not applied): link-local while up, then the static ones.
fn all6_of(sid: Sid) -> (Vec<([u8; 16], u8)>, bool) {
    let v = VIFS.lock();
    let Some(x) = v[sid as usize].as_ref() else { return (Vec::new(), false) };
    let mut o = Vec::new();
    if is_tun_kind(x.kind) && x.admin_up && !sched::ns::ipv6_disabled(x.netns, &x.name[..name_len(&x.name)]) { o.push((ll_from_mac(x.mac), 64)); }
    o.extend(x.addrs6.iter().copied());
    let nm = &x.name[..name_len(&x.name)];
    let on = sched::ns::ipv6_conf(x.netns, nm, "accept_dad") != 0 && sched::ns::ipv6_conf(x.netns, nm, "dad_transmits") != 0;
    (o, x.admin_up && !matches!(x.kind, VifKind::Tun | VifKind::Dummy) && on)
}

/// Probes `dad_transmits` asks for on `sid`.
fn dad_probes(sid: Sid) -> u8 {
    let v = VIFS.lock();
    v[sid as usize].as_ref().map_or(1, |x| sched::ns::ipv6_conf(x.netns, &x.name[..name_len(&x.name)], "dad_transmits").clamp(1, 64) as u8)
}

/// `/proc/net/if_inet6` lines of the initial namespace's tun/tap/veth/bridge links.
pub(crate) fn proc_if_inet6(out: &mut impl core::fmt::Write, ns: u16) {
    for a in addrs6(ns) {
        let name = sid_by_ifindex(ns, a.index).and_then(|s| {
            let v = VIFS.lock();
            v[s as usize].as_ref().map(|x| alloc::string::String::from_utf8_lossy(&x.name[..name_len(&x.name)]).into_owned())
        }).unwrap_or_default();
        for b in a.addr { let _ = write!(out, "{:02x}", b); }
        let scope = match a.scope { 254 => 0x10, 253 => 0x20, _ => 0 };
        let _ = writeln!(out, " {:02x} {:02x} {:02x} {:02x} {:>8}", a.index, a.prefix, scope, a.flags, name);
    }
}

// ── Duplicate address detection (RFC 4862) ──────────────────────────────────
// An L2 vif (tap/veth/bridge) holds a new address out of its stack while it is
// tentative: one NS from `::` to the solicited-node group, then DAD_MS of
// silence. A NA for the target, or another node's NS from `::` for it, makes the
// address DADFAILED. An IFF_TUN link is NOARP: Linux skips DAD there too.
const DAD_MS: u64 = 1000;
const IFA_F_TENTATIVE: u32 = 0x40;
const IFA_F_DADFAILED: u32 = 0x800;
#[derive(Clone, Copy, PartialEq)]
enum DadSt { New, Sent(u8, u64), Done, Failed }
struct Dad { sid: Sid, addr: [u8; 16], st: DadSt, nodad: bool }
static DAD: Mutex<Vec<Dad>> = Mutex::new(Vec::new());

fn dad_state(sid: Sid, addr: &[u8; 16]) -> DadSt {
    DAD.lock().iter().find(|d| d.sid == sid && d.addr == *addr).map_or(DadSt::Done, |d| d.st)
}
/// IFA_F_* for an address of `sid`.
fn dad_flags(sid: Sid, addr: &[u8; 16]) -> u32 {
    match dad_state(sid, addr) {
        DadSt::New | DadSt::Sent(..) => IFA_F_TENTATIVE,
        DadSt::Failed => IFA_F_TENTATIVE | IFA_F_DADFAILED,
        DadSt::Done => 0,
    }
}

/// The addresses the vif's stack may use: all but the tentative and failed ones.
pub(crate) fn addrs6_of(sid: Sid) -> Vec<([u8; 16], u8)> {
    let (all, dad) = all6_of(sid);
    let mut t = DAD.lock();
    if !dad { t.retain(|d| d.sid != sid || d.nodad); return all; }
    for &(a, _) in &all { if !t.iter().any(|d| d.sid == sid && d.addr == a) { t.push(Dad { sid, addr: a, st: DadSt::New, nodad: false }); } }
    t.retain(|d| d.sid != sid || all.iter().any(|&(a, _)| a == d.addr));
    all.into_iter().filter(|&(a, _)| t.iter().find(|d| d.sid == sid && d.addr == a).map_or(true, |d| d.st == DadSt::Done)).collect()
}

fn icmp6_sum(src: &[u8], dst: &[u8], p: &[u8]) -> u16 {
    let sum = |b: &[u8]| -> u32 { b.chunks(2).map(|c| ((c[0] as u32) << 8) | *c.get(1).unwrap_or(&0) as u32).sum() };
    let mut s: u32 = sum(src) + sum(dst) + p.len() as u32 + 58 + sum(p);
    while s >> 16 != 0 { s = (s & 0xffff) + (s >> 16); }
    !(s as u16)
}

/// Advance DAD for `sid`: conflicts seen in `rx`, new NS to send, timers. Returns the
/// NS frames to transmit and whether the stack's address list changed.
fn dad_step(sid: Sid, mac: [u8; 6], rx: &VecDeque<Vec<u8>>, now_ms: u64, next_ms: &mut Option<u64>) -> (Vec<Vec<u8>>, bool) {
    let _ = addrs6_of(sid); // registers new addresses
    let probes = dad_probes(sid);
    let mut t = DAD.lock();
    let mut out = Vec::new();
    let mut changed = false;
    for f in rx.iter() {
        if f.len() < 14 + 40 + 24 || f[12] != 0x86 || f[13] != 0xdd || f[14 + 6] != 58 || f[14 + 7] != 255 { continue; }
        let ty = f[14 + 40];
        let unspec_ns = ty == 135 && f[14 + 8..14 + 24].iter().all(|&b| b == 0);
        if !(ty == 136 || unspec_ns) { continue; }
        let tgt = &f[14 + 48..14 + 64];
        for d in t.iter_mut().filter(|d| d.sid == sid && matches!(d.st, DadSt::New | DadSt::Sent(..)) && d.addr == tgt) {
            d.st = DadSt::Failed; changed = true;
        }
    }
    for d in t.iter_mut().filter(|d| d.sid == sid) {
        let sent = match d.st {
            DadSt::New => Some(0u8),
            DadSt::Sent(n, dl) if now_ms >= dl && n < probes => Some(n),
            DadSt::Sent(_, dl) if now_ms >= dl => { d.st = DadSt::Done; changed = true; None }
            _ => None,
        };
        if let Some(n) = sent {
            let mut f = alloc::vec![0u8; 14 + 40 + 24];
            f[0..2].copy_from_slice(&[0x33, 0x33]);
            f[2] = 0xff; f[3..6].copy_from_slice(&d.addr[13..16]);
            f[6..12].copy_from_slice(&mac);
            f[12] = 0x86; f[13] = 0xdd;
            f[14] = 0x60; f[18] = 0; f[19] = 24; f[20] = 58; f[21] = 255;
            f[38] = 0xff; f[39] = 0x02; f[49] = 1; f[50] = 0xff; f[51..54].copy_from_slice(&d.addr[13..16]);
            f[54] = 135;
            f[62..78].copy_from_slice(&d.addr);
            let c = icmp6_sum(&f[22..38], &f[38..54], &f[54..78]);
            f[56..58].copy_from_slice(&c.to_be_bytes());
            out.push(f);
            d.st = DadSt::Sent(n + 1, now_ms + DAD_MS);
        }
        if let DadSt::Sent(_, dl) = d.st {
            if now_ms < dl { let w = dl - now_ms; *next_ms = Some(next_ms.map_or(w, |n| n.min(w))); }
        }
    }
    (out, changed)
}

/// IFF_TUN is NOARP, the reader cannot answer neighbour discovery: a NS the stack sent
/// for the peer is answered here (NA with the peer MAC), as the ARP request is.
fn tun_ns_proxy(f: &[u8], pm: [u8; 6]) -> Option<Vec<u8>> {
    if f.len() < 14 + 40 + 24 || f[12] != 0x86 || f[13] != 0xdd || f[14 + 6] != 58 || f[14 + 40] != 135 { return None; }
    if f[14 + 8..14 + 24].iter().all(|&b| b == 0) { return Some(Vec::new()); } // DAD NS: swallowed
    let mut r = alloc::vec![0u8; 14 + 40 + 32];
    r[0..6].copy_from_slice(&f[6..12]);
    r[6..12].copy_from_slice(&pm);
    r[12] = 0x86; r[13] = 0xdd;
    r[14] = 0x60; r[19] = 32; r[20] = 58; r[21] = 255;
    r[22..38].copy_from_slice(&f[14 + 48..14 + 64]);
    r[38..54].copy_from_slice(&f[14 + 8..14 + 24]);
    r[54] = 136; r[58] = 0x60;
    r[62..78].copy_from_slice(&f[14 + 48..14 + 64]);
    r[78] = 2; r[79] = 1; r[80..86].copy_from_slice(&pm);
    let c = icmp6_sum(&r[22..38], &r[38..54], &r[54..86]);
    r[56..58].copy_from_slice(&c.to_be_bytes());
    Some(r)
}

/// Re-push a vif's address list (after link state or address changes).
fn resync(sid: Sid) {
    let a = { let v = VIFS.lock(); v[sid as usize].as_ref().map(|x| x.addrs.clone()) };
    if let Some(a) = a { sync_addrs(sid, &a); }
}

/// IPv6 addresses of the tun/tap/veth/bridge links of `ns` (rtnetlink view).
pub(crate) fn addrs6(ns: u16) -> Vec<rtnetlink::A6> {
    let nss = NETNS.lock();
    let mut out = Vec::new();
    let Some(st) = nss.get(&ns) else { return out };
    let sids: Vec<Sid> = st.sids.iter().copied().collect();
    let idx: Vec<(Sid, u32)> = { let v = VIFS.lock(); sids.iter().filter_map(|&s| v[s as usize].as_ref().filter(|x| is_tun_kind(x.kind)).map(|x| (s, x.ifindex))).collect() };
    drop(nss);
    for (s, i) in idx {
        let _ = addrs6_of(s);
        for (a, p) in all6_of(s).0 {
            let ll = a[0] == 0xfe && a[1] == 0x80;
            out.push(rtnetlink::A6 { index: i, addr: a, prefix: p, scope: if ll { 253 } else { 0 }, flags: 0x80 | dad_flags(s, &a) });
        }
    }
    out
}

/// Connected IPv6 routes of the vifs of `ns`.
pub(crate) fn routes6(ns: u16) -> Vec<rtnetlink::R6> {
    let mut out = Vec::new();
    for a in addrs6(ns) {
        let mut d = a.addr; let p = a.prefix;
        for (i, b) in d.iter_mut().enumerate() { let keep = (p as i32 - i as i32 * 8).clamp(0, 8) as u32; *b &= if keep == 0 { 0 } else { 0xffu8 << (8 - keep) }; }
        out.push(rtnetlink::R6 { dst: d, plen: p, gw: None, oif: a.index, metric: 256, proto: 2 });
    }
    {
        let sids = sids_of(ns); // NETNS before VIFS: never take NETNS with VIFS held
        let v = VIFS.lock();
        for s in sids {
            let Some(x) = v[s as usize].as_ref() else { continue };
            for &(d, p, g, m) in &x.routes6 { out.push(rtnetlink::R6 { dst: d, plen: p, gw: (g != [0; 16]).then_some(g), oif: x.ifindex, metric: m, proto: 3 }); }
        }
    }
    out
}

/// The vif of `ns` a v6 destination leaves through.
pub(crate) fn route6_in_ns(ns: u16, dst: [u8; 16]) -> Option<Sid> { route6_via(ns, dst, None) }

/// `route6_in_ns` among the routes over `only`, when one is given.
pub(crate) fn route6_via(ns: u16, dst: [u8; 16], only: Option<Sid>) -> Option<Sid> { best6(ns, dst, only).map(|r| r.sid) }

/// An IPv6 route over a vif.
pub(crate) struct Via6 { pub plen: u8, pub metric: u32, pub sid: Sid, pub ifindex: u32, pub gw: Option<[u8; 16]> }

/// The route to `dst` over the vifs of `ns`, or over `only`, that are up: the longest prefix, on-link or static, then the lowest metric.
pub(crate) fn best6(ns: u16, dst: [u8; 16], only: Option<Sid>) -> Option<Via6> {
    let mut best: Option<Via6> = None;
    for sid in sids_of(ns).into_iter().filter(|&s| only.map_or(true, |o| o == s)) {
        let on_link = addrs6_of(sid);
        let v = VIFS.lock();
        let Some(x) = v[sid as usize].as_ref().filter(|x| x.admin_up) else { continue };
        let on_link = on_link.iter().filter(|(a, _)| !crate::ip6::is_link_local(a)).map(|&(a, p)| (a, p, [0; 16], 256));
        for (d, plen, g, metric) in on_link.chain(x.routes6.iter().copied()) {
            if pfx_match(&d, &dst, plen) && best.as_ref().map_or(true, |b| plen > b.plen || (plen == b.plen && metric < b.metric)) {
                best = Some(Via6 { plen, metric, sid, ifindex: x.ifindex, gw: (g != [0; 16]).then_some(g) });
            }
        }
    }
    best
}

fn sids_of(ns: u16) -> Vec<Sid> { NETNS.lock().get(&ns).map_or(Vec::new(), |st| st.sids.iter().copied().collect()) }

fn pfx_match(net: &[u8; 16], a: &[u8; 16], p: u8) -> bool {
    let full = (p / 8) as usize;
    net[..full] == a[..full] && (p % 8 == 0 || (net[full] ^ a[full]) >> (8 - p % 8) == 0)
}

/// Delete the IPv6 route over a link of `ns` that a delete without a device means, the one with the lowest metric. The
/// link may be down: its routes stay. False: no link has it.
fn del_route6(ns: u16, op: &RtOp) -> bool {
    let RtOp::DelRoute6 { dst, plen, gw, oif: 0, metric } = op else { return false };
    let sids = sids_of(ns);
    let sid = {
        let mut v = VIFS.lock();
        let hit = sids.into_iter().filter_map(|s| {
            let x = v[s as usize].as_ref().filter(|x| x.netns == ns && is_tun_kind(x.kind))?;
            let is = |r: &([u8; 16], u8, [u8; 16], u32)| r.0 == *dst && r.1 == *plen && gw.map_or(true, |g| r.2 == g) && metric.map_or(true, |m| r.3 == m);
            x.routes6.iter().enumerate().filter(|(_, r)| is(r)).map(|(i, r)| (r.3, s, i)).min()
        }).min();
        let Some((_, s, i)) = hit else { return false };
        if let Some(x) = v[s as usize].as_mut() { x.routes6.remove(i); }
        s
    };
    resync_routes(ns, sid);
    drivers::netdev::kick();
    true
}

/// Apply an IPv6 gateway-route write to a vif of `ns`; None when `oif`/gateway names no vif of ours.
fn rtnl_route6(ns: u16, op: RtOp) -> Option<i32> {
    let sid;
    {
        let (add, dst, plen, gw, oif, metric, excl, replace) = match &op {
            RtOp::AddRoute6 { dst, plen, gw, oif, metric, excl, replace } => (true, *dst, *plen, *gw, *oif, Some(*metric), *excl, *replace),
            RtOp::DelRoute6 { dst, plen, gw, oif, metric } => (false, *dst, *plen, *gw, *oif, *metric, false, false),
            _ => return None,
        };
        let sids = sids_of(ns);
        let routes = NETNS.lock().get(&ns).map_or(Vec::new(), |st| st.routes.clone());
        let mut v = VIFS.lock();
        let by_oif = if oif != 0 { sids.iter().copied().find(|&s| v[s as usize].as_ref().map_or(false, |x| x.ifindex == oif && is_tun_kind(x.kind))) } else { None };
        if oif != 0 && by_oif.is_none() { return None; }
        let sd = match (by_oif, gw) {
            (Some(s), _) => s,
            (None, Some(g)) => {
                let hit = sids.iter().copied().find(|&s| v[s as usize].as_ref().map_or(false, |x| is_tun_kind(x.kind)
                    && x.addrs6.iter().any(|&(a, p)| !crate::ip6::is_link_local(&g) && pfx_match(&a, &g, p))));
                match hit { Some(s) => s, None => return Some(if crate::ip6::is_link_local(&g) { 22 } else { 101 }) }
            }
            (None, None) => return None,
        };
        sid = sd;
        let x = v[sd as usize].as_mut()?;
        if add {
            let g = match gw {
                Some(g) => {
                    if !crate::ip6::is_link_local(&g) && !x.addrs6.iter().any(|&(a, p)| pfx_match(&a, &g, p)) { return Some(101); }
                    g
                }
                None => {
                    // Connected routes come from the addresses; pasta/ip re-add them when duplicating a host's table.
                    if crate::ip6::is_link_local(&dst) || dst[0] == 0xff
                        || x.addrs6.iter().any(|&(a, p)| p == plen && pfx_match(&a, &dst, p)) { return Some(0); }
                    [0; 16]
                }
            };
            let m = metric.unwrap_or(1024);
            if let Some(i) = x.routes6.iter().position(|r| r.0 == dst && r.1 == plen && r.3 == m) {
                if replace && !excl { x.routes6.remove(i); } else { return Some(17); }
            }
            if x.routes6.len() >= 32 || stack_full(&routes, sd, &x.addrs, x.routes6.len() + 1) { return Some(105); }
            x.routes6.push((dst, plen, g, m));
        } else {
            let Some(i) = x.routes6.iter().position(|r| r.0 == dst && r.1 == plen && gw.map_or(true, |g| r.2 == g) && metric.map_or(true, |m| r.3 == m)) else { return Some(3) };
            x.routes6.remove(i);
        }
    }
    resync_routes(ns, sid);
    drivers::netdev::kick();
    Some(0)
}

/// Is a route write in the initial namespace one over a virtual link, named or (a new route) found by its gateway, and not over
/// a NIC?
fn over_vif6(op: &RtOp) -> bool {
    let (RtOp::AddRoute6 { gw, oif, .. } | RtOp::DelRoute6 { gw, oif, .. }) = op else { return false };
    if *oif != 0 { return sid_by_ifindex(0, *oif).is_some(); }
    matches!(op, RtOp::AddRoute6 { .. }) && gw.is_some_and(|g| !crate::ip6::is_link_local(&g) && crate::ip6::route_any(smoltcp::wire::Ipv6Address(g)).is_some_and(|s| s >= FIRST_DYN))
}

fn resync_routes(ns: u16, sid: Sid) {
    let routes = NETNS.lock().get(&ns).map_or(Vec::new(), |st| st.routes.clone());
    sync_routes(sid, &routes);
}

/// The sid of the vif of `ns` with interface index `index`.
pub(crate) fn sid_by_ifindex(ns: u16, index: u32) -> Option<Sid> {
    let nss = NETNS.lock();
    let v = VIFS.lock();
    sid_of_index(nss.get(&ns)?, &v, index)
}

fn rtnl_addr6(ns: u16, op: RtOp) -> Option<i32> {
    let mut nodad = false;
    let (index, addr, prefix, add, excl) = match op {
        RtOp::AddAddr6 { index, addr, prefix, excl, flags, .. } => { nodad = flags & 0x02 != 0; (index, addr, prefix, true, excl) }
        RtOp::DelAddr6 { index, addr, prefix } => (index, addr, prefix, false, false),
        _ => return None,
    };
    let sid = sid_by_ifindex(ns, index)?;
    {
        let mut v = VIFS.lock();
        let x = v[sid as usize].as_mut()?;
        if add {
            if addr == [0; 16] || addr[0] == 0xff { return Some(22); }
            if x.addrs6.iter().any(|&(a, _)| a == addr) { return Some(if excl { 17 } else { 0 }); }
            if x.addrs6.len() >= 5 { return Some(105); }
            x.addrs6.push((addr, prefix));
            if nodad { DAD.lock().push(Dad { sid, addr, st: DadSt::Done, nodad: true }); }
        } else {
            let Some(i) = x.addrs6.iter().position(|&(a, p)| a == addr && (prefix == 0 || p == prefix)) else { return Some(99) };
            let gone = x.addrs6.remove(i).0;
            DAD.lock().retain(|d| !(d.sid == sid && d.addr == gone));
        }
    }
    resync(sid);
    drivers::netdev::kick();
    Some(0)
}

const _: () = assert!(vifsel::STACK_ROUTES == smoltcp::iface::ROUTE_CAPACITY);

/// Rebuild the stack's routes from the namespace's route list and the link's IPv6 routes. Whoever adds a route sees to it
/// that the stack holds them all (`stack_full`).
fn sync_routes(sid: Sid, routes: &[vifsel::Route]) {
    if sid < FIRST_DYN { return; } // a NIC: its configuration sets them
    if let Some(s) = stack_for(sid).as_mut() {
        s.interface.routes_mut().update(|t| {
            t.clear();
            let (v4, v6) = VIFS.lock()[sid as usize].as_ref()
                .map_or((Vec::new(), Vec::new()), |x| (vifsel::stack_routes(routes, sid, &x.addrs), x.routes6.clone()));
            for r in v4 {
                let via_router = r.gw.map_or(smoltcp::iface::Route::ON_LINK, |g| IpAddress::v4(g[0], g[1], g[2], g[3]));
                let _ = t.push(smoltcp::iface::Route {
                    cidr: IpCidr::new(IpAddress::v4(r.dst[0], r.dst[1], r.dst[2], r.dst[3]), r.prefix), via_router, preferred_until: None, expires_at: None,
                });
            }
            let v6: Vec<_> = v6.into_iter().map(|(d, p, g, m)| (d, p, (g != [0; 16]).then_some(g), m)).collect();
            for r in crate::ip6::stack_routes(&v6) { let _ = t.push(r); }
        });
    }
}

/// Would the stack of `sid` hold less than the IPv4 routes `routes` and `v6` IPv6 routes over it?
fn stack_full(routes: &[vifsel::Route], sid: Sid, addrs: &[([u8; 4], u8)], v6: usize) -> bool {
    vifsel::stack_routes(routes, sid, addrs).len() + v6 > vifsel::STACK_ROUTES
}

fn sid_of_index(st: &NetNsState, v: &vifsel::VifTable, index: u32) -> Option<Sid> {
    st.sids.iter().copied().find(|&s| v[s as usize].as_ref().map_or(false, |x| is_tun_kind(x.kind) && x.ifindex == index))
}

/// One rtnetlink write at a time, as on Linux: the room in a stack's route table is looked up and used in separate steps.
static RTNL: sched::ksync::KMutex<()> = sched::ksync::KMutex::new(());

/// Apply a parsed rtnetlink write to a tun/tap of `ns`. 0 or a positive errno.
pub(crate) fn rtnl_apply(ns: u16, op: RtOp) -> i32 {
    if !sched::caps::ns_capable_in(sched::ns::owner_userns(1, ns), CAP_NET_ADMIN) { return 1; }
    let _f = sched::ksync::MustFinish::new();
    let _one = RTNL.lock();
    match op {
        RtOp::AddAddr6 { .. } | RtOp::DelAddr6 { .. } if sid_by_ifindex(ns, match &op { RtOp::AddAddr6 { index, .. } | RtOp::DelAddr6 { index, .. } => *index, _ => 0 }).is_some() => rtnl_addr6(ns, op).unwrap_or(19),
        RtOp::DelRoute6 { oif: 0, .. } if del_route6(ns, &op) => 0,
        RtOp::DelRoute6 { oif: 0, .. } if ns != 0 => 3, // ESRCH
        RtOp::AddRoute6 { .. } | RtOp::DelRoute6 { .. } if ns != 0 || over_vif6(&op) => rtnl_route6(ns, op).unwrap_or(19),
        RtOp::AddAddr6 { .. } | RtOp::DelAddr6 { .. } | RtOp::AddRoute6 { .. } | RtOp::DelRoute6 { .. } => crate::ip6::apply(ns, op),
        RtOp::SetLink { index, up, mtu, mac, name, master, ns: nsel } => {
            let sid;
            {
                let nss = NETNS.lock();
                let mut v = VIFS.lock();
                let Some(st) = nss.get(&ns) else { return 19 };
                let Some(sd) = sid_of_index(st, &v, index) else { return 19 };
                sid = sd;
                if let Some(m) = mtu {
                    if !(68..=65535).contains(&m) { return 22; }
                    if v[sid as usize].as_ref().is_some_and(|x| m > mtu_most(&v, x.kind, x.peer)) { return mtu_errno(&v, sid); }
                }
                // Two MACVLAN links on one interface can't have one address, nor can it be that interface's own.
                if let (Some(m), Some(x)) = (mac, v[sid as usize].as_ref()) {
                    if matches!(x.kind, VifKind::Macvlan(_)) && x.mac != m && x.peer != NO_PEER {
                        let below = if x.peer < FIRST_DYN { drivers::netdev::get(x.peer as usize - 1).and_then(|n| n.mac()) }
                                    else { v[x.peer as usize].as_ref().map(|b| b.mac) };
                        if below == Some(m) || macvlan_at(&v, x.peer, m) { return 98; } // EADDRINUSE
                    }
                }
                if let Some(n) = name.as_ref() {
                    if n.is_empty() || n.len() > 15 { return 22; }
                    if v[sid as usize].as_ref().map_or(false, |x| x.admin_up) { return 16; } // EBUSY
                    let dup = st.sids.iter().any(|&o| o != sid && v[o as usize].as_ref()
                        .map_or(false, |x| &x.name[..name_len(&x.name)] == n.as_bytes()));
                    if dup { return 17; }
                }
                let x = v[sid as usize].as_mut().unwrap();
                if let Some(m) = mtu { x.mtu = m; mtu_above(&mut v, sid); }
                let x = v[sid as usize].as_mut().unwrap();
                if let Some(m) = mac { x.mac = m; x.report.addr_type = 3; x.report.settled = true; }
                if let Some(n) = name.as_ref() { x.report.name_type = 4; x.name = [0; 16]; x.name[..n.len()].copy_from_slice(n.as_bytes()); }
                if let Some(u) = up { x.admin_up = u; if !u { x.rxq.clear(); x.rxsrc.clear(); x.own.clear(); } }
                sync_carriers(&mut v);
            }
            if let Some(m) = mac {
                if let Some(s) = stack_for(sid).as_mut() {
                    let _ = s.interface.set_hardware_addr(HardwareAddress::Ethernet(EthernetAddress(m)));
                }
            }
            if let Some(m) = master {
                let e = if m == 0 { release(sid, None) } else { enslave(ns, sid, m) };
                if e != 0 { return e; }
            }
            // IFLA_NET_NS_FD / IFLA_NET_NS_PID: move the link to another netns
            // (Linux `dev_change_net_namespace`: leaves its bridge, goes down,
            // loses its addresses, gets a new ifindex there).
            if !matches!(nsel, rtnetlink::PeerNs::Same) {
                let _f = sched::ksync::MustFinish::new();
                let tref = match resolve_peer_ns(&nsel, ns) { Ok(n) => n, Err(e) => return e };
                let tns = tref.id();
                if tns != ns {
                    let e = move_link(ns, sid, tns);
                    if e != 0 { return e; }
                }
            }
            resync(sid);
            drivers::netdev::kick();
            0
        }
        RtOp::NewVeth { name, mtu, mac, up, master, peer } => veth_create(ns, name, mtu, mac, up, master, peer),
        RtOp::NewBridge { name, mtu, mac, up, opts } => bridge_create(ns, name, mtu, mac, up, opts),
        RtOp::NewPlain { name, mtu, mac, up, what, ns: nsel } => plain_create(ns, name, mtu, mac, up, what, nsel),
        RtOp::DelLink { index } => link_delete(ns, index),
        // Linux takes an address of 0.0.0.0 and keeps nothing (__inet_insert_ifa).
        RtOp::AddAddr { index, addr: [0, 0, 0, 0], .. } => if sid_by_ifindex(ns, index).is_some() { 0 } else { 19 },
        RtOp::AddAddr { index: 1, addr, prefix, excl } => crate::vif::lo_add(ns, addr, prefix, excl),
        RtOp::DelAddr { index: 1, addr, prefix } => crate::vif::lo_del(ns, addr, prefix),
        RtOp::AddAddr { index, addr, prefix, excl } => {
            let (sid, addrs);
            {
                let nss = NETNS.lock();
                let mut v = VIFS.lock();
                let Some(st) = nss.get(&ns) else { return 19 };
                let Some(sd) = sid_of_index(st, &v, index) else { return 19 };
                sid = sd;
                let x = v[sid as usize].as_mut().unwrap();
                if x.addrs.iter().any(|&(a, _)| a == addr) { return if excl { 17 } else { 0 }; }
                if x.addrs.len() >= 2 { return 105; } // ENOBUFS: smoltcp keeps two addresses
                x.addrs.push((addr, prefix));
                addrs = x.addrs.clone();
            }
            sync_addrs(sid, &addrs);
            drivers::netdev::kick();
            0
        }
        RtOp::DelAddr { index, addr, prefix } => {
            let (sid, addrs);
            {
                let nss = NETNS.lock();
                let mut v = VIFS.lock();
                let Some(st) = nss.get(&ns) else { return 19 };
                let Some(sd) = sid_of_index(st, &v, index) else { return 19 };
                sid = sd;
                let x = v[sid as usize].as_mut().unwrap();
                let Some(i) = x.addrs.iter().position(|&(a, p)| a == addr && p == prefix) else { return 99 };
                x.addrs.remove(i);
                addrs = x.addrs.clone();
            }
            sync_addrs(sid, &addrs);
            0
        }
        RtOp::NewRule { rule, prio, excl } => {
            crate::vif::claim(ns);
            crate::vif::with_rules(ns, |v| crate::rules::add(v, rule, prio, excl))
        }
        RtOp::DelRule(s) => {
            crate::vif::claim(ns);
            crate::vif::with_rules(ns, |v| crate::rules::del(v, &s))
        }
        RtOp::AddRoute { dst, prefix, gw, oif, metric, table, excl: _, replace } => {
            // A route of another table over a NIC. Its stack knows the gateway of the NIC's own configuration only.
            let nic = nic_by_index(ns, oif).filter(|_| table != crate::rules::TABLE_MAIN);
            if let Some(s) = nic {
                let Some(c) = crate::iface::rt(s - 1).cfg else { return 100 }; // ENETDOWN
                if gw.map_or_else(|| prefix < c.prefix || !c.on_link(dst), |g| c.gateway != Some(g)) { return 95; }
                crate::vif::claim(ns);
            }
            let (sid, routes);
            {
                let mut nss = NETNS.lock();
                let v = VIFS.lock();
                if nic.is_some() { nss.entry(ns).or_insert_with(|| NetNsState::new(ns)); }
                let Some(st) = nss.get_mut(&ns) else { return 3 }; // no tap here: ESRCH-like
                let on_link = |s: Sid, g: [u8; 4]| v[s as usize].as_ref()
                    .map_or(false, |x| x.addrs.iter().any(|&(a, p)| net_of(a, p) == net_of(g, p)));
                let sd = if let Some(s) = nic { s } else if oif != 0 {
                    match sid_of_index(st, &v, oif) { Some(s) => s, None => return 19 }
                } else if let Some(g) = gw {
                    match st.sids.iter().copied().find(|&s| Some(s) != st.lo && on_link(s, g)) { Some(s) => s, None => return 101 }
                } else { return 22 };
                if let Some(g) = gw { if nic.is_none() && !on_link(sd, g) { return 101; } }
                sid = sd;
                let new = vifsel::Route { dst, prefix, gw, oif: sid, metric, table };
                let direct = |r: &vifsel::Route| r.gw.is_none() && v[r.oif as usize].as_ref()
                    .is_some_and(|x| x.addrs.iter().any(|&(a, p)| p <= r.prefix && crate::rules::covers(a, p, r.dst)));
                if nic.is_none() && vifsel::clash(&st.routes, &new, direct) { return 95; }
                let same = |r: &vifsel::Route| r.table == table && r.dst == dst && r.prefix == prefix && r.metric == metric;
                if !replace && st.routes.iter().any(same) { return 17; }
                let mut next: Vec<_> = st.routes.iter().filter(|r| !same(r)).copied().collect();
                if next.len() >= 64 { return 105; }
                next.push(new);
                // What the stack of a link can't hold is refused. A NIC's stack takes none of these.
                if sid >= FIRST_DYN && v[sid as usize].as_ref().is_some_and(|x| stack_full(&next, sid, &x.addrs, x.routes6.len())) { return 105; }
                st.routes = next.clone();
                routes = next;
            }
            sync_routes(sid, &routes);
            drivers::netdev::kick();
            0
        }
        RtOp::DelRoute { dst, prefix, gw, oif, metric, table } => {
            let nic = nic_by_index(ns, oif).filter(|_| table != crate::rules::TABLE_MAIN);
            let (sid, routes);
            {
                let mut nss = NETNS.lock();
                let v = VIFS.lock();
                let Some(st) = nss.get_mut(&ns) else { return 3 };
                let want_oif = if nic.is_some() { nic } else if oif != 0 { sid_of_index(st, &v, oif) } else { None };
                if oif != 0 && want_oif.is_none() { return 19; }
                let pos = st.routes.iter().position(|r| r.table == table && r.dst == dst && r.prefix == prefix
                    && gw.map_or(true, |g| r.gw == Some(g)) && want_oif.map_or(true, |o| r.oif == o)
                    && metric.map_or(true, |m| r.metric == m));
                let Some(i) = pos else { return 3 }; // ESRCH
                sid = st.routes.remove(i).oif;
                routes = st.routes.clone();
            }
            sync_routes(sid, &routes);
            0
        }
    }
}

/// The NIC with interface index `index`; only netns 0 has any.
fn nic_by_index(ns: u16, index: u32) -> Option<Sid> {
    let sid = index.checked_sub(1).filter(|&s| ns == 0 && s >= 1 && s < FIRST_DYN as u32)? as Sid;
    drivers::netdev::get(sid as usize - 1).map(|_| sid)
}

/// The routes `ns` exports from its tun/tap interfaces: connected routes of
/// up ones plus the explicit routes.
pub(crate) fn routes(ns: u16) -> Vec<rtnetlink::RouteEnt> {
    let nics = if ns == 0 { crate::iface::nics_usable() } else { 0 };
    let nss = NETNS.lock();
    let v = VIFS.lock();
    let mut out = Vec::new();
    let Some(st) = nss.get(&ns) else { return out };
    for &s in st.sids.iter() {
        let Some(x) = v[s as usize].as_ref() else { continue };
        if !is_tun_kind(x.kind) || !x.admin_up { continue; }
        for &(a, p) in x.addrs.iter() {
            let n = net_of(a, p).to_be_bytes();
            out.push(rtnetlink::RouteEnt { dst: n, prefix: p, gw: None, oif: x.ifindex, prefsrc: Some(a), table: crate::rules::TABLE_MAIN });
        }
    }
    for r in st.routes.iter() {
        if r.oif < FIRST_DYN {
            if nics >> r.oif & 1 != 0 { out.push(rtnetlink::RouteEnt { dst: r.dst, prefix: r.prefix, gw: r.gw, oif: r.oif as u32 + 1, prefsrc: None, table: r.table }); }
            continue;
        }
        let Some(x) = v[r.oif as usize].as_ref() else { continue };
        if !x.admin_up { continue; }
        out.push(rtnetlink::RouteEnt { dst: r.dst, prefix: r.prefix, gw: r.gw, oif: x.ifindex, prefsrc: None, table: r.table });
    }
    out
}

// ── veth pairs ───────────────────────────────────────────────────────────────

/// The network namespace a peer end goes to (`IFLA_NET_NS_FD` / `IFLA_NET_NS_PID`), with a reference: hold a
/// `MustFinish` meanwhile. `cur` is the caller's own.
fn resolve_peer_ns(sel: &rtnetlink::PeerNs, cur: u16) -> Result<sched::ns::NsRef, i32> {
    match *sel {
        rtnetlink::PeerNs::Same => Ok(sched::ns::NsRef::get(cur)),
        rtnetlink::PeerNs::Fd(fd) => match vfs::nsfd_target(sched::current_pid(), fd as usize) {
            Ok(t) if t.kind == 2 => Ok(sched::ns::NsRef::get(t.id())),
            Ok(_) => Err(22),
            Err(e) => Err(if e < 0 { -e } else { 9 }),
        },
        rtnetlink::PeerNs::Pid(p) => {
            let k = sched::pidns::from_cur(p).map_err(|_| 3)?;
            sched::ns::grab_ref(k, 2).ok_or(3)
        }
    }
}

/// A free interface name in a namespace for `base` (`%d` is expanded).
fn pick_name(st: &NetNsState, v: &vifsel::VifTable, base: &[u8], also: Option<&[u8]>) -> Result<[u8; 16], i32> {
    let taken = |nm: &[u8]| nm == b"lo" || also == Some(nm)
        || st.sids.iter().any(|&q| v[q as usize].as_ref().map_or(false, |x| x.name[..name_len(&x.name)] == *nm));
    let mut fin = [0u8; 16];
    if let Some(p) = base.windows(2).position(|w| w == b"%d") {
        for i in 0..1000u32 {
            let mut s = Vec::new();
            s.extend_from_slice(&base[..p]);
            s.extend_from_slice(alloc::format!("{}", i).as_bytes());
            s.extend_from_slice(&base[p + 2..]);
            if s.len() > 15 { return Err(22); }
            if !taken(&s) { fin[..s.len()].copy_from_slice(&s); return Ok(fin); }
        }
        return Err(17);
    }
    if base.is_empty() || base.len() > 15 || base.iter().any(|&c| c == b'/' || c == b' ') { return Err(22); }
    if taken(base) { return Err(17); }
    fin[..base.len()].copy_from_slice(base);
    Ok(fin)
}

/// Move the tun/veth/bridge `sid` of `ns` to netns `tns`.
fn move_link(ns: u16, sid: Sid, tns: u16) -> i32 {
    if !sched::caps::ns_capable_in(sched::ns::owner_userns(1, tns), CAP_NET_ADMIN) { return 1; }
    crate::vif::claim(tns);
    let _ = release(sid, None); // a bridge port leaves its bridge
    let (ifindex, vx) = {
        let mut nss = NETNS.lock();
        let mut v = VIFS.lock();
        nss.entry(tns).or_insert_with(|| NetNsState::new(tns));
        // Deleted or moved away meanwhile: who took it out of `ns` has it.
        if !nss.get(&ns).is_some_and(|st| st.sids.contains(&sid)) { return 19; }
        if nss[&tns].sids.len() + 1 > ns_sid_cap(tns) { return 23; }
        // Whoever took it out of `ns` meanwhile (its program closed it, the namespace died) frees it.
        if !nss.get(&ns).is_some_and(|st| st.sids.contains(&sid)) { return 19; }
        let Some(cur) = v[sid as usize].as_ref().map(|x| x.name) else { return 19 };
        let nm = &cur[..name_len(&cur)];
        let clash = nm == b"lo" || nss[&tns].sids.iter().any(|&q| v[q as usize].as_ref()
            .map_or(false, |x| &x.name[..name_len(&x.name)] == nm));
        let fin = if clash {
            match pick_name(&nss[&tns], &v, b"eth%d", None) { Ok(n) => n, Err(e) => return e }
        } else { cur };
        let ifindex = { let st = nss.get_mut(&tns).unwrap(); let i = st.next_ifindex; st.next_ifindex += 1; i };
        if let Some(st) = nss.get_mut(&ns) { st.sids.retain(|&q| q != sid); st.routes.retain(|r| r.oif != sid); }
        nss.get_mut(&tns).unwrap().sids.push(sid);
        let x = v[sid as usize].as_mut().unwrap();
        x.netns = tns; x.ifindex = ifindex; x.name = fin;
        x.admin_up = false; x.addrs.clear(); x.rxq.clear(); x.rxsrc.clear(); x.own.clear();
        sync_carriers(&mut v);
        // The VXLAN links on it go, as on Linux: their datagrams belong to the old namespace.
        (ifindex, crate::vif::take_above_in(&mut nss, &v, &[sid], |k| k == VifKind::Vxlan))
    };
    crate::vif::free_taken(&vx);
    if let Some(s) = stack_for(sid).as_mut() {
        // The interface may be gone again and `sid` another one's. A slot is free only after its stack, so while the
        // stack is held the slot tells whose it is.
        if !VIFS.lock()[sid as usize].as_ref().is_some_and(|x| x.netns == tns && x.ifindex == ifindex) { return 0; }
        crate::procstat::leave(ns, s);
        s.interface.set_net_ns(tns);
        s.interface.update_ip_addrs(|v| v.clear());
    }
    resync_routes(tns, sid); // those of `ns` stay behind
    crate::mcast::forget_sid(sid, true);
    0
}

fn veth_create(ns: u16, name: Option<alloc::string::String>, mtu: Option<u32>, mac: Option<[u8; 6]>, up: bool,
               master: Option<u32>, peer: rtnetlink::VethPeer) -> i32 {
    let _f = sched::ksync::MustFinish::new();
    let pref = match resolve_peer_ns(&peer.ns, ns) { Ok(n) => n, Err(e) => return e };
    let pns = pref.id();
    if pns != ns && !sched::caps::ns_capable_in(sched::ns::owner_userns(1, pns), CAP_NET_ADMIN) { return 1; }
    for m in [mtu, peer.mtu].into_iter().flatten() { if !(68..=65535).contains(&m) { return 22; } }
    crate::vif::claim(ns);
    crate::vif::claim(pns);
    let (sa, sb, ma, mb, ia, ib) = {
        let mut nss = NETNS.lock();
        let mut v = VIFS.lock();
        nss.entry(ns).or_insert_with(|| NetNsState::new(ns));
        nss.entry(pns).or_insert_with(|| NetNsState::new(pns));
        let need_a = 1 + (ns == pns) as usize;
        if nss[&ns].sids.len() + need_a > ns_sid_cap(ns) || nss[&pns].sids.len() + 1 > ns_sid_cap(pns) { return 23; }
        let na = match pick_name(&nss[&ns], &v, name.as_deref().unwrap_or("veth%d").as_bytes(), None) { Ok(n) => n, Err(e) => return e };
        let nb = match pick_name(&nss[&pns], &v, peer.name.as_deref().unwrap_or("veth%d").as_bytes(),
                                 if ns == pns { Some(&na[..name_len(&na)]) } else { None }) { Ok(n) => n, Err(e) => return e };
        let mut free = (FIRST_DYN as usize..crate::iface::SHARD_BASE).filter(|&i| v[i].is_none());
        let (Some(sa), Some(sb)) = (free.next(), free.next()) else { return 23 };
        let ma = mac.unwrap_or([0x02, 0x00, 0x5e, 0x11, sa as u8, 0x01]);
        let mb = peer.mac.unwrap_or([0x02, 0x00, 0x5e, 0x11, sb as u8, 0x02]);
        let ia = { let st = nss.get_mut(&ns).unwrap(); let i = st.next_ifindex; st.next_ifindex += 1; i };
        let ib = { let st = nss.get_mut(&pns).unwrap(); let i = st.next_ifindex; st.next_ifindex += 1; i };
        let mk = |ns, ifindex, name, up, mtu: Option<u32>, mac, peer, report| Vif {
            netns: ns, ifindex, name, kind: VifKind::Veth, admin_up: up, mtu: mtu.unwrap_or(1500), mac,
            addrs: Vec::new(), addrs6: Vec::new(), routes6: Vec::new(), rxq: VecDeque::new(), rxsrc: VecDeque::new(), own: VecDeque::new(), tun: NO_TUN, pending: false, peer, master: NO_PEER, persist: None, report,
        };
        VSTATS[sa].reset();
        VSTATS[sb].reset();
        v[sa] = Some(mk(ns, ia, na, up, mtu, ma, sb as Sid, Report::new(VifKind::Veth, name.is_some(), mac.is_some())));
        v[sb] = Some(mk(pns, ib, nb, peer.up, peer.mtu, mb, sa as Sid, Report::new(VifKind::Veth, peer.name.is_some(), peer.mac.is_some())));
        sync_carriers(&mut v);
        nss.get_mut(&ns).unwrap().sids.push(sa as Sid);
        nss.get_mut(&pns).unwrap().sids.push(sb as Sid);
        (sa as Sid, sb as Sid, ma, mb, ia, ib)
    };
    make_stack(sa, ma);
    make_stack(sb, mb);
    // IFLA_MASTER at create: the main end joins a bridge of `ns`, the peer one of `pns`.
    for (n, s, m) in [(ns, sa, master), (pns, sb, peer.master)] {
        let Some(m) = m.filter(|&m| m != 0) else { continue };
        let e = enslave(n, s, m);
        if e != 0 { crate::vif::free_vif(ns, sa, ia); crate::vif::free_vif(pns, sb, ib); return e; }
    }
    drivers::netdev::kick();
    0
}

/// Enslave veth end `sid` of `ns` to the bridge with ifindex `br_index` (same namespace).
/// The port gives up its own stack: its frames go to the switch (`l2`).
fn enslave(ns: u16, sid: Sid, br_index: u32) -> i32 {
    {
        let nss = NETNS.lock();
        let mut v = VIFS.lock();
        let Some(st) = nss.get(&ns) else { return 19 };
        let Some(b) = st.sids.iter().copied().find(|&s| v[s as usize].as_ref().map_or(false, |x| x.ifindex == br_index)) else { return 19 };
        if v[b as usize].as_ref().map_or(true, |x| x.kind != VifKind::Bridge) { return 22; }
        let port_no = vifsel::free_port_no(&v, b);
        // A port has no stack and gives all it gets to the bridge.
        if v.iter().flatten().any(|x| x.peer == sid && matches!(x.kind, VifKind::Macvlan(_) | VifKind::Vxlan)) { return 16; }
        let Some(x) = v[sid as usize].as_mut() else { return 19 };
        if x.kind != VifKind::Veth { return 22; }
        if x.master == b { return 0; }
        if x.master != NO_PEER { return 16; } // EBUSY: enslaved to another master
        x.master = b;
        x.report.port_no = port_no;
        x.addrs.clear();
        x.rxq.clear(); x.rxsrc.clear(); x.own.clear();
        if let Some(x) = v[b as usize].as_mut() { x.report.settled = true; }
        sync_carriers(&mut v);
    }
    {
        let mut nss = NETNS.lock();
        if let Some(st) = nss.get_mut(&ns) { st.routes.retain(|r| r.oif != sid); }
    }
    crate::l2::forget(sid);
    // No table lock is held: the stack lock is taken alone.
    *stack_for(sid) = None;
    crate::mcast::forget_sid(sid, false);
    drivers::netdev::kick();
    0
}

/// Release a port from its bridge (`from`: only if it is that one): it owns a stack again.
fn release(sid: Sid, from: Option<Sid>) -> i32 {
    let mac = {
        let mut v = VIFS.lock();
        let Some(x) = v[sid as usize].as_mut() else { return 19 };
        if x.master == NO_PEER || from.is_some_and(|b| b != x.master) { return 0; }
        x.master = NO_PEER;
        x.rxq.clear(); x.rxsrc.clear(); x.own.clear();
        let mac = x.mac;
        sync_carriers(&mut v);
        mac
    };
    crate::l2::forget(sid);
    make_stack(sid, mac);
    drivers::netdev::kick();
    0
}

fn bridge_create(ns: u16, name: Option<alloc::string::String>, mtu: Option<u32>, mac: Option<[u8; 6]>, up: bool,
                 opts: rtnetlink::BrOpts) -> i32 {
    if let Some(m) = mtu { if !(68..=65535).contains(&m) { return 22; } }
    crate::vif::claim(ns);
    let (sid, m) = {
        let mut nss = NETNS.lock();
        let mut v = VIFS.lock();
        nss.entry(ns).or_insert_with(|| NetNsState::new(ns));
        if nss[&ns].sids.len() + 1 > ns_sid_cap(ns) { return 23; }
        let nm = match pick_name(&nss[&ns], &v, name.as_deref().unwrap_or("br%d").as_bytes(), None) { Ok(n) => n, Err(e) => return e };
        let Some(sid) = (FIRST_DYN as usize..crate::iface::SHARD_BASE).find(|&i| v[i].is_none()) else { return 23 };
        let m = mac.unwrap_or([0x02, 0x00, 0x5e, 0x12, sid as u8, 0x01]);
        let st = nss.get_mut(&ns).unwrap();
        let ifindex = st.next_ifindex;
        st.next_ifindex += 1;
        VSTATS[sid].reset();
        v[sid] = Some(Vif {
            netns: ns, ifindex, name: nm, kind: VifKind::Bridge, admin_up: up, mtu: mtu.unwrap_or(1500), mac: m,
            addrs: Vec::new(), addrs6: Vec::new(), routes6: Vec::new(), rxq: VecDeque::new(), rxsrc: VecDeque::new(), own: VecDeque::new(), tun: NO_TUN, pending: false, peer: NO_PEER, master: NO_PEER, persist: None,
            report: Report::new(VifKind::Bridge, name.is_some(), mac.is_some()),
        });
        sync_carriers(&mut v);
        st.sids.push(sid as Sid);
        (sid as Sid, m)
    };
    let d = crate::l2::DEFAULT_CFG;
    crate::l2::cfg_set(sid, crate::l2::BrCfg {
        ageing: opts.ageing.unwrap_or(d.ageing), fwd_delay: opts.fwd_delay.unwrap_or(d.fwd_delay),
        stp: opts.stp.unwrap_or(d.stp), vlan: opts.vlan.unwrap_or(d.vlan),
    });
    make_stack(sid, m);
    drivers::netdev::kick();
    0
}

/// The largest MTU of a link of `kind` on `low`. The NIC drivers send no frame longer than 1514 bytes, so there the tag
/// of a VLAN counts (Linux netif_reduces_vlan_mtu).
fn mtu_most(v: &vifsel::VifTable, kind: VifKind, low: Sid) -> u32 {
    if !kind.on_another() { return 65535; }
    let (nic, below) = v.get(low as usize).and_then(|x| x.as_ref()).map_or((true, 1500), |x| (false, x.mtu));
    match kind {
        VifKind::Vlan(_) if nic => below - TAG as u32,
        VifKind::Vxlan => below.saturating_sub(crate::vxhdr::OVERHEAD),
        _ => below,
    }
}

/// What a too large MTU of `sid` is answered with.
fn mtu_errno(v: &vifsel::VifTable, sid: Sid) -> i32 {
    if v[sid as usize].as_ref().is_some_and(|x| matches!(x.kind, VifKind::Vlan(_))) { 34 } else { 22 }
}

/// The MTU of `low` has changed: that of a VLAN or MACVLAN link on it is not larger.
fn mtu_above(v: &mut vifsel::VifTable, low: Sid) {
    let Some(most) = v[low as usize].as_ref().map(|x| x.mtu) else { return };
    for x in v.iter_mut().flatten() {
        if x.peer == low && matches!(x.kind, VifKind::Vlan(_) | VifKind::Macvlan(_)) { x.mtu = x.mtu.min(most); }
    }
}

/// Create an interface of the kind `what`.
fn plain_create(ns: u16, name: Option<alloc::string::String>, mtu: Option<u32>, mac: Option<[u8; 6]>, up: bool,
                what: rtnetlink::Plain, nsel: rtnetlink::PeerNs) -> i32 {
    use rtnetlink::Plain;
    let _f = sched::ksync::MustFinish::new();
    let to = match resolve_peer_ns(&nsel, ns) { Ok(n) => n, Err(e) => return e };
    if to.id() != ns && !sched::caps::ns_capable_in(sched::ns::owner_userns(1, to.id()), CAP_NET_ADMIN) { return 1; }
    if let Some(m) = mtu { if !(68..=65535).contains(&m) { return 22; } }
    crate::vif::claim(ns);
    let index = match what { Plain::Dummy => 0, Plain::Vlan(i, _) | Plain::Macvlan(i, _) | Plain::Vxlan(i, _) => i };
    // A VXLAN link that names no interface: the one on the way to the other machine.
    let routed = match what {
        Plain::Vxlan(0, o) => match o.remote.and_then(|r| crate::iface::route_select(ns, IpAddress::v4(r[0], r[1], r[2], r[3]))) {
            Some(s) => Some(s), None => return 101,
        },
        _ => None,
    };
    let nic = routed.filter(|&s| s < FIRST_DYN).or((ns == 0 && (2..=FIRST_DYN as u32).contains(&index)).then_some(index.wrapping_sub(1) as Sid));
    if nic == Some(crate::iface::LO) || nic.is_none() && routed.is_some_and(|s| s as usize >= crate::iface::SHARD_BASE) { return 95; }
    // Our stack numbers are the same on every machine: an address made of them won't do where others see it.
    let r = crate::random_seed().to_ne_bytes();
    let made = [r[0] & 0xfc | 2, r[1], r[2], r[3], r[4], r[5]];
    let (sid, m, low, ifindex) = {
        let mut nss = NETNS.lock();
        let mut v = VIFS.lock();
        // Under the locks: a NIC that leaves is out of the registry before `teardown_nic` looks for the links on it.
        let nic_mac = match nic {
            Some(s) => match drivers::netdev::get(s as usize - 1) { Some(n) if matches!(what, Plain::Macvlan(..)) && !takes_all(&n) => return 95, Some(n) => n.mac(), None => return 19 },
            None => None,
        };
        nss.entry(ns).or_insert_with(|| NetNsState::new(ns));
        if nss[&ns].sids.len() + 1 > ns_sid_cap(ns) { return 23; }
        // The way to the other machine was looked up before the locks: the interface may be gone, and its number another one's.
        if routed.is_some_and(|s| s >= FIRST_DYN && !nss[&ns].sids.contains(&s)) { return 19; }
        // The interface below, for those that have one.
        let low = match (nic, routed) {
            (Some(s), _) | (None, Some(s)) => s,
            _ if matches!(what, Plain::Dummy) => NO_PEER,
            _ => match sid_of_index(&nss[&ns], &v, index) { Some(s) => s, None => return 19 },
        };
        let (below, below_mac, port) = v.get(low as usize).and_then(|x| x.as_ref()).map_or((None, nic_mac, false), |x| (Some(x.kind), Some(x.mac), x.master != NO_PEER));
        if nic.is_none() && low != NO_PEER && below.is_none() { return 19; }
        // Those that send frames of their own there: no Ethernet header on a tun device, and one on another is not done.
        let frames = !below.is_some_and(|k| matches!(k, VifKind::Lo | VifKind::Tun) || k.on_another());
        let (kind, base, addr) = match what {
            Plain::Dummy => (VifKind::Dummy, "dummy%d", None),
            Plain::Vlan(_, id) => {
                if !frames { return 95; }
                if v.iter().flatten().any(|x| x.kind == VifKind::Vlan(id) && x.peer == low) { return 17; }
                (VifKind::Vlan(id), "vlan%d", below_mac)
            }
            Plain::Macvlan(_, mode) => {
                if !frames { return 95; }
                if port { return 16; }
                let m = mac.unwrap_or(made);
                if below_mac == Some(m) || macvlan_at(&v, low, m) { return 98; } // EADDRINUSE
                (VifKind::Macvlan(mode), "macvlan%d", Some(m))
            }
            Plain::Vxlan(..) => {
                if matches!(below, Some(VifKind::Lo | VifKind::Vxlan)) { return 95; }
                if port { return 16; }
                (VifKind::Vxlan, "vxlan%d", Some(made))
            }
        };
        let most = mtu_most(&v, kind, low);
        if mtu.is_some_and(|m| m > most) { return if matches!(kind, VifKind::Vlan(_)) { 34 } else { 22 }; }
        let nm = match pick_name(&nss[&ns], &v, name.as_deref().unwrap_or(base).as_bytes(), None) { Ok(n) => n, Err(e) => return e };
        let Some(sid) = (FIRST_DYN as usize..crate::iface::SHARD_BASE).find(|&i| v[i].is_none()) else { return 23 };
        let m = mac.or(addr).unwrap_or([0x02, 0x00, 0x5e, 0x13, sid as u8, 0x01]);
        let st = nss.get_mut(&ns).unwrap();
        let ifindex = st.next_ifindex;
        st.next_ifindex += 1;
        VSTATS[sid].reset();
        v[sid] = Some(Vif {
            netns: ns, ifindex, name: nm, kind, admin_up: up, mtu: mtu.unwrap_or(if kind == VifKind::Dummy { 1500 } else { most }), mac: m,
            addrs: Vec::new(), addrs6: Vec::new(), routes6: Vec::new(), rxq: VecDeque::new(), rxsrc: VecDeque::new(), own: VecDeque::new(), tun: NO_TUN, pending: false, peer: low, master: NO_PEER, persist: None,
            report: Report::new(kind, name.is_some(), mac.is_some()),
        });
        sync_carriers(&mut v);
        st.sids.push(sid as Sid);
        if matches!(kind, VifKind::Macvlan(_)) { MACVLAN.store(true, Ordering::Relaxed); }
        (sid as Sid, m, low, ifindex)
    };
    make_stack(sid, m);
    if let Plain::Vxlan(_, o) = what {
        let e = crate::vxlan::create(ns, sid, ifindex, low, o);
        if e != 0 { crate::vif::free_vif(ns, sid, ifindex); return e; }
    }
    if to.id() != ns {
        let e = move_link(ns, sid, to.id());
        if e != 0 { crate::vif::free_vif(ns, sid, ifindex); return e; }
        // `move_link` takes a link down; this one was asked for as it is to be.
        let mut v = VIFS.lock();
        if let Some(x) = v[sid as usize].as_mut().filter(|x| x.netns == to.id()) { x.admin_up = up; }
        sync_carriers(&mut v);
    }
    drivers::netdev::kick();
    0
}

fn link_delete(ns: u16, index: u32) -> i32 {
    let mut ports: Vec<Sid> = Vec::new();
    // Found and taken in one hold: of two that delete it the other one finds nothing.
    let (sid, list) = {
        let mut nss = NETNS.lock();
        let v = VIFS.lock();
        let Some(st) = nss.get(&ns) else { return 19 };
        let Some(sid) = st.sids.iter().copied().find(|&s| v[s as usize].as_ref().map_or(false, |x| x.ifindex == index)) else { return 19 };
        let x = v[sid as usize].as_ref().unwrap();
        if matches!(x.kind, VifKind::Tap | VifKind::Tun | VifKind::Lo) { return 95; }
        if x.kind == VifKind::Bridge {
            ports = (0..v.len()).filter(|&i| v[i].as_ref().map_or(false, |p| p.master == sid)).map(|i| i as Sid).collect();
        }
        crate::vif::take(&mut nss, ns, sid);
        let mut l = alloc::vec![(ns, sid)];
        // The other end of a veth, unless its namespace is dead: the reaper has it then.
        if x.kind == VifKind::Veth {
            if let Some(p) = v.get(x.peer as usize).and_then(|p| p.as_ref()) {
                if crate::vif::take(&mut nss, p.netns, x.peer) { l.push((p.netns, x.peer)); }
            }
        }
        (sid, l)
    };
    // Ports of a deleted bridge are released, not deleted (Linux).
    for p in ports { release(p, Some(sid)); }
    crate::vif::free_taken(&list);
    0
}
