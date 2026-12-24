//! VXLAN links: the frames of an interface as UDP datagrams between machines (`vxhdr` has the format).
//!
//! The datagrams go through a UDP socket of the kernel on the stack of the interface below, one for each port, which the
//! links with that port share. `tunbe::poll_all` calls [`rx`] once a pass and [`out`] for what a link's stack sent.
//!
//! Locks: `MAKE`, then `SOCK_TABLES`, `NETNS`, `VIFS`, `VX`. `VX` is a leaf; a stack lock is taken under `MAKE` alone.
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use smoltcp::iface::SocketHandle;
use smoltcp::socket::udp;
use smoltcp::wire::{IpAddress, IpEndpoint, Ipv4Address};
use spin::Mutex;

use crate::iface::FIRST_DYN;
use crate::rtnetlink::VxOpts;
use crate::vif::{NETNS, VIFS};
use crate::vifsel::{Sid, VifKind, VifTable, NO_PEER};
use crate::vxhdr::{self, Seen};

struct Vx { sid: Sid, low: Sid, sock: SocketHandle, o: VxOpts, seen: Seen }
static VX: Mutex<Vec<Vx>> = Mutex::new(Vec::new());
/// Held while a link's socket is found or made, or given up.
static MAKE: Mutex<()> = Mutex::new(());
/// There was a VXLAN link: until then a pass costs one load.
static USED: AtomicBool = AtomicBool::new(false);
/// Datagrams taken from one socket in one pass.
const BATCH: usize = 64;

fn now_ms() -> u64 { sched::monotonic_ns() / 1_000_000 }

/// The namespace of stack `low`.
fn ns_of(v: &VifTable, low: Sid) -> Option<u16> { if low < FIRST_DYN { Some(0) } else { v[low as usize].as_ref().map(|x| x.netns) } }

/// Has a link the UDP port `port` in namespace `ns`? The one that its datagrams go through counts, not that of the link.
pub(crate) fn holds(ns: u16, port: u16) -> bool {
    if !USED.load(Ordering::Acquire) { return false; }
    let v = VIFS.lock();
    let t = VX.lock();
    t.iter().any(|x| x.o.port == port && ns_of(&v, x.low) == Some(ns))
}

/// Has a link the UDP port `port` in any namespace?
pub(crate) fn held(port: u16) -> bool { USED.load(Ordering::Acquire) && VX.lock().iter().any(|x| x.o.port == port) }

/// Give link `sid`, number `ifindex` of namespace `ns`, its socket on the stack `low`. 0 or a positive errno.
pub(crate) fn create(ns: u16, sid: Sid, ifindex: u32, low: Sid, o: VxOpts) -> i32 {
    let _m = MAKE.lock();
    USED.store(true, Ordering::Release);
    let have = {
        let t = VX.lock();
        if t.iter().any(|x| x.low == low && x.o.port == o.port && x.o.vni == o.vni) { return 17; }
        t.iter().find(|x| x.low == low && x.o.port == o.port).map(|x| x.sock)
    };
    let sock = match have {
        Some(h) => h,
        None => {
            let Some(mut u) = crate::new_udp_socket() else { return 12 };
            if u.bind(o.port).is_err() { return 22; }
            let mut g = crate::stack_for(low);
            let Some(s) = g.as_mut() else { return 19 };
            if !s.socket_set.try_reserve_slot() { return 12; }
            s.socket_set.add(u)
        }
    };
    let e = enter(ns, sid, ifindex, have.is_none(), Vx { sid, low, sock, o, seen: Seen::new() });
    if e != 0 && have.is_none() { drop_socket(low, sock, o.port); }
    e
}

/// Put `x` into the table, if its link still is there and (`first` on that port) no program has the port.
fn enter(ns: u16, sid: Sid, ifindex: u32, first: bool, x: Vx) -> i32 {
    // Held over both: a program that binds the port is seen here, or sees the link.
    let socks = crate::SOCK_TABLES.lock();
    // Before the tables: the forwarder's lock is not taken under them.
    let nat = crate::fwd::reserved(false, x.o.port);
    let nss = NETNS.lock();
    let v = VIFS.lock();
    // Another thread may have deleted the link, and `sid` be another one's; then nobody would take the entry out again.
    let there = nss.get(&ns).is_some_and(|st| st.sids.contains(&sid))
        && v[sid as usize].as_ref().is_some_and(|l| l.netns == ns && l.ifindex == ifindex && l.kind == VifKind::Vxlan && l.peer == x.low);
    if !there { return 19; }
    // Nor may the interface below have moved away.
    if ns_of(&v, x.low) != Some(ns) { return 19; }
    if first && (crate::port_bound(&socks, ns, false, x.o.port) || ns == 0 && nat) { return 98; }
    let mut t = VX.lock();
    if t.try_reserve(1).is_err() { return 12; }
    t.push(x);
    0
}

fn drop_socket(low: Sid, h: SocketHandle, port: u16) {
    if let Some(s) = crate::stack_for(low).as_mut() {
        // The stack may be another one by now.
        if s.socket_set.try_get_mut::<udp::Socket>(h).is_some_and(|u| u.endpoint().port == port) { s.remove_socket(h); }
    }
}

/// `sid` goes: its socket too, if no other link needs it.
pub(crate) fn forget(sid: Sid) {
    if !USED.load(Ordering::Acquire) { return; }
    let _m = MAKE.lock();
    let (x, shared) = {
        let mut t = VX.lock();
        let Some(i) = t.iter().position(|x| x.sid == sid) else { return };
        let x = t.swap_remove(i);
        let shared = t.iter().any(|y| y.low == x.low && y.sock == x.sock);
        (x, shared)
    };
    if !shared { drop_socket(x.low, x.sock, x.o.port); }
}

/// Interface `low` goes: no link keeps its socket there.
pub(crate) fn forget_on(low: Sid) {
    if !USED.load(Ordering::Acquire) { return; }
    loop {
        let Some(sid) = VX.lock().iter().find(|x| x.low == low).map(|x| x.sid) else { return };
        forget(sid);
    }
}

/// What link `sid` was made with.
pub(crate) fn opts(sid: Sid) -> Option<VxOpts> { VX.lock().iter().find(|x| x.sid == sid).map(|x| x.o) }

/// Send frame `f` of link `sid`. It is lost if nobody is known to have its receiver or there is no room.
pub(crate) fn out(sid: Sid, f: &[u8]) {
    if f.len() < 14 { return; }
    let (low, sock, o, to) = {
        let t = VX.lock();
        let Some(x) = t.iter().find(|x| x.sid == sid) else { return };
        let Some(to) = x.seen.to(&f[..6], x.o.remote, now_ms()) else { return };
        (x.low, x.sock, x.o, to)
    };
    if low >= FIRST_DYN && !VIFS.lock()[low as usize].as_ref().is_some_and(|x| x.admin_up) { return; }
    {
        let mut g = crate::stack_for(low);
        let Some(u) = g.as_mut().and_then(|s| s.socket_set.try_get_mut::<udp::Socket>(sock)).filter(|u| u.endpoint().port == o.port) else { return };
        let mut m: udp::UdpMetadata = IpEndpoint::new(IpAddress::Ipv4(Ipv4Address(to)), o.port).into();
        m.local_address = o.local.map(|a| IpAddress::Ipv4(Ipv4Address(a)));
        m.hop_limit = (o.ttl != 0).then_some(o.ttl);
        let Ok(b) = u.send(vxhdr::HDR + f.len(), m) else { return };
        b[..vxhdr::HDR].copy_from_slice(&vxhdr::header(o.vni));
        b[vxhdr::HDR..].copy_from_slice(f);
    }
    drivers::netdev::kick();
}

/// Hand what arrived for the links to them.
pub(crate) fn rx() {
    if !USED.load(Ordering::Acquire) { return; }
    let mut socks: Vec<(Sid, SocketHandle, u16)> = Vec::new();
    for x in VX.lock().iter() {
        let s = (x.low, x.sock, x.o.port);
        if !socks.contains(&s) && socks.try_reserve(1).is_ok() { socks.push(s); }
    }
    let mut any = false;
    for (low, sock, port) in socks {
        let mut got: Vec<([u8; 4], Vec<u8>)> = Vec::new();
        {
            let mut g = crate::stack_for(low);
            let Some(u) = g.as_mut().and_then(|s| s.socket_set.try_get_mut::<udp::Socket>(sock)).filter(|u| u.endpoint().port == port) else { continue };
            while got.len() < BATCH {
                let Ok((d, m)) = u.recv() else { break };
                let IpAddress::Ipv4(from) = m.endpoint.addr else { continue };
                if got.try_reserve(1).is_err() { break; }
                if let Some(d) = crate::try_copy(d) { got.push((from.0, d)); }
            }
        }
        any |= !got.is_empty(); // there may be more
        for (from, d) in got {
            let Some((vni, f)) = vxhdr::parse(&d) else { continue };
            // The table is held until the frame is in: `sid` can't become another one's.
            let mut v = VIFS.lock();
            let sid = {
                let mut t = VX.lock();
                let Some(x) = t.iter_mut().find(|x| x.low == low && x.o.port == port && x.o.vni == vni) else { continue };
                if x.o.learning { x.seen.learn([f[6], f[7], f[8], f[9], f[10], f[11]], from, now_ms()); }
                x.sid
            };
            if v[sid as usize].as_ref().is_some_and(|x| x.kind == VifKind::Vxlan && x.peer == low) { crate::l2::push(&mut v, sid, f, NO_PEER); }
        }
    }
    if any { drivers::netdev::kick(); }
}
