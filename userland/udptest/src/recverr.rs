//! IP_RECVERR and IPV6_RECVERR: the socket error queue (MSG_ERRQUEUE, linux/errqueue.h) (lanes udpgaps, udp6err).

use crate::pmtud2::csum6;
use crate::sys::*;
use crate::udp2::closed_port;
use libc::{AF_INET, AF_INET6, EAGAIN, ECONNREFUSED, EMSGSIZE, IPPROTO_IPV6, MSG_DONTWAIT, POLLERR, POLLIN, SOCK_DGRAM, SOCK_RAW};

const MSG_ERRQUEUE: c_int = 0x2000;
const IP_RECVERR: c_int = 11;
const IPV6_RECVERR: c_int = 25;
const SO_EE_ORIGIN_LOCAL: u8 = 1;
const SO_EE_ORIGIN_ICMP: u8 = 2;
const SO_EE_ORIGIN_ICMP6: u8 = 3;

/// struct sock_extended_err
#[repr(C)]
#[derive(Clone, Copy)]
struct Ee { errno: u32, origin: u8, ty: u8, code: u8, pad: u8, info: u32, data: u32 }

struct ErrqInfo { got: bool, have_cmsg: bool, ee: Ee, off: sockaddr_in, name: sockaddr_in, flags: i32 }

fn errq_read(fd: c_int, q: &mut ErrqInfo, flags: c_int) -> isize {
    let mut data = [0u8; 64];
    let mut cbuf = [0u64; 16];
    let mut iov = libc::iovec { iov_base: data.as_mut_ptr().cast(), iov_len: data.len() };
    *q = ErrqInfo { got: false, have_cmsg: false, ee: zeroed(), off: zeroed(), name: zeroed(), flags: 0 };
    let mut m: libc::msghdr = zeroed();
    m.msg_name = (&mut q.name as *mut sockaddr_in).cast(); m.msg_namelen = SIN;
    m.msg_iov = &mut iov; m.msg_iovlen = 1;
    m.msg_control = cbuf.as_mut_ptr().cast(); m.msg_controllen = 128;
    let n = unsafe { libc::recvmsg(fd, &mut m, flags | MSG_ERRQUEUE) };
    if n < 0 { return n; }
    q.got = true; q.flags = m.msg_flags;
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(&m);
        while !c.is_null() {
            if (*c).cmsg_level == libc::IPPROTO_IP && (*c).cmsg_type == IP_RECVERR {
                q.have_cmsg = true;
                let d = libc::CMSG_DATA(c);
                q.ee = std::ptr::read_unaligned(d.cast::<Ee>());
                q.off = std::ptr::read_unaligned(d.add(std::mem::size_of::<Ee>()).cast::<sockaddr_in>());
            }
            c = libc::CMSG_NXTHDR(&m, c);
        }
    }
    n
}
fn no_q() -> ErrqInfo { ErrqInfo { got: false, have_cmsg: false, ee: zeroed(), off: zeroed(), name: zeroed(), flags: 0 } }

/// An unconnected socket with IP_RECVERR sends to a closed port: the ICMP port unreachable lands on the error queue
/// (and only there).
pub fn udp_recverr_refused() {
    let n = "udp_recverr_refused";
    if skipped(n) { return; }
    let u = udp_bound("127.0.0.1", 0, None);
    let cp = closed_port();
    if u < 0 || seti(u, libc::IPPROTO_IP, IP_RECVERR, 1) != 0 { fail!(n, "setup: {}", strerror(errno())); return; }
    let to = sin4("127.0.0.1", cp);
    send_to(u, b"hi", &to);
    let ev = wait_ev(u, POLLIN, 2000);
    let mut b = [0u8; 16];
    let r0 = recv(u, &mut b, MSG_DONTWAIT); let e0 = errno();
    let mut q = no_q();
    let k = errq_read(u, &mut q, libc::MSG_PEEK);
    let ev1 = wait_ev(u, 0, 200);
    let mut q2 = no_q();
    let k2 = errq_read(u, &mut q2, MSG_DONTWAIT);
    let ev2 = wait_ev(u, 0, 100);
    let k3 = errq_read(u, &mut q, MSG_DONTWAIT); let e3 = errno();
    let se = so_error(u);
    close(u);
    let ee = q2.ee;
    if ev & POLLERR == 0 { fail!(n, "poll {:#x}, want POLLERR", ev); }
    else if k < 0 || !q2.got || k2 < 0 { fail!(n, "MSG_ERRQUEUE: {}/{} {}", k, k2, strerror(errno())); }
    else if !q2.have_cmsg { fail!(n, "no IP_RECVERR cmsg"); }
    else if ee.errno != ECONNREFUSED as u32 || ee.origin != SO_EE_ORIGIN_ICMP || ee.ty != 3 || ee.code != 3 {
        fail!(n, "ee errno {} origin {} type {} code {}, want {}/2/3/3", ee.errno, ee.origin, ee.ty, ee.code, ECONNREFUSED);
    }
    else if q2.off.sin_family != AF_INET as _ || q2.off.sin_addr.s_addr != 0x7f000001u32.to_be() { fail!(n, "offender {:08x} fam {}", u32::from_be(q2.off.sin_addr.s_addr), q2.off.sin_family); }
    else if q2.name.sin_port != cp.to_be() { fail!(n, "msg_name port {}, want {}", port_of(&q2.name), cp); }
    else if q2.flags & MSG_ERRQUEUE == 0 { fail!(n, "msg_flags {:#x} lacks MSG_ERRQUEUE", q2.flags); }
    else if r0 >= 0 || e0 != ECONNREFUSED { fail!(n, "plain recv: {} {}, want ECONNREFUSED (sk_err armed)", r0, strerror(e0)); }
    else if ev1 & POLLERR == 0 { fail!(n, "peek consumed the entry (poll {:#x})", ev1); }
    else if ev2 & POLLERR != 0 { fail!(n, "POLLERR after the queue drained: {:#x}", ev2); }
    else if k3 >= 0 || e3 != EAGAIN { fail!(n, "empty queue: {} {}, want EAGAIN", k3, strerror(e3)); }
    else if se != 0 { fail!(n, "SO_ERROR {} after dequeue, want 0", se); }
    else { pass(n); }
}

/// recv/recvfrom/recvmmsg with MSG_ERRQUEUE dequeue the entry too: the quoted payload, the failed destination as
/// source.
pub fn udp_recverr_recvvariants() {
    let n = "udp_recverr_recvvariants";
    if skipped(n) { return; }
    let u = udp_bound("127.0.0.1", 0, None);
    let cp = closed_port();
    if u < 0 || seti(u, libc::IPPROTO_IP, IP_RECVERR, 1) != 0 { fail!(n, "setup: {}", strerror(errno())); return; }
    let to = sin4("127.0.0.1", cp);
    let mut b = [0u8; 16];
    let mut why = String::new();
    let mut k = 0;
    while k < 4 && why.is_empty() {
        send_to(u, b"hi", &to);
        wait_ev(u, POLLERR, 2000);
        let mut a: sockaddr_in = zeroed();
        let mut al = SIN;
        if k == 0 {
            let r = recv(u, &mut b, MSG_ERRQUEUE | MSG_DONTWAIT);
            if r != 2 || &b[..2] != b"hi" { why = format!("recv: {} {}", r, strerror(errno())); }
        } else if k == 1 {
            let r = unsafe { libc::recvfrom(u, b.as_mut_ptr().cast(), b.len(), MSG_ERRQUEUE | MSG_DONTWAIT, spm(&mut a), &mut al) };
            if r != 2 || &b[..2] != b"hi" { why = format!("recvfrom: {} {}", r, strerror(errno())); }
            else if a.sin_port != cp.to_be() { why = format!("recvfrom name port {}", port_of(&a)); }
        } else if k == 3 {
            // the raw recvfrom syscall, as a static binary without musl's recvmsg conversion issues it
            let r = unsafe { libc::syscall(libc::SYS_recvfrom, u, b.as_mut_ptr(), b.len(), MSG_ERRQUEUE | MSG_DONTWAIT, &mut a as *mut sockaddr_in, &mut al as *mut socklen_t) } as isize;
            if r != 2 || &b[..2] != b"hi" { why = format!("raw recvfrom: {} {}", r, strerror(errno())); }
            else if a.sin_port != cp.to_be() { why = format!("raw recvfrom name port {}", port_of(&a)); }
        } else {
            let mut cb = [0u64; 16];
            let mut iov = libc::iovec { iov_base: b.as_mut_ptr().cast(), iov_len: b.len() };
            let mut mm: libc::mmsghdr = zeroed();
            mm.msg_hdr.msg_iov = &mut iov; mm.msg_hdr.msg_iovlen = 1;
            mm.msg_hdr.msg_control = cb.as_mut_ptr().cast(); mm.msg_hdr.msg_controllen = 128;
            let r = unsafe { libc::recvmmsg(u, &mut mm, 1, (MSG_ERRQUEUE | MSG_DONTWAIT) as _, std::ptr::null_mut()) } as isize;
            if r != 1 || mm.msg_len != 2 || &b[..2] != b"hi" { why = format!("recvmmsg: {} len {} {}", r, mm.msg_len, strerror(errno())); }
            else if mm.msg_hdr.msg_controllen == 0 { why = "recvmmsg: no cmsg".into(); }
        }
        k += 1;
    }
    close(u);
    if !why.is_empty() { fail!(n, "{}", why); } else { pass(n); }
}

/// Frag-needed on a connected IP_RECVERR socket: EMSGSIZE, ee_info = MTU; and a DF send past the learned path fails
/// locally with an SO_EE_ORIGIN_LOCAL entry carrying the MTU.
pub fn udp_recverr_emsgsize() {
    let n = "udp_recverr_emsgsize";
    if skipped(n) { return; }
    let mut ra = zeroed();
    let r = udp_bound("127.0.0.5", 0, Some(&mut ra));
    let s = socket(AF_INET, SOCK_DGRAM, 0);
    let d = [0u8; 3000];
    let raw = socket(AF_INET, SOCK_RAW, libc::IPPROTO_ICMP);
    let ip = libc::IPPROTO_IP;
    if r < 0 || s < 0 || raw < 0 || seti(s, ip, IP_RECVERR, 1) != 0 || seti(s, ip, crate::base::IP_MTU_DISCOVER, 2) != 0
        || connect_in(s, &ra) != 0 { fail!(n, "setup: {}", strerror(errno())); return; }
    let la = sockname(s);
    let mut m = [0u8; 8 + 20 + 8];
    m[0] = 3; m[1] = 4; m[6] = (1000 >> 8) as u8; m[7] = (1000 & 255) as u8;
    {
        let p = &mut m[8..];
        p[0] = 0x45; p[3] = 28 + 100; p[6] = 0x40; p[8] = 64; p[9] = 17;
        p[12..16].copy_from_slice(&0x7f000001u32.to_be_bytes()); p[16..20].copy_from_slice(&ra.sin_addr.s_addr.to_ne_bytes());
        let c = csum(&p[..20]); p[10] = (c >> 8) as u8; p[11] = (c & 255) as u8;
        p[20..22].copy_from_slice(&la.sin_port.to_ne_bytes()); p[22..24].copy_from_slice(&ra.sin_port.to_ne_bytes());
    }
    let c = csum(&m); m[2] = (c >> 8) as u8; m[3] = (c & 255) as u8;
    let mut to: sockaddr_in = zeroed();
    to.sin_family = AF_INET as _; to.sin_addr.s_addr = 0x7f000001u32.to_be();
    send_to(raw, &m, &to);
    msleep(200);
    let ev = wait_ev(s, 0, 1500);
    let mut q = no_q();
    let k = errq_read(s, &mut q, MSG_DONTWAIT);
    let s1 = send(s, &d, 0); let e1 = errno();
    let mut q2 = no_q();
    let k2 = errq_read(s, &mut q2, MSG_DONTWAIT);
    close(s); close(r); close(raw);
    let (e, e2) = (q.ee, q2.ee);
    let want = EMSGSIZE as u32;
    if ev & POLLERR == 0 { fail!(n, "poll {:#x} after frag-needed, want POLLERR", ev); }
    else if k < 0 || !q.have_cmsg { fail!(n, "errqueue read: {} {}", k, strerror(errno())); }
    else if e.errno != want || e.origin != SO_EE_ORIGIN_ICMP || e.ty != 3 || e.code != 4 || e.info != 1000 {
        fail!(n, "ee errno {} origin {} type {} code {} info {}, want 90/2/3/4/1000", e.errno, e.origin, e.ty, e.code, e.info);
    }
    else if s1 >= 0 || e1 != EMSGSIZE { fail!(n, "DF send past the path: {} {}, want EMSGSIZE", s1, strerror(e1)); }
    else if k2 < 0 || !q2.have_cmsg { fail!(n, "no local EMSGSIZE entry: {} {}", k2, strerror(errno())); }
    else if e2.errno != want || e2.origin != SO_EE_ORIGIN_LOCAL || e2.info != 1000 {
        fail!(n, "local ee errno {} origin {} info {}, want 90/1/1000", e2.errno, e2.origin, e2.info);
    }
    else { pass(n); }
}

/// ICMPv6 destination-unreachable / time-exceeded reach a connected UDP6 socket: IPV6_RECVERR queue entry (origin
/// ICMP6, ee_type/ee_code = the ICMPv6 type/code, Linux icmpv6_err_convert errno) and, for fatal codes without
/// RECVERR, the pending socket error.
fn icmp6_inject(s: c_int, ra: &libc::sockaddr_in6, ty: u8, code: u8) -> i32 {
    let la = sockname6(s);
    let raw = socket(AF_INET6, SOCK_RAW, libc::IPPROTO_ICMPV6);
    if raw < 0 { return -1; }
    let lo = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1u8];
    let mut m = [0u8; 8 + 40 + 8];
    m[0] = ty; m[1] = code;
    {
        let ip = &mut m[8..];
        ip[0] = 0x60; ip[4] = 0; ip[5] = 8; ip[6] = 17; ip[7] = 64;
        ip[8..24].copy_from_slice(&lo); ip[24..40].copy_from_slice(&ra.sin6_addr.s6_addr);
        ip[40..42].copy_from_slice(&la.sin6_port.to_ne_bytes()); ip[42..44].copy_from_slice(&ra.sin6_port.to_ne_bytes());
    }
    let c = csum6(&lo, &lo, &m); m[2] = (c >> 8) as u8; m[3] = (c & 255) as u8;
    let to = sin6("::1", 0);
    seti(raw, IPPROTO_IPV6, libc::IPV6_CHECKSUM, 2);
    let r = sendto6(raw, &m, &to);
    msleep(200);
    close(raw);
    if r == m.len() as isize { 0 } else { -1 }
}

fn udp6_recverr_one(n: &str, ty: u8, code: u8, want_errno: i32, fatal: bool) {
    if skipped(n) { return; }
    let r = socket(AF_INET6, SOCK_DGRAM, 0);
    let s = socket(AF_INET6, SOCK_DGRAM, 0);
    let mut ra = sin6("::1", 0);
    if r < 0 || s < 0 || bind6(r, &ra) != 0 { fail!(n, "setup: {}", strerror(errno())); return; }
    ra = sockname6(r);
    if seti(s, IPPROTO_IPV6, IPV6_RECVERR, 1) != 0 || connect6(s, &ra) != 0 { fail!(n, "setup: {}", strerror(errno())); return; }
    if icmp6_inject(s, &ra, ty, code) != 0 { fail!(n, "inject: {}", strerror(errno())); return; }
    let ev = wait_ev(s, 0, 1500);
    let mut data = [0u8; 64];
    let mut cbuf = [0u64; 16];
    let mut b = [0u8; 8];
    let mut nm: libc::sockaddr_in6 = zeroed();
    let mut iov = libc::iovec { iov_base: data.as_mut_ptr().cast(), iov_len: data.len() };
    let mut m: libc::msghdr = zeroed();
    m.msg_name = (&mut nm as *mut libc::sockaddr_in6).cast(); m.msg_namelen = SIN6;
    m.msg_iov = &mut iov; m.msg_iovlen = 1;
    m.msg_control = cbuf.as_mut_ptr().cast(); m.msg_controllen = 128;
    // plain recv first: reading the queue clears the pending error
    let r0 = recv(s, &mut b, MSG_DONTWAIT); let e0 = errno();
    let k = unsafe { libc::recvmsg(s, &mut m, MSG_ERRQUEUE | MSG_DONTWAIT) };
    let ke = errno();
    let mut have = false;
    let mut ee: Ee = zeroed();
    unsafe {
        let mut c = if k >= 0 { libc::CMSG_FIRSTHDR(&m) } else { std::ptr::null_mut() };
        while !c.is_null() {
            if (*c).cmsg_level == IPPROTO_IPV6 && (*c).cmsg_type == IPV6_RECVERR { have = true; ee = std::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<Ee>()); }
            c = libc::CMSG_NXTHDR(&m, c);
        }
    }
    close(s); close(r);
    if ev & POLLERR == 0 { fail!(n, "poll {:#x}, want POLLERR", ev); }
    else if k < 0 || !have { fail!(n, "no IPV6_RECVERR entry: {} {}", k, strerror(ke)); }
    else if ee.errno != want_errno as u32 || ee.origin != SO_EE_ORIGIN_ICMP6 || ee.ty != ty || ee.code != code {
        fail!(n, "ee errno {} origin {} type {} code {}, want {}/3/{}/{}", ee.errno, ee.origin, ee.ty, ee.code, want_errno, ty, code);
    }
    else if fatal && (r0 >= 0 || e0 != want_errno) { fail!(n, "plain recv: {} {}, want {}", r0, strerror(e0), want_errno); }
    else { pass(n); }
}

pub fn udp6_recverr_dstunreach() {
    udp6_recverr_one("udp6_recverr_port_unreach", 1, 4, ECONNREFUSED, true);
    udp6_recverr_one("udp6_recverr_no_route", 1, 0, libc::ENETUNREACH, false);
    udp6_recverr_one("udp6_recverr_adm_prohibited", 1, 1, libc::EACCES, true);
    udp6_recverr_one("udp6_recverr_time_exceeded", 3, 0, libc::EHOSTUNREACH, false);
}

/// Without IPV6_RECVERR a fatal code still fails the connected socket.
pub fn udp6_icmp6_refused_plain() {
    let n = "udp6_icmp6_refused_plain";
    if skipped(n) { return; }
    let r = socket(AF_INET6, SOCK_DGRAM, 0);
    let s = socket(AF_INET6, SOCK_DGRAM, 0);
    let mut ra = sin6("::1", 0);
    if r < 0 || s < 0 || bind6(r, &ra) != 0 { fail!(n, "setup: {}", strerror(errno())); return; }
    ra = sockname6(r);
    if connect6(s, &ra) != 0 { fail!(n, "setup: {}", strerror(errno())); return; }
    if icmp6_inject(s, &ra, 1, 4) != 0 { fail!(n, "inject: {}", strerror(errno())); return; }
    let mut b = [0u8; 8];
    let r0 = recv(s, &mut b, MSG_DONTWAIT); let e0 = errno();
    close(s); close(r);
    if r0 >= 0 || e0 != ECONNREFUSED { fail!(n, "recv {} {}, want ECONNREFUSED", r0, strerror(e0)); }
    else { pass(n); }
}
