//! TCP against a peer made by hand: its segments go through a tun link in a network namespace of the test's own, so that it can
//! invent senders, bring wrong numbers back, or fall silent.

use std::time::Instant;

use crate::small::{apart, ifreq};
use crate::sys::{euid, last, ms_since, sin4, skip, strerror, verdict, Sock};

macro_rules! check { ($c:expr, $($a:tt)*) => { if !$c { return Err(format!($($a)*)); } } }

const HOST: [u8; 4] = [192, 0, 2, 1];
const PEER: [u8; 4] = [192, 0, 2, 2];
const FIN: u8 = 1;
const SYN: u8 = 2;
const RST: u8 = 4;
const ACK: u8 = 16;
/// A SYN's options: segment size 1000, window scale 7, SACK.
const OPTS: [u8; 12] = [2, 4, 3, 232, 1, 3, 3, 7, 4, 2, 1, 1];

fn sum(parts: &[&[u8]]) -> [u8; 2] {
    let b: Vec<u8> = parts.concat();
    let mut s: u32 = b.chunks(2).map(|w| u16::from_be_bytes([w[0], *w.get(1).unwrap_or(&0)]) as u32).sum();
    while s > 0xffff { s = (s & 0xffff) + (s >> 16); }
    (!(s as u16)).to_be_bytes()
}

/// A segment the stack sent.
struct Seg { seq: u32, ack: u32, flags: u8, options: Vec<u8>, data: Vec<u8> }

/// A tun link and our address on it.
pub struct Wire(Sock, [u8; 4]);

impl Wire {
    /// The link "ntwire" with address 192.0.2.1 in a new network namespace.
    pub fn new() -> Result<Wire, String> {
        check!(unsafe { libc::unshare(libc::CLONE_NEWNET) } == 0, "unshare: {}", last());
        Wire::link("ntwire", HOST)
    }

    /// Another link in this namespace, with `host` of 192.0.2.0/24.
    pub fn link(name: &str, host: [u8; 4]) -> Result<Wire, String> {
        let t = unsafe { libc::open(c"/dev/net/tun".as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
        check!(t >= 0, "/dev/net/tun: {}", last());
        let w = Wire(Sock::from_raw(t), host);
        ifreq(t, 0x4004_54ca, name, &0x1001u16.to_ne_bytes())?; // TUNSETIFF, IFF_TUN | IFF_NO_PI
        let s = Sock::udp().map_err(strerror)?;
        ifreq(s.fd(), 0x8916, name, &[2, 0, 0, 0, host[0], host[1], host[2], host[3]])?; // SIOCSIFADDR
        ifreq(s.fd(), 0x891c, name, &[2, 0, 0, 0, 255, 255, 255, 0])?; // SIOCSIFNETMASK
        ifreq(s.fd(), 0x8914, name, &(libc::IFF_UP as u16).to_ne_bytes())?; // SIOCSIFFLAGS
        Ok(w)
    }

    /// A segment from the peer's port `from` to port `to`.
    fn send(&self, (from, to): (u16, u16), seq: u32, ack: u32, flags: u8, window: u16, data: &[u8]) -> Result<(), String> {
        let options: &[u8] = if flags & SYN != 0 { &OPTS } else { &[] };
        let mut h = Vec::with_capacity(32);
        h.extend(from.to_be_bytes());
        h.extend(to.to_be_bytes());
        h.extend(seq.to_be_bytes());
        h.extend(ack.to_be_bytes());
        h.extend([((5 + options.len() / 4) << 4) as u8, flags]);
        h.extend(window.to_be_bytes());
        h.extend([0; 4]);
        h.extend(options);
        let len = (h.len() + data.len()) as u16;
        let c = sum(&[&PEER, &self.1, &[0, 6], &len.to_be_bytes(), &h, data]);
        h[16..18].copy_from_slice(&c);
        self.put(6, self.1, h, data)
    }

    /// A UDP datagram from the peer's port `from` to `to`:`port`.
    pub fn datagram(&self, from: u16, to: [u8; 4], port: u16, data: &[u8]) -> Result<(), String> {
        let len = (8 + data.len()) as u16;
        let mut h: Vec<u8> = [from, port, len, 0].iter().flat_map(|v| v.to_be_bytes()).collect();
        let c = sum(&[&PEER, &to, &[0, 17], &len.to_be_bytes(), &h, data]);
        h[6..8].copy_from_slice(&c);
        self.put(17, to, h, data)
    }

    /// A packet of the peer.
    fn put(&self, protocol: u8, to: [u8; 4], h: Vec<u8>, data: &[u8]) -> Result<(), String> {
        let mut p = vec![0x45, 0, 0, 0, 0, 1, 0, 0, 64, protocol, 0, 0];
        p[2..4].copy_from_slice(&((20 + h.len() + data.len()) as u16).to_be_bytes());
        p.extend(PEER);
        p.extend(to);
        let c = sum(&[&p]);
        p[10..12].copy_from_slice(&c);
        p.extend(h);
        p.extend(data);
        let n = unsafe { libc::write(self.0.fd(), p.as_ptr().cast(), p.len()) };
        check!(n == p.len() as isize, "write to the link: {n}, {}", last());
        Ok(())
    }

    /// The next segment to the peer's port `port`; None after `ms`.
    fn next(&self, port: u16, ms: i64) -> Option<Seg> {
        let t0 = Instant::now();
        let mut b = [0u8; 2048];
        loop {
            let left = ms - ms_since(t0);
            if left <= 0 { return None; }
            if self.0.poll(libc::POLLIN, left as i32).0 <= 0 { continue; }
            let n = unsafe { libc::read(self.0.fd(), b.as_mut_ptr().cast(), b.len()) };
            if n < 40 || b[0] != 0x45 || b[9] != 6 { continue; }
            let q = &b[20..n as usize];
            let word = |o: usize| u32::from_be_bytes([q[o], q[o + 1], q[o + 2], q[o + 3]]);
            let off = ((q[12] >> 4) as usize * 4).clamp(20, q.len());
            if q[2..4] != port.to_be_bytes() { continue; }
            return Some(Seg { seq: word(4), ack: word(8), flags: q[13], options: q[20..off].to_vec(), data: q[off..].to_vec() });
        }
    }

    /// The packets of `protocol` that leave until `ms` are over, from their IP header on.
    pub fn packets(&self, protocol: u8, ms: i64) -> Vec<Vec<u8>> {
        let (t0, mut all) = (Instant::now(), Vec::new());
        let mut b = [0u8; 2048];
        loop {
            let left = ms - ms_since(t0);
            if left <= 0 { return all; }
            if self.0.poll(libc::POLLIN, left as i32).0 <= 0 { continue; }
            let n = unsafe { libc::read(self.0.fd(), b.as_mut_ptr().cast(), b.len()) };
            if n >= 28 && b[0] == 0x45 && b[9] == protocol { all.push(b[..n as usize].to_vec()); }
        }
    }

    /// A SYN from port `from`; the SYN-ACK.
    fn syn(&self, from: u16, to: u16) -> Result<Seg, String> {
        self.send((from, to), 1000, 0, SYN, 8192, &[])?;
        let s = self.next(from, 3000).ok_or_else(|| format!("no answer to the SYN from port {from}"))?;
        check!(s.flags & (SYN | RST | ACK) == SYN | ACK && s.ack == 1001, "SYN from port {from}: flags {:#x}, ack {}", s.flags, s.ack);
        Ok(s)
    }
}

/// /proc/sys/net/ipv4/`name` of this namespace.
fn set(name: &str, v: u32) -> Result<(), String> {
    use std::io::Write;
    let p = format!("/proc/sys/net/ipv4/{name}");
    let r = std::fs::OpenOptions::new().write(true).open(&p).and_then(|mut f| f.write_all(format!("{v}\n").as_bytes()));
    r.map_err(|e| format!("{p} = {v}: {e}"))
}

fn listener(backlog: i32) -> Result<(Sock, u16), String> {
    let l = Sock::tcp().map_err(strerror)?;
    check!(l.bind(&sin4("192.0.2.1", 0)) == 0 && l.listen(backlog) == 0, "listener: {}", last());
    let port = l.local_port();
    Ok((l, port))
}

fn accept(l: &Sock) -> Result<Sock, String> {
    check!(l.poll(libc::POLLIN, 3000).0 == 1, "no connection to accept");
    l.accept().map_err(|e| format!("accept: {}", strerror(e)))
}

/// Whether the SYN-ACK is a cookie: it has no room for the window scale.
fn is_cookie(s: &Seg) -> bool {
    let mut o = &s.options[..];
    while let [kind, rest @ ..] = o {
        match (kind, rest) {
            (0, _) => break,
            (1, _) => o = rest,
            (3, _) => return false,
            (_, [n, ..]) if *n >= 2 && o.len() >= *n as usize => o = &o[*n as usize..],
            _ => break,
        }
    }
    true
}

fn cookies() -> Result<(), String> {
    let w = Wire::new()?;
    // A cookie for every SYN; the listener may take the first ones before it knows.
    set("tcp_syncookies", 2)?;
    let (l, port) = listener(16)?;
    let mut got = None;
    for from in 4000..4020 {
        let s = w.syn(from, port)?;
        if is_cookie(&s) { got = Some((from, s)); break; }
        crate::sys::sleep_ms(20);
    }
    let (from, s) = got.ok_or("with tcp_syncookies 2 no SYN got a cookie")?;
    // A number that is no cookie opens nothing.
    let wrong = s.seq.wrapping_add(1 + 12345);
    w.send((from, port), 1001, wrong, ACK, 8192, &[])?;
    let r = w.next(from, 3000).ok_or("no answer to a wrong cookie")?;
    check!(r.flags & RST != 0 && r.seq == wrong, "a wrong cookie: flags {:#x}, seq {}", r.flags, r.seq);
    check!(l.poll(libc::POLLIN, 0).0 == 0, "a wrong cookie made a connection");
    // The right one does, and the connection works.
    let next = s.seq.wrapping_add(1);
    w.send((from, port), 1001, next, ACK, 8192, &[])?;
    let c = accept(&l).map_err(|e| format!("after the cookie: {e}"))?;
    check!(c.peer().map(|a| u16::from_be(a.sin_port)) == Some(from), "accepted another peer");
    w.send((from, port), 1001, next, ACK, 8192, b"hello")?;
    let mut b = [0u8; 5];
    check!(c.read_some(&mut b, 3000) == 5 && &b == b"hello", "the peer's data: {b:?}");
    check!(c.send(b"world", 0) == 5, "send: {}", last());
    let t0 = Instant::now();
    loop {
        let r = w.next(from, 3000 - ms_since(t0)).ok_or("the data didn't leave")?;
        if r.data.is_empty() { continue; }
        check!(r.data == b"world" && r.seq == next && r.ack == 1006, "sent {:?}, seq {}, ack {}", r.data, r.seq, r.ack);
        break;
    }

    // SYNs of senders that never go on: one that does still gets through.
    set("tcp_syncookies", 1)?;
    let (l, port) = listener(16)?;
    for from in 5000..5070 { w.syn(from, port)?; }
    let s = w.syn(6000, port)?;
    check!(is_cookie(&s), "after 70 handshakes without an end a SYN is still kept");
    w.send((6000, port), 1001, s.seq.wrapping_add(1), ACK, 8192, &[])?;
    let c = accept(&l).map_err(|e| format!("behind 70 others: {e}"))?;
    check!(c.peer().map(|a| u16::from_be(a.sin_port)) == Some(6000), "accepted another peer");
    Ok(())
}

/// SYN cookies: a wrong one opens nothing, a right one a connection that works, also behind 70 unfinished handshakes.
pub fn syn_cookies() {
    if euid() != 0 { return skip("tcp_syn_cookies", "needs root"); }
    verdict("tcp_syn_cookies", apart("tcp_syn_cookies", cookies));
}

/// Waits until `s` reports an end and checks it: every event of a dead connection, ETIMEDOUT once, after `ms`.
fn times_out(what: &str, s: &Sock, t0: Instant, ms: std::ops::Range<i64>) -> Result<(), String> {
    let r = s.poll(libc::POLLIN, 20_000).0;
    let took = ms_since(t0);
    check!(r == 1, "{what}: still open after {took} ms");
    let ev = s.poll(libc::POLLIN | libc::POLLOUT, 0).1;
    let all = libc::POLLIN | libc::POLLOUT | libc::POLLERR | libc::POLLHUP;
    check!(ev & all == all, "{what}: events {ev:#x}, not {all:#x}");
    let e = [0; 2].map(|_: i32| s.geti(libc::SOL_SOCKET, libc::SO_ERROR).1);
    check!(e == [libc::ETIMEDOUT, 0], "{what}: SO_ERROR {e:?}, not ETIMEDOUT once");
    check!(ms.contains(&took), "{what}: ended after {took} ms, not {ms:?}");
    Ok(())
}

fn limits() -> Result<(), String> {
    let w = Wire::new()?;
    for (name, def, bad) in [("tcp_syn_retries", "6\n", &[0, 128][..]), ("tcp_retries2", "15\n", &[256][..])] {
        let p = format!("/proc/sys/net/ipv4/{name}");
        let read = || std::fs::read_to_string(&p).map_err(|e| format!("{p}: {e}"));
        let v = read()?;
        check!(v == def, "{name} is {v:?} in a new namespace");
        for &v in bad { check!(set(name, v).is_err(), "{name} takes {v}"); }
        set(name, 3)?;
        let v = read()?;
        check!(v == "3\n", "{name} reads back {v:?}");
    }
    // Two SYNs, 1 s and 2 s without an answer.
    set("tcp_syn_retries", 1)?;
    set("tcp_syncookies", 0)?;
    let nobody = sin4("192.0.2.9", 80);
    let s = Sock::new(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_NONBLOCK, 0).map_err(strerror)?;
    let t0 = Instant::now();
    check!(s.connect(&nobody) < 0 && crate::sys::errno() == libc::EINPROGRESS, "non-blocking connect: {}", last());
    times_out("non-blocking connect", &s, t0, 1500..8000)?;
    let s = Sock::tcp().map_err(strerror)?;
    let t0 = Instant::now();
    let r = (s.connect(&nobody), crate::sys::errno());
    check!(r == (-1, libc::ETIMEDOUT) && (1500..8000).contains(&ms_since(t0)), "connect: {r:?} after {} ms", ms_since(t0));

    // Three retransmissions, 3 s after the first one.
    let (l, port) = listener(16)?;
    let open = |from: u16, window: u16| -> Result<(Sock, u32), String> {
        let next = w.syn(from, port)?.seq.wrapping_add(1);
        w.send((from, port), 1001, next, ACK, window, &[])?;
        Ok((accept(&l)?, next))
    };
    let (s, _) = open(7000, 8192)?;
    let t0 = Instant::now();
    check!(s.send(b"x", 0) == 1, "send: {}", last());
    times_out("data without an acknowledgement", &s, t0, 2000..15_000)?;

    // A closed window: a peer that answers the probes keeps the connection, one that stops doesn't.
    let (s, next) = open(7001, 0)?;
    check!(s.send(b"x", 0) == 1, "send: {}", last());
    let (t0, mut probes) = (Instant::now(), 0);
    while ms_since(t0) < 4000 {
        let Some(q) = w.next(7001, 200) else { continue };
        check!(q.seq != next || q.data.is_empty(), "data sent into a closed window");
        probes += 1;
        w.send((7001, port), 1001, next, ACK, 0, &[])?;
    }
    check!(probes >= 2 && s.poll(libc::POLLIN, 0).0 == 0, "a closed window: {probes} probes in 4 s, events {:#x}", s.poll(0, 0).1);
    times_out("a closed window", &s, Instant::now(), 0..15_000)
}

/// tcp_syn_retries and tcp_retries2: a peer that doesn't answer ends the attempt or the connection with ETIMEDOUT.
pub fn retry_limits() {
    if euid() != 0 { return skip("tcp_retry_limits", "needs root"); }
    verdict("tcp_retry_limits", apart("tcp_retry_limits", limits));
}

/// A connection from port `from` of the peer to listener `l`, and the number of its first octet to come.
fn open(w: &Wire, l: &Sock, port: u16, from: u16) -> Result<(Sock, u32), String> {
    let next = w.syn(from, port)?.seq.wrapping_add(1);
    w.send((from, port), 1001, next, ACK, 8192, &[])?;
    Ok((accept(l)?, next))
}

/// The peer has closed its direction and says twice that only the first three of "abcdef" arrived.
fn tail() -> Result<(), String> {
    let w = Wire::new()?;
    let (l, port) = listener(16)?;
    for (from, closed) in [(7100, false), (7101, true)] {
        let what = if closed { "with our side closed too" } else { "with our side open" };
        let (s, first) = open(&w, &l, port, from)?;
        check!(s.send(b"abcdef", 0) == 6, "send: {}", last());
        let t0 = Instant::now();
        while w.next(from, 3000 - ms_since(t0)).ok_or("the data didn't leave")?.data != b"abcdef" {}
        let have = first.wrapping_add(3);
        w.send((from, port), 1001, have, FIN | ACK, 8192, &[])?;
        check!(s.poll(libc::POLLIN, 3000).0 == 1 && s.recv(&mut [0; 1], 0) == 0, "{what}: no end of the peer's data: {}", last());
        if closed { check!(s.shutdown(libc::SHUT_WR) == 0, "shutdown: {}", last()); }
        w.send((from, port), 1002, have, ACK, 8192, &[])?;
        // The rest comes again, with our FIN when there is one (in the same segment or behind it).
        let (t0, mut data, mut fin) = (Instant::now(), false, !closed);
        while !(data && fin) {
            let q = w.next(from, 10_000 - ms_since(t0)).ok_or_else(|| format!("{what}: what was lost isn't sent again (data {data}, FIN {fin})"))?;
            data |= q.seq == have && q.data == b"def";
            fin |= data && q.flags & FIN != 0 && q.seq.wrapping_add(q.data.len() as u32) == first.wrapping_add(6);
        }
        // Now it arrives, and nothing comes a third time.
        w.send((from, port), 1002, first.wrapping_add(6 + closed as u32), ACK, 8192, &[])?;
        while w.next(from, 100).is_some() {}
        check!(w.next(from, 2500).is_none(), "{what}: still sending after everything arrived");
        check!(s.geti(libc::SOL_SOCKET, libc::SO_ERROR).1 == 0, "{what}: the connection has an error");
    }
    Ok(())
}

/// Data (and a FIN) lost after the peer has closed its direction is sent again.
pub fn lost_tail() {
    if euid() != 0 { return skip("tcp_lost_tail", "needs root"); }
    verdict("tcp_lost_tail", apart("tcp_lost_tail", tail));
}

const BINDTOIFINDEX: i32 = 62;

/// SO_BINDTODEVICE: 0, or the error.
pub fn to_link(s: &Sock, name: &str) -> i32 {
    let r = unsafe { libc::setsockopt(s.fd(), libc::SOL_SOCKET, libc::SO_BINDTODEVICE, name.as_ptr().cast(), name.len() as u32) };
    if r == 0 { 0 } else { crate::sys::errno() }
}

/// The name of the link `s` is bound to, or the error.
fn link_of(s: &Sock) -> Result<String, i32> {
    let (mut b, mut n) = ([0u8; 16], 16u32);
    let r = unsafe { libc::getsockopt(s.fd(), libc::SOL_SOCKET, libc::SO_BINDTODEVICE, b.as_mut_ptr().cast(), &mut n) };
    if r != 0 { return Err(crate::sys::errno()); }
    Ok(String::from_utf8_lossy(&b[..n as usize]).trim_end_matches('\0').to_string())
}

/// What `s` sends has to leave on link `on` with its address, and nothing on `off`.
fn leaves(what: &str, protocol: u8, on: &Wire, off: &Wire) -> Result<(), String> {
    let p = on.packets(protocol, 400);
    check!(p.len() == 1 && p[0][12..16] == on.1, "{what}: {} packets on its link, source {:?}", p.len(), p.first().map(|p| p[12..16].to_vec()));
    check!(off.packets(protocol, 100).is_empty(), "{what}: a packet on the other link");
    Ok(())
}

fn arrives(s: &Sock, want: &[u8]) -> bool {
    let mut b = [0u8; 64];
    s.poll(libc::POLLIN, 2000).0 == 1 && { let n = s.recv(&mut b, 0); n >= 0 && b[..n as usize].ends_with(want) }
}
fn silent(s: &Sock) -> bool { s.poll(libc::POLLIN, 300).0 == 0 }

fn no_capabilities() -> Result<(), String> {
    let (head, none) = ([0x2008_0522u32, 0], [0u32; 6]);
    check!(unsafe { libc::syscall(libc::SYS_capset, head.as_ptr(), none.as_ptr()) } == 0, "capset: {}", last());
    Ok(())
}

fn devices() -> Result<(), String> {
    // Two links into the same network, so that the routes allow both.
    let a = Wire::new()?;
    let b = Wire::link("ntwirb", [192, 0, 2, 3])?;
    let peer = sin4("192.0.2.2", 9);
    let any = |port: u16| sin4("0.0.0.0", port);
    let udp = || Sock::udp().map_err(strerror);

    let s = udp()?;
    check!(to_link(&s, "nosuchlink") == libc::ENODEV, "a link that isn't there: {}", last());
    check!(link_of(&s) == Ok(String::new()), "not bound: {:?}", link_of(&s));
    for (name, on, off) in [("ntwire", &a, &b), ("ntwirb", &b, &a)] {
        // The name with its NUL and more, as programs pass it.
        let s = udp()?;
        check!(to_link(&s, &format!("{name}\0\0")) == 0, "bind to {name}: {}", last());
        check!(link_of(&s).as_deref() == Ok(name), "{name} reads back as {:?}", link_of(&s));
        let index = unsafe { libc::if_nametoindex(format!("{name}\0").as_ptr().cast()) } as i32;
        check!(s.geti(libc::SOL_SOCKET, BINDTOIFINDEX).1 == index, "{name}: number {:?}, not {index}", s.geti(libc::SOL_SOCKET, BINDTOIFINDEX));
        check!(s.sendto(b"x", &peer) == 1, "send over {name}: {}", last());
        leaves("sendto", 17, on, off)?;
        let s = udp()?;
        check!(s.seti(libc::SOL_SOCKET, BINDTOIFINDEX, index) == 0, "bind to number {index}: {}", last());
        check!(s.connect(&peer) == 0 && s.send(b"x", 0) == 1, "connected send over {name}: {}", last());
        leaves("a connected socket", 17, on, off)?;
        // Bound to the link after it has a port and sent over any of them.
        let s = udp()?;
        check!(s.bind(&any(0)) == 0 && s.sendto(b"x", &peer) == 1, "send: {}", last());
        a.packets(17, 200);
        b.packets(17, 50);
        check!(to_link(&s, name) == 0 && s.sendto(b"x", &peer) == 1, "late bind to {name}: {}", last());
        leaves("a late bind", 17, on, off)?;
        let r = Sock::new(libc::AF_INET, libc::SOCK_RAW, 1).map_err(strerror)?;
        let echo = [8, 0, 0xf7, 0xf2, 0, 9, 0, 4];
        check!(to_link(&r, name) == 0 && r.sendto(&echo, &peer) == 8, "ping over {name}: {}", last());
        leaves("a raw socket", 1, on, off)?;
        let mut hello = b"\0\0\0\0\0\x09\0\x04hey!".to_vec();
        let c = sum(&[&hello]);
        hello[2..4].copy_from_slice(&c);
        off.put(1, off.1, hello.clone(), &[])?;
        check!(silent(&r), "a raw socket hears the other link");
        on.put(1, on.1, hello, &[])?;
        check!(arrives(&r, b"hey!"), "a raw socket doesn't hear its link");
    }

    // One port on each link, and one socket that changes its link while it has the port.
    let two = [("ntwire", &a), ("ntwirb", &b)].map(|(name, _)| udp().and_then(|s| {
        check!(to_link(&s, name) == 0 && s.bind(&any(700)) == 0, "port 700 on {name}: {}", last());
        Ok(s)
    }));
    let [sa, sb] = two;
    let (sa, sb) = (sa?, sb?);
    a.datagram(9, a.1, 700, b"for a")?;
    check!(arrives(&sa, b"for a") && silent(&sb), "port 700 of the first link");
    b.datagram(9, b.1, 700, b"for b")?;
    check!(arrives(&sb, b"for b") && silent(&sa), "port 700 of the second link");
    let s = udp()?;
    check!(s.bind(&any(701)) == 0, "bind: {}", last());
    for (name, to_a, to_b) in [("", true, true), ("ntwirb", false, true), ("ntwire", true, false), ("", true, true)] {
        check!(to_link(&s, name) == 0, "port 701 to {name:?}: {}", last());
        for (w, want) in [(&a, to_a), (&b, to_b)] {
            w.datagram(9, w.1, 701, b"it")?;
            check!(if want { arrives(&s, b"it") } else { silent(&s) }, "bound to {name:?}: port 701 of {:?}", w.1);
        }
    }
    // What is queued when a socket gets its link stays, from whichever link it came.
    let s = udp()?;
    check!(s.bind(&any(702)) == 0, "bind: {}", last());
    a.datagram(9, a.1, 702, b"one")?;
    b.datagram(9, b.1, 702, b"two")?;
    crate::sys::sleep_ms(300);
    check!(to_link(&s, "ntwirb") == 0, "port 702 to ntwirb: {}", last());
    let mut got = [0, 1].map(|_| { let mut d = [0u8; 8]; let n = s.recv(&mut d, libc::MSG_DONTWAIT); d[..n.max(0) as usize].to_vec() });
    got.sort();
    check!(got == [b"one".to_vec(), b"two".to_vec()], "queued before the late bind, read after it: {got:?}");
    check!(silent(&s), "more than the two datagrams");
    // The same for a port that nobody chose: the answer comes over the link of the first datagram, the socket gets the other.
    let s = udp()?;
    a.packets(17, 50);
    b.packets(17, 50);
    check!(s.sendto(b"x", &peer) == 1, "send: {}", last());
    let (used, other) = if a.packets(17, 300).is_empty() { (&b, "ntwire") } else { (&a, "ntwirb") };
    used.datagram(9, used.1, s.local_port(), b"answer")?;
    check!(s.poll(libc::POLLIN, 2000).0 == 1, "no answer");
    check!(to_link(&s, other) == 0, "late bind to {other}: {}", last());
    check!(arrives(&s, b"answer"), "an answer from before the late bind is gone");
    a.packets(1, 50);
    b.packets(1, 50);

    // TCP out.
    for (name, on, off, port) in [("ntwire", &a, &b, 80), ("ntwirb", &b, &a, 81)] {
        let c = Sock::new(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_NONBLOCK, 0).map_err(strerror)?;
        check!(to_link(&c, name) == 0, "bind to {name}: {}", last());
        check!(c.connect(&sin4("192.0.2.2", port)) < 0 && crate::sys::errno() == libc::EINPROGRESS, "connect: {}", last());
        let syn = on.next(port, 2000).ok_or_else(|| format!("no SYN on {name}"))?;
        check!(syn.flags & SYN != 0 && off.next(port, 200).is_none(), "a SYN on the other link");
        on.send((port, c.local_port()), 5000, syn.seq.wrapping_add(1), SYN | ACK, 8192, &[])?;
        check!(c.poll(libc::POLLOUT, 2000).0 == 1 && c.send(b"data", 0) == 4, "{name}: not connected: {}", last());
        while on.next(port, 2000).ok_or("the data didn't leave")?.data != b"data" {}
        check!(off.next(port, 200).is_none(), "data on the other link");
    }
    // TCP in: a listener of every address that is bound to a link, before listen() and after.
    for late in [false, true] {
        let l = Sock::tcp().map_err(strerror)?;
        let port = 710 + late as u16;
        let bind = || to_link(&l, "ntwirb");
        check!(late || bind() == 0, "bind to ntwirb: {}", last());
        check!(l.bind(&any(port)) == 0 && l.listen(8) == 0, "listener: {}", last());
        check!(!late || bind() == 0, "late bind to ntwirb: {}", last());
        a.send((4000, port), 1000, 0, SYN, 8192, &[])?;
        check!(a.next(4000, 400).map_or(true, |q| q.flags & SYN == 0), "a listener answers on the other link (late {late})");
        let (c, _) = open(&b, &l, port, 4001 + late as u16)?;
        check!(link_of(&c).as_deref() == Ok("ntwirb"), "an accepted connection is bound to {:?}", link_of(&c));
    }

    // Anybody binds a socket, but not away from its link.
    let (new, bound) = (udp()?, udp()?);
    check!(to_link(&bound, "ntwirb") == 0, "bind to ntwirb: {}", last());
    no_capabilities()?;
    check!(to_link(&new, "ntwirb") == 0, "bind without capabilities: {}", last());
    for name in ["ntwire", ""] {
        check!(to_link(&bound, name) == libc::EPERM, "to {name:?} without capabilities: {}", last());
    }
    // The link goes.
    drop(b);
    let t0 = Instant::now();
    loop {
        let r = (bound.sendto(b"x", &peer), crate::sys::errno());
        if r == (-1, libc::ENODEV) { break; }
        check!(ms_since(t0) < 3000, "send without the link: {r:?}");
        crate::sys::sleep_ms(50);
    }
    check!(a.packets(17, 200).is_empty(), "a datagram on the other link after its own is gone");
    check!(link_of(&bound) == Err(libc::ENODEV), "the name of a link that is gone: {:?}", link_of(&bound));
    Ok(())
}

/// SO_BINDTODEVICE and SO_BINDTOIFINDEX: with two links into one network a bound socket uses its own, both ways.
pub fn bind_to_link() {
    if euid() != 0 { return skip("bind_to_device", "needs root"); }
    verdict("bind_to_device", apart("bind_to_device", devices));
}
