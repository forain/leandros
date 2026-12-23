//! abitest — system calls that take an option number (setsockopt, prctl,
//! madvise, fcntl) answer for one this kernel does not have the way Linux does:
//! with an errno, so that the caller takes the fallback it has.
//!
//!   abitest              all cases
//!
//! Each case prints "<name>: PASS" or "<name>: FAIL (got N, want M)"; the exit
//! status is the number of failures. All values are the raw kernel's -errno.

#![no_std]
#![no_main]
#![feature(c_variadic)]

#[path = "../../muslrt/rt.rs"]
mod rt;
use rt::raw_syscall;

extern "C" {
    fn printf(f: *const u8, ...) -> i32;
    fn exit(status: i32) -> !;
}

#[cfg(target_arch = "x86_64")]
mod nr {
    pub const MMAP: i64 = 9;
    pub const CLOSE: i64 = 3;
    pub const DUP: i64 = 32;
    pub const DUP3: i64 = 292;
    pub const MADVISE: i64 = 28;
    pub const SOCKET: i64 = 41;
    pub const SETSOCKOPT: i64 = 54;
    pub const GETSOCKOPT: i64 = 55;
    pub const PRCTL: i64 = 157;
    pub const FCNTL: i64 = 72;
    pub const OPENAT: i64 = 257;
    pub const PRIO_MAX: i64 = 146;
    pub const IOCTL: i64 = 16;
    pub const UNSHARE: i64 = 272;
    pub const WRITE: i64 = 1;
    pub const CLONE: i64 = 56;
    pub const EXECVE: i64 = 59;
    pub const EXIT: i64 = 231;
    pub const WAIT4: i64 = 61;
    pub const UNLINKAT: i64 = 263;
    pub const PRIO_MIN: i64 = 147;
}
#[cfg(target_arch = "aarch64")]
mod nr {
    pub const MMAP: i64 = 222;
    pub const CLOSE: i64 = 57;
    pub const DUP: i64 = 23;
    pub const DUP3: i64 = 24;
    pub const MADVISE: i64 = 233;
    pub const SOCKET: i64 = 198;
    pub const SETSOCKOPT: i64 = 208;
    pub const GETSOCKOPT: i64 = 209;
    pub const PRCTL: i64 = 167;
    pub const FCNTL: i64 = 25;
    pub const OPENAT: i64 = 56;
    pub const PRIO_MAX: i64 = 125;
    pub const IOCTL: i64 = 29;
    pub const UNSHARE: i64 = 97;
    pub const WRITE: i64 = 64;
    pub const CLONE: i64 = 220;
    pub const EXECVE: i64 = 221;
    pub const EXIT: i64 = 94;
    pub const WAIT4: i64 = 260;
    pub const UNLINKAT: i64 = 35;
    pub const PRIO_MIN: i64 = 126;
}

const ENOENT: i64 = -2;
const EBADF: i64 = -9;
const EFAULT: i64 = -14;
const EINVAL: i64 = -22;
const ENOPROTOOPT: i64 = -92;
const EOPNOTSUPP: i64 = -95;

const AF_UNIX: i64 = 1;
const AF_INET: i64 = 2;
const AF_INET6: i64 = 10;
const SOCK_STREAM: i64 = 1;
const SOCK_DGRAM: i64 = 2;
const SOL_IP: i64 = 0;
const SOL_SOCKET: i64 = 1;
const SOL_TCP: i64 = 6;
const SOL_UDP: i64 = 17;
const SOL_IPV6: i64 = 41;
const SOL_TLS: i64 = 282;

static mut FAILED: i32 = 0;

unsafe fn sc(n: i64, a: i64, b: i64, c: i64, d: i64, e: i64) -> i64 { raw_syscall(n, [a, b, c, d, e, 0]) }

/// `name` is NUL-terminated.
unsafe fn check(name: &[u8], got: i64, want: i64) {
    if got == want {
        printf(b"%s: PASS\n\0".as_ptr(), name.as_ptr());
    } else {
        FAILED += 1;
        printf(b"%s: FAIL (got %ld, want %ld)\n\0".as_ptr(), name.as_ptr(), got, want);
    }
}

/// setsockopt with an argument of `len` zero-padded bytes.
unsafe fn set(fd: i64, level: i64, opt: i64, val: &[u8], len: usize) -> i64 {
    let mut b = [0u8; 256];
    b[..val.len()].copy_from_slice(val);
    sc(nr::SETSOCKOPT, fd, level, opt, b.as_ptr() as i64, len as i64)
}

unsafe fn sockets() {
    let tcp = sc(nr::SOCKET, AF_INET, SOCK_STREAM, 0, 0, 0);
    let tcp6 = sc(nr::SOCKET, AF_INET6, SOCK_STREAM, 0, 0, 0);
    let udp = sc(nr::SOCKET, AF_INET, SOCK_DGRAM, 0, 0, 0);
    let unix = sc(nr::SOCKET, AF_UNIX, SOCK_STREAM, 0, 0, 0);
    check(b"sock_open\0", (tcp < 0 || tcp6 < 0 || udp < 0 || unix < 0) as i64, 0);

    // A protocol name that is not registered.
    check(b"tcp_ulp_name\0", set(tcp, SOL_TCP, 31, b"abitest", 7), ENOENT);
    check(b"tcp_ulp_empty\0", set(tcp, SOL_TCP, 31, b"", 0), EINVAL);
    let mut buf = [0xffu8; 16];
    let mut len: i32 = 16;
    let r = sc(nr::GETSOCKOPT, tcp, SOL_TCP, 31, buf.as_mut_ptr() as i64, &mut len as *mut i32 as i64);
    check(b"tcp_ulp_get\0", if r == 0 { len as i64 } else { r }, 0);
    check(b"tls_level_tcp\0", set(tcp, SOL_TLS, 1, b"", 40), ENOPROTOOPT);
    check(b"tls_level_tcp6\0", set(tcp6, SOL_TLS, 2, b"", 40), ENOPROTOOPT);
    check(b"tls_level_udp\0", set(udp, SOL_TLS, 1, b"", 40), ENOPROTOOPT);
    check(b"tls_level_unix\0", set(unix, SOL_TLS, 1, b"", 40), EOPNOTSUPP);
    check(b"tls_level_badfd\0", set(999, SOL_TLS, 1, b"", 40), EBADF);
    // What still works has to.
    check(b"tcp_nodelay\0", set(tcp, SOL_TCP, 1, &[1, 0, 0, 0], 4), 0);
    check(b"tcp_nodelay_fault\0", sc(nr::SETSOCKOPT, tcp, SOL_TCP, 1, 8, 4), EFAULT);
    check(b"ip_policy\0", set(tcp, SOL_IP, 17, b"", 168), ENOPROTOOPT);
    check(b"ipv6_policy\0", set(tcp6, SOL_IPV6, 35, b"", 168), ENOPROTOOPT);
    // Options with an effect that is not there.
    for (name, fd, level, opt, want) in [
        (&b"so_bindtodevice\0"[..], udp, SOL_SOCKET, 25, ENOPROTOOPT),
        (&b"so_detach_filter\0"[..], udp, SOL_SOCKET, 27, ENOENT),
        (&b"so_peek_off\0"[..], tcp, SOL_SOCKET, 42, EOPNOTSUPP),
        (&b"so_attach_bpf\0"[..], udp, SOL_SOCKET, 50, ENOPROTOOPT),
        (&b"so_zerocopy\0"[..], tcp, SOL_SOCKET, 60, ENOPROTOOPT),
        (&b"so_type_readonly\0"[..], tcp, SOL_SOCKET, 3, ENOPROTOOPT),
        (&b"ip_transparent\0"[..], tcp, SOL_IP, 19, ENOPROTOOPT),
        (&b"ip_hdrincl\0"[..], udp, SOL_IP, 3, ENOPROTOOPT),
        (&b"ipv6_hopopts\0"[..], tcp6, SOL_IPV6, 54, ENOPROTOOPT),
        (&b"tcp_md5sig\0"[..], tcp, SOL_TCP, 14, ENOPROTOOPT),
        (&b"tcp_repair\0"[..], tcp, SOL_TCP, 19, ENOPROTOOPT),
        (&b"udp_cork\0"[..], udp, SOL_UDP, 1, ENOPROTOOPT),
        // Hints: accepted.
        (&b"so_priority\0"[..], udp, SOL_SOCKET, 12, 0),
        (&b"so_rcvbuf\0"[..], unix, SOL_SOCKET, 8, 0),
        (&b"so_linger\0"[..], tcp, SOL_SOCKET, 13, 0),
        (&b"tcp_cork\0"[..], tcp, SOL_TCP, 3, 0),
        (&b"tcp_quickack\0"[..], tcp, SOL_TCP, 12, 0),
        (&b"ip_freebind\0"[..], udp, SOL_IP, 15, 0),
    ] {
        check(name, set(fd, level, opt, &[1, 0, 0, 0], 8), want);
    }
    // No device name: not bound to one.
    check(b"so_bindtodevice_none\0", set(udp, SOL_SOCKET, 25, b"", 0), 0);
    check(b"fcntl_sock_getlease\0", sc(nr::FCNTL, tcp, 1025, 0, 0, 0), 2);
    check(b"fcntl_sock_setown\0", sc(nr::FCNTL, tcp, 8, 0, 0, 0), 0);
    check(b"fcntl_sock_getpipe\0", sc(nr::FCNTL, tcp, 1032, 0, 0, 0), EBADF);
    for fd in [tcp, tcp6, udp, unix] { sc(nr::CLOSE, fd, 0, 0, 0, 0); }
}

unsafe fn madvise() {
    // Two private anonymous pages, read+write.
    let p = raw_syscall(nr::MMAP, [0, 8192, 3, 0x22, -1, 0]);
    check(b"mmap\0", (p < 0) as i64, 0);
    if p < 0 { return; }
    for (name, advice) in [
        (&b"madv_remove\0"[..], 9), (&b"madv_wipeonfork\0"[..], 18), (&b"madv_keeponfork\0"[..], 19), (&b"madv_populate_read\0"[..], 22),
        (&b"madv_populate_write\0"[..], 23), (&b"madv_guard_install\0"[..], 102), (&b"madv_guard_remove\0"[..], 103),
    ] {
        check(name, sc(nr::MADVISE, p, 4096, advice, 0, 0), EINVAL);
    }
    *(p as *mut u8) = 7;
    check(b"madv_dontneed\0", sc(nr::MADVISE, p, 4096, 4, 0, 0), 0);
    check(b"madv_dontneed_zero\0", core::ptr::read_volatile(p as *const u8) as i64, 0);
    check(b"madv_collapse\0", sc(nr::MADVISE, p, 4096, 25, 0, 0), EINVAL);
    check(b"madv_hugepage\0", sc(nr::MADVISE, p, 4096, 14, 0, 0), 0);
    check(b"madv_unaligned\0", sc(nr::MADVISE, p + 1, 4096, 14, 0, 0), EINVAL);
    check(b"madv_len0\0", sc(nr::MADVISE, p, 0, 4, 0, 0), 0);
    check(b"madv_willneed\0", sc(nr::MADVISE, p, 4096, 3, 0, 0), 0);
    check(b"madv_free\0", sc(nr::MADVISE, p, 4096, 8, 0, 0), 0);
}

unsafe fn prctl() {
    check(b"prctl_user_dispatch\0", sc(nr::PRCTL, 59, 1, 0, 0, 0), EINVAL);
    check(b"prctl_set_mdwe\0", sc(nr::PRCTL, 65, 1, 0, 0, 0), EINVAL);
    check(b"prctl_tagged_addr\0", sc(nr::PRCTL, 56, 0, 0, 0, 0), EINVAL);
    check(b"prctl_sched_core\0", sc(nr::PRCTL, 62, 1, 0, 0, 0), EINVAL);
    check(b"prctl_set_timerslack\0", sc(nr::PRCTL, 29, 1, 0, 0, 0), 0);
    check(b"prctl_get_timerslack\0", (sc(nr::PRCTL, 30, 0, 0, 0, 0) > 0) as i64, 1);
    check(b"prctl_thp_disable\0", sc(nr::PRCTL, 41, 1, 0, 0, 0), 0);
}

unsafe fn fcntl() {
    let fd = sc(nr::OPENAT, -100, b"/dev/null\0".as_ptr() as i64, 2, 0, 0);
    check(b"open_null\0", (fd < 0) as i64, 0);
    check(b"fcntl_setlease\0", sc(nr::FCNTL, fd, 1024, 0, 0, 0), EINVAL);
    check(b"fcntl_getlease\0", sc(nr::FCNTL, fd, 1025, 0, 0, 0), 2);
    check(b"fcntl_notify\0", sc(nr::FCNTL, fd, 1026, 1, 0, 0), EINVAL);
    check(b"fcntl_get_rw_hint\0", sc(nr::FCNTL, fd, 1035, 8, 0, 0), EINVAL);
    check(b"fcntl_badfd\0", sc(nr::FCNTL, 999, 1024, 0, 0, 0), EBADF);
    sc(nr::CLOSE, fd, 0, 0, 0, 0);
}

/// sched_get_priority_max/min by policy, as on Linux.
unsafe fn priorities() {
    for (name, policy, max, min) in [
        (&b"prio_other\0"[..], 0, 0, 0), (&b"prio_fifo\0"[..], 1, 99, 1), (&b"prio_rr\0"[..], 2, 99, 1),
        (&b"prio_idle\0"[..], 5, 0, 0), (&b"prio_unknown\0"[..], 77, EINVAL, EINVAL),
    ] {
        check(name, sc(nr::PRIO_MAX, policy, 0, 0, 0, 0), max);
        check(name, sc(nr::PRIO_MIN, policy, 0, 0, 0, 0), min);
    }
}

/// Programs whose program headers do not fit together are refused; the same
/// file with good ones runs. (Linux ends the process instead of ENOEXEC when it
/// finds out late: either way the program does not run.)
unsafe fn program_headers() {
    #[cfg(target_arch = "x86_64")]
    const CODE: [u8; 12] = [0xb8, 60, 0, 0, 0, 0x31, 0xff, 0x0f, 0x05, 0x90, 0x90, 0x90]; // exit(0)
    #[cfg(target_arch = "aarch64")]
    const CODE: [u8; 12] = [0, 0, 0x80, 0xd2, 0xa8, 0x0b, 0x80, 0xd2, 1, 0, 0, 0xd4];
    #[cfg(target_arch = "x86_64")]
    const MACHINE: u8 = 62;
    #[cfg(target_arch = "aarch64")]
    const MACHINE: u8 = 183;
    const VA: u64 = 0x40_0000;
    const LEN: usize = 8192;
    // Byte offsets in the file: e_phentsize, then the fields of the one header.
    const PHENTSIZE: usize = 54;
    const OFFSET: usize = 64 + 8;
    const VADDR: usize = 64 + 16;
    const FILESZ: usize = 64 + 32;
    const MEMSZ: usize = 64 + 40;
    let cases: [(&[u8], &[(usize, u64)], i64); 7] = [
        (b"exec_good\0", &[], 0),
        (b"exec_phentsize\0", &[(PHENTSIZE, 64)], 1),
        (b"exec_filesz_over_memsz\0", &[(MEMSZ, 200)], 1),
        (b"exec_no_memory\0", &[(MEMSZ, 0)], 1),
        (b"exec_filesz_end\0", &[(FILESZ, u64::MAX - 8), (MEMSZ, u64::MAX - 8)], 1),
        (b"exec_offset_end\0", &[(OFFSET, u64::MAX & !0xfff)], 1),
        (b"exec_vaddr_end\0", &[(VADDR, u64::MAX & !0xfff)], 1),
    ];
    for path in [b"/tmp/abitest-elf\0".as_ptr() as i64, b"/root/abitest-elf\0".as_ptr() as i64] {
        for (name, change, want) in cases {
            let mut f = [0u8; LEN];
            f[..7].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1]);
            f[16] = 2; f[18] = MACHINE; f[20] = 1;
            f[24..32].copy_from_slice(&(VA + 120).to_le_bytes()); // e_entry
            f[32] = 64; f[52] = 64; f[PHENTSIZE] = 56; f[56] = 1;
            f[64] = 1; f[68] = 5; // PT_LOAD, R|X
            f[VADDR..VADDR + 8].copy_from_slice(&VA.to_le_bytes());
            f[FILESZ..FILESZ + 8].copy_from_slice(&(LEN as u64).to_le_bytes());
            f[MEMSZ..MEMSZ + 8].copy_from_slice(&(LEN as u64).to_le_bytes());
            f[120..132].copy_from_slice(&CODE);
            for &(at, v) in change {
                let n = if at == PHENTSIZE { 2 } else { 8 };
                f[at..at + n].copy_from_slice(&v.to_le_bytes()[..n]);
            }
            sc(nr::UNLINKAT, -100, path, 0, 0, 0);
            let fd = sc(nr::OPENAT, -100, path, 0o101, 0o755, 0);
            if fd < 0 || sc(nr::WRITE, fd, f.as_ptr() as i64, LEN as i64, 0, 0) != LEN as i64 { check(name, fd.min(-1), 0); continue; }
            sc(nr::CLOSE, fd, 0, 0, 0, 0);
            let pid = sc(nr::CLONE, 17, 0, 0, 0, 0);
            if pid == 0 {
                let argv = [path, 0];
                let e = sc(nr::EXECVE, path, argv.as_ptr() as i64, argv[1..].as_ptr() as i64, 0, 0);
                sc(nr::EXIT, -e, 0, 0, 0, 0);
            }
            let mut st = -1i32;
            let w = sc(nr::WAIT4, pid, &mut st as *mut i32 as i64, 0, 0, 0);
            // 0: it ran. 1: refused with ENOEXEC, or ended before its first instruction.
            let got = if w != pid { w } else if st == 0 { 0 } else if st == 8 << 8 || st & 0x7f != 0 { 1 } else { st as i64 };
            check(name, got, want);
        }
        sc(nr::UNLINKAT, -100, path, 0, 0, 0);
    }
}

/// An interface ioctl works in the network namespace the socket was made in,
/// not in the one the caller is in. Leaves the caller in a new namespace: last.
unsafe fn socket_namespace() {
    const EPERM: i64 = -1;
    const SIOCGIFFLAGS: i64 = 0x8913;
    const SIOCSIFFLAGS: i64 = 0x8914;
    const CLONE_NEWNET: i64 = 0x4000_0000;
    let udp = || sc(nr::SOCKET, AF_INET, SOCK_DGRAM, 0, 0, 0);
    // IFF_UP of `lo`, or the errno.
    let up = |fd: i64| -> i64 {
        let mut r = [0u8; 40];
        r[..2].copy_from_slice(b"lo");
        let e = sc(nr::IOCTL, fd, SIOCGIFFLAGS, r.as_mut_ptr() as i64, 0, 0);
        if e != 0 { e } else { (r[16] & 1) as i64 }
    };
    let set_up = |fd: i64, on: u8| -> i64 {
        let mut r = [0u8; 40];
        r[..2].copy_from_slice(b"lo");
        r[16] = on;
        sc(nr::IOCTL, fd, SIOCSIFFLAGS, r.as_mut_ptr() as i64, 0, 0)
    };
    let s0 = udp();
    let first = up(s0);
    match sc(nr::UNSHARE, CLONE_NEWNET, 0, 0, 0, 0) {
        EPERM => { printf(b"netns_ioctl: SKIP (not allowed to make a namespace)\n\0".as_ptr()); return; }
        r => check(b"netns_unshare\0", r, 0),
    }
    let s1 = udp();
    check(b"netns_new_lo_down\0", up(s1), 0);
    check(b"netns_old_socket\0", up(s0), first);
    check(b"netns_unshare_2\0", sc(nr::UNSHARE, CLONE_NEWNET, 0, 0, 0, 0), 0);
    let s2 = udp();
    check(b"netns_set_up\0", set_up(s1, 1), 0);
    check(b"netns_set_there\0", up(s1), 1);
    check(b"netns_not_here\0", up(s2), 0);
    check(b"netns_set_down\0", set_up(s1, 0), 0);
    check(b"netns_down_there\0", up(s1), 0);
    check(b"netns_first_kept\0", up(s0), first);
    for s in [s0, s1, s2] { sc(nr::CLOSE, s, 0, 0, 0, 0); }
    check(b"netns_closed\0", up(s1), EBADF);
    // No terminal call either on a number that was never open.
    let mut t = [0u8; 64];
    check(b"ioctl_not_open\0", sc(nr::IOCTL, 900, 0x5401, t.as_mut_ptr() as i64, 0, 0), EBADF);
    // The same for a standard descriptor that was closed, and it works again after.
    let before = sc(nr::IOCTL, 0, 0x5401, t.as_mut_ptr() as i64, 0, 0);
    let keep = sc(nr::DUP, 0, 0, 0, 0, 0);
    if keep > 2 {
        sc(nr::CLOSE, 0, 0, 0, 0, 0);
        let closed = sc(nr::IOCTL, 0, 0x5401, t.as_mut_ptr() as i64, 0, 0);
        let vt = sc(nr::IOCTL, 0, 0x5603, t.as_mut_ptr() as i64, 0, 0);
        let back = sc(nr::DUP3, keep, 0, 0, 0, 0);
        sc(nr::CLOSE, keep, 0, 0, 0, 0);
        check(b"ioctl_stdin_closed\0", closed, EBADF);
        check(b"ioctl_stdin_closed_vt\0", vt, EBADF);
        check(b"ioctl_stdin_back\0", back, 0);
        check(b"ioctl_stdin_again\0", sc(nr::IOCTL, 0, 0x5401, t.as_mut_ptr() as i64, 0, 0), before);
    }
}

#[no_mangle]
pub unsafe extern "C" fn main(_argc: i32, _argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    sockets();
    madvise();
    prctl();
    fcntl();
    priorities();
    program_headers();
    socket_namespace();
    let n = FAILED;
    printf(b"abitest: %d failed\n\0".as_ptr(), n);
    n
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    unsafe { exit(134) }
}
