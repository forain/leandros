//! Phase 21: a mount without `allow_other` is for the one who mounted it alone, whatever way leads there: the links in /proc
//! to a descriptor, the working directory, the root and the program, a directory's descriptor, or the working directory itself.
//! I/O on a descriptor that was handed over works, and O_PATH through such a link only names the file (as on Linux).
//! `fusetest owner` runs this phase alone.
use super::*;
use leandros_libc::syscall::nr;

#[cfg(target_arch = "x86_64")] const SYS_CHROOT: usize = 161;
#[cfg(target_arch = "aarch64")] const SYS_CHROOT: usize = 51;
#[cfg(target_arch = "x86_64")] const SYS_FACCESSAT: usize = 269;
#[cfg(target_arch = "aarch64")] const SYS_FACCESSAT: usize = 48;
const M21: &[u8] = b"/tmp/fusemnt21\0";
const O_PATH: i32 = 0o10000000;
const EACCES: isize = -13;

/// `pre` and the number `n`, with a zero at the end.
pub fn fd_path(p: &mut [u8; 32], pre: &[u8], n: i32) -> *const u8 {
    *p = [0; 32];
    p[..pre.len()].copy_from_slice(pre);
    let (mut o, mut div, n) = (pre.len(), 1, n.max(0));
    while n / div >= 10 { div *= 10; }
    while div > 0 { p[o] = b'0' + (n / div % 10) as u8; o += 1; div /= 10; }
    p.as_ptr()
}

/// openat: 0 or -errno.
unsafe fn oa(at: i32, path: *const u8, flags: i32) -> isize {
    let r = syscall4(nr::OPENAT, at as usize, path as usize, flags as usize, 0);
    if r >= 0 { close(r as i32); 0 } else { r }
}
unsafe fn o(path: &[u8]) -> isize { oa(AT_FDCWD as i32, path.as_ptr(), O_RDONLY) }
unsafe fn st(at: i32, path: *const u8) -> isize {
    let mut b = [0u8; 256];
    syscall4(nr::NEWFSTATAT, at as usize, path as usize, b.as_mut_ptr() as usize, 0)
}

/// Every one of `got` is `want`; those that are not are shown.
unsafe fn all(want: isize, got: &[(&[u8], isize)]) -> bool {
    let mut ok = true;
    for &(what, r) in got {
        if r != want { ok = false; say(b"  "); say(what); say(b" = "); num(r as i64); say(b"\n"); }
    }
    ok
}

/// The ways that need no rights of another process. `h`: a file, `d`: the root directory of the mount, `proc`: /proc.
unsafe fn own_ways(want: isize, h: i32, d: i32, proc: i32) -> bool {
    let (mut p1, mut p2, mut p3, mut p4, mut p5, mut p6) = ([0; 32], [0; 32], [0; 32], [0; 32], [0; 32], [0; 32]);
    let me = AT_FDCWD as i32;
    let link = fd_path(&mut p1, b"/proc/self/fd/", h);
    let list = open(b"/proc/self/fd\0".as_ptr(), O_RDONLY, 0);
    let dir = fd_path(&mut p4, b"/proc/self/fd/", d);
    let below = { fd_path(&mut p5, b"/proc/self/fd/", d); let n = p5.iter().position(|&c| c == 0).unwrap_or(0); p5[n..n + 7].copy_from_slice(b"/nokeep"); p5.as_ptr() };
    let mut ok = all(want, &[
        (b"fd link", oa(me, link, O_RDONLY)),
        (b"fd link of the thread", oa(me, fd_path(&mut p2, b"/proc/thread-self/fd/", h), O_RDONLY)),
        (b"/dev/fd", oa(me, fd_path(&mut p3, b"/dev/fd/", h), O_RDONLY)),
        (b"openat in the fd folder", oa(list, fd_path(&mut p6, b"", h), O_RDONLY)),
        (b"openat self/fd in /proc", { fd_path(&mut p6, b"self/fd/", h); oa(proc, p6.as_ptr(), O_RDONLY) }),
        (b"fd link of the directory", oa(me, dir, O_RDONLY)),
        (b"openat in the directory", oa(d, b"nokeep\0".as_ptr(), O_RDONLY)),
        (b"openat of the directory", oa(d, b".\0".as_ptr(), O_RDONLY)),
        (b"cwd link", o(b"/proc/self/cwd\0")),
        (b"file below the cwd link", o(b"/proc/self/cwd/nokeep\0")),
        (b"cwd", o(b".\0")),
        (b"file in the cwd", o(b"nokeep\0")),
        (b"stat of the fd link", st(me, link)),
        (b"stat of the cwd link", st(me, b"/proc/self/cwd\0".as_ptr())),
        (b"stat in the directory", st(d, b"nokeep\0".as_ptr())),
        (b"access of the fd link", syscall4(SYS_FACCESSAT, me as usize, link as usize, 4, 0)),
    ]);
    // (Linux: EACCES. LeandrOS finds no such file then, which shuts it as well.)
    let r = oa(me, below, O_RDONLY);
    ok &= all(want, &[(b"file below the link of the directory", if want == EACCES && r == -2 { EACCES } else { r })]);
    if list >= 0 { close(list); }
    // O_PATH gives no more than the one who has the descriptor had before.
    let f = open(link, O_PATH, 0);
    let mut b = [0u8; 4];
    let e = if f < 0 { -(get_errno() as isize) } else { 0 };
    ok &= all(0, &[(b"O_PATH of the fd link", e)]);
    if f >= 0 {
        ok &= all(want, &[(b"fd link of that", oa(me, fd_path(&mut p2, b"/proc/self/fd/", f), O_RDONLY))]);
        ok &= all(-9, &[(b"read of that", syscall4(nr::READ, f as usize, b.as_mut_ptr() as usize, 4, 0))]);
        close(f);
    }
    ok & all(4, &[(b"read of the descriptor", syscall4(nr::READ, h as usize, b.as_mut_ptr() as usize, 4, 0))])
}

/// The links of the process `pid`, which has `h` open and the mount as its working directory.
unsafe fn others_ways(want: isize, pid: i32, h: i32) -> bool {
    let mut p = [0u8; 32];
    fd_path(&mut p, b"/proc/", pid);
    let n = p.iter().position(|&c| c == 0).unwrap_or(0);
    let mut ok = true;
    let mut fdl = p; fdl[n..n + 4].copy_from_slice(b"/fd/");
    let mut full = [0u8; 32];
    fd_path(&mut full, &fdl[..n + 4], h);
    ok &= all(want, &[(b"fd link of the other process", o(&full))]);
    ok & link_ways(want, pid, &[b"/cwd\0", b"/cwd/nokeep\0"])
}
unsafe fn link_ways(want: isize, pid: i32, tails: &[&[u8]]) -> bool {
    let mut p = [0u8; 32];
    fd_path(&mut p, b"/proc/", pid);
    let n = p.iter().position(|&c| c == 0).unwrap_or(0);
    let mut ok = true;
    for tail in tails {
        let mut q = p; q[n..n + tail.len()].copy_from_slice(tail);
        ok &= all(want, &[(&tail[..tail.len() - 1], o(&q))]);
    }
    ok
}

/// In a program of the mount: its owner opens its link, somebody else does not. The exit code.
pub unsafe fn exe_child() -> i32 {
    let first = o(b"/proc/self/exe\0");
    let left = as_user(1000, || all(EACCES, &[(b"exe link", o(b"/proc/self/exe\0")), (b"stat of the exe link", st(AT_FDCWD as i32, b"/proc/self/exe\0".as_ptr()))]));
    if all(0, &[(b"exe link", first)]) && left { 78 } else { 79 }
}

pub unsafe fn phase21() {
    #[cfg(target_arch = "x86_64")] const SYS_MKNODAT: usize = 259;
    #[cfg(target_arch = "aarch64")] const SYS_MKNODAT: usize = 33;
    syscall4(SYS_MKNODAT, AT_FDCWD as usize, b"/dev/fuse\0".as_ptr() as usize, 0o20666, (10 << 8) | 229);
    phase4::load_bin();
    let Some(daemon) = phase4::mount4_for(&M21[..M21.len() - 1], false, 2, false) else { verdict(b"owner_only_mount", false); return };
    let h = open(b"/tmp/fusemnt21/nokeep\0".as_ptr(), O_RDONLY, 0);
    let d = open(M21.as_ptr(), O_RDONLY, 0);
    let proc = open(b"/proc\0".as_ptr(), O_RDONLY, 0);
    verdict(b"owner_only_mount", h >= 0 && d >= 0 && proc >= 0);
    let me = getpid();
    chdir(M21.as_ptr());
    verdict(b"owner_only_links_owner", as_user(0, || own_ways(0, h, d, proc)));
    verdict(b"owner_only_links_other", as_user(1000, || own_ways(EACCES, h, d, proc)));
    verdict(b"owner_only_other_process_owner", as_user(0, || others_ways(0, me, h)));
    verdict(b"owner_only_other_process_other", as_user(1000, || others_ways(EACCES, me, h)));
    // The number of a descriptor has no zero in front.
    let mut p = [0u8; 32];
    fd_path(&mut p, b"/proc/self/fd/0", h);
    verdict(b"fd_link_no_leading_zero", all(-2, &[(b"with a zero in front", o(&p))]));
    // A process with the mount as its root, and the link to that root from outside. (LeandrOS follows no such link by a descriptor
    // of a /proc outside the caller's root: ELOOP.)
    let below_root = |uid, want| {
        let (mut up, mut down) = ([0i32; 2], [0i32; 2]);
        if pipe(up.as_mut_ptr()) != 0 || pipe(down.as_mut_ptr()) != 0 { return false; }
        let mut b = [0u8; 1];
        let pid = fork();
        if pid == 0 {
            close(up[0]); close(down[1]);
            if syscall1(SYS_CHROOT, M21.as_ptr() as usize) != 0 { exit(2); }
            let ok = as_user(uid, || all(want, &[(b"root", o(b"/\0")), (b"file in the root", o(b"/nokeep\0"))]));
            write(up[1], b.as_ptr(), 1);
            read(down[0], b.as_mut_ptr(), 1); // until the other end is closed
            exit(if ok { 0 } else { 1 });
        }
        close(up[1]); close(down[0]);
        let there = read(up[0], b.as_mut_ptr(), 1) == 1;
        let link = there && as_user(uid, || link_ways(want, pid, &[b"/root\0", b"/root/nokeep\0"]));
        close(up[0]); close(down[1]);
        let mut st = 0i32;
        wait4(pid, &mut st, 0, core::ptr::null_mut());
        link && st == 0
    };
    verdict(b"owner_only_root_owner", below_root(0, 0));
    verdict(b"owner_only_root_other", below_root(1000, EACCES));
    let pid = fork();
    if pid == 0 {
        let a: [*const u8; 3] = [b"/tmp/fusemnt21/bin\0".as_ptr(), b"f4o\0".as_ptr(), core::ptr::null()];
        execve(a[0], a.as_ptr(), [core::ptr::null()].as_ptr());
        exit(99);
    }
    let mut s = 0i32;
    wait4(pid, &mut s, 0, core::ptr::null_mut());
    if s != 78 << 8 { say(b"  exe status="); num(s as i64); say(b"\n"); }
    verdict(b"owner_only_exe", s == 78 << 8);
    chdir(b"/\0".as_ptr());
    for f in [h, d, proc] { if f >= 0 { close(f); } }
    verdict(b"owner_only_umount", umount2(M21.as_ptr(), 0) == 0);
    kill_child(daemon);
}
