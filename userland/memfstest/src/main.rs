//! memfstest -- tmpfs semantics, run on the old tmpfs and on memfs (`tmpfs.memfs=1`, servers/memfs).
//!
//! Cases marked (memfs) need the memfs feature set (nr_inodes, size accounting through statfs, user xattrs,
//! sparse files over 16 GiB, ACL inheritance, whiteout) and are skipped when the kernel command line has no
//! `tmpfs.memfs=1`. Prints "<case>: PASS|FAIL|SKIP"; the exit status is the number of failures.
#![no_std]
#![no_main]

use leandros_libc::*;
use leandros_libc::syscall::{syscall3, syscall4, syscall5, syscall6};

#[cfg(target_arch = "aarch64")] mod nr {
    pub const MOUNT: usize = 40; pub const UMOUNT2: usize = 39; pub const OPENAT: usize = 56; pub const PREAD: usize = 67;
    pub const PWRITE: usize = 68; pub const LSEEK: usize = 62; pub const FTRUNCATE: usize = 46; pub const UNLINKAT: usize = 35;
    pub const MKDIRAT: usize = 34; pub const MKNODAT: usize = 33; pub const SYMLINKAT: usize = 36; pub const LINKAT: usize = 37;
    pub const RENAMEAT2: usize = 276; pub const FALLOCATE: usize = 47; pub const STATFS: usize = 43; pub const NEWFSTATAT: usize = 79;
    pub const SETXATTR: usize = 5; pub const GETXATTR: usize = 8; pub const LISTXATTR: usize = 11; pub const REMOVEXATTR: usize = 14;
    pub const MMAP: usize = 222; pub const MUNMAP: usize = 215; pub const MSYNC: usize = 227; pub const GETDENTS64: usize = 61;
    pub const SOCKET: usize = 198; pub const BIND: usize = 200; pub const LISTEN: usize = 201; pub const CONNECT: usize = 203;
    pub const READ: usize = 63; pub const WRITE: usize = 64; pub const CLOSE: usize = 57;
    pub const O_TMPFILE: usize = 0o20040000; pub const O_DIRECTORY: usize = 0o40000;
    pub const MODE_OFF: usize = 16; pub const RDEV_OFF: usize = 32;
    pub const MEMFD_CREATE: usize = 279; pub const FCHMODAT: usize = 53; pub const CHDIR: usize = 49; pub const FCHOWNAT: usize = 54; pub const SETGROUPS: usize = 159; pub const KILL: usize = 129; pub const GETPID: usize = 172; pub const SETUID: usize = 146; pub const SETGID: usize = 144; pub const UTIMENSAT: usize = 88;
    pub const FSTAT: usize = 80; pub const EXECVE: usize = 221; pub const EXECVEAT: usize = 281; pub const READLINKAT: usize = 78; pub const NAME_TO_HANDLE_AT: usize = 264;
}
#[cfg(target_arch = "x86_64")] mod nr {
    pub const MOUNT: usize = 165; pub const UMOUNT2: usize = 166; pub const OPENAT: usize = 257; pub const PREAD: usize = 17;
    pub const PWRITE: usize = 18; pub const LSEEK: usize = 8; pub const FTRUNCATE: usize = 77; pub const UNLINKAT: usize = 263;
    pub const MKDIRAT: usize = 258; pub const MKNODAT: usize = 259; pub const SYMLINKAT: usize = 266; pub const LINKAT: usize = 265;
    pub const RENAMEAT2: usize = 316; pub const FALLOCATE: usize = 285; pub const STATFS: usize = 137; pub const NEWFSTATAT: usize = 262;
    pub const SETXATTR: usize = 188; pub const GETXATTR: usize = 191; pub const LISTXATTR: usize = 194; pub const REMOVEXATTR: usize = 197;
    pub const MMAP: usize = 9; pub const MUNMAP: usize = 11; pub const MSYNC: usize = 26; pub const GETDENTS64: usize = 217;
    pub const SOCKET: usize = 41; pub const BIND: usize = 49; pub const LISTEN: usize = 50; pub const CONNECT: usize = 42;
    pub const READ: usize = 0; pub const WRITE: usize = 1; pub const CLOSE: usize = 3;
    pub const O_TMPFILE: usize = 0o20200000; pub const O_DIRECTORY: usize = 0o200000;
    pub const MODE_OFF: usize = 24; pub const RDEV_OFF: usize = 40;
    pub const MEMFD_CREATE: usize = 319; pub const FCHMODAT: usize = 268; pub const CHDIR: usize = 80; pub const FCHOWNAT: usize = 260; pub const SETGROUPS: usize = 116; pub const KILL: usize = 62; pub const GETPID: usize = 39; pub const SETUID: usize = 105; pub const SETGID: usize = 106; pub const UTIMENSAT: usize = 280;
    pub const FSTAT: usize = 5; pub const EXECVE: usize = 59; pub const EXECVEAT: usize = 322; pub const READLINKAT: usize = 267; pub const NAME_TO_HANDLE_AT: usize = 303;
}
use nr::*;

const AT_FDCWD: usize = -100isize as usize;
const O_RDONLY: usize = 0; const O_RDWR: usize = 2; const O_CREAT: usize = 0o100; const O_EXCL: usize = 0o200;
const O_NONBLOCK: usize = 0o4000; const O_APPEND: usize = 0o2000; const EFAULT: isize = -14;
const ENOSPC: isize = -28; const EEXIST: isize = -17; const ENAMETOOLONG: isize = -36; const EINVAL: isize = -22;

fn say(s: &[u8]) { unsafe { write(1, s.as_ptr(), s.len()); } }
static mut FAILS: u32 = 0;
static mut MEMFS: bool = false;
fn verdict(name: &[u8], ok: bool) {
    if !ok { unsafe { FAILS += 1; } }
    let mut l = [0u8; 160];
    let n = name.len().min(140);
    l[..n].copy_from_slice(&name[..n]);
    let s: &[u8] = if ok { b": PASS\n" } else { b": FAIL\n" };
    l[n..n + s.len()].copy_from_slice(s);
    say(&l[..n + s.len()]);
}
fn skip(name: &[u8]) {
    let mut l = [0u8; 160];
    let n = name.len().min(140);
    l[..n].copy_from_slice(name);
    l[n..n + 7].copy_from_slice(b": SKIP\n");
    say(&l[..n + 7]);
}
fn num(mut n: i64) {
    let mut b = [0u8; 24]; let mut i = 24; let neg = n < 0; if neg { n = -n; }
    loop { i -= 1; b[i] = b'0' + (n % 10) as u8; n /= 10; if n == 0 { break; } }
    if neg { i -= 1; b[i] = b'-'; }
    say(&b[i..]);
}
fn note(s: &[u8], v: i64) { say(b"  "); say(s); say(b"="); num(v); say(b"\n"); }

/// `base` + decimal `n` + NUL in `buf`.
fn pn(buf: &mut [u8; 128], base: &[u8], n: u32) -> *const u8 {
    buf[..base.len()].copy_from_slice(base);
    let mut t = [0u8; 10]; let mut i = 10; let mut v = n;
    loop { i -= 1; t[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
    let l = 10 - i;
    buf[base.len()..base.len() + l].copy_from_slice(&t[i..]);
    buf[base.len() + l] = 0;
    buf.as_ptr()
}

unsafe fn openp(p: &[u8], fl: usize, mode: usize) -> isize { syscall4(OPENAT, AT_FDCWD, p.as_ptr() as usize, fl, mode) }
unsafe fn closef(fd: isize) { syscall3(CLOSE, fd as usize, 0, 0); }
unsafe fn mnt(src: &[u8], target: &[u8], data: &[u8]) -> isize {
    syscall5(MOUNT, src.as_ptr() as usize, target.as_ptr() as usize, b"tmpfs\0".as_ptr() as usize, 0, if data.is_empty() { 0 } else { data.as_ptr() as usize })
}
unsafe fn umnt(target: &[u8]) -> isize { syscall3(UMOUNT2, target.as_ptr() as usize, 0, 0) }
unsafe fn mkdir(p: &[u8], m: usize) -> isize { syscall3(MKDIRAT, AT_FDCWD, p.as_ptr() as usize, m) }
unsafe fn unlinkp(p: &[u8]) -> isize { syscall3(UNLINKAT, AT_FDCWD, p.as_ptr() as usize, 0) }
unsafe fn pwr(fd: isize, b: &[u8], off: u64) -> isize { syscall4(PWRITE, fd as usize, b.as_ptr() as usize, b.len(), off as usize) }
unsafe fn prd(fd: isize, b: &mut [u8], off: u64) -> isize { syscall4(PREAD, fd as usize, b.as_mut_ptr() as usize, b.len(), off as usize) }
/// (mode, size, blocks, rdev) of `p`.
unsafe fn stat(p: &[u8]) -> Option<(u32, u64, u64, u64)> {
    let mut st = [0u8; 256];
    if syscall4(NEWFSTATAT, AT_FDCWD, p.as_ptr() as usize, st.as_mut_ptr() as usize, 0x100) < 0 { return None; }
    let u64at = |o: usize| u64::from_le_bytes(st[o..o + 8].try_into().unwrap());
    let mode = u32::from_le_bytes(st[MODE_OFF..MODE_OFF + 4].try_into().unwrap());
    Some((mode, u64at(48), u64at(64), u64at(RDEV_OFF)))
}
/// (blocks, bfree, files, ffree) of the filesystem at `p`.
unsafe fn statfs(p: &[u8]) -> Option<(u64, u64, u64, u64)> {
    let mut b = [0u8; 120];
    if syscall3(STATFS, p.as_ptr() as usize, b.as_mut_ptr() as usize, 0) < 0 { return None; }
    let g = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
    Some((g(16), g(24), g(40), g(48)))
}
unsafe fn count_dir(p: &[u8]) -> isize {
    let fd = openp(p, O_RDONLY | O_DIRECTORY, 0);
    if fd < 0 { return fd; }
    let mut buf = [0u8; 8192];
    let mut n = 0isize;
    loop {
        let r = syscall3(GETDENTS64, fd as usize, buf.as_mut_ptr() as usize, buf.len());
        if r <= 0 { closef(fd); return if r < 0 { r } else { n }; }
        let mut o = 0usize;
        while o < r as usize {
            let rl = u16::from_le_bytes([buf[o + 16], buf[o + 17]]) as usize;
            let nm = &buf[o + 19..o + rl];
            if !(nm.starts_with(b".\0") || nm.starts_with(b"..\0")) { n += 1; }
            o += rl;
        }
    }
}
unsafe fn setx(p: &[u8], name: &[u8], v: &[u8], fl: usize) -> isize {
    syscall5(SETXATTR, p.as_ptr() as usize, name.as_ptr() as usize, v.as_ptr() as usize, v.len(), fl)
}
unsafe fn getx(p: &[u8], name: &[u8], v: &mut [u8]) -> isize {
    syscall4(GETXATTR, p.as_ptr() as usize, name.as_ptr() as usize, v.as_mut_ptr() as usize, v.len())
}
unsafe fn cmdline_has(want: &[u8]) -> bool {
    let fd = openp(b"/proc/cmdline\0", O_RDONLY, 0);
    if fd < 0 { return false; }
    let mut b = [0u8; 4096];
    let n = syscall3(READ, fd as usize, b.as_mut_ptr() as usize, b.len());
    closef(fd);
    n > 0 && b[..n as usize].windows(want.len()).any(|w| w == want)
}

const M: &[u8] = b"/tmp/memfsmnt\0";
const M2: &[u8] = b"/tmp/memfsmnt2\0";

unsafe fn many_files() {
    let mut pb = [0u8; 128];
    let n = 33000u32;
    let mut ok = true;
    for i in 0..n {
        let p = pn(&mut pb, b"/tmp/memfsmnt/many/f", i);
        let fd = syscall4(OPENAT, AT_FDCWD, p as usize, O_CREAT | O_RDWR | O_EXCL, 0o644);
        if fd < 0 { ok = false; note(b"create_failed_at", i as i64); break; }
        closef(fd);
    }
    verdict(b"many_files_create", ok);
    verdict(b"many_files_readdir", count_dir(b"/tmp/memfsmnt/many\0") == n as isize);
    let p = pn(&mut pb, b"/tmp/memfsmnt/many/f", n - 1);
    verdict(b"many_files_lookup", stat(core::slice::from_raw_parts(p, 40)).is_some());
    let mut ok = true;
    for i in 0..n { let p = pn(&mut pb, b"/tmp/memfsmnt/many/f", i); if syscall3(UNLINKAT, AT_FDCWD, p as usize, 0) < 0 { ok = false; break; } }
    verdict(b"many_files_unlink", ok && count_dir(b"/tmp/memfsmnt/many\0") == 0);
}

unsafe fn long_names() {
    let mut p = [b'a'; 64];
    p[..19].copy_from_slice(b"/tmp/memfsmnt/long/");
    let mut full = [b'x'; 19 + 256 + 1];
    full[..19].copy_from_slice(b"/tmp/memfsmnt/long/");
    full[19 + 255] = 0;
    let fd = openp(&full, O_CREAT | O_RDWR, 0o644);
    verdict(b"long_name_255_ok", fd >= 0);
    if fd >= 0 { closef(fd); }
    full[19 + 255] = b'y'; full[19 + 256] = 0;
    let r = openp(&full, O_CREAT | O_RDWR, 0o644);
    verdict(b"long_name_256_enametoolong", r == ENAMETOOLONG);
    let _ = p;
    full[19 + 255] = 0;
    verdict(b"long_name_unlink", unlinkp(&full) == 0);
}

unsafe fn size_enospc() {
    mkdir(M2, 0o755);
    if mnt(b"tmpfs\0", M2, b"size=1m\0") != 0 { verdict(b"size_enospc_mount", false); return; }
    let (blocks, bfree0, _, _) = statfs(M2).unwrap_or((0, 0, 0, 0));
    verdict(b"size_statfs_blocks", blocks == 256 && bfree0 == 256);
    let fd = openp(b"/tmp/memfsmnt2/big\0", O_CREAT | O_RDWR, 0o644);
    let buf = [0x5au8; 65536];
    let mut total = 0usize;
    let mut err = 0isize;
    for _ in 0..40 {
        let r = syscall3(WRITE, fd as usize, buf.as_ptr() as usize, buf.len());
        if r < 0 { err = r; break; }
        total += r as usize;
        if (r as usize) < buf.len() { let r2 = syscall3(WRITE, fd as usize, buf.as_ptr() as usize, buf.len()); if r2 < 0 { err = r2; } break; }
    }
    verdict(b"size_enospc_errno", err == ENOSPC);
    note(b"written", total as i64);
    verdict(b"size_enospc_exact", total == 1 << 20);
    let (_, bfree1, _, _) = statfs(M2).unwrap_or((0, 9, 0, 0));
    verdict(b"size_statfs_full", bfree1 == 0);
    closef(fd);
    verdict(b"size_unlink_frees", unlinkp(b"/tmp/memfsmnt2/big\0") == 0 && statfs(M2).map_or(false, |s| s.1 == 256));
    // unlinked but open: the space stays charged until close
    let fd = openp(b"/tmp/memfsmnt2/o\0", O_CREAT | O_RDWR, 0o644);
    pwr(fd, &buf[..8192], 0);
    unlinkp(b"/tmp/memfsmnt2/o\0");
    let held = statfs(M2).map_or(false, |s| s.1 == 254);
    let mut rb = [0u8; 8192];
    let rd = prd(fd, &mut rb, 0);
    closef(fd);
    verdict(b"unlinked_open_keeps_data", held && rd == 8192 && rb[8191] == 0x5a);
    verdict(b"unlinked_close_frees", statfs(M2).map_or(false, |s| s.1 == 256));
    // truncate gives memory back
    let fd = openp(b"/tmp/memfsmnt2/t\0", O_CREAT | O_RDWR, 0o644);
    pwr(fd, &buf, 0);
    let used = statfs(M2).map_or(0, |s| s.1);
    syscall3(nr::FTRUNCATE, fd as usize, 4096, 0);
    let after = statfs(M2).map_or(0, |s| s.1);
    verdict(b"truncate_frees", used == 240 && after == 255);
    closef(fd);
    umnt(M2);
}

unsafe fn nr_inodes() {
    mkdir(M2, 0o755);
    if mnt(b"tmpfs\0", M2, b"nr_inodes=16\0") != 0 { verdict(b"nr_inodes_mount", false); return; }
    let mut pb = [0u8; 128];
    let mut made = 0u32;
    let mut err = 0isize;
    for i in 0..40u32 {
        let p = pn(&mut pb, b"/tmp/memfsmnt2/i", i);
        let r = syscall4(OPENAT, AT_FDCWD, p as usize, O_CREAT | O_RDWR, 0o644);
        if r < 0 { err = r; break; }
        closef(r); made += 1;
    }
    verdict(b"nr_inodes_enospc", err == ENOSPC && made == 15);
    note(b"made", made as i64);
    let (_, _, files, ffree) = statfs(M2).unwrap_or((0, 0, 0, 9));
    verdict(b"nr_inodes_statfs", files == 16 && ffree == 0);
    let p = pn(&mut pb, b"/tmp/memfsmnt2/i", 0);
    unlinkp(core::slice::from_raw_parts(p, 40));
    let r = openp(b"/tmp/memfsmnt2/again\0", O_CREAT | O_RDWR, 0o644);
    verdict(b"nr_inodes_reuse_after_unlink", r >= 0);
    if r >= 0 { closef(r); }
    umnt(M2);
}

unsafe fn options() {
    mkdir(M2, 0o755);
    verdict(b"opt_bad_option_einval", mnt(b"tmpfs\0", M2, b"bogus=1\0") == EINVAL);
    verdict(b"opt_huge_bad_einval", mnt(b"tmpfs\0", M2, b"huge=x\0") == EINVAL);
    let r = mnt(b"tmpfs\0", M2, b"mode=0700,uid=1234,gid=4321,huge=never,noswap,size=50%\0");
    verdict(b"opt_accepts_huge_noswap", r == 0);
    if r == 0 {
        let mut st = [0u8; 256];
        syscall4(NEWFSTATAT, AT_FDCWD, M2.as_ptr() as usize, st.as_mut_ptr() as usize, 0);
        let mode = u32::from_le_bytes(st[MODE_OFF..MODE_OFF + 4].try_into().unwrap());
        let (uo, go) = if cfg!(target_arch = "x86_64") { (28, 32) } else { (24, 28) };
        let uid = u32::from_le_bytes(st[uo..uo + 4].try_into().unwrap());
        let gid = u32::from_le_bytes(st[go..go + 4].try_into().unwrap());
        verdict(b"opt_mode_uid_gid", mode & 0o7777 == 0o700 && uid == 1234 && gid == 4321);
        umnt(M2);
    }
}

unsafe fn big_file() {
    let fd = openp(b"/tmp/memfsmnt/bigsparse\0", O_CREAT | O_RDWR, 0o644);
    let sz: u64 = 20u64 << 30;
    let r = syscall3(nr::FTRUNCATE, fd as usize, sz as usize, 0);
    verdict(b"big_truncate_20g", r == 0 && stat(b"/tmp/memfsmnt/bigsparse\0").map_or(false, |s| s.1 == sz));
    let pat = [0xa5u8; 4096];
    let at = 17u64 << 30;
    verdict(b"big_write_17g", pwr(fd, &pat, at) == 4096);
    let mut rb = [0u8; 4096];
    verdict(b"big_read_back", prd(fd, &mut rb, at) == 4096 && rb == pat);
    verdict(b"big_hole_zero", prd(fd, &mut rb, 1 << 30) == 4096 && rb.iter().all(|&b| b == 0));
    let blocks = stat(b"/tmp/memfsmnt/bigsparse\0").map_or(u64::MAX, |s| s.2);
    verdict(b"big_sparse_blocks", blocks <= 64);
    let d = syscall3(LSEEK, fd as usize, 0, 3) as u64;
    verdict(b"big_seek_data", d == at);
    let h = syscall3(LSEEK, fd as usize, at as usize, 4) as u64;
    verdict(b"big_seek_hole", h == at + 4096);
    verdict(b"big_read_eof", prd(fd, &mut rb, sz) == 0);
    closef(fd);
    unlinkp(b"/tmp/memfsmnt/bigsparse\0");
}

unsafe fn xattrs() {
    let fd = openp(b"/tmp/memfsmnt/xa\0", O_CREAT | O_RDWR, 0o644);
    closef(fd);
    let p = b"/tmp/memfsmnt/xa\0";
    verdict(b"xattr_user_set", setx(p, b"user.a\0", b"one", 0) == 0);
    verdict(b"xattr_security_set", setx(p, b"security.b\0", b"two", 0) == 0);
    verdict(b"xattr_trusted_set", setx(p, b"trusted.c\0", b"three", 0) == 0);
    let mut v = [0u8; 16];
    verdict(b"xattr_get", getx(p, b"user.a\0", &mut v) == 3 && &v[..3] == b"one");
    verdict(b"xattr_create_exists", setx(p, b"user.a\0", b"x", 1) == EEXIST);
    verdict(b"xattr_replace_missing", setx(p, b"user.zz\0", b"x", 2) == -61);
    let mut l = [0u8; 128];
    let n = syscall3(LISTXATTR, p.as_ptr() as usize, l.as_mut_ptr() as usize, l.len());
    let s = &l[..n.max(0) as usize];
    let has = |w: &[u8]| s.windows(w.len()).any(|x| x == w);
    verdict(b"xattr_list_namespaces", n > 0 && has(b"user.a") && has(b"security.b") && has(b"trusted.c"));
    verdict(b"xattr_remove", syscall3(REMOVEXATTR, p.as_ptr() as usize, b"user.a\0".as_ptr() as usize, 0) == 0 && getx(p, b"user.a\0", &mut v) == -61);
    let big = [7u8; 60000];
    let a = setx(p, b"user.b1\0", &big, 0); let b = setx(p, b"user.b2\0", &big, 0); let c = setx(p, b"user.b3\0", &big, 0);
    verdict(b"xattr_user_budget_enospc", a == 0 && b == 0 && c == ENOSPC);
    unlinkp(p);
}

/// The access ACL and the mode are one thing on tmpfs, in both directions, as on Linux.
unsafe fn acl_mode() {
    const F: &[u8] = b"/tmp/memfsmnt/am\0";
    const ACL: &[u8] = b"system.posix_acl_access\0";
    let mk = |e: &[(u16, u16, u32)], a: &mut [u8; 64]| -> usize {
        a[..4].copy_from_slice(&2u32.to_le_bytes());
        for (i, e) in e.iter().enumerate() {
            let o = 4 + i * 8;
            a[o..o + 2].copy_from_slice(&e.0.to_le_bytes()); a[o + 2..o + 4].copy_from_slice(&e.1.to_le_bytes()); a[o + 4..o + 8].copy_from_slice(&e.2.to_le_bytes());
        }
        4 + e.len() * 8
    };
    let mode = || stat(F).map_or(0, |s| s.0 & 0o7777);
    closef(openp(F, O_CREAT | O_RDWR, 0o600));
    syscall4(FCHMODAT, AT_FDCWD, F.as_ptr() as usize, 0o4666, 0);
    let (mut a, mut v) = ([0u8; 64], [0u8; 64]);
    // user::rw- user:1000:rw- group::r-- mask::r-- other::---
    let full = [(1, 6, !0u32), (2, 6, 1000), (4, 4, !0), (0x10, 4, !0), (0x20, 0, !0)];
    let n = mk(&full, &mut a);
    verdict(b"acl_set_changes_mode", setx(F, ACL, &a[..n], 0) == 0 && mode() == 0o4640);
    syscall4(FCHMODAT, AT_FDCWD, F.as_ptr() as usize, 0o765, 0);
    let want = mk(&[(1, 7, !0), (2, 6, 1000), (4, 4, !0), (0x10, 6, !0), (0x20, 5, !0)], &mut a);
    verdict(b"acl_chmod_changes_mask", getx(F, ACL, &mut v) == want as isize && v[..want] == a[..want]);
    // a new ACL replaces the old one, also with XATTR_CREATE
    let n = mk(&full, &mut a);
    verdict(b"acl_replaced", setx(F, ACL, &a[..n], 1) == 0 && mode() == 0o640);
    let n = mk(&[(1, 6, !0), (4, 0, !0), (0x20, 0, !0)], &mut a);
    verdict(b"acl_trivial_is_the_mode", setx(F, ACL, &a[..n], 0) == 0 && mode() == 0o600 && getx(F, ACL, &mut v) == -61);
    a[0] = 1;
    verdict(b"acl_malformed_einval", setx(F, ACL, &a[..n], 0) == -22 && mode() == 0o600);
    // set-gid: goes for an owner outside the group
    syscall5(FCHOWNAT, AT_FDCWD, F.as_ptr() as usize, 1000, 44, 0);
    syscall4(FCHMODAT, AT_FDCWD, F.as_ptr() as usize, 0o2755, 0);
    let n = mk(&[(1, 7, !0), (4, 5, !0), (0x20, 5, !0)], &mut a);
    let pid = fork();
    if pid == 0 {
        syscall3(SETGROUPS, 0, 0, 0); syscall3(SETGID, 1000, 0, 0); syscall3(SETUID, 1000, 0, 0);
        exit(if setx(F, ACL, &a[..n], 0) == 0 && mode() == 0o755 { 0 } else { 1 });
    }
    let st = waitst(pid);
    verdict(b"acl_strips_setgid", (st >> 8) & 0xff == 0 && sig_of(st) == 0);
    unlinkp(F);
}

unsafe fn acl_inherit() {
    mkdir(b"/tmp/memfsmnt/ad\0", 0o777);
    // default ACL: user::rwx user:1000:rw- group::r-x mask::rw- other::r-x
    let mut a = [0u8; 4 + 5 * 8];
    a[0..4].copy_from_slice(&2u32.to_le_bytes());
    let ents: [(u16, u16, u32); 5] = [(1, 7, !0), (2, 6, 1000), (4, 5, !0), (0x10, 6, !0), (0x20, 5, !0)];
    for (i, e) in ents.iter().enumerate() {
        let o = 4 + i * 8;
        a[o..o + 2].copy_from_slice(&e.0.to_le_bytes()); a[o + 2..o + 4].copy_from_slice(&e.1.to_le_bytes()); a[o + 4..o + 8].copy_from_slice(&e.2.to_le_bytes());
    }
    verdict(b"acl_set_default", setx(b"/tmp/memfsmnt/ad\0", b"system.posix_acl_default\0", &a, 0) == 0);
    let fd = openp(b"/tmp/memfsmnt/ad/f\0", O_CREAT | O_RDWR, 0o666);
    closef(fd);
    let mut v = [0u8; 64];
    let n = getx(b"/tmp/memfsmnt/ad/f\0", b"system.posix_acl_access\0", &mut v);
    verdict(b"acl_file_inherits_access", n == 44);
    let m = stat(b"/tmp/memfsmnt/ad/f\0").map_or(0, |s| s.0 & 0o777);
    verdict(b"acl_file_mode_from_mask", m & 0o070 == 0o060);
    mkdir(b"/tmp/memfsmnt/ad/sub\0", 0o777);
    let n = getx(b"/tmp/memfsmnt/ad/sub\0", b"system.posix_acl_default\0", &mut v);
    verdict(b"acl_dir_inherits_default", n == 44);
    unlinkp(b"/tmp/memfsmnt/ad/f\0");
    syscall3(UNLINKAT, AT_FDCWD, b"/tmp/memfsmnt/ad/sub\0".as_ptr() as usize, 0x200);
    syscall3(UNLINKAT, AT_FDCWD, b"/tmp/memfsmnt/ad\0".as_ptr() as usize, 0x200);
}

unsafe fn specials() {
    let mk = syscall4(MKNODAT, AT_FDCWD, b"/tmp/memfsmnt/ff\0".as_ptr() as usize, 0o010644, 0);
    if mk != 0 { note(b"mknod_rc", mk as i64); }
    verdict(b"mknod_fifo", mk == 0
        && stat(b"/tmp/memfsmnt/ff\0").map_or(false, |s| s.0 & 0o170000 == 0o010000));
    let fd = openp(b"/tmp/memfsmnt/ff\0", O_RDWR | O_NONBLOCK, 0);
    let w = if fd >= 0 { syscall3(WRITE, fd as usize, b"hi".as_ptr() as usize, 2) } else { -1 };
    let mut b = [0u8; 4];
    let r = if fd >= 0 { syscall3(READ, fd as usize, b.as_mut_ptr() as usize, 4) } else { -1 };
    verdict(b"fifo_roundtrip", w == 2 && r == 2 && &b[..2] == b"hi");
    if fd >= 0 { closef(fd); }
    verdict(b"mknod_chr_null", syscall4(MKNODAT, AT_FDCWD, b"/tmp/memfsmnt/nul\0".as_ptr() as usize, 0o020666, (1 << 8) | 3) == 0
        && stat(b"/tmp/memfsmnt/nul\0").map_or(false, |s| s.0 & 0o170000 == 0o020000));
    let fd = openp(b"/tmp/memfsmnt/nul\0", O_RDWR, 0);
    verdict(b"chr_null_write", fd >= 0 && syscall3(WRITE, fd as usize, b"abc".as_ptr() as usize, 3) == 3);
    if fd >= 0 { closef(fd); }
    // unix socket bound at a memfs path
    let s = syscall3(SOCKET, 1, 1, 0);
    let mut sa = [0u8; 110];
    sa[0] = 1;
    let path = b"/tmp/memfsmnt/sk\0";
    sa[2..2 + path.len()].copy_from_slice(path);
    let b = if s >= 0 { syscall3(BIND, s as usize, sa.as_ptr() as usize, 2 + path.len()) } else { -1 };
    verdict(b"socket_bind_node", b == 0 && stat(b"/tmp/memfsmnt/sk\0").map_or(false, |s| s.0 & 0o170000 == 0o140000));
    let l = if b == 0 { syscall3(LISTEN, s as usize, 4, 0) } else { -1 };
    let c = syscall3(SOCKET, 1, 1, 0);
    let cr = if l == 0 && c >= 0 { syscall3(CONNECT, c as usize, sa.as_ptr() as usize, 2 + path.len()) } else { -1 };
    verdict(b"socket_connect", cr == 0);
    if c >= 0 { closef(c); }
    if s >= 0 { closef(s); }
    unlinkp(b"/tmp/memfsmnt/ff\0"); unlinkp(b"/tmp/memfsmnt/nul\0"); unlinkp(b"/tmp/memfsmnt/sk\0");
}

unsafe fn rename_flags() {
    let wr = |p: &[u8], d: &[u8]| { let fd = openp(p, O_CREAT | O_RDWR, 0o644); pwr(fd, d, 0); closef(fd); };
    wr(b"/tmp/memfsmnt/ra\0", b"AAAA"); wr(b"/tmp/memfsmnt/rb\0", b"BBBB");
    let rn = |a: &[u8], b: &[u8], f: usize| syscall5(RENAMEAT2, AT_FDCWD, a.as_ptr() as usize, AT_FDCWD, b.as_ptr() as usize, f);
    verdict(b"rename_noreplace_eexist", rn(b"/tmp/memfsmnt/ra\0", b"/tmp/memfsmnt/rb\0", 1) == EEXIST);
    unlinkp(b"/tmp/memfsmnt/ra\0"); unlinkp(b"/tmp/memfsmnt/rb\0");
}

unsafe fn rename_special() {
    let wr = |p: &[u8], d: &[u8]| { let fd = openp(p, O_CREAT | O_RDWR, 0o644); pwr(fd, d, 0); closef(fd); };
    wr(b"/tmp/memfsmnt/ra\0", b"AAAA"); wr(b"/tmp/memfsmnt/rb\0", b"BBBB");
    let rn = |a: &[u8], b: &[u8], f: usize| syscall5(RENAMEAT2, AT_FDCWD, a.as_ptr() as usize, AT_FDCWD, b.as_ptr() as usize, f);
    let rx = rn(b"/tmp/memfsmnt/ra\0", b"/tmp/memfsmnt/rb\0", 2);
    if rx != 0 { note(b"exchange_rc", rx as i64); }
    verdict(b"rename_exchange", rx == 0);
    let fd = openp(b"/tmp/memfsmnt/ra\0", O_RDONLY, 0);
    let mut b = [0u8; 4];
    prd(fd, &mut b, 0); closef(fd);
    verdict(b"rename_exchange_swapped", &b == b"BBBB");
    let r = rn(b"/tmp/memfsmnt/ra\0", b"/tmp/memfsmnt/rc\0", 4);
    let st = stat(b"/tmp/memfsmnt/ra\0");
    if r != 0 { note(b"whiteout_rc", r as i64); }
    verdict(b"rename_whiteout", r == 0 && st.map_or(false, |s| s.0 & 0o170000 == 0o020000 && s.3 == 0));
    verdict(b"rename_whiteout_moved", stat(b"/tmp/memfsmnt/rc\0").map_or(false, |s| s.0 & 0o170000 == 0o100000));
    verdict(b"rename_flags_invalid", rn(b"/tmp/memfsmnt/rb\0", b"/tmp/memfsmnt/rd\0", 3) == EINVAL);
    unlinkp(b"/tmp/memfsmnt/ra\0"); unlinkp(b"/tmp/memfsmnt/rb\0"); unlinkp(b"/tmp/memfsmnt/rc\0");
}

unsafe fn tmpfile_link() {
    let fd = syscall4(OPENAT, AT_FDCWD, b"/tmp/memfsmnt\0".as_ptr() as usize, O_TMPFILE | O_RDWR, 0o600);
    if fd == -95 { skip(b"o_tmpfile_linkat (VFS answers EOPNOTSUPP for every filesystem; callers fall back)"); return; }
    if fd < 0 { note(b"tmpfile_rc", fd as i64); }
    verdict(b"o_tmpfile_open", fd >= 0);
    if fd < 0 { return; }
    pwr(fd, b"tmpfiledata", 0);
    let mut pb = [0u8; 40];
    let pre = b"/proc/self/fd/";
    pb[..pre.len()].copy_from_slice(pre);
    let mut t = [0u8; 8]; let mut i = 8; let mut v = fd as u32;
    loop { i -= 1; t[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
    pb[pre.len()..pre.len() + 8 - i].copy_from_slice(&t[i..]);
    let r = syscall5(LINKAT, AT_FDCWD, pb.as_ptr() as usize, AT_FDCWD, b"/tmp/memfsmnt/linked\0".as_ptr() as usize, 0x400);
    let r = if r == 0 { r } else { syscall5(LINKAT, fd as usize, b"\0".as_ptr() as usize, AT_FDCWD, b"/tmp/memfsmnt/linked\0".as_ptr() as usize, 0x1000) };
    if r != 0 { note(b"tmpfile_linkat_rc", r as i64); }
    verdict(b"o_tmpfile_linkat", r == 0);
    let g = openp(b"/tmp/memfsmnt/linked\0", O_RDONLY, 0);
    let mut b = [0u8; 11];
    let n = if g >= 0 { prd(g, &mut b, 0) } else { -1 };
    verdict(b"o_tmpfile_linked_data", n == 11 && &b == b"tmpfiledata");
    if g >= 0 { closef(g); }
    closef(fd);
    unlinkp(b"/tmp/memfsmnt/linked\0");
    // With O_EXCL the file never gets a name, whichever way it is asked for; it can still be opened again.
    let fd = syscall4(OPENAT, AT_FDCWD, b"/tmp/memfsmnt\0".as_ptr() as usize, O_TMPFILE | O_EXCL | O_RDWR, 0o600);
    verdict(b"o_tmpfile_excl_open", fd >= 0 && pwr(fd, b"tmpfiledata", 0) == 11);
    if fd < 0 { return; }
    let mut pb = [0u8; 40];
    pb[..pre.len()].copy_from_slice(pre);
    let mut i = 8; let mut v = fd as u32;
    loop { i -= 1; t[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
    pb[pre.len()..pre.len() + 8 - i].copy_from_slice(&t[i..]);
    const GONE: isize = -2; // ENOENT
    let name = b"/tmp/memfsmnt/excl\0";
    let link = |dfd: usize, from: *const u8, fl: usize| syscall5(LINKAT, dfd, from as usize, AT_FDCWD, name.as_ptr() as usize, fl);
    let (r1, r2) = (link(AT_FDCWD, pb.as_ptr(), 0x400), link(fd as usize, b"\0".as_ptr(), 0x1000));
    if r1 != GONE || r2 != GONE { note(b"proc_rc", r1 as i64); note(b"empty_rc", r2 as i64); }
    verdict(b"o_tmpfile_excl_linkat_enoent", r1 == GONE && r2 == GONE && stat(name).is_none());
    let g = openp(&pb, O_RDONLY, 0);
    verdict(b"o_tmpfile_excl_reopen", g >= 0 && prd(g, &mut b, 0) == 11 && &b == b"tmpfiledata" && link(g as usize, b"\0".as_ptr(), 0x1000) == GONE);
    closef(g);
    closef(fd);
}

/// "<pre><n>\0".
fn numbered(pre: &[u8], n: u64) -> [u8; 96] {
    let mut p = [0u8; 96];
    p[..pre.len()].copy_from_slice(pre);
    let (mut t, mut i, mut v) = ([0u8; 20], 20, n);
    loop { i -= 1; t[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
    p[pre.len()..pre.len() + 20 - i].copy_from_slice(&t[i..]);
    p
}

/// An unnamed file is reached through its descriptor only: what the descriptor reports as path opens and links nothing.
/// "/proc/<pid>/fd/<fd>\0".
fn far_fd(pid: u64, fd: u64) -> [u8; 96] {
    let mut p = numbered(b"/proc/", pid);
    let n = p.iter().position(|&c| c == 0).unwrap();
    p[n..n + 4].copy_from_slice(b"/fd/");
    numbered(&{ let mut q = [0u8; 96]; q[..n + 4].copy_from_slice(&p[..n + 4]); q }[..n + 4], fd)
}

unsafe fn tmpfile_no_name() {
    const D: &[u8] = b"/tmp/memfsmnt/open\0"; const P: &[u8] = b"/tmp/memfsmnt/priv\0";
    mkdir(D, 0o777); syscall4(FCHMODAT, AT_FDCWD, D.as_ptr() as usize, 0o1777, 0);
    mkdir(P, 0o700);
    for (dir, pre, refused, linked) in [(D, &b"/tmp/memfsmnt/open/#tmpfile:"[..], &b"o_tmpfile_not_found_by_path"[..], &b"o_tmpfile_link_is_the_own_file"[..]),
                                        (P, &b"/tmp/memfsmnt/priv/#tmpfile:"[..], &b"o_tmpfile_not_found_by_path_private"[..], &b""[..])] {
        let fd = syscall4(OPENAT, AT_FDCWD, dir.as_ptr() as usize, O_TMPFILE | O_RDWR, 0o666);
        if fd < 0 { skip(refused); continue; }
        pwr(fd, b"unnamed", 0);
        let link = numbered(b"/proc/self/fd/", fd as u64);
        syscall4(FCHMODAT, AT_FDCWD, link.as_ptr() as usize, 0o666, 0);
        let mut st = [0u8; 256];
        syscall4(NEWFSTATAT, fd as usize, b"\0".as_ptr() as usize, st.as_mut_ptr() as usize, 0x1000);
        let name = numbered(pre, u64::from_le_bytes(st[8..16].try_into().unwrap()));
        let pid = fork();
        if pid == 0 {
            syscall3(SETGID, 1000, 0, 0); syscall3(SETUID, 1000, 0, 0);
            let no = |r: isize| r == -2 || r == -13;
            if !no(openp(&name, O_RDWR, 0)) { exit(1); }
            let to = b"/tmp/memfsmnt/open/taken\0";
            if !no(syscall5(LINKAT, AT_FDCWD, name.as_ptr() as usize, AT_FDCWD, to.as_ptr() as usize, 0)) { exit(2); }
            if stat(to).is_some() { exit(3); }
            if linked.is_empty() { exit(0); }
            // A file of our own that is called the same: its descriptor links that file, not the unnamed one.
            let own = openp(&name, O_CREAT | O_RDWR, 0o600);
            if own < 0 || pwr(own, b"mine", 0) != 4 { exit(4); }
            if syscall5(LINKAT, own as usize, b"\0".as_ptr() as usize, AT_FDCWD, to.as_ptr() as usize, 0x1000) != 0 { exit(5); }
            let g = openp(to, O_RDONLY, 0);
            let mut b = [0u8; 8];
            if g < 0 || prd(g, &mut b, 0) != 4 || &b[..4] != b"mine" { exit(6); }
            exit(0);
        }
        let st = waitst(pid);
        let code = (st >> 8) & 0xff;
        if code != 0 { note(b"tmpfile_no_name_step", code as i64); }
        verdict(refused, sig_of(st) == 0 && (code == 0 || code > 3));
        if !linked.is_empty() { verdict(linked, st == 0); }
        // Another process of the same user links it through /proc/<pid>/fd; a user who may not look there does not.
        if !linked.is_empty() {
            let far = far_fd(syscall3(GETPID, 0, 0, 0) as u64, fd as u64);
            for (uid, want, to, name) in [(1000usize, -13isize, &b"/tmp/memfsmnt/open/far1\0"[..], &b"o_tmpfile_link_of_a_foreign_process_refused"[..]),
                                          (0, 0, b"/tmp/memfsmnt/open/far0\0", b"o_tmpfile_link_through_another_process")] {
                let pid = fork();
                if pid == 0 {
                    closef(fd);
                    if uid != 0 { syscall3(SETGID, uid, 0, 0); syscall3(SETUID, uid, 0, 0); }
                    let r = syscall5(LINKAT, AT_FDCWD, far.as_ptr() as usize, AT_FDCWD, to.as_ptr() as usize, 0x400);
                    exit(if r == want && stat(to).is_some() == (want == 0) { 0 } else { 1 });
                }
                verdict(name, waitst(pid) == 0);
                unlinkp(to);
            }
        }
        // The owner opens it again through the descriptor.
        let g = openp(&link, O_RDONLY, 0);
        let mut b = [0u8; 8];
        verdict(b"o_tmpfile_reopen_by_descriptor", g >= 0 && prd(g, &mut b, 0) == 7 && &b[..7] == b"unnamed");
        if g >= 0 { closef(g); }
        closef(fd);
        unlinkp(&name); unlinkp(b"/tmp/memfsmnt/open/taken\0");
    }
    syscall3(UNLINKAT, AT_FDCWD, D.as_ptr() as usize, 0x200);
    syscall3(UNLINKAT, AT_FDCWD, P.as_ptr() as usize, 0x200);
}

unsafe fn punch_frees() {
    mkdir(M2, 0o755);
    if mnt(b"tmpfs\0", M2, b"size=4m\0") != 0 { verdict(b"punch_mount", false); return; }
    let fd = openp(b"/tmp/memfsmnt2/p\0", O_CREAT | O_RDWR, 0o644);
    let buf = [0x33u8; 65536];
    for i in 0..4u64 { pwr(fd, &buf, i * 65536); } // 64 pages
    let f0 = statfs(M2).map_or(0, |s| s.1);
    let r = syscall4(FALLOCATE, fd as usize, 3, 16 * 4096, 32 * 4096);
    let f1 = statfs(M2).map_or(0, |s| s.1);
    verdict(b"punch_hole", r == 0 && f1 == f0 + 32);
    let mut rb = [0xffu8; 4096];
    verdict(b"punch_reads_zero", prd(fd, &mut rb, 20 * 4096) == 4096 && rb.iter().all(|&b| b == 0));
    verdict(b"punch_keeps_size", stat(b"/tmp/memfsmnt2/p\0").map_or(false, |s| s.1 == 4 * 65536));
    let r = syscall4(FALLOCATE, fd as usize, 0, 64 * 4096, 100 * 4096);
    let f2 = statfs(M2).map_or(0, |s| s.1);
    verdict(b"fallocate_charges", r == 0 && f2 == f1 - 100);
    let r = syscall4(FALLOCATE, fd as usize, 0, 200 * 4096, 2000 * 4096);
    verdict(b"fallocate_enospc", r == ENOSPC && statfs(M2).map_or(false, |s| s.1 == f2));
    closef(fd);
    umnt(M2);
}

unsafe fn mmap_coherence() {
    let fd = openp(b"/tmp/memfsmnt/mm\0", O_CREAT | O_RDWR, 0o644);
    pwr(fd, &[1u8; 8192], 0);
    let p = syscall6(MMAP, 0, 8192, 3, 1, fd as usize, 0);
    verdict(b"mmap_shared_map", p > 0 && p < 0x7fff_ffff_ffff);
    if p <= 0 { closef(fd); return; }
    let m = p as *mut u8;
    verdict(b"mmap_sees_write", core::ptr::read_volatile(m) == 1);
    pwr(fd, &[9u8; 16], 0);
    verdict(b"mmap_sees_later_write", core::ptr::read_volatile(m) == 9);
    core::ptr::write_volatile(m.add(5000), 0x77);
    syscall3(MSYNC, p as usize, 8192, 4);
    let mut b = [0u8; 1];
    verdict(b"pread_sees_mmap_store", prd(fd, &mut b, 5000) == 1 && b[0] == 0x77);
    syscall3(nr::MUNMAP, p as usize, 8192, 0);
    closef(fd);
    unlinkp(b"/tmp/memfsmnt/mm\0");
}

/// What was stored through a shared mapping is still there after msync, munmap and a drop of every page that may go: the pages
/// are the only copy.
unsafe fn msync_keeps() {
    const N: usize = 64;
    let drop_all = || { let fd = openp(b"/proc/sys/vm/drop_caches\0", 1, 0); if fd < 0 { return false; } let r = syscall3(WRITE, fd as usize, b"3\n".as_ptr() as usize, 2); closef(fd); r == 2 };
    for (names, f) in [([&b"msync_sync_instance"[..], b"msync_async_instance"], &b"/tmp/memfsmnt/ms\0"[..]), ([b"msync_sync_tmp", b"msync_async_tmp"], b"/tmp/.memfs-ms\0")] {
        for (name, how) in names.into_iter().zip([4usize /* MS_SYNC */, 1 /* MS_ASYNC */]) {
            unlinkp(f);
            let fd = openp(f, O_CREAT | O_RDWR, 0o644);
            syscall3(FTRUNCATE, fd as usize, N * 4096, 0);
            let p = syscall6(MMAP, 0, N * 4096, 3, 1, fd as usize, 0);
            if fd < 0 || p <= 0 { verdict(name, false); closef(fd); continue; }
            for i in 0..N { core::ptr::write_volatile((p as *mut u8).add(i * 4096 + i), i as u8 + 1); }
            let r = syscall3(MSYNC, p as usize, N * 4096, how);
            syscall3(nr::MUNMAP, p as usize, N * 4096, 0);
            let dropped = drop_all();
            let mut lost = 0;
            for i in 0..N { let mut b = [0u8; 1]; if prd(fd, &mut b, (i * 4096 + i) as u64) != 1 || b[0] != i as u8 + 1 { lost += 1; } }
            if r != 0 { note(b"msync", r as i64); }
            if lost != 0 { note(b"pages lost", lost); }
            if !dropped { note(b"drop_caches not written", 1); }
            verdict(name, r == 0 && lost == 0 && dropped);
            closef(fd);
            unlinkp(f);
        }
    }
}

unsafe fn basic() {
    let fd = openp(b"/tmp/memfsmnt/b\0", O_CREAT | O_RDWR, 0o644);
    verdict(b"basic_create", fd >= 0);
    verdict(b"basic_write", pwr(fd, b"hello", 0) == 5);
    let mut b = [0u8; 8];
    verdict(b"basic_read", prd(fd, &mut b, 0) == 5 && &b[..5] == b"hello");
    closef(fd);
    verdict(b"basic_symlink", syscall3(SYMLINKAT, b"b\0".as_ptr() as usize, AT_FDCWD, b"/tmp/memfsmnt/sl\0".as_ptr() as usize) == 0
        && stat(b"/tmp/memfsmnt/sl\0").map_or(false, |s| s.1 == 1));
    verdict(b"basic_hardlink", syscall5(LINKAT, AT_FDCWD, b"/tmp/memfsmnt/b\0".as_ptr() as usize, AT_FDCWD, b"/tmp/memfsmnt/hl\0".as_ptr() as usize, 0) == 0);
    unlinkp(b"/tmp/memfsmnt/b\0");
    let fd = openp(b"/tmp/memfsmnt/hl\0", O_RDONLY, 0);
    verdict(b"basic_link_survives_unlink", fd >= 0 && prd(fd, &mut b, 0) == 5);
    closef(fd);
    unlinkp(b"/tmp/memfsmnt/hl\0"); unlinkp(b"/tmp/memfsmnt/sl\0");
}

#[cfg(target_arch = "aarch64")] const SYS_CLOCK_GETTIME: usize = 113;
#[cfg(target_arch = "x86_64")] const SYS_CLOCK_GETTIME: usize = 228;
unsafe fn mono_ns() -> u64 {
    let mut ts = [0u64; 2];
    syscall3(SYS_CLOCK_GETTIME, 1, ts.as_mut_ptr() as usize, 0);
    ts[0] * 1_000_000_000 + ts[1]
}
/// `memfstest bench`: create+close+unlink, stat, and 4 KiB write+read per call on a fresh tmpfs.
unsafe fn bench() {
    mkdir(M2, 0o755);
    if mnt(b"tmpfs\0", M2, b"\0") != 0 { say(b"bench: mount failed\n"); return; }
    let mut pb = [0u8; 128];
    let n = 3000u32;
    let t0 = mono_ns();
    for i in 0..n {
        let p = pn(&mut pb, b"/tmp/memfsmnt2/f", i);
        let fd = syscall4(OPENAT, AT_FDCWD, p as usize, O_CREAT | O_RDWR, 0o644);
        closef(fd);
    }
    let t1 = mono_ns();
    for i in 0..n { let p = pn(&mut pb, b"/tmp/memfsmnt2/f", i); syscall3(UNLINKAT, AT_FDCWD, p as usize, 0); }
    let t2 = mono_ns();
    let fd = openp(b"/tmp/memfsmnt2/s\0", O_CREAT | O_RDWR, 0o644);
    closef(fd);
    let m = 30000u32;
    let t3 = mono_ns();
    for _ in 0..m { stat(b"/tmp/memfsmnt2/s\0"); }
    let t4 = mono_ns();
    let fd = openp(b"/tmp/memfsmnt2/s\0", O_RDWR, 0);
    let buf = [1u8; 4096]; let mut rb = [0u8; 4096];
    for _ in 0..m { pwr(fd, &buf, 0); prd(fd, &mut rb, 0); }
    let t5 = mono_ns();
    closef(fd);
    say(b"bench create_ns/op="); num(((t1 - t0) / n as u64) as i64);
    say(b" unlink_ns/op="); num(((t2 - t1) / n as u64) as i64);
    say(b" stat_ns/op="); num(((t4 - t3) / m as u64) as i64);
    say(b" wr+rd4k_ns/op="); num(((t5 - t4) / m as u64) as i64);
    say(b"\n");
    umnt(M2);
}

// ── review fixes (lane memfs2) ──────────────────────────────────────────────────────────────

const MS_RDONLY: usize = 1; const MS_NODEV: usize = 4; const MS_REMOUNT: usize = 32;
const EBUSY: isize = -16; const EACCES: isize = -13; const EROFS: isize = -30;
unsafe fn mnt_fl(target: &[u8], fl: usize, data: &[u8]) -> isize {
    syscall5(MOUNT, b"tmpfs\0".as_ptr() as usize, target.as_ptr() as usize, b"tmpfs\0".as_ptr() as usize, fl, if data.is_empty() { 0 } else { data.as_ptr() as usize })
}
unsafe fn remnt(target: &[u8], fl: usize, data: &[u8]) -> isize { mnt_fl(target, MS_REMOUNT | fl, data) }
unsafe fn waitst(pid: i32) -> i32 { let mut st = 0i32; wait4(pid, &mut st, 0, core::ptr::null_mut()); st }
unsafe fn sig_of(st: i32) -> i32 { if st & 0x7f != 0 && st & 0x7f != 0x7f { st & 0x7f } else { 0 } }
unsafe fn fresh(opts: &[u8]) -> bool { mkdir(M2, 0o755); mnt(b"tmpfs\0", M2, opts) == 0 }

unsafe fn symlink_exchange() {
    mkdir(b"/home/.memfsx\0", 0o755); mkdir(b"/tmp/memfsx\0", 0o755);
    let wr = |p: &[u8], d: &[u8]| { let fd = openp(p, O_CREAT | O_RDWR, 0o644); pwr(fd, d, 0); closef(fd); };
    let rn = |a: &[u8], b: &[u8], f: usize| syscall5(RENAMEAT2, AT_FDCWD, a.as_ptr() as usize, AT_FDCWD, b.as_ptr() as usize, f);
    let rd = |p: &[u8]| { let mut b = [0u8; 4]; let fd = openp(p, O_RDONLY, 0); if fd >= 0 { prd(fd, &mut b, 0); closef(fd); } b };
    wr(b"/home/.memfsx/a\0", b"AAAA"); wr(b"/home/.memfsx/b\0", b"BBBB");
    wr(b"/tmp/memfsx/a\0", b"AAAA"); wr(b"/tmp/memfsx/b\0", b"BBBB");
    syscall3(SYMLINKAT, b"/home/.memfsx\0".as_ptr() as usize, AT_FDCWD, b"/tmp/memfsmnt/lnk_f2fs\0".as_ptr() as usize);
    syscall3(SYMLINKAT, b"/tmp/memfsx\0".as_ptr() as usize, AT_FDCWD, b"/tmp/memfsmnt/lnk_tmp\0".as_ptr() as usize);
    let x1 = rn(b"/tmp/memfsmnt/lnk_f2fs/a\0", b"/tmp/memfsmnt/lnk_f2fs/b\0", 2);
    let w1 = rn(b"/tmp/memfsmnt/lnk_f2fs/a\0", b"/tmp/memfsmnt/lnk_f2fs/b\0", 4);
    // f2fs exchanges names, and has no whiteouts.
    verdict(b"symlink_f2fs_exchange", x1 == 0 && w1 == EINVAL && &rd(b"/home/.memfsx/a\0") == b"BBBB" && &rd(b"/home/.memfsx/b\0") == b"AAAA");
    let x2 = rn(b"/tmp/memfsmnt/lnk_tmp/a\0", b"/tmp/memfsmnt/lnk_tmp/b\0", 2);
    let swapped = &rd(b"/tmp/memfsx/a\0") == b"BBBB" && &rd(b"/tmp/memfsx/b\0") == b"AAAA";
    // A memfs /tmp (tmpfs.builtin=) leaves a whiteout, as tmpfs of Linux does; the pool has none and changes nothing.
    let w2 = rn(b"/tmp/memfsmnt/lnk_tmp/a\0", b"/tmp/memfsmnt/lnk_tmp/b\0", 4);
    let after = if w2 == 0 {
        stat(b"/tmp/memfsx/a\0").map_or(false, |s| s.0 & 0o170000 == 0o020000 && s.3 == 0) && &rd(b"/tmp/memfsx/b\0") == b"BBBB"
    } else {
        w2 == EINVAL && &rd(b"/tmp/memfsx/a\0") == b"BBBB" && &rd(b"/tmp/memfsx/b\0") == b"AAAA"
    };
    verdict(b"symlink_tmpfs_exchange", x2 == 0 && swapped && after);
    for p in [&b"/home/.memfsx/a\0"[..], b"/home/.memfsx/b\0", b"/tmp/memfsx/a\0", b"/tmp/memfsx/b\0", b"/tmp/memfsmnt/lnk_f2fs\0", b"/tmp/memfsmnt/lnk_tmp\0"] { unlinkp(p); }
    syscall3(UNLINKAT, AT_FDCWD, b"/home/.memfsx\0".as_ptr() as usize, 0x200);
    syscall3(UNLINKAT, AT_FDCWD, b"/tmp/memfsx\0".as_ptr() as usize, 0x200);
}

unsafe fn mmap_charge() {
    if !fresh(b"size=64k\0") { verdict(b"mmap_charge_mount", false); return; }
    let fd = openp(b"/tmp/memfsmnt2/m\0", O_CREAT | O_RDWR, 0o644);
    syscall3(FTRUNCATE, fd as usize, 1 << 20, 0);
    let p = syscall6(MMAP, 0, 1 << 20, 3, 1, fd as usize, 0);
    let m = p as *mut u8;
    let pid = fork();
    if pid == 0 { for i in 0..32usize { core::ptr::write_volatile(m.add(i * 4096), 1); } exit(0); }
    let st = waitst(pid);
    verdict(b"mmap_store_past_size_sigbus", sig_of(st) == 7);
    let sf = statfs(M2).unwrap_or((0, 1, 0, 0));
    verdict(b"mmap_store_statfs_full", sf.0 == 16 && sf.1 == 0);
    verdict(b"mmap_store_st_blocks", stat(b"/tmp/memfsmnt2/m\0").map_or(false, |s| s.2 == 16 * 8));
    syscall3(nr::MUNMAP, p as usize, 1 << 20, 0);
    closef(fd);
    verdict(b"mmap_charge_umount", umnt(M2) == 0);
}

unsafe fn seek_after_mmap() {
    if !fresh(b"size=1m\0") { verdict(b"seek_mmap_mount", false); return; }
    let fd = openp(b"/tmp/memfsmnt2/s\0", O_CREAT | O_RDWR, 0o644);
    syscall3(FTRUNCATE, fd as usize, 64 * 4096, 0);
    let p = syscall6(MMAP, 0, 64 * 4096, 3, 1, fd as usize, 0);
    let m = p as *mut u8;
    core::ptr::write_volatile(m.add(3 * 4096), 7);
    core::ptr::write_volatile(m.add(10 * 4096 + 5), 8);
    let d1 = syscall3(LSEEK, fd as usize, 0, 3);
    let d2 = syscall3(LSEEK, fd as usize, 4 * 4096, 3);
    let h1 = syscall3(LSEEK, fd as usize, 3 * 4096, 4);
    verdict(b"seek_data_sees_mmap_store", d1 == 3 * 4096 && d2 == 10 * 4096 && h1 == 4 * 4096);
    verdict(b"st_blocks_counts_mmap_pages", stat(b"/tmp/memfsmnt2/s\0").map_or(false, |s| s.2 == 2 * 8));
    syscall3(nr::MUNMAP, p as usize, 64 * 4096, 0);
    closef(fd);
    let rs = umnt(M2);
    if rs != 0 { note(b"seek_umount_rc", rs as i64); }
}

unsafe fn truncate_race() {
    if !fresh(b"size=8m\0") { verdict(b"trunc_race_mount", false); return; }
    let fd = openp(b"/tmp/memfsmnt2/r\0", O_CREAT | O_RDWR, 0o644);
    let pid = fork();
    if pid == 0 {
        let buf = [1u8; 4096];
        for i in 0..200u64 { for j in 0..16u64 { pwr(fd, &buf, ((i * 7 + j * 13) % 64) * 4096); } }
        exit(0);
    }
    for i in 0..200u64 { syscall3(FTRUNCATE, fd as usize, if i % 2 == 0 { (10 + i % 20) * 4096 } else { 64 * 4096 } as usize, 0); }
    waitst(pid);
    let sf = statfs(M2).unwrap_or((0, 0, 0, 0));
    let used = sf.0 - sf.1;
    let blocks = stat(b"/tmp/memfsmnt2/r\0").map_or(u64::MAX, |s| s.2 / 8);
    if used != blocks { note(b"used", used as i64); note(b"pages", blocks as i64); }
    verdict(b"truncate_vs_write_used_eq_pages", used == blocks);
    closef(fd);
    umnt(M2);
}

/// Rounds that two processes run in step: words in shared memory which each side sets to the number of the round.
#[derive(Clone, Copy)]
struct Steps { w: *mut u32, end: u64 }
impl Steps {
    unsafe fn new() -> Option<Steps> {
        let p = syscall6(MMAP, 0, 4096, 3, 0x21, usize::MAX, 0);
        if p > 0 { Some(Steps { w: p as *mut u32, end: mono_ns() + 60_000_000_000 }) } else { None }
    }
    unsafe fn get(&self, i: usize) -> u32 { core::ptr::read_volatile(self.w.add(i)) }
    unsafe fn set(&self, i: usize, v: u32) { core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst); core::ptr::write_volatile(self.w.add(i), v); }
    /// Until word `i` is `v`. False: word 0 says stop, or the other side is gone (a minute is over).
    unsafe fn wait(&self, i: usize, v: u32) -> bool {
        let mut n = 0u32;
        while self.get(i) != v {
            n += 1;
            if n % 256 == 0 {
                if self.get(0) != 0 || mono_ns() > self.end { return false; }
                sched_yield();
            }
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        true
    }
    /// A little time that differs from round to round, so that the two calls meet at different points.
    unsafe fn delay(&self, r: u32) { for _ in 0..(r % 64) * 64 { self.get(1); } }
    unsafe fn finish(self, pid: i32) {
        self.set(0, 1);
        if pid > 0 { waitst(pid); }
        syscall3(nr::MUNMAP, self.w as usize, 4096, 0);
    }
}

/// One process makes the file 8 pages longer, by a write or by ftruncate, while another fallocates only the first of them:
/// in either order the file ends where the first one put its end, with the bytes in it.
unsafe fn fallocate_vs_grow(fd: isize, name: &[u8]) {
    const LEN: u64 = 8 * 4096;
    static DATA: [u8; LEN as usize] = [0x5a; LEN as usize];
    let Some(st) = Steps::new() else { verdict(name, false); return };
    let pid = fork();
    if pid == 0 {
        let mut r = 1u32;
        while st.wait(1, r) {
            st.delay(r);
            let x = syscall4(FALLOCATE, fd as usize, 0, (r as u64 * LEN) as usize, 4096);
            st.set(3, x as u32);
            st.set(2, r);
            r += 1;
        }
        exit(0);
    }
    let until = mono_ns() + 2_000_000_000;
    let mut ok = fd >= 0 && pid > 0 && syscall3(FTRUNCATE, fd as usize, LEN as usize, 0) == 0;
    let mut r = 0u32;
    while ok && r < 20_000 && mono_ns() < until {
        r += 1;
        let base = r as u64 * LEN;
        let by_write = r % 4 != 0;
        st.set(1, r);
        let x = if by_write { pwr(fd, &DATA, base) == LEN as isize } else { syscall3(FTRUNCATE, fd as usize, (base + LEN) as usize, 0) == 0 };
        let there = st.wait(2, r);
        let size = syscall3(LSEEK, fd as usize, 0, 2) as i64;
        let mut b = [0xffu8; 1];
        let n = prd(fd, &mut b, base + LEN - 1);
        ok = x && there && st.get(3) == 0 && size == (base + LEN) as i64 && n == 1 && b[0] == if by_write { 0x5a } else { 0 };
        if !ok {
            note(b"round", r as i64); note(b"by_write", by_write as i64); note(b"grown", x as i64); note(b"fallocate", st.get(3) as i32 as i64);
            note(b"size", size); note(b"wanted", (base + LEN) as i64);
        }
        // Give the pages back now and then.
        if r % 64 == 0 { ok &= syscall4(FALLOCATE, fd as usize, 3, 0, base as usize) == 0; }
    }
    st.finish(pid);
    verdict(name, ok && r > 0);
}

/// The last page of a file goes, by ftruncate or by a hole, while another process maps the file and touches that page. Whichever
/// came first, afterwards the mapping shows the file: zeros where the page was, and a store in it is read back from the file.
unsafe fn truncate_vs_map(f: &[u8], name: &[u8]) {
    const PAGES: usize = 64;
    const LAST: usize = (PAGES - 1) * 4096;
    static DATA: [u8; 65536] = [0x5a; 65536];
    let fd = openp(f, O_CREAT | O_RDWR, 0o644);
    let sink = openp(b"/tmp/memfsmnt/tvm_sink\0", O_CREAT | O_RDWR, 0o600);
    let Some(st) = Steps::new() else { verdict(name, false); return };
    let pid = fork();
    if pid == 0 {
        let mut r = 1u32;
        while st.wait(1, r) {
            st.delay(r);
            let p = syscall6(MMAP, 0, PAGES * 4096, 3, 1, fd as usize, 0);
            if p <= 0 { exit(1); }
            let m = (p as *mut u8).add(LAST);
            // The kernel reads the page: past the end of the file that is EFAULT and no SIGBUS.
            syscall4(PWRITE, sink as usize, m as usize, 1, 0);
            st.set(2, r);
            if !st.wait(3, r) { break; }
            st.set(5, core::ptr::read_volatile(m) as u32);
            core::ptr::write_volatile(m, 0x77);
            st.set(4, r);
            if !st.wait(6, r) { break; }
            syscall3(nr::MUNMAP, p as usize, PAGES * 4096, 0);
            st.set(7, r);
            r += 1;
        }
        exit(0);
    }
    let until = mono_ns() + 2_000_000_000;
    let mut ok = fd >= 0 && sink >= 0 && pid > 0;
    let mut r = 0u32;
    while ok && r < 20_000 && mono_ns() < until {
        r += 1;
        for i in 0..PAGES / 16 { ok &= pwr(fd, &DATA, (i * 65536) as u64) == 65536; }
        let hole = r % 2 == 0;
        st.set(1, r);
        let x = if hole { syscall4(FALLOCATE, fd as usize, 3, 4096, LAST) } else { syscall3(FTRUNCATE, fd as usize, 4096, 0) };
        let mut there = st.wait(2, r);
        // Back to the old length: the page is a hole now.
        let y = if hole { 0 } else { syscall3(FTRUNCATE, fd as usize, PAGES * 4096, 0) };
        st.set(3, r);
        there = there && st.wait(4, r);
        let seen = st.get(5);
        let mut b = [0u8; 1];
        prd(fd, &mut b, LAST as u64);
        st.set(6, r);
        there = there && st.wait(7, r);
        ok = ok && x == 0 && y == 0 && there && seen == 0 && b[0] == 0x77;
        if !ok {
            note(b"round", r as i64); note(b"hole", hole as i64); note(b"rc", x as i64); note(b"regrow", y as i64);
            note(b"in step", there as i64); note(b"mapping shows", seen as i64); note(b"file has", b[0] as i64);
        }
    }
    st.finish(pid);
    closef(fd); closef(sink);
    unlinkp(f); unlinkp(b"/tmp/memfsmnt/tvm_sink\0");
    verdict(name, ok && r > 0);
}

unsafe fn size_races() {
    let f = b"/tmp/memfsmnt/fvg\0";
    let fd = openp(f, O_CREAT | O_RDWR, 0o644);
    fallocate_vs_grow(fd, b"fallocate_vs_grow");
    closef(fd);
    unlinkp(f);
    if cmdline_has(b"memfd.memfs=1") {
        let fd = syscall3(MEMFD_CREATE, b"fvg\0".as_ptr() as usize, 2 /* MFD_ALLOW_SEALING */, 0);
        let sealed = syscall3(leandros_libc::syscall::nr::FCNTL, fd as usize, 1033 /* F_ADD_SEALS */, 2 /* F_SEAL_SHRINK */) == 0;
        verdict(b"fallocate_vs_grow_seal", sealed);
        fallocate_vs_grow(fd, b"fallocate_vs_grow_memfd");
        closef(fd);
    } else { skip(b"fallocate_vs_grow_memfd"); }
    truncate_vs_map(b"/tmp/memfsmnt/tvm\0", b"truncate_vs_map_tmpfs");
    truncate_vs_map(b"/home/.memfst_tvm\0", b"truncate_vs_map_home");
}

/// The source of a write is not all there: what can be read is written, the size follows, and a page that only has to be
/// brought in (injected with `mm.failinj=1`: every copy under the inode's lock meets an absent page) costs nothing but time.
/// `pool`: the same on a file of the built-in tmpfs (`/tmp`), whose reads also copy under its locks.
unsafe fn write_absent_source(pool: bool) {
    macro_rules! v { ($n:literal, $e:expr) => { verdict(if pool { concat!("pool_", $n).as_bytes() } else { $n.as_bytes() }, $e) } }
    let (fa, fi): (&[u8], &[u8]) = if pool { (b"/tmp/absent_src_a\0", b"/tmp/absent_src_i\0") } else { (b"/tmp/memfsmnt2/a\0", b"/tmp/memfsmnt2/i\0") };
    if !pool && !fresh(b"\0") { v!("absent_src_mount", false); return; }
    let p = syscall6(MMAP, 0, 4 * 4096, 3, 0x22, usize::MAX, 0);
    if p <= 0 { v!("absent_src_mmap", false); return; }
    let src = p as *mut u8;
    for i in 0..4 * 4096usize { *src.add(i) = (i as u8) ^ (i >> 8) as u8; }
    let pat = |i: usize| (i as u8) ^ (i >> 8) as u8;
    syscall3(nr::MUNMAP, p as usize + 2 * 4096, 4096, 0);
    let size = || stat(fa).map_or(u64::MAX, |s| s.1);
    let fd = openp(fa, O_CREAT | O_RDWR | O_APPEND, 0o644);
    let wr = |off: usize, len: usize| syscall3(WRITE, fd as usize, p as usize + off, len);
    v!("absent_src_append_short", wr(0, 3 * 4096) == 8192 && size() == 8192);
    v!("absent_src_append_again", wr(4096, 2 * 4096) == 4096 && size() == 12288);
    v!("absent_src_mid_page", wr(8192 - 100, 200) == 100 && size() == 12388);
    v!("absent_src_efault", wr(8192, 10) == EFAULT && size() == 12388);
    let mut b = [0u8; 4096];
    let ok = |fd: isize, at: u64, from: usize, len: usize, b: &mut [u8; 4096]| {
        let mut d = 0usize;
        while d < len {
            let n = prd(fd, &mut b[..(len - d).min(4096)], at + d as u64);
            if n <= 0 { return false; }
            for k in 0..n as usize { if b[k] != pat(from + d + k) { return false; } }
            d += n as usize;
        }
        true
    };
    v!("absent_src_data", ok(fd, 0, 0, 8192, &mut b) && ok(fd, 8192, 4096, 4096, &mut b) && ok(fd, 12288, 8192 - 100, 100, &mut b));
    closef(fd);
    let inj = openp(b"/proc/sys/vm/failnth\0", 1, 0);
    if inj >= 0 {
        let fd = openp(fi, O_CREAT | O_RDWR, 0o644);
        let ap = openp(fi, O_RDWR | O_APPEND, 0);
        syscall3(WRITE, inj as usize, b"1+ uaccess".as_ptr() as usize, 10);
        let w1 = syscall4(PWRITE, fd as usize, p as usize, 8000, 1000);
        let w2 = syscall3(WRITE, ap as usize, p as usize + 77, 8000);
        let w3 = syscall4(PWRITE, fd as usize, p as usize + 3, 5000, 3000);
        let r1 = prd(fd, &mut b[..3000], 8000 - 1500);
        syscall3(WRITE, inj as usize, b"0".as_ptr() as usize, 1);
        v!("absent_dst_injected_read", r1 == 3000 && (0..1500).all(|k| b[k] == pat(3 + 3500 + k)) && (0..1000).all(|k| b[1500 + k] == pat(7000 + k))
            && (0..500).all(|k| b[2500 + k] == pat(77 + k)));
        v!("absent_src_injected_counts", w1 == 8000 && w2 == 8000 && w3 == 5000);
        v!("absent_src_injected_data", ok(fd, 1000, 0, 2000, &mut b) && ok(fd, 3000, 3, 5000, &mut b)
            && ok(fd, 8000, 7000, 1000, &mut b) && ok(fd, 9000, 77, 8000, &mut b));
        closef(fd); closef(ap); closef(inj);
    }
    syscall3(nr::MUNMAP, p as usize, 4 * 4096, 0);
    if pool { unlinkp(fa); unlinkp(fi); } else { umnt(M2); }
}

/// A write that waits for a page someone else fills holds no lock and dies when it is killed (`mm.failinj=1`: every page
/// the child wants is busy, for as long as it lives). It used to sleep under the inode's spin lock, then fail with EIO.
unsafe fn write_busy_page() {
    let inj = openp(b"/proc/sys/vm/failnth\0", 1, 0);
    if inj < 0 { skip(b"busy_page"); return; }
    if !fresh(b"\0") { closef(inj); verdict(b"busy_page_mount", false); return; }
    let fd = openp(b"/tmp/memfsmnt2/b\0", O_CREAT | O_RDWR, 0o644);
    let f2 = openp(b"/tmp/memfsmnt2/p\0", O_CREAT | O_RDWR, 0o644);
    // Two whole pages allocated and not cached: the edges of a punch have to be written.
    let child = |punch: bool| -> i32 {
        let pid = fork();
        if pid == 0 {
            if syscall3(WRITE, inj as usize, b"1+ pgbusy".as_ptr() as usize, 9) != 9 { exit(3); }
            let r = if punch { syscall4(FALLOCATE, f2 as usize, 3, 100, 200) } else { pwr(fd, b"child", 0) };
            exit(if r < 0 { 4 } else { 0 });
        }
        pid
    };
    let nap = || { let ts = [0i64, 200_000_000]; syscall3(leandros_libc::syscall::nr::NANOSLEEP, ts.as_ptr() as usize, 0, 0); };
    let end = |pid: i32| -> bool {
        let mut st = 0i32;
        let still = wait4(pid, &mut st, 1, core::ptr::null_mut()) == 0;
        syscall3(leandros_libc::syscall::nr::KILL, pid as usize, 9, 0);
        if still { sig_of(waitst(pid)) == 9 } else { note(b"child ended", st as i64); false }
    };
    let pid = child(false);
    nap();
    let mut b = [0u8; 6];
    // Not the page the child waits for: once that is in the cache its write is done, and nobody is left to be killed.
    let w = pwr(fd, b"parent", 4096);
    let r = prd(fd, &mut b, 4096);
    verdict(b"busy_page_lock_free", w == 6 && r == 6 && &b == b"parent");
    verdict(b"busy_page_killed", end(pid));
    verdict(b"busy_page_alloc", syscall4(FALLOCATE, f2 as usize, 0, 0, 8192) == 0);
    let pid = child(true);
    nap();
    verdict(b"busy_punch_lock_free", pwr(f2, b"x", 5000) == 1);
    verdict(b"busy_punch_killed", end(pid));
    syscall3(WRITE, inj as usize, b"0".as_ptr() as usize, 1);
    closef(inj); closef(fd); closef(f2);
    verdict(b"busy_page_umount", umnt(M2) == 0);
}

/// Root gives the file away while its owner sets S_ISUID on it all the time: the new owner's file never has the bit.
/// Leaves the file with its mode and owned by root.
unsafe fn chown_vs_chmod(name: &[u8], f: &[u8]) {
    const ROUNDS: u32 = 300;
    let Some(old) = stat(f) else { note(b"no such file", 0); verdict(name, false); return };
    let p = syscall6(MMAP, 0, 4096, 3, 0x21, usize::MAX, 0);
    if p < 0 { verdict(name, false); return; }
    let count = p as *mut u32; // [set, refused, stop]
    let pid = fork();
    if pid == 0 {
        syscall3(SETGID, 1000, 0, 0);
        syscall3(SETUID, 1000, 0, 0);
        while core::ptr::read_volatile(count.add(2)) == 0 {
            let r = syscall4(FCHMODAT, AT_FDCWD, f.as_ptr() as usize, 0o4755, 0);
            let c = count.add(if r == 0 { 0 } else { 1 });
            core::ptr::write_volatile(c, core::ptr::read_volatile(c) + 1);
            if r != 0 { sched_yield(); }
        }
        exit(0);
    }
    let (mut bad, mut err) = (0i64, 0i64);
    for _ in 0..ROUNDS {
        if chown(f.as_ptr(), 1000, 1000) != 0 { err += 1; }
        usleep(200);
        if chown(f.as_ptr(), 2000, 2000) != 0 { err += 1; }
        // a late chmod would show only after the chown
        for _ in 0..4 {
            if stat(f).map_or(true, |s| s.0 & 0o4000 != 0) { bad += 1; break; }
            sched_yield();
        }
    }
    core::ptr::write_volatile(count.add(2), 1);
    waitst(pid);
    let (set, refused) = (core::ptr::read_volatile(count), core::ptr::read_volatile(count.add(1)));
    chown(f.as_ptr(), 0, 0);
    syscall4(FCHMODAT, AT_FDCWD, f.as_ptr() as usize, (old.0 & 0o7777) as usize, 0);
    syscall3(nr::MUNMAP, p as usize, 4096, 0);
    let ok = pid > 0 && bad == 0 && err == 0 && set > 0 && refused > 0;
    if !ok { note(b"kept", bad); note(b"chown_errors", err); note(b"chmod_done", set as i64); note(b"chmod_refused", refused as i64); }
    verdict(name, ok);
}

/// An overlay whose layers are directories of the built-in /tmp: attribute changes go to them by path.
unsafe fn overlay_on_tmp() {
    let dirs: [&[u8]; 4] = [b"/tmp/mfo_l\0", b"/tmp/mfo_u\0", b"/tmp/mfo_w\0", b"/tmp/mfo_m\0"];
    for d in dirs { mkdir(d, 0o755); }
    let (t, o) = (b"overlay\0".as_ptr() as usize, b"lowerdir=/tmp/mfo_l,upperdir=/tmp/mfo_u,workdir=/tmp/mfo_w\0".as_ptr() as usize);
    let r = syscall5(MOUNT, t, dirs[3].as_ptr() as usize, t, 0, o);
    verdict(b"overlay_on_tmp_mount", r == 0);
    if r != 0 { note(b"rc", r as i64); return; }
    let f = b"/tmp/mfo_m/f\0";
    closef(openp(f, O_CREAT | O_RDWR, 0o644));
    let old = [5u64, 0, 5, 0];
    let r1 = syscall4(UTIMENSAT, AT_FDCWD, f.as_ptr() as usize, old.as_ptr() as usize, 0);
    let t1 = mtime(f);
    let r2 = syscall4(UTIMENSAT, AT_FDCWD, f.as_ptr() as usize, 0, 0);
    let t2 = mtime(f);
    if t2 <= 5 { note(b"mtime", t2); }
    verdict(b"overlay_on_tmp_times", r1 == 0 && t1 == 5 && r2 == 0 && t2 > 5);
    chown_vs_chmod(b"chown_vs_chmod_overlay_on_tmp", f);
    unlink(f.as_ptr());
    verdict(b"overlay_on_tmp_umount", umnt(dirs[3]) == 0);
}
unsafe fn mtime(p: &[u8]) -> i64 {
    let mut st = [0u8; 256];
    if syscall4(NEWFSTATAT, AT_FDCWD, p.as_ptr() as usize, st.as_mut_ptr() as usize, 0x100) < 0 { return -1; }
    i64::from_le_bytes(st[88..96].try_into().unwrap())
}

unsafe fn setgid_strip() {
    if !fresh(b"\0") { verdict(b"setgid_mount", false); return; }
    mkdir(b"/tmp/memfsmnt2/sg\0", 0o777);
    syscall4(FCHMODAT, AT_FDCWD, b"/tmp/memfsmnt2/sg\0".as_ptr() as usize, 0o2777, 0);
    let g = openp(b"/tmp/memfsmnt2/sg/g\0", O_CREAT | O_RDWR, 0o2755);
    verdict(b"setgid_root_keeps_bit", g >= 0 && stat(b"/tmp/memfsmnt2/sg/g\0").map_or(false, |s| s.0 & 0o2000 != 0));
    closef(g);
    let pid = fork();
    if pid == 0 {
        syscall3(SETGID, 1000, 0, 0); syscall3(SETUID, 1000, 0, 0);
        let f = openp(b"/tmp/memfsmnt2/sg/f\0", O_CREAT | O_RDWR, 0o2755);
        if f < 0 { exit(2); }
        let ok = stat(b"/tmp/memfsmnt2/sg/f\0").map_or(false, |s| s.0 & 0o2000 == 0 && s.0 & 0o777 == 0o755);
        exit(if ok { 0 } else { 1 });
    }
    let st = waitst(pid);
    verdict(b"setgid_stripped_for_nonmember", (st >> 8) & 0xff == 0 && sig_of(st) == 0);
    umnt(M2);
}

/// After a chown the file has no set-id bit, whatever its owner sets while the call runs: once root owns it, that user's
/// chmod is refused, so nothing can bring a bit back before the look at the mode.
unsafe fn chown_drops_setid() {
    if !fresh(b"\0") { verdict(b"chown_chmod_mount", false); return; }
    let p = b"/tmp/memfsmnt2/c\0";
    let own = |u: usize| syscall5(FCHOWNAT, AT_FDCWD, p.as_ptr() as usize, u, u, 0);
    closef(openp(p, O_CREAT | O_RDWR, 0o755));
    verdict(b"chown_drops_filecap", setx(p, b"security.capability\0", &[1, 0, 0, 2, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 0) == 0
            && own(1000) == 0 && getx(p, b"security.capability\0", &mut [0u8; 32]) == -61);
    let pid = fork();
    if pid == 0 {
        syscall3(SETGID, 1000, 0, 0); syscall3(SETUID, 1000, 0, 0);
        loop { syscall4(FCHMODAT, AT_FDCWD, p.as_ptr() as usize, 0o6755, 0); }
    }
    let (mut set, mut bad) = (0i64, 0i64);
    for _ in 0..20000 {
        if stat(p).is_some_and(|s| s.0 & 0o6000 != 0) { set += 1; }
        if own(0) != 0 || stat(p).map_or(true, |s| s.0 & 0o6000 != 0) { bad += 1; }
        if own(1000) != 0 { bad += 1; }
    }
    if pid > 0 { syscall3(KILL, pid as usize, 9, 0); }
    waitst(pid);
    note(b"rounds with the bits set before the chown", set);
    if bad != 0 { note(b"bits left after it", bad); }
    verdict(b"chown_vs_chmod_drops_setid", pid > 0 && set > 0 && bad == 0);
    umnt(M2);
}

/// An overlay with its upper layer on tmpfs: a copy-up keeps owner, set-id bits and file capabilities, and a user's new file
/// has the set-id bit that was asked for.
unsafe fn overlay_upper() {
    if !fresh(b"\0") { verdict(b"overlay_upper_mount", false); return; }
    for d in [&b"/tmp/memfsmnt2/l\0"[..], b"/tmp/memfsmnt2/u\0", b"/tmp/memfsmnt2/w\0", b"/tmp/memfsmnt2/m\0"] { mkdir(d, 0o755); }
    syscall4(FCHMODAT, AT_FDCWD, b"/tmp/memfsmnt2/u\0".as_ptr() as usize, 0o777, 0);
    let (lf, mf) = (b"/tmp/memfsmnt2/l/f\0", b"/tmp/memfsmnt2/m/f\0");
    let cap = [1u8, 0, 0, 2, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    closef(openp(lf, O_CREAT | O_RDWR, 0o755));
    syscall5(FCHOWNAT, AT_FDCWD, lf.as_ptr() as usize, 1000, 1000, 0);
    syscall4(FCHMODAT, AT_FDCWD, lf.as_ptr() as usize, 0o4755, 0);
    let set = setx(lf, b"security.capability\0", &cap, 0) == 0;
    let r = syscall5(MOUNT, b"overlay\0".as_ptr() as usize, b"/tmp/memfsmnt2/m\0".as_ptr() as usize, b"overlay\0".as_ptr() as usize, 0,
                     b"lowerdir=/tmp/memfsmnt2/l,upperdir=/tmp/memfsmnt2/u,workdir=/tmp/memfsmnt2/w\0".as_ptr() as usize);
    verdict(b"overlay_upper_mount", r == 0 && set);
    if r == 0 {
        // A new user attribute copies the file up and changes nothing else.
        let up = setx(mf, b"user.x\0", b"y", 0) == 0;
        let mut v = [0u8; 32];
        let kept = getx(b"/tmp/memfsmnt2/u/f\0", b"security.capability\0", &mut v) == 20 && v[..20] == cap;
        verdict(b"overlay_copy_up_keeps_filecap", up && kept);
        verdict(b"overlay_copy_up_keeps_setid", stat(b"/tmp/memfsmnt2/u/f\0").is_some_and(|s| s.0 & 0o7777 == 0o4755));
        let pid = fork();
        if pid == 0 {
            syscall3(SETGID, 1000, 0, 0); syscall3(SETUID, 1000, 0, 0);
            let n = b"/tmp/memfsmnt2/m/n\0";
            if openp(n, O_CREAT | O_EXCL | O_RDWR, 0o4711) < 0 { exit(2); }
            exit(if stat(n).is_some_and(|s| s.0 & 0o7777 == 0o4711) { 0 } else { 1 });
        }
        verdict(b"overlay_user_creates_setid", waitst(pid) == 0);
        umnt(b"/tmp/memfsmnt2/m\0");
    }
    umnt(M2);
}

unsafe fn xattr_budget() {
    if !fresh(b"nr_inodes=4\0") { verdict(b"xattr_budget_mount", false); return; }
    let fd = openp(b"/tmp/memfsmnt2/x\0", O_CREAT | O_RDWR, 0o644);
    closef(fd);
    let big = [0x41u8; 60000];
    let r = setx(b"/tmp/memfsmnt2/x\0", b"user.big\0", &big, 0);
    verdict(b"xattr_inode_space_enospc", r == ENOSPC);
    verdict(b"xattr_small_ok", setx(b"/tmp/memfsmnt2/x\0", b"user.s\0", b"v", 0) == 0);
    umnt(M2);
}

unsafe fn umount_pins() {
    if !fresh(b"\0") { verdict(b"umount_pins_mount", false); return; }
    let fd = openp(b"/tmp/memfsmnt2/p\0", O_CREAT | O_RDWR, 0o644);
    pwr(fd, &[1u8; 8192], 0);
    let forced = syscall3(nr::UMOUNT2, M2.as_ptr() as usize, 1, 0);
    if forced != EBUSY { note(b"umount_forced_rc", forced as i64); }
    verdict(b"umount_forced_ebusy_with_open_file", forced == EBUSY);
    let p = syscall6(MMAP, 0, 8192, 3, 1, fd as usize, 0);
    closef(fd);
    let r0 = umnt(M2);
    if r0 != EBUSY { note(b"umount_mapped_rc", r0 as i64); }
    verdict(b"umount_ebusy_with_mapping", r0 == EBUSY);
    syscall3(nr::MUNMAP, p as usize, 8192, 0);
    syscall3(CHDIR, M2.as_ptr() as usize, 0, 0);
    let rc = umnt(b"/tmp/memfsmnt2\0");
    syscall3(CHDIR, b"/\0".as_ptr() as usize, 0, 0);
    verdict(b"umount_ebusy_with_cwd", rc == EBUSY);
    let r2 = umnt(M2);
    if r2 != 0 { note(b"umount_after_rc", r2 as i64); }
    verdict(b"umount_after_unmap", r2 == 0);
}

/// A task's cwd keeps the mount it is in busy, also when the instance has another mount; the other mount can go.
unsafe fn umount_bind_cwd() {
    const B: &[u8] = b"/tmp/memfsbind\0";
    if !fresh(b"\0") { verdict(b"umount_bind_mount", false); return; }
    mkdir(B, 0o755);
    let f = openp(b"/tmp/memfsmnt2/kept\0", O_CREAT | O_RDWR, 0o644);
    if f >= 0 { closef(f); }
    let rb = syscall5(MOUNT, M2.as_ptr() as usize, B.as_ptr() as usize, 0, 4096 /* MS_BIND */, 0);
    let rc = syscall3(CHDIR, B.as_ptr() as usize, 0, 0);
    verdict(b"umount_bind_setup", rb == 0 && rc == 0 && stat(b"/tmp/memfsbind/kept\0").is_some());
    let busy = umnt(B);
    if busy != EBUSY { note(b"umount_bind_cwd_rc", busy as i64); }
    verdict(b"umount_bind_ebusy_with_cwd", busy == EBUSY);
    verdict(b"umount_other_mount_not_busy", umnt(M2) == 0);
    verdict(b"umount_bind_keeps_files", stat(b"/tmp/memfsbind/kept\0").is_some());
    syscall3(CHDIR, b"/\0".as_ptr() as usize, 0, 0);
    verdict(b"umount_bind_after_chdir", umnt(B) == 0);
    syscall3(UNLINKAT, AT_FDCWD, B.as_ptr() as usize, 0x200);
}

/// A file keeps the mount busy that it was opened through, and no other mount of the instance: in the first mount namespace
/// and (in a child) in one of its own.
unsafe fn umount_bind_open(own_ns: bool) {
    const B: &[u8] = b"/tmp/memfsbind\0";
    const UNSHARE: usize = if cfg!(target_arch = "aarch64") { 97 } else { 272 };
    let name = |a: &'static [u8], b: &'static [u8]| if own_ns { b } else { a };
    if own_ns && syscall3(UNSHARE, 0x20000 /* CLONE_NEWNS */, 0, 0) != 0 { verdict(b"ns_unshare", false); return; }
    if !fresh(b"\0") { verdict(name(b"umount_open_mount", b"ns_umount_open_mount"), false); return; }
    mkdir(B, 0o755);
    let f = openp(b"/tmp/memfsmnt2/kept\0", O_CREAT | O_RDWR, 0o644);
    if f >= 0 { closef(f); }
    let rb = syscall5(MOUNT, M2.as_ptr() as usize, B.as_ptr() as usize, 0, 4096 /* MS_BIND */, 0);
    let fd = openp(b"/tmp/memfsbind/kept\0", O_RDWR, 0);
    verdict(name(b"umount_open_setup", b"ns_umount_open_setup"), rb == 0 && fd >= 0);
    let busy = umnt(B);
    if busy != EBUSY { note(b"umount_bind_open_rc", busy as i64); }
    verdict(name(b"umount_bind_ebusy_with_open_file", b"ns_umount_bind_ebusy_with_open_file"), busy == EBUSY);
    let other = umnt(M2);
    if other != 0 { note(b"umount_other_rc", other as i64); }
    verdict(name(b"umount_other_with_open_file", b"ns_umount_other_with_open_file"), other == 0);
    // Mapped by way of both mounts: the mapping alone holds the mount its file was opened through, and a truncate reaches both.
    let again = syscall5(MOUNT, B.as_ptr() as usize, M2.as_ptr() as usize, 0, 4096 /* MS_BIND */, 0);
    let fd2 = openp(b"/tmp/memfsmnt2/kept\0", O_RDWR, 0);
    pwr(fd, &[7u8; 8192], 0);
    let p = syscall6(MMAP, 0, 8192, 3, 1, fd as usize, 0);
    let q = syscall6(MMAP, 0, 8192, 3, 1, fd2 as usize, 0);
    let set = again == 0 && fd2 >= 0 && p > 0 && q > 0;
    let mut same = false;
    if set {
        core::ptr::write_volatile(p as *mut u8, 9);
        core::ptr::write_volatile((q as *mut u8).add(4096), 8);
        same = core::ptr::read_volatile(q as *const u8) == 9 && core::ptr::read_volatile((p as *const u8).add(4096)) == 8;
        syscall3(FTRUNCATE, fd as usize, 4096, 0);
        for m in [p, q] {
            let kid = fork();
            if kid == 0 { core::ptr::read_volatile((m as *const u8).add(4096)); exit(0); }
            same &= sig_of(waitst(kid)) == 7; // SIGBUS
        }
        closef(fd2);
    }
    if fd >= 0 { closef(fd); }
    verdict(name(b"umount_mapped_setup", b"ns_umount_mapped_setup"), set);
    verdict(name(b"umount_two_mounts_one_file", b"ns_umount_two_mounts_one_file"), same);
    let mapped = (umnt(B), umnt(M2));
    if mapped != (EBUSY, EBUSY) { note(b"umount_mapped_bind_rc", mapped.0 as i64); note(b"umount_mapped_other_rc", mapped.1 as i64); }
    verdict(name(b"umount_bind_ebusy_with_mapping", b"ns_umount_bind_ebusy_with_mapping"), mapped == (EBUSY, EBUSY));
    if q > 0 { syscall3(nr::MUNMAP, q as usize, 8192, 0); }
    // A cwd holds the mount it is in, and that one only.
    let in_b = syscall3(CHDIR, B.as_ptr() as usize, 0, 0);
    verdict(name(b"umount_other_with_mapping", b"ns_umount_other_with_mapping"), umnt(M2) == 0);
    if p > 0 { syscall3(nr::MUNMAP, p as usize, 8192, 0); }
    let only_cwd = umnt(B);
    verdict(name(b"umount_bind_ebusy_cwd_only", b"ns_umount_bind_ebusy_cwd_only"), in_b == 0 && only_cwd == EBUSY);
    syscall3(CHDIR, b"/\0".as_ptr() as usize, 0, 0);
    verdict(name(b"umount_bind_after_close", b"ns_umount_bind_after_close"), umnt(B) == 0);
    syscall3(UNLINKAT, AT_FDCWD, B.as_ptr() as usize, 0x200);
}

unsafe fn umount_bind_open_ns() {
    let pid = fork();
    if pid == 0 { FAILS = 0; umount_bind_open(true); exit(FAILS as i32); }
    let st = waitst(pid);
    verdict(b"ns_umount_open_child", (st >> 8) & 0xff == 0 && sig_of(st) == 0);
}

/// Shared mapping of a sparse file, faulted by reads first and then stored to page by page: every page reads zeros, then its own
/// value, by the mapping, by a second mapping and by pread; a page past a new end is SIGBUS. `fd` is empty and closed here.
unsafe fn window_faults(fd: isize, tag: &[u8]) {
    const N: usize = 100;
    let mut nm = [0u8; 64];
    let mut say_v = |sfx: &[u8], ok: bool| {
        nm[..tag.len()].copy_from_slice(tag);
        nm[tag.len()..tag.len() + sfx.len()].copy_from_slice(sfx);
        verdict(&nm[..tag.len() + sfx.len()], ok);
    };
    let set = fd >= 0 && syscall3(FTRUNCATE, fd as usize, N * 4096 - 100, 0) == 0;
    let p = syscall6(MMAP, 0, N * 4096, 3, 1, fd as usize, 0);
    let q = syscall6(MMAP, 0, N * 4096, 1, 1, fd as usize, 0);
    if !set || p < 0 || q < 0 { say_v(b"_setup", false); return; }
    let (p, q) = (p as *mut u8, q as *const u8);
    let mut zero = true;
    for i in 0..N / 2 { zero &= core::ptr::read_volatile(p.add(i * 4096 + 9)) == 0; }
    say_v(b"_holes_read_zero", zero);
    // Every third page first, then all: neighbours that were mapped early must take stores too.
    for i in (0..N).step_by(3) { core::ptr::write_volatile(p.add(i * 4096 + 17), i as u8 + 1); }
    for i in 0..N { core::ptr::write_volatile(p.add(i * 4096 + 18), i as u8 + 2); }
    let (mut maps, mut file) = (true, true);
    for i in 0..N {
        let want = if i % 3 == 0 { i as u8 + 1 } else { 0 };
        maps &= core::ptr::read_volatile(q.add(i * 4096 + 17)) == want && core::ptr::read_volatile(q.add(i * 4096 + 18)) == i as u8 + 2;
        let mut b = [9u8; 2];
        file &= prd(fd, &mut b, (i * 4096 + 17) as u64) == 2 && b == [want, i as u8 + 2];
    }
    say_v(b"_other_mapping_sees_stores", maps);
    say_v(b"_pread_sees_stores", file);
    syscall3(FTRUNCATE, fd as usize, 10 * 4096, 0);
    let pid = fork();
    if pid == 0 { core::ptr::write_volatile(p.add(12 * 4096), 1); exit(0); }
    say_v(b"_past_new_end_sigbus", sig_of(waitst(pid)) == 7);
    syscall3(FTRUNCATE, fd as usize, N * 4096, 0);
    say_v(b"_grown_again_zero", core::ptr::read_volatile(q.add(12 * 4096 + 18)) == 0 && core::ptr::read_volatile(p.add(9 * 4096 + 18)) == 11);
    syscall3(nr::MUNMAP, p as usize, N * 4096, 0);
    syscall3(nr::MUNMAP, q as usize, N * 4096, 0);
    closef(fd);
}

/// `tmpfs.builtin=all`: the trees that exist from boot are memfs instances, shown once, with their usual modes.
unsafe fn builtin_trees() {
    if !cmdline_has(b"tmpfs.builtin=all") { skip(b"builtin_trees"); return; }
    let mode = |p: &[u8]| stat(p).map_or(0, |s| s.0 & 0o7777);
    verdict(b"builtin_modes", mode(b"/tmp\0") == 0o1777 && mode(b"/dev/shm\0") == 0o1777 && mode(b"/run\0") == 0o755
        && mode(b"/run/user\0") == 0o755 && mode(b"/run/user/0\0") == 0o700);
    // Only memfs takes user xattrs of this size on tmpfs and counts them; the pool has a 2 KiB arena.
    let f = openp(b"/dev/shm/memfstest\0", O_CREAT | O_RDWR, 0o600);
    let v = [7u8; 4096];
    verdict(b"builtin_is_memfs", f >= 0 && setx(b"/dev/shm/memfstest\0", b"user.big\0", &v, 0) == 0);
    // mount(2) on the tree itself changes flags, the files stay.
    verdict(b"builtin_mount_keeps_files", mnt(b"tmpfs\0", b"/dev/shm\0", b"\0") == 0 && stat(b"/dev/shm/memfstest\0").is_some());
    if f >= 0 { closef(f); }
    unlinkp(b"/dev/shm/memfstest\0");
    let fd = openp(b"/proc/self/mounts\0", O_RDONLY, 0);
    let mut b = [0u8; 16384];
    let mut n = 0usize;
    while fd >= 0 && n < b.len() {
        let r = syscall3(READ, fd as usize, b.as_mut_ptr().add(n) as usize, b.len() - n);
        if r <= 0 { break; }
        n += r as usize;
    }
    if fd >= 0 { closef(fd); }
    let count = |w: &[u8]| b[..n].windows(w.len()).filter(|x| *x == w).count();
    verdict(b"builtin_listed_once", count(b" /tmp tmpfs ") == 1 && count(b" /dev/shm tmpfs ") == 1 && count(b" /run tmpfs ") == 1);
}

unsafe fn umount_lazy() {
    if !fresh(b"\0") { verdict(b"umount_lazy_mount", false); return; }
    let fd = openp(b"/tmp/memfsmnt2/l\0", O_CREAT | O_RDWR, 0o644);
    pwr(fd, b"lazy", 0);
    let r = syscall3(UMOUNT2, M2.as_ptr() as usize, 2, 0);
    let mut b = [0u8; 8];
    let w = pwr(fd, b"more", 4);
    let n = prd(fd, &mut b, 0);
    verdict(b"umount_lazy_fd_keeps_working", r == 0 && w == 4 && n == 8 && &b == b"lazymore");
    verdict(b"umount_lazy_path_gone", stat(b"/tmp/memfsmnt2/l\0").is_none());
    closef(fd);
    let again = mnt(b"tmpfs\0", M2, b"\0");
    verdict(b"umount_lazy_remount_fresh", again == 0 && stat(b"/tmp/memfsmnt2/l\0").is_none());
    umnt(M2);
}

unsafe fn remount_ro() {
    if !fresh(b"\0") { verdict(b"remount_ro_mount", false); return; }
    let fd = openp(b"/tmp/memfsmnt2/w\0", O_CREAT | O_RDWR, 0o644);
    verdict(b"remount_ro_ebusy_with_writer", remnt(M2, MS_RDONLY, b"\0") == EBUSY);
    let m = syscall6(MMAP, 0, 4096, 3, 1, fd as usize, 0);
    closef(fd);
    verdict(b"remount_ro_ebusy_with_mapping", m > 0 && remnt(M2, MS_RDONLY, b"\0") == EBUSY);
    if m > 0 { syscall3(nr::MUNMAP, m as usize, 4096, 0); }
    verdict(b"remount_ro_ok", remnt(M2, MS_RDONLY, b"\0") == 0);
    verdict(b"remount_ro_creat_erofs", openp(b"/tmp/memfsmnt2/w2\0", O_CREAT | O_RDWR, 0o644) == EROFS);
    let w2 = if remnt(M2, 0, b"\0") == 0 { openp(b"/tmp/memfsmnt2/w2\0", O_CREAT | O_RDWR, 0o644) } else { -1 };
    verdict(b"remount_rw_ok", w2 >= 0);
    if w2 >= 0 { closef(w2); }
    umnt(M2);
}

unsafe fn remount_size() {
    if !fresh(b"size=1m\0") { verdict(b"remount_size_mount", false); return; }
    let fd = openp(b"/tmp/memfsmnt2/z\0", O_CREAT | O_RDWR, 0o644);
    pwr(fd, &[1u8; 32768], 0); // 8 pages... 32 KiB
    pwr(fd, &[1u8; 32768], 32768); pwr(fd, &[1u8; 32768], 65536); pwr(fd, &[1u8; 32768], 98304); // 32 pages in all
    verdict(b"remount_size_below_use_einval", remnt(M2, 0, b"size=64k\0") == EINVAL && statfs(M2).map_or(false, |s| s.0 == 256));
    verdict(b"remount_size_shrink", remnt(M2, 0, b"size=256k\0") == 0 && statfs(M2).map_or(false, |s| s.0 == 64));
    verdict(b"remount_size_grow", remnt(M2, 0, b"size=2m\0") == 0 && statfs(M2).map_or(false, |s| s.0 == 512));
    verdict(b"remount_nr_inodes_einval", remnt(M2, 0, b"nr_inodes=1\0") == EINVAL);
    closef(fd);
    umnt(M2);
}

unsafe fn nodev_open() {
    mkdir(M2, 0o755);
    if mnt_fl(M2, MS_NODEV, b"\0") != 0 { verdict(b"nodev_mount", false); return; }
    let mk = syscall4(MKNODAT, AT_FDCWD, b"/tmp/memfsmnt2/n\0".as_ptr() as usize, 0o020666, (1 << 8) | 3);
    verdict(b"nodev_open_eacces", mk == 0 && openp(b"/tmp/memfsmnt2/n\0", O_RDWR, 0) == EACCES);
    verdict(b"nodev_remount_clears", remnt(M2, 0, b"\0") == 0 && { let f = openp(b"/tmp/memfsmnt2/n\0", O_RDWR, 0); if f >= 0 { closef(f); true } else { false } });
    verdict(b"nodev_remount_sets", remnt(M2, MS_NODEV, b"\0") == 0 && openp(b"/tmp/memfsmnt2/n\0", O_RDWR, 0) == EACCES);
    umnt(M2);
}

unsafe fn punch_mapped() {
    if !fresh(b"\0") { verdict(b"punch_mapped_mount", false); return; }
    let fd = openp(b"/tmp/memfsmnt2/h\0", O_CREAT | O_RDWR, 0o644);
    for i in 0..8u64 { pwr(fd, &[0x55u8; 4096], i * 4096); }
    let p = syscall6(MMAP, 0, 8 * 4096, 3, 1, fd as usize, 0);
    let m = p as *mut u8;
    let before = core::ptr::read_volatile(m.add(2 * 4096));
    let r = syscall4(FALLOCATE, fd as usize, 3, 2 * 4096, 3 * 4096);
    let (a, b, c) = (core::ptr::read_volatile(m.add(2 * 4096)), core::ptr::read_volatile(m.add(4 * 4096 + 7)), core::ptr::read_volatile(m.add(4096)));
    verdict(b"punch_zaps_mapping", before == 0x55 && r == 0 && a == 0 && b == 0 && c == 0x55);
    syscall3(nr::MUNMAP, p as usize, 8 * 4096, 0);
    closef(fd);
    umnt(M2);
}

/// Absolute-path mutations into a tmpfs mounted outside /tmp (lane tmpfsrm): `rm /mnt/pt/x` with cwd=/ was ENOENT.
unsafe fn abs_mutations() {
    const P: &[u8] = b"/mnt/pt\0";
    mkdir(b"/mnt\0", 0o755); mkdir(P, 0o755);
    if mnt(b"tmpfs\0", P, b"\0") != 0 { verdict(b"abs_mount", false); return; }
    let ex = |p: &[u8]| stat(p).is_some();
    let lnk = |a: &[u8], b: &[u8]| syscall5(LINKAT, AT_FDCWD, a.as_ptr() as usize, AT_FDCWD, b.as_ptr() as usize, 0);
    let sym = |t: &[u8], p: &[u8]| syscall3(SYMLINKAT, t.as_ptr() as usize, AT_FDCWD, p.as_ptr() as usize);
    let rn = |a: &[u8], b: &[u8]| syscall5(RENAMEAT2, AT_FDCWD, a.as_ptr() as usize, AT_FDCWD, b.as_ptr() as usize, 0);
    let rmd = |p: &[u8]| syscall3(UNLINKAT, AT_FDCWD, p.as_ptr() as usize, 0x200);
    for (cwd, tag) in [(&b"/\0"[..], &b"cwd_root"[..]), (&b"/etc\0"[..], &b"cwd_other"[..]), (&b"/mnt/pt\0"[..], &b"cwd_in"[..])] {
        syscall3(CHDIR, cwd.as_ptr() as usize, 0, 0);
        let mut nm = [0u8; 64];
        let n = |suffix: &[u8], nm: &mut [u8; 64]| -> usize { let l = b"abs_".len() + tag.len(); nm[..4].copy_from_slice(b"abs_"); nm[4..l].copy_from_slice(tag); nm[l..l + suffix.len()].copy_from_slice(suffix); l + suffix.len() };
        let f = openp(b"/mnt/pt/x\0", O_CREAT | O_RDWR, 0o644); if f >= 0 { closef(f); }
        let ok = ex(b"/mnt/pt/x\0") && unlinkp(b"/mnt/pt/x\0") == 0 && !ex(b"/mnt/pt/x\0");
        let l = n(b"_unlink", &mut nm); verdict(&nm[..l], ok);
        let ok = mkdir(b"/mnt/pt/d\0", 0o755) == 0 && mkdir(b"/mnt/pt/d/e\0", 0o755) == 0;
        let f = openp(b"/mnt/pt/d/e/y\0", O_CREAT | O_RDWR, 0o644); if f >= 0 { closef(f); }
        let ok = ok && unlinkp(b"/mnt/pt/d/e/y\0") == 0 && !ex(b"/mnt/pt/d/e/y\0");
        let l = n(b"_unlink_nested", &mut nm); verdict(&nm[..l], ok);
        let f = openp(b"/mnt/pt/d/a\0", O_CREAT | O_RDWR, 0o644); if f >= 0 { closef(f); }
        let ok = rn(b"/mnt/pt/d/a\0", b"/mnt/pt/d/e/b\0") == 0 && ex(b"/mnt/pt/d/e/b\0") && !ex(b"/mnt/pt/d/a\0")
            && lnk(b"/mnt/pt/d/e/b\0", b"/mnt/pt/d/h\0") == 0 && ex(b"/mnt/pt/d/h\0")
            && sym(b"e/b\0", b"/mnt/pt/d/s\0") == 0 && ex(b"/mnt/pt/d/s\0")
            && unlinkp(b"/mnt/pt/d/s\0") == 0 && unlinkp(b"/mnt/pt/d/h\0") == 0 && unlinkp(b"/mnt/pt/d/e/b\0") == 0;
        let l = n(b"_rename_link_symlink", &mut nm); verdict(&nm[..l], ok);
        let ok = rmd(b"/mnt/pt/d/e\0") == 0 && !ex(b"/mnt/pt/d/e\0") && rmd(b"/mnt/pt/d\0") == 0 && !ex(b"/mnt/pt/d\0");
        let l = n(b"_rmdir_nested", &mut nm); verdict(&nm[..l], ok);

        // dirfd-relative forms (what coreutils rm / mv / ln use): *at with a directory fd opened on the mount path.
        let dfd = openp(b"/mnt/pt\0", O_RDONLY | O_DIRECTORY, 0);
        let f = openp(b"/mnt/pt/z\0", O_CREAT | O_RDWR, 0o644); if f >= 0 { closef(f); }
        let d = dfd as usize;
        let p = |x: &'static [u8]| x.as_ptr() as usize;
        let steps: [(&[u8], bool); 8] = [
            (b"_dirfd_mkdir", mkdir(b"/mnt/pt/dd\0", 0o755) == 0),
            (b"_dirfd_rename", syscall5(RENAMEAT2, d, p(b"z\0"), d, p(b"dd/z2\0"), 0) == 0 && ex(b"/mnt/pt/dd/z2\0")),
            (b"_dirfd_link", syscall5(LINKAT, d, p(b"dd/z2\0"), d, p(b"z3\0"), 0) == 0 && ex(b"/mnt/pt/z3\0")),
            (b"_dirfd_symlink", syscall3(SYMLINKAT, p(b"z3\0"), d, p(b"sl\0")) == 0),
            (b"_dirfd_unlink_sym", syscall3(UNLINKAT, d, p(b"sl\0"), 0) == 0),
            (b"_dirfd_unlink", syscall3(UNLINKAT, d, p(b"z3\0"), 0) == 0),
            (b"_dirfd_unlink_nested", syscall3(UNLINKAT, d, p(b"dd/z2\0"), 0) == 0),
            (b"_dirfd_rmdir", syscall3(UNLINKAT, d, p(b"dd\0"), 0x200) == 0 && !ex(b"/mnt/pt/dd\0")),
        ];
        for (sfx, r) in steps { let l = n(sfx, &mut nm); verdict(&nm[..l], r); }
        if dfd >= 0 { closef(dfd); }
    }
    syscall3(CHDIR, b"/\0".as_ptr() as usize, 0, 0);
    umnt(P);
}

/// `dir` + `name` + NUL.
fn at(dir: &[u8], name: &[u8]) -> [u8; 96] {
    let mut b = [0u8; 96];
    b[..dir.len()].copy_from_slice(dir);
    b[dir.len()..dir.len() + name.len()].copy_from_slice(name);
    b
}
/// The link count in a stat buffer.
fn nlink_of(st: &[u8; 256]) -> u64 {
    if cfg!(target_arch = "aarch64") { u32::from_le_bytes(st[20..24].try_into().unwrap()) as u64 } else { u64::from_le_bytes(st[16..24].try_into().unwrap()) }
}
unsafe fn nlink(p: &[u8]) -> u64 {
    let mut st = [0u8; 256];
    if syscall4(NEWFSTATAT, AT_FDCWD, p.as_ptr() as usize, st.as_mut_ptr() as usize, 0x100) < 0 { return u64::MAX; }
    nlink_of(&st)
}
unsafe fn fnlink(fd: isize) -> u64 {
    let mut st = [0u8; 256];
    if syscall3(FSTAT, fd as usize, st.as_mut_ptr() as usize, 0) < 0 { return u64::MAX; }
    nlink_of(&st)
}

/// st_nlink of a directory: 2, and one for each directory in it.
unsafe fn dir_links(dir: &[u8], tag: &[u8]) {
    let (top, a, b, f, sub) = (at(dir, b"/nl"), at(dir, b"/nl/a"), at(dir, b"/nl/b"), at(dir, b"/nl/f"), at(dir, b"/nl/a/s"));
    let say_v = |what: &[u8], ok: bool| verdict(&at(tag, what)[..tag.len() + what.len()], ok);
    let rn = |x: &[u8], y: &[u8]| syscall5(RENAMEAT2, AT_FDCWD, x.as_ptr() as usize, AT_FDCWD, y.as_ptr() as usize, 0);
    let rmd = |p: &[u8]| syscall3(UNLINKAT, AT_FDCWD, p.as_ptr() as usize, 0x200);
    let up = { let mut z = at(dir, b""); z[dir.len()] = 0; z };
    let was = nlink(&up);
    let made = mkdir(&top, 0o755) == 0;
    say_v(b"_nlink_empty_dir", made && nlink(&top) == 2);
    say_v(b"_nlink_of_the_root", nlink(&up) == was + 1);
    closef(openp(&f, O_CREAT | O_RDWR, 0o644));
    say_v(b"_nlink_not_for_files", nlink(&top) == 2);
    let ok = mkdir(&a, 0o755) == 0 && mkdir(&b, 0o755) == 0 && mkdir(&sub, 0o755) == 0;
    say_v(b"_nlink_subdirs", ok && nlink(&top) == 4 && nlink(&a) == 3 && nlink(&sub) == 2);
    let fd = openp(&top, O_RDONLY | O_DIRECTORY, 0);
    say_v(b"_nlink_fstat", fnlink(fd) == 4);
    let moved = at(dir, b"/nl/b/s");
    say_v(b"_nlink_moved", rn(&sub, &moved) == 0 && nlink(&a) == 2 && nlink(&b) == 3 && nlink(&top) == 4);
    // One directory takes the place of another one, which is empty.
    say_v(b"_nlink_replaced", rn(&b, &a) == 0 && nlink(&top) == 3 && nlink(&a) == 3);
    let deep = at(dir, b"/nl/a/s");
    say_v(b"_nlink_removed", rmd(&deep) == 0 && nlink(&a) == 2 && rmd(&a) == 0 && nlink(&top) == 2);
    unlinkp(&f);
    say_v(b"_nlink_removed_open", rmd(&top) == 0 && fnlink(fd) == 0 && nlink(&up) == was);
    closef(fd);
}

/// One read(2) gives all that is asked for, however much it is.
unsafe fn long_read(dir: &[u8], name: &[u8]) {
    const SIZE: usize = (17 << 20) + 5;
    let marks = [0u64, (1 << 20) - 1, 1 << 20, (16 << 20) - 1, 16 << 20, SIZE as u64 - 1];
    let f = at(dir, b"/longread");
    let fd = openp(&f, O_CREAT | O_EXCL | O_RDWR, 0o600);
    unlinkp(&f);
    let made = fd >= 0 && marks.iter().enumerate().all(|(i, &o)| pwr(fd, &[i as u8 + 1], o) == 1);
    let m = syscall6(MMAP, 0, SIZE + 4096, 3, 0x22, usize::MAX, 0);
    let mut ok = made && m > 0;
    if ok {
        let b = m as *mut u8;
        let r = syscall3(READ, fd as usize, b as usize, SIZE + 100);
        let pos = syscall3(LSEEK, fd as usize, 0, 1);
        ok = r == SIZE as isize && pos == r && marks.iter().enumerate().all(|(i, &o)| *b.add(o as usize) == i as u8 + 1) && *b.add(5000) == 0;
        if !ok { note(b"read", r as i64); note(b"offset", pos as i64); }
        // Positional, from the middle, up to the end.
        *b.add(SIZE - 1) = 0;
        let r = syscall4(PREAD, fd as usize, b.add(100) as usize, SIZE - 100, 100);
        ok &= r == SIZE as isize - 100 && *b.add(SIZE - 1) == marks.len() as u8;
        syscall3(MUNMAP, m as usize, SIZE + 4096, 0);
    }
    closef(fd);
    verdict(name, ok);
}

/// One write(2) takes all that it is given, however much it is; so do pwrite(2) and a write at the end.
unsafe fn long_write(dir: &[u8], name: &[u8]) {
    const SIZE: usize = (17 << 20) + 5;
    let marks = [0usize, (16 << 20) - 1, 16 << 20, SIZE - 1];
    let f = at(dir, b"/longwrite");
    let m = syscall6(MMAP, 0, SIZE, 3, 0x22, usize::MAX, 0);
    if m <= 0 { note(b"mmap", m as i64); return verdict(name, false); }
    let b = m as *mut u8;
    for (i, &o) in marks.iter().enumerate() { *b.add(o) = i as u8 + 1; }
    let mut ok = true;
    // (O_APPEND, pwrite): the bytes are at 0, at 100, and after what is there.
    for (append, positional, start) in [(false, false, 0), (false, true, 100), (true, false, 3)] {
        let fd = openp(&f, O_CREAT | O_EXCL | O_RDWR | if append { O_APPEND } else { 0 }, 0o600);
        unlinkp(&f);
        if append { syscall3(WRITE, fd as usize, b"abc".as_ptr() as usize, 3); }
        let r = if positional { syscall4(PWRITE, fd as usize, b as usize, SIZE, start) } else { syscall3(WRITE, fd as usize, b as usize, SIZE) };
        let pos = syscall3(LSEEK, fd as usize, 0, 1);
        let size = syscall3(LSEEK, fd as usize, 0, 2);
        let data = marks.iter().enumerate().all(|(i, &o)| {
            let mut c = [0u8; 1];
            syscall4(PREAD, fd as usize, c.as_mut_ptr() as usize, 1, start + o) == 1 && c[0] == i as u8 + 1
        });
        let one = r == SIZE as isize && pos == if positional { 0 } else { (start + SIZE) as isize } && size == (start + SIZE) as isize && data;
        if !one { note(b"written", r as i64); note(b"offset", pos as i64); note(b"size", size as i64); }
        ok &= one;
        closef(fd);
    }
    syscall3(MUNMAP, m as usize, SIZE, 0);
    verdict(name, ok);
}

/// name_to_handle_at(2) of a name that is not there.
unsafe fn handle_no_name() {
    for (n, p) in [(&b"handle_no_name_tmp"[..], &b"/tmp/memfst_none\0"[..]), (b"handle_no_name_mount", b"/tmp/memfsmnt/none\0"), (b"handle_no_name_proc", b"/proc/memfst_none\0")] {
        let mut h = [0u32; 34];
        h[0] = 128;
        let mut id = 0i32;
        let r = syscall5(NAME_TO_HANDLE_AT, AT_FDCWD, p.as_ptr() as usize, h.as_mut_ptr() as usize, &mut id as *mut i32 as usize, 0);
        if r != -2 { note(b"handle", r as i64); }
        verdict(n, r == -2);
    }
}

/// `memfstest exe`: 42 if /proc/self/exe says that this program was deleted.
unsafe fn exe_stage() -> i32 {
    let mut b = [0u8; 256];
    let n = syscall4(READLINKAT, AT_FDCWD, b"/proc/self/exe\0".as_ptr() as usize, b.as_mut_ptr() as usize, b.len());
    if n > 0 && b[..n as usize].ends_with(b"/prog (deleted)") { 42 } else { 41 }
}
/// A deleted program that is still open runs, by its /proc link and by execveat.
unsafe fn exec_deleted(dir: &[u8], tag: &[u8]) {
    let f = at(dir, b"/prog");
    let (from, to) = (openp(b"/proc/self/exe\0", O_RDONLY, 0), openp(&f, O_CREAT | O_EXCL | O_RDWR, 0o755));
    let mut buf = [0u8; 16384];
    let mut ok = from >= 0 && to >= 0;
    while ok {
        let r = syscall3(READ, from as usize, buf.as_mut_ptr() as usize, buf.len());
        if r <= 0 { ok = r == 0; break; }
        ok = syscall3(WRITE, to as usize, buf.as_ptr() as usize, r as usize) == r;
    }
    closef(from); closef(to);
    let fd = openp(&f, O_RDONLY, 0);
    ok &= fd >= 0 && unlinkp(&f) == 0;
    let mut link = [0u8; 128];
    pn(&mut link, b"/proc/self/fd/", fd.max(0) as u32);
    let argv = [b"memfstest\0".as_ptr(), b"exe\0".as_ptr(), core::ptr::null()];
    let envp = [core::ptr::null::<u8>()];
    for (i, how) in [&b"_exec_deleted_link"[..], b"_exec_deleted_execveat"].into_iter().enumerate() {
        let mut st = -1;
        if ok {
            let p = fork();
            if p == 0 {
                let r = if i == 0 { syscall3(EXECVE, link.as_ptr() as usize, argv.as_ptr() as usize, envp.as_ptr() as usize) }
                        else { syscall5(EXECVEAT, fd as usize, b"\0".as_ptr() as usize, argv.as_ptr() as usize, envp.as_ptr() as usize, 0x1000) };
                exit((-r) as i32 & 0x7f);
            }
            st = waitst(p);
        }
        if st != 42 << 8 { note(b"status", st as i64); }
        verdict(&at(tag, how)[..tag.len() + how.len()], st == 42 << 8);
    }
    if fd >= 0 { closef(fd); }
}

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *const *const u8, _envp: *const *const u8) -> i32 {
    // `memfstest race FILE`: only the race of chown and chmod, on a file of any mounted file system.
    if argc >= 3 {
        let p = *argv.add(2);
        chown_vs_chmod(b"chown_vs_chmod", core::slice::from_raw_parts(p, strlen(p) + 1));
        return FAILS as i32;
    }
    if argc >= 2 && *(*argv.add(1)) == b'e' { return exe_stage(); }
    if argc >= 2 { bench(); return 0; }
    // memfs is the default since lane memfs2 (tmpfs.memfs=1); only an explicit tmpfs.memfs=0 selects the pool path.
    MEMFS = !cmdline_has(b"tmpfs.memfs=0");
    say(if MEMFS { b"memfstest: memfs knob ON\n" } else { b"memfstest: memfs knob off (generic cases only)\n" });
    mkdir(M, 0o755);
    let r = mnt(b"tmpfs\0", M, b"\0");
    verdict(b"mount_tmpfs", r == 0);
    if r != 0 { return 1; }
    mkdir(b"/tmp/memfsmnt/many\0", 0o755);
    mkdir(b"/tmp/memfsmnt/long\0", 0o755);
    basic();
    long_names();
    specials();
    rename_flags();
    mmap_coherence();
    msync_keeps();
    window_faults(openp(b"/tmp/memfsmnt/win\0", O_CREAT | O_EXCL | O_RDWR, 0o600), b"window_named");
    unlinkp(b"/tmp/memfsmnt/win\0");
    window_faults(syscall3(MEMFD_CREATE, b"win\0".as_ptr() as usize, 0, 0), b"window_memfd");
    tmpfile_link();
    tmpfile_no_name();
    if MEMFS {
        many_files(); rename_special();
        big_file(); xattrs(); acl_mode(); acl_inherit();
        size_enospc(); nr_inodes(); options(); punch_frees();
        symlink_exchange(); mmap_charge(); seek_after_mmap(); truncate_race(); size_races(); write_absent_source(false); write_absent_source(true); write_busy_page(); setgid_strip(); chown_drops_setid(); overlay_upper(); xattr_budget();
        umount_pins(); umount_bind_cwd(); umount_bind_open(false); umount_bind_open_ns(); umount_lazy(); builtin_trees(); remount_ro(); remount_size(); nodev_open(); punch_mapped();
    } else {
        for n in [&b"many_files"[..], b"rename_exchange_whiteout", b"big_file", b"xattrs", b"acl_inherit", b"size_enospc", b"nr_inodes", b"options", b"punch_frees"] { skip(n); }
    }
    // The built-in tmpfs of /tmp, and a mounted one.
    for (dir, tag) in [(&b"/tmp"[..], &b"tmp"[..]), (b"/tmp/memfsmnt", b"mounted")] {
        dir_links(dir, tag);
        long_read(dir, if tag == b"tmp" { b"tmp_long_read" } else { b"mounted_long_read" });
        long_write(dir, if tag == b"tmp" { b"tmp_long_write" } else { b"mounted_long_write" });
        exec_deleted(dir, tag);
    }
    handle_no_name();
    abs_mutations();
    for (n, p) in [(&b"chown_vs_chmod_tmpfs"[..], &b"/tmp/memfsmnt/race\0"[..]), (b"chown_vs_chmod_home", b"/home/memfst_race\0")] {
        closef(openp(p, O_CREAT | O_RDWR, 0o644));
        chown_vs_chmod(n, p);
        unlink(p.as_ptr());
    }
    overlay_on_tmp();
    chown_vs_chmod(b"chown_vs_chmod_sysfs", b"/sys/kernel/uevent_seqnum\0");
    verdict(b"umount", umnt(M) == 0);
    FAILS as i32
}
