//! `scmtest bind` — bind(), listen(), connect() and accept() ask for the
//! family and the state of the socket, as on Linux: one name per socket, no
//! connection to a socket nobody listens on, EISCONN on a connected one,
//! EINVAL on a listening one, and an address of the socket's own family. A
//! refused call changes nothing and costs nothing: after thousands of them
//! names and connections can still be had.

use super::*;

const AF_INET: usize = 2;
const EAGAIN: isize = -11;
const EINVAL: isize = -22;
const EAFNOSUPPORT: isize = -97;
const EADDRINUSE: isize = -98;
const EISCONN: isize = -106;
const ECONNREFUSED: isize = -111;
const NONBLOCK: usize = 0x800;

type Name = [u8; 12];

/// Abstract name number `n` of this process.
unsafe fn name(n: u32) -> Name {
    let mut a = [0u8; 12];
    a[0] = 1;
    a[4..8].copy_from_slice(&(getpid() as u32).to_ne_bytes());
    a[8..].copy_from_slice(&n.to_ne_bytes());
    a[3] = b'b';
    a
}

unsafe fn sock(domain: usize, ty: usize) -> isize { syscall3(SYS_SOCKET, domain, ty, 0) }
unsafe fn bind(s: isize, a: &[u8]) -> isize { syscall3(SYS_BIND, s as usize, a.as_ptr() as usize, a.len()) }
unsafe fn conn(s: isize, a: &[u8]) -> isize { syscall3(SYS_CONNECT, s as usize, a.as_ptr() as usize, a.len()) }
unsafe fn listen(s: isize) -> isize { syscall2(SYS_LISTEN, s as usize, 8) }
unsafe fn accept(s: isize) -> isize { syscall3(SYS_ACCEPT, s as usize, 0, 0) }
unsafe fn shut(l: &[isize]) { for &s in l { if s >= 0 { close(s as i32); } } }

unsafe fn is_named(s: isize, a: &Name) -> bool {
    let mut b = [0u8; 64];
    let mut n = 64u32;
    syscall3(SYS_GETSOCKNAME, s as usize, b.as_mut_ptr() as usize, &mut n as *mut u32 as usize) == 0 && b[..n.min(64) as usize] == a[..]
}

/// A byte from `a` arrives at `b`, and one back.
unsafe fn talks(a: isize, b: isize) -> bool {
    for (x, y, v) in [(a, b, 0x51u8), (b, a, 0x52)] {
        let mut g = 0u8;
        if write(x as i32, &v, 1) != 1 || read(y as i32, &mut g, 1) != 1 || g != v { return false; }
    }
    true
}

unsafe fn round(ty: usize, base: u32) -> [bool; 7] {
    let mut ok = [true; 7];
    let (na, nb) = (name(base), name(base + 1));
    let l = sock(AF_UNIX as usize, ty | NONBLOCK);
    let c = sock(AF_UNIX as usize, ty | NONBLOCK);
    let d = sock(AF_UNIX as usize, ty | NONBLOCK);
    ok[0] = bind(l, &na) == 0 && bind(l, &nb) == EINVAL && bind(l, &na) == EINVAL && is_named(l, &na) && bind(d, &na) == EADDRINUSE;
    // Bound only: nobody can connect to it and it accepts nobody.
    ok[1] = conn(c, &na) == ECONNREFUSED && accept(l) == EINVAL && conn(c, &nb) == ECONNREFUSED;
    ok[2] = listen(l) == 0 && listen(l) == 0 && accept(l) == EAGAIN && conn(c, &na) == 0;
    ok[3] = conn(c, &na) == EISCONN; // not accepted yet
    let s = accept(l);
    ok[2] &= s >= 0 && talks(c, s) && accept(l) == EAGAIN;
    ok[3] &= conn(c, &na) == EISCONN && conn(s, &na) == EISCONN && accept(l) == EAGAIN && talks(c, s);
    // A listening socket does not connect, not even to another one.
    ok[4] = bind(d, &nb) == 0 && listen(d) == 0 && conn(l, &nb) == EINVAL && conn(l, &na) == EINVAL
        && accept(d) == EAGAIN && is_named(l, &na);
    let c2 = sock(AF_UNIX as usize, ty | NONBLOCK);
    ok[4] &= conn(c2, &na) == 0;
    let s2 = accept(l);
    ok[4] &= s2 >= 0 && talks(c2, s2);
    // A bound one does.
    let e = sock(AF_UNIX as usize, ty | NONBLOCK);
    ok[5] = bind(e, &name(base + 2)) == 0 && conn(e, &na) == 0;
    let s3 = accept(l);
    ok[5] &= s3 >= 0 && talks(e, s3);
    ok[6] = bind(s, &nb) != 0 && bind(l, &nb) != 0 && talks(c, s) && conn(c, &name(base + 3)) == ECONNREFUSED;
    shut(&[l, c, d, s, c2, s2, e, s3]);
    ok
}

unsafe fn families() -> bool {
    let mut un = [0u8; 28];
    un[0] = 1; un[3] = b'f';
    let mut ok = true;
    for (dom, min) in [(AF_INET, 16usize), (10, 24)] {
        for ty in [SOCK_STREAM as usize, SOCK_DGRAM as usize] {
            let s = sock(dom, ty);
            if s < 0 { return false; }
            ok &= bind(s, &un) == EAFNOSUPPORT && bind(s, &un[..min - 4]) == EINVAL;
            // AF_UNSPEC with INADDR_ANY is AF_INET for an AF_INET socket, and nothing for others.
            let any = sock(dom, ty);
            let mut un0 = [0u8; 28];
            un0[4] = 127;
            ok &= bind(any, &un0) == EAFNOSUPPORT;
            un0[4] = 0;
            ok &= bind(any, &un0) == if dom == AF_INET { 0 } else { EAFNOSUPPORT };
            shut(&[any]);
            // It is still a fresh inet socket.
            let mut lo = [0u8; 28];
            lo[0] = dom as u8;
            if dom == AF_INET { lo[4] = 127; lo[7] = 1; } else { lo[23] = 1; }
            ok &= bind(s, &lo[..if dom == AF_INET { 16 } else { 28 }]) == 0;
            ok &= conn(s, &un) == EAFNOSUPPORT && conn(s, &un[..min - 4]) == EINVAL;
            if ty == SOCK_STREAM as usize {
                // A listening one is not connected away.
                let mut n = 28u32;
                ok &= listen(s) == 0;
                ok &= syscall3(SYS_GETSOCKNAME, s as usize, lo.as_mut_ptr() as usize, &mut n as *mut u32 as usize) == 0;
                ok &= conn(s, &lo[..n as usize]) == EISCONN;
                let c = sock(dom, ty);
                ok &= conn(c, &lo[..n as usize]) == 0;
                let a = accept(s);
                ok &= a >= 0 && talks(c, a);
                shut(&[c, a]);
            }
            shut(&[s]);
        }
    }
    let mut lo = [0u8; 16];
    lo[0] = 2; lo[2] = 0x30; lo[4] = 127; lo[7] = 1;
    for ty in [SOCK_STREAM as usize, SOCK_DGRAM as usize, 5] {
        let s = sock(AF_UNIX as usize, ty);
        ok &= s >= 0 && bind(s, &lo) == EINVAL && conn(s, &lo) == EINVAL && bind(s, &name(90)) == 0;
        shut(&[s]);
    }
    ok
}

/// More refused calls than there are names (512) and connections (8192).
unsafe fn many() -> bool {
    let ty = SOCK_STREAM as usize | NONBLOCK;
    let (l, c, d) = (sock(AF_UNIX as usize, ty), sock(AF_UNIX as usize, ty), sock(AF_UNIX as usize, SOCK_DGRAM as usize));
    let mut ok = bind(l, &name(100)) == 0 && listen(l) == 0 && conn(c, &name(100)) == 0 && bind(d, &name(101)) == 0;
    for i in 0..1000 { ok &= bind(l, &name(200 + i)) == EINVAL && bind(d, &name(200 + i)) == EINVAL; }
    for _ in 0..10_000 { ok &= conn(c, &name(100)) == EISCONN && conn(l, &name(100)) == EINVAL; }
    let s = accept(l);
    ok &= s >= 0 && talks(c, s) && accept(l) == EAGAIN;
    // Bound sockets that connect and close, more of them than names.
    for i in 0..1000 {
        let e = sock(AF_UNIX as usize, ty);
        ok &= bind(e, &name(2000 + i)) == 0 && conn(e, &name(100)) == 0;
        let a = accept(l);
        ok &= a >= 0;
        shut(&[e, a]);
    }
    // Another process still gets both.
    let pid = fork();
    if pid == 0 {
        let (l, c) = (sock(AF_UNIX as usize, ty), sock(AF_UNIX as usize, ty));
        let good = bind(l, &name(1)) == 0 && listen(l) == 0 && conn(c, &name(1)) == 0 && accept(l) >= 0;
        exit(if good { 0 } else { 1 });
    }
    let mut st = -1i32;
    ok &= pid > 0 && wait4(pid, &mut st, 0, core::ptr::null_mut()) == pid && st == 0;
    shut(&[l, c, d, s]);
    ok
}

pub unsafe fn run() -> i32 {
    let mut fails = 0;
    let mut check = |name: &[u8], ok: bool| { report(name, ok); if !ok { fails += 1; } };
    let st = round(SOCK_STREAM as usize, 10);
    let sq = round(5, 20);
    let names: [&[u8]; 7] = [
        b"one name per socket\0", b"bound socket: connect refused, accept einval\0", b"listen, connect, accept\0",
        b"second connect eisconn\0", b"connect of a listening socket einval\0", b"connect of a bound socket\0",
        b"refused calls leave the connection alone\0"];
    for i in 0..7 { check(names[i], st[i] && sq[i]); }
    check(b"address of another family\0", families());
    check(b"thousands of refused calls\0", many());
    fails
}
