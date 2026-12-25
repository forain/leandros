//! Vectored I/O, bad iovecs, getdents/unlink, fchmodat, statx and exec argument limits.

use crate::sys::*;
use libc::{EAGAIN, EBADF, EFAULT, EINVAL, ESPIPE};

pub const SYS_FCHMODAT2: libc::c_long = 452;
const RWF_DSYNC: c_int = 0x2;
const RWF_NOWAIT: c_int = 0x8;
const RWF_APPEND: c_int = 0x10;
const RWF_NOAPPEND: c_int = 0x20;

fn iov(p: *mut u8, n: usize) -> libc::iovec { libc::iovec { iov_base: p.cast(), iov_len: n } }

// ── bad iov_base must give EFAULT, never SIGSEGV in the caller ──────────────

/// mode: 0 sendmsg, 1 writev, 2 readv, 3 recvmsg, 4 pwritev, 5 preadv
fn iov_fault_child(mode: usize, which: usize) -> c_int {
    let bad: *mut u8 = if which != 0 { 0xffff800000001000usize as *mut u8 } else { 1 as *mut u8 };
    let (Some(sv), Some(pp)) = (socketpair(libc::SOCK_STREAM), pipe()) else { return 90; };
    let mut ok = *b"x\0\0\0\0\0\0\0";
    write_fd(pp[1], &ok[..1]);
    let mut tmpl = *b"/tmp/iovfaultXXXXXX\0";
    let ff = unsafe { libc::mkstemp(tmpl.as_mut_ptr().cast()) };
    if ff < 0 { return 92; }
    unsafe { libc::unlink(tmpl.as_ptr().cast()); }
    write_fd(ff, b"0123456789abcdef0");
    let mut v = [iov(ok.as_mut_ptr(), 1), iov(bad, 16)];
    let mut m: libc::msghdr = zeroed();
    m.msg_iov = v.as_mut_ptr(); m.msg_iovlen = 2;
    set_errno(0);
    let r: isize = unsafe {
        match mode {
            0 => libc::sendmsg(sv[0], &m, 0),
            1 => libc::writev(sv[0], v.as_ptr(), 2),
            2 => { write_fd(sv[1], b"0123456789abcdef0"); libc::readv(sv[0], v.as_ptr(), 2) }
            3 => { write_fd(sv[1], b"0123456789abcdef0"); libc::recvmsg(sv[0], &mut m, 0) }
            4 => libc::pwritev(ff, v.as_ptr(), 2, 0),
            _ => libc::preadv(ff, v.as_ptr(), 2, 0),
        }
    };
    // Linux: the first iovec may be consumed (short count) before the fault; either -1/EFAULT or a short count is
    // acceptable, a signal is not.
    if r == -1 && errno() == EFAULT { return 0; }
    if (0..17).contains(&r) { return 0; }
    91
}

pub fn iov_fault() {
    let names = ["sendmsg", "writev", "readv", "recvmsg", "pwritev", "preadv"];
    for mode in 0..6usize {
        for which in 0..2usize {
            let n = format!("iov_efault_{}_{}", names[mode], if which != 0 { "kernel" } else { "one" });
            let st = in_child(move || iov_fault_child(mode, which), 10000);
            if exited_ok(st) { pass(&n); }
            else { fail!(&n, "status={}{}", st, if st >= 0 && wifsignaled(st) { " (killed by signal)" } else { "" }); }
        }
    }
}

// ── found by the in-guest kernel build (lane selfkernel) ────────────────────

/// rm -rf's loop: read a small batch of entries, unlink them, read on. A getdents position that counts live entries
/// skips as many survivors as were just removed, and the rmdir then fails with ENOTEMPTY.
pub fn readdir_unlink(dir: &str) {
    let name = format!("readdir_unlink({dir})");
    let d = format!("{dir}/.syscalltest-rdu-{}", getpid());
    let dc = cs(&d);
    if unsafe { libc::mkdir(dc.as_ptr(), 0o700) } != 0 { fail!(&name, "mkdir: {}", strerror(errno())); return; }
    const N: i32 = 300;
    let ent = |i: i32| format!("{d}/entry-with-a-longish-name-{i:03}");
    for i in 0..N {
        let fd = open(&ent(i), libc::O_CREAT | libc::O_WRONLY, 0o600);
        if fd < 0 { fail!(&name, "create {}: {}", i, strerror(errno())); return; }
        close(fd);
    }
    let dfd = open(&d, libc::O_RDONLY | libc::O_DIRECTORY, 0);
    if dfd < 0 { fail!(&name, "open: {}", strerror(errno())); return; }
    let mut removed = 0;
    let mut buf = [0u8; 512]; // a handful of entries per call
    loop {
        let n = unsafe { libc::syscall(libc::SYS_getdents64, dfd, buf.as_mut_ptr(), buf.len()) } as isize;
        if n < 0 { fail!(&name, "getdents64: {}", strerror(errno())); close(dfd); return; }
        if n == 0 { break; }
        let mut off = 0usize;
        while off < n as usize {
            let reclen = u16::from_ne_bytes([buf[off + 16], buf[off + 17]]) as usize;
            let nm = bstr(&buf[off + 19..off + reclen]);
            if nm != "." && nm != ".." {
                if std::fs::remove_file(format!("{d}/{nm}")).is_ok() { removed += 1; }
            }
            off += reclen;
        }
    }
    close(dfd);
    if removed != N { fail!(&name, "one pass removed {} of {}", removed, N); }
    else if unsafe { libc::rmdir(dc.as_ptr()) } != 0 { fail!(&name, "rmdir: {}", strerror(errno())); }
    else { pass(&name); return; }
    // clean up whatever the failing pass left behind
    for i in 0..N { unlink(&ent(i)); }
    unsafe { libc::rmdir(dc.as_ptr()); }
}

/// A regular file on fd 0 is always readable. busybox `read` polls fd 0 first; polling the console instead hung
/// `while read; done < file`.
fn poll_stdin_child(path: &str) -> c_int {
    let fd = open(path, libc::O_RDONLY, 0);
    if fd < 0 || unsafe { libc::dup2(fd, 0) } != 0 { return 2; }
    let (r, rev) = poll1(0, libc::POLLIN, 1000);
    if r != 1 || (rev & libc::POLLIN) == 0 { return 3; }
    let mut c = [0u8; 1];
    if read_fd(0, &mut c) == 1 { 0 } else { 4 }
}

pub fn poll_redirected_stdin(dir: &str) {
    let name = "poll_redirected_stdin";
    let Some((fd, path)) = make_file(dir, "stdin", 16) else { skip(name, "no file"); return; };
    close(fd);
    let st = in_child(|| poll_stdin_child(&path), 5000);
    unlink(&path);
    if st == -1 { fail!(name, "poll on a file stdin hung"); }
    else if !wifexited(st) || wexitstatus(st) != 0 { fail!(name, "child status {}", hx(st as u32 as u64)); }
    else { pass(name); }
}

fn stat_mode(path: &str) -> Option<u32> {
    let p = cs(path);
    let mut st: libc::stat = zeroed();
    if unsafe { libc::stat(p.as_ptr(), &mut st) } != 0 { None } else { Some(st.st_mode as u32 & 0o7777) }
}

/// fchmodat has no flags argument (junk in the 4th register is ignored); fchmodat2 has one, and musl uses it for
/// AT_SYMLINK_NOFOLLOW.
pub fn fchmodat_flags(dir: &str) {
    let name = "fchmodat_flags";
    let Some((fd, path)) = make_file(dir, "chmod", 1) else { skip(name, "no file"); return; };
    close(fd);
    let pc = cs(&path);
    let mode = || stat_mode(&path);
    let r = unsafe { libc::syscall(libc::SYS_fchmodat, libc::AT_FDCWD, pc.as_ptr(), 0o640, libc::AT_SYMLINK_NOFOLLOW) };
    if r != 0 || mode() != Some(0o640) {
        fail!(name, "fchmodat with a junk 4th argument: r={} mode={:o}", r, mode().unwrap_or(0));
    } else if unsafe { libc::syscall(SYS_FCHMODAT2, libc::AT_FDCWD, pc.as_ptr(), 0o604, libc::AT_SYMLINK_NOFOLLOW) } != 0 || mode() != Some(0o604) {
        fail!(name, "fchmodat2 NOFOLLOW: {} mode={:o}", strerror(errno()), mode().unwrap_or(0));
    } else if unsafe { libc::syscall(SYS_FCHMODAT2, libc::AT_FDCWD, pc.as_ptr(), 0o600, 0x4) } != -1 || errno() != EINVAL {
        fail!(name, "fchmodat2 with an unknown flag did not fail EINVAL");
    } else if unsafe { libc::fchmodat(libc::AT_FDCWD, pc.as_ptr(), 0o600, libc::AT_SYMLINK_NOFOLLOW) } != 0 || mode() != Some(0o600) {
        fail!(name, "libc fchmodat NOFOLLOW: {}", strerror(errno()));
    } else {
        pass(name);
    }
    unlink(&path);
}

/// preadv/pwritev/preadv2/pwritev2 were ENOSYS. Bun (the Claude Code CLI) reads a non-blocking stdin with
/// preadv2(0, iov, 1, -1, RWF_NOWAIT) and only falls back to poll + read on EOPNOTSUPP; ENOSYS left its TUI deaf to keys.
fn rwv2(nr: libc::c_long, fd: c_int, v: &[libc::iovec], off: i64, flags: c_int) -> i64 {
    unsafe { libc::syscall(nr, fd, v.as_ptr(), v.len() as c_int, off as libc::c_long, 0 as libc::c_long, flags) as i64 }
}

/// musl 1.2.6 pwrite() tries pwritev2(.., RWF_NOAPPEND) first.
pub fn pwritev2_append_cases(dir: &str) {
    let name = "pwritev2_append";
    let Some((fd0, path)) = make_file(dir, "noapp", 0) else { skip(name, "no file"); return; };
    close(fd0);
    let mut buf = [0u8; 16];
    let mut ab = *b"AB";
    let w = [iov(ab.as_mut_ptr(), 2)];
    let mut p = [-1, -1];
    let mut why: Option<&str> = None;
    let mut n: i64 = 0;
    let mut fd = open(&path, libc::O_RDWR | libc::O_APPEND, 0);
    if fd < 0 { fail!(name, "open O_APPEND: {}", strerror(errno())); unlink(&path); return; }
    let pread = |fd, b: &mut [u8], off| unsafe { libc::pread(fd, b.as_mut_ptr().cast(), b.len(), off) };
    'chk: {
        macro_rules! bad { ($m:expr) => {{ why = Some($m); break 'chk; }} }
        if write_fd(fd, b"0123456789") != 10 { bad!("seed write"); }
        n = rwv2(libc::SYS_pwritev2, fd, &w, 0, RWF_NOAPPEND);
        if n != 2 { bad!("NOAPPEND on O_APPEND fd did not write"); }
        if pread(fd, &mut buf[..4], 0) != 4 || &buf[..4] != b"AB23" { bad!("NOAPPEND did not write at offset 0"); }
        if lseek(fd, 0, libc::SEEK_END) != 10 { bad!("NOAPPEND changed the file size"); }
        n = rwv2(libc::SYS_pwritev2, fd, &w, 0, 0);
        if n != 2 { bad!("plain pwritev2 on O_APPEND fd"); }
        if lseek(fd, 0, libc::SEEK_END) != 12 { bad!("plain pwritev2 on O_APPEND fd did not append"); }
        if rwv2(libc::SYS_pwritev2, fd, &w, 0, 0x40000000) != -1 || errno() != libc::EOPNOTSUPP { bad!("unknown flag is not EOPNOTSUPP"); }
        if rwv2(libc::SYS_pwritev2, 9999, &w, 0, RWF_NOAPPEND) != -1 || errno() != EBADF { bad!("NOAPPEND on a bad fd is not EBADF"); }
        match pipe() { Some(q) => p = q, None => bad!("pipe") }
        if rwv2(libc::SYS_pwritev2, p[1], &w, 0, RWF_NOAPPEND) != -1 || errno() != ESPIPE { bad!("NOAPPEND with an offset on a pipe is not ESPIPE"); }
    }
    if why.is_none() {
        'chk2: {
            macro_rules! bad { ($m:expr) => {{ why = Some($m); break 'chk2; }} }
            close(fd);
            fd = open(&path, libc::O_RDWR, 0);
            if fd < 0 { bad!("reopen"); }
            n = rwv2(libc::SYS_pwritev2, fd, &w, 0, RWF_APPEND);
            if n != 2 { bad!("RWF_APPEND did not write"); }
            if lseek(fd, 0, libc::SEEK_END) != 14 { bad!("RWF_APPEND on a non-append fd did not append"); }
            if pread(fd, &mut buf[..2], 12) != 2 || &buf[..2] != b"AB" { bad!("RWF_APPEND data not at EOF"); }
        }
    }
    if let Some(w) = why { fail!(name, "{} (n={}, {})", w, n, strerror(errno())); } else { pass(name); }
    if p[0] >= 0 { close(p[0]); close(p[1]); }
    if fd >= 0 { close(fd); }
    unlink(&path);
}

#[allow(unused_assignments)]
pub fn preadv2_cases(dir: &str) {
    let name = "preadv2";
    let Some((fd, path)) = make_file(dir, "preadv", 0) else { skip(name, "no file"); return; };
    let (mut a, mut b, mut c) = ([0u8; 4], [0u8; 5], [0u8; 3]);
    let mut s0 = *b"0123";
    let mut s1 = *b"456789";
    let w = [iov(s0.as_mut_ptr(), 4), iov(s1.as_mut_ptr(), 6)];
    let r = [iov(a.as_mut_ptr(), 3), iov(b.as_mut_ptr(), 4)];
    let r1 = [iov(c.as_mut_ptr(), 2)];
    let mut p = [-1, -1];
    let mut why: Option<&str> = None;
    let mut n: i64 = 0;
    'chk: {
        macro_rules! bad { ($m:expr) => {{ why = Some($m); break 'chk; }} }
        n = rwv2(libc::SYS_pwritev, fd, &w, 0, 0);
        if n != 10 { bad!("pwritev at 0 did not write 10"); }
        if lseek(fd, 0, libc::SEEK_CUR) != 0 { bad!("pwritev moved the file position"); }
        n = rwv2(libc::SYS_preadv, fd, &r, 2, 0);
        if n != 7 || &a[..3] != b"234" || &b[..4] != b"5678" { bad!("preadv at 2 did not read 234|5678"); }
        if lseek(fd, 0, libc::SEEK_CUR) != 0 { bad!("preadv moved the file position"); }
        if rwv2(libc::SYS_preadv, fd, &r, -1, 0) != -1 || errno() != EINVAL { bad!("preadv at -1 is not EINVAL"); }
        if rwv2(libc::SYS_preadv2, fd, &r1, -1, 0) != 2 || &c[..2] != b"01" || lseek(fd, 0, libc::SEEK_CUR) != 2 {
            bad!("preadv2 at -1 did not read at and advance the position");
        }
        // RWF_NOWAIT on a file: a read, or EOPNOTSUPP where the filesystem lacks FMODE_NOWAIT (Linux tmpfs).
        n = rwv2(libc::SYS_preadv2, fd, &r1, 8, RWF_NOWAIT);
        if if n == -1 { errno() != libc::EOPNOTSUPP } else { n != 2 || &c[..2] != b"89" } {
            bad!("preadv2 RWF_NOWAIT on a file neither read nor said EOPNOTSUPP");
        }
        if rwv2(libc::SYS_preadv2, fd, &r1, 0, 0x40000000) != -1 || errno() != libc::EOPNOTSUPP { bad!("preadv2 with an unknown flag is not EOPNOTSUPP"); }
        if rwv2(libc::SYS_pwritev2, fd, &w[..1], 10, RWF_DSYNC) != 4 { bad!("pwritev2 RWF_DSYNC did not write"); }
        match pipe() { Some(q) => p = q, None => bad!("pipe") }
        if rwv2(libc::SYS_preadv2, p[0], &r1, -1, RWF_NOWAIT) != -1 || errno() != EAGAIN { bad!("preadv2 RWF_NOWAIT on an empty blocking pipe is not EAGAIN"); }
        if write_fd(p[1], b"xy") != 2 || rwv2(libc::SYS_preadv2, p[0], &r1, -1, RWF_NOWAIT) != 2 || &c[..2] != b"xy" {
            bad!("preadv2 RWF_NOWAIT on a filled pipe did not read");
        }
        if rwv2(libc::SYS_preadv, p[0], &r1, 0, 0) != -1 || errno() != ESPIPE { bad!("preadv with an offset on a pipe is not ESPIPE"); }
    }
    if let Some(w) = why { fail!(name, "{} (n={}, {})", w, n, strerror(errno())); } else { pass(name); }
    if p[0] >= 0 { close(p[0]); close(p[1]); }
    close(fd); unlink(&path);

    // A terminal: Linux ttys lack FMODE_NOWAIT, so RWF_NOWAIT is EOPNOTSUPP (an EAGAIN would also be a non-blocking
    // answer). Never a block, never ENOSYS.
    let tname = "preadv2_tty";
    let m = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
    if m < 0 || unsafe { libc::grantpt(m) } != 0 || unsafe { libc::unlockpt(m) } != 0 { skip(tname, "no pty"); if m >= 0 { close(m); } return; }
    let s = unsafe { libc::open(libc::ptsname(m), libc::O_RDWR | libc::O_NOCTTY) };
    if s < 0 { skip(tname, "no pty slave"); close(m); return; }
    alarm(5);
    let t = rwv2(libc::SYS_preadv2, s, &r1, -1, RWF_NOWAIT);
    let e = errno();
    alarm(0);
    if t == -1 && (e == libc::EOPNOTSUPP || e == EAGAIN) { pass(tname); }
    else { fail!(tname, "preadv2 RWF_NOWAIT on an idle pty slave: {} ({})", t, strerror(e)); }
    close(s); close(m);
}

/// statx left stx_uid/stx_gid, the timestamps and the device numbers zero while stx_mask claimed them: every file looked
/// root's to a statx caller (Bun, so the Claude Code CLI refused its own /tmp/claude-<uid> as a regular user).
pub fn statx_matches_stat(dir: &str) {
    let name = "statx_matches_stat";
    let Some((fd, path)) = make_file(dir, "statx", 10) else { skip(name, "no file"); return; };
    close(fd);
    let pc = cs(&path);
    if geteuid() == 0 && unsafe { libc::chown(pc.as_ptr(), 1234, 5678) } != 0 { fail!(name, "chown: {}", strerror(errno())); unlink(&path); return; }
    let mut st: libc::stat = zeroed();
    let mut sx: libc::statx = unsafe { let mut s = std::mem::MaybeUninit::<libc::statx>::uninit(); std::ptr::write_bytes(s.as_mut_ptr(), 0xa5, 1); s.assume_init() };
    if unsafe { libc::stat(pc.as_ptr(), &mut st) } != 0
        || unsafe { libc::syscall(libc::SYS_statx, libc::AT_FDCWD, pc.as_ptr(), 0, libc::STATX_BASIC_STATS, &mut sx as *mut libc::statx) } != 0 {
        fail!(name, "stat/statx: {}", strerror(errno()));
    } else if sx.stx_uid != st.st_uid || sx.stx_gid != st.st_gid {
        fail!(name, "uid/gid statx {}/{} stat {}/{}", sx.stx_uid, sx.stx_gid, st.st_uid, st.st_gid);
    } else if sx.stx_mtime.tv_sec != st.st_mtime as i64 || sx.stx_mtime.tv_nsec != st.st_mtime_nsec as u32
        || sx.stx_ctime.tv_sec != st.st_ctime as i64 || sx.stx_atime.tv_sec != st.st_atime as i64 {
        fail!(name, "times statx m{} c{} a{} stat m{} c{} a{}",
              sx.stx_mtime.tv_sec, sx.stx_ctime.tv_sec, sx.stx_atime.tv_sec, st.st_mtime as i64, st.st_ctime as i64, st.st_atime as i64);
    } else if libc::makedev(sx.stx_dev_major, sx.stx_dev_minor) as u64 != st.st_dev as u64 || sx.stx_ino != st.st_ino as u64
        || sx.stx_mode as u32 != st.st_mode as u32 || sx.stx_size != st.st_size as u64 {
        fail!(name, "dev/ino/mode/size differ");
    } else {
        // fstat on a descriptor must agree too (tmpfs answered uid 0).
        let mut fs: libc::stat = zeroed();
        let f2 = open(&path, libc::O_RDONLY, 0);
        if f2 < 0 || unsafe { libc::fstat(f2, &mut fs) } != 0 { fail!(name, "open/fstat: {}", strerror(errno())); }
        else if fs.st_uid != st.st_uid || fs.st_gid != st.st_gid { fail!(name, "fstat uid/gid {}/{} stat {}/{}", fs.st_uid, fs.st_gid, st.st_uid, st.st_gid); }
        else { pass(name); }
        if f2 >= 0 { close(f2); }
    }
    unlink(&path);
}

// execve carried at most 64 argv and 64 envp strings (8 KiB) and dropped the rest without an error. Exec ourselves with
// many of both, and a huge set that must be refused with E2BIG instead of truncated.
const BIG_ARGC: usize = 3000;
const BIG_ENVC: usize = 400;

pub fn exec_count_check() -> c_int {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let envc = std::env::vars_os().filter(|(k, _)| k.as_encoded_bytes().starts_with(b"STT_")).count();
    if args.len() != BIG_ARGC { return 10; }
    if envc != BIG_ENVC { return 11; }
    if args[BIG_ARGC - 1] != "arg-2999" { return 12; }
    0
}

fn exec_many_child(me: &str) -> c_int {
    let mut av: Vec<std::ffi::CString> = vec![cs(me), cs("--exec-count-check")];
    for i in 2..BIG_ARGC { av.push(cs(&format!("arg-{i}"))); }
    let ev: Vec<std::ffi::CString> = (0..BIG_ENVC).map(|i| cs(&format!("STT_{i}=value-{i}"))).collect();
    let mut avp: Vec<*const libc::c_char> = av.iter().map(|c| c.as_ptr()).collect();
    avp.push(std::ptr::null());
    let mut evp: Vec<*const libc::c_char> = ev.iter().map(|c| c.as_ptr()).collect();
    evp.push(std::ptr::null());
    unsafe { libc::execve(av[0].as_ptr(), avp.as_ptr(), evp.as_ptr()); }
    20 + errno()
}

fn exec_e2big_child(me: &str) -> c_int {
    // 4 MiB of arguments: past any ARG_MAX this kernel or Linux allows.
    let (n, len) = (64usize, 64 * 1024usize);
    let mut av: Vec<std::ffi::CString> = vec![cs(me)];
    for _ in 1..=n { av.push(std::ffi::CString::new(vec![b'x'; len - 1]).unwrap()); }
    let mut avp: Vec<*const libc::c_char> = av.iter().map(|c| c.as_ptr()).collect();
    avp.push(std::ptr::null());
    let evp: [*const libc::c_char; 1] = [std::ptr::null()];
    unsafe { libc::execve(av[0].as_ptr(), avp.as_ptr(), evp.as_ptr()); }
    if errno() == libc::E2BIG { 0 } else { 1 }
}

pub fn exec_many_args(me: &str) {
    let name = "exec_many_args";
    if !me.starts_with('/') { skip(name, "no absolute self path"); return; }
    let mut st = in_child(|| exec_many_child(me), 10000);
    if st == -1 { fail!(name, "timed out"); }
    else if !wifexited(st) || wexitstatus(st) != 0 {
        fail!(name, "child status {} (10: argc lost, 11: env lost, >=20: execve errno+20)", if wifexited(st) { wexitstatus(st) } else { -1 });
    } else { pass(name); }
    st = in_child(|| exec_e2big_child(me), 10000);
    if st == -1 || !wifexited(st) || wexitstatus(st) != 0 { fail!("exec_e2big", "status {}", hx(st as u32 as u64)); }
    else { pass("exec_e2big"); }
}
