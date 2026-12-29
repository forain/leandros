//! Bad user pointers: every syscall below used to dereference its user pointer directly — some with a server lock held
//! (the fd table, the pty pool, the console termios, a mount) — so a bad pointer killed the caller instead of returning
//! EFAULT, and a killed caller holding a lock wedged everyone else. Each case hands the syscall four bad pointers in a
//! forked child with a watchdog: NULL, an unmapped page, a buffer straddling the end of a mapping (its first bytes
//! mapped, the rest not), and a kernel address. Every one must be EFAULT with the child alive; `uaccess_survivor` then
//! checks that another process can still use the pty, pipes, directories and signals. Then kernel addresses handed to
//! the kernel as user pointers (`kaddr_*`).

use crate::sys::*;
use libc::EFAULT;

struct Badp { kind: &'static str, p: usize }
const NBAD: usize = 4;
const TIOCGPTN: u64 = 0x80045430;
const TIOCSPTLCK: u64 = 0x40045431;

/// The four bad pointers. `valid` is how many bytes of the straddling buffer are mapped (filled with 'a', no NUL), the
/// rest of it lies in an unmapped page.
fn make_bad(valid: usize) -> Option<[Badp; NBAD]> {
    let pg = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let map = |n: usize| unsafe { libc::mmap(std::ptr::null_mut(), n, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1, 0) };
    let m = map(2 * pg);
    let u = map(pg);
    if m == libc::MAP_FAILED || u == libc::MAP_FAILED { return None; }
    let m = m.cast::<u8>();
    unsafe {
        std::ptr::write_bytes(m, b'a', pg);
        libc::munmap(m.add(pg).cast(), pg);
        libc::munmap(u, pg);
    }
    // Unmapping the neighbour must not touch the mapped page.
    for i in 0..pg {
        let v = unsafe { std::ptr::read_volatile(m.add(i)) };
        if v != b'a' {
            say!("  make_bad: byte {} of the mapped page is 0x{:02x} after munmap of its neighbour\n", i, v);
            return None;
        }
    }
    // ...and leave no translation behind: a read of either unmapped page from user mode must SIGSEGV.
    let probe = [unsafe { m.add(pg) } as usize, u as usize];
    for k in 0..2 {
        let fd = pipe()?;
        let c = fork();
        if c == 0 { let v = unsafe { std::ptr::read_volatile(probe[k] as *const u8) }; write_fd(fd[1], &[v]); exit_(0); }
        close(fd[1]);
        let mut v = [0u8; 1];
        let got = read_fd(fd[0], &mut v);
        close(fd[0]);
        let mut st = 0;
        waitpid(c, Some(&mut st), 0);
        if got == 1 || !wifsignaled(st) || wtermsig(st) != libc::SIGSEGV {
            say!("  make_bad: {} page {:p} still readable after munmap (byte 0x{:02x}, status 0x{:x})\n",
                 if k != 0 { "unmapped" } else { "straddle tail" }, probe[k] as *const u8, v[0], st);
            return None;
        }
    }
    Some([
        Badp { kind: "null", p: 0 },
        Badp { kind: "unmapped", p: u as usize },
        Badp { kind: "straddle", p: m as usize + pg - valid },
        Badp { kind: "kernel", p: 0xffff800000001000 },
    ])
}

macro_rules! want_efault { ($bad:ident, $what:expr, $kind:expr, $call:expr) => {{
    set_errno(0);
    let r_ = ($call) as i64;
    if !(r_ == -1 && errno() == EFAULT) {
        say!("  {}/{}: r={} errno={} (want EFAULT)\n", $what, $kind, r_, errno());
        $bad += 1;
    }
}} }

fn sc(nr: libc::c_long, a: &[usize]) -> i64 {
    let mut v = [0usize; 6];
    v[..a.len()].copy_from_slice(a);
    unsafe { libc::syscall(nr, v[0], v[1], v[2], v[3], v[4], v[5]) as i64 }
}

fn ua_sigaction() -> c_int {
    let mut bad = 0;
    let Some(b) = make_bad(4) else { return 99; }; // less than a sigset, sigaction, stack_t
    for x in &b {
        if x.p == 0 { continue; } // NULL act/oldact is legal
        let (p, k) = (x.p, x.kind);
        want_efault!(bad, "rt_sigaction act", k, sc(libc::SYS_rt_sigaction, &[libc::SIGUSR1 as usize, p, 0, 8]));
        want_efault!(bad, "rt_sigaction oldact", k, sc(libc::SYS_rt_sigaction, &[libc::SIGUSR1 as usize, 0, p, 8]));
        want_efault!(bad, "rt_sigprocmask set", k, sc(libc::SYS_rt_sigprocmask, &[libc::SIG_BLOCK as usize, p, 0, 8]));
        want_efault!(bad, "rt_sigprocmask oldset", k, sc(libc::SYS_rt_sigprocmask, &[libc::SIG_BLOCK as usize, 0, p, 8]));
        want_efault!(bad, "sigaltstack ss", k, sc(libc::SYS_sigaltstack, &[p, 0]));
        want_efault!(bad, "sigaltstack oss", k, sc(libc::SYS_sigaltstack, &[0, p]));
    }
    bad
}

fn ioc(fd: c_int, req: u64, p: usize) -> i64 { unsafe { libc::ioctl(fd, req as _, p) as i64 } }

fn ua_fs() -> c_int {
    let mut bad = 0;
    // 2 mapped bytes: less than the "/tmp" cwd, less than one dirent, less than the two ints of pipe2 and the int of FIONREAD.
    let Some(b) = make_bad(2) else { return 99; };
    if unsafe { libc::chdir(c"/tmp".as_ptr()) } != 0 { return 98; }
    for (i, x) in b.iter().enumerate() {
        let (p, k) = (x.p, x.kind);
        let d = open("/", libc::O_RDONLY | libc::O_DIRECTORY, 0);
        want_efault!(bad, "getdents64", k, sc(libc::SYS_getdents64, &[d as usize, p, 4096]));
        close(d);
        want_efault!(bad, "getcwd", k, sc(libc::SYS_getcwd, &[p, 4096]));
        if i == 2 { unsafe { std::ptr::write_bytes(p as *mut u8, b'a', 2); } }
        want_efault!(bad, "pipe2", k, sc(libc::SYS_pipe2, &[p, 0]));
        // pipe2 is all or nothing (put_user): no fd bytes in the head.
        if i == 2 {
            let h = unsafe { std::slice::from_raw_parts(p as *const u8, 2) };
            if h != b"aa" {
                say!("  pipe2/straddle: wrote 0x{:02x} 0x{:02x} into the mapped head\n", h[0], h[1]);
                bad += 1;
            }
        }
        // The output cases above may legally store their first bytes into the mapped head of the straddle before
        // faulting (Linux's copy_to_user does too: getcwd leaves "/t"). The string cases below need it NUL-free again,
        // or they read a valid 1-byte name.
        let refill = || if i == 2 { unsafe { std::ptr::write_bytes(p as *mut u8, b'a', 2); } };
        refill();
        want_efault!(bad, "memfd_create", k, sc(libc::SYS_memfd_create, &[p, 0]));
        let mut v = [0u8; 64];
        refill();
        want_efault!(bad, "getxattr name", k, sc(libc::SYS_getxattr, &[c"/tmp".as_ptr() as usize, p, v.as_mut_ptr() as usize, v.len()]));
        refill();
        if geteuid() == 0 {
            want_efault!(bad, "mount target", k, sc(libc::SYS_mount, &[c"/dev/none".as_ptr() as usize, p, c"f2fs".as_ptr() as usize, 0, 0]));
        }
        if let Some(pp) = pipe() {
            want_efault!(bad, "FIONREAD pipe", k, ioc(pp[0], libc::FIONREAD as u64, p));
            want_efault!(bad, "FIONBIO pipe", k, ioc(pp[0], libc::FIONBIO as u64, p));
            close(pp[0]); close(pp[1]);
        }
    }
    bad
}

fn ua_pty(m: c_int) -> c_int {
    let mut bad = 0;
    let Some(b) = make_bad(2) else { return 99; };
    for x in &b {
        let (p, k) = (x.p, x.kind);
        want_efault!(bad, "TCGETS", k, ioc(m, libc::TCGETS as u64, p));
        want_efault!(bad, "TCSETS", k, ioc(m, libc::TCSETS as u64, p));
        want_efault!(bad, "TIOCGWINSZ", k, ioc(m, libc::TIOCGWINSZ as u64, p));
        want_efault!(bad, "TIOCSWINSZ", k, ioc(m, libc::TIOCSWINSZ as u64, p));
        want_efault!(bad, "TIOCGPTN", k, ioc(m, TIOCGPTN, p));
        want_efault!(bad, "TIOCSPTLCK", k, ioc(m, TIOCSPTLCK, p));
        want_efault!(bad, "FIONREAD pty", k, ioc(m, libc::FIONREAD as u64, p));
    }
    bad
}

/// After the bad pointers: another process still gets the pty pool, the fd table, directories and its signal state — a
/// lock leaked by a killed caller would hang this child, and the watchdog would report it.
fn ua_survivor(m: c_int) -> c_int {
    let s = unsafe { libc::open(libc::ptsname(m), libc::O_RDWR | libc::O_NOCTTY) };
    if s < 0 { return 1; }
    let mut t: libc::termios = zeroed();
    if unsafe { libc::tcgetattr(s, &mut t) } != 0 { return 2; }
    unsafe { libc::cfmakeraw(&mut t); }
    if unsafe { libc::tcsetattr(s, libc::TCSANOW, &t) } != 0 { return 3; }
    let ws = libc::winsize { ws_row: 30, ws_col: 100, ws_xpixel: 0, ws_ypixel: 0 };
    let mut ws2: libc::winsize = zeroed();
    if unsafe { libc::ioctl(m, libc::TIOCSWINSZ as _, &ws) } != 0 || unsafe { libc::ioctl(s, libc::TIOCGWINSZ as _, &mut ws2) } != 0 || ws2.ws_col != 100 { return 4; }
    if write_fd(m, b"hi") != 2 { return 5; }
    let mut c = [0u8; 2];
    if read_fd(s, &mut c) != 2 || c[0] != b'h' { return 6; }
    let Some(pp) = pipe() else { return 7; };
    if write_fd(pp[1], b"x") != 1 { return 7; }
    let mut n: c_int = -1;
    if unsafe { libc::ioctl(pp[0], libc::FIONREAD as _, &mut n) } != 0 || n != 1 { return 8; }
    let mut buf = [0u8; 4096];
    let d = open("/tmp", libc::O_RDONLY | libc::O_DIRECTORY, 0);
    if d < 0 || unsafe { libc::syscall(libc::SYS_getdents64, d, buf.as_mut_ptr(), buf.len()) } <= 0 { return 9; }
    if unsafe { libc::getcwd(buf.as_mut_ptr().cast(), buf.len()) }.is_null() { return 10; }
    let mut sa: libc::sigaction = zeroed();
    let mut old: libc::sigaction = zeroed();
    sa.sa_sigaction = libc::SIG_IGN;
    if unsafe { libc::sigaction(libc::SIGUSR2, &sa, &mut old) } != 0 { return 11; }
    let mf = unsafe { libc::memfd_create(c"survivor".as_ptr(), 0) };
    if mf < 0 { return 12; }
    close(mf); close(d); close(pp[0]); close(pp[1]); close(s);
    0
}

/// Results stored to a page the caller may only read: a valid address, so only the store itself can find it out. Linux gives
/// EFAULT for each of these; what the call did besides (bytes sent, a signal taken) stays done.
fn ua_readonly() -> c_int {
    let mut bad = 0;
    let pg = 4096usize;
    let m = unsafe { libc::mmap(std::ptr::null_mut(), pg, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1, 0) };
    let Some(pp) = pipe() else { return 99; };
    let tmp = open("/tmp/ua_readonly", libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC, 0o600);
    if m == libc::MAP_FAILED || tmp < 0 || write_fd(tmp, b"0123456789") != 10 { return 98; }
    unsafe { libc::unlink(c"/tmp/ua_readonly".as_ptr()); }
    let ro = m as usize;
    // At 0: zeros (an offset, a mode). At 64: a pollfd. At 128: a file_handle with room for 128 bytes.
    let pfd = libc::pollfd { fd: pp[0], events: libc::POLLIN, revents: 0 };
    unsafe {
        std::ptr::write((ro + 64) as *mut libc::pollfd, pfd);
        std::ptr::write((ro + 128) as *mut u32, 128);
        if libc::mprotect(m, pg, libc::PROT_READ) != 0 { return 97; }
    }
    let k = "readonly";
    want_efault!(bad, "gettimeofday tv", k, sc(libc::SYS_gettimeofday, &[ro, 0]));
    want_efault!(bad, "gettimeofday tz", k, sc(libc::SYS_gettimeofday, &[0, ro]));
    #[cfg(target_arch = "x86_64")]
    want_efault!(bad, "time", k, sc(libc::SYS_time, &[ro]));
    want_efault!(bad, "getcpu cpu", k, sc(libc::SYS_getcpu, &[ro, 0, 0]));
    want_efault!(bad, "getcpu node", k, sc(libc::SYS_getcpu, &[0, ro, 0]));
    want_efault!(bad, "get_mempolicy", k, sc(libc::SYS_get_mempolicy, &[ro, 0, 0, 0, 0]));
    // Nothing ready, without and with a wait; then ready.
    for (what, ns) in [("poll at once", 0i64), ("poll with a wait", 20_000_000)] {
        let ts = [0i64, ns];
        want_efault!(bad, what, k, sc(libc::SYS_ppoll, &[ro + 64, 1, ts.as_ptr() as usize, 0, 8]));
    }
    want_efault!(bad, "sendfile offset, pipe", k, sc(libc::SYS_sendfile, &[pp[1] as usize, tmp as usize, ro, 10]));
    let mut b = [0u8; 10];
    if read_fd(pp[0], &mut b) != 10 || &b != b"0123456789" { say!("  sendfile: the bytes did not arrive\n"); bad += 1; }
    write_fd(pp[1], b"x");
    let ts = [0i64, 0];
    want_efault!(bad, "poll ready", k, sc(libc::SYS_ppoll, &[ro + 64, 1, ts.as_ptr() as usize, 0, 8]));
    let out = open("/tmp/ua_readonly2", libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC, 0o600);
    unsafe { libc::unlink(c"/tmp/ua_readonly2".as_ptr()); }
    want_efault!(bad, "sendfile offset, file", k, sc(libc::SYS_sendfile, &[out as usize, tmp as usize, ro, 10]));
    // name_to_handle_at: only where the file system has handles at all.
    let mut fh = [0u32; 40];
    fh[0] = 128;
    let mut mnt = 0i32;
    let at = libc::AT_FDCWD as isize as usize;
    let name = c"/etc".as_ptr() as usize;
    if sc(libc::SYS_name_to_handle_at, &[at, name, fh.as_mut_ptr() as usize, &mut mnt as *mut i32 as usize, 0]) == 0 {
        want_efault!(bad, "name_to_handle_at handle", k, sc(libc::SYS_name_to_handle_at, &[at, name, ro + 128, &mut mnt as *mut i32 as usize, 0]));
        fh[0] = 128;
        want_efault!(bad, "name_to_handle_at mount id", k, sc(libc::SYS_name_to_handle_at, &[at, name, fh.as_mut_ptr() as usize, ro, 0]));
    }
    // The signal is taken although its siginfo has nowhere to go.
    let set = 1u64 << (libc::SIGUSR1 - 1);
    sc(libc::SYS_rt_sigprocmask, &[libc::SIG_BLOCK as usize, &set as *const u64 as usize, 0, 8]);
    unsafe { libc::kill(getpid(), libc::SIGUSR1); }
    want_efault!(bad, "rt_sigtimedwait info", k, sc(libc::SYS_rt_sigtimedwait, &[&set as *const u64 as usize, ro, ts.as_ptr() as usize, 8]));
    let mut pend = u64::MAX;
    sc(libc::SYS_rt_sigpending, &[&mut pend as *mut u64 as usize, 8]);
    if pend & set != 0 { say!("  rt_sigtimedwait: the signal is still pending\n"); bad += 1; }
    // No child may come of a clone that cannot say its pidfd.
    set_errno(0);
    let c = sc(libc::SYS_clone, &[libc::CLONE_PIDFD as usize | libc::SIGCHLD as usize, 0, ro, 0, 0]);
    if c == 0 { exit_(0); }
    if c != -1 || errno() != EFAULT { say!("  clone pidfd/{}: r={} errno={} (want EFAULT)\n", k, c, errno()); bad += 1; }
    if c > 0 { waitpid(c as libc::pid_t, None, 0); }
    // Nothing of it may have reached the page.
    if unsafe { std::slice::from_raw_parts(m as *const u8, 64) }.iter().any(|&v| v != 0) { say!("  the read-only page changed\n"); bad += 1; }
    bad
}

pub fn uaccess_cases() {
    let mut m = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
    if m < 0 || unsafe { libc::grantpt(m) } != 0 || unsafe { libc::unlockpt(m) } != 0 { if m >= 0 { close(m); } m = -1; }
    let cases: [(&str, u8); 4] = [("uaccess_signal", 0), ("uaccess_fs", 1), ("uaccess_pty", 2), ("uaccess_readonly", 3)];
    for (name, which) in cases {
        if which == 2 && m < 0 { skip(name, "no pty"); continue; }
        let st = in_child(|| match which { 0 => ua_sigaction(), 1 => ua_fs(), 2 => ua_pty(m), _ => ua_readonly() }, 10000);
        if st == -1 { fail!(name, "timed out (a syscall hung)"); }
        else if wifsignaled(st) { fail!(name, "killed by signal {}", wtermsig(st)); }
        else if wexitstatus(st) != 0 { fail!(name, "{} case(s) not EFAULT", wexitstatus(st)); }
        else { pass(name); }
    }
    if m < 0 { skip("uaccess_survivor", "no pty"); return; }
    unsafe { libc::unlockpt(m); } // a TIOCSPTLCK case may have locked it
    let st = in_child(|| ua_survivor(m), 10000);
    if st == -1 { fail!("uaccess_survivor", "timed out (a lock was left held)"); }
    else if !wifexited(st) || wexitstatus(st) != 0 { fail!("uaccess_survivor", "status {}", hx(st as u32 as u64)); }
    else { pass("uaccess_survivor"); }
    close(m);
}

// ── Kernel addresses handed to the kernel as user pointers ───────────────────
// Every pointer a process passes in — directly, or nested inside an ioctl struct — must be range-checked before the
// kernel copies through it. `copy_raw` (the fault-tolerant copy) has no range check, so a site that used it on a
// user-supplied address let a process name kernel memory: on a mapped address the copy simply succeeded (a read or write
// of kernel memory), on an unmapped one it failed with whatever errno the site chose. The only right answer is EFAULT.
// These addresses are kernel on every LeandrOS arch (and on Linux), mapped or not.
const KADDRS: [usize; 3] = [0xffff800000000000, 0xffff000000001000, 0xffffffff80000000];
const KA_DRM_IOCTL_SYNCOBJ_RESET: u64 = 0xC01064C4;
const KA_DRM_IOCTL_SYNCOBJ_CREATE: u64 = 0xC00864BF;

fn kaddr_drm_nested() {
    let n = "kaddr_drm_syncobj_handles";
    let fd = open("/dev/dri/card0", libc::O_RDWR | libc::O_CLOEXEC, 0);
    if fd < 0 { skip(n, "no /dev/dri/card0"); return; }
    let mut c: [u32; 2] = [0, 0];
    if ioc(fd, KA_DRM_IOCTL_SYNCOBJ_CREATE, c.as_mut_ptr() as usize) < 0 { skip(n, "no syncobj support"); close(fd); return; }
    for k in KADDRS {
        let a: [u64; 2] = [k as u64, 1]; // { handles; count_handles, pad }
        set_errno(0);
        let r = ioc(fd, KA_DRM_IOCTL_SYNCOBJ_RESET, a.as_ptr() as usize) as i32;
        if !(r < 0 && errno() == EFAULT) {
            fail!(n, "handles={} r={} errno={} (want EFAULT)", hx(k as u64), r, strerror(errno()));
            close(fd); return;
        }
    }
    close(fd);
    pass(n);
}

/// sendmsg/recvmsg: iov_base and msg_control are user pointers like any other. A kernel iov_base on sendmsg used to send
/// kernel memory to the peer; on recvmsg the kernel wrote the payload there. recvmsg is only probed once sendmsg rejects
/// kernel addresses, so an unfixed kernel is never written.
fn kaddr_sendmsg() {
    let n = "kaddr_sendmsg_iov";
    let Some(sv) = socketpair(libc::SOCK_STREAM) else { fail!(n, "socketpair errno={}", strerror(errno())); return; };
    let mut ok = true;
    for &k in KADDRS.iter() {
        if !ok { break; }
        let mut v = libc::iovec { iov_base: k as *mut c_void, iov_len: 64 };
        let mut m: libc::msghdr = zeroed();
        m.msg_iov = &mut v; m.msg_iovlen = 1;
        set_errno(0);
        let r = sc(libc::SYS_sendmsg, &[sv[0] as usize, &m as *const _ as usize, libc::MSG_DONTWAIT as usize]) as isize; // raw: the old libc gathered iovs in user space
        if !(r < 0 && errno() == EFAULT) { fail!(n, "iov_base={} r={} errno={} (want EFAULT)", hx(k as u64), r, strerror(errno())); ok = false; }
    }
    for &k in KADDRS.iter() {
        if !ok { break; }
        let mut b = b'x';
        let mut v = libc::iovec { iov_base: (&mut b as *mut u8).cast(), iov_len: 1 };
        let mut m: libc::msghdr = zeroed();
        m.msg_iov = &mut v; m.msg_iovlen = 1;
        m.msg_control = k as *mut c_void; m.msg_controllen = 64;
        set_errno(0);
        let r = sc(libc::SYS_sendmsg, &[sv[0] as usize, &m as *const _ as usize, libc::MSG_DONTWAIT as usize]) as isize;
        if !(r < 0 && errno() == EFAULT) { fail!("kaddr_sendmsg_control", "msg_control={} r={} errno={} (want EFAULT)", hx(k as u64), r, strerror(errno())); ok = false; }
    }
    if ok { pass(n); }
    if !ok { close(sv[0]); close(sv[1]); return; }
    let rn = "kaddr_recvmsg_iov";
    for &k in KADDRS.iter() {
        if write_fd(sv[0], b"k") != 1 { fail!(rn, "write errno={}", strerror(errno())); break; }
        let mut v = libc::iovec { iov_base: k as *mut c_void, iov_len: 64 };
        let mut m: libc::msghdr = zeroed();
        m.msg_iov = &mut v; m.msg_iovlen = 1;
        set_errno(0);
        let r = sc(libc::SYS_recvmsg, &[sv[1] as usize, &m as *const _ as usize, libc::MSG_DONTWAIT as usize]) as isize;
        if !(r < 0 && errno() == EFAULT) { fail!(rn, "iov_base={} r={} errno={} (want EFAULT)", hx(k as u64), r, strerror(errno())); ok = false; break; }
        let mut d = [0u8; 1];
        read_fd(sv[1], &mut d); // drain if the byte is still queued
    }
    if ok { pass(rn); }
    close(sv[0]); close(sv[1]);
}

pub fn kaddr_efault() {
    kaddr_drm_nested();
    kaddr_sendmsg();
}
