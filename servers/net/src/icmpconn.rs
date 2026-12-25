//! bind(2) and connect(2) on ping sockets (SOCK_DGRAM with ICMP) and raw ICMP sockets.
//!
//! The peer belongs to the open file description, next to the state of the socket, because a connect creates no smoltcp
//! socket. A send without an address goes to it, getsockname and getpeername report it, and a raw socket hears only its
//! peer from then on (`icmp::Socket::set_peer`). A ping socket still hears every answer to its identifier (Linux
//! ping_lookup doesn't look at the peer).
//!
//! A bind is kept the same way: the socket sends from that address and hears only what comes to it, and a ping socket has its
//! identifier from it.
//!
//! `PEERS` and `BOUND` are leaf locks: taken also under SOCK_TABLES or a stack lock, never the other way round.

use super::*;

#[derive(Clone, Copy)]
pub(crate) struct Peer {
    pub ip: IpAddress,
    /// As given to connect: ICMP has no ports, but getpeername answers only when this one is not 0 (Linux inet_getname).
    pub port: u16,
    pub scope: u32,
    /// The source address of the route, fixed at the connect.
    pub src: IpAddress,
}

/// What bind() gave a socket. A raw one has no identifier (0).
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Bound { pub ip: IpAddress, pub ident: u16 }

static BOUND: Mutex<alloc::collections::BTreeMap<u32, Bound>> = Mutex::new(alloc::collections::BTreeMap::new());

static PEERS: Mutex<alloc::collections::BTreeMap<u32, Peer>> = Mutex::new(alloc::collections::BTreeMap::new());

pub(crate) fn of(ofd: u32) -> Option<Peer> { PEERS.lock().get(&ofd).copied() }

/// The description is gone.
pub(crate) fn forget(ofd: u32) { PEERS.lock().remove(&ofd); BOUND.lock().remove(&ofd); }

pub(crate) fn bound(ofd: u32) -> Option<Bound> { BOUND.lock().get(&ofd).copied() }

/// The address `ofd` is bound to; None for a wildcard.
fn bound_ip(ofd: u32) -> Option<IpAddress> { bound(ofd).map(|b| b.ip).filter(|a| !a.is_unspecified()) }

/// The local address of `ofd`: the bound one, or that of the peer's route.
pub(crate) fn src(ofd: u32) -> Option<IpAddress> { bound_ip(ofd).or_else(|| of(ofd).map(|p| p.src)) }

/// What a smoltcp socket of `ofd` (after its bind) hears and sends from. The peer matters to a raw one only.
pub(crate) fn apply(ofd: u32, s: &mut icmp::Socket<'static>) {
    if s.endpoint() == icmp::Endpoint::Raw { s.set_peer(of(ofd).map(|p| p.ip)); }
    s.set_local(bound_ip(ofd));
}

/// Where a datagram to 0.0.0.0 or :: goes: to this host (Linux ip_route_output_key).
pub(crate) fn dest(ip: IpAddress) -> IpAddress {
    match ip {
        IpAddress::Ipv4(a) if a.is_unspecified() => IpAddress::v4(127, 0, 0, 1),
        IpAddress::Ipv6(a) if a.is_unspecified() => IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 1),
        _ => ip,
    }
}

/// The raw sockets of `e` on all stacks learn its peer and address.
fn tell(e: &SockEntry) {
    if e.sock_type & 0xf != SOCK_RAW as u8 { return; }
    let SockState::IcmpBound { socket_handle, sid } = e.state else { return };
    let hs = icmpany::of(e.ofd).unwrap_or(udpany::NO_MIRRORS);
    for (sd, h) in icmpany::order(&hs, (sid, socket_handle)) {
        let mut stack = stack_for(sd);
        let Some(s) = stack.as_mut() else { continue };
        if s.socket_set.contains(h) { apply(e.ofd, s.socket_set.get_mut::<icmp::Socket>(h)); }
    }
}

/// bind() of `e` to an address of its own family. No lock held.
pub(crate) fn bind(pid: u32, fd: usize, e: &SockEntry, a: sa::SockAddr, addrlen: usize) -> Message {
    static NEXT: core::sync::atomic::AtomicU16 = core::sync::atomic::AtomicU16::new(0);
    let (raw, v6) = (e.sock_type & 0xf == SOCK_RAW as u8, e.domain as usize == AF_INET6);
    let (ip, ns) = (a.ip, e.netns());
    if v6 && !raw && addrlen < 28 { return err_reply(-22); } // Linux ping_check_bind_addr wants the scope id as well
    if v6 && matches!(ip, IpAddress::Ipv4(_)) { return err_reply(if raw { -99 } else { -22 }); }
    // A link-local address, multicast too, needs its interface (EINVAL without).
    if ip6::needs_scope(ip) || matches!(ip, IpAddress::Ipv6(x) if x.0[0] == 0xff && x.0[1] & 0xf == 2) {
        if let Err(x) = bounddev::scope(ns, e.ofd, a.scope) { return err_reply(x); }
    }
    if ip.is_multicast() || iface::is_broadcast(ip) {
        if !raw { return err_reply(-99); }
    } else if !ip.is_unspecified() {
        let held = if is_loopback_addr(ip) { ns == 0 || vif::lo_up_sid(ns).is_some() } else { stack_holding(ns, ip).is_some() };
        if !held { return err_reply(-99); }
        if let Err(x) = bounddev::check_addr(ns, e.ofd, ip) { return err_reply(x); }
    }
    // The entry again, as in connect.
    let tbls = SOCK_TABLES.read();
    let now = tbls.of(pid).and_then(|t| t.socks.get(fd_to_slot(fd)?)).filter(|x| x.in_use && x.ofd == e.ofd);
    let Some(now) = now else { return err_reply(-9) };
    if of(e.ofd).is_some() { return err_reply(-22); }
    {
        let mut m = BOUND.lock();
        // A ping socket has one identifier for good: from its bind, or from its first send.
        if !raw && (m.contains_key(&e.ofd) || !matches!(now.state, SockState::IcmpUnbound)) { return err_reply(-22); }
        let ident = if raw { 0 } else if a.port != 0 { a.port } else {
            let free = (0..=u16::MAX).map(|_| NEXT.fetch_add(1, Ordering::Relaxed)).find(|&i| i != 0 && !m.values().any(|b| b.ident == i));
            match free { Some(i) => i, None => return err_reply(-98) }
        };
        m.insert(e.ofd, Bound { ip, ident });
    }
    tell(now);
    ok_reply()
}

/// connect() of `e` to an address of its own family. No lock held.
pub(crate) fn connect(pid: u32, fd: usize, e: &SockEntry, addr_ptr: usize, addrlen: usize) -> Message {
    let a = match sa::parse_for(e.domain as usize, addr_ptr, addrlen) { Ok(a) => a, Err(x) => return err_reply(x) };
    let ip = dest(a.ip);
    if e.domain as usize == AF_INET6 && matches!(ip, IpAddress::Ipv4(_)) { return err_reply(-101); }
    let ns = e.netns();
    let sid = if ip6::needs_scope(ip) {
        match bounddev::scope(ns, e.ofd, a.scope) { Ok(s) => s, Err(x) => return err_reply(x) }
    } else {
        match bounddev::route(ns, e.ofd, ip) { Ok(s) => s, Err(x) => return err_reply(x) }
    };
    if iface::is_broadcast(ip) && !sock_opts(e.ofd).broadcast { return err_reply(-13); }
    let src = {
        let stack = stack_for(sid);
        let Some(s) = stack.as_ref() else { return err_reply(-100) };
        match ip {
            IpAddress::Ipv6(d) if d.is_loopback() => Some(ip),
            IpAddress::Ipv6(d) => stack_src_addr6(s, d),
            _ => stack_src_addr(s, sid),
        }
    };
    let src = bound_ip(e.ofd).or(src).unwrap_or(IpAddress::v4(0, 0, 0, 0));
    // The entry again: another thread may have closed the descriptor meanwhile, and the peer would stay for ever.
    let _tbls = SOCK_TABLES.read();
    let now = _tbls.of(pid).and_then(|t| t.socks.get(fd_to_slot(fd)?)).filter(|x| x.in_use && x.ofd == e.ofd);
    let Some(now) = now else { return err_reply(-9) };
    PEERS.lock().insert(e.ofd, Peer { ip, port: a.port, scope: a.scope, src });
    tell(now);
    ok_reply()
}

/// connect(AF_UNSPEC). A raw socket loses its address as well, a ping socket keeps it (Linux __udp_disconnect).
pub(crate) fn disconnect(e: &SockEntry) {
    PEERS.lock().remove(&e.ofd);
    if e.sock_type & 0xf == SOCK_RAW as u8 { BOUND.lock().remove(&e.ofd); }
    tell(e);
}

/// What getsockname answers: the bound address or the source address of the peer's route, and as the port the identifier of a ping socket or
/// the protocol of a raw one.
pub(crate) fn local(e: &SockEntry) -> IpEndpoint {
    let port = if e.sock_type & 0xf == SOCK_RAW as u8 {
        (if e.domain as usize == AF_INET6 { IPPROTO_ICMPV6 } else { IPPROTO_ICMP }) as u16
    } else if let Some(b) = bound(e.ofd) {
        b.ident
    } else if let SockState::IcmpBound { socket_handle, sid } = e.state {
        match stack_for(sid).as_ref().and_then(|s| s.socket_set.try_get::<icmp::Socket>(socket_handle)).map(|s| s.endpoint()) {
            Some(icmp::Endpoint::Ident(id)) => id,
            _ => 0,
        }
    } else { 0 };
    IpEndpoint::new(src(e.ofd).unwrap_or(IpAddress::v4(0, 0, 0, 0)), port)
}
