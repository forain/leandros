//! SO_RCVTIMEO / SO_SNDTIMEO, blocking accept, two SYNs (lane sotimeo).
//!
//! Every case is checked against a Linux host kernel.
//!
//!   so_timeo_sockopt   the timeval reads back on UDP, TCP and AF_UNIX sockets; {0,0} reads back as none; tv_usec
//!                      1000000 is EDOM and a short optlen EINVAL; the two are separate
//!   so_rcvtimeo_udp    recv/read on an empty UDP socket answer EAGAIN after the timeout (they used to wait forever)
//!   so_rcvtimeo_tcp    the same on a connected TCP socket
//!   so_rcvtimeo_unix   the same on AF_UNIX stream and datagram socketpairs
//!   so_sndtimeo_unix   send into a full AF_UNIX socket answers EAGAIN after the timeout
//!   so_rcvtimeo_accept accept on a blocking TCP / AF_UNIX listener with a timeout answers EAGAIN after it; without
//!                      one it waits for the connection (it used to answer EAGAIN at once); an accepted TCP socket
//!                      inherits the listener's timeouts, as Linux clones them
//!   so_timeo_zero      setting {0,0} again removes the timeout
//!   so_timeo_signal    with SA_RESTART, a recv with a timeout is EINTR on a signal and one without is restarted
//!                      (Linux's sock_intr_errno)
//!   so_sndtimeo_connect a TCP connect to an address that never answers ends with EINPROGRESS at SO_SNDTIMEO (skipped
//!                      without a default route or when the network refuses at once)
//!   tcp_two_syn        four non-blocking connects issued back to back (their SYNs reach the listener in one daemon
//!                      poll) all connect and are all accepted; the second used to get an RST

use crate::base::{default_gw, tcp_connect_nb};
use crate::sys::*;
use libc::{AF_INET, AF_UNIX, EAGAIN, SOCK_DGRAM, SOCK_STREAM, SOL_SOCKET, SO_RCVTIMEO, SO_SNDTIMEO};

fn set_tv(fd: c_int, opt: c_int, s: i64, us: i64) -> c_int {
    let tv = libc::timeval { tv_sec: s as _, tv_usec: us as _ };
    setopt(fd, SOL_SOCKET, opt, &tv)
}

fn get_tv(fd: c_int, opt: c_int) -> (c_int, libc::timeval) {
    let mut tv: libc::timeval = zeroed();
    unsafe { std::ptr::write_bytes(&mut tv as *mut libc::timeval as *mut u8, 0xff, std::mem::size_of::<libc::timeval>()) };
    let mut l = std::mem::size_of::<libc::timeval>() as socklen_t;
    let r = unsafe { libc::getsockopt(fd, SOL_SOCKET, opt, (&mut tv as *mut libc::timeval).cast(), &mut l) };
    (if r == 0 && l as usize != std::mem::size_of::<libc::timeval>() { -2 } else { r }, tv)
}
fn tvs(tv: &libc::timeval) -> String { format!("{}.{:06}", tv.tv_sec, tv.tv_usec) }

fn socketpair(ty: c_int) -> Option<[c_int; 2]> {
    let mut sp = [0; 2];
    (unsafe { libc::socketpair(AF_UNIX, ty, 0, sp.as_mut_ptr()) } >= 0).then_some(sp)
}

/// A connected TCP pair over loopback: (the client, the accepted end); -1 where it failed.
pub fn tcp_pair() -> (c_int, c_int, bool) {
    let l = socket(AF_INET, SOCK_STREAM, 0);
    if l < 0 { return (-1, -1, false); }
    let mut a = sin4("127.0.0.1", 0);
    if bind_in(l, &a) < 0 || listen(l, 4) < 0 { close(l); return (-1, -1, false); }
    a = sockname(l);
    let c = socket(AF_INET, SOCK_STREAM, 0);
    if c < 0 || connect_in(c, &a) < 0 { close(l); return (c, -1, false); }
    if wait_ev(l, libc::POLLIN, 3000) & libc::POLLIN == 0 { close(l); return (c, -1, false); }
    let s = accept(l);
    close(l);
    (c, s, s >= 0)
}

#[derive(Clone, Copy, PartialEq)]
enum Op { Recv, Read, Accept, Recvfrom, Recvmsg }

/// Run `op` on `fd` after setting a 200 ms timeout; check it fails with EAGAIN after about that long. False = good;
/// else a reason in `why`.
fn times_out(fd: c_int, op: Op, why: &mut String) -> bool {
    let mut b = [0u8; 64];
    if set_tv(fd, SO_RCVTIMEO, 0, 200000) < 0 { *why = format!("setsockopt: {}", strerror(errno())); return true; }
    let t0 = now_ms();
    set_errno(0);
    let mut src: sockaddr_in = zeroed();
    let mut sl = SIN;
    let mut iov = libc::iovec { iov_base: b.as_mut_ptr().cast(), iov_len: b.len() };
    let mut mh: libc::msghdr = zeroed();
    mh.msg_iov = &mut iov; mh.msg_iovlen = 1;
    let r: isize = unsafe {
        match op {
            Op::Recv => libc::recv(fd, b.as_mut_ptr().cast(), b.len(), 0),
            Op::Read => libc::read(fd, b.as_mut_ptr().cast(), b.len()),
            Op::Recvfrom => libc::recvfrom(fd, b.as_mut_ptr().cast(), b.len(), 0, spm(&mut src), &mut sl),
            Op::Recvmsg => libc::recvmsg(fd, &mut mh, 0),
            Op::Accept => libc::accept(fd, std::ptr::null_mut(), std::ptr::null_mut()) as isize,
        }
    };
    let e = errno();
    let dt = now_ms() - t0;
    let opn = op as i32;
    if r != -1 || e != EAGAIN { *why = format!("op {}: {} ({}), want EAGAIN", opn, r, strerror(e)); return true; }
    if !(150..=2000).contains(&dt) { *why = format!("op {}: EAGAIN after {} ms, want ~200", opn, dt); return true; }
    false
}

pub fn so_timeo_sockopt() {
    let name = "so_timeo_sockopt";
    if skipped(name) { return; }
    let mut fds = [0 as c_int; 4];
    let mut sp = [-1 as c_int; 2];
    fds[0] = socket(AF_INET, SOCK_DGRAM, 0);
    fds[1] = socket(AF_INET, SOCK_STREAM, 0);
    unsafe { libc::socketpair(AF_UNIX, SOCK_STREAM, 0, sp.as_mut_ptr()) };
    fds[2] = sp[0];
    fds[3] = socket(AF_UNIX, SOCK_DGRAM, 0);
    let mut why = String::new();
    for i in 0..4 {
        if !why.is_empty() { break; }
        let fd = fds[i];
        if fd < 0 { why = format!("socket {}: {}", i, strerror(errno())); break; }
        let (r, tv) = get_tv(fd, SO_RCVTIMEO);
        if r != 0 || tv.tv_sec != 0 || tv.tv_usec != 0 { why = format!("sock {}: default rcvtimeo {}", i, tvs(&tv)); break; }
        if set_tv(fd, SO_RCVTIMEO, 1, 500000) < 0 || set_tv(fd, SO_SNDTIMEO, 3, 250000) < 0 { why = format!("sock {}: set: {}", i, strerror(errno())); break; }
        let (r, tv) = get_tv(fd, SO_RCVTIMEO);
        if r != 0 || tv.tv_sec != 1 || tv.tv_usec != 500000 { why = format!("sock {}: rcvtimeo reads {}", i, tvs(&tv)); break; }
        let (r, tv) = get_tv(fd, SO_SNDTIMEO);
        if r != 0 || tv.tv_sec != 3 || tv.tv_usec != 250000 { why = format!("sock {}: sndtimeo reads {}", i, tvs(&tv)); break; }
        set_errno(0);
        if set_tv(fd, SO_RCVTIMEO, 1, 1000000) != -1 || errno() != libc::EDOM { why = format!("sock {}: usec 1e6: {}, want EDOM", i, strerror(errno())); break; }
        let s = libc::timeval { tv_sec: 1, tv_usec: 0 };
        set_errno(0);
        if unsafe { libc::setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, (&s as *const libc::timeval).cast(), 8) } != -1 || errno() != libc::EINVAL {
            why = format!("sock {}: optlen 8: {}, want EINVAL", i, strerror(errno())); break;
        }
        let z = set_tv(fd, SO_RCVTIMEO, 0, 0) < 0;
        let (r, tv) = get_tv(fd, SO_RCVTIMEO);
        if z || r != 0 || tv.tv_sec != 0 || tv.tv_usec != 0 { why = format!("sock {}: {{0,0}} reads {}", i, tvs(&tv)); break; }
    }
    for fd in fds { if fd >= 0 { close(fd); } }
    if sp[1] >= 0 { close(sp[1]); }
    if !why.is_empty() { fail!(name, "{}", why); } else { pass(name); }
}

pub fn so_rcvtimeo_udp() {
    let name = "so_rcvtimeo_udp";
    if skipped(name) { return; }
    let u = udp_bound("127.0.0.1", 0, None);
    if u < 0 { fail!(name, "socket: {}", strerror(errno())); return; }
    let mut why = String::new();
    if !times_out(u, Op::Recv, &mut why) { times_out(u, Op::Read, &mut why); }
    close(u);
    if !why.is_empty() { fail!(name, "{}", why); } else { pass(name); }
}

/// recvfrom/recvmsg on UDP sockets bound to loopback, 0.0.0.0 and the address of the interface the default route uses
/// (eth0 under QEMU).
pub fn so_rcvtimeo_iface() {
    let name = "so_rcvtimeo_iface";
    if skipped(name) { return; }
    let mut why = String::new();
    let mut ifip = String::new();
    let p = socket(AF_INET, SOCK_DGRAM, 0);
    if p >= 0 {
        if connect_in(p, &sin4("192.0.2.1", 9)) == 0 {
            let me = sockname(p);
            ifip = ntoa(me.sin_addr.s_addr);
        }
        close(p);
    }
    let addrs = ["127.0.0.1", "0.0.0.0", ifip.as_str()];
    for a in addrs {
        if !why.is_empty() { break; }
        if a.is_empty() { continue; }
        let u = udp_bound(a, 0, None);
        if u < 0 { why = format!("bind {}: {}", a, strerror(errno())); break; }
        if !times_out(u, Op::Recvfrom, &mut why) && !times_out(u, Op::Recvmsg, &mut why) { times_out(u, Op::Read, &mut why); }
        if !why.is_empty() { why = format!("{}: {}", a, why); }
        close(u);
    }
    if !why.is_empty() { fail!(name, "{}", why); } else { pass(name); }
}

pub fn so_rcvtimeo_tcp() {
    let name = "so_rcvtimeo_tcp";
    if skipped(name) { return; }
    let (c, s, ok) = tcp_pair();
    if !ok { fail!(name, "tcp pair: {}", strerror(errno())); if c >= 0 { close(c); } return; }
    let mut why = String::new();
    if !times_out(s, Op::Recv, &mut why) && !times_out(c, Op::Read, &mut why) {
        // Data that arrives in time is still delivered.
        set_tv(s, SO_RCVTIMEO, 2, 0);
        let mut b = [0u8; 8];
        if write_fd(c, b"hi") != 2 || recv(s, &mut b, 0) != 2 { why = format!("data with a timeout set: {}", strerror(errno())); }
    }
    close(c); close(s);
    if !why.is_empty() { fail!(name, "{}", why); } else { pass(name); }
}

pub fn so_rcvtimeo_unix() {
    let name = "so_rcvtimeo_unix";
    if skipped(name) { return; }
    let mut why = String::new();
    for ty in [SOCK_STREAM, SOCK_DGRAM] {
        if !why.is_empty() { break; }
        let Some(sp) = socketpair(ty) else { why = format!("socketpair: {}", strerror(errno())); break; };
        if !times_out(sp[0], Op::Recv, &mut why) { times_out(sp[1], Op::Read, &mut why); }
        close(sp[0]); close(sp[1]);
    }
    if !why.is_empty() { fail!(name, "{}", why); } else { pass(name); }
}

pub fn so_sndtimeo_unix() {
    let name = "so_sndtimeo_unix";
    if skipped(name) { return; }
    let Some(sp) = socketpair(SOCK_STREAM) else { fail!(name, "socketpair: {}", strerror(errno())); return; };
    set_tv(sp[0], SO_SNDTIMEO, 0, 200000);
    let big = vec![0u8; 65536];
    let t0 = now_ms();
    let mut tfull = -1;
    let mut r: isize = 0;
    let mut e = 0;
    // Fill the ring; the send that finds it full waits 200 ms, then EAGAIN.
    while now_ms() - t0 < 10000 {
        let t1 = now_ms();
        set_errno(0);
        r = send(sp[0], &big, libc::MSG_NOSIGNAL);
        e = errno();
        if r < 0 { tfull = now_ms() - t1; break; }
    }
    close(sp[0]); close(sp[1]);
    if r != -1 || e != EAGAIN { fail!(name, "send: {} ({}), want EAGAIN", r, strerror(e)); }
    else if !(150..=2000).contains(&tfull) { fail!(name, "EAGAIN after {} ms, want ~200", tfull); }
    else { pass(name); }
}

/// What a helper thread does after `ms`.
enum Act {
    /// connect a new stream socket to this address (its family from the first two bytes); the fd or -1
    Connect(Vec<u8>),
    /// send the message on the descriptor
    Send(c_int, &'static str),
    /// signal the thread
    Sig(usize, c_int),
}

fn delayed_act(ms: u64, act: Act) -> std::thread::JoinHandle<c_int> {
    std::thread::spawn(move || {
        msleep(ms);
        match act {
            Act::Sig(t, sig) => { unsafe { libc::pthread_kill(t as libc::pthread_t, sig) }; -1 }
            Act::Send(fd, m) => { send(fd, m.as_bytes(), libc::MSG_NOSIGNAL); -1 }
            Act::Connect(to) => {
                let fam = u16::from_ne_bytes([to[0], to[1]]) as c_int;
                let c = socket(fam, SOCK_STREAM, 0);
                if c >= 0 && unsafe { libc::connect(c, to.as_ptr().cast(), to.len() as socklen_t) } == 0 { c }
                else { if c >= 0 { close(c); } -1 }
            }
        }
    })
}

fn bytes_of<T>(v: &T) -> Vec<u8> { unsafe { std::slice::from_raw_parts((v as *const T).cast::<u8>(), std::mem::size_of::<T>()) }.to_vec() }

pub fn so_rcvtimeo_accept() {
    let name = "so_rcvtimeo_accept";
    if skipped(name) { return; }
    let mut why = String::new();
    // TCP
    let l = socket(AF_INET, SOCK_STREAM, 0);
    let mut a = sin4("127.0.0.1", 0);
    if l < 0 || bind_in(l, &a) < 0 || listen(l, 4) < 0 { fail!(name, "listener: {}", strerror(errno())); if l >= 0 { close(l); } return; }
    a = sockname(l);
    if !times_out(l, Op::Accept, &mut why) {
        // An accepted socket inherits the listener's timeout (still 200 ms).
        set_tv(l, SO_RCVTIMEO, 0, 0);
        set_tv(l, SO_SNDTIMEO, 0, 300000);
        let th = delayed_act(300, Act::Connect(bytes_of(&a)));
        let t0 = now_ms();
        let s = accept(l); // blocking, no timeout: waits
        let se = errno();
        let dt = now_ms() - t0;
        let dfd = th.join().unwrap_or(-1);
        let (r, tv) = get_tv(s, SO_SNDTIMEO);
        if s < 0 { why = format!("blocking tcp accept: {}", strerror(se)); }
        else if dt < 200 { why = format!("blocking tcp accept returned after {} ms, before the connect", dt); }
        else if r != 0 || tv.tv_sec != 0 || tv.tv_usec != 300000 { why = format!("accepted sndtimeo {}, want the listener's 0.300000", tvs(&tv)); }
        if s >= 0 { close(s); }
        if dfd >= 0 { close(dfd); }
    }
    close(l);
    // AF_UNIX (abstract name)
    if why.is_empty() {
        let mut u: libc::sockaddr_un = zeroed();
        u.sun_family = AF_UNIX as _;
        let nm = format!("sotimeo-{}", unsafe { libc::getpid() });
        for (i, ch) in nm.bytes().enumerate() { u.sun_path[1 + i] = ch as _; }
        let ul = 2 + 1 + nm.len();
        let ls = socket(AF_UNIX, SOCK_STREAM, 0);
        if ls < 0 || unsafe { libc::bind(ls, (&u as *const libc::sockaddr_un).cast(), ul as socklen_t) } < 0 || listen(ls, 4) < 0 {
            why = format!("unix listener: {}", strerror(errno()));
        } else if !times_out(ls, Op::Accept, &mut why) {
            set_tv(ls, SO_RCVTIMEO, 0, 0);
            let th = delayed_act(300, Act::Connect(bytes_of(&u)[..ul].to_vec()));
            let t0 = now_ms();
            let s = accept(ls);
            let se = errno();
            let dt = now_ms() - t0;
            let dfd = th.join().unwrap_or(-1);
            if s < 0 { why = format!("blocking unix accept: {}", strerror(se)); }
            else if dt < 200 { why = format!("blocking unix accept returned after {} ms, before the connect", dt); }
            if s >= 0 { close(s); }
            if dfd >= 0 { close(dfd); }
        }
        if ls >= 0 { close(ls); }
    }
    if !why.is_empty() { fail!(name, "{}", why); } else { pass(name); }
}

pub fn so_timeo_zero() {
    let name = "so_timeo_zero";
    if skipped(name) { return; }
    let Some(sp) = socketpair(SOCK_STREAM) else { fail!(name, "socketpair: {}", strerror(errno())); return; };
    set_tv(sp[0], SO_RCVTIMEO, 0, 100000);
    set_tv(sp[0], SO_RCVTIMEO, 0, 0);
    let th = delayed_act(400, Act::Send(sp[1], "late"));
    let mut b = [0u8; 8];
    let t0 = now_ms();
    let r = recv(sp[0], &mut b, 0);
    let e = errno();
    let dt = now_ms() - t0;
    th.join().ok();
    close(sp[0]); close(sp[1]);
    if r != 4 { fail!(name, "recv: {} ({}) after {} ms, want the late 4 bytes", r, strerror(e), dt); }
    else { pass(name); }
}

extern "C" fn on_usr1(_: c_int) {}

pub fn so_timeo_signal() {
    let name = "so_timeo_signal";
    if skipped(name) { return; }
    let mut sa: libc::sigaction = zeroed();
    let mut old: libc::sigaction = zeroed();
    sa.sa_sigaction = on_usr1 as *const () as usize;
    sa.sa_flags = libc::SA_RESTART;
    unsafe { libc::sigaction(libc::SIGUSR1, &sa, &mut old) };
    let mut why = String::new();
    let Some(sp) = socketpair(SOCK_STREAM) else { fail!(name, "socketpair: {}", strerror(errno())); return; };
    let mut b = [0u8; 8];
    let me = unsafe { libc::pthread_self() as usize };
    // With a timeout: EINTR at the signal, not restarted.
    set_tv(sp[0], SO_RCVTIMEO, 3, 0);
    let th = delayed_act(150, Act::Sig(me, libc::SIGUSR1));
    let t0 = now_ms();
    set_errno(0);
    let mut r = recv(sp[0], &mut b, 0);
    let mut e = errno();
    let dt = now_ms() - t0;
    th.join().ok();
    if r != -1 || e != libc::EINTR || dt > 2000 {
        why = format!("timed recv + SA_RESTART signal: {} ({}) after {} ms, want EINTR", r, strerror(e), dt);
    }
    // Without one: restarted, then the data arrives.
    if why.is_empty() {
        set_tv(sp[0], SO_RCVTIMEO, 0, 0);
        let th = delayed_act(150, Act::Sig(me, libc::SIGUSR1));
        let th2 = delayed_act(400, Act::Send(sp[1], "data"));
        set_errno(0);
        r = recv(sp[0], &mut b, 0);
        e = errno();
        th.join().ok();
        th2.join().ok();
        if r != 4 { why = format!("untimed recv + SA_RESTART signal: {} ({}), want restarted and 4 bytes", r, strerror(e)); }
    }
    close(sp[0]); close(sp[1]);
    unsafe { libc::sigaction(libc::SIGUSR1, &old, std::ptr::null_mut()) };
    if !why.is_empty() { fail!(name, "{}", why); } else { pass(name); }
}

pub fn so_sndtimeo_connect() {
    let name = "so_sndtimeo_connect";
    if skipped(name) { return; }
    if default_gw().is_none() { skip(name, "no default route"); return; }
    let c = socket(AF_INET, SOCK_STREAM, 0);
    set_tv(c, SO_SNDTIMEO, 0, 300000);
    let to = sin4("192.0.2.1", 9); // TEST-NET-1: never answers
    let t0 = now_ms();
    set_errno(0);
    let r = connect_in(c, &to);
    let e = errno();
    let dt = now_ms() - t0;
    close(c);
    if r == -1 && e == libc::EINPROGRESS && (250..3000).contains(&dt) { pass(name); }
    else if r == -1 && e != libc::EINPROGRESS && dt < 250 { skip(name, "the network answered at once"); }
    else { fail!(name, "connect: {} ({}) after {} ms, want EINPROGRESS at ~300", r, strerror(e), dt); }
}

pub fn tcp_two_syn() {
    let name = "tcp_two_syn";
    if skipped(name) { return; }
    const N: usize = 4;
    let l = socket(AF_INET, SOCK_STREAM, 0);
    let mut a = sin4("127.0.0.1", 0);
    if l < 0 || bind_in(l, &a) < 0 || listen(l, 16) < 0 { fail!(name, "listener: {}", strerror(errno())); if l >= 0 { close(l); } return; }
    a = sockname(l);
    let mut why = String::new();
    let mut c = [0 as c_int; N];
    for x in c.iter_mut() { *x = tcp_connect_nb(&a); }
    for i in 0..N {
        if !why.is_empty() { break; }
        let ev = wait_ev(c[i], libc::POLLOUT, 3000);
        let (_, err) = geti(c[i], SOL_SOCKET, libc::SO_ERROR);
        if ev & libc::POLLOUT == 0 || err != 0 { why = format!("connect {}: revents {:#x}, SO_ERROR {}", i, ev, strerror(err)); }
    }
    set_tv(l, SO_RCVTIMEO, 2, 0);
    for i in 0..N {
        if !why.is_empty() { break; }
        let s = accept(l);
        if s < 0 { why = format!("accept {}: {}", i, strerror(errno())); } else { close(s); }
    }
    for x in c { if x >= 0 { close(x); } }
    close(l);
    if !why.is_empty() { fail!(name, "{}", why); } else { pass(name); }
}

pub fn so_timeo_cases() {
    so_timeo_sockopt();
    so_rcvtimeo_udp();
    so_rcvtimeo_iface();
    so_rcvtimeo_tcp();
    so_rcvtimeo_unix();
    so_sndtimeo_unix();
    so_rcvtimeo_accept();
    so_timeo_zero();
    so_timeo_signal();
    so_sndtimeo_connect();
    tcp_two_syn();
}
