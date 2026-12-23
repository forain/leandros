//! `scmtest ping` — what a ping socket (SOCK_DGRAM, IPPROTO_ICMP or
//! IPPROTO_ICMPV6) accepts, as on Linux: a whole header (8 bytes) of an echo
//! request with code 0, else EINVAL. Asked of a fresh socket and of one that
//! has sent before, through sendto and sendmsg, over 127.0.0.1 and ::1. After
//! the refused calls an echo is still answered. All echoes of a socket carry one
//! identifier, whatever the requests say: Linux picks it, LeandrOS takes that of
//! the first request. As root also raw sockets: short messages are refused or
//! dropped, and the next one is delivered.

use super::*;

const EINVAL: isize = -22;

struct Peer { a: [u8; 28], len: usize, domain: usize, proto: usize, req: u8, rep: u8 }

fn peer(v6: bool) -> Peer {
    let mut a = [0u8; 28];
    if v6 { a[0] = 10; a[23] = 1; } else { a[0] = 2; a[4] = 127; a[7] = 1; }
    if v6 { Peer { a, len: 28, domain: 10, proto: 58, req: 128, rep: 129 } }
    else { Peer { a, len: 16, domain: 2, proto: 1, req: 8, rep: 0 } }
}

unsafe fn send(fd: isize, p: &Peer, m: &[u8], msg: bool) -> isize {
    if !msg { return syscall6(nr::SENDTO, fd as usize, m.as_ptr() as usize, m.len(), 0, p.a.as_ptr() as usize, p.len); }
    let mut iv = [iovec { iov_base: m.as_ptr() as *mut u8, iov_len: m.len() / 2 },
                  iovec { iov_base: m.as_ptr().add(m.len() / 2) as *mut u8, iov_len: m.len() - m.len() / 2 }];
    let h = msghdr { msg_name: p.a.as_ptr() as *mut u8, msg_namelen: p.len as u32, msg_iov: iv.as_mut_ptr(), msg_iovlen: 2,
                     msg_control: core::ptr::null_mut(), msg_controllen: 0, msg_flags: 0 };
    syscall3(SYS_SENDMSG, fd as usize, &h as *const _ as usize, 0)
}

/// The identifier in the answer to the echo with sequence number and identifier
/// `seq`; None if there is no answer within a second.
unsafe fn echo(fd: isize, p: &Peer, seq: u8, raw4: bool) -> Option<[u8; 2]> {
    if send(fd, p, &[p.req, 0, 0, 0, 0x12, seq, 0, seq, b'x'], false) != 9 { return None; }
    let mut b = [0u8; 128];
    for _ in 0..100 {
        let n = syscall6(nr::RECVFROM, fd as usize, b.as_mut_ptr() as usize, b.len(), MSG_DONTWAIT as usize, 0, 0);
        let at = if raw4 { 20 } else { 0 }; // a raw IPv4 socket reads the IP header too
        if n == at as isize + 9 && b[at] == p.rep && b[at + 7] == seq { return Some([b[at + 4], b[at + 5]]); }
        if n <= 0 { sleep_ms(10); }
    }
    None
}

pub unsafe fn run() -> i32 {
    let mut fails = 0;
    let mut check = |name: &[u8], ok: bool| { report(name, ok); if !ok { fails += 1; } };
    for v6 in [false, true] {
        let p = peer(v6);
        let fd = syscall3(SYS_SOCKET, p.domain, SOCK_DGRAM as usize, p.proto);
        let fresh = syscall3(SYS_SOCKET, p.domain, SOCK_DGRAM as usize, p.proto);
        check(if v6 { b"ping6 socket\0" } else { b"ping socket\0" }, fd >= 0 && fresh >= 0);
        if fd < 0 || fresh < 0 { continue; }
        let id = echo(fd, &p, 1, false);
        check(if v6 { b"ping6 echo\0" } else { b"ping echo\0" }, id.is_some());
        let m = [p.req, 0, 0, 0, 0x55, 0x66, 0, 9, b'x'];
        if !v6 {
            // Only an AF_INET address (ping_v4_sendmsg): EAFNOSUPPORT.
            let mut other = true;
            for s in [fd, fresh] {
                for fam in [0, 10] {
                    let mut q = peer(false);
                    q.a[0] = fam;
                    q.len = 28;
                    other &= send(s, &q, &m, false) == -97 && send(s, &q, &m, true) == -97;
                }
            }
            check(b"ping address family\0", other);
        }
        let (mut short, mut kind, mut code) = (true, true, true);
        for s in [fd, fresh] {
            for msg in [false, true] {
                for n in 0..8 { short &= send(s, &p, &m[..n], msg) == EINVAL; }
                for t in 0..=255u8 {
                    // 42 and 160, the extended echo, are Linux's to send and not implemented here.
                    if t != p.req && t != 42 && t != 160 { let mut x = m; x[0] = t; kind &= send(s, &p, &x, msg) == EINVAL; }
                }
                let mut x = m; x[1] = 1;
                code &= send(s, &p, &x, msg) == EINVAL;
            }
        }
        check(if v6 { b"ping6 short message einval\0" } else { b"ping short message einval\0" }, short);
        check(if v6 { b"ping6 other type einval\0" } else { b"ping other type einval\0" }, kind);
        check(if v6 { b"ping6 other code einval\0" } else { b"ping other code einval\0" }, code);
        check(if v6 { b"ping6 echo afterwards\0" } else { b"ping echo afterwards\0" }, echo(fd, &p, 2, false).is_some_and(|i| Some(i) == id) && echo(fresh, &p, 3, false).is_some());
        close(fd as i32);
        close(fresh as i32);

        let raw = syscall3(SYS_SOCKET, p.domain, 3, p.proto);
        if raw < 0 { continue; } // not root
        let mut ok = echo(raw, &p, 4, !v6) == Some([0x12, 4]);
        for n in 0..8 { for msg in [false, true] { send(raw, &p, &m[..n], msg); } }
        sleep_ms(50);
        ok &= echo(raw, &p, 5, !v6) == Some([0x12, 5]);
        check(if v6 { b"raw icmp6 short messages, then an echo\0" } else { b"raw icmp short messages, then an echo\0" }, ok);
        close(raw as i32);
    }
    fails
}
