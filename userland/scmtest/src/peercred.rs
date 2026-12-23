//! `scmtest cred` — SO_PEERCRED, as on Linux: a connector sees who called
//! listen(), before the accept and after it, whoever accepts; an accepted
//! socket sees who connected; a socket without a peer reports pid 0 and ids
//! -1. Data sent before SO_PASSCRED was set reports nobody, unless it was sent
//! before the accept, and a message read in parts names its sender in each. And getsockopt() writes no more than `*optlen` bytes, says how many,
//! and refuses a negative length. As root the listener runs as uid 1000.

use super::*;

#[cfg(target_arch = "aarch64")] const SYS_GETSOCKOPT: usize = 209;
#[cfg(target_arch = "x86_64")]  const SYS_GETSOCKOPT: usize = 55;
const SOL: usize = 1;
const SO_TYPE: usize = 3;
const SO_ERROR: usize = 4;
const SO_PEERCRED: usize = 17;
const NOBODY: [u32; 3] = [0, u32::MAX, u32::MAX];

unsafe fn sock(domain: usize, ty: usize) -> isize { syscall3(SYS_SOCKET, domain, ty, 0) }
/// Which of the abstract names of this run.
unsafe fn call(nr: usize, s: isize, run: i32, n: u8) -> isize {
    let mut a = [0u8; 10];
    a[0] = 1; a[3] = b'c'; a[4] = n;
    a[6..].copy_from_slice(&run.to_ne_bytes());
    syscall3(nr, s as usize, a.as_ptr() as usize, a.len())
}

/// getsockopt into a buffer of 0xaa: result, buffer, length afterwards.
unsafe fn get(s: isize, level: usize, name: usize, len: i32) -> (isize, [u8; 16], i32) {
    let (mut b, mut l) = ([0xaau8; 16], len);
    let r = syscall6(SYS_GETSOCKOPT, s as usize, level, name, b.as_mut_ptr() as usize, &mut l as *mut i32 as usize, 0);
    (r, b, l)
}

unsafe fn cred(s: isize) -> [u32; 3] {
    let (r, b, l) = get(s, SOL, SO_PEERCRED, 12);
    if r != 0 || l != 12 { return [7; 3]; }
    let w = |i: usize| u32::from_ne_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    [w(0), w(4), w(8)]
}

unsafe fn listener(ty: usize) -> bool {
    let me = [getpid() as u32, geteuid(), getegid()];
    let (mut up, mut go) = ([0i32; 2], [0i32; 2]);
    if pipe(up.as_mut_ptr()) != 0 || pipe(go.as_mut_ptr()) != 0 { return false; }
    let run = getpid();
    let pid = fork();
    if pid == 0 {
        // The listener, as another user when it can be one.
        if geteuid() == 0 { setresgid(1000, 1000, 1000); setresuid(1000, 1000, 1000); }
        let l = sock(1, ty);
        let mut c = 0u8;
        let mut ok = call(SYS_BIND, l, run, ty as u8) == 0 && syscall2(SYS_LISTEN, l as usize, 4) == 0;
        ok &= cred(l) == [getpid() as u32, geteuid(), getegid()];
        write(up[1], &(ok as u8), 1);
        read(go[0], &mut c, 1); // the connector has looked
        // Another process accepts.
        let k = fork();
        if k == 0 {
            let a = syscall3(SYS_ACCEPT, l as usize, 0, 0);
            write(up[1], &((a >= 0 && cred(a) == me) as u8), 1);
            read(go[0], &mut c, 1);
            exit(0);
        }
        let mut st = 0;
        wait4(k, &mut st, 0, core::ptr::null_mut());
        exit(0);
    }
    let own = if me[1] == 0 { [pid as u32, 1000, 1000] } else { [pid as u32, me[1], me[2]] };
    let mut b = 0u8;
    let mut ok = read(up[0], &mut b, 1) == 1 && b == 1;
    let c = sock(1, ty);
    ok &= cred(c) == NOBODY && call(SYS_CONNECT, c, run, ty as u8) == 0 && cred(c) == own;
    write(go[1], &1u8, 1);
    ok &= read(up[0], &mut b, 1) == 1 && b == 1 && cred(c) == own;
    write(go[1], &1u8, 1);
    let mut st = 0;
    wait4(pid, &mut st, 0, core::ptr::null_mut());
    for f in [up[0], up[1], go[0], go[1], c as i32] { close(f); }
    ok
}

unsafe fn no_peer() -> bool {
    let mut ok = true;
    for (d, t) in [(1, 1), (1, 2), (1, 5), (2, 1), (2, 2), (10, 1), (10, 2)] {
        let s = sock(d, t);
        ok &= s >= 0 && cred(s) == NOBODY;
        close(s as i32);
    }
    // Bound, but nobody listens.
    let s = sock(1, 1);
    ok &= call(SYS_BIND, s, getpid(), 99) == 0 && cred(s) == NOBODY;
    close(s as i32);
    let mut p = [0i32; 2];
    ok &= syscall4(SYS_SOCKETPAIR, 1, 1, 0, p.as_mut_ptr() as usize) == 0;
    let me = [getpid() as u32, geteuid(), getegid()];
    ok &= cred(p[0] as isize) == me && cred(p[1] as isize) == me;
    close(p[0]); close(p[1]);
    ok
}

/// recvmsg of up to 16 bytes: how many, and the SCM_CREDENTIALS with them.
unsafe fn take(s: isize) -> (isize, Option<[u32; 3]>) {
    let (mut b, mut c) = ([0u8; 16], [0u64; 8]);
    let mut iv = [iovec { iov_base: b.as_mut_ptr(), iov_len: b.len() }];
    let mut h = msghdr { msg_name: core::ptr::null_mut(), msg_namelen: 0, msg_iov: iv.as_mut_ptr(), msg_iovlen: 1,
                         msg_control: c.as_mut_ptr() as *mut _, msg_controllen: 64, msg_flags: 0 };
    let n = syscall3(SYS_RECVMSG, s as usize, &mut h as *mut _ as usize, MSG_DONTWAIT as usize);
    let w = core::slice::from_raw_parts(c.as_ptr() as *const u32, 16);
    (n, (h.msg_controllen as usize >= 28 && w[2] == 1 && w[3] == 2).then(|| [w[4], w[5], w[6]]))
}

/// SO_PASSCRED switched on after the data was sent: what was sent before the
/// accept still names its sender, and so does what was sent while either end
/// had it; other data names nobody.
unsafe fn late(ty: usize) -> bool {
    const UNKNOWN: [u32; 3] = [0, 65534, 65534];
    let me = [getpid() as u32, geteuid(), getegid()];
    let want = |s: isize| { let on = 1i32; syscall6(SYS_SETSOCKOPT, s as usize, SOL, 16, &on as *const i32 as usize, 4, 0) == 0 };
    let say = |s: isize, n: usize| write(s as i32, b"0123456789".as_ptr(), n) == n as isize;
    let (l, c) = (sock(1, ty), sock(1, ty));
    let n = 60 + ty as u8;
    let mut ok = call(SYS_BIND, l, getpid(), n) == 0 && syscall2(SYS_LISTEN, l as usize, 4) == 0
        && call(SYS_CONNECT, c, getpid(), n) == 0 && say(c, 3);
    let a = syscall3(SYS_ACCEPT, l as usize, 0, 0);
    ok &= a >= 0 && say(c, 4) && want(a) && say(c, 5) && say(a, 6) && want(c);
    ok &= take(a) == (3, Some(me)) && take(a) == (4, Some(UNKNOWN)) && take(a) == (5, Some(me)) && take(c) == (6, Some(me));
    close(c as i32);
    // End of the stream: the machine's root, which a user namespace may not map.
    if ty == 1 { ok &= matches!(take(a), (0, Some(e)) if e == [0; 3] || e == UNKNOWN); }
    close(a as i32); close(l as i32);
    ok
}

/// The same for datagrams to a bound name.
unsafe fn late_dgram() -> bool {
    const UNKNOWN: [u32; 3] = [0, 65534, 65534];
    let me = [getpid() as u32, geteuid(), getegid()];
    let set = |s: isize, on: i32| syscall6(SYS_SETSOCKOPT, s as usize, SOL, 16, &on as *const i32 as usize, 4, 0) == 0;
    let say = |s: isize, n: usize| write(s as i32, b"0123456789".as_ptr(), n) == n as isize;
    let (r, c) = (sock(1, 2), sock(1, 2));
    let mut ok = call(SYS_BIND, r, getpid(), 62) == 0 && call(SYS_CONNECT, c, getpid(), 62) == 0;
    // Neither side asked; the receiver did; no longer; the sender did.
    ok &= say(c, 3) && set(r, 1) && say(c, 4) && set(r, 0) && say(c, 5) && set(c, 1) && say(c, 6) && set(r, 1);
    ok &= take(r) == (3, Some(UNKNOWN)) && take(r) == (4, Some(me)) && take(r) == (5, Some(UNKNOWN)) && take(r) == (6, Some(me));
    // Asked before the bind.
    let (r2, c2) = (sock(1, 2), sock(1, 2));
    ok &= set(r2, 1) && call(SYS_BIND, r2, getpid(), 63) == 0 && call(SYS_CONNECT, c2, getpid(), 63) == 0 && say(c2, 7);
    ok &= take(r2) == (7, Some(me));
    for s in [r, c, r2, c2] { close(s as i32); }
    ok
}

/// Messages read in parts: every part names the sender, and a descriptor comes with the first part only.
unsafe fn parts(with_fd: bool) -> bool {
    let mut p = [0i32; 2];
    let on = 1i32;
    if raw_socketpair(AF_UNIX, SOCK_STREAM, 0, p.as_mut_ptr()) != 0 { return false; }
    let mut ok = syscall6(SYS_SETSOCKOPT, p[1] as usize, SOL, 16, &on as *const i32 as usize, 4, 0) == 0;
    let mut data = *b"0123456789";
    if with_fd {
        // One SCM_RIGHTS message with one descriptor: length 20, level 1, type 1.
        let mut c = [20u64, 1 | 1 << 32, p[0] as u32 as u64];
        let mut iv = [iovec { iov_base: data.as_mut_ptr(), iov_len: 10 }];
        let h = msghdr { msg_name: core::ptr::null_mut(), msg_namelen: 0, msg_iov: iv.as_mut_ptr(), msg_iovlen: 1,
                         msg_control: c.as_mut_ptr() as *mut _, msg_controllen: 24, msg_flags: 0 };
        ok &= raw_sendmsg(p[0], &h, 0) == 10;
    } else {
        ok &= write(p[0], data.as_ptr(), 10) == 10;
    }
    ok &= write(p[0], data.as_ptr(), 10) == 10;
    for (i, len) in [5usize, 5, 10].into_iter().enumerate() {
        let mut c = [0u8; 64];
        let mut iv = [iovec { iov_base: data.as_mut_ptr(), iov_len: len }];
        let mut h = msghdr { msg_name: core::ptr::null_mut(), msg_namelen: 0, msg_iov: iv.as_mut_ptr(), msg_iovlen: 1,
                             msg_control: c.as_mut_ptr() as *mut _, msg_controllen: 64, msg_flags: 0 };
        ok &= syscall3(SYS_RECVMSG, p[1] as usize, &mut h as *mut _ as usize, MSG_DONTWAIT as usize) == len as isize;
        let w = |o: usize| u32::from_ne_bytes([c[o], c[o + 1], c[o + 2], c[o + 3]]);
        let (mut named, mut fds, mut o) = (false, 0, 0usize);
        let have = (h.msg_controllen as usize).min(64);
        while o + 16 <= have {
            let l = w(o) as usize;
            if l < 16 || o + l > have { break; }
            if w(o + 12) == 2 && l >= 28 { named = [w(o + 16), w(o + 20), w(o + 24)] == [getpid() as u32, geteuid(), getegid()]; }
            if w(o + 12) == 1 { for k in 0..(l - 16) / 4 { fds += 1; close(w(o + 16 + 4 * k) as i32); } }
            o += (l + 7) & !7;
        }
        ok &= named && fds == (with_fd && i == 0) as usize;
    }
    close(p[0]); close(p[1]);
    ok
}

unsafe fn lengths() -> bool {
    let mut p = [0i32; 2];
    if syscall4(SYS_SOCKETPAIR, 1, 1, 0, p.as_mut_ptr() as usize) != 0 { return false; }
    let t = sock(2, 1);
    let mut ok = true;
    let pid = (getpid() as u32).to_ne_bytes();
    // (socket, level, option, whole length)
    for (s, level, name, full) in [(p[0] as isize, SOL, SO_PEERCRED, 12usize), (p[0] as isize, SOL, SO_ERROR, 4), (t, SOL, SO_ERROR, 4),
                                   (t, SOL, SO_TYPE, 4), (t, 6, 1, 4)] {
        let (_, whole, _) = get(s, level, name, 16);
        for len in 0..=16usize {
            let (r, b, l) = get(s, level, name, len as i32);
            let n = len.min(full);
            ok &= r == 0 && l == n as i32 && b[..n] == whole[..n] && b[n..].iter().all(|&x| x == 0xaa);
        }
        for len in [-1, i32::MIN] {
            let (r, b, _) = get(s, level, name, len);
            ok &= r == -22 && b == [0xaa; 16];
        }
        ok &= syscall6(SYS_GETSOCKOPT, s as usize, level, name, p.as_ptr() as usize, 0, 0) == -14;
    }
    ok &= get(p[0] as isize, SOL, SO_PEERCRED, 4).1[..4] == pid;
    // An IP option in less than an int is one byte (IP_TTL).
    for len in 1..4 {
        let (r, b, l) = get(t, 0, 2, len);
        ok &= r == 0 && l == 1 && b[0] == 64 && b[1] == 0xaa;
    }
    close(p[0]); close(p[1]); close(t as i32);
    ok
}

pub unsafe fn run() -> i32 {
    let mut fails = 0;
    let mut check = |name: &[u8], ok: bool| { report(name, ok); if !ok { fails += 1; } };
    check(b"peer of a connector is who listens, stream\0", listener(1));
    check(b"peer of a connector is who listens, seqpacket\0", listener(5));
    check(b"credentials of data sent before they were asked for\0", late(1) && late(5) && late_dgram());
    check(b"a message read in parts keeps its credentials\0", parts(false) && parts(true));
    check(b"no peer: pid 0, ids -1\0", no_peer());
    check(b"getsockopt lengths\0", lengths());
    fails
}
