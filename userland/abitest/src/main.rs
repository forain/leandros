//! abitest — system calls that take an option number (setsockopt, prctl,
//! madvise) answer for one this kernel does not have the way Linux does:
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
    pub const MADVISE: i64 = 28;
    pub const SOCKET: i64 = 41;
    pub const SETSOCKOPT: i64 = 54;
    pub const GETSOCKOPT: i64 = 55;
    pub const PRCTL: i64 = 157;
}
#[cfg(target_arch = "aarch64")]
mod nr {
    pub const MMAP: i64 = 222;
    pub const CLOSE: i64 = 57;
    pub const MADVISE: i64 = 233;
    pub const SOCKET: i64 = 198;
    pub const SETSOCKOPT: i64 = 208;
    pub const GETSOCKOPT: i64 = 209;
    pub const PRCTL: i64 = 167;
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
const SOL_TCP: i64 = 6;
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
    check(b"madv_willneed\0", sc(nr::MADVISE, p, 4096, 3, 0, 0), 0);
    check(b"madv_free\0", sc(nr::MADVISE, p, 4096, 8, 0, 0), 0);
}

unsafe fn prctl() {
    check(b"prctl_user_dispatch\0", sc(nr::PRCTL, 59, 1, 0, 0, 0), EINVAL);
}

#[no_mangle]
pub unsafe extern "C" fn main(_argc: i32, _argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    sockets();
    madvise();
    prctl();
    let n = FAILED;
    printf(b"abitest: %d failed\n\0".as_ptr(), n);
    n
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    unsafe { exit(134) }
}
