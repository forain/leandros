//! waittest — regression coverage for wait4/waitpid semantics: WNOHANG
//! polling, blocking wait, ECHILD on no children, negative-pid
//! (process-group) reaping, and the WIFSIGNALED/WIFEXITED split in the
//! packed wait status.
//!
//! Modeled on forktest (fork()/waitpid() through real musl, plain exit
//! codes as the parent/child synchronization signal) and exercises the
//! wait4-specific surface forktest doesn't: WNOHANG polling loops, blocking
//! wait4(-1, ...), the ECHILD boundary, and wait4(-pgid, ...) after
//! setpgid().
//!
//! the libc does not export a standalone wait4(); its waitpid(pid, stat_loc,
//! options) issues the WAIT4 syscall directly (see musl's
//! header/sys_wait/mod.rs and platform/linux/mod.rs), including support for
//! pid < -1 meaning "any child whose process group equals |pid|" — exactly
//! wait4's negative-pid contract, and pid == -1 meaning "any child" — so
//! every "wait4(...)" call this suite's spec calls for is made through
//! musl's waitpid(), which issues the identical syscall under a POSIX
//! name (no rusage out-param, which nothing here needs).
//!
//! Initializes via musl crt1 -> main (same as pthreadtest/timertest/sigtest/
//! polltest/forktest/racetest) so TLS is set up — errno and the allocator
//! both need it.
//!
//! Each check prints "<name>: PASS" or "<name>: FAIL" to stdout (serial
//! console); a final "WAITTEST: PASS" line, or one "WAITTEST: FAIL <case>"
//! line per failing case (a/b/c/d), summarizes the run. `wait_main` returns
//! the number of failures as the exit code.
//!
//! Runtime note: wait4's WNOHANG/blocking/ECHILD/process-group semantics
//! are not yet implemented in the LeandrOS kernel as of this writing — this
//! suite is expected to fail at runtime until that lands. It exists to lock
//! in the intended Linux-compatible contract ahead of that kernel work.

#![no_std]
#![no_main]
#![feature(c_variadic)]
#![allow(non_camel_case_types)]

#[path = "../../muslrt/rt.rs"]
mod rt;

use core::ffi::c_void;

type c_int = i32;
type c_long = i64;
type time_t = i64;
type pid_t = i32;
type size_t = usize;

const WNOHANG: c_int = 1;
const ECHILD: c_int = 10;
const SIGKILL: c_int = 9;
const SIGTERM: c_int = 15;
const SIGILL:  c_int = 4;
const SIGSEGV: c_int = 11;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct timespec {
    pub tv_sec: time_t,
    pub tv_nsec: c_long,
}

// WEXITSTATUS / WIFEXITED on the musl/Linux wait-status encoding: a normal
// exit is `(code & 0xff) << 8`, and the low 7 bits are a terminating signal
// (0 ⇒ exited normally). Copied from forktest.
fn wifexited(status: c_int) -> bool { (status & 0x7f) == 0 }
fn wexitstatus(status: c_int) -> c_int { (status >> 8) & 0xff }
// WIFSIGNALED / WTERMSIG / WCOREDUMP, same encoding: the low 7 bits hold the
// terminating signal, and 0x80 says a core file was written. The `+1 >> 1`
// form is musl's — it excludes both 0 (exited) and 0x7f (stopped).
fn wifsignaled(status: c_int) -> bool { ((status & 0x7f) + 1) >> 1 > 0 }
fn wtermsig(status: c_int) -> c_int { status & 0x7f }
fn wcoredump(status: c_int) -> bool { status & 0x80 != 0 }

extern "C" {

    pub fn puts(s: *const u8) -> i32;
    pub fn write(fd: c_int, buf: *const c_void, count: size_t) -> isize;
    pub fn _exit(status: c_int) -> !;
    pub fn __errno_location() -> *mut c_int;

    pub fn fork() -> pid_t;
    pub fn waitpid(pid: pid_t, stat_loc: *mut c_int, options: c_int) -> pid_t;
    pub fn setpgid(pid: pid_t, pgid: pid_t) -> c_int;
    pub fn kill(pid: pid_t, sig: c_int) -> c_int;

    pub fn waitid(idtype: c_int, id: u32, infop: *mut u8, options: c_int) -> c_int;
    pub fn sched_getcpu() -> c_int;
    pub fn sched_setaffinity(pid: pid_t, size: size_t, mask: *const c_void) -> c_int;
    pub fn sched_getaffinity(pid: pid_t, size: size_t, mask: *mut c_void) -> c_int;

    fn syscall(nr: c_long, ...) -> c_long;
    fn pthread_create(t: *mut usize, attr: *const c_void, f: extern "C" fn(*mut c_void) -> *mut c_void, arg: *mut c_void) -> c_int;
    pub fn nanosleep(rqtp: *const timespec, rmtp: *mut timespec) -> c_int;
}

// ── Assembly entry point (identical to forktest's) ───────────────────────────



#[no_mangle]
pub unsafe extern "C" fn main(_argc: i32, _argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    let mut failures = 0;
    let mut failed_cases: [bool; 11] = [false; 11];

    if !test_wnohang_poll_until_exit() { failures += 1; failed_cases[0] = true; }
    if !test_blocking_wait_for_exit() { failures += 1; failed_cases[1] = true; }
    if !test_echild_no_children() { failures += 1; failed_cases[2] = true; }
    if !test_wait_on_process_group() { failures += 1; failed_cases[3] = true; }
    if !test_killed_by_sigterm() { failures += 1; failed_cases[4] = true; }
    if !test_killed_by_sigkill() { failures += 1; failed_cases[5] = true; }
    if !test_normal_exit_not_signalled() { failures += 1; failed_cases[6] = true; }
    if !test_segfault_reports_sigsegv() { failures += 1; failed_cases[7] = true; }
    if !test_bad_opcode_reports_sigill() { failures += 1; failed_cases[8] = true; }
    if !test_musl_waitid_getcpu() { failures += 1; failed_cases[9] = true; }
    if !test_waitid_without_wexited() { failures += 1; failed_cases[10] = true; }

    puts(b"--- waittest done ---\n\0".as_ptr());

    if failures == 0 {
        puts(b"WAITTEST: PASS\0".as_ptr());
    } else {
        let labels: [u8; 11] = [b'a', b'b', b'c', b'd', b'e', b'f', b'g', b'h', b'i', b'j', b'k'];
        for (i, &failed) in failed_cases.iter().enumerate() {
            if failed {
                let prefix = b"WAITTEST: FAIL ";
                write(1, prefix.as_ptr() as *const c_void, prefix.len());
                write(1, &labels[i] as *const u8 as *const c_void, 1);
                write(1, b"\n".as_ptr() as *const c_void, 1);
            }
        }
    }

    failures
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    unsafe { _exit(134); }
}

// ── Helpers ──────────────────────────────────────────────────────────────────

unsafe fn report(name: &[u8], passed: bool) -> bool {
    // One write(): a kernel console line must not splice into the verdict.
    let mut vline = [0u8; 160];
    let vn = (name.len() - 1).min(140);
    vline[..vn].copy_from_slice(&name[..vn]);
    let vsuf: &[u8] = if passed { b": PASS\n" } else { b": FAIL\n" };
    vline[vn..vn + 7].copy_from_slice(vsuf);
    write(1, vline.as_ptr() as *const c_void, vn + 7);
    passed
}

fn sleep_ms(ms: i64) {
    let req = timespec { tv_sec: ms / 1000, tv_nsec: (ms % 1000) * 1_000_000 };
    unsafe { nanosleep(&req, core::ptr::null_mut()); }
}

// ── a. WNOHANG poll loop until the child's exit is observed ─────────────────
//
// Before the child exits, waitpid(-1, &status, WNOHANG) may legitimately
// return 0 (no state change yet) rather than the child pid; the parent must
// keep polling with a short nanosleep between tries until it does. Bounded
// at 200 tries * 20ms = 4s so a kernel regression (WNOHANG never observing
// the exit) fails the test instead of hanging forever.
unsafe fn test_wnohang_poll_until_exit() -> bool {
    let name = b"wnohang_poll_until_exit\0";

    let r = fork();
    if r == 0 {
        _exit(42);
    }
    if r < 0 { return report(name, false); }

    let mut status: c_int = 0;
    let mut reaped: pid_t = 0;
    for _ in 0..200 {
        let w = waitpid(-1, &mut status, WNOHANG);
        if w == r {
            reaped = w;
            break;
        }
        if w < 0 { return report(name, false); }
        sleep_ms(20);
    }

    let ok = reaped == r && wifexited(status) && wexitstatus(status) == 42;
    report(name, ok)
}

// ── b. Blocking waitpid(-1, &status, 0) for a delayed exit ──────────────────

unsafe fn test_blocking_wait_for_exit() -> bool {
    let name = b"blocking_wait_for_exit\0";

    let r = fork();
    if r == 0 {
        sleep_ms(200);
        _exit(7);
    }
    if r < 0 { return report(name, false); }

    let mut status: c_int = 0;
    let waited = waitpid(-1, &mut status, 0);

    let ok = waited == r && wifexited(status) && wexitstatus(status) == 7;
    report(name, ok)
}

// ── c. ECHILD when the process has no children at all ───────────────────────
//
// By this point in the run both prior children (a, b) have already been
// reaped by their own tests, so this call has nothing to wait on.
unsafe fn test_echild_no_children() -> bool {
    let name = b"echild_no_children\0";

    let mut status: c_int = 0;
    let waited = waitpid(-1, &mut status, 0);
    let ok = waited == -1 && *__errno_location() == ECHILD;
    report(name, ok)
}

// ── d. waitpid(-pgid, ...) reaps a child placed in its own process group ────
//
// The parent moves the child into the group itself, before waiting. The
// earlier version had the child call setpgid(0, 0) and the parent wait on
// -child straight after fork(), which is a race on SMP: if the parent's
// waitpid ran before the child's setpgid, no child was in that group yet
// and the kernel answered ECHILD — correctly, exactly as Linux does. That
// flake was mis-filed as a kernel bug for two months. setpgid(child, child)
// from the parent is allowed for a child that has not exec'd (POSIX), and
// works whether the child is still running or already a zombie; the child's
// own setpgid(0, 0) is kept as an idempotent no-op so either order lands in
// the same state.
unsafe fn test_wait_on_process_group() -> bool {
    let name = b"wait_on_process_group\0";

    let r = fork();
    if r == 0 {
        setpgid(0, 0);
        _exit(0);
    }
    if r < 0 { return report(name, false); }

    if setpgid(r, r) != 0 {
        // Reap the child so the later ECHILD-shaped tests are not confused
        // by a stray zombie, then fail.
        let mut st: c_int = 0;
        waitpid(r, &mut st, 0);
        return report(name, false);
    }

    let mut status: c_int = 0;
    let waited = waitpid(-r, &mut status, 0);

    let ok = waited == r && wifexited(status);
    report(name, ok)
}

// ── e/f. A child killed by a signal reports WIFSIGNALED, not WIFEXITED ──────
//
// The kernel's fatal-signal path used to terminate the process with
// `exit_group(128 + signo)`, so waitpid reported WIFEXITED with a status of
// 143 (SIGTERM) or 137 (SIGKILL). `128 + signo` is the *shell's* convention
// for showing a signal death in `$?`; the wait status has its own encoding,
// and conflating them makes every WIFSIGNALED consumer — brush's job
// control, Rust's Command::status(), cosmic-term's SIGCHLD reaper — believe
// the child exited cleanly with a strange code.
//
// SIGTERM and SIGKILL are tested separately on purpose: SIGKILL is
// unblockable and cannot carry a handler, so it could plausibly take a
// different kernel path than an ordinary default-action terminate.
//
// The child bounds its own life (5 s of sleeps, then a normal exit) so a
// kernel that never delivers the signal fails this test instead of hanging
// the suite; a normal exit here reports WIFEXITED and fails the assertion.
unsafe fn killed_by(name: &[u8], sig: c_int) -> bool {
    let r = fork();
    if r == 0 {
        for _ in 0..50 { sleep_ms(100); }
        _exit(0);
    }
    if r < 0 { return report(name, false); }

    // Let the child reach its sleep loop; a signal sent before it has run at
    // all is still pending and delivered, but this keeps the test honest
    // about killing a *running* process.
    sleep_ms(100);
    if kill(r, sig) != 0 { return report(name, false); }

    let mut status: c_int = 0;
    let waited = waitpid(r, &mut status, 0);

    // WCOREDUMP must stay clear: this kernel writes no core files, so
    // claiming a dump would send consumers looking for a file that does not
    // exist.
    let ok = waited == r
        && wifsignaled(status)
        && wtermsig(status) == sig
        && !wifexited(status)
        && !wcoredump(status);
    report(name, ok)
}

unsafe fn test_killed_by_sigterm() -> bool {
    killed_by(b"killed_by_sigterm\0", SIGTERM)
}

unsafe fn test_killed_by_sigkill() -> bool {
    killed_by(b"killed_by_sigkill\0", SIGKILL)
}

// ── g. A normal exit still reports WIFEXITED with the right code ────────────
//
// The other half of the same encoding: fixing the signal case must not
// disturb `(code & 0xff) << 8`. Exit code 3 is chosen because it is small
// enough to be mistaken for a signal number if the two halves were ever
// swapped.
unsafe fn test_normal_exit_not_signalled() -> bool {
    let name = b"normal_exit_not_signalled\0";

    let r = fork();
    if r == 0 {
        _exit(3);
    }
    if r < 0 { return report(name, false); }

    let mut status: c_int = 0;
    let waited = waitpid(r, &mut status, 0);

    let ok = waited == r
        && wifexited(status)
        && wexitstatus(status) == 3
        && !wifsignaled(status)
        && wtermsig(status) == 0;
    report(name, ok)
}

// ── h/i. A CPU fault reports the *right* signal, not exit code 1 ────────────
//
// Death by CPU exception never goes through the signal machinery at all: the
// arch fault handlers kill the task directly, and they used to do it with
// `exit_group(1)` — which waitpid reports as a clean exit with code 1,
// indistinguishable from a program that chose to `return 1`. Two cases
// because one signal number would not prove the vector→signal mapping: a
// handler that answers SIGSEGV for everything passes h and fails i.
//
// Both children exit normally if the fault does not kill them, so a kernel
// that mishandles this fails the assertion instead of hanging the suite.
unsafe fn faulted_with(name: &[u8], sig: c_int, fault: unsafe fn()) -> bool {
    let r = fork();
    if r == 0 {
        fault();
        _exit(0); // reached only if the fault was not fatal — fails the test
    }
    if r < 0 { return report(name, false); }

    let mut status: c_int = 0;
    let waited = waitpid(r, &mut status, 0);

    let ok = waited == r
        && wifsignaled(status)
        && wtermsig(status) == sig
        && !wcoredump(status);
    report(name, ok)
}

// The null pointer goes through `black_box` so the compiler cannot see that
// the load is UB and replace it with its own trap instruction — which would
// make this test report SIGILL on a perfectly correct kernel.
unsafe fn null_deref() {
    let p = core::hint::black_box(0usize) as *const u8;
    let _ = core::ptr::read_volatile(p);
}

unsafe fn bad_opcode() {
    #[cfg(target_arch = "x86_64")]
    core::arch::asm!("ud2", options(nomem, nostack));
    #[cfg(target_arch = "aarch64")]
    core::arch::asm!("udf #0", options(nomem, nostack));
}

unsafe fn test_segfault_reports_sigsegv() -> bool {
    faulted_with(b"segfault_reports_sigsegv\0", SIGSEGV, null_deref)
}

unsafe fn test_bad_opcode_reports_sigill() -> bool {
    faulted_with(b"bad_opcode_reports_sigill\0", SIGILL, bad_opcode)
}

// musl wrappers: waitid(P_PID, WEXITED), sched_getcpu, sched_setaffinity /
// sched_getaffinity (the child pins itself to CPU 0 and must then report 0).
unsafe fn test_musl_waitid_getcpu() -> bool {
    let cpu = sched_getcpu();
    let mut all: u64 = 0;
    let ga = sched_getaffinity(0, 8, &mut all as *mut u64 as *mut c_void);
    let pid = fork();
    if pid == 0 {
        let one: u64 = 1;
        if sched_setaffinity(0, 8, &one as *const u64 as *const c_void) != 0 { _exit(11); }
        let mut got: u64 = 0;
        if sched_getaffinity(0, 8, &mut got as *mut u64 as *mut c_void) != 0 || got != 1 { _exit(12); }
        for _ in 0..50 { if sched_getcpu() != 0 { _exit(13); } }
        _exit(7);
    }
    let mut si = [0u8; 128];
    let r = waitid(1 /* P_PID */, pid as u32, si.as_mut_ptr(), 4 /* WEXITED */);
    // siginfo: si_signo @0, si_code @8 (CLD_EXITED = 1), si_pid @16, si_status @24 on LP64.
    let signo = i32::from_ne_bytes([si[0], si[1], si[2], si[3]]);
    let code = i32::from_ne_bytes([si[8], si[9], si[10], si[11]]);
    let spid = i32::from_ne_bytes([si[16], si[17], si[18], si[19]]);
    let status = i32::from_ne_bytes([si[24], si[25], si[26], si[27]]);
    let ok = cpu >= 0 && ga == 0 && all != 0 && pid > 0 && r == 0
        && signo == 17 && code == 1 && spid == pid && status == 7;
    report(b"relibc_waitid_getcpu\0", ok)
}

const WSTOPPED: c_int = 2;
const WEXITED: c_int = 4;
const WNOWAIT: c_int = 0x0100_0000;
#[cfg(target_arch = "x86_64")] const SYS_EXIT: c_long = 60;
#[cfg(target_arch = "aarch64")] const SYS_EXIT: c_long = 93;

extern "C" fn last_thread(_: *mut c_void) -> *mut c_void {
    sleep_ms(600);
    unsafe { _exit(3) }
}

/// waitid(P_PID, pid, options): 0 or the errno.
unsafe fn waitid_err(pid: pid_t, options: c_int) -> c_int {
    let mut si = [0u8; 128];
    if waitid(1, pid as u32, si.as_mut_ptr(), options) == 0 { 0 } else { *__errno_location() }
}

// A wait for stopped children only: a child that has exited does not count, from the moment it can be waited for (ECHILD, with
// and without WNOHANG), and stays there for a wait with WEXITED. A child that runs counts, also when only its first thread ended.
unsafe fn test_waitid_without_wexited() -> bool {
    let mut exited = true;
    for round in 0..200 {
        let pid = fork();
        if pid == 0 { _exit(5); }
        if waitid_err(pid, WEXITED | WNOWAIT) != 0 { exited = false; }
        // At once, and in some rounds after the kernel has freed the task.
        if round % 50 == 49 { sleep_ms(50); }
        if waitid_err(pid, WSTOPPED | WNOHANG) != ECHILD { exited = false; }
        if waitid_err(pid, WSTOPPED) != ECHILD { exited = false; }
        let mut st = 0;
        if waitpid(pid, &mut st, 0) != pid || !wifexited(st) || wexitstatus(st) != 5 { exited = false; }
    }
    // Exits while the parent waits for a stop.
    let pid = fork();
    if pid == 0 { sleep_ms(200); _exit(6); }
    let running = waitid_err(pid, WSTOPPED | WNOHANG) == 0;
    let ends = waitid_err(pid, WSTOPPED) == ECHILD;
    let mut st = 0;
    let left = waitpid(pid, &mut st, 0) == pid && wexitstatus(st) == 6;

    let pid = fork();
    if pid == 0 {
        let mut t = 0usize;
        if pthread_create(&mut t, core::ptr::null(), last_thread, core::ptr::null_mut()) != 0 { _exit(9); }
        syscall(SYS_EXIT, 0 as c_long);
    }
    sleep_ms(200);
    let threads = waitid_err(pid, WSTOPPED | WNOHANG) == 0;
    let after = waitid_err(pid, WSTOPPED) == ECHILD;
    let reaped = waitpid(pid, &mut st, 0) == pid && wexitstatus(st) == 3;
    let a = report(b"waitid_stopped_only_exited_child_echild\0", exited);
    let b = report(b"waitid_stopped_only_child_exits_meanwhile\0", running && ends && left);
    let c = report(b"waitid_stopped_only_leader_gone_still_child\0", threads && after && reaped);
    a && b && c
}
