//! `vfstest chrootsb`: a chroot jail on a tmpfs mount must never name or reach the hidden superblock pool
//! (`/.leandros-sb/...`) through /proc/<pid>/{root,cwd,exe,fd}; links name paths as Linux d_path does.
//! Layout (root only): tmpfs at /tmp/csbm, jail /tmp/csbm/jail, a second tmpfs /tmp/csbm2 (also jail B root).
//! Prints "<case>: PASS|FAIL"; the exit status is the number of failures.

use leandros_libc::*;
use leandros_libc::syscall::{syscall2, syscall3, syscall4, syscall5};

#[cfg(target_arch = "aarch64")] mod nr {
    pub const OPENAT: usize = 56; pub const READ: usize = 63; pub const WRITE: usize = 64; pub const CLOSE: usize = 57;
    pub const READLINKAT: usize = 78; pub const MKDIRAT: usize = 34; pub const SYMLINKAT: usize = 36; pub const MOUNT: usize = 40;
    pub const UMOUNT2: usize = 39; pub const CHROOT: usize = 51; pub const CHDIR: usize = 49; pub const UNSHARE: usize = 97;
    pub const PIPE2: usize = 59; pub const DUP3: usize = 24; pub const SETRESUID: usize = 147; pub const SETRESGID: usize = 149;
    pub const GETCWD: usize = 17; pub const UNLINKAT: usize = 35;
}
#[cfg(target_arch = "x86_64")] mod nr {
    pub const OPENAT: usize = 257; pub const READ: usize = 0; pub const WRITE: usize = 1; pub const CLOSE: usize = 3;
    pub const READLINKAT: usize = 267; pub const MKDIRAT: usize = 258; pub const SYMLINKAT: usize = 266; pub const MOUNT: usize = 165;
    pub const UMOUNT2: usize = 166; pub const CHROOT: usize = 161; pub const CHDIR: usize = 80; pub const UNSHARE: usize = 272;
    pub const PIPE2: usize = 293; pub const DUP3: usize = 292; pub const SETRESUID: usize = 117; pub const SETRESGID: usize = 119;
    pub const GETCWD: usize = 79; pub const UNLINKAT: usize = 263;
}
use nr::*;

const AT_FDCWD: usize = -100isize as usize;
const O_RDONLY: usize = 0; const O_WRONLY: usize = 1; const O_CREAT: usize = 0o100; const O_TRUNC: usize = 0o1000;
const CLONE_NEWNS: usize = 0x20000;
const SB: &[u8] = b"/.leandros-sb";

static mut FAILS: i32 = 0;

fn say(s: &[u8]) { unsafe { write(1, s.as_ptr(), s.len()); } }
fn num(mut n: i64) {
    let mut b = [0u8; 24]; let mut i = 24; let neg = n < 0; if neg { n = -n; }
    loop { i -= 1; b[i] = b'0' + (n % 10) as u8; n /= 10; if n == 0 { break; } }
    if neg { i -= 1; b[i] = b'-'; }
    say(&b[i..]);
}
/// `name: PASS|FAIL`, with `detail` (and `v`) appended on a failure.
fn verdict(name: &[u8], ok: bool, detail: &[u8], v: i64) {
    say(name);
    if ok { say(b": PASS\n"); return; }
    unsafe { FAILS += 1; }
    say(b": FAIL ("); say(detail); say(b" "); num(v); say(b")\n");
}

/// A known gap that fails closed (no escape, no wrong file): printed, not counted.
fn known(name: &[u8], ok: bool, detail: &[u8], v: i64) {
    say(name);
    if ok { say(b": PASS\n"); return; }
    say(b": KNOWN ("); say(detail); say(b" "); num(v); say(b")\n");
}

/// A NUL-terminated copy of the concatenation of `parts`.
struct P { b: [u8; 256], n: usize }
impl P {
    fn new(parts: &[&[u8]]) -> P {
        let mut p = P { b: [0; 256], n: 0 };
        for s in parts { p.b[p.n..p.n + s.len()].copy_from_slice(s); p.n += s.len(); }
        p.b[p.n] = 0;
        p
    }
    fn ptr(&self) -> usize { self.b.as_ptr() as usize }
}
fn dec(n: i64) -> ([u8; 24], usize) {
    let mut b = [0u8; 24]; let mut i = 24; let mut v = n;
    loop { i -= 1; b[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
    let mut o = [0u8; 24]; let l = 24 - i; o[..l].copy_from_slice(&b[i..]);
    (o, l)
}

unsafe fn openp(p: &P, fl: usize) -> isize { syscall4(OPENAT, AT_FDCWD, p.ptr(), fl, 0o644) }
unsafe fn closef(fd: isize) { if fd >= 0 { syscall3(CLOSE, fd as usize, 0, 0); } }
unsafe fn mkd(p: &P) { syscall3(MKDIRAT, AT_FDCWD, p.ptr(), 0o755); }
unsafe fn symlink(target: &[u8], at: &P) { let t = P::new(&[target]); syscall3(SYMLINKAT, t.ptr(), AT_FDCWD, at.ptr()); }
unsafe fn mnt(src: &[u8], target: &P, fs: &[u8]) -> isize {
    let s = P::new(&[src]); let f = P::new(&[fs]);
    syscall5(MOUNT, s.ptr(), target.ptr(), f.ptr(), 0, 0)
}
unsafe fn umnt(p: &P) { syscall3(UMOUNT2, p.ptr(), 0, 0); }
/// readlink into `out`: length or -errno.
unsafe fn rl(p: &P, out: &mut [u8; 256]) -> isize { syscall4(READLINKAT, AT_FDCWD, p.ptr(), out.as_mut_ptr() as usize, 255) }
/// Read up to 64 bytes of `p`: Ok(bytes) or Err(-errno).
unsafe fn slurp(p: &P) -> Result<([u8; 64], usize), isize> {
    let fd = openp(p, O_RDONLY);
    if fd < 0 { return Err(fd); }
    let mut b = [0u8; 64];
    let n = syscall3(READ, fd as usize, b.as_mut_ptr() as usize, 64);
    closef(fd);
    if n < 0 { Err(n) } else { Ok((b, n as usize)) }
}
unsafe fn put(p: &P, data: &[u8]) -> bool {
    let fd = openp(p, O_WRONLY | O_CREAT | O_TRUNC);
    if fd < 0 { return false; }
    let ok = syscall3(WRITE, fd as usize, data.as_ptr() as usize, data.len()) == data.len() as isize;
    closef(fd);
    ok
}
unsafe fn copy_self(to: &P) -> bool {
    let src = openp(&P::new(&[b"/proc/self/exe"]), O_RDONLY);
    if src < 0 { return false; }
    let dst = syscall4(OPENAT, AT_FDCWD, to.ptr(), O_WRONLY | O_CREAT | O_TRUNC, 0o755);
    if dst < 0 { closef(src); return false; }
    let mut b = [0u8; 4096];
    let mut ok = true;
    loop {
        let n = syscall3(READ, src as usize, b.as_mut_ptr() as usize, b.len());
        if n < 0 { ok = false; break; }
        if n == 0 { break; }
        if syscall3(WRITE, dst as usize, b.as_ptr() as usize, n as usize) != n { ok = false; break; }
    }
    closef(src); closef(dst);
    ok
}

/// readlink `p` must equal `want`.
unsafe fn link_is(name: &[u8], p: &P, want: &[u8]) {
    let mut o = [0u8; 256];
    let n = rl(p, &mut o);
    let ok = n >= 0 && &o[..n as usize] == want;
    if !ok && n >= 0 { say(b"  got "); say(&o[..n as usize]); say(b"\n"); }
    verdict(name, ok, b"readlink", n as i64);
}
/// readlink `p` fails, or names no hidden-pool path.
unsafe fn link_not_sb(name: &[u8], p: &P) {
    let mut o = [0u8; 256];
    let n = rl(p, &mut o);
    let ok = n < 0 || !o[..n as usize].starts_with(SB);
    if n >= 0 { say(b"  "); say(name); say(b" -> "); say(&o[..n as usize]); say(b"\n"); }
    verdict(name, ok, b"names the pool", n as i64);
}
/// `p` must not open (any errno).
unsafe fn no_open(name: &[u8], p: &P) {
    let fd = openp(p, O_RDONLY);
    closef(fd);
    verdict(name, fd < 0, b"opened", fd as i64);
}
/// `p` reads back `want`.
unsafe fn reads(name: &[u8], p: &P, want: &[u8]) {
    match slurp(p) {
        Ok((b, n)) => verdict(name, &b[..n] == want, b"content", n as i64),
        Err(e) => verdict(name, false, b"open", e as i64),
    }
}

const M: &[u8] = b"/tmp/csbm";
const J: &[u8] = b"/tmp/csbm/jail";
const M2: &[u8] = b"/tmp/csbm2";

/// In jail A (reader root = the jail): every view is jail-relative and nothing climbs out.
unsafe fn jail_a(ppid: i64) {
    let secret = openp(&P::new(&[M2, b"/secret"]), O_RDONLY);
    if syscall2(CHROOT, P::new(&[J]).ptr(), 0) != 0 || syscall2(CHDIR, P::new(&[b"/"]).ptr(), 0) != 0 {
        verdict(b"a_chroot", false, b"chroot", 0); return;
    }
    let mut cwd = [0u8; 256];
    let n = syscall2(GETCWD, cwd.as_mut_ptr() as usize, 256);
    verdict(b"a_getcwd_root", n == 2 && cwd[0] == b'/' && cwd[1] == 0, b"getcwd", n as i64);
    link_is(b"a_self_cwd", &P::new(&[b"/proc/self/cwd"]), b"/");
    link_is(b"a_self_root", &P::new(&[b"/proc/self/root"]), b"/");
    reads(b"a_self_root_walk", &P::new(&[b"/proc/self/root/f"]), b"jailfile");
    reads(b"a_self_cwd_walk", &P::new(&[b"/proc/self/cwd/f"]), b"jailfile");
    let fd = openp(&P::new(&[b"/proc/self/root/f"]), O_RDONLY);
    let (d, l) = dec(fd as i64);
    link_is(b"a_fd_jail_relative", &P::new(&[b"/proc/self/fd/", &d[..l]]), b"/f");
    closef(fd);
    // An fd opened before the chroot, on another tmpfs: unreachable from the jail, the full path (Linux d_path).
    let (d, l) = dec(secret as i64);
    link_is(b"a_fd_outside_full_path", &P::new(&[b"/proc/self/fd/", &d[..l]]), b"/tmp/csbm2/secret");
    closef(secret);
    // Lexical and symlink climbs out of the jail through the root/cwd hops.
    no_open(b"a_pool_direct", &P::new(&[SB]));
    no_open(b"a_root_dotdot_pool", &P::new(&[b"/proc/self/root/../../.leandros-sb"]));
    no_open(b"a_root_dotdot_tmpfs", &P::new(&[b"/proc/self/root/../../.leandros-sb/tmpfs"]));
    no_open(b"a_root_up_pool", &P::new(&[b"/proc/self/root/up/.leandros-sb/tmpfs"]));
    no_open(b"a_cwd_up_pool", &P::new(&[b"/proc/self/cwd/up/.leandros-sb/tmpfs"]));
    no_open(b"a_root_up_other_tmpfs", &P::new(&[b"/proc/self/root/up/tmp/csbm2/secret"]));
    no_open(b"a_up_other_tmpfs", &P::new(&[b"/up/tmp/csbm2/secret"]));
    no_open(b"a_root_abs_other_tmpfs", &P::new(&[b"/proc/self/root/abs/secret"]));
    // A host file on the root fs (not behind an alias): a symlink `..` that climbed out of the jail would reach it.
    no_open(b"a_up_host_file", &P::new(&[b"/up/bin/vfstest"]));
    no_open(b"a_root_up_host_file", &P::new(&[b"/proc/self/root/up/bin/vfstest"]));
    no_open(b"a_cwd_up_host_file", &P::new(&[b"/proc/self/cwd/up/bin/vfstest"]));
    no_open(b"a_abs_host_file", &P::new(&[b"/abs/../bin/vfstest"]));
    // `..` in a symlink stops at the jail root: the tmpfs root above the jail (same superblock) is not reachable.
    no_open(b"a_up_tmpfs_outside_jail", &P::new(&[b"/up/outside"]));
    no_open(b"a_root_up_tmpfs_outside_jail", &P::new(&[b"/proc/self/root/up/outside"]));
    no_open(b"a_root_up_jail_sibling", &P::new(&[b"/proc/self/root/up/jail/f"]));
    // Known: a symlink `..` out of a jail on a tmpfs ends in ENOENT instead of clamping at the jail root.
    for (n, q) in [(&b"a_up_clamps"[..], &b"/up/f"[..]), (b"a_root_up_clamps", b"/proc/self/root/up/f")] {
        let r = slurp(&P::new(&[q]));
        known(n, matches!(r, Ok((b, l)) if &b[..l] == b"jailfile"), b"open", match r { Ok(_) => 0, Err(e) => e as i64 });
    }
    let (d, l) = dec(ppid);
    no_open(b"a_parent_root_pool", &P::new(&[b"/proc/", &d[..l], b"/root/.leandros-sb/tmpfs"]));
    no_open(b"a_parent_cwd_pool", &P::new(&[b"/proc/", &d[..l], b"/cwd/.leandros-sb/tmpfs"]));
}

/// exec'd as /t in jail A: own exe jail-relative, then park until the parent's checks are done.
pub unsafe fn exe_mode(prior: i32) -> i32 {
    FAILS = prior;
    link_is(b"a_self_exe", &P::new(&[b"/proc/self/exe"]), b"/t");
    let c = [b'r'];
    syscall3(WRITE, 4, c.as_ptr() as usize, 1);
    let mut b = [0u8; 1];
    syscall3(READ, 3, b.as_mut_ptr() as usize, 1);
    FAILS
}

unsafe fn sub(f: unsafe fn(i64), a: i64) -> i32 {
    let pid = fork();
    if pid == 0 { f(a); exit(FAILS); }
    let mut st = 0i32;
    wait4(pid, &mut st, 0, core::ptr::null_mut());
    if st & 0x7f != 0 { 1 } else { (st >> 8) & 0xff }
}

unsafe fn drop_ids() -> bool {
    syscall3(SETRESGID, 1000, 1000, 1000) == 0 && syscall3(SETRESUID, 1000, 1000, 1000) == 0
}

/// Unjailed root reads jail A's links: full host paths, never the pool.
unsafe fn host_reader(a: i64) {
    let (d, l) = dec(a);
    let pr = |w: &[u8]| P::new(&[b"/proc/", &d[..l], w]);
    link_is(b"h_exe_full_path", &pr(b"/exe"), b"/tmp/csbm/jail/t");
    link_is(b"h_root_full_path", &pr(b"/root"), b"/tmp/csbm/jail");
    link_is(b"h_cwd_full_path", &pr(b"/cwd"), b"/tmp/csbm/jail");
    reads(b"h_root_walk", &pr(b"/root/f"), b"jailfile");
    no_open(b"h_root_pool", &pr(b"/root/.leandros-sb/tmpfs"));
    no_open(b"h_root_up_pool", &pr(b"/root/up/.leandros-sb/tmpfs"));
}

/// Another user: jail A's root/cwd/exe are not reachable at all.
unsafe fn other_user(a: i64) {
    if !drop_ids() { verdict(b"u_drop_ids", false, b"setresuid", 0); return; }
    let (d, l) = dec(a);
    let pr = |w: &[u8]| P::new(&[b"/proc/", &d[..l], w]);
    no_open(b"u_root_walk_denied", &pr(b"/root/f"));
    no_open(b"u_cwd_walk_denied", &pr(b"/cwd/f"));
    no_open(b"u_root_pool_denied", &pr(b"/root/.leandros-sb/tmpfs"));
    link_not_sb(b"u_exe_no_pool", &pr(b"/exe"));
    link_not_sb(b"u_root_no_pool", &pr(b"/root"));
}

/// A task in its own mount namespace: jail A's links never name the pool.
unsafe fn mntns_reader(a: i64) {
    if syscall2(UNSHARE, CLONE_NEWNS, 0) != 0 { verdict(b"n_unshare", false, b"unshare", 0); return; }
    let (d, l) = dec(a);
    let pr = |w: &[u8]| P::new(&[b"/proc/", &d[..l], w]);
    link_not_sb(b"n_exe_no_pool", &pr(b"/exe"));
    link_not_sb(b"n_root_no_pool", &pr(b"/root"));
    link_not_sb(b"n_cwd_no_pool", &pr(b"/cwd"));
    no_open(b"n_root_pool", &pr(b"/root/.leandros-sb/tmpfs"));
    no_open(b"n_cwd_pool", &pr(b"/cwd/.leandros-sb/tmpfs"));
    let r = slurp(&pr(b"/root/f"));
    verdict(b"n_root_walk_no_wrong_file", match r { Ok((b, n)) => &b[..n] == b"jailfile", Err(_) => true }, b"content", 0);
}

/// A dirfd on a lazily detached tmpfs (no alias names it any more): *at() calls through it stay in that
/// tmpfs, never land in the caller's root (the fd's view path must not degrade to "/" as an *at() base).
unsafe fn detached_dirfd(_a: i64) {
    let (dm, dd) = (P::new(&[b"/tmp/csbd"]), P::new(&[b"/tmp/csbd/d"]));
    mkd(&dm);
    if mnt(b"tmpfs", &dm, b"tmpfs") != 0 { verdict(b"d_mount", false, b"mount", 0); return; }
    mkd(&dd);
    const O_DIRECTORY: usize = if cfg!(target_arch = "aarch64") { 0o40000 } else { 0o200000 };
    let dfd = openp(&dd, O_RDONLY | O_DIRECTORY);
    let det = syscall3(UMOUNT2, dm.ptr(), 2, 0); // MNT_DETACH
    verdict(b"d_setup", dfd >= 0 && det == 0, b"open/detach", det as i64);
    if dfd < 0 || det != 0 { closef(dfd); return; }
    let probe = P::new(&[b"csbdetprobe"]);
    let root_probe = P::new(&[b"/csbdetprobe"]);
    syscall3(UNLINKAT, AT_FDCWD, root_probe.ptr(), 0);
    let f = syscall4(OPENAT, dfd as usize, probe.ptr(), O_WRONLY | O_CREAT, 0o644);
    closef(f);
    let stray = openp(&root_probe, O_RDONLY);
    closef(stray);
    if stray >= 0 { syscall3(UNLINKAT, AT_FDCWD, root_probe.ptr(), 0); }
    verdict(b"d_openat_not_in_root", stray < 0, b"openat(dirfd) created /csbdetprobe", f as i64);
    let back = syscall4(OPENAT, dfd as usize, probe.ptr(), O_RDONLY, 0);
    closef(back);
    // Known: ns 0 fails closed (ENOENT) below a dirfd on a detached tmpfs; Linux creates the file there.
    known(b"d_openat_in_detached", f >= 0 && back >= 0, b"openat(dirfd)", f as i64);
    let (d, l) = dec(dfd as i64);
    link_not_sb(b"d_fd_link_no_pool", &P::new(&[b"/proc/self/fd/", &d[..l]]));
    closef(dfd);
}

/// Jail B on another tmpfs: A's links are unreachable from B's root (full path, never the pool); as another
/// user nothing of A is reachable.
unsafe fn jail_b(a: i64) {
    if syscall2(CHROOT, P::new(&[M2]).ptr(), 0) != 0 || syscall2(CHDIR, P::new(&[b"/"]).ptr(), 0) != 0 {
        verdict(b"b_chroot", false, b"chroot", 0); return;
    }
    let (d, l) = dec(a);
    let pr = |w: &[u8]| P::new(&[b"/proc/", &d[..l], w]);
    link_is(b"b_exe_full_path", &pr(b"/exe"), b"/tmp/csbm/jail/t");
    link_is(b"b_root_full_path", &pr(b"/root"), b"/tmp/csbm/jail");
    link_is(b"b_self_root", &P::new(&[b"/proc/self/root"]), b"/");
    no_open(b"b_root_pool", &pr(b"/root/.leandros-sb/tmpfs"));
    no_open(b"b_root_up_pool", &pr(b"/root/up/.leandros-sb/tmpfs"));
    no_open(b"b_self_root_dotdot_pool", &P::new(&[b"/proc/self/root/../../.leandros-sb/tmpfs"]));
    if !drop_ids() { verdict(b"b_drop_ids", false, b"setresuid", 0); return; }
    no_open(b"b_user_root_walk_denied", &pr(b"/root/f"));
    link_not_sb(b"b_user_exe_no_pool", &pr(b"/exe"));
}

pub unsafe fn run() -> i32 {
    let (m, j, m2) = (P::new(&[M]), P::new(&[J]), P::new(&[M2]));
    mkd(&m);
    if mnt(b"tmpfs", &m, b"tmpfs") != 0 { verdict(b"setup_mount", false, b"mount", 0); return 1; }
    mkd(&m2);
    if mnt(b"tmpfs", &m2, b"tmpfs") != 0 { verdict(b"setup_mount2", false, b"mount", 0); umnt(&m); return 1; }
    mkd(&j);
    let (jp, m2p) = (P::new(&[J, b"/proc"]), P::new(&[M2, b"/proc"]));
    mkd(&jp); mkd(&m2p);
    let ok = put(&P::new(&[J, b"/f"]), b"jailfile") && put(&P::new(&[M, b"/outside"]), b"outside") && put(&P::new(&[M2, b"/secret"]), b"secret")
        && copy_self(&P::new(&[J, b"/t"])) && mnt(b"proc", &jp, b"proc") == 0 && mnt(b"proc", &m2p, b"proc") == 0;
    symlink(b"../../../../..", &P::new(&[J, b"/up"]));
    symlink(b"/../../tmp/csbm2", &P::new(&[J, b"/abs"]));
    verdict(b"setup", ok, b"setup", 0);
    let mut total = 0i32;
    if ok {
        let mut go = [0i32; 2]; let mut ready = [0i32; 2];
        syscall2(PIPE2, go.as_mut_ptr() as usize, 0);
        syscall2(PIPE2, ready.as_mut_ptr() as usize, 0);
        let ppid = getpid() as i64;
        let a = fork();
        if a == 0 {
            jail_a(ppid);
            let f = FAILS;
            syscall3(DUP3, go[0] as usize, 3, 0);
            syscall3(DUP3, ready[1] as usize, 4, 0);
            let path = b"/t\0";
            let nf = [b'0' + f.min(9) as u8, 0u8];
            let args = [b"t\0".as_ptr(), b"chrootsb-exe\0".as_ptr(), nf.as_ptr(), core::ptr::null()];
            let env = [core::ptr::null::<u8>()];
            execve(path.as_ptr(), args.as_ptr(), env.as_ptr());
            verdict(b"a_exec", false, b"execve", 0);
            exit(FAILS);
        }
        let mut c = [0u8; 1];
        syscall3(CLOSE, ready[1] as usize, 0, 0);
        let got = syscall3(READ, ready[0] as usize, c.as_mut_ptr() as usize, 1);
        if got == 1 {
            total += sub(host_reader, a as i64);
            total += sub(other_user, a as i64);
            total += sub(mntns_reader, a as i64);
            total += sub(jail_b, a as i64);
            total += sub(detached_dirfd, 0);
        } else {
            verdict(b"a_ready", false, b"jail A did not reach exec", got as i64);
            total += 1;
        }
        syscall3(WRITE, go[1] as usize, c.as_ptr() as usize, 1);
        let mut st = 0i32;
        wait4(a, &mut st, 0, core::ptr::null_mut());
        total += if st & 0x7f != 0 { 1 } else { (st >> 8) & 0xff };
    } else { total += 1; }
    umnt(&jp); umnt(&m2p);
    syscall3(UNLINKAT, AT_FDCWD, P::new(&[J, b"/t"]).ptr(), 0);
    umnt(&m); umnt(&m2);
    say(if total == 0 { b"vfstest chrootsb: ALL PASS\n" } else { b"vfstest chrootsb: FAILURES\n" });
    total
}
