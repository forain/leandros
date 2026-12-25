//! Net stack ABI gaps (bug list L9.3/4/6/9, L2.2) (lane netabi). Every case is checked against a Linux host kernel.
//!
//!   eph_port_spread     20 loopback TCP connects whose server side closes first (so no TIME_WAIT reservation hides
//!                       it) and 20 UDP connects each get a port in 32768-60999 and no port twice in a row
//!                       (allocation was lowest-free from `ticks % range`, so a port came straight back)
//!   unix_accept_closed  an AF_UNIX connector that wrote and closed before the accept is still accepted: the data
//!                       reads back, then EOF; the backlog is FIFO (it used to be dropped)
//!   unix_listener_reset closing an AF_UNIX listener with a connector nobody accepted: the connector polls
//!                       POLLIN|POLLHUP|POLLERR, SO_ERROR is ECONNRESET once, then reads see EOF
//!   tcp_nodelay_push    TCP_NODELAY set with a Nagle-held byte pending pushes it; the keepalive options read back on a
//!                       live connection and probes (KEEPIDLE 1 KEEPINTVL 1 KEEPCNT 2) keep an idle loopback
//!                       connection alive
//!   unix_dgram_rights   SCM_RIGHTS on an AF_UNIX datagram socketpair: the fd arrives with its own record, not with
//!                       the next one (they were dropped without a word)
//!   unix_dgram_trunc    a datagram longer than the buffer: MSG_TRUNC in msg_flags, and recv/recvmsg(MSG_TRUNC) answer
//!                       the full length; a zero-length datagram reads as 0
//!   unix_dgram_sndbuf   SO_SNDBUF reads back doubled (minimum 4608), a datagram over sndbuf-32 is EMSGSIZE and a
//!                       small sndbuf fills after a few datagrams (it was ignored)

use crate::sotimeo::tcp_pair;
use crate::sys::*;
use libc::{AF_INET, AF_UNIX, EAGAIN, IPPROTO_TCP, MSG_DONTWAIT, MSG_TRUNC, POLLERR, POLLHUP, POLLIN, SOCK_DGRAM, SOCK_STREAM, SOL_SOCKET};

fn local_port(fd: c_int) -> i32 {
    let (mut a, mut l): (sockaddr_in, socklen_t) = (zeroed(), SIN);
    if unsafe { libc::getsockname(fd, spm(&mut a), &mut l) } < 0 { return -1; }
    port_of(&a) as i32
}

pub fn eph_port_spread() {
    let n = "eph_port_spread";
    if skipped(n) { return; }
    let mut why = String::new();
    let l = socket(AF_INET, SOCK_STREAM, 0);
    let mut a = sin4("127.0.0.1", 0);
    if l < 0 || bind_in(l, &a) < 0 || listen(l, 8) < 0 { fail!(n, "listener: {}", strerror(errno())); return; }
    a = sockname(l);
    let mut prev = -1;
    for i in 0..20 {
        if !why.is_empty() { break; }
        let c = socket(AF_INET, SOCK_STREAM, 0);
        if c < 0 || connect_in(c, &a) < 0 {
            why = format!("tcp connect {}: {}", i, strerror(errno())); if c >= 0 { close(c); } break;
        }
        let p = local_port(c);
        let s = accept(l);
        if s >= 0 { close(s); } // the server closes first: no TIME_WAIT for p
        close(c);
        if !(32768..=60999).contains(&p) { why = format!("tcp port {} outside 32768-60999", p); }
        else if p == prev { why = format!("tcp connect {} reused port {} at once", i, p); }
        prev = p;
    }
    close(l);
    let d = sin4("127.0.0.1", 9);
    prev = -1;
    for i in 0..20 {
        if !why.is_empty() { break; }
        let u = socket(AF_INET, SOCK_DGRAM, 0);
        if u < 0 || connect_in(u, &d) < 0 {
            why = format!("udp connect {}: {}", i, strerror(errno())); if u >= 0 { close(u); } break;
        }
        let p = local_port(u);
        close(u);
        if !(32768..=60999).contains(&p) { why = format!("udp port {} outside 32768-60999", p); }
        else if p == prev { why = format!("udp connect {} reused port {} at once", i, p); }
        prev = p;
    }
    if !why.is_empty() { fail!(n, "{}", why); } else { pass(n); }
}

// ── L9.4 / L2.2 AF_UNIX backlog ──────────────────────────────────────────────

/// An abstract-namespace AF_UNIX stream listener; its address and length.
fn unix_listener(tag: &str) -> Option<(c_int, libc::sockaddr_un, socklen_t)> {
    let mut sa: libc::sockaddr_un = zeroed();
    sa.sun_family = AF_UNIX as _;
    let nm = format!("netabi-{}-{}", tag, unsafe { libc::getpid() });
    for (i, ch) in nm.bytes().enumerate() { sa.sun_path[1 + i] = ch as _; }
    let sl = (2 + 1 + nm.len()) as socklen_t;
    let l = socket(AF_UNIX, SOCK_STREAM, 0);
    if l < 0 || unsafe { libc::bind(l, (&sa as *const libc::sockaddr_un).cast(), sl) } < 0 || listen(l, 8) < 0 {
        if l >= 0 { close(l); }
        return None;
    }
    Some((l, sa, sl))
}

fn unix_connect(sa: &libc::sockaddr_un, sl: socklen_t) -> c_int {
    let c = socket(AF_UNIX, SOCK_STREAM, 0);
    if c < 0 { return -1; }
    if unsafe { libc::connect(c, (sa as *const libc::sockaddr_un).cast(), sl) } < 0 { close(c); return -1; }
    c
}

pub fn unix_accept_closed() {
    let n = "unix_accept_closed";
    if skipped(n) { return; }
    let Some((l, sa, sl)) = unix_listener("acc") else { fail!(n, "listener: {}", strerror(errno())); return; };
    let mut why = String::new();
    let c1 = unix_connect(&sa, sl);
    let c2 = unix_connect(&sa, sl);
    if c1 < 0 || c2 < 0 { fail!(n, "connect: {}", strerror(errno())); close(l); return; }
    if write_fd(c1, b"first") != 5 || write_fd(c2, b"second") != 6 { why = format!("write: {}", strerror(errno())); }
    close(c1);
    close(c2);
    if why.is_empty() && wait_ev(l, POLLIN, 1000) & POLLIN == 0 { why = "listener not readable after the connectors closed".into(); }
    let want = ["first", "second"];
    for k in 0..2 {
        if !why.is_empty() { break; }
        let s = unsafe { libc::accept4(l, std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_NONBLOCK) };
        if s < 0 { why = format!("accept {}: {} (closed connector dropped)", k, strerror(errno())); break; }
        let mut b = [0u8; 16];
        let r = read_fd(s, &mut b[..15]);
        let e = read_fd(s, &mut b[8..12]);
        if r != want[k].len() as isize || &b[..r as usize] != want[k].as_bytes() {
            why = format!("accept {} read {} \"{}\", want \"{}\"", k, r, if r > 0 { cs(&b) } else { String::new() }, want[k]);
        } else if e != 0 { why = format!("accept {}: second read {} ({}), want EOF", k, e, if e < 0 { strerror(errno()) } else { String::new() }); }
        close(s);
    }
    if why.is_empty() {
        set_nonblock(l, true);
        let s = unsafe { libc::accept4(l, std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_NONBLOCK) };
        if s >= 0 || errno() != EAGAIN { why = format!("third accept: {} ({}), want EAGAIN", s, strerror(errno())); if s >= 0 { close(s); } }
    }
    close(l);
    if !why.is_empty() { fail!(n, "{}", why); } else { pass(n); }
}

pub fn unix_listener_reset() {
    let n = "unix_listener_reset";
    if skipped(n) { return; }
    let Some((l, sa, sl)) = unix_listener("rst") else { fail!(n, "listener: {}", strerror(errno())); return; };
    let mut why = String::new();
    let c = unix_connect(&sa, sl);
    if c < 0 { fail!(n, "connect: {}", strerror(errno())); close(l); return; }
    let c2 = unix_connect(&sa, sl);
    close(l);
    let ev = wait_ev(c, POLLIN, 1000);
    if ev & (POLLIN | POLLHUP | POLLERR) != POLLIN | POLLHUP | POLLERR { why = format!("connector revents {:#x}, want POLLIN|POLLHUP|POLLERR", ev); }
    let (r, err) = geti(c, SOL_SOCKET, libc::SO_ERROR);
    if why.is_empty() && (r < 0 || err != libc::ECONNRESET) { why = format!("SO_ERROR {} ({}), want ECONNRESET", err, strerror(err)); }
    let (r, err) = geti_from(c, SOL_SOCKET, libc::SO_ERROR, err);
    if why.is_empty() && (r < 0 || err != 0) { why = format!("second SO_ERROR {}, want 0", err); }
    let mut b = [0u8; 4];
    let mut k = if !why.is_empty() { 0 } else { read_fd(c, &mut b) };
    if why.is_empty() && k != 0 { why = format!("read after SO_ERROR: {} ({}), want EOF", k, if k < 0 { strerror(errno()) } else { String::new() }); }
    // Without SO_ERROR first, the first read reports the reset.
    if why.is_empty() && c2 >= 0 {
        k = read_fd(c2, &mut b);
        if k != -1 || errno() != libc::ECONNRESET { why = format!("first read {} ({}), want ECONNRESET", k, if k < 0 { strerror(errno()) } else { String::new() }); }
        else { k = read_fd(c2, &mut b); if k != 0 { why = format!("second read {}, want EOF", k); } }
    }
    close(c);
    if c2 >= 0 { close(c2); }
    if !why.is_empty() { fail!(n, "{}", why); } else { pass(n); }
}

// ── L9.6 TCP_NODELAY / keepalive ─────────────────────────────────────────────

pub fn tcp_nodelay_push() {
    let n = "tcp_nodelay_push";
    if skipped(n) { return; }
    let (c, s, ok) = tcp_pair();
    if !ok { fail!(n, "tcp pair: {}", strerror(errno())); return; }
    let mut why = String::new();
    // One byte goes out, the second waits for its ACK (Nagle); setting TCP_NODELAY must push it.
    if write_fd(c, b"a") != 1 || write_fd(c, b"b") != 1 { why = format!("write: {}", strerror(errno())); }
    if why.is_empty() && seti(c, IPPROTO_TCP, libc::TCP_NODELAY, 1) < 0 { why = format!("TCP_NODELAY: {}", strerror(errno())); }
    let mut b = [0u8; 4];
    let mut got = 0usize;
    let end = now_ms() + 500;
    while why.is_empty() && got < 2 && now_ms() < end {
        if wait_ev(s, POLLIN, 50) & POLLIN == 0 { continue; }
        let k = recv(s, &mut b[got..], MSG_DONTWAIT);
        if k > 0 { got += k as usize; }
    }
    if why.is_empty() && (got != 2 || &b[..2] != b"ab") { why = format!("server got {} bytes within 500 ms", got); }
    // Keepalive options read back as set, and probes every second keep an idle connection alive past KEEPIDLE +
    // KEEPINTVL * KEEPCNT (the peer answers them).
    let v = [1, 1, 1, 2];
    let opt = [libc::SO_KEEPALIVE, libc::TCP_KEEPIDLE, libc::TCP_KEEPINTVL, libc::TCP_KEEPCNT];
    for i in 0..4 {
        if !why.is_empty() { break; }
        let lvl = if i != 0 { IPPROTO_TCP } else { SOL_SOCKET };
        let set = seti(c, lvl, opt[i], v[i]);
        let (g, r) = geti_from(c, lvl, opt[i], -1);
        if set < 0 || g < 0 || r != v[i] { why = format!("keepalive option {}: set {} read {} ({})", opt[i], v[i], r, strerror(errno())); }
    }
    if why.is_empty() {
        msleep(4000);
        let (_, err) = geti(c, SOL_SOCKET, libc::SO_ERROR);
        if err != 0 { why = format!("idle keepalive connection failed: {}", strerror(err)); }
        else if write_fd(c, b"z") != 1 { why = format!("write after idle: {}", strerror(errno())); }
        else if wait_ev(s, POLLIN, 1000) & POLLIN == 0 || recv(s, &mut b[..1], 0) != 1 || b[0] != b'z' { why = "byte after idle not received".into(); }
    }
    close(c); close(s);
    if !why.is_empty() { fail!(n, "{}", why); } else { pass(n); }
}

// ── L9.9 AF_UNIX datagrams ───────────────────────────────────────────────────

fn send_fd(sock: c_int, data: &[u8], fd: c_int) -> isize {
    let mut iov = libc::iovec { iov_base: data.as_ptr() as *mut c_void, iov_len: data.len() };
    let mut u = [0u64; 4]; // CMSG_SPACE(int) is 24 bytes: aligned storage
    let mut m: libc::msghdr = zeroed();
    m.msg_iov = &mut iov; m.msg_iovlen = 1;
    if fd >= 0 {
        m.msg_control = u.as_mut_ptr().cast(); m.msg_controllen = unsafe { libc::CMSG_SPACE(4) } as _;
        unsafe {
            let c = libc::CMSG_FIRSTHDR(&m);
            (*c).cmsg_level = SOL_SOCKET; (*c).cmsg_type = libc::SCM_RIGHTS; (*c).cmsg_len = libc::CMSG_LEN(4) as _;
            std::ptr::copy_nonoverlapping((&fd as *const c_int).cast::<u8>(), libc::CMSG_DATA(c), 4);
        }
    }
    unsafe { libc::sendmsg(sock, &m, 0) }
}

/// recvmsg one record into b; the received fd (or -1) in *fd, msg_flags in *fl.
fn recv_fd(sock: c_int, b: &mut [u8], fd: &mut c_int, fl: &mut c_int, flags: c_int) -> isize {
    let mut iov = libc::iovec { iov_base: b.as_mut_ptr().cast(), iov_len: b.len() };
    let mut u = [0u64; 8]; // CMSG_SPACE(4 * int)
    let mut m: libc::msghdr = zeroed();
    m.msg_iov = &mut iov; m.msg_iovlen = 1;
    m.msg_control = u.as_mut_ptr().cast(); m.msg_controllen = unsafe { libc::CMSG_SPACE(16) } as _;
    *fd = -1;
    let k = unsafe { libc::recvmsg(sock, &mut m, flags) };
    if k < 0 { return k; }
    *fl = m.msg_flags;
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(&m);
        while !c.is_null() {
            if (*c).cmsg_level == SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS { *fd = std::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<c_int>()); }
            c = libc::CMSG_NXTHDR(&m, c);
        }
    }
    k
}

pub fn unix_dgram_rights() {
    let n = "unix_dgram_rights";
    if skipped(n) { return; }
    let (mut sp, mut pp) = ([0 as c_int; 2], [0 as c_int; 2]);
    if unsafe { libc::socketpair(AF_UNIX, SOCK_DGRAM, 0, sp.as_mut_ptr()) } < 0 || unsafe { libc::pipe(pp.as_mut_ptr()) } < 0 { fail!(n, "setup: {}", strerror(errno())); return; }
    let mut why = String::new();
    if send_fd(sp[0], b"plain", -1) != 5 || send_fd(sp[0], b"withfd", pp[1]) != 6 || send_fd(sp[0], b"after", -1) != 5 {
        why = format!("sendmsg: {}", strerror(errno()));
    }
    close(pp[1]);
    let want = ["plain", "withfd", "after"];
    for k in 0..3 {
        if !why.is_empty() { break; }
        let mut b = [0u8; 16];
        let (mut fd, mut fl) = (-1, 0);
        let r = recv_fd(sp[1], &mut b, &mut fd, &mut fl, MSG_DONTWAIT);
        if r != want[k].len() as isize || &b[..r as usize] != want[k].as_bytes() {
            why = format!("record {}: {} \"{}\" ({}), want \"{}\"", k, r, if r > 0 { cs(&b) } else { String::new() }, if r < 0 { strerror(errno()) } else { String::new() }, want[k]);
        } else if (k == 1) != (fd >= 0) {
            why = format!("record {} (\"{}\") came with fd {}", k, want[k], fd);
        } else if fd >= 0 {
            let mut r = [0u8; 4];
            if write_fd(fd, b"ok") != 2 || read_fd(pp[0], &mut r[..2]) != 2 || &r[..2] != b"ok" { why = "received fd does not reach the pipe".into(); }
            close(fd);
        }
    }
    close(sp[0]); close(sp[1]); close(pp[0]);
    if !why.is_empty() { fail!(n, "{}", why); } else { pass(n); }
}

pub fn unix_dgram_trunc() {
    let n = "unix_dgram_trunc";
    if skipped(n) { return; }
    let mut sp = [0 as c_int; 2];
    if unsafe { libc::socketpair(AF_UNIX, SOCK_DGRAM, 0, sp.as_mut_ptr()) } < 0 { fail!(n, "socketpair: {}", strerror(errno())); return; }
    let mut why = String::new();
    let big = [b'q'; 100];
    let mut b = [0u8; 16];
    let (mut fd, mut fl) = (0, 0);
    let mut k: isize;
    if send(sp[0], &big, 0) != 100 { why = format!("send: {}", strerror(errno())); }
    if why.is_empty() { k = recv_fd(sp[1], &mut b[..10], &mut fd, &mut fl, MSG_DONTWAIT); if k != 10 || fl & MSG_TRUNC == 0 { why = format!("recvmsg: {} flags {:#x}, want 10 with MSG_TRUNC", k, if k < 0 { 0 } else { fl }); } }
    if why.is_empty() && send(sp[0], &big, 0) != 100 { why = format!("send: {}", strerror(errno())); }
    if why.is_empty() { k = recv(sp[1], &mut b[..10], MSG_TRUNC | MSG_DONTWAIT); if k != 100 { why = format!("recv(MSG_TRUNC) answered {}, want 100", k); } }
    if why.is_empty() && send(sp[0], &big, 0) != 100 { why = format!("send: {}", strerror(errno())); }
    if why.is_empty() { k = recv_fd(sp[1], &mut b[..10], &mut fd, &mut fl, MSG_TRUNC | MSG_DONTWAIT); if k != 100 || fl & MSG_TRUNC == 0 { why = format!("recvmsg(MSG_TRUNC): {} flags {:#x}, want 100 with MSG_TRUNC", k, if k < 0 { 0 } else { fl }); } }
    // A record that fits: no MSG_TRUNC.
    if why.is_empty() && send(sp[0], &big[..8], 0) != 8 { why = format!("send: {}", strerror(errno())); }
    if why.is_empty() { k = recv_fd(sp[1], &mut b[..10], &mut fd, &mut fl, MSG_DONTWAIT); if k != 8 || fl & MSG_TRUNC != 0 { why = format!("short record: {} flags {:#x}", k, if k < 0 { 0 } else { fl }); } }
    // A zero-length datagram is a record: it reads as 0, not EAGAIN.
    if why.is_empty() && send(sp[0], &big[..0], 0) != 0 { why = format!("send 0: {}", strerror(errno())); }
    if why.is_empty() { k = recv(sp[1], &mut b, MSG_DONTWAIT); if k != 0 { why = format!("zero-length datagram read {} ({})", k, if k < 0 { strerror(errno()) } else { String::new() }); } }
    if why.is_empty() { k = recv(sp[1], &mut b, MSG_DONTWAIT); if k != -1 || errno() != EAGAIN { why = format!("empty queue read {}, want EAGAIN", k); } }
    close(sp[0]); close(sp[1]);
    if !why.is_empty() { fail!(n, "{}", why); } else { pass(n); }
}

/// How many `len`-byte datagrams a non-blocking sp[0] takes before EAGAIN.
fn dgram_fill(s: c_int, len: usize, max: i32) -> i32 {
    let b = [0u8; 4096];
    let mut k = 0;
    while k < max && send(s, &b[..len], MSG_DONTWAIT) == len as isize { k += 1; }
    k
}

pub fn unix_dgram_sndbuf() {
    let n = "unix_dgram_sndbuf";
    if skipped(n) { return; }
    let (mut sp, mut dp) = ([0 as c_int; 2], [0 as c_int; 2]);
    if unsafe { libc::socketpair(AF_UNIX, SOCK_DGRAM, 0, sp.as_mut_ptr()) } < 0 || unsafe { libc::socketpair(AF_UNIX, SOCK_DGRAM, 0, dp.as_mut_ptr()) } < 0 {
        fail!(n, "socketpair: {}", strerror(errno())); return;
    }
    let mut why = String::new();
    let set = seti(sp[0], SOL_SOCKET, libc::SO_SNDBUF, 4096);
    let (g, r) = geti_from(sp[0], SOL_SOCKET, libc::SO_SNDBUF, 0);
    if set < 0 || g < 0 || r != 8192 { why = format!("SO_SNDBUF 4096 reads back {}, want 8192", r); }
    if why.is_empty() {
        let set = seti(dp[1], SOL_SOCKET, libc::SO_SNDBUF, 1);
        let (g, r) = geti_from(dp[1], SOL_SOCKET, libc::SO_SNDBUF, 0);
        if set < 0 || g < 0 || r != 4608 { why = format!("SO_SNDBUF 1 reads back {}, want 4608", r); }
    }
    let big = [0u8; 8192];
    if why.is_empty() {
        let k = send(sp[0], &big[..8192 - 31], MSG_DONTWAIT);
        if k != -1 || errno() != libc::EMSGSIZE { why = format!("send of sndbuf-31 bytes: {} ({}), want EMSGSIZE", k, if k < 0 { strerror(errno()) } else { String::new() }); }
    }
    if why.is_empty() {
        let k = send(sp[0], &big[..8192 - 32], MSG_DONTWAIT);
        if k != 8192 - 32 { why = format!("send of sndbuf-32 bytes: {} ({})", k, if k < 0 { strerror(errno()) } else { String::new() }); }
    }
    drain(sp[1]);
    let small = if !why.is_empty() { 0 } else { dgram_fill(sp[0], 1000, 1000) };
    let dflt = if !why.is_empty() { 0 } else { dgram_fill(dp[0], 1000, 1000) };
    if why.is_empty() && !(2..=12).contains(&small) { why = format!("SO_SNDBUF 4096 took {} datagrams of 1000 bytes, want 2-12", small); }
    if why.is_empty() && dflt < 50 { why = format!("default SO_SNDBUF took only {} datagrams of 1000 bytes", dflt); }
    if why.is_empty() { println!("{n}: sndbuf 8192 took {small}, default {dflt} datagrams of 1000 bytes"); }
    for fd in [sp[0], sp[1], dp[0], dp[1]] { close(fd); }
    if !why.is_empty() { fail!(n, "{}", why); } else { pass(n); }
}

pub fn netabi_cases() {
    eph_port_spread();
    unix_accept_closed();
    unix_listener_reset();
    tcp_nodelay_push();
    unix_dgram_rights();
    unix_dgram_trunc();
    unix_dgram_sndbuf();
}
