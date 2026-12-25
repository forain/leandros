//! TCP options with an effect over 127.0.0.1: TCP_CORK, TCP_USER_TIMEOUT, SO_RCVBUF, SO_LINGER with a time, TCP_INFO.

use std::time::Instant;

use libc::{IPPROTO_TCP, MSG_DONTWAIT, SOL_SOCKET, SO_LINGER, SO_RCVBUF, TCP_CORK, TCP_INFO, TCP_USER_TIMEOUT};

use crate::sys::*;
use crate::tcp::lo_connect_accept;

macro_rules! check { ($c:expr, $($a:tt)*) => { if !$c { return Err(format!($($a)*)); } } }

/// A connection over 127.0.0.1: the connecting and the accepted end.
fn pair(rcvbuf: i32) -> Result<(Sock, Sock), String> {
    let l = Sock::tcp().map_err(strerror)?;
    if rcvbuf != 0 { check!(l.seti(SOL_SOCKET, SO_RCVBUF, rcvbuf) == 0, "SO_RCVBUF of the listener: {}", last()); }
    check!(l.bind(&sin4("127.0.0.1", 0)) == 0 && l.listen(4) == 0, "listener: {}", last());
    let c = Sock::tcp().map_err(strerror)?;
    let s = lo_connect_accept(&l, &c).ok_or_else(|| format!("connect/accept: {}", last()))?;
    Ok((c, s))
}

/// Send without waiting for `ms`; how much went.
fn pump(c: &Sock, ms: i64) -> usize {
    let (t, d, mut n) = (Instant::now(), vec![7u8; 65536], 0);
    while ms_since(t) < ms {
        match c.send(&d, MSG_DONTWAIT) { r if r > 0 => n += r as usize, _ => sleep_ms(5) }
    }
    n
}

fn linger(s: &Sock, secs: i32) -> i32 {
    let l = libc::linger { l_onoff: 1, l_linger: secs };
    unsafe { libc::setsockopt(s.fd(), SOL_SOCKET, SO_LINGER, (&l as *const libc::linger).cast(), std::mem::size_of_val(&l) as _) }
}

pub fn cork() {
    verdict("tcp_cork", (|| {
        let (c, s) = pair(0)?;
        check!(c.geti(IPPROTO_TCP, TCP_CORK) == (0, 0), "a new socket is corked");
        check!(c.seti(IPPROTO_TCP, TCP_CORK, 1) == 0 && c.geti(IPPROTO_TCP, TCP_CORK) == (0, 1), "TCP_CORK doesn't read back 1");
        let mut b = [0u8; 8];
        check!(c.send(b"abc", 0) == 3, "send: {}", last());
        check!(s.poll(libc::POLLIN, 60).0 == 0, "a partial segment left at once");
        let t = Instant::now();
        check!(c.send(b"d", 0) == 1 && c.seti(IPPROTO_TCP, TCP_CORK, 0) == 0, "uncork: {}", last());
        check!(s.poll(libc::POLLIN, 5000).0 == 1, "uncorked data did not come");
        check!(s.recv(&mut b, 0) == 4 && &b[..4] == b"abcd", "not both writes in one read");
        let freed = ms_since(t);
        c.seti(IPPROTO_TCP, TCP_CORK, 1);
        let t = Instant::now();
        check!(c.send(b"e", 0) == 1 && s.poll(libc::POLLIN, 5000).0 == 1, "corked data never came");
        let held = ms_since(t);
        check!((100..3000).contains(&held), "corked data came after {held} ms, not about 200");
        println!("tcp_cork: {freed} ms after the uncork, {held} ms corked");
        Ok(())
    })());
}

pub fn user_timeout() {
    verdict("tcp_user_timeout", (|| {
        let (c, _s) = pair(0)?;
        check!(c.seti(IPPROTO_TCP, TCP_USER_TIMEOUT, -1) < 0 && errno() == libc::EINVAL, "-1 is not EINVAL");
        check!(c.seti(IPPROTO_TCP, TCP_USER_TIMEOUT, 700) == 0 && c.geti(IPPROTO_TCP, TCP_USER_TIMEOUT) == (0, 700), "does not read back 700");
        // Quiet: it stays.
        check!(c.poll(0, 1500).0 == 0, "an idle connection ended");
        // The peer doesn't read: its window closes and stays so.
        pump(&c, 300);
        let t = Instant::now();
        check!(c.poll(0, 15_000).0 == 1, "still open after 15 s");
        let e = c.geti(SOL_SOCKET, libc::SO_ERROR).1;
        check!(e == libc::ETIMEDOUT, "SO_ERROR is {}, not ETIMEDOUT", strerror(e));
        println!("tcp_user_timeout: ended {} ms after the last send", ms_since(t));
        Ok(())
    })());
}

pub fn rcvbuf() {
    verdict("so_rcvbuf", (|| {
        for new in [Sock::tcp, Sock::udp] {
            let s = new().map_err(strerror)?;
            for (v, want) in [(1, 2304), (8192, 16384)] {
                check!(s.seti(SOL_SOCKET, SO_RCVBUF, v) == 0 && s.geti(SOL_SOCKET, SO_RCVBUF) == (0, want),
                    "{v} reads back {:?}, not {want}", s.geti(SOL_SOCKET, SO_RCVBUF));
            }
        }
        // An accepted socket has the listener's. What the first window let in is read, then no more than the buffer waits.
        let (c, s) = pair(8192)?;
        check!(s.geti(SOL_SOCKET, SO_RCVBUF) == (0, 16384), "not inherited by the accepted socket");
        let mut b = vec![0u8; 1 << 20];
        let mut queued = 0;
        for _ in 0..4 {
            pump(&c, 300);
            check!(unsafe { libc::ioctl(s.fd(), libc::FIONREAD as _, &mut queued) } == 0, "FIONREAD: {}", last());
            check!(s.recv(&mut b, MSG_DONTWAIT) > 0, "nothing arrived");
        }
        check!((1..=16384).contains(&queued), "{queued} bytes wait in a buffer of 16384");
        // UDP: packets count with their headers, the first one always has room, and reading makes room again. Set before the
        // bind, after it, and on a server of every address.
        for (addr, late) in [("127.0.0.1", false), ("127.0.0.1", true), ("0.0.0.0", true)] {
            let (c, s) = (Sock::udp().map_err(strerror)?, Sock::udp().map_err(strerror)?);
            let set = || s.seti(SOL_SOCKET, SO_RCVBUF, 4096);
            check!(late || set() == 0, "SO_RCVBUF of a UDP socket: {}", last());
            check!(s.bind(&sin4(addr, 0)) == 0, "bind to {addr}: {}", last());
            check!(!late || set() == 0, "SO_RCVBUF of a bound UDP socket: {}", last());
            let to = sin4("127.0.0.1", s.local_port());
            for (len, most) in [(100, 16), (1000, 6), (8000, 1), (100, 16)] {
                for _ in 0..100 { check!(c.sendto(&b[..len], &to) == len as isize, "send: {}", last()); }
                check!(s.poll(libc::POLLIN, 3000).0 == 1, "no datagram of {len} bytes");
                let mut n = 0;
                while s.recv(&mut b, MSG_DONTWAIT) == len as isize { n += 1; }
                check!((1..=most).contains(&n), "{addr}, set {}: {n} datagrams of {len} bytes waited in a buffer of 8192",
                    if late { "late" } else { "early" });
            }
        }
        Ok(())
    })());
}

pub fn lingering() {
    verdict("so_linger_wait", (|| {
        let (c, s) = pair(0)?;
        check!(linger(&c, 1) == 0, "SO_LINGER: {}", last());
        pump(&c, 300);
        let t = Instant::now();
        drop(c);
        let full = ms_since(t);
        check!((900..5000).contains(&full), "close with unread data took {full} ms, not about 1000");
        drop(s);
        let (c, mut b) = (pair(0)?, [0u8; 4]);
        let (c, s) = c;
        check!(linger(&c, 10) == 0 && c.send(b"end", 0) == 3, "SO_LINGER: {}", last());
        let t = Instant::now();
        drop(c);
        let quick = ms_since(t);
        check!(quick < 5000, "close waited {quick} ms for a peer that took everything");
        check!(s.read_some(&mut b, 3000) == 3 && &b[..3] == b"end", "the data did not arrive");
        // Another descriptor keeps the connection: no wait.
        let (c, _s) = pair(0)?;
        linger(&c, 10);
        let d = unsafe { libc::dup(c.fd()) };
        let t = Instant::now();
        drop(c);
        let kept = ms_since(t);
        unsafe { libc::close(d) };
        check!(d >= 0 && kept < 2000, "close of one of two descriptors waited {kept} ms");
        println!("so_linger_wait: {full} ms with a full window, {quick} ms with a reader");
        Ok(())
    })());
}

pub fn info() {
    verdict("tcp_info_live", (|| {
        fn get(s: &Sock) -> Result<[u32; 26], String> {
            let (mut v, mut l) = ([0u32; 26], 104u32);
            let r = unsafe { libc::getsockopt(s.fd(), IPPROTO_TCP, TCP_INFO, v.as_mut_ptr().cast(), &mut l) };
            if r == 0 && l == 104 { Ok(v) } else { Err(format!("TCP_INFO: {} (length {l})", last())) }
        }
        let (c, s) = pair(0)?;
        let mut b = [0u8; 16];
        for _ in 0..5 { check!(c.send(b"ping", 0) == 4 && s.read_some(&mut b[..4], 3000) == 4, "ping: {}", last()); }
        sleep_ms(100);
        let i = get(&c)?;
        let (state, unacked, rtt, cwnd, mss) = (i[0] as u8, i[6], i[17], i[20], i[4]);
        check!(state == 1 && unacked == 0, "state {state}, {unacked} segments unacknowledged after a quiet time");
        check!((1..1_000_000).contains(&rtt), "round trip time {rtt} us");
        check!(cwnd > 0 && mss > 500, "congestion window {cwnd}, segment size {mss}");
        check!((90..60_000).contains(&i[11]), "last data sent {} ms ago, not 100", i[11]);
        println!("tcp_info_live: rtt {rtt} us, cwnd {cwnd}, mss {mss}, window {}", i[16]);
        Ok(())
    })());
}

/// Both ends of an AF_UNIX connection know both names: the listener's for the connector and as its own for the accepted
/// socket, and the connector's when it was bound. Also before accept, and after the listener has gone.
pub fn unix_names() {
    type Call = unsafe extern "C" fn(i32, *mut libc::sockaddr, *mut libc::socklen_t) -> i32;
    fn addr(name: &str) -> (libc::sockaddr_un, libc::socklen_t) {
        let mut a: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        a.sun_family = libc::AF_UNIX as _;
        for (d, s) in a.sun_path.iter_mut().zip(name.bytes()) { *d = s as _; }
        (a, (2 + name.len() + !name.starts_with('\0') as usize) as _)
    }
    fn told(what: &str, f: Call, fd: i32, want: &str) -> Result<i32, String> {
        let mut a: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        let mut n = std::mem::size_of_val(&a) as libc::socklen_t;
        let r = unsafe { f(fd, (&mut a as *mut libc::sockaddr_un).cast(), &mut n) };
        check!(r >= 0, "{what}: {}", last());
        let (w, wn) = addr(want);
        let wn = if want.is_empty() { 2 } else { wn };
        check!(n == wn && a.sun_family == w.sun_family && a.sun_path == w.sun_path, "{what}: {n} bytes, {:?}, want {wn}, {want:?}",
            a.sun_path.iter().take((n as usize).saturating_sub(2)).map(|&c| c as u8 as char).collect::<String>());
        Ok(r)
    }
    fn run(ty: i32, server: &str, client: &str) -> Result<(), String> {
        let new = || Sock::new(libc::AF_UNIX, ty, 0).map_err(strerror);
        let ((sa, sn), (ca, cn)) = (addr(server), addr(client));
        let (l, c) = (new()?, new()?);
        check!(unsafe { libc::bind(l.fd(), (&sa as *const libc::sockaddr_un).cast(), sn) } == 0 && l.listen(4) == 0, "listener: {}", last());
        if !client.is_empty() {
            check!(unsafe { libc::bind(c.fd(), (&ca as *const libc::sockaddr_un).cast(), cn) } == 0, "bind of the client: {}", last());
        }
        check!(unsafe { libc::connect(c.fd(), (&sa as *const libc::sockaddr_un).cast(), sn) } == 0, "connect: {}", last());
        told("getpeername before accept", libc::getpeername, c.fd(), server)?;
        told("getsockname before accept", libc::getsockname, c.fd(), client)?;
        let s = Fd(told("accept", libc::accept, l.fd(), client)?);
        drop(l);
        told("getpeername of the client", libc::getpeername, c.fd(), server)?;
        told("getsockname of the client", libc::getsockname, c.fd(), client)?;
        told("getpeername of the accepted", libc::getpeername, s.0, client)?;
        told("getsockname of the accepted", libc::getsockname, s.0, server)?;
        drop(s);
        told("getpeername after the peer closed", libc::getpeername, c.fd(), server).map(|_| ())
    }
    struct Fd(i32);
    impl Drop for Fd { fn drop(&mut self) { unsafe { libc::close(self.0) }; } }
    let mut r = Ok(());
    for (ty, kind) in [(libc::SOCK_STREAM, "stream"), (libc::SOCK_SEQPACKET, "seqpacket")] {
        for (server, client) in [("/tmp/nettest-S", ""), ("/tmp/nettest-S", "/tmp/nettest-C"), ("\0nettest-S", "\0nettest-C")] {
            let name = |n: &str| if n.is_empty() { String::new() } else { format!("{n}{}", pid()) };
            let (server, client) = (name(server), name(client));
            r = r.and_then(|()| run(ty, &server, &client).map_err(|e| format!("{kind}, {server:?} and {client:?}: {e}")));
            for p in [&server, &client] { if p.starts_with('/') { let _ = std::fs::remove_file(p); } }
        }
    }
    verdict("unix_names", r);
}

pub fn accept_no_descriptor() {
    fn one(l: Sock, connect: impl Fn() -> Result<Sock, String>) -> Result<(), String> {
        let flags = unsafe { libc::fcntl(l.fd(), libc::F_GETFL) };
        unsafe { libc::fcntl(l.fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) };
        let c = connect()?;
        check!(l.poll(libc::POLLIN, 3000).0 == 1, "no connection to accept");
        let mut held = Vec::new();
        loop {
            let d = unsafe { libc::fcntl(l.fd(), libc::F_DUPFD, 0) };
            if d < 0 { break; }
            held.push(d);
        }
        let got = (0..2).map(|_| l.accept().err().unwrap_or(0)).collect::<Vec<_>>();
        // Numbers that name nothing are looked at before a free one is wanted.
        let bad = [-1, 1000, 1 << 16, 1 << 20].map(|n| e(unsafe { libc::accept(n, std::ptr::null_mut(), std::ptr::null_mut()) }));
        let last = held.pop();
        if let Some(d) = last { unsafe { libc::close(d) }; }
        let s = l.accept();
        for d in held { unsafe { libc::close(d) }; }
        check!(last.is_some() && got == [libc::EMFILE; 2], "accept with a full table: errors {got:?}, not EMFILE");
        check!(bad == [libc::EBADF; 4], "accept on numbers that are not open, with a full table: errors {bad:?}, not EBADF");
        let s = s.map_err(|e| format!("accept with one free: {}", strerror(e)))?;
        let mut b = [0u8; 2];
        check!(c.send(b"ok", 0) == 2 && s.read_some(&mut b, 3000) == 2 && &b == b"ok", "the connection carries no data: {}", crate::sys::last());
        check!(l.accept().err() == Some(libc::EAGAIN), "the connection came twice");
        Ok(())
    }
    fn unix() -> Result<(), String> {
        let new = || Sock::new(libc::AF_UNIX, libc::SOCK_STREAM, 0).map_err(strerror);
        let mut a: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        a.sun_family = libc::AF_UNIX as _;
        let name = format!("nettest-emfile-{}", pid());
        for (d, s) in a.sun_path[1..].iter_mut().zip(name.bytes()) { *d = s as _; }
        let (p, n) = ((&a as *const libc::sockaddr_un).cast(), (2 + 1 + name.len()) as libc::socklen_t);
        let l = new()?;
        check!(unsafe { libc::bind(l.fd(), p, n) } == 0 && l.listen(4) == 0, "AF_UNIX listener: {}", last());
        one(l, || { let c = new()?; check!(unsafe { libc::connect(c.fd(), p, n) } == 0, "connect: {}", last()); Ok(c) })
    }
    let mut lim: libc::rlimit = unsafe { std::mem::zeroed() };
    unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) };
    let small = libc::rlimit { rlim_cur: lim.rlim_max.min(64), ..lim };
    unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &small) };
    let r = listen_on("127.0.0.1").and_then(|l| {
        let port = l.local_port();
        one(l, || tcp_connect("127.0.0.1", port, 3000))
    }).map_err(|e| format!("TCP: {e}")).and_then(|()| unix().map_err(|e| format!("AF_UNIX: {e}")));
    unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) };
    verdict("accept_no_descriptor", r);
}

/// The errno of a call (0: it succeeded).
fn e(r: libc::c_int) -> i32 { if r < 0 { errno() } else { 0 } }

/// Error numbers of the socket calls for sockets and arguments that don't fit, as measured on Linux 7.3.
pub fn errnos() {
    use libc::{AF_INET, AF_NETLINK, AF_UNIX, EAGAIN, EAFNOSUPPORT, EDESTADDRREQ, EFAULT, EINVAL, ENOTCONN, EOPNOTSUPP, EPIPE,
        EPROTONOSUPPORT, ESOCKTNOSUPPORT, SOCK_DGRAM, SOCK_NONBLOCK, SOCK_SEQPACKET, SOCK_STREAM};
    let mut bad = Vec::new();
    let mut want = |what: String, got: i32, want: i32| if got != want { bad.push(format!("{what}: {got}, not {want}")); };
    let null = std::ptr::null_mut();
    let far = usize::MAX & !0xfff; // no user address
    for (name, dom, ty, listen, accept, peer, send, recv) in [
        ("tcp", AF_INET, SOCK_STREAM, 0, EINVAL, ENOTCONN, EPIPE, ENOTCONN),
        ("udp", AF_INET, SOCK_DGRAM, EOPNOTSUPP, EOPNOTSUPP, ENOTCONN, EDESTADDRREQ, EAGAIN),
        ("unix stream", AF_UNIX, SOCK_STREAM, EINVAL, EINVAL, ENOTCONN, ENOTCONN, EINVAL),
        ("unix dgram", AF_UNIX, SOCK_DGRAM, EOPNOTSUPP, EOPNOTSUPP, ENOTCONN, ENOTCONN, EAGAIN),
        ("unix seqpacket", AF_UNIX, SOCK_SEQPACKET, EINVAL, EINVAL, ENOTCONN, ENOTCONN, ENOTCONN),
        ("netlink", AF_NETLINK, SOCK_DGRAM, EOPNOTSUPP, EOPNOTSUPP, 0, -1, EAGAIN),
    ] {
        let s = match Sock::new(dom, ty | SOCK_NONBLOCK, 0) { Ok(s) => s, Err(x) => { want(format!("{name} socket"), x, 0); continue; } };
        let fd = s.fd();
        let mut a = [0u8; 128];
        let (mut len, mut neg) = (128u32, u32::MAX);
        unsafe {
            let p: *mut libc::sockaddr = a.as_mut_ptr().cast();
            want(format!("{name} accept"), e(libc::accept(fd, null, null.cast())), accept);
            want(format!("{name} accept4 flag"), e(libc::accept4(fd, null, null.cast(), 1)), EINVAL);
            want(format!("{name} getpeername"), e(libc::getpeername(fd, p, &mut len)), peer);
            want(format!("{name} getsockname length -1"), e(libc::getsockname(fd, p, &mut neg)), EINVAL);
            want(format!("{name} getsockname bad length"), e(libc::getsockname(fd, p, far as *mut u32)), EFAULT);
            want(format!("{name} getsockname bad address"), e(libc::getsockname(fd, far as *mut _, &mut len)), EFAULT);
            let one = 1i32;
            let one = (&one as *const i32).cast();
            want(format!("{name} SO_REUSEADDR short"), e(libc::setsockopt(fd, SOL_SOCKET, libc::SO_REUSEADDR, one, 2)), EINVAL);
            want(format!("{name} SO_REUSEADDR length -1"), e(libc::setsockopt(fd, SOL_SOCKET, libc::SO_REUSEADDR, one, u32::MAX)), EINVAL);
            want(format!("{name} SO_REUSEADDR bad"), e(libc::setsockopt(fd, SOL_SOCKET, libc::SO_REUSEADDR, far as *const _, 4)), EFAULT);
            want(format!("{name} connect length -1"), e(libc::connect(fd, p, u32::MAX)), EINVAL);
            want(format!("{name} bind length 200"), e(libc::bind(fd, p, 200)), EINVAL);
            if dom != AF_NETLINK { want(format!("{name} SO_ACCEPTCONN"), s.geti(SOL_SOCKET, libc::SO_ACCEPTCONN).1, 0); }
        }
        if send >= 0 { want(format!("{name} send"), if s.send(b"x", libc::MSG_NOSIGNAL) < 0 { errno() } else { 0 }, send); }
        want(format!("{name} recv"), if s.recv(&mut a, 0) < 0 { errno() } else { 0 }, recv);
        // The send may have given a datagram socket its port.
        let s = Sock::new(dom, ty | SOCK_NONBLOCK, 0).unwrap_or(s);
        want(format!("{name} listen"), e(s.listen(1)), listen);
        if listen == 0 {
            want(format!("{name} accept of an empty queue"), s.accept().err().unwrap_or(0), EAGAIN);
            want(format!("{name} SO_ACCEPTCONN of a listener"), s.geti(SOL_SOCKET, libc::SO_ACCEPTCONN).1, 1);
            if s.local_port() == 0 { want(format!("{name} port of a listener never bound"), 0, 1); }
        }
    }
    for (dom, ty, proto, err) in [
        (AF_INET, 99, 0, EINVAL), (AF_INET, SOCK_STREAM | 0x100, 0, EINVAL), (AF_INET, SOCK_STREAM, 17, EPROTONOSUPPORT),
        (AF_INET, SOCK_DGRAM, 6, EPROTONOSUPPORT), (AF_INET, 5, 0, ESOCKTNOSUPPORT), (AF_INET, SOCK_STREAM, -1, EINVAL),
        (AF_INET, SOCK_STREAM, 300, EINVAL), (AF_UNIX, SOCK_STREAM, 5, EPROTONOSUPPORT), (AF_UNIX, SOCK_STREAM, 1, 0),
        (AF_UNIX, 4, 0, ESOCKTNOSUPPORT), (AF_NETLINK, SOCK_STREAM, 0, ESOCKTNOSUPPORT), (-1, SOCK_STREAM, 0, EAFNOSUPPORT), (99, SOCK_STREAM, 0, EAFNOSUPPORT),
    ] { want(format!("socket({dom}, {ty}, {proto})"), Sock::new(dom, ty, proto).err().unwrap_or(0), err); }
    let mut p = [0i32; 2];
    for (dom, ty, proto, to, err) in [
        (AF_INET, SOCK_STREAM, 0, p.as_mut_ptr(), EOPNOTSUPP), (AF_UNIX, SOCK_STREAM, 9, p.as_mut_ptr(), EPROTONOSUPPORT),
        (AF_UNIX, SOCK_STREAM, 0, far as *mut i32, EFAULT), (99, SOCK_STREAM, 0, p.as_mut_ptr(), EAFNOSUPPORT),
    ] { want(format!("socketpair({dom}, {ty}, {proto})"), e(unsafe { libc::socketpair(dom, ty, proto, to) }), err); }
    verdict("socket_errnos", if bad.is_empty() { Ok(()) } else { Err(bad.join("; ")) });
}
