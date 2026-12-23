//! `scmtest mcastns` — the multicast options take an interface of the
//! socket's own network namespace, as on Linux. In a fresh namespace with lo
//! up that is lo; any other index and any address of the initial namespace is
//! refused, a group has no route, and the initial namespace's group list stays
//! as it was. Needs root (skipped otherwise).

use super::*;

#[cfg(target_arch = "aarch64")] const NR: [usize; 3] = [97, 29, 209];
#[cfg(target_arch = "x86_64")]  const NR: [usize; 3] = [272, 16, 55];
const UNSHARE: usize = NR[0];
const IOCTL: usize = NR[1];
const GETSOCKOPT: usize = NR[2];
const CLONE_NEWNET: usize = 0x4000_0000;
const ENODEV: isize = -19;
const EADDRNOTAVAIL: isize = -99;
const GROUP: [u8; 4] = [239, 77, 1, 9];
const GROUP6: [u8; 16] = [0xff, 0x05, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x77, 0x19];

unsafe fn sock(v6: bool) -> isize { syscall3(SYS_SOCKET, if v6 { 10 } else { 2 }, SOCK_DGRAM as usize, 0) }
unsafe fn set(s: isize, level: usize, name: usize, v: &[u8]) -> isize {
    syscall6(SYS_SETSOCKOPT, s as usize, level, name, v.as_ptr() as usize, v.len(), 0)
}

fn put(b: &mut [u8], at: usize, v: &[u8]) { b[at..at + v.len()].copy_from_slice(v); }

/// Every option naming an interface by index, on fresh sockets: results of
/// IP_MULTICAST_IF, IPV6_MULTICAST_IF, IP_ADD_MEMBERSHIP, IPV6_JOIN_GROUP,
/// MCAST_JOIN_GROUP (IPv4), MCAST_JOIN_SOURCE_GROUP (IPv4).
unsafe fn by_index(index: i32) -> [isize; 6] {
    let (a, b) = (sock(false), sock(true));
    let i = index.to_ne_bytes();
    let mut mreqn = [0u8; 12];
    put(&mut mreqn, 8, &i);
    let mif = set(a, 0, 32, &mreqn);
    let mif6 = set(b, 41, 17, &i);
    put(&mut mreqn, 0, &GROUP);
    let add = set(a, 0, 35, &mreqn);
    let mut m6 = [0u8; 20];
    put(&mut m6, 0, &GROUP6);
    put(&mut m6, 16, &i);
    let add6 = set(b, 41, 20, &m6);
    let mut req = [0u8; 264];
    put(&mut req, 0, &i);
    req[8] = 2;
    put(&mut req, 12, &[239, 77, 1, 10]);
    let join = set(a, 0, 42, &req[..136]);
    put(&mut req, 12, &[239, 77, 1, 11]);
    req[136] = 2;
    put(&mut req, 140, &[192, 0, 2, 1]);
    let source = set(a, 0, 46, &req);
    close(a as i32);
    close(b as i32);
    [mif, mif6, add, add6, join, source]
}

/// ioctl on "interface number `n`" for its name, then its address or flags.
unsafe fn ifreq(s: isize, n: i32, op: usize) -> Option<[u8; 40]> {
    let mut r = [0u8; 40];
    put(&mut r, 16, &n.to_ne_bytes());
    if syscall3(IOCTL, s as usize, 0x8910, r.as_mut_ptr() as usize) != 0 { return None; } // SIOCGIFNAME
    r[16..].fill(0);
    if syscall3(IOCTL, s as usize, op, r.as_mut_ptr() as usize) != 0 { return None; }
    Some(r)
}

/// Is one of the groups used here in the initial namespace's IGMP list?
unsafe fn listed() -> bool {
    let fd = open(b"/proc/net/igmp\0".as_ptr(), O_RDONLY, 0);
    if fd < 0 { return true; }
    let mut b = [0u8; 4096];
    let mut n = 0usize;
    while n < b.len() {
        let r = read(fd, b.as_mut_ptr().add(n), b.len() - n);
        if r <= 0 { break; }
        n += r as usize;
    }
    close(fd);
    b[..n].windows(6).any(|w| w == b"014DEF")
}

unsafe fn inside(host: &[Option<[u8; 4]>; 24]) -> i32 {
    if syscall1(UNSHARE, CLONE_NEWNET) != 0 { return 1; }
    let s = sock(false);
    let mut r = [0u8; 40];
    put(&mut r, 0, b"lo");
    r[16] = 1; // IFF_UP
    if syscall3(IOCTL, s as usize, 0x8914, r.as_mut_ptr() as usize) != 0 { return 2; } // SIOCSIFFLAGS
    // Its own lo works, and reads back as interface 1.
    if by_index(1) != [0; 6] { return 3; }
    let s6 = sock(true);
    let (mut v, mut l) = (0i32, 4u32);
    if set(s6, 41, 17, &1i32.to_ne_bytes()) != 0
        || syscall6(GETSOCKOPT, s6 as usize, 41, 17, &mut v as *mut i32 as usize, &mut l as *mut u32 as usize, 0) != 0 || v != 1 { return 4; }
    // Everything else does not exist here.
    for i in (2..=70).chain([-1, i32::MAX]) {
        if by_index(i) != [EADDRNOTAVAIL, ENODEV, ENODEV, ENODEV, ENODEV, ENODEV] { return 5; }
    }
    for a in host.iter().flatten() {
        let mut mreq = [0u8; 8];
        put(&mut mreq, 0, &GROUP);
        put(&mut mreq, 4, a);
        if set(s, 0, 32, a) != EADDRNOTAVAIL || set(s, 0, 32, &mreq) != EADDRNOTAVAIL || set(s, 0, 35, &mreq) != ENODEV { return 6; }
        let mut src = [0u8; 12];
        put(&mut src, 0, &GROUP);
        put(&mut src, 4, a);
        put(&mut src, 8, &[192, 0, 2, 1]);
        if set(s, 0, 39, &src) != ENODEV { return 7; }
    }
    // No interface named: no route for the group.
    let mut mreq = [0u8; 8];
    put(&mut mreq, 0, &GROUP);
    if set(s, 0, 35, &mreq) != ENODEV { return 8; }
    let mut to = [0u8; 16];
    to[0] = 2; to[3] = 99;
    put(&mut to, 4, &GROUP);
    if syscall6(nr::SENDTO, s as usize, to.as_ptr() as usize, 4, 0, to.as_ptr() as usize, 16) != -101 { return 9; }
    0
}

pub unsafe fn run() -> i32 {
    if geteuid() != 0 { write(STDOUT_FILENO, b"mcastns: SKIP (not root)\n".as_ptr(), 25); return 0; }
    let mut fails = 0;
    let mut check = |name: &[u8], ok: bool| { report(name, ok); if !ok { fails += 1; } };
    let s = sock(false);
    let mut host: [Option<[u8; 4]>; 24] = [None; 24];
    let mut here = by_index(1)[0] == 0;
    for i in 2..24 {
        if let Some(r) = ifreq(s, i, 0x8915) { // SIOCGIFADDR
            let a = [r[20], r[21], r[22], r[23]];
            if a == [0; 4] || a[0] == 127 { continue; }
            host[i as usize] = Some(a);
            let r = by_index(i);
            here &= r[0] == 0 && r[2] == 0 && r[4] == 0 && r[5] == 0 && set(s, 0, 32, &a) == 0;
        }
    }
    close(s as i32);
    here &= by_index(99_999)[..2] == [EADDRNOTAVAIL, ENODEV];
    check(b"mcastns: interfaces of the own namespace\0", here && !listed());
    let pid = fork();
    if pid == 0 { exit(inside(&host)); }
    let mut st = -1i32;
    let ok = pid > 0 && wait4(pid, &mut st, 0, core::ptr::null_mut()) == pid && st == 0;
    if !ok { dbg1(b"mcastns: step %d failed\n\0", (st >> 8) as i64); }
    check(b"mcastns: a fresh namespace has its lo only\0", ok && !listed());
    fails
}
