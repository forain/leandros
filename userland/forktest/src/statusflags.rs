//! O_NONBLOCK belongs to the open file, not to the descriptor: a change through one descriptor shows through its dup, in
//! another process that has it from fork, and in a descriptor that was in a socket message at the time. A second open
//! file of the same object keeps its own.

use crate::{_exit, close, fcntl, fork, pipe, puts, read, socketpair, waitpid, wexitstatus, wifexited, write};
use core::ffi::c_void;

const F_GETFL: i32 = 3;
const F_SETFL: i32 = 4;
const O_NONBLOCK: i32 = 0o4000;
const AF_UNIX: i32 = 1;
const AF_INET: i32 = 2;
const SOCK_STREAM: i32 = 1;
const SOCK_DGRAM: i32 = 2;
const SOL_SOCKET: i32 = 1;
const SCM_RIGHTS: i32 = 1;
const FIONBIO: i32 = 0x5421;
const EAGAIN: i32 = 11;

#[repr(C)]
struct IoVec { base: *mut c_void, len: usize }
/// musl's layout on 64-bit little endian.
#[repr(C)]
struct MsgHdr { name: *mut c_void, namelen: u32, iov: *mut IoVec, iovlen: i32, _p1: i32,
                control: *mut c_void, controllen: u32, _p2: i32, flags: i32 }
#[repr(C, align(8))]
struct FdMsg { len: u32, _p: i32, level: i32, ty: i32, fd: i32, _p2: i32 }

extern "C" {
    fn dup(fd: i32) -> i32;
    fn open(path: *const u8, flags: i32, ...) -> i32;
    fn socket(domain: i32, ty: i32, proto: i32) -> i32;
    fn eventfd(init: u32, flags: i32) -> i32;
    fn ioctl(fd: i32, req: i32, ...) -> i32;
    fn sendmsg(fd: i32, m: *const MsgHdr, flags: i32) -> isize;
    fn recvmsg(fd: i32, m: *mut MsgHdr, flags: i32) -> isize;
    fn mq_open(name: *const u8, flags: i32, ...) -> i32;
    fn mq_unlink(name: *const u8) -> i32;
    fn mq_setattr(q: i32, new: *const [i64; 8], old: *mut [i64; 8]) -> i32;
    fn __errno_location() -> *mut i32;
}

unsafe fn nonblock(fd: i32) -> bool { fcntl(fd, F_GETFL) & O_NONBLOCK != 0 }
unsafe fn set(fd: i32, on: bool) -> bool {
    let f = fcntl(fd, F_GETFL);
    f >= 0 && fcntl(fd, F_SETFL, if on { f | O_NONBLOCK } else { f & !O_NONBLOCK }) == 0
}

unsafe fn send_fd(sock: i32, fd: i32) -> bool {
    let mut b = [b'x'];
    let mut v = IoVec { base: b.as_mut_ptr() as *mut c_void, len: 1 };
    let mut c = FdMsg { len: 20, _p: 0, level: SOL_SOCKET, ty: SCM_RIGHTS, fd, _p2: 0 };
    let m = MsgHdr { name: core::ptr::null_mut(), namelen: 0, iov: &mut v, iovlen: 1, _p1: 0,
                     control: &mut c as *mut FdMsg as *mut c_void, controllen: 24, _p2: 0, flags: 0 };
    sendmsg(sock, &m, 0) == 1
}
unsafe fn recv_fd(sock: i32) -> i32 {
    let mut b = [0u8];
    let mut v = IoVec { base: b.as_mut_ptr() as *mut c_void, len: 1 };
    let mut c = FdMsg { len: 0, _p: 0, level: 0, ty: 0, fd: -1, _p2: 0 };
    let mut m = MsgHdr { name: core::ptr::null_mut(), namelen: 0, iov: &mut v, iovlen: 1, _p1: 0,
                         control: &mut c as *mut FdMsg as *mut c_void, controllen: 24, _p2: 0, flags: 0 };
    if recvmsg(sock, &mut m, 0) != 1 { -1 } else { c.fd }
}

/// Run `f` in a child and wait for it: did it return true?
unsafe fn in_child(f: impl FnOnce() -> bool) -> bool {
    let p = fork();
    if p == 0 { _exit(if f() { 0 } else { 1 }); }
    let mut st = -1;
    p > 0 && waitpid(p, &mut st, 0) == p && wifexited(st) && wexitstatus(st) == 0
}

/// `fd` blocks at the start. Returns the step that failed, 0 for none.
unsafe fn check(fd: i32) -> i32 {
    let d = dup(fd);
    if d < 0 || nonblock(fd) || nonblock(d) { return 1; }
    if !set(d, true) || !nonblock(fd) { return 2; }
    let mut off = 0i32;
    if ioctl(fd, FIONBIO, &mut off as *mut i32) != 0 || nonblock(d) { return 3; }
    // A child's change here, and one of this process in the child's copies.
    if !in_child(|| set(d, true)) || !nonblock(fd) || !nonblock(d) { return 4; }
    let mut p = [0i32; 2];
    if pipe(p.as_mut_ptr()) != 0 { return 5; }
    let c = fork();
    if c == 0 {
        close(p[1]);
        let mut b = 0u8;
        read(p[0], &mut b as *mut u8 as *mut c_void, 1);
        _exit(if !nonblock(fd) && !nonblock(d) { 0 } else { 1 });
    }
    let changed = set(fd, false);
    close(p[0]); close(p[1]);
    let mut st = -1;
    if c < 0 || waitpid(c, &mut st, 0) != c || st != 0 || !changed || nonblock(d) { return 6; }
    // Two changes while a copy is in a message: the last one counts.
    let mut s = [0i32; 2];
    if socketpair(AF_UNIX, SOCK_STREAM, 0, s.as_mut_ptr()) != 0 { return 7; }
    if !send_fd(s[0], fd) || !set(d, true) { return 8; }
    let r = recv_fd(s[1]);
    if r < 0 || !nonblock(r) { return 9; }
    if !send_fd(s[0], fd) || !set(fd, false) { return 10; }
    let r2 = recv_fd(s[1]);
    if r2 < 0 || nonblock(r2) || nonblock(r) { return 11; }
    // And through the received one back.
    if !set(r2, true) || !nonblock(fd) || !nonblock(d) || !nonblock(r) || !set(r, false) { return 12; }
    for x in [d, r, r2, s[0], s[1]] { close(x); }
    if nonblock(fd) { 13 } else { 0 }
}

unsafe fn say(name: &[u8], step: i32) -> i32 {
    write(1, name.as_ptr() as *const c_void, name.len());
    if step == 0 { puts(b": PASS\0".as_ptr()); return 0; }
    let t = [b' ', b'0' + (step / 10) as u8, b'0' + (step % 10) as u8];
    write(1, b": FAIL at step".as_ptr() as *const c_void, 14);
    write(1, t.as_ptr() as *const c_void, 3);
    puts(b"\0".as_ptr());
    1
}

/// The flag is not only reported: a read through the other descriptor answers EAGAIN.
unsafe fn reads(fd: i32) -> i32 {
    let d = dup(fd);
    let mut b = 0u64;
    if !in_child(|| set(d, true)) { return 1; }
    if read(fd, &mut b as *mut u64 as *mut c_void, 8) != -1 || *__errno_location() != EAGAIN { return 2; }
    close(d);
    if set(fd, false) { 0 } else { 3 }
}

/// Is `word` in the kernel's command line?
unsafe fn booted_with(word: &[u8]) -> bool {
    let mut b = [0u8; 4096];
    let fd = open(b"/proc/cmdline\0".as_ptr(), 0);
    let n = read(fd, b.as_mut_ptr() as *mut c_void, b.len());
    close(fd);
    n > 0 && b[..n as usize].split(|c| c.is_ascii_whitespace()).any(|w| w == word)
}

pub unsafe fn run() -> i32 {
    let mut bad = 0;
    // Standard input, whatever it is: the console shares its flags between processes only with this option.
    if booted_with(b"console.sharedflags=1") {
        let was = nonblock(0);
        let step = if !set(0, false) { 1 } else if !in_child(|| set(0, true)) || !nonblock(0) { 2 }
            else if !in_child(|| nonblock(0) && set(0, false)) || nonblock(0) { 3 } else { 0 };
        set(0, was);
        bad += say(b"status_flags_stdin", step);
    }
    let mut p = [0i32; 2];
    pipe(p.as_mut_ptr());
    bad += say(b"status_flags_pipe", check(p[0]));
    bad += say(b"status_flags_pipe_read", reads(p[0]));
    // The other end is another open file.
    let other = if set(p[0], true) && !nonblock(p[1]) { 0 } else { 1 };
    bad += say(b"status_flags_other_file", other);
    close(p[0]); close(p[1]);
    let mut s = [0i32; 2];
    socketpair(AF_UNIX, SOCK_STREAM, 0, s.as_mut_ptr());
    bad += say(b"status_flags_unix", check(s[0]));
    bad += say(b"status_flags_unix_read", reads(s[0]));
    bad += say(b"status_flags_unix_peer", if set(s[0], true) && !nonblock(s[1]) { 0 } else { 1 });
    close(s[0]); close(s[1]);
    for (name, ty) in [(&b"status_flags_udp"[..], SOCK_DGRAM), (&b"status_flags_tcp"[..], SOCK_STREAM)] {
        let u = socket(AF_INET, ty, 0);
        bad += say(name, check(u));
        close(u);
    }
    let e = eventfd(0, 0);
    bad += say(b"status_flags_eventfd", check(e));
    close(e);
    // mq_setattr changes the same flag.
    let q = mq_open(b"/forktest-flags\0".as_ptr(), 0o102, 0o600, core::ptr::null::<c_void>());
    mq_unlink(b"/forktest-flags\0".as_ptr());
    let (d, mut a) = (dup(q), [0i64; 8]);
    a[0] = O_NONBLOCK as i64;
    let step = if q < 0 || d < 0 { 1 }
        else if mq_setattr(d, &a, core::ptr::null_mut()) != 0 || !nonblock(q) { 2 }
        else if !in_child(|| mq_setattr(q, &[0; 8], core::ptr::null_mut()) == 0) || nonblock(q) || nonblock(d) { 3 }
        else { 0 };
    bad += say(b"status_flags_mq", step);
    close(d); close(q);
    bad
}
