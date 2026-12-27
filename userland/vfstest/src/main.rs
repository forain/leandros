//! vfstest — regression coverage for the VFS server: rmdir,
//! cross-mount-capable rename, advisory locking (flock + fcntl byte-range),
//! real file permissions/ownership (including setuid privilege drop), and
//! extended attributes / POSIX ACLs (setxattr/getxattr/listxattr/removexattr
//! and their l*/f* variants, plus ACL-driven access enforcement).
//!
//! Each check prints "<name>: PASS" or "<name>: FAIL" to stdout (serial
//! console); `main` returns the number of failures as the exit code.
//!
//! Note: this kernel's `wait4()` reports the Linux-encoded `wstatus` (exit
//! code in bits 8..16, `WEXITSTATUS(status) == status >> 8`), not a child's
//! raw `exit()` argument. Tests below only ever compare `wstatus` to 0, which
//! is 0 either way, so the encoding doesn't matter here — but don't compare
//! it to a bare 1 expecting `exit(1)` to show up as that.

#![no_std]
#![no_main]

extern crate leandros_libc;
use leandros_libc::*;
mod chrootsb;
mod discard;
use leandros_libc::syscall::{syscall1, syscall2, syscall3, syscall4, syscall5, syscall6};

// chroot(2) and symlink(2) are not (yet) wrapped by leandros-libc, so this
// test makes the raw syscalls directly, matching the style of
// `userland/libc/src/syscall.rs`'s per-arch `nr` table. Numbers verified
// against the kernel's own dispatch tables in `kernel/src/syscall.rs`
// (`nr::CHROOT` / `nr::SYMLINKAT` in the AArch64 and x86-64 `mod nr` blocks),
// and match the standard Linux syscall ABI these wrappers already assume.
#[cfg(target_arch = "aarch64")] const SYS_UMOUNT2: usize = 39;
#[cfg(target_arch = "x86_64")]  const SYS_UMOUNT2: usize = 166;
#[cfg(target_arch = "aarch64")] const SYS_CHROOT: usize = 51;
#[cfg(target_arch = "x86_64")]  const SYS_CHROOT: usize = 161;
#[cfg(target_arch = "aarch64")] const SYS_SYMLINKAT: usize = 36;
#[cfg(target_arch = "x86_64")]  const SYS_SYMLINKAT: usize = 266;
#[cfg(target_arch = "aarch64")] const SYS_RENAMEAT2: usize = 276;
#[cfg(target_arch = "x86_64")]  const SYS_RENAMEAT2: usize = 316;
const RENAME_NOREPLACE: usize = 1;
#[cfg(target_arch = "aarch64")] const SYS_LINKAT: usize = 37;
#[cfg(target_arch = "x86_64")]  const SYS_LINKAT: usize = 265;
unsafe fn link(old: *const u8, new: *const u8) -> i32 {
    let r = syscall5(SYS_LINKAT, AT_FDCWD as usize, old as usize, AT_FDCWD as usize, new as usize, 0);
    if r < 0 { set_errno(-r as i32); -1 } else { 0 }
}

/// Change the process's filesystem root. Irreversible for the calling
/// process, so callers that need to keep operating outside the jail must
/// confine the call to a forked child.
unsafe fn raw_chroot(path: *const u8) -> i32 {
    let r = syscall1(SYS_CHROOT, path as usize);
    if r < 0 { set_errno(-r as i32); -1 } else { 0 }
}

/// Create a symlink at `linkpath` pointing to `target`. Argument order
/// mirrors `symlinkat(target, dirfd, linkpath)`, as dispatched by the
/// kernel's `sys_symlinkat`.
unsafe fn raw_symlink(target: *const u8, linkpath: *const u8) -> i32 {
    let r = syscall3(SYS_SYMLINKAT, target as usize, AT_FDCWD as usize, linkpath as usize);
    if r < 0 { set_errno(-r as i32); -1 } else { 0 }
}

// ── xattr(2) family + POSIX ACLs (former work-tracker item: extended attributes) ───────
//
// setxattr/getxattr/listxattr/removexattr and their l*/f* variants are not
// (yet) wrapped by leandros-libc, so — following the raw_chroot/raw_symlink
// pattern above — this test makes the raw syscalls directly. Numbers match
// the kernel's own `nr::SETXATTR`..`nr::FREMOVEXATTR` dispatch table in
// `kernel/src/syscall.rs` (AArch64 5-16, x86-64 188-199, both in the same
// setxattr/lsetxattr/fsetxattr/getxattr/lgetxattr/fgetxattr/listxattr/
// llistxattr/flistxattr/removexattr/lremovexattr/fremovexattr order Linux
// uses). `struct stat`/`faccessat` are needed too, to check ACL-driven group
// mode bits and ACL-enforced access denial; also not yet wrapped.
#[cfg(target_arch = "aarch64")] const SYS_SETXATTR:     usize = 5;
#[cfg(target_arch = "aarch64")] const SYS_LSETXATTR:    usize = 6;
#[cfg(target_arch = "aarch64")] const SYS_FSETXATTR:    usize = 7;
#[cfg(target_arch = "aarch64")] const SYS_GETXATTR:     usize = 8;
#[cfg(target_arch = "aarch64")] const SYS_LGETXATTR:    usize = 9;
#[cfg(target_arch = "aarch64")] const SYS_FGETXATTR:    usize = 10;
#[cfg(target_arch = "aarch64")] const SYS_LISTXATTR:    usize = 11;
#[cfg(target_arch = "aarch64")] const SYS_LLISTXATTR:   usize = 12;
#[cfg(target_arch = "aarch64")] const SYS_FLISTXATTR:   usize = 13;
#[cfg(target_arch = "aarch64")] const SYS_REMOVEXATTR:  usize = 14;
#[cfg(target_arch = "aarch64")] const SYS_LREMOVEXATTR: usize = 15;
#[cfg(target_arch = "aarch64")] const SYS_FREMOVEXATTR: usize = 16;

#[cfg(target_arch = "x86_64")] const SYS_SETXATTR:     usize = 188;
#[cfg(target_arch = "x86_64")] const SYS_LSETXATTR:    usize = 189;
#[cfg(target_arch = "x86_64")] const SYS_FSETXATTR:    usize = 190;
#[cfg(target_arch = "x86_64")] const SYS_GETXATTR:     usize = 191;
#[cfg(target_arch = "x86_64")] const SYS_LGETXATTR:    usize = 192;
#[cfg(target_arch = "x86_64")] const SYS_FGETXATTR:    usize = 193;
#[cfg(target_arch = "x86_64")] const SYS_LISTXATTR:    usize = 194;
#[cfg(target_arch = "x86_64")] const SYS_LLISTXATTR:   usize = 195;
#[cfg(target_arch = "x86_64")] const SYS_FLISTXATTR:   usize = 196;
#[cfg(target_arch = "x86_64")] const SYS_REMOVEXATTR:  usize = 197;
#[cfg(target_arch = "x86_64")] const SYS_LREMOVEXATTR: usize = 198;
#[cfg(target_arch = "x86_64")] const SYS_FREMOVEXATTR: usize = 199;

#[cfg(target_arch = "aarch64")] const SYS_NEWFSTATAT: usize = 79;
#[cfg(target_arch = "x86_64")]  const SYS_NEWFSTATAT: usize = 262;
// faccessat2 (same number on both arches): the one that takes a flags argument.
const SYS_FACCESSAT2: usize = 439;

// `struct stat` layout (see servers/vfs/src/lib.rs's own comment above its
// `STAT_SIZE`/`st_mode`-offset constants, which this mirrors): the 128-byte
// asm-generic layout on AArch64, x86-64's native 144-byte layout elsewhere.
#[cfg(target_arch = "aarch64")] const STAT_SIZE: usize = 128;
#[cfg(target_arch = "x86_64")]  const STAT_SIZE: usize = 144;
#[cfg(target_arch = "aarch64")] const STAT_MODE_OFF: usize = 16;
#[cfg(target_arch = "x86_64")]  const STAT_MODE_OFF: usize = 24;
#[cfg(target_arch = "aarch64")] const STAT_GID_OFF: usize = 28;
#[cfg(target_arch = "x86_64")]  const STAT_GID_OFF: usize = 32;

const XATTR_CREATE:  i32 = 1;
const XATTR_REPLACE: i32 = 2;

// errno values not yet in leandros-libc's errno module (kept local, same as
// the errno consts already re-exported from there follow POSIX numbering).
const ENODATA:    i32 = 61;
const EOPNOTSUPP: i32 = 95;
const ERANGE:     i32 = 34;

const R_OK: i32 = 4;

#[cfg(target_arch = "aarch64")] const SYS_GETDENTS64: usize = 61;
#[cfg(target_arch = "x86_64")]  const SYS_GETDENTS64: usize = 217;
#[cfg(target_arch = "aarch64")] const O_DIRECTORY_X: i32 = 0o40000;
#[cfg(target_arch = "x86_64")]  const O_DIRECTORY_X: i32 = 0o200000;


fn xret(r: isize) -> isize {
    if r < 0 { set_errno(-r as i32); -1 } else { r }
}

unsafe fn raw_setxattr(path: *const u8, name: *const u8, value: *const u8, size: usize, flags: i32) -> isize {
    xret(syscall5(SYS_SETXATTR, path as usize, name as usize, value as usize, size, flags as usize))
}
unsafe fn raw_lsetxattr(path: *const u8, name: *const u8, value: *const u8, size: usize, flags: i32) -> isize {
    xret(syscall5(SYS_LSETXATTR, path as usize, name as usize, value as usize, size, flags as usize))
}
unsafe fn raw_fsetxattr(fd: i32, name: *const u8, value: *const u8, size: usize, flags: i32) -> isize {
    xret(syscall5(SYS_FSETXATTR, fd as usize, name as usize, value as usize, size, flags as usize))
}
unsafe fn raw_getxattr(path: *const u8, name: *const u8, buf: *mut u8, size: usize) -> isize {
    xret(syscall4(SYS_GETXATTR, path as usize, name as usize, buf as usize, size))
}
unsafe fn raw_lgetxattr(path: *const u8, name: *const u8, buf: *mut u8, size: usize) -> isize {
    xret(syscall4(SYS_LGETXATTR, path as usize, name as usize, buf as usize, size))
}
unsafe fn raw_fgetxattr(fd: i32, name: *const u8, buf: *mut u8, size: usize) -> isize {
    xret(syscall4(SYS_FGETXATTR, fd as usize, name as usize, buf as usize, size))
}
unsafe fn raw_listxattr(path: *const u8, buf: *mut u8, size: usize) -> isize {
    xret(syscall3(SYS_LISTXATTR, path as usize, buf as usize, size))
}
unsafe fn raw_llistxattr(path: *const u8, buf: *mut u8, size: usize) -> isize {
    xret(syscall3(SYS_LLISTXATTR, path as usize, buf as usize, size))
}
unsafe fn raw_flistxattr(fd: i32, buf: *mut u8, size: usize) -> isize {
    xret(syscall3(SYS_FLISTXATTR, fd as usize, buf as usize, size))
}
unsafe fn raw_removexattr(path: *const u8, name: *const u8) -> isize {
    xret(syscall2(SYS_REMOVEXATTR, path as usize, name as usize))
}
unsafe fn raw_lremovexattr(path: *const u8, name: *const u8) -> isize {
    xret(syscall2(SYS_LREMOVEXATTR, path as usize, name as usize))
}
unsafe fn raw_fremovexattr(fd: i32, name: *const u8) -> isize {
    xret(syscall2(SYS_FREMOVEXATTR, fd as usize, name as usize))
}

/// Fetch `st_mode` (type + permission bits) for `path`, following symlinks.
unsafe fn raw_mode(path: *const u8) -> i32 {
    let mut buf = [0u8; STAT_SIZE];
    let r = syscall4(SYS_NEWFSTATAT, AT_FDCWD as usize, path as usize, buf.as_mut_ptr() as usize, 0);
    if r < 0 { set_errno(-r as i32); return -1; }
    let p = buf.as_ptr().add(STAT_MODE_OFF) as *const u32;
    core::ptr::read_unaligned(p) as i32
}

#[cfg(target_arch = "aarch64")] const SYS_UTIMENSAT: usize = 88;
#[cfg(target_arch = "x86_64")]  const SYS_UTIMENSAT: usize = 280;
// st_mtim (sec, nsec as i64) at 88 on both ABIs — servers/vfs write_stat_times.
const STAT_MTIME_OFF: usize = 88;
// st_atim precedes st_mtim by one (sec, nsec) pair — servers/vfs write_stat_times.
const STAT_ATIME_OFF: usize = 72;

/// `st_mtim` of `path` as (sec, nsec), or None when stat fails.
unsafe fn raw_mtime(path: *const u8) -> Option<(i64, i64)> {
    let mut buf = [0u8; STAT_SIZE];
    let r = syscall4(SYS_NEWFSTATAT, AT_FDCWD as usize, path as usize, buf.as_mut_ptr() as usize, 0);
    if r < 0 { set_errno(-r as i32); return None; }
    let sec  = core::ptr::read_unaligned(buf.as_ptr().add(STAT_MTIME_OFF) as *const i64);
    let nsec = core::ptr::read_unaligned(buf.as_ptr().add(STAT_MTIME_OFF + 8) as *const i64);
    Some((sec, nsec))
}

/// `st_atim` of `path` as (sec, nsec), or None when stat fails.
unsafe fn raw_atime(path: *const u8) -> Option<(i64, i64)> {
    let mut buf = [0u8; STAT_SIZE];
    let r = syscall4(SYS_NEWFSTATAT, AT_FDCWD as usize, path as usize, buf.as_mut_ptr() as usize, 0);
    if r < 0 { set_errno(-r as i32); return None; }
    let sec  = core::ptr::read_unaligned(buf.as_ptr().add(STAT_ATIME_OFF) as *const i64);
    let nsec = core::ptr::read_unaligned(buf.as_ptr().add(STAT_ATIME_OFF + 8) as *const i64);
    Some((sec, nsec))
}

unsafe fn raw_utimensat(path: *const u8, times: *const i64) -> i32 {
    let r = syscall4(SYS_UTIMENSAT, AT_FDCWD as usize, path as usize, times as usize, 0);
    if r < 0 { set_errno(-r as i32); -1 } else { 0 }
}

/// Timestamps are real, on both backends: a new file's mtime is "now" (the
/// same clock `clock_gettime` reads — this kernel's CLOCK_REALTIME counts
/// from boot, so the two agree to within the call gap), a write moves it
/// forward, and utimensat sets it to the nanosecond. Before this, stat
/// reported every timestamp as 0 and utimensat was a kernel no-op.
unsafe fn test_timestamps(root: &[u8], name: &[u8]) -> bool {
    let mut b = [0u8; 96];
    let path = mkpath(&mut b, root, b"_ts");
    unlink(path);
    let mut t0 = timespec { tv_sec: 0, tv_nsec: 0 };
    clock_gettime(0, &mut t0); // CLOCK_REALTIME
    let fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    let m1 = match raw_mtime(path) { Some(m) => m, None => { close(fd); return report(name, false); } };
    let ns = |t: (i64, i64)| t.0 * 1_000_000_000 + t.1;
    let t0n = t0.tv_sec * 1_000_000_000 + t0.tv_nsec;
    // Created "now": not zero, not before the clock we read just before, and
    // not more than a second after it.
    if ns(m1) == 0 || ns(m1) < t0n - 20_000_000 || ns(m1) > t0n + 1_000_000_000 {
        close(fd); unlink(path); return report(name, false);
    }
    usleep(30_000); // well past the 10 ms tick either way
    if write(fd, b"x".as_ptr(), 1) != 1 { close(fd); unlink(path); return report(name, false); }
    close(fd);
    let m2 = match raw_mtime(path) { Some(m) => m, None => { unlink(path); return report(name, false); } };
    if ns(m2) <= ns(m1) { unlink(path); return report(name, false); }
    // Exact set.
    let times: [i64; 4] = [123, 456, 789_000, 12_345];
    if raw_utimensat(path, times.as_ptr()) != 0 { unlink(path); return report(name, false); }
    let m3 = raw_mtime(path);
    unlink(path);
    report(name, m3 == Some((789_000, 12_345)))
}

/// `faccessat(AT_FDCWD, path, mode, flags)`.
unsafe fn raw_faccessat_flags(path: *const u8, mode: i32, flags: i32) -> i32 {
    let r = syscall4(SYS_FACCESSAT2, AT_FDCWD as usize, path as usize, mode as usize, flags as usize);
    if r < 0 { set_errno(-r as i32); -1 } else { 0 }
}

/// `faccessat(AT_FDCWD, path, mode, 0)` — used to probe ACL-enforced access.
unsafe fn raw_faccessat(path: *const u8, mode: i32) -> i32 {
    raw_faccessat_flags(path, mode, 0)
}

/// Linux `AT_EACCESS`: check with the caller's effective ids instead of the
/// real ones. Plain `access()`/`faccessat()` without it (flags == 0) is the
/// POSIX default: real ids.
const AT_EACCESS: i32 = 0x200;

/// Build a NUL-terminated path by concatenating `root` and `suffix` (neither
/// includes its own terminator) into `buf`.
/// Where the f2fs cases run: a directory of their own on the /home volume.
const F2FS_DIR: &[u8] = b"/home/.vfstest\0";

fn mkpath<'a>(buf: &'a mut [u8; 96], root: &[u8], suffix: &[u8]) -> *const u8 {
    let mut i = 0;
    for &b in root { buf[i] = b; i += 1; }
    for &b in suffix { buf[i] = b; i += 1; }
    buf[i] = 0;
    buf.as_ptr()
}

/// Build the *basename* of `root` concatenated with `suffix`: the relative
/// symlink body that names the same file `mkpath(root, suffix)` names as an
/// absolute path (both hang off the same parent directory). For root
/// "/tmp/xa" and suffix "_symtarget" this is "xa_symtarget".
fn rel_basename<'a>(buf: &'a mut [u8; 96], root: &[u8], suffix: &[u8]) -> *const u8 {
    let start = root.iter().rposition(|&b| b == b'/').map(|p| p + 1).unwrap_or(0);
    let mut i = 0;
    for &b in &root[start..] { buf[i] = b; i += 1; }
    for &b in suffix { buf[i] = b; i += 1; }
    buf[i] = 0;
    buf.as_ptr()
}

/// Whether NUL-separated `buf[..len]` (as returned by listxattr) contains
/// `name` as one of its entries — order-insensitive.
fn contains_name(buf: &[u8], len: usize, name: &[u8]) -> bool {
    let data = &buf[..len];
    let mut start = 0;
    for i in 0..data.len() {
        if data[i] == 0 {
            if &data[start..i] == name { return true; }
            start = i + 1;
        }
    }
    false
}

// POSIX ACL wire format (little-endian): u32 version, then 8-byte entries
// {u16 e_tag, u16 e_perm, u32 e_id}; e_id is ACL_UNDEFINED_ID for tags that
// aren't qualified by a uid/gid.
const ACL_USER_OBJ:  u16 = 1;
const ACL_USER:      u16 = 2;
const ACL_GROUP_OBJ: u16 = 4;
#[allow(dead_code)]
const ACL_GROUP:     u16 = 8;
const ACL_MASK:      u16 = 0x10;
const ACL_OTHER:     u16 = 0x20;
const ACL_UNDEFINED_ID: u32 = 0xFFFFFFFF;

/// Encode `entries` (already in canonical order: USER_OBJ, USER*, GROUP_OBJ,
/// GROUP*, MASK, OTHER) into the wire format above. Returns the byte length.
fn build_acl(buf: &mut [u8], version: u32, entries: &[(u16, u16, u32)]) -> usize {
    buf[0..4].copy_from_slice(&version.to_le_bytes());
    let mut off = 4;
    for &(tag, perm, id) in entries {
        buf[off..off + 2].copy_from_slice(&tag.to_le_bytes());
        buf[off + 2..off + 4].copy_from_slice(&perm.to_le_bytes());
        buf[off + 4..off + 8].copy_from_slice(&id.to_le_bytes());
        off += 8;
    }
    off
}

/// The non-trivial ACL shared by tests 8/9: root (USER_OBJ) gets rwx, uid
/// 1000 (a named USER entry) is explicitly denied all access, GROUP_OBJ/
/// OTHER get rx, capped (and mirrored into the group mode bits) by an rx
/// MASK.
fn build_enforcing_acl(buf: &mut [u8]) -> usize {
    build_acl(buf, 2, &[
        (ACL_USER_OBJ,  0o7, ACL_UNDEFINED_ID),
        (ACL_USER,      0o0, 1000),
        (ACL_GROUP_OBJ, 0o5, ACL_UNDEFINED_ID),
        (ACL_MASK,      0o5, ACL_UNDEFINED_ID),
        (ACL_OTHER,     0o5, ACL_UNDEFINED_ID),
    ])
}

/// (1) Basic user.* set/get round-trip on a plain file: exact-size read, a
/// zero-size length query, and a too-small buffer reporting ERANGE.
unsafe fn test_xattr_basic(root: &[u8], name: &[u8]) -> bool {
    let mut pb = [0u8; 96];
    let path = mkpath(&mut pb, root, b"_basic");

    let fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    close(fd);

    if raw_setxattr(path, b"user.test\0".as_ptr(), b"hello".as_ptr(), 5, 0) != 0 {
        return report(name, false);
    }

    let mut buf = [0u8; 32];
    let n = raw_getxattr(path, b"user.test\0".as_ptr(), buf.as_mut_ptr(), buf.len());
    if n != 5 || &buf[..5] != b"hello" { return report(name, false); }

    let n0 = raw_getxattr(path, b"user.test\0".as_ptr(), core::ptr::null_mut(), 0);
    if n0 != 5 { return report(name, false); }

    let mut small = [0u8; 2];
    let ns = raw_getxattr(path, b"user.test\0".as_ptr(), small.as_mut_ptr(), 2);
    report(name, ns == -1 && get_errno() == ERANGE)
}

/// (2) Getting a never-set attribute fails ENODATA; setting an attribute in
/// an unrecognised namespace fails EOPNOTSUPP.
unsafe fn test_xattr_missing_and_unsupported(root: &[u8], name: &[u8]) -> bool {
    let mut pb = [0u8; 96];
    let path = mkpath(&mut pb, root, b"_missing");

    let fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    close(fd);

    let mut buf = [0u8; 16];
    let g = raw_getxattr(path, b"user.missing\0".as_ptr(), buf.as_mut_ptr(), buf.len());
    if g != -1 || get_errno() != ENODATA { return report(name, false); }

    let s = raw_setxattr(path, b"foo.bar\0".as_ptr(), b"x".as_ptr(), 1, 0);
    report(name, s == -1 && get_errno() == EOPNOTSUPP)
}

/// (3) listxattr enumerates every set name (order-insensitive), a size==0
/// query reports the same total length as a real read, and a freshly
/// created file lists 0.
unsafe fn test_xattr_list(root: &[u8], name: &[u8]) -> bool {
    let mut pb = [0u8; 96];
    let path = mkpath(&mut pb, root, b"_list");

    // Idempotent for a re-run in the same boot: setxattr/removexattr leave
    // their marks on the *inode*, not the file's byte content, so
    // O_CREAT|O_TRUNC against a leftover inode from an earlier run reopens
    // that same inode with its xattrs intact (this matches real filesystem
    // semantics — truncating a file never clears its xattrs). The "starts
    // empty" assumption below only holds for a genuinely fresh inode, so
    // unlink the leftover first (best-effort; ENOENT on a first run) to
    // force a new one.
    unlink(path);
    let fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    close(fd);

    let empty = raw_listxattr(path, core::ptr::null_mut(), 0);
    if empty != 0 { return report(name, false); }

    if raw_setxattr(path, b"user.a\0".as_ptr(), b"1".as_ptr(), 1, 0) != 0 { return report(name, false); }
    if raw_setxattr(path, b"user.b\0".as_ptr(), b"22".as_ptr(), 2, 0) != 0 { return report(name, false); }

    let want_len = "user.a\0".len() + "user.b\0".len();
    let len0 = raw_listxattr(path, core::ptr::null_mut(), 0);
    if len0 < 0 || len0 as usize != want_len { return report(name, false); }

    let mut buf = [0u8; 64];
    let len = raw_listxattr(path, buf.as_mut_ptr(), buf.len());
    if len < 0 || len as usize != want_len { return report(name, false); }

    report(name,
        contains_name(&buf, len as usize, b"user.a")
        && contains_name(&buf, len as usize, b"user.b"))
}

/// (4) XATTR_CREATE refuses an already-existing attribute (EEXIST);
/// XATTR_REPLACE refuses a missing one (ENODATA).
unsafe fn test_xattr_create_replace(root: &[u8], name: &[u8]) -> bool {
    let mut pb = [0u8; 96];
    let path = mkpath(&mut pb, root, b"_cr");

    let fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    close(fd);

    if raw_setxattr(path, b"user.x\0".as_ptr(), b"1".as_ptr(), 1, 0) != 0 { return report(name, false); }

    let create_existing = raw_setxattr(path, b"user.x\0".as_ptr(), b"2".as_ptr(), 1, XATTR_CREATE);
    if create_existing != -1 || get_errno() != EEXIST { return report(name, false); }

    let replace_missing = raw_setxattr(path, b"user.y\0".as_ptr(), b"1".as_ptr(), 1, XATTR_REPLACE);
    report(name, replace_missing == -1 && get_errno() == ENODATA)
}

/// (5) removexattr deletes an attribute: a subsequent get reports ENODATA,
/// listxattr no longer includes it, and removing it again also fails
/// ENODATA.
unsafe fn test_xattr_remove(root: &[u8], name: &[u8]) -> bool {
    let mut pb = [0u8; 96];
    let path = mkpath(&mut pb, root, b"_rm");

    let fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    close(fd);

    if raw_setxattr(path, b"user.z\0".as_ptr(), b"v\0".as_ptr(), 1, 0) != 0 { return report(name, false); }
    if raw_removexattr(path, b"user.z\0".as_ptr()) != 0 { return report(name, false); }

    let mut buf = [0u8; 16];
    if raw_getxattr(path, b"user.z\0".as_ptr(), buf.as_mut_ptr(), buf.len()) != -1
        || get_errno() != ENODATA { return report(name, false); }

    let mut lbuf = [0u8; 32];
    let llen = raw_listxattr(path, lbuf.as_mut_ptr(), lbuf.len());
    if llen < 0 || contains_name(&lbuf, llen as usize, b"user.z") { return report(name, false); }

    report(name, raw_removexattr(path, b"user.z\0".as_ptr()) == -1 && get_errno() == ENODATA)
}

/// (6) user.* is forbidden on the symlink object itself (lsetxattr → EPERM,
/// lremovexattr also fails), but plain setxattr through the same path
/// follows the link and mutates the *target*'s attributes, leaving the link
/// object itself with none of its own.
/// `relative_link` picks the symlink-target form each backend can resolve
/// today: tmpfs follows absolute targets but misresolves relative ones,
/// f2fs follows relative targets but can't re-anchor absolute ones outside
/// the volume (both are pre-existing open()-path gaps, not xattr behavior —
/// see the open-issues notes).
unsafe fn test_xattr_symlink(root: &[u8], name: &[u8], relative_link: bool) -> bool {
    let mut tb = [0u8; 96];
    let target = mkpath(&mut tb, root, b"_symtarget");
    let mut lb = [0u8; 96];
    let link = mkpath(&mut lb, root, b"_symlink");

    // Idempotent: this runs once per (backend, body-form), so clear any link or
    // target a prior form left behind or the second symlink() would EEXIST.
    unlink(link);
    unlink(target);

    let fd = open(target, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    close(fd);

    // The relative body is the target's basename (both share the parent dir),
    // which for these roots is "<root-basename>_symtarget".
    let mut rb = [0u8; 96];
    let rel_body = rel_basename(&mut rb, root, b"_symtarget");
    let link_target: *const u8 = if relative_link { rel_body } else { target };
    if raw_symlink(link_target, link) != 0 { return report(name, false); }

    if raw_lsetxattr(link, b"user.a\0".as_ptr(), b"x".as_ptr(), 1, 0) != -1 || get_errno() != EPERM {
        return report(name, false);
    }
    if raw_lremovexattr(link, b"user.a\0".as_ptr()) != -1 { return report(name, false); }

    if raw_setxattr(link, b"user.a\0".as_ptr(), b"ok\0".as_ptr(), 2, 0) != 0 {
        return report(name, false);
    }

    let mut buf = [0u8; 8];
    let n = raw_getxattr(target, b"user.a\0".as_ptr(), buf.as_mut_ptr(), buf.len());
    if n != 2 || &buf[..2] != b"ok" { return report(name, false); }

    let lg = raw_lgetxattr(link, b"user.a\0".as_ptr(), buf.as_mut_ptr(), buf.len());
    if lg != -1 || get_errno() != ENODATA { return report(name, false); }

    let mut lbuf = [0u8; 16];
    let llen = raw_llistxattr(link, lbuf.as_mut_ptr(), lbuf.len());
    report(name, llen == 0)
}

/// Create `link -> body`, open it *following* the link, and check the bytes
/// read back equal `want`. The caller owns cleanup of `link`.
///
/// The read-back is the load-bearing assertion: a symlink that misresolves to
/// a wrong-but-existing empty node opens fine and returns 0 bytes at rc 0 — a
/// silent success. Comparing content, not just the open result, catches it.
unsafe fn symlink_reads_back(body: *const u8, link: *const u8, want: &[u8]) -> bool {
    if raw_symlink(body, link) != 0 { return false; }
    let fd = open(link, O_RDONLY, 0);
    if fd < 0 { return false; }
    let mut buf = [0u8; 64];
    let n = read(fd, buf.as_mut_ptr(), buf.len());
    close(fd);
    n == want.len() as isize && &buf[..want.len()] == want
}

/// A symlink must resolve to its target in BOTH body forms, and reading through
/// it must return the target's bytes:
///   * relative body — resolved against the link's own directory;
///   * absolute body — resolved from the process root, back through the mount
///     point (the f2fs case `ln -s /home/x l` inside /home, a separate volume, that
///     used to ENOENT).
/// Runs on whichever backend `root` names; reports the two forms separately.
unsafe fn test_symlink_read(root: &[u8], rel_name: &[u8], abs_name: &[u8]) -> bool {
    let mut tb = [0u8; 96];
    let target = mkpath(&mut tb, root, b"_rtgt");
    let mut lb = [0u8; 96];
    let link = mkpath(&mut lb, root, b"_rlink");
    let mut rb = [0u8; 96];
    let rel_body = rel_basename(&mut rb, root, b"_rtgt");

    unlink(link);
    unlink(target);

    let want = b"symlink-ok\n";
    let fd = open(target, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    let w = if fd < 0 { -1 } else { let r = write(fd, want.as_ptr(), want.len()); close(fd); r };
    if w != want.len() as isize {
        let a = report(rel_name, false);
        let b = report(abs_name, false);
        return a && b;
    }

    let rel_ok = symlink_reads_back(rel_body, link, want);
    unlink(link);
    let abs_ok = symlink_reads_back(target, link, want);
    unlink(link);
    unlink(target);

    let a = report(rel_name, rel_ok);
    let b = report(abs_name, abs_ok);
    a && b
}

/// A hard link of a symlink is the same symlink: it reads through to the same file. And a descriptor opened with O_PATH
/// has no contents, so its file's size cannot be changed through it (EBADF).
unsafe fn test_symlink_hard_link(root: &[u8], name: &[u8], trunc_name: &[u8]) -> bool {
    let (mut tb, mut lb, mut hb, mut rb) = ([0u8; 96], [0u8; 96], [0u8; 96], [0u8; 96]);
    let (target, l, h) = (mkpath(&mut tb, root, b"_htgt"), mkpath(&mut lb, root, b"_hsym"), mkpath(&mut hb, root, b"_hlnk"));
    let body = rel_basename(&mut rb, root, b"_htgt");
    unlink(h); unlink(l); unlink(target);
    let want = b"hard-link-ok\n";
    let fd = open(target, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    let mut ok = fd >= 0 && write(fd, want.as_ptr(), want.len()) == want.len() as isize;
    if fd >= 0 { close(fd); }
    ok = ok && symlink_reads_back(body, l, want) && link(l, h) == 0;
    // The first name goes: the second one still knows the target.
    for gone in [false, true] {
        if gone { ok = unlink(l) == 0 && ok; }
        let fd = open(h, O_RDONLY, 0);
        let mut buf = [0u8; 64];
        let n = if fd < 0 { -1 } else { let n = read(fd, buf.as_mut_ptr(), buf.len()); close(fd); n };
        ok = ok && n == want.len() as isize && &buf[..want.len()] == want;
    }
    let a = report(name, ok);
    let fd = open(target, O_PATH_X, 0);
    let t = fd >= 0 && raw_ftruncate(fd, 4096) == -1 && get_errno() == EBADF;
    if fd >= 0 { close(fd); }
    unlink(h); unlink(l); unlink(target);
    let b = report(trunc_name, t);
    a && b
}

/// A tmpfs symlink whose absolute body names a path on another mount (f2fs at
/// /home) resolves across the boundary — the VFS re-dispatches the resolved
/// path. The reverse (an f2fs link out of the volume) is covered by
/// `test_f2fs_abs_symlink_escape`.
unsafe fn test_symlink_cross_mount(name: &[u8]) -> bool {
    let target = b"/home/.vfstest/xsl_xtgt\0".as_ptr();
    let link   = b"/tmp/xsl_xlink\0".as_ptr();
    unlink(link);
    unlink(target);

    let want = b"cross-mount\n";
    let fd = open(target, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    let w = if fd < 0 { -1 } else { let r = write(fd, want.as_ptr(), want.len()); close(fd); r };
    if w != want.len() as isize { return report(name, false); }

    let ok = symlink_reads_back(target, link, want);
    unlink(link);
    unlink(target);
    report(name, ok)
}

/// (7) fsetxattr/fgetxattr/flistxattr/fremovexattr all operate on an
/// already-open fd, matching the path forms' behavior, on both backends.
unsafe fn test_xattr_fd(root: &[u8], name: &[u8]) -> bool {
    let mut pb = [0u8; 96];
    let path = mkpath(&mut pb, root, b"_fd");

    let fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }

    if raw_fsetxattr(fd, b"user.fd\0".as_ptr(), b"val".as_ptr(), 3, 0) != 0 {
        close(fd);
        return report(name, false);
    }

    let mut buf = [0u8; 8];
    let n = raw_fgetxattr(fd, b"user.fd\0".as_ptr(), buf.as_mut_ptr(), buf.len());
    if n != 3 || &buf[..3] != b"val" { close(fd); return report(name, false); }

    let mut lbuf = [0u8; 16];
    let llen = raw_flistxattr(fd, lbuf.as_mut_ptr(), lbuf.len());
    if llen < 0 || !contains_name(&lbuf, llen as usize, b"user.fd") {
        close(fd);
        return report(name, false);
    }

    if raw_fremovexattr(fd, b"user.fd\0".as_ptr()) != 0 { close(fd); return report(name, false); }
    let after = raw_fgetxattr(fd, b"user.fd\0".as_ptr(), buf.as_mut_ptr(), buf.len());
    close(fd);
    report(name, after == -1 && get_errno() == ENODATA)
}

/// (8) A non-trivial ACL (root full access, uid 1000 explicitly denied,
/// group/other rx via an rx MASK) is accepted, updates the file's group
/// mode bits to the MASK permissions, shows up in listxattr, and round-trips
/// byte-for-byte through getxattr.
unsafe fn test_xattr_acl_basic(root: &[u8], name: &[u8]) -> bool {
    let mut pb = [0u8; 96];
    let path = mkpath(&mut pb, root, b"_acl");

    let fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0o755);
    if fd < 0 { return report(name, false); }
    close(fd);

    let mut acl = [0u8; 64];
    let acl_len = build_enforcing_acl(&mut acl);

    if raw_setxattr(path, b"system.posix_acl_access\0".as_ptr(), acl.as_ptr(), acl_len, 0) != 0 {
        return report(name, false);
    }

    let mode = raw_mode(path);
    if mode < 0 || (mode & 0o070) >> 3 != 0o5 { return report(name, false); }

    let mut lbuf = [0u8; 64];
    let llen = raw_listxattr(path, lbuf.as_mut_ptr(), lbuf.len());
    if llen < 0 || !contains_name(&lbuf, llen as usize, b"system.posix_acl_access") {
        return report(name, false);
    }

    let mut rbuf = [0u8; 64];
    let rlen = raw_getxattr(path, b"system.posix_acl_access\0".as_ptr(), rbuf.as_mut_ptr(), rbuf.len());
    report(name, rlen >= 0 && rlen as usize == acl_len && rbuf[..acl_len] == acl[..acl_len])
}

/// (9) The ACL from (8) actually gates access: an unprivileged uid named in
/// the ACL with perm 0 is denied both open(O_RDONLY) and faccessat(R_OK),
/// while the same uid opens a same-mode file *without* an ACL just fine.
unsafe fn test_xattr_acl_enforcement(root: &[u8], name: &[u8]) -> bool {
    let mut ab = [0u8; 96];
    let acl_path = mkpath(&mut ab, root, b"_aclenf");
    let mut nb = [0u8; 96];
    let noacl_path = mkpath(&mut nb, root, b"_noaclenf");

    let fd1 = open(acl_path, O_CREAT | O_WRONLY | O_TRUNC, 0o755);
    if fd1 < 0 { return report(name, false); }
    close(fd1);
    let fd2 = open(noacl_path, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    if fd2 < 0 { return report(name, false); }
    close(fd2);

    let mut acl = [0u8; 64];
    let acl_len = build_enforcing_acl(&mut acl);
    if raw_setxattr(acl_path, b"system.posix_acl_access\0".as_ptr(), acl.as_ptr(), acl_len, 0) != 0 {
        return report(name, false);
    }

    let pid = fork();
    if pid == 0 {
        if setuid(1000) != 0 { exit(1); }

        let denied_open = open(acl_path, O_RDONLY, 0) == -1 && get_errno() == EACCES;
        let denied_access = raw_faccessat(acl_path, R_OK) == -1 && get_errno() == EACCES;

        let allowed_fd = open(noacl_path, O_RDONLY, 0);
        let allowed_open = allowed_fd >= 0;
        if allowed_fd >= 0 { close(allowed_fd); }

        exit(if denied_open && denied_access && allowed_open { 0 } else { 1 });
    }
    let mut status: i32 = -1;
    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
    report(name, status == 0)
}

/// (10) A malformed ACL (bad version, or a named USER entry with no MASK) is
/// rejected with EINVAL. A trivial ACL (only the three base entries) is
/// accepted but applied as a plain chmod: it is not stored, so it does not
/// show up in listxattr, and the mode bits change accordingly.
unsafe fn test_xattr_acl_malformed_trivial(root: &[u8], name: &[u8]) -> bool {
    let mut b1 = [0u8; 96];
    let bad_version_path = mkpath(&mut b1, root, b"_aclbadver");
    let mut b2 = [0u8; 96];
    let no_mask_path = mkpath(&mut b2, root, b"_aclnomask");
    let mut b3 = [0u8; 96];
    let trivial_path = mkpath(&mut b3, root, b"_acltrivial");

    for p in [bad_version_path, no_mask_path, trivial_path] {
        let fd = open(p, O_CREAT | O_WRONLY | O_TRUNC, 0o600);
        if fd < 0 { return report(name, false); }
        close(fd);
    }

    let mut bad = [0u8; 64];
    let bad_len = build_acl(&mut bad, 1, &[
        (ACL_USER_OBJ,  0o6, ACL_UNDEFINED_ID),
        (ACL_GROUP_OBJ, 0o4, ACL_UNDEFINED_ID),
        (ACL_OTHER,     0o4, ACL_UNDEFINED_ID),
    ]);
    let bad_ver = raw_setxattr(bad_version_path, b"system.posix_acl_access\0".as_ptr(), bad.as_ptr(), bad_len, 0);
    if bad_ver != -1 || get_errno() != EINVAL { return report(name, false); }

    let mut nomask = [0u8; 64];
    let nomask_len = build_acl(&mut nomask, 2, &[
        (ACL_USER_OBJ,  0o7, ACL_UNDEFINED_ID),
        (ACL_USER,      0o0, 1000),
        (ACL_GROUP_OBJ, 0o5, ACL_UNDEFINED_ID),
        (ACL_OTHER,     0o5, ACL_UNDEFINED_ID),
    ]);
    let nomask_r = raw_setxattr(no_mask_path, b"system.posix_acl_access\0".as_ptr(), nomask.as_ptr(), nomask_len, 0);
    if nomask_r != -1 || get_errno() != EINVAL { return report(name, false); }

    let mut triv = [0u8; 64];
    let triv_len = build_acl(&mut triv, 2, &[
        (ACL_USER_OBJ,  0o6, ACL_UNDEFINED_ID),
        (ACL_GROUP_OBJ, 0o4, ACL_UNDEFINED_ID),
        (ACL_OTHER,     0o4, ACL_UNDEFINED_ID),
    ]);
    if raw_setxattr(trivial_path, b"system.posix_acl_access\0".as_ptr(), triv.as_ptr(), triv_len, 0) != 0 {
        return report(name, false);
    }

    let mut lbuf = [0u8; 64];
    let llen = raw_listxattr(trivial_path, lbuf.as_mut_ptr(), lbuf.len());
    if llen < 0 || contains_name(&lbuf, llen as usize, b"system.posix_acl_access") {
        return report(name, false);
    }

    let mode = raw_mode(trivial_path);
    report(name, mode >= 0 && (mode & 0o777) == 0o644)
}

/// L10.1: one read(2) of 8 MiB from the raw disk node must return all 8 MiB
/// (the block read path used to stop after its 256 KiB bounce chunk).
static mut BLK_BUF: [u8; 8 << 20] = [0; 8 << 20];
unsafe fn test_blockdev_full_read() -> bool {
    let name = b"blockdev_full_read\0";
    let mut fd = -1;
    for p in [&b"/dev/vda\0"[..], &b"/dev/nvme0n1\0"[..], &b"/dev/sda\0"[..]] {
        fd = open(p.as_ptr(), O_RDONLY, 0);
        if fd >= 0 { break; }
    }
    if fd < 0 { return report(name, false); }
    let want = 8usize << 20;
    let buf = core::ptr::addr_of_mut!(BLK_BUF) as *mut u8;
    let n = read(fd, buf, want);
    close(fd);
    report(name, n as usize == want)
}

/// /proc/partitions (Linux format) and the EBUSY rules for an open partition:
/// BLKRRPART on the disk and BLKPG_DEL_PARTITION both fail while a partition
/// of it is open, and the rescan succeeds once it is closed.
static mut PP_BUF: [u8; 2048] = [0; 2048];
unsafe fn test_proc_partitions() -> bool {
    let name = b"proc_partitions\0";
    let fd = open(b"/proc/partitions\0".as_ptr(), O_RDONLY, 0);
    if fd < 0 { return report(name, false); }
    let buf = core::ptr::addr_of_mut!(PP_BUF) as *mut u8;
    let n = read(fd, buf, 2048);
    close(fd);
    if n <= 0 { return report(name, false); }
    let txt = core::slice::from_raw_parts(buf, n as usize);
    let hdr = b"major minor  #blocks  name\n\n";
    if txt.len() < hdr.len() || &txt[..hdr.len()] != &hdr[..] { return report(name, false); }
    // The first entry is a whole disk; its partitions follow it.
    let mut disk = [0u8; 32];
    let mut dl = 0usize;
    let mut part = [0u8; 32];
    let mut pl = 0usize;
    for line in txt[hdr.len()..].split(|&c| c == b'\n') {
        let mut f = line.split(|&c| c == b' ').filter(|x| !x.is_empty());
        let (_, _, blocks, nm) = match (f.next(), f.next(), f.next(), f.next()) {
            (Some(a), Some(b), Some(c), Some(d)) => (a, b, c, d), _ => continue };
        if !blocks.iter().all(|c| c.is_ascii_digit()) || nm.len() >= 30 { return report(name, false); }
        if dl == 0 { disk[..nm.len()].copy_from_slice(nm); dl = nm.len(); }
        else if pl == 0 && nm.len() > dl && nm.starts_with(&disk[..dl]) { part[..nm.len()].copy_from_slice(nm); pl = nm.len(); }
    }
    if dl == 0 { return report(name, false); }
    if pl == 0 { return report(name, true); } // no partitioned disk in this boot
    let mut dp = [0u8; 48];
    dp[..5].copy_from_slice(b"/dev/");
    dp[5..5 + dl].copy_from_slice(&disk[..dl]);
    let mut pp = [0u8; 48];
    pp[..5].copy_from_slice(b"/dev/");
    pp[5..5 + pl].copy_from_slice(&part[..pl]);
    let dfd = open(dp.as_ptr(), O_RDONLY, 0);
    let pfd = open(pp.as_ptr(), O_RDONLY, 0);
    if dfd < 0 || pfd < 0 { return report(name, false); }
    let mut ok = true;
    if ioctl(dfd, 0x125F, 0) != -1 || get_errno() != 16 { ok = false; } // BLKRRPART: EBUSY
    let mut pno = 0u32;
    let mut m = 1u32;
    for &c in part[..pl].iter().rev() { if !c.is_ascii_digit() { break; } pno += (c - b'0') as u32 * m; m *= 10; }
    let mut pt = [0u8; 152];
    pt[16..20].copy_from_slice(&(pno as i32).to_le_bytes());
    let mut arg = [0u8; 24];
    arg[0..4].copy_from_slice(&2i32.to_le_bytes()); // BLKPG_DEL_PARTITION
    arg[16..24].copy_from_slice(&(pt.as_ptr() as u64).to_le_bytes());
    if ioctl(dfd, 0x1269, arg.as_ptr() as usize) != -1 || get_errno() != 16 { ok = false; }
    close(pfd);
    if ioctl(dfd, 0x125F, 0) != 0 { ok = false; }
    close(dfd);
    report(name, ok)
}

/// /proc/diskstats (Linux 5.5+ layout, what bottom/iostat build their disk
/// tables from): every device of /proc/partitions has a line with the same
/// major/minor/name and 14 or more numeric counters after the name.
static mut DS_BUF: [u8; 4096] = [0; 4096];
static mut DS_PART: [u8; 2048] = [0; 2048];
unsafe fn read_proc(path: &[u8], buf: *mut u8, cap: usize) -> usize {
    let fd = open(path.as_ptr(), O_RDONLY, 0);
    if fd < 0 { return 0; }
    let n = read(fd, buf, cap);
    close(fd);
    if n <= 0 { 0 } else { n as usize }
}
unsafe fn test_proc_diskstats() -> bool {
    let name = b"proc_diskstats\0";
    let pn = read_proc(b"/proc/partitions\0", core::ptr::addr_of_mut!(DS_PART) as *mut u8, 2048);
    let dn = read_proc(b"/proc/diskstats\0", core::ptr::addr_of_mut!(DS_BUF) as *mut u8, 4096);
    if pn == 0 || dn == 0 { return report(name, false); }
    let parts = core::slice::from_raw_parts(core::ptr::addr_of!(DS_PART) as *const u8, pn);
    let stats = core::slice::from_raw_parts(core::ptr::addr_of!(DS_BUF) as *const u8, dn);
    let mut seen = 0usize;
    for line in parts.split(|&c| c == b'\n').skip(2) {
        let mut f = line.split(|&c| c == b' ').filter(|x| !x.is_empty());
        let (maj, min, _, nm) = match (f.next(), f.next(), f.next(), f.next()) {
            (Some(a), Some(b), Some(c), Some(d)) => (a, b, c, d), _ => continue };
        let mut found = false;
        for sl in stats.split(|&c| c == b'\n') {
            let mut g = sl.split(|&c| c == b' ').filter(|x| !x.is_empty());
            let (a, b, c) = match (g.next(), g.next(), g.next()) {
                (Some(a), Some(b), Some(c)) => (a, b, c), _ => continue };
            if a != maj || b != min || c != nm { continue; }
            let nums = g.filter(|x| !x.is_empty() && x.iter().all(|d| d.is_ascii_digit())).count();
            if nums >= 14 { found = true; }
        }
        if !found { return report(name, false); }
        seen += 1;
    }
    if seen == 0 { return report(name, false); }
    // Real counters: a file written and fsynced under F2FS_DIR must raise the
    // summed write sectors (field 7 after the name; whole disks include their
    // partitions, so only whole-disk-and-partition sums are compared as a total).
    let before = diskstats_wsectors();
    let b_cols = diskstats_cols();
    let mut pb = [0u8; 96];
    let path = mkpath(&mut pb, b"/home/.vfstest/dstat", b"");
    unlink(path);
    let fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    let chunk = [0x5au8; 4096];
    let mut ok = true;
    for _ in 0..64 { if write(fd, chunk.as_ptr(), chunk.len()) != chunk.len() as isize { ok = false; break; } }
    close(fd);
    syscall1(leandros_libc::syscall::nr::SYNC, 0);
    unlink(path);
    let after = diskstats_wsectors();
    let a_cols = diskstats_cols();
    // Counter columns (0-based after the name): 0 reads, 3 read ms, 4 writes, 7 write ms,
    // 9 io ms, 15 flushes. Since boot there were reads, writes, flushes and time; none went
    // backwards across the write+sync. Discards (11..14) are the business of `vfstest
    // discard`; read merges (1) stay 0: the layer never merges reads.
    for c in [0usize, 4, 15] { if a_cols[c] == 0 { ok = false; } }
    if a_cols[3] == 0 && a_cols[7] == 0 { ok = false; }
    if a_cols[9] == 0 { ok = false; }
    for c in [0usize, 2, 3, 4, 6, 7, 9, 10, 15, 16] { if a_cols[c] < b_cols[c] { ok = false; } }
    if a_cols[4] <= b_cols[4] { ok = false; }
    report(name, ok && after > before)
}

/// Per-column sums of the 17 counters over every /proc/diskstats line.
unsafe fn diskstats_cols() -> [u64; 17] {
    let dn = read_proc(b"/proc/diskstats\0", core::ptr::addr_of_mut!(DS_BUF) as *mut u8, 4096);
    let stats = core::slice::from_raw_parts(core::ptr::addr_of!(DS_BUF) as *const u8, dn);
    let mut t = [0u64; 17];
    for sl in stats.split(|&c| c == b'\n') {
        let g = sl.split(|&c| c == b' ').filter(|x| !x.is_empty()).skip(3);
        for (i, v) in g.take(17).enumerate() {
            let mut n = 0u64;
            for &d in v { if d.is_ascii_digit() { n = n * 10 + (d - b'0') as u64; } }
            t[i] += n;
        }
    }
    t
}

/// Every /proc/diskstats line as its 17 counters (in file order, at most 16 lines); returns the line count.
unsafe fn diskstats_lines(out: &mut [[u64; 17]; 16]) -> usize {
    let dn = read_proc(b"/proc/diskstats\0", core::ptr::addr_of_mut!(DS_BUF) as *mut u8, 4096);
    let stats = core::slice::from_raw_parts(core::ptr::addr_of!(DS_BUF) as *const u8, dn);
    let mut k = 0usize;
    for sl in stats.split(|&c| c == b'\n') {
        if k == out.len() { break; }
        let g = sl.split(|&c| c == b' ').filter(|x| !x.is_empty()).skip(3);
        let mut any = false;
        out[k] = [0; 17];
        for (i, v) in g.take(17).enumerate() {
            any = true;
            let mut n = 0u64;
            for &d in v { if d.is_ascii_digit() { n = n * 10 + (d - b'0') as u64; } }
            out[k][i] = n;
        }
        if any { k += 1; }
    }
    k
}

#[cfg(target_arch = "aarch64")] const NR_FSYNC: usize = 82;
#[cfg(target_arch = "x86_64")] const NR_FSYNC: usize = 74;
/// Device requests per small fsync: 20 appends of 4 KiB, each followed by fsync, on the f2fs volume. The busiest
/// device line must show at most 3.5 writes and 1.25 flushes per fsync (measured: 3 writes = data, node, checkpoint
/// pack; 1 flush). A write-back or commit path that issues one more request per fsync (lane pcfsync) fails here;
/// the times of those requests are not deterministic, their number is.
unsafe fn test_fsync_small_io() -> bool {
    let name = b"fsync_small_io\0";
    const N: u64 = 20;
    let mut pb = [0u8; 96];
    let path = mkpath(&mut pb, b"/home/.vfstest/fsio", b"");
    unlink(path);
    let fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    let chunk = [0x5au8; 4096];
    let mut ok = write(fd, chunk.as_ptr(), chunk.len()) == chunk.len() as isize && syscall1(NR_FSYNC, fd as usize) == 0;
    syscall1(leandros_libc::syscall::nr::SYNC, 0);
    let mut a = [[0u64; 17]; 16];
    let mut b = [[0u64; 17]; 16];
    let na = diskstats_lines(&mut a);
    for _ in 0..N {
        if write(fd, chunk.as_ptr(), chunk.len()) != chunk.len() as isize || syscall1(NR_FSYNC, fd as usize) != 0 { ok = false; break; }
    }
    let nb = diskstats_lines(&mut b);
    close(fd);
    unlink(path);
    if na != nb || na == 0 { return report(name, false); }
    let mut best = (0u64, 0u64);
    for i in 0..na {
        let w = b[i][4].saturating_sub(a[i][4]);
        if w > best.0 { best = (w, b[i][15].saturating_sub(a[i][15])); }
    }
    if best.0 < N || best.0 * 2 > N * 7 || best.1 * 4 > N * 5 { ok = false; }
    report(name, ok)
}

/// Sum of the "sectors written" column (7th counter) over /proc/diskstats.
unsafe fn diskstats_wsectors() -> u64 {
    let dn = read_proc(b"/proc/diskstats\0", core::ptr::addr_of_mut!(DS_BUF) as *mut u8, 4096);
    let stats = core::slice::from_raw_parts(core::ptr::addr_of!(DS_BUF) as *const u8, dn);
    let mut tot = 0u64;
    for sl in stats.split(|&c| c == b'\n') {
        let mut g = sl.split(|&c| c == b' ').filter(|x| !x.is_empty()).skip(3);
        // reads, merges, sectors, ticks, writes, merges, sectors
        if let Some(v) = g.nth(6) {
            let mut n = 0u64;
            for &d in v { if d.is_ascii_digit() { n = n * 10 + (d - b'0') as u64; } }
            tot += n;
        }
    }
    tot
}


// ── absolute / escaping symlinks on a non-root f2fs mount ────────────────────
//
// /home is its own f2fs volume. A symlink there whose body is absolute, or a
// relative one that climbs above the volume root, must continue in the task's
// namespace (the VFS restarts lookup from the process root and crosses mounts),
// not be re-rooted at the volume root.
#[cfg(target_arch = "aarch64")] const O_NOFOLLOW_X: i32 = 0o100000;
#[cfg(target_arch = "x86_64")]  const O_NOFOLLOW_X: i32 = 0o400000;
const AT_SYMLINK_NOFOLLOW_X: usize = 0x100;

unsafe fn xstat_mode(path: *const u8, nofollow: bool) -> i32 {
    let mut buf = [0u8; STAT_SIZE];
    let fl = if nofollow { AT_SYMLINK_NOFOLLOW_X } else { 0 };
    let r = syscall4(SYS_NEWFSTATAT, AT_FDCWD as usize, path as usize, buf.as_mut_ptr() as usize, fl);
    if r < 0 { set_errno(-r as i32); return -1; }
    core::ptr::read_unaligned(buf.as_ptr().add(STAT_MODE_OFF) as *const u32) as i32
}

unsafe fn reads_some(path: *const u8) -> bool {
    let fd = open(path, O_RDONLY, 0);
    if fd < 0 { return false; }
    let mut b = [0u8; 16];
    let n = read(fd, b.as_mut_ptr(), 16);
    close(fd);
    n > 0
}

/// open(O_DIRECTORY) + getdents64: does the listing contain `want` (no NUL)?
unsafe fn dir_lists(path: *const u8, want: &[u8]) -> bool {
    let fd = open(path, O_DIRECTORY_X, 0);
    if fd < 0 { return false; }
    let buf = (&raw mut BUF_B).cast::<u8>();
    let mut found = false;
    loop {
        let r = syscall3(SYS_GETDENTS64, fd as usize, buf as usize, 4096);
        if r <= 0 { break; }
        let mut o = 0usize;
        while o < r as usize {
            let reclen = *(buf.add(o + 16) as *const u16) as usize;
            let nm = buf.add(o + 19);
            let mut l = 0; while *nm.add(l) != 0 { l += 1; }
            if core::slice::from_raw_parts(nm, l) == want { found = true; }
            o += reclen;
        }
    }
    close(fd);
    found
}

unsafe fn chk(n: u8, c: bool) -> bool {
    if !c { let e = get_errno(); let b = [b'x', b's', b'_', b's', b't', b'e', b'p', b'0' + n / 10, b'0' + n % 10, b' ', b'e', b'=', b'0' + ((e / 100) % 10) as u8, b'0' + ((e / 10) % 10) as u8, b'0' + (e % 10) as u8, b'\n']; write(STDOUT_FILENO, b.as_ptr(), 16); }
    c
}

/// Regression (f2fsabssym): a link on the pivoted ROOT volume (its mount prefix
/// is the stale pre-pivot "/mnt") into a VFS-served tree must still redirect
/// from the task's own "/", not from a phantom "/mnt" view.
unsafe fn test_root_link_to_vfs_tree(name: &[u8]) -> bool {
    unlink(b"/vfstest_rl_run\0".as_ptr());
    let mut r = raw_symlink(b"/run\0".as_ptr(), b"/vfstest_rl_run\0".as_ptr()) == 0;
    let m = xstat_mode(b"/vfstest_rl_run\0".as_ptr(), false);
    r &= chk(1, m >= 0 && (m & 0o170000) == 0o040000);
    let m = xstat_mode(b"/vfstest_rl_run/.\0".as_ptr(), false);
    r &= chk(2, m >= 0 && (m & 0o170000) == 0o040000);
    let m = xstat_mode(b"/var/run\0".as_ptr(), false);
    r &= chk(3, m >= 0 && (m & 0o170000) == 0o040000);
    unlink(b"/vfstest_rl_run\0".as_ptr());
    report(name, r)
}

unsafe fn test_f2fs_abs_symlink_escape(name: &[u8]) -> bool {
    for l in [&b"/home/.vfstest/xs_af\0"[..], b"/home/.vfstest/xs_ad\0", b"/home/.vfstest/xs_rf\0",
              b"/home/.vfstest/xs_rd\0", b"/home/.vfstest/xs_la\0", b"/home/.vfstest/xs_lb\0",
              b"/home/.vfstest/xs_lc\0", b"/tmp/xs_ld\0"] {
        unlink(l.as_ptr());
    }
    let mut ok = true;
    ok &= raw_symlink(b"/etc/passwd\0".as_ptr(), b"/home/.vfstest/xs_af\0".as_ptr()) == 0;
    ok &= raw_symlink(b"/etc\0".as_ptr(), b"/home/.vfstest/xs_ad\0".as_ptr()) == 0;
    ok &= raw_symlink(b"../../etc/passwd\0".as_ptr(), b"/home/.vfstest/xs_rf\0".as_ptr()) == 0;
    ok &= raw_symlink(b"../../etc\0".as_ptr(), b"/home/.vfstest/xs_rd\0".as_ptr()) == 0;
    ok &= raw_symlink(b"/home/.vfstest/xs_lb\0".as_ptr(), b"/home/.vfstest/xs_la\0".as_ptr()) == 0;
    ok &= raw_symlink(b"/home/.vfstest/xs_la\0".as_ptr(), b"/home/.vfstest/xs_lb\0".as_ptr()) == 0;
    ok &= raw_symlink(b"/tmp/xs_ld\0".as_ptr(), b"/home/.vfstest/xs_lc\0".as_ptr()) == 0;
    ok &= raw_symlink(b"/home/.vfstest/xs_lc\0".as_ptr(), b"/tmp/xs_ld\0".as_ptr()) == 0;
    if !ok { return report(name, false); }

    let mut r = true;
    for (f, dd) in [(&b"/home/.vfstest/xs_af\0"[..], &b"/home/.vfstest/xs_ad\0"[..]),
                    (b"/home/.vfstest/xs_rf\0", b"/home/.vfstest/xs_rd\0")] {
        // final component
        let m = xstat_mode(f.as_ptr(), false);
        r &= chk(1, m >= 0 && (m & 0o170000) == 0o100000);
        r &= chk(2, reads_some(f.as_ptr()));
        // lstat sees the link itself; O_NOFOLLOW on the final link is ELOOP
        let lm = xstat_mode(f.as_ptr(), true);
        r &= chk(3, lm >= 0 && (lm & 0o170000) == 0o120000);
        let fd = open(f.as_ptr(), O_RDONLY | O_NOFOLLOW_X, 0);
        if fd >= 0 { close(fd); r = false; } else { r &= chk(4, get_errno() == 40); }
        // directory component + as a directory
        let mut pb = [0u8; 96];
        let n = dd.len() - 1;
        pb[..n].copy_from_slice(&dd[..n]);
        let suf = b"/passwd\0";
        pb[n..n + suf.len()].copy_from_slice(suf);
        let m = xstat_mode(pb.as_ptr(), false);
        r &= chk(5, m >= 0 && (m & 0o170000) == 0o100000);
        r &= chk(6, reads_some(pb.as_ptr()));
        let fd = open(pb.as_ptr(), O_RDONLY | O_NOFOLLOW_X, 0); // final is a plain file
        if fd < 0 { r = false; } else { close(fd); }
        let m = xstat_mode(dd.as_ptr(), false);
        r &= chk(7, m >= 0 && (m & 0o170000) == 0o040000);
        r &= chk(8, dir_lists(dd.as_ptr(), b"passwd"));
        let lm = xstat_mode(dd.as_ptr(), true);
        r &= chk(9, lm >= 0 && (lm & 0o170000) == 0o120000);
    }
    // loops: f2fs<->f2fs and f2fs<->tmpfs must end in ELOOP
    for lp in [&b"/home/.vfstest/xs_la\0"[..], b"/home/.vfstest/xs_lc\0"] {
        let fd = open(lp.as_ptr(), O_RDONLY, 0);
        if fd >= 0 { close(fd); r = false; } else { r &= chk(10, get_errno() == 40); }
        r &= chk(11, xstat_mode(lp.as_ptr(), false) < 0 && get_errno() == 40);
    }
    for l in [&b"/home/.vfstest/xs_af\0"[..], b"/home/.vfstest/xs_ad\0", b"/home/.vfstest/xs_rf\0",
              b"/home/.vfstest/xs_rd\0", b"/home/.vfstest/xs_la\0", b"/home/.vfstest/xs_lb\0",
              b"/home/.vfstest/xs_lc\0", b"/tmp/xs_ld\0"] {
        unlink(l.as_ptr());
    }
    report(name, r)
}

/// Absolute symlinks inside a chroot whose root lies on the f2fs volume stay in
/// the chroot: (a) jail a directory below the volume root, (b) jail the mount
/// root itself (/home). Runs in a forked child (chroot is irreversible).
unsafe fn test_f2fs_chroot_abs_symlink(name: &[u8]) -> bool {
    unlink(b"/home/.vfstest/xj/in\0".as_ptr());
    unlink(b"/home/.vfstest/xj/out\0".as_ptr());
    unlink(b"/home/.vfstest/xj/tgt\0".as_ptr());
    rmdir(b"/home/.vfstest/xj\0".as_ptr());
    unlink(b"/home/.vfstest/xh_in\0".as_ptr());
    unlink(b"/home/.vfstest/xh_tgt\0".as_ptr());
    let mut ok = true;
    ok &= mkdir(b"/home/.vfstest/xj\0".as_ptr(), 0o755) == 0;
    let w = |p: &[u8]| { let fd = open(p.as_ptr(), O_CREAT | O_WRONLY | O_TRUNC, 0o644);
        if fd < 0 { false } else { let n = write(fd, b"data\n".as_ptr(), 5); close(fd); n == 5 } };
    ok &= w(b"/home/.vfstest/xj/tgt\0");
    ok &= w(b"/home/.vfstest/xh_tgt\0");
    ok &= raw_symlink(b"/tgt\0".as_ptr(), b"/home/.vfstest/xj/in\0".as_ptr()) == 0;
    ok &= raw_symlink(b"/etc/passwd\0".as_ptr(), b"/home/.vfstest/xj/out\0".as_ptr()) == 0;
    ok &= raw_symlink(b"/.vfstest/xh_tgt\0".as_ptr(), b"/home/.vfstest/xh_in\0".as_ptr()) == 0;
    if !ok { return report(name, false); }

    let pid = fork();
    if pid == 0 {
        if raw_chroot(b"/home/.vfstest/xj\0".as_ptr()) != 0 { exit(1); }
        if !reads_some(b"/in\0".as_ptr()) { exit(2); }          // re-anchored in the jail
        let fd = open(b"/out\0".as_ptr(), O_RDONLY, 0);          // /etc/passwd is not in the jail
        if fd >= 0 { exit(3); }
        if get_errno() != 2 { exit(4); }
        exit(0);
    }
    let mut st: i32 = -1;
    wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
    let a = st == 0;
    let pid = fork();
    if pid == 0 {
        if raw_chroot(b"/home\0".as_ptr()) != 0 { exit(1); }
        if !reads_some(b"/.vfstest/xh_in\0".as_ptr()) { exit(2); }
        exit(0);
    }
    let mut st2: i32 = -1;
    wait4(pid, &mut st2 as *mut i32, 0, core::ptr::null_mut());
    let b = st2 == 0;
    unlink(b"/home/.vfstest/xj/in\0".as_ptr());
    unlink(b"/home/.vfstest/xj/out\0".as_ptr());
    unlink(b"/home/.vfstest/xj/tgt\0".as_ptr());
    rmdir(b"/home/.vfstest/xj\0".as_ptr());
    unlink(b"/home/.vfstest/xh_in\0".as_ptr());
    unlink(b"/home/.vfstest/xh_tgt\0".as_ptr());
    report(name, a && b)
}

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *const *const u8, envp: *const *const u8) -> i32 {
    if argc >= 3 && *(*argv.add(1)) == b'c' && *(*argv.add(1)).add(8) == b'-' { return chrootsb::exe_mode((*(*argv.add(2)) - b'0') as i32); }
    if argc >= 2 && *(*argv.add(1)) == b'c' { return chrootsb::run(); }
    if argc >= 4 && *(*argv.add(1)) == b'd' { return discard::run(*argv.add(2), *(*argv.add(3)) == b'y'); }
    let mut failures = 0;
    init_knobs(envp);
    if KNOB_ONLY_LEN != 0 {
        // Debug filter (VFSTEST_ONLY=<substring>, or vfstest.only= on the kernel command line):
        // run only the listed cases that match, then stop.
        mkdir(F2FS_DIR.as_ptr(), 0o755);
        if knob_only_matches(b"vfast_storm_f2fs") && !test_vfast_storm(b"/home/.vfstest", b"vfast_storm_f2fs\0") { failures += 1; }
        if knob_only_matches(b"vfast_storm_mnt") && !test_vfast_storm(b"/mnt", b"vfast_storm_mnt\0") { failures += 1; }
        if knob_only_matches(b"fallocate_tmpfs") && !test_fallocate_tmpfs() { failures += 1; }
        if knob_only_matches(b"create_unlink_race") && !test_create_unlink_race(b"/tmp", b"create_unlink_race_tmpfs\0") { failures += 1; }
        if knob_only_matches(b"create_unlink_race") && !test_create_unlink_race(b"/home/.vfstest", b"create_unlink_race_f2fs\0") { failures += 1; }
        return failures;
    }

    // The f2fs cases run on the /home volume (its own mount, like /data was),
    // in a directory of their own that is removed again at the end. With no
    // home volume attached, /home is the root's own and they run there.
    mkdir(F2FS_DIR.as_ptr(), 0o755);

    if !test_pipe_epipe(b"pipe_epipe_sigpipe\0") { failures += 1; }
    if !test_writev_sigpipe(b"writev_pipe_sigpipe\0") { failures += 1; }
    if !test_socket_sigpipe(b"socket_sigpipe\0") { failures += 1; }
    if !test_fifo_f2fs() { failures += 1; }
    if !test_dup2_last_ref_mounted(b"dup2_last_ref_mounted\0") { failures += 1; }
    if !test_fd_int_args(b"fd_int_args\0") { failures += 1; }
    if !test_export_vs_sibling_close(b"export_vs_sibling_close\0") { failures += 1; }
    if !test_kobjcount(b"kobjcount_release\0") { failures += 1; }
    if !test_fifo_on(b"/home/.vfstest", b"fifo_f2fs_block\0", 0) { failures += 1; }
    if !test_fifo_on(b"/home/.vfstest", b"fifo_f2fs_nonblock\0", 1) { failures += 1; }
    if !test_fifo_on(b"/home/.vfstest", b"fifo_f2fs_rdwr\0", 2) { failures += 1; }
    if !test_fifo_on(b"/home/.vfstest", b"fifo_f2fs_crossuser\0", 3) { failures += 1; }
    if !test_fifo_on(b"/home/.vfstest", b"fifo_f2fs_poll\0", 4) { failures += 1; }
    if !test_fifo_on(b"/home/.vfstest", b"fifo_f2fs_reuse\0", 5) { failures += 1; }
    if !test_fifo_on(b"/tmp", b"fifo_tmpfs_block\0", 0) { failures += 1; }
    if !test_fifo_on(b"/tmp", b"fifo_tmpfs_nonblock\0", 1) { failures += 1; }
    if !test_fifo_on(b"/tmp", b"fifo_tmpfs_rdwr\0", 2) { failures += 1; }
    if !test_fifo_on(b"/tmp", b"fifo_tmpfs_crossuser\0", 3) { failures += 1; }
    if !test_fifo_on(b"/tmp", b"fifo_tmpfs_poll\0", 4) { failures += 1; }
    if !test_fifo_on(b"/tmp", b"fifo_tmpfs_reuse\0", 5) { failures += 1; }
    if !test_rename_unsupported_flags(b"/home/.vfstest", b"rename_flags_einval_f2fs\0", &[4, 5, 3, 6, 8]) { failures += 1; }
    if !test_rename_unsupported_flags(b"/tmp", b"rename_flags_einval_tmpfs\0", &[4]) { failures += 1; }
    if !test_rename_exchange(b"/tmp", b"rename_exchange_tmpfs\0") { failures += 1; }
    if !test_rename_exchange(b"/home/.vfstest", b"rename_exchange_f2fs\0") { failures += 1; }
    if !test_fifo_extra(b"/home/.vfstest", b"fifo_f2fs_x_priv\0", 0) { failures += 1; }
    if !test_fifo_extra(b"/tmp", b"fifo_tmpfs_x_priv\0", 0) { failures += 1; }
    if !test_fifo_extra(b"/home/.vfstest", b"fifo_f2fs_x_chdir\0", 1) { failures += 1; }
    if !test_fifo_extra(b"/tmp", b"fifo_tmpfs_x_chdir\0", 1) { failures += 1; }
    if !test_fifo_extra(b"/home/.vfstest", b"fifo_f2fs_x_opath\0", 2) { failures += 1; }
    if !test_fifo_extra(b"/tmp", b"fifo_tmpfs_x_opath\0", 2) { failures += 1; }
    if !test_fifo_extra(b"/home/.vfstest", b"fifo_f2fs_x_deleted\0", 7) { failures += 1; }
    if !test_fifo_extra(b"/tmp", b"fifo_tmpfs_x_deleted\0", 7) { failures += 1; }
    if !test_fifo_extra(b"/home/.vfstest", b"fifo_f2fs_x_cpu\0", 3) { failures += 1; }
    if !test_fifo_extra(b"/tmp", b"fifo_tmpfs_x_cpu\0", 3) { failures += 1; }
    if !test_fifo_extra(b"/home/.vfstest", b"fifo_f2fs_x_hup\0", 4) { failures += 1; }
    if !test_fifo_extra(b"/tmp", b"fifo_tmpfs_x_hup\0", 4) { failures += 1; }
    if !test_fifo_extra(b"/home/.vfstest", b"fifo_f2fs_x_rdwrpoll\0", 5) { failures += 1; }
    if !test_fifo_extra(b"/tmp", b"fifo_tmpfs_x_rdwrpoll\0", 5) { failures += 1; }
    if !test_fifo_more(b"/home/.vfstest", b"fifo_f2fs_m_meta\0", 0) { failures += 1; }
    if !test_fifo_more(b"/home/.vfstest", b"fifo_f2fs_m_rdwrref\0", 1) { failures += 1; }
    if !test_fifo_more(b"/home/.vfstest", b"fifo_f2fs_m_emfile\0", 2) { failures += 1; }
    if !test_fifo_more(b"/home/.vfstest", b"fifo_f2fs_m_restart\0", 3) { failures += 1; }
    if !test_fifo_more(b"/home/.vfstest", b"fifo_f2fs_m_stop\0", 4) { failures += 1; }
    if !test_fifo_more(b"/home/.vfstest", b"fifo_f2fs_m_eintr\0", 5) { failures += 1; }
    if !test_fifo_more(b"/home/.vfstest", b"fifo_f2fs_m_stat\0", 6) { failures += 1; }
    if !test_fifo_more(b"/home/.vfstest", b"fifo_f2fs_m_churn\0", 7) { failures += 1; }
    if !test_fifo_more(b"/tmp", b"fifo_tmpfs_m_meta\0", 0) { failures += 1; }
    if !test_fifo_more(b"/tmp", b"fifo_tmpfs_m_rdwrref\0", 1) { failures += 1; }
    if !test_fifo_more(b"/tmp", b"fifo_tmpfs_m_emfile\0", 2) { failures += 1; }
    if !test_fifo_more(b"/tmp", b"fifo_tmpfs_m_restart\0", 3) { failures += 1; }
    if !test_fifo_more(b"/tmp", b"fifo_tmpfs_m_stop\0", 4) { failures += 1; }
    if !test_fifo_more(b"/tmp", b"fifo_tmpfs_m_eintr\0", 5) { failures += 1; }
    if !test_fifo_more(b"/tmp", b"fifo_tmpfs_m_stat\0", 6) { failures += 1; }
    if !test_fifo_more(b"/tmp", b"fifo_tmpfs_m_churn\0", 7) { failures += 1; }
    if !test_fifo_more(b"/tmp", b"fifo_tmpfs_m_ro\0", 8) { failures += 1; }
    if !test_fifo_more(b"/home/.vfstest", b"fifo_f2fs_m_ro\0", 9) { failures += 1; }
    if !test_unix_rename_on(b"/home/.vfstest", b"unix_rename_f2fs\0") { failures += 1; }
    if !test_unix_rename_on(b"/tmp", b"unix_rename_tmpfs\0") { failures += 1; }
    if !test_unix_bind_on(b"/home/.vfstest", b"unix_bind_f2fs\0") { failures += 1; }
    if !test_unix_bind_on(b"/tmp", b"unix_bind_tmpfs\0") { failures += 1; }
    if !test_mknod_nodev() { failures += 1; }
    if !test_whiteout_unpriv() { failures += 1; }
    if !test_blockdev_full_read() { failures += 1; }
    if !test_proc_partitions() { failures += 1; }
    if !test_proc_diskstats() { failures += 1; }
    if !test_fsync_small_io() { failures += 1; }
    if !test_rmdir() { failures += 1; }
    if !test_pathsem_on(b"/tmp", b"pathsem_tmpfs\0") { failures += 1; }
    if !test_pathsem_on(b"/home/.vfstest", b"pathsem_f2fs\0") { failures += 1; }
    if !test_vfast_on(b"/tmp", b"vfast_tmpfs\0") { failures += 1; }
    if !test_vfast_on(b"/home/.vfstest", b"vfast_f2fs\0") { failures += 1; }
    if !test_vfast_perm(b"/tmp", b"vfast_perm_tmpfs\0") { failures += 1; }
    if !test_vfast_perm(b"/home/.vfstest", b"vfast_perm_f2fs\0") { failures += 1; }
    if !test_vfast_storm(b"/home/.vfstest", b"vfast_storm_f2fs\0") { failures += 1; }
    if !test_vfast_storm(b"/mnt", b"vfast_storm_mnt\0") { failures += 1; }
    if !test_vfast_open(b"/tmp", b"vfast_open_tmpfs\0") { failures += 1; }
    if !test_vfast_open(b"/home/.vfstest", b"vfast_open_f2fs\0") { failures += 1; }
    if !test_ofd_many() { failures += 1; }
    // vp4 (vfastneg): definitive ENOENT of stat / access, on tmpfs, f2fs under /home and the root mount itself.
    if !test_vfast_neg(b"/tmp", b"vfast_neg_tmpfs\0") { failures += 1; }
    if !test_vfast_neg(b"/home/.vfstest", b"vfast_neg_f2fs\0") { failures += 1; }
    if !test_vfast_neg(b"", b"vfast_neg_root\0") { failures += 1; }
    if !test_vfast_neg_perm(b"/vp4perm", b"vfast_neg_perm_root\0") { failures += 1; }
    if !test_vfast_neg_storm(b"/home/.vfstest", b"vfast_neg_storm_f2fs\0") { failures += 1; }
    if !test_vfast_neg_storm(b"", b"vfast_neg_storm_root\0") { failures += 1; }
    // lane oomreport: a user buffer with an unmapped/PROT_NONE tail gives a short count, EFAULT only at 0 bytes.
    if !test_partial_fault_file(b"/tmp/vt_pf\0", b"partial_fault_tmpfs\0") { failures += 1; }
    if !test_partial_fault_file(b"/home/.vfstest/vt_pf\0", b"partial_fault_f2fs\0") { failures += 1; }
    if !test_partial_fault_pipe() { failures += 1; }
    if !test_rename() { failures += 1; }
    if !test_rename_replace(b"/tmp", b"rename_replace_tmpfs\0") { failures += 1; }
    if !test_rename_replace(b"/home/.vfstest", b"rename_replace_f2fs\0") { failures += 1; }
    if !test_flock_conflict() { failures += 1; }
    if !test_fcntl_byte_range_conflict() { failures += 1; }
    if !test_mount_fd_share_stress() { failures += 1; }
    if !test_reopen_while_renamed(b"reopen_renamed_file\0", false) { failures += 1; }
    if !test_reopen_while_renamed(b"reopen_renamed_dir\0", true) { failures += 1; }
    if !test_ofd_locks(b"/tmp/vt_ofd_lock\0", b"ofd_locks_tmpfs\0") { failures += 1; }
    if !test_ofd_locks(b"/home/.vfstest/vt_ofd_lock\0", b"ofd_locks_f2fs\0") { failures += 1; }
    if !test_permission_enforced() { failures += 1; }
    if !test_devfs_rename() { failures += 1; }
    if !test_f2fs_ownership_enforced() { failures += 1; }
    if !test_sgid_dir(b"/home/.vfstest", b"sgid_dir_f2fs\0") { failures += 1; }
    if !test_sendfile_offset(b"/tmp", b"sendfile_offset_tmpfs\0") { failures += 1; }
    if !test_sendfile_offset(b"/home/.vfstest", b"sendfile_offset_f2fs\0") { failures += 1; }
    if !test_access_real_vs_effective(b"/tmp", b"access_real_vs_effective_tmpfs\0") { failures += 1; }
    if !test_access_real_vs_effective(b"/home/.vfstest", b"access_real_vs_effective_f2fs\0") { failures += 1; }
    if !test_chroot_confines_symlink_resolution() { failures += 1; }
    if !test_f2fs_abs_symlink_escape(b"f2fs_abs_symlink_escape\0") { failures += 1; }
    if !test_root_link_to_vfs_tree(b"root_link_to_vfs_tree\0") { failures += 1; }
    if !test_f2fs_chroot_abs_symlink(b"f2fs_chroot_abs_symlink\0") { failures += 1; }
    if !test_stdev_distinct() { failures += 1; }
    if !test_statx_mnt_id() { failures += 1; }
    if !test_stat_fstat_dev() { failures += 1; }
    if !test_fdinfo_shared_offset() { failures += 1; }
    if !test_epoll_free_slots() { failures += 1; }
    if !test_statx_mnt_id_ns() { failures += 1; }

    // O_APPEND, on both backends: the f2fs pair is the regression (appends
    // through the mount proxy wrote from offset 0), the tmpfs pair is the
    // control that the VFS-owned path still behaves the same way.
    if !test_append_across_opens(b"/home/.vfstest", b"append_across_opens_f2fs\0") { failures += 1; }
    if !test_append_across_opens(b"/tmp", b"append_across_opens_tmpfs\0") { failures += 1; }
    if !test_append_after_lseek(b"/home/.vfstest", b"append_after_lseek_f2fs\0") { failures += 1; }
    if !test_pwrite_setfl_append(b"/home/.vfstest", b"pwrite_setfl_append_f2fs\0") { failures += 1; }
    if !test_pwrite_setfl_append(b"/tmp", b"pwrite_setfl_append_tmpfs\0") { failures += 1; }
    // pread on an O_WRONLY descriptor and pwrite on an O_RDONLY one are EBADF (Linux), per filesystem.
    if !test_pio_accmode(b"/home/.vfstest", b"pio_accmode_f2fs\0") { failures += 1; }
    if !test_pio_accmode(b"/tmp", b"pio_accmode_tmpfs\0") { failures += 1; }

    // Extended attributes / POSIX ACLs, each run against both the tmpfs
    // mount at /tmp and the f2fs home volume at /home (in /home/.vfstest).
    if !test_xattr_basic(b"/tmp/xa", b"xattr_basic_tmpfs\0") { failures += 1; }
    if !test_xattr_basic(b"/home/.vfstest/xa", b"xattr_basic_f2fs\0") { failures += 1; }
    if !test_xattr_missing_and_unsupported(b"/tmp/xa", b"xattr_missing_unsupported_tmpfs\0") { failures += 1; }
    if !test_xattr_missing_and_unsupported(b"/home/.vfstest/xa", b"xattr_missing_unsupported_f2fs\0") { failures += 1; }
    if !test_xattr_list(b"/tmp/xa", b"xattr_list_tmpfs\0") { failures += 1; }
    if !test_xattr_list(b"/home/.vfstest/xa", b"xattr_list_f2fs\0") { failures += 1; }
    if !test_xattr_create_replace(b"/tmp/xa", b"xattr_create_replace_tmpfs\0") { failures += 1; }
    if !test_xattr_create_replace(b"/home/.vfstest/xa", b"xattr_create_replace_f2fs\0") { failures += 1; }
    if !test_xattr_remove(b"/tmp/xa", b"xattr_remove_tmpfs\0") { failures += 1; }
    if !test_xattr_remove(b"/home/.vfstest/xa", b"xattr_remove_f2fs\0") { failures += 1; }
    // Both symlink body forms on both backends (previously only each backend's
    // then-working form: absolute on tmpfs, relative on f2fs).
    if !test_xattr_symlink(b"/tmp/xa", b"xattr_symlink_tmpfs_abs\0", false) { failures += 1; }
    if !test_xattr_symlink(b"/tmp/xa", b"xattr_symlink_tmpfs_rel\0", true) { failures += 1; }
    if !test_xattr_symlink(b"/home/.vfstest/xa", b"xattr_symlink_f2fs_abs\0", false) { failures += 1; }
    if !test_xattr_symlink(b"/home/.vfstest/xa", b"xattr_symlink_f2fs_rel\0", true) { failures += 1; }
    if !test_xattr_fd(b"/tmp/xa", b"xattr_fd_tmpfs\0") { failures += 1; }
    if !test_xattr_fd(b"/home/.vfstest/xa", b"xattr_fd_f2fs\0") { failures += 1; }
    if !test_xattr_acl_basic(b"/tmp/xa", b"xattr_acl_basic_tmpfs\0") { failures += 1; }
    if !test_xattr_acl_basic(b"/home/.vfstest/xa", b"xattr_acl_basic_f2fs\0") { failures += 1; }
    if !test_xattr_acl_enforcement(b"/tmp/xa", b"xattr_acl_enforcement_tmpfs\0") { failures += 1; }
    if !test_xattr_acl_enforcement(b"/home/.vfstest/xa", b"xattr_acl_enforcement_f2fs\0") { failures += 1; }
    if !test_xattr_acl_malformed_trivial(b"/tmp/xa", b"xattr_acl_malformed_trivial_tmpfs\0") { failures += 1; }
    if !test_xattr_acl_malformed_trivial(b"/home/.vfstest/xa", b"xattr_acl_malformed_trivial_f2fs\0") { failures += 1; }

    // Symlink target resolution: both body forms on both backends, verified by
    // reading the target's bytes through the link (a silent-empty misresolve
    // would pass an open-only check but fail this one), plus a tmpfs->f2fs
    // cross-mount body.
    if !test_symlink_read(b"/tmp/xa", b"symlink_read_relative_tmpfs\0", b"symlink_read_absolute_tmpfs\0") { failures += 1; }
    if !test_symlink_read(b"/home/.vfstest/xa", b"symlink_read_relative_f2fs\0", b"symlink_read_absolute_f2fs\0") { failures += 1; }
    if !test_symlink_hard_link(b"/tmp/xa", b"symlink_hard_link_tmpfs\0", b"ftruncate_o_path_tmpfs\0") { failures += 1; }
    if !test_symlink_hard_link(b"/home/.vfstest/xa", b"symlink_hard_link_f2fs\0", b"ftruncate_o_path_f2fs\0") { failures += 1; }
    if !test_symlink_cross_mount(b"symlink_cross_mount_tmpfs_to_f2fs\0") { failures += 1; }

    if !test_fd_layout() { failures += 1; }
    if !test_timestamps(b"/tmp/xa", b"timestamps_tmpfs\0") { failures += 1; }
    if !test_timestamps(b"/home/.vfstest/xa", b"timestamps_f2fs\0") { failures += 1; }
    if !test_atime_relatime(b"/tmp/xa", b"atime_relatime_tmpfs\0") { failures += 1; }
    if !test_atime_relatime(b"/home/.vfstest/xa", b"atime_relatime_f2fs\0") { failures += 1; }

    // tmpfs file size (lane tmpcap): files grow page by page, bounded by the
    // tmpfs page budget, instead of a fixed 32 KiB in-struct array.
    if !test_tmpfs_large_rw() { failures += 1; }
    if !test_getdents_efault() { failures += 1; }
    if !test_tmpfs_sparse_hole() { failures += 1; }
    if !test_tmpfs_truncate() { failures += 1; }
    if !test_tmpfs_append_big() { failures += 1; }
    if !test_tmpfs_cp_multi_mb() { failures += 1; }
    if !test_tmpfs_unlink_frees() { failures += 1; }
    if !test_tmpfs_mmap_sparse() { failures += 1; }
    if !test_tmpfs_shared_offset() { failures += 1; }
    if !test_tmpfs_enospc() { failures += 1; }
    if !test_fallocate_tmpfs() { failures += 1; }
    if !test_create_unlink_race(b"/tmp", b"create_unlink_race_tmpfs\0") { failures += 1; }
    if !test_create_unlink_race(b"/home/.vfstest", b"create_unlink_race_f2fs\0") { failures += 1; }
    if !test_fallocate_f2fs() { failures += 1; }
    // Range operations (lane fsrange): fallocate modes and validation, copy_file_range,
    // reflink ioctls, SEEK_DATA/SEEK_HOLE.
    if !test_falloc_keep_size() { failures += 1; }
    if !test_falloc_punch() { failures += 1; }
    if !test_falloc_zero() { failures += 1; }
    if !test_falloc_bad_mode() { failures += 1; }
    if !test_falloc_ro() { failures += 1; }
    if !test_falloc_append_only() { failures += 1; }
    if !test_cfr_sparse() { failures += 1; }
    if !test_cfr_cross_mount() { failures += 1; }
    if !test_cfr_overlap_einval() { failures += 1; }
    if !test_ficlone_eopnotsupp() { failures += 1; }
    if !test_seek_data_hole_f2fs() { failures += 1; }
    if !test_chattr_immutable_f2fs() { failures += 1; }
    if !test_chattr_append_f2fs() { failures += 1; }
    if !test_chattr_openfd_immutable() { failures += 1; }
    if !test_chattr_openfd_append() { failures += 1; }
    if !test_setflags_ro() { failures += 1; }
    if !test_falloc_enospc_size() { failures += 1; }
    if !test_falloc_reserve_f2fs() { failures += 1; }
    if !test_cfr_sigkill() { failures += 1; }
    if !test_cfr_edge() { failures += 1; }
    if !test_fiemap_count_cap() { failures += 1; }
    if !test_seek_sparse_1t() { failures += 1; }
    if !test_dev_zero_big_read() { failures += 1; }
    if !test_mount_table_tmpfs() { failures += 1; }
    if !test_fsctx_tmpfs() { failures += 1; }
    if !test_tmpfs_abs_unlink() { failures += 1; }
    if !test_fsctx_params() { failures += 1; }
    if !test_fsctx_attr() { failures += 1; }
    if !test_fsctx_reconfigure() { failures += 1; }
    if !test_fsctx_perm() { failures += 1; }
    if !test_fsctx_ns0() { failures += 1; }
    if !test_fsctx_kstage_gone() { failures += 1; }
    if !test_fsctx_many_live() { failures += 1; }
    if !test_fsctx_log_ring() { failures += 1; }
    if !test_fsctx_comma() { failures += 1; }
    if !test_fsctx_chroot_target() { failures += 1; }
    if !test_fsctx_double_attach() { failures += 1; }
    if !test_fsctx_fd_pinned() { failures += 1; }

    // The xattr/ACL cases leave their files behind (on tmpfs too); on the
    // persistent /home volume they would pile up, so remove them, then the
    // directory. Anything unexpected keeps the directory around for a look.
    for f in [&b"vt_owned"[..], b"xa_acl", b"xa_aclbadver", b"xa_aclenf", b"xa_aclnomask",
              b"xa_acltrivial", b"xa_basic", b"xa_cr", b"xa_fd", b"xa_list", b"xa_missing",
              b"xa_noaclenf", b"xa_rm", b"xa_symlink", b"xa_symtarget"] {
        let mut pb = [0u8; 96];
        unlink(mkpath(&mut pb, b"/home/.vfstest/", f));
    }
    rmdir(F2FS_DIR.as_ptr());

    puts(b"--- vfstest done ---\0".as_ptr());
    failures
}

/// rmdir() must remove an empty tmpfs directory, refuse a non-empty one with
/// ENOTEMPTY, and succeed once the directory really is empty.
unsafe fn test_rmdir() -> bool {
    let name = b"rmdir\0";

    if mkdir(b"/tmp/vt_dir\0".as_ptr(), 0o755) != 0 { return report(name, false); }
    if rmdir(b"/tmp/vt_dir\0".as_ptr()) != 0 { return report(name, false); }
    // Gone: re-opening without O_CREAT must fail.
    if open(b"/tmp/vt_dir\0".as_ptr(), O_RDONLY, 0) != -1 { return report(name, false); }

    if mkdir(b"/tmp/vt_dir2\0".as_ptr(), 0o755) != 0 { return report(name, false); }
    let fd = open(b"/tmp/vt_dir2/f.txt\0".as_ptr(), O_CREAT | O_WRONLY, 0o644);
    if fd < 0 { return report(name, false); }
    close(fd);

    if rmdir(b"/tmp/vt_dir2\0".as_ptr()) != -1 || get_errno() != ENOTEMPTY {
        return report(name, false);
    }
    if unlink(b"/tmp/vt_dir2/f.txt\0".as_ptr()) != 0 { return report(name, false); }
    report(name, rmdir(b"/tmp/vt_dir2\0".as_ptr()) == 0)
}

/// rename() must move a tmpfs file: the old path disappears, the new path
/// serves the same content.
unsafe fn test_rename() -> bool {
    let name = b"rename\0";

    let fd = open(b"/tmp/vt_a\0".as_ptr(), O_CREAT | O_WRONLY, 0o644);
    if fd < 0 { return report(name, false); }
    write(fd, b"hello".as_ptr(), 5);
    close(fd);

    if rename(b"/tmp/vt_a\0".as_ptr(), b"/tmp/vt_b\0".as_ptr()) != 0 {
        return report(name, false);
    }
    if open(b"/tmp/vt_a\0".as_ptr(), O_RDONLY, 0) != -1 { return report(name, false); }

    let fd2 = open(b"/tmp/vt_b\0".as_ptr(), O_RDONLY, 0);
    if fd2 < 0 { return report(name, false); }
    let mut buf = [0u8; 5];
    let n = read(fd2, buf.as_mut_ptr(), 5);
    close(fd2);
    report(name, n == 5 && &buf == b"hello")
}

/// POSIX rename must atomically REPLACE an existing destination, and the
/// renameat form must resolve relative names against real dirfds. Together
/// these are the atomic-write idiom every config/state writer uses (tempfile
/// in an opened directory, then renameat over the live name — cosmic-config,
/// atomicwrites, dconf, ...). `dir` parameterizes the filesystem: /tmp for
/// tmpfs, /home/.vfstest for f2fs. RENAME_NOREPLACE must still refuse with EEXIST.
unsafe fn test_rename_replace(dir: &[u8], name: &[u8]) -> bool {
    let mut src = [0u8; 64]; let mut dst = [0u8; 64];
    let dlen = dir.len();
    src[..dlen].copy_from_slice(dir); src[dlen..dlen + 7].copy_from_slice(b"/renr_s");
    dst[..dlen].copy_from_slice(dir); dst[dlen..dlen + 7].copy_from_slice(b"/renr_d");

    let fd = open(src.as_ptr(), O_CREAT | O_WRONLY, 0o644);
    if fd < 0 { return report(name, false); }
    write(fd, b"SRC".as_ptr(), 3);
    close(fd);
    let fd = open(dst.as_ptr(), O_CREAT | O_WRONLY, 0o644);
    if fd < 0 { return report(name, false); }
    write(fd, b"OLDDATA".as_ptr(), 7);
    close(fd);

    // Replace an existing destination: must succeed, dest serves src's bytes,
    // src's name is gone.
    if rename(src.as_ptr(), dst.as_ptr()) != 0 { return report(name, false); }
    if open(src.as_ptr(), O_RDONLY, 0) != -1 { return report(name, false); }
    let fd = open(dst.as_ptr(), O_RDONLY, 0);
    if fd < 0 { return report(name, false); }
    let mut buf = [0u8; 8];
    let n = read(fd, buf.as_mut_ptr(), 8);
    close(fd);
    if n != 3 || &buf[..3] != b"SRC" { return report(name, false); }

    // Dirfd-relative renameat2: names resolve against the opened directory,
    // not the cwd (the shape atomicwrites uses after tempfile_in).
    let mut dbuf = [0u8; 64];
    dbuf[..dlen].copy_from_slice(dir); // NUL-terminated by the zeroed buffer
    let dfd = open(dbuf.as_ptr(), O_RDONLY, 0);
    if dfd < 0 { return report(name, false); }
    let r = syscall5(SYS_RENAMEAT2, dfd as usize, b"renr_d\0".as_ptr() as usize,
                     dfd as usize, b"renr_e\0".as_ptr() as usize, 0);
    if r < 0 { close(dfd); return report(name, false); }
    let mut moved = [0u8; 64];
    moved[..dlen].copy_from_slice(dir); moved[dlen..dlen + 7].copy_from_slice(b"/renr_e");
    let fd = open(moved.as_ptr(), O_RDONLY, 0);
    if fd < 0 { close(dfd); return report(name, false); }
    close(fd);

    // RENAME_NOREPLACE onto an existing name must still refuse with EEXIST.
    let fd = open(dst.as_ptr(), O_CREAT | O_WRONLY, 0o644);
    close(fd);
    let r = syscall5(SYS_RENAMEAT2, dfd as usize, b"renr_e\0".as_ptr() as usize,
                     dfd as usize, b"renr_d\0".as_ptr() as usize, RENAME_NOREPLACE);
    close(dfd);
    let noreplace_ok = r == -17; // EEXIST
    unlink(dst.as_ptr());
    unlink(moved.as_ptr());
    report(name, noreplace_ok)
}

/// renameat2 flags the filesystem does not implement (the old tmpfs and f2fs:
/// RENAME_WHITEOUT), and combinations no filesystem takes, are EINVAL and overwrite nothing (lane memfs: a symlink out of memfs used
/// to reach these with the flags ignored).
unsafe fn test_rename_unsupported_flags(dir: &[u8], name: &[u8], flags: &[usize]) -> bool {
    let mut a = [0u8; 64]; let mut b = [0u8; 64];
    a[..dir.len()].copy_from_slice(dir); b[..dir.len()].copy_from_slice(dir);
    a[dir.len()..dir.len() + 6].copy_from_slice(b"/rx_a\0");
    b[dir.len()..dir.len() + 6].copy_from_slice(b"/rx_b\0");
    for (p, d) in [(&a, b"AAA"), (&b, b"BBB")] {
        let fd = open(p.as_ptr(), O_CREAT | O_WRONLY | O_TRUNC, 0o644);
        if fd < 0 { return report(name, false); }
        write(fd, d.as_ptr(), 3);
        close(fd);
    }
    let refused = flags.iter().all(|&f| syscall5(SYS_RENAMEAT2, -100isize as usize, a.as_ptr() as usize, -100isize as usize, b.as_ptr() as usize, f)
        == if f == 5 { -17 } else { -22 }); // NOREPLACE | WHITEOUT: that the new name exists is seen first, as on Linux
    let rb = |p: &[u8; 64]| -> [u8; 3] {
        let mut x = [0u8; 3];
        let fd = open(p.as_ptr(), O_RDONLY, 0);
        if fd >= 0 { read(fd, x.as_mut_ptr(), 3); close(fd); }
        x
    };
    let ok = refused && &rb(&a) == b"AAA" && &rb(&b) == b"BBB";
    unlink(a.as_ptr()); unlink(b.as_ptr());
    report(name, ok)
}

/// renameat2(RENAME_EXCHANGE): the two names change places, whatever they are; `..`, link counts, open descriptors and
/// what a lookup had cached follow. A missing name is ENOENT, a directory into itself EINVAL.
unsafe fn test_rename_exchange(dir: &[u8], name: &[u8]) -> bool {
    fn at(dir: &[u8], rel: &[u8]) -> [u8; 96] {
        let mut p = [0u8; 96];
        p[..dir.len()].copy_from_slice(dir);
        p[dir.len()] = b'/';
        p[dir.len() + 1..dir.len() + 1 + rel.len()].copy_from_slice(rel);
        p
    }
    let xchg = |a: &[u8], b: &[u8]| {
        let (a, b) = (at(dir, a), at(dir, b));
        syscall5(SYS_RENAMEAT2, -100isize as usize, a.as_ptr() as usize, -100isize as usize, b.as_ptr() as usize, 2)
    };
    // (inode, link count), (0, 0) when the name is not there.
    let id = |rel: &[u8]| -> (u64, u64) {
        let p = at(dir, rel);
        let mut st = [0u64; 24];
        if syscall4(SYS_NEWFSTATAT_, AT_FDCWD as usize, p.as_ptr() as usize, st.as_mut_ptr() as usize, 0) < 0 { return (0, 0); }
        #[cfg(target_arch = "x86_64")] let nlink = st[2];
        #[cfg(target_arch = "aarch64")] let nlink = st[2] >> 32;
        (st[1], nlink)
    };
    let clean = || {
        for f in [&b"rxp/d/in"[..], b"rxq/f/in", b"rxp/f", b"rxp/d", b"rxq/f", b"rxp/g"] { let p = at(dir, f); unlink(p.as_ptr()); }
        for d in [&b"rxp/d"[..], b"rxq/f", b"rxp/g", b"rxp", b"rxq"] { let p = at(dir, d); rmdir(p.as_ptr()); }
    };
    clean();
    for d in [&b"rxp"[..], b"rxq", b"rxp/d"] { let p = at(dir, d); if mkdir(p.as_ptr(), 0o755) != 0 { return report(name, false); } }
    for f in [&b"rxp/d/in"[..], b"rxq/f"] {
        let p = at(dir, f);
        let fd = open(p.as_ptr(), O_CREAT | O_RDWR, 0o644);
        if fd < 0 { return report(name, false); }
        close(fd);
    }
    let p = at(dir, b"rxq/f");
    let held = open(p.as_ptr(), O_RDWR, 0);
    let (d, f, inn, pi, qi) = (id(b"rxp/d"), id(b"rxq/f"), id(b"rxp/d/in"), id(b"rxp"), id(b"rxq"));
    // A directory for a file in another directory.
    let mut ok = held >= 0 && (pi.1, qi.1) == (3, 2) && xchg(b"rxp/d", b"rxq/f") == 0
        && id(b"rxp/d") == f && id(b"rxq/f") == d && id(b"rxq/f/in") == inn && id(b"rxp/d/in") == (0, 0)
        && id(b"rxq/f/..").0 == qi.0 && id(b"rxp").1 == 2 && id(b"rxq").1 == 3;
    // The open file is the one that moved.
    ok = ok && write(held, b"xyz".as_ptr(), 3) == 3 && {
        let p = at(dir, b"rxp/d");
        let fd = open(p.as_ptr(), O_RDONLY, 0);
        let mut b = [0u8; 4];
        let n = read(fd, b.as_mut_ptr(), 4);
        close(fd);
        n == 3 && &b[..3] == b"xyz"
    };
    close(held);
    // In one directory, and back.
    let p = at(dir, b"rxp/g");
    ok = ok && mkdir(p.as_ptr(), 0o755) == 0;
    let g = id(b"rxp/g");
    ok = ok && xchg(b"rxp/g", b"rxp/d") == 0 && id(b"rxp/g") == f && id(b"rxp/d") == g && id(b"rxp").1 == 3
        && xchg(b"rxp/d", b"rxp/g") == 0 && id(b"rxp/g") == g && id(b"rxp/d") == f;
    // Refused, and nothing has changed.
    ok = ok && xchg(b"rxp/d", b"rxp/no") == -2 && xchg(b"rxp/no", b"rxp/d") == -2
        && xchg(b"rxq", b"rxq/f") == -22 && xchg(b"rxq/f", b"rxq") == -22 && id(b"rxp/d") == f && id(b"rxq/f") == d;
    // A trailing slash counts for the file of that name: `rxp/d` is a file, `rxq/f` a directory.
    ok = ok && xchg(b"rxp/d/", b"rxq/f") == -20 && xchg(b"rxq/f", b"rxp/d/") == -20 && id(b"rxp/d") == f
        && xchg(b"rxp/d", b"rxq/f/") == 0 && id(b"rxp/d") == d && xchg(b"rxp/d/", b"rxq/f") == 0 && id(b"rxp/d") == f;
    clean();
    let p = at(dir, b"rxp");
    report(name, ok && xstat_mode(p.as_ptr(), true) == -1)
}

/// An exclusive flock() must cause a non-blocking
/// LOCK_EX request from another process to fail with EAGAIN; releasing it
/// must allow the original holder to reacquire.
unsafe fn test_flock_conflict() -> bool {
    let name = b"flock_conflict\0";

    let fd = open(b"/tmp/vt_lock\0".as_ptr(), O_CREAT | O_RDWR, 0o644);
    if fd < 0 { return report(name, false); }
    if flock(fd, LOCK_EX) != 0 { close(fd); return report(name, false); }

    let pid = fork();
    if pid == 0 {
        let fd2 = open(b"/tmp/vt_lock\0".as_ptr(), O_RDWR, 0);
        let r = flock(fd2, LOCK_EX | LOCK_NB);
        let ok = r == -1 && get_errno() == EAGAIN;
        exit(if ok { 0 } else { 1 });
    }
    let mut status: i32 = -1;
    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
    if status != 0 { close(fd); return report(name, false); }

    if flock(fd, LOCK_UN) != 0 { close(fd); return report(name, false); }
    let reacquired = flock(fd, LOCK_EX) == 0;
    close(fd);
    report(name, reacquired)
}

/// Byte-range fcntl() locks from different processes must conflict only when
/// their ranges overlap; F_GETLK must report the holder's pid.
unsafe fn test_fcntl_byte_range_conflict() -> bool {
    let name = b"fcntl_byte_range_conflict\0";
    let my_pid = getpid();

    let fd = open(b"/tmp/vt_fcntl_lock\0".as_ptr(), O_CREAT | O_RDWR, 0o644);
    if fd < 0 { return report(name, false); }

    let mut lk = flock_t::default();
    lk.l_type = F_WRLCK;
    lk.l_whence = SEEK_SET as i16;
    lk.l_start = 0;
    lk.l_len = 10;
    if fcntl_lock(fd, F_SETLK, &mut lk as *mut flock_t) != 0 {
        close(fd);
        return report(name, false);
    }

    let pid = fork();
    if pid == 0 {
        let fd2 = open(b"/tmp/vt_fcntl_lock\0".as_ptr(), O_RDWR, 0);

        let mut lk2 = flock_t::default();
        lk2.l_type = F_WRLCK;
        lk2.l_whence = SEEK_SET as i16;
        lk2.l_start = 5;
        lk2.l_len = 10;
        let denied = fcntl_lock(fd2, F_SETLK, &mut lk2 as *mut flock_t) == -1
            && get_errno() == EAGAIN;

        let mut lk3 = flock_t::default();
        lk3.l_type = F_WRLCK;
        lk3.l_whence = SEEK_SET as i16;
        lk3.l_start = 5;
        lk3.l_len = 10;
        let getlk_ok = fcntl_lock(fd2, F_GETLK, &mut lk3 as *mut flock_t) == 0
            && lk3.l_type == F_WRLCK
            && lk3.l_pid == my_pid;

        exit(if denied && getlk_ok { 0 } else { 1 });
    }
    let mut status: i32 = -1;
    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());

    let mut unlk = flock_t::default();
    unlk.l_type = F_UNLCK;
    unlk.l_whence = SEEK_SET as i16;
    unlk.l_start = 0;
    unlk.l_len = 10;
    fcntl_lock(fd, F_SETLK, &mut unlk as *mut flock_t);
    close(fd);

    report(name, status == 0)
}

unsafe fn ofd_lk(fd: i32, cmd: i32, ty: i16, start: i64, len: i64, pid: i32) -> (i32, i32, flock_t) {
    let mut l = flock_t::default();
    l.l_type = ty;
    l.l_whence = SEEK_SET as i16;
    l.l_start = start;
    l.l_len = len;
    l.l_pid = pid;
    let r = fcntl_lock(fd, cmd, &mut l as *mut flock_t);
    (r, if r == -1 { get_errno() } else { 0 }, l)
}

/// Open-file-description locks (F_OFD_GETLK/SETLK/SETLKW), the way QEMU's
/// raw-posix driver uses them: owned by the description, not the process;
/// GETLK on a range the SAME description holds reports F_UNLCK; shared locks
/// never conflict; l_pid must be 0 on the way in and is -1 on a reported
/// conflict; dup()/fork share the description, a second open() does not.
unsafe fn test_ofd_locks(path: &[u8], name: &[u8]) -> bool {
    const F_OFD_GETLK: i32 = 36;
    const F_OFD_SETLK: i32 = 37;
    let mut ok = true;
    macro_rules! chk { ($c:expr) => { if !$c { ok = false; } } }

    let fd1 = open(path.as_ptr(), O_CREAT | O_RDWR, 0o644);
    let fd2 = open(path.as_ptr(), O_RDWR, 0);
    if fd1 < 0 || fd2 < 0 { return report(name, false); }

    // QEMU: take shared locks on the perm bytes, then probe with a write lock.
    chk!(ofd_lk(fd1, F_OFD_SETLK, F_RDLCK, 100, 1, 0).0 == 0);
    chk!(ofd_lk(fd1, F_OFD_SETLK, F_RDLCK, 200, 1, 0).0 == 0);
    // Same description: no conflict with itself.
    chk!(ofd_lk(fd1, F_OFD_GETLK, F_WRLCK, 100, 1, 0).2.l_type == F_UNLCK);
    // A second open() is a different description: reports the shared lock.
    let g = ofd_lk(fd2, F_OFD_GETLK, F_WRLCK, 100, 1, 0);
    chk!(g.0 == 0 && g.2.l_type == F_RDLCK && g.2.l_start == 100 && g.2.l_len == 1 && g.2.l_pid == -1);
    // Disjoint range: free.
    chk!(ofd_lk(fd2, F_OFD_GETLK, F_WRLCK, 300, 1, 0).2.l_type == F_UNLCK);
    // Shared locks coexist; an exclusive one does not.
    chk!(ofd_lk(fd2, F_OFD_SETLK, F_RDLCK, 100, 1, 0).0 == 0);
    chk!(ofd_lk(fd2, F_OFD_GETLK, F_RDLCK, 100, 1, 0).2.l_type == F_UNLCK);
    let w = ofd_lk(fd2, F_OFD_SETLK, F_WRLCK, 100, 1, 0);
    chk!(w.0 == -1 && w.1 == EAGAIN);
    // l_pid must be 0.
    let e = ofd_lk(fd1, F_OFD_GETLK, F_WRLCK, 100, 1, 5);
    chk!(e.0 == -1 && e.1 == EINVAL);
    // A dup() shares the description.
    let fd3 = dup(fd1);
    chk!(fd3 >= 0 && ofd_lk(fd3, F_OFD_GETLK, F_WRLCK, 200, 1, 0).2.l_type == F_UNLCK);
    // Closing one of two fds on a description keeps its locks.
    close(fd3);
    chk!(ofd_lk(fd2, F_OFD_GETLK, F_WRLCK, 200, 1, 0).2.l_type == F_RDLCK);
    // A forked child inherits the description: no self-conflict, and its
    // exit does not drop the parent's lock.
    let pid = fork();
    if pid == 0 {
        let c = ofd_lk(fd1, F_OFD_GETLK, F_WRLCK, 200, 1, 0);
        let c2 = ofd_lk(fd2, F_OFD_GETLK, F_WRLCK, 100, 1, 0);
        exit(if c.2.l_type == F_UNLCK && c2.2.l_type == F_RDLCK { 0 } else { 1 });
    }
    let mut st: i32 = -1;
    wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
    chk!(st == 0);
    chk!(ofd_lk(fd2, F_OFD_GETLK, F_WRLCK, 200, 1, 0).2.l_type == F_RDLCK);
    // Explicit unlock, then the other description may take it exclusively.
    chk!(ofd_lk(fd1, F_OFD_SETLK, F_UNLCK, 200, 1, 0).0 == 0);
    chk!(ofd_lk(fd2, F_OFD_SETLK, F_WRLCK, 200, 1, 0).0 == 0);
    // Last close of a description releases its locks.
    close(fd2);
    chk!(ofd_lk(fd1, F_OFD_SETLK, F_WRLCK, 200, 1, 0).0 == 0);
    close(fd1);
    unlink(path.as_ptr());
    report(name, ok)
}

// ── dup2 over the last reference to a mounted file; export_fd vs a sibling close ──

/// Regression (fdleak): dup2/dup3 over the LAST descriptor of a mounted (f2fs) file never sent the mount server its
/// VFS_CLOSE (the open-file slot leaked for good: 256 of them, then EMFILE for every later open, umount EBUSY) and
/// never released the process's POSIX locks on the replaced fd (Linux drops them when dup2 implicitly closes newfd).
unsafe fn test_dup2_last_ref_mounted(name: &[u8]) -> bool {
    let mut ok = true;
    let path = b"/home/.vfstest/dup2_last\0";
    let sink = open(b"/dev/null\0".as_ptr(), O_RDWR, 0);
    if sink < 0 { return report(name, false); }
    // 1) 400 > the mount's 256 open-file slots: every iteration retires its slot only via dup2.
    let mut emfile = 0;
    for i in 0..400 {
        let fd = open(path.as_ptr(), O_CREAT | O_RDWR, 0o644);
        if fd < 0 { emfile += 1; ok = false; if emfile > 3 { break; } continue; }
        let r = dup3(sink, fd, if i & 1 == 0 { 0 } else { 0x80000 /* O_CLOEXEC */ });
        if r != fd { ok = false; }
        close(fd);
    }
    // 2) a duplicate keeps the slot alive: dup2 over one of two fds must not close the file under the other.
    let a = open(path.as_ptr(), O_CREAT | O_RDWR, 0o644);
    let b = dup(a);
    if a < 0 || b < 0 { return report(name, false); }
    if dup3(sink, a, 0) != a { ok = false; }
    if write(b, b"x".as_ptr(), 1) != 1 { ok = false; }
    close(b);
    close(a);
    // 3) POSIX lock on the replaced fd is released by the implicit close.
    let fd = open(path.as_ptr(), O_CREAT | O_RDWR, 0o644);
    let mut lk = flock_t::default();
    lk.l_type = F_WRLCK; lk.l_whence = SEEK_SET as i16; lk.l_start = 0; lk.l_len = 10;
    if fd < 0 || fcntl_lock(fd, F_SETLK, &mut lk as *mut flock_t) != 0 { ok = false; }
    if fd >= 0 && dup3(sink, fd, 0) != fd { ok = false; }
    let pid = fork();
    if pid == 0 {
        let fd2 = open(path.as_ptr(), O_RDWR, 0);
        let mut l2 = flock_t::default();
        l2.l_type = F_WRLCK; l2.l_whence = SEEK_SET as i16; l2.l_start = 0; l2.l_len = 10;
        let got = fd2 >= 0 && fcntl_lock(fd2, F_SETLK, &mut l2 as *mut flock_t) == 0;
        exit(if got { 0 } else { 1 });
    }
    let mut st: i32 = -1;
    wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
    if st != 0 { ok = false; }
    if fd >= 0 { close(fd); }
    close(sink);
    unlink(path.as_ptr());
    report(name, ok)
}


// ── sendfile(2) with an offset pointer leaves in_fd's own position alone ─────────
#[cfg(target_arch = "x86_64")] const NR_SENDFILE: usize = 40;
#[cfg(target_arch = "aarch64")] const NR_SENDFILE: usize = 71;

unsafe fn test_sendfile_offset(root: &[u8], name: &[u8]) -> bool {
    let mut ok = true;
    let (mut pa, mut pb) = ([0u8; 96], [0u8; 96]);
    let src_p = mkpath(&mut pa, root, b"/sf_src\0");
    let dst_p = mkpath(&mut pb, root, b"/sf_dst\0");
    let mut data = [0u8; 8192];
    for (i, b) in data.iter_mut().enumerate() { *b = (i % 251) as u8; }
    let src = open(src_p, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    let dst = open(dst_p, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if src < 0 || dst < 0 { return report(name, false); }
    if write(src, data.as_ptr(), 8192) != 8192 { ok = false; }
    // in_fd at 100; send 2000 bytes from offset 1000.
    if lseek(src, 100, SEEK_SET) != 100 { ok = false; }
    let mut off: i64 = 1000;
    let r = syscall4(NR_SENDFILE, dst as usize, src as usize, &mut off as *mut i64 as usize, 2000);
    if r != 2000 || off != 3000 { ok = false; print_str_num(b"sendfile_offset: r", r); print_str_num(b"sendfile_offset: off", off as isize); }
    let cur = lseek(src, 0, SEEK_CUR);
    if cur != 100 { ok = false; print_str_num(b"sendfile_offset: in_fd position (want 100)", cur as isize); }
    // Short transfer at EOF: 192 bytes, offset written back, position still 100.
    off = 8000;
    let r = syscall4(NR_SENDFILE, dst as usize, src as usize, &mut off as *mut i64 as usize, 2000);
    if r != 192 || off != 8192 { ok = false; print_str_num(b"sendfile_offset: eof r", r); print_str_num(b"sendfile_offset: eof off", off as isize); }
    if lseek(src, 0, SEEK_CUR) != 100 { ok = false; }
    // The bytes are the ones at the offset.
    let mut got = [0u8; 2192];
    if lseek(dst, 0, SEEK_SET) != 0 || read(dst, got.as_mut_ptr(), 2192) != 2192 { ok = false; }
    if got[..2000] != data[1000..3000] || got[2000..] != data[8000..8192] { ok = false; print_str_num(b"sendfile_offset: wrong bytes", 0); }
    // Without an offset pointer the descriptor's own position advances.
    if lseek(src, 4000, SEEK_SET) != 4000 { ok = false; }
    let r = syscall4(NR_SENDFILE, dst as usize, src as usize, 0, 500);
    if r != 500 || lseek(src, 0, SEEK_CUR) != 4500 { ok = false; }
    // A negative offset is EINVAL.
    off = -1;
    if syscall4(NR_SENDFILE, dst as usize, src as usize, &mut off as *mut i64 as usize, 10) != -22 { ok = false; }
    close(src); close(dst);
    unlink(src_p); unlink(dst_p);
    report(name, ok)
}

// ── /proc/kobjcount: every kind-specific release arm returns its object ─────────
#[cfg(target_arch = "aarch64")] const KO_PIPE2: usize = 59;
#[cfg(target_arch = "x86_64")]  const KO_PIPE2: usize = 293;
#[cfg(target_arch = "aarch64")] const KO_EVENTFD2: usize = 19;
#[cfg(target_arch = "x86_64")]  const KO_EVENTFD2: usize = 290;
#[cfg(target_arch = "aarch64")] const KO_TIMERFD: usize = 85;
#[cfg(target_arch = "x86_64")]  const KO_TIMERFD: usize = 283;
#[cfg(target_arch = "aarch64")] const KO_BPF: usize = 280;
#[cfg(target_arch = "x86_64")]  const KO_BPF: usize = 321;
#[cfg(target_arch = "aarch64")] const KO_IOCTL: usize = 29;
#[cfg(target_arch = "x86_64")]  const KO_IOCTL: usize = 16;
const KO_FSOPEN: usize = 430;
#[cfg(target_arch = "aarch64")] const KO_EPOLL_CREATE1: usize = 20;
#[cfg(target_arch = "x86_64")]  const KO_EPOLL_CREATE1: usize = 291;
#[cfg(target_arch = "aarch64")] const KO_MEMFD: usize = 279;
#[cfg(target_arch = "x86_64")]  const KO_MEMFD: usize = 319;
#[cfg(target_arch = "aarch64")] const KO_INOTIFY_INIT1: usize = 26;
#[cfg(target_arch = "x86_64")]  const KO_INOTIFY_INIT1: usize = 294;
#[cfg(target_arch = "aarch64")] const KO_FANOTIFY_INIT: usize = 262;
#[cfg(target_arch = "x86_64")]  const KO_FANOTIFY_INIT: usize = 300;
#[cfg(target_arch = "aarch64")] const KO_MQ_OPEN: usize = 180;
#[cfg(target_arch = "x86_64")]  const KO_MQ_OPEN: usize = 240;
#[cfg(target_arch = "aarch64")] const KO_MQ_UNLINK: usize = 181;
#[cfg(target_arch = "x86_64")]  const KO_MQ_UNLINK: usize = 241;

/// The lines of /proc/kobjcount this suite makes objects of, by the kind number of `kobj_make`.
const KO_KINDS: [&[u8]; 13] = [b"pipe", b"eventfd", b"timerfd", b"bpfprog", b"fsctx", b"kvmobj",
    b"epoll", b"memfd", b"inotify", b"fanotify", b"pty", b"mq", b"ns"];
const KO_NS: usize = 12;
type KoCounts = [i64; KO_KINDS.len()];

/// The counts of /proc/kobjcount, -1 for a line that is missing.
unsafe fn kobj_read() -> Option<KoCounts> {
    let fd = open(b"/proc/kobjcount\0".as_ptr(), O_RDONLY, 0);
    if fd < 0 { return None; }
    let mut buf = [0u8; 512];
    let n = read(fd, buf.as_mut_ptr(), buf.len());
    close(fd);
    if n <= 0 { return None; }
    let mut out = [-1i64; KO_KINDS.len()];
    for line in buf[..n as usize].split(|&c| c == b'\n') {
        let Some(sp) = line.iter().position(|&c| c == b' ') else { continue };
        let Some(k) = KO_KINDS.iter().position(|&n| n == &line[..sp]) else { continue };
        out[k] = line[sp + 1..].iter().fold(0, |v, &c| if c.is_ascii_digit() { v * 10 + (c - b'0') as i64 } else { v });
    }
    Some(out)
}

/// What is wrong with the counts of the round: bit 0, more objects than there should be or a call that failed (a fault);
/// bit 1, fewer: the counts are those of the whole system, and another process gave one back.
static KO_WRONG: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
unsafe fn ko_wrong(bits: u32) -> bool { KO_WRONG.fetch_or(bits, core::sync::atomic::Ordering::Relaxed); false }

/// Waits for the count of kind `k` to be `want`: what a process held is released a little after wait4 returns.
unsafe fn kobj_settles(k: usize, want: i64) -> bool {
    for _ in 0..2000 {
        if kobj_read().map_or(false, |c| c[k] == want) { return true; }
        sched_yield();
    }
    // Wrong. For whoever looks for the cause: by how much, and whether it is late or lost.
    let show = |s: &[u8]| { write(1, s.as_ptr(), s.len()); print_num(kobj_read().map_or(0, |c| c[k].max(0)) as u64); };
    write(1, b"INFO: kobjcount expected ".as_ptr(), 25);
    print_num(want.max(0) as u64);
    show(b"INFO: kobjcount is ");
    usleep(2_000_000);
    show(b"INFO: kobjcount 2 s later ");
    ko_wrong(if kobj_read().map_or(false, |c| c[k] >= 0 && c[k] < want) { 2 } else { 1 })
}

/// Create one object of kind `k` (0 pipe, 1 eventfd, 2 timerfd, 3 bpf prog, 4 fsopen ctx, 5 kvm vm, 6 epoll, 7 memfd,
/// 8 inotify, 9 fanotify, 10 pty pair, 11 message queue (unlinked), 12 IPC namespace, which this process enters); returns
/// the fds.
unsafe fn kobj_make(k: usize, fds: &mut [i32; 2]) -> bool {
    *fds = [-1, -1];
    match k {
        0 => syscall2(KO_PIPE2, fds.as_mut_ptr() as usize, 0) as isize == 0,
        1 => { let r = syscall2(KO_EVENTFD2, 0, 0) as isize; fds[0] = r as i32; r >= 0 }
        2 => { let r = syscall2(KO_TIMERFD, 1, 0) as isize; fds[0] = r as i32; r >= 0 }
        3 => {
            // BPF_PROG_LOAD, cgroup skb: r0 = 1; exit.
            let insns: [u64; 2] = [0x0000_0001_0000_00b7, 0x0000_0000_0000_0095];
            let lic = b"GPL\0";
            let mut attr = [0u64; 16];
            attr[0] = 2 | (2u64 << 32);
            attr[1] = insns.as_ptr() as u64;
            attr[2] = lic.as_ptr() as u64;
            let r = syscall3(KO_BPF, 5, attr.as_mut_ptr() as usize, 128) as isize;
            fds[0] = r as i32; r >= 0
        }
        4 => { let r = syscall2(KO_FSOPEN, b"tmpfs\0".as_ptr() as usize, 0) as isize; fds[0] = r as i32; r >= 0 }
        6 => { let r = syscall1(KO_EPOLL_CREATE1, 0) as isize; fds[0] = r as i32; r >= 0 }
        7 => { let r = syscall2(KO_MEMFD, b"kobj\0".as_ptr() as usize, 0) as isize; fds[0] = r as i32; r >= 0 }
        8 => { let r = syscall1(KO_INOTIFY_INIT1, 0) as isize; fds[0] = r as i32; r >= 0 }
        9 => { let r = syscall2(KO_FANOTIFY_INIT, 0, 0) as isize; fds[0] = r as i32; r >= 0 }
        10 => {
            fds[0] = open(b"/dev/ptmx\0".as_ptr(), O_RDWR | 0x100, 0); // O_NOCTTY
            if fds[0] < 0 { return false; }
            let unlock = 0i32;
            syscall3(KO_IOCTL, fds[0] as usize, 0x4004_5431, &unlock as *const i32 as usize); // TIOCSPTLCK
            let r = syscall3(KO_IOCTL, fds[0] as usize, 0x5441, O_RDWR as usize | 0x100) as isize; // TIOCGPTPEER
            fds[1] = r as i32; r >= 0
        }
        11 => {
            let q = b"vfstest_kobj\0".as_ptr() as usize;
            let r = syscall4(KO_MQ_OPEN, q, (O_CREAT | O_RDWR) as usize, 0o600, 0) as isize;
            fds[0] = r as i32;
            r >= 0 && syscall1(KO_MQ_UNLINK, q) as isize == 0
        }
        KO_NS => {
            if syscall1(SYS_UNSHARE_RAW, 0x0800_0000) as isize != 0 { return false; } // CLONE_NEWIPC
            fds[0] = open(b"/proc/self/ns/ipc\0".as_ptr(), O_RDONLY, 0); fds[0] >= 0
        }
        _ => {
            let kfd = open(b"/dev/kvm\0".as_ptr(), O_RDWR, 0);
            if kfd < 0 { return false; }
            let r = syscall3(KO_IOCTL, kfd as usize, 0xAE01, 0) as isize;
            close(kfd);
            fds[0] = r as i32; r >= 0
        }
    }
}

/// Every way the last descriptor of kind `k` can go returns the object.
unsafe fn kobj_kind(k: usize, sink: i32) -> bool {
    let mut ok = true;
    let mut fds = [-1i32; 2];
    if k == KO_NS {
        // This process stays in the first namespace it makes; the count starts from there.
        if !kobj_make(k, &mut fds) { return ko_wrong(1); }
        close(fds[0]);
    }
    let Some(base) = kobj_read().map(|c| c[k]) else { return ko_wrong(1) };
    if base < 0 { return ko_wrong(1); } // no such line
    if !kobj_make(k, &mut fds) {
        // Only these need something that a kernel or machine may not have.
        if !matches!(KO_KINDS[k], b"bpfprog" | b"kvmobj" | b"fanotify") { return ko_wrong(1); }
        let line = [&b"kobjcount: SKIP "[..], KO_KINDS[k], &b" (cannot be made here)\n"[..]];
        for s in line { write(1, s.as_ptr(), s.len()); }
        return true;
    }
    // The object is counted at all (an old namespace went as this one came).
    if k != KO_NS && !kobj_settles(k, base + 1) { ok = false; }
    close(fds[0]); if fds[1] >= 0 { close(fds[1]); }
    // 1) create + close in a loop (8 live at once, exceeding nothing, many rounds).
    for _ in 0..20 {
        let mut held = [[-1i32; 2]; 8];
        for h in held.iter_mut() { if !kobj_make(k, h) { ok = ko_wrong(1); } }
        for h in held.iter() { if h[0] >= 0 { close(h[0]); } if h[1] >= 0 { close(h[1]); } }
    }
    // 2) dup2 over the last fd (and over a dup'd one).
    for _ in 0..50 {
        let mut f = [-1i32; 2];
        if !kobj_make(k, &mut f) { ok = ko_wrong(1); break; }
        if f[1] >= 0 { close(f[1]); }
        let d = dup(f[0]);
        if dup3(sink, f[0], 0) != f[0] { ok = ko_wrong(1); }
        close(f[0]);
        if d >= 0 { close(d); }
    }
    if !kobj_settles(k, base) { ok = false; }
    // 3) the last fd goes away with the process (close-on-exit), including a forked holder.
    let pid = fork();
    if pid == 0 {
        let mut f = [-1i32; 2];
        for _ in 0..4 { kobj_make(k, &mut f); }
        exit(0);
    }
    let mut st: i32 = -1;
    wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
    ok && kobj_settles(k, base)
}

unsafe fn test_kobjcount(name: &[u8]) -> bool {
    let mut ok = true;
    let base = match kobj_read() { Some(b) => b, None => return report(name, false) };
    let sink = open(b"/dev/null\0".as_ptr(), O_RDWR, 0);
    for k in 0..KO_KINDS.len() {
        let mut good = false;
        for round in 0..3 {
            KO_WRONG.store(0, core::sync::atomic::Ordering::Relaxed);
            // Held through a repeated round: if an object went because one of ours was released twice, this one is there to go
            // as well, and the count is too low again.
            let mut guard = [-1i32; 2];
            if round > 0 && k != KO_NS { kobj_make(k, &mut guard); }
            // The count before all kinds, so that an object lost while another kind was looked at shows too.
            let Some(want) = (if round == 0 { Some(base[k]) } else { kobj_read().map(|c| c[k]) }) else { break };
            good = if k == KO_NS {
                // In a process of its own: it leaves its IPC namespace.
                let pid = fork();
                if pid == 0 {
                    let g = kobj_kind(k, sink);
                    exit(if g { 0 } else { KO_WRONG.load(core::sync::atomic::Ordering::Relaxed) as i32 | 4 });
                }
                let st = pipe_wait_timeout(pid, 20_000);
                st == Some(0) || ko_wrong(if st == Some((2 | 4) << 8) { 2 } else { 1 })
            } else {
                kobj_kind(k, sink)
            };
            good = kobj_settles(k, want) && good;
            for fd in guard { if fd >= 0 { close(fd); } }
            // Only fewer than before. A count that is too high is never measured again.
            if good || KO_WRONG.load(core::sync::atomic::Ordering::Relaxed) != 2 { break; }
            if round < 2 { let m = b"INFO: kobjcount: another process gave one back; once more\n"; write(1, m.as_ptr(), m.len()); }
        }
        if !good {
            ok = false;
            write(1, b"INFO: kobjcount ".as_ptr(), 16);
            write(1, KO_KINDS[k].as_ptr(), KO_KINDS[k].len());
            write(1, b" wrong\n".as_ptr(), 7);
        }
    }
    if sink >= 0 { close(sink); }
    report(name, ok)
}

#[cfg(target_arch = "aarch64")] const SYS_FCNTL_X: usize = 25;
#[cfg(target_arch = "x86_64")]  const SYS_FCNTL_X: usize = 72;
#[cfg(target_arch = "aarch64")] const SYS_SENDMSG_X: usize = 211;
#[cfg(target_arch = "x86_64")]  const SYS_SENDMSG_X: usize = 46;
#[cfg(target_arch = "aarch64")] const SYS_RECVMSG_X: usize = 212;
#[cfg(target_arch = "x86_64")]  const SYS_RECVMSG_X: usize = 47;
#[cfg(target_arch = "aarch64")] const SYS_CLONE_X: usize = 220;
#[cfg(target_arch = "x86_64")]  const SYS_CLONE_X: usize = 56;

#[repr(C)]
struct XMsghdr { name: usize, namelen: u32, iov: *mut [usize; 2], iovlen: usize, ctl: *mut u8, ctllen: usize, flags: i32 }
#[repr(C, align(8))]
struct XCmsg { b: [u8; 32] }

/// Regression (fdleak): `export_fd` read the entry, dropped the table lock, and only then took the in-flight reference,
/// so a sibling thread (CLONE_FILES) closing the same fd in that gap was the last reference, sent VFS_CLOSE, and the
/// queued SCM_RIGHTS copy named a dead file. The receiver must read the file's real contents every round.
unsafe fn test_export_vs_sibling_close(name: &[u8]) -> bool {
    let mut ok = true;
    let path = b"/home/.vfstest/exp_race\0";
    let mut sv = [0i32; 2];
    if syscall4(SYS_SOCKETPAIR_, 1, 1, 0, sv.as_mut_ptr() as usize) != 0 { return report(name, false); }
    let mut go = [0i32; 2];
    if pipe(go.as_mut_ptr()) != 0 { return report(name, false); }
    // The sibling shares the fd table (CLONE_FILES) but not memory.
    let pid = syscall5(SYS_CLONE_X, 0x400 | 17, 0, 0, 0, 0) as i32;
    if pid < 0 { return report(name, false); }
    if pid == 0 {
        let mut b = [0u8; 1];
        loop {
            if read(go[0], b.as_mut_ptr(), 1) != 1 || b[0] == 255 { exit(0); }
            close(b[0] as i32);
        }
    }
    let wfd = open(path.as_ptr(), O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if wfd < 0 { return report(name, false); }
    write(wfd, b"fdleak-export-data".as_ptr(), 18);
    close(wfd);
    let mut sent = 0;
    for round in 0..300 {
        let fd = open(path.as_ptr(), O_RDONLY, 0);
        if fd < 0 { ok = false; break; }
        let mut cb = XCmsg { b: [0u8; 32] };
        // cmsghdr {len=20, level=SOL_SOCKET(1), type=SCM_RIGHTS(1)}, fd at offset 16
        cb.b[0..8].copy_from_slice(&20usize.to_ne_bytes());
        cb.b[8..12].copy_from_slice(&1i32.to_ne_bytes());
        cb.b[12..16].copy_from_slice(&1i32.to_ne_bytes());
        cb.b[16..20].copy_from_slice(&fd.to_ne_bytes());
        let mut byte = [b'x'];
        let mut iov = [byte.as_mut_ptr() as usize, 1usize];
        let mh = XMsghdr { name: 0, namelen: 0, iov: &mut iov, iovlen: 1, ctl: cb.b.as_mut_ptr(), ctllen: 24, flags: 0 };
        // Release the sibling's close, then export in the same instant (and vary the lead-in).
        let fb = [fd as u8];
        write(go[1], fb.as_ptr(), 1);
        for _ in 0..(round % 7) { sched_yield(); }
        let r = syscall3(SYS_SENDMSG_X, sv[0] as usize, &mh as *const XMsghdr as usize, 0) as isize;
        if r == 1 {
            sent += 1;
            let mut rb = XCmsg { b: [0u8; 32] };
            let mut rbyte = [0u8; 1];
            let mut riov = [rbyte.as_mut_ptr() as usize, 1usize];
            let rh = XMsghdr { name: 0, namelen: 0, iov: &mut riov, iovlen: 1, ctl: rb.b.as_mut_ptr(), ctllen: 32, flags: 0 };
            let n = syscall3(SYS_RECVMSG_X, sv[1] as usize, &rh as *const XMsghdr as usize, 0) as isize;
            let rfd = i32::from_ne_bytes([rb.b[16], rb.b[17], rb.b[18], rb.b[19]]);
            if n != 1 || rh.ctllen < 20 || rfd < 0 { ok = false; break; }
            let mut buf = [0u8; 32];
            let got = syscall4(SYS_PREAD64_, rfd as usize, buf.as_mut_ptr() as usize, 32, 0) as isize;
            if got != 18 || &buf[..18] != b"fdleak-export-data" { ok = false; }
            close(rfd);
        } else if r != -9 { ok = false; } // the sibling won: EBADF is the only legitimate refusal
        // Wait for the sibling's close to land before the next round reuses the number.
        let mut spins = 0;
        while spins < 100000 && (syscall3(SYS_FCNTL_X, fd as usize, 1 /* F_GETFD */, 0) as isize) >= 0 { sched_yield(); spins += 1; }
        if spins >= 100000 { ok = false; close(fd); break; }
    }
    if sent == 0 { ok = false; }
    let stop = [255u8];
    write(go[1], stop.as_ptr(), 1);
    let mut st: i32 = -1;
    wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
    close(go[0]); close(go[1]); close(sv[0]); close(sv[1]);
    unlink(path.as_ptr());
    report(name, ok)
}

/// Descriptors on a mounted (f2fs) file shared across fork: the parent and the
/// child close (or the child exits) concurrently, then both reopen files that
/// reuse the freed mount-server slots. A double VFS_CLOSE for the last
/// reference would close the slot the other process just reopened.
unsafe fn test_mount_fd_share_stress() -> bool {
    let name = b"mount_fd_share_close_race\0";
    const N: usize = 8;
    let mut ok = true;
    for round in 0..40u32 {
        let mut fds = [-1i32; N];
        for i in 0..N {
            let mut p = *b"/home/.vfstest/fdsh_x\0";
            p[20] = b'a' + i as u8;
            let fd = open(p.as_ptr(), O_CREAT | O_RDWR | O_TRUNC, 0o644);
            if fd < 0 { ok = false; break; }
            let b = [b'A' + i as u8; 16];
            if write(fd, b.as_ptr(), 16) != 16 { ok = false; }
            fds[i] = fd;
        }
        if !ok { break; }
        let pid = fork();
        // Both sides: drop every shared fd (child on even rounds leaves them to exit), reopen
        // different files, and verify what each fd reads back.
        let exit_path = pid == 0 && round % 2 == 0;
        if !exit_path { for i in 0..N { close(fds[i]); } }
        let tag = if pid == 0 { b'c' } else { b'p' };
        let mut good = true;
        let mut nf = [-1i32; N];
        for i in 0..N {
            let mut p = *b"/home/.vfstest/fdsh_Xn\0";
            p[20] = tag; p[21] = b'a' + i as u8;
            let fd = open(p.as_ptr(), O_CREAT | O_RDWR | O_TRUNC, 0o644);
            if fd < 0 { good = false; continue; }
            let b = [tag ^ (i as u8); 16];
            if write(fd, b.as_ptr(), 16) != 16 { good = false; }
            nf[i] = fd;
        }
        for _ in 0..3 {
            for i in 0..N {
                if nf[i] < 0 { continue; }
                let mut r = [0u8; 16];
                if lseek(nf[i], 0, SEEK_SET) != 0 || read(nf[i], r.as_mut_ptr(), 16) != 16
                    || r != [tag ^ (i as u8); 16] { good = false; }
            }
        }
        for i in 0..N { if nf[i] >= 0 { close(nf[i]); } }
        if pid == 0 { exit(if good { 0 } else { 1 }); }
        let mut st: i32 = -1;
        wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
        if !good || st != 0 { ok = false; }
        if !ok { break; }
    }
    report(name, ok)
}

/// open("/proc/self/fd/N") opens the file the descriptor has while another process keeps giving its name to another file.
unsafe fn test_reopen_while_renamed(name: &[u8], dir: bool) -> bool {
    let (a, b, c) = (b"/home/.vfstest/rn_a\0".as_ptr(), b"/home/.vfstest/rn_b\0".as_ptr(), b"/home/.vfstest/rn_c\0".as_ptr());
    let clear = || for p in [a, b, c] { unlink(p); rmdir(p); };
    clear();
    let mut ok = true;
    for p in [a, b] {
        if dir { ok &= mkdir(p, 0o755) == 0; }
        else { let f = open(p, O_CREAT | O_WRONLY, 0o644); ok &= f >= 0; close(f); }
    }
    let fd = open(a, O_RDONLY, 0);
    let want = dev_ino_fd(fd);
    ok &= fd >= 0;
    let pid = if ok { fork() } else { -1 };
    if pid == 0 { loop { rename(a, c); rename(b, a); rename(c, b); } }
    if pid > 0 {
        let mut p = [0u8; 40];
        fmt_fd_path(&mut p, fd);
        for _ in 0..2000 {
            let n = open(p.as_ptr(), O_RDONLY, 0);
            ok &= n >= 0 && dev_ino_fd(n) == want;
            if n >= 0 { close(n); }
            if !ok { break; }
        }
        syscall2(SYS_KILL_, pid as usize, 9);
        wait4(pid, core::ptr::null_mut(), 0, core::ptr::null_mut());
        ok &= open(p.as_ptr(), O_RDONLY | O_NOFOLLOW_X, 0) == -1 && get_errno() == 40;
        // A directory is not made or emptied by an open.
        if dir { ok &= open(p.as_ptr(), O_RDONLY | O_CREAT, 0o644) == -1 && get_errno() == 21; }
        else {
            // Without any name too.
            clear();
            let n = open(p.as_ptr(), O_RDONLY, 0);
            ok &= n >= 0 && dev_ino_fd(n) == want;
            if n >= 0 { close(n); }
        }
    } else { ok = false; }
    if fd >= 0 { close(fd); }
    clear();
    report(name, ok)
}

/// A mode-0600 file must be readable by its root creator but denied to a
/// process that has dropped privilege via setuid(); root must remain able to
/// regain access, and an unprivileged process must not be able to setuid(0)
/// back to root.
unsafe fn test_permission_enforced() -> bool {
    let name = b"permission_enforced\0";

    let fd = open(b"/tmp/vt_secret\0".as_ptr(), O_CREAT | O_WRONLY | O_TRUNC, 0o600);
    if fd < 0 { return report(name, false); }
    write(fd, b"root-only".as_ptr(), 9);
    close(fd);

    let pid = fork();
    if pid == 0 {
        let dropped = setuid(1000) == 0 && getuid() == 1000 && geteuid() == 1000;
        let denied = open(b"/tmp/vt_secret\0".as_ptr(), O_RDONLY, 0) == -1
            && get_errno() == EACCES;
        let cant_regain_root = setuid(0) == -1;
        exit(if dropped && denied && cant_regain_root { 0 } else { 1 });
    }
    let mut status: i32 = -1;
    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
    if status != 0 { return report(name, false); }

    // Root (still euid 0 in this process) must still be able to read its own file.
    let fd2 = open(b"/tmp/vt_secret\0".as_ptr(), O_RDONLY, 0);
    let ok = fd2 >= 0;
    if ok { close(fd2); }
    report(name, ok)
}

/// rename(2) on devfs: root may rename a device node (and link/unlink it), the
/// node keeps working under its new name and the old name is gone; an
/// unprivileged caller is refused with EACCES (Linux /dev is root:root 0755).
unsafe fn test_devfs_rename() -> bool {
    let name = b"devfs_rename\0";
    let full = b"/dev/full\0".as_ptr();
    let full2 = b"/dev/full_ren\0".as_ptr();
    let full3 = b"/dev/full_lnk\0".as_ptr();

    // Unprivileged rename must be refused and change nothing.
    let pid = fork();
    if pid == 0 {
        if setuid(1000) != 0 { exit(1); }
        let r = rename(full, full2);
        let denied = r == -1 && get_errno() == EACCES;
        let fd = open(full, O_WRONLY, 0);
        exit(if denied && fd >= 0 { 0 } else { 2 });
    }
    let mut status: i32 = -1;
    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
    if status != 0 { return report(name, false); }

    // Root: rename, node reachable under the new name only.
    if rename(full, full2) != 0 { return report(name, false); }
    let fd = open(full2, O_WRONLY, 0);
    let new_ok = fd >= 0;
    if new_ok { close(fd); }
    let old_gone = open(full, O_WRONLY, 0) == -1 && get_errno() == 2;
    // Hard link: a second name for the same node, then drop it.
    let link_ok = link(full2, full3) == 0 && { let f = open(full3, O_WRONLY, 0); if f >= 0 { close(f); true } else { false } };
    let unl_ok = unlink(full3) == 0 && open(full3, O_WRONLY, 0) == -1;
    // Restore.
    let back = rename(full2, full) == 0;
    let fd = open(full, O_WRONLY, 0);
    let restored = fd >= 0;
    if restored { close(fd); }
    report(name, new_ok && old_gone && link_ok && unl_ok && back && restored)
}

/// Set-group-ID directory semantics on `root`: children take the directory
/// gid, a new directory inherits S_ISGID, and a non-member creating a
/// S_ISGID|S_IXGRP file loses S_ISGID (mode_strip_sgid) while a group member
/// or a CAP_FSETID holder keeps it.
unsafe fn test_sgid_dir(root: &[u8], name: &[u8]) -> bool {
    let mut b = [0u8; 96];
    let d = mkpath(&mut b, root, b"/sgd\0");
    let mut c = [0u8; 96];
    let f_root = mkpath(&mut c, root, b"/sgd/r\0");
    let mut e = [0u8; 96];
    let sub = mkpath(&mut e, root, b"/sgd/s\0");
    let mut g = [0u8; 96];
    let f_non = mkpath(&mut g, root, b"/sgd/n\0");
    let mut h = [0u8; 96];
    let f_mem = mkpath(&mut h, root, b"/sgd/m\0");
    let mut i = [0u8; 96];
    let sub2 = mkpath(&mut i, root, b"/sgd/s2\0");
    unlink(f_root); unlink(f_non); unlink(f_mem); rmdir(sub); rmdir(sub2); rmdir(d);
    if mkdir(d, 0o777) != 0 { return report(name, false); }
    chmod(d, 0o777);
    if chown(d, 0, 2000) != 0 { return report(name, false); }
    if chmod(d, 0o2777) != 0 { return report(name, false); }
    let gid_of = |p: *const u8| -> i32 {
        let mut buf = [0u8; STAT_SIZE];
        if syscall4(SYS_NEWFSTATAT, AT_FDCWD as usize, p as usize, buf.as_mut_ptr() as usize, 0) < 0 { return -1; }
        core::ptr::read_unaligned(buf.as_ptr().add(STAT_GID_OFF) as *const u32) as i32
    };
    let mut ok = true;
    // root (CAP_FSETID) keeps S_ISGID; the file takes the directory's gid.
    let fd = open(f_root, O_CREAT | O_WRONLY, 0o2755);
    if fd < 0 { ok = false; } else { close(fd); }
    ok &= raw_mode(f_root) & 0o7777 == 0o2755 && gid_of(f_root) == 2000;
    // root mkdir: S_ISGID inherited, gid = directory's.
    ok &= mkdir(sub, 0o755) == 0 && raw_mode(sub) & 0o2000 != 0 && gid_of(sub) == 2000;
    // non-member (uid/gid 1000, no groups): S_ISGID stripped, gid still the directory's.
    let pid = fork();
    if pid == 0 {
        if setgroups(0, core::ptr::null()) != 0 || setgid(1000) != 0 || setuid(1000) != 0 { exit(2); }
        let fd = open(f_non, O_CREAT | O_WRONLY, 0o2755);
        if fd < 0 { exit(3); }
        close(fd);
        let m = raw_mode(f_non) & 0o7777;
        if mkdir(sub2, 0o755) != 0 { exit(4); }
        let sub_ok = raw_mode(sub2) & 0o2000 != 0 && gid_of(sub2) == 2000;
        exit(if m == 0o755 && gid_of(f_non) == 2000 && sub_ok { 0 } else { 1 });
    }
    let mut st: i32 = -1;
    wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
    ok &= st == 0;
    // member via a supplementary group: keeps S_ISGID.
    let pid = fork();
    if pid == 0 {
        let gl = [2000u32];
        if setgroups(1, gl.as_ptr()) != 0 || setgid(1000) != 0 || setuid(1000) != 0 { exit(2); }
        let fd = open(f_mem, O_CREAT | O_WRONLY, 0o2755);
        if fd < 0 { exit(3); }
        close(fd);
        exit(if raw_mode(f_mem) & 0o7777 == 0o2755 && gid_of(f_mem) == 2000 { 0 } else { 1 });
    }
    let mut st2: i32 = -1;
    wait4(pid, &mut st2 as *mut i32, 0, core::ptr::null_mut());
    ok &= st2 == 0;
    unlink(f_root); unlink(f_non); unlink(f_mem); rmdir(sub); rmdir(sub2); rmdir(d);
    report(name, ok)
}

/// Ownership enforcement on the f2fs mount at `/home` (the tmpfs test above
/// exercises the same rule for tmpfs). A file created by root and chowned to
/// uid 1000 must reject a chmod from a *different* unprivileged uid with
/// EPERM, while its actual owner is allowed. This is the check that was
/// meaningless until f2fs began persisting i_uid — every file used to read
/// back as root-owned, so `euid == owner` was true for everyone.
unsafe fn test_f2fs_ownership_enforced() -> bool {
    let name = b"f2fs_ownership_enforced\0";

    let path = b"/home/.vfstest/vt_owned\0";
    let fd = open(path.as_ptr(), O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    close(fd);
    // Hand the file to uid 1000 while we are still root.
    if chown(path.as_ptr(), 1000, 1000) != 0 { return report(name, false); }

    // A stranger (uid 1001) must be refused with EPERM.
    let stranger = fork();
    if stranger == 0 {
        if setuid(1001) != 0 { exit(1); }
        let denied = chmod(path.as_ptr(), 0o600) == -1 && get_errno() == EPERM;
        exit(if denied { 0 } else { 1 });
    }
    let mut st: i32 = -1;
    wait4(stranger, &mut st as *mut i32, 0, core::ptr::null_mut());
    if st != 0 { return report(name, false); }

    // The real owner (uid 1000) must be allowed.
    let owner = fork();
    if owner == 0 {
        if setuid(1000) != 0 { exit(1); }
        let allowed = chmod(path.as_ptr(), 0o600) == 0;
        exit(if allowed { 0 } else { 1 });
    }
    let mut st2: i32 = -1;
    wait4(owner, &mut st2 as *mut i32, 0, core::ptr::null_mut());
    report(name, st2 == 0)
}

/// access(2)/faccessat(2) without `AT_EACCESS` must check the REAL uid/gid,
/// not the effective ones — the entire point of `access()` is letting a
/// privileged (often setuid) caller ask "could the *invoker* do this", not
/// "can I do this right now". Built without a setuid binary: `setresuid`
/// splits real and effective ids apart directly (root may set either to
/// anything), which is exactly the id pair a setuid-root program has right
/// after it does the equivalent split itself.
unsafe fn test_access_real_vs_effective(root: &[u8], name: &[u8]) -> bool {
    let mut b = [0u8; 96];
    let path = mkpath(&mut b, root, b"_access_ruid");
    unlink(path);

    // Owned by root, mode 0600: uid 1000 has zero bits in "other".
    let fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0o600);
    if fd < 0 { return report(name, false); }
    close(fd);

    let pid = fork();
    if pid == 0 {
        // Real uid 1000, effective uid stays 0 (root).
        if setresuid(1000, 0, 0) != 0 { exit(1); }
        let real_denied = raw_faccessat_flags(path, R_OK, 0) == -1 && get_errno() == EACCES;
        let eff_allowed = raw_faccessat_flags(path, R_OK, AT_EACCESS) == 0;
        // Control: open() always checks the EFFECTIVE ids (this fix must not
        // touch that) — root's euid still opens its own 0600 file.
        let ofd = open(path, O_RDONLY, 0);
        let open_ok = ofd >= 0;
        if open_ok { close(ofd); }
        exit(if real_denied && eff_allowed && open_ok { 0 } else { 1 });
    }
    let mut status: i32 = -1;
    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
    unlink(path);
    report(name, status == 0)
}

/// atime must move on a read, but only within Linux's `relatime` budget. A
/// freshly created file has atime == mtime, which `relatime_needs_update`
/// treats as stale, so the FIRST read after creation must move it forward.
/// A SECOND read immediately after — mtime/ctime unchanged, nowhere near a
/// day old — must NOT move it again; that's the whole difference between
/// relatime and a naive "touch atime on every read", and the property that
/// makes the update cheap enough to do on every backend.
unsafe fn test_atime_relatime(root: &[u8], name: &[u8]) -> bool {
    let ns = |t: (i64, i64)| t.0 * 1_000_000_000 + t.1;
    let mut b = [0u8; 96];
    let path = mkpath(&mut b, root, b"_relatime");
    unlink(path);

    let fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    if write(fd, b"hello".as_ptr(), 5) != 5 { close(fd); unlink(path); return report(name, false); }
    close(fd);

    let a0 = match raw_atime(path) { Some(a) => a, None => { unlink(path); return report(name, false); } };

    usleep(30_000); // well past the 10 ms tick, same margin test_timestamps uses
    let rfd = open(path, O_RDONLY, 0);
    if rfd < 0 { unlink(path); return report(name, false); }
    let mut rbuf = [0u8; 8];
    read(rfd, rbuf.as_mut_ptr(), 5);
    close(rfd);
    let a1 = match raw_atime(path) { Some(a) => a, None => { unlink(path); return report(name, false); } };
    let first_moved = ns(a1) > ns(a0);

    usleep(30_000);
    let rfd2 = open(path, O_RDONLY, 0);
    if rfd2 < 0 { unlink(path); return report(name, false); }
    read(rfd2, rbuf.as_mut_ptr(), 5);
    close(rfd2);
    let a2 = match raw_atime(path) { Some(a) => a, None => { unlink(path); return report(name, false); } };
    let second_held = a2 == a1;

    unlink(path);
    report(name, first_moved && second_held)
}

/// chroot() must actually confine tmpfs symlink resolution to the new root:
/// an absolute symlink target is re-anchored *inside* the jail, not resolved
/// against the host's real "/". `chroot(2)` is irreversible for the calling
/// process, so the whole check runs in a forked child — a jail escape here
/// would otherwise confine the rest of the test suite too.
///
/// The jail is `/tmp/jail`, containing a symlink `link -> /etc/passwd`. Under
/// correct confinement, resolving `/link` after chrooting re-anchors
/// "/etc/passwd" inside the jail, i.e. host path `/tmp/jail/etc/passwd`,
/// which does not exist, so `open("/link")` must fail with ENOENT. If it
/// instead succeeds, the resolver escaped the jail and opened the real
/// `/etc/passwd`.
unsafe fn test_chroot_confines_symlink_resolution() -> bool {
    let name = b"chroot_confines_symlink_resolution\0";

    // Idempotent for a re-run in the same boot: a prior run leaves
    // `/tmp/jail` (containing `link`) behind on purpose (see the comment at
    // the bottom of this function), so a bare `mkdir` here would fail with
    // EEXIST on the second run and turn a pass into a spurious FAIL. Clear
    // any leftovers first — best-effort, ignoring errors, since on a first
    // run neither exists yet.
    unlink(b"/tmp/jail/link\0".as_ptr());
    rmdir(b"/tmp/jail\0".as_ptr());

    let pid = fork();
    if pid == 0 {
        if mkdir(b"/tmp/jail\0".as_ptr(), 0o755) != 0 { exit(1); }
        if raw_symlink(b"/etc/passwd\0".as_ptr(), b"/tmp/jail/link\0".as_ptr()) != 0 { exit(1); }
        if raw_chroot(b"/tmp/jail\0".as_ptr()) != 0 { exit(1); }

        let fd = open(b"/link\0".as_ptr(), O_RDONLY, 0);
        if fd >= 0 {
            // Escaped the jail: this opened the real /etc/passwd.
            close(fd);
            exit(1);
        }
        exit(if get_errno() == ENOENT { 0 } else { 1 });
    }
    let mut status: i32 = -1;
    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
    // Leaving /tmp/jail behind is fine: /tmp is volatile tmpfs.
    report(name, status == 0)
}

/// O_APPEND must survive the close: three separate opens of the same file,
/// the first truncating and the next two appending, have to leave all three
/// bodies end to end. This is the shape a shell produces for
/// `printf a > f; printf b >> f; printf c >> f`, and on a mounted filesystem
/// it used to leave only the *last* body: the mount protocol's VFS_WRITE
/// carried no position and the server's open-file slot started every open at
/// 0, so each append overwrote from offset 0. tmpfs was unaffected (the VFS
/// owns that position itself), which is exactly why the bug hid.
unsafe fn test_append_across_opens(dir: &[u8], name: &[u8]) -> bool {
    let mut pb = [0u8; 96];
    let path = mkpath(&mut pb, dir, b"/vt_append");

    // First writer truncates, so a leftover file from an earlier run cannot
    // make a broken append look correct.
    let fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    if write(fd, b"one\n".as_ptr(), 4) != 4 { close(fd); return report(name, false); }
    close(fd);

    for body in [&b"two\n"[..], &b"three\n"[..]] {
        let fd = open(path, O_WRONLY | O_APPEND, 0);
        if fd < 0 { return report(name, false); }
        let n = write(fd, body.as_ptr(), body.len());
        close(fd);
        if n != body.len() as isize { return report(name, false); }
    }

    let fd = open(path, O_RDONLY, 0);
    if fd < 0 { return report(name, false); }
    let mut buf = [0u8; 32];
    let n = read(fd, buf.as_mut_ptr(), 32);
    close(fd);
    unlink(path);
    report(name, n == 14 && &buf[..14] == b"one\ntwo\nthree\n")
}

/// With O_APPEND the file offset is ignored for writes: seeking back to 0 and
/// writing must still land at end of file (Linux: "the file offset is ignored
/// for writes"). Guards the difference between a correct implementation and
/// the tempting wrong one — seeking to EOF once, at open — which this test
/// would catch and `append_across_opens` would not.
unsafe fn test_append_after_lseek(dir: &[u8], name: &[u8]) -> bool {
    let mut pb = [0u8; 96];
    let path = mkpath(&mut pb, dir, b"/vt_append_seek");

    let fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    if write(fd, b"HEAD".as_ptr(), 4) != 4 { close(fd); return report(name, false); }
    close(fd);

    let fd = open(path, O_WRONLY | O_APPEND, 0);
    if fd < 0 { return report(name, false); }
    if lseek(fd, 0, SEEK_SET) != 0 { close(fd); return report(name, false); }
    let n = write(fd, b"TAIL".as_ptr(), 4);
    close(fd);
    if n != 4 { return report(name, false); }

    let fd = open(path, O_RDONLY, 0);
    if fd < 0 { return report(name, false); }
    let mut buf = [0u8; 16];
    let got = read(fd, buf.as_mut_ptr(), 16);
    close(fd);
    unlink(path);
    // "HEADTAIL", not "TAIL" (overwritten in place) and not "TAILHEAD".
    report(name, got == 8 && &buf[..8] == b"HEADTAIL")
}

/// The fast pwrite path takes the append decision from the call, not the open-time flag: pwrite at 0 on an O_APPEND
/// descriptor lands at EOF, but after F_SETFL clears O_APPEND it lands at 0 (and again at EOF once set again).
unsafe fn test_pwrite_setfl_append(dir: &[u8], name: &[u8]) -> bool {
    let mut pb = [0u8; 96];
    let path = mkpath(&mut pb, dir, b"/vt_pw_setfl");
    let fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    write(fd, b"0123456789".as_ptr(), 10);
    close(fd);
    let fd = open(path, O_RDWR | O_APPEND, 0);
    if fd < 0 { unlink(path); return report(name, false); }
    let mut ok = true;
    ok = ok && raw_pwrite(fd, b"xy".as_ptr(), 2, 0) == 2 && lseek(fd, 0, SEEK_END) == 12;
    ok = ok && syscall3(SYS_FCNTL_X, fd as usize, 4 /* F_SETFL */, 0) as isize == 0;
    ok = ok && raw_pwrite(fd, b"AB".as_ptr(), 2, 0) == 2 && lseek(fd, 0, SEEK_END) == 12;
    let mut b = [0u8; 4];
    ok = ok && syscall4(SYS_PREAD64_, fd as usize, b.as_mut_ptr() as usize, 4, 0) as isize == 4 && &b == b"AB23";
    ok = ok && syscall3(SYS_FCNTL_X, fd as usize, 4, 0o2000) as isize == 0;
    ok = ok && raw_pwrite(fd, b"Z".as_ptr(), 1, 0) == 1 && lseek(fd, 0, SEEK_END) == 13;
    close(fd);
    unlink(path);
    report(name, ok)
}

#[cfg(target_arch = "aarch64")] const SYS_PREAD64_: usize = 67;
#[cfg(target_arch = "x86_64")]  const SYS_PREAD64_: usize = 17;
#[cfg(target_arch = "aarch64")] const SYS_PWRITE64_: usize = 68;
#[cfg(target_arch = "x86_64")]  const SYS_PWRITE64_: usize = 18;

/// pread(2) on a descriptor opened O_WRONLY, and pwrite(2) on one opened O_RDONLY, fail EBADF; the
/// permitted direction still works.
unsafe fn test_pio_accmode(dir: &[u8], name: &[u8]) -> bool {
    let mut pb = [0u8; 96];
    let path = mkpath(&mut pb, dir, b"/vt_pio_accmode");
    let fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    let mut ok = true;
    let mut b = [0u8; 4];
    let r = syscall4(SYS_PREAD64_, fd as usize, b.as_mut_ptr() as usize, 4, 0) as isize;
    if r != -(EBADF as isize) { ok = false; }
    if syscall4(SYS_PWRITE64_, fd as usize, b"data".as_ptr() as usize, 4, 0) as isize != 4 { ok = false; }
    close(fd);
    let fd = open(path, O_RDONLY, 0);
    if fd < 0 { unlink(path); return report(name, false); }
    let r = syscall4(SYS_PWRITE64_, fd as usize, b"xxxx".as_ptr() as usize, 4, 0) as isize;
    if r != -(EBADF as isize) { ok = false; }
    if syscall4(SYS_PREAD64_, fd as usize, b.as_mut_ptr() as usize, 4, 0) as isize != 4 || &b != b"data" { ok = false; }
    close(fd);
    unlink(path);
    report(name, ok)
}

#[cfg(target_arch = "aarch64")] const SYS_SOCKETPAIR_: usize = 199;
#[cfg(target_arch = "x86_64")]  const SYS_SOCKETPAIR_: usize = 53;
#[cfg(target_arch = "aarch64")] const SYS_PPOLL_: usize = 73;
#[cfg(target_arch = "x86_64")]  const SYS_PPOLL_: usize = 271;
#[cfg(target_arch = "aarch64")] const SYS_PSELECT6_: usize = 72;
#[cfg(target_arch = "x86_64")]  const SYS_PSELECT6_: usize = 270;

#[cfg(target_arch = "aarch64")] const SYS_MKNODAT_: usize = 33;
#[cfg(target_arch = "x86_64")]  const SYS_MKNODAT_: usize = 259;

unsafe fn mkfifo_(path: *const u8) -> i32 {
    let r = syscall4(SYS_MKNODAT_, AT_FDCWD as usize, path as usize, 0o010644, 0);
    if r < 0 { set_errno(-r as i32); -1 } else { 0 }
}

/// poll(2) one fd for `ev`; returns revents (0 on timeout 0).
unsafe fn poll1_(fd: i32, ev: u8) -> u8 {
    let mut pfd = [0u8; 8];
    pfd[..4].copy_from_slice(&fd.to_le_bytes());
    pfd[4] = ev;
    let ts = [0i64; 2];
    let n = syscall5(SYS_PPOLL_, pfd.as_mut_ptr() as usize, 1, ts.as_ptr() as usize, 0, 8);
    if n < 1 { 0 } else { pfd[6] }
}

/// Named FIFOs on the f2fs volume (lane svcfix): shared pipe ring per inode, ENXIO for a writer without a
/// reader, O_RDWR works, EOF after the last writer closes, EPIPE/SIGPIPE after the last reader closes,
/// no POLLHUP before the first writer, an unlinked FIFO's ring is not joined by a new FIFO, and the
/// parent directory's mtime moves on create / unlink / rename.
unsafe fn test_fifo_f2fs() -> bool {
    let name = b"fifo_f2fs\0";
    let root = b"/home/.vfstest";
    let mut ab = [0u8; 96]; let a = mkpath(&mut ab, root, b"/ff_a");
    let mut bb = [0u8; 96]; let b = mkpath(&mut bb, root, b"/ff_b");
    let mut cb = [0u8; 96]; let c = mkpath(&mut cb, root, b"/ff_c");
    unlink(a); unlink(b); unlink(c);
    let ns = |t: (i64, i64)| t.0 * 1_000_000_000 + t.1;
    let dir = F2FS_DIR.as_ptr();
    let mut ok = true;
    macro_rules! chk { ($c:expr) => { if !$c { ok = false; } } }
    let m0 = raw_mtime(dir).map(ns).unwrap_or(0);
    usleep(30_000);
    chk!(mkfifo_(a) == 0);
    let m1 = raw_mtime(dir).map(ns).unwrap_or(0);
    chk!(m1 > m0);
    // Writer with no reader: ENXIO.
    chk!(open(a, O_WRONLY | O_NONBLOCK, 0) == -1 && get_errno() == 6);
    // Reader first: no POLLHUP before a writer; read returns 0 (Linux pipe_read: no writers).
    let r = open(a, O_RDONLY | O_NONBLOCK, 0);
    chk!(r >= 0);
    chk!(poll1_(r, 1) & 0x10 == 0);
    let mut buf = [0u8; 8];
    chk!(read(r, buf.as_mut_ptr(), 8) == 0 /* Linux: EOF before any writer */);
    let w = open(a, O_WRONLY | O_NONBLOCK, 0);
    chk!(w >= 0);
    chk!(write(w, b"hi".as_ptr(), 2) == 2);
    chk!(poll1_(r, 1) & 1 != 0);
    chk!(read(r, buf.as_mut_ptr(), 8) == 2 && buf[0] == b'h');
    close(w);
    // Last writer gone: EOF + POLLHUP.
    chk!(poll1_(r, 1) & 0x10 != 0);
    chk!(read(r, buf.as_mut_ptr(), 8) == 0);
    // Unlinked while open; a new FIFO (possibly the same inode number) does not share the ring.
    chk!(unlink(a) == 0);
    chk!(mkfifo_(b) == 0);
    let r2 = open(b, O_RDONLY | O_NONBLOCK, 0);
    let w2 = open(b, O_WRONLY | O_NONBLOCK, 0);
    chk!(r2 >= 0 && w2 >= 0);
    chk!(write(w2, b"zz".as_ptr(), 2) == 2);
    chk!(read(r, buf.as_mut_ptr(), 8) == 0); // old ring: still just EOF
    chk!(read(r2, buf.as_mut_ptr(), 8) == 2);
    close(r);
    // EPIPE / SIGPIPE after the last reader closes.
    close(r2);
    let pid = fork();
    if pid == 0 {
        let n = write(w2, b"x".as_ptr(), 1);
        exit(if n == -1 && get_errno() == EPIPE { 0 } else { 1 });
    }
    let mut st: i32 = -1;
    wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
    chk!(st == 0 || (st & 0x7f) == 13);
    close(w2);
    // O_RDWR never blocks, holds both ends (write + read back through the one fd), then the ring dies with it.
    chk!(mkfifo_(c) == 0);
    let rw = open(c, O_RDWR | O_NONBLOCK, 0);
    chk!(rw >= 0);
    chk!(write(rw, b"rw".as_ptr(), 2) == 2);
    chk!(poll1_(rw, 1) & 0x11 == 1);
    chk!(read(rw, buf.as_mut_ptr(), 8) == 2 && buf[1] == b'w');
    close(rw);
    chk!(open(c, O_WRONLY | O_NONBLOCK, 0) == -1 && get_errno() == 6);
    unlink(c);
    // Directory mtime on rename and unlink.
    usleep(30_000);
    let m2 = raw_mtime(dir).map(ns).unwrap_or(0);
    chk!(rename(b, c) == 0);
    let m3 = raw_mtime(dir).map(ns).unwrap_or(0);
    chk!(m3 > m2);
    usleep(30_000);
    chk!(unlink(c) == 0);
    let m4 = raw_mtime(dir).map(ns).unwrap_or(0);
    chk!(m4 > m3);
    report(name, ok)
}

// ── Specials on every filesystem (lane fsspecial) ───────────────────────────
#[cfg(target_arch = "aarch64")] const SYS_SOCKET_: usize = 198;
#[cfg(target_arch = "x86_64")]  const SYS_SOCKET_: usize = 41;
#[cfg(target_arch = "aarch64")] const SYS_BIND_: usize = 200;
#[cfg(target_arch = "x86_64")]  const SYS_BIND_: usize = 49;
#[cfg(target_arch = "aarch64")] const SYS_LISTEN_: usize = 201;
#[cfg(target_arch = "x86_64")]  const SYS_LISTEN_: usize = 50;
#[cfg(target_arch = "aarch64")] const SYS_ACCEPT_: usize = 202;
#[cfg(target_arch = "x86_64")]  const SYS_ACCEPT_: usize = 43;
#[cfg(target_arch = "aarch64")] const SYS_CONNECT_: usize = 203;
#[cfg(target_arch = "x86_64")]  const SYS_CONNECT_: usize = 42;
const ENXIO_: i32 = 6;
const EPERM_: i32 = 1;

unsafe fn mono_ns() -> i64 {
    let mut t = timespec { tv_sec: 0, tv_nsec: 0 };
    clock_gettime(1, &mut t);
    t.tv_sec * 1_000_000_000 + t.tv_nsec
}

unsafe fn fifo_child_writer(p: *const u8, msg: *const u8) -> bool {
    usleep(200_000);
    let w = open(p, O_WRONLY, 0); // blocking: the parent is already waiting as the reader
    if w < 0 { return false; }
    let n = write(w, msg, 3);
    close(w);
    n == 3
}
unsafe fn fifo_child_reader(p: *const u8, msg: *const u8) -> bool {
    usleep(200_000);
    let r = open(p, O_RDONLY, 0);
    if r < 0 { return false; }
    let mut b = [0u8; 8];
    let n = read(r, b.as_mut_ptr(), 8);
    close(r);
    n == 3 && b[..3] == *core::slice::from_raw_parts(msg, 3)
}

/// FIFO open semantics as Linux, on a filesystem rooted at `root` (a directory the caller may use).
/// `which`: 0 block, 1 nonblock, 2 rdwr, 3 crossuser, 4 poll, 5 reuse.
unsafe fn test_fifo_on(root: &[u8], name: &[u8], which: u32) -> bool {
    let mut ab = [0u8; 96]; let a = mkpath(&mut ab, root, b"/fs_a");
    let mut bb = [0u8; 96]; let b = mkpath(&mut bb, root, b"/fs_b");
    unlink(a); unlink(b);
    let mut ok = true;
    macro_rules! chk { ($c:expr) => { if !$c { ok = false; } } }
    let mut buf = [0u8; 8];
    chk!(mkfifo_(a) == 0);
    match which {
        0 => {
            // O_RDONLY blocks until a writer arrives (the child writes 200 ms later).
            let t0 = mono_ns();
            let pid = fork();
            if pid == 0 { exit(if fifo_child_writer(a, b"blk\0".as_ptr()) { 0 } else { 1 }); }
            let r = open(a, O_RDONLY, 0);
            let dt = mono_ns() - t0;
            chk!(r >= 0 && dt >= 120_000_000);
            if r >= 0 {
                chk!(read(r, buf.as_mut_ptr(), 8) == 3 && &buf[..3] == b"blk");
                chk!(read(r, buf.as_mut_ptr(), 8) == 0); // writer gone: EOF
                close(r);
            }
            let mut st = -1i32; wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
            chk!(st == 0);
            // O_WRONLY blocks until a reader arrives.
            let t0 = mono_ns();
            let pid = fork();
            if pid == 0 { exit(if fifo_child_reader(a, b"rev\0".as_ptr()) { 0 } else { 1 }); }
            let w = open(a, O_WRONLY, 0);
            let dt = mono_ns() - t0;
            chk!(w >= 0 && dt >= 120_000_000);
            if w >= 0 { chk!(write(w, b"rev".as_ptr(), 3) == 3); close(w); }
            let mut st = -1i32; wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
            chk!(st == 0);
            // A blocked reader makes the non-blocking write-only open succeed (it registered its end).
            let pid = fork();
            if pid == 0 {
                let r = open(a, O_RDONLY, 0);
                if r >= 0 { let mut c = [0u8; 4]; let n = read(r, c.as_mut_ptr(), 4); close(r); exit(if n == 1 { 0 } else { 1 }); }
                exit(1);
            }
            let mut got = -1;
            for _ in 0..100 {
                got = open(a, O_WRONLY | O_NONBLOCK, 0);
                if got >= 0 { break; }
                usleep(20_000);
            }
            chk!(got >= 0);
            if got >= 0 { chk!(write(got, b"x".as_ptr(), 1) == 1); close(got); }
            let mut st = -1i32; wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
            chk!(st == 0);
        }
        1 => {
            chk!(open(a, O_WRONLY | O_NONBLOCK, 0) == -1 && get_errno() == ENXIO_);
            let t0 = mono_ns();
            let r = open(a, O_RDONLY | O_NONBLOCK, 0);
            chk!(r >= 0 && mono_ns() - t0 < 100_000_000);
            let w = open(a, O_WRONLY | O_NONBLOCK, 0);
            chk!(w >= 0);
            chk!(write(w, b"nb".as_ptr(), 2) == 2);
            chk!(read(r, buf.as_mut_ptr(), 8) == 2);
            close(w); close(r);
            // Both ends gone: the next write-only open is ENXIO again.
            chk!(open(a, O_WRONLY | O_NONBLOCK, 0) == -1 && get_errno() == ENXIO_);
        }
        2 => {
            let t0 = mono_ns();
            let rw = open(a, O_RDWR, 0); // blocking flag clear, still never blocks
            chk!(rw >= 0 && mono_ns() - t0 < 100_000_000);
            chk!(write(rw, b"rw".as_ptr(), 2) == 2);
            chk!(read(rw, buf.as_mut_ptr(), 8) == 2 && buf[1] == b'w');
            // O_RDWR is a reader: a non-blocking write-only open succeeds meanwhile.
            let w = open(a, O_WRONLY | O_NONBLOCK, 0);
            chk!(w >= 0);
            if w >= 0 { close(w); }
            close(rw);
            chk!(open(a, O_WRONLY | O_NONBLOCK, 0) == -1 && get_errno() == ENXIO_);
        }
        3 => {
            // 0644 root FIFO: another user may read it but not write it, with a reader present.
            let r = open(a, O_RDONLY | O_NONBLOCK, 0);
            chk!(r >= 0);
            let pid = fork();
            if pid == 0 {
                if setuid(1000) != 0 { exit(1); }
                let w = open(a, O_WRONLY | O_NONBLOCK, 0);
                exit(if w == -1 && get_errno() == EACCES { 0 } else { 1 });
            }
            let mut st = -1i32; wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
            chk!(st == 0);
            close(r);
            chmod(a, 0o600);
            let pid = fork();
            if pid == 0 {
                if setuid(1000) != 0 { exit(1); }
                let r = open(a, O_RDONLY | O_NONBLOCK, 0);
                exit(if r == -1 && get_errno() == EACCES { 0 } else { 1 });
            }
            wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
            chk!(st == 0);
        }
        4 => {
            let r = open(a, O_RDONLY | O_NONBLOCK, 0);
            chk!(r >= 0);
            chk!(poll1_(r, 1) & 0x11 == 0); // no POLLIN/POLLHUP before the first writer
            let w = open(a, O_WRONLY | O_NONBLOCK, 0);
            chk!(w >= 0);
            chk!(poll1_(r, 1) & 0x11 == 0); // writer present, empty
            chk!(poll1_(w, 4) & 4 != 0);    // POLLOUT
            chk!(write(w, b"p".as_ptr(), 1) == 1);
            chk!(poll1_(r, 1) & 1 != 0);
            chk!(read(r, buf.as_mut_ptr(), 8) == 1);
            close(w);
            chk!(poll1_(r, 1) & 0x10 != 0); // POLLHUP after the writer left
            close(r);
        }
        _ => {
            // A deleted, still-open FIFO's inode number is reused by another user's FIFO: nothing crosses.
            let mut db = [0u8; 96]; let d = mkpath(&mut db, root, b"/fs_u");
            mkdir(d, 0o777); chmod(d, 0o777);
            let mut ub = [0u8; 96]; let u = mkpath(&mut ub, root, b"/fs_u/f");
            for round in 0..4 {
                unlink(u);
                chk!(mkfifo_(u) == 0);
                chmod(u, 0o666);
                let r0 = open(u, O_RDONLY | O_NONBLOCK, 0);
                let w0 = open(u, O_WRONLY | O_NONBLOCK, 0);
                chk!(r0 >= 0 && w0 >= 0);
                chk!(write(w0, b"secret".as_ptr(), 6) == 6);
                chk!(unlink(u) == 0);
                let pid = fork();
                if pid == 0 {
                    if setuid(1000) != 0 { exit(1); }
                    if mkfifo_(u) != 0 { exit(2); }
                    let r = open(u, O_RDONLY | O_NONBLOCK, 0);
                    let w = open(u, O_WRONLY | O_NONBLOCK, 0);
                    if r < 0 || w < 0 { exit(3); }
                    let mut c = [0u8; 16];
                    let n = read(r, c.as_mut_ptr(), 16);
                    if n > 0 { exit(4); } // old user's bytes leaked
                    if write(w, b"mine".as_ptr(), 4) != 4 { exit(5); }
                    let n = read(r, c.as_mut_ptr(), 16);
                    exit(if n == 4 && &c[..4] == b"mine" { 0 } else { 6 });
                }
                let mut st = -1i32; wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
                chk!(st == 0);
                // The old FIFO still holds exactly its own bytes.
                let mut c = [0u8; 16];
                chk!(read(r0, c.as_mut_ptr(), 16) == 6 && &c[..6] == b"secret");
                close(r0); close(w0);
                let _ = round;
            }
            unlink(u); rmdir(d);
        }
    }
    unlink(a); unlink(b);
    report(name, ok)
}


// ── Named-FIFO leftovers (lane fifo2) ───────────────────────────────────────

#[cfg(target_arch = "aarch64")] const SYS_KILL_: usize = 129;
#[cfg(target_arch = "x86_64")]  const SYS_KILL_: usize = 62;
#[cfg(target_arch = "aarch64")] const SYS_FSTAT_: usize = 80;
#[cfg(target_arch = "x86_64")]  const SYS_FSTAT_: usize = 5;
#[cfg(target_arch = "aarch64")] const SYS_NEWFSTATAT_: usize = 79;
#[cfg(target_arch = "x86_64")]  const SYS_NEWFSTATAT_: usize = 262;
#[cfg(target_arch = "aarch64")] const SYS_READLINKAT_: usize = 78;
#[cfg(target_arch = "x86_64")]  const SYS_READLINKAT_: usize = 267;
#[cfg(target_arch = "aarch64")] const SYS_RT_SIGACTION_: usize = 134;
#[cfg(target_arch = "x86_64")]  const SYS_RT_SIGACTION_: usize = 13;
const EINTR_F: i32 = 4;
const EMFILE_F: i32 = 24;
#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(".globl vt_fifo_sigrestore\nvt_fifo_sigrestore:\n mov rax, 15\n syscall");
#[cfg(target_arch = "x86_64")]
extern "C" { fn vt_fifo_sigrestore(); }

extern "C" fn fifo_sig_handler(_s: i32) {}

/// SIGUSR1 handler with or without SA_RESTART.
unsafe fn fifo_sigusr1(restart: bool) {
    let mut act = [0u64; 4];
    act[0] = fifo_sig_handler as *const () as u64;
    act[1] = if restart { 0x1000_0000 } else { 0 };
    #[cfg(target_arch = "x86_64")]
    { act[1] |= 0x0400_0000; act[2] = vt_fifo_sigrestore as *const () as u64; }
    syscall4(SYS_RT_SIGACTION_, 10, act.as_ptr() as usize, 0, 8);
}

/// `(mode, ino, dev)` of fd (`path == null`) or path, via raw fstat/newfstatat.
unsafe fn fifo_stat(fd: i32, path: *const u8) -> Option<(u32, u64, u64)> {
    let mut st = [0u64; 24];
    let r = if path.is_null() { syscall2(SYS_FSTAT_, fd as usize, st.as_mut_ptr() as usize) }
            else { syscall4(SYS_NEWFSTATAT_, AT_FDCWD as usize, path as usize, st.as_mut_ptr() as usize, 0) };
    if r < 0 { return None; }
    #[cfg(target_arch = "x86_64")] let mode = (st[3] & 0xffff_ffff) as u32;
    #[cfg(target_arch = "aarch64")] let mode = (st[2] & 0xffff_ffff) as u32;
    Some((mode, st[1], st[0]))
}

unsafe fn fifo_wait_child(pid: i32) -> bool {
    let mut st = -1i32;
    wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
    st == 0
}

/// `which`: 0 fstat/fchmod//proc/self/fd describe the FIFO inode, 1 O_RDWR writer ref goes with its own fd,
/// 2 EMFILE during a FIFO open leaks nothing, 3 SA_RESTART restarts a blocked open, 4 stop+cont restarts it,
/// 5 an EINTR'd blocking open installs and leaves no fd, 6 stat registers no end, 7 create/unlink churn never
/// shares a ring, 8 writable open on a read-only mount (tmpfs only).
unsafe fn test_fifo_more(root: &[u8], name: &[u8], which: u32) -> bool {
    let mut ab = [0u8; 96]; let a = mkpath(&mut ab, root, b"/fm_a");
    unlink(a);
    let mut ok = true;
    macro_rules! chk { ($c:expr) => { if !$c { ok = false; } } }
    let mut buf = [0u8; 8];
    chk!(mkfifo_(a) == 0);
    match which {
        0 => {
            let rw = open(a, O_RDWR, 0);
            chk!(rw >= 0);
            let want = fifo_stat(-1, a);
            let got = fifo_stat(rw, core::ptr::null());
            chk!(want.is_some() && got.is_some());
            if let (Some(w), Some(g)) = (want, got) {
                chk!(g.0 & 0o170000 == 0o010000 && g.0 == w.0 && g.1 == w.1 && g.2 == w.2);
            }
            chk!(fchmod(rw, 0o600) == 0);
            let m2 = fifo_stat(-1, a).map(|x| x.0 & 0o7777);
            chk!(m2 == Some(0o600));
            chk!(fifo_stat(rw, core::ptr::null()).map(|x| x.0 & 0o7777) == Some(0o600));
            let mut pb = [0u8; 40];
            let n = fmt_fd_path(&mut pb, rw);
            let mut lb = [0u8; 160];
            let r = syscall4(SYS_READLINKAT_, AT_FDCWD as usize, pb.as_ptr() as usize, lb.as_mut_ptr() as usize, 160);
            let mut want_len = 0; while *a.add(want_len) != 0 { want_len += 1; }
            chk!(n > 0 && r == want_len as isize && lb[..want_len] == *core::slice::from_raw_parts(a, want_len));
            close(rw);
        }
        1 => {
            // The O_RDWR writer reference goes with the O_RDWR fd: closing it gives the other reader EOF
            // even though that reader is still open.
            let rw = open(a, O_RDWR, 0);
            let r = open(a, O_RDONLY | O_NONBLOCK, 0);
            chk!(rw >= 0 && r >= 0);
            chk!(read(r, buf.as_mut_ptr(), 8) == -1 && get_errno() == EAGAIN_F); // a writer (rw) exists
            close(rw);
            chk!(read(r, buf.as_mut_ptr(), 8) == 0); // writer gone: EOF
            close(r);
            chk!(open(a, O_WRONLY | O_NONBLOCK, 0) == -1 && get_errno() == ENXIO_);
        }
        2 => {
            let rw = open(a, O_RDWR, 0);
            chk!(rw >= 0);
            let mut held = [0i32; 1200];
            let mut n = 0;
            while n < held.len() { let f = dup(0); if f < 0 { break; } held[n] = f; n += 1; }
            chk!(n > 0 && n < held.len());
            // A writer exists, so this blocking open would complete at once: it must fail EMFILE, not leak an end.
            chk!(open(a, O_RDONLY, 0) == -1 && get_errno() == EMFILE_F);
            chk!(open(a, O_WRONLY, 0) == -1 && get_errno() == EMFILE_F);
            for &f in &held[..n] { close(f); }
            close(rw);
            // Neither failed open left a reader or writer behind.
            chk!(open(a, O_WRONLY | O_NONBLOCK, 0) == -1 && get_errno() == ENXIO_);
            let r = open(a, O_RDONLY | O_NONBLOCK, 0);
            chk!(r >= 0 && read(r, buf.as_mut_ptr(), 8) == 0); // no writer left behind: EOF
            if r >= 0 { close(r); }
        }
        3 | 4 => {
            let pid = fork();
            if pid == 0 {
                if which == 3 { fifo_sigusr1(true); }
                let r = open(a, O_RDONLY, 0);
                if r < 0 { exit(1); }
                let n = read(r, buf.as_mut_ptr(), 8);
                exit(if n == 3 { 0 } else { 2 });
            }
            usleep(250_000);
            if which == 3 { syscall2(SYS_KILL_, pid as usize, 10); }
            else { syscall2(SYS_KILL_, pid as usize, 19); usleep(150_000); syscall2(SYS_KILL_, pid as usize, 18); }
            usleep(250_000);
            let w = open(a, O_WRONLY, 0);
            chk!(w >= 0);
            if w >= 0 { chk!(write(w, b"abc".as_ptr(), 3) == 3); close(w); }
            chk!(fifo_wait_child(pid));
        }
        5 => {
            let pid = fork();
            if pid == 0 {
                fifo_sigusr1(false);
                let first = dup(0); close(first);
                let r = open(a, O_RDONLY, 0);
                if r != -1 || get_errno() != EINTR_F { exit(1); }
                let again = dup(0); close(again);
                exit(if again == first { 0 } else { 2 });
            }
            usleep(250_000);
            syscall2(SYS_KILL_, pid as usize, 10);
            chk!(fifo_wait_child(pid));
            // The interrupted reader released its end.
            chk!(open(a, O_WRONLY | O_NONBLOCK, 0) == -1 && get_errno() == ENXIO_);
        }
        6 => {
            chk!(fifo_stat(-1, a).is_some());
            chk!(open(a, O_WRONLY | O_NONBLOCK, 0) == -1 && get_errno() == ENXIO_);
            let mut pb = [0u8; 8]; let _ = &mut pb;
        }
        7 => {
            let r0 = open(a, O_RDONLY | O_NONBLOCK, 0);
            chk!(r0 >= 0);
            unlink(a);
            for _ in 0..80 {
                chk!(mkfifo_(a) == 0);
                chk!(open(a, O_WRONLY | O_NONBLOCK, 0) == -1 && get_errno() == ENXIO_);
                unlink(a);
            }
            chk!(mkfifo_(a) == 0);
            if r0 >= 0 { close(r0); }
        }
        8 => {
            let mut db = [0u8; 96]; let d = mkpath(&mut db, root, b"/fm_ro");
            rmdir(d);
            chk!(mkdir(d, 0o755) == 0);
            chk!(mount(b"tmpfs\0".as_ptr(), d, b"tmpfs\0".as_ptr(), 0, core::ptr::null()) == 0);
            let mut fb = [0u8; 96]; let f = mkpath(&mut fb, root, b"/fm_ro/f");
            chk!(mkfifo_(f) == 0);
            chk!(mount(core::ptr::null(), d, core::ptr::null(), 1 | 32, core::ptr::null()) == 0); // remount ro
            let rw = open(f, O_RDWR, 0);
            chk!(rw >= 0);
            if rw >= 0 {
                let w = open(f, O_WRONLY | O_NONBLOCK, 0);
                chk!(w >= 0); // not EROFS: the FIFO is not file data
                if w >= 0 { chk!(write(w, b"ro".as_ptr(), 2) == 2); close(w); }
                chk!(read(rw, buf.as_mut_ptr(), 8) == 2);
                close(rw);
            }
            umount2(d, 0);
            rmdir(d);
        }
        9 => {
            // f2fs directory bind-mounted read-only: a writable open of a FIFO inside works (not EROFS), a regular file
            // still gives EROFS.
            let mut db = [0u8; 96]; let d = mkpath(&mut db, root, b"/fm_bind");
            let mut fb = [0u8; 96]; let f = mkpath(&mut fb, root, b"/fm_bind/f");
            let mut gb = [0u8; 96]; let g = mkpath(&mut gb, root, b"/fm_bind/g");
            rmdir(d);
            chk!(mkdir(d, 0o755) == 0);
            chk!(mkfifo_(f) == 0);
            let fdd = open(d, O_RDONLY, 0);
            chk!(syscall5(SYS_MOUNT_RAW, d as usize, d as usize, 0, 0x1000, 0) == 0); // MS_BIND
            chk!(syscall5(SYS_MOUNT_RAW, 0, d as usize, 0, 0x1000 | 0x20 | 1, 0) == 0); // remount ro
            let rw = open(f, O_RDWR, 0);
            chk!(rw >= 0);
            if rw >= 0 {
                let w = open(f, O_WRONLY | O_NONBLOCK, 0);
                chk!(w >= 0);
                if w >= 0 { chk!(write(w, b"ro".as_ptr(), 2) == 2); close(w); }
                chk!(read(rw, buf.as_mut_ptr(), 8) == 2);
                close(rw);
            }
            chk!(open(g, O_WRONLY | O_CREAT, 0o644) == -1 && get_errno() == 30);
            umount2(d, 0);
            if fdd >= 0 { close(fdd); }
            unlink(f); rmdir(d);
        }
        _ => {}
    }
    unlink(a);
    report(name, ok)
}

const EAGAIN_F: i32 = 11;
/// `/proc/self/fd/<fd>` NUL-terminated into `b`; returns its length.
unsafe fn fmt_fd_path(b: &mut [u8; 40], fd: i32) -> usize {
    let pre = b"/proc/self/fd/";
    b[..pre.len()].copy_from_slice(pre);
    let mut n = pre.len();
    let mut d = [0u8; 10]; let mut di = 0; let mut v = fd as u32;
    if v == 0 { d[0] = b'0'; di = 1; }
    while v > 0 { d[di] = b'0' + (v % 10) as u8; di += 1; v /= 10; }
    for i in (0..di).rev() { b[n] = d[i]; n += 1; }
    b[n] = 0;
    n
}

#[cfg(target_arch = "aarch64")] const SYS_CHDIR_: usize = 49;
#[cfg(target_arch = "x86_64")]  const SYS_CHDIR_: usize = 80;
#[cfg(target_arch = "aarch64")] const SYS_GETCWD_: usize = 17;
#[cfg(target_arch = "x86_64")]  const SYS_GETCWD_: usize = 79;
#[cfg(target_arch = "aarch64")] const SYS_TRUNCATE_: usize = 45;
#[cfg(target_arch = "x86_64")]  const SYS_TRUNCATE_: usize = 76;
const O_PATH_X: i32 = 0o10000000;
const EBADF_X: i32 = 9;
const ENOTDIR_X: i32 = 20;
const EINVAL_X: i32 = 22;

/// Reviewer-found FIFO gaps (lane fsspecial2), on the filesystem rooted at `root`.
/// `which`: 0 per-descriptor write right, 1 chdir/truncate never open a FIFO, 2 O_PATH is a path handle,
/// 3 a blocked open burns no CPU, 4 POLLHUP is per open, 5 O_RDWR releases its writer on close and polls
/// POLLOUT, 6 non-blocking read before any writer is EOF, 7 a deleted FIFO or device opens through its O_PATH descriptor.
unsafe fn test_fifo_extra(root: &[u8], name: &[u8], which: u32) -> bool {
    let mut ab = [0u8; 96]; let a = mkpath(&mut ab, root, b"/fx_a");
    unlink(a);
    let mut ok = true;
    macro_rules! chk { ($c:expr) => { if !$c { ok = false; diag_line(line!()); } } }
    let mut buf = [0u8; 8];
    chk!(mkfifo_(a) == 0);
    chmod(a, 0o666);
    match which {
        0 => {
            // A plain O_RDONLY descriptor may not write, even while another description holds O_RDWR.
            let r = open(a, O_RDONLY | O_NONBLOCK, 0);
            let rw = open(a, O_RDWR, 0);
            chk!(r >= 0 && rw >= 0);
            chk!(write(r, b"x".as_ptr(), 1) == -1 && get_errno() == EBADF_X);
            chk!(write(rw, b"y".as_ptr(), 1) == 1);
            chk!(read(r, buf.as_mut_ptr(), 8) == 1 && buf[0] == b'y');
            close(rw); close(r);
        }
        1 => {
            // A blocked writer-open must survive chdir()/truncate() probes of the FIFO.
            let pid = fork();
            if pid == 0 { exit(if fifo_child_writer(a, b"blk\0".as_ptr()) { 0 } else { 1 }); }
            // fifo_child_writer sleeps 200 ms then opens O_WRONLY (blocks): probe meanwhile and after.
            usleep(400_000);
            chk!(syscall1(SYS_CHDIR_, a as usize) as isize == -(ENOTDIR_X as isize));
            chk!(syscall2(SYS_TRUNCATE_, a as usize, 0) as isize == -(EINVAL_X as isize));
            let mut st = -1i32;
            chk!(wait4(pid, &mut st as *mut i32, 1 /* WNOHANG */, core::ptr::null_mut()) == 0); // still blocked
            let r = open(a, O_RDONLY, 0); // now the real reader releases it
            chk!(r >= 0);
            if r >= 0 {
                chk!(read(r, buf.as_mut_ptr(), 8) == 3);
                close(r);
            }
            wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
            chk!(st == 0);
            // A regular blocking open afterwards must not wait on a stale ring.
            let mut fb = [0u8; 96]; let f = mkpath(&mut fb, root, b"/fx_reg");
            let fd = open(f, O_RDWR | 0o100, 0o600);
            chk!(fd >= 0);
            if fd >= 0 { close(fd); }
            unlink(f);
        }
        2 => {
            let t0 = mono_ns();
            let p = open(a, O_PATH_X, 0);
            chk!(p >= 0 && mono_ns() - t0 < 100_000_000);
            // No reader was registered by the O_PATH open: a non-blocking write-only open is still ENXIO.
            chk!(open(a, O_WRONLY | O_NONBLOCK, 0) == -1 && get_errno() == ENXIO_);
            if p >= 0 { close(p); }
        }
        3 => {
            // A blocked open parks instead of spinning: the child's CPU time over ~2 s stays near zero.
            let pid = fork();
            if pid == 0 { let r = open(a, O_RDONLY, 0); if r >= 0 { close(r); } exit(if r >= 0 { 0 } else { 1 }); }
            usleep(2_000_000);
            let w = open(a, O_WRONLY, 0);
            chk!(w >= 0);
            let mut st = -1i32;
            let mut ru = [0i64; 18];
            wait4(pid, &mut st as *mut i32, 0, ru.as_mut_ptr() as *mut _);
            chk!(st == 0);
            let cpu_us = ru[0] * 1_000_000 + ru[1] + ru[2] * 1_000_000 + ru[3];
            chk!(cpu_us < 300_000);
            if w >= 0 { close(w); }
        }
        4 => {
            // POLLHUP is per open: reader A open, a writer comes and goes, reader B opens non-blocking
            // afterwards and has seen no writer, so no POLLHUP for B (A hangs up).
            let ra = open(a, O_RDONLY | O_NONBLOCK, 0);
            let w = open(a, O_WRONLY | O_NONBLOCK, 0);
            chk!(ra >= 0 && w >= 0);
            close(w);
            let rb = open(a, O_RDONLY | O_NONBLOCK, 0);
            chk!(rb >= 0);
            chk!(poll1_(ra, 1) & 0x10 != 0);
            chk!(poll1_(rb, 1) & 0x10 == 0);
            // ... and a non-blocking read before any writer is EOF (Linux), not EAGAIN.
            chk!(read(rb, buf.as_mut_ptr(), 8) == 0);
            close(ra); close(rb);
        }
        5 => {
            let r = open(a, O_RDONLY | O_NONBLOCK, 0);
            let rw = open(a, O_RDWR, 0);
            chk!(r >= 0 && rw >= 0);
            chk!(poll1_(rw, 4) & 4 != 0); // O_RDWR descriptor reports POLLOUT
            chk!(poll1_(r, 1) & 0x10 == 0); // its writer reference is alive
            close(rw); // the writer reference leaves with the descriptor, not with the last reader
            chk!(poll1_(r, 1) & 0x10 != 0);
            close(r);
        }
        7 => {
            // An O_PATH descriptor still opens the FIFO or device it names when the name is gone.
            let mut fb = [0u8; 40];
            let p = open(a, O_PATH_X, 0);
            chk!(p >= 0 && unlink(a) == 0);
            fmt_fd_path(&mut fb, p);
            chk!(open(fb.as_ptr(), O_WRONLY | O_NONBLOCK, 0) == -1 && get_errno() == ENXIO_);
            // Another O_PATH descriptor of it waits for nobody and is no reader.
            let q = open(fb.as_ptr(), O_PATH_X, 0);
            chk!(q >= 0 && open(fb.as_ptr(), O_WRONLY | O_NONBLOCK, 0) == -1 && get_errno() == ENXIO_);
            close(q);
            let r = open(fb.as_ptr(), O_RDONLY | O_NONBLOCK, 0);
            let w = open(fb.as_ptr(), O_WRONLY | O_NONBLOCK, 0);
            chk!(r > p && w > p);
            chk!(write(w, b"z".as_ptr(), 1) == 1 && read(r, buf.as_mut_ptr(), 8) == 1 && buf[0] == b'z');
            close(w); close(r); close(p);
            // The numbers of /dev/null; a nodev mount refuses it by either name.
            chk!(syscall4(SYS_MKNODAT_, AT_FDCWD as usize, a as usize, 0o020666, (1 << 8) | 3) == 0);
            let d = open(a, O_RDWR, 0);
            let refused = d == -1 && get_errno() == EACCES;
            chk!(d >= 0 || refused);
            if d >= 0 { close(d); }
            let p = open(a, O_PATH_X, 0);
            chk!(p >= 0 && unlink(a) == 0);
            fmt_fd_path(&mut fb, p);
            let d = open(fb.as_ptr(), O_RDWR, 0);
            if refused { chk!(d == -1 && get_errno() == EACCES); }
            else { chk!(d > p && write(d, b"z".as_ptr(), 1) == 1 && read(d, buf.as_mut_ptr(), 8) == 0); }
            if d >= 0 { close(d); }
            close(p);
        }
        _ => {
            chk!(read(open(a, O_RDONLY | O_NONBLOCK, 0), buf.as_mut_ptr(), 8) == 0);
        }
    }
    unlink(a);
    report(name, ok)
}

/// A bound socket node on `root` keeps its listener across rename and hard link.
unsafe fn test_unix_rename_on(root: &[u8], name: &[u8]) -> bool {
    let mut pb = [0u8; 96]; let p = mkpath(&mut pb, root, b"/ur_sock");
    let mut qb = [0u8; 96]; let q = mkpath(&mut qb, root, b"/ur_sock2");
    let mut lb = [0u8; 96]; let l = mkpath(&mut lb, root, b"/ur_link");
    unlink(p); unlink(q); unlink(l);
    let mut ok = true;
    macro_rules! chk { ($c:expr) => { if !$c { ok = false; diag_line(line!()); } } }
    let mut sa = [0u8; 110];
    let sl = sockaddr_un(p, &mut sa);
    let s = syscall3(SYS_SOCKET_, 1, 1 | 0o4000, 0);
    chk!(s >= 0);
    chk!(syscall3(SYS_BIND_, s as usize, sa.as_ptr() as usize, sl) == 0);
    chk!(syscall2(SYS_LISTEN_, s as usize, 4) == 0);
    chk!(link(p, l) == 0);
    let r = syscall5(SYS_RENAMEAT2, AT_FDCWD as usize, p as usize, AT_FDCWD as usize, q as usize, 0);
    chk!(r == 0);
    for target in [q, l] {
        let mut sb = [0u8; 110];
        let n = sockaddr_un(target, &mut sb);
        let c = syscall3(SYS_SOCKET_, 1, 1, 0);
        chk!(syscall3(SYS_CONNECT_, c as usize, sb.as_ptr() as usize, n) == 0);
        close(c as i32);
    }
    close(s as i32);
    unlink(q); unlink(l);
    report(name, ok)
}

unsafe fn sockaddr_un(path: *const u8, out: &mut [u8; 110]) -> usize {
    *out = [0u8; 110];
    out[0] = 1; // AF_UNIX
    let mut n = 0;
    while *path.add(n) != 0 && n < 100 { out[2 + n] = *path.add(n); n += 1; }
    2 + n + 1
}

/// AF_UNIX bind on the filesystem rooted at `root`: the node is a real socket, connect reaches the
/// listener, a second bind is EADDRINUSE, and after unlink the name is gone (connect ENOENT) and can be bound again.
unsafe fn diag_line(l: u32) {
    let mut b = *b"  diag line 00000\n";
    let mut v = l; for k in (11..16).rev() { b[k] = b'0' + (v % 10) as u8; v /= 10; }
    write(1, b.as_ptr(), b.len());
}

unsafe fn test_unix_bind_on(root: &[u8], name: &[u8]) -> bool {
    let mut pb = [0u8; 96]; let p = mkpath(&mut pb, root, b"/ub_sock");
    unlink(p);
    let mut ok = true;
    macro_rules! chk { ($c:expr) => { if !$c { ok = false; diag_line(line!()); } } }
    let mut sa = [0u8; 110];
    let sl = sockaddr_un(p, &mut sa);
    let s = syscall3(SYS_SOCKET_, 1, 1 | 0o4000, 0); // SOCK_NONBLOCK listener
    chk!(s >= 0);
    chk!(syscall3(SYS_BIND_, s as usize, sa.as_ptr() as usize, sl) == 0);
    chk!(syscall2(SYS_LISTEN_, s as usize, 4) == 0);
    chk!(raw_mtime(p).is_some());
    let s2 = syscall3(SYS_SOCKET_, 1, 1, 0);
    chk!(syscall3(SYS_BIND_, s2 as usize, sa.as_ptr() as usize, sl) == -98); // EADDRINUSE
    let pid = fork();
    if pid == 0 {
        let c = syscall3(SYS_SOCKET_, 1, 1, 0);
        if c < 0 { exit(1); }
        if syscall3(SYS_CONNECT_, c as usize, sa.as_ptr() as usize, sl) != 0 { exit(2); }
        let n = write(c as i32, b"hi".as_ptr(), 2);
        usleep(1_500_000); // stay connected until the parent has accepted
        exit(if n == 2 { 0 } else { 3 });
    }
    let mut a = -11isize;
    for _ in 0..150 { a = syscall3(SYS_ACCEPT_, s as usize, 0, 0); if a != -11 { break; } usleep(30_000); }
    chk!(a >= 0);
    if a >= 0 {
        let mut b = [0u8; 4];
        chk!(read(a as i32, b.as_mut_ptr(), 4) == 2 && &b[..2] == b"hi");
        close(a as i32);
    }
    let mut st = -1i32; wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
    chk!(st == 0);
    chk!(unlink(p) == 0);
    let c = syscall3(SYS_SOCKET_, 1, 1, 0);
    let r = syscall3(SYS_CONNECT_, c as usize, sa.as_ptr() as usize, sl);
    chk!(r == -2 || r == -111);
    close(c as i32);
    close(s as i32);
    let s3 = syscall3(SYS_SOCKET_, 1, 1, 0);
    chk!(syscall3(SYS_BIND_, s3 as usize, sa.as_ptr() as usize, sl) == 0);
    close(s3 as i32); close(s2 as i32);
    unlink(p);
    report(name, ok)
}

/// Device nodes on a nodev mount (tmpfs mounted nodev; an f2fs directory bind-mounted and remounted nodev):
/// mknod works for root, opening the node is EACCES, the same node through the original path still opens.
unsafe fn test_mknod_nodev() -> bool {
    let name = b"mknod_nodev\0";
    let mut fb = [0u8; 96]; let fd_ = mkpath(&mut fb, b"/home/.vfstest", b"/nd_dir");
    mkdir(fd_, 0o755);
    let mut nb = [0u8; 96]; let node = mkpath(&mut nb, b"/home/.vfstest", b"/nd_dir/null");
    unlink(node);
    let pid = fork();
    if pid < 0 { return report(name, false); }
    if pid == 0 {
        let mut ok = true;
        ok = ok && syscall1(SYS_UNSHARE_RAW, 0x0002_0000) == 0;
        mkdir(b"/mnt/vt_nd1\0".as_ptr(), 0o755);
        mkdir(b"/mnt/vt_nd2\0".as_ptr(), 0o755);
        ok = ok && syscall5(SYS_MOUNT_RAW, b"tmpfs\0".as_ptr() as usize, b"/mnt/vt_nd1\0".as_ptr() as usize,
                            b"tmpfs\0".as_ptr() as usize, 4 /* MS_NODEV */, 0) == 0;
        ok = ok && syscall4(SYS_MKNODAT_, AT_FDCWD as usize, b"/mnt/vt_nd1/null\0".as_ptr() as usize, 0o020666, (1 << 8) | 3) == 0;
        let f = open(b"/mnt/vt_nd1/null\0".as_ptr(), O_RDWR, 0);
        ok = ok && f == -1 && get_errno() == EACCES;
        if f >= 0 { close(f); }
        ok = ok && syscall4(SYS_MKNODAT_, AT_FDCWD as usize, node as usize, 0o020666, (1 << 8) | 3) == 0;
        ok = ok && syscall5(SYS_MOUNT_RAW, fd_ as usize, b"/mnt/vt_nd2\0".as_ptr() as usize, 0, 0x1000, 0) == 0; // MS_BIND
        ok = ok && syscall5(SYS_MOUNT_RAW, 0, b"/mnt/vt_nd2\0".as_ptr() as usize, 0, 0x1000 | 0x20 | 4, 0) == 0; // remount nodev
        let f = open(b"/mnt/vt_nd2/null\0".as_ptr(), O_RDWR, 0);
        ok = ok && f == -1 && get_errno() == EACCES;
        if f >= 0 { close(f); }
        let f = open(node, O_RDWR, 0);
        ok = ok && f >= 0;
        if f >= 0 { close(f); }
        exit(if ok { 0 } else { 1 });
    }
    let mut st = -1i32;
    wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
    unlink(node); rmdir(fd_);
    report(name, st == 0)
}

/// The whiteout (character device 0:0) is creatable by an unprivileged user (Linux `may_mknod`); real
/// device nodes are EPERM for them. Both on f2fs and tmpfs.
unsafe fn test_whiteout_unpriv() -> bool {
    let name = b"whiteout_unpriv\0";
    let mut ok = true;
    for root in [&b"/home/.vfstest"[..], &b"/tmp"[..]] {
        let mut db = [0u8; 96]; let d = mkpath(&mut db, root, b"/wo_dir");
        mkdir(d, 0o777); chmod(d, 0o777);
        let mut wb = [0u8; 96]; let w = mkpath(&mut wb, root, b"/wo_dir/wh");
        let mut cb = [0u8; 96]; let c = mkpath(&mut cb, root, b"/wo_dir/chr");
        let pid = fork();
        if pid == 0 {
            if setuid(1000) != 0 { exit(1); }
            let r = syscall4(SYS_MKNODAT_, AT_FDCWD as usize, w as usize, 0o020666, 0); if r != 0 { diag_line((-r) as u32 + 90000); exit(2); }
            let r = syscall4(SYS_MKNODAT_, AT_FDCWD as usize, c as usize, 0o020666, (1 << 8) | 3); if r != -(EPERM_ as isize) { diag_line((-r) as u32 + 91000); exit(3); }
            // The whiteout names no driver: opening it is ENXIO, as on Linux.
            let f = open(w, O_RDWR, 0);
            if !(f == -1 && get_errno() == ENXIO_) { diag_line(get_errno() as u32 + 92000); exit(4); } exit(0);
        }
        let mut st = -1i32;
        wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
        if st != 0 { ok = false; }
        unlink(w); unlink(c); rmdir(d);
    }
    report(name, ok)
}

/// The fd-number layout (lane fdmax): one descriptor namespace per process,
/// bounded by RLIMIT_NOFILE (soft 1024 by default). Sockets and epoll fds
/// take the lowest free number like every other descriptor. (Until lane
/// fdmax VFS fds were [0, 512) and sockets had their own range from 0x200.)
///   * dup2 of a pipe end onto 255, 512 and 1023 works and carries data;
///     1024 (the soft limit) is refused with EBADF.
///   * a socketpair lands at low numbers, passes data, and both ppoll and
///     pselect6 see it readable.
///   * a process can hold descriptors up to its limit before EMFILE.
unsafe fn test_fd_layout() -> bool {
    let name = b"fd_layout\0";
    let mut p = [0i32; 2];
    if pipe(p.as_mut_ptr()) != 0 { return report(name, false); }
    let mut ok = true;
    for &t in &[255i32, 512, 1023] {
        if dup3(p[1], t, 0) != t { ok = false; continue; }
        let b = [t as u8];
        if write(t, b.as_ptr(), 1) != 1 { ok = false; }
        let mut r = [0u8; 1];
        if read(p[0], r.as_mut_ptr(), 1) != 1 || r[0] != t as u8 { ok = false; }
        close(t);
    }
    if dup3(p[1], 1024, 0) != -1 || get_errno() != EBADF { ok = false; }
    close(p[0]); close(p[1]);

    let mut sv = [0i32; 2];
    let r = syscall4(SYS_SOCKETPAIR_, 1 /* AF_UNIX */, 1 /* SOCK_STREAM */, 0, sv.as_mut_ptr() as usize);
    if r != 0 { return report(name, false); }
    for &f in &sv { if !(3..64).contains(&f) { ok = false; } }
    if write(sv[0], b"x".as_ptr(), 1) != 1 { ok = false; }
    // struct pollfd { int fd; short events; short revents; }
    let mut pfd = [0u8; 8];
    pfd[..4].copy_from_slice(&sv[1].to_le_bytes());
    pfd[4] = 1; // POLLIN
    let ts = [0i64; 2];
    let n = syscall5(SYS_PPOLL_, pfd.as_mut_ptr() as usize, 1, ts.as_ptr() as usize, 0, 8);
    if n != 1 || pfd[6] & 1 == 0 { ok = false; }
    let mut set = [0u64; 16]; // fd_set, FD_SETSIZE 1024
    let fd = sv[1] as usize;
    set[fd / 64] |= 1u64 << (fd % 64);
    let n = leandros_libc::syscall::syscall6(SYS_PSELECT6_, fd + 1, set.as_mut_ptr() as usize, 0, 0, ts.as_ptr() as usize, 0);
    if n != 1 || set[fd / 64] & (1u64 << (fd % 64)) == 0 { ok = false; }
    let mut c = [0u8; 1];
    if read(sv[1], c.as_mut_ptr(), 1) != 1 || c[0] != b'x' { ok = false; }
    close(sv[0]); close(sv[1]);

    // Capacity: dup until EMFILE, then give them all back.
    let mut held = [0i32; 1100];
    let mut n = 0;
    while n < held.len() {
        let f = dup(0);
        if f < 0 { break; }
        held[n] = f;
        n += 1;
    }
    if n < 1000 || n == held.len() { ok = false; }
    for &f in &held[..n] { close(f); }
    report(name, ok)
}

// `struct flock` from leandros_libc::io, aliased for readability.
#[allow(non_camel_case_types)]
type flock_t = leandros_libc::io::flock;

unsafe fn report(name: &[u8], passed: bool) -> bool {
    // One write(): a kernel console line must not splice into the verdict.
    let mut vline = [0u8; 160];
    let vn = (name.len() - 1).min(140);
    vline[..vn].copy_from_slice(&name[..vn]);
    let vsuf: &[u8] = if passed { b": PASS\n" } else { b": FAIL\n" };
    vline[vn..vn + 7].copy_from_slice(vsuf);
    write(STDOUT_FILENO, vline.as_ptr(), vn + 7);
    passed
}

// ── tmpfs file size (lane tmpcap) ───────────────────────────────────────────

#[cfg(target_arch = "aarch64")] const SYS_FTRUNCATE: usize = 46;
#[cfg(target_arch = "x86_64")]  const SYS_FTRUNCATE: usize = 77;
#[cfg(target_arch = "aarch64")] const SYS_FSTAT: usize = 80;
#[cfg(target_arch = "x86_64")]  const SYS_FSTAT: usize = 5;
#[cfg(target_arch = "aarch64")] const SYS_STATFS: usize = 43;
#[cfg(target_arch = "x86_64")]  const SYS_STATFS: usize = 137;
#[cfg(target_arch = "aarch64")] const SYS_PWRITE64: usize = 68;
#[cfg(target_arch = "x86_64")]  const SYS_PWRITE64: usize = 18;
// st_size / st_blocks: same offsets in both ABIs' `struct stat`.
const STAT_SIZE_OFF: usize = 48;
const STAT_BLOCKS_OFF: usize = 64;
const SEEK_DATA: i32 = 3;
const SEEK_HOLE: i32 = 4;
const EFBIG: i32 = 27;
const ENXIO: i32 = 6;
/// The kernel's per-file limit (`MAX_TMP_FILE_SIZE` in servers/vfs).
const TMP_FILE_MAX: usize = 16 << 30;

static mut BUF_A: [u8; 65536] = [0u8; 65536];
static mut BUF_B: [u8; 65536] = [0u8; 65536];

/// Deterministic, offset-dependent fill so a misplaced page shows up.
fn pat(off: usize) -> u8 { ((off.wrapping_mul(2654435761) >> 13) ^ (off >> 12)) as u8 }

unsafe fn raw_ftruncate(fd: i32, len: usize) -> isize { xret(syscall2(SYS_FTRUNCATE, fd as usize, len)) }
unsafe fn raw_pwrite(fd: i32, buf: *const u8, n: usize, off: usize) -> isize {
    xret(syscall4(SYS_PWRITE64, fd as usize, buf as usize, n, off))
}
/// (st_size, st_blocks) of an open fd.
unsafe fn raw_fsize(fd: i32) -> Option<(u64, u64)> {
    let mut buf = [0u8; STAT_SIZE];
    if syscall2(SYS_FSTAT, fd as usize, buf.as_mut_ptr() as usize) < 0 { return None; }
    Some((core::ptr::read_unaligned(buf.as_ptr().add(STAT_SIZE_OFF) as *const u64),
          core::ptr::read_unaligned(buf.as_ptr().add(STAT_BLOCKS_OFF) as *const u64)))
}
/// Free 4 KiB blocks on /tmp (statfs f_bfree).
unsafe fn tmp_bfree() -> Option<u64> {
    let mut buf = [0u8; 128];
    if syscall2(SYS_STATFS, b"/tmp\0".as_ptr() as usize, buf.as_mut_ptr() as usize) < 0 { return None; }
    Some(core::ptr::read_unaligned(buf.as_ptr().add(24) as *const u64))
}
/// Write `total` pattern bytes from the current position in `chunk`-sized
/// writes. `base` is the file offset of the first byte (for the pattern).
unsafe fn fill_pat(fd: i32, base: usize, total: usize, chunk: usize) -> bool {
    let mut done = 0;
    while done < total {
        let n = chunk.min(total - done).min(65536);
        for i in 0..n { BUF_A[i] = pat(base + done + i); }
        if write(fd, (&raw const BUF_A).cast::<u8>(), n) != n as isize { return false; }
        done += n;
    }
    true
}
/// Read `total` bytes from the current position and compare to the pattern.
unsafe fn check_pat(fd: i32, base: usize, total: usize) -> bool {
    let mut done = 0;
    while done < total {
        let want = (total - done).min(65536);
        let r = read(fd, (&raw mut BUF_B).cast::<u8>(), want);
        if r <= 0 { return false; }
        for i in 0..r as usize { if BUF_B[i] != pat(base + done + i) { return false; } }
        done += r as usize;
    }
    // ...and EOF right after.
    read(fd, (&raw mut BUF_B).cast::<u8>(), 1) == 0
}

/// 3 MiB — about a hundred times the old 32 KiB cap — written in one 1 MiB
/// write plus odd-sized chunks, then read back byte-exact; a single read()
/// of 1 MiB must come back whole (regular files do not short-read).
unsafe fn test_tmpfs_large_rw() -> bool {
    let name = b"tmpfs_large_rw\0";
    let path = b"/tmp/vt_large\0".as_ptr();
    let fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    let total = 3 << 20;
    // One big write straight from a mapping-sized region.
    let big = mmap(core::ptr::null_mut(), 1 << 20, 3, 0x22, -1, 0);
    let mut ok = big as isize != -1;
    if ok {
        for i in 0..(1 << 20) { *big.add(i) = pat(i); }
        ok = write(fd, big, 1 << 20) == 1 << 20;
    }
    ok = ok && fill_pat(fd, 1 << 20, total - (1 << 20), 12345);
    ok = ok && raw_fsize(fd).map(|s| s.0) == Some(total as u64);
    ok = ok && lseek(fd, 0, 0) == 0;
    if ok {
        for i in 0..(1 << 20) { *big.add(i) = 0; }
        ok = read(fd, big, 1 << 20) == 1 << 20;
        for i in 0..(1 << 20) { if ok && *big.add(i) != pat(i) { ok = false; } }
    }
    ok = ok && check_pat(fd, 1 << 20, total - (1 << 20));
    if big as isize != -1 { munmap(big, 1 << 20); }
    close(fd);
    unlink(path);
    report(name, ok)
}

/// lseek past EOF + write leaves a hole that reads as zeros, costs no pages
/// (st_blocks), and is reported by SEEK_DATA/SEEK_HOLE; writes at and past the
/// 16 GiB file limit are EFBIG.
unsafe fn test_tmpfs_sparse_hole() -> bool {
    let name = b"tmpfs_sparse_hole\0";
    let path = b"/tmp/vt_sparse\0".as_ptr();
    let fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    let off = (8 << 20) + 123;
    let mut ok = lseek(fd, off as i64, 0) == off as i64;
    ok = ok && write(fd, b"X".as_ptr(), 1) == 1;
    ok = ok && raw_fsize(fd) == Some(((off + 1) as u64, 8)); // one page
    // The hole reads back as zeros, in one read across many pages.
    ok = ok && lseek(fd, (off - 40000) as i64, 0) >= 0;
    ok = ok && read(fd, (&raw mut BUF_B).cast::<u8>(), 40001) == 40001;
    for i in 0..40000 { if ok && BUF_B[i] != 0 { ok = false; } }
    ok = ok && BUF_B[40000] == b'X';
    ok = ok && lseek(fd, 0, SEEK_DATA) == (8 << 20);
    ok = ok && lseek(fd, 0, SEEK_HOLE) == 0;
    ok = ok && lseek(fd, (8 << 20) as i64, SEEK_HOLE) == (off + 1) as i64;
    // EFBIG at the limit, and a sparse write just below it works.
    ok = ok && raw_pwrite(fd, b"Y".as_ptr(), 1, TMP_FILE_MAX) == -1 && get_errno() == EFBIG;
    ok = ok && raw_ftruncate(fd, TMP_FILE_MAX + 1) == -1 && get_errno() == EFBIG;
    ok = ok && raw_ftruncate(fd, 1 << 30) == 0;
    ok = ok && raw_fsize(fd) == Some((1 << 30, 8));
    close(fd);
    unlink(path);
    report(name, ok)
}

/// ftruncate shrink drops the tail (and its pages), grow exposes zeros —
/// including over bytes that were written and then truncated away.
unsafe fn test_tmpfs_truncate() -> bool {
    let name = b"tmpfs_truncate\0";
    let path = b"/tmp/vt_trunc\0".as_ptr();
    let fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    let mut ok = fill_pat(fd, 0, 100_000, 7000);
    ok = ok && raw_fsize(fd) == Some((100_000, 200));
    ok = ok && raw_ftruncate(fd, 5000) == 0;
    ok = ok && raw_fsize(fd) == Some((5000, 16)); // pages 0 and 1
    ok = ok && raw_ftruncate(fd, 70_000) == 0;
    ok = ok && raw_fsize(fd).map(|s| s.0) == Some(70_000);
    ok = ok && lseek(fd, 0, 0) == 0 && read(fd, (&raw mut BUF_B).cast::<u8>(), 65536) == 65536;
    for i in 0..65536 {
        let want = if i < 5000 { pat(i) } else { 0 };
        if ok && BUF_B[i] != want { ok = false; }
    }
    // O_TRUNC on reopen empties it and frees the pages.
    close(fd);
    let fd = open(path, O_RDWR | O_TRUNC, 0);
    ok = ok && fd >= 0 && raw_fsize(fd) == Some((0, 0));
    if fd >= 0 { close(fd); }
    unlink(path);
    report(name, ok)
}

/// O_APPEND well past 4 KiB and 32 KiB, from two descriptors in turn (what
/// `cmd >>log 2>>log` does), lands every byte in order.
unsafe fn test_tmpfs_append_big() -> bool {
    let name = b"tmpfs_append_big\0";
    let path = b"/tmp/vt_append\0".as_ptr();
    let fd0 = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    if fd0 >= 0 { close(fd0); }
    let a = open(path, O_WRONLY | O_APPEND, 0);
    let b = open(path, O_WRONLY | O_APPEND, 0);
    let mut ok = a >= 0 && b >= 0;
    let chunk = 6001;
    let mut off = 0;
    for k in 0..20 {
        if !ok { break; }
        let fd = if k % 2 == 0 { a } else { b };
        ok = fill_pat(fd, off, chunk, chunk);
        off += chunk;
    }
    if a >= 0 { close(a); }
    if b >= 0 { close(b); }
    let r = open(path, O_RDONLY, 0);
    ok = ok && r >= 0 && raw_fsize(r).map(|s| s.0) == Some(off as u64) && check_pat(r, 0, off);
    if r >= 0 { close(r); }
    unlink(path);
    report(name, ok)
}

/// What `cp` does: a 5 MiB source copied through a 64 KiB buffer into a new
/// /tmp file, then compared. Also copies a real binary (a few MB) when one
/// is installed, checking the sizes agree.
unsafe fn test_tmpfs_cp_multi_mb() -> bool {
    let name = b"tmpfs_cp_multi_mb\0";
    let src = b"/tmp/vt_cp_src\0".as_ptr();
    let dst = b"/tmp/vt_cp_dst\0".as_ptr();
    let total = 5 << 20;
    let s = open(src, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    let mut ok = s >= 0 && fill_pat(s, 0, total, 65536);
    if s >= 0 { close(s); }
    ok = ok && copy_file(src, dst) == Some(total);
    let d = open(dst, O_RDONLY, 0);
    ok = ok && d >= 0 && check_pat(d, 0, total);
    if d >= 0 { close(d); }
    unlink(src);
    unlink(dst);
    // A real executable, if this image ships one.
    for bin in [b"/bin/brush\0".as_ptr(), b"/usr/bin/brush\0".as_ptr()] {
        let f = open(bin, O_RDONLY, 0);
        if f < 0 { continue; }
        let sz = raw_fsize(f).map(|s| s.0 as usize).unwrap_or(0);
        close(f);
        let copied = copy_file(bin, dst);
        ok = ok && sz > (1 << 20) && copied == Some(sz);
        let d = open(dst, O_RDONLY, 0);
        ok = ok && d >= 0 && raw_fsize(d).map(|s| s.0 as usize) == Some(sz);
        if d >= 0 { close(d); }
        unlink(dst);
        break;
    }
    report(name, ok)
}

unsafe fn copy_file(src: *const u8, dst: *const u8) -> Option<usize> {
    let s = open(src, O_RDONLY, 0);
    if s < 0 { return None; }
    let d = open(dst, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    if d < 0 { close(s); return None; }
    let mut total = 0usize;
    let ok = loop {
        let r = read(s, (&raw mut BUF_A).cast::<u8>(), 65536);
        if r < 0 { break false; }
        if r == 0 { break true; }
        if write(d, (&raw const BUF_A).cast::<u8>(), r as usize) != r { break false; }
        total += r as usize;
    };
    close(s);
    close(d);
    if ok { Some(total) } else { None }
}

/// Pages come back to the tmpfs budget on unlink, and for an
/// open-then-unlinked file only on its last close.
unsafe fn test_tmpfs_unlink_frees() -> bool {
    let name = b"tmpfs_unlink_frees\0";
    let path = b"/tmp/vt_frees\0".as_ptr();
    let size = 2 << 20; // 512 pages
    let before = match tmp_bfree() { Some(v) => v, None => return report(name, false) };
    let fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    let mut ok = fd >= 0 && fill_pat(fd, 0, size, 65536);
    if fd >= 0 { close(fd); }
    let full = tmp_bfree().unwrap_or(0);
    ok = ok && before.saturating_sub(full) >= 512;
    ok = ok && unlink(path) == 0;
    // Other processes may be using /tmp concurrently; allow a little slack.
    let after = tmp_bfree().unwrap_or(0);
    ok = ok && after + 16 >= before;
    // open → unlink → (still readable) → close frees.
    let fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    ok = ok && fd >= 0 && fill_pat(fd, 0, size, 65536) && unlink(path) == 0;
    let held = tmp_bfree().unwrap_or(0);
    ok = ok && before.saturating_sub(held) >= 512;
    ok = ok && lseek(fd, 0, 0) == 0 && check_pat(fd, 0, size);
    if fd >= 0 { close(fd); }
    let released = tmp_bfree().unwrap_or(0);
    ok = ok && released + 16 >= before;
    report(name, ok)
}

/// MAP_SHARED of a sparse, ftruncate-grown file: the mapping reads zeros,
/// stores through it are seen by read(), and write() is seen by the mapping.
/// getdents64 into a buffer whose second page is unmapped must fail with
/// EFAULT (or return a short count) WITHOUT losing directory entries: a retry
/// with a good buffer returns every entry not already delivered.
unsafe fn test_getdents_efault() -> bool {
    let name = b"getdents_efault\0";
    let dir = b"/tmp/vt_gdf\0";
    mkdir(dir.as_ptr(), 0o755);
    let mut nm = [0u8; 40];
    for i in 0..20u8 {
        let pre = b"/tmp/vt_gdf/file_";
        nm[..pre.len()].copy_from_slice(pre);
        nm[pre.len()] = b'a' + i;
        nm[pre.len() + 1] = 0;
        let f = open(nm.as_ptr(), O_CREAT | O_RDWR, 0o644);
        if f >= 0 { close(f); }
    }
    let fd = open(dir.as_ptr(), O_DIRECTORY_X, 0);
    let m = mmap(core::ptr::null_mut(), 8192, 3, 0x22, -1, 0);
    let mut ok = fd >= 0 && m as isize != -1;
    let mut seen = 0usize;
    if ok {
        // PROT_NONE second page: the VMA exists (range check passes) but the copy-out faults.
        #[cfg(target_arch = "aarch64")] let sys_mprotect = 226usize;
        #[cfg(target_arch = "x86_64")]  let sys_mprotect = 10usize;
        ok = syscall3(sys_mprotect, m as usize + 4096, 4096, 0) == 0;
        // Buffer starts 64 bytes before the PROT_NONE page so the dirents spill into it.
        let gbuf = m.add(4096 - 64);
        let r = syscall3(SYS_GETDENTS64, fd as usize, gbuf as usize, 4160);
        let delivered = if r > 0 { r as usize } else { 0 };
        ok = ok && (r == -14 || r > 0);
        // Count entries delivered by the first call.
        let mut off = 0;
        while off < delivered {
            seen += 1;
            off += (*(gbuf.add(off + 16) as *const u16)) as usize;
        }
        // Retry with a good buffer until the directory is exhausted.
        let good = (&raw mut BUF_B).cast::<u8>();
        loop {
            let r2 = syscall3(SYS_GETDENTS64, fd as usize, good as usize, 4096);
            if r2 <= 0 { break; }
            let mut o = 0usize;
            while o < r2 as usize {
                seen += 1;
                o += (*(good.add(o + 16) as *const u16)) as usize;
            }
        }
        ok = ok && seen == 22; // 20 files + . and ..
        munmap(m, 8192);
    }
    if fd >= 0 { close(fd); }
    for i in 0..20u8 {
        let pre = b"/tmp/vt_gdf/file_";
        nm[..pre.len()].copy_from_slice(pre);
        nm[pre.len()] = b'a' + i;
        nm[pre.len() + 1] = 0;
        unlink(nm.as_ptr());
    }
    rmdir(dir.as_ptr());
    report(name, ok)
}

unsafe fn test_tmpfs_mmap_sparse() -> bool {
    let name = b"tmpfs_mmap_sparse\0";
    let path = b"/tmp/vt_mmap\0".as_ptr();
    let fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    let len = 256 * 1024;
    let mut ok = raw_ftruncate(fd, len) == 0;
    ok = ok && raw_fsize(fd) == Some((len as u64, 0));
    let m = mmap(core::ptr::null_mut(), len, 3, 1 /* MAP_SHARED */, fd, 0);
    ok = ok && m as isize != -1;
    if ok {
        for i in (0..len).step_by(997) { if *m.add(i) != 0 { ok = false; } }
        *m.add(200_000) = 0x5a;
        ok = ok && lseek(fd, 200_000, 0) == 200_000 && read(fd, (&raw mut BUF_B).cast::<u8>(), 1) == 1 && BUF_B[0] == 0x5a;
        ok = ok && raw_pwrite(fd, b"Q".as_ptr(), 1, 70_000) == 1 && *m.add(70_000) == b'Q';
        munmap(m, len);
    }
    close(fd);
    unlink(path);
    report(name, ok)
}

/// Fill /tmp to its page budget (half of RAM): the write that hits it is
/// short or fails with ENOSPC, statfs reports it full, a /proc snapshot still
/// opens (kernel-generated files are never budget-refused), and unlink gives
/// every page back.
unsafe fn test_tmpfs_enospc() -> bool {
    let name = b"tmpfs_enospc\0";
    let path = b"/tmp/vt_enospc\0".as_ptr();
    let before = match tmp_bfree() { Some(v) => v, None => return report(name, false) };
    let fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    for i in 0..65536 { BUF_A[i] = i as u8; }
    let mut written = 0usize;
    let mut errno = 0;
    loop {
        let r = write(fd, (&raw const BUF_A).cast::<u8>(), 65536);
        if r < 0 { errno = get_errno(); break; }
        written += r as usize;
        if r < 65536 { continue; } // short at the limit; the next one fails
        if written > (64usize << 30) { break; } // runaway guard
    }
    let full = tmp_bfree().unwrap_or(u64::MAX);
    let mut ok = errno == ENOSPC && written as u64 / 4096 + 64 >= before && full < 64;
    let p = open(b"/proc/meminfo\0".as_ptr(), O_RDONLY, 0);
    ok = ok && p >= 0 && read(p, (&raw mut BUF_B).cast::<u8>(), 512) > 0;
    if p >= 0 { close(p); }
    close(fd);
    ok = ok && unlink(path) == 0;
    // Other processes create/remove small /tmp files meanwhile (before/after is not
    // an exact quantity); the leak this guards is the whole file (~512k pages), so
    // allow 1 MiB and let a late free settle.
    let mut after = tmp_bfree().unwrap_or(0);
    for _ in 0..20 {
        if after + 256 >= before { break; }
        usleep(250_000);
        after = tmp_bfree().unwrap_or(0);
    }
    ok = ok && after + 256 >= before;
    if !ok {
        puts(b"tmpfs_enospc detail follows (errno, MiB written, bfree before/full/after)\0".as_ptr());
        print_num(errno as u64); print_num((written >> 20) as u64);
        print_num(before); print_num(full); print_num(after);
    }
    report(name, ok)
}


// ── debug knobs: environment first, kernel command line as the fallback ─────
static mut KNOB_ONLY: [u8; 64] = [0; 64];
static mut KNOB_ONLY_LEN: usize = 0;
static mut KNOB_STORM_ROUNDS: usize = 80;
static mut KNOB_STORM_FORK: bool = true;

fn parse_usize(v: &[u8]) -> Option<usize> {
    if v.is_empty() { return None; }
    let mut r = 0usize;
    for &c in v { if !c.is_ascii_digit() { return None; } r = r * 10 + (c - b'0') as usize; }
    Some(r)
}

unsafe fn knob_set(key: &[u8], val: &[u8]) {
    if key == b"ONLY" || key == b"only" {
        let n = val.len().min(63);
        KNOB_ONLY[..n].copy_from_slice(&val[..n]);
        KNOB_ONLY_LEN = n;
    } else if key == b"STORM_ROUNDS" || key == b"storm_rounds" {
        if let Some(v) = parse_usize(val) { KNOB_STORM_ROUNDS = v; }
    } else if key == b"STORM_FORK" || key == b"storm_fork" {
        KNOB_STORM_FORK = val != b"0";
    }
}

unsafe fn init_knobs(envp: *const *const u8) {
    if !envp.is_null() {
        let mut i = 0;
        while !(*envp.add(i)).is_null() {
            let e = *envp.add(i);
            let mut l = 0;
            while *e.add(l) != 0 { l += 1; }
            let ent = core::slice::from_raw_parts(e, l);
            if ent.starts_with(b"VFSTEST_") {
                if let Some(eq) = ent.iter().position(|&c| c == b'=') {
                    knob_set(&ent[8..eq], &ent[eq + 1..]);
                }
            }
            i += 1;
        }
    }
    let fd = open(b"/proc/cmdline\0".as_ptr(), O_RDONLY, 0);
    if fd < 0 { return; }
    let mut buf = [0u8; 2048];
    let n = read(fd, buf.as_mut_ptr(), 2047);
    close(fd);
    if n <= 0 { return; }
    for tok in buf[..n as usize].split(|&c| c == b' ' || c == b'\n') {
        if let Some(rest) = tok.strip_prefix(b"vfstest.") {
            if let Some(eq) = rest.iter().position(|&c| c == b'=') {
                knob_set(&rest[..eq], &rest[eq + 1..]);
            }
        }
    }
}

unsafe fn knob_only_matches(name: &[u8]) -> bool {
    let pat = &KNOB_ONLY[..KNOB_ONLY_LEN];
    if pat.is_empty() || name.len() < pat.len() { return false; }
    name.windows(pat.len()).any(|w| w == pat)
}

unsafe fn print_str_num(s: &[u8], v: isize) {
    write(STDOUT_FILENO, s.as_ptr(), s.len());
    let mut d = [0u8; 24];
    let mut n = 23;
    d[23] = b'\n';
    let neg = v < 0;
    let mut u = v.unsigned_abs();
    loop { n -= 1; d[n] = b'0' + (u % 10) as u8; u /= 10; if u == 0 { break; } }
    if neg { n -= 1; d[n] = b'-'; }
    write(STDOUT_FILENO, d.as_ptr().add(n), 24 - n);
}

unsafe fn print_num(mut v: u64) {
    let mut d = [0u8; 21];
    let mut n = 20;
    d[20] = b'\n';
    loop { n -= 1; d[n] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
    write(STDOUT_FILENO, d.as_ptr().add(n), 21 - n);
}

/// dup(2) and fork(2) copies of a tmpfs fd share one offset (one open file
/// description): `(child; parent) > /tmp/f` must append, not overwrite. This
/// was the "50 KB of session logs, wc -c says 4089" bug.
unsafe fn test_tmpfs_shared_offset() -> bool {
    let name = b"tmpfs_shared_offset\0";
    let path = b"/tmp/vt_ofd\0".as_ptr();
    let fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    let mut ok = fill_pat(fd, 0, 10_000, 10_000);
    let pid = fork();
    if pid == 0 {
        // Child: continue where the parent left off, through the inherited fd.
        let r = fill_pat(fd, 10_000, 20_000, 3000);
        exit(if r { 0 } else { 1 });
    }
    let mut status = 0i32;
    ok = ok && pid > 0 && wait4(pid, &mut status, 0, core::ptr::null_mut()) == pid && status == 0;
    // The parent's offset moved with the child's writes.
    ok = ok && lseek(fd, 0, 1) == 30_000;
    let d = dup(fd);
    ok = ok && d >= 0 && fill_pat(d, 30_000, 5000, 5000) && lseek(fd, 0, 1) == 35_000;
    if d >= 0 { close(d); }
    ok = ok && fill_pat(fd, 35_000, 1000, 1000);
    close(fd);
    let r = open(path, O_RDONLY, 0);
    ok = ok && r >= 0 && check_pat(r, 0, 36_000);
    if r >= 0 { close(r); }
    unlink(path);
    report(name, ok)
}

// ── fallocate, /dev/zero, mount table (lane stdioredir) ─────────────────────

#[cfg(target_arch = "aarch64")] const SYS_FALLOCATE: usize = 47;
#[cfg(target_arch = "x86_64")]  const SYS_FALLOCATE: usize = 285;
const FALLOC_FL_KEEP_SIZE: usize = 0x01;
const FALLOC_FL_PUNCH_HOLE: usize = 0x02;
const FALLOC_FL_ZERO_RANGE: usize = 0x10;

unsafe fn raw_fallocate(fd: i32, mode: usize, off: usize, len: usize) -> isize {
    xret(syscall4(SYS_FALLOCATE, fd as usize, mode, off, len))
}

/// 4 processes run a tight create/close/unlink loop on their own names in ONE directory (the ec2bench
/// create_unlink4 shape); every call must succeed. Regression for lane tmpstorm2: a mutator's lost dentry seed left
/// a stale negative dentry, so unlink right after a successful create returned ENOENT.
unsafe fn test_create_unlink_race(dir: &[u8], name: &[u8]) -> bool {
    const N: usize = 1500;
    let mut pids = [0i32; 4];
    for k in 0..4usize {
        let pid = fork();
        if pid == 0 {
            let mut p = [0u8; 96];
            let l = dir.len();
            p[..l].copy_from_slice(dir);
            let sfx = b"/vt_cu_race_";
            p[l..l + sfx.len()].copy_from_slice(sfx);
            p[l + sfx.len()] = b'0' + k as u8;
            for _ in 0..N {
                let fd = open(p.as_ptr(), O_CREAT | O_RDWR, 0o644);
                if fd < 0 { exit(10 + get_errno()); }
                close(fd);
                if unlink(p.as_ptr()) != 0 { exit(100 + get_errno()); }
            }
            exit(0);
        }
        pids[k] = pid;
    }
    let mut ok = true;
    for k in 0..4usize {
        let mut st: i32 = -1;
        wait4(pids[k], &mut st as *mut i32, 0, core::ptr::null_mut());
        if st != 0 { ok = false; puts(b"  create_unlink_race child failed\0".as_ptr()); }
    }
    report(name, ok)
}

/// fallocate on tmpfs: mode 0 extends EOF and really allocates (st_blocks,
/// statfs), KEEP_SIZE allocates without moving EOF, PUNCH_HOLE|KEEP_SIZE
/// zeroes the range and frees its whole pages; unsupported modes are
/// EOPNOTSUPP and bad ranges EINVAL. It used to be a silent no-op.
unsafe fn test_fallocate_tmpfs() -> bool {
    let name = b"fallocate_tmpfs\0";
    let path = b"/tmp/vt_falloc\0".as_ptr();
    // /tmp is shared: other processes write it, so global free-block numbers are only
    // judged with slack (256 pages, like tmpfs_enospc); the allocation itself is judged
    // by the file's own st_blocks. Let bfree settle (two equal reads) before the baseline.
    let mut free0 = tmp_bfree().unwrap_or(0);
    for _ in 0..40 {
        usleep(100_000);
        let f = tmp_bfree().unwrap_or(0);
        if f == free0 { break; }
        free0 = f;
    }
    let fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    let mut ok = true;
    macro_rules! chk { ($what:expr, $c:expr) => { if ok && !($c) { ok = false; puts(concat!("  fallocate_tmpfs FAIL ", $what, "\0").as_ptr()); } } }
    chk!("fallocate 100000", raw_fallocate(fd, 0, 0, 100_000) == 0);
    chk!("size/blocks after fallocate", raw_fsize(fd) == Some((100_000, 25 * 8)));
    let free1 = tmp_bfree().unwrap_or(0);
    chk!("bfree dropped by the allocation (+256 slack)", free0 + 256 >= free1 + 25);
    // KEEP_SIZE: two pages past EOF, size unchanged.
    ok = ok && raw_fallocate(fd, FALLOC_FL_KEEP_SIZE, 102_400, 8192) == 0;
    ok = ok && raw_fsize(fd) == Some((100_000, 27 * 8));
    // Allocated range reads back as zeros.
    ok = ok && lseek(fd, 0, 0) == 0;
    ok = ok && read(fd, (&raw mut BUF_B).cast::<u8>(), 65536) == 65536;
    for i in 0..65536 { if ok && BUF_B[i] != 0 { ok = false; } }
    // Punch: fill 3 pages with 0xFF, punch the middle one plus 100 bytes on
    // either side.
    for i in 0..12288 { BUF_A[i] = 0xFF; }
    ok = ok && raw_pwrite(fd, (&raw const BUF_A).cast::<u8>(), 12288, 0) == 12288;
    ok = ok && raw_fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 4096 - 100, 4096 + 200) == 0;
    ok = ok && raw_fsize(fd) == Some((100_000, 26 * 8));
    ok = ok && lseek(fd, 0, 0) == 0;
    ok = ok && read(fd, (&raw mut BUF_B).cast::<u8>(), 12288) == 12288;
    for i in 0..12288 {
        let want = if (3996..8292).contains(&i) { 0 } else { 0xFF };
        if ok && BUF_B[i] != want { ok = false; }
    }
    // Rejected modes / ranges.
    ok = ok && raw_fallocate(fd, FALLOC_FL_PUNCH_HOLE, 0, 4096) == -1 && get_errno() == EOPNOTSUPP;
    ok = ok && raw_fallocate(fd, FALLOC_FL_ZERO_RANGE, 0, 4096) == -1 && get_errno() == EOPNOTSUPP;
    ok = ok && raw_fallocate(fd, 0, 0, 0) == -1 && get_errno() == EINVAL;
    close(fd);
    unlink(path);
    let mut free2 = tmp_bfree().unwrap_or(0);
    for _ in 0..20 {
        if free2 + 256 >= free0 { break; }
        usleep(250_000);
        free2 = tmp_bfree().unwrap_or(0);
    }
    chk!("bfree restored after unlink (+256 slack)", free2 + 256 >= free0);
    if !ok { puts(b"fallocate_tmpfs detail (bfree free0/free1/free2) follows\0".as_ptr()); print_num(free0); print_num(free1); print_num(free2); }
    report(name, ok)
}

/// fallocate on f2fs: mode 0 extends EOF (posix_fallocate's contract);
/// KEEP_SIZE leaves it; PUNCH_HOLE zeroes.
unsafe fn test_fallocate_f2fs() -> bool {
    let name = b"fallocate_f2fs\0";
    let path = b"/home/.vfstest/vt_falloc\0".as_ptr();
    let fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return report(name, false); }
    let mut ok = write(fd, b"abc".as_ptr(), 3) == 3;
    ok = ok && raw_fallocate(fd, 0, 0, 50_000) == 0;
    ok = ok && raw_fsize(fd).map(|s| s.0) == Some(50_000);
    ok = ok && raw_fallocate(fd, 0, 0, 10) == 0;
    ok = ok && raw_fsize(fd).map(|s| s.0) == Some(50_000);
    ok = ok && raw_fallocate(fd, FALLOC_FL_KEEP_SIZE, 0, 90_000) == 0;
    ok = ok && raw_fsize(fd).map(|s| s.0) == Some(50_000);
    // PUNCH_HOLE is implemented now: the first block reads as zeros ("abc" is gone), size stays.
    ok = ok && raw_fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 0, 4096) == 0;
    ok = ok && raw_fsize(fd).map(|s| s.0) == Some(50_000);
    ok = ok && lseek(fd, 0, 0) == 0;
    ok = ok && read(fd, (&raw mut BUF_B).cast::<u8>(), 8) == 8 && &BUF_B[..8] == b"\0\0\0\0\0\0\0\0";
    close(fd);
    unlink(path);
    report(name, ok)
}

/// One read(2) of /dev/zero fills the whole buffer (it stopped at 4 KiB),
/// and /dev/null and /dev/zero accept lseek like Linux's.
unsafe fn test_dev_zero_big_read() -> bool {
    let name = b"dev_zero_big_read\0";
    let fd = open(b"/dev/zero\0".as_ptr(), O_RDONLY, 0);
    if fd < 0 { return report(name, false); }
    let len = 4 << 20;
    let big = mmap(core::ptr::null_mut(), len, 3, 0x22, -1, 0);
    let mut ok = big as isize != -1;
    if ok {
        for i in (0..len).step_by(997) { *big.add(i) = 0xAA; }
        ok = read(fd, big, len) == len as isize;
        for i in (0..len).step_by(997) { if ok && *big.add(i) != 0 { ok = false; } }
        munmap(big, len);
    }
    ok = ok && lseek(fd, 12345, 0) == 0;
    close(fd);
    let nfd = open(b"/dev/null\0".as_ptr(), O_WRONLY, 0);
    ok = ok && nfd >= 0 && lseek(nfd, 0, 2) == 0;
    if nfd >= 0 { close(nfd); }
    report(name, ok)
}

/// True if the NUL-free `needle` occurs in the first `n` bytes of BUF_B.
unsafe fn buf_b_contains(n: usize, needle: &[u8]) -> bool {
    n >= needle.len() && (0..=n - needle.len()).any(|i| &BUF_B[i..i + needle.len()] == needle)
}
unsafe fn slurp_b(path: &[u8]) -> usize {
    let fd = open(path.as_ptr(), O_RDONLY, 0);
    if fd < 0 { return 0; }
    let mut n = 0usize;
    loop {
        let r = read(fd, (&raw mut BUF_B).cast::<u8>().add(n), 65536 - n);
        if r <= 0 { break; }
        n += r as usize;
        if n == 65536 { break; }
    }
    close(fd);
    n
}


#[cfg(target_arch = "aarch64")] const SYS_STATX: usize = 291;
#[cfg(target_arch = "x86_64")]  const SYS_STATX: usize = 332;

/// (st_dev, st_ino) of `path` via fstatat.
unsafe fn dev_ino_path(path: &[u8]) -> Option<(u64, u64)> {
    let mut b = [0u8; 256];
    if syscall4(SYS_NEWFSTATAT, AT_FDCWD as usize, path.as_ptr() as usize, b.as_mut_ptr() as usize, 0) < 0 { return None; }
    Some((u64::from_le_bytes(b[0..8].try_into().unwrap()), u64::from_le_bytes(b[8..16].try_into().unwrap())))
}

/// (st_dev, st_ino) of an open fd.
unsafe fn dev_ino_fd(fd: i32) -> Option<(u64, u64)> {
    let mut b = [0u8; 256];
    if syscall2(SYS_FSTAT, fd as usize, b.as_mut_ptr() as usize) < 0 { return None; }
    Some((u64::from_le_bytes(b[0..8].try_into().unwrap()), u64::from_le_bytes(b[8..16].try_into().unwrap())))
}

/// statx(path, STATX_MNT_ID): (stx_mnt_id, dev major, dev minor), None if the mask lacks MNT_ID.
unsafe fn statx_mnt(path: &[u8]) -> Option<(u64, u32, u32)> {
    let mut b = [0u8; 256];
    if syscall5(SYS_STATX, AT_FDCWD as usize, path.as_ptr() as usize, 0, 0x1000, b.as_mut_ptr() as usize) < 0 { return None; }
    if u32::from_le_bytes(b[0..4].try_into().unwrap()) & 0x1000 == 0 { return None; }
    Some((u64::from_le_bytes(b[144..152].try_into().unwrap()),
          u32::from_le_bytes(b[136..140].try_into().unwrap()), u32::from_le_bytes(b[140..144].try_into().unwrap())))
}

fn parse_dec(b: &[u8]) -> Option<u32> {
    if b.is_empty() { return None; }
    let mut v = 0u32;
    for &c in b { if !c.is_ascii_digit() { return None; } v = v.checked_mul(10)?.checked_add((c - b'0') as u32)?; }
    Some(v)
}

/// The /proc/self/mountinfo entry (id, major, minor) of the deepest mount point covering `path`;
/// `n` bytes of mountinfo are in BUF_B.
unsafe fn mountinfo_for(n: usize, path: &[u8]) -> Option<(u32, u32, u32)> {
    let path = &path[..path.len() - 1]; // drop the NUL
    let mut best: Option<(usize, (u32, u32, u32))> = None;
    for line in BUF_B[..n].split(|&c| c == b'\n') {
        let mut f = line.split(|&c| c == b' ');
        let (Some(id), Some(_), Some(dev), Some(_), Some(mp)) = (f.next(), f.next(), f.next(), f.next(), f.next()) else { continue };
        let Some(id) = parse_dec(id) else { continue };
        let mut d = dev.split(|&c| c == b':');
        let (Some(ma), Some(mi)) = (d.next().and_then(parse_dec), d.next().and_then(parse_dec)) else { continue };
        let covers = path.starts_with(mp) && (mp == b"/" || path.len() == mp.len() || path[mp.len()] == b'/');
        if covers && best.map_or(true, |(l, _)| mp.len() >= l) { best = Some((mp.len(), (id, ma, mi))); }
    }
    best.map(|(_, v)| v)
}

/// Every filesystem the VFS reports has its own st_dev, and one file seen through a path stat
/// and an fd stat is the same (st_dev, st_ino).
unsafe fn test_stdev_distinct() -> bool {
    let name = b"stdev_distinct\0";
    let roots: [&[u8]; 4] = [b"/tmp\0", b"/dev/shm\0", b"/run\0", b"/proc\0"];
    let mut devs = [0u64; 4];
    for (i, r) in roots.iter().enumerate() {
        match dev_ino_path(r) { Some((d, _)) => devs[i] = d, None => return report(name, false) }
    }
    for i in 0..4 { for j in i + 1..4 { if devs[i] == devs[j] { return report(name, false); } } }
    let mut ok = true;
    for p in [&b"/tmp/vt_stdev\0"[..], &b"/home/.vfstest/vt_stdev\0"[..]] {
        let fd = open(p.as_ptr(), O_CREAT | O_RDWR, 0o644);
        if fd < 0 { return report(name, false); }
        let (a, b) = (dev_ino_path(p), dev_ino_fd(fd));
        ok = ok && a.is_some() && a == b && a.unwrap().1 != 0;
        close(fd);
        unlink(p.as_ptr());
    }
    report(name, ok)
}

/// statx STATX_MNT_ID and st_dev agree with /proc/self/mountinfo, one distinct id per mount.
unsafe fn test_statx_mnt_id() -> bool {
    let name = b"statx_mnt_id\0";
    let n = slurp_b(b"/proc/self/mountinfo\0");
    let paths: [&[u8]; 3] = [b"/tmp\0", b"/dev/shm\0", b"/home/.vfstest\0"];
    let mut ids = [0u64; 3];
    for (i, p) in paths.iter().enumerate() {
        let (Some((id, dmaj, dmin)), Some((mid, mmaj, mmin))) = (statx_mnt(p), mountinfo_for(n, p)) else { return report(name, false) };
        if id != mid as u64 || dmaj != mmaj || dmin != mmin { return report(name, false); }
        ids[i] = id;
    }
    report(name, ids[0] != ids[1])
}

#[cfg(target_arch = "aarch64")] const SYS_MOUNT_RAW: usize = 40;
#[cfg(target_arch = "x86_64")]  const SYS_MOUNT_RAW: usize = 165;
#[cfg(target_arch = "aarch64")] const SYS_UNSHARE_RAW: usize = 97;
#[cfg(target_arch = "x86_64")]  const SYS_UNSHARE_RAW: usize = 272;

/// The offset in `/proc/self/fdinfo/N` is the open file description's: a copy made by dup shows what was written, read or
/// sought through the other descriptor.
unsafe fn test_fdinfo_shared_offset() -> bool {
    let name = b"fdinfo_shared_offset\0";
    let p = b"/tmp/.vfstest_fdinfo\0".as_ptr();
    unlink(p);
    let a = open(p, O_CREAT | O_RDWR, 0o600);
    let b = dup(a);
    let mut ok = a >= 0 && b >= 0;
    // `pos:\t<digits>\n` is the first line.
    let pos = |fd: i32| -> i64 {
        let mut path = [0u8; 32];
        let pre = b"/proc/self/fdinfo/";
        path[..pre.len()].copy_from_slice(pre);
        let (mut n, mut div) = (pre.len(), 1);
        while fd / div >= 10 { div *= 10; }
        while div > 0 { path[n] = b'0' + (fd / div % 10) as u8; n += 1; div /= 10; }
        let f = open(path.as_ptr(), O_RDONLY, 0);
        if f < 0 { return -1; }
        let mut t = [0u8; 64];
        let r = read(f, t.as_mut_ptr() as *mut _, t.len());
        close(f);
        if r < 6 || &t[..5] != b"pos:\t" { return -2; }
        t[5..r as usize].iter().take_while(|c| c.is_ascii_digit()).fold(0, |v, c| v * 10 + (c - b'0') as i64)
    };
    if ok {
        ok &= write(a, b"12345".as_ptr() as *const _, 5) == 5 && pos(b) == 5 && pos(a) == 5;
        ok &= lseek(b, 1, 0) == 1 && pos(a) == 1;
        let mut c = [0u8; 2];
        ok &= read(a, c.as_mut_ptr() as *mut _, 2) == 2 && c == *b"23" && pos(b) == 3;
        ok &= write(b, b"x".as_ptr() as *const _, 1) == 1 && pos(a) == 4 && lseek(a, 0, 1) == 4;
    }
    if b >= 0 { close(b); }
    if a >= 0 { close(a); }
    unlink(p);
    report(name, ok)
}

/// Epoll instances closed in any order leave places that the next ones take: every instance is empty when made, and works.
unsafe fn test_epoll_free_slots() -> bool {
    #[cfg(target_arch = "aarch64")] const NR: [usize; 4] = [20, 21, 22, 19]; // create1, ctl, pwait, eventfd2
    #[cfg(target_arch = "x86_64")]  const NR: [usize; 4] = [291, 233, 281, 290];
    const N: usize = 24;
    let ev = syscall2(NR[3], 1, 0); // readable for good
    let mut ok = ev >= 0;
    let mut ep = [-1isize; N];
    // struct epoll_event is packed on x86-64; data is not looked at.
    let reg = |e: isize| { let v = [1u32, 0, 0, 0]; syscall4(NR[1], e as usize, 1, ev as usize, v.as_ptr() as usize) as isize };
    let ready = |e: isize| { let mut v = [0u32; 16]; syscall6(NR[2], e as usize, v.as_mut_ptr() as usize, 4, 0, 0, 8) as isize };
    for e in ep.iter_mut() { *e = syscall1(NR[0], 0) as isize; ok &= *e >= 0 && reg(*e) == 0; }
    // Three orders of closing: upwards by twos, downwards by threes, all.
    for (step, down) in [(2, false), (3, true), (1, false)] {
        for k in (0..N).step_by(step) { let k = if down { N - 1 - k } else { k }; ok &= close(ep[k] as i32) == 0; ep[k] = -1; }
        for e in ep.iter_mut() {
            if *e >= 0 { ok &= ready(*e) == 1; continue; } // the others are untouched
            *e = syscall1(NR[0], 0) as isize;
            ok &= *e >= 0 && ready(*e) == 0 && reg(*e) == 0 && ready(*e) == 1;
        }
    }
    for e in ep { if e >= 0 { close(e as i32); } }
    if ev >= 0 { close(ev as i32); }
    report(b"epoll_free_slots\0", ok)
}

/// stat(path) and fstat(open(path)) report the same st_dev and st_ino for devices, a pty slave,
/// /proc and /sys objects (musl ttyname() depends on it), and the console fds 0-2 agree with
/// stat("/dev/console").
unsafe fn test_stat_fstat_dev() -> bool {
    let name = b"stat_fstat_dev\0";
    let mut ok = true;
    for p in [&b"/dev/null\0"[..], &b"/dev/zero\0"[..], &b"/proc/self/ns/mnt\0"[..], &b"/proc/self/status\0"[..],
              &b"/sys/class\0"[..], &b"/proc/self/fd\0"[..], &b"/proc/self/fdinfo\0"[..], &b"/dev/mqueue\0"[..], &b"/dev/ptmx\0"[..]] {
        let fd = open(p.as_ptr(), O_RDONLY, 0);
        if fd < 0 { ok = false; continue; }
        let (a, b) = (dev_ino_path(p), dev_ino_fd(fd));
        if a.is_none() || a.map(|x| x.0) != b.map(|x| x.0) {
            ok = false;
            let _ = report(p, false); // which one
        }
        close(fd);
    }
    // A pty slave.
    let m = open(b"/dev/ptmx\0".as_ptr(), O_RDWR, 0);
    if m < 0 { return report(name, false); }
    let mut n: u32 = 0;
    let z: i32 = 0;
    ioctl(m, 0x4004_5431, &z as *const i32 as usize); // TIOCSPTLCK
    if ioctl(m, 0x8004_5430, &mut n as *mut u32 as usize) != 0 { close(m); return report(name, false); } // TIOCGPTN
    let mut path = [0u8; 32];
    let pre = b"/dev/pts/";
    path[..pre.len()].copy_from_slice(pre);
    let mut digits = [0u8; 10];
    let (mut k, mut v) = (0, n);
    loop { digits[k] = b'0' + (v % 10) as u8; k += 1; v /= 10; if v == 0 { break; } }
    for i in 0..k { path[pre.len() + i] = digits[k - 1 - i]; }
    let s = open(path.as_ptr(), O_RDWR, 0);
    if s < 0 { close(m); return report(name, false); }
    let (a, b) = (dev_ino_path(&path), dev_ino_fd(s));
    if a.is_none() || a != b { ok = false; }
    close(s);
    close(m);
    // The console fds (0-2, unredirected here or not) agree with /dev/console when they are it.
    if let (Some(c), Some(f)) = (dev_ino_path(b"/dev/console\0"), dev_ino_fd(1)) {
        if f.1 == c.1 && f.0 != c.0 { ok = false; }
    }
    report(name, ok)
}

/// Inside `unshare -m` with a tmpfs and a bind mount, statx's stx_mnt_id values are ids that
/// /proc/self/mountinfo prints, and the tmpfs's matches its line.
unsafe fn test_statx_mnt_id_ns() -> bool {
    let name = b"statx_mnt_id_ns\0";
    let pid = fork();
    if pid < 0 { return report(name, false); }
    if pid == 0 {
        let mut ok = true;
        ok = ok && syscall1(SYS_UNSHARE_RAW, 0x0002_0000) == 0;
        mkdir(b"/mnt/vt_nsm\0".as_ptr(), 0o755);
        mkdir(b"/mnt/vt_nsb\0".as_ptr(), 0o755);
        ok = ok && syscall5(SYS_MOUNT_RAW, b"tmpfs\0".as_ptr() as usize, b"/mnt/vt_nsm\0".as_ptr() as usize,
                            b"tmpfs\0".as_ptr() as usize, 0, 0) == 0;
        ok = ok && syscall5(SYS_MOUNT_RAW, b"/mnt/vt_nsm\0".as_ptr() as usize, b"/mnt/vt_nsb\0".as_ptr() as usize,
                            0, 0x1000, 0) == 0; // MS_BIND
        if ok {
            let n = slurp_b(b"/proc/self/mountinfo\0");
            let a = statx_mnt(b"/mnt/vt_nsm\0");
            let b = statx_mnt(b"/mnt/vt_nsb\0");
            let l = mountinfo_for(n, b"/mnt/vt_nsm\0");
            match (a, b, l) {
                (Some((ia, _, _)), Some((ib, _, _)), Some((il, _, _))) => {
                    ok = ia == il as u64;
                    let mut found = false;
                    for line in BUF_B[..n].split(|&c| c == b'\n') {
                        if let Some(id) = line.split(|&c| c == b' ').next().and_then(parse_dec) { if id as u64 == ib { found = true; } }
                    }
                    ok = ok && found;
                }
                _ => ok = false,
            }
        }
        exit(if ok { 0 } else { 1 });
    }
    let mut status = 0i32;
    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
    report(name, status == 0)
}


// ── fs_context mount API (lane mountapi): fsopen / fsconfig / fsmount / fspick ──
const SYS_MOVE_MOUNT_RAW: usize = 429;
const SYS_FSOPEN_RAW: usize = 430;
const SYS_FSCONFIG_RAW: usize = 431;
const SYS_FSMOUNT_RAW: usize = 432;
const SYS_FSPICK_RAW: usize = 433;
const FSC_FLAG: usize = 0; const FSC_STRING: usize = 1; const FSC_CREATE: usize = 6; const FSC_RECONF: usize = 7;
const FSX_NEG_EINVAL: isize = -22; const FSX_NEG_EPERM: isize = -1; const FSX_NEG_EROFS: isize = -30;

unsafe fn fsx_open(ty: &[u8]) -> isize { syscall2(SYS_FSOPEN_RAW, ty.as_ptr() as usize, 1) as isize }
unsafe fn fsx_flag(fd: isize, k: &[u8]) -> isize { syscall5(SYS_FSCONFIG_RAW, fd as usize, FSC_FLAG, k.as_ptr() as usize, 0, 0) as isize }
unsafe fn fsx_str(fd: isize, k: &[u8], v: &[u8]) -> isize { syscall5(SYS_FSCONFIG_RAW, fd as usize, FSC_STRING, k.as_ptr() as usize, v.as_ptr() as usize, 0) as isize }
unsafe fn fsx_cmd(fd: isize, c: usize) -> isize { syscall5(SYS_FSCONFIG_RAW, fd as usize, c, 0, 0, 0) as isize }
unsafe fn fsx_mount(fd: isize, attr: usize) -> isize { syscall3(SYS_FSMOUNT_RAW, fd as usize, 1, attr) as isize }
/// move_mount(mfd, "", AT_FDCWD, to, MOVE_MOUNT_F_EMPTY_PATH)
unsafe fn fsx_attach(mfd: isize, to: &[u8]) -> isize {
    syscall5(SYS_MOVE_MOUNT_RAW, mfd as usize, b"\0".as_ptr() as usize, AT_FDCWD as usize, to.as_ptr() as usize, 4) as isize
}
unsafe fn fsx_log(fd: isize, out: &mut [u8; 256]) -> isize {
    let r = read(fd as i32, out.as_mut_ptr(), 256) as isize;
    if r < 0 { -(get_errno() as isize) } else { r }
}
unsafe fn fsx_creat(p: &[u8]) -> isize {
    let fd = open(p.as_ptr(), O_WRONLY | O_CREAT, 0o644);
    if fd < 0 { return -(get_errno() as isize); }
    close(fd); 0
}
/// A fresh mount namespace for `body`, run in a child; its verdict is the child's exit code.
unsafe fn fsx_in_ns(name: &[u8], body: unsafe fn() -> bool) -> bool {
    let pid = fork();
    if pid < 0 { return report(name, false); }
    if pid == 0 {
        if syscall1(SYS_UNSHARE_RAW, 0x0002_0000) != 0 { exit(2); }
        exit(if body() { 0 } else { 1 });
    }
    let mut status = 0i32;
    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
    report(name, status == 0)
}

unsafe fn fsx_tmpfs_body() -> bool {
    mkdir(b"/mnt/vt_fsc\0".as_ptr(), 0o755);
    let fd = fsx_open(b"tmpfs\0");
    if fd < 0 { return false; }
    let mut ok = fsx_str(fd, b"size\0", b"1m\0") == 0 && fsx_str(fd, b"mode\0", b"755\0") == 0 && fsx_flag(fd, b"noswap\0") == 0;
    ok = ok && fsx_str(fd, b"source\0", b"fsx\0") == 0;
    // Config after CREATE is EBUSY; fsmount before CREATE is EINVAL.
    ok = ok && fsx_mount(fd, 0) == FSX_NEG_EINVAL;
    ok = ok && fsx_cmd(fd, FSC_CREATE) == 0 && fsx_str(fd, b"size\0", b"2m\0") == -16;
    let m = fsx_mount(fd, 0);
    if m < 0 { return false; }
    ok = ok && fsx_attach(m, b"/mnt/vt_fsc\0") == 0;
    ok = ok && fsx_attach(m, b"/mnt/vt_fsc\0") == FSX_NEG_EINVAL; // consumed
    ok = ok && fsx_creat(b"/mnt/vt_fsc/f\0") == 0;
    let n = slurp_b(b"/proc/self/mountinfo\0");
    ok = ok && buf_b_contains(n, b" /mnt/vt_fsc ") && buf_b_contains(n, b" - tmpfs ");
    let _ = syscall2(SYS_UMOUNT2, b"/mnt/vt_fsc\0".as_ptr() as usize, 0); // umount2
    close(m as i32); close(fd as i32);
    ok
}
unsafe fn test_fsctx_tmpfs() -> bool { fsx_in_ns(b"fsctx_tmpfs\0", fsx_tmpfs_body) }

/// A fresh tmpfs mount: create a file right after the mount and unlink it by ABSOLUTE path (TODO "tmpfs rm by
/// absolute path ENOENT"), at the mount root and one directory down; rename-by-absolute-path and a re-create of
/// the same name afterwards must also work.
unsafe fn test_tmpfs_abs_unlink() -> bool {
    let name = b"tmpfs_abs_unlink\0";
    mkdir(b"/mnt/vt_au\0".as_ptr(), 0o755);
    let mut ok = syscall5(SYS_MOUNT_RAW, b"tmpfs\0".as_ptr() as usize, b"/mnt/vt_au\0".as_ptr() as usize,
                          b"tmpfs\0".as_ptr() as usize, 0, 0) == 0;
    if !ok { return report(name, false); }
    for _round in 0..3 {
        let fd = open(b"/mnt/vt_au/x\0".as_ptr(), O_CREAT | O_WRONLY, 0o644);
        ok = ok && fd >= 0;
        if fd >= 0 { close(fd); }
        ok = ok && unlink(b"/mnt/vt_au/x\0".as_ptr()) == 0;
        ok = ok && open(b"/mnt/vt_au/x\0".as_ptr(), O_RDONLY, 0) == -1;
        ok = ok && mkdir(b"/mnt/vt_au/d\0".as_ptr(), 0o755) == 0;
        let fd = open(b"/mnt/vt_au/d/z\0".as_ptr(), O_CREAT | O_WRONLY, 0o644);
        ok = ok && fd >= 0;
        if fd >= 0 { close(fd); }
        ok = ok && rename(b"/mnt/vt_au/d/z\0".as_ptr(), b"/mnt/vt_au/d/w\0".as_ptr()) == 0;
        ok = ok && unlink(b"/mnt/vt_au/d/w\0".as_ptr()) == 0;
        ok = ok && rmdir(b"/mnt/vt_au/d\0".as_ptr()) == 0;
    }
    let _ = syscall2(SYS_UMOUNT2, b"/mnt/vt_au\0".as_ptr() as usize, 0);
    report(name, ok)
}

unsafe fn fsx_stage(n: u32, c: bool) -> bool {
    if !c { let m = [b'f', b's', b'x', b'#', b'0' + (n / 10) as u8, b'0' + (n % 10) as u8, b'\n']; write(STDOUT_FILENO, m.as_ptr(), 7); }
    c
}
unsafe fn fsx_params_body() -> bool {
    let fd = fsx_open(b"tmpfs\0");
    if fd < 0 { return false; }
    let mut ok = fsx_str(fd, b"bogus\0", b"1\0") == FSX_NEG_EINVAL;
    let mut b = [0u8; 256];
    let n = fsx_log(fd, &mut b);
    ok = ok && fsx_stage(1, n > 0 && &b[..n as usize] == b"e tmpfs: Unknown parameter 'bogus'\n");
    ok = ok && fsx_stage(2, fsx_log(fd, &mut b) == -61); // ENODATA once drained
    ok = ok && fsx_stage(3, fsx_str(fd, b"mode\0", b"9\0") == FSX_NEG_EINVAL && fsx_flag(fd, b"size\0") == FSX_NEG_EINVAL
        && fsx_str(fd, b"huge\0", b"sometimes\0") == FSX_NEG_EINVAL && fsx_flag(fd, b"nope\0") == FSX_NEG_EINVAL);
    let n = fsx_log(fd, &mut b);
    ok = ok && fsx_stage(4, n > 0 && b[0] == b'e');
    // Bad command shapes and a closed/other fd.
    ok = ok && fsx_stage(5, syscall5(SYS_FSCONFIG_RAW, fd as usize, FSC_FLAG, 0, 0, 0) as isize == FSX_NEG_EINVAL);
    ok = ok && fsx_stage(6, { let z = open(b"/dev/null\0".as_ptr(), O_RDONLY, 0); let r = syscall5(SYS_FSCONFIG_RAW, z as usize, FSC_CREATE, 0, 0, 0) as isize; close(z); r == FSX_NEG_EINVAL });
    ok = ok && fsx_stage(7, syscall2(SYS_FSOPEN_RAW, b"nosuchfs\0".as_ptr() as usize, 0) as isize == -19);
    ok = ok && fsx_stage(8, syscall2(SYS_FSOPEN_RAW, b"tmpfs\0".as_ptr() as usize, 0x80) as isize == FSX_NEG_EINVAL);
    // f2fs: a device-backed type needs a source; its table knows background_gc, not bogus.
    let f = fsx_open(b"f2fs\0");
    if f < 0 { return false; }
    ok = ok && fsx_stage(9, fsx_str(f, b"background_gc\0", b"off\0") == 0 && fsx_str(f, b"background_gc\0", b"maybe\0") == FSX_NEG_EINVAL
        && fsx_flag(f, b"bogus_opt\0") == FSX_NEG_EINVAL);
    ok = ok && fsx_stage(10, fsx_cmd(f, FSC_CREATE) == FSX_NEG_EINVAL); // no source
    let n = fsx_log(f, &mut b);
    ok = ok && fsx_stage(11, n > 0 && b[0] == b'e' && b[2] == b'f');
    close(f as i32); close(fd as i32);
    // vfat is only read without fat.rw=1: CREATE says so, and with "ro" it has nothing against it. The device is opened by the
    // attach, which this test leaves out.
    let v = fsx_open(b"vfat\0");
    if v == -19 { return ok; } // built without it
    ok = ok && fsx_stage(12, v >= 0 && fsx_str(v, b"source\0", b"/dev/none\0") == 0 && fsx_cmd(v, FSC_CREATE) == FSX_NEG_EROFS);
    let r = fsx_open(b"vfat\0");
    ok = ok && fsx_stage(13, r >= 0 && fsx_str(r, b"source\0", b"/dev/none\0") == 0 && fsx_flag(r, b"ro\0") == 0 && fsx_cmd(r, FSC_CREATE) == 0);
    close(v as i32); close(r as i32);
    ok
}
unsafe fn test_fsctx_params() -> bool { fsx_in_ns(b"fsctx_params\0", fsx_params_body) }

unsafe fn fsx_attr_body() -> bool {
    mkdir(b"/mnt/vt_fsa\0".as_ptr(), 0o755);
    let fd = fsx_open(b"tmpfs\0");
    if fd < 0 || fsx_cmd(fd, FSC_CREATE) != 0 { return false; }
    let m = fsx_mount(fd, 0x1 | 0x2 | 0x4 | 0x8); // RDONLY|NOSUID|NODEV|NOEXEC
    if m < 0 || fsx_attach(m, b"/mnt/vt_fsa\0") != 0 { return false; }
    let n = slurp_b(b"/proc/self/mountinfo\0");
    let mut ok = buf_b_contains(n, b" /mnt/vt_fsa ro,nosuid,nodev,noexec");
    ok = ok && fsx_creat(b"/mnt/vt_fsa/f\0") == FSX_NEG_EROFS;
    // Unknown attribute bits (MOUNT_ATTR_IDMAP included) are EINVAL.
    let fd2 = fsx_open(b"tmpfs\0");
    ok = ok && fsx_cmd(fd2, FSC_CREATE) == 0 && fsx_mount(fd2, 0x0010_0000) == FSX_NEG_EINVAL && fsx_mount(fd2, 0x10 | 0x20) == FSX_NEG_EINVAL;
    // ro as a context parameter has the same effect as the attribute.
    mkdir(b"/mnt/vt_fsb\0".as_ptr(), 0o755);
    let fd3 = fsx_open(b"tmpfs\0");
    ok = ok && fsx_flag(fd3, b"ro\0") == 0 && fsx_cmd(fd3, FSC_CREATE) == 0;
    let m3 = fsx_mount(fd3, 0);
    ok = ok && m3 >= 0 && fsx_attach(m3, b"/mnt/vt_fsb\0") == 0 && fsx_creat(b"/mnt/vt_fsb/f\0") == FSX_NEG_EROFS;
    let _ = syscall2(SYS_UMOUNT2, b"/mnt/vt_fsa\0".as_ptr() as usize, 0);
    let _ = syscall2(SYS_UMOUNT2, b"/mnt/vt_fsb\0".as_ptr() as usize, 0);
    ok
}
unsafe fn test_fsctx_attr() -> bool { fsx_in_ns(b"fsctx_attr\0", fsx_attr_body) }

unsafe fn fsx_reconf_body() -> bool {
    mkdir(b"/mnt/vt_fsr\0".as_ptr(), 0o755);
    let fd = fsx_open(b"tmpfs\0");
    if fd < 0 || fsx_cmd(fd, FSC_CREATE) != 0 { return false; }
    let m = fsx_mount(fd, 0);
    if m < 0 || fsx_attach(m, b"/mnt/vt_fsr\0") != 0 { return false; }
    let mut ok = fsx_creat(b"/mnt/vt_fsr/a\0") == 0;
    let p = syscall3(SYS_FSPICK_RAW, AT_FDCWD as usize, b"/mnt/vt_fsr\0".as_ptr() as usize, 1) as isize;
    if p < 0 { return false; }
    ok = ok && fsx_cmd(p, FSC_CREATE) == -16; // EBUSY: not an fsopen context
    ok = ok && fsx_flag(p, b"ro\0") == 0 && fsx_str(p, b"bogus\0", b"1\0") == FSX_NEG_EINVAL && fsx_cmd(p, FSC_RECONF) == 0;
    ok = ok && fsx_creat(b"/mnt/vt_fsr/b\0") == FSX_NEG_EROFS;
    ok = ok && fsx_flag(p, b"rw\0") == 0 && fsx_cmd(p, FSC_RECONF) == 0;
    ok = ok && fsx_creat(b"/mnt/vt_fsr/b\0") == 0;
    // fspick of a non-mount point is EINVAL; bad flags too.
    ok = ok && syscall3(SYS_FSPICK_RAW, AT_FDCWD as usize, b"/mnt\0".as_ptr() as usize, 1) as isize == FSX_NEG_EINVAL;
    ok = ok && syscall3(SYS_FSPICK_RAW, AT_FDCWD as usize, b"/mnt/vt_fsr\0".as_ptr() as usize, 0x80) as isize == FSX_NEG_EINVAL;
    let _ = syscall2(SYS_UMOUNT2, b"/mnt/vt_fsr\0".as_ptr() as usize, 0);
    ok
}
unsafe fn test_fsctx_reconfigure() -> bool { fsx_in_ns(b"fsctx_reconfigure\0", fsx_reconf_body) }

/// An unprivileged caller cannot fsopen at all; in its own user+mount namespace it may use a
/// FS_USERNS_MOUNT type (tmpfs) but CMD_CREATE of a device-backed type (f2fs) is EPERM.
unsafe fn test_fsctx_perm() -> bool {
    let name = b"fsctx_perm\0";
    let pid = fork();
    if pid < 0 { return report(name, false); }
    if pid == 0 {
        if setuid(65534) != 0 { exit(2); }
        if fsx_open(b"tmpfs\0") != FSX_NEG_EPERM { exit(3); }
        if syscall1(SYS_UNSHARE_RAW, 0x1002_0000) != 0 { exit(4); } // NEWUSER | NEWNS
        let f = fsx_open(b"f2fs\0");
        if f < 0 || fsx_str(f, b"source\0", b"/dev/vda\0") != 0 || fsx_cmd(f, FSC_CREATE) != FSX_NEG_EPERM { exit(5); }
        let t = fsx_open(b"tmpfs\0");
        if t < 0 || fsx_cmd(t, FSC_CREATE) != 0 { exit(6); }
        // It shows an IPC namespace: refused with this step, not later, until the caller has one of its own.
        let q = fsx_open(b"mqueue\0");
        if q < 0 || fsx_cmd(q, FSC_CREATE) != FSX_NEG_EPERM { exit(7); }
        if syscall1(SYS_UNSHARE_RAW, 0x0800_0000) as isize != 0 { exit(8); } // CLONE_NEWIPC
        let q = fsx_open(b"mqueue\0");
        if q < 0 || fsx_cmd(q, FSC_CREATE) != 0 { exit(9); }
        exit(0);
    }
    let mut status = 0i32;
    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
    report(name, status == 0)
}

/// ns 0 (the initial mount namespace): the same path mounts and reconfigures too.
unsafe fn test_fsctx_ns0() -> bool {
    let name = b"fsctx_ns0\0";
    mkdir(b"/mnt/vt_fs0\0".as_ptr(), 0o755);
    let fd = fsx_open(b"tmpfs\0");
    if fd < 0 || fsx_str(fd, b"size\0", b"1m\0") != 0 || fsx_cmd(fd, FSC_CREATE) != 0 { return report(name, false); }
    let m = fsx_mount(fd, 0);
    if m < 0 || fsx_attach(m, b"/mnt/vt_fs0\0") != 0 { return report(name, false); }
    let mut ok = fsx_creat(b"/mnt/vt_fs0/a\0") == 0;
    let p = syscall3(SYS_FSPICK_RAW, AT_FDCWD as usize, b"/mnt/vt_fs0\0".as_ptr() as usize, 1) as isize;
    ok = ok && p >= 0 && fsx_flag(p, b"ro\0") == 0 && fsx_cmd(p, FSC_RECONF) == 0 && fsx_creat(b"/mnt/vt_fs0/b\0") == FSX_NEG_EROFS;
    ok = ok && fsx_flag(p, b"rw\0") == 0 && fsx_cmd(p, FSC_RECONF) == 0 && fsx_creat(b"/mnt/vt_fs0/b\0") == 0;
    let _ = syscall2(SYS_UMOUNT2, b"/mnt/vt_fs0\0".as_ptr() as usize, 0);
    report(name, ok)
}

// ── mount API hardening (lane mountapi2) ──
#[cfg(target_arch = "aarch64")] const SYS_READLINKAT_RAW: usize = 78;
#[cfg(target_arch = "x86_64")]  const SYS_READLINKAT_RAW: usize = 267;
const FSX_KSTAGE_BASE: usize = 0xffff_f000_0000_0000;
unsafe fn fsx_probe_kptr(p: usize) -> bool {
    let mut b = [0u8; 64];
    let r = syscall4(SYS_READLINKAT_RAW, AT_FDCWD as usize, p, b.as_mut_ptr() as usize, 64) as isize;
    open(p as *const u8, O_RDONLY, 0) == -1 && get_errno() == 14 && r == -14
}
/// The old staging heuristic (pointers at or above 0xffff_f000_0000_0000 resolved from a
/// global table) is gone: those are always EFAULT, even while another process is mid-move_mount.
unsafe fn fsx_kstage_body() -> bool {
    mkdir(b"/mnt/vt_fsk\0".as_ptr(), 0o755);
    let pid = fork();
    if pid < 0 { return false; }
    if pid == 0 {
        for _ in 0..150 {
            let fd = fsx_open(b"tmpfs\0");
            if fd < 0 || fsx_cmd(fd, FSC_CREATE) != 0 { exit(2); }
            let m = fsx_mount(fd, 0);
            if m < 0 || fsx_attach(m, b"/mnt/vt_fsk\0") != 0 { exit(3); }
            let _ = syscall2(SYS_UMOUNT2, b"/mnt/vt_fsk\0".as_ptr() as usize, 0);
            close(m as i32); close(fd as i32);
        }
        exit(0);
    }
    let mut ok = true;
    for n in 1..400usize { ok = ok && fsx_probe_kptr(FSX_KSTAGE_BASE + (n << 12)); }
    ok = ok && fsx_probe_kptr(0xffff_f000_0000_1000);
    let mut status = 0i32;
    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
    ok && status == 0
}
unsafe fn test_fsctx_kstage_gone() -> bool { fsx_in_ns(b"fsctx_kstage_gone\0", fsx_kstage_body) }

/// `sb_count=N` of /proc/mntselftest (live superblock registry entries), or -1.
unsafe fn fsx_sb_count() -> isize {
    let fd = open(b"/proc/mntselftest\0".as_ptr(), O_RDONLY, 0);
    if fd < 0 { return -1; }
    static mut BUF: [u8; 65536] = [0u8; 65536];
    let buf = &mut *core::ptr::addr_of_mut!(BUF);
    let n = read(fd, buf.as_mut_ptr(), 65536);
    close(fd);
    if n <= 0 { return -1; }
    let b = &buf[..n as usize];
    let key = b"sb_count=";
    let mut i = 0;
    while i + key.len() < b.len() {
        if &b[i..i + key.len()] == key {
            let mut v = 0isize; let mut j = i + key.len();
            while j < b.len() && b[j].is_ascii_digit() { v = v * 10 + (b[j] - b'0') as isize; j += 1; }
            return v;
        }
        i += 1;
    }
    -1
}
/// 200 fsmount'd tmpfs instances live at once (distinct mount points): each works on its own, they do
/// not share state, and unmounting them all frees the superblocks.
unsafe fn fsx_many_body() -> bool {
    const N: usize = 200;
    mkdir(b"/mnt/vt_fsm\0".as_ptr(), 0o755);
    let base = fsx_sb_count();
    if base < 0 { return false; }
    let path = |n: usize, tail: &[u8], out: &mut [u8; 48]| -> usize {
        // Instance 0 is mounted on /mnt/vt_fsm itself; the others on directories made inside it (the
        // pool /mnt has only 128 inodes, a memfs does not).
        let h: &[u8] = if n == 0 { b"/mnt/vt_fsm" } else { b"/mnt/vt_fsm/d" };
        out[..h.len()].copy_from_slice(h);
        let mut l = h.len();
        if n != 0 { out[l] = b'0' + (n / 100) as u8; out[l + 1] = b'0' + (n / 10 % 10) as u8; out[l + 2] = b'0' + (n % 10) as u8; l += 3; }
        out[l..l + tail.len()].copy_from_slice(tail); l += tail.len();
        out[l] = 0; l
    };
    let mut p = [0u8; 48];
    let mut ok = true;
    for n in 0..N {
        if n != 0 { path(n, b"", &mut p); mkdir(p.as_ptr(), 0o755); }
        let fd = fsx_open(b"tmpfs\0");
        if fd < 0 || fsx_cmd(fd, FSC_CREATE) != 0 { return false; }
        let m = fsx_mount(fd, 0);
        path(n, b"", &mut p);
        if m < 0 || fsx_attach(m, &p) != 0 { return false; }
        close(m as i32); close(fd as i32);
        // A file named after the instance, written and read back.
        path(n, b"/f", &mut p);
        let f = open(p.as_ptr(), O_WRONLY | O_CREAT, 0o644);
        if f < 0 { return false; }
        let v = [n as u8; 64];
        ok = ok && write(f, v.as_ptr(), 64) == 64;
        close(f);
    }
    if fsx_sb_count() < base + N as isize { ok = false; }
    for n in 0..N {
        path(n, b"/f", &mut p);
        let f = open(p.as_ptr(), O_RDONLY, 0);
        if f < 0 { ok = false; continue; }
        let mut v = [0u8; 64];
        ok = ok && read(f, v.as_mut_ptr(), 64) == 64 && v.iter().all(|&x| x == n as u8);
        close(f);
        // Nothing of another instance is visible here.
        path((n + 1) % N, b"/g", &mut p);
        ok = ok && open(p.as_ptr(), O_RDONLY, 0) == -1;
    }
    for n in (0..N).rev() { path(n, b"", &mut p); let _ = syscall2(SYS_UMOUNT2, p.as_ptr() as usize, 0); }
    // Every instance is gone: no file, an empty mount point, superblocks released.
    for n in 0..N {
        path(n, b"/f", &mut p);
        if open(p.as_ptr(), O_RDONLY, 0) != -1 { ok = false; }
    }
    ok && fsx_sb_count() <= base
}
unsafe fn test_fsctx_many_live() -> bool { fsx_in_ns(b"fsctx_many_live\0", fsx_many_body) }

/// The context log is a ring of at most 8 messages.
unsafe fn test_fsctx_log_ring() -> bool {
    let fd = fsx_open(b"tmpfs\0");
    if fd < 0 { return report(b"fsctx_log_ring\0", false); }
    let mut ok = true;
    for _ in 0..1000 { ok = ok && fsx_str(fd, b"bogus\0", b"1\0") == FSX_NEG_EINVAL; }
    let mut b = [0u8; 256];
    let mut n = 0;
    while fsx_log(fd, &mut b) > 0 && n < 2000 { n += 1; }
    close(fd as i32);
    report(b"fsctx_log_ring\0", ok && n >= 1 && n <= 8)
}

/// A comma in a string value would re-serialise into an extra option: EINVAL.
unsafe fn test_fsctx_comma() -> bool {
    let fd = fsx_open(b"tmpfs\0");
    if fd < 0 { return report(b"fsctx_comma\0", false); }
    let ok = fsx_str(fd, b"size\0", b"1m,mode=777\0") == FSX_NEG_EINVAL
        && fsx_str(fd, b"size\0", b"1m\0") == 0;
    close(fd as i32);
    report(b"fsctx_comma\0", ok)
}

/// move_mount of an fsmount fd from inside a chroot lands in the chroot (no prefix doubling).
unsafe fn fsx_chroot_body() -> bool {
    mkdir(b"/mnt/vt_fsch\0".as_ptr(), 0o755);
    mkdir(b"/mnt/vt_fsch/inner\0".as_ptr(), 0o755);
    let pid = fork();
    if pid < 0 { return false; }
    if pid == 0 {
        if raw_chroot(b"/mnt/vt_fsch\0".as_ptr()) != 0 { exit(2); }
        let fd = fsx_open(b"tmpfs\0");
        if fd < 0 || fsx_cmd(fd, FSC_CREATE) != 0 { exit(3); }
        let m = fsx_mount(fd, 0);
        if m < 0 || fsx_attach(m, b"/inner\0") != 0 { exit(4); }
        exit(0);
    }
    let mut status = 0i32;
    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
    let n = slurp_b(b"/proc/self/mountinfo\0");
    let ok = status == 0 && buf_b_contains(n, b" /mnt/vt_fsch/inner ") && !buf_b_contains(n, b"/mnt/vt_fsch/mnt/vt_fsch");
    let _ = syscall2(SYS_UMOUNT2, b"/mnt/vt_fsch/inner\0".as_ptr() as usize, 0);
    ok
}
unsafe fn test_fsctx_chroot_target() -> bool { fsx_in_ns(b"fsctx_chroot_target\0", fsx_chroot_body) }

/// Two processes move_mount the same fsmount fd: exactly one mount happens.
unsafe fn fsx_double_body() -> bool {
    mkdir(b"/mnt/vt_fsd\0".as_ptr(), 0o755);
    let fd = fsx_open(b"tmpfs\0");
    if fd < 0 || fsx_cmd(fd, FSC_CREATE) != 0 { return false; }
    let m = fsx_mount(fd, 0);
    if m < 0 { return false; }
    let mut pids = [0i32; 2];
    for i in 0..2 {
        let pid = fork();
        if pid < 0 { return false; }
        if pid == 0 { exit(if fsx_attach(m, b"/mnt/vt_fsd\0") == 0 { 0 } else { 1 }); }
        pids[i] = pid;
    }
    let mut okc = 0;
    for i in 0..2 {
        let mut status = 0i32;
        wait4(pids[i], &mut status as *mut i32, 0, core::ptr::null_mut());
        if status == 0 { okc += 1; }
    }
    let _ = syscall2(SYS_UMOUNT2, b"/mnt/vt_fsd\0".as_ptr() as usize, 0);
    okc == 1
}
unsafe fn test_fsctx_double_attach() -> bool { fsx_in_ns(b"fsctx_double_attach\0", fsx_double_body) }

/// FSCONFIG_SET_FD takes the file at fsconfig time and keeps its open alive: closing the
/// number, reusing it for /dev/null, and opening /dev/fuse again (the freed open identity
/// must not be handed to the new open) changes nothing. Both contexts mount their own connection.
unsafe fn fsx_fuse_ctx(fdnum: i32) -> isize {
    let fd = fsx_open(b"fuse\0");
    if fd < 0 { return -1; }
    if fsx_str(fd, b"source\0", b"vt\0") != 0 { return -1; }
    // (Without these three a FUSE mount is EINVAL.)
    for (k, v) in [(&b"rootmode\0"[..], &b"40000\0"[..]), (b"user_id\0", b"0\0"), (b"group_id\0", b"0\0")] {
        if fsx_str(fd, k, v) != 0 { return -1; }
    }
    if syscall5(SYS_FSCONFIG_RAW, fd as usize, 5, b"fd\0".as_ptr() as usize, 0, fdnum as usize) as isize != 0 { return -1; }
    if fsx_cmd(fd, FSC_CREATE) != 0 { return -1; }
    fd
}
unsafe fn test_fsctx_fd_pinned() -> bool {
    let name = b"fsctx_fd_pinned\0";
    mkdir(b"/mnt/vt_fsp\0".as_ptr(), 0o755);
    mkdir(b"/mnt/vt_fsq\0".as_ptr(), 0o755);
    let a = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    if a < 0 { return report(name, false); }
    let c1 = fsx_fuse_ctx(a);
    close(a);
    let z = open(b"/dev/null\0".as_ptr(), O_RDWR, 0);
    let b = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    if c1 < 0 || b < 0 { return report(name, false); }
    let c2 = fsx_fuse_ctx(b);
    let mut ok = c2 >= 0 && z == a;
    let m1 = fsx_mount(c1, 0);
    let m2 = if c2 >= 0 { fsx_mount(c2, 0) } else { -1 };
    let r1 = if m1 >= 0 { fsx_attach(m1, b"/mnt/vt_fsp\0") } else { -1 };
    let r2 = if m2 >= 0 { fsx_attach(m2, b"/mnt/vt_fsq\0") } else { -1 };
    ok = ok && r1 == 0 && r2 == 0;
    let _ = syscall2(SYS_UMOUNT2, b"/mnt/vt_fsp\0".as_ptr() as usize, 0);
    let _ = syscall2(SYS_UMOUNT2, b"/mnt/vt_fsq\0".as_ptr() as usize, 0);
    report(name, ok)
}

/// The tmpfs roots are in the mount table, so `df /tmp` finds tmpfs instead
/// of matching "/" (it showed the root f2fs volume).
unsafe fn test_mount_table_tmpfs() -> bool {
    let name = b"mount_table_tmpfs\0";
    let n = slurp_b(b"/proc/self/mountinfo\0");
    let mut ok = buf_b_contains(n, b" / /tmp rw,nosuid,relatime - tmpfs tmpfs rw\n");
    ok = ok && buf_b_contains(n, b" / /dev/shm rw,nosuid,relatime - tmpfs tmpfs rw\n");
    // In a mount tree the line has the times option as well: show_vfsmnt() prints show_mnt_opts() (Linux fs/proc_namespace.c).
    let line = |n: usize, plain: &[u8], tree: &[u8]| buf_b_contains(n, plain) || buf_b_contains(n, tree);
    let n = slurp_b(b"/proc/mounts\0");
    ok = ok && line(n, b"tmpfs /tmp tmpfs rw,nosuid 0 0\n", b"tmpfs /tmp tmpfs rw,nosuid,relatime 0 0\n");
    ok = ok && line(n, b"tmpfs /run/user tmpfs rw,nosuid 0 0\n", b"tmpfs /run/user tmpfs rw,nosuid,relatime 0 0\n");
    let n = slurp_b(b"/etc/mtab\0");
    ok = ok && line(n, b"tmpfs /tmp tmpfs rw,nosuid 0 0\n", b"tmpfs /tmp tmpfs rw,nosuid,relatime 0 0\n");
    report(name, ok)
}

// ── range operations (lane fsrange) ────────────────────────────────────────────

#[cfg(target_arch = "aarch64")] const SYS_COPY_FILE_RANGE: usize = 285;
#[cfg(target_arch = "x86_64")]  const SYS_COPY_FILE_RANGE: usize = 326;
#[cfg(target_arch = "aarch64")] const SYS_IOCTL_X: usize = 29;
#[cfg(target_arch = "x86_64")]  const SYS_IOCTL_X: usize = 16;
const FALLOC_FL_COLLAPSE_RANGE: usize = 0x08;
const FS_IOC_SETFLAGS: usize = 0x4008_6602;
const FS_IOC_GETFLAGS: usize = 0x8008_6601;
const FICLONE: usize = 0x4004_9409;
const FICLONERANGE: usize = 0x4020_940d;
const FIDEDUPERANGE: usize = 0xc018_9436;
const FS_IMMUTABLE_FL: u32 = 0x10;
const FS_APPEND_FL: u32 = 0x20;
const F2D: &[u8] = b"/home/.vfstest/vt_range_a\0";
const F2D_B: &[u8] = b"/home/.vfstest/vt_range_b\0";
const TMP_A: &[u8] = b"/tmp/vt_range_a\0";
const TMP_B: &[u8] = b"/tmp/vt_range_b\0";

unsafe fn raw_cfr(fi: i32, oi: *mut i64, fo: i32, oo: *mut i64, len: usize, flags: usize) -> isize {
    xret(syscall6(SYS_COPY_FILE_RANGE, fi as usize, oi as usize, fo as usize, oo as usize, len, flags))
}
unsafe fn raw_ioctl_x(fd: i32, cmd: usize, arg: usize) -> isize {
    xret(syscall3(SYS_IOCTL_X, fd as usize, cmd, arg))
}
unsafe fn set_iflags(fd: i32, fl: u32) -> bool {
    let v = fl as u64;
    raw_ioctl_x(fd, FS_IOC_SETFLAGS, &v as *const u64 as usize) == 0
}
/// Does `[off, off+n)` of `fd` read as `want(i)` for byte offset i?
unsafe fn check_range(fd: i32, off: usize, n: usize, want: &dyn Fn(usize) -> u8) -> bool {
    let mut at = 0;
    while at < n {
        let c = (n - at).min(65536);
        let r = leandros_libc::syscall::syscall4(SYS_PREAD64_X, fd as usize, (&raw mut BUF_B).cast::<u8>() as usize, c, off + at);
        if r != c as isize { return false; }
        for i in 0..c { if BUF_B[i] != want(off + at + i) { return false; } }
        at += c;
    }
    true
}
#[cfg(target_arch = "aarch64")] const SYS_PREAD64_X: usize = 67;
#[cfg(target_arch = "x86_64")]  const SYS_PREAD64_X: usize = 17;

unsafe fn fresh(path: &[u8]) -> i32 { open(path.as_ptr(), O_CREAT | O_RDWR | O_TRUNC, 0o644) }

/// KEEP_SIZE reserves real blocks without moving EOF; mode 0 moves EOF; reserved space reads zeros.
unsafe fn test_falloc_keep_size() -> bool {
    let name = b"falloc_keep_size\0";
    let fd = fresh(F2D);
    if fd < 0 { return report(name, false); }
    let mut ok = fill_pat(fd, 0, 8192, 4096);
    let b0 = raw_fsize(fd).map(|s| s.1).unwrap_or(0);
    ok = ok && raw_fallocate(fd, FALLOC_FL_KEEP_SIZE, 8192, 5 * 4096) == 0;
    let (sz, b1) = raw_fsize(fd).unwrap_or((0, 0));
    ok = ok && sz == 8192 && b1 >= b0 + 5 * 8;
    ok = ok && check_range(fd, 8192, 5 * 4096, &|_| 0) == false; // past EOF: pread returns 0, not data
    // Growing mode 0 over the reservation exposes zeros, nothing stale.
    ok = ok && raw_fallocate(fd, 0, 0, 12288) == 0;
    ok = ok && raw_fsize(fd).map(|s| s.0) == Some(12288);
    ok = ok && check_range(fd, 0, 8192, &|i| pat(i)) && check_range(fd, 8192, 4096, &|_| 0);
    // Shrinking frees the reservation again.
    ok = ok && raw_ftruncate(fd, 4096) == 0;
    ok = ok && raw_fsize(fd).map(|s| s.1).unwrap_or(99) <= b0;
    close(fd);
    unlink(F2D.as_ptr());
    report(name, ok)
}

/// PUNCH_HOLE|KEEP_SIZE: whole blocks freed, edge bytes zeroed, size kept, the page cache follows.
unsafe fn test_falloc_punch() -> bool {
    let name = b"falloc_punch\0";
    let fd = fresh(F2D);
    if fd < 0 { return report(name, false); }
    let mut ok = fill_pat(fd, 0, 6 * 4096, 4096);
    // Warm the page cache so the punch has cached pages to drop.
    ok = ok && check_range(fd, 0, 6 * 4096, &|i| pat(i));
    let b0 = raw_fsize(fd).map(|s| s.1).unwrap_or(0);
    let (po, pl) = (4096 + 100, 3 * 4096 + 200); // blocks 2,3 whole; 1 and 4 partial
    ok = ok && raw_fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, po, pl) == 0;
    let (sz, b1) = raw_fsize(fd).unwrap_or((0, 0));
    ok = ok && sz == 6 * 4096 && b1 + 2 * 8 <= b0;
    ok = ok && check_range(fd, 0, 6 * 4096, &|i| if i >= po && i < po + pl { 0 } else { pat(i) });
    // Punching past EOF is a no-op that succeeds; the size is kept.
    ok = ok && raw_fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 10 * 4096, 4096) == 0;
    ok = ok && raw_fsize(fd).map(|s| s.0) == Some(6 * 4096);
    // Rewriting a punched block works.
    ok = ok && raw_pwrite(fd, (&raw const BUF_A).cast::<u8>(), 16, 2 * 4096) == 16;
    // The same through tmpfs.
    close(fd);
    unlink(F2D.as_ptr());
    report(name, ok)
}

/// ZERO_RANGE: zeros the range; without KEEP_SIZE EOF moves to its end.
unsafe fn test_falloc_zero() -> bool {
    let name = b"falloc_zero\0";
    let fd = fresh(F2D);
    if fd < 0 { return report(name, false); }
    let mut ok = fill_pat(fd, 0, 4 * 4096, 4096);
    ok = ok && check_range(fd, 0, 4 * 4096, &|i| pat(i));
    ok = ok && raw_fallocate(fd, FALLOC_FL_ZERO_RANGE | FALLOC_FL_KEEP_SIZE, 100, 4096 + 50) == 0;
    ok = ok && raw_fsize(fd).map(|s| s.0) == Some(4 * 4096);
    ok = ok && check_range(fd, 0, 4 * 4096, &|i| if i >= 100 && i < 100 + 4096 + 50 { 0 } else { pat(i) });
    // Past EOF, no KEEP_SIZE: EOF moves, the range reads zeros.
    ok = ok && raw_fallocate(fd, FALLOC_FL_ZERO_RANGE, 3 * 4096, 3 * 4096) == 0;
    ok = ok && raw_fsize(fd).map(|s| s.0) == Some(6 * 4096);
    ok = ok && check_range(fd, 3 * 4096, 3 * 4096, &|_| 0);
    // Past EOF with KEEP_SIZE: unchanged.
    ok = ok && raw_fallocate(fd, FALLOC_FL_ZERO_RANGE | FALLOC_FL_KEEP_SIZE, 10 * 4096, 4096) == 0;
    ok = ok && raw_fsize(fd).map(|s| s.0) == Some(6 * 4096);
    close(fd);
    unlink(F2D.as_ptr());
    // tmpfs has no ZERO_RANGE.
    let t = fresh(TMP_A);
    ok = ok && t >= 0 && raw_fallocate(t, FALLOC_FL_ZERO_RANGE, 0, 4096) == -1 && get_errno() == EOPNOTSUPP;
    close(t);
    unlink(TMP_A.as_ptr());
    report(name, ok)
}

unsafe fn bad_mode_on(path: &[u8]) -> bool {
    let fd = fresh(path);
    if fd < 0 { return false; }
    let mut ok = true;
    ok = ok && raw_fallocate(fd, 0x80, 0, 4096) == -1 && get_errno() == EOPNOTSUPP;
    ok = ok && raw_fallocate(fd, 0x04, 0, 4096) == -1 && get_errno() == EOPNOTSUPP; // NO_HIDE_STALE
    ok = ok && raw_fallocate(fd, FALLOC_FL_PUNCH_HOLE, 0, 4096) == -1 && get_errno() == EOPNOTSUPP;
    ok = ok && raw_fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_ZERO_RANGE | FALLOC_FL_KEEP_SIZE, 0, 4096) == -1
            && get_errno() == EOPNOTSUPP;
    ok = ok && raw_fallocate(fd, FALLOC_FL_COLLAPSE_RANGE | FALLOC_FL_KEEP_SIZE, 0, 4096) == -1 && get_errno() == EINVAL;
    ok = ok && raw_fallocate(fd, 0, 0, 0) == -1 && get_errno() == EINVAL;
    ok = ok && raw_fallocate(fd, 0, usize::MAX, 4096) == -1 && get_errno() == EINVAL; // negative offset
    ok = ok && raw_fallocate(fd, 0, (i64::MAX as usize) - 5, 10) == -1 && get_errno() == EFBIG;
    close(fd);
    unlink(path.as_ptr());
    ok
}
unsafe fn test_falloc_bad_mode() -> bool {
    let name = b"falloc_bad_mode\0";
    let ok = bad_mode_on(TMP_A) && bad_mode_on(F2D);
    report(name, ok)
}

unsafe fn test_falloc_ro() -> bool {
    let name = b"falloc_ro\0";
    let mut ok = true;
    for path in [TMP_A, F2D] {
        let fd = fresh(path);
        ok = ok && fd >= 0 && write(fd, b"x".as_ptr(), 1) == 1;
        close(fd);
        let ro = open(path.as_ptr(), O_RDONLY, 0);
        ok = ok && ro >= 0 && raw_fallocate(ro, 0, 0, 4096) == -1 && get_errno() == EBADF;
        ok = ok && raw_fallocate(ro, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 0, 4096) == -1 && get_errno() == EBADF;
        close(ro);
        unlink(path.as_ptr());
    }
    report(name, ok)
}

/// chattr +a: only a pure extension (mode 0 / KEEP_SIZE); +i: nothing. f2fs keeps the bits.
unsafe fn test_falloc_append_only() -> bool {
    let name = b"falloc_append_only\0";
    let fd = fresh(F2D);
    if fd < 0 { return report(name, false); }
    let mut ok = fill_pat(fd, 0, 8192, 4096);
    ok = ok && set_iflags(fd, FS_APPEND_FL);
    let mut got = 0u64;
    ok = ok && raw_ioctl_x(fd, FS_IOC_GETFLAGS, &mut got as *mut u64 as usize) == 0 && (got as u32 & 0x30) == FS_APPEND_FL;
    ok = ok && raw_fallocate(fd, FALLOC_FL_KEEP_SIZE, 8192, 4096) == 0;
    ok = ok && raw_fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 0, 4096) == -1 && get_errno() == EPERM;
    ok = ok && raw_fallocate(fd, FALLOC_FL_ZERO_RANGE, 0, 4096) == -1 && get_errno() == EPERM;
    ok = ok && set_iflags(fd, FS_IMMUTABLE_FL);
    ok = ok && raw_fallocate(fd, FALLOC_FL_KEEP_SIZE, 8192, 4096) == -1 && get_errno() == EPERM;
    ok = ok && raw_fallocate(fd, 0, 0, 4096) == -1 && get_errno() == EPERM;
    ok = ok && set_iflags(fd, 0);
    ok = ok && raw_fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 0, 4096) == 0;
    close(fd);
    unlink(F2D.as_ptr());
    report(name, ok)
}

/// A sparse source (holes, then data, then a hole to EOF) copied on one volume and on tmpfs.
unsafe fn cfr_sparse_on(a: &[u8], b: &[u8]) -> bool {
    let (src, dst) = (fresh(a), fresh(b));
    if src < 0 || dst < 0 { return false; }
    let total = 3 << 20;
    let mut ok = raw_ftruncate(src, total) == 0;
    ok = ok && raw_pwrite(src, b"HEAD".as_ptr(), 4, 0) == 4;
    ok = ok && raw_pwrite(src, b"MIDDLE".as_ptr(), 6, 1 << 20) == 6;
    let mut oi: i64 = 0;
    let mut oo: i64 = 0;
    // The copy is capped by what the source holds; len beyond EOF returns the clamp.
    let mut done = 0usize;
    while ok && done < total {
        let n = raw_cfr(src, &mut oi, dst, &mut oo, total - done, 0);
        if n <= 0 { ok = false; break; }
        done += n as usize;
    }
    ok = ok && done == total && oi == total as i64 && oo == total as i64;
    ok = ok && raw_fsize(dst).map(|s| s.0) == Some(total as u64);
    ok = ok && check_range(dst, 0, 4, &|i| b"HEAD"[i]);
    ok = ok && check_range(dst, 4, 4096, &|_| 0);
    ok = ok && check_range(dst, 1 << 20, 6, &|i| b"MIDDLE"[i - (1 << 20)]);
    ok = ok && check_range(dst, (1 << 20) + 6, 100_000, &|_| 0);
    ok = ok && check_range(dst, total - 4096, 4096, &|_| 0);
    // At EOF the copy moves nothing; the source offset pointer is untouched.
    let mut at_eof: i64 = total as i64;
    ok = ok && raw_cfr(src, &mut at_eof, dst, &mut oo, 4096, 0) == 0 && at_eof == total as i64;
    close(src); close(dst);
    unlink(a.as_ptr()); unlink(b.as_ptr());
    ok
}
unsafe fn test_cfr_sparse() -> bool {
    let name = b"cfr_sparse\0";
    let ok = cfr_sparse_on(F2D, F2D_B) && cfr_sparse_on(TMP_A, TMP_B);
    report(name, ok)
}

/// Copies across mounts (tmpfs <-> f2fs) work, on the descriptors' own positions too.
unsafe fn test_cfr_cross_mount() -> bool {
    let name = b"cfr_cross_mount\0";
    let (t, f) = (fresh(TMP_A), fresh(F2D));
    if t < 0 || f < 0 { return report(name, false); }
    let n = 150_000;
    let mut ok = fill_pat(t, 0, n, 5000);
    // tmpfs -> f2fs with offsets
    let (mut oi, mut oo) = (1000i64, 3000i64);
    ok = ok && raw_cfr(t, &mut oi, f, &mut oo, 100_000, 0) == 100_000 && oi == 101_000 && oo == 103_000;
    ok = ok && check_range(f, 3000, 100_000, &|i| pat(i - 3000 + 1000));
    // f2fs -> tmpfs with the descriptors' positions (NULL offsets) advancing
    let t2 = fresh(TMP_B);
    ok = ok && t2 >= 0 && lseek(f, 3000, 0) == 3000;
    ok = ok && raw_cfr(f, core::ptr::null_mut(), t2, core::ptr::null_mut(), 60_000, 0) == 60_000;
    ok = ok && lseek(f, 0, 1) == 63_000 && lseek(t2, 0, 1) == 60_000;
    ok = ok && check_range(t2, 0, 60_000, &|i| pat(i + 1000));
    close(t); close(f); close(t2);
    unlink(TMP_A.as_ptr()); unlink(F2D.as_ptr()); unlink(TMP_B.as_ptr());
    report(name, ok)
}

unsafe fn test_cfr_overlap_einval() -> bool {
    let name = b"cfr_overlap_einval\0";
    let mut ok = true;
    for (a, b) in [(F2D, F2D_B), (TMP_A, TMP_B)] {
        let f = fresh(a);
        let g = fresh(b);
        ok = ok && f >= 0 && g >= 0 && fill_pat(f, 0, 20_000, 4096);
        let (mut oi, mut oo) = (0i64, 100i64);
        ok = ok && raw_cfr(f, &mut oi, f, &mut oo, 5000, 0) == -1 && get_errno() == EINVAL;
        let (mut oi, mut oo) = (100i64, 0i64);
        ok = ok && raw_cfr(f, &mut oi, f, &mut oo, 5000, 0) == -1 && get_errno() == EINVAL;
        // adjacent, not overlapping
        let (mut oi, mut oo) = (0i64, 5000i64);
        ok = ok && raw_cfr(f, &mut oi, f, &mut oo, 5000, 0) == 5000;
        ok = ok && check_range(f, 5000, 5000, &|i| pat(i - 5000));
        // flags must be 0
        let (mut oi, mut oo) = (0i64, 0i64);
        ok = ok && raw_cfr(f, &mut oi, g, &mut oo, 10, 1) == -1 && get_errno() == EINVAL;
        // negative offset
        let (mut oi, mut oo) = (-1i64, 0i64);
        ok = ok && raw_cfr(f, &mut oi, g, &mut oo, 10, 0) == -1 && get_errno() == EINVAL;
        // overflowing destination offset
        let (mut oi, mut oo) = (0i64, i64::MAX - 5);
        ok = ok && raw_cfr(f, &mut oi, g, &mut oo, 10, 0) == -1 && get_errno() == EFBIG;
        // read-only destination
        let ro = open(b.as_ptr(), O_RDONLY, 0);
        let (mut oi, mut oo) = (0i64, 0i64);
        ok = ok && ro >= 0 && raw_cfr(f, &mut oi, ro, &mut oo, 10, 0) == -1 && get_errno() == EBADF;
        close(ro); close(f); close(g);
        unlink(a.as_ptr()); unlink(b.as_ptr());
    }
    report(name, ok)
}

/// No filesystem here clones: same superblock is EOPNOTSUPP, across superblocks EXDEV.
unsafe fn test_ficlone_eopnotsupp() -> bool {
    let name = b"ficlone_eopnotsupp\0";
    let (f1, f2, t1, t2) = (fresh(F2D), fresh(F2D_B), fresh(TMP_A), fresh(TMP_B));
    let mut ok = f1 >= 0 && f2 >= 0 && t1 >= 0 && t2 >= 0;
    ok = ok && raw_ioctl_x(f2, FICLONE, f1 as usize) == -1 && get_errno() == EOPNOTSUPP;
    ok = ok && raw_ioctl_x(t2, FICLONE, t1 as usize) == -1 && get_errno() == EOPNOTSUPP;
    ok = ok && raw_ioctl_x(f2, FICLONE, t1 as usize) == -1 && get_errno() == EXDEV;
    ok = ok && raw_ioctl_x(t2, FICLONE, f1 as usize) == -1 && get_errno() == EXDEV;
    ok = ok && raw_ioctl_x(f2, FICLONE, 999) == -1 && get_errno() == EBADF;
    let rng: [u64; 4] = [f1 as u64, 0, 4096, 0];
    ok = ok && raw_ioctl_x(f2, FICLONERANGE, rng.as_ptr() as usize) == -1 && get_errno() == EOPNOTSUPP;
    let rng: [u64; 4] = [t1 as u64, 0, 4096, 0];
    ok = ok && raw_ioctl_x(f2, FICLONERANGE, rng.as_ptr() as usize) == -1 && get_errno() == EXDEV;
    // struct file_dedupe_range { src_offset, src_length; dest_count u16, reserved1 u16, reserved2 u32;
    //                            info { dest_fd i64, dest_offset u64, bytes_deduped u64, status i32, reserved u32 } }
    let mut dd = [0u64; 8];
    dd[0] = 0; dd[1] = 4096; dd[2] = 1; dd[3] = f2 as u64;
    ok = ok && raw_ioctl_x(f1, FIDEDUPERANGE, dd.as_ptr() as usize) == -1 && get_errno() == EOPNOTSUPP;
    close(f1); close(f2); close(t1); close(t2);
    unlink(F2D.as_ptr()); unlink(F2D_B.as_ptr()); unlink(TMP_A.as_ptr()); unlink(TMP_B.as_ptr());
    report(name, ok)
}

/// SEEK_DATA / SEEK_HOLE on f2fs: holes are blocks with no address, EOF is a hole.
unsafe fn test_seek_data_hole_f2fs() -> bool {
    let name = b"seek_data_hole\0";
    let fd = fresh(F2D);
    if fd < 0 { return report(name, false); }
    let mut ok = raw_ftruncate(fd, 4 << 20) == 0;
    ok = ok && raw_pwrite(fd, b"X".as_ptr(), 1, 1 << 20) == 1;
    let mb = 1i64 << 20;
    ok = ok && lseek(fd, 0, SEEK_DATA) == mb;
    ok = ok && lseek(fd, 0, SEEK_HOLE) == 0;
    ok = ok && lseek(fd, mb, SEEK_HOLE) == mb + 4096;
    ok = ok && lseek(fd, mb + 5, SEEK_DATA) == mb + 5;
    ok = ok && lseek(fd, mb + 4096, SEEK_DATA) == -1 && get_errno() == ENXIO;
    ok = ok && lseek(fd, 4 << 20, SEEK_HOLE) == -1 && get_errno() == ENXIO;
    // A punched block turns back into a hole.
    ok = ok && raw_fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 1 << 20, 4096) == 0;
    ok = ok && lseek(fd, 0, SEEK_DATA) == -1 && get_errno() == ENXIO;
    // A fully dense file is one data extent: the hole is EOF.
    let g = fresh(F2D_B);
    ok = ok && g >= 0 && fill_pat(g, 0, 3 * 4096, 4096);
    ok = ok && lseek(g, 0, SEEK_DATA) == 0 && lseek(g, 0, SEEK_HOLE) == 3 * 4096;
    close(fd); close(g);
    unlink(F2D.as_ptr()); unlink(F2D_B.as_ptr());
    report(name, ok)
}

// ── chattr +i / +a, FIEMAP count cap, sparse terabyte (lane fsrange2) ────────────

const FS_IOC_FIEMAP_X: usize = 0xc020_660b;
const EBADR_X: i32 = 53;
unsafe fn eperm() -> bool { get_errno() == EPERM }
unsafe fn denied_open(path: &[u8], flags: i32) -> bool {
    let fd = open(path.as_ptr(), flags, 0o644);
    if fd >= 0 { close(fd); return false; }
    eperm()
}
const CHD: &[u8] = b"/home/.vfstest/vt_chdir\0";
const CHD_X: &[u8] = b"/home/.vfstest/vt_chdir/x\0";
const CHD_Y: &[u8] = b"/home/.vfstest/vt_chdir/y\0";

/// +i: no writable / truncating open, no setattr / xattr, no unlink / rename / link, no entries
/// created or removed in an immutable directory; root is not exempt; -i restores everything.
unsafe fn test_chattr_immutable_f2fs() -> bool {
    let name = b"chattr_immutable\0";
    let fd = fresh(F2D);
    if fd < 0 { return report(name, false); }
    let mut ok = write(fd, b"hello".as_ptr(), 5) == 5 && set_iflags(fd, FS_IMMUTABLE_FL);
    ok = ok && denied_open(F2D, O_WRONLY) && denied_open(F2D, O_RDWR) && denied_open(F2D, O_RDONLY | O_TRUNC);
    ok = ok && raw_ftruncate(fd, 0) == -1 && eperm();
    ok = ok && chmod(F2D.as_ptr(), 0o600) == -1 && eperm();
    ok = ok && raw_setxattr(F2D.as_ptr(), b"user.a\0".as_ptr(), b"v".as_ptr(), 1, 0) == -1 && eperm();
    ok = ok && unlink(F2D.as_ptr()) == -1 && eperm();
    ok = ok && rename(F2D.as_ptr(), F2D_B.as_ptr()) == -1 && eperm();
    ok = ok && link(F2D.as_ptr(), F2D_B.as_ptr()) == -1 && eperm();
    let r = open(F2D.as_ptr(), O_RDONLY, 0);
    ok = ok && r >= 0;
    if r >= 0 { close(r); }
    // An immutable directory takes no new entries and loses none.
    mkdir(CHD.as_ptr(), 0o755);
    let dfd = open(CHD.as_ptr(), O_RDONLY, 0);
    let x = open(CHD_X.as_ptr(), O_CREAT | O_RDWR, 0o644);
    ok = ok && dfd >= 0 && x >= 0;
    if x >= 0 { close(x); }
    ok = ok && set_iflags(dfd, FS_IMMUTABLE_FL);
    ok = ok && denied_open(CHD_Y, O_CREAT | O_RDWR);
    ok = ok && mkdir(CHD_Y.as_ptr(), 0o755) == -1 && eperm();
    ok = ok && unlink(CHD_X.as_ptr()) == -1 && eperm();
    ok = ok && set_iflags(dfd, 0) && set_iflags(fd, 0);
    ok = ok && unlink(CHD_X.as_ptr()) == 0 && rmdir(CHD.as_ptr()) == 0;
    ok = ok && raw_ftruncate(fd, 0) == 0 && chmod(F2D.as_ptr(), 0o600) == 0;
    let w = open(F2D.as_ptr(), O_WRONLY, 0);
    ok = ok && w >= 0;
    if w >= 0 { close(w); }
    close(fd); if dfd >= 0 { close(dfd); }
    unlink(F2D.as_ptr());
    report(name, ok)
}

/// +a: appending writes only; no plain / truncating open, no truncate, no unlink / rename; an
/// append-only directory takes new entries but removes none.
unsafe fn test_chattr_append_f2fs() -> bool {
    let name = b"chattr_append\0";
    let fd = fresh(F2D);
    if fd < 0 { return report(name, false); }
    let mut ok = write(fd, b"abc".as_ptr(), 3) == 3 && set_iflags(fd, FS_APPEND_FL);
    ok = ok && denied_open(F2D, O_WRONLY) && denied_open(F2D, O_RDWR);
    ok = ok && denied_open(F2D, O_WRONLY | O_APPEND | O_TRUNC);
    let a = open(F2D.as_ptr(), O_WRONLY | O_APPEND, 0);
    ok = ok && a >= 0 && write(a, b"def".as_ptr(), 3) == 3;
    ok = ok && raw_ftruncate(a, 0) == -1 && eperm();
    ok = ok && chmod(F2D.as_ptr(), 0o600) == -1 && eperm();
    ok = ok && unlink(F2D.as_ptr()) == -1 && eperm();
    ok = ok && rename(F2D.as_ptr(), F2D_B.as_ptr()) == -1 && eperm();
    ok = ok && check_range(fd, 0, 6, &|i| b"abcdef"[i]);
    mkdir(CHD.as_ptr(), 0o755);
    let dfd = open(CHD.as_ptr(), O_RDONLY, 0);
    ok = ok && dfd >= 0 && set_iflags(dfd, FS_APPEND_FL);
    let x = open(CHD_X.as_ptr(), O_CREAT | O_RDWR, 0o644);
    ok = ok && x >= 0;
    if x >= 0 { close(x); }
    ok = ok && unlink(CHD_X.as_ptr()) == -1 && eperm();
    ok = ok && set_iflags(dfd, 0) && set_iflags(fd, 0);
    ok = ok && unlink(CHD_X.as_ptr()) == 0 && rmdir(CHD.as_ptr()) == 0;
    ok = ok && raw_ftruncate(fd, 0) == 0;
    if a >= 0 { close(a); }
    close(fd); if dfd >= 0 { close(dfd); }
    unlink(F2D.as_ptr());
    report(name, ok)
}


/// chattr +i set AFTER the descriptor was opened: write, pwrite, ftruncate, every fallocate mode and a
/// copy_file_range destination are all EPERM through it; -i restores them.
unsafe fn test_chattr_openfd_immutable() -> bool {
    let name = b"chattr_openfd_immutable\0";
    let fd = fresh(F2D);
    let src = fresh(F2D_B);
    if fd < 0 || src < 0 { return report(name, false); }
    let mut ok = fill_pat(fd, 0, 8192, 4096) && fill_pat(src, 0, 4096, 4096);
    ok = ok && set_iflags(fd, FS_IMMUTABLE_FL);
    ok = ok && write(fd, b"x".as_ptr(), 1) == -1 && eperm();
    ok = ok && raw_pwrite(fd, b"x".as_ptr(), 1, 0) == -1 && eperm();
    ok = ok && raw_ftruncate(fd, 0) == -1 && eperm();
    ok = ok && raw_fallocate(fd, 0, 0, 4096) == -1 && eperm();
    ok = ok && raw_fallocate(fd, FALLOC_FL_KEEP_SIZE, 8192, 4096) == -1 && eperm();
    ok = ok && raw_fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 0, 4096) == -1 && eperm();
    ok = ok && raw_fallocate(fd, FALLOC_FL_ZERO_RANGE, 0, 4096) == -1 && eperm();
    let (mut oi, mut oo) = (0i64, 0i64);
    ok = ok && raw_cfr(src, &mut oi, fd, &mut oo, 4096, 0) == -1 && eperm();
    ok = ok && set_iflags(fd, 0);
    ok = ok && raw_pwrite(fd, b"x".as_ptr(), 1, 0) == 1 && raw_ftruncate(fd, 4096) == 0;
    close(fd); close(src);
    unlink(F2D.as_ptr()); unlink(F2D_B.as_ptr());
    report(name, ok)
}

/// chattr +a set after open: a descriptor without O_APPEND cannot write (pwrite at 0, write) or resize
/// (ftruncate, punch, zero); one opened O_APPEND still appends but cannot truncate or punch.
unsafe fn test_chattr_openfd_append() -> bool {
    let name = b"chattr_openfd_append\0";
    let fd = fresh(F2D);
    if fd < 0 { return report(name, false); }
    let mut ok = fill_pat(fd, 0, 8192, 4096);
    let a = open(F2D.as_ptr(), O_WRONLY | O_APPEND, 0);
    ok = ok && a >= 0 && set_iflags(fd, FS_APPEND_FL);
    ok = ok && raw_pwrite(fd, b"x".as_ptr(), 1, 0) == -1 && eperm();
    ok = ok && raw_pwrite(fd, b"x".as_ptr(), 1, 100) == -1 && eperm(); // not at EOF
    ok = ok && raw_ftruncate(fd, 0) == -1 && eperm();
    ok = ok && raw_ftruncate(a, 0) == -1 && eperm();
    ok = ok && raw_fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 0, 4096) == -1 && eperm();
    ok = ok && raw_fallocate(fd, FALLOC_FL_ZERO_RANGE, 0, 4096) == -1 && eperm();
    ok = ok && a >= 0 && write(a, b"yz".as_ptr(), 2) == 2;
    ok = ok && raw_fsize(fd).map_or(false, |(sz, _)| sz == 8194);
    // A descriptor opened before +a keeps appending at EOF (Linux checks O_APPEND at open only); open-time rule unchanged.
    ok = ok && raw_pwrite(fd, b"w".as_ptr(), 1, 8194) == 1 && denied_open(F2D, O_WRONLY);
    ok = ok && set_iflags(fd, 0) && raw_pwrite(fd, b"x".as_ptr(), 1, 0) == 1;
    if a >= 0 { close(a); }
    close(fd);
    unlink(F2D.as_ptr());
    report(name, ok)
}

/// FS_IOC_SETFLAGS through an O_RDONLY descriptor is allowed (Linux asks for ownership, not for write access) and
/// takes effect; the read-only descriptor itself still cannot write or fallocate (EBADF before anything else).
unsafe fn test_setflags_ro() -> bool {
    let name = b"setflags_ro\0";
    let fd = fresh(F2D);
    if fd < 0 { return report(name, false); }
    let mut ok = fill_pat(fd, 0, 4096, 4096);
    let ro = open(F2D.as_ptr(), O_RDONLY, 0);
    ok = ok && ro >= 0 && set_iflags(ro, FS_IMMUTABLE_FL);
    let mut got = 0u64;
    ok = ok && raw_ioctl_x(ro, FS_IOC_GETFLAGS, &mut got as *mut u64 as usize) == 0 && (got as u32 & 0x30) == FS_IMMUTABLE_FL;
    ok = ok && write(ro, b"x".as_ptr(), 1) == -1 && get_errno() == EBADF;
    ok = ok && write(fd, b"x".as_ptr(), 1) == -1 && eperm();
    ok = ok && set_iflags(ro, 0) && write(fd, b"x".as_ptr(), 1) == 1;
    if ro >= 0 { close(ro); }
    close(fd);
    unlink(F2D.as_ptr());
    report(name, ok)
}

/// statfs f_bfree of /home (the f2fs volume).
unsafe fn home_bfree() -> Option<i64> {
    let mut buf = [0u8; 128];
    if syscall2(SYS_STATFS, b"/home\0".as_ptr() as usize, buf.as_mut_ptr() as usize) < 0 { return None; }
    Some(core::ptr::read_unaligned(buf.as_ptr().add(24) as *const u64) as i64)
}

/// f2fs fallocate reserves blocks without writing them (NEW_ADDR slots): f_bfree and st_blocks drop at once,
/// the range reads as zeros, a write into it consumes the reservation (f_bfree stays), a punch or truncate
/// refunds it, and a second fallocate of the same range reserves nothing more.
unsafe fn test_falloc_reserve_f2fs() -> bool {
    let name = b"falloc_reserve_f2fs\0";
    const N: i64 = 64; // blocks
    let fd = fresh(F2D);
    if fd < 0 { return report(name, false); }
    let b0 = match home_bfree() { Some(v) => v, None => return report(name, false) };
    let mut ok = raw_fallocate(fd, 0, 0, (N * 4096) as usize) == 0;
    let b1 = home_bfree().unwrap_or(0);
    let (sz, st1) = raw_fsize(fd).unwrap_or((0, 0));
    ok = ok && sz == (N * 4096) as u64 && st1 >= (N * 8) as u64;
    ok = ok && b0 - b1 >= N && b0 - b1 <= N + 4;
    ok = ok && check_range(fd, 0, (N * 4096) as usize, &|_| 0);
    // Reserving the same range again costs nothing.
    ok = ok && raw_fallocate(fd, 0, 0, (N * 4096) as usize) == 0;
    let b2 = home_bfree().unwrap_or(0);
    ok = ok && (b1 - b2).abs() <= 1;
    // A write into the reservation consumes it: free space and st_blocks stay.
    for i in 0..16 { BUF_A[i] = 0x5a; }
    ok = ok && raw_pwrite(fd, (&raw const BUF_A).cast::<u8>(), 16, 3 * 4096) == 16;
    let b3 = home_bfree().unwrap_or(0);
    ok = ok && (b2 - b3).abs() <= 1;
    ok = ok && raw_fsize(fd).map_or(false, |(_, st)| st == st1);
    ok = ok && check_range(fd, 3 * 4096, 4096, &|i| if i < 3 * 4096 + 16 { 0x5a } else { 0 });
    // Punch a reserved block and a written one: both come back.
    ok = ok && raw_fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 3 * 4096, 2 * 4096) == 0;
    let b4 = home_bfree().unwrap_or(0);
    ok = ok && b4 - b3 >= 1 && b4 - b3 <= 3; // 1 written block frees a device block, 1 reservation is refunded
    ok = ok && raw_fsize(fd).map_or(false, |(_, st)| st + 2 * 8 <= st1);
    ok = ok && check_range(fd, 3 * 4096, 2 * 4096, &|_| 0);
    // Truncate gives the rest back.
    ok = ok && raw_ftruncate(fd, 0) == 0;
    let b5 = home_bfree().unwrap_or(0);
    ok = ok && (b5 - b0).abs() <= 4;
    close(fd);
    unlink(F2D.as_ptr());
    report(name, ok)
}

/// A mode-0 fallocate larger than the free space fails with ENOSPC and leaves the size alone: on a 1 MiB tmpfs
/// instance, and on /home when it is small enough to fill quickly (else a SKIP line for that half).
unsafe fn test_falloc_enospc_size() -> bool {
    let name = b"falloc_enospc_size\0";
    let mut ok = true;
    // tmpfs with a 1 MiB budget.
    let d = b"/mnt/vt_fesz\0";
    mkdir(b"/mnt\0".as_ptr(), 0o755);
    rmdir(d.as_ptr());
    ok = ok && mkdir(d.as_ptr(), 0o755) == 0;
    ok = ok && mount(b"tmpfs\0".as_ptr(), d.as_ptr(), b"tmpfs\0".as_ptr(), 0, b"size=1m\0".as_ptr()) == 0;
    if ok {
        let f = b"/mnt/vt_fesz/f\0";
        let fd = fresh(f);
        ok = fd >= 0 && write(fd, b"x".as_ptr(), 1) == 1;
        ok = ok && raw_fallocate(fd, 0, 1, 4 << 20) == -1 && get_errno() == 28;
        ok = ok && raw_fsize(fd).map_or(false, |(sz, _)| sz == 1);
        ok = ok && raw_fallocate(fd, 0, 1, 64 << 10) == 0; // what fits still works
        if fd >= 0 { close(fd); }
        unlink(f.as_ptr());
        umount2(d.as_ptr(), 0);
    }
    rmdir(d.as_ptr());
    // The f2fs volume, when filling it is cheap.
    let mut buf = [0u8; 128];
    if syscall2(SYS_STATFS, b"/home\0".as_ptr() as usize, buf.as_mut_ptr() as usize) < 0 { return report(name, false); }
    let bfree = core::ptr::read_unaligned(buf.as_ptr().add(24) as *const u64) as usize;
    if bfree > (1usize << 19) {
        write(1, b"falloc_enospc_size: SKIP f2fs half (/home has > 2 GiB free)\n".as_ptr(), 59);
    } else {
        let fd = fresh(F2D);
        ok = ok && fd >= 0 && fill_pat(fd, 0, 4096, 4096);
        ok = ok && raw_fallocate(fd, 0, 4096, (bfree + 1024) * 4096) == -1 && get_errno() == 28;
        ok = ok && raw_fsize(fd).map_or(false, |(sz, _)| sz == 4096);
        ok = ok && raw_pwrite(fd, b"x".as_ptr(), 1, 4096) == 1;
        if fd >= 0 { close(fd); }
        unlink(F2D.as_ptr());
    }
    report(name, ok)
}

/// The pinned-frame copy (cached source): unaligned offsets over several MiB, two disjoint ranges of ONE file that share
/// a page, an O_APPEND destination (EBADF), and a source truncated shorter than the request (short count, not an error).
unsafe fn cfr_edge_on(a: &[u8], b: &[u8]) -> bool {
    let (src, dst) = (fresh(a), fresh(b));
    if src < 0 || dst < 0 { return false; }
    let n = 5 << 20;
    let mut ok = fill_pat(src, 0, n, 65536);
    // Warm source, unaligned in/out offsets, whole range in one call.
    let (mut oi, mut oo) = (77i64, 123i64);
    let want = n - 100_000;
    ok = ok && raw_cfr(src, &mut oi, dst, &mut oo, want, 0) == want as isize && oi == 77 + want as i64 && oo == 123 + want as i64;
    ok = ok && check_range(dst, 123, want, &|i| pat(i - 123 + 77));
    ok = ok && check_range(dst, 0, 123, &|_| 0);
    // Disjoint ranges of one file inside the same page.
    let (mut oi, mut oo) = (0i64, 2048i64);
    ok = ok && raw_cfr(src, &mut oi, src, &mut oo, 1024, 0) == 1024;
    ok = ok && check_range(src, 2048, 1024, &|i| pat(i - 2048));
    ok = ok && check_range(src, 0, 2048, &|i| pat(i));
    close(src);
    // O_APPEND destination is EBADF.
    let ap = open(b.as_ptr(), O_WRONLY | O_APPEND, 0);
    let rd = open(a.as_ptr(), O_RDONLY, 0);
    ok = ok && ap >= 0 && rd >= 0;
    if ap >= 0 && rd >= 0 {
        let (mut oi, mut oo) = (0i64, 0i64);
        ok = ok && raw_cfr(rd, &mut oi, ap, &mut oo, 4096, 0) == -1 && get_errno() == EBADF_X;
    }
    if ap >= 0 { close(ap); }
    if rd >= 0 { close(rd); }
    // Source shrunk below the request: the short count, then 0 at the end.
    let t = fresh(a);
    ok = ok && t >= 0 && fill_pat(t, 0, 100_000, 4096) && raw_ftruncate(t, 50_000) == 0;
    let (mut oi, mut oo) = (0i64, 0i64);
    ok = ok && raw_cfr(t, &mut oi, dst, &mut oo, 100_000, 0) == 50_000 && oi == 50_000;
    ok = ok && raw_cfr(t, &mut oi, dst, &mut oo, 100_000, 0) == 0;
    ok = ok && check_range(dst, 0, 50_000, &|i| pat(i));
    if t >= 0 { close(t); }
    close(dst);
    unlink(a.as_ptr()); unlink(b.as_ptr());
    ok
}
unsafe fn test_cfr_edge() -> bool {
    let name = b"cfr_edge\0";
    let ok = cfr_edge_on(F2D, F2D_B) && cfr_edge_on(TMP_A, TMP_B);
    report(name, ok)
}

/// SIGKILL of a process in the middle of a big copy_file_range: what reached the destination is a clean prefix of the
/// source, the volume stays usable and the files unlink (the host fsck at shutdown checks the volume itself).
unsafe fn test_cfr_sigkill() -> bool {
    let name = b"cfr_sigkill\0";
    const TOTAL: usize = 32 << 20;
    let src = fresh(F2D);
    if src < 0 { return report(name, false); }
    let mut ok = fill_pat(src, 0, TOTAL, 1 << 20);
    close(src);
    let pid = fork();
    if pid == 0 {
        let i = open(F2D.as_ptr(), O_RDONLY, 0);
        let o = open(F2D_B.as_ptr(), O_CREAT | O_RDWR | O_TRUNC, 0o644);
        if i < 0 || o < 0 { exit(1); }
        let r = raw_cfr(i, core::ptr::null_mut(), o, core::ptr::null_mut(), TOTAL, 0);
        exit(if r == TOTAL as isize { 0 } else { 3 });
    }
    usleep(30_000);
    syscall2(SYS_KILL_, pid as usize, 9);
    let mut st: i32 = -1;
    wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
    // Killed mid-copy (signal 9) or, on a fast host, already finished.
    ok = ok && (st & 0x7f == 9 || st == 0);
    let d = open(F2D_B.as_ptr(), O_RDONLY, 0);
    ok = ok && d >= 0;
    if d >= 0 {
        let sz = raw_fsize(d).map_or(usize::MAX, |(s, _)| s as usize);
        ok = ok && sz <= TOTAL && check_range(d, 0, sz, &|i| pat(i));
        close(d);
    }
    let again = fresh(F2D_B);
    ok = ok && again >= 0 && write(again, b"ok".as_ptr(), 2) == 2;
    if again >= 0 { close(again); }
    ok = ok && unlink(F2D_B.as_ptr()) == 0 && unlink(F2D.as_ptr()) == 0;
    report(name, ok)
}

static mut FIEMAP_BUF: [u64; 4 + 7 * 8] = [0; 4 + 7 * 8];
/// Returns (ioctl result, mapped extents) for FIEMAP of [0, len) with `count` extent slots.
unsafe fn do_fiemap(fd: i32, len: u64, fm_flags: u32, count: u32) -> (isize, u32) {
    FIEMAP_BUF = [0; 4 + 7 * 8];
    FIEMAP_BUF[1] = len;
    FIEMAP_BUF[2] = fm_flags as u64;
    FIEMAP_BUF[3] = count as u64;
    let r = raw_ioctl_x(fd, FS_IOC_FIEMAP_X, core::ptr::addr_of_mut!(FIEMAP_BUF) as usize);
    (r, (FIEMAP_BUF[2] >> 32) as u32)
}

/// Four separated data blocks: count 0 counts them, count 2 never reports more than 2 (and
/// writes no more), bad flags are EBADR, length 0 is EINVAL.
unsafe fn test_fiemap_count_cap() -> bool {
    let name = b"fiemap_count_cap\0";
    let fd = fresh(F2D);
    if fd < 0 { return report(name, false); }
    let mut ok = true;
    for b in [0usize, 2, 4, 6] { ok = ok && raw_pwrite(fd, b"D".as_ptr(), 1, b * 4096) == 1; }
    ok = ok && raw_ftruncate(fd, 7 * 4096) == 0;
    let (r, n) = do_fiemap(fd, 8 * 4096, 0, 0);
    ok = ok && r == 0 && n == 4;
    let (r, n) = do_fiemap(fd, 8 * 4096, 0, 2);
    ok = ok && r == 0 && n == 2;
    ok = ok && FIEMAP_BUF[4 + 7 * 2] == 0; // third extent slot untouched
    let (r, n) = do_fiemap(fd, 8 * 4096, 0, 8);
    ok = ok && r == 0 && n == 4 && FIEMAP_BUF[4 + 7 * 3 + 5] & 1 == 1; // last extent carries LAST
    let (r, _) = do_fiemap(fd, 8 * 4096, 0x80, 8);
    ok = ok && r == -1 && get_errno() == EBADR_X;
    let (r, _) = do_fiemap(fd, 0, 0, 8);
    ok = ok && r == -1 && get_errno() == EINVAL;
    let (r, _) = do_fiemap(fd, 8 * 4096, 1, 8); // FIEMAP_FLAG_SYNC
    ok = ok && r == 0;
    close(fd);
    unlink(F2D.as_ptr());
    report(name, ok)
}

/// SEEK_DATA / SEEK_HOLE on a 1 TiB sparse file answer at once (absent node ranges are skipped).
unsafe fn test_seek_sparse_1t() -> bool {
    let name = b"seek_sparse_1t\0";
    let fd = fresh(F2D);
    if fd < 0 { return report(name, false); }
    let tb = 1usize << 40;
    let mut ok = raw_ftruncate(fd, tb) == 0;
    ok = ok && lseek(fd, 0, SEEK_DATA) == -1 && get_errno() == ENXIO;
    ok = ok && lseek(fd, 0, SEEK_HOLE) == 0;
    ok = ok && raw_pwrite(fd, b"X".as_ptr(), 1, tb - 4096) == 1;
    ok = ok && lseek(fd, 0, SEEK_DATA) == (tb - 4096) as i64;
    ok = ok && lseek(fd, (tb - 4096) as i64, SEEK_HOLE) == tb as i64;
    close(fd);
    unlink(F2D.as_ptr());
    report(name, ok)
}

// ── path semantics: trailing slash, `..` after a name, unknown at-flags ─────
#[cfg(target_arch = "aarch64")] const SYS_READLINKAT_PS: usize = 78;
#[cfg(target_arch = "x86_64")]  const SYS_READLINKAT_PS: usize = 267;
#[cfg(target_arch = "aarch64")] const SYS_STATX_PS: usize = 291;
#[cfg(target_arch = "x86_64")]  const SYS_STATX_PS: usize = 332;

unsafe fn ps_p(buf: &mut [u8; 128], root: &[u8], sfx: &[u8]) -> usize {
    let mut i = 0;
    for &b in root { buf[i] = b; i += 1; }
    for &b in sfx { buf[i] = b; i += 1; }
    buf[i] = 0;
    buf.as_ptr() as usize
}

unsafe fn ps_stat(p: usize, fl: usize, st: &mut [u8; 256]) -> isize {
    syscall4(SYS_NEWFSTATAT, AT_FDCWD as usize, p, st.as_mut_ptr() as usize, fl) as isize
}

fn ps_mode(st: &[u8; 256]) -> u32 {
    #[cfg(target_arch = "x86_64")] { u32::from_ne_bytes(st[24..28].try_into().unwrap()) }
    #[cfg(target_arch = "aarch64")] { u32::from_ne_bytes(st[16..20].try_into().unwrap()) }
}

fn ps_ino(st: &[u8; 256]) -> u64 { u64::from_ne_bytes(st[8..16].try_into().unwrap()) }

/// Linux errno for the trailing-slash / `..` rules, one directory tree (`root` is an existing directory).
unsafe fn test_pathsem_on(root: &[u8], name: &[u8]) -> bool {
    let mut ok = true;
    let mut b = [[0u8; 128]; 4];
    let mut st = [0u8; 256];
    let mut st2 = [0u8; 256];
    // Fresh tree: root/ps/{f, d/sub, lf->f, ls->d, ls2->d/sub}
    let mut r0 = [0u8; 96];
    let mut n = 0;
    for &c in root { r0[n] = c; n += 1; }
    for &c in b"/ps" { r0[n] = c; n += 1; }
    let base = &r0[..n];
    macro_rules! chk { ($what:expr, $got:expr, $want:expr) => {
        let g: isize = $got;
        if g != $want { ok = false; print_ps_fail($what, g, $want); }
    } }
    unsafe fn print_ps_fail(what: &[u8], got: isize, want: isize) {
        let mut l = [0u8; 96];
        let mut n = 0;
        for &c in b"  pathsem FAIL " { l[n] = c; n += 1; }
        for &c in what { if n < 70 { l[n] = c; n += 1; } }
        for &c in b" got=" { l[n] = c; n += 1; }
        let mut v = got; if v < 0 { l[n] = b'-'; n += 1; v = -v; }
        let mut d = [0u8; 8]; let mut k = 0; if v == 0 { d[0] = b'0'; k = 1; }
        while v > 0 { d[k] = b'0' + (v % 10) as u8; v /= 10; k += 1; }
        while k > 0 { k -= 1; l[n] = d[k]; n += 1; }
        l[n] = b'\n'; n += 1;
        let _ = want;
        write(STDOUT_FILENO, l.as_ptr(), n);
    }
    let rp = ps_p(&mut b[0], base, b"");
    syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/lf"), 0);
    syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/ls"), 0);
    syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/ls2"), 0);
    syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/f"), 0);
    syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/ldang"), 0);
    syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/d/sub"), 0x200);
    syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/d"), 0x200);
    syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, rp, 0x200);
    if mkdir(rp as *const u8, 0o755) < 0 { return report(name, false); }
    let fd = open(ps_p(&mut b[1], base, b"/f") as *const u8, O_CREAT | O_WRONLY, 0o644);
    if fd < 0 { return report(name, false); }
    close(fd);
    mkdir(ps_p(&mut b[1], base, b"/d") as *const u8, 0o755);
    mkdir(ps_p(&mut b[1], base, b"/d/sub") as *const u8, 0o755);
    syscall3(SYS_SYMLINKAT, b"f\0".as_ptr() as usize, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/lf"));
    syscall3(SYS_SYMLINKAT, b"d\0".as_ptr() as usize, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/ls"));
    syscall3(SYS_SYMLINKAT, b"d/sub\0".as_ptr() as usize, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/ls2"));

    const DIR: isize = 0o040000;
    let isdir = |st: &[u8; 256]| (ps_mode(st) & 0o170000) as isize;
    // stat family
    chk!(b"stat f/", ps_stat(ps_p(&mut b[1], base, b"/f/"), 0, &mut st), -20);
    chk!(b"lstat f/", ps_stat(ps_p(&mut b[1], base, b"/f/"), 0x100, &mut st), -20);
    chk!(b"stat f/.", ps_stat(ps_p(&mut b[1], base, b"/f/."), 0, &mut st), -20);
    chk!(b"stat lf/", ps_stat(ps_p(&mut b[1], base, b"/lf/"), 0, &mut st), -20);
    chk!(b"lstat lf/", ps_stat(ps_p(&mut b[1], base, b"/lf/"), 0x100, &mut st), -20);
    chk!(b"stat missing/", ps_stat(ps_p(&mut b[1], base, b"/missing/"), 0, &mut st), -2);
    chk!(b"stat d/", ps_stat(ps_p(&mut b[1], base, b"/d/"), 0, &mut st), 0);
    chk!(b"d/ is dir", isdir(&st), DIR);
    chk!(b"stat d/.", ps_stat(ps_p(&mut b[1], base, b"/d/."), 0, &mut st), 0);
    chk!(b"stat ls/", ps_stat(ps_p(&mut b[1], base, b"/ls/"), 0, &mut st), 0);
    chk!(b"lstat ls/ (follows)", ps_stat(ps_p(&mut b[1], base, b"/ls/"), 0x100, &mut st), 0);
    chk!(b"lstat ls/ is dir", isdir(&st), DIR);
    chk!(b"lstat ls is link", { ps_stat(ps_p(&mut b[1], base, b"/ls"), 0x100, &mut st); isdir(&st) }, 0o120000);
    chk!(b"stat missing/..", ps_stat(ps_p(&mut b[1], base, b"/missing/.."), 0, &mut st), -2);
    chk!(b"stat f/..", ps_stat(ps_p(&mut b[1], base, b"/f/.."), 0, &mut st), -20);
    chk!(b"stat lf/..", ps_stat(ps_p(&mut b[1], base, b"/lf/.."), 0, &mut st), -20);
    chk!(b"stat d/..", ps_stat(ps_p(&mut b[1], base, b"/d/.."), 0, &mut st), 0);
    chk!(b"stat d/../f", ps_stat(ps_p(&mut b[1], base, b"/d/../f"), 0, &mut st), 0);
    chk!(b"stat missing/../f", ps_stat(ps_p(&mut b[1], base, b"/missing/../f"), 0, &mut st), -2);
    // `..` through a symlinked dir goes to the link target's parent: ls2 -> d/sub, so ls2/.. is d
    ps_stat(ps_p(&mut b[1], base, b"/d"), 0, &mut st);
    chk!(b"stat ls2/..", ps_stat(ps_p(&mut b[2], base, b"/ls2/.."), 0, &mut st2), 0);
    chk!(b"ls2/.. is d (not root)", (ps_ino(&st) == ps_ino(&st2)) as isize, 1);
    // flags
    chk!(b"fstatat bad flag", ps_stat(ps_p(&mut b[1], base, b"/f"), 0x80, &mut st), -22);
    chk!(b"fstatat bad flag hi", ps_stat(ps_p(&mut b[1], base, b"/f"), 0x10000, &mut st), -22);
    chk!(b"statx bad flag", syscall5(SYS_STATX_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/f"), 0x80, 0x7ff, st.as_mut_ptr() as usize) as isize, -22);
    chk!(b"statx sync both", syscall5(SYS_STATX_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/f"), 0x6000, 0x7ff, st.as_mut_ptr() as usize) as isize, -22);
    chk!(b"statx ok", syscall5(SYS_STATX_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/f"), 0x100, 0x7ff, st.as_mut_ptr() as usize) as isize, 0);
    // `int flags`: garbage in the upper half of the register is ignored (Linux takes an int)
    chk!(b"statx hi garbage", syscall5(SYS_STATX_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/f"), 0x100 | (0xdead_beefusize << 32), 0x7ff, st.as_mut_ptr() as usize) as isize, 0);
    chk!(b"fstatat hi garbage", ps_stat(ps_p(&mut b[1], base, b"/f"), 0x100 | (0xdead_beefusize << 32), &mut st), 0);
    // open
    chk!(b"open f/", syscall4(leandros_libc::syscall::nr::OPENAT, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/f/"), 0, 0) as isize, -20);
    let e = open(ps_p(&mut b[1], base, b"/ls/") as *const u8, O_RDONLY, 0);
    chk!(b"open ls/", (e >= 0) as isize, 1);
    if e >= 0 { close(e); }
    // mkdir / rmdir / unlink / rename / readlink
    chk!(b"mkdir f/", syscall3(SYS_MKDIRAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/f/"), 0o755) as isize, -17);
    chk!(b"mkdir nd/", syscall3(SYS_MKDIRAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/nd/"), 0o755) as isize, 0);
    chk!(b"rmdir nd/", syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/nd/"), 0x200) as isize, 0);
    chk!(b"rmdir f/", syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/f/"), 0x200) as isize, -20);
    chk!(b"rmdir ls/", syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/ls/"), 0x200) as isize, -20);
    chk!(b"unlink f/", syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/f/"), 0) as isize, -20);
    chk!(b"rename f/ x", syscall4(SYS_RENAMEAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/f/"), AT_FDCWD as usize, ps_p(&mut b[2], base, b"/fx")) as isize, -20);
    chk!(b"readlink f/", syscall4(SYS_READLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/f/"), st.as_mut_ptr() as usize, 64) as isize, -20);
    chk!(b"readlink ls/", syscall4(SYS_READLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/ls/"), st.as_mut_ptr() as usize, 64) as isize, -22);
    chk!(b"readlink ls", (syscall4(SYS_READLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/ls"), st.as_mut_ptr() as usize, 64) as isize > 0) as isize, 1);
    // Linux-derived (host Linux reference run): O_CREAT / write modes with a trailing slash, `link/` of a symlink
    syscall3(SYS_SYMLINKAT, b"nonex\0".as_ptr() as usize, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/ldang"));
    {
        let op = |p: usize, fl: i32| syscall4(leandros_libc::syscall::nr::OPENAT, AT_FDCWD as usize, p, fl as usize, 0o644) as isize;
        let (cw, cr) = (O_CREAT | O_WRONLY, O_CREAT | O_RDONLY);
        chk!(b"open new/ creat wr", op(ps_p(&mut b[1], base, b"/new/"), cw), -21);
        chk!(b"open new/ creat rd", op(ps_p(&mut b[1], base, b"/new/"), cr), -21);
        chk!(b"new/ not created", ps_stat(ps_p(&mut b[1], base, b"/new"), 0x100, &mut st), -2);
        chk!(b"open new/ creat dir", op(ps_p(&mut b[1], base, b"/new/"), cr | O_DIRECTORY_X), -22);
        chk!(b"open d/ wr", op(ps_p(&mut b[1], base, b"/d/"), O_WRONLY), -21);
        chk!(b"open d/ rdwr", op(ps_p(&mut b[1], base, b"/d/"), O_RDWR), -21);
        chk!(b"open d/ creat rd", op(ps_p(&mut b[1], base, b"/d/"), cr), -21);
        chk!(b"open f/ creat wr", op(ps_p(&mut b[1], base, b"/f/"), cw), -21);
        chk!(b"open f/ creat rd", op(ps_p(&mut b[1], base, b"/f/"), cr), -21);
        chk!(b"open ls/ wr", op(ps_p(&mut b[1], base, b"/ls/"), O_WRONLY), -21);
        chk!(b"open ls/ creat rd", op(ps_p(&mut b[1], base, b"/ls/"), cr), -21);
        chk!(b"open ls/ creat wr", op(ps_p(&mut b[1], base, b"/ls/"), cw), -21);
        chk!(b"open lf/ creat rd", op(ps_p(&mut b[1], base, b"/lf/"), cr), -21);
        chk!(b"open lf/ rd", op(ps_p(&mut b[1], base, b"/lf/"), O_RDONLY), -20);
        chk!(b"open ldang/ creat wr", op(ps_p(&mut b[1], base, b"/ldang/"), cw), -21);
        chk!(b"open ldang/ rd", op(ps_p(&mut b[1], base, b"/ldang/"), O_RDONLY), -2);
        chk!(b"open missing/ rd", op(ps_p(&mut b[1], base, b"/missing/"), O_RDONLY), -2);
        chk!(b"open new/. creat", op(ps_p(&mut b[1], base, b"/new/."), cw), -2);
    }
    // unlink / rmdir / rename / create of `link/` and `dir/`: Linux answers ENOTDIR for a symlink (not EISDIR)
    {
        let ul = |p: usize, fl: usize| syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, p, fl) as isize;
        let rn = |a: usize, c: usize| syscall4(SYS_RENAMEAT_PS, AT_FDCWD as usize, a, AT_FDCWD as usize, c) as isize;
        chk!(b"unlink ls/", ul(ps_p(&mut b[1], base, b"/ls/"), 0), -20);
        chk!(b"unlink lf/", ul(ps_p(&mut b[1], base, b"/lf/"), 0), -20);
        chk!(b"unlink d/", ul(ps_p(&mut b[1], base, b"/d/"), 0), -21);
        chk!(b"unlink ldang/", ul(ps_p(&mut b[1], base, b"/ldang/"), 0), -20);
        chk!(b"unlink missing/", ul(ps_p(&mut b[1], base, b"/missing/"), 0), -2);
        chk!(b"rmdir ldang/", ul(ps_p(&mut b[1], base, b"/ldang/"), 0x200), -20);
        chk!(b"rmdir lf/", ul(ps_p(&mut b[1], base, b"/lf/"), 0x200), -20);
        chk!(b"rename ls/ x", rn(ps_p(&mut b[1], base, b"/ls/"), ps_p(&mut b[2], base, b"/x1")), -20);
        chk!(b"rename lf/ x", rn(ps_p(&mut b[1], base, b"/lf/"), ps_p(&mut b[2], base, b"/x1")), -20);
        chk!(b"rename d/ ls/", rn(ps_p(&mut b[1], base, b"/d/"), ps_p(&mut b[2], base, b"/ls/")), -20);
        chk!(b"rename ls d/", rn(ps_p(&mut b[1], base, b"/ls"), ps_p(&mut b[2], base, b"/d/")), -20);
        chk!(b"rename f x/", rn(ps_p(&mut b[1], base, b"/f"), ps_p(&mut b[2], base, b"/x/")), -20);
        chk!(b"rename f f2/", rn(ps_p(&mut b[1], base, b"/f"), ps_p(&mut b[2], base, b"/f2/")), -20);
        chk!(b"rename ldang/ zz", rn(ps_p(&mut b[1], base, b"/ldang/"), ps_p(&mut b[2], base, b"/zz")), -20);
        chk!(b"rename missing/ zz", rn(ps_p(&mut b[1], base, b"/missing/"), ps_p(&mut b[2], base, b"/zz")), -2);
        let mk = |p: usize| syscall3(SYS_MKDIRAT_PS, AT_FDCWD as usize, p, 0o755) as isize;
        chk!(b"mkdir ls/", mk(ps_p(&mut b[1], base, b"/ls/")), -17);
        chk!(b"mkdir ldang/", mk(ps_p(&mut b[1], base, b"/ldang/")), -17);
        chk!(b"symlink ls/", syscall3(SYS_SYMLINKAT, b"a\0".as_ptr() as usize, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/ls/")) as isize, -17);
        // callers that resolved with the old textual rule: chdir / truncate (and so mount, chroot, statfs, setxattr)
        chk!(b"chdir f/", syscall1(SYS_CHDIR_, ps_p(&mut b[1], base, b"/f/")) as isize, -20);
        chk!(b"chdir lf/", syscall1(SYS_CHDIR_, ps_p(&mut b[1], base, b"/lf/")) as isize, -20);
        // The working directory is the directory a link leads to, by its own name; `..` goes up from there.
        {
            let (mut was, mut now) = ([0u8; 256], [0u8; 256]);
            syscall2(SYS_GETCWD_, was.as_mut_ptr() as usize, 256);
            let mut at = |tail: &[u8]| { // 1: getcwd says `base` + `tail`
                let n = syscall2(SYS_GETCWD_, now.as_mut_ptr() as usize, 256) as isize;
                (n == (base.len() + tail.len() + 1) as isize && now.starts_with(base) && now[base.len()..].starts_with(tail)) as isize
            };
            chk!(b"chdir ls", syscall1(SYS_CHDIR_, ps_p(&mut b[1], base, b"/ls")) as isize, 0);
            chk!(b"getcwd after chdir ls", at(b"/d"), 1);
            chk!(b"chdir sub", syscall1(SYS_CHDIR_, b"sub\0".as_ptr() as usize) as isize, 0);
            chk!(b"getcwd after chdir sub", at(b"/d/sub"), 1);
            chk!(b"chdir ls/sub", syscall1(SYS_CHDIR_, ps_p(&mut b[1], base, b"/ls/sub")) as isize, 0);
            chk!(b"getcwd after chdir ls/sub", at(b"/d/sub"), 1);
            chk!(b"chdir ls2", syscall1(SYS_CHDIR_, ps_p(&mut b[1], base, b"/ls2")) as isize, 0);
            chk!(b"getcwd after chdir ls2", at(b"/d/sub"), 1);
            chk!(b"chdir .. from ls2", syscall1(SYS_CHDIR_, b"..\0".as_ptr() as usize) as isize, 0);
            chk!(b"getcwd after ..", at(b"/d"), 1);
            chk!(b"chdir back", syscall1(SYS_CHDIR_, was.as_ptr() as usize) as isize, 0);
        }
        chk!(b"truncate f/", syscall2(SYS_TRUNCATE_, ps_p(&mut b[1], base, b"/f/"), 0) as isize, -20);
        chk!(b"truncate lf/", syscall2(SYS_TRUNCATE_, ps_p(&mut b[1], base, b"/lf/"), 0) as isize, -20);
        chk!(b"truncate missing/", syscall2(SYS_TRUNCATE_, ps_p(&mut b[1], base, b"/missing/"), 0) as isize, -2);
        // pathsem3: statfs / chroot / umount2 / mount target / inotify_add_watch take the same component walk
        let mut sfb = [0u8; 256];
        let mut sf = |p: usize| syscall2(SYS_STATFS, p, sfb.as_mut_ptr() as usize) as isize;
        chk!(b"statfs f/", sf(ps_p(&mut b[1], base, b"/f/")), -20);
        chk!(b"statfs lf/", sf(ps_p(&mut b[1], base, b"/lf/")), -20);
        chk!(b"statfs ldang/", sf(ps_p(&mut b[1], base, b"/ldang/")), -2);
        chk!(b"statfs ls2/../f (dotdot after a symlink is physical)", sf(ps_p(&mut b[1], base, b"/ls2/../f")), -2);
        chk!(b"statfs ls/", sf(ps_p(&mut b[1], base, b"/ls/")), 0);
        chk!(b"statfs d/sub/../../f", sf(ps_p(&mut b[1], base, b"/d/sub/../../f")), 0);
        chk!(b"statfs missing/../f", sf(ps_p(&mut b[1], base, b"/missing/../f")), -2);
        chk!(b"chroot f/", syscall1(SYS_CHROOT, ps_p(&mut b[1], base, b"/f/")) as isize, -20);
        chk!(b"chroot lf/", syscall1(SYS_CHROOT, ps_p(&mut b[1], base, b"/lf/")) as isize, -20);
        chk!(b"chroot ldang/", syscall1(SYS_CHROOT, ps_p(&mut b[1], base, b"/ldang/")) as isize, -2);
        chk!(b"umount2 f/", syscall2(SYS_UMOUNT2, ps_p(&mut b[1], base, b"/f/"), 0) as isize, -20);
        chk!(b"umount2 ldang/", syscall2(SYS_UMOUNT2, ps_p(&mut b[1], base, b"/ldang/"), 0) as isize, -2);
        chk!(b"mount tmpfs on f/", syscall5(SYS_MOUNT_PS, b"none\0".as_ptr() as usize, ps_p(&mut b[1], base, b"/f/"),
            b"tmpfs\0".as_ptr() as usize, 0, 0) as isize, -20);
        chk!(b"mount tmpfs on ldang/", syscall5(SYS_MOUNT_PS, b"none\0".as_ptr() as usize, ps_p(&mut b[1], base, b"/ldang/"),
            b"tmpfs\0".as_ptr() as usize, 0, 0) as isize, -2);
        let ifd = syscall1(SYS_INOTIFY_INIT1_PS, 0) as isize;
        if ifd >= 0 {
            let iw = |p: usize| syscall3(SYS_INOTIFY_ADD_WATCH_PS, ifd as usize, p, 0x100) as isize;
            chk!(b"inotify f/", iw(ps_p(&mut b[1], base, b"/f/")), -20);
            chk!(b"inotify lf/", iw(ps_p(&mut b[1], base, b"/lf/")), -20);
            chk!(b"inotify ldang/", iw(ps_p(&mut b[1], base, b"/ldang/")), -2);
            close(ifd as i32);
        }
    }
    // openat2: flag / size / resolve validation and RESOLVE_* (Linux reference values)
    {
        // struct open_how { flags, mode, resolve }
        let o2 = |p: usize, fl: u64, mode: u64, res: u64, sz: usize| -> isize {
            let how = [fl, mode, res, 0u64];
            syscall4(437, AT_FDCWD as usize, p, how.as_ptr() as usize, sz) as isize
        };
        let fp = ps_p(&mut b[1], base, b"/f");
        let cl = |r: isize| { if r >= 0 { close(r as i32); } r };
        chk!(b"openat2 new3/ creat", o2(ps_p(&mut b[2], base, b"/new3/"), (O_CREAT | O_WRONLY) as u64, 0, 0, 24), -21);
        chk!(b"openat2 flag bit40", o2(fp, 1u64 << 40, 0, 0, 24), -22);
        chk!(b"openat2 flag bit31", o2(fp, 0x8000_0000, 0, 0, 24), -22);
        chk!(b"openat2 resolve bad", o2(fp, 0, 0, 1u64 << 20, 24), -22);
        chk!(b"openat2 resolve 0x40", o2(fp, 0, 0, 0x40, 24), -22);
        chk!(b"openat2 beneath+inroot", o2(fp, 0, 0, 0x08 | 0x10, 24), -22);
        chk!(b"openat2 mode w/o creat", o2(fp, 0, 0o644, 0, 24), -22);
        chk!(b"openat2 mode bad", o2(ps_p(&mut b[2], base, b"/new4"), O_CREAT as u64, 0xffff, 0, 24), -22);
        chk!(b"openat2 tmpfile rdonly", o2(rp, 0o20000000 | O_DIRECTORY_X as u64, 0, 0, 24), -22);
        chk!(b"openat2 size 23", o2(fp, 0, 0, 0, 23), -22);
        chk!(b"openat2 size 0", o2(fp, 0, 0, 0, 0), -22);
        chk!(b"openat2 size 8192", o2(fp, 0, 0, 0, 8192), -7);
        chk!(b"openat2 plain", (cl(o2(fp, 0, 0, 0, 24)) >= 0) as isize, 1);
        chk!(b"openat2 xdev (path crosses a mount)", o2(fp, 0, 0, 0x01, 24), -18);
        chk!(b"openat2 cached", (cl(o2(fp, 0, 0, 0x20, 24)) >= 0) as isize, 1);
        chk!(b"openat2 cached+creat", o2(fp, O_CREAT as u64, 0, 0x20, 24), -22);
        chk!(b"openat2 nosymlinks ls", o2(ps_p(&mut b[2], base, b"/ls"), 0, 0, 0x04, 24), -40);
        chk!(b"openat2 nosymlinks nofollow", o2(ps_p(&mut b[2], base, b"/ls"), O_NOFOLLOW_X as u64, 0, 0x04, 24), -40);
        chk!(b"openat2 beneath ..", o2(ps_p(&mut b[2], base, b"/../f"), 0, 0, 0x08, 24), -18);
        chk!(b"openat2 beneath abs", o2(fp, 0, 0, 0x08, 24), -18);
        chk!(b"openat2 nomagic exe", o2(b"/proc/self/exe\0".as_ptr() as usize, 0, 0, 0x02, 24), -40);
    }
    // still intact after the refusals
    chk!(b"f survives", ps_stat(ps_p(&mut b[1], base, b"/f"), 0, &mut st), 0);
    chk!(b"ls survives", ps_stat(ps_p(&mut b[1], base, b"/ls"), 0x100, &mut st), 0);
    // clean up
    for s in [&b"/lf"[..], b"/ls", b"/ls2", b"/ldang", b"/f"] { syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, s), 0); }
    for s in [&b"/d/sub"[..], b"/d"] { syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, s), 0x200); }
    syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, rp, 0x200);
    let _ = (&mut st, &mut st2);
    report(name, ok)
}
#[cfg(target_arch = "aarch64")] const SYS_UNLINKAT_PS: usize = 35;
#[cfg(target_arch = "x86_64")]  const SYS_UNLINKAT_PS: usize = 263;
#[cfg(target_arch = "aarch64")] const SYS_MKDIRAT_PS: usize = 34;
#[cfg(target_arch = "x86_64")]  const SYS_MKDIRAT_PS: usize = 258;
#[cfg(target_arch = "aarch64")] const SYS_MOUNT_PS: usize = 40;
#[cfg(target_arch = "x86_64")]  const SYS_MOUNT_PS: usize = 165;
#[cfg(target_arch = "aarch64")] const SYS_INOTIFY_INIT1_PS: usize = 26;
#[cfg(target_arch = "x86_64")]  const SYS_INOTIFY_INIT1_PS: usize = 294;
#[cfg(target_arch = "aarch64")] const SYS_INOTIFY_ADD_WATCH_PS: usize = 27;
#[cfg(target_arch = "x86_64")]  const SYS_INOTIFY_ADD_WATCH_PS: usize = 254;
#[cfg(target_arch = "aarch64")] const SYS_RENAMEAT_PS: usize = 38;
#[cfg(target_arch = "x86_64")]  const SYS_RENAMEAT_PS: usize = 264;

/// Layer `vfast` (vfs.fast knob; the checks hold with it off too): a repeated stat must see every change that
/// went through other paths: pwrite (size, mtime), chmod, rename, unlink/create, mkdir over a missing name.
unsafe fn test_vfast_on(root: &[u8], name: &[u8]) -> bool {
    let mut ok = true;
    let mut b = [[0u8; 128]; 3];
    let mut st = [0u8; 256];
    let mut r0 = [0u8; 96];
    let mut n = 0;
    for &c in root { r0[n] = c; n += 1; }
    for &c in b"/vf" { r0[n] = c; n += 1; }
    let base = &r0[..n];
    macro_rules! chk { ($what:expr, $got:expr, $want:expr) => {
        let g: isize = $got;
        if g != $want { ok = false; ps_fail(b"vfast", $what, g); }
    } }
    let size = |st: &[u8; 256]| u64::from_ne_bytes(st[48..56].try_into().unwrap()) as isize;
    for s in [&b"/f"[..], b"/g", b"/h"] { syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, s), 0); }
    syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/d"), 0x200);
    syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b""), 0x200);
    if mkdir(ps_p(&mut b[0], base, b"") as *const u8, 0o755) < 0 { return report(name, false); }
    let fd = open(ps_p(&mut b[1], base, b"/f") as *const u8, O_CREAT | O_RDWR, 0o644);
    if fd < 0 { return report(name, false); }
    let buf = [0x5au8; 4096];
    for _ in 0..6 { ps_stat(ps_p(&mut b[1], base, b"/f"), 0, &mut st); }
    chk!(b"stat empty", ps_stat(ps_p(&mut b[1], base, b"/f"), 0, &mut st), 0);
    chk!(b"size 0", size(&st), 0);
    let mt0: [u8; 16] = st[88..104].try_into().unwrap();
    // pwrite (the fscore::fast path) then stat, repeated so every stat after the first is a cache hit
    chk!(b"pwrite 4096", syscall4(SYS_PWRITE64_, fd as usize, buf.as_ptr() as usize, 4096, 0) as isize, 4096);
    chk!(b"stat after pwrite", ps_stat(ps_p(&mut b[1], base, b"/f"), 0, &mut st), 0);
    chk!(b"size 4096", size(&st), 4096);
    for _ in 0..4 { ps_stat(ps_p(&mut b[1], base, b"/f"), 0, &mut st); }
    chk!(b"pwrite ext", syscall4(SYS_PWRITE64_, fd as usize, buf.as_ptr() as usize, 100, 8192) as isize, 100);
    chk!(b"stat after ext", ps_stat(ps_p(&mut b[1], base, b"/f"), 0, &mut st), 0);
    chk!(b"size 8292", size(&st), 8292);
    let mut moved = st[88..104] != mt0;
    let mut i = 0;
    while !moved && i < 300 {
        syscall4(SYS_PWRITE64_, fd as usize, buf.as_ptr() as usize, 1, 8300);
        ps_stat(ps_p(&mut b[1], base, b"/f"), 0, &mut st);
        moved = st[88..104] != mt0;
        i += 1;
    }
    chk!(b"mtime moves after pwrite", moved as isize, 1);
    close(fd);
    // chmod
    for _ in 0..4 { ps_stat(ps_p(&mut b[1], base, b"/f"), 0, &mut st); }
    chmod(ps_p(&mut b[1], base, b"/f") as *const u8, 0o600);
    chk!(b"stat after chmod", ps_stat(ps_p(&mut b[1], base, b"/f"), 0, &mut st), 0);
    chk!(b"mode 0600", (ps_mode(&st) & 0o7777) as isize, 0o600);
    // missing -> created -> removed -> missing
    for _ in 0..4 { chk!(b"missing g", ps_stat(ps_p(&mut b[1], base, b"/g"), 0, &mut st), -2); }
    let fd = open(ps_p(&mut b[1], base, b"/g") as *const u8, O_CREAT | O_WRONLY, 0o644);
    if fd >= 0 { close(fd); }
    chk!(b"g after create", ps_stat(ps_p(&mut b[1], base, b"/g"), 0, &mut st), 0);
    for _ in 0..4 { ps_stat(ps_p(&mut b[1], base, b"/g"), 0, &mut st); }
    syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/g"), 0);
    chk!(b"g after unlink", ps_stat(ps_p(&mut b[1], base, b"/g"), 0, &mut st), -2);
    // rename: old name vanishes, new name appears, same inode
    ps_stat(ps_p(&mut b[1], base, b"/f"), 0, &mut st);
    let ino = ps_ino(&st);
    for _ in 0..3 { ps_stat(ps_p(&mut b[1], base, b"/h"), 0, &mut st); }
    chk!(b"rename f h", syscall4(SYS_RENAMEAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/f"), AT_FDCWD as usize, ps_p(&mut b[2], base, b"/h")) as isize, 0);
    chk!(b"f gone", ps_stat(ps_p(&mut b[1], base, b"/f"), 0, &mut st), -2);
    chk!(b"h there", ps_stat(ps_p(&mut b[2], base, b"/h"), 0, &mut st), 0);
    chk!(b"same ino", (ps_ino(&st) == ino) as isize, 1);
    // a directory made over a cached negative
    for _ in 0..3 { ps_stat(ps_p(&mut b[1], base, b"/d"), 0, &mut st); }
    mkdir(ps_p(&mut b[1], base, b"/d") as *const u8, 0o755);
    chk!(b"d after mkdir", ps_stat(ps_p(&mut b[1], base, b"/d"), 0, &mut st), 0);
    chk!(b"d is dir", (ps_mode(&st) & 0o170000) as isize, 0o040000);
    syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/d"), 0x200);
    chk!(b"d after rmdir", ps_stat(ps_p(&mut b[1], base, b"/d"), 0, &mut st), -2);
    syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/h"), 0);
    syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, ps_p(&mut b[0], base, b""), 0x200);
    report(name, ok)
}

unsafe fn ps_fail(tag: &[u8], what: &[u8], got: isize) {
    let mut l = [0u8; 112];
    let mut n = 0;
    for &c in b"  " { l[n] = c; n += 1; }
    for &c in tag { l[n] = c; n += 1; }
    for &c in b" FAIL " { l[n] = c; n += 1; }
    for &c in what { if n < 80 { l[n] = c; n += 1; } }
    for &c in b" got=" { l[n] = c; n += 1; }
    let mut v = got; if v < 0 { l[n] = b'-'; n += 1; v = -v; }
    let mut d = [0u8; 20]; let mut k = 0; if v == 0 { d[0] = b'0'; k = 1; }
    while v > 0 { d[k] = b'0' + (v % 10) as u8; v /= 10; k += 1; }
    while k > 0 { k -= 1; l[n] = d[k]; n += 1; }
    l[n] = b'\n'; n += 1;
    write(STDOUT_FILENO, l.as_ptr(), n);
}

/// A missing name below a directory only root can search: root's stats fill the (negative) memo, the unprivileged
/// caller must still get EACCES, not the cached ENOENT.
unsafe fn test_vfast_perm(root: &[u8], name: &[u8]) -> bool {
    let mut ok = true;
    let mut b = [[0u8; 128]; 2];
    let mut st = [0u8; 256];
    let mut r0 = [0u8; 96];
    let mut n = 0;
    for &c in root { r0[n] = c; n += 1; }
    for &c in b"/vfp" { r0[n] = c; n += 1; }
    let base = &r0[..n];
    let dir = ps_p(&mut b[0], base, b"");
    let x = ps_p(&mut b[1], base, b"/x");
    rmdir(dir as *const u8);
    if mkdir(dir as *const u8, 0o700) < 0 { return report(name, false); }
    for round in 0..6 { if ps_stat(x, 0, &mut st) != -2 { ok = false; ps_fail(b"perm", b"root sees ENOENT", round); } }
    let pid = fork();
    if pid < 0 { rmdir(dir as *const u8); return report(name, false); }
    if pid == 0 {
        if setuid(1000) != 0 { exit(2); }
        let mut st = [0u8; 256];
        let mut bad = 0;
        for _ in 0..6 { if ps_stat(x, 0, &mut st) != -13 { bad += 1; } }
        exit(if bad == 0 { 0 } else { 1 });
    }
    let mut stt = -1i32;
    wait4(pid, &mut stt as *mut i32, 0, core::ptr::null_mut());
    if stt != 0 { ok = false; ps_fail(b"perm", b"uid 1000 did not get EACCES", stt as isize); }
    rmdir(dir as *const u8);
    report(name, ok)
}

/// Mount / umount storm: a child stats `<root>/vfm/x` in a loop while the parent mounts a tmpfs over `<root>/vfm`
/// (the name appears), unmounts it (the name goes), many times, checking its own stat after every step. A route
/// memo that outlives a mount or an umount shows up as a wrong answer in the parent (or a vfs.fast=2 mismatch).
unsafe fn test_vfast_storm(root: &[u8], name: &[u8]) -> bool {
    let mut ok = true;
    let mut b = [[0u8; 128]; 2];
    let mut st = [0u8; 256];
    let mut r0 = [0u8; 96];
    let mut n = 0;
    for &c in root { r0[n] = c; n += 1; }
    for &c in b"/vfm" { r0[n] = c; n += 1; }
    let base = &r0[..n];
    let dir = ps_p(&mut b[0], base, b"");
    let x = ps_p(&mut b[1], base, b"/x");
    mkdir(dir as *const u8, 0o755);
    let pid = if KNOB_STORM_FORK { fork() } else { 0 };
    if pid < 0 { return report(name, false); }
    if pid == 0 && KNOB_STORM_FORK {
        let mut bad = 0u32;
        let mut st = [0u8; 256];
        for _ in 0..30000 {
            let r = ps_stat(x, 0, &mut st);
            if r != 0 && r != -2 { bad += 1; }
        }
        exit(if bad == 0 { 0 } else { 1 });
    }
    for round in 0..KNOB_STORM_ROUNDS as isize {
        for _ in 0..3 { if ps_stat(x, 0, &mut st) != -2 { ok = false; ps_fail(b"storm", b"x before mount", round); } }
        if syscall5(SYS_MOUNT_RAW, b"tmpfs\0".as_ptr() as usize, dir, b"tmpfs\0".as_ptr() as usize, 0, 0) != 0 { ok = false; ps_fail(b"storm", b"mount", round); break; }
        let fd = open(x as *const u8, O_CREAT | O_WRONLY, 0o644);
        let cerr = if fd < 0 { get_errno() as isize } else { 0 };
        if fd >= 0 { close(fd); }
        for _ in 0..3 {
            let r = ps_stat(x, 0, &mut st);
            if r != 0 {
                ok = false;
                ps_fail(b"storm", b"x on mount", round);
                print_str_num(b"  storm detail: stat result (-errno) ", r);
                print_str_num(b"  storm detail: create fd ", fd as isize);
                print_str_num(b"  storm detail: create errno ", cerr);
                print_str_num(b"  storm detail: stat dev (st_dev) ", core::ptr::read_unaligned(st.as_ptr() as *const u64) as isize);
                storm_dump_mountinfo();
            }
        }
        if syscall2(SYS_UMOUNT2, dir, 0) != 0 { ok = false; ps_fail(b"storm", b"umount", round); break; }
        for _ in 0..3 { if ps_stat(x, 0, &mut st) != -2 { ok = false; ps_fail(b"storm", b"x after umount", round); } }
    }
    if KNOB_STORM_FORK {
        let mut stt = -1i32;
        wait4(pid, &mut stt as *mut i32, 0, core::ptr::null_mut());
        if stt != 0 { ok = false; ps_fail(b"storm", b"child saw a bad stat", stt as isize); }
    }
    rmdir(dir as *const u8);
    report(name, ok)
}

/// One open of `path` for reading: its first byte, or the negative errno.
unsafe fn first_byte(path: usize) -> isize {
    let fd = open(path as *const u8, O_RDONLY, 0);
    if fd < 0 { return -(get_errno() as isize); }
    let mut c = [0u8; 1];
    let r = read(fd, c.as_mut_ptr(), 1);
    close(fd);
    if r == 1 { c[0] as isize } else { -1000 }
}

/// A repeated open must see what changed since the last one: the file removed, made again or replaced by a rename, and another
/// file at the same path because a filesystem was mounted on the directory or taken away. (The knob vfs.fast remembers the way
/// from a path to its mount; the checks hold with it off too.)
unsafe fn test_vfast_open(root: &[u8], name: &[u8]) -> bool {
    let mut ok = true;
    let mut b = [[0u8; 128]; 3];
    let mut r0 = [0u8; 96];
    let mut n = 0;
    for &c in root { r0[n] = c; n += 1; }
    for &c in b"/vfo" { r0[n] = c; n += 1; }
    let base = &r0[..n];
    let dir = ps_p(&mut b[0], base, b"");
    let x = ps_p(&mut b[1], base, b"/x");
    let y = ps_p(&mut b[2], base, b"/y");
    macro_rules! chk { ($what:expr, $got:expr, $want:expr) => {
        let g: isize = $got;
        if g != $want { ok = false; ps_fail(b"vfopen", $what, g); }
    } }
    let put = |p: usize, c: u8| -> bool {
        let fd = open(p as *const u8, O_CREAT | O_WRONLY | O_TRUNC, 0o644);
        if fd < 0 { return false; }
        let r = write(fd, &c, 1);
        close(fd);
        r == 1
    };
    unlink(x as *const u8);
    unlink(y as *const u8);
    rmdir(dir as *const u8);
    if mkdir(dir as *const u8, 0o755) < 0 || !put(x, b'a') { return report(name, false); }
    for _ in 0..4 { chk!(b"first file", first_byte(x), b'a' as isize); }
    unlink(x as *const u8);
    for _ in 0..3 { chk!(b"removed", first_byte(x), -2); }
    chk!(b"made again", put(x, b'b') as isize, 1);
    for _ in 0..3 { chk!(b"second file", first_byte(x), b'b' as isize); }
    chk!(b"other file", put(y, b'c') as isize, 1);
    chk!(b"rename", syscall4(SYS_RENAMEAT_PS, AT_FDCWD as usize, y, AT_FDCWD as usize, x) as isize, 0);
    for _ in 0..3 { chk!(b"replaced", first_byte(x), b'c' as isize); }
    for _ in 0..20 {
        if syscall5(SYS_MOUNT_RAW, b"tmpfs\0".as_ptr() as usize, dir, b"tmpfs\0".as_ptr() as usize, 0, 0) != 0 { chk!(b"mount", 1, 0); break; }
        for _ in 0..2 { chk!(b"empty mount", first_byte(x), -2); }
        chk!(b"file on the mount", put(x, b'm') as isize, 1);
        for _ in 0..3 { chk!(b"on the mount", first_byte(x), b'm' as isize); }
        if syscall2(SYS_UMOUNT2, dir, 0) != 0 { chk!(b"umount", 1, 0); break; }
        for _ in 0..3 { chk!(b"after umount", first_byte(x), b'c' as isize); }
    }
    unlink(x as *const u8);
    rmdir(dir as *const u8);
    report(name, ok)
}

/// 700 open file descriptions of one file, each with a lock (F_OFD_SETLK) on a byte of its own: no two may be taken for the same
/// one, and closing one gives back its lock only. More of them than one block of the kernel's table holds.
unsafe fn test_ofd_many() -> bool {
    const N: usize = 700;
    let path = b"/tmp/vt_ofdmany\0";
    let mut fds = [-1i32; N];
    let mut bad = 0isize;
    unlink(path.as_ptr());
    for (i, f) in fds.iter_mut().enumerate() {
        *f = open(path.as_ptr(), O_CREAT | O_RDWR, 0o600);
        if *f < 0 || ofd_lk(*f, 37, F_WRLCK, i as i64, 1, 0).0 != 0 { bad += 1; }
    }
    let probe = open(path.as_ptr(), O_RDWR, 0);
    if probe < 0 { bad += 1; }
    let locked = |i: usize| ofd_lk(probe, 36, F_WRLCK, i as i64, 1, 0).2.l_type != F_UNLCK;
    for i in 0..N { if !locked(i) { bad += 1; } }
    for f in fds.iter().skip(1).step_by(2) { close(*f); }
    for i in 0..N { if locked(i) != (i % 2 == 0) { bad += 1; } }
    for f in fds.iter().step_by(2) { close(*f); }
    for i in 0..N { if locked(i) { bad += 1; } }
    close(probe);
    unlink(path.as_ptr());
    if bad != 0 { ps_fail(b"ofdmany", b"wrong answers", bad); }
    report(b"ofd_many\0", bad == 0)
}

/// Print the /vfm lines of /proc/self/mountinfo (mount id + fs) for the storm's failure detail.
unsafe fn storm_dump_mountinfo() {
    let fd = open(b"/proc/self/mountinfo\0".as_ptr(), O_RDONLY, 0);
    if fd < 0 { puts(b"  storm detail: no mountinfo\0".as_ptr()); return; }
    let mut buf = [0u8; 4096];
    let n = read(fd, buf.as_mut_ptr(), 4096);
    close(fd);
    if n <= 0 { return; }
    for line in buf[..n as usize].split(|&c| c == b'\n') {
        if line.windows(4).any(|w| w == b"/vfm") {
            write(STDOUT_FILENO, b"  storm detail: ".as_ptr(), 16);
            write(STDOUT_FILENO, line.as_ptr(), line.len().min(100));
            write(STDOUT_FILENO, b"\n".as_ptr(), 1);
        }
    }
}

unsafe fn ps_access(p: usize, mode: usize) -> isize { syscall4(SYS_FACCESSAT2, AT_FDCWD as usize, p, mode, 0) as isize }

/// vp4: a missing name is stat'ed / access'ed repeatedly (the negative memo fills), then created by every route
/// (create, mkdir, symlink, link, rename) and removed again: every step must be seen at once. A long name (> 31 B)
/// and a name below a missing directory are covered too.
unsafe fn test_vfast_neg(root: &[u8], name: &[u8]) -> bool {
    let mut ok = true;
    let mut b = [[0u8; 128]; 3];
    let mut st = [0u8; 256];
    let mut r0 = [0u8; 96];
    let mut n = 0;
    for &c in root { r0[n] = c; n += 1; }
    for &c in b"/vp4neg-dir-with-a-longer-name" { r0[n] = c; n += 1; }
    let base = &r0[..n];
    macro_rules! chk { ($what:expr, $got:expr, $want:expr) => {
        let g: isize = $got;
        if g != $want { ok = false; ps_fail(b"vfneg", $what, g); }
    } }
    let rm = |b: &mut [u8; 128], s: &[u8], fl: usize| { syscall3(SYS_UNLINKAT_PS, AT_FDCWD as usize, ps_p(b, base, s), fl); };
    for s in [&b"/f"[..], b"/g", b"/l", b"/h", b"/d/x"] { rm(&mut b[1], s, 0); }
    rm(&mut b[1], b"/d", 0x200); rm(&mut b[1], b"", 0x200);
    if mkdir(ps_p(&mut b[0], base, b"") as *const u8, 0o755) < 0 { return report(name, false); }
    for round in 0..3 {
        for s in [&b"/f"[..], b"/g", b"/l", b"/h", b"/d/x", b"/d"] {
            for _ in 0..4 {
                chk!(b"stat missing", ps_stat(ps_p(&mut b[1], base, s), 0, &mut st), -2);
                chk!(b"lstat missing", ps_stat(ps_p(&mut b[1], base, s), 0x100, &mut st), -2);
                chk!(b"access missing", ps_access(ps_p(&mut b[1], base, s), 0), -2);
                chk!(b"access R missing", ps_access(ps_p(&mut b[1], base, s), 4), -2);
            }
        }
        let fd = open(ps_p(&mut b[1], base, b"/f") as *const u8, O_CREAT | O_RDWR, 0o644);
        chk!(b"create", (fd >= 0) as isize, 1);
        if fd >= 0 { close(fd); }
        chk!(b"stat after create", ps_stat(ps_p(&mut b[1], base, b"/f"), 0, &mut st), 0);
        chk!(b"access after create", ps_access(ps_p(&mut b[1], base, b"/f"), 0), 0);
        chk!(b"link", link(ps_p(&mut b[1], base, b"/f") as *const u8, ps_p(&mut b[2], base, b"/h") as *const u8) as isize, 0);
        chk!(b"stat after link", ps_stat(ps_p(&mut b[1], base, b"/h"), 0, &mut st), 0);
        chk!(b"rename", syscall4(SYS_RENAMEAT_PS, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/f"), AT_FDCWD as usize, ps_p(&mut b[2], base, b"/g")) as isize, 0);
        chk!(b"stat after rename new", ps_stat(ps_p(&mut b[1], base, b"/g"), 0, &mut st), 0);
        chk!(b"access after rename new", ps_access(ps_p(&mut b[1], base, b"/g"), 0), 0);
        chk!(b"stat after rename old", ps_stat(ps_p(&mut b[1], base, b"/f"), 0, &mut st), -2);
        chk!(b"symlink", syscall3(SYS_SYMLINKAT, b"g\0".as_ptr() as usize, AT_FDCWD as usize, ps_p(&mut b[1], base, b"/l")) as isize, 0);
        chk!(b"stat after symlink", ps_stat(ps_p(&mut b[1], base, b"/l"), 0, &mut st), 0);
        chk!(b"lstat after symlink", ps_stat(ps_p(&mut b[1], base, b"/l"), 0x100, &mut st), 0);
        chk!(b"mkdir", mkdir(ps_p(&mut b[1], base, b"/d") as *const u8, 0o755) as isize, 0);
        chk!(b"stat after mkdir", ps_stat(ps_p(&mut b[1], base, b"/d"), 0, &mut st), 0);
        chk!(b"stat d/x still missing", ps_stat(ps_p(&mut b[1], base, b"/d/x"), 0, &mut st), -2);
        let fd = open(ps_p(&mut b[1], base, b"/d/x") as *const u8, O_CREAT | O_RDWR, 0o644);
        if fd >= 0 { close(fd); }
        chk!(b"stat d/x after create", ps_stat(ps_p(&mut b[1], base, b"/d/x"), 0, &mut st), 0);
        for s in [&b"/g"[..], b"/l", b"/h", b"/d/x"] { rm(&mut b[1], s, 0); }
        rm(&mut b[1], b"/d", 0x200);
        for s in [&b"/g"[..], b"/l", b"/d/x"] {
            chk!(b"stat after unlink", ps_stat(ps_p(&mut b[1], base, s), 0, &mut st), -2);
            chk!(b"access after unlink", ps_access(ps_p(&mut b[1], base, s), 0), -2);
        }
        let _ = round;
    }
    rm(&mut b[1], b"", 0x200);
    report(name, ok)
}

/// vp4: root primes the negative memo of a name below a 0700 directory; uid 1000 must still get EACCES (stat and access).
unsafe fn test_vfast_neg_perm(dirp: &[u8], name: &[u8]) -> bool {
    let mut ok = true;
    let mut b = [[0u8; 128]; 2];
    let mut st = [0u8; 256];
    let dir = ps_p(&mut b[0], dirp, b"");
    let x = ps_p(&mut b[1], dirp, b"/x");
    rmdir(dir as *const u8);
    if mkdir(dir as *const u8, 0o700) < 0 { return report(name, false); }
    for round in 0..6 {
        if ps_stat(x, 0, &mut st) != -2 { ok = false; ps_fail(b"vfnegp", b"root stat ENOENT", round); }
        if ps_access(x, 0) != -2 { ok = false; ps_fail(b"vfnegp", b"root access ENOENT", round); }
    }
    let pid = fork();
    if pid < 0 { rmdir(dir as *const u8); return report(name, false); }
    if pid == 0 {
        if setuid(1000) != 0 { exit(2); }
        let mut st = [0u8; 256];
        let mut bad = 0;
        for _ in 0..6 { if ps_stat(x, 0, &mut st) != -13 { bad += 1; } if ps_access(x, 0) != -13 { bad += 1; } }
        exit(if bad == 0 { 0 } else { 1 });
    }
    let mut stt = -1i32;
    wait4(pid, &mut stt as *mut i32, 0, core::ptr::null_mut());
    if stt != 0 { ok = false; ps_fail(b"vfnegp", b"uid 1000 did not get EACCES", stt as isize); }
    rmdir(dir as *const u8);
    report(name, ok)
}

/// vp4: a child stat-loops a name while the parent creates and unlinks it 1000 times. Once the parent's create has
/// returned (flag 1 before and after the child's stat), the child must never see ENOENT.
unsafe fn test_vfast_neg_storm(root: &[u8], name: &[u8]) -> bool {
    let mut ok = true;
    let mut b = [[0u8; 128]; 2];
    let mut r0 = [0u8; 96];
    let mut n = 0;
    for &c in root { r0[n] = c; n += 1; }
    for &c in b"/vp4storm" { r0[n] = c; n += 1; }
    let base = &r0[..n];
    let x = ps_p(&mut b[1], base, b"/x");
    unlink(x as *const u8);
    rmdir(ps_p(&mut b[0], base, b"") as *const u8);
    if mkdir(ps_p(&mut b[0], base, b"") as *const u8, 0o755) < 0 { return report(name, false); }
    let sh = mmap(core::ptr::null_mut(), 4096, 3, 0x21, -1, 0) as *mut u32;
    if (sh as isize) < 0 || sh.is_null() { return report(name, false); }
    core::ptr::write_volatile(sh, 0);
    core::ptr::write_volatile(sh.add(1), 0); // parent done
    let pid = fork();
    if pid < 0 { return report(name, false); }
    if pid == 0 {
        let mut st = [0u8; 256];
        let mut bad = 0u32;
        while core::ptr::read_volatile(sh.add(1)) == 0 {
            let f1 = core::ptr::read_volatile(sh);
            let r = ps_stat(x, 0, &mut st);
            let a = ps_access(x, 0);
            let f2 = core::ptr::read_volatile(sh);
            if f1 != 0 && f1 == f2 && (r == -2 || a == -2) { bad += 1; }
        }
        exit(if bad == 0 { 0 } else { 1 });
    }
    for i in 0..1000u32 {
        let fd = open(x as *const u8, O_CREAT | O_RDWR, 0o644);
        if fd < 0 { ok = false; ps_fail(b"vfnegs", b"create", i as isize); break; }
        close(fd);
        core::ptr::write_volatile(sh, i * 2 + 1);
        // let the child stat a few times with the file present
        let mut st = [0u8; 256];
        if ps_stat(x, 0, &mut st) != 0 { ok = false; ps_fail(b"vfnegs", b"parent stat after create", i as isize); }
        core::ptr::write_volatile(sh, 0);
        unlink(x as *const u8);
        if ps_stat(x, 0, &mut st) != -2 { ok = false; ps_fail(b"vfnegs", b"parent stat after unlink", i as isize); }
    }
    core::ptr::write_volatile(sh.add(1), 1);
    let mut stt = -1i32;
    wait4(pid, &mut stt as *mut i32, 0, core::ptr::null_mut());
    if stt != 0 { ok = false; ps_fail(b"vfnegs", b"child saw ENOENT of an existing file", stt as isize); }
    rmdir(ps_p(&mut b[0], base, b"") as *const u8);
    report(name, ok)
}

// ── short counts on a partly unmapped user buffer (lane oomreport) ───────────
//
// Linux copies up to the fault and returns that count; EFAULT only when
// nothing was copied. The buffer is two pages whose second is PROT_NONE and
// the transfer straddles the hole: HOLE bytes before it, TAIL after.

#[cfg(target_arch = "aarch64")] const SYS_MPROTECT_: usize = 226;
#[cfg(target_arch = "x86_64")]  const SYS_MPROTECT_: usize = 10;
#[cfg(target_arch = "aarch64")] const SYS_READV_: usize = 65;
#[cfg(target_arch = "x86_64")]  const SYS_READV_: usize = 19;
#[cfg(target_arch = "aarch64")] const SYS_WRITEV_: usize = 66;
#[cfg(target_arch = "x86_64")]  const SYS_WRITEV_: usize = 20;
const PF_HOLE: usize = 100;
const PF_TAIL: usize = 200;

/// Two anonymous RW pages, the second PROT_NONE. Returns the base.
unsafe fn pf_buf() -> *mut u8 {
    let b = mmap(core::ptr::null_mut(), 8192, 3, 0x22, -1, 0);
    if (b as isize) < 0 || b.is_null() { return core::ptr::null_mut(); }
    for i in 0..4096 { *b.add(i) = (i as u8) ^ 0x5a; }
    if syscall3(SYS_MPROTECT_, b as usize + 4096, 4096, 0) as isize != 0 { munmap(b, 8192); return core::ptr::null_mut(); }
    b
}

unsafe fn pf_chk(ok: &mut bool, what: &[u8], got: isize, want: isize) {
    if got != want {
        *ok = false;
        ps_fail(b"pfault", what, got);
    }
}

unsafe fn test_partial_fault_file(path: &[u8], name: &[u8]) -> bool {
    let b = pf_buf();
    if b.is_null() { return report(name, false); }
    let mut ok = true;
    let p = path.as_ptr();
    unlink(p);
    let fd = open(p, O_CREAT | O_RDWR, 0o644);
    if fd < 0 { munmap(b, 8192); return report(name, false); }
    // file content: 8192 bytes of a pattern
    let mut data = [0u8; 4096];
    for i in 0..4096 { data[i] = pat(i); }
    if write(fd, data.as_ptr(), 4096) != 4096 || write(fd, data.as_ptr(), 4096) != 4096 { ok = false; }
    let start = b.add(4096 - PF_HOLE);
    let total = PF_HOLE + PF_TAIL;

    // read: short count, offset advances by the count, bytes landed
    lseek(fd, 0, 0);
    let r = read(fd, start, total);
    pf_chk(&mut ok, b"read straddling hole", r, PF_HOLE as isize);
    pf_chk(&mut ok, b"read offset after short", lseek(fd, 0, 1) as isize, PF_HOLE as isize);
    let mut same = true;
    for i in 0..PF_HOLE { if *start.add(i) != pat(i) { same = false; } }
    if !same { ok = false; ps_fail(b"pfault", b"read bytes before the hole", 0); }
    // read wholly in the hole: EFAULT
    let r = read(fd, b.add(4096 + 8), 64);
    if r != -1 || get_errno() != EFAULT { ok = false; ps_fail(b"pfault", b"read inside hole is EFAULT", r); }
    // pread
    let r = syscall4(SYS_PREAD64_, fd as usize, start as usize, total, 0) as isize;
    pf_chk(&mut ok, b"pread straddling hole", r, PF_HOLE as isize);
    let r = syscall4(SYS_PREAD64_, fd as usize, b.add(4096) as usize, 64, 0) as isize;
    pf_chk(&mut ok, b"pread inside hole", r, -(EFAULT as isize));
    // readv: one iovec straddling
    let iov = [start as usize, total];
    lseek(fd, 0, 0);
    let r = syscall3(SYS_READV_, fd as usize, iov.as_ptr() as usize, 1) as isize;
    pf_chk(&mut ok, b"readv straddling hole", r, PF_HOLE as isize);

    // write: short count, file grows by the count only
    if syscall2(SYS_FTRUNCATE, fd as usize, 0) as isize != 0 { ok = false; }
    lseek(fd, 0, 0);
    let r = write(fd, start, total);
    pf_chk(&mut ok, b"write straddling hole", r, PF_HOLE as isize);
    pf_chk(&mut ok, b"file size after short write", lseek(fd, 0, 2) as isize, PF_HOLE as isize);
    let r = write(fd, b.add(4096 + 8), 64);
    if r != -1 || get_errno() != EFAULT { ok = false; ps_fail(b"pfault", b"write inside hole is EFAULT", r); }
    let r = syscall4(SYS_PWRITE64_, fd as usize, start as usize, total, 0) as isize;
    pf_chk(&mut ok, b"pwrite straddling hole", r, PF_HOLE as isize);
    let iov = [start as usize, total];
    lseek(fd, 0, 0);
    let r = syscall3(SYS_WRITEV_, fd as usize, iov.as_ptr() as usize, 1) as isize;
    pf_chk(&mut ok, b"writev straddling hole", r, PF_HOLE as isize);

    close(fd);
    unlink(p);
    munmap(b, 8192);
    report(name, ok)
}

unsafe fn test_partial_fault_pipe() -> bool {
    let name = b"partial_fault_pipe\0";
    let b = pf_buf();
    if b.is_null() { return report(name, false); }
    let mut ok = true;
    let mut p = [0i32; 2];
    if pipe(p.as_mut_ptr()) != 0 { munmap(b, 8192); return report(name, false); }
    let start = b.add(4096 - PF_HOLE);
    let total = PF_HOLE + PF_TAIL;
    let src = [0x77u8; 512];
    // read from a pipe holding more than fits: the rest stays queued
    if write(p[1], src.as_ptr(), total) != total as isize { ok = false; }
    let r = read(p[0], start, total);
    pf_chk(&mut ok, b"pipe read straddling hole", r, PF_HOLE as isize);
    let mut rest = [0u8; 512];
    let r = read(p[0], rest.as_mut_ptr(), 512);
    pf_chk(&mut ok, b"pipe bytes left after short read", r, PF_TAIL as isize);
    // wholly in the hole
    if write(p[1], src.as_ptr(), 16) != 16 { ok = false; }
    let r = read(p[0], b.add(4096 + 8), 16);
    if r != -1 || get_errno() != EFAULT { ok = false; ps_fail(b"pfault", b"pipe read inside hole is EFAULT", r); }
    let r = read(p[0], rest.as_mut_ptr(), 512);
    pf_chk(&mut ok, b"pipe keeps data after EFAULT", r, 16);
    // write from a straddling source
    let r = write(p[1], start, total);
    pf_chk(&mut ok, b"pipe write straddling hole", r, PF_HOLE as isize);
    let r = read(p[0], rest.as_mut_ptr(), 512);
    pf_chk(&mut ok, b"pipe holds only the copied bytes", r, PF_HOLE as isize);
    let r = write(p[1], b.add(4096 + 8), 16);
    if r != -1 || get_errno() != EFAULT { ok = false; ps_fail(b"pfault", b"pipe write inside hole is EFAULT", r); }
    close(p[0]); close(p[1]);
    munmap(b, 8192);
    report(name, ok)
}

/// Wait up to `ms` for `pid`; the wstatus, or None after a SIGKILL of a child that is still blocked.
unsafe fn pipe_wait_timeout(pid: i32, ms: u32) -> Option<i32> {
    let mut st: i32 = -1;
    let mut waited = 0;
    while waited < ms {
        if wait4(pid, &mut st as *mut i32, 1 /* WNOHANG */, core::ptr::null_mut()) == pid { return Some(st); }
        usleep(10_000);
        waited += 10;
    }
    syscall2(SYS_KILL_, pid as usize, 9);
    wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
    None
}

unsafe fn pipe_sigpipe_disp(ignore: bool) {
    let mut act = [0u64; 4];
    act[0] = if ignore { 1 } else { 0 };
    syscall4(SYS_RT_SIGACTION_, 13, act.as_ptr() as usize, 0, 8);
}

/// Pipe write with no reader: EPIPE + SIGPIPE (default action kills; SIG_IGN leaves EPIPE only; POLLERR on the
/// write end), also for a writer blocked on a full pipe whose last reader (a forked child holding the end) then exits.
/// Every case runs in a forked child with a timeout, so a writer that blocks forever fails instead of hanging the suite.
unsafe fn test_pipe_epipe(name: &[u8]) -> bool {
    let mut ok = true;
    // which: 0 write after the reader closed, 1 blocked write woken by the last reader exiting; x ignore
    for which in 0..2u32 {
        for ignore in [false, true] {
            let pid = fork();
            if pid == 0 {
                pipe_sigpipe_disp(ignore);
                let mut fds = [0i32; 2];
                if pipe(fds.as_mut_ptr()) != 0 { exit(2); }
                let buf = [0x41u8; 4096];
                if which == 0 {
                    close(fds[0]);
                    if poll1_(fds[1], 4) & 0x8 == 0 { exit(3); } // POLLERR on the write end
                } else {
                    let rd = fork();
                    if rd == 0 { close(fds[1]); usleep(200_000); exit(0); } // the only reader left after the parent closes
                    close(fds[0]);
                }
                let mut r = 0isize;
                let mut total = 0usize;
                while total < 1 << 20 {
                    r = write(fds[1], buf.as_ptr(), buf.len());
                    if r < 0 { break; }
                    total += r as usize;
                }
                // SIG_IGN (or no signal yet): EPIPE after the reader is gone, never a short count forever.
                exit(if r == -1 && get_errno() == EPIPE && (which == 1 || total == 0) { 0 } else { 1 });
            }
            let st = pipe_wait_timeout(pid, 5000);
            let good = match st {
                None => false,
                Some(s) => if ignore { s == 0 } else { (s & 0x7f) == 13 },
            };
            if !good { ok = false; }
        }
    }
    report(name, ok)
}

#[cfg(target_arch = "aarch64")] const SYS_SENDTO_X: usize = 206;
#[cfg(target_arch = "x86_64")]  const SYS_SENDTO_X: usize = 44;
#[cfg(target_arch = "aarch64")] const SYS_SPLICE_X: usize = 76;
#[cfg(target_arch = "x86_64")]  const SYS_SPLICE_X: usize = 275;

/// writev of at most PIPE_BUF to a pipe with no reader (the atomic fast path): SIGPIPE kills by default, SIG_IGN
/// leaves EPIPE; both also for a two-iovec vector. Each case is a forked child with a timeout.
unsafe fn test_writev_sigpipe(name: &[u8]) -> bool {
    let mut ok = true;
    for ignore in [false, true] {
        let pid = fork();
        if pid == 0 {
            pipe_sigpipe_disp(ignore);
            let mut fds = [0i32; 2];
            if pipe(fds.as_mut_ptr()) != 0 { exit(2); }
            close(fds[0]);
            let a = [0x41u8; 100];
            let b = [0x42u8; 200];
            let iov = [[a.as_ptr() as usize, a.len()], [b.as_ptr() as usize, b.len()]];
            let r = syscall3(SYS_WRITEV_, fds[1] as usize, iov.as_ptr() as usize, 2) as isize;
            exit(if r == -(EPIPE as isize) || (r == -1 && get_errno() == EPIPE) { 0 } else { 1 });
        }
        let good = match pipe_wait_timeout(pid, 5000) {
            None => false,
            Some(s) => if ignore { s == 0 } else { (s & 0x7f) == 13 },
        };
        if !good { ok = false; }
    }
    report(name, ok)
}

/// Stream socket whose peer is gone: write and send raise SIGPIPE; send with MSG_NOSIGNAL (0x4000) does not
/// (EPIPE only). splice(2) from a pipe into it raises it like a write. A datagram or seqpacket pair never raises it, and
/// the seqpacket one still answers EPIPE.
unsafe fn test_socket_sigpipe(name: &[u8]) -> bool {
    let mut ok = true;
    // mode: 0 write, 1 send flags 0, 2 send MSG_NOSIGNAL, 3 stream writev, 4 splice, 5 splice with SIGPIPE ignored
    for mode in 0..6u32 {
        let pid = fork();
        if pid == 0 {
            pipe_sigpipe_disp(mode == 5);
            let mut sv = [0i32; 2];
            if syscall4(SYS_SOCKETPAIR_, 1, 1, 0, sv.as_mut_ptr() as usize) != 0 { exit(2); }
            close(sv[1]);
            let buf = [0x41u8; 64];
            let r = match mode {
                0 => write(sv[0], buf.as_ptr(), buf.len()),
                1 => syscall6(SYS_SENDTO_X, sv[0] as usize, buf.as_ptr() as usize, buf.len(), 0, 0, 0) as isize,
                2 => syscall6(SYS_SENDTO_X, sv[0] as usize, buf.as_ptr() as usize, buf.len(), 0x4000, 0, 0) as isize,
                4 | 5 => {
                    let mut p = [0i32; 2];
                    if pipe(p.as_mut_ptr()) != 0 || write(p[1], buf.as_ptr(), buf.len()) != buf.len() as isize { exit(3); }
                    syscall6(SYS_SPLICE_X, p[0] as usize, 0, sv[0] as usize, 0, buf.len(), 0) as isize
                }
                _ => { let iov = [[buf.as_ptr() as usize, buf.len()]]; syscall3(SYS_WRITEV_, sv[0] as usize, iov.as_ptr() as usize, 1) as isize }
            };
            exit(if r == -(EPIPE as isize) || (r == -1 && get_errno() == EPIPE) { 0 } else { 1 });
        }
        let good = match pipe_wait_timeout(pid, 5000) {
            None => false,
            Some(s) => if mode == 2 || mode == 5 { s == 0 } else { (s & 0x7f) == 13 },
        };
        if !good { ok = false; }
    }
    // datagram (2) and seqpacket (5) pairs, peer closed: no signal, and EPIPE from the seqpacket one
    for ty in [2usize, 5] {
        let pid = fork();
        if pid == 0 {
            pipe_sigpipe_disp(false);
            let mut sv = [0i32; 2];
            if syscall4(SYS_SOCKETPAIR_, 1, ty, 0, sv.as_mut_ptr() as usize) != 0 { exit(2); }
            close(sv[1]);
            let buf = [0x41u8; 64];
            let r = write(sv[0], buf.as_ptr(), buf.len());
            let epipe = r == -(EPIPE as isize) || (r == -1 && get_errno() == EPIPE);
            exit(if ty == 2 || epipe { 0 } else { 1 });
        }
        if !matches!(pipe_wait_timeout(pid, 5000), Some(0)) { ok = false; }
    }
    report(name, ok)
}

#[cfg(target_arch = "x86_64")]  mod nrfd { pub const READ: usize = 0; pub const CLOSE: usize = 3; pub const FCNTL: usize = 72; pub const DUP3: usize = 292; pub const PIPE2: usize = 293; pub const PPOLL: usize = 271; pub const O_DIRECT: usize = 0o40000; }
#[cfg(target_arch = "aarch64")] mod nrfd { pub const READ: usize = 63; pub const CLOSE: usize = 57; pub const FCNTL: usize = 25; pub const DUP3: usize = 24; pub const PIPE2: usize = 59; pub const PPOLL: usize = 73; pub const O_DIRECT: usize = 0o200000; }

/// Descriptors, dup3/pipe2 flags and the F_DUPFD minimum are C ints: the upper half of the register does not count, and a
/// negative number is an error, never "any free descriptor". The same for a pipe end and a socket.
unsafe fn test_fd_int_args(name: &[u8]) -> bool {
    use nrfd::*;
    const UP: usize = 1 << 32;
    const NEG: usize = usize::MAX;       // -1 as a 64-bit value
    const NEG32: usize = 0xffff_ffff;    // -1 in the low half only
    const CLOEXEC: usize = 0x80000;
    let mut bad = 0;
    let mut want = |what: &[u8], got: isize, w: isize| {
        if got == w { return; }
        bad += 1;
        write(1, b"  fd_int_args: ".as_ptr(), 15); write(1, what.as_ptr(), what.len()); write(1, b" differs\n".as_ptr(), 9);
    };
    let (mut p, mut sv) = ([0i32; 2], [0i32; 2]);
    if pipe(p.as_mut_ptr()) != 0 || syscall4(SYS_SOCKETPAIR_, 1, 1, 0, sv.as_mut_ptr() as usize) != 0 { return report(name, false); }
    let free = dup(p[0]);
    close(free);
    for fd in [p[0] as usize, sv[0] as usize] {
        for neg in [NEG, NEG32, UP | NEG32 - 1] {
            want(b"dup3 onto a negative number", syscall3(DUP3, fd, neg, 0), -9);
            want(b"dup3 of a negative number", syscall3(DUP3, neg, 200, 0), -9);
            want(b"F_DUPFD from a negative number", syscall3(FCNTL, fd, 0, neg), -22);
            want(b"close of a negative number", syscall1(CLOSE, neg), -9);
            #[cfg(target_arch = "x86_64")]
            {
                want(b"dup2 onto a negative number", syscall2(33, fd, neg), -9);
                want(b"dup2 of a negative number onto itself", syscall2(33, neg, neg), -9);
            }
        }
        want(b"dup3 onto itself", syscall3(DUP3, fd, fd, 0), -22);
        want(b"dup3 with an unknown flag", syscall3(DUP3, fd, 200, 1), -22);
        #[cfg(target_arch = "x86_64")]
        want(b"dup2 onto itself", syscall2(33, UP | fd, fd), fd as isize);
        want(b"dup3 with upper halves", syscall3(DUP3, UP | fd, UP | 200, UP | CLOEXEC), 200);
        want(b"F_GETFD", syscall3(FCNTL, UP | 200, UP | 1, 0), 1);
        want(b"F_DUPFD with upper halves", syscall3(FCNTL, UP | 200, UP, UP | 300), 300);
        want(b"close with an upper half", syscall1(CLOSE, UP | 200), 0);
        want(b"close with an upper half (2)", syscall1(CLOSE, UP | 300), 0);
        want(b"F_DUPFD of a closed descriptor", syscall3(FCNTL, 200, 0, NEG), -9);
    }
    let mut q = [0i32; 2];
    want(b"pipe2 with an unknown flag", syscall2(PIPE2, q.as_mut_ptr() as usize, 1), -22);
    want(b"pipe2", syscall2(PIPE2, q.as_mut_ptr() as usize, UP | CLOEXEC | 0o4000 | O_DIRECT), 0);
    want(b"pipe2's read end", syscall3(READ, UP | q[0] as usize, q.as_mut_ptr() as usize, 1), -11);
    close(q[0]); close(q[1]);
    // struct pollfd: a negative fd is passed over, its revents are cleared
    let mut pf = [-1i32, -1, i32::MIN, -1];
    let ts = [0i64; 2];
    want(b"ppoll of negative numbers", syscall5(PPOLL, pf.as_mut_ptr() as usize, UP | 2, ts.as_ptr() as usize, 0, 0), 0);
    want(b"revents of a negative number", (pf[1] >> 16 | pf[3] >> 16) as isize, 0);
    // nothing above left a descriptor behind
    want(b"lowest free descriptor", dup(p[0]) as isize, free as isize);
    for f in [free, p[0], p[1], sv[0], sv[1]] { close(f); }
    report(name, bad == 0)
}
