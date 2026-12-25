//! EPOLLET edges, connect and addressing, bind conflicts, shutdown, options, volume, path-MTU and offload basics.

use crate::sys::*;
use libc::{AF_INET, EPOLLET, EPOLLIN, EPOLLOUT, MSG_DONTWAIT, POLLIN, SOCK_DGRAM, SOCK_STREAM};
use std::sync::atomic::{AtomicIsize, AtomicI64, AtomicI32, Ordering::SeqCst};
use std::sync::Arc;

pub fn udp_et_edges() {
    let n = "udp_et_edges";
    if skipped(n) { return; }
    let (mut ra, mut sa) = (zeroed(), zeroed());
    let r = udp_bound("127.0.0.1", 0, Some(&mut ra));
    let s = udp_bound("127.0.0.1", 0, Some(&mut sa));
    let ep = unsafe { libc::epoll_create1(0) };
    if r < 0 || s < 0 || ep < 0 { fail!(n, "setup: {}", strerror(errno())); return; }
    epoll_add(ep, r, (EPOLLIN | EPOLLOUT | EPOLLET) as u32);
    let first = ep_wait(ep, 200);
    let quiet0 = ep_refires(ep, 20);
    send_to(s, b"a", &ra);
    let in1 = ep_until(ep, EPOLLIN as u32, 1500);
    send_to(s, b"b", &ra);
    let in2 = ep_until(ep, EPOLLIN as u32, 1500);
    let quiet1 = ep_refires(ep, 20);
    let got = drain(r);
    let quiet2 = ep_refires(ep, 10);
    send_to(s, b"c", &ra);
    let in3 = ep_until(ep, EPOLLIN as u32, 1500);
    drain(r);
    close(ep); close(r); close(s);
    if first & EPOLLOUT as u32 == 0 { fail!(n, "no initial EPOLLOUT (got {:#x})", first); }
    else if quiet0 > 1 { fail!(n, "idle socket re-fired {}/20 times", quiet0); }
    else if !in1 { fail!(n, "no EPOLLIN edge for the first datagram"); }
    else if !in2 { fail!(n, "no EPOLLIN edge for a second datagram while the first was unread"); }
    else if quiet1 > 1 { fail!(n, "readable socket re-fired {}/20 times without new data", quiet1); }
    else if got != 2 { fail!(n, "drained {} datagrams, want 2", got); }
    else if quiet2 > 1 { fail!(n, "drained socket re-fired {}/10 times", quiet2); }
    else if !in3 { fail!(n, "no EPOLLIN edge after draining"); }
    else { pass(n); }
}

pub fn icmp_et_edges() {
    let n = "icmp_et_edges";
    if skipped(n) { return; }
    let fd = socket(AF_INET, SOCK_DGRAM, libc::IPPROTO_ICMP);
    if fd < 0 { skip(n, "(no ping socket: net.ipv4.ping_group_range)"); return; }
    let ep = unsafe { libc::epoll_create1(0) };
    let to = sin4("127.0.0.1", 0);
    let mut p = [0x5au8; 16];
    p[0] = 8; p[1] = 0; p[2] = 0; p[3] = 0; p[4] = 0x12; p[5] = 0x34; p[6] = 0; p[7] = 1;
    let c = csum(&p); p[2] = (c >> 8) as u8; p[3] = c as u8;
    // Linux binds a ping socket at its first send; ours too.
    if send_to(fd, &p, &to) < 0 { fail!(n, "sendto: {}", strerror(errno())); close(fd); close(ep); return; }
    msleep(200);
    drain(fd);
    epoll_add(ep, fd, (EPOLLIN | EPOLLOUT | EPOLLET) as u32);
    let first = ep_wait(ep, 200);
    let quiet0 = ep_refires(ep, 20);
    p[7] = 2; p[2] = 0; p[3] = 0;
    let c = csum(&p); p[2] = (c >> 8) as u8; p[3] = c as u8;
    send_to(fd, &p, &to);
    let in1 = ep_until(ep, EPOLLIN as u32, 1500);
    msleep(100);
    let quiet1 = ep_refires(ep, 20);
    drain(fd);
    let quiet2 = ep_refires(ep, 10);
    close(ep); close(fd);
    if first & EPOLLOUT as u32 == 0 { fail!(n, "no initial EPOLLOUT (got {:#x})", first); }
    else if quiet0 > 1 { fail!(n, "idle ping socket re-fired {}/20 times", quiet0); }
    else if !in1 { fail!(n, "no EPOLLIN edge for the echo reply"); }
    else if quiet1 > 1 { fail!(n, "readable ping socket re-fired {}/20 times", quiet1); }
    else if quiet2 > 1 { fail!(n, "drained ping socket re-fired {}/10 times", quiet2); }
    else { pass(n); }
}

pub fn tcp_connect_nb(to: &sockaddr_in) -> c_int {
    let c = socket(AF_INET, SOCK_STREAM | libc::SOCK_NONBLOCK, 0);
    if c < 0 { return -1; }
    connect_in(c, to);
    c
}

pub fn listen_et_edges() {
    let n = "listen_et_edges";
    if skipped(n) { return; }
    let l = socket(AF_INET, SOCK_STREAM | libc::SOCK_NONBLOCK, 0);
    let mut a = sin4("127.0.0.1", 0);
    if l < 0 || bind_in(l, &a) < 0 || listen(l, 16) < 0 { fail!(n, "setup: {}", strerror(errno())); return; }
    a = sockname(l);
    let ep = unsafe { libc::epoll_create1(0) };
    epoll_add(ep, l, (EPOLLIN | EPOLLET) as u32);
    let idle = ep_refires(ep, 5);
    let c1 = tcp_connect_nb(&a);
    let in1 = ep_until(ep, EPOLLIN as u32, 2000);
    msleep(50);
    let quiet1 = ep_refires(ep, 20);
    let c2 = tcp_connect_nb(&a);
    let in2 = ep_until(ep, EPOLLIN as u32, 2000);
    msleep(50);
    let quiet2 = ep_refires(ep, 10);
    let mut acc = 0;
    loop { let x = accept(l); if x < 0 { break; } acc += 1; close(x); }
    let quiet3 = ep_refires(ep, 10);
    let c3 = tcp_connect_nb(&a);
    let in3 = ep_until(ep, EPOLLIN as u32, 2000);
    loop { let x = accept(l); if x < 0 { break; } close(x); }
    close(c1); close(c2); close(c3); close(ep); close(l);
    if idle != 0 { fail!(n, "idle listener fired {}/5 times", idle); }
    else if !in1 { fail!(n, "no EPOLLIN edge for the first connection"); }
    else if quiet1 > 1 { fail!(n, "listener with a pending connection re-fired {}/20 times", quiet1); }
    else if !in2 { fail!(n, "no EPOLLIN edge for a second connection while the first was not accepted"); }
    else if quiet2 > 1 { fail!(n, "re-fired {}/10 times after the second edge", quiet2); }
    else if acc != 2 { fail!(n, "accepted {} connections, want 2", acc); }
    else if quiet3 > 1 { fail!(n, "drained listener re-fired {}/10 times", quiet3); }
    else if !in3 { fail!(n, "no EPOLLIN edge for a connection after draining"); }
    else { pass(n); }
}

// ── connect / addressing ─────────────────────────────────────────────────────

pub fn udp_connect_filter() {
    let (n, d, s) = ("udp_connect_filter", "udp_disconnect", "udp_sendto_connected");
    let (mut aa, mut ba, mut ca) = (zeroed(), zeroed(), zeroed());
    // An explicit port: Linux releases a port bind(0) picked when the socket is disconnected (no SOCK_BINDPORT_LOCK),
    // and udp_disconnect below sends to it again.
    let a = udp_bound("127.0.0.1", free_port(SOCK_DGRAM), Some(&mut aa));
    let b = udp_bound("127.0.0.1", 0, Some(&mut ba));
    let c = udp_bound("127.0.0.1", 0, Some(&mut ca));
    if a < 0 || b < 0 || c < 0 { fail!(n, "setup: {}", strerror(errno())); return; }
    let mut buf = [0u8; 64];
    'out: {
        if connect_in(a, &ba) < 0 { fail!(n, "connect: {}", strerror(errno())); break 'out; }
        let (gp, pa) = peername(a);
        send_to(c, b"from-c", &aa);
        msleep(150);
        let early = wait_ev(a, POLLIN, 0) & POLLIN;
        send_to(b, b"from-b", &aa);
        let k = recv_str(a, &mut buf, 1500);
        let more = recv(a, &mut buf[32..48], MSG_DONTWAIT);
        if skipped(n) {}
        else if gp < 0 || pa.sin_port != ba.sin_port { fail!(n, "getpeername: {} port {} want {}", gp, port_of(&pa), port_of(&ba)); }
        else if early != 0 { fail!(n, "a datagram from a third socket made the connected socket readable"); }
        else if k != 6 || cs(&buf) != "from-b" { fail!(n, "first datagram '{}' ({}), want 'from-b'", if k > 0 { cs(&buf) } else { String::new() }, k); }
        else if more >= 0 { fail!(n, "a second datagram ({} bytes) was queued", more); }
        else { pass(n); }

        // sendto with an address on a connected socket: goes there.
        if !skipped(s) {
            let r = send_to(a, b"to-c", &ca);
            let kc = recv_str(c, &mut buf, 1500);
            let kb = recv(b, &mut buf[32..48], MSG_DONTWAIT);
            if r != 4 { fail!(s, "sendto: {} {}", r, strerror(errno())); }
            else if kc != 4 || cs(&buf) != "to-c" { fail!(s, "c got {} '{}'", kc, if kc > 0 { cs(&buf) } else { String::new() }); }
            else if kb >= 0 { fail!(s, "the peer got it instead"); }
            else { pass(s); }
        }

        // connect(AF_UNSPEC): back to unconnected.
        if !skipped(d) {
            let mut un: sockaddr = zeroed();
            un.sa_family = libc::AF_UNSPEC as _;
            let rc = unsafe { libc::connect(a, &un, std::mem::size_of::<sockaddr>() as socklen_t) };
            let rce = errno();
            let (gp2, _) = peername(a);
            let gpe = errno();
            let sr = send(a, b"x", MSG_DONTWAIT);
            let se = errno();
            send_to(c, b"again-c", &aa);
            let kc = recv_str(a, &mut buf, 1500);
            if rc < 0 { fail!(d, "connect(AF_UNSPEC): {}", strerror(rce)); }
            else if gp2 == 0 || gpe != libc::ENOTCONN { fail!(d, "getpeername after disconnect: {} {}", gp2, strerror(gpe)); }
            else if sr >= 0 || se != libc::EDESTADDRREQ { fail!(d, "send after disconnect: {} {} (want EDESTADDRREQ)", sr, strerror(se)); }
            else if kc != 7 || cs(&buf) != "again-c" { fail!(d, "datagram from c after disconnect: {} '{}'", kc, if kc > 0 { cs(&buf) } else { String::new() }); }
            else { pass(d); }
        }
    }
    close(a); close(b); close(c);
}

pub fn udp_send_unconnected() {
    let n = "udp_send_unconnected";
    if skipped(n) { return; }
    let a = udp_bound("127.0.0.1", 0, None);
    let r = send(a, b"x", MSG_DONTWAIT);
    let e = errno();
    close(a);
    if r < 0 && e == libc::EDESTADDRREQ { pass(n); } else { fail!(n, "send: {} {} (want EDESTADDRREQ)", r, strerror(e)); }
}

pub fn udp_peek_trunc() {
    let n = "udp_peek_trunc";
    if skipped(n) { return; }
    let mut aa = zeroed();
    let a = udp_bound("127.0.0.1", 0, Some(&mut aa));
    let b = udp_bound("127.0.0.1", 0, None);
    let mut d = [0u8; 100];
    let mut r = [0u8; 128];
    for i in 0..100 { d[i] = i as u8; }
    send_to(b, &d, &aa);
    wait_ev(a, POLLIN, 1500);
    let p1 = recv(a, &mut r, libc::MSG_PEEK | MSG_DONTWAIT);
    let p2 = recv(a, &mut r[..10], libc::MSG_PEEK | MSG_DONTWAIT);
    let t = recv(a, &mut r[..10], libc::MSG_TRUNC | MSG_DONTWAIT);
    let e1 = recv(a, &mut r, MSG_DONTWAIT);
    send_to(b, &d, &aa);
    wait_ev(a, POLLIN, 1500);
    let s1 = recv(a, &mut r[..10], MSG_DONTWAIT);
    let e2 = recv(a, &mut r, MSG_DONTWAIT);
    // recvmsg: MSG_TRUNC in msg_flags, and with MSG_TRUNC the real length
    send_to(b, &d, &aa);
    send_to(b, &d, &aa);
    wait_ev(a, POLLIN, 1500);
    let mut iov = libc::iovec { iov_base: r.as_mut_ptr().cast(), iov_len: 10 };
    let mut from: sockaddr_in = zeroed();
    let mut m: libc::msghdr = zeroed();
    m.msg_iov = &mut iov; m.msg_iovlen = 1;
    m.msg_name = (&mut from as *mut sockaddr_in).cast(); m.msg_namelen = SIN;
    let m1 = unsafe { libc::recvmsg(a, &mut m, MSG_DONTWAIT) };
    let f1 = m.msg_flags;
    msleep(50);
    m.msg_flags = 0; m.msg_namelen = SIN;
    let m2 = unsafe { libc::recvmsg(a, &mut m, MSG_DONTWAIT | libc::MSG_TRUNC) };
    let f2 = m.msg_flags;
    close(a); close(b);
    if p1 != 100 || p2 != 10 { fail!(n, "peek: {}, {} (want 100, 10)", p1, p2); }
    else if t != 100 { fail!(n, "recv(10, MSG_TRUNC) = {}, want 100 (the real length)", t); }
    else if e1 >= 0 { fail!(n, "datagram still queued after a truncating read ({})", e1); }
    else if s1 != 10 || e2 >= 0 { fail!(n, "short read {} then {} (want 10, then EAGAIN)", s1, e2); }
    else if m1 != 10 || f1 & libc::MSG_TRUNC == 0 { fail!(n, "recvmsg {} flags {:#x} (want 10 with MSG_TRUNC)", m1, f1); }
    else if m2 != 100 || f2 & libc::MSG_TRUNC == 0 { fail!(n, "recvmsg(MSG_TRUNC) {} flags {:#x} (want 100 with MSG_TRUNC)", m2, f2); }
    else { pass(n); }
}

pub fn udp_zero_len() {
    let n = "udp_zero_len";
    if skipped(n) { return; }
    let mut aa = zeroed();
    let a = udp_bound("127.0.0.1", 0, Some(&mut aa));
    let b = udp_bound("127.0.0.1", 0, None);
    let s = send_to(b, b"", &aa);
    let ev = wait_ev(a, POLLIN, 1500);
    let q = fionread(a);
    let mut r = [0u8; 16];
    let k = recv(a, &mut r, MSG_DONTWAIT);
    let n2 = recv(a, &mut r, MSG_DONTWAIT);
    let e2 = errno();
    close(a); close(b);
    if s != 0 { fail!(n, "send of 0 bytes: {} {}", s, strerror(errno())); }
    else if ev & POLLIN == 0 { fail!(n, "not readable after a 0-byte datagram"); }
    else if q != 0 { fail!(n, "FIONREAD {}, want 0", q); }
    else if k != 0 { fail!(n, "recv {}, want 0", k); }
    else if n2 >= 0 || e2 != libc::EAGAIN { fail!(n, "second recv {} {}, want EAGAIN", n2, strerror(e2)); }
    else { pass(n); }
}

pub fn udp_fionread() {
    let n = "udp_fionread";
    if skipped(n) { return; }
    let mut aa = zeroed();
    let a = udp_bound("127.0.0.1", 0, Some(&mut aa));
    let b = udp_bound("127.0.0.1", 0, None);
    let mut d = [0u8; 64];
    send_to(b, &d[..10], &aa); send_to(b, &d[..20], &aa); send_to(b, &d[..30], &aa);
    msleep(100);
    wait_ev(a, POLLIN, 1500);
    let q1 = fionread(a);
    recv(a, &mut d, MSG_DONTWAIT);
    let q2 = fionread(a);
    drain(a);
    let q3 = fionread(a);
    close(a); close(b);
    if q1 == 10 && q2 == 20 && q3 == 0 { pass(n); } else { fail!(n, "FIONREAD {}, {}, {} (want 10, 20, 0)", q1, q2, q3); }
}

pub fn udp_nonblock() {
    let n = "udp_nonblock";
    if skipped(n) { return; }
    let a = udp_bound("127.0.0.1", 0, None);
    let mut r = [0u8; 8];
    let t0 = now_ms();
    let n1 = recv(a, &mut r, MSG_DONTWAIT);
    let e1 = errno();
    set_nonblock(a, true);
    let n2 = unsafe { libc::recvfrom(a, r.as_mut_ptr().cast(), r.len(), 0, std::ptr::null_mut(), std::ptr::null_mut()) };
    let e2 = errno();
    let dt = now_ms() - t0;
    close(a);
    if n1 < 0 && e1 == libc::EAGAIN && n2 < 0 && e2 == libc::EAGAIN && dt < 200 { pass(n); }
    else { fail!(n, "{} {} / {} {} after {} ms", n1, strerror(e1), n2, strerror(e2), dt); }
}

/// Default route's gateway from /proc/net/route (None if there is none).
pub fn default_gw() -> Option<String> {
    let t = std::fs::read_to_string("/proc/net/route").ok()?;
    for line in t.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 4 { continue; }
        let (Ok(dst), Ok(g), Ok(flags)) = (u32::from_str_radix(f[1], 16), u32::from_str_radix(f[2], 16), u32::from_str_radix(f[3], 16)) else { continue };
        if dst == 0 && flags & 2 != 0 { return Some(ntoa(g)); }
    }
    None
}

pub fn udp_getsockname() {
    let n = "udp_getsockname";
    if skipped(n) { return; }
    let mut peer = zeroed();
    let b = udp_bound("127.0.0.1", 0, Some(&mut peer));
    let mut a = socket(AF_INET, SOCK_DGRAM, 0);
    let mut x: sockaddr_in = zeroed();
    unsafe { std::ptr::write_bytes(&mut x as *mut sockaddr_in as *mut u8, 0xff, SIN as usize) };
    let mut l = SIN;
    unsafe { libc::getsockname(a, spm(&mut x), &mut l) };
    let unb_ok = x.sin_port == 0 && x.sin_addr.s_addr == 0;
    let unb = format!("{}:{}", ntoa(x.sin_addr.s_addr), port_of(&x));
    send_to(a, b"x", &peer);
    x = sockname(a);
    let after_send_ok = x.sin_port != 0 && x.sin_addr.s_addr == 0;
    let sp_ = port_of(&x);
    close(a);
    a = socket(AF_INET, SOCK_DGRAM, 0);
    connect_in(a, &peer);
    x = sockname(a);
    let lo = ntoa(x.sin_addr.s_addr);
    let conn_ok = x.sin_port != 0 && lo == "127.0.0.1";
    close(a); close(b);
    // The "which address would I use" trick (WebRTC, musl's address sort).
    let mut nic = String::new();
    let mut nic_ok = true;
    let gw = default_gw();
    if let Some(gw) = &gw {
        a = socket(AF_INET, SOCK_DGRAM, 0);
        connect_in(a, &sin4(gw, 53));
        x = sockname(a);
        nic = ntoa(x.sin_addr.s_addr);
        nic_ok = x.sin_addr.s_addr != 0 && (u32::from_be(x.sin_addr.s_addr) >> 24) != 127 && x.sin_port != 0;
        close(a);
    }
    if !unb_ok { fail!(n, "unbound socket: {}, want 0.0.0.0:0", unb); }
    else if !after_send_ok { fail!(n, "after sendto: port {} (want a port, address 0.0.0.0)", sp_); }
    else if !conn_ok { fail!(n, "after connect to 127.0.0.1: {}, want 127.0.0.1", lo); }
    else if !nic_ok { fail!(n, "after connect to the gateway {}: {}, want the interface address", gw.unwrap_or_default(), nic); }
    else { if let Some(gw) = &gw { println!("udp_getsockname: via gateway {gw} the source is {nic}"); } pass(n); }
}

// ── bind conflicts ───────────────────────────────────────────────────────────

fn ok_or(fd: c_int, e: i32) -> String { if fd >= 0 { "ok".into() } else { strerror(e) } }

pub fn udp_bind_conflict() {
    let n = "udp_bind_conflict";
    if skipped(n) { return; }
    let p = free_port(SOCK_DGRAM);
    let mut e = [0i32; 10];
    let a = bind_with(SOCK_DGRAM, "127.0.0.1", p, false, false, &mut e[1]);
    let b = bind_with(SOCK_DGRAM, "127.0.0.1", p, false, false, &mut e[2]);
    let c = bind_with(SOCK_DGRAM, "0.0.0.0", p, false, false, &mut e[3]);
    // SO_REUSEADDR on only the second one is not enough.
    let d = bind_with(SOCK_DGRAM, "127.0.0.1", p, true, false, &mut e[4]);
    // Rebinding a bound socket is EINVAL.
    let rb = bind_in(a, &sin4("127.0.0.1", 0));
    let erb = errno();
    close(a);
    let f = bind_with(SOCK_DGRAM, "127.0.0.1", p, false, false, &mut e[5]);
    if f >= 0 { close(f); }
    let q = free_port(SOCK_DGRAM);
    let g = bind_with(SOCK_DGRAM, "0.0.0.0", q, true, false, &mut e[6]);
    let h = bind_with(SOCK_DGRAM, "0.0.0.0", q, true, false, &mut e[7]);
    let r = free_port(SOCK_DGRAM);
    let i = bind_with(SOCK_DGRAM, "127.0.0.1", r, false, true, &mut e[8]);
    let j = bind_with(SOCK_DGRAM, "127.0.0.1", r, false, true, &mut e[9]);
    for fd in [b, c, d, g, h, i, j] { if fd >= 0 { close(fd); } }
    let inuse = libc::EADDRINUSE;
    if a < 0 { fail!(n, "first bind of {}: {}", p, strerror(e[1])); }
    else if b >= 0 || e[2] != inuse { fail!(n, "second bind 127.0.0.1:{}: {} (want EADDRINUSE)", p, ok_or(b, e[2])); }
    else if c >= 0 || e[3] != inuse { fail!(n, "bind 0.0.0.0:{} over 127.0.0.1: {} (want EADDRINUSE)", p, ok_or(c, e[3])); }
    else if d >= 0 || e[4] != inuse { fail!(n, "SO_REUSEADDR on one side only: {} (want EADDRINUSE)", ok_or(d, e[4])); }
    else if rb == 0 || erb != libc::EINVAL { fail!(n, "second bind() of a bound socket: {} (want EINVAL)", if rb == 0 { "ok".into() } else { strerror(erb) }); }
    else if f < 0 { fail!(n, "bind after the holder closed: {}", strerror(e[5])); }
    else if g < 0 || h < 0 { fail!(n, "SO_REUSEADDR on both: {} / {}", ok_or(g, e[6]), ok_or(h, e[7])); }
    else if i < 0 || j < 0 { fail!(n, "SO_REUSEPORT on both: {} / {}", ok_or(i, e[8]), ok_or(j, e[9])); }
    else { pass(n); }
}

pub fn tcp_bind_conflict() {
    let n = "tcp_bind_conflict";
    if skipped(n) { return; }
    let p = free_port(SOCK_STREAM);
    let mut e = [0i32; 8];
    let l = bind_with(SOCK_STREAM, "127.0.0.1", p, true, false, &mut e[1]);
    if l >= 0 { listen(l, 4); }
    let b = bind_with(SOCK_STREAM, "127.0.0.1", p, true, false, &mut e[2]);
    let c = bind_with(SOCK_STREAM, "0.0.0.0", p, true, false, &mut e[3]);
    for fd in [b, c, l] { if fd >= 0 { close(fd); } }
    let d = bind_with(SOCK_STREAM, "127.0.0.1", p, true, false, &mut e[4]); // listener gone, no TIME_WAIT
    if d >= 0 { close(d); }
    let q = free_port(SOCK_STREAM);
    let x = bind_with(SOCK_STREAM, "127.0.0.1", q, true, false, &mut e[5]);
    let y = bind_with(SOCK_STREAM, "127.0.0.1", q, true, false, &mut e[6]); // both REUSEADDR, neither listening
    let z = bind_with(SOCK_STREAM, "127.0.0.1", q, false, false, &mut e[7]); // no REUSEADDR
    for fd in [x, y, z] { if fd >= 0 { close(fd); } }
    let inuse = libc::EADDRINUSE;
    if l < 0 { fail!(n, "listener bind: {}", strerror(e[1])); }
    else if b >= 0 || e[2] != inuse { fail!(n, "bind over a listener (SO_REUSEADDR both): {} (want EADDRINUSE)", ok_or(b, e[2])); }
    else if c >= 0 || e[3] != inuse { fail!(n, "bind 0.0.0.0 over a 127.0.0.1 listener: {} (want EADDRINUSE)", ok_or(c, e[3])); }
    else if d < 0 { fail!(n, "bind after the listener closed: {}", strerror(e[4])); }
    else if x < 0 || y < 0 { fail!(n, "two bound sockets with SO_REUSEADDR: {} / {}", ok_or(x, e[5]), ok_or(y, e[6])); }
    else if z >= 0 || e[7] != inuse { fail!(n, "third bind without SO_REUSEADDR: {} (want EADDRINUSE)", ok_or(z, e[7])); }
    else { pass(n); }
}

// ── shutdown ─────────────────────────────────────────────────────────────────

pub fn udp_shutdown() {
    let n = "udp_shutdown";
    if skipped(n) { return; }
    let mut ba = zeroed();
    let a = udp_bound("127.0.0.1", 0, None);
    let b = udp_bound("127.0.0.1", 0, Some(&mut ba));
    let r0 = shutdown(a, libc::SHUT_RD);
    let e0 = errno();
    connect_in(a, &ba);
    let r1 = shutdown(a, libc::SHUT_RD);
    let r1e = errno();
    let ev = wait_ev(a, POLLIN, 500);
    let mut r = [0u8; 16];
    let t0 = now_ms();
    let k = recv(a, &mut r, 0); // must not block
    let dt = now_ms() - t0;
    let r2 = shutdown(a, libc::SHUT_WR);
    let s = send(a, b"x", libc::MSG_NOSIGNAL);
    let es = errno();
    close(a);
    // A thread blocked in recv is woken by shutdown.
    let c = udp_bound("127.0.0.1", 0, None);
    connect_in(c, &ba);
    struct Blk { n: AtomicIsize, err: AtomicI32, _dt: AtomicI64 }
    let bk = Arc::new(Blk { n: AtomicIsize::new(-2), err: AtomicI32::new(0), _dt: AtomicI64::new(0) });
    let th = {
        let bk = bk.clone();
        std::thread::spawn(move || {
            let mut r = [0u8; 16];
            let t0 = now_ms();
            let k = recv(c, &mut r, 0);
            bk.err.store(errno(), SeqCst);
            bk._dt.store(now_ms() - t0, SeqCst);
            bk.n.store(k, SeqCst);
        })
    };
    msleep(300);
    shutdown(c, libc::SHUT_RDWR);
    let end = now_ms() + 3000;
    while bk.n.load(SeqCst) == -2 && now_ms() < end { msleep(20); }
    let woke = bk.n.load(SeqCst) != -2;
    if !woke { send_to(b, b"z", &ba); close(c); msleep(100); } // unstick it so the process can exit
    else { th.join().ok(); }
    if woke { close(c); }
    close(b);
    if r0 == 0 || e0 != libc::ENOTCONN { fail!(n, "shutdown of an unconnected socket: {} (want ENOTCONN)", if r0 == 0 { "ok".into() } else { strerror(e0) }); }
    else if r1 != 0 { fail!(n, "shutdown(SHUT_RD) of a connected socket: {}", strerror(r1e)); }
    else if ev & POLLIN == 0 { fail!(n, "not readable after SHUT_RD (revents {:#x})", ev); }
    else if k != 0 || dt > 300 { fail!(n, "recv after SHUT_RD: {} after {} ms (want 0 at once)", k, dt); }
    else if r2 != 0 || s >= 0 || es != libc::EPIPE { fail!(n, "send after SHUT_WR: {} {} (want EPIPE)", s, strerror(es)); }
    else if !woke { fail!(n, "a thread blocked in recv was not woken by shutdown(SHUT_RDWR)"); }
    else if bk.n.load(SeqCst) != 0 { fail!(n, "the woken recv returned {} {} (want 0)", bk.n.load(SeqCst), strerror(bk.err.load(SeqCst))); }
    else { pass(n); }
}

// ── options ──────────────────────────────────────────────────────────────────

pub fn udp_sockopts() {
    let n = "udp_sockopts";
    if skipped(n) { return; }
    let a = socket(AF_INET, SOCK_DGRAM, 0);
    let (rb, rcv) = geti(a, libc::SOL_SOCKET, libc::SO_RCVBUF);
    let (sb, snd) = geti(a, libc::SOL_SOCKET, libc::SO_SNDBUF);
    let bs = seti(a, libc::SOL_SOCKET, libc::SO_BROADCAST, 1);
    let (bg, bv) = geti(a, libc::SOL_SOCKET, libc::SO_BROADCAST);
    seti(a, libc::SOL_SOCKET, libc::SO_REUSEPORT, 1);
    let (pg, pv) = geti(a, libc::SOL_SOCKET, libc::SO_REUSEPORT);
    bind_in(a, &sin4("0.0.0.0", 0));
    let mr = libc::ip_mreq { imr_multiaddr: libc::in_addr { s_addr: u32::from(std::net::Ipv4Addr::new(224, 0, 0, 251)).to_be() }, imr_interface: libc::in_addr { s_addr: 0 } };
    let mj = setopt(a, libc::IPPROTO_IP, libc::IP_ADD_MEMBERSHIP, &mr);
    let me = errno();
    let ml = seti(a, libc::IPPROTO_IP, libc::IP_MULTICAST_LOOP, 1);
    let pk = seti(a, libc::IPPROTO_IP, libc::IP_PKTINFO, 1);
    close(a);
    if rb != 0 || sb != 0 || rcv <= 0 || snd <= 0 { fail!(n, "SO_RCVBUF {} ({}) SO_SNDBUF {} ({})", rcv, rb, snd, sb); }
    else if bs != 0 || bg != 0 || bv != 1 { fail!(n, "SO_BROADCAST set {} get {} value {}", bs, bg, bv); }
    else if pg != 0 || pv != 1 { fail!(n, "SO_REUSEPORT get {} value {}", pg, pv); }
    // Linux needs a route for the group; ENODEV is what a box without one says.
    else if mj != 0 && me != libc::ENODEV { fail!(n, "IP_ADD_MEMBERSHIP: {}", strerror(me)); }
    else if ml != 0 || pk != 0 { fail!(n, "IP_MULTICAST_LOOP {} IP_PKTINFO {}", ml, pk); }
    else { println!("udp_sockopts: SO_RCVBUF {rcv} SO_SNDBUF {snd}"); pass(n); }
}

// ── volume ───────────────────────────────────────────────────────────────────

pub fn udp_burst() {
    let n = "udp_burst";
    if skipped(n) { return; }
    let mut ra = zeroed();
    let r = udp_bound("127.0.0.1", 0, Some(&mut ra));
    let s = udp_bound("127.0.0.1", 0, None);
    set_nonblock(s, true);
    let d = [0u8; 1200];
    let (mut ok, mut again, mut other, mut oe) = (0, 0, 0, 0);
    for _ in 0..3000 {
        let k = send_to(s, &d, &ra);
        if k == d.len() as isize { ok += 1; }
        else if k < 0 && (errno() == libc::EAGAIN || errno() == libc::ENOBUFS) { again += 1; }
        else { other += 1; oe = errno(); }
    }
    msleep(200);
    let got = drain(r);
    set_nonblock(s, false);
    let (mut bok, mut got2) = (0, 0);
    for i in 0..500 {
        if send_to(s, &d, &ra) == d.len() as isize { bok += 1; }
        if i % 50 == 49 { got2 += drain(r); }
    }
    msleep(200);
    got2 += drain(r);
    close(r); close(s);
    println!("udp_burst: nonblocking {ok} sent, {again} EAGAIN, {got} received; blocking {bok}/500 sent, {got2} received");
    if other != 0 { fail!(n, "{} sends failed with {} (want only EAGAIN)", other, strerror(oe)); }
    else if got == 0 { fail!(n, "nothing received"); }
    else if bok != 500 { fail!(n, "{}/500 blocking sends succeeded", bok); }
    else { pass(n); }
}

pub fn udp_large() {
    let n = "udp_large";
    if skipped(n) { return; }
    let mut ra = zeroed();
    let r = udp_bound("127.0.0.1", 0, Some(&mut ra));
    let s = udp_bound("127.0.0.1", 0, None);
    let mut d = [0u8; 8000];
    let mut g = [0u8; 9000];
    for i in 0..8000 { d[i] = (i as u32).wrapping_mul(7) as u8; }
    let k0 = send_to(s, &d, &ra);
    let e0 = errno();
    wait_ev(r, POLLIN, 1500);
    let k = recv(r, &mut g, MSG_DONTWAIT);
    close(r); close(s);
    if k0 != 8000 { fail!(n, "send: {} {}", k0, strerror(e0)); }
    else if k != 8000 || d[..] != g[..8000] { fail!(n, "received {} bytes{}", k, if k == 8000 { " (corrupt)" } else { "" }); }
    else { pass(n); }
}

pub fn udp_huge() {
    let n = "udp_huge";
    if skipped(n) { return; }
    let sizes = [4000usize, 60000, 65507];
    let mut d = vec![0u8; 65508];
    let mut g = vec![0u8; 70000];
    for i in 0..d.len() { d[i] = (i.wrapping_mul(13) + (i >> 8)) as u8; }
    let mut why = String::new();
    let mut ra = zeroed();
    let r = udp_bound("127.0.0.1", 0, Some(&mut ra));
    let s = udp_bound("127.0.0.1", 0, None);
    seti(r, libc::SOL_SOCKET, libc::SO_RCVBUF, 1 << 20);
    for &sz in &sizes {
        if !why.is_empty() { break; }
        let k = send_to(s, &d[..sz], &ra);
        if k != sz as isize { why = format!("send {}: {} {}", sz, k, strerror(errno())); break; }
        wait_ev(r, POLLIN, 2000);
        let k = recv(r, &mut g, MSG_DONTWAIT);
        if k != sz as isize || d[..sz] != g[..sz] { why = format!("{} bytes came back as {}", sz, k); }
    }
    set_errno(0);
    let e = send_to(s, &d, &ra);
    let ee = errno();
    close(r); close(s);
    if !why.is_empty() { fail!(n, "{}", why); }
    else if e != -1 || ee != libc::EMSGSIZE { fail!(n, "65508-byte send: {} {}, want EMSGSIZE", e, strerror(ee)); }
    else { pass(n); }
}

// Path-MTU discovery (IP_MTU_DISCOVER, IP_MTU, ICMP "fragmentation needed"). The frag-needed message is injected
// through a raw ICMP socket aimed at loopback, quoting a datagram this socket "sent" to 127.0.0.2.
pub const IP_MTU_DISCOVER: c_int = 10;
pub const IP_MTU: c_int = 14;

pub fn udp_pmtud() {
    let n = "udp_pmtud";
    if skipped(n) { return; }
    let mut ra = zeroed();
    let r = udp_bound("127.0.0.2", 0, Some(&mut ra));
    let s = socket(AF_INET, SOCK_DGRAM, 0);
    let d = [7u8; 4000];
    let ip = libc::IPPROTO_IP;
    let mut why = String::new();
    let (rc, v) = geti(s, ip, IP_MTU_DISCOVER);
    if rc != 0 || v != 1 { why = format!("default IP_MTU_DISCOVER {} ({}), want 1 (WANT)", v, strerror(errno())); }
    if why.is_empty() && seti(s, ip, IP_MTU_DISCOVER, 2) != 0 { why = format!("set IP_MTU_DISCOVER=DO: {}", strerror(errno())); }
    set_errno(0);
    if why.is_empty() && (seti(s, ip, IP_MTU_DISCOVER, 9) == 0 || errno() != libc::EINVAL) { why = format!("IP_MTU_DISCOVER=9 not EINVAL ({})", strerror(errno())); }
    let (rc, v) = geti(s, ip, IP_MTU_DISCOVER);
    if why.is_empty() && (rc != 0 || v != 2) { why = format!("IP_MTU_DISCOVER reads {}, want 2", v); }
    if why.is_empty() && connect_in(s, &ra) != 0 { why = format!("connect: {}", strerror(errno())); }
    // v starts as 0, so a failing getsockopt leaves 0 in the message.
    let (rc, v) = { let (mut vv, mut l) = (0i32, 4 as socklen_t); let r = unsafe { libc::getsockopt(s, ip, IP_MTU, (&mut vv as *mut c_int).cast(), &mut l) }; (r, vv) };
    if why.is_empty() && (rc != 0 || v != 65536) { why = format!("IP_MTU before ICMP: {} ({}), want 65536", v, strerror(errno())); }
    if why.is_empty() && send(s, &d[..3000], 0) != 3000 { why = format!("3000-byte DO send: {}", strerror(errno())); }
    let la = sockname(s);
    let raw = socket(AF_INET, libc::SOCK_RAW, libc::IPPROTO_ICMP);
    if why.is_empty() && raw < 0 { why = format!("raw icmp socket: {}", strerror(errno())); }
    if why.is_empty() {
        let mut m = [0u8; 8 + 20 + 8];
        m[0] = 3; m[1] = 4; m[6] = (1000 >> 8) as u8; m[7] = (1000 & 255) as u8;
        {
            let ipb = &mut m[8..];
            ipb[0] = 0x45; ipb[3] = ((28 + 1500) & 255) as u8; ipb[2] = ((28 + 1500) >> 8) as u8; ipb[6] = 0x40; ipb[8] = 64; ipb[9] = 17;
            ipb[12..16].copy_from_slice(&0x7f000001u32.to_be_bytes());
            ipb[16..20].copy_from_slice(&ra.sin_addr.s_addr.to_ne_bytes());
            let c = csum(&ipb[..20]); ipb[10] = (c >> 8) as u8; ipb[11] = (c & 255) as u8;
            ipb[20..22].copy_from_slice(&la.sin_port.to_ne_bytes());
            ipb[22..24].copy_from_slice(&ra.sin_port.to_ne_bytes());
        }
        let c = csum(&m); m[2] = (c >> 8) as u8; m[3] = (c & 255) as u8;
        let mut to: sockaddr_in = zeroed();
        to.sin_family = AF_INET as _; to.sin_addr.s_addr = 0x7f000001u32.to_be();
        if send_to(raw, &m, &to) != m.len() as isize { why = format!("inject frag-needed: {}", strerror(errno())); }
        msleep(200);
    }
    if raw >= 0 { close(raw); }
    if why.is_empty() {
        set_errno(0);
        let big = send(s, &d[..1200], 0);
        let be = errno();
        let small = send(s, &d[..900], 0);
        let (rc, v) = { let (mut vv, mut l) = (0i32, 4 as socklen_t); let r = unsafe { libc::getsockopt(s, ip, IP_MTU, (&mut vv as *mut c_int).cast(), &mut l) }; (r, vv) };
        if big != -1 || be != libc::EMSGSIZE { why = format!("1200-byte send over a 1000 path: {} {}, want EMSGSIZE", big, strerror(be)); }
        else if small != 900 { why = format!("900-byte send over a 1000 path: {} {}", small, strerror(errno())); }
        else if rc != 0 || v != 1000 { why = format!("IP_MTU after ICMP {}, want 1000", v); }
    }
    // IP_PMTUDISC_DONT ignores the path: the same 1200 bytes go out.
    if why.is_empty() {
        seti(s, ip, IP_MTU_DISCOVER, 0);
        if send(s, &d[..1200], 0) != 1200 { why = format!("DONT send of 1200: {}", strerror(errno())); }
    }
    close(r); close(s);
    if !why.is_empty() { fail!(n, "{}", why); } else { pass(n); }
}

pub fn udp_gso() {
    let n = "udp_gso";
    if skipped(n) { return; }
    let mut ra = zeroed();
    let r = udp_bound("127.0.0.1", 0, Some(&mut ra));
    let s = udp_bound("127.0.0.1", 0, None);
    let mut d = [0u8; 1300];
    for i in 0..1300 { d[i] = i as u8; }
    const SOL_UDP: c_int = 17;
    const UDP_SEGMENT: c_int = 103;
    // cmsg: 1300 bytes in segments of 500 -> 500, 500, 300
    let mut iov = libc::iovec { iov_base: d.as_mut_ptr().cast(), iov_len: d.len() };
    let mut cbuf = [0u64; 4]; // CMSG_SPACE(2) is 24 bytes: aligned storage
    let mut m: libc::msghdr = zeroed();
    m.msg_name = (&mut ra as *mut sockaddr_in).cast(); m.msg_namelen = SIN;
    m.msg_iov = &mut iov; m.msg_iovlen = 1;
    m.msg_control = cbuf.as_mut_ptr().cast(); m.msg_controllen = unsafe { libc::CMSG_SPACE(2) } as _;
    unsafe {
        let c = libc::CMSG_FIRSTHDR(&m);
        (*c).cmsg_level = SOL_UDP; (*c).cmsg_type = UDP_SEGMENT; (*c).cmsg_len = libc::CMSG_LEN(2) as _;
        let seg: u16 = 500;
        std::ptr::copy_nonoverlapping(&seg as *const u16 as *const u8, libc::CMSG_DATA(c), 2);
    }
    let k0 = unsafe { libc::sendmsg(s, &m, 0) };
    let ne = errno();
    msleep(150);
    let mut sizes = [0i32; 8];
    let mut k = 0usize;
    let mut g = [0u8; 2000];
    while k < 8 && wait_ev(r, POLLIN, 300) & POLLIN != 0 {
        let x = recv(r, &mut g, MSG_DONTWAIT);
        if x < 0 { break; }
        sizes[k] = x as i32; k += 1;
    }
    // socket option: 1000 bytes in segments of 400 -> 400, 400, 200
    let so = seti(s, SOL_UDP, UDP_SEGMENT, 400);
    let soe = errno();
    let n2 = send_to(s, &d[..1000], &ra);
    msleep(150);
    let mut sizes2 = [0i32; 8];
    let mut k2 = 0usize;
    while k2 < 8 && wait_ev(r, POLLIN, 300) & POLLIN != 0 {
        let x = recv(r, &mut g, MSG_DONTWAIT);
        if x < 0 { break; }
        sizes2[k2] = x as i32; k2 += 1;
    }
    close(r); close(s);
    let at = |a: &[i32; 8], k: usize, i: usize| if k > i { a[i] } else { -1 };
    if k0 != 1300 { fail!(n, "sendmsg with UDP_SEGMENT: {} {}", k0, strerror(ne)); }
    else if k != 3 || sizes[0] != 500 || sizes[1] != 500 || sizes[2] != 300 { fail!(n, "cmsg: {} datagrams ({} {} {}), want 500 500 300", k, at(&sizes, k, 0), at(&sizes, k, 1), at(&sizes, k, 2)); }
    else if so != 0 { fail!(n, "setsockopt(UDP_SEGMENT): {}", strerror(soe)); }
    else if n2 != 1000 || k2 != 3 || sizes2[0] != 400 || sizes2[2] != 200 { fail!(n, "socket option: sent {}, {} datagrams ({} .. {}), want 400 400 200", n2, k2, at(&sizes2, k2, 0), at(&sizes2, k2, 2)); }
    else { pass(n); }
}

pub fn udp_mmsg() {
    let n = "udp_mmsg";
    if skipped(n) { return; }
    let mut ra = zeroed();
    let r = udp_bound("127.0.0.1", 0, Some(&mut ra));
    let s = udp_bound("127.0.0.1", 0, None);
    let mut out: [libc::mmsghdr; 4] = zeroed();
    let mut inn: [libc::mmsghdr; 8] = zeroed();
    let mut oi: [libc::iovec; 4] = zeroed();
    let mut ii: [libc::iovec; 8] = zeroed();
    let mut ob = [[0u8; 32]; 4];
    let mut ib = [[0u8; 64]; 8];
    for i in 0..4 {
        let t = format!("dgram-{}{}", i, &"xxxxxxxxxxxx"[..i * 3]);
        ob[i][..t.len()].copy_from_slice(t.as_bytes());
        oi[i].iov_base = ob[i].as_mut_ptr().cast(); oi[i].iov_len = t.len();
        out[i].msg_hdr.msg_iov = &mut oi[i]; out[i].msg_hdr.msg_iovlen = 1;
        out[i].msg_hdr.msg_name = (&mut ra as *mut sockaddr_in).cast(); out[i].msg_hdr.msg_namelen = SIN;
    }
    let ns = unsafe { libc::sendmmsg(s, out.as_mut_ptr(), 4, 0) };
    let se = errno();
    for i in 0..8 {
        ii[i].iov_base = ib[i].as_mut_ptr().cast(); ii[i].iov_len = 64;
        inn[i].msg_hdr.msg_iov = &mut ii[i]; inn[i].msg_hdr.msg_iovlen = 1;
    }
    msleep(150);
    wait_ev(r, POLLIN, 1000);
    let nr = unsafe { libc::recvmmsg(r, inn.as_mut_ptr(), 8, libc::MSG_WAITFORONE as _, std::ptr::null_mut()) };
    let re = errno();
    let mut lens_ok = nr == 4;
    for i in 0..4 {
        if !lens_ok { break; }
        let l = oi[i].iov_len;
        lens_ok = inn[i].msg_len as usize == l && out[i].msg_len as usize == l && ib[i][..l] == ob[i][..l];
    }
    close(r); close(s);
    if ns != 4 { fail!(n, "sendmmsg: {} {}", ns, strerror(se)); }
    else if nr != 4 { fail!(n, "recvmmsg: {} {} (want 4)", nr, strerror(re)); }
    else if !lens_ok { fail!(n, "msg_len or payload mismatch"); }
    else { pass(n); }
}

pub fn udp_dup() {
    let n = "udp_dup";
    if skipped(n) { return; }
    let (mut aa, mut ba) = (zeroed(), zeroed());
    let a = udp_bound("127.0.0.1", 0, Some(&mut aa));
    let b = udp_bound("127.0.0.1", 0, Some(&mut ba));
    let d = unsafe { libc::dup(a) };
    let mut buf = [0u8; 16];
    let s = send_to(d, b"via-dup", &ba);
    let k = recv_str(b, &mut buf, 1500);
    send_to(b, b"back", &aa);
    let k2 = recv_str(d, &mut buf, 1500);
    close(a);
    send_to(b, b"after", &aa);
    let k3 = recv_str(d, &mut buf, 1500);
    let e = errno();
    close(d); close(b);
    if d < 0 { fail!(n, "dup: {}", strerror(e)); }
    else if s != 7 || k != 7 { fail!(n, "send via the dup: {}, received {}", s, k); }
    else if k2 != 4 { fail!(n, "receive via the dup: {}", k2); }
    else if k3 != 5 { fail!(n, "the dup stopped working when the original closed: {}", k3); }
    else { pass(n); }
}

pub fn udp_wildcard_connect() {
    let n = "udp_wildcard_connect";
    if skipped(n) { return; }
    let p = free_port(SOCK_DGRAM);
    let mut e = 0;
    let a = bind_with(SOCK_DGRAM, "0.0.0.0", p, false, false, &mut e);
    let aa = sin4("127.0.0.1", p);
    let mut ba = zeroed();
    let b = udp_bound("127.0.0.1", 0, Some(&mut ba));
    if a < 0 || b < 0 { fail!(n, "setup: {}", strerror(e)); return; }
    let mut buf = [0u8; 16];
    send_to(b, b"pre", &aa);
    let k0 = recv_str(a, &mut buf, 1500);
    let rc = connect_in(a, &ba);
    let rce = errno();
    let s = send(a, b"ping", 0);
    let k1 = recv_str(b, &mut buf, 1500);
    send_to(b, b"pong", &aa);
    let k2 = recv_str(a, &mut buf, 1500);
    close(a); close(b);
    if k0 != 3 { fail!(n, "wildcard server did not receive over loopback ({})", k0); }
    else if rc != 0 { fail!(n, "connect: {}", strerror(rce)); }
    else if s != 4 || k1 != 4 { fail!(n, "send after connect: {}, peer got {}", s, k1); }
    else if k2 != 4 || cs(&buf) != "pong" { fail!(n, "receive after connect: {}", k2); }
    else { pass(n); }
}
