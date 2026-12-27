//! SO_BINDTODEVICE and SO_BINDTOIFINDEX: a socket that sends and receives over one interface only.
//!
//! `SockOpts::dev` holds the number of the interface in the socket's network namespace. No later link gets the number of one that
//! is gone (ENODEV); a NIC's is that of its slot, so [`GONE`] is added when it is unplugged. Sockets live per stack: a bound one has its smoltcp socket, or
//! its listener, on the stack of that interface and on no other, and that is what filters what it receives. Everything that
//! picks a stack for a socket asks here ([`route`], [`scope`]), and a bound one gets its own or an error, never another.
//!
//! Not as on Linux: a packet that comes in on one interface for the address of another one is handled by the stack that
//! has the address (`iface`, weak host), so it reaches the sockets bound to that interface. A TCP connection stays on its
//! interface (EISCONN), and a listener loses what waited for accept() on the others. Without a route over its interface a socket
//! cannot send (ENETUNREACH; Linux takes the destination to be on the link), and one that has the address of an interface cannot
//! be bound to another one (EADDRNOTAVAIL).

use super::*;

const ENODEV: i32 = -19;
const ENETUNREACH: i32 = -101;

pub(crate) use crate::devopt::GONE;

/// NIC stack `sid` was taken down, and a later NIC may get its number: what is bound to it stays without an interface.
pub(crate) fn nic_gone(sid: Sid) {
    let dev = vif::ifindex(sid);
    SOCK_OPTS.change(|o| crate::devopt::after_nic_gone(o.dev_ns, o.dev, dev).map(|dev| SockOpts { dev, ..*o }));
    listen::nic_gone(dev);
    vif::forget_routes(sid);
}

/// The stack description `ofd` of namespace `ns` is bound to, None when it is not. Takes that stack's lock.
pub(crate) fn sid(ns: u16, ofd: u32) -> Result<Option<Sid>, i32> { sid_of(ns, sock_opts(ofd).dev) }

fn sid_of(ns: u16, dev: u32) -> Result<Option<Sid>, i32> {
    if dev == 0 { return Ok(None); }
    iface::sid_in_ns(ns, dev as i32).map(Some).ok_or(ENODEV)
}

/// Is stack `sid` the one an option value `dev` allows?
pub(crate) fn allows(dev: u32, sid: Sid) -> bool { dev == 0 || vif::ifindex(sid) == dev }

/// The stack a packet of `ofd` to `dst` leaves through.
pub(crate) fn route(ns: u16, ofd: u32, dst: IpAddress) -> Result<Sid, i32> { route_from(ns, ofd, None, dst) }

/// [`route`] for a socket with the address `src`.
pub(crate) fn route_from(ns: u16, ofd: u32, src: Option<IpAddress>, dst: IpAddress) -> Result<Sid, i32> {
    let src = match src { Some(IpAddress::Ipv4(a)) => a.0, _ => [0; 4] };
    match sid(ns, ofd)? {
        Some(s) => if reaches(ns, s, src, dst) { Ok(s) } else { Err(ENETUNREACH) },
        None => iface::route_from(ns, src, dst).ok_or_else(|| if ns != 0 { ENETUNREACH } else { no_route_err() }),
    }
}

/// The stack for a link-local destination or address: the one `scope` names, which for a bound socket is its own or 0.
pub(crate) fn scope(ns: u16, ofd: u32, scope: u32) -> Result<Sid, i32> {
    match sid(ns, ofd)? {
        Some(s) => if scope == 0 || scope == vif::ifindex(s) { Ok(s) } else { Err(-22) },
        None => ip6::scope_sid(ns, scope),
    }
}

/// Has the interface of `sid` a way to `dst` for a packet from `src`, whatever the others have?
pub(crate) fn reaches(ns: u16, sid: Sid, src: [u8; 4], dst: IpAddress) -> bool {
    if let IpAddress::Ipv4(a) = dst {
        if let Some(h) = iface::policy(ns, src, a.0, Some(sid)) { return h.is_some(); }
    }
    let lo = iface::is_lo0(sid) || vif::lo_up_sid(ns) == Some(sid);
    if lo || is_loopback_addr(dst) { return lo && is_loopback_addr(dst); }
    match dst {
        IpAddress::Ipv4(a) if a.is_multicast() || iface::is_broadcast(dst) => true,
        IpAddress::Ipv6(a) if a.is_multicast() || ip6::is_link_local(&a.0) => true,
        IpAddress::Ipv4(a) if sid >= iface::FIRST_DYN => vif::route_via(ns, a.0, sid),
        IpAddress::Ipv6(a) if sid >= iface::FIRST_DYN => tunbe::route6_via(ns, a.0, Some(sid)).is_some(),
        IpAddress::Ipv4(_) => iface::can_route(sid, dst),
        IpAddress::Ipv6(a) => ip6::route_via(a, sid),
    }
}

/// May a socket bound to `sid` have the local address `ip`?
pub(crate) fn holds(sid: Sid, ip: IpAddress) -> bool {
    ip.is_unspecified() || (iface::is_lo0(sid) && is_loopback_addr(ip))
        || stack_for(sid).as_ref().is_some_and(|s| s.interface.ip_addrs().iter().any(|c| c.address() == ip))
}

/// bind() of `ofd` to `ip`: EADDRNOTAVAIL when the interface it is bound to does not have it.
pub(crate) fn check_addr(ns: u16, ofd: u32, ip: IpAddress) -> Result<(), i32> {
    match sid(ns, ofd)? { Some(s) if !holds(s, ip) => Err(-99), _ => Ok(()) }
}

/// Bytes of an interface name with its NUL.
const IFNAMSIZ: usize = 16;

fn index_by_name(ns: u16, name: &[u8]) -> Option<u32> {
    rtnetlink::current_links(ns).iter().find(|l| l.name.as_bytes() == name).map(|l| l.index)
}

/// getsockopt: the name with its NUL, nothing when the socket is not bound; ENODEV when the interface is gone.
pub(crate) fn name(e: &SockEntry) -> Result<([u8; IFNAMSIZ], usize), i32> {
    let mut b = [0; IFNAMSIZ];
    let dev = sock_opts(e.ofd).dev;
    if dev == 0 { return Ok((b, 0)); }
    let links = rtnetlink::current_links(e.netns());
    let n = links.iter().find(|l| l.index == dev).ok_or(ENODEV)?.name.as_bytes();
    let n = &n[..n.len().min(IFNAMSIZ - 1)];
    b[..n.len()].copy_from_slice(n);
    Ok((b, n.len() + 1))
}

/// setsockopt(SO_BINDTODEVICE) of an inet socket: a name, empty to unbind. No lock held.
pub(crate) fn set_name(pid: u32, fd: usize, e: &SockEntry, ptr: usize, len: usize) -> Message {
    if (len as i32) < 0 { return err_reply(-22); }
    let mut b = [0u8; IFNAMSIZ];
    if !ucopy_in(&mut b[..len.min(IFNAMSIZ - 1)], ptr) { return err_reply(-14); }
    let n = b.iter().position(|&c| c == 0).unwrap_or(IFNAMSIZ);
    let dev = if n == 0 { 0 } else { match index_by_name(e.netns(), &b[..n]) { Some(i) => i, None => return err_reply(ENODEV) } };
    set(pid, fd, e, dev)
}

/// setsockopt(SO_BINDTOIFINDEX): a number, 0 to unbind.
pub(crate) fn set_index(pid: u32, fd: usize, e: &SockEntry, dev: i32) -> Message {
    if dev < 0 { return err_reply(-22); }
    if let Err(x) = sid_of(e.netns(), dev as u32) { return err_reply(x); }
    set(pid, fd, e, dev as u32)
}

fn set(pid: u32, fd: usize, e: &SockEntry, dev: u32) -> Message {
    let ns = e.netns();
    let was = sock_opts(e.ofd).dev;
    // As Linux since 5.7: anybody binds a socket, only CAP_NET_RAW takes it off its interface.
    if was != 0 && !sched::caps::ns_capable_in_of(pid, sched::ns::owner_userns(1, ns), sched::caps::CAP_NET_RAW) { return err_reply(-1); }
    let to = match sid_of(ns, dev) { Ok(s) => s, Err(x) => return err_reply(x) };
    let Some(slot) = fd_to_slot(fd) else { return err_reply(-9) };
    // The option first: a send of another thread from here on uses the interface or fails. Then what exists already moves
    // there; when it cannot, the option is taken back.
    let put = |dev| { let mut o = sock_opts(e.ofd); (o.dev, o.dev_ns) = (dev, if dev == 0 { 0 } else { ns }); set_sock_opts(e.ofd, o); };
    put(dev);
    // Still there: from now on `nic_gone` finds the option.
    let r = sid_of(ns, dev).and_then(|_| match to {
        // EAGAIN: the socket got another state just now (an interface came, a send of another thread). Again, with that one.
        Some(s) => loop { match settle(pid, fd, slot, ns, s) { Err(-11) => core::hint::spin_loop(), r => break r } },
        None => release(pid, slot, ns),
    });
    let Err(x) = r else { return ok_reply() };
    put(if sid_of(ns, was).is_ok() { was } else { was | GONE });
    // A listener that another thread made meanwhile has read the new value.
    let _ = relisten(pid, slot, ns, None);
    err_reply(x)
}

/// The socket is a listener: move it to the interface its option names now, `to` when that is one. None: it is no listener (any
/// more). Under the lock of the tables, as in `handle_listen`: a listener belongs to its row, and another thread may end it.
fn relisten(pid: u32, slot: usize, ns: u16, to: Option<Sid>) -> Option<Result<(), i32>> {
    let tbls = SOCK_TABLES.lock();
    let e = tbls.of(pid).and_then(|t| t.socks.get(slot)).filter(|e| e.in_use)?;
    let SockState::InetListening { lid, local } = e.state else { return None };
    if to.is_some_and(|to| !holds(to, local.addr)) { return Some(Err(-99)); }
    let o = sock_opts(e.ofd);
    Some(listen::rebind(ns, lid, local, e.domain as usize == AF_INET6 && o.v6only, o.dev))
}

fn entry(pid: u32, slot: usize) -> Result<SockEntry, i32> {
    SOCK_TABLES.read().of(pid).and_then(|t| t.socks.get(slot).cloned()).filter(|e| e.in_use).ok_or(-9)
}

/// Move what the socket has to stack `to` of interface `dev`. EAGAIN: its state changed meanwhile.
fn settle(pid: u32, fd: usize, slot: usize, ns: u16, to: Sid) -> Result<(), i32> {
    if let Some(r) = relisten(pid, slot, ns, Some(to)) { return r; }
    let e = entry(pid, slot)?;
    match e.state {
        SockState::InetBound { local_endpoint, .. } => {
            if !holds(to, local_endpoint.addr) { return Err(-99); }
            // A wildcard UDP server without a socket: no other interface takes it over now.
            let tbls = SOCK_TABLES.lock();
            let row = tbls.of(pid).and_then(|t| t.socks.get(slot)).filter(|x| x.in_use && x.ofd == e.ofd).ok_or(-9)?;
            if !matches!(row.state, SockState::InetBound { .. }) { return Err(-11); } // one took it over just now
            udpany::release(e.ofd, None);
            Ok(())
        }
        SockState::InetConnected { sid, .. } if e.sock_type == SOCK_STREAM as u8 => if sid == to || (to == LO && iface::is_lo0(sid)) { Ok(()) } else { Err(-106) },
        SockState::InetConnected { socket_handle, sid, .. } => {
            if udpany::is_server(e.ofd) { return collapse(pid, slot, &e, to); }
            if sid == to { return Ok(()); }
            let local = stack_for(sid).as_ref().and_then(|s| s.socket_set.try_get::<udp::Socket>(socket_handle)).and_then(|u| u.endpoint().addr);
            if local.is_some() { return Err(-99); } // the address of the other interface
            if udp_migrate(pid, fd, socket_handle, sid, to) { Ok(()) } else { Err(-12) }
        }
        SockState::IcmpBound { socket_handle, sid } => {
            if sid == to { return Ok(()); }
            // A raw socket has one on every stack (`icmpany`); a ping socket gets a new one at its next send.
            let (state, old) = match icmpany::of(e.ofd) {
                Some(_) => (SockState::IcmpBound { socket_handle: icmpany::socket_on(e.ofd, to).ok_or(-12)?, sid: to }, None),
                None => (SockState::IcmpUnbound, Some(socket_handle)),
            };
            {
                let mut tbls = SOCK_TABLES.lock();
                let row = find_tbl(pid, &mut *tbls).and_then(|t| t.socks.get_mut(slot)).filter(|x| x.in_use && x.ofd == e.ofd).ok_or(-9)?;
                if !matches!(row.state, SockState::IcmpBound { sid: s, .. } if s == sid) { return Err(-11); }
                row.state = state;
                share_state(&mut *tbls, pid, slot);
            }
            if let (Some(h), Some(s)) = (old, stack_for(sid).as_mut()) { release_inet_socket(s, h); }
            sock_state_moved(&[inet_key(sid, socket_handle), sock_state_key(e.ofd)]);
            Ok(())
        }
        _ => Ok(()),
    }
}

/// The state of the UDP socket `e` with `port` on every address and no smoltcp socket.
pub(crate) fn wildcard(e: &SockEntry, port: u16) -> SockState {
    let ip = if e.domain as usize == AF_INET6 { IpAddress::Ipv6(smoltcp::wire::Ipv6Address([0; 16])) } else { IpAddress::v4(0, 0, 0, 0) };
    SockState::InetBound { domain: e.domain, sock_type: e.sock_type, local_endpoint: IpEndpoint::new(ip, port) }
}

/// A wildcard UDP server keeps its socket on `to` only; without one there it gets one first, or stays as it is.
fn collapse(pid: u32, slot: usize, e: &SockEntry, to: Sid) -> Result<(), i32> {
    if !udpany::ensure(e.ofd, to) { return Err(-12); }
    let mut tbls = SOCK_TABLES.lock();
    let row = find_tbl(pid, &mut *tbls).and_then(|t| t.socks.get_mut(slot)).filter(|x| x.in_use && x.ofd == e.ofd).ok_or(-9)?;
    let SockState::InetConnected { socket_handle, remote_endpoint, sid } = row.state else { return Err(-11) };
    let Some(kept) = udpany::collapse(e.ofd, to) else { return Err(-11) };
    row.state = match kept {
        Some(h) => SockState::InetConnected { socket_handle: h, remote_endpoint, sid: to },
        None => wildcard(e, row.bound_port),
    };
    share_state(&mut *tbls, pid, slot);
    drop(tbls);
    sock_state_moved(&[inet_key(sid, socket_handle), sock_state_key(e.ofd)]);
    if kept.is_none() { udp_materialize(pid, slot, None, 0, false)?; }
    Ok(())
}

/// The socket is bound to no interface any more: what it has goes on all of them again.
fn release(pid: u32, slot: usize, ns: u16) -> Result<(), i32> {
    if let Some(r) = relisten(pid, slot, ns, None) { return r; }
    let e = entry(pid, slot)?;
    match e.state {
        SockState::InetConnected { .. } if e.sock_type == SOCK_DGRAM as u8 && !udpany::is_server(e.ofd) => {
            let tbls = SOCK_TABLES.lock();
            let now = tbls.of(pid).and_then(|t| t.socks.get(slot)).filter(|x| x.in_use && x.ofd == e.ofd).ok_or(-9)?;
            let SockState::InetConnected { socket_handle, remote_endpoint: None, sid } = now.state else { return Ok(()) };
            let any = stack_for(sid).as_ref().and_then(|s| s.socket_set.try_get::<udp::Socket>(socket_handle)).is_some_and(|u| u.endpoint().addr.is_none());
            if any && now.bound_port != 0 { udpany::create(ns, e.ofd, sid, socket_handle, now.bound_port, udp_family(&e, None)); }
            Ok(())
        }
        // One without a socket: a server that waits for its first interface, as after bind().
        SockState::InetBound { .. } if e.sock_type == SOCK_DGRAM as u8 => {
            {
                let mut tbls = SOCK_TABLES.lock();
                let row = find_tbl(pid, &mut *tbls).and_then(|t| t.socks.get_mut(slot)).filter(|x| x.in_use && x.ofd == e.ofd).ok_or(-9)?;
                let SockState::InetBound { local_endpoint, .. } = row.state else { return Ok(()) };
                if !local_endpoint.addr.is_unspecified() || row.bound_port == 0 || udpany::is_server(e.ofd) || sock_opts(e.ofd).dev != 0 { return Ok(()); }
                row.state = wildcard(&e, row.bound_port);
                udpany::create_pending(ns, e.ofd, row.bound_port, udp_family(&e, None));
                share_state(&mut *tbls, pid, slot);
            }
            // The interfaces that are there already. Without memory for them it stays bound to its own (`set`).
            if ns == 0 || vif::lo_up_sid(ns).is_some() || tunbe::has_vifs(ns) {
                if let Err(-12) = udp_materialize(pid, slot, None, 0, true) {
                    let tbls = SOCK_TABLES.lock();
                    let row = tbls.of(pid).and_then(|t| t.socks.get(slot)).filter(|x| x.in_use && x.ofd == e.ofd).ok_or(-9)?;
                    if let SockState::InetBound { .. } = row.state { udpany::release(e.ofd, None); return Err(-12); }
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}
