//! Calls of two threads that meet: whoever comes first, nothing of the other one may stay.

use std::os::unix::fs::FileTypeExt;
use std::sync::Barrier;

use crate::small::{apart, ifreq};
use crate::sys::{errno, euid, last, pid, sin4, skip, sleep_ms, strerror, verdict, Sock};
use crate::wire::{to_link, Wire};

macro_rules! check { ($c:expr, $($a:tt)*) => { if !$c { return Err(format!($($a)*)); } } }

/// `a` and `b` in two threads at the same time, one of them `late` turns of a loop later.
fn meet<A: Send, B: Send>(late: i32, a: impl FnOnce() -> A + Send, b: impl FnOnce() -> B + Send) -> (A, B) {
    let gate = Barrier::new(2);
    let wait = |n: i32| { gate.wait(); for _ in 0..n.max(0) * 40 { std::hint::spin_loop(); } };
    std::thread::scope(|s| {
        let t = s.spawn(|| { wait(late); a() });
        wait(-late);
        let b = b();
        (t.join().unwrap_or_else(|e| std::panic::resume_unwind(e)), b)
    })
}

/// One socket bound to two paths at once, in `dir`.
fn bind_twice(dir: &str) -> Result<(), String> {
    for i in 0..60 {
        let s = Sock::new(libc::AF_UNIX, libc::SOCK_STREAM, 0).map_err(strerror)?;
        let paths = ["a", "b"].map(|n| format!("{dir}/nettest-{}-{n}", pid()));
        let bind = |p: &str| {
            let mut a: libc::sockaddr_un = unsafe { std::mem::zeroed() };
            a.sun_family = libc::AF_UNIX as _;
            for (d, c) in a.sun_path.iter_mut().zip(p.bytes()) { *d = c as _; }
            let n = (2 + p.len() + 1) as libc::socklen_t;
            if unsafe { libc::bind(s.fd(), (&a as *const libc::sockaddr_un).cast(), n) } < 0 { errno() } else { 0 }
        };
        let got = meet(i % 21 - 10, || bind(&paths[0]), || bind(&paths[1]));
        let there = [0, 1].map(|k| std::fs::symlink_metadata(&paths[k]).is_ok_and(|m| m.file_type().is_socket()));
        for p in &paths { let _ = std::fs::remove_file(p); }
        check!(got == (0, libc::EINVAL) || got == (libc::EINVAL, 0), "{dir}, round {i}: errors {got:?}, not one EINVAL");
        check!(there == [got.0 == 0, got.1 == 0], "{dir}, round {i}: errors {got:?}, but the nodes there are {there:?}");
    }
    Ok(())
}

/// Two binds of one AF_UNIX socket at once: one wins, and the other's node is gone again, on every kind of filesystem.
pub fn unix_bind_twice() {
    let dirs = ["/tmp", "/var/tmp", "/root"];
    verdict("unix_bind_twice", dirs.iter().filter(|d| std::fs::metadata(d).is_ok()).try_for_each(|d| bind_twice(d)));
}

/// A listener leaves its link while another thread ends it. Afterwards nobody listens on the port.
fn end_and_unbind() -> Result<(), String> {
    let _w = Wire::new()?;
    let s = Sock::udp().map_err(strerror)?;
    ifreq(s.fd(), 0x8914, "lo", &(libc::IFF_UP as u16).to_ne_bytes())?; // SIOCSIFFLAGS
    for i in 0..200 {
        let port = 720 + i as u16;
        let l = Sock::tcp().map_err(strerror)?;
        check!(to_link(&l, "ntwire") == 0 && l.bind(&sin4("0.0.0.0", port)) == 0 && l.listen(8) == 0, "listener: {}", last());
        let (end, free) = meet(i % 41 - 20, || if l.shutdown(libc::SHUT_RD) == 0 { 0 } else { errno() }, || to_link(&l, ""));
        check!((end, free) == (0, 0), "round {i}: shutdown {}, leaving the link {}", strerror(end), strerror(free));
        // Without its option it can listen again, and is heard on lo then.
        let again = i % 2 == 1;
        if again { check!(l.listen(8) == 0, "round {i}: listen again: {}", last()); }
        for open in [again, false] {
            let c = Sock::tcp().map_err(strerror)?;
            let r = if c.connect(&sin4("127.0.0.1", port)) == 0 { 0 } else { errno() };
            check!(r == if open { 0 } else { libc::ECONNREFUSED }, "round {i}: connect with a listener {open}: {}", strerror(r));
            if again && open { check!(l.shutdown(libc::SHUT_RD) == 0, "round {i}: shutdown: {}", last()); }
        }
    }
    Ok(())
}

/// SO_BINDTODEVICE of a listener and its shutdown() at once: the port has no listener afterwards.
pub fn listener_end_and_device() {
    if euid() != 0 { return skip("listener_end_and_device", "needs root"); }
    verdict("listener_end_and_device", apart("listener_end_and_device", end_and_unbind));
}

/// RTM_NEWLINK that moves link `index` to the namespace of `ns`; the errno of the answer.
fn move_link(nl: &Sock, index: u32, ns: i32) -> Result<i32, String> {
    let mut m = Vec::with_capacity(40);
    m.extend(40u32.to_ne_bytes());
    m.extend(16u16.to_ne_bytes()); // RTM_NEWLINK
    m.extend(5u16.to_ne_bytes()); // NLM_F_REQUEST | NLM_F_ACK
    m.extend([0; 8]);
    m.extend([0; 4]);
    m.extend(index.to_ne_bytes());
    m.extend([0; 8]);
    m.extend(8u16.to_ne_bytes());
    m.extend(28u16.to_ne_bytes()); // IFLA_NET_NS_FD
    m.extend(ns.to_ne_bytes());
    check!(nl.send(&m, 0) == 40, "netlink send: {}", last());
    let mut b = [0u8; 256];
    check!(nl.poll(libc::POLLIN, 5000).0 == 1, "no answer to the move");
    let n = nl.recv(&mut b, 0);
    check!(n >= 20 && b[4..6] == [2, 0], "the answer to the move: {n} bytes, {:?}", &b[..8]);
    Ok(-i32::from_ne_bytes([b[16], b[17], b[18], b[19]]))
}

fn close_and_move() -> Result<(), String> {
    const NAME: &std::ffi::CStr = c"ntmove";
    let mut ns = [0; 2];
    for f in &mut ns {
        check!(unsafe { libc::unshare(libc::CLONE_NEWNET) } == 0, "unshare: {}", last());
        *f = unsafe { libc::open(c"/proc/thread-self/ns/net".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        check!(*f >= 0, "/proc/thread-self/ns/net: {}", last());
    }
    let enter = |k: usize| if unsafe { libc::setns(ns[k], libc::CLONE_NEWNET) } == 0 { Ok(()) } else { Err(format!("setns: {}", last())) };
    let index = || unsafe { libc::if_nametoindex(NAME.as_ptr()) };
    let nl = Sock::new(libc::AF_NETLINK, libc::SOCK_RAW, 0).map_err(strerror)?;
    let mut moved = 0;
    for i in 0..150 {
        let t = unsafe { libc::open(c"/dev/net/tun".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        check!(t >= 0, "/dev/net/tun: {}", last());
        ifreq(t, 0x4004_54ca, "ntmove", &0x1001u16.to_ne_bytes()).map_err(|e| format!("round {i}: {e}"))?; // TUNSETIFF
        let at = index();
        check!(at != 0, "round {i}: the new link has no number");
        let (_, r) = meet(i % 51 - 25, || unsafe { libc::close(t) }, || move_link(&nl, at, ns[0]));
        let r = r?;
        check!(matches!(r, 0 | libc::ENODEV), "round {i}: the move: {}", strerror(r));
        moved += (r == 0) as u32;
        // Nobody holds the link any more: it is in neither namespace.
        for k in [0, 1] {
            enter(k)?;
            let mut left = 100;
            while index() != 0 && left > 0 { left -= 1; sleep_ms(20); }
            check!(left > 0, "round {i}: the closed link is still in the {} namespace", ["other", "first"][k]);
        }
    }
    println!("tun_close_and_move: {moved} of 150 moves came first");
    Ok(())
}

/// The last descriptor of a tun link closes while the link moves to another network namespace: it is in neither afterwards.
pub fn tun_close_and_move() {
    if euid() != 0 { return skip("tun_close_and_move", "needs root"); }
    verdict("tun_close_and_move", apart("tun_close_and_move", close_and_move));
}

/// A client whose datagrams leave through a link that closes under them. Its next ones, on lo, arrive, and so do the answers.
fn close_under_sender() -> Result<(), String> {
    check!(unsafe { libc::unshare(libc::CLONE_NEWNET) } == 0, "unshare: {}", last());
    let server = Sock::udp().map_err(strerror)?;
    ifreq(server.fd(), 0x8914, "lo", &(libc::IFF_UP as u16).to_ne_bytes())?; // SIOCSIFFLAGS
    check!(server.bind(&sin4("127.0.0.1", 0)) == 0, "bind: {}", last());
    let there = sin4("127.0.0.1", server.local_port());
    for i in 0..60 {
        let link = Wire::link("ntgone", [192, 0, 2, 1]).map_err(|e| format!("round {i}: {e}"))?;
        let c = Sock::udp().map_err(strerror)?;
        check!(c.sendto(b"out", &sin4("192.0.2.2", 9)) == 3, "round {i}: send through the link: {}", last());
        // What these answer depends on who comes first.
        meet(i % 41 - 20, || drop(link), || for _ in 0..30 {
            let mut b = [0u8; 8];
            let a = sin4("192.0.2.2", 9);
            unsafe { libc::sendto(c.fd(), b"out".as_ptr().cast(), 3, libc::MSG_DONTWAIT, (&a as *const libc::sockaddr_in).cast(), 16) };
            c.recv(&mut b, libc::MSG_DONTWAIT);
        });
        let mut left = 100;
        while unsafe { libc::if_nametoindex(c"ntgone".as_ptr()) } != 0 && left > 0 { left -= 1; sleep_ms(20); }
        check!(left > 0, "round {i}: the closed link is still there");
        let ask = (i as u32).to_ne_bytes();
        check!(c.sendto(&ask, &there) == 4, "round {i}: send on lo: {}", last());
        let mut b = [0u8; 8];
        check!(server.poll(libc::POLLIN, 3000).0 == 1, "round {i}: nothing arrived on lo");
        let mut from = sin4("0.0.0.0", 0);
        let mut n = 16;
        let got = unsafe { libc::recvfrom(server.fd(), b.as_mut_ptr().cast(), 8, 0, (&mut from as *mut libc::sockaddr_in).cast(), &mut n) };
        check!(got == 4 && b[..4] == ask, "round {i}: {got} bytes arrived: {b:?}");
        check!(server.sendto(&ask, &from) == 4, "round {i}: the answer: {}", last());
        check!(c.poll(libc::POLLIN, 3000).0 == 1, "round {i}: no answer");
        let got = c.recv(&mut b, 0);
        check!(got == 4 && b[..4] == ask, "round {i}: the answer has {got} bytes: {b:?}");
    }
    Ok(())
}

/// The link a UDP socket sends through closes during its sends and receives; the socket goes on elsewhere.
pub fn udp_link_gone() {
    if euid() != 0 { return skip("udp_link_gone", "needs root"); }
    verdict("udp_link_gone", apart("udp_link_gone", close_under_sender));
}

/// A client that sent through a tun link first and to a server on lo then; the link is gone. The server, the client, its address.
fn lost_first_link() -> Result<(Sock, Sock, libc::sockaddr_in), String> {
    let server = Sock::udp().map_err(strerror)?;
    check!(server.bind(&sin4("127.0.0.1", 0)) == 0, "bind: {}", last());
    let link = Wire::link("ntspread", [192, 0, 2, 1])?;
    let c = patient(Sock::udp().map_err(strerror)?)?;
    check!(c.sendto(b"out", &sin4("192.0.2.2", 9)) == 3, "send through the link: {}", last());
    check!(c.sendto(b"lo", &sin4("127.0.0.1", server.local_port())) == 2, "send on lo: {}", last());
    let from = asked(&server, b"lo")?;
    unplug(link, c"ntspread")?;
    Ok((server, c, from))
}

/// Close `link` and wait until it is gone.
fn unplug(link: Wire, name: &std::ffi::CStr) -> Result<(), String> {
    drop(link);
    for _ in 0..100 {
        if unsafe { libc::if_nametoindex(name.as_ptr()) } == 0 { return Ok(()); }
        sleep_ms(20);
    }
    Err(format!("the closed link {name:?} is still there"))
}

/// What `s` receives while `f` runs, 300 ms after the receive began to wait: (result, errno, what `f` gave).
fn late<R: Send>(s: &Sock, b: &mut [u8], f: impl FnOnce() -> R + Send) -> (isize, i32, R) {
    std::thread::scope(|sc| {
        let t = sc.spawn(|| { sleep_ms(300); f() });
        let got = s.recv(b, 0);
        let e = errno();
        (got, e, t.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
    })
}

/// No receive of `s` waits longer than 5 s: a lost packet is a failure, not a test that hangs.
fn patient(s: Sock) -> Result<Sock, String> {
    let wait = libc::timeval { tv_sec: 5, tv_usec: 0 };
    let r = unsafe { libc::setsockopt(s.fd(), libc::SOL_SOCKET, libc::SO_RCVTIMEO, (&wait as *const libc::timeval).cast(), std::mem::size_of_val(&wait) as _) };
    check!(r == 0, "SO_RCVTIMEO: {}", last());
    Ok(s)
}

fn lo_up() -> Result<(), String> { lo_flags(libc::IFF_UP) }

fn lo_flags(f: i32) -> Result<(), String> {
    ifreq(Sock::udp().map_err(strerror)?.fd(), 0x8914, "lo", &(f as u16).to_ne_bytes()) // SIOCSIFFLAGS
}

/// `what` arrives at `server`; its sender.
fn asked(server: &Sock, what: &[u8]) -> Result<libc::sockaddr_in, String> {
    check!(server.poll(libc::POLLIN, 3000).0 == 1, "{what:?} did not arrive on lo");
    let (mut b, mut from, mut n) = ([0u8; 8], sin4("0.0.0.0", 0), 16);
    let got = unsafe { libc::recvfrom(server.fd(), b.as_mut_ptr().cast(), 8, 0, (&mut from as *mut libc::sockaddr_in).cast(), &mut n) };
    check!(got == what.len() as isize && b[..what.len()] == *what, "{got} bytes arrived: {b:?}, not {what:?}");
    Ok(from)
}

/// Nothing waits at `c`: EAGAIN, however often it is asked.
fn empty(c: &Sock, when: &str) -> Result<(), String> {
    for i in 0..3 {
        let (got, e) = (c.recv(&mut [0u8; 8], libc::MSG_DONTWAIT), errno());
        check!(got == -1 && e == libc::EAGAIN, "{when}, recv {i} of nothing: {got}, {}", strerror(e));
    }
    Ok(())
}

fn first_link_gone() -> Result<(), String> {
    check!(unsafe { libc::unshare(libc::CLONE_NEWNET) } == 0, "unshare: {}", last());
    lo_up()?;
    // `send`: the first call after the loss is a send, else a receive that waits.
    for send in [true, false] {
        let (server, c, from) = lost_first_link()?;
        if send {
            check!(c.sendto(b"more", &sin4("127.0.0.1", server.local_port())) == 4, "send after the loss: {}", last());
            asked(&server, b"more")?;
        }
        let mut b = [0u8; 8];
        let (got, e, sent) = late(&c, &mut b, || server.sendto(b"late", &from));
        check!(sent == 4, "send first: {send}: the server's send gave {sent}");
        check!(got == 4 && b[..4] == *b"late", "send first: {send}: the late answer: {got}, {b:?}, {}", strerror(e));
    }
    let (server, c, _) = lost_first_link()?;
    empty(&c, "after the loss")?;
    check!(c.sendto(b"more", &sin4("127.0.0.1", server.local_port())) == 4, "send after the loss: {}", last());
    empty(&c, "after a send")?;
    let from = asked(&server, b"more")?;
    check!(server.sendto(b"yes", &from) == 3, "the answer: {}", last());
    let mut b = [0u8; 8];
    let got = c.recv(&mut b, 0);
    check!(got == 3 && b[..3] == *b"yes", "the answer: {got}, {b:?}, {}", last());
    empty(&c, "after the answer")
}

/// A UDP socket that sent through two links loses the one it used first; it goes on hearing on the other.
pub fn udp_spread_link_gone() {
    if euid() != 0 { return skip("udp_spread_link_gone", "needs root"); }
    verdict("udp_spread_link_gone", apart("udp_spread_link_gone", first_link_gone));
}

/// `s` waits, and a link `name` comes up on which the peer sends it `what`; it arrives.
fn heard_on_new(s: &Sock, polled: bool, name: &str, what: &[u8]) -> Result<Wire, String> {
    let (port, mut b) = (s.local_port(), [0u8; 8]);
    let plug = || { let w = Wire::link(name, [192, 0, 2, 1])?; w.datagram(4000, [192, 0, 2, 1], port, what)?; Ok::<_, String>(w) };
    let (got, e, link) = if polled {
        let (r, link) = std::thread::scope(|sc| {
            let t = sc.spawn(|| { sleep_ms(300); plug() });
            (s.poll(libc::POLLIN, 5000), t.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
        });
        check!(r == (1, libc::POLLIN), "{what:?} on the new link: poll gave {r:?}");
        (s.recv(&mut b, libc::MSG_DONTWAIT), errno(), link)
    } else { late(s, &mut b, plug) };
    let link = link?;
    check!(got == what.len() as isize && b[..what.len()] == *what, "{what:?} on the new link: {got}, {b:?}, {}", strerror(e));
    Ok(link)
}

/// A UDP server on every address, on `port` or one of its own.
fn wild(family: i32, port: u16) -> Result<Sock, String> {
    let s = patient(Sock::new(family, libc::SOCK_DGRAM, 0).map_err(strerror)?)?;
    let mut any: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
    any.sin6_family = family as _;
    any.sin6_port = port.to_be();
    let n = if family == libc::AF_INET { 16 } else { 28 };
    check!(unsafe { libc::bind(s.fd(), (&any as *const libc::sockaddr_in6).cast(), n) } == 0, "bind, family {family}, port {port}: {}", last());
    Ok(s)
}

fn later_links() -> Result<(), String> {
    for (family, polled) in [(libc::AF_INET, false), (libc::AF_INET, true), (libc::AF_INET6, false)] {
        let at = |e: String| format!("family {family}, poll {polled}: {e}");
        check!(unsafe { libc::unshare(libc::CLONE_NEWNET) } == 0, "unshare: {}", last());
        // No interface is up yet.
        let s = wild(family, 0)?;
        empty(&s, "before any link").map_err(at)?;
        let link = heard_on_new(&s, polled, "ntlater", b"first").map_err(at)?;
        // The only one goes; one of the same name, then one more beside it.
        unplug(link, c"ntlater")?;
        empty(&s, "after the loss").map_err(at)?;
        let link = heard_on_new(&s, polled, "ntlater", b"second").map_err(at)?;
        if family == libc::AF_INET {
            check!(s.sendto(b"answer", &sin4("192.0.2.2", 4000)) == 6, "the answer: {}", last());
            let p = link.packets(17, 400);
            check!(p.len() == 1 && p[0][20..22] == s.local_port().to_be_bytes(), "{} answers on the link", p.len());
        }
        // Lost while it waits, then loopback.
        let c = Sock::udp().map_err(strerror)?;
        let mut b = [0u8; 8];
        let (got, e, r) = late(&s, &mut b, || {
            unplug(link, c"ntlater")?;
            sleep_ms(100);
            lo_up()?;
            check!(c.sendto(b"lo", &sin4("127.0.0.1", s.local_port())) == 2, "send on lo: {}", last());
            Ok(())
        });
        r.map_err(at)?;
        check!(got == 2 && b[..2] == *b"lo", "family {family}, poll {polled}, on lo: {got}, {b:?}, {}", strerror(e));
        empty(&s, "at the end").map_err(at)?;
    }
    Ok(())
}

/// A wildcard UDP server hears on links that come after its bind, also when it had none or lost all of them.
pub fn udp_later_link() {
    if euid() != 0 { return skip("udp_later_link", "needs root"); }
    verdict("udp_later_link", apart("udp_later_link", later_links));
}

/// A server whose link was replaced by another ends without one more call on its socket.
fn replaced_link() -> Result<(), String> {
    const PORT: u16 = 4711;
    check!(unsafe { libc::unshare(libc::CLONE_NEWNET) } == 0, "unshare: {}", last());
    let (mut go, mut done) = ([0; 2], [0; 2]);
    check!(unsafe { libc::pipe(go.as_mut_ptr()) == 0 && libc::pipe(done.as_mut_ptr()) == 0 }, "pipe: {}", last());
    let tell = |fd: i32| unsafe { libc::write(fd, c"x".as_ptr().cast(), 1) } == 1;
    let told = |fd: i32| unsafe { libc::read(fd, [0u8; 1].as_mut_ptr().cast(), 1) } == 1;
    // Before the links: a child with their descriptors would keep them.
    let pid = unsafe { libc::fork() };
    check!(pid >= 0, "fork: {}", last());
    if pid == 0 {
        unsafe { libc::close(go[1]); libc::close(done[0]) };
        let s = if told(go[0]) { wild(libc::AF_INET, PORT) } else { Err("no word from the parent".into()) };
        if let Err(e) = &s { println!("udp_link_replaced: {e}"); }
        let ok = s.is_ok() && tell(done[1]) && told(go[0]);
        let _ = std::io::Write::flush(&mut std::io::stdout());
        unsafe { libc::_exit(!ok as i32) };
    }
    unsafe { libc::close(go[0]); libc::close(done[1]) };
    let first = Wire::link("ntold", [192, 0, 2, 1])?;
    check!(tell(go[1]) && told(done[0]), "the first server did not start");
    unplug(first, c"ntold")?;
    let link = Wire::link("ntnew", [192, 0, 2, 1])?;
    let mut st = -1;
    check!(tell(go[1]) && unsafe { libc::waitpid(pid, &mut st, 0) } == pid && st == 0, "the first server ended with {st:#x}");
    let s = wild(libc::AF_INET, PORT)?;
    link.datagram(4000, [192, 0, 2, 1], PORT, b"next")?;
    let mut b = [0u8; 8];
    let got = s.recv(&mut b, 0);
    check!(got == 4 && b[..4] == *b"next", "the next server on the port: {got}, {b:?}, {}", last());
    Ok(())
}

/// A wildcard UDP server that ends after its link was replaced leaves nothing on the new one: the next server hears there.
pub fn udp_link_replaced() {
    if euid() != 0 { return skip("udp_link_replaced", "needs root"); }
    verdict("udp_link_replaced", apart("udp_link_replaced", replaced_link));
}

fn unbound_device() -> Result<(), String> {
    for family in [libc::AF_INET, libc::AF_INET6] {
        for had in [true, false] {
            let at = |e: String| format!("family {family}, had a link: {had}: {e}");
            check!(unsafe { libc::unshare(libc::CLONE_NEWNET) } == 0, "unshare: {}", last());
            // Its link goes, or it is bound to one that is down.
            if !had { lo_up()?; lo_flags(0)?; }
            let s = wild(family, 0)?;
            let link = if had { Some(Wire::link("ntdev", [192, 0, 2, 1])?) } else { None };
            let e = to_link(&s, if had { "ntdev" } else { "lo" });
            check!(e == 0, "family {family}, had a link: {had}: bind to it: {}", strerror(e));
            if let Some(l) = link { unplug(l, c"ntdev")?; }
            let e = to_link(&s, "");
            check!(e == 0, "family {family}, had a link: {had}: unbind: {}", strerror(e));
            // The receive that waits is the first call after it, no send.
            heard_on_new(&s, false, "ntfree", b"free").map_err(at)?;
        }
    }
    Ok(())
}

/// A wildcard UDP server bound to an interface and unbound again, without any that is up, hears on the next link.
pub fn udp_unbound_device() {
    if euid() != 0 { return skip("udp_unbound_device", "needs root"); }
    verdict("udp_unbound_device", apart("udp_unbound_device", unbound_device));
}

/// A raw ICMP socket of each family made on a link that goes hears the echo on `lo`, `waits` for it or not.
fn raw_goes_on() -> Result<(), String> {
    for (family, waits) in [(libc::AF_INET, true), (libc::AF_INET, false), (libc::AF_INET6, true), (libc::AF_INET6, false)] {
        check!(unsafe { libc::unshare(libc::CLONE_NEWNET) } == 0, "unshare: {}", last());
        let v4 = family == libc::AF_INET;
        let raw = || Sock::new(family, libc::SOCK_RAW, if v4 { libc::IPPROTO_ICMP } else { libc::IPPROTO_ICMPV6 }).map_err(strerror);
        let link = Wire::link("ntraw", [192, 0, 2, 1])?;
        let s = patient(raw()?)?;
        lo_up()?;
        let ping = || {
            let mut to: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            to.sin6_family = libc::AF_INET6 as _;
            to.sin6_addr.s6_addr[15] = 1;
            let mut p = [if v4 { 8u8 } else { 128 }, 0, 0, 0, 0x4e, 0x54, 0, 1]; // identifier "NT"
            // The kernel fills the checksum in for IPv6 only.
            if v4 { p[2..4].copy_from_slice(&(!(0x0800u16 + 0x4e54 + 1)).to_be_bytes()); }
            let c = raw()?;
            let n = if v4 { c.sendto(&p, &sin4("127.0.0.1", 0)) }
                else { unsafe { libc::sendto(c.fd(), p.as_ptr().cast(), 8, 0, (&to as *const libc::sockaddr_in6).cast(), 28) } };
            check!(n == 8, "ping: {n}, {}", last());
            Ok(c)
        };
        // Router solicitations and the like of the link are not meant.
        let ours = |b: &[u8], got: isize| { let o = if v4 { 20 } else { 0 }; got >= o as isize + 8 && b[o + 4..o + 6] == *b"NT" };
        let mut b = [0u8; 256];
        let (mut got, sender) = if waits {
            let (n, e, r) = late(&s, &mut b, || { unplug(link, c"ntraw")?; ping() });
            check!(n > 0, "family {family}: the reader that waited: {n}, {}", strerror(e));
            (n, r)
        } else {
            unplug(link, c"ntraw")?;
            (-1, ping())
        };
        let sender = sender.map_err(|e: String| format!("family {family}: {e}"))?;
        while !ours(&b, got) {
            got = s.recv(&mut b, 0);
            check!(got > 0, "family {family}, waits {waits}: no echo on lo: {got}, {}", last());
        }
        drop(sender);
    }
    Ok(())
}

/// A raw ICMP or ICMPv6 socket loses the link it was made on; it goes on hearing on the others.
pub fn icmp_raw_link_gone() {
    if euid() != 0 { return skip("icmp_raw_link_gone", "needs root"); }
    verdict("icmp_raw_link_gone", apart("icmp_raw_link_gone", raw_goes_on));
}
