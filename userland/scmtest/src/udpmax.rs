//! `scmtest udpmax` — largest UDP datagram per family (lane kbound2).
//!
//! An AF_INET6 socket sends 65527 bytes to an IPv6 destination but only
//! 65507 to an IPv4 or v4-mapped one (Linux: the IPv4 limit applies); one
//! more byte is EMSGSIZE. Checked via sendto, sendmsg and a UDP_SEGMENT send.
//! Prints "udp_maxdgram: PASS|FAIL" plus a detail line on failure.

use super::*;

#[cfg(target_arch = "aarch64")] const NR_SETSOCKOPT: usize = 208;
#[cfg(target_arch = "x86_64")]  const NR_SETSOCKOPT: usize = 54;
#[cfg(target_arch = "aarch64")] const NR_BIND: usize = 200;
#[cfg(target_arch = "x86_64")]  const NR_BIND: usize = 49;
#[cfg(target_arch = "aarch64")] const NR_SOCKET: usize = 198;
#[cfg(target_arch = "x86_64")]  const NR_SOCKET: usize = 41;
#[cfg(target_arch = "aarch64")] const NR_GETSOCKNAME: usize = 204;
#[cfg(target_arch = "x86_64")]  const NR_GETSOCKNAME: usize = 51;

const AF_INET6: i32 = 10;
const SOL_SOCKET_: i32 = 1;
const SO_RCVBUF: i32 = 8;
const SOL_UDP: i32 = 17;
const UDP_SEGMENT: i32 = 103;
const EMSGSIZE: isize = 90;

#[repr(C)]
#[derive(Clone, Copy)]
struct sockaddr_in6 {
    family: u16,
    port: u16,
    flow: u32,
    addr: [u8; 16],
    scope: u32,
}

static mut DATA: [u8; 65536] = [0; 65536];
static mut RX: [u8; 65536] = [0; 65536];

unsafe fn setopt(fd: i32, lvl: i32, name: i32, v: i32) {
    let v = v;
    syscall5_(NR_SETSOCKOPT, fd as usize, lvl as usize, name as usize, &v as *const i32 as usize, 4);
}
unsafe fn syscall5_(n: usize, a: usize, b: usize, c: usize, d: usize, e: usize) -> isize {
    syscall6(n, a, b, c, d, e, 0)
}

/// 0 on success of all `n` bytes, else the errno (or -1 for a short send).
unsafe fn send_one(s: i32, to: &sockaddr_in6, n: usize, mode: u32, seg: i32) -> isize {
    if seg != 0 { setopt(s, SOL_UDP, UDP_SEGMENT, seg); }
    let dp = core::ptr::addr_of_mut!(DATA) as *mut u8;
    let r = if mode == 0 {
        syscall6(nr::SENDTO, s as usize, dp as usize, n, 0, to as *const _ as usize, 28)
    } else {
        let mut iv = [iovec { iov_base: dp, iov_len: n / 2 },
                      iovec { iov_base: dp.add(n / 2), iov_len: n - n / 2 }];
        let m = msghdr { msg_name: to as *const _ as *mut u8, msg_namelen: 28, msg_iov: iv.as_mut_ptr(),
                         msg_iovlen: 2, msg_control: core::ptr::null_mut(), msg_controllen: 0, msg_flags: 0 };
        syscall3(SYS_SENDMSG, s as usize, &m as *const _ as usize, 0)
    };
    if seg != 0 { setopt(s, SOL_UDP, UDP_SEGMENT, 0); }
    if r == n as isize { 0 } else if r < 0 { -r } else { -1 }
}

/// Largest datagram received (0: none), emptying the queue.
unsafe fn drain(r: i32) -> isize {
    let rp = core::ptr::addr_of_mut!(RX) as *mut u8;
    let mut max = 0;
    // Loopback delivery may lag a poll tick: give it a moment, then drain.
    sleep_ms(30);
    loop {
        let n = syscall6(nr::RECVFROM, r as usize, rp as usize, 65536, MSG_DONTWAIT as usize, 0, 0);
        if n <= 0 { return max; }
        if n > max { max = n; }
    }
}

pub unsafe fn run() -> i32 {
    let s = syscall3(NR_SOCKET, AF_INET6 as usize, SOCK_DGRAM as usize, 0) as i32;
    let r = syscall3(NR_SOCKET, AF_INET6 as usize, SOCK_DGRAM as usize, 0) as i32;
    if s < 0 || r < 0 { report(b"udp_maxdgram\0", false); dbg0(b"udp_maxdgram: socket(AF_INET6) failed\n\0"); return 1; }
    setopt(r, SOL_SOCKET_, SO_RCVBUF, 1 << 20);
    let mut a = sockaddr_in6 { family: AF_INET6 as u16, port: 0, flow: 0, addr: [0; 16], scope: 0 };
    a.addr[15] = 1; // ::1
    let mut al = 28u32;
    if syscall3(NR_BIND, r as usize, &a as *const _ as usize, 28) != 0
        || syscall3(NR_GETSOCKNAME, r as usize, &mut a as *mut _ as usize, &mut al as *mut u32 as usize) != 0 {
        report(b"udp_maxdgram\0", false);
        dbg0(b"udp_maxdgram: setup (bind ::1) failed\n\0");
        return 1;
    }
    let mut m = a;
    m.addr = [0; 16];
    m.addr[10] = 0xff; m.addr[11] = 0xff; m.addr[12] = 127; m.addr[15] = 1; // ::ffff:127.0.0.1
    let cases: [(&[u8], &sockaddr_in6, usize); 2] = [(b"v6\0", &a, 65527), (b"v4mapped\0", &m, 65507)];
    let modes: [&[u8]; 3] = [b"sendto\0", b"sendmsg\0", b"gso\0"];
    let mut bad = 0;
    for (nm, to, lim) in cases.iter() {
        for md in 0..3u32 {
            let (mode, seg) = if md == 2 { (1, 1400) } else { (md, 0) };
            let e = send_one(s, to, *lim, mode, seg);
            if e != 0 { bad += 1; printf(b"udp_maxdgram: %s %s %d: errno %d\n\0".as_ptr(), nm.as_ptr() as u64, modes[md as usize].as_ptr() as u64, *lim as u64, e as u64); }
            let got = drain(r);
            // Only v6 reaches the ::1 socket (judged above); v4-mapped delivery is reported only.
            // A maximum-size ::1 datagram must arrive whole (Linux reassembles a 65535-byte IPv6 payload).
            if md < 2 && nm[0] == b'v' && nm[1] == b'6' && nm[2] == 0 && got != *lim as isize {
                bad += 1;
                printf(b"udp_maxdgram: v6 %s %d: received %d, want the whole datagram\n\0".as_ptr(), modes[md as usize].as_ptr() as u64, *lim as u64, got as u64, 0);
            }
            if md < 2 { printf(b"udp_maxdgram: %s %s %d: received %d\n\0".as_ptr(), nm.as_ptr() as u64, modes[md as usize].as_ptr() as u64, *lim as u64, got as u64); }
            let e = send_one(s, to, *lim + 1, mode, seg);
            if e != EMSGSIZE { bad += 1; printf(b"udp_maxdgram: %s %s %d: got %d want EMSGSIZE\n\0".as_ptr(), nm.as_ptr() as u64, modes[md as usize].as_ptr() as u64, (*lim + 1) as u64, e as u64); }
        }
    }
    // Connected to a v4-mapped peer (no address in the send): the IPv4 limit
    // holds for a UDP_SEGMENT send too.
    if syscall3(nr::CONNECT, s as usize, &m as *const _ as usize, 28) != 0 { bad += 1; dbg0(b"udp_maxdgram: connect v4mapped failed\n\0"); }
    setopt(s, SOL_UDP, UDP_SEGMENT, 1400);
    let e = syscall6(nr::SENDTO, s as usize, core::ptr::addr_of_mut!(DATA) as usize, 65508, 0, 0, 0);
    if e != -EMSGSIZE { bad += 1; printf(b"udp_maxdgram: connected v4mapped gso 65508: got %d want EMSGSIZE\n\0".as_ptr(), e as u64, 0, 0, 0); }
    syscall1(nr::CLOSE, r as usize); syscall1(nr::CLOSE, s as usize);
    report(b"udp_maxdgram\0", bad == 0);
    bad
}
