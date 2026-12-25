//! ICMP over SOCK_RAW and ping sockets, and /bin/ping.

use std::process::{Command, Stdio};
use std::time::Instant;

use libc::{AF_INET, IPPROTO_ICMP, MSG_DONTWAIT, MSG_PEEK, POLLIN, SOCK_DGRAM, SOCK_RAW};

use crate::sys::*;

fn csum(d: &[u8]) -> u16 {
    let mut s: u32 = d.chunks(2).map(|c| (c[0] as u32) << 8 | *c.get(1).unwrap_or(&0) as u32).sum();
    while s >> 16 != 0 { s = (s & 0xffff) + (s >> 16); }
    !(s as u16)
}

fn be(hi: u8, lo: u8) -> u16 { u16::from_be_bytes([hi, lo]) }

/// Echo request with ident/seq; returns bytes sent or -1.
fn send_echo(s: &Sock, to: &libc::sockaddr_in, ident: u16, seq: u16) -> isize {
    let mut p = [0xa5u8; 40];
    p[..4].copy_from_slice(&[8, 0, 0, 0]);
    p[4..6].copy_from_slice(&ident.to_be_bytes());
    p[6..8].copy_from_slice(&seq.to_be_bytes());
    let c = csum(&p);
    p[2..4].copy_from_slice(&c.to_be_bytes());
    s.sendto(&p, to)
}

/// Wait (poll) up to `ms` for an echo reply with this seq. Linux's SOCK_RAW hands back the IP header too; it is skipped
/// when present (version nibble 4). Returns whether the reply had one, None without a reply.
fn wait_reply(s: &Sock, seq: u16, ms: i64) -> Option<bool> {
    let t0 = Instant::now();
    loop {
        let left = ms - ms_since(t0);
        if left <= 0 { return None; }
        if s.poll(POLLIN, left as i32).0 <= 0 { continue; }
        let mut b = [0u8; 256];
        let n = s.recv(&mut b, MSG_DONTWAIT);
        if n < 8 { continue; }
        let hdr = b[0] >> 4 == 4 && n >= 28 && b[9] as i32 == IPPROTO_ICMP;
        let ic = &b[if hdr { (b[0] & 15) as usize * 4 } else { 0 }..];
        if ic[0] == 0 && be(ic[6], ic[7]) == seq { return Some(hdr); }
    }
}

pub fn echo(name: &str, ty: i32, gw: &str) {
    let s = match Sock::new(AF_INET, ty, IPPROTO_ICMP) {
        Ok(s) => s,
        Err(libc::EPERM) if ty == SOCK_RAW && euid() != 0 => return skip(name, "(not root: EPERM as on Linux)"),
        Err(e) => return fail(name, format!("socket: {}", strerror(e))),
    };
    let to = sin4(gw, 0);
    let ident = (pid() ^ (ty << 8)) as u16;
    let (mut got, mut worst, mut hdr) = (0, 0, false);
    for seq in 0..4 {
        let t0 = Instant::now();
        if send_echo(&s, &to, ident, seq) < 0 { return fail(name, format!("sendto: {}", last())); }
        if let Some(h) = wait_reply(&s, seq, 2000) { got += 1; hdr = h; worst = worst.max(ms_since(t0)); }
    }
    // SOCK_RAW reads the IPv4 header too (raw(7)); a ping socket does not. And /proc/net/raw lists the open raw socket
    // (local port = protocol 1).
    if got == 4 && hdr != (ty == SOCK_RAW) {
        return fail(name, format!("reply {} an IPv4 header", if hdr { "has" } else { "lacks" }));
    }
    if ty == SOCK_RAW {
        let raw = std::fs::read_to_string("/proc/net/raw").unwrap_or_default();
        if !raw.contains(":0001 00000000:0000 07") { return fail(name, "/proc/net/raw has no ICMP row for an open raw socket"); }
    }
    if got == 4 { println!("{name}: 4/4 replies from {gw}, worst rtt {worst} ms"); pass(name); }
    else { fail(name, format!("{got}/4 replies from {gw}")); }
}

extern "C" fn on_alarm(_: i32) {}

pub fn timeouts() {
    let s = match Sock::new(AF_INET, SOCK_DGRAM, IPPROTO_ICMP) {
        Ok(s) => s,
        Err(e) => return fail("icmp_nonblock", format!("socket: {}", strerror(e))),
    };
    // TEST-NET-1 (RFC 5737): routed via the gateway, never answered.
    if send_echo(&s, &sin4("192.0.2.1", 0), pid() as u16, 7) < 0 { return fail("icmp_nonblock", format!("sendto: {}", last())); }

    let mut b = [0u8; 128];
    let t0 = Instant::now();
    let n = s.recv(&mut b, MSG_DONTWAIT);
    let (e, dt) = (errno(), ms_since(t0));
    if n < 0 && e == libc::EAGAIN && dt < 200 { pass("icmp_nonblock"); }
    else { fail("icmp_nonblock", format!("n={n} errno={} after {dt} ms (want EAGAIN at once)", strerror(e))); }

    // A reply with our id but another seq is not ours: QEMU's user-mode net on a macOS host hands the guest every echo
    // reply its host ICMP socket sees (a host `ping` running alongside), rewritten to our id and to the 192.0.2.1
    // source. Linux demuxes ping sockets by id only, so such a reply is readable there too; drop it and keep waiting, as
    // ping(8) does. Only an answer to seq 7 itself means TEST-NET-1 replied.
    let stray = |n: isize, b: &[u8]| n >= 8 && b[0] == 0 && be(b[6], b[7]) != 7;
    let (mut strays, mut ours) = (0, false);
    let t0 = Instant::now();
    let (r, rev) = loop {
        let (r, rev) = s.poll(POLLIN, (700 - ms_since(t0)).max(0) as i32);
        if r <= 0 { break (r, rev); }
        let m = s.recv(&mut b, MSG_DONTWAIT);
        if stray(m, &b) { strays += 1; continue; }
        ours = true;
        break (r, rev);
    };
    let dt = ms_since(t0);
    if r == 0 && !ours && (650..2000).contains(&dt) {
        if strays > 0 { println!("icmp_poll_timeout: ignored {strays} stray echo replies (not seq 7)"); }
        pass("icmp_poll_timeout");
    } else { fail("icmp_poll_timeout", format!("poll={r} revents={rev:#x} after {dt} ms (want 0 after ~700; {strays} strays)")); }

    unsafe {
        let mut a: libc::sigaction = std::mem::zeroed();
        a.sa_sigaction = on_alarm as extern "C" fn(i32) as usize; // no SA_RESTART: the blocked call must fail EINTR
        libc::sigaction(libc::SIGALRM, &a, std::ptr::null_mut());
        let mut it: libc::itimerval = std::mem::zeroed();
        it.it_value.tv_usec = 500_000;
        libc::setitimer(libc::ITIMER_REAL, &it, std::ptr::null_mut());
    }
    let t0 = Instant::now();
    strays = 0;
    let (n, e) = loop {
        let n = s.recv(&mut b, 0);
        let e = errno();
        if stray(n, &b) && ms_since(t0) < 3000 { strays += 1; continue; }
        break (n, e);
    };
    let dt = ms_since(t0);
    if n < 0 && e == libc::EINTR && (400..3000).contains(&dt) {
        if strays > 0 { println!("icmp_recv_eintr: ignored {strays} stray echo replies (not seq 7)"); }
        pass("icmp_recv_eintr");
    } else { fail("icmp_recv_eintr", format!("n={n} errno={} after {dt} ms (want EINTR after ~500; {strays} strays)", strerror(e))); }
    unsafe { libc::signal(libc::SIGALRM, libc::SIG_DFL); }
}

/// The ICMP part's offset behind a leading IPv4 header (Linux SOCK_RAW includes it).
fn icmp_off(b: &[u8], n: isize) -> usize { if b[0] >> 4 == 4 && n >= 28 { (b[0] & 15) as usize * 4 } else { 0 } }

fn fionread(s: &Sock) -> (i32, i32) {
    let mut q = -1;
    let r = unsafe { libc::ioctl(s.fd(), libc::FIONREAD, &mut q) };
    (r, q)
}

/// MSG_PEEK, poll and FIONREAD on a ping socket with one reply queued, then recvmsg scattering that reply over two
/// iovecs. Before the fix a peek dequeued the reply (smoltcp's icmp::Socket has no peek), and recvmsg read each iovec as
/// a separate datagram and never wrote msg_name.
pub fn peek(gw: &str) {
    const P: &str = "icmp_peek";
    const R: &str = "icmp_recvmsg";
    const SEQ: u16 = 100;
    let s = match Sock::new(AF_INET, SOCK_DGRAM, IPPROTO_ICMP) {
        Ok(s) => s,
        Err(e) => { fail(P, format!("socket: {}", strerror(e))); return fail(R, "(no socket)"); }
    };
    let to = sin4(gw, 0);
    let ident = (pid() ^ 0x5a00) as u16;
    if send_echo(&s, &to, ident, SEQ) < 0 { fail(P, format!("sendto: {}", last())); return fail(R, "(no reply)"); }
    if s.poll(POLLIN, 3000).0 != 1 { fail(P, format!("no reply from {gw} in 3 s")); return fail(R, "(no reply)"); }

    let (mut a, mut b, mut c) = ([0u8; 256], [0u8; 256], [0u8; 256]);
    let (qrc, q0) = fionread(&s);
    let p1 = s.recv(&mut a, MSG_PEEK | MSG_DONTWAIT);
    let p2 = s.recv(&mut b, MSG_PEEK | MSG_DONTWAIT);
    let (pr, rev) = s.poll(POLLIN, 0);
    let q1 = if qrc == 0 { fionread(&s).1 } else { -1 };
    let n = s.recv(&mut c, MSG_DONTWAIT);
    let e3 = errno();
    let l1 = p1.max(0) as usize;
    let same_peek = p2 == p1 && a[..l1] == b[..l1];
    let after = s.recv(&mut b, MSG_DONTWAIT);
    let e4 = errno();
    let pr2 = s.poll(POLLIN, 0).0;
    let q2 = if qrc == 0 { fionread(&s).1 } else { -1 };

    // A second reply for recvmsg: ONE datagram over two iovecs.
    let mut from: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let mut m = [0u8; 256];
    let base = m.as_mut_ptr();
    let mut iov = [libc::iovec { iov_base: base.cast(), iov_len: 8 }, libc::iovec { iov_base: unsafe { base.add(8) }.cast(), iov_len: 248 }];
    let mut mh: libc::msghdr = unsafe { std::mem::zeroed() };
    mh.msg_name = (&mut from as *mut libc::sockaddr_in).cast();
    mh.msg_namelen = std::mem::size_of_val(&from) as _;
    mh.msg_iov = iov.as_mut_ptr();
    mh.msg_iovlen = 2;
    let (mn, me) = if send_echo(&s, &to, ident, SEQ + 1) < 0 { (-1, errno()) }
        else if s.poll(POLLIN, 3000).0 != 1 { (-1, libc::ETIMEDOUT) }
        else { let r = unsafe { libc::recvmsg(s.fd(), &mut mh, MSG_DONTWAIT) }; (r, errno()) };

    let off = if p1 >= 8 { icmp_off(&a, p1) } else { 0 };
    let n1 = p1 as i32;
    verdict(P, if p1 < 8 || a[off] != 0 || be(a[off + 6], a[off + 7]) != SEQ {
        Err(format!("first peek: n={p1} (want an echo reply, seq {SEQ})"))
    } else if !same_peek {
        Err(format!("second peek returned {p2} bytes{} (first: {p1})", if p2 == p1 { " that differ" } else { "" }))
    } else if pr != 1 || rev & POLLIN == 0 {
        Err(format!("poll after the peeks = {pr} revents {rev:#x} (want POLLIN: the reply is still queued)"))
    } else if n != p1 || a[..l1] != c[..l1] {
        Err(format!("the read after the peeks got n={n} errno={} (want the peeked {p1} bytes)", err_or_dash(n, e3)))
    } else if qrc == 0 && (q0 != n1 || q1 != n1 || q2 != 0) {
        Err(format!("FIONREAD {q0} before / {q1} after the peeks / {q2} after the read (want {p1}, {p1}, 0)"))
    } else if after >= 0 || e4 != libc::EAGAIN || pr2 != 0 {
        Err(format!("after the read: recv={after} errno={} poll={pr2} (want EAGAIN, 0)", err_or_dash(after, e4)))
    } else {
        println!("{P}: {p1}-byte reply peeked twice, then read; FIONREAD {}", if qrc == 0 { "matched" } else { "unsupported" });
        Ok(())
    });

    let fs = ip_str(&from);
    let moff = if mn >= 8 { icmp_off(&m, mn) } else { 0 };
    verdict(R, if mn < 0 { Err(format!("second echo: {}", strerror(me))) }
    else if mn != p1 || m[moff] != 0 || be(m[moff + 6], m[moff + 7]) != SEQ + 1 {
        Err(format!("recvmsg returned {mn} bytes over [8, 248] iovecs (want one whole {p1}-byte reply, seq {})", SEQ + 1))
    } else if from.sin_family as i32 != AF_INET || from.sin_addr.s_addr != to.sin_addr.s_addr {
        Err(format!("msg_name family {} addr {fs} len {} (want AF_INET {gw})", from.sin_family, mh.msg_namelen))
    } else if mh.msg_flags & libc::MSG_TRUNC != 0 {
        Err("MSG_TRUNC set on a reply that fit".into())
    } else { println!("{R}: {mn} bytes over 2 iovecs from {fs}"); Ok(()) });
}

/// close() right after sendto must still deliver the queued raw ICMP packet.
pub fn raw_close_delivers() {
    const N: &str = "raw_close_delivers";
    let r = match Sock::new(AF_INET, SOCK_RAW, IPPROTO_ICMP) {
        Ok(s) => s,
        Err(libc::EPERM) if euid() != 0 => return skip(N, "(not root)"),
        Err(e) => return fail(N, format!("socket: {}", strerror(e))),
    };
    let t = match Sock::new(AF_INET, SOCK_RAW, IPPROTO_ICMP) { Ok(s) => s, Err(e) => return fail(N, format!("socket2: {}", strerror(e))) };
    // The raw socket is created by its first sendto and sees only the echo replies of its ident, so an observer sends
    // first with the same ident.
    let to = sin4("127.0.0.1", 0);
    let (ident, seq) = ((pid() ^ 0x5a00) as u16, 0x5a5a);
    if send_echo(&r, &to, ident, 1) < 0 || wait_reply(&r, 1, 2000).is_none() { return fail(N, format!("observer echo to 127.0.0.1: {}", last())); }
    if send_echo(&t, &to, ident, seq) < 0 { return fail(N, format!("sendto: {}", last())); }
    drop(t);
    if wait_reply(&r, seq, 2000).is_some() { pass(N) } else { fail(N, "echo sent, then close()d: reply never arrived") }
}

pub fn sockopt() {
    const N: &str = "icmp_sockopt";
    let s = match Sock::new(AF_INET, SOCK_DGRAM, IPPROTO_ICMP) { Ok(s) => s, Err(e) => return fail(N, format!("socket: {}", strerror(e))) };
    let (r1, ty) = s.geti(libc::SOL_SOCKET, libc::SO_TYPE);
    let (r2, pr) = s.geti(libc::SOL_SOCKET, libc::SO_PROTOCOL);
    if r1 != 0 || r2 != 0 || ty != SOCK_DGRAM || pr != IPPROTO_ICMP {
        fail(N, format!("SO_TYPE {ty} (rc {r1}), SO_PROTOCOL {pr} (rc {r2}); want {SOCK_DGRAM}, {IPPROTO_ICMP}"));
    } else { pass(N) }
}

/// The shipped /bin/ping (musl-linked, SOCK_RAW as root) against the gateway: it must parse the replies the kernel hands
/// it, and the C runtime must not write anything of its own to stderr.
pub fn ping_tool(gw: &str) {
    const N: &str = "ping_tool";
    if unsafe { libc::access(c"/bin/ping".as_ptr(), libc::X_OK) } != 0 { return skip(N, "(no /bin/ping)"); }
    let mut child = match Command::new("/bin/ping").args(["-c", "2", "-W", "2", gw]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
        Ok(c) => c,
        Err(e) => return fail(N, format!("spawn: {e}")),
    };
    // 10 s without output, or both ends closed, ends the reading.
    let (out, err) = read_both(&mut child);
    let st = match child.wait() { Ok(s) => s, Err(e) => return fail(N, format!("wait: {e}")) };
    if !err.is_empty() {
        let l: String = err.split('\n').next().unwrap_or("").chars().take(60).collect();
        return fail(N, format!("stderr not empty: \"{l}\""));
    }
    if !out.contains(" 2 received") { return fail(N, out.find("packets transmitted").map_or("no statistics line", |i| &out[i..])); }
    if !st.success() { return fail(N, format!("exit status {}", std::os::unix::process::ExitStatusExt::into_raw(st))); }
    pass(N);
}

fn read_both(c: &mut std::process::Child) -> (String, String) {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    let (Some(mut o), Some(mut e)) = (c.stdout.take(), c.stderr.take()) else { return Default::default() };
    let mut p = [o.as_raw_fd(), e.as_raw_fd()].map(|fd| libc::pollfd { fd, events: POLLIN, revents: 0 });
    let mut text = [Vec::new(), Vec::new()];
    while p.iter().any(|p| p.fd >= 0) && unsafe { libc::poll(p.as_mut_ptr(), 2, 10_000) } > 0 {
        for i in 0..2 {
            if p[i].fd < 0 || p[i].revents & (POLLIN | libc::POLLHUP) == 0 { continue; }
            let mut b = [0u8; 512];
            match if i == 0 { o.read(&mut b) } else { e.read(&mut b) } {
                Ok(n) if n > 0 => text[i].extend_from_slice(&b[..n]),
                _ => p[i].fd = -1,
            }
        }
    }
    let [o, e] = text.map(|t| String::from_utf8_lossy(&t).into_owned());
    (o, e)
}

/// connect() on ping and raw sockets: a send without an address, both names, AF_UNSPEC, and a raw socket that hears its
/// peer only.
pub fn connected() {
    fn one(ty: i32) -> Result<(), String> {
        let s = Sock::new(AF_INET, ty, IPPROTO_ICMP).map_err(|e| format!("socket: {}", strerror(e)))?;
        let echo = |seq: u16| {
            let mut p = [0x5au8; 16];
            p[..8].copy_from_slice(&[8, 0, 0, 0, 0x33, ty as u8, 0, seq as u8]);
            let c = csum(&p);
            p[2..4].copy_from_slice(&c.to_be_bytes());
            p
        };
        let unsent = |what: &str, want: i32| match s.send(&echo(0), libc::MSG_NOSIGNAL) {
            -1 if errno() == want => Ok(()),
            n => Err(format!("{what}: send returned {n} ({}), want {}", last(), strerror(want))),
        };
        unsent("no peer", libc::EDESTADDRREQ)?;
        if s.peer().is_some() { return Err("a peer before connect".into()); }
        if s.connect(&sin4("127.0.0.1", 7)) != 0 { return Err(format!("connect: {}", last())); }
        match s.peer() {
            Some(p) if ip_str(&p) == "127.0.0.1" && u16::from_be(p.sin_port) == 7 => {}
            p => return Err(format!("getpeername: {:?}", p.map(|p| ip_str(&p)))),
        }
        match s.local() { Some(l) if ip_str(&l) == "127.0.0.1" => {} l => return Err(format!("getsockname: {:?}", l.map(|l| ip_str(&l)))) }
        if s.send(&echo(1), 0) != 16 { return Err(format!("send: {}", last())); }
        if wait_reply(&s, 1, 2000).is_none() { return Err("no reply from the peer".into()); }
        if ty == SOCK_RAW {
            if s.connect(&sin4("127.0.0.2", 7)) != 0 { return Err(format!("connect to another peer: {}", last())); }
            if s.sendto(&echo(2), &sin4("127.0.0.1", 0)) != 16 { return Err(format!("sendto past the peer: {}", last())); }
            if wait_reply(&s, 2, 300).is_some() { return Err("heard another address than the peer".into()); }
        }
        let mut un: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        un.sin_family = libc::AF_UNSPEC as _;
        if s.connect(&un) != 0 || s.peer().is_some() { return Err(format!("AF_UNSPEC: {}", last())); }
        unsent("after AF_UNSPEC", libc::EDESTADDRREQ)?;
        // A raw socket of Linux hears nothing any more from here on: not looked at.
        if ty == SOCK_DGRAM && (s.sendto(&echo(3), &sin4("127.0.0.1", 0)) != 16 || wait_reply(&s, 3, 2000).is_none()) { return Err("no reply after AF_UNSPEC".into()); }
        if s.connect(&sin4("127.255.255.255", 7)) == 0 || errno() != libc::EACCES { return Err(format!("broadcast peer: {}", last())); }
        if s.connect(&sin4("127.0.0.1", 7)) != 0 || s.shutdown(libc::SHUT_WR) != 0 { return Err(format!("shutdown: {}", last())); }
        if ty == SOCK_DGRAM { unsent("after shutdown", libc::EPIPE)?; }
        Ok(())
    }
    verdict("icmp_connect_dgram", one(SOCK_DGRAM));
    if euid() == 0 { verdict("icmp_connect_raw", one(SOCK_RAW)); } else { skip("icmp_connect_raw", "(not root)"); }
}

/// bind() on ping and raw sockets, as measured on Linux 7.3: requests leave from the address, answers come back to it, and a
/// ping socket's messages carry the identifier it was bound to.
pub fn bound() {
    fn want(what: &str, got: libc::c_int, e: i32) -> Result<(), String> {
        let is = if got == 0 { 0 } else { errno() };
        if is == e { Ok(()) } else { Err(format!("{what}: {}, want {}", strerror(is), strerror(e))) }
    }
    fn is(s: &Sock, what: &str, ip: &str, port: u16) -> Result<(), String> {
        let l = s.local().map(|l| (ip_str(&l), u16::from_be(l.sin_port)));
        if l == Some((ip.into(), port)) { Ok(()) } else { Err(format!("getsockname {what}: {l:?}, want {ip}:{port}")) }
    }
    fn echo(ty: u8, seq: u16) -> [u8; 16] {
        let mut p = [0x5au8; 16];
        p[..8].copy_from_slice(&[ty, 0, 0, 0, 0x44, 0x55, 0, seq as u8]);
        let c = csum(&p);
        p[2..4].copy_from_slice(&c.to_be_bytes());
        p
    }
    fn v4(ty: i32) -> Result<(), String> {
        let new = || Sock::new(AF_INET, ty, IPPROTO_ICMP).map_err(|e| format!("socket: {}", strerror(e)));
        let raw = ty == SOCK_RAW;
        let to = sin4("127.0.0.1", 0);
        let s = new()?;
        want("an address of nobody", s.bind(&sin4("203.0.113.9", 0)), libc::EADDRNOTAVAIL)?;
        want("a multicast address", s.bind(&sin4("224.0.0.1", 0)), if raw { 0 } else { libc::EADDRNOTAVAIL })?;
        want("127.0.0.5", s.bind(&sin4("127.0.0.5", 77)), 0)?;
        want("a second bind", s.bind(&sin4("127.0.0.5", 77)), if raw { 0 } else { libc::EINVAL })?;
        let id = if raw { IPPROTO_ICMP as u16 } else { 77 };
        is(&s, "after bind", "127.0.0.5", id)?;
        if s.sendto(&echo(8, 1), &to) != 16 { return Err(format!("send: {}", last())); }
        let mut b = [0u8; 64];
        let head = if raw { 20 } else { 0 };
        loop {
            if s.poll(POLLIN, 3000).0 != 1 { return Err("no answer to the bound address".into()); }
            let n = s.recv(&mut b, MSG_DONTWAIT);
            if n == 16 + head as isize && b[head] == 0 { break; }
        }
        if raw && b[16..20] != [127, 0, 0, 5] { return Err(format!("the answer went to {:?}", &b[16..20])); }
        let carried = be(b[head + 4], b[head + 5]);
        if carried != if raw { 0x4455 } else { 77 } { return Err(format!("the answer has the identifier {carried}")); }
        if raw {
            // Answers to another address of this host are not for it.
            let other = new()?;
            if other.sendto(&echo(8, 2), &to) != 16 || wait_reply(&other, 2, 3000).is_none() { return Err(format!("no answer without a bind: {}", last())); }
            if wait_reply(&s, 2, 200).is_some() { return Err("heard an answer to another address".into()); }
        }
        want("connect", s.connect(&sin4("127.0.0.1", 7)), 0)?;
        is(&s, "after connect", "127.0.0.5", id)?;
        want("a bind after connect", s.bind(&sin4("127.0.0.5", 77)), libc::EINVAL)?;
        if !raw {
            let any = new()?;
            want("0.0.0.0", any.bind(&sin4("0.0.0.0", 0)), 0)?;
            let own = any.local_port();
            if own == 0 { return Err("no identifier of its own".into()); }
            is(&any, "after 0.0.0.0", "0.0.0.0", own)?;
            if any.sendto(&echo(8, 3), &to) != 16 || wait_reply(&any, 3, 3000).is_none() { return Err(format!("no answer after a bind to 0.0.0.0: {}", last())); }
        }
        Ok(())
    }
    fn v6(ty: i32) -> Result<(), String> {
        let s = Sock::new(libc::AF_INET6, ty, libc::IPPROTO_ICMPV6).map_err(|e| format!("IPv6 socket: {}", strerror(e)))?;
        let bind = |ip: &str| {
            let mut a: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            a.sin6_family = libc::AF_INET6 as _;
            a.sin6_port = 88u16.to_be();
            a.sin6_addr.s6_addr = ip.parse::<std::net::Ipv6Addr>().unwrap().octets();
            unsafe { libc::bind(s.fd(), (&a as *const libc::sockaddr_in6).cast(), 28) }
        };
        let raw = ty == SOCK_RAW;
        want("2001:db8::9", bind("2001:db8::9"), libc::EADDRNOTAVAIL)?;
        want("fe80::1 without a scope", bind("fe80::1"), libc::EINVAL)?;
        want("a mapped address", bind("::ffff:127.0.0.1"), if raw { libc::EADDRNOTAVAIL } else { libc::EINVAL })?;
        want("::1", bind("::1"), 0)?;
        want("a second ::1", bind("::1"), if raw { 0 } else { libc::EINVAL })?;
        let mut a: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
        let mut n = 28;
        let r = unsafe { libc::getsockname(s.fd(), (&mut a as *mut libc::sockaddr_in6).cast(), &mut n) };
        let (ip, port) = (std::net::Ipv6Addr::from(a.sin6_addr.s6_addr), u16::from_be(a.sin6_port));
        if r != 0 || !ip.is_loopback() || port != if raw { 58 } else { 88 } { return Err(format!("getsockname with IPv6: {ip} {port}")); }
        a.sin6_port = 0;
        let p = echo(128, 4);
        if unsafe { libc::sendto(s.fd(), p.as_ptr().cast(), 16, 0, (&a as *const libc::sockaddr_in6).cast(), 28) } != 16 { return Err(format!("send to ::1: {}", last())); }
        let mut b = [0u8; 64];
        loop {
            if s.poll(POLLIN, 3000).0 != 1 { return Err("no answer to ::1".into()); }
            if s.recv(&mut b, MSG_DONTWAIT) == 16 && b[0] == 129 { return Ok(()); }
        }
    }
    let one = |ty| v4(ty).and_then(|()| v6(ty).map_err(|e| format!("IPv6: {e}")));
    match Sock::new(AF_INET, SOCK_DGRAM, IPPROTO_ICMP) {
        Err(libc::EACCES) => skip("icmp_bind_dgram", "(ping_group_range)"),
        _ => verdict("icmp_bind_dgram", one(SOCK_DGRAM)),
    }
    if euid() == 0 { verdict("icmp_bind_raw", one(SOCK_RAW)); } else { skip("icmp_bind_raw", "(not root)"); }
}
