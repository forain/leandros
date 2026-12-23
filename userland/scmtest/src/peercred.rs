//! `scmtest cred` — SO_PEERCRED, as on Linux: a connector sees who called
//! listen(), before the accept and after it, whoever accepts; an accepted
//! socket sees who connected; a socket without a peer reports pid 0 and ids
//! -1. And getsockopt() writes no more than `*optlen` bytes, says how many,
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
    check(b"no peer: pid 0, ids -1\0", no_peer());
    check(b"getsockopt lengths\0", lengths());
    fails
}
