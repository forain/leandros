//! Result lines, errno, clocks and the small C-shaped helpers the cases share. Output goes out with one write(2) per
//! call (the C program flushed after each result), so a forked child never meets a locked stdout.

use std::ffi::{CStr, CString};
use std::sync::atomic::{AtomicI32, AtomicPtr, Ordering::Relaxed};

pub use libc::{c_int, c_void, pid_t};

static PASS: AtomicI32 = AtomicI32::new(0);
static FAIL: AtomicI32 = AtomicI32::new(0);
static SKIP: AtomicI32 = AtomicI32::new(0);
pub static MAIN_PID: AtomicI32 = AtomicI32::new(0);
/// The name of the last case that reported, for the FATAL line (a leaked NUL-terminated string).
pub static LAST_CASE: AtomicPtr<u8> = AtomicPtr::new(std::ptr::null_mut());

pub fn out(s: &str) {
    let b = s.as_bytes();
    let mut off = 0;
    while off < b.len() {
        let w = unsafe { libc::write(1, b[off..].as_ptr().cast(), b.len() - off) };
        if w <= 0 { break; }
        off += w as usize;
    }
}
/// printf.
macro_rules! say { ($($a:tt)*) => { $crate::sys::out(&format!($($a)*)) } }
macro_rules! fail { ($n:expr, $($a:tt)*) => { $crate::sys::fail_($n, format_args!($($a)*)) } }

fn set_last(n: &str) {
    let mut v = n.as_bytes().to_vec();
    v.push(0);
    LAST_CASE.store(Box::leak(v.into_boxed_slice()).as_mut_ptr(), Relaxed);
}
pub fn pass(n: &str) { out(&format!("{n}: PASS\n")); PASS.fetch_add(1, Relaxed); set_last(n); }
pub fn skip(n: &str, why: &str) { out(&format!("{n}: SKIP {why}\n")); SKIP.fetch_add(1, Relaxed); }
pub fn fail_(n: &str, why: std::fmt::Arguments) { out(&format!("{n}: FAIL {why}\n")); FAIL.fetch_add(1, Relaxed); set_last(n); }
pub fn totals() -> (i32, i32, i32) { (PASS.load(Relaxed), FAIL.load(Relaxed), SKIP.load(Relaxed)) }
pub fn nfail() -> i32 { FAIL.load(Relaxed) }

/// printf's `%#x`: 0 prints as "0", anything else with the 0x prefix.
pub fn hx(v: u64) -> String { if v == 0 { "0".into() } else { format!("{v:#x}") } }

pub fn errno() -> i32 { unsafe { *libc::__errno_location() } }
pub fn set_errno(e: i32) { unsafe { *libc::__errno_location() = e } }
pub fn strerror(e: i32) -> String { unsafe { CStr::from_ptr(libc::strerror(e)) }.to_string_lossy().into_owned() }
pub fn geteuid() -> u32 { unsafe { libc::geteuid() } }
pub fn getpid() -> i32 { unsafe { libc::getpid() } }

pub fn now_ms() -> i64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as i64 * 1000 + ts.tv_nsec as i64 / 1_000_000
}
pub fn usleep(us: u32) { unsafe { libc::usleep(us); } }
pub fn nanosleep(ns: i64) -> c_int {
    let ts = libc::timespec { tv_sec: 0, tv_nsec: ns as _ };
    unsafe { libc::nanosleep(&ts, std::ptr::null_mut()) }
}
pub fn zeroed<T>() -> T { unsafe { std::mem::zeroed() } }
pub fn cs(s: &str) -> CString { CString::new(s).unwrap_or_default() }
/// The string in a NUL-terminated byte buffer.
pub fn bstr(b: &[u8]) -> String {
    let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..n]).into_owned()
}

pub fn close(fd: c_int) { unsafe { libc::close(fd); } }
pub fn pipe() -> Option<[c_int; 2]> {
    let mut p = [-1; 2];
    (unsafe { libc::pipe(p.as_mut_ptr()) } == 0).then_some(p)
}
pub fn pipe_raw(p: &mut [c_int; 2]) -> c_int { unsafe { libc::pipe(p.as_mut_ptr()) } }
pub fn socketpair(ty: c_int) -> Option<[c_int; 2]> {
    let mut p = [-1; 2];
    (unsafe { libc::socketpair(libc::AF_UNIX, ty, 0, p.as_mut_ptr()) } == 0).then_some(p)
}
pub fn write_fd(fd: c_int, b: &[u8]) -> isize { unsafe { libc::write(fd, b.as_ptr().cast(), b.len()) } }
pub fn read_fd(fd: c_int, b: &mut [u8]) -> isize { unsafe { libc::read(fd, b.as_mut_ptr().cast(), b.len()) } }
pub fn open(path: &str, fl: c_int, mode: u32) -> c_int { let p = cs(path); unsafe { libc::open(p.as_ptr(), fl, mode) } }
pub fn unlink(path: &str) { let p = cs(path); unsafe { libc::unlink(p.as_ptr()); } }
pub fn alarm(s: u32) { unsafe { libc::alarm(s); } }
pub fn fork() -> pid_t { unsafe { libc::fork() } }
pub fn waitpid(p: pid_t, st: Option<&mut c_int>, fl: c_int) -> pid_t {
    unsafe { libc::waitpid(p, st.map_or(std::ptr::null_mut(), |s| s as *mut c_int), fl) }
}
pub fn wifexited(st: c_int) -> bool { libc::WIFEXITED(st) }
pub fn wexitstatus(st: c_int) -> c_int { libc::WEXITSTATUS(st) }
pub fn wifsignaled(st: c_int) -> bool { libc::WIFSIGNALED(st) }
pub fn wtermsig(st: c_int) -> c_int { libc::WTERMSIG(st) }
pub fn exit_(c: c_int) -> ! { unsafe { libc::_exit(c) } }
pub fn ncpu() -> i64 { unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) as i64 } }

/// Write the whole buffer of numbers into `b` as a position-dependent pattern so misordered bytes show.
pub fn pattern(b: &mut [u8], base: usize) {
    for (i, x) in b.iter_mut().enumerate() { let p = base + i; *x = (p.wrapping_mul(131).wrapping_add(p >> 8)) as u8; }
}

/// A scratch file `dir/.syscalltest-<tag>-<pid>` of `n` pattern bytes, opened read-write and rewound.
pub fn make_file(dir: &str, tag: &str, n: usize) -> Option<(c_int, String)> {
    let path = format!("{dir}/.syscalltest-{tag}-{}", getpid());
    let fd = open(&path, libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC, 0o600);
    if fd < 0 { return None; }
    let mut b = vec![0u8; n.max(1)];
    pattern(&mut b[..n], 0);
    let mut done = 0;
    while done < n {
        let w = write_fd(fd, &b[done..n]);
        if w <= 0 { close(fd); unlink(&path); return None; }
        done += w as usize;
    }
    unsafe { libc::lseek(fd, 0, libc::SEEK_SET) };
    Some((fd, path))
}

/// Run `f` in a child with a timeout; its wait status, or -1 on timeout (the child is then killed), -2 if fork failed.
/// Keeps a hang in one case from eating the run.
pub fn in_child<F: FnOnce() -> c_int>(f: F, timeout_ms: i64) -> c_int {
    let pid = fork();
    if pid == 0 { exit_(f()); }
    if pid < 0 { return -2; }
    let end = now_ms() + timeout_ms;
    let mut st = 0;
    loop {
        let r = waitpid(pid, Some(&mut st), libc::WNOHANG);
        if r == pid { return st; }
        if now_ms() > end { unsafe { libc::kill(pid, libc::SIGKILL); } waitpid(pid, Some(&mut st), 0); return -1; }
        usleep(5000);
    }
}
pub fn exited_ok(st: c_int) -> bool { st >= 0 && wifexited(st) && wexitstatus(st) == 0 }

pub fn sys_splice(i: c_int, oi: *mut i64, o: c_int, oo: *mut i64, len: usize, f: u32) -> isize {
    unsafe { libc::syscall(libc::SYS_splice, i, oi, o, oo, len, f) as isize }
}
pub fn pidfd_open(pid: pid_t, f: u32) -> c_int { unsafe { libc::syscall(libc::SYS_pidfd_open, pid, f) as c_int } }
pub fn pidfd_send_signal(fd: c_int, sig: c_int, info: *mut libc::siginfo_t, f: u32) -> c_int {
    unsafe { libc::syscall(libc::SYS_pidfd_send_signal, fd, sig, info, f) as c_int }
}
pub fn pidfd_getfd(pfd: c_int, fd: c_int) -> c_int { unsafe { libc::syscall(libc::SYS_pidfd_getfd, pfd, fd, 0) as c_int } }
pub fn gettid() -> pid_t { unsafe { libc::syscall(libc::SYS_gettid) as pid_t } }

pub const P_PIDFD: u32 = 3;
pub const SPLICE_F_NONBLOCK: u32 = 2;

pub fn poll1(fd: c_int, ev: i16, ms: c_int) -> (c_int, i16) {
    let mut p = libc::pollfd { fd, events: ev, revents: 0 };
    let r = unsafe { libc::poll(&mut p, 1, ms) };
    (r, p.revents)
}

pub fn spawn_sleeper(ms: u32, code: c_int) -> pid_t {
    let c = fork();
    if c == 0 { usleep(ms * 1000); exit_(code); }
    c
}

/// The state letter of /proc/<pid>/stat ('?' if unreadable) and whether the file could be read.
pub fn proc_state(pid: pid_t) -> (char, bool) {
    let mut st = '?';
    match std::fs::read(format!("/proc/{pid}/stat")) {
        Ok(b) => {
            // fgets(buf, 256): the first 255 bytes of the first line
            let line = &b[..b.len().min(255)];
            if let Some(p) = line.iter().rposition(|&c| c == b')') {
                if line.get(p + 1) == Some(&b' ') { if let Some(&c) = line.get(p + 2) { st = c as char; } }
            }
            (st, true)
        }
        Err(_) => (st, false),
    }
}

/// atoi: the leading decimal number of `s` (0 if none).
pub fn atoi(s: &str) -> i32 { let c = cs(s); unsafe { libc::atoi(c.as_ptr()) } }
/// snprintf into a buffer of `size` bytes: at most size-1 bytes of text.
pub fn trunc(mut s: String, size: usize) -> String {
    if s.len() >= size { let mut n = size - 1; while !s.is_char_boundary(n) { n -= 1; } s.truncate(n); }
    s
}
pub fn lseek(fd: c_int, off: i64, wh: c_int) -> i64 { unsafe { libc::lseek(fd, off as _, wh) as i64 } }
pub fn readlink(path: &str, cap: usize) -> (isize, String) {
    let p = cs(path);
    let mut b = vec![0u8; cap];
    let k = unsafe { libc::readlink(p.as_ptr(), b.as_mut_ptr().cast(), cap) };
    (k, bstr(&b))
}

/// statfs(2) through the system call: (f_namelen, f_flags) of the kernel's 64-bit struct statfs, which the C libraries
/// differ in exposing.
pub fn statfs_raw(path: &str) -> Option<(i64, i64)> {
    let p = cs(path);
    let mut b = [0i64; 15];
    let r = unsafe { libc::syscall(libc::SYS_statfs, p.as_ptr(), b.as_mut_ptr()) };
    (r == 0).then(|| (b[8], b[10]))
}
