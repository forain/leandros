//! libc / kernel ABI surface and the test-reporting helpers shared by the
//! unprivileged (main.rs) and root (root.rs) halves of privtest.

#![allow(dead_code, non_camel_case_types)]

use core::ffi::c_void;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicI32, AtomicU32, Ordering};

pub type c_int = i32;
pub type pid_t = i32;

// ── errno values ────────────────────────────────────────────────────────────
pub const EPERM: i32 = 1;
pub const ENOENT: i32 = 2;
pub const ESRCH: i32 = 3;
pub const EBADF: i32 = 9;
pub const EAGAIN: i32 = 11;
pub const ENOMEM: i32 = 12;
pub const EACCES: i32 = 13;
pub const EFAULT: i32 = 14;
pub const EBUSY: i32 = 16;
pub const EEXIST: i32 = 17;
pub const ENOTDIR: i32 = 20;
pub const EINVAL: i32 = 22;
pub const EMFILE: i32 = 24;
pub const EFBIG: i32 = 27;
pub const EROFS: i32 = 30;
pub const ENOSYS: i32 = 38;
pub const EADDRINUSE: i32 = 98;

// ── signals, open flags, mmap, mount, resource limits ───────────────────────
pub const SIGKILL: i32 = 9;
pub const SIGUSR1: i32 = 10;
pub const SIGSEGV: i32 = 11;
pub const SIGTERM: i32 = 15;
pub const SIGCONT: i32 = 18;
pub const SIGXCPU: i32 = 24;
pub const SIGXFSZ: i32 = 25;
pub const SIG_DFL: usize = 0;
pub const SIG_IGN: usize = 1;
pub const WNOHANG: i32 = 1;

pub const O_RDONLY: i32 = 0;
pub const O_WRONLY: i32 = 1;
pub const O_RDWR: i32 = 2;
pub const O_CREAT: i32 = 0o100;
pub const O_EXCL: i32 = 0o200;
pub const O_TRUNC: i32 = 0o1000;
pub const O_NOCTTY: i32 = 0o400;
pub const O_NONBLOCK: i32 = 0o4000;
pub const F_OK: i32 = 0;
pub const X_OK: i32 = 1;
pub const W_OK: i32 = 2;
pub const R_OK: i32 = 4;
pub const F_SETFL: i32 = 4;

pub const PROT_NONE: i32 = 0;
pub const PROT_READ: i32 = 1;
pub const PROT_WRITE: i32 = 2;
pub const PROT_EXEC: i32 = 4;
pub const MAP_SHARED: i32 = 1;
pub const MAP_PRIVATE: i32 = 2;
pub const MAP_ANONYMOUS: i32 = 0x20;
pub const MAP_FAILED: *mut c_void = !0usize as *mut c_void;

pub const MS_RDONLY: u64 = 1;
pub const MS_NOSUID: u64 = 2;
pub const MS_NODEV: u64 = 4;
pub const MS_NOEXEC: u64 = 8;
pub const MS_REMOUNT: u64 = 32;
pub const MS_BIND: u64 = 4096;
pub const MNT_DETACH: i32 = 2;

pub const RLIMIT_CPU: i32 = 0;
pub const RLIMIT_DATA: i32 = 2;
pub const RLIMIT_STACK: i32 = 3;
pub const RLIMIT_NPROC: i32 = 6;
pub const RLIMIT_NOFILE: i32 = 7;
pub const RLIMIT_AS: i32 = 9;
pub const RLIMIT_NICE: i32 = 13;
pub const RLIMIT_RTPRIO: i32 = 14;
pub const RLIM_INFINITY: u64 = !0u64;
pub const RLIMIT_FSIZE: i32 = 1;

pub const PRIO_PROCESS: i32 = 0;
pub const SCHED_OTHER: i64 = 0;
pub const SCHED_FIFO: i64 = 1;
pub const SCHED_RR: i64 = 2;

pub const S_IFIFO: u32 = 0o010000;
pub const S_IFCHR: u32 = 0o020000;
pub const S_IFBLK: u32 = 0o060000;
pub const S_IFMT: u32 = 0o170000;

pub const AF_INET: i32 = 2;
pub const SOCK_STREAM: i32 = 1;
pub const SOCK_DGRAM: i32 = 2;
pub const SOCK_RAW: i32 = 3;
pub const IPPROTO_ICMP: i32 = 1;

pub const AT_SECURE: u64 = 23;
pub const AT_RANDOM: u64 = 25;
pub const PR_GET_DUMPABLE: i32 = 3;
pub const PR_SET_DUMPABLE: i32 = 4;
pub const PR_SET_NO_NEW_PRIVS: i32 = 38;
pub const PR_GET_NO_NEW_PRIVS: i32 = 39;

// ── syscall numbers (per arch) ──────────────────────────────────────────────
macro_rules! nr {
    ($name:ident, $x86:expr, $a64:expr) => {
        #[cfg(target_arch = "x86_64")] pub const $name: i64 = $x86;
        #[cfg(target_arch = "aarch64")] pub const $name: i64 = $a64;
    };
}
nr!(SYS_TKILL, 200, 130);
nr!(SYS_TGKILL, 234, 131);
nr!(SYS_RT_SIGQUEUEINFO, 129, 138);
nr!(SYS_SETREUID, 113, 145);
nr!(SYS_SETREGID, 114, 143);
nr!(SYS_PIVOT_ROOT, 155, 41);
nr!(SYS_REBOOT, 169, 142);
nr!(SYS_KEXEC_LOAD, 246, 104);
nr!(SYS_SWAPON, 167, 224);
nr!(SYS_SWAPOFF, 168, 225);
nr!(SYS_INIT_MODULE, 175, 105);
nr!(SYS_FINIT_MODULE, 313, 273);
nr!(SYS_DELETE_MODULE, 176, 106);
nr!(SYS_ACCT, 163, 89);
nr!(SYS_VHANGUP, 153, 58);
nr!(SYS_CAPGET, 125, 90);
nr!(SYS_CAPSET, 126, 91);
nr!(SYS_UNSHARE, 272, 97);
nr!(SYS_SET_ROBUST_LIST, 273, 99);
nr!(SYS_GET_ROBUST_LIST, 274, 100);
nr!(SYS_SCHED_SETSCHEDULER, 144, 119);
nr!(SYS_BRK, 12, 214);
nr!(SYS_MREMAP, 25, 216);
nr!(SYS_IOCTL, 16, 29);
nr!(SYS_EPOLL_PWAIT, 281, 22);
pub const SYS_PIDFD_OPEN: i64 = 434;
pub const SYS_PIDFD_GETFD: i64 = 438;
#[cfg(target_arch = "x86_64")] pub const SYS_MEMFD_CREATE: i64 = 319;
#[cfg(target_arch = "aarch64")] pub const SYS_MEMFD_CREATE: i64 = 279;
#[cfg(target_arch = "x86_64")] pub const SYS_IOPL: i64 = 172;
#[cfg(target_arch = "x86_64")] pub const SYS_IOPERM: i64 = 173;

extern "C" {
    pub fn __errno_location() -> *mut c_int;
    #[link_name = "syscall"]
    fn c_syscall(n: i64, ...) -> i64;
    pub fn fork() -> pid_t;
    pub fn _exit(code: c_int) -> !;
    pub fn waitpid(pid: pid_t, st: *mut c_int, opts: c_int) -> pid_t;
    pub fn pipe(fds: *mut c_int) -> c_int;
    pub fn read(fd: c_int, buf: *mut c_void, n: usize) -> isize;
    pub fn write(fd: c_int, buf: *const c_void, n: usize) -> isize;
    pub fn pwrite(fd: c_int, buf: *const c_void, n: usize, off: i64) -> isize;
    pub fn close(fd: c_int) -> c_int;
    pub fn dup(fd: c_int) -> c_int;
    pub fn dup2(a: c_int, b: c_int) -> c_int;
    pub fn open(path: *const u8, flags: c_int, ...) -> c_int;
    pub fn access(path: *const u8, mode: c_int) -> c_int;
    pub fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    pub fn ftruncate(fd: c_int, len: i64) -> c_int;
    pub fn kill(pid: pid_t, sig: c_int) -> c_int;
    pub fn usleep(us: u32) -> c_int;
    pub fn pause() -> c_int;
    pub fn nanosleep(req: *const Timespec, rem: *mut Timespec) -> c_int;
    pub fn signal(sig: c_int, h: usize) -> usize;
    pub fn sigaction(sig: c_int, act: *const Sigaction, old: *mut Sigaction) -> c_int;
    pub fn setpgid(p: pid_t, g: pid_t) -> c_int;
    pub fn getpgrp() -> pid_t;
    pub fn setsid() -> pid_t;
    pub fn getsid(p: pid_t) -> pid_t;
    pub fn getpid() -> pid_t;
    pub fn getppid() -> pid_t;
    pub fn getuid() -> u32;
    pub fn geteuid() -> u32;
    pub fn getgid() -> u32;
    pub fn getegid() -> u32;
    pub fn getresuid(r: *mut u32, e: *mut u32, s: *mut u32) -> c_int;
    pub fn getresgid(r: *mut u32, e: *mut u32, s: *mut u32) -> c_int;
    pub fn setuid(u: u32) -> c_int;
    pub fn setgid(g: u32) -> c_int;
    pub fn seteuid(u: u32) -> c_int;
    pub fn setresuid(r: u32, e: u32, s: u32) -> c_int;
    pub fn setresgid(r: u32, e: u32, s: u32) -> c_int;
    pub fn setgroups(n: usize, l: *const u32) -> c_int;
    pub fn getgroups(n: c_int, l: *mut u32) -> c_int;
    pub fn setfsuid(u: u32) -> c_int;
    pub fn setfsgid(g: u32) -> c_int;
    pub fn mount(src: *const u8, tgt: *const u8, fs: *const u8, flags: u64, data: *const c_void) -> c_int;
    pub fn umount(tgt: *const u8) -> c_int;
    pub fn umount2(tgt: *const u8, flags: c_int) -> c_int;
    pub fn chroot(p: *const u8) -> c_int;
    pub fn chown(p: *const u8, u: u32, g: u32) -> c_int;
    pub fn fchown(fd: c_int, u: u32, g: u32) -> c_int;
    pub fn chmod(p: *const u8, m: u32) -> c_int;
    pub fn fchmod(fd: c_int, m: u32) -> c_int;
    pub fn mknod(p: *const u8, m: u32, dev: u64) -> c_int;
    pub fn mkdir(p: *const u8, m: u32) -> c_int;
    pub fn rmdir(p: *const u8) -> c_int;
    pub fn unlink(p: *const u8) -> c_int;
    pub fn rename(a: *const u8, b: *const u8) -> c_int;
    pub fn link(a: *const u8, b: *const u8) -> c_int;
    pub fn utimes(p: *const u8, tv: *const [i64; 2]) -> c_int;
    pub fn sync();
    pub fn readlink(p: *const u8, buf: *mut u8, n: usize) -> isize;
    pub fn execv(p: *const u8, argv: *const *const u8) -> c_int;
    pub fn gettimeofday(tv: *mut [i64; 2], tz: *mut c_void) -> c_int;
    pub fn settimeofday(tv: *const [i64; 2], tz: *const c_void) -> c_int;
    pub fn clock_gettime(c: c_int, ts: *mut Timespec) -> c_int;
    pub fn clock_settime(c: c_int, ts: *const Timespec) -> c_int;
    pub fn uname(u: *mut u8) -> c_int;
    pub fn sethostname(n: *const u8, l: usize) -> c_int;
    pub fn setdomainname(n: *const u8, l: usize) -> c_int;
    pub fn getrlimit(res: c_int, rl: *mut Rlimit) -> c_int;
    pub fn setrlimit(res: c_int, rl: *const Rlimit) -> c_int;
    pub fn prlimit(pid: pid_t, res: c_int, new: *const Rlimit, old: *mut Rlimit) -> c_int;
    pub fn getpriority(which: c_int, who: u32) -> c_int;
    pub fn setpriority(which: c_int, who: u32, prio: c_int) -> c_int;
    pub fn socket(d: c_int, t: c_int, p: c_int) -> c_int;
    pub fn bind(fd: c_int, a: *const SockaddrIn, l: u32) -> c_int;
    pub fn getauxval(t: u64) -> u64;
    pub fn getenv(n: *const u8) -> *const u8;
    pub fn mmap(a: *mut c_void, l: usize, prot: c_int, fl: c_int, fd: c_int, off: i64) -> *mut c_void;
    pub fn munmap(a: *mut c_void, l: usize) -> c_int;
    pub fn mprotect(a: *mut c_void, l: usize, prot: c_int) -> c_int;
    pub fn prctl(op: c_int, ...) -> c_int;
    pub fn stat(p: *const u8, st: *mut Stat) -> c_int;
    pub fn fstat(fd: c_int, st: *mut Stat) -> c_int;
    pub fn statfs(p: *const u8, st: *mut Statfs) -> c_int;
    pub fn fstatfs(fd: c_int, st: *mut Statfs) -> c_int;
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Timespec { pub sec: i64, pub nsec: i64 }
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Rlimit { pub cur: u64, pub max: u64 }
#[repr(C)]
pub struct Sigaction { pub handler: usize, pub mask: [u64; 16], pub flags: c_int, pub restorer: usize }
#[repr(C)]
pub struct SockaddrIn { pub family: u16, pub port: u16, pub addr: u32, pub zero: [u8; 8] }

/// `struct stat` as an opaque block with the field offsets of each arch.
#[repr(C, align(8))]
pub struct Stat(pub [u8; 144]);
impl Stat {
    pub const fn new() -> Stat { Stat([0; 144]) }
    fn u32_at(&self, off: usize) -> u32 { u32::from_ne_bytes([self.0[off], self.0[off + 1], self.0[off + 2], self.0[off + 3]]) }
    #[cfg(target_arch = "x86_64")] pub fn mode(&self) -> u32 { self.u32_at(24) }
    #[cfg(target_arch = "aarch64")] pub fn mode(&self) -> u32 { self.u32_at(16) }
    #[cfg(target_arch = "x86_64")] pub fn uid(&self) -> u32 { self.u32_at(28) }
    #[cfg(target_arch = "aarch64")] pub fn uid(&self) -> u32 { self.u32_at(24) }
    #[cfg(target_arch = "x86_64")] pub fn gid(&self) -> u32 { self.u32_at(32) }
    #[cfg(target_arch = "aarch64")] pub fn gid(&self) -> u32 { self.u32_at(28) }
    #[cfg(target_arch = "x86_64")] pub fn rdev(&self) -> u64 { u64::from_ne_bytes(self.0[40..48].try_into().unwrap()) }
    #[cfg(target_arch = "aarch64")] pub fn rdev(&self) -> u64 { u64::from_ne_bytes(self.0[32..40].try_into().unwrap()) }
}

/// musl 64-bit `struct statfs`.
#[repr(C)]
pub struct Statfs {
    pub f_type: u64, pub f_bsize: u64, pub f_blocks: u64, pub f_bfree: u64, pub f_bavail: u64,
    pub f_files: u64, pub f_ffree: u64, pub f_fsid: [i32; 2], pub f_namelen: u64, pub f_frsize: u64,
    pub f_flags: u64, pub f_spare: [u64; 4],
}
impl Statfs { pub const fn new() -> Statfs { Statfs { f_type: 0, f_bsize: 0, f_blocks: 0, f_bfree: 0, f_bavail: 0, f_files: 0, f_ffree: 0, f_fsid: [0; 2], f_namelen: 0, f_frsize: 0, f_flags: 0, f_spare: [0; 4] } } }

/// 128-byte `siginfo_t`, only the leading fields are touched.
#[repr(C, align(8))]
pub struct SigInfo(pub [u8; 128]);
impl SigInfo {
    pub fn new() -> SigInfo { SigInfo([0; 128]) }
    fn put(&mut self, off: usize, v: i32) { self.0[off..off + 4].copy_from_slice(&v.to_ne_bytes()); }
    pub fn set(&mut self, signo: i32, code: i32, pid: i32, uid: u32) {
        self.put(0, signo); self.put(8, code); self.put(16, pid); self.put(20, uid as i32);
    }
}
pub const SI_USER: i32 = 0;
pub const SI_QUEUE: i32 = -1;

/// The kernel's IPC message (userland/libc ipc.rs layout).
#[repr(C)]
pub struct Lmsg { pub tag: u64, pub reply_port: u32, pub data: [u8; 440], pub has_cap: u64, pub cap: u64 }
impl Lmsg {
    pub fn new() -> Lmsg { Lmsg { tag: 0, reply_port: 0, data: [0; 440], has_cap: 0, cap: 0 } }
    pub fn put_u64s(&mut self, a: &[u64]) {
        for (i, v) in a.iter().enumerate() { self.data[i * 8..i * 8 + 8].copy_from_slice(&v.to_ne_bytes()); }
    }
}

/// Raw syscall through musl's `syscall()`: -1 with errno set on failure.
pub unsafe fn sc(n: i64, a: [i64; 6]) -> i64 {
    c_syscall(n, a[0], a[1], a[2], a[3], a[4], a[5])
}
#[macro_export]
macro_rules! sc {
    ($n:expr $(, $a:expr)* $(,)?) => {{
        #[allow(unused_mut)] let mut r = [0i64; 6];
        let mut _i = 0usize;
        $( r[_i] = ($a) as i64; _i += 1; )*
        $crate::sys::sc($n, r)
    }};
}

pub unsafe fn errno() -> i32 { *__errno_location() }
pub unsafe fn set_errno(e: i32) { *__errno_location() = e; }

// ── wait status ─────────────────────────────────────────────────────────────
pub fn wifexited(st: i32) -> bool { st & 0x7f == 0 }
pub fn wexitstatus(st: i32) -> i32 { (st >> 8) & 0xff }
pub fn wifsignaled(st: i32) -> bool { let s = st & 0x7f; s != 0 && s != 0x7f }
pub fn wtermsig(st: i32) -> i32 { st & 0x7f }
/// `st >= 0 && WIFEXITED(st) && WEXITSTATUS(st) == 0`
pub fn exited_ok(st: i32) -> bool { st >= 0 && wifexited(st) && wexitstatus(st) == 0 }
pub fn killed_sig(st: i32, sig: i32) -> bool { st >= 0 && wifsignaled(st) && wtermsig(st) == sig }

// ── output ──────────────────────────────────────────────────────────────────
pub struct Buf<const N: usize> { pub b: [u8; N], pub n: usize }
impl<const N: usize> Buf<N> {
    pub const fn new() -> Self { Buf { b: [0; N], n: 0 } }
    pub fn of(a: fmt::Arguments) -> Self { let mut s = Self::new(); let _ = s.write_fmt(a); s }
    /// NUL-terminated C string pointer.
    pub fn p(&self) -> *const u8 { self.b.as_ptr() }
    pub fn s(&self) -> &str { core::str::from_utf8(&self.b[..self.n]).unwrap_or("?") }
    pub fn bytes(&self) -> &[u8] { &self.b[..self.n] }
}
impl<const N: usize> Write for Buf<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &c in s.as_bytes() { if self.n + 1 < N { self.b[self.n] = c; self.n += 1; } }
        Ok(())
    }
}
/// Format into a NUL-terminated stack buffer.
#[macro_export]
macro_rules! bf { ($n:literal, $($a:tt)*) => { $crate::sys::Buf::<$n>::of(format_args!($($a)*)) }; }

pub fn emit(a: fmt::Arguments) {
    let b = Buf::<1536>::of(a);
    let mut off = 0;
    while off < b.n {
        let r = unsafe { write(1, b.b.as_ptr().add(off) as *const c_void, b.n - off) };
        if r <= 0 { break; }
        off += r as usize;
    }
}
#[macro_export]
macro_rules! out { ($($a:tt)*) => { $crate::sys::emit(format_args!($($a)*)) }; }

pub static NPASS: AtomicI32 = AtomicI32::new(0);
pub static NFAIL: AtomicI32 = AtomicI32::new(0);
pub static NSKIP: AtomicI32 = AtomicI32::new(0);
pub static UID: AtomicU32 = AtomicU32::new(1000);
pub static GID: AtomicU32 = AtomicU32::new(1000);
pub fn u() -> u32 { UID.load(Ordering::Relaxed) }
pub fn g() -> u32 { GID.load(Ordering::Relaxed) }
pub fn nfail() -> i32 { NFAIL.load(Ordering::Relaxed) }
pub fn add_fail(n: i32) { NFAIL.fetch_add(n, Ordering::Relaxed); }
pub fn reset_counts() { NPASS.store(0, Ordering::Relaxed); NFAIL.store(0, Ordering::Relaxed); NSKIP.store(0, Ordering::Relaxed); }
fn pass(name: &str) { out!("{}: PASS\n", name); NPASS.fetch_add(1, Ordering::Relaxed); }

pub fn ename(e: i32) -> Buf<16> {
    let s = match e {
        0 => "0", EPERM => "EPERM", ENOENT => "ENOENT", ESRCH => "ESRCH", EACCES => "EACCES",
        EINVAL => "EINVAL", ENOSYS => "ENOSYS", EBUSY => "EBUSY", EEXIST => "EEXIST", EFAULT => "EFAULT",
        EROFS => "EROFS", ENOTDIR => "ENOTDIR", EADDRINUSE => "EADDRINUSE",
        _ => return bf!(16, "errno{}", e),
    };
    bf!(16, "{}", s)
}

/// `r` is a libc-style result (-1 + errno on failure). want 0 = success.
pub unsafe fn expect(name: &str, r: i64, want: i32) {
    let got = if r < 0 { errno() } else { 0 };
    if got == want { pass(name); }
    else { out!("{}: FAIL (got {}, want {})\n", name, ename(got).s(), ename(want).s()); NFAIL.fetch_add(1, Ordering::Relaxed); }
}
pub unsafe fn expect2(name: &str, r: i64, w1: i32, w2: i32) {
    let got = if r < 0 { errno() } else { 0 };
    if got == w1 || got == w2 { pass(name); }
    else { out!("{}: FAIL (got {}, want {}|{})\n", name, ename(got).s(), ename(w1).s(), ename(w2).s()); NFAIL.fetch_add(1, Ordering::Relaxed); }
}
pub fn check(name: &str, ok: bool, why: &str) {
    if ok { pass(name); } else { out!("{}: FAIL ({})\n", name, why); NFAIL.fetch_add(1, Ordering::Relaxed); }
}
pub fn skip(name: &str, why: &str) { out!("{}: SKIP ({})\n", name, why); NSKIP.fetch_add(1, Ordering::Relaxed); }

// ── process helpers ─────────────────────────────────────────────────────────
pub unsafe fn spawn_sleeper(own_pgrp: bool) -> pid_t {
    // Wait until the child has reset its dispositions: a signal sent while it
    // still carries an inherited SIG_IGN would be discarded.
    let mut fds = [0i32; 2];
    let mut ch = 0u8;
    if pipe(fds.as_mut_ptr()) < 0 { return -1; }
    let p = fork();
    if p == 0 {
        signal(SIGUSR1, SIG_DFL); signal(SIGTERM, SIG_DFL);
        if own_pgrp { setpgid(0, 0); }
        close(fds[0]); write(fds[1], b"x".as_ptr() as *const c_void, 1); close(fds[1]);
        loop { pause(); }
    }
    if own_pgrp && p > 0 { setpgid(p, p); }
    close(fds[1]);
    if p > 0 { read(fds[0], &mut ch as *mut u8 as *mut c_void, 1); }
    close(fds[0]);
    p
}
/// true when `p` (our child) is still alive.
pub unsafe fn child_alive(p: pid_t) -> bool {
    let mut st = 0;
    usleep(100000);
    waitpid(p, &mut st, WNOHANG) == 0
}
pub unsafe fn killed_by(p: pid_t, sig: i32) -> bool {
    let mut st = 0;
    for _ in 0..50 {
        let r = waitpid(p, &mut st, WNOHANG);
        if r == p { return wifsignaled(st) && wtermsig(st) == sig; }
        usleep(20000);
    }
    kill(p, SIGKILL); waitpid(p, &mut st, 0);
    false
}
pub unsafe fn reap(p: pid_t) { let mut st = 0; kill(p, SIGKILL); waitpid(p, &mut st, 0); }

pub unsafe fn drop_to(uid: u32, gid: u32) -> i32 {
    if setgroups(0, core::ptr::null()) < 0 { return -1; }
    if setresgid(gid, gid, gid) < 0 { return -1; }
    if setresuid(uid, uid, uid) < 0 { return -1; }
    0
}

/// Run fn in a forked child; returns the child's failure count (or 1 if it died).
pub unsafe fn in_child(f: unsafe fn(*mut c_void), arg: *mut c_void) -> i32 {
    let p = fork();
    if p == 0 {
        reset_counts();
        f(arg);
        let n = nfail();
        _exit(if n > 100 { 100 } else { n });
    }
    let mut st = 0;
    waitpid(p, &mut st, 0);
    if wifexited(st) { return wexitstatus(st); }
    out!("  child died with signal {}\n", if wifsignaled(st) { wtermsig(st) } else { -1 });
    1
}

/// Wait up to `ms` for child `p`; returns the wait status, or -1 (then kills).
pub unsafe fn wait_ms(p: pid_t, ms: i32) -> i32 {
    let mut st = 0;
    for _ in 0..(ms / 10) {
        let r = waitpid(p, &mut st, WNOHANG);
        if r == p { return st; }
        usleep(10000);
    }
    kill(p, SIGKILL); waitpid(p, &mut st, 0);
    -1
}

pub fn cstr_len(p: *const u8) -> usize { let mut n = 0; unsafe { while *p.add(n) != 0 { n += 1; } } n }

// ── LeandrOS-private ABI ────────────────────────────────────────────────────
pub const AUDIO_NODE: &[u8] = b"/dev/pipewire\0";
pub const LOS_SPAWN: i64 = 510;
pub const LOS_IPC_SEND: i64 = 511;
pub const LOS_IPC_CALL: i64 = 513;
pub const LOS_PORT_CREATE: i64 = 514;
pub const LOS_DBG_SERIAL_WRITE: i64 = 590;
pub const LOS_SECPROBE: i64 = 591;

pub unsafe fn on_leandros() -> bool { let v = getauxval(256); v != 0 && v != 0xffff_ffff }
pub unsafe fn audio_port() -> Option<u64> { let p = getauxval(258); if p == 0 || p == 0xffff_ffff { None } else { Some(p) } }
pub unsafe fn los_send(port: i64, reply: u32) -> i64 {
    let mut m = Lmsg::new();
    m.tag = 0x7e57; m.reply_port = reply;
    sc!(LOS_IPC_SEND, port, &m as *const Lmsg, core::mem::size_of::<Lmsg>())
}
/// The audio server's answer to SET_PARAMS 44100/2 as a libc-style result
/// (-1 + errno), or -2 when there is no audio port.
pub unsafe fn audio_ipc_set_params() -> i64 {
    let port = match audio_port() { Some(p) => p, None => return -2 };
    let mut m = Lmsg::new();
    m.tag = 0x100;
    m.data[0..4].copy_from_slice(&44100u32.to_ne_bytes());
    m.data[4] = 2;
    if sc!(513, port, &mut m as *mut Lmsg) < 0 { return -1; }
    let rv = i64::from_ne_bytes(m.data[0..8].try_into().unwrap());
    if rv < 0 { set_errno((-rv) as i32); return -1; }
    0
}

// ── small file helpers ──────────────────────────────────────────────────────
/// Read a whole (small) file into `buf`; returns the length.
pub unsafe fn slurp(path: *const u8, buf: &mut [u8]) -> usize {
    let fd = open(path, O_RDONLY);
    if fd < 0 { return 0; }
    let mut n = 0;
    while n < buf.len() {
        let r = read(fd, buf.as_mut_ptr().add(n) as *mut c_void, buf.len() - n);
        if r <= 0 { break; }
        n += r as usize;
    }
    close(fd);
    n
}
/// Copy /proc/self/exe to `dst`, then chown root and chmod `mode`.
pub unsafe fn copy_self(dst: *const u8, mode: u32) -> bool {
    let inn = open(b"/proc/self/exe\0".as_ptr(), O_RDONLY);
    let out = open(dst, O_CREAT | O_WRONLY | O_TRUNC, 0o700u32);
    let mut buf = [0u8; 65536];
    let mut ok = inn >= 0 && out >= 0;
    while ok {
        let n = read(inn, buf.as_mut_ptr() as *mut c_void, buf.len());
        if n <= 0 { break; }
        ok = write(out, buf.as_ptr() as *const c_void, n as usize) == n;
    }
    if inn >= 0 { close(inn); }
    if out >= 0 { close(out); }
    ok && chown(dst, 0, 0) == 0 && chmod(dst, mode) == 0
}
/// Parse one /proc/mounts-style line into (dev, mountpoint, type, opts).
pub fn mount_fields(line: &[u8]) -> Option<(&[u8], &[u8], &[u8], &[u8])> {
    let mut it = line.split(|&c| c == b' ').filter(|f| !f.is_empty());
    Some((it.next()?, it.next()?, it.next()?, it.next()?))
}
pub unsafe fn mounts_has_opt(mp: &[u8], opt: &[u8]) -> bool {
    static mut BUF: [u8; 32768] = [0; 32768];
    let buf = &mut *core::ptr::addr_of_mut!(BUF);
    let n = slurp(b"/proc/mounts\0".as_ptr(), buf);
    let mut r = false;
    for line in buf[..n].split(|&c| c == b'\n') {
        if let Some((_, m, _, o)) = mount_fields(line) {
            if m == mp { r = o.split(|&c| c == b',').any(|t| t == opt); }
        }
    }
    r
}
pub fn parse_i64(s: &[u8]) -> (i64, usize) {
    let mut i = 0; let mut neg = false;
    if i < s.len() && (s[i] == b'-' || s[i] == b'+') { neg = s[i] == b'-'; i += 1; }
    let mut v: i64 = 0;
    while i < s.len() && s[i].is_ascii_digit() { v = v.wrapping_mul(10).wrapping_add((s[i] - b'0') as i64); i += 1; }
    (if neg { -v } else { v }, i)
}
