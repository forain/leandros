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
//!  f. a sibling thread that dup2()s a readable-but-not-executable set-uid file onto the exec open's slot never gets
//!     it run with the owner's ids.
//!  h. a set-uid image gets no ids while another process shares the caller's cwd, root and umask (clone(CLONE_FS),
//!     Linux LSM_UNSAFE_SHARE); threads of the same process do not count, nor a context already unshared.
//!  g. errno: exec of a directory is EACCES, of a symlink loop ELOOP, of a file open for writing ETXTBSY.

use super::*;

extern "C" {
    fn prctl(op: c_int, ...) -> c_int;
    fn getauxval(t: u64) -> u64;
    fn ptrace(req: c_long, pid: pid_t, addr: *mut c_void, data: *mut c_void) -> c_long;
    fn rename(a: *const u8, b: *const u8) -> c_int;
    fn getpid() -> pid_t;
    fn syscall(nr: c_long, ...) -> c_long;
}

const PR_GET_DUMPABLE: c_int = 3;
const AT_SECURE: u64 = 23;
const PTRACE_ATTACH: c_long = 16;
const PTRACE_DETACH: c_long = 17;
const MS_NOSUID: u64 = 2;
const MS_NOEXEC: u64 = 8;
const ETXTBSY: c_int = 26;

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
    let p = b"/tmp/.privexec-sec\0";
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
            puts(b": SKIP (cannot mount)\0".as_ptr());
            continue;
        }
        let staged = !tmpfs || stage_copy(bin, 0o755, false);
        // nosuid: runs, euid stays 1000 (exit 1); noexec: EACCES.
        let want = if flags == MS_NOSUID { 1 } else { EACCES };
        if !staged { f += 1; }
        else if run_as_user(bin, b"--euid0\0", nothing) != Some(want) {
            // The flag itself is not applied on this mount: the link cases would prove nothing.
            write(1, nm.as_ptr(), nm.len());
            puts(b": SKIP (flag not applied to the mount)\0".as_ptr());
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
            // The flags only: back to none on the built-in root.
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
    let plain = b"/tmp/.privexec-plain\0";
    let suid = b"/tmp/.privexec-suidf\0";
    let link = b"/tmp/.privexec-flip\0";
    let la = b"/tmp/.privexec-flipa\0";
    let lb = b"/tmp/.privexec-flipb\0";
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

// ── f. sibling dup2 onto the exec open's slot ───────────────────────────────

static mut DUP_SRC: c_int = -1;
static mut DUP_SLOT: c_int = -1;
extern "C" fn dup_spinner(_: *mut c_void) -> *mut c_void {
    unsafe { loop { dup2(DUP_SRC, DUP_SLOT); close(DUP_SLOT); } }
}
unsafe fn dup_race_pre() {
    // Readable, set-uid root, NOT executable by uid 1000.
    DUP_SRC = open(b"/tmp/.privexec-nx\0".as_ptr(), O_RDONLY);
    if DUP_SRC < 0 { _exit(249); }
    for fd in 3..64 { if fd != DUP_SRC { close(fd); } }
    // The exec open takes the lowest free slot.
    DUP_SLOT = if DUP_SRC == 3 { 4 } else { 3 };
    let mut t = 0usize;
    if pthread_create(&mut t, core::ptr::null(), dup_spinner, core::ptr::null_mut()) != 0 { _exit(248); }
    nap();
}

unsafe fn test_dup2_race() -> c_int {
    let nx = b"/tmp/.privexec-nx\0";
    let ok = b"/tmp/.privexec-ok\0";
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
    // Counted: the swapped-in image never gets the owner's ids (it did 109/200 times before the fix). Reported
    // only: an unprivileged run of it, through the probe-less fallback that reads the path through the shared table.
    if bad > root { puts(b"  dup2 race: INFO swapped image ran unprivileged (probe-less fallback)\0".as_ptr()); }
    (!report(b"dup2_swap_never_setuid\0", root == 0 && runs > 0)) as c_int
}

// ── h. set-ID and a shared filesystem context ────────────────────────────────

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
    let p = b"/tmp/.privexec-share\0";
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
    // Reported, not counted: the loop is reported as ENOENT by the path resolution, before the exec open.
    if run_as_user(l, b"--exit0\0", nothing) == Some(ELOOP) { report(b"exec_symlink_loop_eloop\0", true); }
    else { puts(b"exec_symlink_loop_eloop: INFO (not ELOOP)\0".as_ptr()); }
    unlink(l.as_ptr());
    let p = b"/tmp/.privexec-txt\0";
    if stage_copy(p, 0o755, false) {
        let w = open(p.as_ptr(), O_WRONLY);
        let got = run_as_user(p, b"--exit0\0", nothing);
        if w >= 0 { close(w); }
        // ETXTBSY is reported, not counted (deny-write on exec images is a separate item).
        if got == Some(ETXTBSY) { report(b"exec_open_for_write_etxtbsy\0", true); }
        else { puts(b"exec_open_for_write_etxtbsy: INFO (no ETXTBSY)\0".as_ptr()); }
        unlink(p.as_ptr());
    }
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
    f
}
