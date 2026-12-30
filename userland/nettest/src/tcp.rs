//! TCP: DNS and HTTP over a real connection, half-close, death of the holder, options.

use std::time::Instant;

use libc::{c_int, IPPROTO_TCP, MSG_DONTWAIT, MSG_NOSIGNAL, POLLIN, SOL_SOCKET, SO_KEEPALIVE, TCP_KEEPCNT, TCP_KEEPIDLE, TCP_KEEPINTVL, TCP_NODELAY};

use crate::proc::dev_tx_packets;
use crate::sys::*;
use crate::udp::{dns_ok, dns_query};

pub fn dns(dns: &str, name: &str) {
    const N: &str = "tcp_dns";
    let s = match tcp_connect(dns, 53, 5000) { Ok(s) => s, Err(e) => return fail(N, format!("{dns}:53 {e}")) };
    let id = pid().wrapping_mul(17).wrapping_add(3) as u16;
    let msg = dns_query(id, name);
    let mut q = (msg.len() as u16).to_be_bytes().to_vec();
    q.extend_from_slice(&msg);
    if s.send(&q, 0) != q.len() as isize { return fail(N, format!("send: {}", last())); }
    let mut r = [0u8; 2048];
    let (mut n, mut an) = (s.read_some(&mut r[..2], 5000), 0);
    if n == 2 {
        let len = (u16::from_be_bytes([r[0], r[1]]) as usize).min(r.len());
        n = s.read_some(&mut r[..len], 5000);
        if n == len as isize { an = dns_ok(&r[..len], id).unwrap_or(0); }
        if an > 0 { println!("{N}: {name} via {dns}:53/tcp: {an} answers"); return pass(N); }
    }
    fail(N, format!("bad/no answer (n={n} an={an})"));
}

pub fn http(hostport: Option<&str>) {
    const N: &str = "tcp_http";
    let Some(hp) = hostport else { return skip(N, "(no -t IP:PORT)") };
    let (ip, port) = hp.split_once(':').map_or((hp, 80), |(i, p)| (i, p.parse().unwrap_or(0)));
    let s = match tcp_connect(ip, port, 5000) { Ok(s) => s, Err(e) => return fail(N, format!("{ip}:{port} {e}")) };
    let req = format!("GET / HTTP/1.0\r\nHost: {ip}\r\nConnection: close\r\n\r\n");
    if s.send(req.as_bytes(), 0) != req.len() as isize { return fail(N, format!("send: {}", last())); }
    // Drain to EOF: proves FIN delivery as well as data.
    let mut body = vec![0u8; 1 << 20];
    let t0 = Instant::now();
    let total = s.read_some(&mut body, 10_000);
    let got = &body[..total.max(0) as usize];
    if got.len() >= 12 && got.starts_with(b"HTTP/1.") {
        let line = got.split(|c| matches!(c, b'\r' | b'\n')).next().unwrap_or(&[]);
        println!("{N}: {ip}:{port} \"{}\", {total} bytes in {} ms", String::from_utf8_lossy(&line[..line.len().min(63)]), ms_since(t0));
        pass(N);
    } else { fail(N, format!("no HTTP status line ({total} bytes)")); }
}

/// A listener on `ip`, a client connected to it, and the accepted socket.
fn pair_on(ip: &str) -> Result<(Sock, Sock, Sock), String> {
    let l = listen_on(ip).map_err(|e| format!("listener: {e}"))?;
    let c = tcp_connect(ip, l.local_port(), 3000).map_err(|e| format!("connect: {e}"))?;
    l.poll(POLLIN, 2000);
    let s = l.accept().map_err(|e| format!("accept: {}", strerror(e)))?;
    Ok((l, c, s))
}

pub fn shutdown() {
    const N: &str = "tcp_shutdown";
    fn run() -> Result<(), String> {
        let l = listen_on("127.0.0.1").map_err(|e| format!("listener: {e}"))?;
        // A listener stops listening (Linux tcp_disconnect); one of its own, `l` is still needed.
        let l2 = listen_on("127.0.0.1").map_err(|e| format!("second listener: {e}"))?;
        let rl = l2.shutdown(libc::SHUT_RDWR);
        let el = l2.accept().err().unwrap_or(0);
        drop(l2);
        let u = Sock::tcp().map_err(strerror)?;
        clear_errno();
        let (ru, eu) = (u.shutdown(libc::SHUT_WR), errno());
        let c = tcp_connect("127.0.0.1", l.local_port(), 3000).map_err(|e| format!("connect: {e}"))?;
        l.poll(POLLIN, 2000);
        let s = l.accept().map_err(|e| format!("accept: {}", strerror(e)))?;
        let ok = c.send(b"ping", 0) == 4 && c.shutdown(libc::SHUT_WR) == 0;
        let e_ok = last();
        let mut b = [0u8; 16];
        let n1 = s.read_some(&mut b, 3000); // "ping", then EOF
        let srv_ok = n1 == 4 && &b[..4] == b"ping" && s.recv(&mut b[4..5], MSG_DONTWAIT) == 0; // EOF, not EAGAIN
        let w = s.send(b"pong", 0);
        drop(s);
        let n2 = c.read_some(&mut b, 3000);
        clear_errno();
        let (wc, ew) = (c.send(b"x", MSG_NOSIGNAL), errno());
        if !ok { return Err(format!("send/shutdown(SHUT_WR) on the client: {e_ok}")); }
        if !srv_ok { return Err(format!("server read {n1} bytes before EOF (want \"ping\" then EOF)")); }
        if w != 4 || n2 != 4 || &b[..4] != b"pong" { return Err(format!("reply after SHUT_WR: sent {w}, client read {n2}")); }
        if wc >= 0 || ew != libc::EPIPE { return Err(format!("send after SHUT_WR = {wc} errno {} (want EPIPE)", strerror(ew))); }
        if rl != 0 || el != libc::EINVAL { return Err(format!("shutdown(listener) = {rl}, accept then: {} (want 0, EINVAL)", strerror(el))); }
        if ru == 0 || eu != libc::ENOTCONN { return Err(format!("shutdown(unconnected) = {ru} errno {} (want ENOTCONN)", strerror(eu))); }
        println!("{N}: half-close both ways, a listener stops, ENOTCONN on unconnected");
        Ok(())
    }
    verdict(N, run());
}

/// What else runs in the process that is killed (like the tokio workers of `sshd -R`).
#[derive(Clone, Copy, PartialEq)]
enum Other { None, Sleeper, Epoller }

fn forever() -> ! { loop { std::thread::sleep(std::time::Duration::from_secs(1000)) } }

/// A process killed while it holds the last copy of an accepted socket must close it: the peer reads EOF.
fn kill_closes_one(n: &str, other: Other, sig: c_int) {
    let (l, c, s) = match pair_on("127.0.0.1") { Ok(x) => x, Err(e) => return fail(n, e) };
    let mut rp = [0; 2];
    if unsafe { libc::pipe(rp.as_mut_ptr()) } < 0 { return fail(n, "pipe"); }
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        drop(c);
        drop(l);
        unsafe { libc::close(rp[0]); }
        match other {
            Other::None => {}
            Other::Sleeper => { std::thread::spawn(|| forever()); }
            Other::Epoller => {
                let ep = unsafe { libc::epoll_create1(0) };
                let mut e = libc::epoll_event { events: (libc::EPOLLIN | libc::EPOLLOUT | libc::EPOLLET) as u32, u64: s.fd() as u64 };
                unsafe { libc::epoll_ctl(ep, libc::EPOLL_CTL_ADD, s.fd(), &mut e); }
                std::thread::spawn(move || loop {
                    let mut ev = [libc::epoll_event { events: 0, u64: 0 }; 4];
                    unsafe { libc::epoll_wait(ep, ev.as_mut_ptr(), 4, -1); }
                });
            }
        }
        unsafe { libc::write(rp[1], b"r".as_ptr().cast(), 1); }
        forever();
    }
    drop(s);
    let mut b = [0u8; 4];
    unsafe {
        libc::close(rp[1]);
        libc::read(rp[0], b.as_mut_ptr().cast(), 1);
        libc::close(rp[0]);
        sleep_ms(200);
        // kill(-1) after a failed fork would signal everything.
        if pid > 0 { libc::kill(pid, sig); libc::waitpid(pid, std::ptr::null_mut(), 0); }
    }
    if pid < 0 { return fail(n, "fork"); }
    let pr = c.poll(POLLIN, 5000).0;
    let r = if pr > 0 { c.recv(&mut b[..1], MSG_DONTWAIT) } else { -2 };
    if r == 0 { println!("{n}: peer read EOF after the holder was killed"); pass(n); }
    else { fail(n, format!("no EOF within 5 s of killing the process holding the accepted socket (poll={pr} recv={r})")); }
}

pub fn kill_closes() {
    kill_closes_one("tcp_kill_closes", Other::None, libc::SIGKILL);
    kill_closes_one("tcp_kill_closes_mt", Other::Sleeper, libc::SIGKILL);
    kill_closes_one("tcp_segv_closes_mt", Other::Sleeper, libc::SIGSEGV);
    kill_closes_one("tcp_kill_closes_epoll", Other::Epoller, libc::SIGKILL);
    kill_closes_one("tcp_segv_closes_epoll", Other::Epoller, libc::SIGSEGV);
}

/// Linux owns all of 127.0.0.0/8 on lo: TCP and UDP to 127.0.0.3/.5 work.
pub fn lo_slash8() {
    const N: &str = "lo_slash8";
    fn run() -> Result<(), String> {
        let l = listen_on("127.0.0.3").map_err(|e| format!("tcp listener on 127.0.0.3: {e}"))?;
        let c = tcp_connect("127.0.0.3", l.local_port(), 3000).map_err(|e| format!("tcp connect 127.0.0.3: {e}"))?;
        l.poll(POLLIN, 2000);
        let mut b = [0u8; 8];
        let n = match l.accept() { Ok(s) if c.send(b"hi", 0) == 2 => s.read_some(&mut b[..2], 3000), _ => -1 };
        if n != 2 { return Err(format!("tcp 127.0.0.3: accept/echo n={n}")); }

        let u = Sock::udp().map_err(|e| format!("udp bind 127.0.0.5: {}", strerror(e)))?;
        if u.bind(&sin4("127.0.0.5", 0)) < 0 { return Err(format!("udp bind 127.0.0.5: {}", last())); }
        let t = Sock::udp().map_err(|e| format!("udp sendto 127.0.0.5: {}", strerror(e)))?;
        if t.sendto(b"dg", &sin4("127.0.0.5", u.local_port())) != 2 { return Err(format!("udp sendto 127.0.0.5: {}", last())); }
        u.poll(POLLIN, 2000);
        let un = u.recv(&mut b, MSG_DONTWAIT);
        if un != 2 { return Err(format!("udp 127.0.0.5: recv {un} ({})", last())); }
        println!("{N}: tcp 127.0.0.3 and udp 127.0.0.5 work");
        Ok(())
    }
    verdict(N, run());
}

// ── TCP options ──────────────────────────────────────────────────────────────

/// Blocking connect of `c` to listener `l`, then accept.
pub fn lo_connect_accept(l: &Sock, c: &Sock) -> Option<Sock> {
    if c.connect(&sin4("127.0.0.1", l.local_port())) < 0 || l.poll(POLLIN, 3000).0 <= 0 { return None; }
    l.accept().ok()
}

/// setsockopt of the TCP level's `opt` on `s` fails with `want_set` and getsockopt with EOPNOTSUPP (an AF_INET or
/// AF_UNIX socket, as Linux 7.3).
fn both_fail(s: &Sock, opt: c_int, want_set: c_int, what: &str) -> Result<(), String> {
    clear_errno();
    let (rs, es) = (s.seti(IPPROTO_TCP, opt, 1), errno());
    clear_errno();
    let (rg, eg) = (s.geti(IPPROTO_TCP, opt).0, errno());
    if rs < 0 && es == want_set && rg < 0 && eg == libc::EOPNOTSUPP { return Ok(()); }
    Err(format!("{what}: set {rs} ({}), get {rg} ({}); want -1 ({}), -1 ({})", strerror(es), strerror(eg), strerror(want_set),
                strerror(libc::EOPNOTSUPP)))
}

/// Fail the case with the message unless the condition holds.
macro_rules! check { ($c:expr, $($m:tt)*) => { if !$c { return Err(format!($($m)*)); } } }
/// Option `$o` of `$s` reads `$want`; the message gets the value read.
macro_rules! reads { ($s:expr, $l:expr, $o:expr, $want:expr, $m:literal) => { let (r, v) = $s.geti($l, $o); check!(r == 0 && v == $want, $m, v) } }

pub fn nodelay() {
    const N: &str = "tcp_nodelay";
    fn run() -> Result<(), String> {
        let l = Sock::tcp().map_err(|e| format!("listener: {}", strerror(e)))?;
        l.seti(IPPROTO_TCP, TCP_NODELAY, 1);
        l.seti(SOL_SOCKET, SO_KEEPALIVE, 1);
        check!(l.bind(&sin4("127.0.0.1", 0)) == 0 && l.listen(4) == 0, "listener: {}", last());
        reads!(l, IPPROTO_TCP, TCP_NODELAY, 1, "listener NODELAY reads {} after set (want 1)");
        reads!(l, SOL_SOCKET, SO_KEEPALIVE, 1, "listener SO_KEEPALIVE reads {} after set (want 1)");

        let c = Sock::tcp().map_err(strerror)?;
        reads!(c, IPPROTO_TCP, TCP_NODELAY, 0, "fresh socket NODELAY {} (want 0, Nagle on)");
        check!(c.seti(IPPROTO_TCP, TCP_NODELAY, 1) == 0, "set NODELAY before connect: {}", last());
        reads!(c, IPPROTO_TCP, TCP_NODELAY, 1, "NODELAY before connect reads {} (want 1)");
        let Some(s) = lo_connect_accept(&l, &c) else { return Err(format!("connect/accept: {}", last())) };
        reads!(c, IPPROTO_TCP, TCP_NODELAY, 1, "NODELAY after connect reads {} (want 1)");
        reads!(c, SOL_SOCKET, SO_KEEPALIVE, 0, "client SO_KEEPALIVE {} (never set, want 0)");
        reads!(s, IPPROTO_TCP, TCP_NODELAY, 1, "accepted socket NODELAY {} (want 1, inherited)");
        reads!(s, SOL_SOCKET, SO_KEEPALIVE, 1, "accepted socket SO_KEEPALIVE {} (want 1, inherited)");
        s.seti(IPPROTO_TCP, TCP_NODELAY, 0);
        reads!(s, IPPROTO_TCP, TCP_NODELAY, 0, "connected socket NODELAY reads {} after clearing (want 0)");
        s.seti(IPPROTO_TCP, TCP_NODELAY, 7);
        reads!(s, IPPROTO_TCP, TCP_NODELAY, 1, "NODELAY set to 7 reads {} (want 1)");
        let mut b = [0u8; 2];
        check!(c.send(b"nd", 0) == 2 && s.read_some(&mut b, 3000) == 2 && &b == b"nd", "data does not flow after the option changes");
        clear_errno();
        check!(c.seti_len(IPPROTO_TCP, TCP_NODELAY, 1, 2) < 0 && errno() == libc::EINVAL, "NODELAY with optlen 2 is not EINVAL ({})", last());

        both_fail(&Sock::udp().map_err(strerror)?, TCP_NODELAY, libc::ENOPROTOOPT, "UDP")?;
        both_fail(&unix_sock()?, TCP_NODELAY, libc::EOPNOTSUPP, "AF_UNIX")?;
        println!("{N}: set/get before and after connect, inherited on accept, the errors of Linux off TCP");
        Ok(())
    }
    verdict(N, run());
}

fn unix_sock() -> Result<Sock, String> { Sock::new(libc::AF_UNIX, libc::SOCK_STREAM, 0).map_err(strerror) }

/// Average microseconds of `rounds` write(1) write(1) / read-2-reply-1 / read(1) exchanges with the client's
/// TCP_NODELAY = `nodelay`; -1 on error.
fn pingpong_us(nodelay: c_int, rounds: i64) -> i64 {
    let (Ok(l), Ok(c)) = (listen_on("127.0.0.1"), Sock::tcp()) else { return -1 };
    c.seti(IPPROTO_TCP, TCP_NODELAY, nodelay);
    let Some(s) = lo_connect_accept(&l, &c) else { return -1 };
    let mut b = [0u8; 2];
    let t0 = Instant::now();
    for _ in 0..rounds {
        if c.send(b"a", 0) != 1 || c.send(b"b", 0) != 1 || s.read_some(&mut b, 3000) != 2
            || s.send(b"r", 0) != 1 || c.read_some(&mut b[..1], 3000) != 1 { return -1; }
    }
    t0.elapsed().as_micros() as i64 / rounds
}

/// Packets the NIC sent while a TCP connection to dns:53 with TCP_NODELAY = `nodelay` wrote a 2-byte DNS length prefix
/// and then 40 single bytes 2 ms apart (the server keeps waiting for the rest of the "message"). Nagle keeps one small
/// segment in flight; NODELAY sends whatever is buffered at every transmit opportunity. -1 on error.
fn small_write_packets(dns: &str, ifn: &str, nodelay: c_int) -> i64 {
    let Ok(s) = tcp_connect(dns, 53, 5000) else { return -1 };
    s.seti(IPPROTO_TCP, TCP_NODELAY, nodelay);
    sleep_ms(100);
    let tx0 = dev_tx_packets(ifn);
    // The server may close the connection at any time: an error then, no SIGPIPE.
    if s.send(b"\x04\x00", libc::MSG_NOSIGNAL) != 2 { return -1; }
    for _ in 0..40 { if s.send(b"x", libc::MSG_NOSIGNAL) != 1 { return -1; } sleep_ms(2); }
    sleep_ms(200);
    tx0.map_or(-1, |t| dev_tx_packets(ifn).unwrap_or(-1) - t)
}

/// Informational: what TCP_NODELAY changes here. Over 127.0.0.1 every exchange is quantised by the net daemon's 10 ms
/// poll, so a write-write-read round costs the same with and without Nagle; over the NIC the segment count of a
/// small-write burst shows the option reaching the wire.
pub fn nodelay_latency(dns: &str, ifn: &str) {
    const N: &str = "tcp_nodelay_latency";
    pingpong_us(1, 4); // warm up
    let (nagle, nd) = (pingpong_us(0, 20), pingpong_us(1, 20));
    let (pn, pd) = (small_write_packets(dns, ifn, 0), small_write_packets(dns, ifn, 1));
    println!("{N}: 127.0.0.1 write-write-read: Nagle {nagle} us/round, NODELAY {nd} us/round; \
              {dns}:53 2+40 small writes: Nagle {pn} packets, NODELAY {pd} packets");
    skip(N, "(informational)");
}

fn set_keepalive(s: &Sock, idle: c_int, intvl: c_int, cnt: c_int) -> bool {
    s.seti(SOL_SOCKET, SO_KEEPALIVE, 1) == 0 && s.seti(IPPROTO_TCP, TCP_KEEPIDLE, idle) == 0
        && s.seti(IPPROTO_TCP, TCP_KEEPINTVL, intvl) == 0 && s.seti(IPPROTO_TCP, TCP_KEEPCNT, cnt) == 0
}

pub fn keepalive() {
    const N: &str = "tcp_keepalive";
    fn run() -> Result<(), String> {
        let t = Sock::tcp().map_err(strerror)?;
        let four = || [t.geti(SOL_SOCKET, SO_KEEPALIVE).1, t.geti(IPPROTO_TCP, TCP_KEEPIDLE).1,
                       t.geti(IPPROTO_TCP, TCP_KEEPINTVL).1, t.geti(IPPROTO_TCP, TCP_KEEPCNT).1];
        let [a, b, c, d] = four();
        check!([a, b, c, d] == [0, 7200, 75, 9], "defaults keepalive/idle/intvl/cnt = {a}/{b}/{c}/{d} (want 0/7200/75/9)");
        check!(set_keepalive(&t, 30, 10, 4), "set keepalive options: {}", last());
        let [a, b, c, d] = four();
        check!([a, b, c, d] == [1, 30, 10, 4], "read back keepalive/idle/intvl/cnt = {a}/{b}/{c}/{d} (want 1/30/10/4)");
        clear_errno();
        check!(t.seti(IPPROTO_TCP, TCP_KEEPIDLE, 0) < 0 && errno() == libc::EINVAL, "KEEPIDLE 0 not EINVAL ({})", last());
        clear_errno();
        check!(t.seti(IPPROTO_TCP, TCP_KEEPCNT, 128) < 0 && errno() == libc::EINVAL, "KEEPCNT 128 not EINVAL ({})", last());
        reads!(t, IPPROTO_TCP, TCP_KEEPIDLE, 30, "KEEPIDLE {} after a rejected set (want 30)");
        t.seti(SOL_SOCKET, SO_KEEPALIVE, 0);
        reads!(t, SOL_SOCKET, SO_KEEPALIVE, 0, "SO_KEEPALIVE reads {} after clearing (want 0)");

        // SO_KEEPALIVE is a SOL_SOCKET flag: any socket takes it.
        let u = Sock::udp().map_err(strerror)?;
        u.seti(SOL_SOCKET, SO_KEEPALIVE, 1);
        reads!(u, SOL_SOCKET, SO_KEEPALIVE, 1, "UDP SO_KEEPALIVE reads {} (want 1)");
        both_fail(&u, TCP_KEEPIDLE, libc::ENOPROTOOPT, "UDP KEEPIDLE")?;
        let x = unix_sock()?;
        x.seti(SOL_SOCKET, SO_KEEPALIVE, 1);
        reads!(x, SOL_SOCKET, SO_KEEPALIVE, 1, "AF_UNIX SO_KEEPALIVE reads {} (want 1)");

        // An idle connection whose keepalive deadline (idle + intvl * cnt = 3 s) passes twice over: the probes must be
        // answered and must reset it.
        let l = listen_on("127.0.0.1").map_err(|e| format!("keepalive connection: {e}"))?;
        let c = Sock::tcp().map_err(strerror)?;
        set_keepalive(&c, 1, 1, 2);
        let Some(s) = lo_connect_accept(&l, &c) else { return Err(format!("keepalive connection: {}", last())) };
        let mut b = [0u8; 2];
        check!(c.send(b"hi", 0) == 2 && s.read_some(&mut b, 3000) == 2, "first exchange failed");
        sleep_ms(6000);
        let rev = c.poll(POLLIN | libc::POLLOUT, 0).1;
        let so = c.geti(SOL_SOCKET, libc::SO_ERROR).1;
        check!(rev & (libc::POLLHUP | libc::POLLERR) == 0 && so == 0, "idle keepalive connection died (revents {rev:#x}, SO_ERROR {})", strerror(so));
        check!(c.send(b"a", MSG_NOSIGNAL) == 1 && s.read_some(&mut b[..1], 3000) == 1
               && s.send(b"b", MSG_NOSIGNAL) == 1 && c.read_some(&mut b[..1], 3000) == 1,
               "no data both ways after 6 s idle with keepalive (connection timed out)");
        println!("{N}: defaults, round trip, EINVAL, UDP/AF_UNIX, idle 6 s with 3 s deadline alive");
        Ok(())
    }
    verdict(N, run());
}

/// Packets the NIC sent while a connection to dns:53 sat idle for 4 s, with or without keepalive (idle=1 intvl=1 cnt=5).
/// -1 on error.
fn idle_packets(dns: &str, ifn: &str, ka: bool) -> i64 {
    let Ok(s) = tcp_connect(dns, 53, 5000) else { return -1 };
    s.send(b"\x00\x40", 0); // half a DNS message: the server waits
    sleep_ms(300);
    if ka { set_keepalive(&s, 1, 1, 5); }
    let tx0 = dev_tx_packets(ifn);
    sleep_ms(4000);
    tx0.map_or(-1, |t| dev_tx_packets(ifn).unwrap_or(-1) - t)
}

/// SO_KEEPALIVE on a connected socket puts probes on the wire: an idle connection to the DNS server with a 1 s keepalive
/// sends several packets in 4 s, one without keepalive sends (next to) none.
pub fn keepalive_probes(dns: &str, ifn: &str) {
    const N: &str = "tcp_keepalive_probes";
    let (ctl, ka) = (idle_packets(dns, ifn, false), idle_packets(dns, ifn, true));
    if ctl < 0 || ka < 0 { return fail(N, format!("{dns}:53 connection or /proc/net/dev {ifn} failed ({ctl}, {ka})")); }
    println!("{N}: idle 4 s on {dns}:53: {ctl} packets without keepalive, {ka} with a 1 s keepalive");
    if ka >= 3 && ka >= ctl + 3 { pass(N) } else { fail(N, format!("keepalive sent {ka} packets in 4 s idle (control {ctl}); want >= 3 more")) }
}
