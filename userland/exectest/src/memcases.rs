//! memcases — /proc/<pid>/mem, process_vm_readv(2) and process_vm_writev(2), run with the ptrace cases (`exectest ptrace <scope>`):
//! who gets at the memory of another process, what each way may do with pages the process itself may not use, and what is left
//! of an open file after its process executed or exited.

use super::*;
use super::tracecases::*;

const EPERM: i64 = -1;
const EACCES: i64 = -13;
const EFAULT: i64 = -14;
const ENOSYS: i64 = -38;

#[cfg(target_arch = "x86_64")]
mod nr { pub const PREAD: i64 = 17; pub const PWRITE: i64 = 18; pub const OPENAT: i64 = 257; pub const READV: i64 = 310; pub const WRITEV: i64 = 311; }
#[cfg(target_arch = "aarch64")]
mod nr { pub const PREAD: i64 = 67; pub const PWRITE: i64 = 68; pub const OPENAT: i64 = 56; pub const READV: i64 = 270; pub const WRITEV: i64 = 271; }

type Iov = [i64; 2];

unsafe fn vm(write: bool, pid: pid_t, local: &[Iov], remote: &[Iov], flags: i64) -> i64 {
    syscall(if write { nr::WRITEV } else { nr::READV }, pid as i64, local.as_ptr(), local.len() as i64, remote.as_ptr(), remote.len() as i64, flags)
}
/// One buffer on each side.
unsafe fn get(pid: pid_t, at: i64, b: &mut [u8]) -> i64 { vm(false, pid, &[[b.as_mut_ptr() as i64, b.len() as i64]], &[[at, b.len() as i64]], 0) }
unsafe fn put(pid: pid_t, at: i64, b: &[u8]) -> i64 { vm(true, pid, &[[b.as_ptr() as i64, b.len() as i64]], &[[at, b.len() as i64]], 0) }

/// Opens /proc/<pid>/mem to read and write: the descriptor or -errno.
unsafe fn mem_of(pid: pid_t) -> i64 {
    let mut p = [0u8; 32];
    p[..6].copy_from_slice(b"/proc/");
    let (mut n, mut div) = (6, 1);
    while pid / div >= 10 { div *= 10; }
    while div > 0 { p[n] = b'0' + (pid / div % 10) as u8; n += 1; div /= 10; }
    p[n..n + 4].copy_from_slice(b"/mem");
    syscall(nr::OPENAT, -100i64, p.as_ptr(), 2i64, 0i64)
}
unsafe fn pread(fd: i64, b: &mut [u8], at: i64) -> i64 { syscall(nr::PREAD, fd, b.as_mut_ptr(), b.len() as i64, at) }
unsafe fn pwrite(fd: i64, b: &[u8], at: i64) -> i64 { syscall(nr::PWRITE, fd, b.as_ptr(), b.len() as i64, at) }

/// Four pages: to read and write, to read, without rights, and a hole. The first three begin with 1, 2 and 3, the rest is 0.
unsafe fn pages() -> i64 {
    let a = mmap(core::ptr::null_mut(), 16384, 3, 0x22, -1, 0) as i64;
    if a == -1 { return 0; }
    for i in 0..3 { *((a + i * 4096) as *mut u8) = 1 + i as u8; }
    if mprotect((a + 4096) as *mut _, 4096, 1) != 0 || mprotect((a + 8192) as *mut _, 4096, 0) != 0 || munmap((a + 12288) as *mut _, 4096) != 0 { return 0; }
    a
}

/// With the rights of the pages: a page that forbids it ends the transfer, and the part before it counts.
unsafe fn vm_moves() -> c_int {
    let a = pages();
    let c = target(as_is);
    step!(1, a != 0 && c > 0);
    let mut b = [9u8; 8192];
    step!(2, get(c, a, &mut b[..4]) == 4 && b[..5] == [1, 0, 0, 0, 9]);
    step!(3, put(c, a, b"other") == 5 && *(a as *const u8) == 1 && get(c, a, &mut b[..6]) == 6 && b[..6] == *b"other\0");
    step!(4, get(c, a + 4088, &mut b[..4112]) == 4104 && b[8] == 2);
    step!(5, get(c, a + 8192, &mut b[..1]) == EFAULT && get(c, a + 12288, &mut b[..1]) == EFAULT && get(c, 0, &mut b[..1]) == EFAULT);
    step!(6, put(c, a + 4088, &b[..16]) == 8 && put(c, a + 4096, &b[..1]) == EFAULT && put(c, a + 8192, &b[..1]) == EFAULT);
    // Pieces of different sizes on the two sides, also empty ones.
    step!(7, put(c, a + 16, b"abcdefgh") == 8);
    let l = b.as_mut_ptr() as i64;
    b[..32].fill(9);
    step!(8, vm(false, c, &[[l, 3], [8, 0], [l + 10, 9]], &[[a + 16, 4], [a, 0], [a + 22, 2]], 0) == 6);
    step!(9, b[..4] == *b"abc\x09" && b[10..14] == *b"dgh\x09");
    // More room on the other side than here, and a buffer of the caller that ends in a hole.
    step!(10, vm(false, c, &[[l, 2]], &[[a + 16, 8]], 0) == 2);
    step!(11, vm(false, c, &[[a + 4096, 8]], &[[a + 16, 8]], 0) == EFAULT && vm(true, c, &[[a + 8192, 8]], &[[a + 16, 8]], 0) == EFAULT);
    step!(12, get(getpid(), a, &mut b[..1]) == 1 && b[0] == 1);
    0
}

unsafe fn vm_arguments() -> c_int {
    let a = pages();
    let c = target(as_is);
    step!(1, a != 0 && c > 0);
    let mut b = [0u8; 8];
    let l = [[b.as_mut_ptr() as i64, 8]];
    let r = [[a, 8]];
    step!(2, vm(false, c, &l, &r, 1) == EINVAL && vm(true, c, &l, &r, 1) == EINVAL);
    step!(3, vm(false, c, &[[l[0][0], -1]], &r, 0) == EINVAL && vm(false, c, &l, &[[a, -1]], 0) == EINVAL);
    let many = [[a, 0i64]; 1025];
    step!(4, vm(false, c, &many, &r, 0) == EINVAL && vm(false, c, &l, &many, 0) == EINVAL && vm(false, c, &many[1..], &r, 0) == 0);
    step!(5, vm(false, c, &[], &r, 0) == 0 && vm(false, c, &l, &[], 0) == 0);
    step!(6, syscall(nr::READV, c as i64, 8i64, 1i64, r.as_ptr(), 1i64, 0i64) == EFAULT && syscall(nr::READV, c as i64, l.as_ptr(), 1i64, 8i64, 1i64, 0i64) == EFAULT);
    step!(7, vm(false, c, &[[-4096, 8]], &r, 0) == EFAULT && vm(false, c, &l, &[[-4096, 8]], 0) == EFAULT && vm(false, c, &l, &[[i64::MIN, 8]], 0) == EFAULT);
    step!(8, vm(false, 0, &l, &r, 0) == ESRCH && vm(false, -1, &l, &r, 0) == ESRCH && vm(false, i32::MAX, &l, &r, 0) == ESRCH);
    0
}

/// Whatever the rights of the pages; a private page is written as the process's own copy.
unsafe fn mem_moves() -> c_int {
    // Before `pages`, whose hole a later mapping could fill.
    let shared = mmap(core::ptr::null_mut(), 4096, 3, 0x21, -1, 0) as i64;
    let a = pages();
    step!(1, a != 0 && shared != -1 && mprotect(shared as *mut _, 4096, 1) == 0);
    let c = target(as_is);
    let fd = mem_of(c);
    step!(2, c > 0 && fd >= 0);
    let mut b = [9u8; 16384];
    step!(3, pread(fd, &mut b[..4], a) == 4 && b[..5] == [1, 0, 0, 0, 9]);
    step!(4, pread(fd, &mut b, a) == 12288 && b[0] == 1 && b[4096] == 2 && b[8192] == 3 && b[12288] == 9);
    step!(5, pread(fd, &mut b[..1], a + 12288) == EIO && pread(fd, &mut b[..1], 0) == EIO && pwrite(fd, b"x", a + 12288) == EIO);
    for i in 0..3 {
        step!(10 + i as c_int, pwrite(fd, b"word", a + i * 4096 + 8) == 4 && pread(fd, &mut b[..5], a + i * 4096 + 8) == 5 && b[..5] == *b"word\0");
    }
    step!(6, *((a + 8) as *const u8) == 0 && *((a + 4104) as *const u8) == 0);
    step!(7, pwrite(fd, b"x", shared) == EIO && *(shared as *const u8) == 0);
    // Across the end of a page, and at the position of the open file.
    step!(8, pwrite(fd, b"12345678", a + 4092) == 8 && get(c, a + 4092, &mut b[..8]) == 8 && b[..8] == *b"12345678");
    step!(9, lseek(fd as c_int, a + 4096, 0) == a + 4096 && read(fd as c_int, b.as_mut_ptr(), 2) == 2 && b[..2] == *b"56" && read(fd as c_int, b.as_mut_ptr(), 2) == 2 && b[..2] == *b"78");
    // Oneself.
    let own = mem_of(getpid());
    step!(20, own >= 0 && pwrite(own, b"mine", a + 4096) == 4 && *((a + 4096) as *const [u8; 4]) == *b"mine");
    0
}

/// The refusals of [`refuse_ids`], and by the scope, for both ways.
unsafe fn mem_refuse(scope: c_int) -> c_int {
    let a = pages();
    let who: [unsafe fn() -> bool; 6] = [as_is, other_user, saved_root, effective_root, not_dumpable, keeps_caps];
    let mut pids = [0; 6];
    for (i, w) in who.iter().enumerate() { pids[i] = target(*w); step!(1, pids[i] > 0); }
    // Not a descendant of the caller below.
    let far = target(user);
    step!(2, a != 0 && far > 0);
    let c = fork();
    if c == 0 {
        _exit((|| {
            let near = target(user);
            step!(3, near > 0 && user());
            let mut b = [0u8; 1];
            for (i, &p) in pids.iter().enumerate() {
                step!(10 + i as c_int, get(p, a, &mut b) == EPERM && put(p, a, &b) == EPERM);
                step!(20 + i as c_int, mem_of(p) == EACCES);
            }
            step!(4, get(near, a, &mut b) == 1 && b[0] == 1 && mem_of(near) >= 0);
            if scope == 0 { step!(5, get(far, a, &mut b) == 1 && mem_of(far) >= 0); }
            else { step!(6, get(far, a, &mut b) == EPERM && mem_of(far) == EACCES); }
            0
        })());
    }
    let mut st = 0;
    step!(7, waitpid(c, &mut st, 0) == c);
    if wifexited(st) { wexitstatus(st) } else { 98 }
}

/// An open file belongs to the memory it was opened for.
unsafe fn mem_ends() -> c_int {
    let a = pages();
    let c = target(as_is);
    let fd = mem_of(c);
    let mut b = [9u8; 4];
    step!(1, a != 0 && fd >= 0 && pread(fd, &mut b, a) == 4 && kill(c, SIGKILL) == 0);
    // Until the process is a zombie its memory is there or not; then it is gone, though the pid is not.
    let mut left = 500;
    while pread(fd, &mut b, a) != 0 && left > 0 { left -= 1; nap(); }
    step!(2, left > 0 && pwrite(fd, &b, a) == 0 && get(c, a, &mut b) == ESRCH && put(c, a, &b) == ESRCH);
    step!(3, status_of(c) == Some(SIGKILL));
    step!(4, pread(fd, &mut b, a) == 0);
    step!(14, pwrite(fd, &b, a) == 0);
    step!(15, get(c, a, &mut b) == ESRCH);
    step!(16, mem_of(c) == -2);
    // The next program of the process: stopped, so it is there and has memory.
    let mut go: [c_int; 2] = [0; 2];
    step!(5, pipe(go.as_mut_ptr()) == 0);
    let c = fork();
    if c == 0 {
        let mut w = 0u8;
        read(go[0], &mut w, 1);
        let argv = [b"sh\0".as_ptr(), b"-c\0".as_ptr(), b"kill -STOP $$\0".as_ptr(), core::ptr::null()];
        let envp = [core::ptr::null::<u8>()];
        execve(b"/bin/sh\0".as_ptr(), argv.as_ptr(), envp.as_ptr());
        _exit(97);
    }
    let fd = mem_of(c);
    step!(6, fd >= 0 && pread(fd, &mut b, a) == 4 && write(go[1], b"g".as_ptr(), 1) == 1);
    let mut st = 0;
    step!(7, waitpid(c, &mut st, 2) == c && Some(st) == stopped(SIGSTOP));
    let left = pread(fd, &mut b, a) == 0 && pwrite(fd, &b, a) == 0;
    let new = mem_of(c) >= 0;
    kill(c, SIGKILL);
    step!(8, left);
    step!(9, new);
    0
}

pub unsafe fn run_all(scope: c_int) -> c_int {
    let mut f = 0;
    f += case(b"ptrace_vm_moves\0", || unsafe { vm_moves() });
    f += case(b"ptrace_vm_arguments\0", || unsafe { vm_arguments() });
    f += case(b"ptrace_mem_moves\0", || unsafe { mem_moves() });
    f += case(b"ptrace_mem_refuse\0", || unsafe { mem_refuse(scope) });
    f += case(b"ptrace_mem_ends\0", || unsafe { mem_ends() });
    f
}

/// Scope 2 leaves both ways to root, scope 3 to nobody; to look at oneself needs no right.
pub unsafe fn refuse_scope(scope: c_int) -> c_int {
    case(b"ptrace_mem_scope\0", || unsafe {
        let a = pages();
        let c = target(user);
        let mut b = [0u8; 1];
        step!(1, a != 0 && c > 0);
        if scope == 2 { step!(2, get(c, a, &mut b) == 1 && mem_of(c) >= 0); }
        else { step!(3, get(c, a, &mut b) == EPERM && put(c, a, &b) == EPERM && mem_of(c) == EACCES); }
        step!(4, user() && get(c, a, &mut b) == EPERM && put(c, a, &b) == EPERM && mem_of(c) == EACCES);
        step!(5, get(getpid(), a, &mut b) == 1 && b[0] == 1 && mem_of(getpid()) >= 0);
        0
    })
}

/// Without ptrace(2): no system calls, and only one's own memory.
pub unsafe fn off() -> c_int {
    case(b"ptrace_mem_off\0", || unsafe {
        let a = pages();
        let c = target(as_is);
        let mut b = [0u8; 1];
        step!(1, a != 0 && c > 0);
        step!(2, get(c, a, &mut b) == ENOSYS && put(c, a, &b) == ENOSYS && get(getpid(), a, &mut b) == ENOSYS);
        step!(3, mem_of(c) == EACCES);
        let own = mem_of(getpid());
        step!(4, own >= 0 && pread(own, &mut b, a) == 1 && b[0] == 1);
        0
    })
}
