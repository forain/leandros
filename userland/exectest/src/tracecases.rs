//! tracecases — ptrace(2) (`exectest ptrace <off|gdb|mem|0|1|2|3>`; the argument is the scope the kernel was started with,
//! `yama.ptrace_scope=<n>`). First that every way in is refused to whoever must not have it, then what strace relies on, then
//! gdbcases.rs (`gdb`: these alone). `mem`: PEEK and POKE of pages the program itself may not use. `gdb` and `mem` need no root, also
//! on Linux.
//! Reference: Linux `__ptrace_may_access`, `ptrace_attach`, `ptrace_traceme`, `security/yama`.
//!
//! Each case runs in a child of its own, starts as root and answers with the step that went wrong (0 = none).

use super::*;
use core::ptr::{null, null_mut};

extern "C" {
    pub fn prctl(op: c_int, ...) -> c_int;
    pub fn getpid() -> pid_t;
    fn setresuid(r: u32, e: u32, s: u32) -> c_int;
    fn setpgid(pid: pid_t, pgid: pid_t) -> c_int;
    fn uname(b: *mut u8) -> c_int;
    pub fn munmap(a: *mut c_void, len: usize) -> c_int;
    pub fn mmap(a: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64) -> *mut c_void;
    pub fn mprotect(a: *mut c_void, len: usize, prot: c_int) -> c_int;
    fn ftruncate(fd: c_int, len: i64) -> c_int;
    fn clone(f: extern "C" fn(*mut c_void) -> c_int, stack: *mut c_void, flags: c_int, arg: *mut c_void, ...) -> c_int;
}

const EPERM: i64 = -1;
pub const ESRCH: i64 = -3;
pub const EIO: i64 = -5;
pub const EINVAL: i64 = -22;
const ENOSYS: i64 = -38;

pub const SIGTRAP: c_int = 5;
pub const SIGUSR1: c_int = 10;
pub const SIGTERM: c_int = 15;
const SIGCONT: c_int = 18;
pub const SIGSTOP: c_int = 19;

const TRACEME: i64 = 0;
pub const PEEKDATA: i64 = 2;
pub const POKEDATA: i64 = 5;
pub const CONT: i64 = 7;
const PT_KILL: i64 = 8;
pub const SINGLESTEP: i64 = 9;
const ATTACH: i64 = 16;
pub const DETACH: i64 = 17;
pub const SYSCALL: i64 = 24;
pub const SETOPTIONS: i64 = 0x4200;
const GETEVENTMSG: i64 = 0x4201;
pub const GETSIGINFO: i64 = 0x4202;
pub const SETSIGINFO: i64 = 0x4203;
pub const GETREGSET: i64 = 0x4204;
pub const SETREGSET: i64 = 0x4205;
pub const SEIZE: i64 = 0x4206;
pub const INTERRUPT: i64 = 0x4207;
const LISTEN: i64 = 0x4208;
pub const GETSIGMASK: i64 = 0x420a;
pub const SETSIGMASK: i64 = 0x420b;
pub const GET_SYSCALL_INFO: i64 = 0x420e;

pub const O_SYSGOOD: i64 = 1;
const O_FORK: i64 = 2;
const O_VFORK: i64 = 4;
pub const O_CLONE: i64 = 8;
const O_EXEC: i64 = 16;
const O_VFORKDONE: i64 = 32;
pub const O_EXIT: i64 = 64;
const O_EXITKILL: i64 = 1 << 20;

const PR_SET_DUMPABLE: c_int = 4;
const PR_SET_KEEPCAPS: c_int = 8;
pub const PR_SET_PTRACER: c_int = 0x59616d61;
const WALL: c_int = 0x4000_0000;

#[cfg(target_arch = "x86_64")]
pub mod nr { pub const PTRACE: i64 = 101; pub const GETPPID: i64 = 110; pub const CLONE: i64 = 56; pub const MEMFD_CREATE: i64 = 319; }
#[cfg(target_arch = "aarch64")]
pub mod nr { pub const PTRACE: i64 = 117; pub const GETPPID: i64 = 173; pub const CLONE: i64 = 220; pub const MEMFD_CREATE: i64 = 279; }

pub unsafe fn pt(req: i64, pid: pid_t, addr: i64, data: i64) -> i64 { syscall(nr::PTRACE, req, pid as i64, addr, data) }

/// The next report of `pid`, 5 s at most. None: there is none.
pub unsafe fn status_of(pid: pid_t) -> Option<c_int> {
    for _ in 0..500 {
        let mut st = 0;
        let r = waitpid(pid, &mut st, WNOHANG | WALL);
        if r == pid { return Some(st); }
        if r < 0 { return None; }
        nap();
    }
    None
}
pub fn stopped(sig: c_int) -> Option<c_int> { Some(sig << 8 | 0x7f) }
pub fn event(ev: c_int) -> Option<c_int> { Some((SIGTRAP | ev << 8) << 8 | 0x7f) }
pub fn exited(code: c_int) -> Option<c_int> { Some(code << 8) }

/// Fails with `$n` unless `$c`.
macro_rules! step { ($n:expr, $c:expr) => { if !($c) { return $n; } } }
pub(crate) use step;

/// A child that runs `prepare` and then sleeps until it is killed or its parent is gone. Ready when this returns.
pub unsafe fn target(prepare: unsafe fn() -> bool) -> pid_t {
    let mut fds: [c_int; 2] = [0; 2];
    if pipe(fds.as_mut_ptr()) != 0 { return -1; }
    let boss = getpid();
    let c = fork();
    if c == 0 {
        close(fds[0]);
        if !prepare() { _exit(99); }
        write(fds[1], b"r".as_ptr(), 1);
        close(fds[1]);
        while getppid() == boss { nap(); }
        _exit(0);
    }
    close(fds[1]);
    let mut b = 0u8;
    let ok = read(fds[0], &mut b, 1) == 1;
    close(fds[0]);
    if ok { c } else { -1 }
}

pub unsafe fn user() -> bool { setgid(1000) == 0 && setuid(1000) == 0 && prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) == 0 }
pub unsafe fn as_is() -> bool { true }
pub unsafe fn other_user() -> bool { setgid(1000) == 0 && setuid(1001) == 0 && prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) == 0 }
/// As a set-user-ID program that has gone back to its caller's ids: the saved id is still root's.
pub unsafe fn saved_root() -> bool { setgid(1000) == 0 && setresuid(1000, 1000, 0) == 0 && prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) == 0 }
pub unsafe fn effective_root() -> bool { setgid(1000) == 0 && setresuid(1000, 0, 0) == 0 && prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) == 0 }
pub unsafe fn not_dumpable() -> bool { user() && prctl(PR_SET_DUMPABLE, 0, 0, 0, 0) == 0 }
pub unsafe fn keeps_caps() -> bool {
    setgid(1000) == 0 && prctl(PR_SET_KEEPCAPS, 1, 0, 0, 0) == 0 && setuid(1000) == 0 && prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) == 0
}

/// uid 1000 gets at none of these, all children of its own process (so scope 1 is not what refuses).
unsafe fn refuse_ids() -> c_int {
    let who: [unsafe fn() -> bool; 6] = [as_is, other_user, saved_root, effective_root, not_dumpable, keeps_caps];
    let mut pids = [0; 6];
    for (i, w) in who.iter().enumerate() { pids[i] = target(*w); step!(1, pids[i] > 0); }
    let mine = target(user);
    step!(2, mine > 0 && user());
    for (i, &p) in pids.iter().enumerate() {
        step!(10 + i as c_int, pt(ATTACH, p, 0, 0) == EPERM);
        step!(20 + i as c_int, pt(SEIZE, p, 0, 0) == EPERM);
    }
    // The same caller may have the one that is like itself: the refusals above are about the targets.
    step!(3, pt(SEIZE, mine, 0, 0) == 0);
    0
}

/// Never oneself, nor a process that does not exist.
unsafe fn refuse_self() -> c_int {
    step!(1, pt(ATTACH, getpid(), 0, 0) == EPERM);
    step!(2, pt(SEIZE, getpid(), 0, 0) == EPERM);
    step!(3, pt(ATTACH, 0, 0, 0) == ESRCH);
    step!(4, pt(ATTACH, -1, 0, 0) == ESRCH);
    step!(5, pt(SEIZE, getppid(), 0, 1 << 30) == EIO);
    0
}

/// All requests on somebody else's tracee, and on a process nobody traces: it does not exist for the caller, though it is root.
unsafe fn refuse_strangers() -> c_int {
    let traced = target(as_is);
    let free = target(as_is);
    step!(1, traced > 0 && free > 0);
    step!(2, pt(SEIZE, traced, 0, 0) == 0 && pt(INTERRUPT, traced, 0, 0) == 0);
    step!(3, status_of(traced) == event(128));
    let c = fork();
    if c == 0 {
        let addr_word = main as *const () as i64 & !7;
        let mut b = [0u64; 64];
        let p = b.as_mut_ptr() as i64;
        let mut iov = [p, 512];
        let iovp = iov.as_mut_ptr() as i64;
        let reqs = [(CONT, 0, 0), (SYSCALL, 0, 0), (DETACH, 0, 0), (PT_KILL, 0, 0), (PEEKDATA, addr_word, p),
            (SETOPTIONS, 0, 0), (GETEVENTMSG, 0, p), (GETSIGINFO, 0, p), (GETREGSET, 1, iovp), (INTERRUPT, 0, 0), (LISTEN, 0, 0),
            (GET_SYSCALL_INFO, 88, p), (12, 0, p), (13, 0, p), (4, 0, 0), (POKEDATA, addr_word, 0), (6, 0, 0),
            (SETREGSET, 1, iovp), (SETREGSET, 2, iovp), (GETREGSET, 2, iovp), (SINGLESTEP, 0, 0), (SETSIGINFO, 0, p), (GETSIGMASK, 8, p),
            (SETSIGMASK, 8, p), (14, 0, p), (15, 0, p)];
        for (i, &(r, a, d)) in reqs.iter().enumerate() {
            if pt(r, traced, a, d) != ESRCH { _exit(10 + i as c_int); }
            if pt(r, free, a, d) != ESRCH { _exit(40 + i as c_int); }
        }
        if b.iter().any(|&w| w != 0) { _exit(8); }
        // One tracer at a time.
        if pt(ATTACH, traced, 0, 0) != EPERM || pt(SEIZE, traced, 0, 0) != EPERM { _exit(9); }
        _exit(0);
    }
    match status_of(c) { Some(st) if wifexited(st) => step!(wexitstatus(st), st == 0), _ => return 4 }
    // It was left alone.
    step!(5, pt(GETEVENTMSG, traced, 0, &mut 0u64 as *mut u64 as i64) == 0);
    0
}

/// Scope 1: only what is below the caller, or names it.
unsafe fn refuse_scope1() -> c_int {
    let a = target(user);
    let b = target(named_any);
    step!(1, a > 0 && b > 0);
    let c = fork();
    if c == 0 {
        // A sibling of both.
        if !user() { _exit(2); }
        if pt(ATTACH, a, 0, 0) != EPERM || pt(SEIZE, a, 0, 0) != EPERM { _exit(3); }
        if pt(SEIZE, b, 0, 0) != 0 { _exit(4); }
        _exit(0);
    }
    match status_of(c) { Some(st) if wifexited(st) => wexitstatus(st), _ => 5 }
}
unsafe fn named_any() -> bool { user() && prctl(PR_SET_PTRACER, -1i64, 0, 0, 0) == 0 }

/// Scope 2: nothing for uid 1000, its own child included; root may. Scope 3: nothing for root either.
unsafe fn refuse_all(scope: c_int) -> c_int {
    let t = target(user);
    step!(1, t > 0);
    let root = pt(SEIZE, t, 0, 0);
    step!(2, root == if scope == 2 { 0 } else { EPERM });
    let mine = target(user);
    step!(3, mine > 0 && user());
    step!(4, pt(SEIZE, mine, 0, 0) == EPERM && pt(ATTACH, mine, 0, 0) == EPERM);
    let c = fork();
    if c == 0 { _exit(if pt(TRACEME, 0, 0, 0) == EPERM { 0 } else { 1 }); }
    step!(5, status_of(c) == exited(0));
    0
}

/// A child that asks to be traced and stops; `prepare` before that.
pub unsafe fn traced_child(prepare: unsafe fn() -> bool, then: unsafe fn() -> !) -> pid_t {
    let c = fork();
    if c == 0 {
        if !prepare() || pt(TRACEME, 0, 0, 0) != 0 { _exit(98); }
        kill(getpid(), SIGSTOP);
        then();
    }
    if status_of(c) == stopped(SIGSTOP) { c } else { -1 }
}

unsafe fn exec_suid() -> ! { exec(b"/home/.trace-suid\0", b"--euid0\0") }
unsafe fn exec_unreadable() -> ! { exec(b"/tmp/.trace-xo\0", b"--exit0\0") }
unsafe fn exec_plain() -> ! { exec(b"/bin/exectest\0", b"--exit0\0") }
unsafe fn exec(path: &[u8], arg: &[u8]) -> ! {
    let argv = [path.as_ptr(), arg.as_ptr(), core::ptr::null()];
    execve(path.as_ptr(), argv.as_ptr(), ENVP.as_ptr());
    _exit(97)
}

/// A word at the stack pointer of a stopped tracee.
unsafe fn peek_stack(pid: pid_t) -> i64 {
    let mut b = [0u64; 11];
    if pt(GET_SYSCALL_INFO, pid, 88, b.as_mut_ptr() as i64) < 24 { return 1; }
    let mut w = 0u64;
    pt(PEEKDATA, pid, b[2] as i64 & !7, &mut w as *mut u64 as i64)
}

unsafe fn poke_stack(pid: pid_t) -> i64 {
    let mut b = [0u64; 11];
    if pt(GET_SYSCALL_INFO, pid, 88, b.as_mut_ptr() as i64) < 24 { return 1; }
    pt(POKEDATA, pid, b[2] as i64 & !7, 0)
}

/// execve of a traced uid-1000 process: set-ID bits give nothing, an image it may not read stays unreadable to its tracer.
unsafe fn exec_limits() -> c_int {
    step!(1, privexec::stage_copy(b"/home/.trace-suid\0", 0o4755, false) && privexec::stage_copy(b"/tmp/.trace-xo\0", 0o711, false));
    let suid = fork();
    if suid == 0 { if user() { exec_suid(); } _exit(96); }
    // Without a tracer the file does what its mode says.
    step!(2, status_of(suid) == exited(0));
    step!(3, user());
    let c = traced_child(as_is, exec_suid);
    step!(4, c > 0 && pt(CONT, c, 0, 0) == 0);
    step!(5, status_of(c) == stopped(SIGTRAP));
    step!(6, peek_stack(c) == 0);
    step!(7, pt(CONT, c, 0, 0) == 0 && status_of(c) == exited(1));
    let c = traced_child(as_is, exec_unreadable);
    step!(8, c > 0 && peek_stack(c) == 0 && pt(CONT, c, 0, 0) == 0);
    step!(9, status_of(c) == stopped(SIGTRAP));
    step!(10, peek_stack(c) == EIO && poke_stack(c) == EIO);
    step!(11, pt(CONT, c, 0, 0) == 0 && status_of(c) == exited(0));
    0
}

unsafe fn ask_twice() -> ! {
    for _ in 0..2 { syscall(nr::GETPPID, 11i64, 22i64, 33i64); }
    _exit(5)
}

/// Entry and exit of every system call, with number, arguments and result.
unsafe fn syscall_stops() -> c_int {
    let me = getpid();
    let c = traced_child(user, ask_twice);
    step!(1, c > 0 && pt(SETOPTIONS, c, 0, O_SYSGOOD) == 0 && pt(SETOPTIONS, c, 0, 1 << 30) == EINVAL);
    let (mut inside, mut seen) = (false, 0);
    for _ in 0..200 {
        step!(2, pt(SYSCALL, c, 0, 0) == 0);
        let st = status_of(c);
        if st == exited(5) { return if seen == 2 { 0 } else { 3 }; }
        step!(4, st == stopped(SIGTRAP | 0x80));
        let mut b = [0u64; 11];
        let n = pt(GET_SYSCALL_INFO, c, 88, b.as_mut_ptr() as i64);
        // The way out of the kill() that stopped the child comes first.
        if b[0] as u32 == 2 {
            step!(5, n == 33);
            if inside { step!(6, b[3] == me as u64); seen += 1; }
            inside = false;
        } else {
            step!(7, b[0] as u32 == 1 && n == 80);
            inside = b[3] == nr::GETPPID as u64;
            if inside { step!(8, b[4] == 11 && b[5] == 22 && b[6] == 33); }
            let mut regs = [0u64; 40];
            let mut iov = [regs.as_mut_ptr() as i64, 320];
            step!(9, pt(GETREGSET, c, 1, iov.as_mut_ptr() as i64) == 0 && iov[1] == if cfg!(target_arch = "x86_64") { 216 } else { 272 });
            #[cfg(target_arch = "x86_64")]
            { step!(10, regs[15] == b[3] && regs[10] as i64 == ENOSYS && regs[19] == b[2] && regs[16] == b[1]); }
            #[cfg(target_arch = "aarch64")]
            { step!(10, regs[8] == b[3] && regs[0] == b[4] && regs[31] == b[2] && regs[32] == b[1]); }
        }
    }
    11
}

static mut WORDS: [u64; 1024] = [7; 1024];

/// PEEK: a page that was never touched, one of a file that is not in memory yet, across a page border, and no page at all.
/// Not on Linux: also ask for the answers that are this kernel's own.
pub unsafe fn ours() -> bool {
    let mut u = [0u8; 65 * 6];
    uname(u.as_mut_ptr());
    u[..5] != *b"Linux"
}

unsafe fn peeks() -> c_int {
    let fd = open(b"/proc/self/exe\0".as_ptr(), O_RDONLY);
    let anon = mmap(core::ptr::null_mut(), 8192, 1, 0x22, -1, 0) as i64;
    let file = mmap(core::ptr::null_mut(), 8192, 1, 2, fd, 0) as i64;
    let none = mmap(core::ptr::null_mut(), 4096, 0, 0x22, -1, 0) as i64;
    let hfile = mmap(core::ptr::null_mut(), 8192, 0, 2, fd, 0) as i64;
    let hid = mmap(core::ptr::null_mut(), 8192, 3, 0x22, -1, 0) as i64;
    let hshm = mmap(core::ptr::null_mut(), 4096, 3, 0x21, -1, 0) as i64;
    let wonly = mmap(core::ptr::null_mut(), 4096, 3, 0x22, -1, 0) as i64;
    *(hid as *mut u64) = 0x1122_3344_5566_7788;
    *(hshm as *mut u64) = 0x99;
    *(wonly as *mut u64) = 0x55;
    let cut = mprotect(hid as *mut _, 8192, 0) == 0 && mprotect(hshm as *mut _, 4096, 0) == 0 && mprotect(wonly as *mut _, 4096, 2) == 0;
    let c = traced_child(user, ask_twice);
    step!(1, c > 0 && fd >= 0 && cut);
    let get = |a: i64| { let mut w = 1u64; (pt(PEEKDATA, c, a, &mut w as *mut u64 as i64), w) };
    step!(2, get(anon) == (0, 0) && get(anon + 4092) == (0, 0));
    step!(3, get(file).0 == 0 && get(file).1 as u32 == u32::from_le_bytes(*b"\x7fELF"));
    step!(4, get(core::ptr::addr_of!(WORDS) as i64 + 4096) == (0, 7));
    // Pages without access rights: never touched, written before the rights went, of a file, of shared memory; a page that may
    // only be written.
    step!(6, get(none) == (0, 0));
    step!(7, get(hid) == (0, 0x1122_3344_5566_7788) && get(hid + 4096) == (0, 0));
    step!(8, get(hfile).0 == 0 && get(hfile).1 as u32 == u32::from_le_bytes(*b"\x7fELF"));
    step!(9, get(hshm) == (0, 0x99) && get(wonly) == (0, 0x55));
    step!(5, get(8).0 == EIO && get(-4096).0 == EIO && get(i64::MIN).0 == EIO);
    0
}

/// Pages of [`pokes`]: 0-4 private and without access rights (never touched, written before, of a file, of a memory file,
/// touched only behind it), 5-6 private and read-only (anonymous, of a file), 7-8 shared (without rights, read-only).
static mut HIDDEN: [i64; 9] = [0; 9];
const POKED: u64 = 0x0123_4567_89ab_cdef;

/// The tracee of [`pokes`]: the rights are as before, and what it finds is the tracer's word with the rest of the page as it was.
unsafe fn after_pokes() -> ! {
    let page = |i: usize| HIDDEN[i] as *mut u64;
    let mut fds: [c_int; 2] = [0; 2];
    if pipe(fds.as_mut_ptr()) != 0 { _exit(1); }
    for i in 0..5 { if write(fds[1], page(i) as *const u8, 1) != -1 { _exit(10 + i as c_int); } }
    if write(fds[1], b"x".as_ptr(), 1) != 1 || read(fds[0], page(5) as *mut u8, 1) != -1 { _exit(2); }
    for i in 0..5 { if mprotect(page(i) as *mut _, 4096, 3) != 0 { _exit(20 + i as c_int); } }
    for i in 0..7 { if *page(i).add(2) != POKED + i as u64 { _exit(30 + i as c_int); } }
    if *page(0) != 0 || *page(1) != 0x77 || *(page(2) as *const u32) != u32::from_le_bytes(*b"\x7fELF") || *page(3) != 0x66 { _exit(3); }
    // The pages are its own: a store goes through.
    for i in 0..5 { *page(i) = 5; if *page(i) != 5 { _exit(40 + i as c_int); } }
    _exit(0)
}

/// POKE into pages that the tracee itself may not write: a private mapping gets a copy, a shared one is refused.
unsafe fn pokes() -> c_int {
    let fd = open(b"/proc/self/exe\0".as_ptr(), O_RDONLY);
    let mem = syscall(nr::MEMFD_CREATE, b"poke\0".as_ptr(), 0i64) as c_int;
    let word = 0x66u64;
    step!(1, fd >= 0 && mem >= 0 && ftruncate(mem, 4096) == 0 && write(mem, &word as *const u64 as *const u8, 8) == 8);
    let map = |len: usize, prot: c_int, flags: c_int, fd: c_int| mmap(core::ptr::null_mut(), len, prot, flags, fd, 0) as i64;
    HIDDEN = [map(4096, 0, 0x22, -1), map(4096, 3, 0x22, -1), map(4096, 0, 2, fd), map(4096, 0, 2, mem), map(8192, 3, 0x22, -1),
        map(4096, 1, 0x22, -1), map(4096, 1, 2, fd), map(4096, 3, 0x21, -1), map(4096, 1, 1, mem)];
    let at = HIDDEN;
    step!(2, at.iter().all(|&a| a != -1));
    *(at[1] as *mut u64) = 0x77;
    *((at[4] + 4096) as *mut u64) = 0x88;
    *(at[7] as *mut u64) = 0x99;
    step!(3, mprotect(at[1] as *mut _, 4096, 0) == 0 && mprotect(at[4] as *mut _, 8192, 0) == 0 && mprotect(at[7] as *mut _, 4096, 0) == 0);
    let c = traced_child(as_is, after_pokes);
    step!(4, c > 0);
    let get = |pid: pid_t, a: i64| { let mut w = 1u64; (pt(PEEKDATA, pid, a, &mut w as *mut u64 as i64), w) };
    for i in 0..7 {
        step!(10 + i as c_int, pt(POKEDATA, c, at[i] + 16, (POKED + i as u64) as i64) == 0 && get(c, at[i] + 16) == (0, POKED + i as u64));
    }
    step!(5, pt(POKEDATA, c, at[7], 1) == EIO && pt(POKEDATA, c, at[8], 1) == EIO);
    step!(6, get(c, at[7]) == (0, 0x99) && get(c, at[8]) == (0, 0x66));
    step!(7, pt(CONT, c, 0, 0) == 0);
    let st = status_of(c);
    if st != exited(0) { return match st { Some(s) if s & 0x7f == 0 => 100 + (s >> 8 & 0x7f), _ => 99 }; }
    // Neither this process, which had the pages in common with it, nor the memory file got the words.
    step!(8, mprotect(at[1] as *mut _, 4096, 1) == 0 && *(at[1] as *const u64) == 0x77 && *(at[1] as *const u64).add(2) == 0);
    step!(9, *(at[8] as *const u64) == 0x66 && *(at[8] as *const u64).add(2) == 0);
    // A tracee that runs in the tracer's own memory (a vfork child of another thread).
    let stack = map(65536, 3, 0x22, -1);
    // CLONE_VM, and SIGCHLD at the end.
    let c = clone(shares_memory, (stack + 65536) as *mut c_void, 0x100 | 17, null_mut());
    step!(20, c > 0 && status_of(c) == stopped(SIGSTOP));
    for i in [0, 2, 3, 4, 5, 6] {
        step!(21 + i as c_int, pt(POKEDATA, c, at[i] + 24, 7 + i as i64) == 0 && get(c, at[i] + 24) == (0, 7 + i as u64));
    }
    step!(28, pt(POKEDATA, c, at[7], 1) == EIO && pt(POKEDATA, c, at[8], 1) == EIO);
    step!(29, *((at[5] + 24) as *const u64) == 12 && mprotect(at[0] as *mut _, 4096, 1) == 0 && *((at[0] + 24) as *const u64) == 7);
    step!(30, pt(CONT, c, 0, 0) == 0 && status_of(c) == exited(0));
    0
}

extern "C" fn shares_memory(_: *mut c_void) -> c_int {
    unsafe {
        if pt(TRACEME, 0, 0, 0) != 0 { _exit(98); }
        kill(getpid(), SIGSTOP);
        _exit(0)
    }
}

pub unsafe fn term_self() -> ! { kill(getpid(), SIGTERM); _exit(7) }

/// The tracer takes a signal away, lets it through, or gives another.
unsafe fn signals() -> c_int {
    for (give, end) in [(0, 7 << 8), (SIGTERM, SIGTERM), (SIGUSR1, SIGUSR1), (SIGKILL, SIGKILL)] {
        let c = traced_child(user, term_self);
        step!(1, c > 0 && pt(CONT, c, 0, 0) == 0);
        step!(2, status_of(c) == stopped(SIGTERM));
        let mut info = [0u8; 128];
        step!(3, pt(GETSIGINFO, c, 0, info.as_mut_ptr() as i64) == 0 && info[0] == SIGTERM as u8);
        step!(4, pt(CONT, c, 0, 65) == EIO);
        step!(5, pt(CONT, c, 0, give as i64) == 0);
        step!(6, status_of(c) == Some(end));
    }
    0
}

/// SEIZE, INTERRUPT, group stop, LISTEN, SIGCONT, DETACH.
unsafe fn group_stop() -> c_int {
    let c = target(user);
    step!(1, c > 0 && pt(SEIZE, c, 0, 0) == 0);
    step!(2, pt(CONT, c, 0, 0) == ESRCH);
    step!(3, pt(INTERRUPT, c, 0, 0) == 0 && status_of(c) == event(128));
    step!(4, pt(LISTEN, c, 0, 0) == 0 && pt(CONT, c, 0, 0) == ESRCH);
    step!(5, pt(INTERRUPT, c, 0, 0) == 0 && status_of(c) == event(128));
    step!(6, pt(CONT, c, 0, 0) == 0 && kill(c, SIGSTOP) == 0);
    step!(7, status_of(c) == stopped(SIGSTOP) && pt(CONT, c, 0, SIGSTOP as i64) == 0);
    step!(8, status_of(c) == Some((SIGSTOP | 128 << 8) << 8 | 0x7f));
    step!(9, pt(LISTEN, c, 0, 0) == 0 && kill(c, SIGCONT) == 0);
    step!(10, status_of(c) == event(128));
    step!(11, pt(CONT, c, 0, 0) == 0 && status_of(c) == stopped(SIGCONT));
    step!(12, pt(DETACH, c, 0, 0) == 0 && pt(INTERRUPT, c, 0, 0) == ESRCH);
    step!(13, kill(c, SIGKILL) == 0 && status_of(c) == Some(SIGKILL));
    0
}

unsafe fn forks() -> ! {
    let c = fork();
    if c == 0 { _exit(3); }
    let mut st = 0;
    if waitpid(c, &mut st, 0) != c || st != 3 << 8 { _exit(1); }
    // CLONE_VFORK | SIGCHLD: the parent waits, the memory is a copy.
    let c = syscall(nr::CLONE, 0x4011i64, 0i64, 0i64, 0i64, 0i64) as pid_t;
    if c == 0 { _exit(4); }
    if waitpid(c, &mut st, 0) != c || st != 4 << 8 { _exit(2); }
    exec_plain()
}

pub unsafe fn message(pid: pid_t) -> pid_t {
    let mut m = 0u64;
    if pt(GETEVENTMSG, pid, 0, &mut m as *mut u64 as i64) == 0 { m as pid_t } else { -1 }
}

/// The new process is traced before its first instruction, and the tracer hears of exec under the same number.
unsafe fn events() -> c_int {
    let c = traced_child(user, forks);
    step!(1, c > 0 && pt(SETOPTIONS, c, 0, O_FORK | O_VFORK | O_VFORKDONE | O_EXEC) == 0 && pt(CONT, c, 0, 0) == 0);
    step!(2, status_of(c) == event(1));
    let n = message(c);
    step!(3, n > 0 && status_of(n) == stopped(SIGSTOP));
    step!(4, pt(CONT, n, 0, 0) == 0 && status_of(n) == exited(3));
    step!(5, pt(CONT, c, 0, 0) == 0 && status_of(c) == stopped(17) && pt(CONT, c, 0, 0) == 0);
    step!(6, status_of(c) == event(2));
    let n = message(c);
    step!(7, n > 0 && status_of(n) == stopped(SIGSTOP) && pt(CONT, c, 0, 0) == 0);
    step!(8, pt(CONT, n, 0, 0) == 0 && status_of(n) == exited(4));
    // VFORK_DONE and the SIGCHLD, in either order.
    let (a, b) = (status_of(c), { pt(CONT, c, 0, 0); status_of(c) });
    step!(9, (a, b) == (event(5), stopped(17)) || (a, b) == (stopped(17), event(5)));
    step!(10, pt(CONT, c, 0, 0) == 0 && status_of(c) == event(4) && message(c) == c);
    step!(11, pt(CONT, c, 0, 0) == 0 && status_of(c) == exited(0));
    0
}

/// SIGKILL ends a stop: at a signal, on the way into a system call, on the way out of it or before the next.
unsafe fn kills() -> c_int {
    for at in 0..3 {
        let c = traced_child(user, term_self);
        step!(1, c > 0 && pt(SETOPTIONS, c, 0, O_SYSGOOD) == 0);
        if at == 1 { step!(2, pt(CONT, c, 0, 0) == 0 && status_of(c) == stopped(SIGTERM)); }
        if at == 2 {
            for _ in 0..2 { step!(3, pt(SYSCALL, c, 0, 0) == 0 && status_of(c) == stopped(SIGTRAP | 0x80)); }
        }
        step!(4, kill(c, SIGKILL) == 0 && status_of(c) == Some(SIGKILL));
    }
    0
}

/// The tracer dies: its tracee runs on by itself, or dies with it if that was asked for.
unsafe fn tracer_death() -> c_int {
    for opt in [0, O_EXITKILL] {
        let c = target(as_is);
        step!(1, c > 0);
        let t = fork();
        if t == 0 {
            if pt(SEIZE, c, 0, opt) != 0 || pt(INTERRUPT, c, 0, 0) != 0 { _exit(1); }
            _exit((status_of(c) != event(128)) as c_int);
        }
        step!(2, status_of(t) == exited(0));
        if opt != 0 { step!(3, status_of(c) == Some(SIGKILL)); continue; }
        for _ in 0..10 { nap(); }
        let mut st = 0;
        step!(4, waitpid(c, &mut st, WNOHANG) == 0);
        // Free for the next one.
        step!(5, pt(SEIZE, c, 0, 0) == 0 && pt(INTERRUPT, c, 0, 0) == 0 && status_of(c) == event(128));
        step!(6, kill(c, SIGKILL) == 0 && status_of(c) == Some(SIGKILL));
    }
    0
}

extern "C" fn sleeper(_: *mut c_void) -> *mut c_void { loop { unsafe { nap(); } } }
unsafe fn two_threads() -> bool {
    let mut t = 0usize;
    pthread_create(&mut t, null(), sleeper, null_mut()) == 0
}
unsafe fn exits_in_two() -> ! {
    if !two_threads() { _exit(1); }
    _exit(5)
}
unsafe fn sleeps_in_two() -> ! {
    if !two_threads() { _exit(1); }
    loop { nap(); }
}

/// Each thread of a process that ends reports that, not only the one that ends it, and stays until its tracer lets it go.
unsafe fn dying_threads() -> c_int {
    let on = |p: pid_t| unsafe { pt(CONT, p, 0, 0) == 0 };
    for (then, code, end) in [(exits_in_two as unsafe fn() -> !, 5 << 8, 5 << 8), (sleeps_in_two, SIGKILL, SIGKILL)] {
        let c = traced_child(as_is, then);
        step!(1, c > 0 && pt(SETOPTIONS, c, 0, O_CLONE | O_EXIT) == 0 && on(c) && status_of(c) == event(3));
        let t = message(c);
        step!(2, t > 0 && status_of(t) == stopped(SIGSTOP) && on(t) && on(c));
        if end == SIGKILL { step!(3, kill(c, SIGKILL) == 0); }
        step!(4, status_of(c) == event(6) && message(c) == code && on(c));
        step!(5, status_of(t) == event(6) && message(t) == code);
        for _ in 0..10 { nap(); }
        let mut st = 0;
        step!(6, waitpid(t, &mut st, WNOHANG | WALL) == 0 && waitpid(c, &mut st, WNOHANG) == 0);
        step!(7, on(t) && status_of(t) == Some(end));
        step!(8, status_of(c) == Some(end));
    }
    // The tracer of one thread takes the whole process with it.
    let c = target(two_threads);
    step!(9, c > 0);
    let t = fork();
    if t == 0 { _exit((pt(SEIZE, c, 0, O_EXITKILL) != 0) as c_int); }
    step!(10, status_of(t) == exited(0) && status_of(c) == Some(SIGKILL));
    0
}

/// The init of a pid namespace does not end before the last process there, which its tracer keeps for longer than 5 s.
unsafe fn namespace_end() -> c_int {
    let mut fds: [c_int; 2] = [0; 2];
    step!(1, pipe(fds.as_mut_ptr()) == 0);
    // CLONE_NEWPID | SIGCHLD.
    let init = syscall(nr::CLONE, 0x2000_0011i64, 0i64, 0i64, 0i64, 0i64) as pid_t;
    if init == 0 {
        let mut b = 0u8;
        read(fds[0], &mut b, 1);
        fork();
        loop { nap(); }
    }
    step!(2, init > 0 && pt(SEIZE, init, 0, O_FORK | O_EXIT) == 0 && write(fds[1], b"g".as_ptr(), 1) == 1);
    step!(3, status_of(init) == event(1));
    let c = message(init);
    step!(4, c > 0 && status_of(c) == event(128) && pt(CONT, c, 0, 0) == 0);
    step!(5, pt(DETACH, init, 0, 0) == 0 && kill(init, SIGKILL) == 0);
    step!(6, status_of(c) == event(6) && message(c) == SIGKILL);
    let mut st = 0;
    for _ in 0..600 {
        step!(7, waitpid(init, &mut st, WNOHANG) == 0);
        nap();
    }
    step!(8, pt(CONT, c, 0, 0) == 0 && status_of(c) == Some(SIGKILL));
    step!(9, status_of(init) == Some(SIGKILL));
    0
}

pub unsafe fn case(name: &[u8], f: impl FnOnce() -> c_int) -> c_int {
    let c = fork();
    if c == 0 {
        setpgid(0, 0);
        _exit(f());
    }
    let mut st = 0;
    // The case has its own time limits; its children go with it (`target` ends when its parent is gone).
    let ok = c > 0 && waitpid(c, &mut st, 0) == c && st == 0;
    kill(-c, SIGKILL);
    if ok { report(name, true); return 0; }
    fail_at(name, if wifexited(st) { wexitstatus(st) as u8 } else { 99 });
    1
}

pub unsafe fn run_all(arg: *const u8) -> c_int {
    if cstr_is(arg, b"gdb\0") { return gdbcases::run_all(); }
    if cstr_is(arg, b"mem\0") {
        return case(b"ptrace_peek\0", || unsafe { peeks() }) + case(b"ptrace_poke_private\0", || unsafe { pokes() });
    }
    if geteuid() != 0 { puts(b"ptrace: FAIL (needs root)\0".as_ptr()); return 1; }
    if cstr_is(arg, b"off\0") {
        return memcases::off() + case(b"ptrace_off\0", || unsafe {
            let c = target(as_is);
            step!(1, pt(TRACEME, 0, 0, 0) == ENOSYS);
            step!(2, pt(ATTACH, c, 0, 0) == ENOSYS && pt(SEIZE, c, 0, 0) == ENOSYS);
            0
        });
    }
    let scope = *arg as c_int - b'0' as c_int;
    if scope == 2 || scope == 3 { return memcases::refuse_scope(scope) + case(b"ptrace_scope_refuses\0", || unsafe { refuse_all(scope) }); }
    let mut f = 0;
    f += case(b"ptrace_refuse_ids\0", || unsafe { refuse_ids() });
    f += case(b"ptrace_refuse_self\0", || unsafe { refuse_self() });
    f += case(b"ptrace_refuse_strangers\0", || unsafe { refuse_strangers() });
    if scope == 1 { f += case(b"ptrace_refuse_scope1\0", || unsafe { refuse_scope1() }); }
    f += case(b"ptrace_exec_limits\0", || unsafe { exec_limits() });
    f += case(b"ptrace_syscall_stops\0", || unsafe { syscall_stops() });
    f += case(b"ptrace_peek\0", || unsafe { peeks() });
    f += case(b"ptrace_poke_private\0", || unsafe { pokes() });
    f += case(b"ptrace_signals\0", || unsafe { signals() });
    f += case(b"ptrace_group_stop\0", || unsafe { group_stop() });
    f += case(b"ptrace_events\0", || unsafe { events() });
    f += case(b"ptrace_kills\0", || unsafe { kills() });
    f += case(b"ptrace_tracer_death\0", || unsafe { tracer_death() });
    f += case(b"ptrace_dying_threads\0", || unsafe { dying_threads() });
    f += case(b"ptrace_namespace_end\0", || unsafe { namespace_end() });
    f += memcases::run_all(scope);
    f += gdbcases::run_all();
    unlink(b"/home/.trace-suid\0".as_ptr());
    unlink(b"/tmp/.trace-xo\0".as_ptr());
    f
}
