//! `f2fstest umountbusy MNT` (lane f2fsbusy): MNT is an f2fs mount point (not `/`). A plain umount with an open fd, a
//! live MAP_SHARED mapping or a cwd inside is EBUSY, with an open fd or a mapping also when forced;
//! once everything is closed it succeeds (an unreaped child whose cwd was
//! inside does not count), and data stored through a shared mapping (then munmap, close) is on disk after the remount.
//! A failed clean umount lists who holds the mount.

use leandros_libc::*;
use crate::churn::{out, out_dec, path, errno};

const PROT_RW: i32 = 3;
const MAP_SHARED: i32 = 1;
const EBUSY: u64 = 16;
const LEN: usize = 64 * 1024;
/// Of 10 ms: a loaded host takes long for a checkpoint.
const TRIES: usize = 6000;

#[cfg(target_arch = "aarch64")] const NR_WAITID: usize = 95;
#[cfg(target_arch = "aarch64")] const NR_READLINKAT: usize = 78;
#[cfg(target_arch = "aarch64")] const NR_MKNODAT: usize = 33;
#[cfg(target_arch = "aarch64")] const NR_KILL: usize = 129;
#[cfg(not(target_arch = "aarch64"))] const NR_KILL: usize = 62;
#[cfg(not(target_arch = "aarch64"))] const NR_MKNODAT: usize = 259;
#[cfg(not(target_arch = "aarch64"))] const NR_WAITID: usize = 247;
#[cfg(not(target_arch = "aarch64"))] const NR_READLINKAT: usize = 267;
#[cfg(target_arch = "aarch64")] const NR_SOCKETPAIR: usize = 199;
#[cfg(target_arch = "aarch64")] const NR_SENDMSG: usize = 211;
#[cfg(not(target_arch = "aarch64"))] const NR_SOCKETPAIR: usize = 53;
#[cfg(not(target_arch = "aarch64"))] const NR_SENDMSG: usize = 46;

fn below(p: &[u8], mnt: &[u8]) -> bool { p.starts_with(mnt) && (p.len() == mnt.len() || p[mnt.len()] == b'/') }

/// `f` gets every name of directory `dir` (NUL-terminated path) that starts with a digit.
unsafe fn numbered(dir: *const u8, mut f: impl FnMut(&[u8])) {
    let d = open(dir, O_RDONLY, 0);
    if d < 0 { return; }
    let mut b = [0u8; 2048];
    loop {
        let n = getdents64(d, b.as_mut_ptr(), b.len());
        if n <= 0 { break; }
        let mut o = 0usize;
        while o + 19 < n as usize {
            let l = u16::from_le_bytes([b[o + 16], b[o + 17]]) as usize;
            if l == 0 { break; }
            let nm = &b[o + 19..o + l];
            let e = nm.iter().position(|&c| c == 0).unwrap_or(nm.len());
            if nm[0].is_ascii_digit() { f(&nm[..e]); }
            o += l;
        }
    }
    close(d);
}

/// Wait until `pid` sleeps (at most 10 s): the state in /proc/<pid>/stat.
unsafe fn sleeps(pid: i32) -> bool {
    let mut p = [0u8; 40];
    let (mut d, mut n, mut l) = ([0u8; 10], pid as u32, 0);
    while n != 0 { d[l] = b'0' + (n % 10) as u8; n /= 10; l += 1; }
    d[..l].reverse();
    let mut at = 0;
    for part in [&b"/proc/"[..], &d[..l], b"/stat"] { p[at..at + part.len()].copy_from_slice(part); at += part.len(); }
    for _ in 0..10_000 {
        let fd = open(p.as_ptr(), O_RDONLY, 0);
        let mut b = [0u8; 256];
        let n = read(fd, b.as_mut_ptr(), b.len()).max(0) as usize;
        close(fd);
        if let Some(i) = b[..n].iter().rposition(|&c| c == b')') { if b.get(i + 2) == Some(&b'S') { return true; } }
        usleep(1000);
    }
    false
}

/// Print `/proc/<pid>/<what>` when that link points into `mnt`.
unsafe fn link_in(pid: &[u8], what: &[u8], mnt: &[u8]) -> bool {
    let mut p = [0u8; 96];
    let mut l = 0;
    for part in [&b"/proc/"[..], pid, b"/", what] { for &c in part { if l < 95 { p[l] = c; l += 1; } } }
    let mut t = [0u8; 256];
    let n = syscall::syscall4(NR_READLINKAT, -100isize as usize, p.as_ptr() as usize, t.as_mut_ptr() as usize, t.len());
    if n <= 0 || !below(&t[..n as usize], mnt) { return false; }
    out(b"# holder "); out(&p[..l]); out(b" -> "); out(&t[..n as usize]); out(b"\n");
    true
}

unsafe fn holders(mnt: &[u8]) {
    let mut any = false;
    numbered(b"/proc\0".as_ptr(), |pid| {
        any |= link_in(pid, b"cwd", mnt);
        any |= link_in(pid, b"root", mnt);
        let mut d = [0u8; 40];
        let mut l = 0;
        for part in [&b"/proc/"[..], pid, b"/fd"] { for &c in part { if l < 39 { d[l] = c; l += 1; } } }
        numbered(d.as_ptr(), |fd| {
            let mut w = [0u8; 24];
            w[..3].copy_from_slice(b"fd/");
            let n = fd.len().min(20);
            w[3..3 + n].copy_from_slice(&fd[..n]);
            any |= link_in(pid, &w[..3 + n], mnt);
        });
    });
    if !any { out(b"# no cwd, root or fd inside the mount in /proc: a mapping, an overlay layer pin or a leaked open file\n"); }
}

fn pat(i: usize) -> u8 { (i as u8).wrapping_mul(7) ^ 0xA5 }

unsafe fn busy(at: &[u8]) -> bool { umount2(at.as_ptr(), 0) == -1 && errno() == EBUSY }
/// Unmount `at` (NUL-terminated) as soon as nobody uses it, at most a minute from now.
unsafe fn gone(at: &[u8]) -> bool {
    for _ in 0..TRIES {
        if umount2(at.as_ptr(), 0) == 0 { return true; }
        if errno() != EBUSY { return false; }
        usleep(10_000);
    }
    false
}
unsafe fn mounted(dev: &[u8], at: &[u8]) -> bool { mount(dev.as_ptr(), at.as_ptr(), b"f2fs\0".as_ptr(), 0, core::ptr::null()) == 0 }
unsafe fn end(kid: i32) { syscall::syscall4(NR_KILL, kid as usize, 9, 0, 0); wait4(kid, core::ptr::null_mut(), 0, core::ptr::null_mut()); }

/// Send descriptor `fd` over the socket `to`.
unsafe fn send_fd(to: i32, fd: i32) -> bool {
    let b = [b'x'];
    let iov = [b.as_ptr() as u64, 1];
    // cmsghdr: length, SOL_SOCKET, SCM_RIGHTS.
    let c = [20u64, 1 | 1 << 32, fd as u32 as u64];
    let m = [0u64, 0, iov.as_ptr() as u64, 1, c.as_ptr() as u64, 24, 0];
    syscall::syscall4(NR_SENDMSG, to as usize, m.as_ptr() as usize, 0, 0) == 1
}

/// `f2fstest umountbusy_exec /`: says that it runs, and waits to be killed.
pub unsafe fn after_exec() -> i32 { write(1, b"x".as_ptr(), 1); loop { usleep(1_000_000); } }

/// An open FIFO keeps the mount it was opened through in use, once per description, until the last descriptor is gone. `ff`: a FIFO on
/// the volume `dev`, which is mounted at `mp`. Returns what is wrong.
unsafe fn fifo_open(dev: &[u8], mp: &[u8], ff: *const u8) -> Option<&'static [u8]> {
    macro_rules! must { ($e:expr, $s:literal) => { if !$e { return Some($s); } } }
    macro_rules! free { ($s:literal) => { must!(gone(mp), $s); must!(mounted(dev, mp), b"mount again"); } }
    // The ways to open one that do not wait.
    let fd = open(ff, O_RDONLY | O_NONBLOCK, 0);
    must!(fd >= 0 && busy(mp), b"nonblocking reader not EBUSY");
    close(fd);
    free!(b"nonblocking reader closed");
    let fd = open(ff, O_RDWR, 0);
    must!(fd >= 0 && busy(mp), b"O_RDWR not EBUSY");
    let r = open(ff, O_RDONLY, 0);
    close(fd);
    must!(r >= 0 && busy(mp), b"reader with a peer not EBUSY");
    close(r);
    free!(b"reader with a peer closed");
    // One that waited, and has its descriptor now.
    let kid = fork();
    if kid == 0 { let w = open(ff, O_WRONLY, 0); write(w, b"x".as_ptr(), 1); loop { usleep(1_000_000); } }
    let waits = kid > 0 && sleeps(kid);
    let (r, mut b) = (open(ff, O_RDONLY, 0), [0u8]);
    let got = read(r, b.as_mut_ptr(), 1);
    close(r);
    let held = busy(mp);
    if kid > 0 { end(kid); }
    must!(waits && got == 1 && held, b"writer that waited not EBUSY");
    free!(b"writer that waited killed");
    // Copies of a descriptor.
    let fd = open(ff, O_RDWR, 0);
    let d = dup(fd);
    close(fd);
    must!(d >= 0 && busy(mp), b"dup not EBUSY");
    close(d);
    free!(b"dup closed");
    let fd = open(ff, O_RDWR, 0);
    let mut own = *b"/proc/self/fd/\0\0\0\0";
    if fd >= 10 { own[14] = b'0' + (fd / 10 % 10) as u8; own[15] = b'0' + (fd % 10) as u8; } else { own[14] = b'0' + fd.max(0) as u8; }
    let again = open(own.as_ptr(), O_RDWR, 0);
    close(fd);
    must!(again >= 0 && busy(mp), b"opened again by /proc/self/fd not EBUSY");
    close(again);
    free!(b"opened again by /proc/self/fd, closed");
    let fd = open(ff, O_RDWR, 0);
    let kid = fork();
    if kid == 0 { loop { usleep(1_000_000); } }
    close(fd);
    let held = busy(mp);
    if kid > 0 { end(kid); }
    must!(kid > 0 && held, b"inherited descriptor not EBUSY");
    free!(b"heir killed");
    let mut s = [0i32; 2];
    must!(syscall::syscall4(NR_SOCKETPAIR, 1, 1, 0, s.as_mut_ptr() as usize) == 0, b"socketpair");
    let fd = open(ff, O_RDWR, 0);
    must!(send_fd(s[0], fd), b"descriptor sent");
    close(fd);
    must!(busy(mp), b"descriptor on its way not EBUSY");
    close(s[0]); close(s[1]);
    free!(b"descriptor on its way dropped");
    // Closed by an exec: free while the new program runs.
    let (mut go, mut up) = ([0i32; 2], [0i32; 2]);
    must!(pipe(go.as_mut_ptr()) == 0 && pipe(up.as_mut_ptr()) == 0, b"pipe");
    let fd = open(ff, O_RDWR | O_CLOEXEC, 0);
    let kid = fork();
    if kid == 0 {
        read(go[0], b.as_mut_ptr(), 1);
        dup3(up[1], 1, 0);
        let a = [b"f2fstest\0".as_ptr(), b"umountbusy_exec\0".as_ptr(), b"/\0".as_ptr(), core::ptr::null()];
        execve(b"/proc/self/exe\0".as_ptr(), a.as_ptr(), a[3..].as_ptr());
        exit(1);
    }
    close(fd); close(up[1]);
    let held = busy(mp);
    write(go[1], b"x".as_ptr(), 1);
    let runs = kid > 0 && read(up[0], b.as_mut_ptr(), 1) == 1;
    let left = held && runs && gone(mp);
    if kid > 0 { end(kid); }
    close(go[0]); close(go[1]); close(up[0]);
    must!(held, b"before exec not EBUSY");
    must!(runs, b"exec");
    must!(left, b"closed by exec");
    must!(mounted(dev, mp), b"mount again");
    // Detached with the FIFO open: the FIFO works on, and after its last close the volume can be mounted and unmounted as before.
    let fd = open(ff, O_RDWR, 0);
    must!(fd >= 0 && umount2(mp.as_ptr(), 2) == 0, b"detach");
    b[0] = 0;
    let works = write(fd, b"y".as_ptr(), 1) == 1 && read(fd, b.as_mut_ptr(), 1) == 1 && b[0] == b'y';
    close(fd);
    let mut again = false;
    for _ in 0..TRIES { again = mounted(dev, mp); if again { break; } usleep(10_000); }
    must!(again, b"mount after detach and last close");
    must!(works, b"FIFO of a detached mount");
    free!(b"mounted again after detach");
    // A second mount of the volume: what is open through one of them is not in the way of the other.
    let at2 = b"/tmp/ub_second\0";
    mkdir(at2.as_ptr(), 0o755);
    must!(mounted(dev, at2), b"second mount");
    let two = second(mp, at2, ff);
    if two.is_some() { umount2(at2.as_ptr(), 2); }
    rmdir(at2.as_ptr());
    if two.is_some() { return two; }
    must!(mounted(dev, mp), b"mount again");
    None
}

/// Ends with neither mounted.
unsafe fn second(mp: &[u8], at2: &[u8], ff: *const u8) -> Option<&'static [u8]> {
    let a = open(ff, O_RDONLY | O_NONBLOCK, 0);
    if a < 0 || !busy(mp) { return Some(b"FIFO through the first of two mounts not EBUSY"); }
    close(a);
    let b = open(b"/tmp/ub_second/ub_fifo\0".as_ptr(), O_RDONLY | O_NONBLOCK, 0);
    let mut f = [0u8; 96];
    let l = mp.iter().position(|&c| c == 0).unwrap_or(0);
    f[..l].copy_from_slice(&mp[..l]);
    f[l..l + 8].copy_from_slice(b"/ub_data");
    let file = open(f.as_ptr(), O_RDONLY, 0);
    if b < 0 || file < 0 || !busy(mp) { return Some(b"file in the first mount, FIFO through the second: not EBUSY"); }
    close(file);
    if !gone(mp) { return Some(b"FIFO through the second mount keeps the first"); }
    if !busy(at2) { return Some(b"FIFO through the second mount, now alone: not EBUSY"); }
    close(b);
    if !gone(at2) { return Some(b"second mount, FIFO closed"); }
    None
}

pub unsafe fn umountbusy(mnt: &[u8]) -> i32 {
    let mut mp = [0u8; 64];
    for (i, &c) in mnt.iter().enumerate().take(60) { mp[i] = c; }
    // Block device of the mount (re-mounted below).
    let mut dev = [0u8; 40];
    let mut dl = 0;
    let n = devinfo::mounts_count();
    for i in 0..n.max(0) as usize {
        if let Some(m) = devinfo::mounts_info(i) {
            if m.mountpoint() == mnt && m.fstype() == b"f2fs" {
                let d = m.device();
                if d.first() != Some(&b'/') { for &c in b"/dev/" { dev[dl] = c; dl += 1; } }
                for &c in d { dev[dl] = c; dl += 1; }
            }
        }
    }
    if dl == 0 { out(b"FAIL umountbusy: no f2fs mount at the given dir\n"); return 1; }
    chdir(b"/\0".as_ptr());

    let mut pb = [0u8; 256];
    let f = path(&mut pb, mnt, b"ub_data", None);
    let fd = open(f, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { out(b"FAIL umountbusy open\n"); return 1; }
    let mut buf = [0u8; LEN];
    for i in 0..LEN { buf[i] = pat(i) ^ 0xFF; }
    if write(fd, buf.as_ptr(), LEN) != LEN as isize { out(b"FAIL umountbusy write\n"); return 1; }

    // 1. open fd.
    if umount2(mp.as_ptr(), 0) != -1 || errno() != EBUSY { out(b"FAIL umountbusy: open fd not EBUSY\n"); return 1; }
    // MNT_FORCE (1) does not help a local file system: the volume stays, with the file open.
    if umount2(mp.as_ptr(), 1) != -1 || errno() != EBUSY { out(b"FAIL umountbusy: forced with open fd not EBUSY\n"); return 1; }
    // 2. live shared mapping (fd closed: the mapping alone holds the file).
    let m = mmap(core::ptr::null_mut(), LEN, PROT_RW, MAP_SHARED, fd, 0);
    if m.is_null() || m as isize == -1 { out(b"FAIL umountbusy mmap\n"); return 1; }
    close(fd);
    for i in 0..LEN { core::ptr::write_volatile(m.add(i), pat(i)); }
    if umount2(mp.as_ptr(), 0) != -1 || errno() != EBUSY { out(b"FAIL umountbusy: mapping not EBUSY\n"); return 1; }
    if umount2(mp.as_ptr(), 1) != -1 || errno() != EBUSY { out(b"FAIL umountbusy: forced with mapping not EBUSY\n"); return 1; }
    // Unmapped but still dirty (never msync'd): the umount must write it back.
    munmap(m, LEN);
    // 3. cwd inside.
    if chdir(mp.as_ptr()) != 0 { out(b"FAIL umountbusy chdir\n"); return 1; }
    if umount2(mp.as_ptr(), 0) != -1 || errno() != EBUSY { out(b"FAIL umountbusy: cwd not EBUSY\n"); return 1; }
    chdir(b"/\0".as_ptr());
    // An open that waits for the other end of a FIFO there, until it is killed (4 needs the mount free again).
    let mut fb = [0u8; 256];
    let ff = path(&mut fb, mnt, b"ub_fifo", None);
    unlink(ff);
    if syscall::syscall4(NR_MKNODAT, -100isize as usize, ff as usize, 0o010_644, 0) != 0 { out(b"FAIL umountbusy mkfifo\n"); return 1; }
    let kid = fork();
    if kid == 0 { open(ff, O_RDONLY, 0); exit(0); }
    let waits = kid > 0 && sleeps(kid);
    let r = umount2(mp.as_ptr(), 0);
    let e = errno();
    if kid > 0 { syscall::syscall4(NR_KILL, kid as usize, 9, 0, 0); wait4(kid, core::ptr::null_mut(), 0, core::ptr::null_mut()); }
    if !waits || r != -1 || e != EBUSY { out(b"FAIL umountbusy: open of a FIFO not EBUSY\n"); return 1; }
    if let Some(why) = fifo_open(&dev, &mp, ff) {
        out(b"FAIL umountbusy: open FIFO: "); out(why); out(b" (last errno "); out_dec(errno()); out(b")\n");
        return 1;
    }
    unlink(ff);
    // 4. everything closed, and a child that exited with its cwd inside is not reaped yet (an exited process holds no
    // cwd): umount succeeds, remount, read back.
    let kid = fork();
    if kid == 0 { exit(if chdir(mp.as_ptr()) == 0 { 0 } else { 1 }); }
    let mut si = [0u64; 16];
    // waitid(P_PID, kid, &si, WEXITED | WNOWAIT): leaves the zombie in place.
    if kid < 0 || syscall::syscall5(NR_WAITID, 1, kid as usize, si.as_mut_ptr() as usize, 0x0100_0004, 0) != 0 { out(b"FAIL umountbusy zombie child\n"); return 1; }
    let r = umount2(mp.as_ptr(), 0);
    let e = errno();
    let mut st = 0i32;
    wait4(kid, &mut st, 0, core::ptr::null_mut());
    if st != 0 { out(b"FAIL umountbusy: child chdir\n"); return 1; }
    if r != 0 {
        out(b"FAIL umountbusy: clean umount errno="); out_dec(e);
        out(b" (the kernel log line `[UMOUNT] ... is busy:` names the holder)\n");
        holders(mnt); // at once: a passing holder is gone after the second try
        if umount2(mp.as_ptr(), 0) == 0 { out(b" (an exited, unreaped child held the mount, or a transient holder)\n"); mount(dev.as_ptr(), mp.as_ptr(), b"f2fs\0".as_ptr(), 0, core::ptr::null()); }
        else { out(b" (another process still holds the mount)\n"); holders(mnt); }
        return 1;
    }
    if mount(dev.as_ptr(), mp.as_ptr(), b"f2fs\0".as_ptr(), 0, core::ptr::null()) != 0 {
        out(b"FAIL umountbusy remount errno="); out_dec(errno()); out(b"\n"); return 1;
    }
    let fd = open(f, O_RDWR, 0);
    if fd < 0 { out(b"FAIL umountbusy reopen\n"); return 1; }
    let mut back = [0u8; LEN];
    let got = read(fd, back.as_mut_ptr(), LEN);
    close(fd);
    if got != LEN as isize { out(b"FAIL umountbusy short read\n"); return 1; }
    for i in 0..LEN {
        if back[i] != pat(i) { out(b"FAIL umountbusy: mmap data lost at byte "); out_dec(i as u64); out(b"\n"); return 1; }
    }
    unlink(f);
    out(b"PASS umountbusy\n");
    0
}
