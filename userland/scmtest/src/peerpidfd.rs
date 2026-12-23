//! `scmtest peerpidfd` — whom SO_PEERCRED and SO_PEERPIDFD name: the process
//! that called connect() or listen(), not the one that holds the socket now,
//! and never one that got its number later.

use super::*;

#[cfg(target_arch = "aarch64")] const SYS_GETSOCKOPT: usize = 209;
#[cfg(target_arch = "x86_64")]  const SYS_GETSOCKOPT: usize = 55;
const SYS_PIDFD_SEND_SIGNAL: usize = 424;
const SO_PEERCRED: usize = 17;
const SO_PEERPIDFD: usize = 77;
const EINVAL: isize = -22;
const EFAULT: isize = -14;
const ESRCH: isize = -3;
const ENODATA: isize = -61;
const F_GETFD: i32 = 1;
/// Never mapped.
const NOWHERE: usize = 8;

unsafe fn opt(fd: i32, name: usize, val: usize, len: usize) -> isize {
    syscall6(SYS_GETSOCKOPT, fd as usize, SOL_SOCKET as usize, name, val, len, 0)
}
/// The peer's pidfd, or a negative errno.
unsafe fn peer(fd: i32) -> isize {
    let (mut v, mut l) = (-1i32, 4u32);
    let r = opt(fd, SO_PEERPIDFD, &mut v as *mut i32 as usize, &mut l as *mut u32 as usize);
    if r < 0 { r } else if l != 4 { -1000 } else { v as isize }
}
unsafe fn cred_pid(fd: i32) -> i32 {
    let (mut v, mut l) = ([0i32; 3], 12u32);
    if opt(fd, SO_PEERCRED, v.as_mut_ptr() as usize, &mut l as *mut u32 as usize) != 0 { return -1; }
    v[0]
}
unsafe fn signal(pidfd: isize, sig: usize) -> isize { syscall4(SYS_PIDFD_SEND_SIGNAL, pidfd as usize, sig, 0, 0) }
/// Nobody any more: refused, or (Linux 6.16 and later) a pidfd of a dead process.
unsafe fn is_gone(fd: i32) -> bool {
    let p = peer(fd);
    if p < 0 { return p == ESRCH; }
    let r = signal(p, 0) == ESRCH;
    close(p as i32);
    r
}
unsafe fn listener(name: &[u8]) -> (i32, sockaddr_un, usize) {
    let (a, n) = sockaddr_un::from_abstract(name);
    let l = raw_socket(AF_UNIX, SOCK_STREAM, 0);
    if raw_bind(l, &a, n) != 0 || raw_listen(l, 4) != 0 { close(l); return (-1, a, n); }
    (l, a, n)
}
unsafe fn kill(pid: i32, sig: usize) -> isize { syscall2(nr::KILL, pid as usize, sig) }
unsafe fn reap(pid: i32) { let mut st = 0; wait4(pid, &mut st, 0, core::ptr::null_mut()); }

/// A pair of our own: close-on-exec, names us. Wrong arguments leave no descriptor.
unsafe fn arguments() -> bool {
    let mut sv = [-1i32; 2];
    if raw_socketpair(AF_UNIX, SOCK_STREAM, 0, sv.as_mut_ptr()) != 0 { return false; }
    let p = peer(sv[0]);
    let mut ok = p >= 0 && signal(p, 0) == 0 && raw_fcntl(p as i32, F_GETFD, 0) == FD_CLOEXEC && cred_pid(sv[0]) == getpid();
    close(p as i32);
    let (mut v, mut l, neg) = (-1i32, 4u32, -1i32);
    ok &= opt(sv[0], SO_PEERPIDFD, NOWHERE, &mut l as *mut u32 as usize) == EFAULT;
    ok &= opt(sv[0], SO_PEERPIDFD, &mut v as *mut i32 as usize, NOWHERE) == EFAULT;
    ok &= opt(sv[0], SO_PEERPIDFD, &mut v as *mut i32 as usize, &neg as *const i32 as usize) == EINVAL;
    let q = peer(sv[0]);
    ok &= q == p; // the lowest free number still
    close(q as i32);
    for (d, t) in [(AF_INET, SOCK_STREAM), (AF_INET, SOCK_DGRAM), (AF_UNIX, SOCK_STREAM)] {
        let s = raw_socket(d, t, 0);
        ok &= peer(s) == ENODATA;
        close(s);
    }
    close(sv[0]); close(sv[1]);
    ok
}

/// The connector's child keeps the socket: the peer is still the connector, and nobody once it is reaped.
unsafe fn connector() -> bool {
    let (l, a, n) = listener(b"scmtest-peerpidfd-1");
    let mut sv = [-1i32; 2];
    if l < 0 || raw_socketpair(AF_UNIX, SOCK_STREAM, 0, sv.as_mut_ptr()) != 0 { return false; }
    let pid = fork();
    if pid == 0 {
        let s = raw_socket(AF_UNIX, SOCK_STREAM, 0);
        if raw_connect(s, &a, n) != 0 { exit(1); }
        let kid = fork();
        if kid == 0 { sleep_ms(30_000); exit(0); }
        raw_send(sv[1], &kid as *const i32 as *const u8, 4, 0);
        sleep_ms(30_000);
        exit(0);
    }
    let c = raw_accept(l);
    let mut kid = 0i32;
    let mut ok = raw_recv(sv[0], &mut kid as *mut i32 as *mut u8, 4, 0) == 4;
    let p = peer(c);
    ok &= p >= 0 && cred_pid(c) == pid && signal(p, 0) == 0;
    // The pidfd ends the connector, not its child.
    ok &= signal(p, 9) == 0;
    reap(pid);
    ok &= kid > 0 && kill(kid, 0) == 0 && signal(p, 0) == ESRCH && is_gone(c);
    if kid > 0 { kill(kid, 9); }
    if p >= 0 { close(p as i32); }
    for f in [c, l, sv[0], sv[1]] { close(f); }
    ok
}

/// A connector sees who called listen(), before the accept and after another process did it.
unsafe fn listening() -> bool {
    let (l, a, n) = listener(b"scmtest-peerpidfd-2");
    if l < 0 { return false; }
    let s = raw_socket(AF_UNIX, SOCK_STREAM, 0);
    let mut ok = raw_connect(s, &a, n) == 0 && cred_pid(s) == getpid();
    let pid = fork();
    if pid == 0 {
        let c = raw_accept(l);
        raw_send(c, b"x".as_ptr(), 1, 0);
        sleep_ms(30_000);
        exit(0);
    }
    let mut b = 0u8;
    ok &= raw_recv(s, &mut b, 1, 0) == 1 && cred_pid(s) == getpid();
    let p = peer(s);
    ok &= p >= 0;
    kill(pid, 9);
    reap(pid);
    ok &= signal(p, 0) == 0;
    if p >= 0 { close(p as i32); }
    close(s); close(l);
    ok
}

pub unsafe fn run() -> i32 {
    let mut fails = 0;
    if !report(b"peerpidfd arguments\0", arguments()) { fails += 1; }
    if !report(b"peerpidfd connector\0", connector()) { fails += 1; }
    if !report(b"peerpidfd listener\0", listening()) { fails += 1; }
    fails
}
