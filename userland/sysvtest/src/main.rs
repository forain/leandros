//! sysvtest -- System V IPC on raw system calls: identifiers, permissions, lifetimes, limits, namespaces, /proc files.
//! `sysvtest [shm|sem|msg]`; without an argument every part. The same checks pass on Linux; those that need root (another user, a
//! new IPC namespace) are skipped without it. Exits with the number of failed checks.

#![feature(c_variadic)]
#![no_std]
#![no_main]

#[path = "../../muslrt/rt.rs"]
mod rt;
mod msg;
mod sem;
mod shm;

extern "C" {
    pub fn fork() -> i32;
    pub fn waitpid(pid: i32, stat: *mut i32, options: i32) -> i32;
    pub fn _exit(status: i32) -> !;
    pub fn exit(status: i32) -> !;
    pub fn alarm(seconds: u32) -> u32;
    pub fn getpid() -> i32;
    pub fn geteuid() -> u32;
    pub fn pipe(fds: *mut i32) -> i32;
    pub fn kill(pid: i32, signal: i32) -> i32;
    pub fn signal(signal: i32, handler: extern "C" fn(i32)) -> usize;
    pub fn usleep(us: u32) -> i32;
    pub fn execv(path: *const u8, argv: *const *const u8) -> i32;
    pub fn pthread_create(thread: *mut usize, attr: *const u8, start: extern "C" fn(usize) -> usize, arg: usize) -> i32;
}

#[cfg(target_arch = "x86_64")]
pub mod nr {
    pub const READ: i64 = 0; pub const WRITE: i64 = 1; pub const CLOSE: i64 = 3; pub const OPENAT: i64 = 257;
    pub const MPROTECT: i64 = 10; pub const MMAP: i64 = 9; pub const UNAME: i64 = 63; pub const MUNMAP: i64 = 11; pub const MREMAP: i64 = 25;
    pub const UNSHARE: i64 = 272; pub const SETGROUPS: i64 = 116; pub const SETRESGID: i64 = 119; pub const SETRESUID: i64 = 117;
    pub const CLOCK_GETTIME: i64 = 228; pub const CLONE: i64 = 56;
    pub const MSGGET: i64 = 68; pub const MSGSND: i64 = 69; pub const MSGRCV: i64 = 70; pub const MSGCTL: i64 = 71;
    pub const SEMGET: i64 = 64; pub const SEMOP: i64 = 65; pub const SEMCTL: i64 = 66; pub const SEMTIMEDOP: i64 = 220;
    pub const SHMGET: i64 = 29; pub const SHMAT: i64 = 30; pub const SHMCTL: i64 = 31; pub const SHMDT: i64 = 67;
}
#[cfg(target_arch = "aarch64")]
pub mod nr {
    pub const READ: i64 = 63; pub const WRITE: i64 = 64; pub const CLOSE: i64 = 57; pub const OPENAT: i64 = 56;
    pub const MPROTECT: i64 = 226; pub const MMAP: i64 = 222; pub const UNAME: i64 = 160; pub const MUNMAP: i64 = 215; pub const MREMAP: i64 = 216;
    pub const UNSHARE: i64 = 97; pub const SETGROUPS: i64 = 159; pub const SETRESGID: i64 = 149; pub const SETRESUID: i64 = 147;
    pub const CLOCK_GETTIME: i64 = 113; pub const CLONE: i64 = 220;
    pub const MSGGET: i64 = 186; pub const MSGSND: i64 = 189; pub const MSGRCV: i64 = 188; pub const MSGCTL: i64 = 187;
    pub const SEMGET: i64 = 190; pub const SEMOP: i64 = 193; pub const SEMCTL: i64 = 191; pub const SEMTIMEDOP: i64 = 192;
    pub const SHMGET: i64 = 194; pub const SHMAT: i64 = 196; pub const SHMCTL: i64 = 195; pub const SHMDT: i64 = 197;
}

pub const IPC_CREAT: i64 = 0o1000; pub const IPC_EXCL: i64 = 0o2000;
pub const IPC_RMID: i64 = 0; pub const IPC_SET: i64 = 1; pub const IPC_STAT: i64 = 2; pub const IPC_INFO: i64 = 3;
pub const EPERM: i64 = -1; pub const ENOENT: i64 = -2; pub const EACCES: i64 = -13; pub const EFAULT: i64 = -14;
pub const EEXIST: i64 = -17; pub const EINVAL: i64 = -22; pub const ENOSPC: i64 = -28;

/// Longest time any one process of the test may take.
pub const LIMIT: u32 = 60;

static mut FAILS: i32 = 0;

pub unsafe fn sc(n: i64, a: [i64; 6]) -> i64 { rt::raw_syscall(n, a) }
pub unsafe fn puts(s: &[u8]) { sc(nr::WRITE, [1, s.as_ptr() as i64, s.len() as i64, 0, 0, 0]); }
unsafe fn putn(v: i64) { let mut b = [0u8; 21]; let n = num(v, &mut b); puts(&b[..n]); }
/// `v` in decimal at the start of `out`: its length.
pub fn num(v: i64, out: &mut [u8]) -> usize {
    let (mut d, mut i, mut u) = ([0u8; 20], 20, v.unsigned_abs());
    loop { i -= 1; d[i] = b'0' + (u % 10) as u8; u /= 10; if u == 0 { break; } }
    let s = (v < 0) as usize;
    if s == 1 { out[0] = b'-'; }
    out[s..s + 20 - i].copy_from_slice(&d[i..]);
    s + 20 - i
}
pub unsafe fn check(what: &str, got: i64, want: i64) -> bool {
    let ok = got == want;
    puts(if ok { b"[PASS] " } else { b"[FAIL] " });
    puts(what.as_bytes());
    if !ok { puts(b" got="); putn(got); puts(b" want="); putn(want); FAILS += 1; }
    puts(b"\n");
    ok
}
pub unsafe fn truth(what: &str, cond: bool) { check(what, cond as i64, 1); }
pub unsafe fn skip(what: &str) { puts(b"[SKIP] "); puts(what.as_bytes()); puts(b" (needs root)\n"); }

/// A key of this process: two runs at a time do not meet.
pub unsafe fn key(n: i64) -> i64 { 0x4c00_0000 | n << 20 | getpid() as i64 & 0xf_ffff }

pub fn u32_at(b: &[u8], at: usize) -> i64 { u32::from_ne_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]) as i64 }
pub fn u64_at(b: &[u8], at: usize) -> i64 { u32_at(b, at) | u32_at(b, at + 4) << 32 }

/// Run `f` in a child; its return value is the exit status.
pub unsafe fn child(f: impl FnOnce() -> i32) -> i32 {
    let p = fork();
    if p == 0 { alarm(LIMIT); let r = f(); _exit(r); }
    p
}
/// Exit status of `pid`, or minus the signal that ended it.
pub unsafe fn status(pid: i32) -> i64 {
    let mut st = 0;
    if waitpid(pid, &mut st, 0) != pid { return -1000; }
    if st & 0x7f != 0 { -(st as i64 & 0x7f) } else { st as i64 >> 8 & 0xff }
}
pub unsafe fn in_child(f: impl FnOnce() -> i32) -> i64 { let p = child(f); status(p) }

pub unsafe fn nap() { usleep(1000); }
/// Wait for a state of another process; the alarm ends the test if it never comes.
pub unsafe fn until(f: impl Fn() -> bool) { while !f() { nap(); } }
pub unsafe fn now_ms() -> i64 { let mut t = [0i64; 2]; sc(nr::CLOCK_GETTIME, [1, t.as_mut_ptr() as i64, 0, 0, 0, 0]); t[0] * 1000 + t[1] / 1_000_000 }

/// One byte through a pipe says "I am there" or "go on".
pub struct Gate { r: i32, w: i32 }
impl Gate {
    pub unsafe fn new() -> Gate { let mut f = [-1i32; 2]; pipe(f.as_mut_ptr()); Gate { r: f[0], w: f[1] } }
    pub unsafe fn open(&self) { sc(nr::WRITE, [self.w as i64, b"x".as_ptr() as i64, 1, 0, 0, 0]); }
    pub unsafe fn pass(&self) { let mut b = [0u8; 1]; sc(nr::READ, [self.r as i64, b.as_mut_ptr() as i64, 1, 0, 0, 0]); }
    pub unsafe fn close(&self) { sc(nr::CLOSE, [self.r as i64, 0, 0, 0, 0, 0]); sc(nr::CLOSE, [self.w as i64, 0, 0, 0, 0, 0]); }
}

pub unsafe fn become_user(uid: i64) -> bool {
    sc(nr::SETGROUPS, [0; 6]) == 0 && sc(nr::SETRESGID, [uid, uid, uid, 0, 0, 0]) == 0 && sc(nr::SETRESUID, [uid, uid, uid, 0, 0, 0]) == 0
}
/// Is this LeandrOS? For the few limits that Linux does not have.
pub unsafe fn leandros() -> bool { let mut b = [0u8; 390]; sc(nr::UNAME, [b.as_mut_ptr() as i64, 0, 0, 0, 0, 0]); b.starts_with(b"Leandros") }
/// `len` bytes of memory nobody has touched yet.
pub unsafe fn fresh(len: i64) -> i64 { sc(nr::MMAP, [0, len, 3, 0x22, -1, 0]) }
pub unsafe fn new_ipc_namespace() -> bool { sc(nr::UNSHARE, [0x0800_0000, 0, 0, 0, 0, 0]) == 0 }

/// The start of the file `path` (ends with a zero byte) in `buf`: bytes read or an error.
pub unsafe fn read_file(path: &[u8], buf: &mut [u8]) -> i64 {
    let f = sc(nr::OPENAT, [-100, path.as_ptr() as i64, 0, 0, 0, 0]);
    if f < 0 { return f; }
    let mut n = 0;
    while n < buf.len() {
        let r = sc(nr::READ, [f, buf.as_mut_ptr().add(n) as i64, (buf.len() - n) as i64, 0, 0, 0]);
        if r <= 0 { break; }
        n += r as usize;
    }
    sc(nr::CLOSE, [f, 0, 0, 0, 0, 0]);
    n as i64
}
pub unsafe fn write_file(path: &[u8], text: &[u8]) -> i64 {
    let f = sc(nr::OPENAT, [-100, path.as_ptr() as i64, 1, 0, 0, 0]);
    if f < 0 { return f; }
    let r = sc(nr::WRITE, [f, text.as_ptr() as i64, text.len() as i64, 0, 0, 0]);
    sc(nr::CLOSE, [f, 0, 0, 0, 0, 0]);
    r
}
/// Field `field` of the line of a /proc/sysvipc file whose second field is `id`; None: no such line.
pub unsafe fn proc_field(path: &[u8], id: i64, field: usize) -> Option<i64> {
    static mut BUF: [u8; 1 << 18] = [0; 1 << 18];
    let buf = &mut *core::ptr::addr_of_mut!(BUF);
    let n = read_file(path, buf);
    if n <= 0 { return None; }
    let number = |t: &[u8]| {
        let (neg, d) = match t.strip_prefix(b"-") { Some(d) => (true, d), None => (false, t) };
        let v = d.iter().fold(0i64, |v, &c| v.wrapping_mul(10).wrapping_add(c as i64 - 48));
        if neg { -v } else { v }
    };
    for line in buf[..n as usize].split(|&c| c == b'\n').skip(1) {
        let f = |i: usize| line.split(|&c| c == b' ').filter(|t| !t.is_empty()).nth(i);
        if f(1).map(number) == Some(id) { return f(field).map(number); }
    }
    None
}
pub fn contains(text: &[u8], what: &[u8]) -> bool { text.windows(what.len()).any(|w| w == what) }

pub unsafe fn arg<'a>(argv: *const *const u8, i: usize) -> &'a [u8] {
    let (p, mut n) = (*argv.add(i), 0);
    while *p.add(n) != 0 { n += 1; }
    core::slice::from_raw_parts(p, n)
}
pub fn parse(t: &[u8]) -> i32 { t.iter().fold(0, |v, &c| v * 10 + (c - b'0') as i32) }

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *const *const u8) -> i32 {
    alarm(LIMIT);
    let part: &[u8] = if argc > 1 { arg(argv, 1) } else { b"" };
    if part == b"after-exec" { return shm::after_exec(parse(arg(argv, 2)), parse(arg(argv, 3))); }
    if part == b"sem-after-exec" { return sem::after_exec(parse(arg(argv, 2)) as i64); }
    if part.is_empty() || part == b"shm" { shm::run(); }
    if part.is_empty() || part == b"sem" { sem::run(); }
    if part.is_empty() || part == b"msg" { msg::run(); }
    puts(b"--- sysvtest done: "); putn(FAILS as i64); puts(b" failed ---\n");
    FAILS
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! { unsafe { exit(134); } }
