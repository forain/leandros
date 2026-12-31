//! exectest — `#!` (shebang) scripts through `execve`, Linux `binfmt_script`
//! semantics, against fixtures staged in /bin by mkfs-f2fs-populated.py from
//! `userland/exectest/scripts/`:
//!
//!  1. `#!/bin/brush` script: argv becomes `[/bin/brush, /bin/<script>, args]`,
//!     so `$0` is the script and `$1` the first caller argument.
//!  2. `#!/usr/bin/env brush`: the one optional interpreter argument.
//!  3. A script whose interpreter is itself a script nests: the outer line's
//!     argument and path are inserted after the inner interpreter.
//!  4. Leading/trailing blanks on the `#!` line are ignored.
//!  5. A `#!` script without any execute bit → EACCES.
//!  6. A non-ELF, non-`#!` file → ENOEXEC.
//!  7. A `#!` naming a missing interpreter → ENOENT.
//!  8. A script that names itself as interpreter → ELOOP after the recursion
//!     limit.
//!  9. `/bin/start-cosmic-leandros` — the one production script — carries a
//!     `#!` line (the file is checked, not run).
//! 10. execve from a multi-threaded process: no sibling thread may observe the
//!     close-on-exec sweep. Linux kills the siblings (de_thread) *before*
//!     closing cloexec fds; closing first let a tokio worker blocked on its
//!     signal self-pipe (a SOCK_CLOEXEC socketpair) wake to EBADF and panic
//!     "Bad read on self-pipe" whenever brush ran `exec <cmd>`.
//! 11. stdio redirection through fork + dup2 + execve, the way a shell sets
//!     it up: `2>FILE`, `>&2` inside a child whose stderr was redirected by
//!     its parent (`sh -c 'cmd >&2' 2>FILE`), `>FILE 2>&1`, `2>&1 >FILE`
//!     against both the raw console and a pipe, `/dev/stdout` opened before a
//!     redirect, `/dev/console` while stdin is redirected, and the same
//!     shapes feeding a pipeline. Each on tmpfs (/tmp) and f2fs (/home, the home volume).
//! 12. an executable on tmpfs is mapped from the file's own pages (lazy, CoW): a copy of this binary in /tmp runs,
//!     keeps initialised .data and zeroed .bss, survives being unlinked while running, and a forked child's store
//!     to .data never reaches the parent or the file.
//! 13. exec of a FIFO → EACCES (never opened for exec, no hang); a 04754 root file the (unprivileged) caller can read
//!     but not execute → EACCES, never run with the owner's ids.
//! 14. privexec.rs (`exectest privexec` alone): an unprivileged caller's attacks on exec — execute-only images not
//!     dumpable, AT_SECURE, nosuid through symlinks, no exec-open fd leak, symlink flips and sibling dup2 swaps never
//!     lend set-id, errno cases.
//! 15. tracecases.rs (`exectest ptrace <off|0|1|2|3>` alone, on a kernel started with that `yama.ptrace_scope`): who may trace
//!     whom, and the stops strace needs. Not part of the plain run.
//!
//! Shape as sigtest2: musl crt1 -> main entry, "<name>: PASS"/"<name>: FAIL at
//! step N" per check, "EXECTEST: PASS"/"EXECTEST: FAIL <n>" summary, exit
//! code = failure count.

#![no_std]
#![no_main]
#![feature(c_variadic)]
#![allow(non_camel_case_types)]

#[path = "../../muslrt/rt.rs"]
mod rt;
#[allow(unused_imports)]
use rt::syscall;

use core::ffi::c_void;

mod outdir;
mod privexec;
mod interp;
mod tracecases;
mod gdbcases;
mod memcases;

type c_int = i32;
type c_long = i64;
type time_t = i64;
type pid_t = c_int;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct timespec {
    pub tv_sec: time_t,
    pub tv_nsec: c_long,
}

const SIGKILL: c_int = 9;
const WNOHANG: c_int = 1;

const O_RDONLY: c_int = 0;
const O_WRONLY: c_int = 1;
const O_CREAT:  c_int = 0o100;
const O_TRUNC:  c_int = 0o1000;

const ENOENT:  c_int = 2;
const ENOEXEC: c_int = 8;
const EACCES:  c_int = 13;
const ELOOP:   c_int = 40;

const F_GETFD: c_int = 1;
const F_GETFL: c_int = 3;
const F_SETFL: c_int = 4;
const O_NONBLOCK: c_int = 0o4000;

fn wifexited(s: c_int) -> bool    { s & 0x7f == 0 }
fn wexitstatus(s: c_int) -> c_int { (s >> 8) & 0xff }

extern "C" {

    pub fn puts(s: *const u8) -> i32;
    pub fn write(fd: i32, buf: *const u8, count: usize) -> isize;
    pub fn read(fd: i32, buf: *mut u8, count: usize) -> isize;
    pub fn open(path: *const u8, oflag: c_int, ...) -> c_int;
    pub fn close(fd: i32) -> i32;
    pub fn pipe(fds: *mut c_int) -> c_int;
    pub fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    pub fn dup2(oldfd: c_int, newfd: c_int) -> c_int;
    pub fn unlink(path: *const u8) -> c_int;
    pub fn mount(src: *const u8, tgt: *const u8, fs: *const u8, flags: u64, data: *const u8) -> c_int;
    pub fn umount(tgt: *const u8) -> c_int;
    pub fn mkdir(path: *const u8, mode: u32) -> c_int;
    pub fn rmdir(path: *const u8) -> c_int;
    pub fn geteuid() -> u32;
    pub fn chmod(path: *const u8, mode: u32) -> c_int;
    pub fn setxattr(path: *const u8, name: *const u8, value: *const u8, size: usize, flags: c_int) -> c_int;
    pub fn mkfifo(path: *const u8, mode: u32) -> c_int;
    pub fn setuid(uid: u32) -> c_int;
    pub fn setgid(gid: u32) -> c_int;
    pub fn exit(status: i32) -> !;
    pub fn _exit(status: i32) -> !;
    pub fn __errno_location() -> *mut c_int;

    pub fn fork() -> pid_t;
    pub fn waitpid(pid: pid_t, stat_loc: *mut c_int, options: c_int) -> pid_t;
    pub fn kill(pid: pid_t, sig: c_int) -> c_int;
    pub fn symlink(target: *const u8, linkpath: *const u8) -> c_int;
    pub fn execve(path: *const u8, argv: *const *const u8, envp: *const *const u8) -> c_int;
    pub fn getppid() -> pid_t;
    pub fn lseek(fd: c_int, off: i64, whence: c_int) -> i64;
    pub fn nanosleep(rqtp: *const timespec, rmtp: *mut timespec) -> c_int;
    pub fn socketpair(domain: c_int, kind: c_int, protocol: c_int, sv: *mut c_int) -> c_int;
    pub fn pthread_create(
        thread: *mut usize,
        attr: *const c_void,
        start_routine: extern "C" fn(*mut c_void) -> *mut c_void,
        arg: *mut c_void,
    ) -> c_int;
}



const ENVP: [*const u8; 3] = [
    b"PATH=/usr/bin:/bin\0".as_ptr(),
    b"HOME=/root\0".as_ptr(),
    core::ptr::null(),
];

#[no_mangle]
pub unsafe extern "C" fn main(argc_c: i32, argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    let argc = argc_c as isize;
    // Re-exec target for test 10: exit at once, touching nothing.
    if argc > 1 && cstr_is(*argv.add(1), b"--exit0\0") { return 0; }
    if argc > 1 && cstr_is(*argv.add(1), b"--euid0\0") { return if geteuid() == 0 { 0 } else { 1 }; }
    // Re-exec targets for test 11.
    if argc > 2 && cstr_is(*argv.add(1), b"--bgfd\0") { bgfd_stage(*argv.add(2)); }
    if argc > 2 && cstr_is(*argv.add(1), b"--tmpimg\0") { return tmpimg_stage(*argv.add(2)); }
    if argc > 1 { if let Some(c) = privexec::stage(*argv.add(1)) { return c; } }
    // `exectest privexec`: only the exec privilege/identity attack cases.
    if argc > 1 && cstr_is(*argv.add(1), b"privexec\0") {
        let f = privexec::run_all();
        puts(if f == 0 { b"EXECTEST PRIVEXEC: PASS\0".as_ptr() } else { b"EXECTEST PRIVEXEC: FAIL\0".as_ptr() });
        return f;
    }
    // `exectest interp [dir]`: only the ELF interpreter cases.
    if argc > 1 && cstr_is(*argv.add(1), b"interp\0") {
        let dir = if argc > 2 { Some(core::ffi::CStr::from_ptr(*argv.add(2) as *const _).to_bytes_with_nul()) } else { None };
        let f = interp::run_all(dir);
        puts(if f == 0 { b"EXECTEST INTERP: PASS\0".as_ptr() } else { b"EXECTEST INTERP: FAIL\0".as_ptr() });
        return f;
    }
    // `exectest outdir [dir]`: paths below a directory outside the caller's mount tree.
    if argc > 1 && cstr_is(*argv.add(1), b"outdir\0") {
        let only = if argc > 2 { Some(core::ffi::CStr::from_ptr(*argv.add(2) as *const _).to_bytes()) } else { None };
        return outdir::run_all(only);
    }
    // `exectest ptrace <off|gdb|0|1|2|3>`: ptrace(2) under the scope the kernel was started with.
    if argc > 2 && cstr_is(*argv.add(1), b"ptrace\0") {
        let f = tracecases::run_all(*argv.add(2));
        puts(if f == 0 { b"EXECTEST PTRACE: PASS\0".as_ptr() } else { b"EXECTEST PTRACE: FAIL\0".as_ptr() });
        return f;
    }
    // `exectest mvmount [dir]`: rename of a directory with mounts below it.
    if argc > 1 && cstr_is(*argv.add(1), b"mvmount\0") {
        let only = if argc > 2 { Some(core::ffi::CStr::from_ptr(*argv.add(2) as *const _).to_bytes()) } else { None };
        return outdir::mvmount::run_all(only);
    }
    if argc > 1 { redir_stage(*argv.add(1)); }
    // `exectest bgfd`: only the background-child fd survival cases (L5.6).
    if argc > 1 && cstr_is(*argv.add(1), b"bgfd\0") {
        let f = test_bgfd_all();
        puts(if f == 0 { b"EXECTEST BGFD: PASS\0".as_ptr() } else { b"EXECTEST BGFD: FAIL\0".as_ptr() });
        return f;
    }

    let mut failures = 0;

    if !test_script_argv() { failures += 1; }
    if !test_env_interpreter_arg() { failures += 1; }
    if !test_nested_interpreter() { failures += 1; }
    if !test_blank_trimming() { failures += 1; }
    if !test_noexec_bit_eacces() { failures += 1; }
    if !test_plain_file_enoexec() { failures += 1; }
    if !test_missing_interpreter_enoent() { failures += 1; }
    if !test_self_interpreter_eloop() { failures += 1; }
    if !test_launcher_has_shebang() { failures += 1; }
    failures += test_execveat_all();
    if !test_exec_hides_cloexec_from_siblings() { failures += 1; }
    failures += test_bgfd_all();
    if !test_tmpfs_image() { failures += 1; }
    if !test_fifo_eacces() { failures += 1; }
    if !test_setuid_unexec_eacces() { failures += 1; }
    for (i, p) in [b"/.exectest-suidroot\0".as_slice(), b"/home/.exectest-suidhome\0".as_slice()].iter().enumerate() {
        if !test_setuid_runs(p, b"setuid_euid0\0", i as i32 + 1, false, 0o4755) { failures += 1; }
        // Execute-only set-id (04711, caller cannot read it): still runs as the owner, as on Linux.
        if !test_setuid_runs(p, b"setuid_execonly_euid0\0", i as i32 + 1, false, 0o4711) { failures += 1; }
    }
    for (i, p) in [b"/tmp/.exectest-acl\0".as_slice(), b"/home/.exectest-acl\0".as_slice()].iter().enumerate() {
        if !test_acl_exec(p, b"acl_rx_runs\0", i as i32, 5, true) { failures += 1; }
        if !test_acl_exec(p, b"acl_r_eacces\0", i as i32, 4, false) { failures += 1; }
    }
    failures += test_setuid_mounts(false) + test_setuid_mounts(true);
    failures += privexec::run_all();
    failures += interp::run_all(None);
    if !test_setuid_runs(b"/mnt/ovlm/suid\0", b"setuid_overlay_euid0\0", 0, true, 0o4755) { failures += 1; }
    for base in [b"/tmp/.exectest-redir\0".as_slice(), b"/home/.exectest-redir\0".as_slice()] {
        for (i, c) in REDIR_CASES.iter().enumerate() {
            if !test_redir(base, c, i) { failures += 1; }
        }
    }

    puts(b"--- exectest done ---\0".as_ptr());
    if failures == 0 {
        puts(b"EXECTEST: PASS\0".as_ptr());
    } else {
        let mut line = *b"EXECTEST: FAIL 00\0";
        line[15] = b'0' + (failures as u8 / 10 % 10);
        line[16] = b'0' + (failures as u8 % 10);
        puts(line.as_ptr());
    }
    failures
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    unsafe { exit(134); }
}

// ── Helpers ────────────────────────────────────────────────────────────────

unsafe fn report(name: &[u8], ok: bool) -> bool {
    write(1, name.as_ptr(), name.len() - 1);
    if ok { puts(b": PASS\0".as_ptr()); } else { puts(b": FAIL\0".as_ptr()); }
    ok
}

unsafe fn fail_at(name: &[u8], step: u8) -> bool {
    write(1, name.as_ptr(), name.len() - 1);
    let mut tail = *b": FAIL at step 00\0";
    tail[15] = b'0' + step / 10;
    tail[16] = b'0' + step % 10;
    puts(tail.as_ptr());
    false
}

unsafe fn nap() {
    let ts = timespec { tv_sec: 0, tv_nsec: 10_000_000 };
    nanosleep(&ts, core::ptr::null_mut());
}

/// What one `execve` attempt produced: the child's exit status and whatever
/// it wrote to stdout (an exec failure exits with `errno`).
struct Run {
    status: c_int,
    out: [u8; 256],
    out_len: usize,
}

/// fork; child: stdout → pipe, execve(path, argv, ENVP), `_exit(errno)` on
/// failure. Parent: collect stdout (nonblocking, ~5 s budget) and the status.
unsafe fn run(path: &[u8], argv: &[*const u8]) -> Option<Run> {
    let mut fds: [c_int; 2] = [0; 2];
    if pipe(fds.as_mut_ptr()) != 0 { return None; }
    let (rfd, wfd) = (fds[0], fds[1]);
    let fl = fcntl(rfd, F_GETFL, 0);
    if fl < 0 || fcntl(rfd, F_SETFL, fl | O_NONBLOCK) != 0 { return None; }

    let child = fork();
    if child < 0 { return None; }
    if child == 0 {
        close(rfd);
        dup2(wfd, 1);
        if wfd != 1 { close(wfd); }
        execve(path.as_ptr(), argv.as_ptr(), ENVP.as_ptr());
        _exit(*__errno_location());
    }
    close(wfd);

    let mut r = Run { status: 0, out: [0u8; 256], out_len: 0 };
    let mut reaped = false;
    let mut eof = false;
    for _ in 0..500 {
        if !eof && r.out_len < r.out.len() {
            let n = read(rfd, r.out.as_mut_ptr().add(r.out_len), r.out.len() - r.out_len);
            if n > 0 { r.out_len += n as usize; continue; }
            if n == 0 { eof = true; }
        }
        if !reaped {
            let mut st: c_int = 0;
            let w = waitpid(child, &mut st, WNOHANG);
            if w == child { r.status = st; reaped = true; }
            else if w < 0 { break; }
        }
        if reaped && (eof || r.out_len >= r.out.len()) { break; }
        nap();
    }
    close(rfd);
    if !reaped {
        kill(child, SIGKILL);
        let mut st: c_int = 0;
        for _ in 0..300 {
            if waitpid(child, &mut st, WNOHANG) == child { break; }
            nap();
        }
        return None;
    }
    Some(r)
}

fn out_is(r: &Run, want: &[u8]) -> bool {
    // brush's echo ends the line with '\n'; the pty is not involved here, so
    // no CR translation. Accept an optional trailing newline.
    let got = &r.out[..r.out_len];
    got == want || (got.len() == want.len() + 1 && &got[..want.len()] == want && got[want.len()] == b'\n')
}

unsafe fn exec_errno_is(name: &[u8], path: &[u8], want: c_int) -> bool {
    let argv: [*const u8; 2] = [path.as_ptr(), core::ptr::null()];
    let r = match run(path, &argv) { Some(r) => r, None => return fail_at(name, 1) };
    if !wifexited(r.status) { return fail_at(name, 2); }
    if wexitstatus(r.status) != want {
        // Say what came back instead: "<name>: FAIL at step 03" then the errno.
        let got = wexitstatus(r.status) as u8;
        let mut line = *b"  execve errno 000\0";
        line[15] = b'0' + got / 100;
        line[16] = b'0' + (got / 10) % 10;
        line[17] = b'0' + got % 10;
        puts(line.as_ptr());
        return fail_at(name, 3);
    }
    report(name, true)
}

// ── 1. argv rewriting: interpreter, script path, caller args ───────────────

unsafe fn test_script_argv() -> bool {
    let name = b"script_argv\0";
    let path = b"/bin/exectest-echo.sh\0";
    // argv[0] as the caller names it is dropped; the script path replaces it.
    let argv: [*const u8; 4] = [b"whatever\0".as_ptr(), b"one\0".as_ptr(), b"two\0".as_ptr(), core::ptr::null()];
    let r = match run(path, &argv) { Some(r) => r, None => return fail_at(name, 1) };
    if !wifexited(r.status) || wexitstatus(r.status) != 0 { return fail_at(name, 2); }
    if !out_is(&r, b"ARGS:/bin/exectest-echo.sh:one:two") {
        write(1, b"  got: ".as_ptr(), 7);
        write(1, r.out.as_ptr(), r.out_len);
        return fail_at(name, 3);
    }
    report(name, true)
}

// ── 2. `#!/usr/bin/env brush` — the optional interpreter argument ──────────

unsafe fn test_env_interpreter_arg() -> bool {
    let name = b"env_interpreter_arg\0";
    // env must exist for this to mean anything.
    let e = open(b"/usr/bin/env\0".as_ptr(), O_RDONLY);
    if e < 0 { return fail_at(name, 1); }
    close(e);
    let path = b"/bin/exectest-env.sh\0";
    let argv: [*const u8; 3] = [path.as_ptr(), b"arg\0".as_ptr(), core::ptr::null()];
    let r = match run(path, &argv) { Some(r) => r, None => return fail_at(name, 2) };
    if !wifexited(r.status) || wexitstatus(r.status) != 0 { return fail_at(name, 3); }
    if !out_is(&r, b"ENV:/bin/exectest-env.sh:arg") {
        write(1, b"  got: ".as_ptr(), 7);
        write(1, r.out.as_ptr(), r.out_len);
        return fail_at(name, 4);
    }
    report(name, true)
}

// ── 3. an interpreter that is itself a script ──────────────────────────────

unsafe fn test_nested_interpreter() -> bool {
    let name = b"nested_interpreter\0";
    // exectest-nested.sh: `#!/bin/exectest-echo.sh nestedarg`
    // → [/bin/exectest-echo.sh, nestedarg, /bin/exectest-nested.sh]
    // → [/bin/brush, /bin/exectest-echo.sh, nestedarg, /bin/exectest-nested.sh]
    let path = b"/bin/exectest-nested.sh\0";
    let argv: [*const u8; 2] = [path.as_ptr(), core::ptr::null()];
    let r = match run(path, &argv) { Some(r) => r, None => return fail_at(name, 1) };
    if !wifexited(r.status) || wexitstatus(r.status) != 0 { return fail_at(name, 2); }
    if !out_is(&r, b"ARGS:/bin/exectest-echo.sh:nestedarg:/bin/exectest-nested.sh") {
        write(1, b"  got: ".as_ptr(), 7);
        write(1, r.out.as_ptr(), r.out_len);
        return fail_at(name, 3);
    }
    report(name, true)
}

// ── 4. blanks around the interpreter are not part of it ────────────────────

unsafe fn test_blank_trimming() -> bool {
    let name = b"blank_trimming\0";
    let path = b"/bin/exectest-trail.sh\0";
    let argv: [*const u8; 2] = [path.as_ptr(), core::ptr::null()];
    let r = match run(path, &argv) { Some(r) => r, None => return fail_at(name, 1) };
    if !wifexited(r.status) || wexitstatus(r.status) != 0 { return fail_at(name, 2); }
    if !out_is(&r, b"TRAIL:/bin/exectest-trail.sh") {
        write(1, b"  got: ".as_ptr(), 7);
        write(1, r.out.as_ptr(), r.out_len);
        return fail_at(name, 3);
    }
    report(name, true)
}

// ── 5–8. failure modes ─────────────────────────────────────────────────────

unsafe fn test_noexec_bit_eacces() -> bool {
    exec_errno_is(b"noexec_bit_eacces\0", b"/bin/exectest-noexec.sh\0", EACCES)
}

unsafe fn test_plain_file_enoexec() -> bool {
    exec_errno_is(b"plain_file_enoexec\0", b"/bin/exectest-data.txt\0", ENOEXEC)
}

unsafe fn test_missing_interpreter_enoent() -> bool {
    exec_errno_is(b"missing_interpreter_enoent\0", b"/bin/exectest-missing.sh\0", ENOENT)
}

unsafe fn test_self_interpreter_eloop() -> bool {
    exec_errno_is(b"self_interpreter_eloop\0", b"/bin/exectest-loop.sh\0", ELOOP)
}

// ── 13. exec opens the file once and checks that very file ─────────────────

unsafe fn test_fifo_eacces() -> bool {
    let path = b"/tmp/.exectest-fifo ";
    unlink(path.as_ptr());
    if mkfifo(path.as_ptr(), 0o755) != 0 { return fail_at(b"fifo_eacces\0", 1); }
    let ok = exec_errno_is(b"fifo_eacces\0", path, EACCES);
    unlink(path.as_ptr());
    ok
}

unsafe fn test_setuid_unexec_eacces() -> bool {
    let name = b"setuid_unexec_eacces\0";
    let path = b"/tmp/.exectest-suid\0";
    let src = open(b"/bin/exectest\0".as_ptr(), O_RDONLY);
    if src < 0 { puts(b"setuid_unexec_eacces: SKIP (no /bin/exectest)\0".as_ptr()); return true; }
    unlink(path.as_ptr());
    let dst = open(path.as_ptr(), O_WRONLY | O_CREAT | O_TRUNC, 0o755);
    if dst < 0 { close(src); return fail_at(name, 1); }
    let mut buf = [0u8; 4096];
    loop {
        let n = read(src, buf.as_mut_ptr(), buf.len());
        if n <= 0 { break; }
        if write(dst, buf.as_ptr(), n as usize) != n { close(src); close(dst); return fail_at(name, 2); }
    }
    close(src); close(dst);
    // root-owned, setuid, others may read but not execute
    if chmod(path.as_ptr(), 0o4754) != 0 { unlink(path.as_ptr()); return fail_at(name, 3); }
    let child = fork();
    if child < 0 { unlink(path.as_ptr()); return fail_at(name, 4); }
    if child == 0 {
        if setgid(1000) != 0 || setuid(1000) != 0 { _exit(250); }
        let argv: [*const u8; 3] = [path.as_ptr(), b"--exit0\0".as_ptr(), core::ptr::null()];
        execve(path.as_ptr(), argv.as_ptr(), ENVP.as_ptr());
        _exit(*__errno_location());
    }
    let mut st: c_int = 0;
    let w = waitpid(child, &mut st, 0);
    unlink(path.as_ptr());
    if w != child || !wifexited(st) { return fail_at(name, 5); }
    if wexitstatus(st) != EACCES { return fail_at(name, 6); }
    report(name, true)
}

/// A 0700 root copy of this binary with an access ACL `user:1000:<perm>`: uid 1000 may exec it only through the ACL
/// (perm 5 = r-x: runs; perm 4 = r--: EACCES).
unsafe fn test_acl_exec(path: &[u8], name: &[u8], _n: i32, perm: u16, ok: bool) -> bool {
    let src = open(b"/bin/exectest\0".as_ptr(), O_RDONLY);
    if src < 0 { puts(b"acl_exec: SKIP (no /bin/exectest)\0".as_ptr()); return true; }
    unlink(path.as_ptr());
    let dst = open(path.as_ptr(), O_WRONLY | O_CREAT | O_TRUNC, 0o700);
    if dst < 0 { close(src); return fail_at(name, 1); }
    let mut buf = [0u8; 4096];
    loop {
        let n = read(src, buf.as_mut_ptr(), buf.len());
        if n <= 0 { break; }
        if write(dst, buf.as_ptr(), n as usize) != n { close(src); close(dst); return fail_at(name, 2); }
    }
    close(src); close(dst);
    if chmod(path.as_ptr(), 0o700) != 0 { return fail_at(name, 3); }
    // posix_acl_xattr v2: user::rwx user:1000:<perm> group::--- mask::<perm|rwx> other::---
    let mut acl = [0u8; 4 + 6 * 8];
    acl[0..4].copy_from_slice(&2u32.to_le_bytes());
    let ents: [(u16, u16, u32); 6] = [(1, 7, !0), (2, perm, 1000), (4, 0, !0), (8, 0, 1000 + 1), (0x10, 7, !0), (0x20, 0, !0)];
    for (i, (tag, pm, id)) in ents.iter().enumerate() {
        let o = 4 + i * 8;
        acl[o..o + 2].copy_from_slice(&tag.to_le_bytes());
        acl[o + 2..o + 4].copy_from_slice(&pm.to_le_bytes());
        acl[o + 4..o + 8].copy_from_slice(&id.to_le_bytes());
    }
    // (the group:1001 entry keeps the ACL non-trivial for filesystems that fold a minimal one into the mode)
    if setxattr(path.as_ptr(), b"system.posix_acl_access\0".as_ptr(), acl.as_ptr(), acl.len(), 0) != 0 {
        unlink(path.as_ptr());
        return fail_at(name, 4);
    }
    let child = fork();
    if child < 0 { unlink(path.as_ptr()); return fail_at(name, 5); }
    if child == 0 {
        if setgid(1000) != 0 || setuid(1000) != 0 { _exit(250); }
        let argv: [*const u8; 3] = [path.as_ptr(), b"--exit0\0".as_ptr(), core::ptr::null()];
        execve(path.as_ptr(), argv.as_ptr(), ENVP.as_ptr());
        _exit(*__errno_location());
    }
    let mut st: c_int = 0;
    let w = waitpid(child, &mut st, 0);
    unlink(path.as_ptr());
    if w != child || !wifexited(st) { return fail_at(name, 6); }
    let code = wexitstatus(st);
    if ok { if code != 0 { return fail_at(name, 7); } } else if code != EACCES { return fail_at(name, 8); }
    report(name, true)
}

/// A set-user-ID program on a tmpfs, or on an overlay whose layer is on a tmpfs, runs as its owner unless the mount is nosuid; a
/// remount changes that both ways, and a new mount namespace has it as it is.
unsafe fn test_setuid_mounts(overlay: bool) -> i32 {
    const NOSUID: u64 = 2;
    const REMOUNT: u64 = 32;
    const BIND: u64 = 4096;
    let (dir, prog) = (b"/mnt/.exectest-tmpfs\0".as_slice(), b"/mnt/.exectest-tmpfs/suid\0".as_slice());
    let (layer, lprog) = (b"/tmp/.exectest-lay\0".as_slice(), b"/tmp/.exectest-lay/suid\0".as_slice());
    // Exit code of `prog --euid0` started by user 1000: 0 as root, 1 not. `ns`: in a new mount namespace.
    let run = |ns: bool| {
        let child = fork();
        if child == 0 {
            if ns && !privexec::new_mount_ns() { _exit(249); }
            if setgid(1000) != 0 || setuid(1000) != 0 { _exit(250); }
            let argv: [*const u8; 3] = [prog.as_ptr(), b"--euid0\0".as_ptr(), core::ptr::null()];
            execve(prog.as_ptr(), argv.as_ptr(), ENVP.as_ptr());
            _exit(251);
        }
        let mut st: c_int = 0;
        if child < 0 || waitpid(child, &mut st, 0) != child || !wifexited(st) { -1 } else { wexitstatus(st) }
    };
    let on = |flags: u64| {
        let (ty, data): (&[u8], *const u8) = if !overlay { (b"tmpfs\0", core::ptr::null()) }
            else { (b"overlay\0", if flags & REMOUNT != 0 { core::ptr::null() } else { b"lowerdir=/tmp/.exectest-lay\0".as_ptr() }) };
        // An overlay without an upper layer is read-only: a remount must ask for that too (EROFS).
        let ro = if overlay && flags & REMOUNT != 0 && flags & BIND == 0 { 1 } else { 0 };
        mount(ty.as_ptr(), dir.as_ptr(), ty.as_ptr(), flags | ro, data) == 0
    };
    let mut failures = 0;
    mkdir(dir.as_ptr(), 0o755);
    if overlay {
        mkdir(layer.as_ptr(), 0o755);
        if !privexec::stage_copy(lprog, 0o4755, false) { fail_at(b"setuid_overlay\0", 2); return 1; }
    }
    type Step = (&'static [u8], &'static [u8], u64, i32);
    let steps: [Step; 8] = [
        (b"setuid_tmpfs\0", b"setuid_overlay\0", 0, 0),
        (b"setuid_tmpfs_bind_remount_nosuid\0", b"setuid_overlay_bind_remount_nosuid\0", REMOUNT | BIND | NOSUID, 1),
        (b"setuid_tmpfs_bind_remount_suid\0", b"setuid_overlay_bind_remount_suid\0", REMOUNT | BIND, 0),
        (b"", b"", 0, 0),
        (b"setuid_tmpfs_nosuid\0", b"setuid_overlay_nosuid\0", NOSUID, 1),
        (b"setuid_tmpfs_nosuid_remounted\0", b"setuid_overlay_nosuid_remounted\0", REMOUNT | NOSUID, 1),
        (b"setuid_tmpfs_remount_suid\0", b"setuid_overlay_remount_suid\0", REMOUNT, 0),
        (b"setuid_tmpfs_remount_nosuid\0", b"setuid_overlay_remount_nosuid\0", REMOUNT | NOSUID, 1),
    ];
    let mut mounted = false;
    for (tname, oname, flags, want) in steps {
        let name = if overlay { oname } else { tname };
        if name.is_empty() { if mounted { umount(dir.as_ptr()); mounted = false; } continue; }
        if flags & REMOUNT != 0 && !mounted { continue; } // said already
        if !on(flags) { fail_at(name, 1); failures += 1; continue; }
        // The directory of a new tmpfs is 1777: user 1000 reaches the program.
        if flags & REMOUNT == 0 {
            mounted = true;
            if !overlay && !privexec::stage_copy(prog, 0o4755, false) { fail_at(name, 2); failures += 1; continue; }
        }
        if run(false) != want { fail_at(name, 3); failures += 1; }
        else if run(true) != want { fail_at(name, 4); failures += 1; }
        else { report(name, true); }
    }
    if mounted { umount(dir.as_ptr()); }
    rmdir(dir.as_ptr());
    if overlay { rmdir_layer(layer, lprog); }
    failures
}

/// A 04755 root copy of this binary at `path` (or, for `overlay`, in a lower layer mounted at /mnt/ovlm), run by
/// uid 1000 with `--euid0`: it must come up with euid 0 whichever loader path (lazy f2fs/tmpfs, eager overlay) took it.
unsafe fn test_setuid_runs(path: &[u8], name: &[u8], _n: i32, overlay: bool, mode: u32) -> bool {
    let layer = b"/tmp/.exectest-ovl\0";
    let lpath = b"/tmp/.exectest-ovl/suid\0";
    let real: &[u8] = if overlay { lpath } else { path };
    let src = open(b"/bin/exectest\0".as_ptr(), O_RDONLY);
    if src < 0 { puts(b"setuid_runs: SKIP (no /bin/exectest)\0".as_ptr()); return true; }
    if overlay { rmdir_layer(layer, lpath); mkdir(layer.as_ptr(), 0o755); }
    unlink(real.as_ptr());
    let dst = open(real.as_ptr(), O_WRONLY | O_CREAT | O_TRUNC, 0o755);
    if dst < 0 { close(src); return fail_at(name, 1); }
    let mut buf = [0u8; 4096];
    loop {
        let n = read(src, buf.as_mut_ptr(), buf.len());
        if n <= 0 { break; }
        if write(dst, buf.as_ptr(), n as usize) != n { close(src); close(dst); return fail_at(name, 2); }
    }
    close(src); close(dst);
    if chmod(real.as_ptr(), mode) != 0 { return fail_at(name, 3); }
    let mut mounted = false;
    if overlay {
        if mount(b"overlay\0".as_ptr(), b"/mnt/ovlm\0".as_ptr(), b"overlay\0".as_ptr(), 0,
                 b"lowerdir=/tmp/.exectest-ovl\0".as_ptr()) != 0 {
            rmdir_layer(layer, lpath);
            puts(b"setuid_overlay_euid0: SKIP (no overlay mount)\0".as_ptr());
            return true;
        }
        mounted = true;
    }
    let child = fork();
    if child < 0 { return fail_at(name, 4); }
    if child == 0 {
        if setgid(1000) != 0 || setuid(1000) != 0 { _exit(250); }
        let argv: [*const u8; 3] = [path.as_ptr(), b"--euid0\0".as_ptr(), core::ptr::null()];
        execve(path.as_ptr(), argv.as_ptr(), ENVP.as_ptr());
        _exit(251);
    }
    let mut st: c_int = 0;
    let w = waitpid(child, &mut st, 0);
    if mounted { umount(b"/mnt/ovlm\0".as_ptr()); }
    if overlay { rmdir_layer(layer, lpath); } else { unlink(path.as_ptr()); }
    if w != child || !wifexited(st) { return fail_at(name, 5); }
    if wexitstatus(st) != 0 { return fail_at(name, 6); }
    report(name, true)
}
unsafe fn rmdir_layer(layer: &[u8], f: &[u8]) { unlink(f.as_ptr()); rmdir(layer.as_ptr()); }

// ── 9. the session launcher is directly executable ─────────────────────────

unsafe fn test_launcher_has_shebang() -> bool {
    let name = b"launcher_has_shebang\0";
    let fd = open(b"/bin/start-cosmic-leandros\0".as_ptr(), O_RDONLY);
    if fd < 0 {
        // Not staged on this image (no artifacts tree): nothing to check.
        puts(b"launcher_has_shebang: SKIP (not staged)\0".as_ptr());
        return true;
    }
    let mut head = [0u8; 8];
    let n = read(fd, head.as_mut_ptr(), head.len());
    close(fd);
    if n < 2 { return fail_at(name, 1); }
    if &head[..2] != b"#!" { return fail_at(name, 2); }
    report(name, true)
}

// ── 12. exec of a tmpfs image ──────────────────────────────────────────────

static mut TI_DATA: [u8; 8] = *b"initdata";
static mut TI_BSS: [u8; 20000] = [0; 20000];

/// Runs as the exec'd copy: .data/.bss intact, unlink self, text still runs, CoW across fork.
unsafe fn tmpimg_stage(path: *const u8) -> i32 {
    let d = &mut *core::ptr::addr_of_mut!(TI_DATA);
    let b = &mut *core::ptr::addr_of_mut!(TI_BSS);
    if d != b"initdata" { return 1; }
    if b.iter().any(|&x| x != 0) { return 2; }
    if unlink(path) != 0 { return 3; }
    d[0] = b'X';
    b[19999] = 7;
    let c = fork();
    if c < 0 { return 4; }
    if c == 0 {
        d[0] = b'Y'; b[19999] = 9;
        _exit(if d[0] == b'Y' && b[19999] == 9 { 0 } else { 5 });
    }
    let mut st: c_int = 0;
    if waitpid(c, &mut st, 0) != c || !wifexited(st) || wexitstatus(st) != 0 { return 6; }
    if d[0] != b'X' || b[19999] != 7 { return 7; }
    0
}

unsafe fn test_tmpfs_image() -> bool {
    let name = b"tmpfs_image\0";
    let path = b"/tmp/.exectest-tmpimg\0";
    let src = open(b"/bin/exectest\0".as_ptr(), O_RDONLY);
    if src < 0 { puts(b"tmpfs_image: SKIP (no /bin/exectest)\0".as_ptr()); return true; }
    let dst = open(path.as_ptr(), O_WRONLY | O_CREAT | O_TRUNC, 0o755);
    if dst < 0 { close(src); return fail_at(name, 1); }
    let mut buf = [0u8; 4096];
    loop {
        let n = read(src, buf.as_mut_ptr(), buf.len());
        if n <= 0 { break; }
        if write(dst, buf.as_ptr(), n as usize) != n { close(src); close(dst); return fail_at(name, 2); }
    }
    close(src); close(dst);
    // Twice: the second run maps the object the first one promoted.
    for step in 3..5u8 {
        let argv: [*const u8; 4] = [path.as_ptr(), b"--tmpimg\0".as_ptr(), path.as_ptr(), core::ptr::null()];
        let Some(r) = run(path, &argv) else { unlink(path.as_ptr()); return fail_at(name, step); };
        if !(wifexited(r.status) && wexitstatus(r.status) == 0) { unlink(path.as_ptr()); return fail_at(name, step + 10); }
        if step == 3 {
            // the stage unlinked it: put it back for the second run
            let src = open(b"/bin/exectest\0".as_ptr(), O_RDONLY);
            let dst = open(path.as_ptr(), O_WRONLY | O_CREAT | O_TRUNC, 0o755);
            if src < 0 || dst < 0 { return fail_at(name, 5); }
            loop {
                let n = read(src, buf.as_mut_ptr(), buf.len());
                if n <= 0 { break; }
                write(dst, buf.as_ptr(), n as usize);
            }
            close(src); close(dst);
        }
    }
    unlink(path.as_ptr());
    report(name, true)
}

// ── 10. execve with a live sibling thread: siblings die before cloexec ─────

const AF_UNIX: c_int = 1;
const SOCK_STREAM: c_int = 1;
const SOCK_CLOEXEC: c_int = 0o2000000;
const EINTR: c_int = 4;
const EAGAIN: c_int = 11;

unsafe fn cstr_is(p: *const u8, want: &[u8]) -> bool {
    if p.is_null() { return false; }
    for (i, &b) in want.iter().enumerate() {
        if *p.add(i) != b { return false; }
    }
    true
}

/// (socket the watcher blocks on, report pipe write end). Written by the
/// forked child before it creates the thread, so plain statics suffice.
static mut WATCH_FD: c_int = -1;
static mut REPORT_FD: c_int = -1;

/// Polls a nonblocking cloexec socket nobody writes to, the way a busy tokio
/// worker would find it: anything but EAGAIN means this thread was still
/// running after its process's execve had begun closing cloexec fds. It
/// reports what it saw ('0' = EOF, else the errno) and exits.
extern "C" fn exec_watcher(_: *mut c_void) -> *mut c_void {
    unsafe {
        let mut b = [0u8; 1];
        loop {
            let n = read(WATCH_FD, b.as_mut_ptr(), 1);
            if n < 0 {
                let e = *__errno_location();
                if e == EINTR || e == EAGAIN { continue; }
            }
            let tag = if n == 0 { b'0' } else if n < 0 { *__errno_location() as u8 } else { b'D' };
            write(REPORT_FD, &tag, 1);
            return core::ptr::null_mut();
        }
    }
}

unsafe fn test_exec_hides_cloexec_from_siblings() -> bool {
    let name = b"exec_hides_cloexec_from_siblings\0";
    const ROUNDS: usize = 30;
    for _ in 0..ROUNDS {
        let mut rp: [c_int; 2] = [0; 2];
        if pipe(rp.as_mut_ptr()) != 0 { return fail_at(name, 1); }
        let child = fork();
        if child < 0 { return fail_at(name, 2); }
        if child == 0 {
            close(rp[0]);
            let mut sv: [c_int; 2] = [0; 2];
            if socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, sv.as_mut_ptr()) != 0 { _exit(97); }
            let fl = fcntl(sv[0], F_GETFL, 0);
            if fl < 0 || fcntl(sv[0], F_SETFL, fl | O_NONBLOCK) != 0 { _exit(96); }
            WATCH_FD = sv[0];
            REPORT_FD = rp[1];
            let mut t: usize = 0;
            if pthread_create(&mut t, core::ptr::null(), exec_watcher, core::ptr::null_mut()) != 0 {
                _exit(98);
            }
            nap(); // let the watcher start polling
            let argv: [*const u8; 3] = [b"/bin/exectest\0".as_ptr(), b"--exit0\0".as_ptr(), core::ptr::null()];
            execve(b"/bin/exectest\0".as_ptr(), argv.as_ptr(), ENVP.as_ptr());
            _exit(99);
        }
        close(rp[1]);
        let mut st: c_int = 0;
        let mut reaped = false;
        for _ in 0..500 {
            if waitpid(child, &mut st, WNOHANG) == child { reaped = true; break; }
            nap();
        }
        if !reaped { kill(child, SIGKILL); close(rp[0]); return fail_at(name, 3); }
        if !wifexited(st) || wexitstatus(st) != 0 { close(rp[0]); return fail_at(name, 4); }
        // The exec'd image (and every holder of rp[1]) is gone: read to EOF.
        let mut tag = [0u8; 1];
        let n = read(rp[0], tag.as_mut_ptr(), 1);
        close(rp[0]);
        if n != 0 {
            let mut line = *b"  sibling saw the cloexec sweep: 000\0";
            let v = tag[0];
            line[33] = b'0' + v / 100;
            line[34] = b'0' + (v / 10) % 10;
            line[35] = b'0' + v % 10;
            puts(line.as_ptr());
            return fail_at(name, 5);
        }
    }
    report(name, true)
}

// ── 11. stdio redirection across fork/exec ──────────────────────────────────
//
// Re-exec stages (argv[1]); each is one link of what a shell does:
//   --emit        write "<O>\n" to fd 1, then "<E>\n" to fd 2, exit 0
//
// Checks are by marker, not exact bytes: the exec'd image's startup writes
// loader diagnostics to fd 2, which lands wherever stderr was redirected.
//   --dup21-emit  dup2(2, 1), then exec --emit   (`cmd >&2`)
//   --dup12-emit  dup2(1, 2), then exec --emit   (`cmd 2>&1`)

unsafe fn exec_stage(stage: &[u8]) -> ! {
    let argv: [*const u8; 3] = [b"/bin/exectest\0".as_ptr(), stage.as_ptr(), core::ptr::null()];
    execve(b"/bin/exectest\0".as_ptr(), argv.as_ptr(), ENVP.as_ptr());
    _exit(99);
}

unsafe fn redir_stage(arg: *const u8) {
    if cstr_is(arg, b"--emit\0") {
        let a = write(1, b"<O>\n".as_ptr(), 4);
        let b = write(2, b"<E>\n".as_ptr(), 4);
        _exit(if a == 4 && b == 4 { 0 } else { 91 });
    }
    if cstr_is(arg, b"--dup21-emit\0") {
        if dup2(2, 1) != 1 { _exit(90); }
        exec_stage(b"--emit\0");
    }
    if cstr_is(arg, b"--dup12-emit\0") {
        if dup2(1, 2) != 2 { _exit(90); }
        exec_stage(b"--emit\0");
    }
}

/// One redirect scenario. `setup` runs in the forked child with `f` (FILE,
/// opened O_WRONLY|O_CREAT|O_TRUNC) and `w` (the write end of the parent's
/// capture pipe); it must exec or `_exit`. The parent then compares what
/// reached the pipe and the file: each of `<O>` (stdout), `<E>` (stderr),
/// `<S>` and `<C>` must appear exactly where listed and nowhere else.
struct RedirCase {
    name: &'static [u8],
    setup: unsafe fn(f: c_int, w: c_int) -> !,
    want_pipe: &'static [&'static [u8]],
    want_file: &'static [&'static [u8]],
}

const MARKERS: [&[u8]; 4] = [b"<O>", b"<E>", b"<S>", b"<C>"];

fn has(hay: &[u8], needle: &[u8]) -> bool {
    hay.len() >= needle.len() && hay.windows(needle.len()).any(|w| w == needle)
}

/// Every marker in `want` present in `got`, every other marker absent.
fn markers_match(got: &[u8], want: &[&[u8]]) -> bool {
    MARKERS.iter().all(|m| has(got, m) == want.contains(m))
}

/// `sh -c 'cmd' 2>FILE`, stdout captured.
unsafe fn rc_stderr_file(f: c_int, w: c_int) -> ! {
    dup2(f, 2); dup2(w, 1); close(f); close(w);
    exec_stage(b"--emit\0");
}
/// `sh -c 'cmd >&2' 2>FILE`: the redirect is made in the parent, survives
/// exec, and the exec'd image dups it again before exec'ing the command.
unsafe fn rc_nested_gt_amp2(f: c_int, w: c_int) -> ! {
    dup2(f, 2); dup2(w, 1); close(f); close(w);
    exec_stage(b"--dup21-emit\0");
}
/// `cmd >FILE 2>&1`.
unsafe fn rc_file_then_2to1(f: c_int, w: c_int) -> ! {
    dup2(f, 1); dup2(1, 2); close(f); close(w);
    exec_stage(b"--emit\0");
}
/// `cmd 2>&1 >FILE` with stdout on the raw console: stderr must stay on the
/// console (the "E" is printed there), FILE gets stdout only.
unsafe fn rc_2to1_then_file_console(f: c_int, w: c_int) -> ! {
    close(w);
    close(1); // fd 1 untracked = the raw console
    dup2(1, 2); dup2(f, 1); close(f);
    exec_stage(b"--emit\0");
}
/// `cmd 2>&1 >FILE` with stdout a pipe: stderr to the pipe, stdout to FILE.
unsafe fn rc_2to1_then_file_pipe(f: c_int, w: c_int) -> ! {
    dup2(w, 1); dup2(1, 2); dup2(f, 1); close(f); close(w);
    exec_stage(b"--emit\0");
}
/// `/dev/stdout` names the object fd 1 held at open time, not the slot.
unsafe fn rc_dev_stdout_snapshot(f: c_int, w: c_int) -> ! {
    dup2(f, 1); close(f);
    let g = open(b"/dev/stdout\0".as_ptr(), O_WRONLY);
    if g < 0 { _exit(92); }
    dup2(w, 1); close(w);
    _exit(if write(g, b"<S>\n".as_ptr(), 4) == 4 { 0 } else { 93 });
}
/// `/dev/console` is the console even while stdin is redirected from a file
/// (it used to write into whatever fd 0 named). The "C" lands on the console.
unsafe fn rc_dev_console_vs_stdin(f: c_int, w: c_int) -> ! {
    close(w);
    dup2(f, 0); close(f);
    let g = open(b"/dev/console\0".as_ptr(), O_WRONLY);
    if g < 0 { _exit(92); }
    _exit(if write(g, b"<C>\n".as_ptr(), 4) == 4 { 0 } else { 93 });
}
/// `sh -c 'cmd >&2' 2>&1 | reader`.
unsafe fn rc_pipeline_gt_amp2(f: c_int, w: c_int) -> ! {
    close(f);
    dup2(w, 2); close(w);
    close(1);
    exec_stage(b"--dup21-emit\0");
}
/// `sh -c 'cmd 2>&1' | reader`.
unsafe fn rc_pipeline_2to1(f: c_int, w: c_int) -> ! {
    close(f);
    dup2(w, 1); close(w);
    exec_stage(b"--dup12-emit\0");
}

static REDIR_CASES: [RedirCase; 9] = [
    RedirCase { name: b"redir_stderr_file", setup: rc_stderr_file, want_pipe: &[b"<O>"], want_file: &[b"<E>"] },
    RedirCase { name: b"redir_nested_gt_amp2", setup: rc_nested_gt_amp2, want_pipe: &[], want_file: &[b"<O>", b"<E>"] },
    RedirCase { name: b"redir_file_then_2to1", setup: rc_file_then_2to1, want_pipe: &[], want_file: &[b"<O>", b"<E>"] },
    RedirCase { name: b"redir_2to1_then_file_console", setup: rc_2to1_then_file_console, want_pipe: &[], want_file: &[b"<O>"] },
    RedirCase { name: b"redir_2to1_then_file_pipe", setup: rc_2to1_then_file_pipe, want_pipe: &[b"<E>"], want_file: &[b"<O>"] },
    RedirCase { name: b"redir_dev_stdout_snapshot", setup: rc_dev_stdout_snapshot, want_pipe: &[], want_file: &[b"<S>"] },
    RedirCase { name: b"redir_dev_console_vs_stdin", setup: rc_dev_console_vs_stdin, want_pipe: &[], want_file: &[] },
    RedirCase { name: b"redir_pipeline_gt_amp2", setup: rc_pipeline_gt_amp2, want_pipe: &[b"<O>", b"<E>"], want_file: &[] },
    RedirCase { name: b"redir_pipeline_2to1", setup: rc_pipeline_2to1, want_pipe: &[b"<O>", b"<E>"], want_file: &[] },
];

unsafe fn test_redir(base: &[u8], c: &RedirCase, _idx: usize) -> bool {
    // "<name>_tmp" / "<name>_f2fs"
    let mut name = [0u8; 64];
    let suffix: &[u8] = if base.starts_with(b"/tmp") { b"_tmp\0" } else { b"_f2fs\0" };
    name[..c.name.len()].copy_from_slice(c.name);
    name[c.name.len()..c.name.len() + suffix.len()].copy_from_slice(suffix);
    let name = &name[..c.name.len() + suffix.len()];

    unlink(base.as_ptr());
    let mut fds: [c_int; 2] = [0; 2];
    if pipe(fds.as_mut_ptr()) != 0 { return fail_at(name, 1); }
    let (rfd, wfd) = (fds[0], fds[1]);
    let fl = fcntl(rfd, F_GETFL, 0);
    if fl < 0 || fcntl(rfd, F_SETFL, fl | O_NONBLOCK) != 0 { return fail_at(name, 2); }

    let child = fork();
    if child < 0 { return fail_at(name, 3); }
    if child == 0 {
        close(rfd);
        let f = open(base.as_ptr(), O_WRONLY | O_CREAT | O_TRUNC, 0o644);
        if f < 0 { _exit(94); }
        (c.setup)(f, wfd);
    }
    close(wfd);

    let mut out = [0u8; 4096];
    let mut out_len = 0usize;
    let mut st: c_int = 0;
    let mut reaped = false;
    let mut eof = false;
    for _ in 0..500 {
        if !eof && out_len < out.len() {
            let n = read(rfd, out.as_mut_ptr().add(out_len), out.len() - out_len);
            if n > 0 { out_len += n as usize; continue; }
            if n == 0 { eof = true; }
        }
        if !reaped {
            let w = waitpid(child, &mut st, WNOHANG);
            if w == child { reaped = true; } else if w < 0 { break; }
        }
        if reaped && eof { break; }
        nap();
    }
    close(rfd);
    if !reaped {
        kill(child, SIGKILL);
        for _ in 0..300 { if waitpid(child, &mut st, WNOHANG) == child { break; } nap(); }
        return fail_at(name, 4);
    }
    if !wifexited(st) || wexitstatus(st) != 0 {
        let got = wexitstatus(st) as u8;
        let mut line = *b"  child exit 000\0";
        line[13] = b'0' + got / 100;
        line[14] = b'0' + (got / 10) % 10;
        line[15] = b'0' + got % 10;
        puts(line.as_ptr());
        return fail_at(name, 5);
    }

    let mut file = [0u8; 4096];
    let mut file_len = 0usize;
    let fd = open(base.as_ptr(), O_RDONLY);
    if fd < 0 { return fail_at(name, 6); }
    loop {
        let n = read(fd, file.as_mut_ptr().add(file_len), file.len() - file_len);
        if n <= 0 || file_len + n as usize >= file.len() { if n > 0 { file_len += n as usize; } break; }
        file_len += n as usize;
    }
    close(fd);
    unlink(base.as_ptr());

    if !markers_match(&out[..out_len], c.want_pipe) {
        puts(b"  pipe got:\0".as_ptr());
        write(1, out.as_ptr(), out_len);
        return fail_at(name, 7);
    }
    if !markers_match(&file[..file_len], c.want_file) {
        puts(b"  file got:\0".as_ptr());
        write(1, file.as_ptr(), file_len);
        return fail_at(name, 8);
    }
    report(name, true)
}

// ── 12. A background child keeps its fds after its launcher exits (L5.6) ───
//
// `sh -c 'X &'`: the shell starts X and exits at once while X runs on. X's
// descriptors (ones it opened itself, and the stdout the shell redirected)
// are X's alone: nothing the launcher's exit tears down may touch them.
// The exec'd stage `--bgfd <path>` opens <path>, waits until it has been
// reparented (the launcher is gone), then writes one byte to <path> and one
// to stdout every 50 ms for 3 s, checking each write, F_GETFD, and finally
// that <path> holds every byte. Verdict goes to <path>.v (opened fresh).

const BGFD_ROUNDS: usize = 60;

unsafe fn bgfd_stage(path: *const u8) -> ! {
    let fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0o644);
    let ppid0 = getppid();
    let mut bad: u8 = 0;
    let mut at: usize = 0;
    if fd < 0 { bad = b'o'; }
    let mut i = 0;
    while bad == 0 && getppid() == ppid0 && i < 300 { nap(); i += 1; }
    let mut n = 0usize;
    while bad == 0 && n < BGFD_ROUNDS {
        if write(fd, b"x".as_ptr(), 1) != 1 { bad = b'w'; at = n; break; }
        if fcntl(fd, F_GETFD, 0) < 0 { bad = b'g'; at = n; break; }
        if write(1, b"y".as_ptr(), 1) != 1 { bad = b's'; at = n; break; }
        n += 1;
        for _ in 0..5 { nap(); }
    }
    if bad == 0 && lseek(fd, 0, 2) != BGFD_ROUNDS as i64 { bad = b'l'; }
    // <path>.v
    let mut vp = [0u8; 96];
    let mut k = 0;
    while *path.add(k) != 0 && k < 90 { vp[k] = *path.add(k); k += 1; }
    vp[k] = b'.'; vp[k + 1] = b'v'; vp[k + 2] = 0;
    let v = open(vp.as_ptr(), O_WRONLY | O_CREAT | O_TRUNC, 0o644);
    let mut msg = *b"BAD ? 00\n";
    let out: &[u8] = if bad == 0 { b"OK\n" } else {
        msg[4] = bad; msg[6] = b'0' + (at / 10 % 10) as u8; msg[7] = b'0' + (at % 10) as u8; &msg
    };
    write(v, out.as_ptr(), out.len());
    close(v);
    _exit(0);
}

/// Launch `--bgfd <path>` through `how` from a short-lived launcher process,
/// and read the verdict the background child leaves behind.
unsafe fn test_bgfd(name: &[u8], how: u8, path: &[u8], shcmd: &[u8]) -> bool {
    let mut vp = [0u8; 96];
    let pl = path.len() - 1;
    vp[..pl].copy_from_slice(&path[..pl]);
    vp[pl] = b'.'; vp[pl + 1] = b'v'; vp[pl + 2] = 0;
    unlink(vp.as_ptr());
    let so = b"/tmp/.exectest-bgfd.so\0";
    let launcher = fork();
    if launcher < 0 { return fail_at(name, 1); }
    if launcher == 0 {
        let argv: [*const u8; 4] = [b"/bin/exectest\0".as_ptr(), b"--bgfd\0".as_ptr(), path.as_ptr(), core::ptr::null()];
        match how {
            b'f' | b'v' => {
                // fork, or clone(CLONE_VFORK|SIGCHLD) (no CLONE_VM: no stack games)
                let c = if how == b'f' { fork() } else {
                    #[cfg(target_arch = "x86_64")] const SYS_CLONE: i64 = 56;
                    #[cfg(target_arch = "aarch64")] const SYS_CLONE: i64 = 220;
                    syscall(SYS_CLONE, 0x4000i64 | 17, 0i64, 0i64, 0i64, 0i64) as pid_t
                };
                if c == 0 {
                    let o = open(so.as_ptr(), O_WRONLY | O_CREAT | O_TRUNC, 0o644);
                    if o >= 0 { dup2(o, 1); close(o); }
                    execve(b"/bin/exectest\0".as_ptr(), argv.as_ptr(), ENVP.as_ptr());
                    _exit(98);
                }
                _exit(if c > 0 { 0 } else { 97 });
            }
            _ => {
                let sargv: [*const u8; 4] = [b"sh\0".as_ptr(), b"-c\0".as_ptr(), shcmd.as_ptr(), core::ptr::null()];
                execve(b"/bin/sh\0".as_ptr(), sargv.as_ptr(), ENVP.as_ptr());
                _exit(96);
            }
        }
    }
    let mut st: c_int = 0;
    if waitpid(launcher, &mut st, 0) != launcher || !wifexited(st) || wexitstatus(st) != 0 { return fail_at(name, 2); }
    // Up to 15 s for the verdict.
    let mut buf = [0u8; 16];
    let mut got = 0isize;
    for _ in 0..1500 {
        let v = open(vp.as_ptr(), O_RDONLY);
        if v >= 0 { got = read(v, buf.as_mut_ptr(), buf.len()); close(v); if got > 0 { break; } }
        nap();
    }
    unlink(path.as_ptr()); unlink(vp.as_ptr());
    if got >= 3 && &buf[..3] == b"OK\n" { return report(name, true); }
    write(1, name.as_ptr(), name.len() - 1);
    write(1, b": FAIL verdict=".as_ptr(), 15);
    if got > 0 { write(1, buf.as_ptr(), got as usize); } else { puts(b"(none)\0".as_ptr()); }
    false
}

unsafe fn test_bgfd_all() -> c_int {
    let mut f = 0;
    if !test_bgfd(b"bgfd_fork\0", b'f', b"/tmp/.exectest-bgfd-f\0", b"\0") { f += 1; }
    if !test_bgfd(b"bgfd_clone_vfork\0", b'v', b"/tmp/.exectest-bgfd-v\0", b"\0") { f += 1; }
    if !test_bgfd(b"bgfd_sh_bg\0", b's', b"/tmp/.exectest-bgfd-s\0",
        b"/bin/exectest --bgfd /tmp/.exectest-bgfd-s > /tmp/.exectest-bgfd.so 2>&1 &\0") { f += 1; }
    if !test_bgfd(b"bgfd_sh_bg_tail\0", b's', b"/tmp/.exectest-bgfd-t\0",
        b"true; /bin/exectest --bgfd /tmp/.exectest-bgfd-t >> /tmp/.exectest-bgfd.so &\0") { f += 1; }
    f
}

// ── execveat(2): dirfd-relative, AT_EMPTY_PATH (fexecve), AT_SYMLINK_NOFOLLOW ──

#[cfg(target_arch = "x86_64")]
const SYS_EXECVEAT: i64 = 322;
#[cfg(target_arch = "aarch64")]
const SYS_EXECVEAT: i64 = 281;
const AT_FDCWD: i64 = -100;
const AT_SYMLINK_NOFOLLOW: i64 = 0x100;
const AT_EMPTY_PATH: i64 = 0x1000;
const O_PATH: c_int = 0o10000000;
const O_CLOEXEC: c_int = 0o2000000;
const O_DIRECTORY: c_int = 0o200000;

/// Fork, execveat in the child; returns the child's exit status: 0 when the
/// new image (`exectest --exit0` or the echo script) ran, else the errno.
unsafe fn execveat_status(dirfd: i64, path: &[u8], argv: &[*const u8], flags: i64) -> Option<c_int> {
    let child = fork();
    if child < 0 { return None; }
    if child == 0 {
        let r = syscall(SYS_EXECVEAT, dirfd, path.as_ptr(), argv.as_ptr(), ENVP.as_ptr(), flags);
        let e = if r < 0 { (-r) as c_int } else { 255 };
        _exit(e);
    }
    let mut st: c_int = 0;
    if waitpid(child, &mut st, 0) != child || !wifexited(st) { return None; }
    Some(wexitstatus(st))
}

unsafe fn eat_case(name: &[u8], got: Option<c_int>, want: c_int) -> bool {
    match got {
        Some(g) if g == want => report(name, true),
        _ => fail_at(name, 1),
    }
}

unsafe fn test_execveat_all() -> c_int {
    let mut f = 0;
    let argv: [*const u8; 3] = [b"x\0".as_ptr(), b"--exit0\0".as_ptr(), core::ptr::null()];
    // fexecve on an O_PATH descriptor.
    let fd = open(b"/bin/exectest\0".as_ptr(), O_PATH | O_CLOEXEC);
    let ok = fd >= 0 && execveat_status(fd as i64, b"\0", &argv, AT_EMPTY_PATH) == Some(0);
    if !report(b"execveat_empty_path_opath\0", ok) { f += 1; }
    if fd >= 0 { close(fd); }
    // dirfd-relative path.
    let dfd = open(b"/bin\0".as_ptr(), O_RDONLY | O_DIRECTORY);
    let ok = dfd >= 0 && execveat_status(dfd as i64, b"exectest\0", &argv, 0) == Some(0);
    if !report(b"execveat_dirfd_relative\0", ok) { f += 1; }
    if dfd >= 0 { close(dfd); }
    // AT_SYMLINK_NOFOLLOW on a symlink: ELOOP; without it the link is followed.
    unlink(b"/tmp/.exectest-lnk\0".as_ptr());
    symlink(b"/bin/exectest\0".as_ptr(), b"/tmp/.exectest-lnk\0".as_ptr());
    if !eat_case(b"execveat_nofollow_eloop\0",
        execveat_status(AT_FDCWD, b"/tmp/.exectest-lnk\0", &argv, AT_SYMLINK_NOFOLLOW), ELOOP) { f += 1; }
    if !eat_case(b"execveat_follow_symlink\0",
        execveat_status(AT_FDCWD, b"/tmp/.exectest-lnk\0", &argv, 0), 0) { f += 1; }
    unlink(b"/tmp/.exectest-lnk\0".as_ptr());
    // A script run through a close-on-exec fd: ENOENT (the interpreter could
    // never reopen /dev/fd/N); without CLOEXEC it runs.
    let sargv: [*const u8; 2] = [b"x\0".as_ptr(), core::ptr::null()];
    let cfd = open(b"/bin/exectest-echo.sh\0".as_ptr(), O_RDONLY | O_CLOEXEC);
    if !eat_case(b"execveat_script_cloexec_enoent\0",
        if cfd >= 0 { execveat_status(cfd as i64, b"\0", &sargv, AT_EMPTY_PATH) } else { None }, ENOENT) { f += 1; }
    if cfd >= 0 { close(cfd); }
    let nfd = open(b"/bin/exectest-echo.sh\0".as_ptr(), O_RDONLY);
    if !eat_case(b"execveat_script_plain_fd\0",
        if nfd >= 0 { execveat_status(nfd as i64, b"\0", &sargv, AT_EMPTY_PATH) } else { None }, 0) { f += 1; }
    if nfd >= 0 { close(nfd); }
    f
}
