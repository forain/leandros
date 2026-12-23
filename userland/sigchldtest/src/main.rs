//! sigchldtest — regression coverage for SIGCHLD delivery and its
//! EINTR-on-blocking-syscall contract: a blocking read()/nanosleep() in the
//! parent must be interrupted when a child exits while SIGCHLD has a real
//! handler installed (not SIG_IGN/SIG_DFL, which never generate a
//! deliverable signal for the syscall to be interrupted by).
//!
//! Modeled on sigtest: identical musl crt1 -> main entry, identical
//! `sigaction` struct/extern shape installed through musl's POSIX
//! `sigaction()` wrapper (not a raw rt_sigaction syscall) — musl's
//! `Sys::sigaction` injects the real SA_RESTORER trampoline pointer for us;
//! sigtest already regression-tests that plumbing directly
//! (`sigaction_struct_roundtrip`), so this suite reuses it rather than
//! re-deriving a trampoline by hand.
//!
//! Initializes via musl crt1 -> main (same as pthreadtest/timertest/sigtest)
//! so TLS is set up properly — errno and the sigaction SA_RESTORER
//! trampoline both need it.
//!
//! Each check prints "<name>: PASS" or "<name>: FAIL" to stdout (serial
//! console); a final "SIGCHLDTEST: PASS" line, or one
//! "SIGCHLDTEST: FAIL <case>" line per failing case (a/b), summarizes the
//! run. `sigchld_main` returns the number of failures as the exit code.
//!
//! Runtime note: SIGCHLD delivery on child exit is not yet implemented in
//! the LeandrOS kernel as of this writing — this suite is expected to fail
//! at runtime until that lands. It exists to lock in the intended
//! Linux-compatible contract ahead of that kernel work.

#![no_std]
#![no_main]
#![feature(c_variadic)]
#![allow(non_camel_case_types)]

#[path = "../../muslrt/rt.rs"]
mod rt;

use core::ffi::c_void;
use core::sync::atomic::{AtomicI32, Ordering};

type c_int = i32;
type c_long = i64;
type time_t = i64;
type pid_t = c_int;
type size_t = usize;

/// musl: 1024-bit sigset_t.
pub type sigset_t = [u64; 16];

#[repr(C)]
pub struct sigaction {
    pub sa_handler: Option<extern "C" fn(c_int)>,
    pub sa_mask: sigset_t,
    pub sa_flags: c_int,
    pub sa_restorer: Option<unsafe extern "C" fn()>,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct timespec {
    pub tv_sec: time_t,
    pub tv_nsec: c_long,
}

#[repr(C)]
#[cfg_attr(target_arch = "x86_64", repr(packed))]
#[derive(Clone, Copy)]
pub struct epoll_event { pub events: u32, pub data: u64 }

const SIGCHLD: c_int = 17;
const EINTR: c_int = 4;
const CLOCK_MONOTONIC: c_int = 1;

fn zeroed_sigaction(handler: Option<extern "C" fn(c_int)>) -> sigaction {
    sigaction { sa_handler: handler, sa_flags: 0, sa_restorer: None, sa_mask: [0; 16] }
}

extern "C" {

    pub fn puts(s: *const u8) -> i32;
    pub fn write(fd: i32, buf: *const u8, count: usize) -> isize;
    pub fn read(fd: i32, buf: *mut c_void, count: size_t) -> isize;
    pub fn exit(status: i32) -> !;
    pub fn __errno_location() -> *mut c_int;

    pub fn fork() -> pid_t;
    pub fn waitpid(pid: pid_t, stat_loc: *mut c_int, options: c_int) -> pid_t;
    pub fn sigaction(sig: c_int, act: *const sigaction, oact: *mut sigaction) -> c_int;

    pub fn nanosleep(rqtp: *const timespec, rmtp: *mut timespec) -> c_int;
    pub fn clock_gettime(clk: c_int, tp: *mut timespec) -> c_int;
    pub fn syscall(n: c_long, ...) -> c_long;
    pub fn epoll_create1(flags: c_int) -> c_int;
    pub fn epoll_ctl(epfd: c_int, op: c_int, fd: c_int, ev: *mut epoll_event) -> c_int;
    pub fn epoll_wait(epfd: c_int, ev: *mut epoll_event, max: c_int, timeout: c_int) -> c_int;
    pub fn waitid(idtype: c_int, id: u32, info: *mut u8, options: c_int) -> c_int;
    pub fn close(fd: c_int) -> c_int;
}

// ── Assembly entry point (identical to sigtest's) ───────────────────────────



#[no_mangle]
pub unsafe extern "C" fn main(_argc: i32, _argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    let mut failures = 0;
    let mut failed_cases: [bool; 6] = [false; 6];

    if !test_sigchld_interrupts_read() { failures += 1; failed_cases[0] = true; }
    if !test_sigchld_interrupts_nanosleep() { failures += 1; failed_cases[1] = true; }
    if !test_nocldwait_handler_gets_sigchld() { failures += 1; failed_cases[2] = true; }
    if !test_pidfd_et_waitid_reaps() { failures += 1; failed_cases[3] = true; }
    if !test_sigchld_after_zombie_pool_spill() { failures += 1; failed_cases[4] = true; }
    if !test_no_sigchld_after_wait() { failures += 1; failed_cases[5] = true; }

    puts(b"--- sigchldtest done ---\n\0".as_ptr());

    if failures == 0 {
        puts(b"SIGCHLDTEST: PASS\0".as_ptr());
    } else {
        let labels: [u8; 6] = [b'a', b'b', b'c', b'd', b'e', b'f'];
        for (i, &failed) in failed_cases.iter().enumerate() {
            if failed {
                let prefix = b"SIGCHLDTEST: FAIL ";
                write(1, prefix.as_ptr(), prefix.len());
                write(1, &labels[i] as *const u8, 1);
                write(1, b"\n".as_ptr(), 1);
            }
        }
    }

    failures
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    unsafe { exit(134); }
}

// ── Helpers ──────────────────────────────────────────────────────────────────

unsafe fn report(name: &[u8], passed: bool) -> bool {
    // One write(): a kernel console line must not splice into the verdict.
    let mut vline = [0u8; 160];
    let vn = (name.len() - 1).min(140);
    vline[..vn].copy_from_slice(&name[..vn]);
    let vsuf: &[u8] = if passed { b": PASS\n" } else { b": FAIL\n" };
    vline[vn..vn + 7].copy_from_slice(vsuf);
    write(1, vline.as_ptr(), vn + 7);
    passed
}

fn sleep_ms(ms: i64) {
    let req = timespec { tv_sec: ms / 1000, tv_nsec: (ms % 1000) * 1_000_000 };
    unsafe { nanosleep(&req, core::ptr::null_mut()); }
}

unsafe fn now_ms() -> i64 {
    let mut ts = timespec { tv_sec: 0, tv_nsec: 0 };
    clock_gettime(CLOCK_MONOTONIC, &mut ts);
    ts.tv_sec * 1000 + ts.tv_nsec / 1_000_000
}

// ── SIGCHLD handler ───────────────────────────────────────────────────────

static SIGCHLD_COUNT: AtomicI32 = AtomicI32::new(0);

extern "C" fn sigchld_handler(_sig: c_int) {
    SIGCHLD_COUNT.fetch_add(1, Ordering::SeqCst);
}

unsafe fn install_sigchld_handler() -> bool {
    let act = zeroed_sigaction(Some(sigchld_handler));
    sigaction(SIGCHLD, &act, core::ptr::null_mut()) == 0
}

// ── a. SIGCHLD interrupts a blocking read() with EINTR ───────────────────────
//
// The child sleeps 300ms then exits; the parent is meanwhile blocked in
// read(0, ..., 1) with no data available. If SIGCHLD delivery is wired up
// correctly, the child's exit interrupts the read syscall, the handler runs
// (bumping SIGCHLD_COUNT), and read() returns -1/EINTR instead of hanging
// forever. (Depends on fd 0 being open and actually blocking when empty —
// true of the serial console this suite runs against.)
unsafe fn test_sigchld_interrupts_read() -> bool {
    let name = b"sigchld_interrupts_read\0";
    SIGCHLD_COUNT.store(0, Ordering::SeqCst);

    if !install_sigchld_handler() { return report(name, false); }

    let r = fork();
    if r == 0 {
        sleep_ms(300);
        exit(0);
    }
    if r < 0 { return report(name, false); }

    let mut buf = [0u8; 1];
    let rc = read(0, buf.as_mut_ptr() as *mut c_void, 1);
    let interrupted = rc == -1 && *__errno_location() == EINTR;
    let handler_ran = SIGCHLD_COUNT.load(Ordering::SeqCst) >= 1;
    let _ = buf;

    let mut status: c_int = 0;
    waitpid(r, &mut status, 0);

    report(name, interrupted && handler_ran)
}

// ── b. SIGCHLD interrupts a blocking nanosleep() with EINTR ─────────────────
//
// Same setup, but the parent blocks in nanosleep(2s) instead of read(). Some
// libc/kernel combinations swallow EINTR internally and just return early
// once woken rather than surfacing -1/EINTR to the caller; mirroring
// sigtest's level of rigor (it checks the documented contract held, not
// every legal implementation choice), this test accepts either outcome as
// long as the wakeup was actually caused by the signal: either nanosleep
// reports -1/EINTR, or it returns having elapsed well under the requested
// 2000ms with the handler flag set.
unsafe fn test_sigchld_interrupts_nanosleep() -> bool {
    let name = b"sigchld_interrupts_nanosleep\0";
    SIGCHLD_COUNT.store(0, Ordering::SeqCst);

    if !install_sigchld_handler() { return report(name, false); }

    let r = fork();
    if r == 0 {
        sleep_ms(300);
        exit(0);
    }
    if r < 0 { return report(name, false); }

    let start = now_ms();
    let req = timespec { tv_sec: 2, tv_nsec: 0 };
    let mut rem = timespec { tv_sec: 0, tv_nsec: 0 };
    let rc = nanosleep(&req, &mut rem);
    let elapsed = now_ms() - start;

    let handler_ran = SIGCHLD_COUNT.load(Ordering::SeqCst) >= 1;
    let interrupted_explicitly = rc == -1 && *__errno_location() == EINTR;
    let woke_early = elapsed < 1000; // well under the requested 2000ms
    let ok = handler_ran && (interrupted_explicitly || woke_early);

    let mut status: c_int = 0;
    waitpid(r, &mut status, 0);

    report(name, ok)
}

// ── c. SA_NOCLDWAIT with a handler still sends SIGCHLD (Linux) ───────────────
unsafe fn test_nocldwait_handler_gets_sigchld() -> bool {
    let name = b"nocldwait_handler_gets_sigchld\0";
    SIGCHLD_COUNT.store(0, Ordering::SeqCst);
    let mut act = zeroed_sigaction(Some(sigchld_handler));
    act.sa_flags = 2; // SA_NOCLDWAIT
    if sigaction(SIGCHLD, &act, core::ptr::null_mut()) != 0 { return report(name, false); }
    let r = fork();
    if r == 0 { sleep_ms(100); exit(0); }
    if r < 0 { return report(name, false); }
    let t0 = now_ms();
    while SIGCHLD_COUNT.load(Ordering::SeqCst) == 0 && now_ms() - t0 < 3000 { sleep_ms(10); }
    let ok = SIGCHLD_COUNT.load(Ordering::SeqCst) >= 1;
    install_sigchld_handler(); // back to plain
    let mut st: c_int = 0;
    waitpid(r, &mut st, 0);
    report(name, ok)
}

// ── d. pidfd + EPOLLET + waitid(P_PIDFD, WNOHANG): the one edge must find the zombie ──
unsafe fn test_pidfd_et_waitid_reaps() -> bool {
    let name = b"pidfd_et_waitid_reaps\0";
    let mut ok_all = true;
    for _ in 0..20 {
        let r = fork();
        if r == 0 { exit(0); }
        if r < 0 { return report(name, false); }
        let pfd = syscall(434, r as c_long, 0 as c_long) as c_int;
        let ep = epoll_create1(0);
        if pfd < 0 || ep < 0 { return report(name, false); }
        let mut ev = epoll_event { events: 1 | (1u32 << 31), data: 0 };
        if epoll_ctl(ep, 1, pfd, &mut ev) != 0 { return report(name, false); }
        let t0 = now_ms();
        let mut reaped = false;
        while now_ms() - t0 < 3000 {
            let mut out = epoll_event { events: 0, data: 0 };
            let n = epoll_wait(ep, &mut out, 1, 200);
            if n > 0 {
                let mut si = [0u8; 128];
                // P_PIDFD = 3, WEXITED | WNOHANG
                let rc = waitid(3, pfd as u32, si.as_mut_ptr(), 4 | 1);
                let pid = i32::from_ne_bytes([si[16], si[17], si[18], si[19]]);
                if rc == 0 && pid == r { reaped = true; break; }
            }
        }
        if !reaped { ok_all = false; let mut st: c_int = 0; waitpid(r, &mut st, 0); }
        close(ep); close(pfd);
        if !ok_all { break; }
    }
    report(name, ok_all)
}

// ── e. SIGCHLD still arrives once the zombie record pool has spilled ──────────
unsafe fn test_sigchld_after_zombie_pool_spill() -> bool {
    let name = b"sigchld_after_zombie_pool_spill\0";
    if !install_sigchld_handler() { return report(name, false); }
    let mut pids = [0 as pid_t; 300];
    let mut n = 0;
    while n < pids.len() {
        let r = fork();
        if r == 0 { exit(0); }
        if r < 0 { break; }
        pids[n] = r; n += 1;
        sleep_ms(2);
    }
    sleep_ms(200);
    SIGCHLD_COUNT.store(0, Ordering::SeqCst);
    let mut ok = true;
    let r = fork();
    if r == 0 { sleep_ms(50); exit(0); }
    if r > 0 {
        let t0 = now_ms();
        while SIGCHLD_COUNT.load(Ordering::SeqCst) == 0 && now_ms() - t0 < 3000 { sleep_ms(10); }
        ok = SIGCHLD_COUNT.load(Ordering::SeqCst) >= 1;
        let mut st: c_int = 0;
        waitpid(r, &mut st, 0);
    }
    for i in 0..n { let mut st: c_int = 0; waitpid(pids[i], &mut st, 0); }
    report(name, ok)
}

// ── f. SIGCHLD never arrives after waitpid returned the child ────────────────
//
// On Linux the signal is pending before the exit can be collected, so its
// handler has run by the time waitpid is back in user space. Odd rounds poll with
// WNOHANG, which collects the child as early as possible; even ones block.
unsafe fn test_no_sigchld_after_wait() -> bool {
    let name = b"no_sigchld_after_wait\0";
    const WNOHANG: c_int = 1;
    if !install_sigchld_handler() { return report(name, false); }
    sleep_ms(100);
    let mut late = 0;
    for i in 0..1000 {
        SIGCHLD_COUNT.store(0, Ordering::SeqCst);
        let r = fork();
        if r == 0 { exit(0); }
        if r < 0 { return report(name, false); }
        let mut st: c_int = 0;
        loop {
            let w = waitpid(r, &mut st, if i & 1 == 1 { WNOHANG } else { 0 });
            if w == r { break; }
            if w < 0 && *__errno_location() != EINTR { return report(name, false); }
        }
        if SIGCHLD_COUNT.load(Ordering::SeqCst) != 1 { late += 1; }
    }
    if late != 0 {
        let n = [b'0' + (late / 1000 % 10) as u8, b'0' + (late / 100 % 10) as u8, b'0' + (late / 10 % 10) as u8, b'0' + (late % 10) as u8];
        write(1, b"late signals of 1000: ".as_ptr(), 22);
        write(1, n.as_ptr(), 4);
        write(1, b"\n".as_ptr(), 1);
    }
    report(name, late == 0)
}
