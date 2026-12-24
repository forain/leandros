//! `epolltest edge`: an EPOLLET registration hears of every edge, also of one that arrives while the instance looks at the
//! descriptor, and also when the events are the ones that were reported before. Each check names a source whose edge was lost.

use crate::*;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering::SeqCst};

const EPOLLOUT: c_uint = 4;
const EPOLLERR: c_uint = 8;
const EPOLLHUP: c_uint = 0x10;
const PIDFD_OPEN: i64 = 434;
const AF_UNIX: c_int = 1;
const AF_INET: c_int = 2;
const SOCK_DGRAM: c_int = 2;
const NONBLOCK: c_int = 0o4000;
const LOCALHOST: u32 = 0x0100_007f;

extern "C" {
    fn shutdown(fd: c_int, how: c_int) -> c_int;
    fn sendto(fd: c_int, buf: *const u8, len: usize, flags: c_int, to: *const sockaddr_un, tolen: u32) -> isize;
    fn ioctl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn setsockopt(fd: c_int, level: c_int, name: c_int, val: *const c_int, len: u32) -> c_int;
    fn poll(fds: *mut PollFd, n: u64, ms: c_int) -> c_int;
}

#[repr(C)]
struct PollFd { fd: c_int, events: i16, revents: i16 }

/// Does poll(), which knows no edges, say that `fd` can be written to?
unsafe fn writable(fd: c_int) -> bool {
    let mut p = PollFd { fd, events: 4, revents: 0 };
    poll(&mut p, 1, 0) == 1 && p.revents & 4 != 0
}

/// A new instance with `fd` in it.
unsafe fn et(fd: c_int, events: c_uint) -> c_int {
    let ep = epoll_create1(0);
    let mut ev = epoll_event { events: events | EPOLLET, data: epoll_data { u64: 1 } };
    if epoll_ctl(ep, EPOLL_CTL_ADD, fd, &mut ev) != 0 { close(ep); return -1; }
    ep
}

/// The events of one report within `ms`, 0 if there is none.
unsafe fn next(ep: c_int, ms: c_int) -> c_uint {
    let mut ev = [epoll_event { events: 0, data: epoll_data { u64: 0 } }; 1];
    if epoll_wait(ep, ev.as_mut_ptr(), 1, ms) == 1 { ev[0].events } else { 0 }
}

unsafe fn drain(fd: c_int) {
    let mut b = [0u8; 128];
    while read(fd, b.as_mut_ptr(), b.len()) > 0 {}
}

/// Every expiry after a read is an edge; the count starts at one each time.
unsafe fn timer(interval_ms: c_long) -> bool {
    let fd = syscall(nr::TIMERFD_CREATE, 1i64, NONBLOCK as i64) as c_int;
    let ep = et(fd, EPOLLIN);
    if fd < 0 || ep < 0 { return false; }
    let mut ok = true;
    for n in 0..5 {
        if n == 0 || interval_ms == 0 {
            let t = [0, interval_ms * 1_000_000, 0, 10_000_000 as c_long]; // interval, first
            syscall(nr::TIMERFD_SETTIME, fd as i64, 0i64, t.as_ptr(), 0i64);
        }
        ok &= next(ep, 2000) & EPOLLIN != 0;
        drain(fd);
    }
    close(ep); close(fd);
    ok
}

unsafe fn signal() -> bool {
    let mask: sigset_t = 1u64 << (SIGUSR1 - 1);
    let mut old: sigset_t = 0;
    sigprocmask(SIG_BLOCK, &mask, &mut old);
    let fd = syscall(nr::SIGNALFD4, -1i64, &mask as *const sigset_t, 8i64, NONBLOCK as i64) as c_int;
    let ep = et(fd, EPOLLIN);
    if fd < 0 || ep < 0 { return false; }
    let mut ok = true;
    for _ in 0..5 {
        kill(getpid(), SIGUSR1);
        ok &= next(ep, 2000) & EPOLLIN != 0;
        drain(fd);
        ok &= next(ep, 0) == 0;
    }
    close(ep); close(fd);
    sigprocmask(2 /* SIG_SETMASK */, &old, core::ptr::null_mut());
    ok
}

/// The exit, and then the reaping.
unsafe fn pidfd() -> bool {
    let pid = fork();
    if pid == 0 { usleep(20_000); _exit(0); }
    let fd = syscall(PIDFD_OPEN, pid as i64, 0i64) as c_int;
    let ep = et(fd, EPOLLIN);
    if fd < 0 || ep < 0 { return false; }
    let exited = next(ep, 5000);
    let mut st = 0;
    waitpid(pid, &mut st, 0);
    let reaped = next(ep, 2000);
    close(ep); close(fd);
    exited & EPOLLIN != 0 && reaped & EPOLLHUP != 0
}

/// A connected datagram socket whose peer is full can be written to again once the peer reads (or is gone).
unsafe fn unix_room(gone: bool) -> bool {
    let (rx, tx) = (socket(AF_UNIX, SOCK_DGRAM | NONBLOCK, 0), socket(AF_UNIX, SOCK_DGRAM | NONBLOCK, 0));
    let mut a = sockaddr_un { sun_family: AF_UNIX as u16, sun_path: [0; 108] };
    let name = b"\0epolltest-edge";
    a.sun_path[..name.len()].copy_from_slice(name);
    let len = (2 + name.len()) as u32;
    if bind_un(rx, &a, len) != 0 || connect_un(tx, &a, len) != 0 { return false; }
    let ep = et(tx, EPOLLIN | EPOLLOUT);
    let mut ok = next(ep, 1000) & EPOLLOUT != 0;
    let mut n = 0;
    while send(tx, b"x".as_ptr(), 1, 0) == 1 && n < 10_000 { n += 1; }
    while next(ep, 0) != 0 {}
    if gone { close(rx); } else {
        // All of it: Linux calls a sender writable when three quarters of its buffer are free.
        let mut b = [0u8; 8];
        for _ in 0..n { ok &= recv(rx, b.as_mut_ptr(), 8, 0) == 1; }
    }
    ok &= next(ep, 2000) & EPOLLOUT != 0;
    close(ep); close(tx);
    if !gone { close(rx); }
    ok
}

/// Nobody reads it: that is one edge, not one for every period.
unsafe fn timer_unread() -> bool {
    let fd = syscall(nr::TIMERFD_CREATE, 1i64, NONBLOCK as i64) as c_int;
    let ep = et(fd, EPOLLIN);
    let t = [0, 10_000_000 as c_long, 0, 10_000_000 as c_long];
    if ep < 0 || syscall(nr::TIMERFD_SETTIME, fd as i64, 0i64, t.as_ptr(), 0i64) != 0 { return false; }
    let mut ok = next(ep, 2000) & EPOLLIN != 0 && next(ep, 100) == 0;
    drain(fd);
    ok &= next(ep, 2000) & EPOLLIN != 0;
    close(ep); close(fd);
    ok
}

unsafe fn named(ty: c_int, k: u8) -> (c_int, sockaddr_un, u32) {
    let fd = socket(AF_UNIX, ty | NONBLOCK, 0);
    let mut a = sockaddr_un { sun_family: AF_UNIX as u16, sun_path: [0; 108] };
    let name = b"\0epolltest-edge-0";
    a.sun_path[..name.len()].copy_from_slice(name);
    a.sun_path[name.len() - 1] += k;
    let len = (2 + name.len()) as u32;
    if bind_un(fd, &a, len) != 0 { close(fd); return (-1, a, len); }
    (fd, a, len)
}

/// A sender whose own buffer is full is not writable, or a program that waits for room spins; it is told once the messages are
/// read. No receiver is full here.
unsafe fn unix_sndbuf_full() -> bool {
    let rx = [named(SOCK_DGRAM, 1), named(SOCK_DGRAM, 2), named(SOCK_DGRAM, 3)];
    if rx.iter().any(|r| r.0 < 0) { return false; }
    let tx = socket(AF_UNIX, SOCK_DGRAM | NONBLOCK, 0);
    let small: c_int = 2304; // Linux doubles it, and that is the least it takes
    setsockopt(tx, 1, 7 /* SO_SNDBUF */, &small, 4);
    let ep = et(tx, EPOLLIN | EPOLLOUT);
    let mut ok = next(ep, 1000) & EPOLLOUT != 0;
    let mut n = 0;
    while n < 30 && sendto(tx, b"x".as_ptr(), 1, 0, &rx[n % 3].1, rx[n % 3].2) == 1 { n += 1; }
    ok &= n > 0 && n < 30 && !writable(tx);
    while next(ep, 0) & EPOLLOUT != 0 {}
    for r in &rx { drain(r.0); }
    ok &= writable(tx) && next(ep, 2000) & EPOLLOUT != 0;
    for r in &rx { close(r.0); }
    close(ep); close(tx);
    ok
}

/// Messages of nearly half the send buffer: where poll says that there is room, the next one goes, whatever its length.
unsafe fn unix_large(pair: bool) -> bool {
    static BIG: [u8; 100_000] = [0; 100_000];
    let mut sv = [-1; 2];
    if pair {
        if socketpair(AF_UNIX, SOCK_DGRAM | NONBLOCK, 0, sv.as_mut_ptr()) != 0 { return false; }
    } else {
        let (rx, a, len) = named(SOCK_DGRAM, 4);
        sv = [socket(AF_UNIX, SOCK_DGRAM | NONBLOCK, 0), rx];
        if rx < 0 || connect_un(sv[0], &a, len) != 0 { return false; }
    }
    let ep = et(sv[0], EPOLLIN | EPOLLOUT);
    let mut ok = next(ep, 1000) & EPOLLOUT != 0;
    let mut n = 0;
    loop {
        let room = writable(sv[0]);
        let sent = send(sv[0], BIG.as_ptr(), BIG.len(), 0) == BIG.len() as isize;
        ok &= sent || !room;
        if !sent || n == 100 { break; }
        n += 1;
    }
    ok &= n > 0 && n < 100;
    while next(ep, 0) & EPOLLOUT != 0 {}
    let mut b = [0u8; 8];
    for _ in 0..n { ok &= recv(sv[1], b.as_mut_ptr(), 8, 0) == 8; }
    ok &= next(ep, 2000) & EPOLLOUT != 0;
    close(ep); close(sv[0]); close(sv[1]);
    ok
}

/// Sends to the peer until it takes no more: how many.
unsafe fn fill(fd: c_int) -> usize {
    let mut n = 0;
    while n < 10_000 && send(fd, b"x".as_ptr(), 1, 0) == 1 { n += 1; }
    n
}

/// What waits in the queue of a socket goes with its peer, and the one that sent it has its room again.
unsafe fn unix_new_peer_empties() -> bool {
    let ((r, ra, len), (s1, a1, _), (s2, a2, _)) = (named(SOCK_DGRAM, 6), named(SOCK_DGRAM, 7), named(SOCK_DGRAM, 8));
    let mut b = [0u8; 8];
    let mut ok = r >= 0 && s1 >= 0 && s2 >= 0 && connect_un(r, &a1, len) == 0 && connect_un(s1, &ra, len) == 0;
    let ep = et(s1, EPOLLOUT);
    ok &= next(ep, 1000) & EPOLLOUT != 0 && fill(s1) > 0 && !writable(s1);
    while next(ep, 0) & EPOLLOUT != 0 {}
    ok &= connect_un(r, &a2, len) == 0 && recv(r, b.as_mut_ptr(), 8, 0) < 0;
    ok &= next(ep, 2000) & EPOLLOUT != 0;
    // The same peer again takes nothing away, no peer does.
    ok &= connect_un(s2, &ra, len) == 0 && send(s2, b"x".as_ptr(), 1, 0) == 1 && connect_un(r, &a2, len) == 0;
    ok &= recv(r, b.as_mut_ptr(), 8, 0) == 1 && send(s2, b"x".as_ptr(), 1, 0) == 1;
    let none = sockaddr_un { sun_family: 0, sun_path: [0; 108] };
    ok &= connect_un(r, &none, 2) == 0 && recv(r, b.as_mut_ptr(), 8, 0) < 0;
    for fd in [ep, r, s1, s2] { close(fd); }
    ok
}

/// A sender that waits for a full peer is told when it gets another one, which has room.
unsafe fn unix_new_peer_has_room() -> bool {
    let ((r1, a1, len), (r2, a2, _)) = (named(SOCK_DGRAM, 6), named(SOCK_DGRAM, 7));
    if r1 < 0 || r2 < 0 { return false; }
    // Many senders, so that it is the queue that is full and not the buffer of a sender.
    let mut full = false;
    let mut s = [-1; 40];
    for s in &mut s {
        *s = socket(AF_UNIX, SOCK_DGRAM | NONBLOCK, 0);
        if connect_un(*s, &a1, len) != 0 { return false; }
        for _ in 0..40 { full = full || send(*s, b"x".as_ptr(), 1, 0) != 1; }
    }
    let tx = socket(AF_UNIX, SOCK_DGRAM | NONBLOCK, 0);
    let mut ok = full && connect_un(tx, &a1, len) == 0;
    let ep = et(tx, EPOLLIN | EPOLLOUT);
    ok &= next(ep, 0) == 0;
    ok &= connect_un(tx, &a2, len) == 0 && next(ep, 2000) & EPOLLOUT != 0;
    for fd in s { close(fd); }
    for fd in [ep, tx, r1, r2] { close(fd); }
    ok
}

/// A larger send buffer is room.
unsafe fn pair_sndbuf(ty: c_int) -> bool {
    let mut sv = [-1; 2];
    let (small, large): (c_int, c_int) = (2304, 200_000);
    if socketpair(AF_UNIX, ty | NONBLOCK, 0, sv.as_mut_ptr()) != 0 { return false; }
    setsockopt(sv[0], 1, 7, &small, 4);
    let ep = et(sv[0], EPOLLIN | EPOLLOUT);
    let mut ok = next(ep, 1000) & EPOLLOUT != 0 && fill(sv[0]) > 0 && !writable(sv[0]);
    while next(ep, 0) & EPOLLOUT != 0 {}
    setsockopt(sv[0], 1, 7, &large, 4);
    ok &= next(ep, 2000) & EPOLLOUT != 0;
    for fd in [ep, sv[0], sv[1]] { close(fd); }
    ok
}

/// A connection that nobody accepts is one edge; the next one is another.
unsafe fn unix_listener() -> bool {
    let (l, a, len) = named(1, 5);
    if l < 0 || listen(l, 8) != 0 { return false; }
    let ep = et(l, EPOLLIN);
    let mut ok = next(ep, 0) == 0;
    let mut c = [-1; 2];
    for c in &mut c {
        *c = socket(AF_UNIX, 1 | NONBLOCK, 0);
        ok &= connect_un(*c, &a, len) == 0 && next(ep, 2000) & EPOLLIN != 0 && next(ep, 50) == 0;
    }
    for fd in c { close(fd); }
    close(ep); close(l);
    ok
}

/// An instance in another one: what arrives at a source of the inner one is an edge of the outer one, also while the inner one
/// was ready already; that it stays ready is none.
unsafe fn nested(inner_events: c_uint) -> bool {
    let e = [syscall(nr::EVENTFD2, 0i64, NONBLOCK as i64) as c_int, syscall(nr::EVENTFD2, 0i64, NONBLOCK as i64) as c_int];
    let inner = epoll_create1(0);
    let outer = et(inner, EPOLLIN);
    if e[0] < 0 || e[1] < 0 || inner < 0 || outer < 0 { return false; }
    let mut ev = epoll_event { events: inner_events, data: epoll_data { u64: 1 } };
    let mut ok = next(outer, 0) == 0 && epoll_ctl(inner, EPOLL_CTL_ADD, e[0], &mut ev) == 0 && next(outer, 0) == 0;
    for _ in 0..3 {
        ok &= write(e[0], [1u64].as_ptr().cast(), 8) == 8 && next(outer, 2000) == EPOLLIN && next(outer, 50) == 0;
    }
    // A second source, ready already when it is added, while the first one still is.
    ok &= write(e[1], [1u64].as_ptr().cast(), 8) == 8 && next(outer, 50) == 0;
    ok &= epoll_ctl(inner, EPOLL_CTL_ADD, e[1], &mut ev) == 0 && next(outer, 2000) == EPOLLIN && next(outer, 50) == 0;
    // Sources with nothing to report come, change and go.
    let quiet = syscall(nr::EVENTFD2, 0i64, NONBLOCK as i64) as c_int;
    for op in [EPOLL_CTL_ADD, EPOLL_CTL_MOD, 2 /* DEL */] { ok &= epoll_ctl(inner, op, quiet, &mut ev) == 0 && next(outer, 50) == 0; }
    close(quiet);
    // Everything read, and one more.
    for fd in e { drain(fd); }
    ok &= next(outer, 50) == 0 && next(inner, 0) == 0;
    ok &= write(e[0], [1u64].as_ptr().cast(), 8) == 8 && next(outer, 2000) == EPOLLIN && next(inner, 0) == EPOLLIN;
    ok &= next(outer, 50) == 0;
    for fd in [outer, inner, e[0], e[1]] { close(fd); }
    ok
}

/// A source of an inner instance may get another name while the outer one waits: a socket that is registered before connect().
/// What arrives later must still wake the waiter. The many other sources hide the new name, so to speak. `deep`: one more
/// instance in between.
unsafe fn nested_connect(deep: bool) -> bool {
    let (l, mut a) = (socket(AF_INET, 1, 0), sockaddr_in { sin_family: AF_INET as u16, sin_port: 0, sin_addr: LOCALHOST, sin_zero: [0; 8] });
    let mut len = 16u32;
    if bind(l, &a, 16) != 0 || listen(l, 8) != 0 || getsockname(l, &mut a, &mut len) != 0 { return false; }
    let inner = epoll_create1(0);
    let mut e = [-1; 60];
    let mut ev = epoll_event { events: EPOLLIN, data: epoll_data { u64: 1 } };
    let mut ok = true;
    for e in &mut e {
        *e = syscall(nr::EVENTFD2, 0i64, NONBLOCK as i64) as c_int;
        ok &= epoll_ctl(inner, EPOLL_CTL_ADD, *e, &mut ev) == 0;
    }
    let mid = if deep { epoll_create1(0) } else { -1 };
    if deep { ok &= epoll_ctl(mid, EPOLL_CTL_ADD, inner, &mut ev) == 0; }
    let outer = et(if deep { mid } else { inner }, EPOLLIN);
    for _ in 0..20 {
        let s = socket(AF_INET, 1, 0);
        ok &= epoll_ctl(inner, EPOLL_CTL_ADD, s, &mut ev) == 0;
        let w = Waiter { outer, inner, got: AtomicBool::new(false) };
        let mut t = core::mem::zeroed();
        if pthread_create(&mut t, core::ptr::null(), waiter, &w as *const _ as *mut c_void) != 0 { return false; }
        usleep(20_000);
        ok &= connect(s, &a, 16) == 0;
        let c = accept(l, core::ptr::null_mut(), core::ptr::null_mut());
        usleep(20_000); // it sleeps again
        ok &= write(c, b"x".as_ptr().cast(), 1) == 1;
        pthread_join(t, core::ptr::null_mut());
        ok &= w.got.load(SeqCst);
        close(s); close(c);
        if !ok { break; }
    }
    for fd in e { close(fd); }
    for fd in [outer, mid, inner, l] { if fd >= 0 { close(fd); } }
    ok
}

struct Waiter { outer: c_int, inner: c_int, got: AtomicBool }
/// Wait for edges of the outer instance until the inner one has input. A socket that is not connected may say that it is hung up.
extern "C" fn waiter(a: *mut c_void) -> *mut c_void {
    unsafe {
        let w = &*(a as *const Waiter);
        while next(w.outer, 2000) != 0 {
            if next(w.inner, 0) & EPOLLIN != 0 { w.got.store(true, SeqCst); break; }
        }
    }
    a
}

/// The console: input that nobody reads is one edge, more of it is the next one. It answers the question for the cursor's
/// place with input, so nobody has to type. None: descriptor 0 is another terminal, or none.
unsafe fn console() -> Option<bool> {
    const TCGETS: c_int = 0x5401;
    const TCSETS: c_int = 0x5402;
    const ICANON_ECHO: u32 = 0o12;
    let mut name = [0u8; 32];
    let mut old = [0u32; 16]; // struct termios; the fourth is c_lflag
    if ioctl(0, TCGETS, old.as_mut_ptr()) != 0 { return None; }
    if readlink(b"/proc/self/fd/0\0".as_ptr().cast(), name.as_mut_ptr().cast(), 32) < 0 || name.starts_with(b"/dev/pts/") { return None; }
    let mut raw = old;
    raw[3] &= !ICANON_ECHO;
    ioctl(0, TCSETS, raw.as_ptr());
    let ep = et(0, EPOLLIN);
    let mut b = [0u8; 64];
    let mut ok = ep >= 0;
    // What was typed before.
    while ok && next(ep, 100) != 0 { read(0, b.as_mut_ptr(), b.len()); }
    let ask = || write(1, b"\x1b[6n".as_ptr().cast(), 4) == 4;
    for _ in 0..2 { ok &= ask() && next(ep, 2000) & EPOLLIN != 0 && next(ep, 50) == 0; }
    let n = read(0, b.as_mut_ptr(), b.len());
    ok &= n > 0 && b[0] == 0x1b && next(ep, 50) == 0;
    ok &= ask() && next(ep, 2000) & EPOLLIN != 0 && read(0, b.as_mut_ptr(), b.len()) > 0;
    ioctl(0, TCSETS, old.as_ptr());
    close(ep);
    Some(ok)
}

/// bind() of a packet socket to an interface that is down works, and its pollers hear of the error. The interface is a new
/// one, which goes with its descriptor. None: this user may not make one.
unsafe fn packet_bind() -> Option<bool> {
    const AF_PACKET: c_int = 17;
    const TUNSETIFF: c_int = 0x4004_54ca;
    const SIOCGIFINDEX: c_int = 0x8933;
    let tun = open(b"/dev/net/tun\0".as_ptr().cast(), 2);
    let s = socket(AF_PACKET, SOCK_DGRAM | NONBLOCK, 0);
    let mut ifr = [0u8; 40];
    ifr[..6].copy_from_slice(b"edge%d");
    ifr[16..18].copy_from_slice(&0x1001u16.to_ne_bytes()); // IFF_TUN | IFF_NO_PI
    if tun < 0 || s < 0 || ioctl(tun, TUNSETIFF, ifr.as_mut_ptr()) != 0 {
        for fd in [tun, s] { if fd >= 0 { close(fd); } }
        return None;
    }
    let mut ok = ioctl(s, SIOCGIFINDEX, ifr.as_mut_ptr()) == 0;
    // struct sockaddr_ll: family, protocol, interface.
    let mut ll = [0u8; 20];
    ll[..2].copy_from_slice(&(AF_PACKET as u16).to_ne_bytes());
    ll[2..4].copy_from_slice(&0x0800u16.to_be_bytes());
    ll[4..8].copy_from_slice(&ifr[16..20]);
    let ep = et(s, EPOLLIN);
    ok &= next(ep, 0) == 0;
    let other = Sleeper { ep, got: AtomicU32::new(0) };
    let mut t = core::mem::zeroed();
    if pthread_create(&mut t, core::ptr::null(), sleeper, &other as *const _ as *mut c_void) != 0 { return Some(false); }
    usleep(200_000);
    ok &= bind(s, ll.as_ptr().cast(), 20) == 0;
    pthread_join(t, core::ptr::null_mut());
    ok &= other.got.load(SeqCst) & EPOLLERR != 0 && next(ep, 50) == 0;
    for fd in [ep, s, tun] { close(fd); }
    Some(ok)
}

struct Sleeper { ep: c_int, got: AtomicU32 }
extern "C" fn sleeper(a: *mut c_void) -> *mut c_void {
    let s = unsafe { &*(a as *const Sleeper) };
    s.got.store(unsafe { next(s.ep, 3000) }, SeqCst);
    a
}

/// Questions about a terminal are no edges: a program that asks for the size after every report would never sleep.
unsafe fn pty_questions() -> bool {
    let m = open(b"/dev/ptmx\0".as_ptr(), 2 | NONBLOCK | 0o400);
    let (unlock, mut n) = (0 as c_int, 0 as c_int);
    if m < 0 || ioctl(m, 0x4004_5431, &unlock as *const c_int) != 0 || ioctl(m, 0x8004_5430u32 as c_int, &mut n as *mut c_int) != 0 { return false; }
    let mut path = *b"/dev/pts/000\0";
    for (i, d) in [100, 10, 1].into_iter().enumerate() { path[9 + i] += (n / d % 10) as u8; }
    let lead = if n < 10 { 2 } else if n < 100 { 1 } else { 0 };
    path.copy_within(9 + lead.., 9);
    let s = open(path.as_ptr(), 2 | NONBLOCK | 0o400);
    if s < 0 { close(m); return false; }
    let mut ok = true;
    for fd in [m, s] {
        let ep = et(fd, EPOLLIN | EPOLLOUT);
        ok &= next(ep, 1000) & EPOLLOUT != 0;
        for _ in 0..3 {
            let mut b = [0u8; 64];
            for cmd in [0x5413 /* TIOCGWINSZ */, 0x5401 /* TCGETS */, 0x541b /* FIONREAD */] { ioctl(fd, cmd, b.as_mut_ptr()); }
            ok &= next(ep, 0) == 0;
        }
        let to = if fd == m { s } else { m };
        write(to, b"x\n".as_ptr(), 2);
        ok &= next(ep, 2000) & EPOLLIN != 0;
        close(ep);
    }
    close(s); close(m);
    ok
}

unsafe fn local_dgram(proto: c_int) -> c_int {
    let fd = socket(AF_INET, SOCK_DGRAM | NONBLOCK, proto);
    let a = sockaddr_in { sin_family: AF_INET as u16, sin_port: 9u16.to_be(), sin_addr: LOCALHOST, sin_zero: [0; 8] };
    if fd >= 0 && connect(fd, &a, 16) != 0 { close(fd); return -1; }
    fd
}

/// shutdown() of a socket whose free space was reported already. None: no such socket for this user.
unsafe fn ping_shutdown() -> Option<bool> {
    let fd = local_dgram(1);
    if fd < 0 { return None; }
    let ep = et(fd, EPOLLIN | EPOLLOUT);
    let ok = next(ep, 1000) & EPOLLOUT != 0;
    shutdown(fd, 2);
    let ok = ok && next(ep, 2000) & EPOLLIN != 0;
    close(ep); close(fd);
    Some(ok)
}

static FD: AtomicI32 = AtomicI32::new(-1);
static GO: AtomicU32 = AtomicU32::new(0);
static STOP: AtomicBool = AtomicBool::new(false);
const ROUNDS: u32 = 20_000;
const MAX_MS: i64 = 10_000;
/// The longest delay of the shutdown, in turns of its loop.
const SWEEP: u32 = 4_000;

extern "C" fn shutter(_a: *mut c_void) -> *mut c_void {
    let mut last = 0;
    while !STOP.load(SeqCst) {
        let n = GO.load(SeqCst);
        if n == last { core::hint::spin_loop(); continue; }
        last = n;
        for _ in 0..n.wrapping_mul(37) % SWEEP { core::hint::spin_loop(); }
        unsafe { shutdown(FD.load(SeqCst), 0); }
    }
    core::ptr::null_mut()
}

/// The shutdown falls into a look at the socket, which can always be written to: a report of the free space must not use it up.
unsafe fn udp_shutdown_race() -> bool {
    let mut th: pthread_t = core::ptr::null_mut();
    if pthread_create(&mut th, core::ptr::null(), shutter, core::ptr::null_mut()) != 0 { return false; }
    let mut ok = true;
    let start = now_ms();
    for n in 1..=ROUNDS {
        if now_ms() - start > MAX_MS { break; }
        let fd = local_dgram(0);
        let ep = et(fd, EPOLLIN | EPOLLOUT);
        if fd < 0 || ep < 0 || next(ep, 1000) & EPOLLOUT == 0 { ok = false; break; }
        FD.store(fd, SeqCst);
        GO.store(n, SeqCst);
        // No sleep: the looks have to be many for one of them to be in the way.
        let t0 = now_ms();
        let mut seen = false;
        while !seen && now_ms() - t0 < 1000 { seen = next(ep, 0) & EPOLLIN != 0; }
        close(ep); close(fd);
        if !seen { ok = false; break; }
    }
    STOP.store(true, SeqCst);
    pthread_join(th, core::ptr::null_mut());
    ok
}

const LINES: u32 = 300;
static SEEN: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];
static WROTE: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];
static WRITE_ERR: AtomicI32 = AtomicI32::new(0);
static LOG_STOP: AtomicBool = AtomicBool::new(false);

/// One open file may write this many lines in five seconds, the rest is dropped without a word (Linux printk_devkmsg=ratelimit).
const BURST: u32 = 10;

/// Writes a line, waits until the reader has it, writes the next.
extern "C" fn logger(who: *mut c_void) -> *mut c_void {
    let who = who as usize;
    unsafe {
        let mut fd = -1;
        for n in 1..=LINES {
            if (n - 1) % BURST == 0 { close(fd); fd = open(b"/dev/kmsg\0".as_ptr(), 1); }
            let mut l = *b"<7>epedge 0 0000\n";
            l[10] += who as u8;
            for (i, d) in [1000, 100, 10, 1].into_iter().enumerate() { l[12 + i] += (n / d % 10) as u8; }
            if write(fd, l.as_ptr(), l.len()) != l.len() as isize { WRITE_ERR.store(*__errno_location(), SeqCst); }
            WROTE[who].store(n, SeqCst);
            while SEEN[who].load(SeqCst) < n && !LOG_STOP.load(SeqCst) { usleep(20); }
        }
        close(fd);
    }
    core::ptr::null_mut()
}

fn say(what: &[u8], mut v: u32) {
    let mut b = [0u8; 64];
    b[..what.len()].copy_from_slice(what);
    let mut d = [0u8; 10];
    let mut k = d.len();
    loop { k -= 1; d[k] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
    b[what.len()..what.len() + d.len() - k].copy_from_slice(&d[k..]);
    unsafe { puts(b.as_ptr()); }
}

/// The kernel log with two writers: a line that was begun when the one before it was reported is an edge when it is finished.
/// None: this user may not read the log.
unsafe fn kmsg() -> Option<bool> {
    let fd = open(b"/dev/kmsg\0".as_ptr(), 2 | NONBLOCK);
    if fd < 0 { return if *__errno_location() == 13 || *__errno_location() == 1 { None } else { Some(false) }; }
    let mut b = [0u8; 9000];
    loop {
        let n = read(fd, b.as_mut_ptr(), b.len());
        if n < 0 && *__errno_location() != 32 { break; } // EPIPE: older lines are gone, read on
    }
    let ep = et(fd, EPOLLIN);
    let mut th: [pthread_t; 2] = [core::ptr::null_mut(); 2];
    for (i, t) in th.iter_mut().enumerate() { pthread_create(t, core::ptr::null(), logger, i as *mut c_void); }
    let (mut ok, mut events, mut reports, mut epipe, mut err) = (true, 0, 0u32, 0u32, 0);
    while ok && SEEN.iter().any(|s| s.load(SeqCst) < LINES) {
        events = next(ep, 5000);
        ok = events & EPOLLIN != 0;
        reports += ok as u32;
        // After a wait in vain too: what is found then was there and not reported.
        loop {
            let n = read(fd, b.as_mut_ptr(), b.len());
            if n < 0 { err = *__errno_location(); if err == 32 { epipe += 1; continue; } break; }
            let l = &b[..n as usize];
            let Some(p) = l.windows(7).position(|w| w == b"epedge ") else { continue };
            let Some(l) = l.get(p + 7..p + 13) else { continue };
            let v = l[2..6].iter().fold(0u32, |v, c| v * 10 + c.wrapping_sub(b'0') as u32);
            SEEN[(l[0] & 1) as usize].store(v, SeqCst);
        }
    }
    if !ok {
        for (what, v) in [(&b"wrote 0: "[..], WROTE[0].load(SeqCst)), (b"wrote 1: ", WROTE[1].load(SeqCst)),
                          (b"seen 0: ", SEEN[0].load(SeqCst)), (b"seen 1: ", SEEN[1].load(SeqCst)), (b"reports: ", reports),
                          (b"last events: ", events), (b"EPIPE: ", epipe), (b"errno of the last read: ", err as u32),
                          (b"errno of a write: ", WRITE_ERR.load(SeqCst) as u32)] { say(what, v); }
    }
    LOG_STOP.store(true, SeqCst);
    for t in th { pthread_join(t, core::ptr::null_mut()); }
    close(ep); close(fd);
    Some(ok)
}

pub unsafe fn edge_main() -> i32 {
    let mut bad = 0;
    let mut check = |name: &[u8], ok: Option<bool>| match ok {
        Some(ok) => { report(name, ok); bad += !ok as i32; }
        None => { puts(b"skipped for this user:\0".as_ptr()); puts(name.as_ptr()); }
    };
    check(b"edge: a timerfd with an interval, read after every report\0", Some(timer(10)));
    check(b"edge: a timerfd that is set again after every report\0", Some(timer(0)));
    check(b"edge: a timerfd that nobody reads\0", Some(timer_unread()));
    check(b"edge: a unix datagram sender whose send buffer is full\0", Some(unix_sndbuf_full()));
    check(b"edge: large unix datagrams to a connected peer\0", Some(unix_large(false)));
    check(b"edge: large datagrams in a socket pair\0", Some(unix_large(true)));
    check(b"edge: a unix datagram socket with another peer has an empty queue\0", Some(unix_new_peer_empties()));
    check(b"edge: a unix datagram sender with another peer has room\0", Some(unix_new_peer_has_room()));
    check(b"edge: a larger send buffer of a datagram pair\0", Some(pair_sndbuf(SOCK_DGRAM)));
    check(b"edge: a larger send buffer of a seqpacket pair\0", Some(pair_sndbuf(5)));
    check(b"edge: a unix listener that nobody accepts from\0", Some(unix_listener()));
    check(b"edge: an instance in another one\0", Some(nested(EPOLLIN)));
    check(b"edge: an instance in another one, both with EPOLLET\0", Some(nested(EPOLLIN | EPOLLET)));
    check(b"edge: a socket in an inner instance that connects while the outer one waits\0", Some(nested_connect(false)));
    check(b"edge: the same with one more instance in between\0", Some(nested_connect(true)));
    check(b"edge: console input that nobody reads\0", console());
    check(b"edge: a packet socket bound to an interface that is down\0", packet_bind());
    check(b"edge: questions to a pty\0", Some(pty_questions()));
    check(b"edge: a signalfd, read after every report\0", Some(signal()));
    check(b"edge: a pidfd at the exit and at the reaping\0", Some(pidfd()));
    check(b"edge: a full unix datagram peer that reads\0", Some(unix_room(false)));
    check(b"edge: a full unix datagram peer that is closed\0", Some(unix_room(true)));
    check(b"edge: shutdown of a ping socket\0", ping_shutdown());
    check(b"edge: shutdown of a UDP socket while it is looked at\0", Some(udp_shutdown_race()));
    check(b"edge: the kernel log with two writers\0", kmsg());
    bad
}
