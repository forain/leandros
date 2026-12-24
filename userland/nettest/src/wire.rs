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

struct Wire(Sock);

impl Wire {
    /// The link "ntwire" with address 192.0.2.1 in a new network namespace.
    fn new() -> Result<Wire, String> {
        check!(unsafe { libc::unshare(libc::CLONE_NEWNET) } == 0, "unshare: {}", last());
        let t = unsafe { libc::open(c"/dev/net/tun".as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
        check!(t >= 0, "/dev/net/tun: {}", last());
        let w = Wire(Sock::from_raw(t));
        ifreq(t, 0x4004_54ca, "ntwire", &0x1001u16.to_ne_bytes())?; // TUNSETIFF, IFF_TUN | IFF_NO_PI
        let s = Sock::udp().map_err(strerror)?;
        ifreq(s.fd(), 0x8916, "ntwire", &[2, 0, 0, 0, HOST[0], HOST[1], HOST[2], HOST[3]])?; // SIOCSIFADDR
        ifreq(s.fd(), 0x891c, "ntwire", &[2, 0, 0, 0, 255, 255, 255, 0])?; // SIOCSIFNETMASK
        ifreq(s.fd(), 0x8914, "ntwire", &(libc::IFF_UP as u16).to_ne_bytes())?; // SIOCSIFFLAGS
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
        let c = sum(&[&PEER, &HOST, &[0, 6], &len.to_be_bytes(), &h, data]);
        h[16..18].copy_from_slice(&c);
        let mut p = vec![0x45, 0, 0, 0, 0, 1, 0, 0, 64, 6, 0, 0];
        p[2..4].copy_from_slice(&(20 + len).to_be_bytes());
        p.extend(PEER);
        p.extend(HOST);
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
