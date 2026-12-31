//! ICMP errors, multicast, broadcast, control messages and disconnect (lane udp2).

use crate::sys::*;
use libc::{AF_INET, EAGAIN, EINVAL, MSG_DONTWAIT, POLLIN, SOCK_DGRAM, SOL_SOCKET, SO_REUSEADDR, SO_REUSEPORT};

/// This host's address on the default route's interface (None without one): the source a UDP socket connected to the
/// gateway gets.
pub fn nic_addr() -> Option<String> {
    let gw = crate::base::default_gw()?;
    let s = socket(AF_INET, SOCK_DGRAM, 0);
    let ok = s >= 0 && connect_in(s, &sin4(&gw, 53)) == 0 && sockname(s).sin_addr.s_addr != 0;
    let r = ok.then(|| ntoa(sockname(s).sin_addr.s_addr));
    if s >= 0 { close(s); }
    r
}

/// What a recvmsg with a control buffer brought: pktinfo / tos / ttl / gro (-1 when that cmsg is absent).
pub struct RxInfo { pub have_pi: bool, pub pi: libc::in_pktinfo, pub tos: i32, pub ttl: i32, pub gro: i32, pub flags: i32 }

/// recvmsg with a control buffer; the datagram length, -1 on error.
pub fn recv_info(fd: c_int, buf: &mut [u8], ri: &mut RxInfo, flags: c_int) -> isize {
    let mut ctl = [0u64; 32];
    let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
    let mut from: sockaddr_in = zeroed();
    let mut m: libc::msghdr = zeroed();
    m.msg_name = (&mut from as *mut sockaddr_in).cast(); m.msg_namelen = SIN;
    m.msg_iov = &mut iov; m.msg_iovlen = 1;
    m.msg_control = ctl.as_mut_ptr().cast(); m.msg_controllen = 256;
    *ri = RxInfo { have_pi: false, pi: zeroed(), tos: -1, ttl: -1, gro: -1, flags: 0 };
    let n = unsafe { libc::recvmsg(fd, &mut m, flags) };
    if n < 0 { return n; }
    ri.flags = m.msg_flags;
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(&m);
        while !c.is_null() {
            let (lvl, ty, d) = ((*c).cmsg_level, (*c).cmsg_type, libc::CMSG_DATA(c));
            if lvl == libc::IPPROTO_IP && ty == libc::IP_PKTINFO { ri.have_pi = true; std::ptr::copy_nonoverlapping(d, (&mut ri.pi as *mut libc::in_pktinfo).cast(), std::mem::size_of::<libc::in_pktinfo>()); }
            else if lvl == libc::IPPROTO_IP && ty == libc::IP_TOS { ri.tos = *d as i32; }
            else if lvl == libc::IPPROTO_IP && ty == libc::IP_TTL { ri.ttl = std::ptr::read_unaligned(d.cast::<i32>()); }
            else if lvl == SOL_UDP && ty == UDP_GRO { ri.gro = std::ptr::read_unaligned(d.cast::<i32>()); }
            c = libc::CMSG_NXTHDR(&m, c);
        }
    }
    n
}
pub fn no_rx() -> RxInfo { RxInfo { have_pi: false, pi: zeroed(), tos: -1, ttl: -1, gro: -1, flags: 0 } }

/// A UDP port on 127.0.0.1 that nothing listens on.
pub fn closed_port() -> u16 {
    let mut a = zeroed();
    let t = udp_bound("127.0.0.1", 0, Some(&mut a));
    close(t);
    port_of(&a)
}

/// Connected UDP + ICMP port unreachable: Linux __udp4_lib_err.
pub fn udp_icmp_refused() {
    let n = "udp_icmp_refused";
    if skipped(n) { return; }
    // Both sockets first: a port just freed may be handed out again.
    let c = udp_bound("127.0.0.1", 0, None);
    let u = udp_bound("127.0.0.1", 0, None);
    let cp = closed_port();
    let to = sin4("127.0.0.1", cp);
    if c < 0 || u < 0 || connect_in(c, &to) < 0 { fail!(n, "setup: {}", strerror(errno())); return; }
    let mut b = [0u8; 64];
    send(c, b"x", 0);
    let t0 = now_ms();
    let ev0 = wait_ev(c, POLLIN, 2000);
    let r1 = recv(c, &mut b, MSG_DONTWAIT); let e1 = errno();
    let dt = now_ms() - t0;
    let r2 = recv(c, &mut b, MSG_DONTWAIT); let e2 = errno();
    // The error again, via poll and SO_ERROR (read once).
    send(c, b"y", 0);
    let ev = wait_ev(c, POLLIN, 1000);
    let (se1, se2) = (so_error(c), so_error(c));
    // And via the next send.
    send(c, b"z", 0);
    msleep(100);
    let s3 = send(c, b"w", 0); let e3 = errno();
    let s4 = send(c, b"v", 0);
    // An unconnected socket never sees one (no IP_RECVERR).
    send_to(u, b"x", &to);
    msleep(100);
    let r5 = recv(u, &mut b, MSG_DONTWAIT); let e5 = errno();
    let se5 = so_error(u);
    close(c); close(u);
    let refused = libc::ECONNREFUSED;
    if r1 >= 0 || e1 != refused { fail!(n, "recv after the ICMP: {} {} (want ECONNREFUSED; poll {:#x})", r1, strerror(e1), ev0); }
    else if dt > 1500 { fail!(n, "ECONNREFUSED after {} ms", dt); }
    else if r2 >= 0 || e2 != EAGAIN { fail!(n, "second recv: {} {} (want EAGAIN: the error is read once)", r2, strerror(e2)); }
    else if ev & libc::POLLERR == 0 { fail!(n, "poll after the ICMP: {:#x}, want POLLERR", ev); }
    else if se1 != refused || se2 != 0 { fail!(n, "SO_ERROR {} then {}, want {} then 0", se1, se2, refused); }
    else if s3 >= 0 || e3 != refused { fail!(n, "send after the ICMP: {} {} (want ECONNREFUSED)", s3, strerror(e3)); }
    else if s4 != 1 { fail!(n, "send after the error was read: {}", s4); }
    else if r5 >= 0 || e5 != EAGAIN || se5 != 0 { fail!(n, "unconnected socket: recv {} {}, SO_ERROR {}", r5, strerror(e5), se5); }
    else { pass(n); }
}

/// /proc/net/igmp lists `group` (as Linux prints it) on some interface: 1, 0, or -1 if the file is missing.
pub fn igmp_listed(group: &str) -> i32 {
    let want = format!("{:08X}", pton(group));
    match std::fs::read_to_string("/proc/net/igmp") { Ok(t) => t.lines().any(|l| l.contains(&want)) as i32, Err(_) => -1 }
}

pub fn join(fd: c_int, group: &str, ifaddr: &str, drop: bool) -> c_int {
    let mr = libc::ip_mreq { imr_multiaddr: in_addr(group), imr_interface: in_addr(ifaddr) };
    setopt(fd, libc::IPPROTO_IP, if drop { libc::IP_DROP_MEMBERSHIP } else { libc::IP_ADD_MEMBERSHIP }, &mr)
}

pub fn bound_reuse(port: u16, opt: c_int) -> c_int {
    let fd = socket(AF_INET, SOCK_DGRAM, 0);
    seti(fd, SOL_SOCKET, opt, 1);
    if bind_in(fd, &sin4("0.0.0.0", port)) < 0 { close(fd); return -1; }
    fd
}

/// Count datagrams with payload `want` arriving on fd within ms.
pub fn got(fd: c_int, want: &str, ms: i64) -> i32 {
    let mut k = 0;
    let mut b = [0u8; 256];
    let end = now_ms() + ms;
    // At least one look: with ms = 1 the clock could pass `end` before the first check, and a datagram already queued
    // counted as missing.
    loop {
        if wait_ev(fd, POLLIN, 20) != 0 {
            loop {
                let n = recv(fd, &mut b[..255], MSG_DONTWAIT);
                if n < 0 { break; }
                b[n as usize] = 0;
                if cs(&b) == want { k += 1; }
            }
        }
        if now_ms() >= end { break; }
    }
    k
}

/// Multicast on the NIC: memberships, every socket on the port gets a copy, IP_MULTICAST_LOOP, TTL, IP_PKTINFO,
/// /proc/net/igmp.
pub fn udp_mcast_loop() {
    let n = "udp_mcast_loop";
    if skipped(n) { return; }
    let Some(me) = nic_addr() else { skip(n, "no default route"); return; };
    let g = "239.255.42.99";
    let port = 27011;
    let ip = libc::IPPROTO_IP;
    let a = bound_reuse(port, SO_REUSEADDR);
    let b = bound_reuse(port, SO_REUSEADDR);
    let s = socket(AF_INET, SOCK_DGRAM, 0);
    if a < 0 || b < 0 || s < 0 { fail!(n, "setup: {}", strerror(errno())); return; }
    let ttl = geti(s, ip, libc::IP_MULTICAST_TTL).1;
    let lp = geti(s, ip, libc::IP_MULTICAST_LOOP).1;
    let all = geti(s, ip, IP_MULTICAST_ALL).1;
    let listed0 = igmp_listed(g);
    let ja = join(a, g, "0.0.0.0", false);
    let jb = join(b, g, &me, false);
    let jdup = join(a, g, "0.0.0.0", false); let edup = errno();
    let jbad = join(a, "10.1.2.3", "0.0.0.0", false); let ebad = errno();
    let listed1 = igmp_listed(g);
    seti(a, ip, libc::IP_PKTINFO, 1);
    seti(a, ip, libc::IP_RECVTTL, 1);
    let to = sin4(g, port);
    send_to(s, b"m1", &to);
    let mut buf = [0u8; 64];
    let mut ri = no_rx();
    let ea = wait_ev(a, POLLIN, 1000);
    let na = if ea != 0 { recv_info(a, &mut buf, &mut ri, MSG_DONTWAIT) } else { -1 };
    let nb = got(b, "m1", 300);
    // Loop off: nobody here hears it.
    seti(s, ip, libc::IP_MULTICAST_LOOP, 0);
    send_to(s, b"m2", &to);
    let (na2, nb2) = (got(a, "m2", 300), got(b, "m2", 1));
    seti(s, ip, libc::IP_MULTICAST_LOOP, 1);
    // B leaves; A is still a member, so the interface is, and B, bound to the port, still hears the group
    // (IP_MULTICAST_ALL).
    let lb = join(b, g, &me, true);
    let lb2 = join(b, g, &me, true); let elb2 = errno();
    send_to(s, b"m3", &to);
    let (na3, nb3) = (got(a, "m3", 300), got(b, "m3", 1));
    let la = join(a, g, "0.0.0.0", true);
    let listed2 = igmp_listed(g);
    send_to(s, b"m4", &to);
    let na4 = got(a, "m4", 300);
    close(a); close(b); close(s);
    let me_a = pton(&me);
    if ttl != 1 || lp != 1 || all != 1 { fail!(n, "defaults: MULTICAST_TTL {} LOOP {} ALL {}, want 1 1 1", ttl, lp, all); }
    else if ja != 0 || jb != 0 { fail!(n, "IP_ADD_MEMBERSHIP: {} {} {}", ja, jb, strerror(errno())); }
    else if jdup == 0 || edup != libc::EADDRINUSE { fail!(n, "second join: {} {}, want EADDRINUSE", jdup, strerror(edup)); }
    else if jbad == 0 || ebad != EINVAL { fail!(n, "join of a unicast address: {} {}, want EINVAL", jbad, strerror(ebad)); }
    else if listed0 == 1 || (listed1 != 1 && listed1 != -1) { fail!(n, "/proc/net/igmp: before {}, joined {}", listed0, listed1); }
    else if na != 2 || nb != 1 { fail!(n, "looped datagram: A {} B {}, want 2 and 1", na, nb); }
    else if !ri.have_pi || ntoa(ri.pi.ipi_addr.s_addr) != g || ri.pi.ipi_ifindex <= 1 || ri.pi.ipi_spec_dst.s_addr != me_a {
        fail!(n, "IP_PKTINFO: have {} addr {} ifindex {} spec_dst {}", ri.have_pi as i32, ntoa(ri.pi.ipi_addr.s_addr), ri.pi.ipi_ifindex, ntoa(ri.pi.ipi_spec_dst.s_addr));
    }
    else if ri.ttl != 1 { fail!(n, "IP_TTL cmsg {}, want 1 (multicast TTL)", ri.ttl); }
    else if na2 != 0 || nb2 != 0 { fail!(n, "IP_MULTICAST_LOOP 0: still looped ({} {})", na2, nb2); }
    else if lb != 0 || lb2 == 0 || elb2 != libc::EADDRNOTAVAIL { fail!(n, "IP_DROP_MEMBERSHIP: {}, again {} {}", lb, lb2, strerror(elb2)); }
    else if na3 != 1 || nb3 != 1 { fail!(n, "after B left: A {} B {}, want 1 1", na3, nb3); }
    else if la != 0 || listed2 == 1 { fail!(n, "after both left: drop {}, listed {}", la, listed2); }
    else if na4 != 0 { fail!(n, "datagram after the interface left the group"); }
    else { pass(n); }
}

pub const IP_UNBLOCK_SOURCE: c_int = 37;
pub const IP_BLOCK_SOURCE: c_int = 38;
pub const IP_ADD_SOURCE_MEMBERSHIP: c_int = 39;
pub const IP_DROP_SOURCE_MEMBERSHIP: c_int = 40;
const T_MCAST_JOIN_SOURCE_GROUP: c_int = 46;
const T_MCAST_LEAVE_SOURCE_GROUP: c_int = 47;

/// One of the four ip_mreq_source options.
pub fn srcopt(fd: c_int, opt: c_int, group: &str, src: &str) -> c_int {
    let m: [u32; 3] = [pton(group), 0, pton(src)];
    setopt(fd, libc::IPPROTO_IP, opt, &m)
}

/// struct group_source_req by hand (layout: u32 iface, 128-byte group, 128-byte source).
pub fn gsropt(fd: c_int, opt: c_int, group: &str, src: &str) -> c_int {
    let mut r = [0u8; 264];
    let (g, s) = (sin4(group, 0), sin4(src, 0));
    unsafe {
        std::ptr::copy_nonoverlapping((&g as *const sockaddr_in).cast::<u8>(), r.as_mut_ptr().add(8), std::mem::size_of::<sockaddr_in>());
        std::ptr::copy_nonoverlapping((&s as *const sockaddr_in).cast::<u8>(), r.as_mut_ptr().add(136), std::mem::size_of::<sockaddr_in>());
    }
    setopt(fd, libc::IPPROTO_IP, opt, &r)
}

/// Source-specific multicast: the per-socket source filter.
pub fn udp_mcast_ssm() {
    let n = "udp_mcast_ssm";
    if skipped(n) { return; }
    let Some(me) = nic_addr() else { skip(n, "no default route"); return; };
    let (g, other) = ("239.255.42.98", "192.0.2.77");
    let port = 27021;
    let a = bound_reuse(port, SO_REUSEADDR);
    let b = bound_reuse(port, SO_REUSEADDR);
    let c = bound_reuse(port, SO_REUSEADDR);
    let d = bound_reuse(port, SO_REUSEADDR);
    let s = socket(AF_INET, SOCK_DGRAM, 0);
    if a < 0 || b < 0 || c < 0 || d < 0 || s < 0 { fail!(n, "setup: {}", strerror(errno())); return; }
    let to = sin4(g, port);
    // A includes our source, B only someone else, C joins any-source and blocks us, D joins via MCAST_*.
    let ja = srcopt(a, IP_ADD_SOURCE_MEMBERSHIP, g, &me);
    let jb = srcopt(b, IP_ADD_SOURCE_MEMBERSHIP, g, other);
    let jc = join(c, g, "0.0.0.0", false);
    let bc = srcopt(c, IP_BLOCK_SOURCE, g, &me);
    let jd = gsropt(d, T_MCAST_JOIN_SOURCE_GROUP, g, &me);
    send_to(s, b"s1", &to);
    let na = got(a, "s1", 600); let nb = got(b, "s1", 1); let nc = got(c, "s1", 1); let nd = got(d, "s1", 1);
    // Unblocking C lets us through; dropping A's only source leaves the group, and a socket bound to the port still
    // hears it while the interface is a member (IP_MULTICAST_ALL default), like Linux.
    let uc = srcopt(c, IP_UNBLOCK_SOURCE, g, &me);
    let uc2 = srcopt(c, IP_UNBLOCK_SOURCE, g, &me); let euc2 = errno();
    let da = srcopt(a, IP_DROP_SOURCE_MEMBERSHIP, g, &me);
    let da2 = srcopt(a, IP_DROP_SOURCE_MEMBERSHIP, g, &me); let eda2 = errno();
    send_to(s, b"s2", &to);
    let nc2 = got(c, "s2", 600); let na2 = got(a, "s2", 1); let nd2 = got(d, "s2", 1);
    // Mixing: include sources on B, then a block is EINVAL; a duplicate add is EADDRINUSE; an ASM join over an SSM
    // one too.
    let mix = srcopt(b, IP_BLOCK_SOURCE, g, &me); let emix = errno();
    let dup = srcopt(b, IP_ADD_SOURCE_MEMBERSHIP, g, other); let edup = errno();
    let asm_ = join(b, g, "0.0.0.0", false); let easm = errno();
    // Block-then-add on C (exclude list non-empty) is EINVAL.
    srcopt(c, IP_BLOCK_SOURCE, g, other);
    let mix2 = srcopt(c, IP_ADD_SOURCE_MEMBERSHIP, g, &me); let emix2 = errno();
    // Source ops without a membership: block/drop are EINVAL, MCAST_LEAVE of nothing is an error.
    let e1 = srcopt(s, IP_BLOCK_SOURCE, g, &me); let ee1 = errno();
    let e2 = srcopt(s, IP_DROP_SOURCE_MEMBERSHIP, g, &me); let ee2 = errno();
    let e3 = gsropt(s, T_MCAST_LEAVE_SOURCE_GROUP, g, &me); let ee3 = errno();
    let e4 = srcopt(s, IP_ADD_SOURCE_MEMBERSHIP, "10.1.2.3", &me); let ee4 = errno();
    let dd = gsropt(d, T_MCAST_LEAVE_SOURCE_GROUP, g, &me);
    let edd = errno();
    for fd in [a, b, c, d, s] { close(fd); }
    let (inuse, nota) = (libc::EADDRINUSE, libc::EADDRNOTAVAIL);
    if ja != 0 || jb != 0 || jc != 0 || bc != 0 || jd != 0 { fail!(n, "setup options: {} {} {} {} {} ({})", ja, jb, jc, bc, jd, strerror(errno())); }
    else if na != 1 || nb != 0 || nc != 0 || nd != 1 { fail!(n, "filtered rx: A {} B {} C {} D {}, want 1 0 0 1", na, nb, nc, nd); }
    else if uc != 0 || uc2 == 0 || euc2 != nota { fail!(n, "unblock: {}, again {} {}, want 0 / EADDRNOTAVAIL", uc, uc2, strerror(euc2)); }
    else if da != 0 || da2 == 0 { fail!(n, "drop source: {}, again {} {}", da, da2, strerror(eda2)); }
    else if nc2 != 1 || na2 != 1 || nd2 != 1 { fail!(n, "after unblock/drop: C {} A {} D {}, want 1 1 1", nc2, na2, nd2); }
    else if mix == 0 || emix != EINVAL { fail!(n, "block on an include filter: {} {}, want EINVAL", mix, strerror(emix)); }
    else if dup == 0 || edup != inuse { fail!(n, "duplicate source: {} {}, want EADDRINUSE", dup, strerror(edup)); }
    else if asm_ == 0 || easm != inuse { fail!(n, "ASM join over SSM: {} {}, want EADDRINUSE", asm_, strerror(easm)); }
    else if mix2 == 0 || emix2 != EINVAL { fail!(n, "add on an exclude filter: {} {}, want EINVAL", mix2, strerror(emix2)); }
    else if e1 == 0 || ee1 != EINVAL || e2 == 0 || ee2 != EINVAL { fail!(n, "no membership: block {} {}, drop {} {}, want EINVAL", e1, strerror(ee1), e2, strerror(ee2)); }
    else if e3 == 0 || (ee3 != EINVAL && ee3 != nota) { fail!(n, "MCAST_LEAVE_SOURCE_GROUP without join: {} {}", e3, strerror(ee3)); }
    else if e4 == 0 || ee4 != EINVAL { fail!(n, "source add on a non-source address: {} {}", e4, strerror(ee4)); }
    else if dd != 0 { fail!(n, "MCAST_LEAVE_SOURCE_GROUP: {} {}", dd, strerror(edd)); }
    else { pass(n); }
}

/// SO_BROADCAST is required (EACCES); every socket on the port gets the host's own broadcast (Linux loops broadcast
/// back).
pub fn udp_broadcast() {
    let n = "udp_broadcast";
    if skipped(n) { return; }
    let port = 27013;
    let s = socket(AF_INET, SOCK_DGRAM, 0);
    let (all, lob) = (sin4("255.255.255.255", port), sin4("127.255.255.255", port));
    let s1 = send_to(s, b"b", &all); let e1 = errno();
    let s2 = send_to(s, b"b", &lob); let e2 = errno();
    let c1 = connect_in(s, &all); let ec = errno();
    let gs = { let mut v = 0i32; let mut l = 4 as socklen_t; unsafe { libc::getsockopt(s, SOL_SOCKET, libc::SO_BROADCAST, (&mut v as *mut c_int).cast(), &mut l) }; v };
    let eacces = libc::EACCES;
    if s1 >= 0 || e1 != eacces || s2 >= 0 || e2 != eacces || c1 == 0 || ec != eacces || gs != 0 {
        fail!(n, "without SO_BROADCAST: send {} {}, to 127.255.255.255 {} {}, connect {} {}", s1, strerror(e1), s2, strerror(e2), c1, strerror(ec));
        close(s); return;
    }
    // Every other address of 127/8 is the host itself, also one that ends in 255: no broadcast.
    for to in ["127.0.0.1", "127.0.0.255", "127.1.255.255"] {
        let r = send_to(s, b"u", &sin4(to, port)); let e = errno();
        // With no receiver the answer to the send before may be reported here.
        if r != 1 && e != libc::ECONNREFUSED { fail!(n, "without SO_BROADCAST: send to {} {} {}", to, r, strerror(e)); close(s); return; }
    }
    if nic_addr().is_none() { close(s); pass(n); return; }
    let r1 = bound_reuse(port, SO_REUSEADDR);
    let r2 = bound_reuse(port, SO_REUSEADDR);
    seti(s, SOL_SOCKET, libc::SO_BROADCAST, 1);
    let s3 = send_to(s, b"bc", &all); let e3 = errno();
    let n1 = got(r1, "bc", 600); let n2 = got(r2, "bc", 1);
    close(s); close(r1); close(r2);
    if s3 != 2 { fail!(n, "with SO_BROADCAST: {} {}", s3, strerror(e3)); }
    else if n1 != 1 || n2 != 1 { fail!(n, "own broadcast: {} and {} copies, want 1 each", n1, n2); }
    else { pass(n); }
}

/// Unicast to sockets sharing a port: SO_REUSEADDR -> the last bound; SO_REUSEPORT -> spread by flow; a connected
/// socket gets its peer's.
pub fn udp_reuse_unicast() {
    let n = "udp_reuse_unicast";
    if skipped(n) { return; }
    let mut port = 27015;
    let a = bound_reuse(port, SO_REUSEADDR);
    let b = bound_reuse(port, SO_REUSEADDR);
    let s = socket(AF_INET, SOCK_DGRAM, 0);
    let mut to = sin4("127.0.0.1", port);
    if a < 0 || b < 0 { fail!(n, "setup: {}", strerror(errno())); return; }
    for _ in 0..4 { send_to(s, b"u", &to); }
    let na = got(a, "u", 300); let nb = got(b, "u", 1);
    close(a); close(b); close(s);
    // SO_REUSEPORT: 24 senders (24 flows).
    port = 27017;
    let p = bound_reuse(port, SO_REUSEPORT);
    let q = bound_reuse(port, SO_REUSEPORT);
    to = sin4("127.0.0.1", port);
    // All open at once: 24 different source ports (a port just freed may be handed out again).
    let mut ts = [0; 24];
    for t in ts.iter_mut() {
        *t = socket(AF_INET, SOCK_DGRAM, 0);
        send_to(*t, b"r", &to);
        send_to(*t, b"r", &to);
    }
    let np = got(p, "r", 300); let nq = got(q, "r", 1);
    for t in ts { close(t); }
    close(p); close(q);
    if p < 0 || q < 0 { fail!(n, "SO_REUSEPORT bind: {}", strerror(errno())); }
    else if na != 0 || nb != 4 { fail!(n, "SO_REUSEADDR: first bound got {}, last bound {} (want 0, 4)", na, nb); }
    else if np + nq != 48 || np == 0 || nq == 0 || np % 2 != 0 || nq % 2 != 0 {
        fail!(n, "SO_REUSEPORT: {} + {} of 48 (want both > 0, a flow on one socket)", np, nq);
    }
    else { pass(n); }
}

/// IP_PKTINFO / IP_RECVTOS / IP_RECVTTL on loopback, IP_TOS and IP_TTL on send.
pub fn udp_cmsgs() {
    let n = "udp_cmsgs";
    if skipped(n) { return; }
    let mut ra = zeroed();
    let r = udp_bound("127.0.0.1", 0, Some(&mut ra));
    let s = socket(AF_INET, SOCK_DGRAM, 0);
    let (tos, ttl) = (0xb8, 33);
    let ip = libc::IPPROTO_IP;
    seti(r, ip, libc::IP_PKTINFO, 1);
    seti(r, ip, IP_RECVTOS, 1);
    seti(r, ip, libc::IP_RECVTTL, 1);
    seti(s, ip, libc::IP_TOS, tos);
    seti(s, ip, libc::IP_TTL, ttl);
    let gt = geti(s, ip, libc::IP_TOS).1;
    let gl = geti(s, ip, libc::IP_TTL).1;
    send_to(s, b"c", &ra);
    let mut b = [0u8; 16];
    let mut ri = no_rx();
    wait_ev(r, POLLIN, 1000);
    let k = recv_info(r, &mut b, &mut ri, MSG_DONTWAIT);
    let ke = errno();
    // No cmsg at all once the options are off.
    seti(r, ip, libc::IP_PKTINFO, 0);
    seti(r, ip, IP_RECVTOS, 0);
    seti(r, ip, libc::IP_RECVTTL, 0);
    send_to(s, b"d", &ra);
    wait_ev(r, POLLIN, 1000);
    let mut r2 = no_rx();
    let n2 = recv_info(r, &mut b, &mut r2, MSG_DONTWAIT);
    close(r); close(s);
    if gt != tos || gl != ttl { fail!(n, "getsockopt IP_TOS {:#x} IP_TTL {}", gt, gl); }
    else if k != 1 { fail!(n, "recvmsg: {} {}", k, strerror(ke)); }
    else if !ri.have_pi || ri.pi.ipi_ifindex != 1 || ntoa(ri.pi.ipi_addr.s_addr) != "127.0.0.1" || ntoa(ri.pi.ipi_spec_dst.s_addr) != "127.0.0.1" {
        fail!(n, "IP_PKTINFO: have {} ifindex {} addr {}", ri.have_pi as i32, ri.pi.ipi_ifindex, ntoa(ri.pi.ipi_addr.s_addr));
    }
    else if ri.tos != tos { fail!(n, "IP_TOS cmsg {}, want {}", ri.tos, tos); }
    else if ri.ttl != ttl { fail!(n, "IP_TTL cmsg {}, want {}", ri.ttl, ttl); }
    else if n2 != 1 || r2.have_pi || r2.tos != -1 || r2.ttl != -1 { fail!(n, "options off: {} pi {} tos {} ttl {}", n2, r2.have_pi as i32, r2.tos, r2.ttl); }
    else { pass(n); }
}

/// UDP_GRO: a UDP_SEGMENT send reaches a UDP_GRO socket as one buffer with the segment size in a cmsg (Linux keeps a
/// GSO packet whole for it), and as separate datagrams for a socket without UDP_GRO.
pub fn udp_gro() {
    let n = "udp_gro";
    if skipped(n) { return; }
    let mut ra = zeroed();
    let r = udp_bound("127.0.0.1", 0, Some(&mut ra));
    let s = socket(AF_INET, SOCK_DGRAM, 0);
    let sg = seti(r, SOL_UDP, UDP_GRO, 1);
    let mut v = 0i32;
    { let mut l = 4 as socklen_t; unsafe { libc::getsockopt(r, SOL_UDP, UDP_GRO, (&mut v as *mut c_int).cast(), &mut l) }; }
    seti(s, SOL_UDP, UDP_SEGMENT, 1000);
    let mut big = [0u8; 5500];
    for i in 0..5500 { big[i] = (i % 251) as u8; }
    let sent = send_to(s, &big, &ra);
    let se = errno();
    msleep(100);
    let mut rb = vec![0u8; 65536];
    let mut ri = no_rx();
    let k = recv_info(r, &mut rb, &mut ri, MSG_DONTWAIT);
    let same = k == 5500 && rb[..5500] == big[..];
    drain(r);
    close(r); close(s);
    if sg != 0 || v != 1 { fail!(n, "UDP_GRO setsockopt {}, reads back {}", sg, v); }
    else if sent != 5500 { fail!(n, "GSO send: {} {}", sent, strerror(se)); }
    else if !same || ri.gro != 1000 { fail!(n, "recvmsg {} bytes (intact {}), UDP_GRO cmsg {}; want 5500 and 1000", k, same as i32, ri.gro); }
    else { pass(n); }
}

fn unspec() -> sockaddr { let mut u: sockaddr = zeroed(); u.sa_family = libc::AF_UNSPEC as _; u }
fn connect_unspec(fd: c_int) -> c_int { let u = unspec(); unsafe { libc::connect(fd, &u, std::mem::size_of::<sockaddr>() as socklen_t) } }

/// connect(AF_UNSPEC): a port bind(0)/autobind picked is given up; datagrams queued from the old peer survive a
/// re-connect (Linux).
pub fn udp_disconnect_port() {
    let n = "udp_disconnect_port";
    if skipped(n) { return; }
    let (mut pa, mut pb) = (zeroed(), zeroed());
    let p1 = udp_bound("127.0.0.1", 0, Some(&mut pa));
    let p2 = udp_bound("127.0.0.1", 0, Some(&mut pb));
    let a = socket(AF_INET, SOCK_DGRAM, 0);
    connect_in(a, &pa);
    let port1 = port_of(&sockname(a));
    let d = connect_unspec(a);
    let de = errno();
    let port0 = port_of(&sockname(a));
    // Sending again binds a new port.
    send_to(a, b"n", &pa);
    let port2 = port_of(&sockname(a));
    // Now connected to p1; p1 sends two, then a re-connect to p2.
    connect_in(a, &pa);
    let me = sin4("127.0.0.1", port_of(&sockname(a)));
    send_to(p1, b"q1", &me);
    send_to(p1, b"q2", &me);
    msleep(50);
    connect_in(a, &pb);
    send_to(p1, b"q3", &me); // not the peer any more: dropped
    send_to(p2, b"q4", &me);
    msleep(50);
    let mut b = [[0u8; 8]; 8];
    let mut k = 0;
    while k < 8 {
        let r = recv(a, &mut b[k][..7], MSG_DONTWAIT);
        if r < 0 { break; }
        b[k][r as usize] = 0;
        k += 1;
    }
    // bind() is allowed again after the port went.
    let a2 = socket(AF_INET, SOCK_DGRAM, 0);
    connect_in(a2, &pa);
    connect_unspec(a2);
    let rb = bind_in(a2, &sin4("127.0.0.1", 0));
    let erb = errno();
    close(a); close(a2); close(p1); close(p2);
    let at = |i: usize| if k > i { cs(&b[i]) } else { "-".into() };
    if d != 0 { fail!(n, "connect(AF_UNSPEC): {}", strerror(de)); }
    else if port1 == 0 || port0 != 0 || port2 == 0 { fail!(n, "ports: connected {}, after AF_UNSPEC {} (want 0), after send {}", port1, port0, port2); }
    else if k != 3 || cs(&b[0]) != "q1" || cs(&b[1]) != "q2" || cs(&b[2]) != "q4" {
        fail!(n, "after re-connect read {}: {} {} {} (want q1 q2 q4)", k, at(0), at(1), at(2));
    }
    else if rb != 0 { fail!(n, "bind after AF_UNSPEC: {}", strerror(erb)); }
    else { pass(n); }
}

/// TCP connect(AF_UNSPEC): aborts the connection (the peer sees a reset or EOF), the socket can connect again (Linux
/// tcp_disconnect).
pub fn tcp_disconnect() {
    let n = "tcp_disconnect";
    if skipped(n) { return; }
    let l = socket(AF_INET, libc::SOCK_STREAM, 0);
    seti(l, SOL_SOCKET, SO_REUSEADDR, 1);
    let mut la = sin4("127.0.0.1", 0);
    if bind_in(l, &la) != 0 || listen(l, 4) != 0 { fail!(n, "listener: {}", strerror(errno())); return; }
    la = sockname(l);
    let c = socket(AF_INET, libc::SOCK_STREAM, 0);
    let d0 = connect_unspec(c);
    let d0e = errno();
    let cr = connect_in(c, &la);
    let s = accept(l);
    let d = connect_unspec(c);
    let de = errno();
    let (gp, _) = peername(c); let egp = errno();
    let mut b = [0u8; 8];
    wait_ev(s, POLLIN, 1000);
    let k = recv(s, &mut b, MSG_DONTWAIT); let en = errno();
    let cr2 = connect_in(c, &la); let ecr2 = errno();
    let s2 = accept(l);
    let w = send(c, b"ok", 0);
    let r2 = if s2 >= 0 && wait_ev(s2, POLLIN, 1000) != 0 { recv(s2, &mut b, 0) } else { -1 };
    close(c); close(s); if s2 >= 0 { close(s2); } close(l);
    if d0 != 0 { fail!(n, "AF_UNSPEC on an unconnected socket: {}", strerror(d0e)); }
    else if cr != 0 || s < 0 { fail!(n, "first connect {} accept {}", cr, s); }
    else if d != 0 { fail!(n, "connect(AF_UNSPEC): {}", strerror(de)); }
    else if gp == 0 || egp != libc::ENOTCONN { fail!(n, "getpeername after it: {} {}", gp, strerror(egp)); }
    else if !(k == 0 || (k < 0 && en == libc::ECONNRESET)) { fail!(n, "the peer read {} {}, want a reset (or EOF)", k, strerror(en)); }
    else if cr2 != 0 { fail!(n, "connect again: {}", strerror(ecr2)); }
    else if s2 < 0 || w != 2 || r2 != 2 { fail!(n, "second connection: accept {} send {} recv {}", s2, w, r2); }
    else { pass(n); }
}
