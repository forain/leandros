//! DNS over UDP, the libc resolver, connect(AF_UNSPEC).

use std::ffi::{CStr, CString};
use std::time::Instant;

use crate::sys::*;

/// A DNS A query for `name`.
pub fn dns_query(id: u16, name: &str) -> Vec<u8> {
    let mut q = vec![(id >> 8) as u8, id as u8, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]; // RD, QD=1
    for l in name.split('.').filter(|l| !l.is_empty()) {
        q.push(l.len() as u8);
        q.extend_from_slice(l.as_bytes());
    }
    q.extend_from_slice(&[0, 0, 1, 0, 1]); // A, IN
    q
}

/// The number of answers, if `r` is a good reply to query `id`.
pub fn dns_ok(r: &[u8], id: u16) -> Option<u16> {
    if r.len() < 12 || u16::from_be_bytes([r[0], r[1]]) != id || r[2] & 0x80 == 0 || r[3] & 0x0f != 0 { return None; }
    Some(u16::from_be_bytes([r[6], r[7]]))
}

pub fn dns_raw(dns: &str, name: &str) {
    const N: &str = "udp_dns_raw";
    let s = match Sock::udp() { Ok(s) => s, Err(e) => return fail(N, format!("socket: {}", strerror(e))) };
    let to = sin4(dns, 53);
    let id = (pid().wrapping_mul(31).wrapping_add(7)) as u16;
    let q = dns_query(id, name);
    let mut r = [0u8; 1500];
    for _ in 0..3 {
        if s.sendto(&q, &to) != q.len() as isize { return fail(N, format!("sendto: {}", last())); }
        let t0 = Instant::now();
        while ms_since(t0) < 2000 {
            if s.poll(libc::POLLIN, (2000 - ms_since(t0)).max(0) as i32).0 <= 0 { continue; }
            let n = s.recv(&mut r, libc::MSG_DONTWAIT);
            if let Some(an) = dns_ok(&r[..n.max(0) as usize], id) {
                println!("{N}: {name} via {dns}: {an} answers, {n} bytes");
                return if an > 0 { pass(N) } else { fail(N, "no answers") };
            }
        }
    }
    fail(N, format!("no reply from {dns}:53 in 3 x 2 s"));
}

pub fn getaddrinfo(name: &str) {
    const N: &str = "udp_getaddrinfo";
    let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
    hints.ai_family = libc::AF_INET;
    hints.ai_socktype = libc::SOCK_STREAM;
    let mut res: *mut libc::addrinfo = std::ptr::null_mut();
    let t0 = Instant::now();
    let host = CString::new(name).unwrap_or_default();
    let r = unsafe { libc::getaddrinfo(host.as_ptr(), c"80".as_ptr(), &hints, &mut res) };
    if r != 0 {
        let why = unsafe { CStr::from_ptr(libc::gai_strerror(r)) }.to_string_lossy();
        return fail(N, format!("getaddrinfo({name}): {why}"));
    }
    let ip = unsafe { let ip = ip_str(&*(*res).ai_addr.cast::<libc::sockaddr_in>()); libc::freeaddrinfo(res); ip };
    println!("{N}: {name} -> {ip} in {} ms", ms_since(t0));
    pass(N);
}

/// connect(AF_UNSPEC) disconnects an inet socket (Linux): UDP forgets the peer and drops an auto-bound port, TCP stays inet.
pub fn connect_unspec() {
    fn run() -> Result<(), String> {
        let mut un: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        un.sin_family = libc::AF_UNSPEC as _;
        let u = Sock::udp().map_err(|e| format!("udp setup: {}", strerror(e)))?;
        if u.bind(&sin4("127.0.0.1", 0)) < 0 || u.connect(&sin4("127.0.0.1", 9)) < 0 { return Err(format!("udp setup: {}", last())); }
        if u.connect(&un) != 0 { return Err(format!("udp connect(AF_UNSPEC): {}", last())); }
        let mut q: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        let mut l = std::mem::size_of_val(&q) as libc::socklen_t;
        if unsafe { libc::getpeername(u.fd(), (&mut q as *mut libc::sockaddr_in).cast(), &mut l) } == 0 || errno() != libc::ENOTCONN {
            return Err("udp still has a peer after AF_UNSPEC".into());
        }
        if u.local_port() != 0 { return Err(format!("udp bind(0) port {} kept after AF_UNSPEC (Linux drops it)", u.local_port())); }
        let t = Sock::tcp().map_err(|e| format!("tcp connect(AF_UNSPEC) on a fresh socket: {}", strerror(e)))?;
        if t.connect(&un) != 0 { return Err(format!("tcp connect(AF_UNSPEC) on a fresh socket: {}", last())); }
        Ok(())
    }
    verdict("connect_unspec", run());
}

/// An IPv6 datagram socket connects to a sockaddr_in, sees the peer as ::ffff:a.b.c.d, and exchanges datagrams with it. Not
/// with IPV6_V6ONLY, bound to an IPv6 address, or as a TCP socket. As measured on Linux 7.3.
pub fn v6_connect_v4() {
    use libc::{AF_INET6, EAFNOSUPPORT, EINVAL, IPPROTO_IPV6, IPV6_V6ONLY, SOCK_DGRAM, SOCK_STREAM};
    fn name(s: &Sock, f: unsafe extern "C" fn(i32, *mut libc::sockaddr, *mut u32) -> i32) -> Option<(std::net::Ipv6Addr, u16)> {
        let mut a: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
        let mut l = 28;
        (unsafe { f(s.fd(), (&mut a as *mut libc::sockaddr_in6).cast(), &mut l) } == 0 && l == 28 && a.sin6_family as i32 == AF_INET6)
            .then(|| (a.sin6_addr.s6_addr.into(), u16::from_be(a.sin6_port)))
    }
    fn run() -> Result<(), String> {
        let new = |ty| Sock::new(AF_INET6, ty, 0).map_err(|e| format!("socket: {}", strerror(e)));
        let srv = Sock::udp().map_err(strerror)?;
        if srv.bind(&sin4("127.0.0.1", 0)) != 0 { return Err(format!("bind: {}", last())); }
        let to = sin4("127.0.0.1", srv.local_port());
        let mapped = "::ffff:127.0.0.1".parse().unwrap();
        let s = new(SOCK_DGRAM)?;
        if s.connect(&to) != 0 { return Err(format!("connect: {}", last())); }
        let (peer, local) = (name(&s, libc::getpeername), name(&s, libc::getsockname));
        if peer != Some((mapped, srv.local_port())) { return Err(format!("getpeername: {peer:?}")); }
        let Some((addr, port)) = local.filter(|l| l.0 == mapped && l.1 != 0) else { return Err(format!("getsockname: {local:?}")) };
        let mut b = [0u8; 8];
        if s.send(b"there", 0) != 5 || srv.poll(libc::POLLIN, 3000).0 != 1 || srv.recv(&mut b, 0) != 5 { return Err(format!("sent to {addr}: {}", last())); }
        if srv.sendto(b"back", &sin4("127.0.0.1", port)) != 4 || s.poll(libc::POLLIN, 3000).0 != 1 || s.recv(&mut b, 0) != 4 { return Err(format!("no answer: {}", last())); }
        let refused = |what: &str, s: &Sock, len: u32, want: i32| match unsafe { libc::connect(s.fd(), (&to as *const libc::sockaddr_in).cast(), len) } {
            -1 if errno() == want => Ok(()),
            n => Err(format!("{what}: {n} ({}), want {}", last(), strerror(want))),
        };
        refused("8 bytes of address", &new(SOCK_DGRAM)?, 8, EINVAL)?;
        refused("TCP", &new(SOCK_STREAM)?, 16, EINVAL)?;
        let only = new(SOCK_DGRAM)?;
        if only.seti(IPPROTO_IPV6, IPV6_V6ONLY, 1) != 0 { return Err(format!("IPV6_V6ONLY: {}", last())); }
        refused("IPV6_V6ONLY", &only, 16, EAFNOSUPPORT)?;
        let bound = new(SOCK_DGRAM)?;
        let mut a: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
        a.sin6_family = AF_INET6 as _;
        a.sin6_addr.s6_addr[15] = 1;
        if unsafe { libc::bind(bound.fd(), (&a as *const libc::sockaddr_in6).cast(), 28) } != 0 { return Err(format!("bind to ::1: {}", last())); }
        refused("bound to ::1", &bound, 16, EAFNOSUPPORT)
    }
    verdict("udp6_connect_v4", run());
}

/// A UDP server on INADDR_ANY with datagrams waiting on two interfaces: a burst over loopback that fits Linux's default
/// receive buffer arrives whole, the datagram from the network gets its turn inside it, and recv() returns what MSG_PEEK showed.
pub fn any_two_links(dns: &str, name: &str) {
    const N: &str = "udp_any_two_links";
    const BURST: u32 = 200;
    if dns.starts_with("127.") { return skip(N, "(the name server is local)"); }
    let run = || -> Result<Option<usize>, String> {
        let (s, c) = (Sock::udp().map_err(strerror)?, Sock::udp().map_err(strerror)?);
        // A chosen port, not port 0: only that is a server on every interface.
        let port = (0..50).map(|i| (20000 + (pid() + i * 37) % 10000) as u16).find(|&p| s.bind(&sin4("0.0.0.0", p)) == 0)
            .ok_or_else(|| format!("bind: {}", last()))?;
        let to = sin4("127.0.0.1", port);
        let (mut b, mut k) = ([0u8; 1500], [0u8; 1500]);
        // The server is busy on loopback.
        for i in 0..3 {
            if c.sendto(b"warm", &to) != 4 || s.poll(libc::POLLIN, 2000).0 != 1 || s.recv(&mut b, 0) != 4 {
                return Err(format!("loopback datagram {i}: {}", last()));
            }
        }
        let id = pid().wrapping_mul(17).wrapping_add(3) as u16;
        let q = dns_query(id, name);
        if s.sendto(&q, &sin4(dns, 53)) != q.len() as isize || s.poll(libc::POLLIN, 3000).0 != 1 { return Ok(None); }
        for i in 0..BURST {
            if c.sendto(&i.to_ne_bytes(), &to) != 4 { return Err(format!("send {i}: {}", last())); }
        }
        let (mut got, mut dns_at, mut ordered, mut peeked) = (0u32, None, true, true);
        for i in 0..BURST as usize + 8 {
            if s.poll(libc::POLLIN, 500).0 != 1 { break; }
            let kn = s.recv(&mut k, libc::MSG_PEEK | libc::MSG_DONTWAIT);
            let n = s.recv(&mut b, libc::MSG_DONTWAIT);
            if n < 0 { break; }
            let d = &b[..n as usize];
            if kn != n || k[..n as usize] != *d { peeked = false; }
            if let Ok(v) = <[u8; 4]>::try_from(d) {
                if u32::from_ne_bytes(v) != got { ordered = false; }
                got += 1;
            } else if n >= 12 && u16::from_be_bytes([d[0], d[1]]) == id && dns_at.is_none() { dns_at = Some(i); }
        }
        if got != BURST { return Err(format!("{got} of {BURST} loopback datagrams")); }
        if !ordered { return Err("loopback datagrams out of order".into()); }
        if !peeked { return Err("recv returned another datagram than MSG_PEEK".into()); }
        match dns_at {
            None => Err("the datagram from the network was not received".into()),
            Some(at) if at >= BURST as usize => Err("the datagram from the network came after the whole burst".into()),
            at => Ok(at),
        }
    };
    match run() {
        Ok(None) => skip(N, "(no answer from the name server)"),
        Ok(Some(at)) => { println!("{N}: network datagram at {at} of {BURST}"); pass(N) }
        Err(e) => fail(N, e),
    }
}
