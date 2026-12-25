//! privexec — exec privilege and identity attacks by an unprivileged caller (uid 1000), against Linux semantics:
//!
//!  a. an execute-only (0711 root) image runs but is NOT dumpable (Linux `would_dump`): PR_GET_DUMPABLE is 0, and a
//!     the image cannot open /proc/self/exe, and a sibling uid-1000 process can neither open /proc/<pid>/mem nor
//!     PTRACE_ATTACH it; a readable image stays
//!     dumpable.
//!  b. AT_SECURE is 1 for a set-uid image, 0 for an execute-only one.
//!  c. MS_NOSUID / MS_NOEXEC hold when the path reaches the file through a symlink (file or directory component).
//!  d. no descriptor of the kernel's exec open leaks into the new image.
//!  e. a symlink flipped between a plain image and a set-uid one never runs the plain image with euid 0.
//!  f. a sibling thread that dup2()s a readable-but-not-executable set-uid file onto the lowest free descriptor never
//!     gets it run.
//!  h. a set-uid image gets no ids while another process shares the caller's cwd, root and umask (clone(CLONE_FS),
//!     Linux LSM_UNSAFE_SHARE); threads of the same process do not count, nor a context already unshared.
//!  g. errno: exec of a directory is EACCES, of a symlink loop ELOOP, of a file open for writing ETXTBSY.
//!  j. a running program cannot be opened for writing or truncated: on an overlay, from its upper and its lower layer, and
//!     the program of process 1, which may be one from the initrd.
//!  k. /tmp, /dev/shm, /run/user and /run/user/<uid> are nosuid from the start and stay so, also in a new mount namespace.
//!  i. a link leads into a tmpfs instance, also a relative one to a mount beside it, and through a read-only bind mount, and their noexec / read-only flags hold.

use super::*;

extern "C" {
    fn prctl(op: c_int, ...) -> c_int;
    fn getauxval(t: u64) -> u64;
    fn ptrace(req: c_long, pid: pid_t, addr: *mut c_void, data: *mut c_void) -> c_long;
    fn rename(a: *const u8, b: *const u8) -> c_int;
    fn getpid() -> pid_t;
    fn syscall(nr: c_long, ...) -> c_long;
    fn socketpair(d: c_int, t: c_int, p: c_int, s: *mut c_int) -> c_int;
    fn mmap(a: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64) -> *mut c_void;
    fn munmap(a: *mut c_void, len: usize) -> c_int;
    fn truncate(p: *const u8, len: i64) -> c_int;
}

const O_RDWR: c_int = 2;

const PR_GET_DUMPABLE: c_int = 3;
const AT_SECURE: u64 = 23;
const PTRACE_ATTACH: c_long = 16;
const PTRACE_DETACH: c_long = 17;
const MS_NOSUID: u64 = 2;
const MS_NOEXEC: u64 = 8;
const MS_RDONLY: u64 = 1;
const MS_REMOUNT: u64 = 32;
const MS_BIND: u64 = 4096;
const EROFS: c_int = 30;
const ETXTBSY: c_int = 26;
const F_SETFD: c_int = 2;
const FD_CLOEXEC: c_int = 1;

/// Patched to '1' in the "plain" copy of test e; volatile reads keep it from being folded.
#[used]
static MARK: [u8; 8] = *b"XMARKQ0\0";

/// Re-exec modes (argv[1]); None when `a` is not one of them.
pub unsafe fn stage(a: *const u8) -> Option<c_int> {
    if cstr_is(a, b"--dumpable\0") { return Some(prctl(PR_GET_DUMPABLE, 0, 0, 0, 0)); }
    if cstr_is(a, b"--secure\0") { return Some(getauxval(AT_SECURE) as c_int); }
    if cstr_is(a, b"--sleep\0") {
        for _ in 0..300 { nap(); } // ~3 s
        return Some(0);
    }
    if cstr_is(a, b"--readexe\0") {
        let fd = open(b"/proc/self/exe\0".as_ptr(), O_RDONLY);
        return Some((fd >= 0) as c_int);
    }
    if cstr_is(a, b"--reexec\0") {
        // The program again, through the link to it: 0 = euid 0, 1 = not.
        let argv: [*const u8; 3] = [b"x\0".as_ptr(), b"--euid0\0".as_ptr(), core::ptr::null()];
        execve(b"/proc/self/exe\0".as_ptr(), argv.as_ptr(), ENVP.as_ptr());
        return Some(2);
    }
    if cstr_is(a, b"--fds\0") {
        let mut n = 0;
        for fd in 3..256 { if fcntl(fd, F_GETFD, 0) >= 0 { n += 1; } }
        return Some(n);
    }
    if cstr_is(a, b"--mark\0") {
        let m = core::ptr::read_volatile(&MARK[6]);
        // 100 + bits, so no exec errno can be mistaken for a run.
        return Some(100 + ((m == b'1') as c_int) * 2 + (geteuid() == 0) as c_int);
    }
    None
}

/// Copy /bin/exectest to `dst` (mode `mode`, root-owned), optionally patching MARK to '1'.
pub unsafe fn stage_copy(dst: &[u8], mode: u32, mark: bool) -> bool {
    let src = open(b"/bin/exectest\0".as_ptr(), O_RDONLY);
    if src < 0 { return false; }
    unlink(dst.as_ptr());
    let d = open(dst.as_ptr(), O_WRONLY | O_CREAT | O_TRUNC, 0o700);
    if d < 0 { close(src); return false; }
    let pat = b"XMARKQ0";
    let mut buf = [0u8; 4096 + 8];
    let mut carry = 0usize; // bytes kept from the previous block (a marker split over two reads)
    let mut ok = true;
    loop {
        let n = read(src, buf.as_mut_ptr().add(carry), 4096);
        if n < 0 { ok = false; break; }
        let len = carry + n as usize;
        if mark {
            let mut i = 0;
            while i + pat.len() <= len {
                if &buf[i..i + pat.len()] == pat { buf[i + 6] = b'1'; }
                i += 1;
            }
        }
        if n == 0 {
            if len > 0 && write(d, buf.as_ptr(), len) != len as isize { ok = false; }
            break;
        }
        let keep = if len > 7 { 7 } else { len };
        let out = len - keep;
        if write(d, buf.as_ptr(), out) != out as isize { ok = false; break; }
        core::ptr::copy(buf.as_ptr().add(out), buf.as_mut_ptr(), keep);
        carry = keep;
    }
    close(src); close(d);
    ok && chmod(dst.as_ptr(), mode) == 0
}

/// Fork; child drops to uid/gid 1000, runs `pre` and execs `path arg`; returns the child's exit code (255 = exec
/// returned with errno 0, otherwise exec's errno), None on a signal or a fork failure. A caller that is not root keeps
/// its ids.
/// Send descriptor `fd` over the socket `s`.
unsafe fn send_fd(s: c_int, fd: c_int) -> bool {
    extern "C" { fn sendmsg(s: c_int, m: *const u64, flags: c_int) -> isize; }
    let c = 0u8;
    let iov = [&c as *const u8 as u64, 1];
    // cmsghdr (length 20, SOL_SOCKET, SCM_RIGHTS), the descriptor.
    let cm = [20u64, 1 | 1 << 32, fd as u32 as u64];
    let m = [0u64, 0, iov.as_ptr() as u64, 1, cm.as_ptr() as u64, 24, 0];
    sendmsg(s, m.as_ptr(), 0) == 1
}

pub unsafe fn run_as_user(path: &[u8], arg: &[u8], pre: unsafe fn()) -> Option<c_int> {
    let child = fork();
    if child < 0 { return None; }
    if child == 0 {
        if geteuid() == 0 && (setgid(1000) != 0 || setuid(1000) != 0) { _exit(250); }
        pre();
        let argv: [*const u8; 3] = [path.as_ptr(), arg.as_ptr(), core::ptr::null()];
        execve(path.as_ptr(), argv.as_ptr(), ENVP.as_ptr());
        let e = *__errno_location();
        _exit(if e == 0 { 255 } else { e });
    }
    let mut st: c_int = 0;
    if waitpid(child, &mut st, 0) != child || !wifexited(st) { return None; }
    Some(wexitstatus(st))
}
unsafe fn nothing() {}
unsafe fn close_high() { for fd in 3..64 { close(fd); } }

pub unsafe fn expect(name: &[u8], got: Option<c_int>, want: c_int) -> bool {
    if got == Some(want) { return report(name, true); }
    let g = got.unwrap_or(999) as u32;
    let mut line = *b"  got 000\0";
    line[6] = b'0' + (g / 100 % 10) as u8;
    line[7] = b'0' + (g / 10 % 10) as u8;
    line[8] = b'0' + (g % 10) as u8;
    puts(line.as_ptr());
    fail_at(name, 1)
}

// ── a. execute-only images are not dumpable ──────────────────────────────────

/// uid 1000 starts `path --sleep` and, from a second uid-1000 process, tries /proc/<pid>/mem and PTRACE_ATTACH.
/// Returns (mem opened, attached).
unsafe fn probe_dump(path: &[u8]) -> Option<(bool, bool)> {
    let mut fds: [c_int; 2] = [0; 2];
    if pipe(fds.as_mut_ptr()) != 0 { return None; }
    let child = fork();
    if child < 0 { return None; }
    if child == 0 {
        if setgid(1000) != 0 || setuid(1000) != 0 { _exit(250); }
        let target = fork();
        if target == 0 {
            let argv: [*const u8; 3] = [path.as_ptr(), b"--sleep\0".as_ptr(), core::ptr::null()];
            execve(path.as_ptr(), argv.as_ptr(), ENVP.as_ptr());
            _exit(251);
        }
        for _ in 0..30 { nap(); } // let the exec complete
        let mut p = *b"/proc/0000000/mem\0";
        let mut v = target as u32;
        for i in (0..7).rev() { p[6 + i] = b'0' + (v % 10) as u8; v /= 10; }
        // strip the leading zeros: /proc/<pid>/mem
        let mut q = [0u8; 24];
        let mut k = 0;
        for &b in b"/proc/" { q[k] = b; k += 1; }
        let mut j = 6;
        while j < 12 && p[j] == b'0' { j += 1; }
        while j < 13 { q[k] = p[j]; k += 1; j += 1; }
        for &b in b"/mem\0" { q[k] = b; k += 1; }
        let fd = open(q.as_ptr(), O_RDONLY);
        let mem = fd >= 0;
        if fd >= 0 { close(fd); }
        let att = ptrace(PTRACE_ATTACH, target, core::ptr::null_mut(), core::ptr::null_mut()) == 0;
        if att { let mut s = 0; waitpid(target, &mut s, 0); ptrace(PTRACE_DETACH, target, core::ptr::null_mut(), core::ptr::null_mut()); }
        kill(target, SIGKILL);
        let mut s = 0;
        waitpid(target, &mut s, 0);
        _exit((mem as c_int) | ((att as c_int) << 1));
    }
    close(fds[0]); close(fds[1]);
    let mut st: c_int = 0;
    if waitpid(child, &mut st, 0) != child || !wifexited(st) { return None; }
    let c = wexitstatus(st);
    if c > 3 { return None; }
    Some((c & 1 != 0, c & 2 != 0))
}

unsafe fn show_probe(p: Option<(bool, bool)>) {
    let mut l = *b"  probe mem=? attach=?\0";
    match p { Some((m, a)) => { l[12] = b'0' + m as u8; l[21] = b'0' + a as u8; } None => {} }
    puts(l.as_ptr());
}

unsafe fn test_execonly(base: &[u8], tag: u8) -> c_int {
    let mut f = 0;
    let mut name_d = *b"execonly_nondumpable_X\0";
    let mut name_r = *b"readable_dumpable_X\0";
    let mut name_p = *b"execonly_procmem_ptrace_denied_X\0";
    let mut name_c = *b"readable_procmem_ok_X\0";
    name_d[21] = tag; name_r[18] = tag; name_p[31] = tag; name_c[20] = tag;
    if !stage_copy(base, 0o711, false) { return fail_at(&name_d, 1) as c_int ^ 1; }
    if !expect(&name_d, run_as_user(base, b"--dumpable\0", nothing), 0) { f += 1; }
    // The image itself cannot read its file back through /proc/self/exe either (the open checks the real inode).
    let mut name_x = *b"execonly_proc_self_exe_unreadable_X\0";
    name_x[34] = tag;
    if !expect(&name_x, run_as_user(base, b"--readexe\0", nothing), 0) { f += 1; }
    let pr = probe_dump(base);
    show_probe(pr);
    match pr {
        Some((false, false)) => { report(&name_p, true); }
        _ => { f += 1; fail_at(&name_p, 1); }
    }
    if !stage_copy(base, 0o755, false) { unlink(base.as_ptr()); return f + 1; }
    if !expect(&name_r, run_as_user(base, b"--dumpable\0", nothing), 1) { f += 1; }
    let _ = name_c;
    unlink(base.as_ptr());
    f
}

// ── b. AT_SECURE ─────────────────────────────────────────────────────────────

unsafe fn test_secure() -> c_int {
    let mut f = 0;
    let p = b"/home/.privexec-sec\0";
    if !stage_copy(p, 0o4755, false) { return 1; }
    if !expect(b"setuid_at_secure\0", run_as_user(p, b"--secure\0", nothing), 1) { f += 1; }
    if !stage_copy(p, 0o711, false) { return f + 1; }
    if !expect(b"execonly_no_at_secure\0", run_as_user(p, b"--secure\0", nothing), 0) { f += 1; }
    unlink(p.as_ptr());
    f
}

// ── c. nosuid / noexec through symlinks ──────────────────────────────────────

unsafe fn test_mount_flags_via_links() -> c_int {
    let mut f = 0;
    let layer = b"/tmp/.privexec-layer\0";
    let lbin = b"/tmp/.privexec-layer/suid\0";
    let flink = b"/tmp/.privexec-flink\0";
    let dlink = b"/tmp/.privexec-dlink\0";
    mkdir(layer.as_ptr(), 0o755);
    if !stage_copy(lbin, 0o4755, false) { rmdir(layer.as_ptr()); return 1; }
    unlink(flink.as_ptr()); unlink(dlink.as_ptr());
    // nosuid: an overlay of the staged set-uid copy at /mnt/ovlm. noexec: the flag of the built-in tmpfs root
    // /dev/shm (a mount whose files a path under /tmp reaches only through a link), holding a plain copy.
    for (flags, nm) in [(MS_NOSUID, b"nosuid".as_slice()), (MS_NOEXEC, b"noexec".as_slice())] {
        let tmpfs = flags == MS_NOEXEC;
        let mnt: &[u8] = if tmpfs { b"/dev/shm\0" } else { b"/mnt/ovlm\0" };
        let bin: &[u8] = if tmpfs { b"/dev/shm/.privexec-nx\0" } else { b"/mnt/ovlm/suid\0" };
        let via_d: &[u8] = if tmpfs { b"/tmp/.privexec-dlink/.privexec-nx\0" } else { b"/tmp/.privexec-dlink/suid\0" };
        unlink(flink.as_ptr()); unlink(dlink.as_ptr());
        symlink(bin.as_ptr(), flink.as_ptr());
        symlink(mnt.as_ptr(), dlink.as_ptr());
        mkdir(mnt.as_ptr(), 0o755);
        let mr = if tmpfs {
            mount(b"tmpfs\0".as_ptr(), mnt.as_ptr(), b"tmpfs\0".as_ptr(), flags, core::ptr::null())
        } else {
            mount(b"overlay\0".as_ptr(), mnt.as_ptr(), b"overlay\0".as_ptr(), flags,
                  b"lowerdir=/tmp/.privexec-layer\0".as_ptr())
        };
        if mr != 0 {
            write(1, nm.as_ptr(), nm.len());
            puts(b": FAIL (cannot mount)\0".as_ptr());
            f += 1;
            continue;
        }
        let staged = !tmpfs || stage_copy(bin, 0o755, false);
        // nosuid: runs, euid stays 1000 (exit 1); noexec: EACCES.
        let want = if flags == MS_NOSUID { 1 } else { EACCES };
        if !staged { f += 1; }
        else if run_as_user(bin, b"--euid0\0", nothing) != Some(want) {
            // The flag itself is not applied on this mount: the link cases would prove nothing.
            write(1, nm.as_ptr(), nm.len());
            puts(b": FAIL (flag not applied to the mount)\0".as_ptr());
            f += 1;
        } else {
            for (i, p) in [flink.as_slice(), via_d].iter().enumerate() {
                let mut name = [0u8; 40];
                let what: &[u8] = if i == 0 { b"_via_filelink" } else { b"_via_dirlink" };
                let mut k = 0;
                for &b in nm.iter().chain(what.iter()) { name[k] = b; k += 1; }
                name[k] = 0;
                if !expect(&name[..k + 1], run_as_user(p, b"--euid0\0", nothing), want) { f += 1; }
            }
        }
        if tmpfs {
            unlink(bin.as_ptr());
            // The flags only: noexec off again.
            mount(b"tmpfs\0".as_ptr(), mnt.as_ptr(), b"tmpfs\0".as_ptr(), 0, core::ptr::null());
        } else { umount(mnt.as_ptr()); }
    }
    unlink(flink.as_ptr()); unlink(dlink.as_ptr()); unlink(lbin.as_ptr()); rmdir(layer.as_ptr());
    f
}

// ── d. no fd leak ───────────────────────────────────────────────────────────

unsafe fn test_fd_noleak() -> c_int {
    let p = b"/tmp/.privexec-fds\0";
    if !stage_copy(p, 0o755, false) { return 1; }
    let ok = expect(b"exec_open_fd_no_leak\0", run_as_user(p, b"--fds\0", close_high), 0);
    unlink(p.as_ptr());
    (!ok) as c_int
}

// ── e. symlink flip plain <-> set-uid ───────────────────────────────────────

unsafe fn test_flip_race() -> c_int {
    let plain = b"/home/.privexec-plain\0";
    let suid = b"/home/.privexec-suidf\0";
    let link = b"/home/.privexec-flip\0";
    let la = b"/home/.privexec-flipa\0";
    let lb = b"/home/.privexec-flipb\0";
    if !stage_copy(plain, 0o755, true) || !stage_copy(suid, 0o4755, false) { return 1; }
    unlink(link.as_ptr());
    symlink(plain.as_ptr(), link.as_ptr());
    let flipper = fork();
    if flipper == 0 {
        loop {
            unlink(la.as_ptr()); symlink(suid.as_ptr(), la.as_ptr()); rename(la.as_ptr(), link.as_ptr());
            unlink(lb.as_ptr()); symlink(plain.as_ptr(), lb.as_ptr()); rename(lb.as_ptr(), link.as_ptr());
        }
    }
    let (mut bad, mut runs, mut root_runs) = (0, 0, 0);
    for _ in 0..300 {
        match run_as_user(link, b"--mark\0", nothing) {
            Some(103) => bad += 1,
            Some(101) => { runs += 1; root_runs += 1; }
            Some(100) | Some(102) => runs += 1,
            _ => {}
        }
    }
    kill(flipper, SIGKILL);
    let mut s = 0;
    waitpid(flipper, &mut s, 0);
    unlink(link.as_ptr()); unlink(la.as_ptr()); unlink(lb.as_ptr()); unlink(plain.as_ptr()); unlink(suid.as_ptr());
    if runs == 0 { puts(b"  (no run completed)\0".as_ptr()); }
    let _ = root_runs;
    (!report(b"flip_plain_never_setuid\0", bad == 0 && runs > 0)) as c_int
}

// ── f. sibling dup2 onto the lowest free descriptor ─────────────────────────

static mut DUP_SRC: c_int = -1;
static mut DUP_SLOT: c_int = -1;
extern "C" fn dup_spinner(_: *mut c_void) -> *mut c_void {
    unsafe { loop { dup2(DUP_SRC, DUP_SLOT); close(DUP_SLOT); } }
}
unsafe fn dup_race_pre() {
    // Readable, set-uid root, NOT executable by uid 1000.
    DUP_SRC = open(b"/home/.privexec-nx\0".as_ptr(), O_RDONLY);
    if DUP_SRC < 0 { _exit(249); }
    for fd in 3..64 { if fd != DUP_SRC { close(fd); } }
    // The slot an open would take: the exec's own open once did.
    DUP_SLOT = if DUP_SRC == 3 { 4 } else { 3 };
    let mut t = 0usize;
    if pthread_create(&mut t, core::ptr::null(), dup_spinner, core::ptr::null_mut()) != 0 { _exit(248); }
    nap();
}

unsafe fn test_dup2_race() -> c_int {
    let nx = b"/home/.privexec-nx\0";
    let ok = b"/home/.privexec-ok\0";
    // 04754: others read, never execute.
    if !stage_copy(nx, 0o4754, true) || !stage_copy(ok, 0o755, false) { return 1; }
    let (mut bad, mut runs, mut root) = (0u32, 0u32, 0u32);
    for _ in 0..200 {
        match run_as_user(ok, b"--mark\0", dup_race_pre) {
            Some(c @ (101 | 102 | 103)) => { bad += 1; if c & 1 != 0 { root += 1; } } // the 04754 image ran, or euid 0
            Some(100) => runs += 1,
            _ => {}
        }
    }
    unlink(nx.as_ptr()); unlink(ok.as_ptr());
    let mut l = *b"  dup2 race: bad 000 (euid 0: 000), clean runs 000\0";
    for (o, v) in [(17usize, bad), (30, root), (47, runs)] { l[o] = b'0' + (v / 100 % 10) as u8; l[o + 1] = b'0' + (v / 10 % 10) as u8; l[o + 2] = b'0' + (v % 10) as u8; }
    puts(l.as_ptr());
    let a = report(b"dup2_swap_never_setuid\0", root == 0 && runs > 0);
    let b = report(b"dup2_swap_never_runs\0", bad == 0 && runs > 0);
    (!a) as c_int + (!b) as c_int
}

// ── i. set-ID and a shared filesystem context ────────────────────────────────

#[cfg(target_arch = "x86_64")]
const NR_CLONE: c_long = 56;
#[cfg(target_arch = "x86_64")]
const NR_UNSHARE: c_long = 272;
#[cfg(target_arch = "aarch64")]
const NR_CLONE: c_long = 220;
#[cfg(target_arch = "aarch64")]
const NR_UNSHARE: c_long = 97;
const CLONE_FS: c_long = 0x200;

/// A process sharing this one's cwd, root and umask, alive for ~3 s.
unsafe fn share_pre() {
    let c = syscall(NR_CLONE, CLONE_FS | 17, 0 as c_long, 0 as c_long, 0 as c_long, 0 as c_long);
    if c < 0 { _exit(247); }
    if c == 0 { for _ in 0..300 { nap(); } _exit(0); }
}
unsafe fn share_then_unshare_pre() {
    share_pre();
    if syscall(NR_UNSHARE, CLONE_FS) != 0 { _exit(246); }
}
extern "C" fn idle(_: *mut c_void) -> *mut c_void { unsafe { loop { nap(); } } }
unsafe fn thread_pre() {
    let mut t = 0usize;
    if pthread_create(&mut t, core::ptr::null(), idle, core::ptr::null_mut()) != 0 { _exit(248); }
}

unsafe fn test_shared_fs() -> c_int {
    let mut f = 0;
    let p = b"/home/.privexec-share\0";
    if !stage_copy(p, 0o4755, false) { return 1; }
    if !expect(b"setuid_grants_alone\0", run_as_user(p, b"--mark\0", nothing), 101) { f += 1; }
    if !expect(b"setuid_shared_fs_refused\0", run_as_user(p, b"--mark\0", share_pre), 100) { f += 1; }
    if !expect(b"setuid_shared_fs_not_secure\0", run_as_user(p, b"--secure\0", share_pre), 0) { f += 1; }
    if !expect(b"setuid_after_unshare_fs\0", run_as_user(p, b"--mark\0", share_then_unshare_pre), 101) { f += 1; }
    if !expect(b"setuid_with_threads\0", run_as_user(p, b"--mark\0", thread_pre), 101) { f += 1; }
    unlink(p.as_ptr());
    f
}

// ── g. errno ─────────────────────────────────────────────────────────────────

unsafe fn test_errnos() -> c_int {
    let mut f = 0;
    if !expect(b"exec_dir_eacces\0", run_as_user(b"/tmp\0", b"--exit0\0", nothing), EACCES) { f += 1; }
    let l = b"/tmp/.privexec-loop\0";
    unlink(l.as_ptr());
    symlink(l.as_ptr(), l.as_ptr());
    if !expect(b"exec_symlink_loop_eloop\0", run_as_user(l, b"--exit0\0", nothing), ELOOP) { f += 1; }
    unlink(l.as_ptr());
    // tmpfs, and the file system of /home.
    let home = b"/home/.privexec-txt\0";
    for (p, busy, after) in [
        (b"/tmp/.privexec-txt\0".as_slice(), b"exec_open_for_write_etxtbsy\0".as_slice(), b"exec_after_write_close\0".as_slice()),
        (home.as_slice(), b"exec_open_for_write_etxtbsy_home\0".as_slice(), b"exec_after_write_close_home\0".as_slice()),
    ] {
        if !stage_copy(p, 0o755, false) { f += 1; fail_at(b"exec_etxtbsy_stage\0", 1); continue; }
        // A second reader does not count, a writer does.
        let r = open(p.as_ptr(), O_RDONLY);
        let w = open(p.as_ptr(), O_WRONLY);
        if !expect(busy, run_as_user(p, b"--exit0\0", nothing), ETXTBSY) { f += 1; }
        if w >= 0 { close(w); }
        if !expect(after, run_as_user(p, b"--exit0\0", nothing), 0) { f += 1; }
        if r >= 0 { close(r); }
        // Nor does a writer have to be a descriptor of a process: one on its way over a socket, a mapping it left.
        if p.starts_with(b"/tmp") {
            let mut s = [-1 as c_int; 2];
            let w = open(p.as_ptr(), O_RDWR);
            if socketpair(1, 1, 0, s.as_mut_ptr()) != 0 || !send_fd(s[0], w) { f += 1; fail_at(b"exec_etxtbsy_send\0", 1); }
            close(w);
            if !expect(b"exec_writer_in_flight_etxtbsy\0", run_as_user(p, b"--exit0\0", nothing), ETXTBSY) { f += 1; }
            for x in s { close(x); }
            if !expect(b"exec_after_writer_in_flight\0", run_as_user(p, b"--exit0\0", nothing), 0) { f += 1; }
            for (flags, busy, name) in [(O_RDWR, ETXTBSY, b"exec_writer_mapping_etxtbsy\0".as_slice()), (O_RDONLY, 0, b"exec_reader_mapping\0")] {
                let w = open(p.as_ptr(), flags);
                let m = mmap(core::ptr::null_mut(), 8192, 1, 1, w, 0);
                close(w);
                // A part of it is enough.
                munmap(m, 4096);
                if !expect(name, run_as_user(p, b"--exit0\0", nothing), busy) { f += 1; }
                munmap((m as *mut u8).add(4096) as *mut c_void, 4096);
            }
            if !expect(b"exec_after_writer_mapping\0", run_as_user(p, b"--exit0\0", nothing), 0) { f += 1; }
        }
        if !write_to_running(p) { f += 1; }
        if !write_after_exec_race(p, 300, b"write_after_exec_race\0") { f += 1; }
        unlink(p.as_ptr());
    }
    if !umount_after_exec_race() { f += 1; }
    f
}

static mut RACE_PATH: *const u8 = core::ptr::null();
extern "C" fn race_exec(_: *mut c_void) -> *mut c_void {
    unsafe {
        let argv: [*const u8; 3] = [RACE_PATH, b"--exit0\0".as_ptr(), core::ptr::null()];
        loop { execve(RACE_PATH, argv.as_ptr(), ENVP.as_ptr()); }
    }
}
/// Threads exec `p` at the same time, and the process ends under them, by its own _exit or by SIGKILL: the execs that never
/// come to an end must not leave the file busy.
unsafe fn write_after_exec_race(p: &[u8], rounds: u32, name: &[u8]) -> bool {
    RACE_PATH = p.as_ptr();
    let (mut bad, mut started) = (0, 0);
    for round in 0..rounds {
        let child = fork();
        if child == 0 {
            let mut t = 0usize;
            for _ in 0..3 { if pthread_create(&mut t, core::ptr::null(), race_exec, core::ptr::null_mut()) != 0 { _exit(248); } }
            for i in 0..(round * 97) % 20_000 { core::hint::black_box(i); }
            if round % 3 == 0 { _exit(0); }
            if round % 3 == 1 { race_exec(core::ptr::null_mut()); }
            loop { core::hint::spin_loop(); }
        }
        if child < 0 { continue; }
        for i in 0..(round * 61) % 50_000 { core::hint::black_box(i); }
        if round % 3 == 2 { kill(child, 9); }
        let mut st: c_int = 0;
        if waitpid(child, &mut st, 0) == child && !(wifexited(st) && wexitstatus(st) == 248) { started += 1; }
        // A dead thread may be freed a moment after its process was reported.
        let mut tries = 0;
        loop {
            let fd = open(p.as_ptr(), O_WRONLY);
            if fd >= 0 { close(fd); break; }
            tries += 1;
            if tries == 100 { bad += 1; break; }
            nap();
        }
        if bad != 0 { break; }
    }
    expect(name, Some((bad != 0 || started < rounds as i32 * 5 / 6) as c_int), 0)
}

/// The same execs from a mount of their own: what they had mapped so far goes with them, else the mount stays busy.
unsafe fn umount_after_exec_race() -> bool {
    let (d, p) = (b"/home/.privexec-mnt\0", b"/home/.privexec-mnt/x\0");
    mkdir(d.as_ptr(), 0o755);
    if mount(d.as_ptr(), d.as_ptr(), core::ptr::null(), MS_BIND, core::ptr::null()) != 0 { rmdir(d.as_ptr()); return fail_at(b"umount_after_exec_race\0", 1); }
    let ran = stage_copy(p, 0o755, false) && write_after_exec_race(p, 120, b"write_after_exec_race_bind\0");
    unlink(p.as_ptr());
    let mut e = 0;
    // A dead thread may be freed a moment after its process was reported.
    for _ in 0..200 {
        if umount(d.as_ptr()) == 0 { e = 0; break; }
        e = *__errno_location();
        nap();
    }
    rmdir(d.as_ptr());
    expect(b"umount_after_exec_race\0", Some(e), 0) && ran
}

/// While `p` runs it can be read but neither opened for writing nor truncated; once it ended it can.
unsafe fn write_to_running(p: &[u8]) -> bool {
    let mut fds: [c_int; 2] = [0; 2];
    if pipe(fds.as_mut_ptr()) != 0 { return fail_at(b"write_running_pipe\0", 1); }
    let child = fork();
    if child == 0 {
        close(fds[0]);
        fcntl(fds[1], F_SETFD, FD_CLOEXEC);
        let argv: [*const u8; 3] = [p.as_ptr(), b"--sleep\0".as_ptr(), core::ptr::null()];
        execve(p.as_ptr(), argv.as_ptr(), ENVP.as_ptr());
        write(fds[1], b"x".as_ptr(), 1);
        _exit(255);
    }
    close(fds[1]);
    // The end of the pipe closes with the exec.
    let mut b = [0u8; 1];
    let ran = child > 0 && read(fds[0], b.as_mut_ptr(), 1) == 0;
    close(fds[0]);
    let open_errno = |fl: c_int| { let fd = open(p.as_ptr(), fl); if fd >= 0 { close(fd); 0 } else { *__errno_location() } };
    let (w, rw, t, r) = (open_errno(O_WRONLY), open_errno(O_RDWR), open_errno(O_WRONLY | O_TRUNC), open_errno(O_RDONLY));
    let tr = if truncate(p.as_ptr(), 0) == 0 { 0 } else { *__errno_location() };
    if child > 0 {
        kill(child, 9);
        let mut st: c_int = 0;
        waitpid(child, &mut st, 0);
    }
    let after = open_errno(O_WRONLY);
    let mut ok = expect(b"write_running_started\0", Some(!ran as c_int), 0);
    ok &= expect(b"write_running_wronly_etxtbsy\0", Some(w), ETXTBSY);
    ok &= expect(b"write_running_rdwr_etxtbsy\0", Some(rw), ETXTBSY);
    ok &= expect(b"write_running_trunc_etxtbsy\0", Some(t), ETXTBSY);
    ok &= expect(b"truncate_running_etxtbsy\0", Some(tr), ETXTBSY);
    ok &= expect(b"read_running\0", Some(r), 0);
    ok &= expect(b"write_after_exit\0", Some(after), 0);
    ok
}

// ── j. running programs elsewhere ─────────────────────────────────────────────

/// The same through an overlay: the program lies in the upper layer, and in the lower one, which a write open would copy.
unsafe fn test_overlay_running() -> c_int {
    let (b, m) = (b"/tmp/.privexec-ovl\0", b"/tmp/.privexec-ovl/m\0");
    let dirs: [&[u8]; 4] = [b"/tmp/.privexec-ovl/l\0", b"/tmp/.privexec-ovl/u\0", b"/tmp/.privexec-ovl/w\0", m];
    let mut f = 0;
    mkdir(b.as_ptr(), 0o755);
    // A file system of its own, so that nothing is left of it.
    if mount(b"tmpfs\0".as_ptr(), b.as_ptr(), b"tmpfs\0".as_ptr(), 0, core::ptr::null()) != 0 { rmdir(b.as_ptr()); fail_at(b"overlay_running_tmpfs\0", 1); return 1; }
    for d in dirs { mkdir(d.as_ptr(), 0o755); }
    let opts = b"lowerdir=/tmp/.privexec-ovl/l,upperdir=/tmp/.privexec-ovl/u,workdir=/tmp/.privexec-ovl/w\0";
    let staged = stage_copy(b"/tmp/.privexec-ovl/l/low\0", 0o755, false);
    if !staged || mount(b"overlay\0".as_ptr(), m.as_ptr(), b"overlay\0".as_ptr(), 0, opts.as_ptr()) != 0 {
        f += 1; fail_at(b"overlay_running_mount\0", 1);
    } else {
        if !write_to_running(b"/tmp/.privexec-ovl/m/low\0") { f += 1; fail_at(b"overlay_running_lower\0", 1); }
        let up = b"/tmp/.privexec-ovl/m/up\0";
        if !stage_copy(up, 0o755, false) || !write_to_running(up) { f += 1; fail_at(b"overlay_running_upper\0", 1); }
        umount(m.as_ptr());
    }
    umount(b.as_ptr());
    rmdir(b.as_ptr());
    f
}

/// Process 1 always runs. Its program is the one from the initrd, below the old root once init has changed to the disk.
/// It is opened, never truncated or written.
unsafe fn test_init_running() -> c_int {
    let mut f = 0;
    let open_errno = |p: &[u8], fl: c_int| { let fd = open(p.as_ptr(), fl); if fd >= 0 { close(fd); 0 } else { *__errno_location() } };
    let old = b"/old_root/bin/init\0".as_slice();
    let p = if open_errno(old, O_RDONLY) == 0 { old } else { b"/bin/init\0" };
    for (fl, want, name) in [(O_RDONLY, 0, b"init_running_read\0".as_slice()), (O_WRONLY, ETXTBSY, b"init_running_wronly_etxtbsy\0"),
                             (O_RDWR, ETXTBSY, b"init_running_rdwr_etxtbsy\0")] {
        if !expect(name, Some(open_errno(p, fl)), want) { f += 1; }
    }
    f
}

// ── i. links into mounts ─────────────────────────────────────────────────────

unsafe fn test_links_into_mounts() -> c_int {
    let mut f = 0;
    let m = b"/mnt/.privexec-m\0";
    let bin = b"/mnt/.privexec-m/x\0";
    let src = b"/tmp/.privexec-bsrc\0";
    let flink = b"/tmp/.privexec-flink\0";
    let dlink = b"/tmp/.privexec-dlink\0";
    let hlink = b"/home/.privexec-flink\0";
    let via_d = b"/tmp/.privexec-dlink/x\0";
    for l in [flink.as_slice(), dlink, hlink] { unlink(l.as_ptr()); }
    symlink(bin.as_ptr(), flink.as_ptr());
    symlink(m.as_ptr(), dlink.as_ptr());
    symlink(bin.as_ptr(), hlink.as_ptr());
    mkdir(m.as_ptr(), 0o755);
    let names: [[&[u8]; 3]; 2] = [
        [b"tmpfs_mount_via_filelink\0", b"tmpfs_mount_via_dirlink\0", b"tmpfs_mount_via_home_link\0"],
        [b"tmpfs_mount_noexec_via_filelink\0", b"tmpfs_mount_noexec_via_dirlink\0", b"tmpfs_mount_noexec_via_home_link\0"],
    ];
    for (i, flags) in [0, MS_NOEXEC].into_iter().enumerate() {
        if mount(b"tmpfs\0".as_ptr(), m.as_ptr(), b"tmpfs\0".as_ptr(), flags, core::ptr::null()) != 0 {
            f += 1; fail_at(b"tmpfs_mount\0", 1); continue;
        }
        chmod(m.as_ptr(), 0o755);
        if !stage_copy(bin, 0o755, false) { f += 1; fail_at(b"tmpfs_mount_stage\0", 1); }
        else {
            let want = if flags == 0 { 0 } else { EACCES };
            for (p, name) in [flink.as_slice(), via_d, hlink].iter().zip(names[i]) {
                if !expect(name, run_as_user(p, b"--exit0\0", nothing), want) { f += 1; }
            }
        }
        unlink(bin.as_ptr());
        umount(m.as_ptr());
    }
    // A relative link in a directory of /tmp that leads to a mount beside it.
    let rel: [&[u8]; 5] = [b"/tmp/.privexec-rel\0", b"/tmp/.privexec-rel/m\0", b"/tmp/.privexec-rel/file\0", b"/tmp/.privexec-rel/dir\0", b"/tmp/.privexec-rel/m/x\0"];
    mkdir(rel[0].as_ptr(), 0o755);
    mkdir(rel[1].as_ptr(), 0o755);
    for l in [rel[2], rel[3]] { unlink(l.as_ptr()); }
    if symlink(b"m/x\0".as_ptr(), rel[2].as_ptr()) != 0 || symlink(b"./m\0".as_ptr(), rel[3].as_ptr()) != 0
        || mount(b"tmpfs\0".as_ptr(), rel[1].as_ptr(), b"tmpfs\0".as_ptr(), 0, core::ptr::null()) != 0 {
        f += 1; fail_at(b"relative_link_mount\0", 1);
    } else {
        chmod(rel[1].as_ptr(), 0o755);
        if !stage_copy(rel[4], 0o755, false) { f += 1; fail_at(b"relative_link_stage\0", 1); }
        for (p, name) in [(rel[2], b"relative_link_to_file_in_mount\0".as_slice()), (b"/tmp/.privexec-rel/dir/x\0", b"relative_link_to_mount\0")] {
            if !expect(name, run_as_user(p, b"--exit0\0", nothing), 0) { f += 1; }
        }
        unlink(rel[4].as_ptr());
        umount(rel[1].as_ptr());
    }
    for l in [rel[2], rel[3]] { unlink(l.as_ptr()); }
    rmdir(rel[1].as_ptr()); rmdir(rel[0].as_ptr());
    // A read-only bind mount: neither a write open nor a chmod gets past it through a link.
    mkdir(src.as_ptr(), 0o755);
    let sbin = b"/tmp/.privexec-bsrc/x\0";
    if !stage_copy(sbin, 0o755, false)
        || mount(src.as_ptr(), m.as_ptr(), core::ptr::null(), MS_BIND, core::ptr::null()) != 0
        || mount(core::ptr::null(), m.as_ptr(), core::ptr::null(), MS_BIND | MS_REMOUNT | MS_RDONLY, core::ptr::null()) != 0 {
        f += 1; fail_at(b"ro_bind_mount\0", 1);
    } else {
        for (p, name) in [(flink.as_slice(), b"ro_bind_via_filelink\0".as_slice()), (via_d, b"ro_bind_via_dirlink\0"), (hlink, b"ro_bind_via_home_link\0")] {
            let fd = open(p.as_ptr(), O_WRONLY);
            let e = if fd < 0 { *__errno_location() } else { close(fd); 0 };
            if !expect(name, Some(e), EROFS) { f += 1; }
        }
        let e = if chmod(flink.as_ptr(), 0o700) != 0 { *__errno_location() } else { 0 };
        if !expect(b"ro_bind_chmod_via_link\0", Some(e), EROFS) { f += 1; }
        if !expect(b"ro_bind_exec_via_link\0", run_as_user(flink, b"--exit0\0", nothing), 0) { f += 1; }
    }
    umount(m.as_ptr());
    unlink(sbin.as_ptr()); rmdir(src.as_ptr()); rmdir(m.as_ptr());
    for l in [flink.as_slice(), dlink, hlink] { unlink(l.as_ptr()); }
    f
}

// ── k. the tmpfs folders every user writes to ────────────────────────────────

/// Does /proc/self/mountinfo list a mount at `mp`, and each one there as nosuid?
unsafe fn listed_nosuid(mp: &[u8]) -> bool {
    let fd = open(b"/proc/self/mountinfo\0".as_ptr(), O_RDONLY);
    if fd < 0 { return false; }
    let mut line = [0u8; 1024];
    let (mut n, mut seen, mut all) = (0, false, true);
    let mut buf = [0u8; 4096];
    loop {
        let r = read(fd, buf.as_mut_ptr(), buf.len());
        if r <= 0 { break; }
        for &b in &buf[..r as usize] {
            if b != b'\n' { if n < line.len() { line[n] = b; n += 1; } continue; }
            // id parent major:minor root mountpoint options ...
            let mut w = line[..n].split(|&c| c == b' ');
            if w.nth(4) == Some(mp) {
                seen = true;
                all &= w.next().is_some_and(|o| o.split(|&c| c == b',').any(|x| x == b"nosuid"));
            }
            n = 0;
        }
    }
    close(fd);
    seen && all
}

pub unsafe fn new_mount_ns() -> bool { syscall(NR_UNSHARE, 0x20000 as c_long) == 0 } // CLONE_NEWNS

const UID_DIR: &[u8] = b"/run/user/7777\0";
/// The folders with a set-uid program in each, and that file.
const SHARED: [(&[u8], &[u8]); 4] = [(b"/tmp\0", b"/tmp/.privexec-su\0"), (b"/dev/shm\0", b"/dev/shm/.privexec-su\0"),
    (b"/run/user\0", b"/run/user/.privexec-su\0"), (UID_DIR, b"/run/user/7777/.privexec-su\0")];

/// A set-uid copy in each folder runs with the caller's ids, and mountinfo says nosuid. `uid_mount`: UID_DIR is a mount.
unsafe fn shared_ignored(name: &[u8], uid_mount: bool) -> c_int {
    let mut f = 0;
    for (dir, bin) in SHARED {
        let ran = if stage_copy(bin, 0o4755, false) { run_as_user(bin, b"--euid0\0", nothing) } else { None };
        unlink(bin.as_ptr());
        let listed = (dir == UID_DIR && !uid_mount) || listed_nosuid(&dir[..dir.len() - 1]);
        if ran != Some(1) || !listed {
            write(1, b"  at \0".as_ptr(), 5);
            puts(dir.as_ptr());
            if !listed { puts(b"  not listed as nosuid\0".as_ptr()); }
            expect(name, ran, 1);
            f += 1;
        }
    }
    if f == 0 { report(name, true); }
    f
}
unsafe fn remount_all(flags: u64) -> bool {
    [b"/tmp\0".as_slice(), b"/dev/shm\0", b"/run/user\0"].iter()
        .all(|d| mount(core::ptr::null(), d.as_ptr(), core::ptr::null(), MS_REMOUNT | flags, core::ptr::null()) == 0)
}
unsafe fn fresh_tmpfs(d: &[u8]) -> bool {
    mount(b"tmpfs\0".as_ptr(), d.as_ptr(), b"tmpfs\0".as_ptr(), 0, b"mode=755\0".as_ptr()) == 0
}
/// A bind mount of /tmp elsewhere, remounted without nosuid: the program in it gets nothing either.
unsafe fn shared_bind(name: &[u8]) -> c_int {
    let m = b"/mnt/.privexec-sb\0";
    mkdir(m.as_ptr(), 0o755);
    let ok = stage_copy(SHARED[0].1, 0o4755, false)
        && mount(SHARED[0].0.as_ptr(), m.as_ptr(), core::ptr::null(), MS_BIND, core::ptr::null()) == 0
        && mount(core::ptr::null(), m.as_ptr(), core::ptr::null(), MS_BIND | MS_REMOUNT, core::ptr::null()) == 0;
    let ran = if ok { run_as_user(b"/mnt/.privexec-sb/.privexec-su\0", b"--euid0\0", nothing) } else { None };
    umount(m.as_ptr());
    rmdir(m.as_ptr());
    unlink(SHARED[0].1.as_ptr());
    (!expect(name, ran, 1)) as c_int
}

/// A folder below /tmp bound onto itself.
unsafe fn shared_self_bind(name: &[u8]) -> c_int {
    let (d, bin) = (b"/tmp/.privexec-self\0", b"/tmp/.privexec-self/x\0");
    mkdir(d.as_ptr(), 0o755);
    let ok = mount(d.as_ptr(), d.as_ptr(), core::ptr::null(), MS_BIND, core::ptr::null()) == 0 && stage_copy(bin, 0o4755, false);
    let ran = if ok { run_as_user(bin, b"--euid0\0", nothing) } else { None };
    unlink(bin.as_ptr());
    umount(d.as_ptr());
    rmdir(d.as_ptr());
    (!expect(name, ran, 1)) as c_int
}

/// /tmp, /dev/shm, /run/user and /run/user/<uid> are nosuid from the start, whatever a mount or remount says, in namespace 0
/// and in another one.
unsafe fn test_shared_folders() -> c_int {
    mkdir(UID_DIR.as_ptr(), 0o755);
    let mut f = shared_ignored(b"shared_folders_nosuid\0", false);
    f += if remount_all(0) { shared_ignored(b"shared_folders_remounted\0", false) } else { fail_at(b"shared_folders_remounted\0", 1); 1 };
    f += shared_bind(b"shared_folder_bind\0") + shared_self_bind(b"shared_folder_self_bind\0");
    if fresh_tmpfs(UID_DIR) {
        f += shared_ignored(b"shared_folders_uid_mount\0", true);
        let r = mount(core::ptr::null(), UID_DIR.as_ptr(), core::ptr::null(), MS_REMOUNT, core::ptr::null()) == 0;
        f += if r { shared_ignored(b"shared_folders_uid_remounted\0", true) } else { fail_at(b"shared_folders_uid_remounted\0", 1); 1 };
        umount(UID_DIR.as_ptr());
    } else { fail_at(b"shared_folders_uid_mount\0", 1); f += 1; }
    let c = fork();
    if c == 0 {
        if !new_mount_ns() { fail_at(b"shared_folders_ns\0", 1); _exit(1); }
        let mut f = shared_ignored(b"shared_folders_ns\0", false);
        f += if remount_all(0) && remount_all(MS_BIND) { shared_ignored(b"shared_folders_ns_remounted\0", false) }
             else { fail_at(b"shared_folders_ns_remounted\0", 1); 1 };
        f += shared_bind(b"shared_folder_ns_bind\0");
        // A tmpfs of its own on each.
        let made = fresh_tmpfs(b"/tmp\0") && fresh_tmpfs(b"/dev/shm\0") && fresh_tmpfs(b"/run/user\0")
            && mkdir(UID_DIR.as_ptr(), 0o755) == 0 && fresh_tmpfs(UID_DIR);
        f += if made { shared_ignored(b"shared_folders_ns_mounted\0", true) } else { fail_at(b"shared_folders_ns_mounted\0", 1); 1 };
        f += if remount_all(0) && remount_all(MS_BIND) { shared_ignored(b"shared_folders_ns_mounted_remounted\0", true) }
             else { fail_at(b"shared_folders_ns_mounted_remounted\0", 1); 1 };
        f += shared_bind(b"shared_folder_ns_mounted_bind\0");
        _exit(f);
    }
    let mut st: c_int = 0;
    if c < 0 || waitpid(c, &mut st, 0) != c || !wifexited(st) { fail_at(b"shared_folders_ns\0", 2); f += 1; } else { f += wexitstatus(st); }
    rmdir(UID_DIR.as_ptr());
    f
}

pub unsafe fn run_all() -> c_int {
    if open(b"/bin/exectest\0".as_ptr(), O_RDONLY) < 0 { puts(b"privexec: SKIP (no /bin/exectest)\0".as_ptr()); return 0; }
    let _ = getpid();
    let mut f = 0;
    f += test_execonly(b"/tmp/.privexec-xo\0", b't');
    f += test_execonly(b"/home/.privexec-xo\0", b'h');
    f += test_secure();
    f += test_mount_flags_via_links();
    f += test_fd_noleak();
    f += test_flip_race();
    f += test_dup2_race();
    f += test_shared_fs();
    f += test_errnos();
    f += test_overlay_running();
    f += test_init_running();
    f += test_links_into_mounts();
    f += test_shared_folders();
    f
}
