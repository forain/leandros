//! outdir — paths below a directory descriptor that no name in the caller's mount tree leads to:
//!
//!  a. opened before pivot_root, on a read-only mount that went with the old root;
//!  b. opened before a chroot;
//!  c. opened in a mount namespace that is gone, also while a new namespace exists;
//!  d. in another live mount namespace, by a caller in the first one.
//!
//! Mounts below the directory: a tmpfs over `cov` (file `f`: T instead of M), a read-only bind over `ro`.
//!
//! Symlinks below it work as on Linux: an absolute one leads to the caller's root, `..` stays in the caller's namespace, and the
//! flags of the mount a path ends on count. Files that exist in only one of the trees tell where a call went.
//! A link of another user in a sticky directory is not followed as the last component (on Linux with fs.protected_symlinks=1).
//! `exectest outdir [dir]`; needs root (or a user namespace) and /proc.

use super::*;

pub mod mvmount;

const FD: i64 = 9;
const AT_FDCWD: i64 = -100;
const O_RDWR: i64 = 2;
const EROFS: i64 = 30;
const MS_RDONLY: u64 = 1;
const MS_REMOUNT: u64 = 32;
const MS_BIND: u64 = 4096;
const MS_REC: u64 = 0x4000;
const MS_PRIVATE: u64 = 0x40000;
const CLONE_NEWNS: i64 = 0x20000;
const CLONE_NEWUSER: i64 = 0x10000000;

#[cfg(target_arch = "x86_64")]
mod nr {
    pub const OPENAT: i64 = 257; pub const MKDIRAT: i64 = 258; pub const MKNODAT: i64 = 259; pub const FCHOWNAT: i64 = 260;
    pub const NEWFSTATAT: i64 = 262; pub const UNLINKAT: i64 = 263; pub const RENAMEAT2: i64 = 316; pub const LINKAT: i64 = 265;
    pub const SYMLINKAT: i64 = 266; pub const READLINKAT: i64 = 267; pub const FCHMODAT: i64 = 268; pub const FACCESSAT: i64 = 269;
    pub const UTIMENSAT: i64 = 280; pub const NAME_TO_HANDLE_AT: i64 = 303; pub const EXECVEAT: i64 = 322; pub const STATX: i64 = 332;
    pub const OPENAT2: i64 = 437; pub const INOTIFY_INIT1: i64 = 294; pub const INOTIFY_ADD_WATCH: i64 = 254; pub const SOCKET: i64 = 41;
    pub const CONNECT: i64 = 42; pub const BIND: i64 = 49; pub const LISTEN: i64 = 50; pub const PIVOT_ROOT: i64 = 155;
    pub const CHROOT: i64 = 161; pub const CHDIR: i64 = 80; pub const UMOUNT2: i64 = 166; pub const UNSHARE: i64 = 272;
    pub const CLONE: i64 = 56; pub const STATFS: i64 = 137; pub const TRUNCATE: i64 = 76; pub const GETXATTR: i64 = 191;
}
#[cfg(target_arch = "aarch64")]
mod nr {
    pub const OPENAT: i64 = 56; pub const MKDIRAT: i64 = 34; pub const MKNODAT: i64 = 33; pub const FCHOWNAT: i64 = 54;
    pub const NEWFSTATAT: i64 = 79; pub const UNLINKAT: i64 = 35; pub const RENAMEAT2: i64 = 276; pub const LINKAT: i64 = 37;
    pub const SYMLINKAT: i64 = 36; pub const READLINKAT: i64 = 78; pub const FCHMODAT: i64 = 53; pub const FACCESSAT: i64 = 48;
    pub const UTIMENSAT: i64 = 88; pub const NAME_TO_HANDLE_AT: i64 = 264; pub const EXECVEAT: i64 = 281; pub const STATX: i64 = 291;
    pub const OPENAT2: i64 = 437; pub const INOTIFY_INIT1: i64 = 26; pub const INOTIFY_ADD_WATCH: i64 = 27; pub const SOCKET: i64 = 198;
    pub const CONNECT: i64 = 203; pub const BIND: i64 = 200; pub const LISTEN: i64 = 201; pub const PIVOT_ROOT: i64 = 41;
    pub const CHROOT: i64 = 51; pub const CHDIR: i64 = 49; pub const UMOUNT2: i64 = 39; pub const UNSHARE: i64 = 97;
    pub const CLONE: i64 = 220; pub const STATFS: i64 = 43; pub const TRUNCATE: i64 = 45; pub const GETXATTR: i64 = 8;
}

static mut FAILS: c_int = 0;
static mut DIR: [u8; 64] = [0; 64];
/// There are links of another user (no such user in a namespace with one).
static mut STICKY: bool = false;

/// The concatenation of `parts` (each up to a NUL), NUL-terminated.
struct P([u8; 1024]);
impl P {
    fn new(parts: &[&[u8]]) -> P {
        let mut p = P([0; 1024]);
        let mut n = 0;
        for s in parts { for &c in s.iter().take_while(|&&c| c != 0) { p.0[n] = c; n += 1; } }
        p
    }
    fn p(&self) -> *const u8 { self.0.as_ptr() }
}
/// The test directory.
unsafe fn dir() -> &'static [u8] { &*core::ptr::addr_of!(DIR) }
/// `n` in the directory that every tree has at the same path.
unsafe fn mark(root: &[u8], n: &[u8]) -> P { P::new(&[root, dir(), b"/mark", n]) }

unsafe fn check(name: &[&[u8]], ok: bool, got: i64) {
    let n = P::new(name);
    let l = n.0.iter().position(|&c| c == 0).unwrap_or(0);
    if !report(&n.0[..l + 1], ok) {
        FAILS += 1;
        let mut t = *b"  got -0000\0";
        let mut v = got.unsigned_abs();
        if got >= 0 { t[6] = b' '; }
        for i in (7..11).rev() { t[i] = b'0' + (v % 10) as u8; v /= 10; }
        puts(t.as_ptr());
    }
}
unsafe fn put(p: &P, data: &[u8]) -> bool {
    let fd = open(p.p(), O_WRONLY | O_CREAT | O_TRUNC, 0o644);
    if fd < 0 { return false; }
    let ok = write(fd, data.as_ptr(), data.len()) == data.len() as isize;
    close(fd);
    ok
}
/// Directory `p` with the ones above it.
unsafe fn mkdirs(p: &P) {
    let mut q = P([0; 1024]);
    for i in 0..1024 {
        if (p.0[i] == b'/' || p.0[i] == 0) && i > 0 { mkdir(q.p(), 0o755); }
        if p.0[i] == 0 { break; }
        q.0[i] = p.0[i];
    }
}
unsafe fn exists(p: &P) -> bool { syscall(nr::FACCESSAT, AT_FDCWD, p.p(), 0i64) == 0 }

/// Path `name` below the descriptor: by its number, or through its /proc link.
struct Below { fd: i64, p: P }
fn below(proc: bool, name: &[u8]) -> Below {
    if proc { Below { fd: AT_FDCWD, p: P::new(&[b"/proc/self/fd/9/", name]) } } else { Below { fd: FD, p: P::new(&[name]) } }
}
/// The first byte of a file, or -errno.
unsafe fn first(b: &Below, how2: bool) -> i64 {
    let fd = if how2 {
        let how = [0u64; 3];
        syscall(nr::OPENAT2, b.fd, b.p.p(), how.as_ptr(), 24i64)
    } else { syscall(nr::OPENAT, b.fd, b.p.p(), 0i64, 0i64) } as i64;
    if fd < 0 { return fd; }
    let mut c = 0u8;
    let n = read(fd as c_int, &mut c, 1);
    close(fd as c_int);
    if n == 1 { c as i64 } else { 0 }
}

/// Where symlinks below the descriptor lead. `own`: the first byte of the file in the caller's root; `up`: of the one that
/// enough `..` lead to, None for any but that of the first root.
unsafe fn test_links(case: &[u8], own: u8, proc: bool, up: Option<u8>) {
    let how: &[u8] = if proc { b"_proc" } else { b"" };
    let r = first(&below(proc, b"f"), false);
    check(&[case, how, b"_plain"], r == b'M' as i64, r);
    let r = first(&below(proc, b"e"), false);
    check(&[case, how, b"_relative_link"], r == b'M' as i64, r);
    let r = first(&below(proc, b"a/who"), false);
    check(&[case, how, b"_absolute_link_own_root"], r == own as i64, r);
    let r = first(&below(proc, b"w"), false);
    check(&[case, how, b"_absolute_final_link_own_root"], r == own as i64, r);
    let r = first(&below(proc, b"a/who"), true);
    check(&[case, how, b"_openat2_own_root"], r == own as i64, r);
    // A mount that is gone has nothing above it. One that is still there has, on Linux.
    let r = first(&below(proc, b"u/who"), false);
    check(&[case, how, b"_dotdot_link_stays_inside"], up.map_or(r != b'H' as i64, |c| r == c as i64), r);
    if STICKY {
        for how2 in [false, true] {
            let r = first(&below(proc, b"st/l"), how2);
            check(&[case, how, b"_sticky_link_of_another_user", if how2 { b"_openat2" } else { b"" }], r == -13, r);
        }
        let r = first(&below(proc, b"st/own"), false);
        check(&[case, how, b"_sticky_link_of_dir_owner"], r == b'M' as i64, r);
        let r = first(&below(proc, b"st/up/f"), false);
        check(&[case, how, b"_sticky_link_on_the_way"], r == b'M' as i64, r);
    }
    if own == b'H' { return; }
    let r = first(&below(proc, b"a/h"), false);
    check(&[case, how, b"_first_root_not_seen"], r == -(ENOENT as i64), r);
}

/// A name that leads through the descriptor, one of /proc, again and again: each time counts like a symlink.
unsafe fn test_chain(case: &[u8]) {
    for (rounds, name) in [(3, b"_short_chain".as_slice()), (60, b"_long_chain_eloop")] {
        let mut b = below(false, b"");
        for i in 0..rounds { b.p.0[i * 10..i * 10 + 10].copy_from_slice(b"self/fd/9/"); }
        b.p.0[rounds * 10..rounds * 10 + 9].copy_from_slice(b"self/stat");
        let r = first(&b, false);
        check(&[case, name], if rounds == 3 { r > b'0' as i64 && r <= b'9' as i64 } else { r == -(ELOOP as i64) }, r);
    }
}

/// The mounts over `cov` and `ro` in directory `d`.
unsafe fn cover(d: &P) -> bool {
    let (c, r) = (P::new(&[&d.0, b"/cov"]), P::new(&[&d.0, b"/ro"]));
    mount(b"none\0".as_ptr(), c.p(), b"tmpfs\0".as_ptr(), 0, b"mode=755\0".as_ptr()) == 0 && put(&P::new(&[&c.0, b"/f"]), b"T")
        && bind(&r, &r, 0) && mount(core::ptr::null(), r.p(), core::ptr::null(), MS_BIND | MS_REMOUNT | MS_RDONLY, core::ptr::null()) == 0
}
/// Below a directory with those mounts. They are reached, or (`gone`) only stay in the way: ENOENT.
unsafe fn test_covers(case: &[u8], gone: bool) {
    for proc in [false, true] {
        let how: &[u8] = if proc { b"_proc" } else { b"" };
        let r = first(&below(proc, b"f"), false);
        check(&[case, how, b"_file_beside_mounts"], r == b'M' as i64, r);
        for (n, w) in [(b"cov/f".as_slice(), b"_mount_below".as_slice()), (b"lc", b"_mount_below_by_link")] {
            let r = first(&below(proc, n), false);
            check(&[case, how, w], r == if gone { -(ENOENT as i64) } else { b'T' as i64 }, r);
        }
        let b = below(proc, b"ro/f");
        let r = syscall(nr::OPENAT, b.fd, b.p.p(), O_RDWR, 0i64) as i64;
        if r >= 0 { close(r as c_int); }
        check(&[case, how, b"_read_only_bind_below"], r == if gone { -(ENOENT as i64) } else { -EROFS }, r);
    }
}
/// A child that shares the descriptors runs `f` in namespaces of its own, where the mounts it finds are locked.
unsafe fn in_child(ns: i64, f: impl FnOnce() -> bool) -> c_int {
    let pid = syscall(nr::CLONE, 0x400i64 | 17, 0i64, 0i64, 0i64, 0i64);
    if pid == 0 {
        let ok = syscall(nr::UNSHARE, ns) == 0 && f();
        _exit(!ok as c_int);
    }
    let mut st = -1;
    waitpid(pid as pid_t, &mut st, 0);
    st
}

/// Every call that takes a path, through the symlink `a` to a directory of the caller's root. File `c` exists only there.
unsafe fn test_calls(case: &[u8], proc: bool) {
    let how: &[u8] = if proc { b"_proc_" } else { b"_" };
    let (c, d) = (below(proc, b"a/c"), if proc { AT_FDCWD } else { FD });
    let c = c.p.p();
    let ck = |n: &[u8], r: i64, want: i64| check(&[case, how, n], r == want, r);
    let mut buf = [0u64; 64];
    let b = buf.as_mut_ptr();
    let times = [0u64; 4];
    ck(b"fstatat", syscall(nr::NEWFSTATAT, d, c, b, 0i64), 0);
    ck(b"statx", syscall(nr::STATX, d, c, 0i64, 0x7ffi64, b), 0);
    ck(b"faccessat", syscall(nr::FACCESSAT, d, c, 0i64), 0);
    ck(b"fchmodat", syscall(nr::FCHMODAT, d, c, 0o600i64), 0);
    ck(b"fchownat", syscall(nr::FCHOWNAT, d, c, 0i64, 0i64, 0i64), 0);
    ck(b"utimensat", syscall(nr::UTIMENSAT, d, c, times.as_ptr(), 0i64), 0);
    ck(b"execveat_eacces", syscall(nr::EXECVEAT, d, c, [c, core::ptr::null()].as_ptr(), ENVP.as_ptr(), 0i64), -(EACCES as i64));
    *(b as *mut u32) = 0; // no room: EOVERFLOW once the file is found
    let r = syscall(nr::NAME_TO_HANDLE_AT, d, c, b, b.add(32), 0x400i64) as i64;
    check(&[case, how, b"name_to_handle_at"], r == -75 || r == -95, r);
    let l = below(proc, b"a");
    let r = syscall(nr::READLINKAT, d, l.p.p(), b, 512i64);
    let want = mark(b"", b"");
    let n = want.0.iter().position(|&x| x == 0).unwrap_or(0);
    check(&[case, how, b"readlinkat"], r == n as i64 && core::slice::from_raw_parts(b as *const u8, n) == &want.0[..n], r as i64);
    ck(b"mkdirat", syscall(nr::MKDIRAT, d, below(proc, b"a/md").p.p(), 0o755i64), 0);
    ck(b"mknodat", syscall(nr::MKNODAT, d, below(proc, b"a/ff").p.p(), 0o010644i64, 0i64), 0);
    ck(b"symlinkat", syscall(nr::SYMLINKAT, b"x\0".as_ptr(), d, below(proc, b"a/sl").p.p()), 0);
    ck(b"linkat", syscall(nr::LINKAT, d, c, d, below(proc, b"a/lk").p.p(), 0i64), 0);
    ck(b"renameat2", syscall(nr::RENAMEAT2, d, below(proc, b"a/lk").p.p(), d, below(proc, b"a/rn").p.p(), 0i64), 0);
    let r = syscall(nr::OPENAT, d, below(proc, b"n").p.p(), O_RDWR | O_CREAT as i64, 0o644i64);
    if r >= 0 { close(r as c_int); }
    check(&[case, how, b"create_through_link"], r >= 0, r as i64);
    let r = syscall(nr::OPENAT, d, below(proc, b"g").p.p(), O_RDWR | O_CREAT as i64, 0o644i64);
    if r >= 0 { close(r as c_int); }
    ck(b"read_only_mount_erofs", r, -EROFS);
    for n in [b"/md".as_slice(), b"/ff", b"/sl", b"/rn", b"/new"] {
        // sl is a dangling link: its own name counts.
        let r = syscall(nr::NEWFSTATAT, AT_FDCWD, mark(b"", n).p(), b, 0x100i64);
        check(&[case, how, b"made_in_own_root", b"_", &n[1..]], r == 0, r as i64);
    }
    ck(b"unlinkat", syscall(nr::UNLINKAT, d, below(proc, b"a/rn").p.p(), 0i64), 0);
    ck(b"unlinkat_dir", syscall(nr::UNLINKAT, d, below(proc, b"a/md").p.p(), 0x200i64), 0);
    for n in [b"/ff".as_slice(), b"/sl", b"/new"] { unlink(mark(b"", n).p()); }
    if !proc { return; }
    ck(b"statfs", syscall(nr::STATFS, c, b), 0);
    ck(b"truncate", syscall(nr::TRUNCATE, c, 1i64), 0);
    let r = syscall(nr::GETXATTR, c, b"user.none\0".as_ptr(), b, 8i64) as i64;
    check(&[case, how, b"getxattr"], r == -61 || r == -95, r);
    let i = syscall(nr::INOTIFY_INIT1, 0i64);
    let r = syscall(nr::INOTIFY_ADD_WATCH, i as i64, c, 2i64);
    check(&[case, how, b"inotify_add_watch"], r >= 0, r as i64);
    close(i as c_int);
    let mut sa = [0u8; 110];
    sa[0] = 1;
    let so = below(true, b"a/so");
    for (i, &x) in so.p.0.iter().take_while(|&&x| x != 0).enumerate() { sa[2 + i] = x; }
    let s = syscall(nr::SOCKET, 1i64, 1i64, 0i64) as i64;
    ck(b"unix_bind", syscall(nr::BIND, s, sa.as_ptr(), 110i64), 0);
    check(&[case, how, b"unix_node_in_own_root"], exists(&mark(b"", b"/so")), 0);
    syscall(nr::LISTEN, s, 1i64);
    let s2 = syscall(nr::SOCKET, 1i64, 1i64, 0i64) as i64;
    ck(b"unix_connect", syscall(nr::CONNECT, s2, sa.as_ptr(), 110i64), 0);
    close(s as c_int);
    close(s2 as c_int);
    unlink(mark(b"", b"/so").p());
}

unsafe fn open_nine(p: &P) -> bool {
    let fd = open(p.p(), O_RDONLY);
    if fd < 0 { return false; }
    if fd as i64 == FD { return true; }
    let ok = dup2(fd, FD as c_int) as i64 == FD;
    close(fd);
    ok
}
unsafe fn bind(src: &P, dst: &P, flags: u64) -> bool { mount(src.p(), dst.p(), core::ptr::null(), MS_BIND | flags, core::ptr::null()) == 0 }

/// The process that leaves the first root. Exit status: failures.
unsafe fn inner() -> c_int {
    let none = core::ptr::null();
    let d = dir();
    let (root, ro) = (P::new(&[d, b"/r"]), P::new(&[d, b"/m"]));
    let src = P::new(&[d, b"/s"]);
    let staged = syscall(nr::UNSHARE, CLONE_NEWNS) == 0
        && mount(none, b"/\0".as_ptr(), none, MS_REC | MS_PRIVATE, none) == 0
        && bind(&root, &root, 0)
        && bind(&src, &ro, 0)
        && mount(none, ro.p(), none, MS_BIND | MS_REMOUNT | MS_RDONLY, none) == 0
        && bind(&src, &P::new(&[&root.0, b"/out"]), 0)
        && bind(&P::new(&[b"/proc"]), &P::new(&[&root.0, b"/proc"]), MS_REC)
        && bind(&P::new(&[b"/proc"]), &P::new(&[&root.0, b"/j/proc"]), MS_REC)
        && bind(&P::new(&[b"/proc"]), &P::new(&[&root.0, b"/pd"]), MS_REC)
        && bind(&P::new(&[&src.0, b"/d/f"]), &P::new(&[&root.0, b"/pd/uptime"]), 0)
        && cover(&P::new(&[&root.0, b"/out/d"]))
        && mount(b"none\0".as_ptr(), P::new(&[&ro.0, b"/d/cov"]).p(), b"tmpfs\0".as_ptr(), 0, none) == 0
        && open_nine(&P::new(&[&ro.0, b"/d"]))
        && syscall(nr::PIVOT_ROOT, root.p(), P::new(&[&root.0, b"/old"]).p()) == 0
        && syscall(nr::CHDIR, b"/\0".as_ptr()) == 0
        && syscall(nr::UMOUNT2, b"/old\0".as_ptr(), 2i64) == 0;
    check(&[b"outdir_stage"], staged, *__errno_location() as i64);
    if !staged { return FAILS; }
    for proc in [false, true] {
        test_links(b"detached", b'C', proc, Some(b'M'));
        test_calls(b"detached", proc);
        let r = first(&below(proc, b"lo/x"), false);
        check(&[b"detached", if proc { b"_proc" } else { b"" }, b"_link_to_itself_eloop"], r == -(ELOOP as i64), r);
        // A mount that was not locked went with the one below it.
        let r = first(&below(proc, b"cov/f"), false);
        check(&[b"detached", if proc { b"_proc" } else { b"" }, b"_mount_below_gone"], r == b'M' as i64, r);
    }

    // A child that shares the descriptors opens the directory in a namespace of its own, and is gone.
    let mut st = in_child(CLONE_NEWNS, || open_nine(&P::new(&[b"/out/d"])));
    check(&[b"dead_ns_stage"], st == 0, st as i64);
    for proc in [false, true] { test_links(b"dead_ns", b'C', proc, Some(b'M')); }
    // A new namespace, where another file system covers the place of the directory.
    let (mut up, mut end) = ([-1; 2], [-1; 2]);
    pipe(up.as_mut_ptr());
    pipe(end.as_mut_ptr());
    let pid = fork();
    if pid == 0 {
        close(end[1]);
        let mut b = (syscall(nr::UNSHARE, CLONE_NEWNS) == 0
            && mount(none, b"/\0".as_ptr(), none, MS_REC | MS_PRIVATE, none) == 0
            && mount(b"none\0".as_ptr(), b"/out\0".as_ptr(), b"tmpfs\0".as_ptr(), 0, none) == 0) as u8;
        write(up[1], &b, 1);
        read(end[0], &mut b, 1);
        _exit(0);
    }
    close(up[1]);
    let mut b = 0u8;
    read(up[0], &mut b, 1);
    check(&[b"new_ns_stage"], b == 1, b as i64);
    for proc in [false, true] { test_links(b"new_ns", b'C', proc, Some(b'M')); }
    close(end[1]);
    waitpid(pid, &mut st, 0);
    for fd in [up[0], end[0]] { close(fd); }

    // The mounts are locked in a namespace of another user namespace: they stay where they are when it is gone.
    let st = in_child(CLONE_NEWUSER | CLONE_NEWNS, || open_nine(&P::new(&[b"/out/d"])));
    check(&[b"dead_ns_locked_stage"], st == 0, st as i64);
    test_covers(b"dead_ns_locked", true);
    in_child(CLONE_NEWNS, || true); // (another namespace is made)
    test_covers(b"dead_ns_locked_later", true);
    let before = FAILS;
    let st = in_child(CLONE_NEWUSER | CLONE_NEWNS, || {
        let j = P::new(&[b"/j"]);
        // The errno of the first step that fails, plus 1000 for each step before it.
        let steps: [&dyn Fn() -> bool; 6] = [
            &|| mount(core::ptr::null(), b"/\0".as_ptr(), core::ptr::null(), MS_REC | MS_PRIVATE, core::ptr::null()) == 0,
            &|| open_nine(&P::new(&[b"/out/d"])),
            &|| bind(&j, &j, MS_REC),
            &|| syscall(nr::PIVOT_ROOT, j.p(), b"/j/proc\0".as_ptr()) == 0,
            &|| syscall(nr::CHDIR, b"/\0".as_ptr()) == 0,
            &|| syscall(nr::UMOUNT2, b"/proc\0".as_ptr(), 2i64) == 0,
        ];
        let bad = steps.iter().position(|s| !s());
        let ok = bad.is_none();
        check(&[b"detached_locked_tree"], ok, bad.map_or(0, |i| i as i64 * 1000 + *__errno_location() as i64));
        if ok { test_covers(b"detached_locked", true); }
        ok && FAILS == before
    });
    check(&[b"detached_locked_stage"], st == 0, st as i64);

    let before = FAILS;
    let st = in_child(0, || {
        if open_nine(&P::new(&[b"/pd"])) && syscall(nr::CHROOT, b"/j\0".as_ptr()) == 0 { test_chain(b"chroot"); FAILS == before } else { false }
    });
    check(&[b"chroot_chain_stage"], st == 0, st as i64);
    let ok = open_nine(&P::new(&[b"/out/d"])) && syscall(nr::CHROOT, b"/j\0".as_ptr()) == 0 && syscall(nr::CHDIR, b"/\0".as_ptr()) == 0;
    check(&[b"chroot_stage"], ok, 0);
    if !ok { return FAILS; }
    for proc in [false, true] { test_links(b"chroot", b'J', proc, Some(b'C')); }
    test_covers(b"chroot", false);
    let r = first(&below(false, b"../../pd/uptime"), false);
    check(&[b"chroot_proc_file_covered"], r == b'M' as i64, r);
    FAILS
}

/// A child with a tree of its own; the caller stays in the first one.
unsafe fn other_ns() {
    let none = core::ptr::null();
    let d = dir();
    let (mut up, mut end) = ([-1; 2], [-1; 2]);
    pipe(up.as_mut_ptr());
    pipe(end.as_mut_ptr());
    let pid = fork();
    if pid == 0 {
        close(end[1]);
        let mut b = (syscall(nr::UNSHARE, CLONE_NEWNS) == 0
            && mount(none, b"/\0".as_ptr(), none, MS_REC | MS_PRIVATE, none) == 0
            && bind(&P::new(&[d, b"/s"]), &P::new(&[d, b"/m"]), 0)
            && cover(&P::new(&[d, b"/m/d"]))
            && bind(&mark(&P::new(&[d, b"/r"]).0, b""), &mark(b"", b""), 0)
            && syscall(nr::CHDIR, P::new(&[d, b"/m/d"]).p()) == 0) as u8;
        write(up[1], &b, 1);
        read(end[0], &mut b, 1);
        _exit(0);
    }
    close(up[1]);
    let mut b = 0u8;
    read(up[0], &mut b, 1);
    let mut n = [0u8; 12];
    let (mut i, mut v) = (11, pid);
    while v > 0 { i -= 1; n[i] = b'0' + (v % 10) as u8; v /= 10; }
    let ok = b == 1 && open_nine(&P::new(&[b"/proc/", &n[i..], b"/root", d, b"/m/d"]));
    check(&[b"other_ns_stage"], ok, b as i64);
    if ok {
        for proc in [false, true] { test_links(b"other_ns", b'H', proc, Some(b'C')); }
        test_covers(b"other_ns", false);
        // The interpreter opens the script by a name that leads there.
        let pid = fork();
        if pid == 0 {
            let s = b"sc\0".as_ptr();
            syscall(nr::EXECVEAT, FD, s, [s, core::ptr::null()].as_ptr(), ENVP.as_ptr(), 0i64);
            _exit(1);
        }
        let mut st = -1;
        waitpid(pid, &mut st, 0);
        check(&[b"other_ns_script"], wifexited(st) && wexitstatus(st) == 7, st as i64);
    }
    if ok && open_nine(&P::new(&[b"/proc/", &n[i..], b"/root/proc"])) { test_chain(b"other_ns"); }
    // By its working directory: as a path, as a descriptor, and as the caller's own one, which is refused or the same place.
    let cwd = P::new(&[b"/proc/", &n[i..], b"/cwd"]);
    let r = first(&Below { fd: AT_FDCWD, p: P::new(&[&cwd.0, b"/cov/f"]) }, false);
    check(&[b"other_ns_cwd_path"], r == b'T' as i64, r);
    let ok = ok && open_nine(&cwd);
    check(&[b"other_ns_cwd_stage"], ok, *__errno_location() as i64);
    if ok {
        for proc in [false, true] { test_links(b"other_ns_cwd", b'H', proc, Some(b'C')); }
        test_covers(b"other_ns_cwd", false);
    }
    let st = in_child(0, || syscall(nr::CHDIR, cwd.p()) != 0 || first(&Below { fd: AT_FDCWD, p: P::new(&[b"cov/f"]) }, false) == b'T' as i64);
    check(&[b"other_ns_cwd_chdir"], st == 0, st as i64);
    close(FD as c_int);
    for fd in [end[1], up[0], end[0]] { close(fd); }
    waitpid(pid, core::ptr::null_mut(), 0);
}

pub unsafe fn run_all(only: Option<&[u8]>) -> c_int {
    if geteuid() != 0 { puts(b"EXECTEST OUTDIR: skipped (needs root)\0".as_ptr()); return 0; }
    let mut f = 0;
    for base in [b"/tmp\0".as_slice(), b"/home\0"] {
        FAILS = 0;
        DIR = [0; 64];
        for (i, &c) in only.unwrap_or(base).iter().take_while(|&&c| c != 0).chain(b"/.outdir").enumerate() { (*core::ptr::addr_of_mut!(DIR))[i] = c; }
        let d = dir();
        let dirs = [b"/r/old".as_slice(), b"/r/out", b"/r/proc", b"/r/j/proc", b"/m", b"/s/d/cov", b"/s/d/ro", b"/r/pd"];
        for x in dirs { mkdirs(&P::new(&[d, x])); }
        let roots = [P::new(&[]), P::new(&[d, b"/r"]), P::new(&[d, b"/r/j"]), P::new(&[d, b"/s"])];
        let mut ok = true;
        for (r, who) in roots.iter().zip([b"H", b"C", b"J", b"M"]) {
            mkdirs(&mark(&r.0, b""));
            ok &= put(&mark(&r.0, b"/who"), who);
        }
        ok &= put(&mark(b"", b"/h"), b"H") && put(&mark(&roots[1].0, b"/c"), b"C");
        ok &= put(&P::new(&[d, b"/s/d/f"]), b"M") && put(&P::new(&[d, b"/s/x"]), b"M");
        for x in [b"/s/d/cov/f".as_slice(), b"/s/d/ro/f"] { ok &= put(&P::new(&[d, x]), b"M"); }
        let sc = P::new(&[d, b"/s/d/sc"]);
        ok &= put(&sc, b"#!/bin/sh\nexit 7\n") && syscall(nr::FCHMODAT, AT_FDCWD, sc.p(), 0o755i64) == 0;
        let up = P::new(&[b"../../../../../../../../../../..", d, b"/mark"]);
        for (t, l) in [(&mark(b"", b""), b"a".as_slice()), (&mark(b"", b"/who"), b"w"), (&mark(b"", b"/new"), b"n"), (&up, b"u"), (&P::new(&[b"../x"]), b"e"), (&P::new(&[b"cov/f"]), b"lc"), (&P::new(&[b"/proc/self/fd/9/lo"]), b"lo")] {
            ok &= symlink(t.p(), P::new(&[d, b"/s/d/", l]).p()) == 0;
        }
        let st = P::new(&[d, b"/s/d/st"]);
        ok &= mkdir(st.p(), 0o755) == 0 && syscall(nr::FCHMODAT, AT_FDCWD, st.p(), 0o1777i64) == 0;
        STICKY = true;
        for (t, l) in [(b"../f\0".as_slice(), b"/l".as_slice()), (b"../f\0", b"/own"), (b"..\0", b"/up")] {
            let l = P::new(&[&st.0, l]);
            ok &= symlink(t.as_ptr(), l.p()) == 0;
            if t.len() == 3 || l.0.iter().take_while(|&&c| c != 0).last() == Some(&b'l') {
                STICKY &= syscall(nr::FCHOWNAT, AT_FDCWD, l.p(), 1000i64, 1000i64, 0x100i64) == 0;
            }
        }
        check(&[b"outdir_files"], ok, 0);
        if ok {
            other_ns();
            let pid = fork();
            if pid == 0 { _exit(inner().min(100)); }
            let mut st = -1;
            waitpid(pid, &mut st, 0);
            f += if wifexited(st) { wexitstatus(st) } else { 1 };
            // Nothing was made or changed in the first root.
            let mut left = 0;
            for n in [b"/md".as_slice(), b"/ff", b"/sl", b"/lk", b"/rn", b"/new", b"/so"] {
                if syscall(nr::UNLINKAT, AT_FDCWD, mark(b"", n).p(), 0i64) == 0 || rmdir(mark(b"", n).p()) == 0 { left += 1; }
            }
            check(&[b"outdir_first_root_untouched"], left == 0, left);
        }
        f += FAILS;
        for l in [b"a".as_slice(), b"w", b"n", b"u", b"e", b"f", b"g", b"lc", b"lo", b"sc", b"cov/f", b"ro/f", b"st/l", b"st/own", b"st/up"] { unlink(P::new(&[d, b"/s/d/", l]).p()); }
        unlink(P::new(&[d, b"/s/x"]).p());
        for r in roots.iter().rev() {
            for n in [b"/who".as_slice(), b"/c", b"/h"] { unlink(mark(&r.0, n).p()); }
            // Up to the root of that tree, as far as the directories are empty.
            let mut q = mark(&r.0, b"");
            while let Some(i) = q.0.iter().position(|&c| c == 0) {
                if i <= 1 || rmdir(q.p()) != 0 { break; }
                let k = q.0[..i].iter().rposition(|&c| c == b'/').unwrap_or(0);
                for c in q.0[k..i].iter_mut() { *c = 0; }
            }
        }
        for x in [b"/s/d/st".as_slice(), b"/s/d/cov", b"/s/d/ro", b"/r/pd", b"/r/j/proc", b"/r/j", b"/r/proc", b"/r/out", b"/r/old", b"/r", b"/m", b"/s/d", b"/s", b""] { rmdir(P::new(&[d, x]).p()); }
        if only.is_some() { break; }
    }
    puts(if f == 0 { b"EXECTEST OUTDIR: PASS\0".as_ptr() } else { b"EXECTEST OUTDIR: FAIL\0".as_ptr() });
    f
}
