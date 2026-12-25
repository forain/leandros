//! Multicast filters beyond the four ip_mreq_source options: IP_MSFILTER, IP_MULTICAST_ALL=0, MCAST_* group_req at
//! IPPROTO_IP, and the IPv6 group options. Receivers share a port on the NIC; the sender is this host.

use crate::sys::*;
use crate::udp2::{bound_reuse, got, gsropt, join, nic_addr};
use libc::{AF_INET, AF_INET6, EADDRINUSE, EADDRNOTAVAIL, EINVAL, IPPROTO_IP, IPPROTO_IPV6, SOCK_DGRAM, SOL_SOCKET, SO_REUSEADDR};

const IP_MSFILTER: c_int = 41;
pub const T_MCAST_JOIN_GROUP: c_int = 42;
pub const T_MCAST_BLOCK_SOURCE: c_int = 43;
pub const T_MCAST_UNBLOCK_SOURCE: c_int = 44;
pub const T_MCAST_LEAVE_GROUP: c_int = 45;
pub const T_MCAST_JOIN_SOURCE_GROUP: c_int = 46;
pub const T_MCAST_LEAVE_SOURCE_GROUP: c_int = 47;
const MCAST_MSFILTER: c_int = 48;
const IPV6_MULTICAST_ALL: c_int = 29;

fn put<T>(b: &mut [u8], off: usize, v: &T) {
    unsafe { std::ptr::copy_nonoverlapping((v as *const T).cast::<u8>(), b.as_mut_ptr().add(off), std::mem::size_of::<T>()) }
}
fn get<T: Copy>(b: &[u8], off: usize) -> T { unsafe { std::ptr::read_unaligned(b.as_ptr().add(off).cast::<T>()) } }
fn setraw(fd: c_int, lvl: c_int, opt: c_int, b: &[u8], len: usize) -> c_int {
    unsafe { libc::setsockopt(fd, lvl, opt, b.as_ptr().cast(), len as socklen_t) }
}

fn ms_set(fd: c_int, group: &str, fmode: u32, n: usize, srcs: &[&str]) -> c_int {
    let mut b = [0u8; 16 + 4 * 16];
    put(&mut b, 0, &pton(group));
    put(&mut b, 8, &fmode); put(&mut b, 12, &(n as i32));
    for i in 0..n { put(&mut b, 16 + 4 * i, &pton(srcs[i])); }
    setraw(fd, IPPROTO_IP, IP_MSFILTER, &b, 16 + 4 * n)
}

/// Returns the numsrc the kernel reports (-1 on error); *fmode and the first source.
fn ms_get(fd: c_int, group: &str, room: usize, fmode: &mut u32, first: &mut u32) -> i32 {
    let mut b = [0u8; 16 + 4 * 16];
    put(&mut b, 0, &pton(group));
    put(&mut b, 12, &(room as i32));
    let mut l = (16 + 4 * room) as socklen_t;
    if unsafe { libc::getsockopt(fd, IPPROTO_IP, IP_MSFILTER, b.as_mut_ptr().cast(), &mut l) } < 0 { return -1; }
    *fmode = get(&b, 8); *first = get(&b, 16);
    get::<i32>(&b, 12)
}

pub fn udp_mcast_msfilter() {
    let n = "udp_mcast_msfilter";
    if skipped(n) { return; }
    let Some(me) = nic_addr() else { skip(n, "no default route"); return; };
    let (g, other) = ("239.255.42.97", "192.0.2.77");
    let port = 27031;
    let a = bound_reuse(port, SO_REUSEADDR);
    let s = socket(AF_INET, SOCK_DGRAM, 0);
    if a < 0 || s < 0 { fail!(n, "setup: {}", strerror(errno())); return; }
    let to = sin4(g, port);
    let (mut fm, mut first) = (9u32, 0u32);
    let nomem = ms_set(a, g, 0, 0, &[]); let enomem = errno(); // not a member yet
    join(a, g, "0.0.0.0", false);
    let n0 = ms_get(a, g, 4, &mut fm, &mut first); let fm0 = fm;
    let s1 = ms_set(a, g, 1, 1, &[other]); // INCLUDE {OTHER}
    send_to(s, b"f1", &to);
    let r1 = got(a, "f1", 400);
    let n1 = ms_get(a, g, 4, &mut fm, &mut first); let fm1 = fm;
    let s2 = ms_set(a, g, 1, 1, &[&me]); // INCLUDE {me}
    send_to(s, b"f2", &to);
    let r2 = got(a, "f2", 600);
    let s3 = ms_set(a, g, 0, 1, &[&me]); // EXCLUDE {me}
    send_to(s, b"f3", &to);
    let r3 = got(a, "f3", 400);
    let s4 = ms_set(a, g, 1, 0, &[]); // INCLUDE {}: nothing
    send_to(s, b"f4", &to);
    let r4 = got(a, "f4", 400);
    let s5 = ms_set(a, g, 0, 0, &[]); // EXCLUDE {}: all
    send_to(s, b"f5", &to);
    let r5 = got(a, "f5", 600);
    let mut big = [0u8; 16 + 4 * 11];
    put(&mut big, 0, &pton(g)); put(&mut big, 8, &1u32); put(&mut big, 12, &11u32);
    for i in 0..11 { put(&mut big, 16 + 4 * i, &pton(&format!("192.0.2.{}", i + 1))); }
    let s6 = setraw(a, IPPROTO_IP, IP_MSFILTER, &big, big.len()); let e6 = errno();
    // Two sources, room for one: numsrc counts both, one is copied.
    ms_set(a, g, 1, 2, &[other, &me]);
    let n2 = ms_get(a, g, 1, &mut fm, &mut first);
    close(a); close(s);
    if nomem == 0 || enomem != EADDRNOTAVAIL { fail!(n, "set without membership: {} {}, want EADDRNOTAVAIL", nomem, strerror(enomem)); }
    else if n0 != 0 || fm0 != 0 { fail!(n, "default filter: numsrc {} fmode {}, want 0 / EXCLUDE (0)", n0, fm0); }
    else if s1 != 0 || s2 != 0 || s3 != 0 || s4 != 0 || s5 != 0 { fail!(n, "IP_MSFILTER set: {} {} {} {} {} ({})", s1, s2, s3, s4, s5, strerror(errno())); }
    else if r1 != 0 { fail!(n, "INCLUDE {{other}} still heard us"); }
    else if n1 != 1 || fm1 != 1 { fail!(n, "get after INCLUDE {{other}}: numsrc {} fmode {}, want 1 / 1", n1, fm1); }
    else if r2 != 1 { fail!(n, "INCLUDE {{me}}: heard {}, want 1", r2); }
    else if r3 != 0 { fail!(n, "EXCLUDE {{me}} still heard us"); }
    else if r4 != 0 { fail!(n, "INCLUDE {{}} still heard us"); }
    else if r5 != 1 { fail!(n, "EXCLUDE {{}}: heard {}, want 1", r5); }
    else if s6 == 0 || e6 != libc::ENOBUFS { fail!(n, "11 sources: {} {}, want ENOBUFS", s6, strerror(e6)); }
    else if n2 != 2 { fail!(n, "numsrc with a short buffer: {}, want 2", n2); }
    else { pass(n); }
}

/// IP_MULTICAST_ALL=0: a socket hears only the groups it joined itself.
pub fn udp_mcast_all() {
    let n = "udp_mcast_all";
    if skipped(n) { return; }
    if nic_addr().is_none() { skip(n, "no default route"); return; }
    let g = "239.255.42.96";
    let port = 27032;
    let a = bound_reuse(port, SO_REUSEADDR);
    let b = bound_reuse(port, SO_REUSEADDR);
    let s = socket(AF_INET, SOCK_DGRAM, 0);
    if a < 0 || b < 0 || s < 0 { fail!(n, "setup: {}", strerror(errno())); return; }
    let to = sin4(g, port);
    join(b, g, "0.0.0.0", false); // the interface is a member via B
    let sa = seti(a, IPPROTO_IP, IP_MULTICAST_ALL, 0);
    let v = geti(a, IPPROTO_IP, IP_MULTICAST_ALL).1;
    send_to(s, b"a1", &to);
    let (ra, rb) = (got(a, "a1", 400), got(b, "a1", 600));
    let ja = join(a, g, "0.0.0.0", false); // A joins: it hears it
    send_to(s, b"a2", &to);
    let ra2 = got(a, "a2", 600);
    let la = join(a, g, "0.0.0.0", true); // and not after leaving
    send_to(s, b"a3", &to);
    let (ra3, rb3) = (got(a, "a3", 400), got(b, "a3", 600));
    seti(a, IPPROTO_IP, IP_MULTICAST_ALL, 1); // default again
    send_to(s, b"a4", &to);
    let ra4 = got(a, "a4", 600);
    close(a); close(b); close(s);
    if sa != 0 || v != 0 { fail!(n, "IP_MULTICAST_ALL=0: set {}, reads {}", sa, v); }
    else if ra != 0 || rb != 1 { fail!(n, "nonmember with ALL=0 heard {} (member {}), want 0 1", ra, rb); }
    else if ja != 0 || ra2 != 1 { fail!(n, "after own join: join {} heard {}, want 0 1", ja, ra2); }
    else if la != 0 || ra3 != 0 || rb3 != 1 { fail!(n, "after own leave: leave {} heard {} (B {}), want 0 0 1", la, ra3, rb3); }
    else if ra4 != 1 { fail!(n, "ALL=1 again: heard {}, want 1", ra4); }
    else { pass(n); }
}

/// MCAST_JOIN_GROUP / LEAVE_GROUP / BLOCK_SOURCE / UNBLOCK_SOURCE (group_req).
pub fn udp_mcast_group_req() {
    let n = "udp_mcast_group_req";
    if skipped(n) { return; }
    let Some(me) = nic_addr() else { skip(n, "no default route"); return; };
    let g = "239.255.42.95";
    let port = 27033;
    let c = bound_reuse(port, SO_REUSEADDR);
    let s = socket(AF_INET, SOCK_DGRAM, 0);
    if c < 0 || s < 0 { fail!(n, "setup: {}", strerror(errno())); return; }
    let to = sin4(g, port);
    seti(c, IPPROTO_IP, IP_MULTICAST_ALL, 0);
    let jc = gsropt(c, T_MCAST_JOIN_GROUP, g, &me);
    let jdup = gsropt(c, T_MCAST_JOIN_GROUP, g, &me); let edup = errno();
    send_to(s, b"g1", &to);
    let r1 = got(c, "g1", 600);
    let bc = gsropt(c, T_MCAST_BLOCK_SOURCE, g, &me);
    send_to(s, b"g2", &to);
    let r2 = got(c, "g2", 400);
    let uc = gsropt(c, T_MCAST_UNBLOCK_SOURCE, g, &me);
    send_to(s, b"g3", &to);
    let r3 = got(c, "g3", 600);
    let lc = gsropt(c, T_MCAST_LEAVE_GROUP, g, &me);
    let lc2 = gsropt(c, T_MCAST_LEAVE_GROUP, g, &me); let elc2 = errno();
    send_to(s, b"g4", &to);
    let r4 = got(c, "g4", 400);
    close(c); close(s);
    if jc != 0 || bc != 0 || uc != 0 || lc != 0 { fail!(n, "options: join {} block {} unblock {} leave {} ({})", jc, bc, uc, lc, strerror(errno())); }
    else if jdup == 0 || edup != EADDRINUSE { fail!(n, "second MCAST_JOIN_GROUP: {} {}, want EADDRINUSE", jdup, strerror(edup)); }
    else if r1 != 1 || r2 != 0 || r3 != 1 { fail!(n, "rx join/block/unblock: {} {} {}, want 1 0 1", r1, r2, r3); }
    else if lc2 == 0 || elc2 != EADDRNOTAVAIL { fail!(n, "second leave: {} {}, want EADDRNOTAVAIL", lc2, strerror(elc2)); }
    else if r4 != 0 { fail!(n, "heard the group after MCAST_LEAVE_GROUP (ALL=0)"); }
    else { pass(n); }
}

/// IPv6 group options: state and errors (delivery needs the NIC's v6 loop).
pub fn g6req(fd: c_int, opt: c_int, group: &str, src: Option<&str>, ifx: i32) -> c_int {
    let mut r = [0u8; 264];
    let g = sin6(group, 0);
    put(&mut r, 0, &ifx); put(&mut r, 8, &g);
    if let Some(s) = src { put(&mut r, 136, &sin6(s, 0)); }
    setraw(fd, IPPROTO_IPV6, opt, &r, if src.is_some() { 264 } else { 136 })
}

pub fn udp6_mcast_req() {
    let n = "udp6_mcast_req";
    if skipped(n) { return; }
    let a = socket(AF_INET6, SOCK_DGRAM, 0);
    if a < 0 { skip(n, "no AF_INET6"); return; }
    let lo = unsafe { libc::if_nametoindex(c"lo".as_ptr()) } as i32;
    let (g, s, g2) = ("ff02::4242", "fe80::1", "ff02::4243");
    let j = g6req(a, T_MCAST_JOIN_GROUP, g, None, lo);
    let jdup = g6req(a, T_MCAST_JOIN_GROUP, g, None, lo); let edup = errno();
    let bl = g6req(a, T_MCAST_BLOCK_SOURCE, g, Some(s), lo);
    let bl2 = g6req(a, T_MCAST_BLOCK_SOURCE, g, Some(s), lo); let ebl2 = errno();
    let ub = g6req(a, T_MCAST_UNBLOCK_SOURCE, g, Some(s), lo);
    let ub2 = g6req(a, T_MCAST_UNBLOCK_SOURCE, g, Some(s), lo); let eub2 = errno();
    let lv = g6req(a, T_MCAST_LEAVE_GROUP, g, None, lo);
    let lv2 = g6req(a, T_MCAST_LEAVE_GROUP, g, None, lo); let elv2 = errno();
    let sj = g6req(a, T_MCAST_JOIN_SOURCE_GROUP, g2, Some(s), lo);
    let sj2 = g6req(a, T_MCAST_JOIN_SOURCE_GROUP, g2, Some(s), lo); let esj2 = errno();
    let sl = g6req(a, T_MCAST_LEAVE_SOURCE_GROUP, g2, Some(s), lo);
    let uni = g6req(a, T_MCAST_JOIN_GROUP, "fe80::2", None, lo); let euni = errno();
    let mut m: libc::ipv6_mreq = zeroed();
    m.ipv6mr_multiaddr.s6_addr = sin6(g, 0).sin6_addr.s6_addr; m.ipv6mr_interface = lo as _;
    let mj = setopt(a, IPPROTO_IPV6, libc::IPV6_ADD_MEMBERSHIP, &m);
    let mj2 = setopt(a, IPPROTO_IPV6, libc::IPV6_ADD_MEMBERSHIP, &m); let emj2 = errno();
    let ml = setopt(a, IPPROTO_IPV6, libc::IPV6_DROP_MEMBERSHIP, &m);
    let all = geti(a, IPPROTO_IPV6, IPV6_MULTICAST_ALL).1;
    let sa = seti(a, IPPROTO_IPV6, IPV6_MULTICAST_ALL, 0);
    let all0 = geti(a, IPPROTO_IPV6, IPV6_MULTICAST_ALL).1;
    close(a);
    if j != 0 || bl != 0 || ub != 0 || lv != 0 || sj != 0 || sl != 0 { fail!(n, "options: join {} block {} unblock {} leave {} srcjoin {} srcleave {} ({})", j, bl, ub, lv, sj, sl, strerror(errno())); }
    else if jdup == 0 || edup != EADDRINUSE { fail!(n, "second join: {} {}, want EADDRINUSE", jdup, strerror(edup)); }
    else if bl2 == 0 || ebl2 != EADDRINUSE { fail!(n, "second block: {} {}, want EADDRINUSE", bl2, strerror(ebl2)); }
    else if ub2 == 0 || eub2 != EADDRNOTAVAIL { fail!(n, "second unblock: {} {}, want EADDRNOTAVAIL", ub2, strerror(eub2)); }
    else if lv2 == 0 || elv2 != EADDRNOTAVAIL { fail!(n, "second leave: {} {}, want EADDRNOTAVAIL", lv2, strerror(elv2)); }
    else if sj2 == 0 || esj2 != EADDRINUSE { fail!(n, "second source join: {} {}, want EADDRINUSE", sj2, strerror(esj2)); }
    else if uni == 0 || euni != EINVAL { fail!(n, "join of a unicast v6 address: {} {}, want EINVAL", uni, strerror(euni)); }
    else if mj != 0 || mj2 == 0 || emj2 != EADDRINUSE || ml != 0 { fail!(n, "IPV6_JOIN_GROUP: {}, again {} {}, leave {}", mj, mj2, strerror(emj2), ml); }
    else if all != 1 || sa != 0 || all0 != 0 { fail!(n, "IPV6_MULTICAST_ALL: default {} set {} now {}, want 1 0 0", all, sa, all0); }
    else { pass(n); }
}

/// The default NIC's link-local address and index, from /proc/net/if_inet6.
pub fn nic6() -> Option<(String, i32)> {
    let t = std::fs::read_to_string("/proc/net/if_inet6").ok()?;
    for line in t.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 6 { break; }
        let (Ok(idx), Ok(scope)) = (u32::from_str_radix(f[1], 16), u32::from_str_radix(f[3], 16)) else { break };
        if scope != 0x20 || f[5] == "lo" || f[0].len() < 32 { continue; }
        let mut a = [0u8; 16];
        for i in 0..16 { a[i] = u8::from_str_radix(&f[0][2 * i..2 * i + 2], 16).unwrap_or(0); }
        return Some((std::net::Ipv6Addr::from(a).to_string(), idx as i32));
    }
    None
}

pub fn v6rx(group: &str, port: u16, ifx: i32, mode: i32) -> c_int {
    let fd = socket(AF_INET6, SOCK_DGRAM, 0);
    seti(fd, SOL_SOCKET, SO_REUSEADDR, 1);
    let mut a: libc::sockaddr_in6 = zeroed();
    a.sin6_family = AF_INET6 as _; a.sin6_port = port.to_be();
    if bind6(fd, &a) < 0 { close(fd); return -1; }
    if mode == 0 && g6req(fd, T_MCAST_JOIN_GROUP, group, None, ifx) != 0 { close(fd); return -1; }
    fd
}

/// MCAST_MSFILTER at IPPROTO_IPV6: set (returns the result) or get (the numsrc, fmode in *fm_out).
pub fn mf6(fd: c_int, set: bool, group: &str, ifx: i32, fmode: u32, n: usize, srcs: &[&str], fm_out: &mut u32) -> i32 {
    let mut b = [0u8; 144 + 128 * 4];
    put(&mut b, 0, &ifx); put(&mut b, 8, &sin6(group, 0));
    let numsrc: u32 = if set { n as u32 } else { 4 };
    put(&mut b, 136, &fmode); put(&mut b, 140, &numsrc);
    if set { for i in 0..n { put(&mut b, 144 + 128 * i, &sin6(srcs[i], 0)); } }
    if set { return setraw(fd, IPPROTO_IPV6, MCAST_MSFILTER, &b, 144 + 128 * n); }
    let mut l = b.len() as socklen_t;
    if unsafe { libc::getsockopt(fd, IPPROTO_IPV6, MCAST_MSFILTER, b.as_mut_ptr().cast(), &mut l) } < 0 { return -1; }
    *fm_out = get(&b, 136);
    get::<u32>(&b, 140) as i32
}

/// IPv6 multicast through the NIC: delivery to a joined socket, the source filters, IPV6_MULTICAST_LOOP / _IF / _HOPS
/// and MCAST_MSFILTER.
pub fn udp6_mcast_deliver() {
    let n = "udp6_mcast_deliver";
    if skipped(n) { return; }
    let Some((me, ifx)) = nic6() else { skip(n, "no NIC link-local address"); return; };
    let (g, other) = ("ff15::4a01", "fe80::99");
    let port = 27041;
    let a = v6rx(g, port, ifx, 0);
    let c = v6rx(g, port, ifx, 1); // c never joined
    let s = socket(AF_INET6, SOCK_DGRAM, 0);
    if a < 0 || c < 0 || s < 0 { fail!(n, "setup: {}", strerror(errno())); return; }
    seti(c, IPPROTO_IPV6, IPV6_MULTICAST_ALL, 0);
    {
        let mut sb = sin6(&me, 0);
        sb.sin6_scope_id = ifx as u32;
        if bind6(s, &sb) < 0 { fail!(n, "bind sender to {}: {}", me, strerror(errno())); return; }
    }
    let sif = seti(s, IPPROTO_IPV6, libc::IPV6_MULTICAST_IF, ifx);
    let sh = seti(s, IPPROTO_IPV6, libc::IPV6_MULTICAST_HOPS, 4);
    let rif = geti(s, IPPROTO_IPV6, libc::IPV6_MULTICAST_IF).1;
    let lp = geti(s, IPPROTO_IPV6, libc::IPV6_MULTICAST_LOOP).1;
    let mut to = sin6(g, port);
    to.sin6_scope_id = ifx as u32;
    let s6 = |m: &[u8]| sendto6(s, m, &to);
    let sd = s6(b"d1");
    let (r1, rc) = (got(a, "d1", 800), got(c, "d1", 200));
    let mut fm = 9u32;
    let mut dummy = 0u32;
    let m1 = mf6(a, true, g, ifx, 1, 1, &[other], &mut dummy); // INCLUDE {other}
    s6(b"d2"); let r2 = got(a, "d2", 400);
    let n1 = mf6(a, false, g, ifx, 0, 0, &[], &mut fm); let fm1 = fm;
    let m2 = mf6(a, true, g, ifx, 1, 1, &[&me], &mut dummy); // INCLUDE {me}
    s6(b"d3"); let r3 = got(a, "d3", 800);
    let m3 = mf6(a, true, g, ifx, 0, 1, &[&me], &mut dummy); // EXCLUDE {me}
    s6(b"d4"); let r4 = got(a, "d4", 400);
    let m4 = mf6(a, true, g, ifx, 0, 0, &[], &mut dummy); // EXCLUDE {}
    let sl = seti(s, IPPROTO_IPV6, libc::IPV6_MULTICAST_LOOP, 0);
    s6(b"d5"); let r5 = got(a, "d5", 400); // loop off: nothing
    seti(s, IPPROTO_IPV6, libc::IPV6_MULTICAST_LOOP, 1);
    s6(b"d6"); let r6 = got(a, "d6", 800);
    let bad = seti(s, IPPROTO_IPV6, libc::IPV6_MULTICAST_IF, 99999); let e7 = errno();
    let nomem = mf6(c, true, g, ifx, 0, 0, &[], &mut dummy); let enomem = errno(); // c is no member
    let mut igmp6 = std::fs::read("/proc/net/igmp6").unwrap_or_default();
    igmp6.truncate(4095);
    let igmp6 = String::from_utf8_lossy(&igmp6).into_owned();
    let hasg = igmp6.contains("ff150000000000000000000000004a01");
    let alln = igmp6.contains("ff020000000000000000000000000001");
    close(a); close(c); close(s);
    if sif != 0 || sh != 0 || rif != ifx || lp != 1 { fail!(n, "options: IF {} (reads {}, want {}) HOPS {} LOOP default {} ({})", sif, rif, ifx, sh, lp, strerror(errno())); }
    else if sd != 2 { fail!(n, "sendto the group: {} {}", sd, strerror(errno())); }
    else if r1 != 1 { fail!(n, "member did not hear the v6 group: {}", r1); }
    else if rc != 0 { fail!(n, "a non-member heard the group"); }
    else if m1 != 0 || m2 != 0 || m3 != 0 || m4 != 0 || sl != 0 { fail!(n, "MCAST_MSFILTER set: {} {} {} {} loop {} ({})", m1, m2, m3, m4, sl, strerror(errno())); }
    else if r2 != 0 { fail!(n, "INCLUDE {{other}} still heard us"); }
    else if n1 != 1 || fm1 != 1 { fail!(n, "MCAST_MSFILTER get: numsrc {} fmode {}, want 1 / 1", n1, fm1); }
    else if r3 != 1 { fail!(n, "INCLUDE {{me}}: heard {}, want 1", r3); }
    else if r4 != 0 { fail!(n, "EXCLUDE {{me}} still heard us"); }
    else if r5 != 0 { fail!(n, "IPV6_MULTICAST_LOOP=0 still delivered"); }
    else if r6 != 1 { fail!(n, "after EXCLUDE {{}} and loop on: heard {}, want 1", r6); }
    else if bad == 0 || e7 != libc::ENODEV { fail!(n, "IPV6_MULTICAST_IF bad index: {} {}, want ENODEV", bad, strerror(e7)); }
    else if nomem == 0 || enomem != EADDRNOTAVAIL { fail!(n, "MCAST_MSFILTER without membership: {} {}", nomem, strerror(enomem)); }
    else if !hasg || !alln { fail!(n, "/proc/net/igmp6 lacks the joined group ({}) or ff02::1 ({})", hasg as i32, alln as i32); }
    else { pass(n); }
}

/// MCAST_MSFILTER at IPPROTO_IP (group_filter with AF_INET sockaddrs).
pub fn udp_mcast_msfilter4() {
    let n = "udp_mcast_msfilter4";
    if skipped(n) { return; }
    if nic_addr().is_none() { skip(n, "no default route"); return; }
    let a = bound_reuse(27042, SO_REUSEADDR);
    if a < 0 { fail!(n, "setup: {}", strerror(errno())); return; }
    join(a, "239.255.42.98", "0.0.0.0", false);
    let mut b = [0u8; 144 + 128 * 2];
    let (g, s1, s2) = (sin4("239.255.42.98", 0), sin4("192.0.2.5", 0), sin4("192.0.2.6", 0));
    put(&mut b, 8, &g); put(&mut b, 136, &1u32); put(&mut b, 140, &2u32);
    put(&mut b, 144, &s1); put(&mut b, 144 + 128, &s2);
    let st = setraw(a, IPPROTO_IP, MCAST_MSFILTER, &b, b.len()); let est = errno();
    let mut r = [0u8; 144 + 128 * 2];
    put(&mut r, 8, &g); put(&mut r, 140, &2u32);
    let mut l = r.len() as socklen_t;
    let gt = unsafe { libc::getsockopt(a, IPPROTO_IP, MCAST_MSFILTER, r.as_mut_ptr().cast(), &mut l) }; let egt = errno();
    let (rf, rn) = (get::<u32>(&r, 136), get::<u32>(&r, 140));
    let f1: sockaddr_in = get(&r, 144);
    close(a);
    if st != 0 { fail!(n, "MCAST_MSFILTER set: {}", strerror(est)); }
    else if gt != 0 { fail!(n, "MCAST_MSFILTER get: {}", strerror(egt)); }
    else if rf != 1 || rn != 2 || f1.sin_addr.s_addr != s1.sin_addr.s_addr { fail!(n, "get: fmode {} numsrc {} first {}, want 1 2 192.0.2.5", rf, rn, ntoa(f1.sin_addr.s_addr)); }
    else { pass(n); }
}
