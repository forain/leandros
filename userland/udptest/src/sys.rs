//! Result lines, clocks and thin wrappers over the socket calls that keep the raw return value and errno.
//! The cases read like the C calls they stand for: a file descriptor is a plain `c_int` closed by hand.

use std::ffi::CStr;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::Mutex;

pub use libc::{c_int, c_void, sockaddr, sockaddr_in, socklen_t};

static PASS: AtomicU32 = AtomicU32::new(0);
static FAIL: AtomicU32 = AtomicU32::new(0);
static SKIP: AtomicU32 = AtomicU32::new(0);
/// -x NAME (skipped cases), -o PREFIX (only these), -n N (repeats of udp_pmtud_want_frag).
pub static SKIPS: Mutex<Vec<String>> = Mutex::new(Vec::new());
pub static ONLY: Mutex<Option<String>> = Mutex::new(None);
pub static REPEAT_N: AtomicU32 = AtomicU32::new(1);

pub fn pass(n: &str) { println!("{n}: PASS"); PASS.fetch_add(1, Relaxed); }
pub fn skip(n: &str, why: &str) { println!("{n}: SKIP {why}"); SKIP.fetch_add(1, Relaxed); }
pub fn fail_(n: &str, why: std::fmt::Arguments) { println!("{n}: FAIL {why}"); FAIL.fetch_add(1, Relaxed); }
pub fn totals() -> (u32, u32, u32) { (PASS.load(Relaxed), FAIL.load(Relaxed), SKIP.load(Relaxed)) }

/// True if the case is not to run: not under -o, or named by -x (reported as SKIP).
pub fn skipped(n: &str) -> bool {
    if let Some(o) = ONLY.lock().unwrap().as_deref() { if !n.starts_with(o) { return true; } }
    if SKIPS.lock().unwrap().iter().any(|s| s == n) { skip(n, "(-x)"); return true; }
    false
}

pub fn errno() -> i32 { std::io::Error::last_os_error().raw_os_error().unwrap_or(0) }
pub fn set_errno(e: i32) { unsafe { *libc::__errno_location() = e } }
pub fn strerror(e: i32) -> String { unsafe { CStr::from_ptr(libc::strerror(e)) }.to_string_lossy().into_owned() }
pub fn euid() -> i32 { unsafe { libc::geteuid() as i32 } }

pub fn now_ms() -> i64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as i64 * 1000 + ts.tv_nsec as i64 / 1_000_000
}
pub fn msleep(ms: u64) { std::thread::sleep(std::time::Duration::from_millis(ms)) }

pub const SIN: socklen_t = std::mem::size_of::<sockaddr_in>() as socklen_t;
pub fn sp(a: &sockaddr_in) -> *const sockaddr { (a as *const sockaddr_in).cast() }
pub fn spm(a: &mut sockaddr_in) -> *mut sockaddr { (a as *mut sockaddr_in).cast() }
pub fn zeroed<T>() -> T { unsafe { std::mem::zeroed() } }

pub fn sin4(ip: &str, port: u16) -> sockaddr_in {
    let mut a: sockaddr_in = zeroed();
    a.sin_family = libc::AF_INET as _;
    a.sin_port = port.to_be();
    // An address that does not parse stays 0.0.0.0, as with inet_pton.
    if let Ok(ip) = ip.parse::<std::net::Ipv4Addr>() { a.sin_addr.s_addr = u32::from(ip).to_be(); }
    a
}
/// inet_ntoa of a network-order address.
pub fn ntoa(s_addr: u32) -> String { std::net::Ipv4Addr::from(u32::from_be(s_addr)).to_string() }
pub fn port_of(a: &sockaddr_in) -> u16 { u16::from_be(a.sin_port) }

pub fn socket(d: c_int, t: c_int, p: c_int) -> c_int { unsafe { libc::socket(d, t, p) } }
pub fn close(fd: c_int) { unsafe { libc::close(fd); } }
pub fn bind_in(fd: c_int, a: &sockaddr_in) -> c_int { unsafe { libc::bind(fd, sp(a), SIN) } }
pub fn connect_in(fd: c_int, a: &sockaddr_in) -> c_int { unsafe { libc::connect(fd, sp(a), SIN) } }
pub fn listen(fd: c_int, n: c_int) -> c_int { unsafe { libc::listen(fd, n) } }
pub fn accept(fd: c_int) -> c_int { unsafe { libc::accept(fd, std::ptr::null_mut(), std::ptr::null_mut()) } }
pub fn shutdown(fd: c_int, how: c_int) -> c_int { unsafe { libc::shutdown(fd, how) } }
pub fn recv(fd: c_int, b: &mut [u8], fl: c_int) -> isize { unsafe { libc::recv(fd, b.as_mut_ptr().cast(), b.len(), fl) } }
pub fn send(fd: c_int, b: &[u8], fl: c_int) -> isize { unsafe { libc::send(fd, b.as_ptr().cast(), b.len(), fl) } }
pub fn send_to(fd: c_int, b: &[u8], to: &sockaddr_in) -> isize { unsafe { libc::sendto(fd, b.as_ptr().cast(), b.len(), 0, sp(to), SIN) } }
/// getsockname; the zeroed address if it fails.
pub fn sockname(fd: c_int) -> sockaddr_in {
    let (mut a, mut l): (sockaddr_in, socklen_t) = (zeroed(), SIN);
    unsafe { libc::getsockname(fd, spm(&mut a), &mut l) };
    a
}
/// getpeername: (result, address).
pub fn peername(fd: c_int) -> (c_int, sockaddr_in) {
    let (mut a, mut l): (sockaddr_in, socklen_t) = (zeroed(), SIN);
    let r = unsafe { libc::getpeername(fd, spm(&mut a), &mut l) };
    (r, a)
}
pub fn setopt<T>(fd: c_int, lvl: c_int, opt: c_int, v: &T) -> c_int {
    unsafe { libc::setsockopt(fd, lvl, opt, (v as *const T).cast(), std::mem::size_of::<T>() as socklen_t) }
}
pub fn seti(fd: c_int, lvl: c_int, opt: c_int, v: c_int) -> c_int { setopt(fd, lvl, opt, &v) }
/// getsockopt of an int: (result, value); the value starts as -1.
pub fn geti(fd: c_int, lvl: c_int, opt: c_int) -> (c_int, c_int) {
    let (mut v, mut l) = (-1i32, 4 as socklen_t);
    let r = unsafe { libc::getsockopt(fd, lvl, opt, (&mut v as *mut c_int).cast::<c_void>(), &mut l) };
    (r, v)
}
/// ioctl(FIONREAD): the value starts as -1.
pub fn fionread(fd: c_int) -> c_int {
    let mut q: c_int = -1;
    unsafe { libc::ioctl(fd, libc::FIONREAD as _, &mut q) };
    q
}
pub fn set_nonblock(fd: c_int, on: bool) {
    unsafe {
        let f = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, if on { f | libc::O_NONBLOCK } else { f & !libc::O_NONBLOCK });
    }
}

/// A UDP socket bound to ip:port (port 0 = any); its address in *out. -1 on error.
pub fn udp_bound(ip: &str, port: u16, out: Option<&mut sockaddr_in>) -> c_int {
    let fd = socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
    if fd < 0 { return -1; }
    let mut a = sin4(ip, port);
    if bind_in(fd, &a) < 0 { close(fd); return -1; }
    a = sockname(fd);
    if let Some(o) = out { *o = a; }
    fd
}

/// poll one fd for `ev` up to ms; revents or 0.
pub fn wait_ev(fd: c_int, ev: i16, ms: c_int) -> i16 {
    let mut p = libc::pollfd { fd, events: ev, revents: 0 };
    if unsafe { libc::poll(&mut p, 1, ms) } > 0 { p.revents } else { 0 }
}
pub fn epoll_add(ep: c_int, fd: c_int, events: u32) {
    let mut ev = libc::epoll_event { events, u64: fd as u64 };
    unsafe { libc::epoll_ctl(ep, libc::EPOLL_CTL_ADD, fd, &mut ev) };
}
/// epoll_wait up to ms; the event mask of the first event, 0 if none.
pub fn ep_wait(ep: c_int, ms: c_int) -> u32 {
    let mut e = [libc::epoll_event { events: 0, u64: 0 }; 4];
    let n = unsafe { libc::epoll_wait(ep, e.as_mut_ptr(), 4, ms) };
    if n > 0 { e[0].events } else { 0 }
}
/// How many of `rounds` epoll_wait(ep, 10 ms) calls returned an event.
pub fn ep_refires(ep: c_int, rounds: i32) -> i32 { (0..rounds).filter(|_| ep_wait(ep, 10) != 0).count() as i32 }
/// Wait up to ms for an event that has `bit` set.
pub fn ep_until(ep: c_int, bit: u32, ms: i64) -> bool {
    let end = now_ms() + ms;
    while now_ms() < end { if ep_wait(ep, 50) & bit != 0 { return true; } }
    false
}
pub fn drain(fd: c_int) -> i32 {
    let mut b = vec![0u8; 65536];
    let mut k = 0;
    while recv(fd, &mut b, libc::MSG_DONTWAIT) >= 0 { k += 1; }
    k
}
/// recv into `b` as a C string: the length, or -1 when nothing came in `ms`.
pub fn recv_str(fd: c_int, b: &mut [u8], ms: c_int) -> i32 {
    if wait_ev(fd, libc::POLLIN, ms) & libc::POLLIN == 0 { return -1; }
    let n = b.len() - 1;
    let k = recv(fd, &mut b[..n], libc::MSG_DONTWAIT);
    if k < 0 { return -1; }
    b[k as usize] = 0;
    k as i32
}
/// The C string at the start of `b`.
pub fn cs(b: &[u8]) -> String {
    let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..n]).into_owned()
}

pub fn csum(d: &[u8]) -> u16 {
    let mut s: u32 = 0;
    let mut i = 0;
    while i + 1 < d.len() { s += (d[i] as u32) << 8 | d[i + 1] as u32; i += 2; }
    if d.len() & 1 != 0 { s += (d[d.len() - 1] as u32) << 8; }
    while s >> 16 != 0 { s = (s & 0xffff) + (s >> 16); }
    !s as u16
}

pub fn bind_with(ty: c_int, ip: &str, port: u16, reuseaddr: bool, reuseport: bool, err: &mut i32) -> c_int {
    let fd = socket(libc::AF_INET, ty, 0);
    if reuseaddr { seti(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1); }
    if reuseport { seti(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, 1); }
    if bind_in(fd, &sin4(ip, port)) < 0 { *err = errno(); close(fd); return -1; }
    *err = 0;
    fd
}
pub fn free_port(ty: c_int) -> u16 {
    let fd = socket(libc::AF_INET, ty, 0);
    bind_in(fd, &sin4("127.0.0.1", 0));
    let a = sockname(fd);
    close(fd);
    port_of(&a)
}

pub const SOL_UDP: c_int = 17;
pub const UDP_SEGMENT: c_int = 103;
pub const UDP_GRO: c_int = 104;
pub const IP_RECVTOS: c_int = 13;
pub const IP_MULTICAST_ALL: c_int = 49;

/// inet_pton: the address in network order (0 if it does not parse).
pub fn pton(s: &str) -> u32 { s.parse::<std::net::Ipv4Addr>().map_or(0, |a| u32::from(a).to_be()) }
pub fn in_addr(s: &str) -> libc::in_addr { libc::in_addr { s_addr: pton(s) } }
pub fn so_error(fd: c_int) -> c_int {
    let (r, e) = geti(fd, libc::SOL_SOCKET, libc::SO_ERROR);
    if r < 0 { -1 } else { e }
}

/// struct ifreq as bytes: the 16-byte name, then the union (flags at 16, a sockaddr_in at 16).
pub struct Ifr(pub [u8; 40]);
impl Ifr {
    pub fn new(name: &str) -> Ifr { let mut b = [0u8; 40]; b[..name.len()].copy_from_slice(name.as_bytes()); Ifr(b) }
    pub fn name(&self) -> String { cs(&self.0[..16]) }
    pub fn set_flags(&mut self, f: i16) { self.0[16..18].copy_from_slice(&f.to_ne_bytes()); }
    pub fn flags(&self) -> i16 { i16::from_ne_bytes([self.0[16], self.0[17]]) }
    pub fn set_addr(&mut self, ip: &str) {
        self.0[16..18].copy_from_slice(&(libc::AF_INET as u16).to_ne_bytes());
        self.0[20..24].copy_from_slice(&pton(ip).to_ne_bytes());
    }
    pub fn ioctl(&mut self, fd: c_int, req: u64) -> c_int { unsafe { libc::ioctl(fd, req as _, self.0.as_mut_ptr()) } }
}
pub fn pipe() -> Option<[c_int; 2]> { let mut p = [0; 2]; (unsafe { libc::pipe(p.as_mut_ptr()) } == 0).then_some(p) }
pub fn write_fd(fd: c_int, b: &[u8]) -> isize { unsafe { libc::write(fd, b.as_ptr().cast(), b.len()) } }
pub fn read_fd(fd: c_int, b: &mut [u8]) -> isize { unsafe { libc::read(fd, b.as_mut_ptr().cast(), b.len()) } }
pub fn open(path: &str, flags: c_int) -> c_int { let p = std::ffi::CString::new(path).unwrap(); unsafe { libc::open(p.as_ptr(), flags) } }
pub fn waitpid(pid: libc::pid_t) { unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0); } }
/// A sendmsg-less IPv6 socket address.
pub fn sin6(ip: &str, port: u16) -> libc::sockaddr_in6 {
    let mut a: libc::sockaddr_in6 = zeroed();
    a.sin6_family = libc::AF_INET6 as _;
    a.sin6_port = port.to_be();
    a.sin6_addr.s6_addr = ip.parse::<std::net::Ipv6Addr>().map_or([0; 16], |a| a.octets());
    a
}
pub const SIN6: socklen_t = std::mem::size_of::<libc::sockaddr_in6>() as socklen_t;
pub fn sp6(a: &libc::sockaddr_in6) -> *const sockaddr { (a as *const libc::sockaddr_in6).cast() }
pub fn bind6(fd: c_int, a: &libc::sockaddr_in6) -> c_int { unsafe { libc::bind(fd, sp6(a), SIN6) } }
pub fn connect6(fd: c_int, a: &libc::sockaddr_in6) -> c_int { unsafe { libc::connect(fd, sp6(a), SIN6) } }
pub fn sendto6(fd: c_int, b: &[u8], a: &libc::sockaddr_in6) -> isize { unsafe { libc::sendto(fd, b.as_ptr().cast(), b.len(), 0, sp6(a), SIN6) } }
pub fn sockname6(fd: c_int) -> libc::sockaddr_in6 {
    let (mut a, mut l): (libc::sockaddr_in6, socklen_t) = (zeroed(), SIN6);
    unsafe { libc::getsockname(fd, (&mut a as *mut libc::sockaddr_in6).cast(), &mut l) };
    a
}
/// getsockopt of an int that starts as `init`: (result, value).
pub fn geti_from(fd: c_int, lvl: c_int, opt: c_int, init: c_int) -> (c_int, c_int) {
    let (mut v, mut l) = (init, 4 as socklen_t);
    let r = unsafe { libc::getsockopt(fd, lvl, opt, (&mut v as *mut c_int).cast::<c_void>(), &mut l) };
    (r, v)
}
pub fn poll1(fd: c_int, ms: c_int) -> bool { wait_ev(fd, libc::POLLIN, ms) != 0 }
