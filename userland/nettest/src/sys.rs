//! Result lines, clocks, and thin wrappers over the socket calls that keep the raw return value and errno.

use std::ffi::CStr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::time::Instant;

use libc::{c_int, c_void, sockaddr, sockaddr_in, socklen_t};

static PASS: AtomicU32 = AtomicU32::new(0);
static FAIL: AtomicU32 = AtomicU32::new(0);
static SKIP: AtomicU32 = AtomicU32::new(0);

pub fn pass(n: &str) { println!("{n}: PASS"); PASS.fetch_add(1, Relaxed); }
pub fn skip(n: &str, why: &str) { println!("{n}: SKIP {why}"); SKIP.fetch_add(1, Relaxed); }
pub fn fail(n: &str, why: impl std::fmt::Display) { println!("{n}: FAIL {why}"); FAIL.fetch_add(1, Relaxed); }
/// PASS, or FAIL with the reason a case came back with.
pub fn verdict(n: &str, r: Result<(), String>) { match r { Ok(()) => pass(n), Err(e) => fail(n, e) } }
pub fn totals() -> (u32, u32, u32) { (PASS.load(Relaxed), FAIL.load(Relaxed), SKIP.load(Relaxed)) }

pub fn errno() -> i32 { std::io::Error::last_os_error().raw_os_error().unwrap_or(0) }
pub fn clear_errno() { unsafe { *libc::__errno_location() = 0 } }
pub fn strerror(e: i32) -> String { unsafe { CStr::from_ptr(libc::strerror(e)) }.to_string_lossy().into_owned() }
pub fn last() -> String { strerror(errno()) }
/// The text for a call's result: its errno, or "-" when it succeeded.
pub fn err_or_dash(n: isize, e: i32) -> String { if n < 0 { strerror(e) } else { "-".into() } }

pub fn euid() -> i32 { unsafe { libc::geteuid() as i32 } }
pub fn pid() -> i32 { unsafe { libc::getpid() } }
pub fn ms_since(t: Instant) -> i64 { t.elapsed().as_millis() as i64 }
pub fn sleep_ms(ms: u64) { std::thread::sleep(std::time::Duration::from_millis(ms)) }

pub fn sin4(ip: &str, port: u16) -> sockaddr_in {
    let mut a: sockaddr_in = unsafe { std::mem::zeroed() };
    a.sin_family = libc::AF_INET as _;
    a.sin_port = port.to_be();
    // An address that does not parse stays 0.0.0.0, as with inet_pton.
    if let Ok(ip) = ip.parse::<std::net::Ipv4Addr>() { a.sin_addr.s_addr = u32::from(ip).to_be(); }
    a
}
pub fn ip_str(a: &sockaddr_in) -> String { std::net::Ipv4Addr::from(u32::from_be(a.sin_addr.s_addr)).to_string() }

/// A socket (closed on drop).
pub struct Sock(OwnedFd);
impl Sock {
    pub fn new(domain: c_int, ty: c_int, proto: c_int) -> Result<Sock, i32> {
        let fd = unsafe { libc::socket(domain, ty, proto) };
        if fd < 0 { Err(errno()) } else { Ok(Sock(unsafe { OwnedFd::from_raw_fd(fd) })) }
    }
    /// The socket `fd`, which nobody else closes.
    pub fn from_raw(fd: c_int) -> Sock { Sock(unsafe { OwnedFd::from_raw_fd(fd) }) }
    pub fn tcp() -> Result<Sock, i32> { Sock::new(libc::AF_INET, libc::SOCK_STREAM, 0) }
    pub fn udp() -> Result<Sock, i32> { Sock::new(libc::AF_INET, libc::SOCK_DGRAM, 0) }
    pub fn fd(&self) -> c_int { self.0.as_raw_fd() }
    pub fn bind(&self, a: &sockaddr_in) -> c_int { unsafe { libc::bind(self.fd(), sa(a), SIN) } }
    pub fn connect(&self, a: &sockaddr_in) -> c_int { unsafe { libc::connect(self.fd(), sa(a), SIN) } }
    pub fn listen(&self, n: c_int) -> c_int { unsafe { libc::listen(self.fd(), n) } }
    pub fn shutdown(&self, how: c_int) -> c_int { unsafe { libc::shutdown(self.fd(), how) } }
    pub fn accept(&self) -> Result<Sock, i32> {
        let fd = unsafe { libc::accept(self.fd(), std::ptr::null_mut(), std::ptr::null_mut()) };
        if fd < 0 { Err(errno()) } else { Ok(Sock(unsafe { OwnedFd::from_raw_fd(fd) })) }
    }
    pub fn send(&self, b: &[u8], flags: c_int) -> isize { unsafe { libc::send(self.fd(), b.as_ptr().cast(), b.len(), flags) } }
    pub fn sendto(&self, b: &[u8], to: &sockaddr_in) -> isize {
        unsafe { libc::sendto(self.fd(), b.as_ptr().cast(), b.len(), 0, sa(to), SIN) }
    }
    pub fn recv(&self, b: &mut [u8], flags: c_int) -> isize { unsafe { libc::recv(self.fd(), b.as_mut_ptr().cast(), b.len(), flags) } }
    /// poll() for `ev`; the return value and revents.
    pub fn poll(&self, ev: i16, ms: c_int) -> (c_int, i16) {
        let mut p = libc::pollfd { fd: self.fd(), events: ev, revents: 0 };
        let r = unsafe { libc::poll(&mut p, 1, ms) };
        (r, p.revents)
    }
    /// getsockname; None if it fails.
    pub fn local(&self) -> Option<sockaddr_in> {
        let mut a: sockaddr_in = unsafe { std::mem::zeroed() };
        let mut l = SIN;
        (unsafe { libc::getsockname(self.fd(), (&mut a as *mut sockaddr_in).cast(), &mut l) } == 0).then_some(a)
    }
    /// getpeername; None if it fails.
    pub fn peer(&self) -> Option<sockaddr_in> {
        let mut a: sockaddr_in = unsafe { std::mem::zeroed() };
        let mut l = SIN;
        (unsafe { libc::getpeername(self.fd(), (&mut a as *mut sockaddr_in).cast(), &mut l) } == 0).then_some(a)
    }
    pub fn local_port(&self) -> u16 { self.local().map_or(0, |a| u16::from_be(a.sin_port)) }
    /// getsockopt of an int: (result, value); the result is -2 if the kernel did not report optlen 4.
    pub fn geti(&self, lvl: c_int, opt: c_int) -> (c_int, c_int) {
        let (mut v, mut l) = (-1i32, 4 as socklen_t);
        let r = unsafe { libc::getsockopt(self.fd(), lvl, opt, (&mut v as *mut c_int).cast::<c_void>(), &mut l) };
        (if r == 0 && l != 4 { -2 } else { r }, v)
    }
    pub fn seti(&self, lvl: c_int, opt: c_int, v: c_int) -> c_int { self.seti_len(lvl, opt, v, 4) }
    pub fn seti_len(&self, lvl: c_int, opt: c_int, v: c_int, len: socklen_t) -> c_int {
        unsafe { libc::setsockopt(self.fd(), lvl, opt, (&v as *const c_int).cast::<c_void>(), len) }
    }
    /// Read until `b` is full, EOF or the deadline.
    pub fn read_some(&self, b: &mut [u8], ms: i64) -> isize {
        let (t0, mut got) = (Instant::now(), 0);
        while got < b.len() {
            let left = ms - ms_since(t0);
            if left <= 0 { break; }
            if self.poll(libc::POLLIN, left as c_int).0 <= 0 { continue; }
            let n = self.recv(&mut b[got..], libc::MSG_DONTWAIT);
            if n == 0 { break; }
            if n < 0 {
                if matches!(errno(), libc::EAGAIN | libc::EINTR) { continue; }
                return if got > 0 { got as isize } else { -1 };
            }
            got += n as usize;
        }
        got as isize
    }
}

const SIN: socklen_t = std::mem::size_of::<sockaddr_in>() as socklen_t;
fn sa(a: &sockaddr_in) -> *const sockaddr { (a as *const sockaddr_in).cast() }

/// A TCP listener on `ip` and an ephemeral port.
pub fn listen_on(ip: &str) -> Result<Sock, String> {
    let l = Sock::tcp().map_err(strerror)?;
    if l.bind(&sin4(ip, 0)) < 0 || l.listen(4) < 0 { return Err(last()); }
    Ok(l)
}

/// connect with a deadline: nonblocking connect + poll(POLLOUT) + SO_ERROR.
pub fn tcp_connect(ip: &str, port: u16, ms: c_int) -> Result<Sock, String> {
    let s = Sock::tcp().map_err(|e| format!("socket: {}", strerror(e)))?;
    unsafe { let f = libc::fcntl(s.fd(), libc::F_GETFL); libc::fcntl(s.fd(), libc::F_SETFL, f | libc::O_NONBLOCK); }
    if s.connect(&sin4(ip, port)) < 0 && errno() != libc::EINPROGRESS { return Err(format!("connect: {}", last())); }
    if s.poll(libc::POLLOUT, ms).0 <= 0 { return Err(format!("connect timed out after {ms} ms")); }
    match s.geti(libc::SOL_SOCKET, libc::SO_ERROR).1 { 0 => Ok(s), e => Err(format!("connect: {}", strerror(e))) }
}
