//! The source address of a UDP datagram over IPv6: fixed by connect() and told by getsockname(), or given with IPV6_PKTINFO.
//!
//! In two network namespaces joined as podman joins a container to its network: `s6br`, a bridge, with one end of a veth pair in
//! the first; the other end, `s6b`, in the second, whose default route is the bridge. All values as measured on Linux 7.3.

use std::net::Ipv6Addr;

use libc::{c_int, sockaddr_in6, AF_INET6, EINVAL, ENETUNREACH, ENODEV, SOCK_CLOEXEC, SOCK_DGRAM, SOCK_RAW};

use crate::small::apart;
use crate::sys::{errno, euid, last, skip, strerror, verdict, Sock};

macro_rules! check { ($c:expr, $($a:tt)*) => { if !$c { return Err(format!($($a)*)); } } }

type R<T> = Result<T, String>;

const LINK: &str = "s6b";
/// The bridge, an address behind it, and those of `s6b`. NEAR is nearer to FAR than OWN is.
const GW: &str = "2001:db8:5::1";
const FAR: &str = "2001:db8:ffff::1";
const OWN: &str = "2001:db8:5::8";
const OWN2: &str = "2001:db8:5::9";
const NEAR: &str = "2001:db8:fff0::2";
const GW_LL: &str = "fe80::5:1";
const OWN_LL: &str = "fe80::5:8";

fn ip(s: &str) -> Ipv6Addr { s.parse().unwrap() }
fn sin6(a: &str, port: u16, scope: u32) -> sockaddr_in6 {
    let mut s: sockaddr_in6 = unsafe { std::mem::zeroed() };
    s.sin6_family = AF_INET6 as _;
    s.sin6_port = port.to_be();
    s.sin6_addr.s6_addr = ip(a).octets();
    s.sin6_scope_id = scope;
    s
}
fn udp() -> R<Sock> { Sock::new(AF_INET6, SOCK_DGRAM | SOCK_CLOEXEC, 0).map_err(|e| format!("socket: {}", strerror(e))) }
fn connect(s: &Sock, a: &sockaddr_in6) -> c_int { unsafe { libc::connect(s.fd(), (a as *const sockaddr_in6).cast(), 28) } }
fn bind(s: &Sock, a: &sockaddr_in6) -> c_int { unsafe { libc::bind(s.fd(), (a as *const sockaddr_in6).cast(), 28) } }
/// getsockname: address, port, scope id.
fn name(s: &Sock) -> R<(Ipv6Addr, u16, u32)> {
    let mut a = sin6("::", 0, 0);
    let mut l = 28;
    let r = unsafe { libc::getsockname(s.fd(), (&mut a as *mut sockaddr_in6).cast(), &mut l) };
    check!(r == 0 && l == 28 && a.sin6_family as c_int == AF_INET6, "getsockname: {r}, {l} bytes, family {}", a.sin6_family);
    Ok((a.sin6_addr.s6_addr.into(), u16::from_be(a.sin6_port), a.sin6_scope_id))
}
fn index(n: &str) -> R<u32> {
    let c = std::ffi::CString::new(n).unwrap_or_default();
    match unsafe { libc::if_nametoindex(c.as_ptr()) } { 0 => Err(format!("no link {n}")), i => Ok(i) }
}

// ---- netlink ----------------------------------------------------------------------------------------------------------------

fn attr(ty: u16, d: &[u8]) -> Vec<u8> {
    let mut v = ((d.len() + 4) as u16).to_ne_bytes().to_vec();
    v.extend(ty.to_ne_bytes());
    v.extend(d);
    v.resize(v.len().next_multiple_of(4), 0);
    v
}
fn message(ty: u16, flags: u16, body: &[&[u8]]) -> Vec<u8> {
    let n: usize = body.iter().map(|b| b.len()).sum();
    let mut m = ((16 + n) as u32).to_ne_bytes().to_vec();
    m.extend(ty.to_ne_bytes());
    m.extend((flags | 1).to_ne_bytes()); // NLM_F_REQUEST
    m.extend([1, 0, 0, 0, 0, 0, 0, 0]);
    body.iter().for_each(|b| m.extend(*b));
    m
}
/// Creates (or, with `ty` RTM_SETLINK, changes) something with rtnetlink.
fn rtnl(what: &str, ty: u16, body: &[&[u8]]) -> R<()> {
    let s = Sock::new(libc::AF_NETLINK, SOCK_RAW, 0).map_err(strerror)?;
    let m = message(ty, if ty == 19 { 4 } else { 0x604 }, body); // NLM_F_ACK, and NLM_F_CREATE | NLM_F_EXCL
    check!(s.send(&m, 0) == m.len() as isize, "{what}: send: {}", last());
    let mut b = [0u8; 1024];
    check!(s.poll(libc::POLLIN, 5000).0 == 1, "{what}: no answer");
    let n = s.recv(&mut b, 0);
    check!(n >= 20 && b[4] == 2, "{what}: {n} bytes, type {}", b[4]);
    match i32::from_ne_bytes([b[16], b[17], b[18], b[19]]) { 0 => Ok(()), e => Err(format!("{what}: {}", strerror(-e))) }
}
/// A link message: ifinfomsg of `index`, up or not.
fn link(index: u32, up: u32) -> Vec<u8> {
    let mut b = vec![0; 4];
    [index, up, up].iter().for_each(|w| b.extend(w.to_ne_bytes()));
    b
}
fn up(n: &str) -> R<()> { rtnl(&format!("{n} up"), 19, &[&link(index(n)?, 1)]) }
fn add_addr(n: &str, a: &str, plen: u8) -> R<()> {
    let mut b = vec![AF_INET6 as u8, plen, 0, 0];
    b.extend(index(n)?.to_ne_bytes());
    // IFA_F_NODAD: usable at once.
    rtnl(&format!("{a} on {n}"), 20, &[&b, &attr(2, &ip(a).octets()), &attr(1, &ip(a).octets()), &attr(8, &2u32.to_ne_bytes())])
}

/// The two namespaces. The process is in that of `s6b`; `srv`, on every address, is in that of the bridge.
struct Net { srv: Sock, port: u16, link: u32 }

fn net() -> R<Net> {
    let unshare = || unsafe { libc::unshare(libc::CLONE_NEWNET) };
    check!(unshare() == 0, "unshare: {}", last());
    let open = || unsafe { libc::open(c"/proc/self/ns/net".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    let outer = open();
    up("lo")?;
    check!(unshare() == 0, "second unshare: {}", last());
    let inner = open();
    check!(outer >= 0 && inner >= 0, "/proc/self/ns/net: {}", last());
    let enter = |ns| if unsafe { libc::setns(ns, libc::CLONE_NEWNET) } == 0 { Ok(()) } else { Err(format!("setns: {}", last())) };
    up("lo")?;
    enter(outer)?;
    rtnl("bridge", 16, &[&link(0, 0), &attr(3, b"s6br\0"), &attr(18, &attr(1, b"bridge\0"))])?;
    // The other end is made in the inner namespace.
    let peer = [link(0, 0), attr(3, b"s6b\0"), attr(28, &inner.to_ne_bytes())].concat();
    rtnl("veth", 16, &[&link(0, 0), &attr(3, b"s6a\0"), &attr(18, &[attr(1, b"veth\0"), attr(2, &attr(1, &peer))].concat())])?;
    rtnl("s6a into the bridge", 19, &[&link(index("s6a")?, 0), &attr(10, &index("s6br")?.to_ne_bytes())])?;
    up("s6br")?;
    up("s6a")?;
    for (a, p) in [(GW, 64), (GW_LL, 64), (FAR, 128)] { add_addr("s6br", a, p)?; }
    let srv = udp()?;
    check!(bind(&srv, &sin6("::", 0, 0)) == 0, "bind: {}", last());
    let port = name(&srv)?.1;
    enter(inner)?;
    up(LINK)?;
    for (a, p) in [(OWN, 64), (OWN_LL, 64)] { add_addr(LINK, a, p)?; }
    let link = index(LINK)?;
    // The default route.
    rtnl("route", 24, &[&[AF_INET6 as u8, 0, 0, 0, 254, 3, 0, 1, 0, 0, 0, 0], &attr(5, &ip(GW).octets()), &attr(4, &link.to_ne_bytes())])?;
    let n = Net { srv, port, link };
    // Until the bridge forwards.
    let c = udp()?;
    for _ in 0..50 {
        let r = send(&c, None, Some(&sin6(GW, port, 0)));
        if r == 2 && n.srv.poll(libc::POLLIN, 200).0 == 1 { n.drain(); return Ok(n); }
    }
    Err(format!("no way over the bridge: {}", last()))
}

impl Net {
    fn drain(&self) { while self.srv.poll(libc::POLLIN, 100).0 == 1 { self.srv.recv(&mut [0; 8], libc::MSG_DONTWAIT); } }
    /// Who sent the next datagram.
    fn from(&self) -> R<Ipv6Addr> { from(&self.srv) }
}
fn from(srv: &Sock) -> R<Ipv6Addr> {
    check!(srv.poll(libc::POLLIN, 3000).0 == 1, "nothing arrived");
    let (mut b, mut a, mut l) = ([0u8; 8], sin6("::", 0, 0), 28);
    let n = unsafe { libc::recvfrom(srv.fd(), b.as_mut_ptr().cast(), 8, 0, (&mut a as *mut sockaddr_in6).cast(), &mut l) };
    check!(n == 2, "recvfrom: {n}, {}", last());
    Ok(a.sin6_addr.s6_addr.into())
}

/// sendmsg of two bytes, with an IPV6_PKTINFO message of `info` if there is one.
fn send(s: &Sock, info: Option<&[u8]>, to: Option<&sockaddr_in6>) -> isize {
    let mut c = [0u64; 6];
    let mut h: libc::msghdr = unsafe { std::mem::zeroed() };
    let mut iv = libc::iovec { iov_base: b"hi".as_ptr() as *mut _, iov_len: 2 };
    h.msg_iov = &mut iv;
    h.msg_iovlen = 1;
    if let Some(t) = to { h.msg_name = t as *const sockaddr_in6 as *mut _; h.msg_namelen = 28; }
    if let Some(d) = info {
        h.msg_control = c.as_mut_ptr().cast();
        h.msg_controllen = 40;
        unsafe {
            let m = libc::CMSG_FIRSTHDR(&h);
            (*m).cmsg_level = libc::IPPROTO_IPV6;
            (*m).cmsg_type = libc::IPV6_PKTINFO;
            (*m).cmsg_len = libc::CMSG_LEN(d.len() as u32) as _;
            std::ptr::copy_nonoverlapping(d.as_ptr(), libc::CMSG_DATA(m), d.len());
            h.msg_controllen = libc::CMSG_SPACE(d.len() as u32) as _;
        }
    }
    unsafe { libc::sendmsg(s.fd(), &h, libc::MSG_DONTWAIT) }
}

// ---- what lists sockets -----------------------------------------------------------------------------------------------------

/// The local address of the socket on `port` in /proc/net/udp6.
fn in_proc(port: u16) -> R<Ipv6Addr> {
    let t = std::fs::read_to_string("/proc/net/udp6").map_err(|e| format!("/proc/net/udp6: {e}"))?;
    let l = t.lines().filter_map(|l| l.split_whitespace().nth(1)?.split_once(':')).find(|l| u16::from_str_radix(l.1, 16) == Ok(port));
    let (a, _) = l.ok_or_else(|| format!("port {port} is not in /proc/net/udp6"))?;
    let mut b = [0u8; 16];
    for (i, w) in b.chunks_mut(4).enumerate() {
        let v = a.get(i * 8..i * 8 + 8).and_then(|h| u32::from_str_radix(h, 16).ok()).ok_or_else(|| format!("/proc/net/udp6: {a}"))?;
        w.copy_from_slice(&v.to_ne_bytes());
    }
    Ok(b.into())
}
/// The same from a sock_diag dump; None where the kernel cannot list UDP sockets.
fn in_diag(port: u16) -> R<Option<Ipv6Addr>> {
    let s = Sock::new(libc::AF_NETLINK, SOCK_DGRAM, 4).map_err(strerror)?;
    let mut q = [0u8; 56];
    q[..2].copy_from_slice(&[AF_INET6 as u8, 17]);
    q[4..8].copy_from_slice(&u32::MAX.to_ne_bytes());
    let m = message(20, 0x300, &[&q]); // SOCK_DIAG_BY_FAMILY, NLM_F_DUMP
    check!(s.send(&m, 0) == m.len() as isize, "sock_diag: {}", last());
    let mut b = vec![0u8; 65536];
    loop {
        check!(s.poll(libc::POLLIN, 5000).0 == 1, "sock_diag: no answer");
        let n = s.recv(&mut b, 0);
        check!(n > 0, "sock_diag: {}", last());
        let mut at = 0;
        while at + 16 <= n as usize {
            let len = u32::from_ne_bytes(b[at..at + 4].try_into().unwrap()) as usize;
            let ty = u16::from_ne_bytes([b[at + 4], b[at + 5]]);
            if ty == 2 { return Ok(None); }
            check!(ty != 3 && len >= 16 && at + len <= n as usize, "port {port} is not in sock_diag");
            let d = &b[at + 16..at + len];
            if d.len() >= 24 && u16::from_be_bytes([d[4], d[5]]) == port { return Ok(Some(<[u8; 16]>::try_from(&d[8..24]).unwrap().into())); }
            at += len.next_multiple_of(4);
        }
    }
}

/// Everything that names the local address of `s` says `want`, and a raw ICMPv6 socket can bind to what getsockname says:
/// traceroute6 finds the address for its raw socket so.
fn is(s: &Sock, want: &str, scope: u32) -> R<()> {
    let (a, port, sc) = name(s)?;
    check!(a == ip(want) && port != 0 && sc == scope, "getsockname: {a} port {port} scope {sc}, not {want} scope {scope}");
    let p = in_proc(port)?;
    check!(p == a, "/proc/net/udp6: {p}, not {a}");
    if let Some(d) = in_diag(port)? { check!(d == a, "sock_diag: {d}, not {a}"); }
    if euid() == 0 && a.to_ipv4_mapped().is_none() {
        let raw = Sock::new(AF_INET6, SOCK_RAW, 58).map_err(|e| format!("raw socket: {}", strerror(e)))?;
        check!(bind(&raw, &sin6(want, 0, sc)) == 0, "a raw socket cannot bind to {a}: {}", last());
    }
    Ok(())
}

fn loopback() -> R<()> {
    let srv = udp()?;
    check!(bind(&srv, &sin6("::", 0, 0)) == 0, "bind: {}", last());
    let port = name(&srv)?.1;
    for a in ["::1", "::ffff:127.0.0.1"] {
        let s = udp()?;
        check!(connect(&s, &sin6(a, port, 0)) == 0, "connect to {a}: {}", last());
        is(&s, a, 0).map_err(|e| format!("peer {a}: {e}"))?;
        check!(send(&s, None, None) == 2, "send to {a}: {}", last());
        let f = from(&srv)?;
        check!(f == ip(a), "to {a} from {f}");
    }
    // Somewhere outside, if there is a way: the address of an interface, whatever it is.
    let s = udp()?;
    if connect(&s, &sin6("2001:4860:4860::8888", 33434, 0)) == 0 {
        let a = name(&s)?.0;
        // Not when no interface has a global address yet.
        if a.segments()[0] & 0xe000 == 0x2000 || a.to_ipv4_mapped().is_some() { is(&s, &a.to_string(), 0).map_err(|e| format!("outside: {e}"))?; }
        check!(a.to_ipv4_mapped().is_none(), "the source of a flow to 2001:4860:4860::8888 is {a}");
    }
    Ok(())
}

fn connected() -> R<()> {
    let n = net()?;
    loopback().map_err(|e| format!("own namespace: {e}"))?;
    let far = sin6(FAR, n.port, 0);
    for (what, to, scope, want) in [("on-link", GW, 0, OWN), ("off-link", FAR, 0, OWN), ("link-local", GW_LL, n.link, "")] {
        (|| {
            let s = udp()?;
            check!(connect(&s, &sin6(to, n.port, scope)) == 0, "connect: {}", last());
            // The interface may have a link-local address of its own as well.
            let a = name(&s)?.0;
            let want = if want.is_empty() && a.is_unicast_link_local() { a.to_string() } else if want.is_empty() { OWN_LL.into() } else { want.into() };
            is(&s, &want, scope)?;
            check!(send(&s, None, None) == 2, "send: {}", last());
            let f = n.from()?;
            check!(f == a, "getsockname says {a}, the datagram came from {f}");
            Ok(())
        })().map_err(|e: String| format!("{what} peer: {e}"))?;
    }
    // A connection keeps its address when a better one comes; a new one gets that.
    let old = udp()?;
    check!(connect(&old, &far) == 0, "connect: {}", last());
    add_addr(LINK, NEAR, 64)?;
    is(&old, OWN, 0).map_err(|e| format!("after a new address: {e}"))?;
    check!(send(&old, None, None) == 2, "send: {}", last());
    let f = n.from()?;
    check!(f == ip(OWN), "after a new address the datagram came from {f}, not {OWN}");
    let new = udp()?;
    check!(connect(&new, &far) == 0, "connect: {}", last());
    is(&new, NEAR, 0).map_err(|e| format!("a new socket: {e}"))?;
    // connect(AF_UNSPEC) gives it up.
    let mut none = sin6("::", 0, 0);
    none.sin6_family = libc::AF_UNSPEC as _;
    check!(connect(&old, &none) == 0, "connect(AF_UNSPEC): {}", last());
    let a = name(&old)?.0;
    check!(a.is_unspecified(), "after connect(AF_UNSPEC): {a}");
    check!(connect(&old, &far) == 0, "connect again: {}", last());
    is(&old, NEAR, 0).map_err(|e| format!("connected again: {e}"))?;
    // A bound socket has the address it is bound to.
    let b = udp()?;
    check!(bind(&b, &sin6(OWN, 0, 0)) == 0 && connect(&b, &far) == 0, "bind and connect: {}", last());
    is(&b, OWN, 0).map_err(|e| format!("bound: {e}"))
}

/// getsockname, /proc/net/udp6 and sock_diag name the source address of a connected AF_INET6 UDP socket, which it keeps.
pub fn source() {
    verdict("udp6_source_lo", loopback());
    if euid() != 0 { return skip("udp6_source", "needs root"); }
    verdict("udp6_source", apart("udp6_source", connected));
}

fn info(a: &str, index: u32) -> Vec<u8> { [&ip(a).octets()[..], &index.to_ne_bytes()].concat() }

fn pktinfo() -> R<()> {
    let n = net()?;
    add_addr(LINK, OWN2, 64)?;
    let (lo, ln) = (index("lo")?, n.link);
    let (gw, far, ll) = (sin6(GW, n.port, 0), sin6(FAR, n.port, 0), sin6(GW_LL, n.port, ln));
    let ll0 = sin6(GW_LL, n.port, 0);
    let mut bad = Vec::new();
    // The source address, and the interface where it decides.
    for (what, a, i, to, want) in [
        ("source", OWN2, 0, &gw, OWN2), ("other source", OWN, 0, &gw, OWN), ("source and interface", OWN2, ln, &far, OWN2),
        ("source and another interface", OWN2, lo, &far, OWN2), ("interface", "::", ln, &gw, ""),
        ("global source to link-local", OWN2, ln, &ll, OWN2), ("interface for link-local", "::", ln, &ll0, ""),
        ("link-local source", OWN_LL, ln, &ll, OWN_LL), ("scope for link-local source", OWN_LL, 0, &ll, OWN_LL),
    ] {
        let r = (|| {
            // A new socket, and one that has sent to loopback already.
            for used in [false, true] {
                let s = udp()?;
                if used { check!(send(&s, None, Some(&sin6("::1", 9, 0))) == 2, "send to ::1: {}", last()); }
                check!(send(&s, Some(&info(a, i)), Some(to)) == 2, "used {used}: sendmsg: {}", last());
                let f = n.from().map_err(|e| format!("used {used}: {e}"))?;
                check!(want.is_empty() || f == ip(want), "used {used}: from {f}, not {want}");
            }
            Ok(())
        })();
        if let Err(e) = r { bad.push(format!("{what}: {e}")); }
    }
    // One datagram only, of a connected socket too.
    let c = udp()?;
    check!(connect(&c, &far) == 0, "connect: {}", last());
    let own = name(&c)?.0;
    let other = if own == ip(OWN) { OWN2 } else { OWN };
    for (i, want) in [(Some(info(other, 0)), ip(other)), (None, own)] {
        check!(send(&c, i.as_deref(), None) == 2, "connected: {}", last());
        let f = n.from()?;
        if f != want || name(&c)?.0 != own { bad.push(format!("connected: from {f}, not {want}; getsockname {}", name(&c)?.0)); }
    }
    let map = sin6("::ffff:127.0.0.1", n.port, 0);
    for (what, d, to, want) in [
        ("an address of nobody", info("2001:db8:5::77", 0), &gw, EINVAL),
        ("the peer's address", info(GW, ln), &gw, EINVAL),
        ("no such interface", info("::", 9999), &gw, ENODEV),
        ("a short message", info(OWN2, 0)[..16].to_vec(), &gw, EINVAL),
        ("not the interface of the scope", info("::", lo), &ll, EINVAL),
        ("link-local source of no interface", info(OWN_LL, 0), &gw, EINVAL),
        ("link-local source of another interface", info(OWN_LL, lo), &gw, EINVAL),
        ("an interface without a way", info("::", lo), &gw, ENETUNREACH),
        ("IPv6 source to a mapped address", info(OWN2, 0), &map, EINVAL),
        ("mapped source of nobody", info("::ffff:192.0.2.77", 0), &map, ENETUNREACH),
    ] {
        let s = udp()?;
        let r = send(&s, Some(&d), Some(to));
        let e = if r < 0 { errno() } else { 0 };
        if e != want { bad.push(format!("{what}: {r} ({}), not {}", strerror(e), strerror(want))); }
    }
    // Over IPv4.
    let srv = udp()?;
    check!(bind(&srv, &sin6("::", 0, 0)) == 0, "bind: {}", last());
    let r = send(&udp()?, Some(&info("::ffff:127.0.0.2", 0)), Some(&sin6("::ffff:127.0.0.1", name(&srv)?.1, 0)));
    let f = if r == 2 { from(&srv)? } else { bad.push(format!("mapped source: {}", last())); ip("::ffff:127.0.0.2") };
    if f != ip("::ffff:127.0.0.2") { bad.push(format!("mapped source: from {f}")); }
    if bad.is_empty() { Ok(()) } else { Err(bad.join("; ")) }
}

/// IPV6_PKTINFO with sendmsg: the source address and interface of one datagram, and what is refused.
pub fn sendmsg_pktinfo() {
    if euid() != 0 { return skip("udp6_pktinfo", "needs root"); }
    verdict("udp6_pktinfo", apart("udp6_pktinfo", pktinfo));
}
