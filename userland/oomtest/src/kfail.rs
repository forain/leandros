//! `oomtest kfail`: kernel-heap allocation failure injection over a syscall corpus (lane kfailinj).
//!
//! Boot knob `kmem.failinj=1` creates `/proc/sys/vm/kfail` (mm/src/kfail.rs). Each corpus case runs in a
//! forked attempt process that arms the knob for its own tgid, performs the syscalls with raw libc calls only
//! (no kernel-visible allocation of its own between arm and disarm), disarms, and reports `rc lastleft` over a
//! pipe. Sweeps: `nth N` for N = 1.. until the case no longer reaches the N-th allocation, and `size S` for
//! S in {4096, 65536}. A result is acceptable when the call succeeded (or returned a short count) or failed
//! with ENOMEM/ENOBUFS/EAGAIN/EMFILE; the same errno as the unarmed baseline is acceptable too. Anything else
//! (other errno, a signal, a hang) is a MISBEHAVE line; a kernel panic ends the boot, and the last
//! `KFAIL-ARM <case> <N>` line names the attempt. Known panicking attempts (the crash list, the board "kfail
//! sites") are skipped so the suite stays green and regresses only on new ones; the boot cmdline knobs
//! `kfail.skip=case:N,case:sS`, `kfail.only=case[,case]`, `kfail.max=K`, `kfail.size=1` (size mode, opt-in) and `kfail.noknown=1` (discovery: no skips, no cap) apply.
//! With `kalloc.kill=1` a site without an error path ends the attempt process instead of the boot (where that is safe): one
//! boot then lists all of them (`KFAIL-KILLED <case> <N>`; the kernel log has the call path of each). An allocation made under a lock,
//! where nobody can be ended, is not failed but listed (`KFAIL-LOCKED <case> <N>`, call path in the kernel log at `[kfail] under a lock`).
//! That says only where such allocations are: one whose caller copes with a refusal is among them.
//!
//! `oomtest kfail-locked` tells the two apart: each case runs once with every allocation under a spin lock refused (`locked 1`). A place
//! that does not cope stops the boot; its call path is in the panic report.

use std::ffi::{c_char, c_void, CStr};
use std::time::{Duration, Instant};

extern "C" {
    fn fork() -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn pipe(fds: *mut i32) -> i32;
    fn pipe2(fds: *mut i32, flags: i32) -> i32;
    fn read(fd: i32, buf: *mut u8, n: usize) -> isize;
    fn write(fd: i32, buf: *const u8, n: usize) -> isize;
    fn pread(fd: i32, buf: *mut u8, n: usize, off: i64) -> isize;
    fn close(fd: i32) -> i32;
    fn _exit(code: i32) -> !;
    fn kill(pid: i32, sig: i32) -> i32;
    fn open(path: *const c_char, flags: i32, mode: u32) -> i32;
    fn unlink(path: *const c_char) -> i32;
    fn mkdir(p: *const c_char, m: u32) -> i32;
    fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
    fn munmap(addr: *mut u8, len: usize) -> i32;
    fn stat(path: *const c_char, buf: *mut u8) -> i32;
    fn syscall(n: i64, ...) -> i64;
    fn setxattr(p: *const c_char, n: *const c_char, v: *const u8, len: usize, fl: i32) -> i32;
    fn getxattr(p: *const c_char, n: *const c_char, v: *mut u8, len: usize) -> isize;
    fn listxattr(p: *const c_char, v: *mut u8, len: usize) -> isize;
    fn inotify_init1(fl: i32) -> i32;
    fn inotify_add_watch(fd: i32, p: *const c_char, m: u32) -> i32;
    fn inotify_rm_watch(fd: i32, wd: i32) -> i32;
    fn rename(a: *const c_char, b: *const c_char) -> i32;
    fn link(a: *const c_char, b: *const c_char) -> i32;
    fn mount(s: *const c_char, t: *const c_char, f: *const c_char, fl: u64, d: *const c_void) -> i32;
    fn umount2(t: *const c_char, fl: i32) -> i32;
    fn fanotify_init(fl: u32, ev: u32) -> i32;
    fn fanotify_mark(fd: i32, fl: u32, m: u64, dir: i32, p: *const c_char) -> i32;
    fn epoll_create1(fl: i32) -> i32;
    fn epoll_ctl(ep: i32, op: i32, fd: i32, ev: *mut u8) -> i32;
    fn epoll_wait(ep: i32, ev: *mut u8, max: i32, to: i32) -> i32;
    fn socket(d: i32, t: i32, p: i32) -> i32;
    fn socketpair(d: i32, t: i32, p: i32, sv: *mut i32) -> i32;
    fn bind(fd: i32, a: *const u8, l: u32) -> i32;
    fn sendto(fd: i32, b: *const u8, l: usize, fl: i32, a: *const u8, al: u32) -> isize;
    fn recvfrom(fd: i32, b: *mut u8, l: usize, fl: i32, a: *mut u8, al: *mut u32) -> isize;
    fn sendmsg(fd: i32, m: *const Msg, fl: i32) -> isize;
    fn recvmsg(fd: i32, m: *mut Msg, fl: i32) -> isize;
    fn execve(p: *const c_char, argv: *const *const c_char, envp: *const *const c_char) -> i32;
    fn usleep(us: u32) -> i32;
    fn __errno_location() -> *mut i32;
    fn memfd_create(name: *const c_char, fl: u32) -> i32;
    fn ftruncate(fd: i32, len: i64) -> i32;
    fn lseek(fd: i32, off: i64, wh: i32) -> i64;
}

#[repr(C)] struct Iov { base: *mut u8, len: usize }
#[repr(C)] struct Msg { name: *mut u8, namelen: u32, _p0: u32, iov: *mut Iov, iovlen: i32, _p1: i32, ctl: *mut u8, ctllen: u32, _p2: u32, flags: i32, _p3: i32 }

#[cfg(target_arch = "x86_64")] const SYS_GETDENTS64: i64 = 217;
#[cfg(target_arch = "aarch64")] const SYS_GETDENTS64: i64 = 61;

const KNOB: &CStr = c"/proc/sys/vm/kfail";
const DIR: &CStr = c"/tmp/kfail";
const FILE: &CStr = c"/tmp/kfail/f";
const NEWF: &CStr = c"/tmp/kfail/n";
const ENOMEM: i32 = 12;
const EAGAIN: i32 = 11;
const EMFILE: i32 = 24;
const ENOBUFS: i32 = 105;
const HANG_SECS: u64 = 40;

/// Known panicking attempts (the crash list), per arch: `case:N` or `case:sS`. Recorded by the kfailinj lane;
/// each is a board "kfail" item and leaves this list when its site is fixed.
const KNOWN: &[&str] = &[
    "open:3", "open:4", "creat:4", "creat:5", "stat:3", "stat:4", "getdents:3", "getdents:4", "xattr:5", "xattr:6",
    "epoll:3", "epoll:4", "unixmsg:3", "unixmsg:4", "udp:2", "udp:3", "tcpsock:2", "tcpsock:3", "pipe:2", "pipe:3",
    "mmap:4", "mmap:5", "memfd:2", "memfd:3", "rw:4", "rw:5", "proc:3", "proc:4", "exec:3", "exec:4",
    // Swept to the end: every site of these three, those under a lock included. Mostly the path of the call.
    "unlinkmapped:4", "unlinkmapped:5", "unlinkmapped:6", "unlinkmapped:7", "unlinkmapped:8", "unlinkmapped:9", "unlinkmapped:10",
    "unlinkmapped:15", "unlinkmapped:16", "unlinkmapped:18", "unlinkmapped:19", "unlinkmapped:20", "unlinkmapped:21", "unlinkmapped:22",
    "unlinkmapped:23", "unlinkmapped:24", "unlinkmapped:25", "unlinkmapped:26", "unlinkmapped:27", "unlinkmapped:28", "unlinkmapped:29", "unlinkmapped:31",
    "inotify:6", "inotify:7", "inotify:8", "inotify:9", "inotify:17", "inotify:18", "inotify:19", "inotify:20", "inotify:27", "inotify:28", "inotify:29",
    "inotify:30", "inotify:31", "inotify:32", "inotify:33", "inotify:34", "inotify:35", "inotify:36", "inotify:37", "inotify:38",
    "fanotify:7", "fanotify:8", "fanotify:9", "fanotify:10", "fanotify:19", "fanotify:20", "fanotify:21", "fanotify:22", "fanotify:27", "fanotify:28",
    "fanotify:29", "fanotify:30", "fanotify:32", "fanotify:38", "fanotify:39", "fanotify:40", "fanotify:41",
];

/// Known wrong errnos (not panics): the attempt runs, and exactly this rc (or an acceptable one, once fixed) passes.
const KNOWN_RC: &[(&str, i64)] = &[("pipe:1", -23), ("epoll:1", -23), ("epoll:2", -28)];

/// Highest `nth` swept per case by default: the sweeps found the first panics at these depths (the crash list stops
/// there; deeper N is unexplored, and nearly every deeper allocation is infallible too). `kfail.max=` overrides.
const CAP: &[(&str, usize)] = &[
    ("open", 4), ("creat", 5), ("stat", 4), ("getdents", 4), ("xattr", 6), ("epoll", 4), ("unixmsg", 4), ("udp", 3),
    ("tcpsock", 3), ("pipe", 3), ("mmap", 5), ("memfd", 3), ("fork", 24), ("rw", 5), ("proc", 4), ("exec", 4),
];

fn errno() -> i32 { unsafe { *__errno_location() } }
fn rc_of(r: i64) -> i64 { if r < 0 { -(errno() as i64) } else { r } }

type Action = fn() -> i64;

/// First failing step wins (as -errno); success is the last step's value.
macro_rules! step { ($e:expr) => {{ let r = $e as i64; if r < 0 { return -(errno() as i64); } r }}; }

fn a_open() -> i64 { let fd = step!(unsafe { open(FILE.as_ptr(), 0, 0) }); unsafe { close(fd as i32); } 0 }
fn a_creat() -> i64 {
    let fd = step!(unsafe { open(NEWF.as_ptr(), 0o102 | 0o1000, 0o600) });
    unsafe { close(fd as i32); unlink(NEWF.as_ptr()); }
    0
}
fn a_stat() -> i64 { let mut b = [0u8; 256]; step!(unsafe { stat(FILE.as_ptr(), b.as_mut_ptr()) }); step!(unsafe { stat(DIR.as_ptr(), b.as_mut_ptr()) }); 0 }
fn a_getdents() -> i64 {
    let fd = step!(unsafe { open(DIR.as_ptr(), 0o200000, 0) }) as i32;
    let mut b = [0u8; 1024];
    let r = unsafe { syscall(SYS_GETDENTS64, fd as i64, b.as_mut_ptr(), b.len()) };
    let r = rc_of(r);
    unsafe { close(fd); }
    r.min(0)
}
fn a_xattr() -> i64 {
    let mut b = [0u8; 128];
    step!(unsafe { setxattr(FILE.as_ptr(), c"user.kf".as_ptr(), b"v".as_ptr(), 1, 0) });
    step!(unsafe { getxattr(FILE.as_ptr(), c"user.kf".as_ptr(), b.as_mut_ptr(), b.len()) });
    step!(unsafe { listxattr(FILE.as_ptr(), b.as_mut_ptr(), b.len()) });
    0
}
fn a_epoll() -> i64 {
    let mut p = [0i32; 2];
    let ep = step!(unsafe { epoll_create1(0) }) as i32;
    let mut r = unsafe { pipe(p.as_mut_ptr()) } as i64;
    if r < 0 { r = -(errno() as i64); unsafe { close(ep); } return r; }
    let mut ev = [0u8; 16]; ev[0] = 1;
    let mut r = unsafe { epoll_ctl(ep, 1, p[0], ev.as_mut_ptr()) } as i64;
    if r < 0 { r = -(errno() as i64); } else {
        unsafe { write(p[1], b"x".as_ptr(), 1); }
        r = unsafe { epoll_wait(ep, ev.as_mut_ptr(), 1, 0) } as i64;
        if r < 0 { r = -(errno() as i64); } else { r = 0; }
    }
    unsafe { close(p[0]); close(p[1]); close(ep); }
    r
}
fn a_unixmsg() -> i64 {
    let mut sv = [0i32; 2];
    step!(unsafe { socketpair(1, 1, 0, sv.as_mut_ptr()) });
    let mut out = *b"hello unix";
    let mut inb = [0u8; 32];
    let mut oi = Iov { base: out.as_mut_ptr(), len: out.len() };
    let mut ii = Iov { base: inb.as_mut_ptr(), len: inb.len() };
    let mo = Msg { name: std::ptr::null_mut(), namelen: 0, _p0: 0, iov: &mut oi, iovlen: 1, _p1: 0, ctl: std::ptr::null_mut(), ctllen: 0, _p2: 0, flags: 0, _p3: 0 };
    let mut mi = Msg { name: std::ptr::null_mut(), namelen: 0, _p0: 0, iov: &mut ii, iovlen: 1, _p1: 0, ctl: std::ptr::null_mut(), ctllen: 0, _p2: 0, flags: 0, _p3: 0 };
    let mut r = unsafe { sendmsg(sv[0], &mo, 0) } as i64;
    if r < 0 { r = -(errno() as i64); } else {
        r = unsafe { recvmsg(sv[1], &mut mi, 0x40) } as i64; // MSG_DONTWAIT
        r = if r < 0 { -(errno() as i64) } else { 0 };
    }
    unsafe { close(sv[0]); close(sv[1]); }
    r
}
fn sa_lo(port: u16) -> [u8; 16] { let mut a = [0u8; 16]; a[0] = 2; a[2..4].copy_from_slice(&port.to_be_bytes()); a[4..8].copy_from_slice(&[127, 0, 0, 1]); a }
fn a_udp() -> i64 {
    let a = sa_lo(41999);
    let fd = step!(unsafe { socket(2, 2, 0) }) as i32;
    let mut r = unsafe { bind(fd, a.as_ptr(), 16) } as i64;
    if r < 0 { r = -(errno() as i64); } else {
        let mut b = [0u8; 64];
        r = unsafe { sendto(fd, b"kfail".as_ptr(), 5, 0, a.as_ptr(), 16) } as i64;
        if r < 0 { r = -(errno() as i64); } else {
            r = unsafe { recvfrom(fd, b.as_mut_ptr(), 64, 0x40, std::ptr::null_mut(), std::ptr::null_mut()) } as i64;
            r = if r < 0 && errno() != EAGAIN { -(errno() as i64) } else { 0 };
        }
    }
    unsafe { close(fd); }
    r
}
fn a_tcpsock() -> i64 { let fd = step!(unsafe { socket(2, 1, 0) }); unsafe { close(fd as i32); } 0 }
fn a_pipe() -> i64 {
    let mut p = [0i32; 2];
    step!(unsafe { pipe2(p.as_mut_ptr(), 0) });
    let mut b = [0u8; 128];
    let mut r = unsafe { write(p[1], b"0123456789".as_ptr(), 10) } as i64;
    if r < 0 { r = -(errno() as i64); } else {
        r = unsafe { read(p[0], b.as_mut_ptr(), 128) } as i64;
        r = if r < 0 { -(errno() as i64) } else { 0 };
    }
    unsafe { close(p[0]); close(p[1]); }
    r
}
fn a_mmap() -> i64 {
    let m = unsafe { mmap(std::ptr::null_mut(), 1 << 20, 3, 0x22, -1, 0) };
    if m as isize == -1 { return -(errno() as i64); }
    unsafe { *m = 1; *m.add(4096) = 2; munmap(m, 1 << 20); }
    let fd = step!(unsafe { open(FILE.as_ptr(), 2, 0) }) as i32;
    let f = unsafe { mmap(std::ptr::null_mut(), 8192, 3, 1, fd, 0) };
    let r = if f as isize == -1 { -(errno() as i64) } else { unsafe { *f = 5; munmap(f, 8192); } 0 };
    unsafe { close(fd); }
    r
}
fn a_memfd() -> i64 {
    let fd = step!(unsafe { memfd_create(c"kf".as_ptr(), 0) }) as i32;
    let mut r = unsafe { ftruncate(fd, 1 << 20) } as i64;
    if r < 0 { r = -(errno() as i64); } else {
        let m = unsafe { mmap(std::ptr::null_mut(), 1 << 20, 3, 1, fd, 0) };
        r = if m as isize == -1 { -(errno() as i64) } else { unsafe { *m = 1; munmap(m, 1 << 20); } 0 };
    }
    unsafe { close(fd); }
    r
}
/// A file of tmpfs that is mapped, loses its name and its descriptor, and is read through the mapping after that.
fn a_unlinkmapped() -> i64 {
    let fd = step!(unsafe { open(NEWF.as_ptr(), 0o102 | 0o1000, 0o600) }) as i32;
    let mut r = rc_of(unsafe { ftruncate(fd, 8192) } as i64);
    let mut m = std::ptr::null_mut();
    if r >= 0 {
        m = unsafe { mmap(std::ptr::null_mut(), 8192, 3, 1, fd, 0) };
        r = if m as isize == -1 { -(errno() as i64) } else { 0 };
    }
    unsafe { unlink(NEWF.as_ptr()); close(fd); }
    if r < 0 { return r; }
    // The second page has its first access only now.
    let ok = unsafe { m.write_volatile(1); m.add(4096).write_volatile(2); m.read_volatile() == 1 && m.add(4096).read_volatile() == 2 };
    unsafe { munmap(m, 8192); }
    if ok { 0 } else { -1000 }
}
fn a_fork() -> i64 {
    let p = unsafe { fork() };
    if p == 0 { unsafe { _exit(0) } }
    if p < 0 { return -(errno() as i64); }
    let mut st = 0;
    unsafe { waitpid(p, &mut st, 0); }
    0
}
fn a_rw() -> i64 {
    let fd = step!(unsafe { open(NEWF.as_ptr(), 0o102 | 0o1000, 0o600) }) as i32;
    let buf = [7u8; 8192];
    let mut b2 = [0u8; 8192];
    let mut r = unsafe { write(fd, buf.as_ptr(), buf.len()) } as i64;
    if r < 0 { r = -(errno() as i64); } else {
        unsafe { lseek(fd, 0, 0); }
        r = unsafe { read(fd, b2.as_mut_ptr(), b2.len()) } as i64;
        r = if r < 0 { -(errno() as i64) } else { 0 };
    }
    unsafe { close(fd); unlink(NEWF.as_ptr()); }
    r
}
fn a_proc() -> i64 {
    let mut b = [0u8; 4096];
    for p in [c"/proc/self/status", c"/proc/self/maps", c"/proc/meminfo", c"/proc/self/stat"] {
        let fd = step!(unsafe { open(p.as_ptr(), 0, 0) }) as i32;
        let r = unsafe { read(fd, b.as_mut_ptr(), b.len()) } as i64;
        let e = errno();
        unsafe { close(fd); }
        if r < 0 { return -(e as i64); }
    }
    0
}

/// Watches, and what moves or ends them: a rename (of the file and of its directory), a new and a removed file, a link, an unmount.
fn a_inotify() -> i64 {
    let fd = step!(unsafe { inotify_init1(0o4000) }) as i32;
    let r = inotify_steps(fd);
    unsafe {
        close(fd);
        // Undo what a failed step left; all of them may fail.
        umount2(c"/tmp/kfail/m".as_ptr(), 2);
        unlink(c"/tmp/kfail/l".as_ptr());
        rename(c"/tmp/kfail/d2".as_ptr(), c"/tmp/kfail/d".as_ptr());
        rename(c"/tmp/kfail/d/w2".as_ptr(), c"/tmp/kfail/d/w".as_ptr());
    }
    r
}
fn inotify_steps(fd: i32) -> i64 {
    const ALL: u32 = 0xfff;
    let w = c"/tmp/kfail/d/w";
    step!(unsafe { inotify_add_watch(fd, c"/tmp/kfail/d".as_ptr(), ALL) });
    let wd = step!(unsafe { inotify_add_watch(fd, w.as_ptr(), ALL) }) as i32;
    let o = step!(unsafe { open(w.as_ptr(), 2, 0) }) as i32;
    let r = rc_of(unsafe { rename(w.as_ptr(), c"/tmp/kfail/d/w2".as_ptr()) } as i64);
    unsafe { write(o, b"x".as_ptr(), 1); close(o); }
    if r < 0 { return r; }
    step!(unsafe { rename(c"/tmp/kfail/d".as_ptr(), c"/tmp/kfail/d2".as_ptr()) });
    let n = step!(unsafe { open(c"/tmp/kfail/d2/new".as_ptr(), 0o102, 0o600) }) as i32;
    unsafe { close(n); }
    step!(unsafe { unlink(c"/tmp/kfail/d2/new".as_ptr()) });
    step!(unsafe { link(c"/tmp/kfail/d2/w2".as_ptr(), c"/tmp/kfail/l".as_ptr()) });
    step!(unsafe { inotify_rm_watch(fd, wd) });
    step!(unsafe { mount(c"none".as_ptr(), c"/tmp/kfail/m".as_ptr(), c"tmpfs".as_ptr(), 0, std::ptr::null()) });
    step!(unsafe { inotify_add_watch(fd, c"/tmp/kfail/m".as_ptr(), ALL) });
    step!(unsafe { umount2(c"/tmp/kfail/m".as_ptr(), 0) });
    let mut b = [0u8; 4096];
    step!(unsafe { read(fd, b.as_mut_ptr(), b.len()) });
    0
}
/// A mark on a file and one on its mount.
fn a_fanotify() -> i64 {
    let fd = step!(unsafe { fanotify_init(2, 0) }) as i32; // FAN_NONBLOCK
    let mut r = 0;
    for (add, del) in [(1u32, 2u32), (0x11, 0x12)] { // FAN_MARK_ADD, FAN_MARK_REMOVE; with FAN_MARK_MOUNT
        for fl in [add, del] { if r >= 0 { r = rc_of(unsafe { fanotify_mark(fd, fl, 0x20, -100, FILE.as_ptr()) } as i64); } }
    }
    unsafe { close(fd); }
    r.min(0)
}

/// (name, action, runs-as-exec-leaf)
const CASES: &[(&str, Action)] = &[
    ("open", a_open), ("creat", a_creat), ("stat", a_stat), ("getdents", a_getdents), ("xattr", a_xattr),
    ("epoll", a_epoll), ("unixmsg", a_unixmsg), ("udp", a_udp), ("tcpsock", a_tcpsock), ("pipe", a_pipe),
    ("mmap", a_mmap), ("memfd", a_memfd), ("unlinkmapped", a_unlinkmapped), ("fork", a_fork), ("rw", a_rw), ("proc", a_proc),
    ("inotify", a_inotify), ("fanotify", a_fanotify),
];

fn acceptable(rc: i64, base: i64) -> bool {
    if rc >= 0 { return true; }
    let e = (-rc) as i32;
    e == ENOMEM || e == ENOBUFS || e == EAGAIN || e == EMFILE || rc == base
}

/// Arm the knob. A refused write must not pass for an injection that fired (both read back `lastleft` 0).
fn arm(kfd: i32, cmd: &[u8]) { if unsafe { write(kfd, cmd.as_ptr(), cmd.len()) } != cmd.len() as isize { unsafe { _exit(121) } } }

/// Failures the kernel has injected since boot (the `fired_*` counters): the proof that an attempt injected anything.
fn fired_total() -> Option<u64> {
    let t = std::fs::read_to_string("/proc/sys/vm/kfail").ok()?;
    let v: Vec<u64> = t.split_whitespace().map(|x| x.parse().ok()).collect::<Option<_>>()?;
    if v.len() == 9 { Some(v[4..].iter().sum()) } else { None }
}

fn kmemstat(key: &str) -> u64 {
    std::fs::read_to_string("/proc/kmemstat").ok()
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix(key).and_then(|v| v.trim().parse().ok()))).unwrap_or(0)
}

/// Processes the kernel ended because an allocation without an error path failed (`kalloc.kill=1`).
fn kalloc_kills() -> u64 { kmemstat("oom_kalloc_kills ") }
/// Allocations under a lock that the kernel listed and served instead of failing them (`kalloc.kill=1`).
fn kfail_locked() -> u64 { kmemstat("kfail_locked ") }

/// Attempt body, in the forked child: arm `cmd`, run the action (or exec the leaf), disarm, report.
fn attempt_child(act: Option<Action>, cmd: &[u8], wfd: i32, leaf: bool) -> ! {
    let kfd = unsafe { open(KNOB.as_ptr(), 2, 0) };
    if kfd < 0 { unsafe { _exit(120) } }
    let rc;
    if leaf {
        // the exec case: the exec'd leaf (`oomtest kfail-leaf <wfd> <kfd>`) disarms and reports
        let a0 = c"/bin/oomtest"; let a1 = c"kfail-leaf";
        let w = format!("{wfd}\0"); let k = format!("{kfd}\0");
        let argv = [a0.as_ptr(), a1.as_ptr(), w.as_ptr() as *const c_char, k.as_ptr() as *const c_char, std::ptr::null()];
        let envp = [std::ptr::null::<c_char>()];
        arm(kfd, cmd);
        let r = unsafe { execve(a0.as_ptr(), argv.as_ptr(), envp.as_ptr()) };
        rc = rc_of(r as i64);
    } else {
        arm(kfd, cmd);
        rc = (act.unwrap())();
    }
    report(rc, wfd, kfd)
}

/// Disarm (retrying: the disarm write can itself be the failing allocation), read `lastleft`, send `rc lastleft`.
fn report(rc: i64, wfd: i32, kfd: i32) -> ! {
    for _ in 0..32 { if unsafe { write(kfd, b"0\n".as_ptr(), 2) } >= 0 { break; } }
    let mut b = [0u8; 128];
    let n = unsafe { pread(kfd, b.as_mut_ptr(), b.len(), 0) };
    let txt = String::from_utf8_lossy(&b[..n.max(0) as usize]).to_string();
    let left: i64 = txt.split_whitespace().nth(3).and_then(|v| v.parse().ok()).unwrap_or(-1);
    let s = format!("{rc} {left}");
    unsafe { write(wfd, s.as_ptr(), s.len()); _exit(0) }
}

pub fn leaf(args: &[String]) -> ! {
    let wfd: i32 = args.get(0).and_then(|v| v.parse().ok()).unwrap_or(-1);
    let kfd: i32 = args.get(1).and_then(|v| v.parse().ok()).unwrap_or(-1);
    report(0, wfd, kfd)
}

enum Out { Done(i64, i64), Signal(i32), Hang, Bad }

fn run_attempt(act: Option<Action>, cmd: &str, leaf: bool) -> Out {
    let mut fds = [0i32; 2];
    unsafe { pipe(fds.as_mut_ptr()); }
    let cmd = cmd.as_bytes().to_vec();
    let p = unsafe { fork() };
    if p == 0 { unsafe { close(fds[0]); } attempt_child(act, &cmd, fds[1], leaf); }
    unsafe { close(fds[1]); }
    let t0 = Instant::now();
    let mut st = 0;
    let out = loop {
        let r = unsafe { waitpid(p, &mut st, 1) };
        if r == p { break None; }
        if t0.elapsed() > Duration::from_secs(HANG_SECS) { unsafe { kill(p, 9); waitpid(p, &mut st, 0); } break Some(Out::Hang); }
        unsafe { usleep(5000); }
    };
    let mut b = [0u8; 64];
    let n = unsafe { read(fds[0], b.as_mut_ptr(), 64) };
    unsafe { close(fds[0]); }
    if let Some(o) = out { return o; }
    if st & 0x7f != 0 { return Out::Signal(st & 0x7f); }
    let txt = String::from_utf8_lossy(&b[..n.max(0) as usize]).to_string();
    let mut it = txt.split_whitespace();
    match (it.next().and_then(|v| v.parse().ok()), it.next().and_then(|v| v.parse().ok())) {
        (Some(a), Some(b)) => Out::Done(a, b),
        _ => Out::Bad,
    }
}

fn cmdline_val(key: &str) -> Option<String> {
    let c = std::fs::read_to_string("/proc/cmdline").ok()?;
    c.split_whitespace().find_map(|w| w.strip_prefix(key).and_then(|v| v.strip_prefix('=')).map(|v| v.to_string()))
}

fn setup() {
    unsafe { mkdir(c"/tmp".as_ptr(), 0o1777); mkdir(DIR.as_ptr(), 0o755); mkdir(c"/tmp/kfail/d".as_ptr(), 0o755); mkdir(c"/tmp/kfail/m".as_ptr(), 0o755); }
    let _ = std::fs::write("/tmp/kfail/d/w", b"w");
    let _ = std::fs::write("/tmp/kfail/f", vec![1u8; 8192]);
    let _ = std::fs::write("/tmp/kfail/g", b"g");
}

/// Each case once with every allocation under a spin lock refused; returns the number of MISBEHAVE results.
pub fn run_locked(only: Option<&str>) -> u32 {
    if std::fs::read_to_string("/proc/sys/vm/kfail").is_err() { println!("kfail-locked: FAIL /proc/sys/vm/kfail missing (boot with kmem.failinj=1)"); return 1; }
    setup();
    let (mut ran, mut bad, mut errs, mut fired) = (0u32, 0u32, 0u32, 0u64);
    let cases = CASES.iter().map(|(n, a)| (*n, Some(*a))).chain([("exec", None)]);
    for (name, act) in cases.filter(|c| only.is_none_or(|o| o.split(',').any(|x| x == c.0))) {
        // Without the injection it must work, twice: a failed step of the round before must leave nothing behind.
        for cmd in ["1000000000\n", "locked 1\n", "1000000000\n"] {
            println!("KFAIL-ARM {name} {}", cmd.trim_end());
            use std::io::Write;
            let _ = std::io::stdout().flush();
            let f0 = fired_total();
            let out = run_attempt(act, cmd, act.is_none());
            let hits = match (f0, fired_total()) { (Some(a), Some(b)) => b.saturating_sub(a), _ => 0 };
            let locked = cmd.starts_with('l');
            match out {
                Out::Done(rc, _) if rc == 0 || (locked && rc < 0 && acceptable(rc, 0)) => { println!("KFAIL {name} rc={rc} refused={hits} ok"); errs += (rc < 0) as u32; }
                Out::Done(rc, _) => { println!("KFAIL-MISBEHAVE {name} rc={rc} refused={hits}"); bad += 1; }
                Out::Signal(s) => { println!("KFAIL-MISBEHAVE {name} killed by signal {s}"); bad += 1; }
                Out::Hang => { println!("KFAIL-MISBEHAVE {name} hang (> {HANG_SECS}s)"); bad += 1; }
                Out::Bad => { println!("KFAIL-MISBEHAVE {name} attempt gave no result"); bad += 1; }
            }
            fired += hits;
        }
        ran += 1;
    }
    let _ = std::fs::write("/proc/sys/vm/kfail", "0\n");
    // Growing a table under its lock and coping with a refusal is allowed, so some of them must have been seen.
    if ran == 0 || (only.is_none() && fired == 0) { println!("KFAIL-MISBEHAVE nothing was refused"); bad += 1; }
    println!("kfail-locked: {} cases={ran} refused={fired} errno_results={errs} misbehave={bad}", if bad == 0 { "PASS" } else { "FAIL" });
    bad
}

/// Returns the number of MISBEHAVE results.
pub fn run(only_arg: Option<&str>) -> u32 {
    if std::fs::read_to_string("/proc/sys/vm/kfail").is_err() { println!("kfail: FAIL /proc/sys/vm/kfail missing (boot with kmem.failinj=1)"); return 1; }
    setup();
    let noknown = cmdline_val("kfail.noknown").as_deref() == Some("1");
    let sizes = cmdline_val("kfail.size").as_deref() == Some("1"); // opt-in: size mode panics on nearly every path today
    let max_arg: Option<usize> = cmdline_val("kfail.max").and_then(|v| v.parse().ok());
    let only: Option<Vec<String>> = only_arg.map(|s| s.to_string()).or_else(|| cmdline_val("kfail.only")).map(|s| s.split(',').map(|x| x.to_string()).collect());
    let mut skip: Vec<String> = cmdline_val("kfail.skip").map(|s| s.split(',').map(|x| x.to_string()).collect()).unwrap_or_default();
    if !noknown { skip.extend(KNOWN.iter().map(|s| s.to_string())); }
    let mut skipped = 0u32; let mut ran = 0u32;
    let (mut killed, mut locked) = (0u32, 0u32);
    let mut bad = 0u32; let mut attempts = 0u32; let mut errs = 0u32; let mut fired = 0u32;
    let mut cases: Vec<(&str, Option<Action>)> = CASES.iter().map(|(n, a)| (*n, Some(*a))).collect();
    cases.push(("exec", None));
    for (name, act) in cases {
        if let Some(o) = &only { if !o.iter().any(|x| x == name) { continue; } }
        let leaf = act.is_none();
        ran += 1;
        // The baseline arms an N that is never reached, so `lastleft` must come back between 1 and N - 1 (the hook counted), and the case itself must work.
        let base = match run_attempt(act, "1000000000\n", leaf) { Out::Done(0, l) if l > 0 && l < 1_000_000_000 => 0, _ => { println!("kfail: {name}: baseline attempt failed"); bad += 1; continue; } };
        println!("KFAIL {name} baseline rc={base}");
        let (mut idle, mut case_tries, mut case_fired) = (0, 0u32, 0u32);
        let cap = CAP.iter().find(|(c, _)| *c == name).map_or(40, |(_, n)| *n);
        let max = max_arg.unwrap_or(if noknown { 40 } else { cap });
        let mut sweep: Vec<(String, String, bool)> = (1..=max).map(|n| (format!("{name}:{n}"), format!("nth {n}\n"), true)).collect();
        if sizes { for s in [4096usize, 65536] { sweep.push((format!("{name}:s{s}"), format!("size {s}\n"), false)); } }
        for (key, cmd, nth) in sweep {
            if nth && idle >= 2 { continue; }
            if skip.iter().any(|k| *k == key) { println!("KFAIL-SKIP {key}"); skipped += 1; idle = 0; continue; }
            println!("KFAIL-ARM {key}");
            use std::io::Write;
            let _ = std::io::stdout().flush();
            attempts += 1; case_tries += 1;
            let (f0, k0, l0) = (fired_total(), kalloc_kills(), kfail_locked());
            let out = run_attempt(act, &cmd, leaf);
            let hits = match (f0, fired_total()) { (Some(a), Some(b)) => b.saturating_sub(a), _ => 0 };
            match out {
                Out::Done(rc, left) => {
                    let reached = !nth || left == 0;
                    if nth && (left < 0 || reached != (hits == 1)) { println!("KFAIL-MISBEHAVE {key} rc={rc} lastleft={left} but {hits} injected"); bad += 1; continue; }
                    if nth { if left > 0 { idle += 1; } else { idle = 0; fired += 1; case_fired += 1; } }
                    if !reached { println!("KFAIL {key} rc={rc} not-reached"); continue; }
                    if kfail_locked() > l0 {
                        // It was served, so the call must do what it does without an injection.
                        locked += 1;
                        if rc == base { println!("KFAIL-LOCKED {key}"); } else { println!("KFAIL-MISBEHAVE {key} rc={rc} baseline={base} under a lock"); bad += 1; }
                        continue;
                    }
                    if rc < 0 { errs += 1; }
                    if KNOWN_RC.iter().any(|(k, r)| *k == key && *r == rc) { println!("KFAIL {key} rc={rc} known-errno"); }
                    else if acceptable(rc, base) { println!("KFAIL {key} rc={rc} ok"); }
                    else { println!("KFAIL-MISBEHAVE {key} rc={rc} baseline={base}"); bad += 1; }
                }
                // With `kalloc.kill=1` such a site costs the attempt, not the boot: listed (it still wants an error path), not a failure.
                Out::Signal(9) if kalloc_kills() > k0 => { println!("KFAIL-KILLED {key}"); killed += 1; idle = 0; if nth { fired += 1; case_fired += 1; } }
                Out::Signal(s) => { println!("KFAIL-MISBEHAVE {key} killed by signal {s}"); bad += 1; }
                Out::Hang => { println!("KFAIL-MISBEHAVE {key} hang (> {HANG_SECS}s)"); bad += 1; }
                Out::Bad => { println!("KFAIL-MISBEHAVE {key} attempt gave no result"); bad += 1; }
            }
        }
        if case_fired == 0 { println!("KFAIL-MISBEHAVE {name}: no failure injected ({case_tries} attempts)"); bad += 1; }
    }
    if ran == 0 { println!("KFAIL-MISBEHAVE no corpus case selected"); bad += 1; }
    let _ = std::fs::write("/proc/sys/vm/kfail", "0\n"); // a killed attempt leaves the knob armed for its tgid
    let _ = (unsafe { unlink(FILE.as_ptr()) }, 0);
    let m = format!("cases={ran} attempts={attempts} skipped_known={skipped} fired_nth={fired} errno_results={errs} killed={killed} locked={locked} misbehave={bad}");
    if bad == 0 { println!("kfail: PASS {m}"); } else { println!("kfail: FAIL {m}"); }
    bad
}

#[allow(dead_code)]
fn _unused(_: *const c_void) {}
