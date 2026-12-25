//! VFS ABI (lane vfsabi): stdio close, getdents cursors, O_NONBLOCK sharing, /dev/input, /etc, long paths, comm, pty
//! ownership, /run, remount ro, timestamps, /proc/self/exe, faccessat.

use crate::sys::*;
use libc::{EBADF, EINVAL, ENOTEMPTY};
use std::ffi::CStr;

const SYS_FACCESSAT2: libc::c_long = 439;

fn stat_of(path: &str) -> Option<libc::stat> {
    let p = cs(path);
    let mut st: libc::stat = zeroed();
    if unsafe { libc::stat(p.as_ptr(), &mut st) } != 0 { None } else { Some(st) }
}
fn mkdir(path: &str, mode: u32) -> c_int { let p = cs(path); unsafe { libc::mkdir(p.as_ptr(), mode as _) } }
fn rmdir(path: &str) -> c_int { let p = cs(path); unsafe { libc::rmdir(p.as_ptr()) } }
fn isfmt(st: &libc::stat, f: u32) -> bool { st.st_mode as u32 & libc::S_IFMT as u32 == f }
fn perm(st: &libc::stat) -> u32 { st.st_mode as u32 & 0o7777 }

/// close(1) on a terminal stdout: from then on fd 1 is closed — write, fstat and a second close are EBADF — and the next
/// open() takes the number. The child reports through a pipe opened before the close.
fn stdio_close_child(rep: c_int) -> c_int {
    let mut code = 0;
    if unsafe { libc::close(1) } != 0 { code |= 1; }
    set_errno(0);
    if !(write_fd(1, b"x") < 0 && errno() == EBADF) { code |= 2; }
    let mut st: libc::stat = zeroed();
    set_errno(0);
    if !(unsafe { libc::fstat(1, &mut st) } < 0 && errno() == EBADF) { code |= 4; }
    set_errno(0);
    if !(unsafe { libc::close(1) } < 0 && errno() == EBADF) { code |= 8; }
    set_errno(0);
    if !(unsafe { libc::dup(1) } < 0 && errno() == EBADF) { code |= 16; }
    set_errno(0);
    if !(unsafe { libc::fcntl(1, libc::F_GETFL) } < 0 && errno() == EBADF) { code |= 32; }
    let fd = open("/dev/null", libc::O_WRONLY, 0);
    if fd != 1 { code |= 64; } // lowest free number
    if write_fd(1, b"x") != 1 { code |= 128; } // now /dev/null
    // A forked child inherits the closed state.
    close(1);
    let p = fork();
    if p == 0 {
        set_errno(0);
        exit_(if write_fd(1, b"x") < 0 && errno() == EBADF { 0 } else { 1 });
    }
    let mut st2 = 0;
    waitpid(p, Some(&mut st2), 0);
    if !wifexited(st2) || wexitstatus(st2) != 0 { code |= 256; }
    write_fd(rep, &(code as i32).to_ne_bytes());
    0
}

pub fn stdio_close_ebadf() {
    let n = "stdio_close_ebadf";
    if unsafe { libc::isatty(1) } == 0 { skip(n, "stdout is not a terminal"); return; }
    let Some(pp) = pipe() else { fail!(n, "pipe: {}", strerror(errno())); return; };
    let st = in_child(|| stdio_close_child(pp[1]), 5000);
    close(pp[1]);
    let mut b = [0u8; 4];
    let code = if read_fd(pp[0], &mut b) == 4 { i32::from_ne_bytes(b) } else { -1 };
    close(pp[0]);
    if st == -1 { fail!(n, "child hung"); }
    else if code != 0 { fail!(n, "code {} (1 close 2 write 4 fstat 8 reclose 16 dup 32 fcntl 64 reuse 128 null 256 fork)", hx(code as u32 as u64)); }
    else { pass(n); }
}

/// Names returned by one getdents64 call, joined with '/'.
fn dents_names(fd: c_int, out: &mut String, bufsz: usize) -> isize {
    let mut buf = [0u8; 4096];
    let bufsz = bufsz.min(buf.len());
    let n = unsafe { libc::syscall(libc::SYS_getdents64, fd, buf.as_mut_ptr(), bufsz) } as isize;
    if n <= 0 { return n; }
    let mut off = 0usize;
    while off < n as usize {
        let reclen = u16::from_ne_bytes([buf[off + 16], buf[off + 17]]) as usize;
        out.push_str(&bstr(&buf[off + 19..off + reclen]));
        out.push('/');
        off += reclen;
    }
    n
}
fn count_names(s: &str) -> usize { s.bytes().filter(|&c| c == b'/').count() }

/// The getdents cursor belongs to the open file description: a dup continues where the original stopped, a fork's child
/// moves the parent's, and a rewind through one rewinds both.
pub fn getdents_shared(dir: &str) {
    let name = format!("getdents_shared({dir})");
    let mut made = false;
    let d;
    if dir != "/dev" {
        d = format!("{dir}/.syscalltest-gds-{}", getpid());
        if mkdir(&d, 0o700) != 0 { fail!(&name, "mkdir: {}", strerror(errno())); return; }
        for i in 0..12 {
            let fd = open(&format!("{d}/e{i:02}"), libc::O_CREAT | libc::O_WRONLY, 0o600);
            if fd >= 0 { close(fd); }
        }
        made = true;
    } else { d = dir.to_string(); }
    let fd = open(&d, libc::O_RDONLY | libc::O_DIRECTORY, 0);
    'out: {
        if fd < 0 { fail!(&name, "open: {}", strerror(errno())); break 'out; }
        let (mut all, mut a, mut b) = (String::new(), String::new(), String::new());
        while dents_names(fd, &mut all, 4096) > 0 {}
        let total = count_names(&all);
        lseek(fd, 0, libc::SEEK_SET);
        if dents_names(fd, &mut a, 72) <= 0 { fail!(&name, "first getdents empty"); close(fd); break 'out; }
        let fd2 = unsafe { libc::dup(fd) };
        while dents_names(fd2, &mut b, 4096) > 0 {}
        let (na, nb) = (count_names(&a), count_names(&b));
        if na + nb != total {
            fail!(&name, "dup restarted the listing: {} + {} entries of {}", na, nb, total);
            close(fd); close(fd2); break 'out;
        }
        // Rewind through the dup, read through the original.
        lseek(fd2, 0, libc::SEEK_SET);
        let mut c = String::new();
        let r = dents_names(fd, &mut c, 4096);
        let k = c.len().min(3);
        if r <= 0 || c.as_bytes()[..k] != all.as_bytes()[..k.min(all.len())] {
            fail!(&name, "rewind through the dup did not rewind the original");
            close(fd); close(fd2); break 'out;
        }
        // Fork: the child drains the directory; the parent then reads nothing.
        lseek(fd, 0, libc::SEEK_SET);
        let pid = fork();
        if pid == 0 {
            let mut x = String::new();
            while dents_names(fd, &mut x, 4096) > 0 {}
            exit_(0);
        }
        let mut st = 0;
        waitpid(pid, Some(&mut st), 0);
        let mut rest = String::new();
        let r = dents_names(fd, &mut rest, 4096);
        close(fd); close(fd2);
        if r != 0 { fail!(&name, "after the child drained it the parent read {} bytes ({})", r, rest); } else { pass(&name); }
    }
    if made {
        for i in 0..12 { unlink(&format!("{d}/e{i:02}")); }
        rmdir(&d);
    }
}

/// O_NONBLOCK is a status flag of the open file description; F_SETFL changes only the status flags, never the access mode.
pub fn nonblock_shared(dir: &str) {
    let n = "nonblock_shared";
    let Some(pp) = pipe() else { fail!(n, "pipe: {}", strerror(errno())); return; };
    let r2 = unsafe { libc::dup(pp[0]) };
    let fl = |fd| unsafe { libc::fcntl(fd, libc::F_GETFL) };
    'out: {
        if unsafe { libc::fcntl(r2, libc::F_SETFL, fl(r2) | libc::O_NONBLOCK) } != 0 { fail!(n, "F_SETFL: {}", strerror(errno())); break 'out; }
        if fl(pp[0]) & libc::O_NONBLOCK == 0 { fail!(n, "dup's O_NONBLOCK not seen on the original"); break 'out; }
        let mut c = [0u8; 1];
        alarm(5);
        set_errno(0);
        let r = read_fd(pp[0], &mut c);
        alarm(0);
        if !(r < 0 && errno() == libc::EAGAIN) { fail!(n, "read on the original r={} errno={} (want EAGAIN)", r, strerror(errno())); break 'out; }
        // A forked child clears it; the parent sees that.
        let pid = fork();
        if pid == 0 { exit_(if unsafe { libc::fcntl(pp[0], libc::F_SETFL, 0) } == 0 { 0 } else { 1 }); }
        let mut st = 0;
        waitpid(pid, Some(&mut st), 0);
        if fl(r2) & libc::O_NONBLOCK != 0 { fail!(n, "child's F_SETFL not seen by the parent"); break 'out; }
        // F_SETFL keeps the access mode.
        let Some((fd, path)) = make_file(dir, "setfl", 0) else { fail!(n, "file: {}", strerror(errno())); break 'out; };
        close(fd);
        let fd = open(&path, libc::O_WRONLY, 0);
        unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK); }
        let f = fl(fd);
        let w = write_fd(fd, b"abc");
        close(fd); unlink(&path);
        if (f & libc::O_ACCMODE) != libc::O_WRONLY || w != 3 { fail!(n, "F_SETFL(O_NONBLOCK) on O_WRONLY: flags {} write {}", hx(f as u32 as u64), w); break 'out; }
        pass(n);
    }
    close(pp[0]); close(pp[1]); close(r2);
}

/// /dev/input is a directory listing the event nodes.
pub fn dev_input_dir() {
    let n = "dev_input_dir";
    if stat_of("/dev/input/event0").is_none() { skip(n, "no /dev/input/event0"); return; }
    let d = unsafe { libc::opendir(c"/dev/input".as_ptr()) };
    if d.is_null() { fail!(n, "opendir: {}", strerror(errno())); return; }
    let (mut seen, mut chr) = (false, true);
    loop {
        let e = unsafe { libc::readdir(d) };
        if e.is_null() { break; }
        let nm = unsafe { CStr::from_ptr((*e).d_name.as_ptr()) };
        if nm.to_bytes() == b"event0" {
            seen = true;
            let t = unsafe { (*e).d_type };
            if t != libc::DT_CHR && t != libc::DT_UNKNOWN { chr = false; }
        }
    }
    unsafe { libc::closedir(d); }
    if !stat_of("/dev/input").is_some_and(|s| isfmt(&s, libc::S_IFDIR as u32)) { fail!(n, "stat: not a directory"); }
    else if !seen { fail!(n, "event0 not listed"); }
    else if !chr { fail!(n, "event0 d_type is not DT_CHR"); }
    else { pass(n); }
}

/// /etc is the root filesystem's: a file the static built-ins also have lives on the same device as /etc/passwd, and
/// the listing shows the disk's files.
pub fn etc_on_root_fs() {
    let n = "etc_on_root_fs";
    let Some(a) = stat_of("/etc/passwd") else { skip(n, "no /etc/passwd"); return; };
    let Some(b) = stat_of("/etc/hostname") else { skip(n, "no /etc/hostname"); return; };
    let Some(c) = stat_of("/etc") else { fail!(n, "stat /etc: {}", strerror(errno())); return; };
    if a.st_dev != b.st_dev || a.st_dev != c.st_dev {
        fail!(n, "st_dev passwd {} hostname {} /etc {}", hx(a.st_dev as u64), hx(b.st_dev as u64), hx(c.st_dev as u64));
        return;
    }
    let d = unsafe { libc::opendir(c"/etc".as_ptr()) };
    if d.is_null() { fail!(n, "opendir: {}", strerror(errno())); return; }
    let (mut pw, mut hn) = (0, 0);
    loop {
        let e = unsafe { libc::readdir(d) };
        if e.is_null() { break; }
        let nm = unsafe { CStr::from_ptr((*e).d_name.as_ptr()) }.to_bytes();
        if nm == b"passwd" { pw = 1; }
        if nm == b"hostname" { hn = 1; }
    }
    unsafe { libc::closedir(d); }
    if pw == 0 || hn == 0 { fail!(n, "listing: passwd {} hostname {}", pw, hn); return; }
    pass(n);
}

/// Long paths and symlink bodies on tmpfs, as Linux allows them.
pub fn tmpfs_long_paths() {
    let n = "tmpfs_long_paths";
    let mut base = format!("/tmp/.syscalltest-lp-{}", getpid());
    let comp = "c".repeat(200);
    if mkdir(&base, 0o700) != 0 { fail!(n, "mkdir: {}", strerror(errno())); return; }
    let mut p = base.clone();
    let mut ok = true;
    for depth in 0..8 { // > 1600 bytes
        p += &format!("/{comp}{depth}");
        if mkdir(&p, 0o700) != 0 { fail!(n, "mkdir depth {} (len {}): {}", depth, p.len(), strerror(errno())); ok = false; break; }
    }
    let mut f;
    if ok {
        f = format!("{p}/file");
        let fd = open(&f, libc::O_CREAT | libc::O_RDWR, 0o600);
        if fd < 0 || write_fd(fd, b"hi") != 2 { fail!(n, "create {}-byte path: {}", f.len(), strerror(errno())); ok = false; }
        if fd >= 0 { close(fd); }
    }
    // A 255-byte component works, 256 is ENAMETOOLONG.
    if ok {
        f = format!("{base}/{}", "n".repeat(255));
        let fd = open(&f, libc::O_CREAT | libc::O_RDWR, 0o600);
        if fd < 0 { fail!(n, "255-byte name: {}", strerror(errno())); ok = false; } else { close(fd); unlink(&f); }
        f = format!("{base}/{}", "n".repeat(256));
        set_errno(0);
        let fd = open(&f, libc::O_CREAT | libc::O_RDWR, 0o600);
        if ok && !(fd < 0 && errno() == libc::ENAMETOOLONG) { fail!(n, "256-byte name: fd {} errno {}", fd, strerror(errno())); ok = false; }
        if fd >= 0 { close(fd); unlink(&f); }
    }
    // A 3000-byte symlink body round-trips.
    if ok {
        let target: String = (0..3000).map(|i| if i % 50 == 49 { '/' } else { (b'a' + (i % 26) as u8) as char }).collect();
        f = format!("{base}/longlink");
        let (tc, fc) = (cs(&target), cs(&f));
        if unsafe { libc::symlink(tc.as_ptr(), fc.as_ptr()) } != 0 { fail!(n, "symlink 3000: {}", strerror(errno())); ok = false; }
        else {
            let (r, got) = readlink(&f, 4096);
            if r != 3000 || got != target { fail!(n, "readlink: {}", r); ok = false; }
            unlink(&f);
        }
    }
    let sf = statfs_raw("/tmp");
    if ok && sf.map_or(true, |s| s.0 != 255) { fail!(n, "statfs /tmp f_namelen {}", sf.map_or(0, |s| s.0)); ok = false; }
    // Rename the whole deep tree and find the file under the new name.
    let nb = format!("{base}-mv");
    if ok {
        let (a, b) = (cs(&base), cs(&nb));
        if unsafe { libc::rename(a.as_ptr(), b.as_ptr()) } != 0 { fail!(n, "rename tree: {}", strerror(errno())); ok = false; }
    }
    if ok {
        let q = format!("{nb}{}/file", &p[base.len()..]);
        if stat_of(&q).map_or(true, |s| s.st_size != 2) { fail!(n, "file after tree rename: {}", strerror(errno())); ok = false; }
        base = nb.clone();
        p = q[..q.len() - 5].to_string();
    }
    // Clean up from the bottom (a non-empty rmdir must fail).
    set_errno(0);
    if ok && !(rmdir(&base) < 0 && errno() == ENOTEMPTY) { fail!(n, "rmdir of a non-empty dir: {}", strerror(errno())); ok = false; }
    unlink(&format!("{p}/file"));
    while p.len() > base.len() {
        if rmdir(&p) != 0 && ok { fail!(n, "rmdir {}: {}", p.len(), strerror(errno())); ok = false; }
        p.truncate(p.rfind('/').unwrap());
    }
    if rmdir(&base) != 0 && ok { fail!(n, "rmdir base: {}", strerror(errno())); ok = false; }
    if ok { pass(n); }
}

/// The thread name of a program exec'd from a path longer than 256 bytes is its basename.
pub fn comm_check() -> c_int {
    let fd = open("/proc/self/comm", libc::O_RDONLY, 0);
    if fd < 0 { return 2; }
    let mut c = [0u8; 64];
    let r = read_fd(fd, &mut c[..63]);
    close(fd);
    if r <= 0 { return 3; }
    if bstr(&c) == "deep-comm\n" { 0 } else { 4 }
}

pub fn comm_deep_path(me: &str) {
    let n = "comm_deep_path";
    let comp = "d".repeat(150);
    let mut d = format!("/tmp/.syscalltest-cm-{}", getpid());
    mkdir(&d, 0o700);
    d += &format!("/{comp}"); mkdir(&d, 0o700);
    d += &format!("/{comp}"); mkdir(&d, 0o700);
    let exe = format!("{d}/deep-comm");
    let inp = open(me, libc::O_RDONLY, 0);
    let out_ = open(&exe, libc::O_CREAT | libc::O_WRONLY | libc::O_TRUNC, 0o700);
    let mut ok = inp >= 0 && out_ >= 0;
    let mut buf = vec![0u8; 65536];
    while ok {
        let r = read_fd(inp, &mut buf);
        if r <= 0 { break; }
        if write_fd(out_, &buf[..r as usize]) != r { ok = false; }
    }
    if inp >= 0 { close(inp); }
    if out_ >= 0 { close(out_); }
    let mut st = -1;
    if ok {
        let p = fork();
        if p == 0 {
            let (e, a0, a1) = (cs(&exe), cs("deep-comm"), cs("--comm-check"));
            unsafe { libc::execl(e.as_ptr(), a0.as_ptr(), a1.as_ptr(), std::ptr::null::<libc::c_char>()); }
            exit_(9);
        }
        waitpid(p, Some(&mut st), 0);
    }
    unlink(&exe);
    d.truncate(d.rfind('/').unwrap());
    d.truncate(d.rfind('/').unwrap());
    rmdir(&format!("{d}/{comp}/{comp}"));
    rmdir(&format!("{d}/{comp}"));
    rmdir(&d);
    if !ok { fail!(n, "copy of {} failed", me); }
    else if !wifexited(st) || wexitstatus(st) != 0 { fail!(n, "comm check status {} (4: wrong name)", hx(st as u32 as u64)); }
    else { pass(n); }
}

fn open_pty() -> Option<(c_int, String)> {
    let m = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
    if m < 0 { return None; }
    unsafe { libc::grantpt(m); libc::unlockpt(m); }
    let sn = unsafe { libc::ptsname(m) };
    Some((m, if sn.is_null() { String::new() } else { unsafe { CStr::from_ptr(sn) }.to_string_lossy().into_owned() }))
}

/// A pty slave belongs to whoever opened /dev/ptmx (group tty, mode 0620); chown/chmod on it stick, and opening it by
/// path obeys them.
pub fn pts_owner() {
    let n = "pts_owner";
    if geteuid() != 0 { skip(n, "needs root"); return; }
    let Some((m, sn)) = open_pty() else { skip(n, "no ptmx"); return; };
    let mut st: libc::stat = zeroed();
    let sc_ = cs(&sn);
    if sn.is_empty() || unsafe { libc::stat(sc_.as_ptr(), &mut st) } != 0 { fail!(n, "stat slave: {}", strerror(errno())); close(m); return; }
    // devpts' mode= mount option: 620 on most distributions, 600 on Arch.
    if st.st_uid != 0 || st.st_gid != 5 || (perm(&st) != 0o620 && perm(&st) != 0o600) {
        fail!(n, "new slave uid {} gid {} mode {:o} (want 0, 5, 0620|0600)", st.st_uid as i32, st.st_gid, perm(&st)); close(m); return;
    }
    let ttygid = st.st_gid;
    if unsafe { libc::chown(sc_.as_ptr(), 1000, ttygid) } != 0 || unsafe { libc::chmod(sc_.as_ptr(), 0o600) } != 0 { fail!(n, "chown/chmod: {}", strerror(errno())); close(m); return; }
    let s = unsafe { libc::open(sc_.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
    let mut fs: libc::stat = zeroed();
    if s < 0 || unsafe { libc::fstat(s, &mut fs) } != 0 || unsafe { libc::stat(sc_.as_ptr(), &mut st) } != 0 { fail!(n, "open/stat: {}", strerror(errno())); close(m); return; }
    if st.st_uid != 1000 || perm(&st) != 0o600 || fs.st_uid != 1000 || perm(&fs) != 0o600 {
        fail!(n, "after chown: stat uid {} mode {:o}, fstat uid {} mode {:o}", st.st_uid as i32, perm(&st), fs.st_uid as i32, perm(&fs));
        close(s); close(m); return;
    }
    // uid 1000 may open it now; uid 1001 may not.
    let mut p = fork();
    if p == 0 {
        if unsafe { libc::setgid(1000) } != 0 || unsafe { libc::setuid(1000) } != 0 { exit_(5); }
        let f = unsafe { libc::open(sc_.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
        exit_(if f >= 0 { 0 } else { 1 });
    }
    let mut s1 = 0;
    waitpid(p, Some(&mut s1), 0);
    p = fork();
    if p == 0 {
        if unsafe { libc::setgid(1001) } != 0 || unsafe { libc::setuid(1001) } != 0 { exit_(5); }
        set_errno(0);
        let f = unsafe { libc::open(sc_.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
        exit_(if f < 0 && errno() == libc::EACCES { 0 } else { 1 });
    }
    let mut s2 = 0;
    waitpid(p, Some(&mut s2), 0);
    // fchown through the slave fd.
    let fr = unsafe { libc::fchown(s, 0, ttygid) };
    unsafe { libc::stat(sc_.as_ptr(), &mut st); }
    close(s); close(m);
    if !wifexited(s1) || wexitstatus(s1) != 0 { fail!(n, "owner (uid 1000) could not open its pty: {}", hx(s1 as u32 as u64)); }
    else if !wifexited(s2) || wexitstatus(s2) != 0 { fail!(n, "uid 1001 opened a 0600 pty of uid 1000: {}", hx(s2 as u32 as u64)); }
    else if fr != 0 || st.st_uid != 0 { fail!(n, "fchown on the slave fd: {} uid {}", fr, st.st_uid as i32); }
    else { pass(n); }
}

/// An unprivileged opener owns the pty it opens: devpts gives a new slave the opener's euid, group tty (5), mode 0620
/// (lane runtmpfs).
pub fn pts_owner_user() {
    let n = "pts_owner_user";
    if geteuid() != 0 { skip(n, "needs root"); return; }
    let Some(pf) = pipe() else { fail!(n, "pipe"); return; };
    let p = fork();
    if p == 0 {
        close(pf[0]);
        if unsafe { libc::setgid(1000) } != 0 || unsafe { libc::setuid(1000) } != 0 { exit_(5); }
        let Some((_m, sn)) = open_pty() else { exit_(6) };
        let sc_ = cs(&sn);
        let mut st: libc::stat = zeroed();
        if sn.is_empty() || unsafe { libc::stat(sc_.as_ptr(), &mut st) } != 0 { exit_(7); }
        let mut bad: i32 = (st.st_uid != 1000 || st.st_gid != 5 || (perm(&st) != 0o620 && perm(&st) != 0o600)) as i32;
        // The owner may chmod its own pty; chown to another uid is refused.
        if unsafe { libc::chmod(sc_.as_ptr(), 0o600) } != 0 { bad |= 2; }
        if unsafe { libc::chown(sc_.as_ptr(), 0, u32::MAX) } == 0 { bad |= 4; }
        if write_fd(pf[1], &[bad as u8]) != 1 { exit_(8); }
        exit_(0);
    }
    close(pf[1]);
    let mut b = [99u8; 1];
    let r = read_fd(pf[0], &mut b);
    close(pf[0]);
    let mut s = 0;
    waitpid(p, Some(&mut s), 0);
    if r != 1 || !wifexited(s) || wexitstatus(s) != 0 { fail!(n, "child failed: read {} status {}", r, hx(s as u32 as u64)); }
    else if b[0] != 0 { fail!(n, "unprivileged opener's pty wrong: flags {}", b[0] as i8 as i32); }
    else { pass(n); }
}

/// /run is a tmpfs like Linux/Alpine: it holds unix sockets, is mode 0755, and /var/run is a symlink to it (lane
/// runtmpfs). Emptiness at boot follows from tmpfs; the mount type is what a persistent f2fs /run would fail.
pub fn run_tmpfs() {
    let n = "run_tmpfs";
    let mut found = false;
    if let Ok(t) = std::fs::read_to_string("/proc/mounts") {
        for l in t.lines() {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() >= 4 && f[1] == "/run" && f[2] == "tmpfs" { found = true; }
        }
    }
    if !found { fail!(n, "/run is not a tmpfs mount in /proc/mounts"); return; }
    let st = stat_of("/run").unwrap_or_else(zeroed);
    if stat_of("/run").is_none() || !isfmt(&st, libc::S_IFDIR as u32) || perm(&st) != 0o755 || st.st_uid != 0 {
        fail!(n, "/run mode {:o} uid {} (want dir 0755 root)", perm(&st), st.st_uid as i32); return;
    }
    let (l, lk) = readlink("/var/run", 63);
    if l < 0 { fail!(n, "/var/run is not a symlink: {}", strerror(errno())); return; }
    if lk != "/run" { fail!(n, "/var/run -> {} (want /run)", lk); return; }
    match (stat_of("/var/run"), stat_of("/run")) {
        (Some(a1), Some(a2)) if a1.st_dev == a2.st_dev && a1.st_ino == a2.st_ino => {}
        _ => { fail!(n, "stat /var/run is not /run"); return; }
    }
    let mut a: libc::sockaddr_un = zeroed();
    a.sun_family = libc::AF_UNIX as _;
    let sock = format!("/run/runtmpfs-{}.sock", getpid());
    for (i, b) in sock.bytes().enumerate() { a.sun_path[i] = b as _; }
    unlink(&sock);
    let s = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    let al = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
    if s < 0 || unsafe { libc::bind(s, (&a as *const libc::sockaddr_un).cast(), al) } != 0 || unsafe { libc::listen(s, 1) } != 0 {
        fail!(n, "bind/listen in /run: {}", strerror(errno())); if s >= 0 { close(s); } unlink(&sock); return;
    }
    // Reachable through /var/run too, and it is a socket there.
    let via = format!("/var/run/runtmpfs-{}.sock", getpid());
    let mut ok = stat_of(&via).is_some_and(|s| isfmt(&s, libc::S_IFSOCK as u32));
    close(s); unlink(&sock);
    if !ok { fail!(n, "socket not visible/typed through /var/run: {}", strerror(errno())); return; }
    // Created through /var/run, it must land in the tmpfs /run (not the persistent on-disk /run the tmpfs shadows).
    let dn = format!("/run/runtmpfs-d{}", getpid());
    let dv = format!("/var/run/runtmpfs-d{}", getpid());
    if mkdir(&dv, 0o700) != 0 { fail!(n, "mkdir via /var/run: {}", strerror(errno())); return; }
    ok = stat_of(&dn).is_some_and(|s| isfmt(&s, libc::S_IFDIR as u32));
    rmdir(&dn);
    if !ok { fail!(n, "mkdir /var/run/x did not appear in /run"); } else { pass(n); }
}

/// `mount -o remount,ro` shows as `ro` in /proc/mounts and ST_RDONLY in statfs.
fn mounts_flag(mp: &str) -> (i32, String) {
    let Ok(t) = std::fs::read_to_string("/proc/mounts") else { return (-1, String::new()); };
    let (mut found, mut opts) = (-1, String::new());
    for l in t.lines() {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() >= 4 && f[1] == mp { opts = f[3].to_string(); found = (f[2] == "f2fs") as i32; }
    }
    (found, opts)
}

pub fn mount_ro_flag() {
    let n = "mount_ro_flag";
    if geteuid() != 0 { skip(n, "needs root"); return; }
    let (f, o) = mounts_flag("/home");
    if f != 1 { skip(n, "/home is not an f2fs mount"); return; }
    if !o.starts_with("rw") { fail!(n, "/home starts as {}", o); return; }
    let home = c"/home".as_ptr();
    let np = std::ptr::null::<libc::c_char>();
    if unsafe { libc::mount(np, home, np, libc::MS_REMOUNT | libc::MS_RDONLY, std::ptr::null()) } != 0 { fail!(n, "remount ro: {}", strerror(errno())); return; }
    let sf = statfs_raw("/home");
    let o = mounts_flag("/home").1;
    let ro_listed = o.starts_with("ro");
    let ob = o;
    set_errno(0);
    let fd = open("/home/.syscalltest-ro", libc::O_CREAT | libc::O_WRONLY, 0o600);
    let erofs = fd < 0 && errno() == libc::EROFS;
    if fd >= 0 { close(fd); unlink("/home/.syscalltest-ro"); }
    if unsafe { libc::mount(np, home, np, libc::MS_REMOUNT, std::ptr::null()) } != 0 { fail!(n, "remount rw: {}", strerror(errno())); return; }
    let o = mounts_flag("/home").1;
    if !ro_listed { fail!(n, "/proc/mounts shows {} after remount,ro", ob); }
    else if sf.map_or(true, |s| s.1 & 1 == 0) { fail!(n, "statfs f_flags {}", hx(sf.map_or(0, |s| s.1) as u64)); }
    else if !erofs { fail!(n, "create on a read-only mount was not EROFS"); }
    else if !o.starts_with("rw") { fail!(n, "after remount,rw: {}", o); }
    else { pass(n); }
}

/// access(2) and execve(2) follow a final /proc/self/exe magic link, as open and stat do (both answered ENOENT, so
/// `env /proc/self/exe` failed).
pub fn proc_self_exe_access() {
    let n = "proc_self_exe_access";
    if unsafe { libc::access(c"/proc/self/exe".as_ptr(), libc::X_OK) } != 0 { fail!(n, "access X_OK: {}", strerror(errno())); return; }
    let p = fork();
    if p == 0 {
        let (a0, a1) = (cs("syscalltest"), cs("--comm-check"));
        let argv = [a0.as_ptr(), a1.as_ptr(), std::ptr::null()];
        unsafe { libc::execv(c"/proc/self/exe".as_ptr(), argv.as_ptr()); }
        exit_(100 + errno());
    }
    let mut st = 0;
    waitpid(p, Some(&mut st), 0);
    if !wifexited(st) || wexitstatus(st) >= 100 { fail!(n, "execv status {}", hx(st as u32 as u64)); } else { pass(n); }
}

/// Files staged in the image carry real timestamps, not the epoch.
pub fn image_timestamps() {
    let n = "image_timestamps";
    for p in ["/bin/sh", "/etc/passwd", "/bin", "/etc"] {
        let Some(st) = stat_of(p) else { continue };
        if (st.st_mtime as i64) < 1577836800 /* 2020-01-01 */ { fail!(n, "{} mtime {}", p, st.st_mtime as i64); return; }
    }
    pass(n);
}

/// Legacy faccessat has no flags argument: garbage in a3 is ignored. faccessat2 rejects unknown flags with EINVAL.
pub fn faccessat_legacy_a3() {
    let n = "faccessat_legacy_a3";
    let root = c"/".as_ptr();
    // 0x1 is not a valid AT_* flag for faccessat2. 0x100 would be NOFOLLOW.
    let mut r = unsafe { libc::syscall(libc::SYS_faccessat, libc::AT_FDCWD, c"/proc/self/exe".as_ptr(), libc::X_OK, 0x1usize | 0x100usize) };
    if r != 0 { fail!(n, "faccessat(/proc/self/exe, X_OK, a3=0x101) = {} errno {} (a3 must be ignored)", r, strerror(errno())); return; }
    r = unsafe { libc::syscall(SYS_FACCESSAT2, libc::AT_FDCWD, root, libc::F_OK, 0x1usize) };
    if r != -1 || errno() != EINVAL { fail!(n, "faccessat2(flags=0x1) = {} errno {} (want EINVAL)", r, strerror(errno())); return; }
    r = unsafe { libc::syscall(SYS_FACCESSAT2, libc::AT_FDCWD, root, libc::F_OK, 0x200usize) }; // AT_EACCESS ok
    if r != 0 { fail!(n, "faccessat2(AT_EACCESS) = {} errno {}", r, strerror(errno())); return; }
    pass(n);
}
