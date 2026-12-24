//! connect(2) on ping sockets (SOCK_DGRAM with ICMP) and raw ICMP sockets.
//!
//! The peer belongs to the open file description, next to the state of the socket, because a connect creates no smoltcp
//! socket. A send without an address goes to it, getsockname and getpeername report it, and a raw socket hears only its
//! peer from then on (`icmp::Socket::set_peer`). A ping socket still hears every answer to its identifier (Linux
//! ping_lookup doesn't look at the peer).
//!
//! `PEERS` is a leaf lock: taken also under SOCK_TABLES or a stack lock, never the other way round.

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

static PEERS: Mutex<alloc::collections::BTreeMap<u32, Peer>> = Mutex::new(alloc::collections::BTreeMap::new());

pub(crate) fn of(ofd: u32) -> Option<Peer> { PEERS.lock().get(&ofd).copied() }

/// The description is gone.
pub(crate) fn forget(ofd: u32) { PEERS.lock().remove(&ofd); }

/// The peer a new raw smoltcp socket of `ofd` listens to.
pub(crate) fn apply(ofd: u32, s: &mut icmp::Socket<'static>) { s.set_peer(of(ofd).map(|p| p.ip)); }

/// Where a datagram to 0.0.0.0 or :: goes: to this host (Linux ip_route_output_key).
pub(crate) fn dest(ip: IpAddress) -> IpAddress {
    match ip {
        IpAddress::Ipv4(a) if a.is_unspecified() => IpAddress::v4(127, 0, 0, 1),
        IpAddress::Ipv6(a) if a.is_unspecified() => IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 1),
        _ => ip,
    }
}

/// Set or clear the peer. The raw sockets on all stacks learn it.
fn set(e: &SockEntry, peer: Option<Peer>) {
    match peer { Some(p) => { PEERS.lock().insert(e.ofd, p); } None => forget(e.ofd) }
    if e.sock_type & 0xf != SOCK_RAW as u8 { return; }
    let SockState::IcmpBound { socket_handle, sid } = e.state else { return };
    let hs = icmpany::of(e.ofd).unwrap_or(udpany::NO_MIRRORS);
    for (sd, h) in icmpany::order(&hs, (sid, socket_handle)) {
        let mut stack = stack_for(sd);
        let Some(s) = stack.as_mut() else { continue };
        if s.socket_set.contains(h) { apply(e.ofd, s.socket_set.get_mut::<icmp::Socket>(h)); }
    }
}

/// connect() of `e` to an address of its own family. No lock held.
pub(crate) fn connect(pid: u32, fd: usize, e: &SockEntry, addr_ptr: usize, addrlen: usize) -> Message {
    let a = match sa::parse_for(e.domain as usize, addr_ptr, addrlen) { Ok(a) => a, Err(x) => return err_reply(x) };
    let ip = dest(a.ip);
    if e.domain as usize == AF_INET6 && matches!(ip, IpAddress::Ipv4(_)) { return err_reply(-101); }
    let ns = e.netns();
    let sid = if ip6::needs_scope(ip) {
        match ip6::scope_sid(ns, a.scope) { Ok(s) => s, Err(x) => return err_reply(x) }
    } else {
        match iface::route_select(ns, ip) { Some(s) => s, None => return err_reply(if ns != 0 { -101 } else { no_route_err() }) }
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
    let src = src.unwrap_or(IpAddress::v4(0, 0, 0, 0));
    // The entry again: another thread may have closed the descriptor meanwhile, and the peer would stay for ever.
    let _tbls = SOCK_TABLES.read();
    let now = _tbls.of(pid).and_then(|t| t.socks.get(fd_to_slot(fd)?)).filter(|x| x.in_use && x.ofd == e.ofd);
    let Some(now) = now else { return err_reply(-9) };
    set(now, Some(Peer { ip, port: a.port, scope: a.scope, src }));
    ok_reply()
}

/// connect(AF_UNSPEC).
pub(crate) fn disconnect(e: &SockEntry) { set(e, None); }

/// What getsockname answers: the source address of the peer's route, and as the port the identifier of a ping socket or
/// the protocol of a raw one.
pub(crate) fn local(e: &SockEntry) -> IpEndpoint {
    let port = if e.sock_type & 0xf == SOCK_RAW as u8 {
        (if e.domain as usize == AF_INET6 { IPPROTO_ICMPV6 } else { IPPROTO_ICMP }) as u16
    } else if let SockState::IcmpBound { socket_handle, sid } = e.state {
        match stack_for(sid).as_ref().and_then(|s| s.socket_set.try_get::<icmp::Socket>(socket_handle)).map(|s| s.endpoint()) {
            Some(icmp::Endpoint::Ident(id)) => id,
            _ => 0,
        }
    } else { 0 };
    IpEndpoint::new(of(e.ofd).map_or(IpAddress::v4(0, 0, 0, 0), |p| p.src), port)
}
