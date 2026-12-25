//! `abitest uring` — io_uring, on a kernel booted with `io_uring=1`. Without the option the calls are ENOSYS (`off`).
//!
//! On Linux it passes too, but for what LeandrOS leaves out or does its own way: IOSQE_IO_LINK, a timeout, a mapping longer
//! than the queue, EBUSY for a full queue, the threads, and what else `docs/kernel/syscalls.md` says.

use super::{check, fork, printf, sc, waitpid, _exit, nr, EBADF, EFAULT, EINVAL, EOPNOTSUPP};
use crate::rt::raw_syscall;
use core::sync::atomic::{AtomicU32, Ordering};

extern "C" {
    fn signal(sig: i32, f: usize) -> usize;
    fn alarm(s: u32) -> u32;
    fn usleep(us: u32) -> i32;
}

const SETUP: i64 = 425;
const ENTER: i64 = 426;
const REGISTER: i64 = 427;
#[cfg(target_arch = "x86_64")]
mod n { pub const EVENTFD2: i64 = 290; pub const SOCKETPAIR: i64 = 53; pub const EXIT_THREAD: i64 = 60; pub const SETUID: i64 = 105; pub const PRLIMIT64: i64 = 302; }
#[cfg(target_arch = "aarch64")]
mod n { pub const EVENTFD2: i64 = 19; pub const SOCKETPAIR: i64 = 199; pub const EXIT_THREAD: i64 = 93; pub const SETUID: i64 = 146; pub const PRLIMIT64: i64 = 261; }

const ENOENT: i64 = -2;
const EINTR: i64 = -4;
const EAGAIN: i64 = -11;
const ENOMEM: i64 = -12;
const EBUSY: i64 = -16;
const EPIPE: i64 = -32;
const ENOSYS: i64 = -38;
const ETIME: i64 = -62;
const ECANCELED: i64 = -125;
const AT_FDCWD: i64 = -100;
const NOP: u8 = 0;
const READV: u8 = 1;
const WRITEV: u8 = 2;
const FSYNC: u8 = 3;
const POLL_ADD: u8 = 6;
const POLL_REMOVE: u8 = 7;
const CANCEL: u8 = 14;
const READ: u8 = 22;
const WRITE: u8 = 23;
const GETEVENTS: i64 = 1;

/// struct io_uring_sqe up to user_data.
#[repr(C)]
#[derive(Clone, Copy)]
struct Sqe { code: u8, flags: u8, prio: u16, fd: i32, off: u64, addr: u64, len: u32, rw: u32, data: u64, rest: [u64; 3] }
fn sqe(code: u8, fd: i64, addr: *const u8, len: usize, off: i64, data: u64) -> Sqe {
    Sqe { code, flags: 0, prio: 0, fd: fd as i32, off: off as u64, addr: addr as u64, len: len as u32, rw: 0, data, rest: [0; 3] }
}

struct Ring { fd: i64, p: [u32; 30], at: usize, sqes: *mut Sqe }
impl Ring {
    unsafe fn new(entries: i64, flags: u32, cq: u32) -> Result<Ring, i64> {
        let mut p = [0u32; 30];
        (p[1], p[2]) = (cq, flags);
        let fd = sc(SETUP, entries, p.as_mut_ptr() as i64, 0, 0, 0);
        if fd < 0 { return Err(fd); }
        let len = (p[25] + p[1] * 16).max(p[16] + p[0] * 4) as i64;
        let at = raw_syscall(nr::MMAP, [0, len, 3, 1, fd, 0]);
        let sqes = raw_syscall(nr::MMAP, [0, p[0] as i64 * 64, 3, 1, fd, 0x1000_0000]);
        if at < 0 || sqes < 0 { return Err(at.min(sqes)); }
        Ok(Ring { fd, p, at: at as usize, sqes: sqes as *mut Sqe })
    }
    unsafe fn unmap(&self) {
        let len = (self.p[25] + self.p[1] * 16).max(self.p[16] + self.p[0] * 4) as i64;
        sc(super::aio::n::MUNMAP, self.at as i64, len, 0, 0, 0);
        sc(super::aio::n::MUNMAP, self.sqes as i64, self.p[0] as i64 * 64, 0, 0, 0);
    }
    unsafe fn word(&self, off: u32) -> &AtomicU32 { &*((self.at + off as usize) as *const AtomicU32) }
    unsafe fn push(&self, e: Sqe) {
        let tail = self.word(self.p[11]).load(Ordering::Relaxed);
        let i = tail & (self.p[0] - 1);
        self.sqes.add(i as usize).write_volatile(e);
        self.word(self.p[16] + i * 4).store(i, Ordering::Relaxed);
        self.word(self.p[11]).store(tail.wrapping_add(1), Ordering::Release);
    }
    unsafe fn enter(&self, submit: i64, min: i64, flags: i64) -> i64 { raw_syscall(ENTER, [self.fd, submit, min, flags, 0, 0]) }
    /// Wait for `min` completions, at most `ms`.
    unsafe fn wait(&self, min: i64, ms: i64) -> i64 {
        let ts = [ms / 1000, ms % 1000 * 1_000_000];
        let arg = [0u64, 0, ts.as_ptr() as u64];
        raw_syscall(ENTER, [self.fd, 0, min, GETEVENTS | 8, arg.as_ptr() as i64, 24])
    }
    unsafe fn queued(&self) -> i64 { self.word(self.p[21]).load(Ordering::Acquire).wrapping_sub(self.word(self.p[20]).load(Ordering::Relaxed)) as i64 }
    /// The next completion: user_data and result.
    unsafe fn pop(&self) -> Option<(u64, i64)> {
        if self.queued() == 0 { return None; }
        let head = self.word(self.p[20]).load(Ordering::Relaxed);
        let e = ((self.at + self.p[25] as usize) as *const [u64; 2]).add((head & (self.p[1] - 1)) as usize).read_volatile();
        self.word(self.p[20]).store(head.wrapping_add(1), Ordering::Release);
        Some((e[0], e[1] as i32 as i64))
    }
    /// Take the completion of `data`, which has to be the next one. -1000: another one; -2000: none.
    unsafe fn result(&self, data: u64) -> i64 {
        self.wait(1, 5000);
        match self.pop() { Some((d, r)) if d == data => r, Some(_) => -1000, None => -2000 }
    }
    unsafe fn submit(&self, e: Sqe) -> i64 { self.push(e); self.enter(1, 0, 0) }
    /// One request and its result.
    unsafe fn one(&self, e: Sqe) -> i64 {
        let r = self.submit(e);
        if r != 1 { return r - 3000; }
        self.result(e.data)
    }
}

pub unsafe fn off() {
    let mut p = [0u32; 30];
    let r = sc(SETUP, 4, p.as_mut_ptr() as i64, 0, 0, 0);
    if r >= 0 { sc(nr::CLOSE, r, 0, 0, 0, 0); return; }
    check(b"io_uring_setup without io_uring=1\0", r, ENOSYS);
    check(b"io_uring_enter without io_uring=1\0", sc(ENTER, 0, 0, 0, 0, 0), ENOSYS);
}

extern "C" fn on_alarm(_: i32) {}
static PIPED: AtomicU32 = AtomicU32::new(0);
extern "C" fn on_pipe(_: i32) { PIPED.fetch_add(1, Ordering::SeqCst); }

unsafe fn setup_errors() {
    let err = |n: i64, flags: u32, cq: u32| match Ring::new(n, flags, cq) { Ok(r) => { sc(nr::CLOSE, r.fd, 0, 0, 0, 0); r.p[0] as i64 } Err(e) => e };
    check(b"setup: no entries\0", err(0, 0, 0), EINVAL);
    check(b"setup: too many entries\0", err(32769, 0, 0), EINVAL);
    check(b"setup: unknown flag\0", err(4, 1 << 30, 0), EINVAL);
    check(b"setup: rounded up\0", err(5, 0, 0), 8);
    check(b"setup: completions fewer than requests\0", err(8, 8, 4), EINVAL);
    check(b"setup: bad address\0", sc(SETUP, 4, 8, 0, 0, 0), EFAULT);
    let mut p = [0u32; 30];
    p[7] = 1;
    check(b"setup: reserved field\0", sc(SETUP, 4, p.as_mut_ptr() as i64, 0, 0, 0), EINVAL);
}

unsafe fn files(r: &Ring) {
    let path = b"/tmp/abitest-uring\0";
    let fd = sc(nr::OPENAT, AT_FDCWD, path.as_ptr() as i64, 0o1102, 0o600, 0);
    let ro = sc(nr::OPENAT, AT_FDCWD, path.as_ptr() as i64, 0, 0, 0);
    check(b"open a file\0", (fd >= 0 && ro >= 0) as i64, 1);
    let mut b = [0u8; 16];
    let bp = core::ptr::addr_of_mut!(b) as *mut u8; // the kernel writes there
    check(b"WRITE\0", r.one(sqe(WRITE, fd, b"0123456789".as_ptr(), 10, 0, 1)), 10);
    check(b"READ\0", r.one(sqe(READ, fd, bp, 4, 3, 2)), 4);
    check(b"READ: the bytes\0", (bp.cast::<[u8; 4]>().read_volatile() == *b"3456") as i64, 1);
    check(b"READ at the end\0", r.one(sqe(READ, fd, bp, 4, 10, 3)), 0);
    let v = [[b"ab".as_ptr() as u64, 2], [b"cde".as_ptr() as u64, 3]];
    check(b"WRITEV\0", r.one(sqe(WRITEV, fd, v.as_ptr() as *const u8, 2, 10, 4)), 5);
    let v = [[bp as u64, 3], [bp.add(8) as u64, 2]];
    check(b"READV\0", r.one(sqe(READV, fd, v.as_ptr() as *const u8, 2, 10, 5)), 5);
    let got = bp.cast::<[u8; 16]>().read_volatile();
    check(b"READV: the bytes\0", (&got[..3] == b"abc" && &got[8..10] == b"de") as i64, 1);
    check(b"FSYNC\0", r.one(sqe(FSYNC, fd, core::ptr::null(), 0, 0, 6)), 0);
    check(b"READ at the position of the file\0", r.one(sqe(READ, ro, bp, 4, -1, 7)), 4);
    check(b"READ at the position, the next\0", r.one(sqe(READ, ro, bp, 16, -1, 8)), 11);
    check(b"READ to a bad address\0", r.one(sqe(READ, fd, 8 as *const u8, 4, 0, 9)), EFAULT);
    check(b"READ: closed fd\0", r.one(sqe(READ, 999, bp, 4, 0, 10)), EBADF);
    check(b"WRITE to a read-only fd\0", r.one(sqe(WRITE, ro, bp, 4, 0, 11)), EBADF);
    check(b"POLL_ADD of a file is ready\0", r.one(Sqe { rw: 1, ..sqe(POLL_ADD, fd, core::ptr::null(), 0, 0, 12) }), 1);
    // Several at once: each completes once, in any order.
    for i in 0..4 { r.push(sqe(READ, fd, bp.add(i), 1, i as i64, 20 + i as u64)); }
    check(b"four reads: submitted, waited for\0", r.enter(4, 4, GETEVENTS), 4);
    let mut seen = 0u64;
    for _ in 0..4 { if let Some((d, 1)) = r.pop() { seen |= 1 << (d - 20); } }
    check(b"four reads: all complete\0", seen as i64, 15);
    check(b"four reads: the bytes\0", (bp.cast::<[u8; 4]>().read_volatile() == *b"0123") as i64, 1);
    // The file closed at once after the call.
    let d = sc(nr::DUP, ro, 0, 0, 0, 0);
    r.submit(sqe(READ, d, bp, 4, 4, 30));
    sc(nr::CLOSE, d, 0, 0, 0, 0);
    check(b"READ, then close\0", r.result(30), 4);
    for f in [fd, ro] { sc(nr::CLOSE, f, 0, 0, 0, 0); }
    sc(nr::UNLINKAT, AT_FDCWD, path.as_ptr() as i64, 0, 0, 0);
}

unsafe fn pipes(r: &Ring) {
    let mut p = [0i32; 2];
    sc(nr::PIPE2, p.as_mut_ptr() as i64, 0, 0, 0, 0);
    let (rd, wr) = (p[0] as i64, p[1] as i64);
    let mut b = [0u8; 8];
    let bp = core::ptr::addr_of_mut!(b) as *mut u8;
    let null = core::ptr::null();
    check(b"pipe: READ waits\0", r.submit(sqe(READ, rd, bp, 8, 0, 1)), 1);
    check(b"pipe: nothing yet\0", r.wait(1, 50), ETIME);
    check(b"pipe: a thread of the process waits for it\0", (super::aio::threads() > 1) as i64, 1);
    sc(nr::WRITE, wr, b"xyz".as_ptr() as i64, 3, 0, 0);
    check(b"pipe: READ completes\0", r.result(1), 3);
    check(b"pipe: the bytes\0", (bp.cast::<[u8; 3]>().read_volatile() == *b"xyz") as i64, 1);
    let poll = |fd, data| Sqe { rw: 1, ..sqe(POLL_ADD, fd, null, 0, 0, data) };
    check(b"pipe: POLL_ADD\0", r.submit(poll(rd, 2)), 1);
    check(b"pipe: POLL_ADD waits\0", r.wait(1, 50), ETIME);
    check(b"pipe: WRITE\0", { r.submit(sqe(WRITE, wr, b"q".as_ptr(), 1, 0, 3)); r.wait(2, 5000) }, 0);
    let (mut w, mut q) = (-1, -1);
    while let Some((d, res)) = r.pop() { if d == 3 { w = res; } if d == 2 { q = res; } }
    check(b"pipe: WRITE completes\0", w, 1);
    check(b"pipe: POLL_ADD completes\0", q, 1);
    sc(nr::READ, rd, bp as i64, 8, 0, 0);
    // Cancelled: the one that waits, and the one that cancels.
    for (code, what, name) in [(POLL_REMOVE, poll(rd, 5), b"POLL_REMOVE\0" as &[u8]), (CANCEL, sqe(READ, rd, bp, 8, 0, 5), b"ASYNC_CANCEL\0")] {
        r.submit(what);
        r.submit(sqe(code, -1, 5 as *const u8, 0, 0, 6));
        r.wait(2, 5000);
        let (mut a, mut c) = (-1, -1);
        while let Some((d, res)) = r.pop() { if d == 5 { a = res; } if d == 6 { c = res; } }
        check(name, c, 0);
        check(b"  the cancelled one\0", a, ECANCELED);
    }
    check(b"POLL_REMOVE of nothing\0", r.one(sqe(POLL_REMOVE, -1, 5 as *const u8, 0, 0, 7)), ENOENT);
    let mut nb = [0i32; 2];
    sc(nr::PIPE2, nb.as_mut_ptr() as i64, 0o4000, 0, 0, 0);
    r.submit(sqe(READ, nb[0] as i64, bp, 8, 0, 8));
    check(b"pipe with O_NONBLOCK: READ waits too\0", r.wait(1, 50), ETIME);
    sc(nr::WRITE, nb[1] as i64, b"nb".as_ptr() as i64, 2, 0, 0);
    check(b"pipe with O_NONBLOCK: READ completes\0", r.result(8), 2);
    check(b"pipe: READ with RWF_NOWAIT\0", r.one(Sqe { rw: 8, ..sqe(READ, rd, bp, 8, -1, 8) }), EAGAIN);
    // The end of the pipe comes while a READ waits.
    r.submit(sqe(READ, rd, bp, 8, 0, 9));
    sc(nr::CLOSE, wr, 0, 0, 0, 0);
    check(b"pipe: READ at the end\0", r.result(9), 0);

    let mut s = [0i32; 2];
    sc(n::SOCKETPAIR, 1, 1, 0, s.as_mut_ptr() as i64, 0);
    let (a, z) = (s[0] as i64, s[1] as i64);
    r.submit(sqe(READ, a, bp, 8, 0, 10));
    check(b"socket: READ waits\0", r.wait(1, 50), ETIME);
    sc(nr::WRITE, z, b"hello".as_ptr() as i64, 5, 0, 0);
    check(b"socket: READ completes\0", r.result(10), 5);
    check(b"socket: WRITE\0", r.one(sqe(WRITE, a, b"hi".as_ptr(), 2, 0, 11)), 2);
    sc(nr::CLOSE, z, 0, 0, 0, 0);
    signal(13, on_pipe as extern "C" fn(i32) as usize);
    check(b"socket: WRITE without a peer\0", r.one(sqe(WRITE, a, b"hi".as_ptr(), 2, 0, 12)), EPIPE);
    check(b"socket: SIGPIPE\0", PIPED.load(Ordering::SeqCst) as i64, 1);
    for f in [rd, a, nb[0] as i64, nb[1] as i64] { sc(nr::CLOSE, f, 0, 0, 0, 0); }
}

unsafe fn queues() {
    let nop = |data| sqe(NOP, -1, core::ptr::null(), 0, 0, data);
    let Ok(r) = Ring::new(2, 0, 0) else { check(b"a small ring\0", 0, 1); return };
    check(b"completions: twice the requests\0", r.p[1] as i64, 4);
    for i in 0..5 { r.submit(nop(i)); }
    check(b"full queue\0", r.queued(), 4);
    check(b"full queue: CQ_OVERFLOW\0", (r.word(r.p[14]).load(Ordering::Acquire) & 2) as i64, 2);
    for i in 5..8 { r.submit(nop(i)); }
    check(b"as many wait: EBUSY\0", r.submit(nop(8)), EBUSY);
    let (mut next, mut tries) = (0, 0);
    while next < 9 && tries < 30 {
        while let Some((d, 0)) = r.pop() { if d != next { break; } next += 1; }
        r.enter(1, 0, 0);
        r.enter(0, 0, GETEVENTS);
        tries += 1;
    }
    check(b"full queue: all come, in order\0", next as i64, 9);
    check(b"full queue: CQ_OVERFLOW is gone\0", (r.word(r.p[14]).load(Ordering::Acquire) & 2) as i64, 0);
    // What the program writes is not believed.
    r.word(r.p[16]).store(77, Ordering::Relaxed);
    r.word(r.p[16] + 4).store(77, Ordering::Relaxed);
    let tail = r.word(r.p[11]).load(Ordering::Relaxed);
    r.word(r.p[11]).store(tail.wrapping_add(1), Ordering::Release);
    check(b"request number out of range\0", r.enter(1, 0, 0), 0);
    check(b"request number out of range: dropped\0", r.word(r.p[15]).load(Ordering::Relaxed) as i64, 1);
    r.word(r.p[20]).store(0x7777_7777, Ordering::Release);
    r.word(r.p[11]).store(0x7777_7777, Ordering::Release);
    let e = r.enter(8, 0, GETEVENTS);
    check(b"spoilt ring: enter answers\0", (e == EBUSY || (0..=8).contains(&e)) as i64, 1);
    sc(nr::CLOSE, r.fd, 0, 0, 0, 0);
    check(b"closed ring: enter\0", r.enter(0, 0, 0), EBADF);
}

unsafe fn others(r: &Ring) {
    let nop = |data| sqe(NOP, -1, core::ptr::null(), 0, 0, data);
    check(b"NOP\0", r.one(nop(42)), 0);
    check(b"unknown operation\0", r.one(sqe(200, -1, core::ptr::null(), 0, 0, 43)), EINVAL);
    check(b"IOSQE_IO_LINK is not there\0", r.one(Sqe { flags: 4, ..nop(44) }), EINVAL);
    check(b"enter: unknown flag\0", r.enter(0, 0, 1 << 20), EINVAL);
    check(b"mmap beyond the queue\0", raw_syscall(nr::MMAP, [0, 1 << 20, 3, 1, r.fd, 0]), EINVAL);
    let mut probe = [0u64; 2 + 64];
    check(b"PROBE\0", raw_syscall(REGISTER, [r.fd, 8, probe.as_mut_ptr() as i64, 64, 0, 0]), 0);
    let has = |op: u8| core::ptr::read_volatile(&probe[2 + op as usize]) >> 16 & 1;
    check(b"PROBE: READ is there, a timeout not\0", (has(READ) == 1 && has(11) == 0) as i64, 1);
    check(b"register: unknown\0", raw_syscall(REGISTER, [r.fd, 99, 0, 0, 0, 0]), EINVAL);

    let efd = sc(n::EVENTFD2, 0, 0o4000, 0, 0, 0);
    check(b"enter: no ring\0", raw_syscall(ENTER, [efd, 0, 0, 0, 0, 0]), EOPNOTSUPP);
    let e32 = efd as i32;
    check(b"register an eventfd\0", raw_syscall(REGISTER, [r.fd, 4, &e32 as *const i32 as i64, 1, 0, 0]), 0);
    check(b"register an eventfd again\0", raw_syscall(REGISTER, [r.fd, 4, &e32 as *const i32 as i64, 1, 0, 0]), EBUSY);
    r.one(nop(45));
    let mut count = 0u64;
    sc(nr::READ, efd, core::ptr::addr_of_mut!(count) as i64, 8, 0, 0);
    check(b"eventfd counts the completion\0", core::ptr::read_volatile(&count) as i64, 1);
    check(b"unregister the eventfd\0", raw_syscall(REGISTER, [r.fd, 5, 0, 0, 0, 0]), 0);

    let mut pfd = [r.fd as u32 as u64 | 1 << 32];
    let t = [0i64, 0];
    check(b"poll of the ring: empty\0", sc(nr::PPOLL, pfd.as_mut_ptr() as i64, 1, t.as_ptr() as i64, 0, 0), 0);
    r.submit(nop(46));
    check(b"poll of the ring: a completion\0", sc(nr::PPOLL, pfd.as_mut_ptr() as i64, 1, t.as_ptr() as i64, 0, 0), 1);
    r.pop();
    signal(14, on_alarm as extern "C" fn(i32) as usize);
    alarm(1);
    check(b"wait: signal\0", r.wait(1, 10_000), EINTR);
}

/// A process ends with a request that waits: `leave` in the child, and its status.
unsafe fn ends(name: &[u8], leave: unsafe fn(), want: i64) {
    let p = fork();
    if p == 0 {
        signal(14, 0); // the parent's handler would only interrupt
        alarm(20);
        let Ok(r) = Ring::new(4, 0, 0) else { _exit(99) };
        let mut fds = [0i32; 2];
        sc(nr::PIPE2, fds.as_mut_ptr() as i64, 0, 0, 0, 0);
        let mut b = [0u8; 8];
        r.submit(sqe(READ, fds[0] as i64, b.as_mut_ptr(), 8, 0, 1));
        leave();
        _exit(97);
    }
    let mut st = 0;
    waitpid(p, &mut st, 0);
    check(name, (st & !0x80) as i64, want); // without the core dump flag
}

/// The calling thread ends by a seccomp filter (SECCOMP_RET_KILL_THREAD).
unsafe fn filtered() {
    // Load the number; the one of sysinfo: kill; else allow.
    let code = [[0x20u32, 0], [0x15 | 1 << 24, nr::SYSINFO as u32], [0x06, 0], [0x06, 0x7fff_0000]];
    let prog = [code.len() as u64, code.as_ptr() as u64];
    sc(nr::PRCTL, 38, 1, 0, 0, 0);
    if sc(nr::PRCTL, 22, 2, prog.as_ptr() as i64, 0, 0) != 0 { _exit(98); }
    sc(nr::SYSINFO, 0, 0, 0, 0, 0);
}

/// Rings closed while the thread that waits for their descriptors has a request in hand: none stays with it, so it ends.
unsafe fn closed_rings() {
    let mut p = [0i32; 2];
    sc(nr::PIPE2, p.as_mut_ptr() as i64, 0o4000, 0, 0, 0);
    let (rd, wr) = (p[0] as i64, p[1] as i64);
    let mut b = [0u8; 8];
    let bp = core::ptr::addr_of_mut!(b) as *mut u8;
    let mut made = 0;
    for _ in 0..300 {
        let Ok(r) = Ring::new(4, 0, 0) else { break };
        r.submit(sqe(READ, rd, bp, 1, 0, 1));
        sc(nr::WRITE, wr, bp as i64, 1, 0, 0);
        sc(nr::READ, rd, bp as i64, 1, 0, 0);
        sc(nr::CLOSE, r.fd, 0, 0, 0, 0);
        r.unmap();
        made += 1;
    }
    check(b"rings closed with a request that waits\0", made, 300);
    // They end after 5 s without work.
    for _ in 0..200 { if super::aio::threads() == 1 { break; } usleep(100_000); }
    check(b"idle threads end\0", super::aio::threads(), 1);
    for f in [rd, wr] { sc(nr::CLOSE, f, 0, 0, 0, 0); }
}

/// The memory of requests that wait has a limit, and comes back.
unsafe fn many() {
    let Ok(r) = Ring::new(8192, 0, 0) else { check(b"a large ring\0", 0, 1); return };
    let mut p = [0i32; 2];
    sc(nr::PIPE2, p.as_mut_ptr() as i64, 0, 0, 0, 0);
    let mut b = [0u8; 8];
    let bp = core::ptr::addr_of_mut!(b) as *mut u8;
    let v = [[bp as u64, 1]; 1024];
    let rd = p[0] as i64;
    for i in 0..8192 { r.push(sqe(READV, rd, v.as_ptr() as *const u8, 1024, 0, i)); }
    check(b"8192 READV of 1024 buffers: taken\0", r.enter(8192, 0, 0), 8192);
    let (mut refused, mut other) = (0, 0);
    while let Some((_, res)) = r.pop() { if res == ENOMEM { refused += 1; } else { other += 1; } }
    check(b"8192 READV of 1024 buffers: at most 64 MiB wait\0", (4096..8192).contains(&refused) as i64, 1);
    check(b"8192 READV of 1024 buffers: no other result\0", other, 0);
    sc(nr::CLOSE, r.fd, 0, 0, 0, 0);
    r.unmap();
    let Ok(r) = Ring::new(4, 0, 0) else { check(b"a ring after it\0", 0, 1); return };
    r.submit(sqe(READV, rd, v.as_ptr() as *const u8, 1024, 0, 1));
    check(b"ring closed: there is room again\0", r.wait(1, 50), ETIME);
    sc(nr::WRITE, p[1] as i64, bp as i64, 3, 0, 0);
    check(b"ring closed: READV completes\0", r.result(1), 3);
    for f in [rd, p[1] as i64, r.fd] { sc(nr::CLOSE, f, 0, 0, 0, 0); }
    r.unmap();
}

/// A user that may have no more threads: a transfer of a file is done in the call, a request that has to wait ends.
unsafe fn no_threads() {
    let p = fork();
    if p == 0 {
        signal(14, 0);
        alarm(20);
        let one = [1u64, 1];
        let mut fds = [0i32; 2];
        sc(nr::PIPE2, fds.as_mut_ptr() as i64, 0, 0, 0, 0);
        let path = b"/tmp/abitest-uring2\0";
        let fd = sc(nr::OPENAT, AT_FDCWD, path.as_ptr() as i64, 0o1102, 0o600, 0);
        sc(nr::UNLINKAT, AT_FDCWD, path.as_ptr() as i64, 0, 0, 0);
        if sc(n::PRLIMIT64, 0, 6, one.as_ptr() as i64, 0, 0) != 0 || sc(n::SETUID, 4321, 0, 0, 0, 0) != 0 { _exit(99); }
        let Ok(r) = Ring::new(4, 0, 0) else { _exit(98) };
        let mut b = [0u8; 8];
        let w = r.one(sqe(WRITE, fd, b"abc".as_ptr(), 3, 0, 1));
        let e = r.one(sqe(READ, fds[0] as i64, b.as_mut_ptr(), 8, 0, 2));
        _exit((w == 3) as i32 | ((e == EAGAIN) as i32) << 1 | ((super::aio::threads() == 1) as i32) << 2);
    }
    let mut st = 0;
    waitpid(p, &mut st, 0);
    check(b"no thread to be had: WRITE done, READ of a pipe EAGAIN\0", st as i64, 7 << 8);
}

pub unsafe fn on() {
    let r = match Ring::new(8, 0, 0) { Ok(r) => r, Err(e) => { check(b"io_uring: the kernel was booted with io_uring=1\0", e, 0); return; } };
    setup_errors();
    others(&r);
    files(&r);
    pipes(&r);
    queues();
    ends(b"exit_group with a request that waits\0", || { sc(nr::EXIT, 7, 0, 0, 0, 0); }, 7 << 8);
    ends(b"exit of the last thread with a request that waits\0", || { sc(n::EXIT_THREAD, 7, 0, 0, 0, 0); }, 7 << 8);
    ends(b"seccomp kills the last thread with a request that waits\0", filtered, 31);
    no_threads();
    many();
    closed_rings();
    files(&r);
    ends(b"execve with a request that waits\0", || {
        let a = [b"abitest\0".as_ptr(), b"aionr\0".as_ptr(), core::ptr::null()];
        let env = [core::ptr::null::<u8>()];
        sc(nr::EXECVE, b"/bin/abitest\0".as_ptr() as i64, a.as_ptr() as i64, env.as_ptr() as i64, 0, 0);
    }, 0);
    sc(nr::CLOSE, r.fd, 0, 0, 0, 0);
    printf(b"abitest uring: done\n\0".as_ptr());
}
