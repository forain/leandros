//! `oomtest shares offsets|pipes|ptys|ports|epoll|locks|socks|tmpfs`: tables that all users have in common. One user takes its share and is
//! refused with the right errno; another user and root still get a place; when the first one's processes are killed (or its files
//! removed) it can take places again. `offsets`: thousands of open tmpfs files, and each still shares its offset with its dup.
//! Run as root.

use std::ffi::{c_char, CString};

extern "C" {
    fn open(path: *const c_char, flags: i32, mode: u32) -> i32;
    fn close(fd: i32) -> i32;
    fn dup(fd: i32) -> i32;
    fn read(fd: i32, buf: *mut u8, n: usize) -> isize;
    fn write(fd: i32, buf: *const u8, n: usize) -> isize;
    fn lseek(fd: i32, off: i64, wh: i32) -> i64;
    fn pipe(fds: *mut i32) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn socket(d: i32, t: i32, p: i32) -> i32;
    fn bind(fd: i32, addr: *const u8, len: u32) -> i32;
    fn fork() -> i32;
    fn waitpid(pid: i32, st: *mut i32, fl: i32) -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
    fn pause() -> i32;
    fn setgid(g: u32) -> i32;
    fn setuid(u: u32) -> i32;
    fn setgroups(n: usize, l: *const u32) -> i32;
    fn setrlimit(r: i32, l: *const [u64; 2]) -> i32;
    fn _exit(c: i32) -> !;
    fn __errno_location() -> *mut i32;
}
fn err() -> i32 { unsafe { *__errno_location() } }
fn c(s: &str) -> CString { CString::new(s).unwrap() }

const A: u32 = 30001;
const B: u32 = 30002;
const ENOMEM: i32 = 12;
const ENFILE: i32 = 23;
const ENOSPC: i32 = 28;
const ENOLCK: i32 = 37;

/// Takes place number `n` and keeps it; the error otherwise.
type Take = fn(u32) -> Result<(), i32>;

fn become_user(uid: u32) {
    if uid != 0 && unsafe { setgroups(0, std::ptr::null()) != 0 || setgid(uid) != 0 || setuid(uid) != 0 } { unsafe { _exit(99) } }
}

/// Child processes of `uid`, each with up to `each` places, until one is refused: (places, errno, processes).
fn fill(uid: u32, take: Take, each: u32, most: u32) -> Result<(u32, i32, Vec<i32>), String> {
    let (mut n, mut kids) = (0, Vec::new());
    while n < most {
        let mut p = [0i32; 2];
        if unsafe { pipe(p.as_mut_ptr()) } != 0 { return Err(format!("pipe: errno {}", err())); }
        let pid = unsafe { fork() };
        if pid == 0 {
            become_user(uid);
            let (mut got, mut e) = (0u32, 0);
            while got < each { match take(n + got) { Ok(()) => got += 1, Err(x) => { e = x; break } } }
            let m = [got, e as u32];
            unsafe { write(p[1], m.as_ptr().cast(), 8); loop { pause(); } }
        }
        if pid < 0 { return Err(format!("fork: errno {}", err())); }
        kids.push(pid);
        let mut m = [0u32; 2];
        let r = unsafe { close(p[1]); let r = read(p[0], m.as_mut_ptr().cast(), 8); close(p[0]); r };
        if r != 8 { end(&kids); return Err(format!("a child of user {uid} ended after {n} places")); }
        n += m[0];
        if m[1] != 0 { return Ok((n, m[1] as i32, kids)); }
    }
    Ok((n, 0, kids))
}

fn end(kids: &[i32]) {
    for &k in kids { unsafe { kill(k, 9); waitpid(k, std::ptr::null_mut(), 0); } }
}

/// One place for `uid`, given back at once. 0 or the errno.
fn one(uid: u32, take: Take, n: u32) -> i32 {
    let pid = unsafe { fork() };
    if pid == 0 {
        become_user(uid);
        unsafe { _exit(match take(n) { Ok(()) => 0, Err(e) => e }) }
    }
    let mut st = 0;
    unsafe { waitpid(pid, &mut st, 0); }
    if st & 0x7f == 0 { st >> 8 & 0xff } else { -(st & 0x7f) }
}

/// A process takes a write lock as root and becomes user A, whose share is full: asking for a read lock instead is refused, and
/// the write lock stays.
fn convert_lock() -> Result<(), String> {
    const AT: u32 = 2_000_000;
    let (mut p, mut q) = ([0i32; 2], [0i32; 2]);
    if unsafe { pipe(p.as_mut_ptr()) != 0 || pipe(q.as_mut_ptr()) != 0 } { return Err(format!("pipe: errno {}", err())); }
    let pid = unsafe { fork() };
    if pid == 0 {
        let first = take_lock(AT);
        become_user(A);
        let l = Flock { ty: 0, whence: 0, start: AT as i64 * 2, len: 1, pid: 0 };
        let fd = unsafe { open(c(LOCKED).as_ptr(), 2, 0) };
        let e = if first.is_err() || fd < 0 { -1 } else if unsafe { fcntl(fd, 6, &l as *const Flock) } == 0 { 0 } else { err() };
        unsafe { write(p[1], e.to_ne_bytes().as_ptr(), 4); let mut b = 0u8; close(q[1]); read(q[0], &mut b, 1); _exit(0) }
    }
    let mut e = [0u8; 4];
    unsafe { close(p[1]); close(q[0]); read(p[0], e.as_mut_ptr(), 4); }
    // The type of the lock somebody else has there (2 = none).
    let mut l = Flock { ty: 1, whence: 0, start: AT as i64 * 2, len: 1, pid: 0 };
    let fd = unsafe { open(c(LOCKED).as_ptr(), 2, 0) };
    let r = unsafe { fcntl(fd, 5, &mut l as *mut Flock) };
    unsafe { close(fd); close(q[1]); close(p[0]); waitpid(pid, std::ptr::null_mut(), 0); }
    let e = i32::from_ne_bytes(e);
    if (r, e, l.ty) == (0, ENOLCK, 1) { Ok(()) } else { Err(format!("a lock converted beyond the share: errno {e}, then the lock has type {}", l.ty)) }
}

/// A memfd and a file of /proc, for a user who can't have more files in /tmp.
fn nameless() -> Result<(), String> {
    fn take(_: u32) -> Result<(), i32> {
        extern "C" { fn memfd_create(n: *const c_char, fl: u32) -> i32; }
        for _ in 0..500 {
            if unsafe { memfd_create(c"shares".as_ptr(), 0) } < 0 || unsafe { open(c"/proc/self/mounts".as_ptr(), 0, 0) } < 0 { return Err(err()); }
        }
        Ok(())
    }
    match one(A, take, 0) { 0 => Ok(()), e => Err(format!("user {A} with a full share gets no memfd or /proc file: errno {e}")) }
}

/// `limit`: what the share must be. `full` is run while user A has all of it. `clean` removes what outlives the processes.
fn share(take: Take, each: u32, limit: std::ops::RangeInclusive<u32>, errno: i32, full: fn() -> Result<(), String>, clean: fn()) -> Result<String, String> {
    let r = (|| {
        let (n, e, kids) = fill(A, take, each, *limit.end() + 1)?;
        let others = (one(B, take, 1_000_001), one(0, take, 1_000_002));
        let more = full();
        end(&kids);
        clean();
        if e != errno || !limit.contains(&n) { return Err(format!("user {A} got {n} places, then errno {e}; want {limit:?}, errno {errno}")); }
        if others != (0, 0) { return Err(format!("meanwhile user {B} got errno {}, root errno {}", others.0, others.1)); }
        more?;
        // Every place came back: the same number fits again.
        let (m, e, kids) = fill(A, take, each, *limit.end() + 1)?;
        end(&kids);
        clean();
        if m != n || e != errno { return Err(format!("the second time user {A} got {m} places, not {n} (errno {e})")); }
        Ok(format!("{n} places for one user, twice; another user and root get theirs"))
    })();
    clean();
    r
}

fn none() -> Result<(), String> { Ok(()) }

fn take_pipe(_: u32) -> Result<(), i32> { if unsafe { pipe([0i32; 2].as_mut_ptr()) } == 0 { Ok(()) } else { Err(err()) } }
fn take_pty(_: u32) -> Result<(), i32> { if unsafe { open(c"/dev/ptmx".as_ptr(), 2 | 0o400, 0) } >= 0 { Ok(()) } else { Err(err()) } }

const LOCKED: &str = "/tmp/shares.lock";
#[repr(C)]
struct Flock { ty: i16, whence: i16, start: i64, len: i64, pid: i32 }
/// One byte each, with gaps, so that no two records can be merged.
fn take_lock(n: u32) -> Result<(), i32> {
    static FD: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
    let fd = *FD.get_or_init(|| unsafe { open(c(LOCKED).as_ptr(), 2, 0) });
    let l = Flock { ty: 1, whence: 0, start: n as i64 * 2, len: 1, pid: 0 };
    if fd >= 0 && unsafe { fcntl(fd, 6, &l as *const Flock) } == 0 { Ok(()) } else { Err(err()) }
}

const SOCKS: &str = "/home/shares.d";
fn take_sock(n: u32) -> Result<(), i32> {
    let path = format!("{SOCKS}/{n}");
    let mut a = [0u8; 110];
    a[0] = 1; // AF_UNIX
    a[2..2 + path.len()].copy_from_slice(path.as_bytes());
    let fd = unsafe { socket(1, 1, 0) };
    if fd < 0 { return Err(err()); }
    let r = if unsafe { bind(fd, a.as_ptr(), 110) } == 0 { Ok(()) } else { Err(err()) };
    unsafe { close(fd); }
    // A refused bind leaves no node.
    if r == Err(ENOSPC) && std::path::Path::new(&path).symlink_metadata().is_ok() { return Err(120); }
    r
}

const FILES: &str = "/tmp/shares.d";
fn take_file(n: u32) -> Result<(), i32> {
    let fd = unsafe { open(c(&format!("{FILES}/{n}")).as_ptr(), 0o101, 0o600) };
    if fd < 0 { return Err(err()); }
    unsafe { close(fd); }
    Ok(())
}

/// LeandrOS's own call: an IPC port, closed with the thread that made it.
fn take_port(_: u32) -> Result<(), i32> {
    extern "C" { fn syscall(n: i64, ...) -> i64; }
    if unsafe { syscall(514) } > 0 { Ok(()) } else { Err(err()) }
}

const WATCHES: &str = "/proc/sys/fs/epoll/max_user_watches";
/// Registers another eventfd with this process's epoll instance.
fn take_watch(n: u32) -> Result<(), i32> {
    extern "C" {
        fn epoll_create1(flags: i32) -> i32;
        fn epoll_ctl(ep: i32, op: i32, fd: i32, ev: *mut u8) -> i32;
        fn eventfd(v: u32, flags: i32) -> i32;
    }
    static EP: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
    let ep = *EP.get_or_init(|| unsafe { epoll_create1(0) });
    let ctl = |op, fd| {
        let mut ev = [0u32; 4];
        if unsafe { epoll_ctl(ep, op, fd, ev.as_mut_ptr().cast()) } == 0 { Ok(()) } else { Err(err()) }
    };
    let add = || { let fd = unsafe { eventfd(0, 0) }; if fd < 0 { Err(err()) } else { ctl(1, fd).map(|_| fd) } };
    let fd = add()?;
    // The place of one that is removed, or whose file is closed, is used again.
    match n % 10 {
        0 => { ctl(2, fd)?; ctl(1, fd) }
        1 => { unsafe { close(fd); } add().map(|_| ()) }
        _ => Ok(()),
    }
}
fn watches() -> Result<String, String> {
    let old = std::fs::read_to_string(WATCHES).map_err(|e| format!("{WATCHES}: {e}"))?;
    std::fs::write(WATCHES, "3000").map_err(|e| format!("{WATCHES}: {e}"))?;
    let r = share(take_watch, 1000, 3000..=3000, ENOSPC, none, || ());
    std::fs::write(WATCHES, old.trim()).map_err(|e| format!("{WATCHES}: {e}"))?;
    r
}

fn open_dir(d: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::remove_dir_all(d);
    std::fs::create_dir(d).and_then(|_| std::fs::set_permissions(d, PermissionsExt::from_mode(0o777))).map_err(|e| format!("{d}: {e}"))
}
fn empty(d: &str) {
    let names: Vec<_> = std::fs::read_dir(d).map(|l| l.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    for p in names { let _ = std::fs::remove_file(p); }
}

fn offsets() -> Result<String, String> {
    const N: usize = 5000;
    let f = c("/tmp/shares.off");
    let mut v = Vec::new();
    let r = (|| {
        for i in 0..N {
            let a = unsafe { open(f.as_ptr(), 0o102, 0o600) };
            if a < 0 { return Err(format!("open {i}: errno {}", err())); }
            v.push(a);
            let b = unsafe { dup(a) };
            if b < 0 { return Err(format!("dup {i}: errno {}", err())); }
            v.push(b);
        }
        for (i, p) in v.chunks(2).enumerate() {
            let at = i as i64 % 100;
            if unsafe { lseek(p[0], at, 0) != at || write(p[0], b"x".as_ptr(), 1) != 1 } { return Err(format!("file {i}: errno {}", err())); }
        }
        for (i, p) in v.chunks(2).enumerate() {
            let at = unsafe { lseek(p[1], 0, 1) };
            if at != i as i64 % 100 + 1 { return Err(format!("the copy of file {i} is at {at}, not at {}", i % 100 + 1)); }
        }
        Ok(format!("{N} open files, each at the same offset as its copy"))
    })();
    for fd in v { unsafe { close(fd); } }
    let _ = std::fs::remove_file("/tmp/shares.off");
    r
}

pub fn run(what: &str) -> i32 {
    unsafe { setrlimit(7, &[16384, 16384]); } // RLIMIT_NOFILE
    let r = match what {
        "offsets" => offsets(),
        // An eighth of RAM in buffers of 16 KiB, at most a quarter of the table.
        "pipes" => share(take_pipe, 4000, 1024..=32768, ENFILE, none, || ()),
        "ptys" => share(take_pty, 400, 1024..=1024, ENOSPC, none, || ()),
        "ports" => share(take_port, 300, 1024..=1024, ENOMEM, none, || ()),
        "epoll" => watches(),
        "locks" => std::fs::write(LOCKED, b"").map_err(|e| e.to_string())
            .and_then(|_| { use std::os::unix::fs::PermissionsExt; std::fs::set_permissions(LOCKED, PermissionsExt::from_mode(0o666)).map_err(|e| e.to_string()) })
            .and_then(|_| share(take_lock, 6000, 16384..=16384, ENOLCK, convert_lock, || ())),
        "socks" => open_dir(SOCKS).and_then(|_| share(take_sock, 5000, 4096..=4096, ENOSPC, none, || empty(SOCKS))),
        "tmpfs" => open_dir(FILES).and_then(|_| share(take_file, 25000, 20480..=20480, ENOSPC, nameless, || empty(FILES))),
        _ => Err("offsets, pipes, ptys, ports, epoll, locks, socks or tmpfs".into()),
    };
    for d in [SOCKS, FILES] { let _ = std::fs::remove_dir_all(d); }
    let _ = std::fs::remove_file(LOCKED);
    match r { Ok(m) => { println!("shares {what}: PASS {m}"); 0 } Err(m) => { println!("shares {what}: FAIL {m}"); 1 } }
}
