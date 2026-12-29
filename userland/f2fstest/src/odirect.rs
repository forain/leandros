//! `f2fstest odirect DIR` (lane odirect): O_DIRECT on f2fs.
//!
//! Aligned read/write round trip, misaligned EINVAL (offset, length, buffer), hole reads as zeros,
//! write into a hole, short read at EOF, O_APPEND, buffered/direct coherency both ways, direct write
//! then mmap read, a write from a mapping of the same file, a PROT_READ buffer is EFAULT, concurrent fork + direct read of a buffer both
//! processes touch, a truncate racing direct reads, a large (zero-copy size) direct read, statx STATX_DIOALIGN.

use leandros_libc::*;
use leandros_libc::syscall::{syscall3, syscall4, syscall5};
use crate::churn::{out, out_dec, path};
use crate::odreuse::{extents, shared_blocks};

#[cfg(target_arch = "aarch64")]
mod nr { pub const PREAD: usize = 67; pub const PWRITE: usize = 68; pub const MPROTECT: usize = 226; pub const STATX: usize = 291; pub const FSYNC: usize = 82; pub const FTRUNC: usize = 46; pub const FCNTL: usize = 25; pub const MEMFD: usize = 279; }
#[cfg(target_arch = "x86_64")]
mod nr { pub const PREAD: usize = 17; pub const PWRITE: usize = 18; pub const MPROTECT: usize = 10; pub const STATX: usize = 332; pub const FSYNC: usize = 74; pub const FTRUNC: usize = 77; pub const FCNTL: usize = 72; pub const MEMFD: usize = 319; }
#[cfg(target_arch = "aarch64")]
pub(crate) const O_DIRECT: i32 = 0o200000;
#[cfg(target_arch = "x86_64")]
pub(crate) const O_DIRECT: i32 = 0o40000;
#[cfg(target_arch = "aarch64")]
const SYS_SYNC: usize = 81;
#[cfg(target_arch = "x86_64")]
const SYS_SYNC: usize = 162;
#[cfg(target_arch = "aarch64")]
const SYS_FADVISE: usize = 223;
#[cfg(target_arch = "x86_64")]
const SYS_FADVISE: usize = 221;
#[cfg(target_arch = "aarch64")]
const SYS_FALLOCATE: usize = 47;
#[cfg(target_arch = "x86_64")]
const SYS_FALLOCATE: usize = 285;
const EINVAL: isize = -22;
const EFAULT: isize = -14;
const AT_FDCWD: usize = (-100isize) as usize;
const P: usize = 4096;

unsafe fn pread(fd: i32, b: *mut u8, n: usize, off: u64) -> isize { syscall4(nr::PREAD, fd as usize, b as usize, n, off as usize) }
unsafe fn pwrite(fd: i32, b: *const u8, n: usize, off: u64) -> isize { syscall4(nr::PWRITE, fd as usize, b as usize, n, off as usize) }
unsafe fn fsync(fd: i32) { syscall3(nr::FSYNC, fd as usize, 0, 0); }

unsafe fn fail(what: &[u8], v: isize) -> bool {
    out(b"FAIL odirect "); out(what); out(b" got "); 
    if v < 0 { out(b"-"); out_dec((-v) as u64); } else { out_dec(v as u64); }
    out(b"\n"); false
}

/// Page-aligned anonymous buffer of `n` bytes.
unsafe fn abuf(n: usize) -> *mut u8 {
    let p = mmap(core::ptr::null_mut(), n, 3, 0x22, -1, 0);
    if p as isize == -1 { core::ptr::null_mut() } else { p }
}

unsafe fn fill(b: *mut u8, n: usize, seed: u8) { for i in 0..n { *b.add(i) = (i as u8).wrapping_mul(7).wrapping_add(seed); } }
unsafe fn check(b: *const u8, n: usize, seed: u8) -> bool {
    for i in 0..n { if *b.add(i) != (i as u8).wrapping_mul(7).wrapping_add(seed) { return false; } }
    true
}
unsafe fn zeros(b: *const u8, n: usize) -> bool { for i in 0..n { if *b.add(i) != 0 { return false; } } true }

/// `Cached:` of /proc/meminfo in kB, or -1.
unsafe fn cached_kb() -> isize {
    let fd = open(b"/proc/meminfo\0".as_ptr(), O_RDONLY, 0);
    if fd < 0 { return -1; }
    let mut b = [0u8; 2048];
    let n = read(fd, b.as_mut_ptr(), b.len());
    close(fd);
    if n <= 0 { return -1; }
    let b = &b[..n as usize];
    let key = b"Cached:";
    let Some(i) = b.windows(key.len()).position(|w| w == key) else { return -1 };
    let mut v = 0isize;
    for &c in &b[i + key.len()..] { if c.is_ascii_digit() { v = v * 10 + (c - b'0') as isize; } else if v > 0 { break; } }
    v
}

pub unsafe fn odirect(dir: &[u8]) -> i32 {
    let mut pb = [0u8; 256];
    let p = path(&mut pb, dir, b"odirect", None);
    unlink(p);
    let mut ok = true;
    let big = 1 << 20; // 1 MiB: past the zero-copy threshold
    let w = abuf(big + P); let r = abuf(big + P);
    if w.is_null() || r.is_null() { out(b"FAIL odirect mmap\n"); return 1; }

    // 1. aligned round trip (4 KiB, then 1 MiB) through a direct fd, verified buffered.
    let fd = open(p, O_CREAT | O_RDWR | O_TRUNC | O_DIRECT, 0o644);
    if fd < 0 { out(b"FAIL odirect open O_DIRECT\n"); return 1; }
    let bfd = open(p, O_RDWR, 0);
    fill(w, big, 1);
    let n = pwrite(fd, w, P, 0);
    if n != P as isize { ok &= fail(b"write 4k", n); }
    zeros(r, 0);
    let n = pread(fd, r, P, 0);
    if n != P as isize || !check(r, P, 1) { ok &= fail(b"read 4k roundtrip", n); }
    let n = pwrite(fd, w, big, P as u64);
    if n != big as isize { ok &= fail(b"write 1m", n); }
    let n = pread(bfd, r, big, P as u64);
    if n != big as isize || !check(r, big, 1) { ok &= fail(b"buffered read after direct write", n); }
    for i in 0..big { *r.add(i) = 0xEE; }
    let n = pread(fd, r, big, P as u64);
    if n != big as isize || !check(r, big, 1) { ok &= fail(b"read 1m (zero-copy size)", n); }

    // 2. misaligned: offset, length, buffer address.
    let n = pread(fd, r, P, 1); if n != EINVAL { ok &= fail(b"misaligned offset", n); }
    let n = pread(fd, r, 100, 0); if n != EINVAL { ok &= fail(b"misaligned length", n); }
    let n = pread(fd, r.add(1), P, 0); if n != EINVAL { ok &= fail(b"misaligned buffer", n); }
    let n = pwrite(fd, w, 100, 0); if n != EINVAL { ok &= fail(b"misaligned write length", n); }
    let n = pwrite(fd, w.add(3), P, 0); if n != EINVAL { ok &= fail(b"misaligned write buffer", n); }
    // 512-byte alignment is accepted.
    let n = pread(fd, r, 512, 512);
    if n != 512 || !check(r, 512, 1u8.wrapping_add(((512u32 * 7) & 0xff) as u8)) { ok &= fail(b"512-aligned read", n); }

    // 3. short read at EOF: file is 4k + 1m; ask for 2 pages at 1m+4k-4k.
    let sz = (P + big) as u64;
    let n = pread(fd, r, 2 * P, sz - P as u64);
    if n != P as isize { ok &= fail(b"short read at EOF", n); }
    let n = pread(fd, r, P, sz); if n != 0 { ok &= fail(b"read at EOF", n); }

    // 4. holes read zeros; write into a hole; sparse tail.
    syscall3(nr::FTRUNC, fd as usize, (sz + 16 * P as u64) as usize, 0);
    for i in 0..4 * P { *r.add(i) = 0xAA; }
    let n = pread(fd, r, 4 * P, sz + 4 * P as u64);
    if n != (4 * P) as isize || !zeros(r, 4 * P) { ok &= fail(b"hole reads zeros", n); }
    fill(w, P, 9);
    let n = pwrite(fd, w, P, sz + 5 * P as u64);
    if n != P as isize { ok &= fail(b"write into hole", n); }
    let n = pread(bfd, r, 3 * P, sz + 4 * P as u64);
    if n != (3 * P) as isize || !zeros(r, P) || !check(r.add(P), P, 9) || !zeros(r.add(2 * P), P) { ok &= fail(b"hole write neighbours", n); }
    let n = pread(fd, r, 3 * P, sz + 4 * P as u64);
    if n != (3 * P) as isize || !zeros(r, P) || !check(r.add(P), P, 9) || !zeros(r.add(2 * P), P) { ok &= fail(b"direct read of hole write", n); }

    // 5. coherency, buffered -> direct and direct -> buffered, with the page cache warm.
    fill(w, P, 21);
    let n = pwrite(bfd, w, P, 0);                       // buffered write
    if n != P as isize { ok &= fail(b"buffered write", n); }
    let n = pread(fd, r, P, 0);                         // direct read sees it
    if n != P as isize || !check(r, P, 21) { ok &= fail(b"direct sees buffered write", n); }
    let n = pread(bfd, r, P, 0); if n != P as isize || !check(r, P, 21) { ok &= fail(b"warm cache", n); }
    fill(w, P, 33);
    let n = pwrite(fd, w, P, 0);                        // direct overwrite of a cached page
    if n != P as isize { ok &= fail(b"direct overwrite", n); }
    let n = pread(bfd, r, P, 0);
    if n != P as isize || !check(r, P, 33) { ok &= fail(b"buffered sees direct write", n); }

    // 6. direct write then mmap read; mmap write then direct read.
    let m = mmap(core::ptr::null_mut(), P, 3, 1, bfd, 0);
    if m as isize == -1 { ok &= fail(b"mmap", -1); } else {
        fill(w, P, 44);
        let n = pwrite(fd, w, P, 0);
        if n != P as isize || !check(m, P, 44) { ok &= fail(b"mmap sees direct write", n); }
        for i in 0..P { *m.add(i) = (i as u8).wrapping_add(5); }
        let n = pread(fd, r, P, 0);
        let mut g = n == P as isize;
        for i in 0..P { if *r.add(i) != (i as u8).wrapping_add(5) { g = false; break; } }
        if !g { ok &= fail(b"direct read sees dirty mmap", n); }
        munmap(m, P);
    }

    // 6b. buffered write from a mapping of the file itself, 4 pages further on: what the cache has is on the disk.
    const OWN: usize = 36 * P;
    for i in 0..OWN { *w.add(i) = (i / P) as u8 + 1; }
    let n = pwrite(bfd, w, OWN, 0);
    if n != OWN as isize { ok &= fail(b"numbered pages", n); }
    let m = mmap(core::ptr::null_mut(), OWN, 1, 1, bfd, 0);
    if m as isize == -1 { ok &= fail(b"mmap own", -1); } else {
        let mut touched = 0u64;
        for i in 0..36 { touched += core::ptr::read_volatile(m.add(i * P)) as u64; }
        let n = pwrite(bfd, m, 32 * P, 4 * P as u64);
        if n != (32 * P) as isize || touched != 666 { ok &= fail(b"write from own mapping", n); }
        let n = pread(fd, r, OWN, 0);
        let mut differ = 0;
        for i in 0..36 { if *r.add(i * P) != *m.add(i * P) { differ += 1; } }
        if n != OWN as isize || differ != 0 { ok &= fail(b"write from own mapping: pages where cache and disk differ", differ); }
        munmap(m, OWN);
    }

    // 7. PROT_READ destination buffer: EFAULT.
    let ro = abuf(P);
    syscall3(nr::MPROTECT, ro as usize, P, 1);
    let n = pread(fd, ro, P, 0); if n != EFAULT { ok &= fail(b"PROT_READ buffer", n); }
    munmap(ro, P);

    // 7b. The same for bytes that no device puts there: a hole, a block the file system has in memory, inline data. The
    // second page of the buffer is one whose store fails though its mapping is writable: it lies past the end of a memfd.
    // Only that gets as far as the file system, and there a direct read is all or nothing.
    let mfd = syscall3(nr::MEMFD, c"odirect".as_ptr() as usize, 0, 0) as i32;
    let sized = mfd >= 0 && crate::ftruncate(mfd, 2 * P as off_t);
    let two = mmap(core::ptr::null_mut(), 2 * P, 3, 1, mfd, 0);
    if !sized || two as isize == -1 || !crate::ftruncate(mfd, P as off_t) { return fail(b"memfd", mfd as isize) as i32 + 1; }
    let hole = sz + 8 * P as u64;
    let n = pread(fd, two, 2 * P, hole); if n != EFAULT { ok &= fail(b"hole, second page past the end", n); }
    let n = pread(fd, two, 2 * P, 0); if n != EFAULT { ok &= fail(b"data, second page past the end", n); }
    // Written without a sync: the block may still be only in the block cache.
    fill(w, 2 * P, 61);
    let n = pwrite(bfd, w, 2 * P, hole);
    if n != (2 * P) as isize { ok &= fail(b"write before a bad read", n); }
    let n = pread(fd, two, 2 * P, hole); if n != EFAULT { ok &= fail(b"new data, second page past the end", n); }
    let n = pread(fd, r, 2 * P, hole);
    if n != (2 * P) as isize || !check(r, 2 * P, 61) { ok &= fail(b"read after the bad ones", n); }
    // No mapping at all behind the first page: EFAULT on Linux; the first page and its count here, as for other reads.
    let half = abuf(2 * P);
    munmap(half.add(P), P);
    let n = pread(fd, half, 2 * P, hole);
    if n != EFAULT && !(n == P as isize && check(half, P, 61)) { ok &= fail(b"second page unmapped", n); }
    munmap(half, P);
    // Inline data goes through the page cache on Linux: what fitted counts, EFAULT when nothing did.
    let mut pb2 = [0u8; 256];
    let ip = path(&mut pb2, dir, b"odinline", None);
    unlink(ip);
    let ifd = open(ip, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    fill(w, 1000, 5);
    let n = pwrite(ifd, w, 1000, 0);
    if n != 1000 { ok &= fail(b"small file", n); }
    fsync(ifd);
    let idfd = open(ip, O_RDWR | O_DIRECT, 0);
    let n = pread(idfd, r, P, 0);
    if n != 1000 || !check(r, 1000, 5) { ok &= fail(b"small file read", n); }
    let n = pread(idfd, two.add(P), P, 0); if n != EFAULT { ok &= fail(b"small file, buffer past the end", n); }
    for i in 0..P { *two.add(i) = 0; }
    let n = pread(idfd, two.add(P - 512), P, 0);
    if n != EFAULT && !(n > 0 && n <= 512 && check(two.add(P - 512), n as usize, 5)) { ok &= fail(b"small file, buffer ends early", n); }
    close(idfd); close(ifd); unlink(ip);
    munmap(two, 2 * P); close(mfd);

    // 8. O_APPEND | O_DIRECT.
    let afd = open(p, O_RDWR | O_APPEND | O_DIRECT, 0);
    fill(w, P, 77);
    let before = lseek(afd, 0, 2);
    let n = write(afd, w, P);
    if n != P as isize { ok &= fail(b"O_APPEND write", n); }
    let n = pread(bfd, r, P, before as u64);
    if n != P as isize || !check(r, P, 77) { ok &= fail(b"O_APPEND data at old EOF", n); }
    close(afd);

    // 9. fork while a direct read of a shared buffer runs in the parent: the child writes the same
    // buffer (COW) and exits; the parent's data must be intact and nothing may crash.
    fill(w, big, 1);
    let n = pwrite(fd, w, big, 0);
    if n != big as isize { ok &= fail(b"rewrite", n); }
    for round in 0..8 {
        for i in 0..big { *r.add(i) = 0; }
        let pid = fork();
        if pid == 0 { for i in 0..big { *r.add(i) = 0x55; } exit(0); }
        let n = pread(fd, r, big, 0);
        let mut st = 0i32;
        wait4(pid, &mut st, 0, core::ptr::null_mut());
        if n != big as isize || !check(r, big, 1) { ok &= fail(b"fork + direct read", n); let _ = round; break; }
    }

    // 10. statx STATX_DIOALIGN.
    let mut sx = [0u32; 64];
    let rc = syscall5(nr::STATX, AT_FDCWD, p as usize, 0, 0x2000 | 0x7ff, sx.as_mut_ptr() as usize);
    if rc != 0 || sx[0] & 0x2000 == 0 || sx[38] == 0 || sx[39] == 0 || sx[38] & (sx[38] - 1) != 0 { ok &= fail(b"statx dioalign", rc); }
    // The device's logical block size bounds it from below (512 on virtio/NVMe here; 4096 devices report 4096).
    if rc == 0 && (sx[38] < 512 || sx[39] < 512 || sx[38] > 4096 || sx[39] > 4096) { ok &= fail(b"statx dioalign range", sx[38] as isize); }
    // tmpfs and other non-block filesystems report no direct-I/O alignment (mask bit clear, or zeros).
    {
        let mut tx = [0u32; 64];
        let tp = b"/dev/shm\0".as_ptr();
        let rc = syscall5(nr::STATX, AT_FDCWD, tp as usize, 0, 0x2000 | 0x7ff, tx.as_mut_ptr() as usize);
        if rc == 0 && tx[0] & 0x2000 != 0 && (tx[38] != 0 || tx[39] != 0) { ok &= fail(b"statx dioalign tmpfs not zero", tx[38] as isize); }
    }
    // A direct read neither hits nor populates the page cache: /proc/meminfo Cached stays put while a
    // 1 MiB direct read of a file the buffered path never touched runs.
    {
        let cfd = open(p, O_RDWR | O_TRUNC | O_DIRECT, 0o644);
        let n = pwrite(cfd, w, big, 0);
        fsync(cfd);
        close(cfd);
        if n != big as isize { ok &= fail(b"pcache fill write", n); }
        let rfd = open(p, O_RDONLY | O_DIRECT, 0);
        let c0 = cached_kb();
        let n = pread(rfd, r, big, 0);
        let c1 = cached_kb();
        close(rfd);
        if n != big as isize { ok &= fail(b"pcache direct read", n); }
        // buffered would add ~1024 kB; allow noise from the rest of the system.
        if c0 >= 0 && c1 >= 0 && c1 - c0 >= 512 { ok &= fail(b"direct read raised Cached", c1 - c0); }
    }

    // 11b. fcntl F_SETFL toggles O_DIRECT on the open description (GNU dd clears it before its
    // last short block): F_GETFL reports it, and the I/O rule follows it, both ways.
    {
        let gfl = |f: i32| syscall3(nr::FCNTL, f as usize, 3, 0);
        let sfl = |f: i32, v: isize| syscall3(nr::FCNTL, f as usize, 4, v as usize);
        let fl = gfl(fd);
        if fl < 0 || fl & O_DIRECT as isize == 0 { ok &= fail(b"F_GETFL reports O_DIRECT", fl); }
        let n = pread(fd, r, 100, 0); if n != EINVAL { ok &= fail(b"direct before clear", n); }
        let rc = sfl(fd, fl & !(O_DIRECT as isize));
        let fl2 = gfl(fd);
        if rc < 0 || fl2 < 0 || fl2 & O_DIRECT as isize != 0 { ok &= fail(b"F_SETFL clear O_DIRECT", fl2); }
        let n = pread(fd, r, 100, 1); if n != 100 { ok &= fail(b"unaligned read after clear", n); }
        let n = pwrite(fd, w, 100, 3); if n != 100 { ok &= fail(b"unaligned write after clear", n); }
        let rc = sfl(fd, fl2 | O_DIRECT as isize);
        let fl3 = gfl(fd);
        if rc < 0 || fl3 < 0 || fl3 & O_DIRECT as isize == 0 { ok &= fail(b"F_SETFL set O_DIRECT", fl3); }
        let n = pread(fd, r, 100, 0); if n != EINVAL { ok &= fail(b"direct after set", n); }
        // A buffered fd gains O_DIRECT.
        let fl4 = gfl(bfd);
        sfl(bfd, fl4 | O_DIRECT as isize);
        let n = pread(bfd, r, 100, 0); if n != EINVAL { ok &= fail(b"set O_DIRECT on buffered fd", n); }
        sfl(bfd, fl4 & !(O_DIRECT as isize));
        let n = pread(bfd, r, 100, 0); if n != 100 { ok &= fail(b"clear on buffered fd", n); }
    }

    // 11c. O_DSYNC / O_SYNC writes are accepted and complete (durability itself: f2fscommit/f2fscrash).
    {
        const O_DSYNC: i32 = 0o10000;
        const O_SYNC: i32 = 0o4010000;
        let sfd = open(p, O_RDWR | O_DSYNC, 0);
        let n = pwrite(sfd, w, P, 0); if n != P as isize { ok &= fail(b"O_DSYNC pwrite", n); }
        let n = write(sfd, w, 100); if n != 100 { ok &= fail(b"O_DSYNC write", n); }
        close(sfd);
        let sfd = open(p, O_RDWR | O_SYNC | O_DIRECT, 0);
        let n = pwrite(sfd, w, P, 0); if n != P as isize { ok &= fail(b"O_SYNC|O_DIRECT pwrite", n); }
        close(sfd);
    }

    // 11d. truncate / reuse racing a direct read never exposes another file's data: X holds
    // pattern 1; a child truncates X, writes pattern-2 data to Z (reusing the freed blocks), and
    // regrows X with pattern 1. A direct read of X may see pattern 1, zeros or a short read: never 2.
    // Only a verdict if Z got blocks X had in the same round, which the forward-moving log prevents unless the volume is
    // nearly full: `f2fstest odreuse` (suite f2fsdio) is the test that can fail for truncate, punch and zero range.
    {
        let mut xb = [0u8; 256]; let xp = path(&mut xb, dir, b"odx", None);
        let mut zb = [0u8; 256]; let zp = path(&mut zb, dir, b"odz", None);
        unlink(xp); unlink(zp);
        let xs = 256 * 1024;
        let xfd = open(xp, O_CREAT | O_RDWR | O_TRUNC, 0o644);
        let xd = open(xp, O_RDWR | O_DIRECT, 0);
        fill(w, xs, 1);
        write(xfd, w, xs); fsync(xfd);
        let reused = mmap(core::ptr::null_mut(), P, 3, 0x21, -1, 0) as *mut u64; // shared with the child
        if reused as isize == -1 { out(b"FAIL odirect mmap\n"); return 1; }
        let pid = fork();
        if pid == 0 {
            let cw = abuf(xs); fill(cw, xs, 1);
            let zw = abuf(xs); fill(zw, xs, 2);
            for _ in 0..200 {
                let x = extents(xfd, 0);
                syscall3(nr::FTRUNC, xfd as usize, 0, 0);
                let zfd = open(zp, O_CREAT | O_RDWR | O_TRUNC, 0o644);
                write(zfd, zw, xs); fsync(zfd);
                if let (Some(x), Some(z)) = (&x, &extents(zfd, 0)) { *reused += shared_blocks(x, z); }
                close(zfd);
                lseek(xfd, 0, 0); write(xfd, cw, xs);
            }
            exit(0);
        }
        let mut bad = false;
        for _ in 0..200 {
            for i in 0..xs { *r.add(i) = 0; }
            let n = pread(xd, r, xs, 0);
            if n > 0 {
                for i in 0..n as usize {
                    let b = *r.add(i);
                    if b != 0 && b != (i as u8).wrapping_mul(7).wrapping_add(1) { bad = true; break; }
                }
            }
            if bad { break; }
        }
        let mut st = 0i32;
        wait4(pid, &mut st, 0, core::ptr::null_mut());
        if bad { ok &= fail(b"foreign data after truncate race", 0); }
        else if *reused == 0 { out(b"NO VERDICT odirect truncate race: no freed block was used again on this volume\n"); }
        else { out(b"odirect truncate race: "); out_dec(*reused); out(b" blocks reused\n"); }
        munmap(reused as *mut u8, P);
        close(xfd); close(xd); unlink(xp); unlink(zp);
    }

    // 11. informational: 1 MiB read/write MB/s, direct vs buffered (cache warm for the buffered read).
    {
        let ms = || { let mut t = timespec { tv_sec: 0, tv_nsec: 0 }; clock_gettime(1, &mut t); t.tv_sec as u64 * 1000 + t.tv_nsec as u64 / 1_000_000 };
        let rate = |f: &dyn Fn() -> isize| -> u64 { let t0 = ms(); let mut tot = 0u64; for _ in 0..32 { let n = f(); if n > 0 { tot += n as u64; } } let dt = (ms() - t0).max(1); tot * 1000 / dt / (1 << 20) };
        let dr = rate(&|| pread(fd, r, big, 0));
        let br = rate(&|| pread(bfd, r, big, 0));
        let dw = rate(&|| pwrite(fd, w, big, 0));
        let bw = rate(&|| pwrite(bfd, w, big, 0));
        out(b"odirect MB/s 1MiB: direct_read "); out_dec(dr); out(b" buffered_read "); out_dec(br);
        out(b" direct_write "); out_dec(dw); out(b" buffered_write "); out_dec(bw); out(b"\n");
    }
    fsync(fd);
    close(fd); close(bfd);
    unlink(p);
    if ok { out(b"PASS odirect\n"); 0 } else { 1 }
}

/// `f2fstest odwrite DIR`: direct writes in place beside other users of the file. With `f2fs.diozc=1` on a device that takes the
/// caller's pages (NVMe) most go without a copy, and `/proc/f2fsstat` tells; the rules are the same without.
///
/// 1. A buffered and a mapped reader beside it: never an older version than the last write that returned; then
///    both see what was written, also with the cache dropped.
/// 2. Truncate, punch and unlink while the writes run: what was cut off reads as zeros or as later data, and another file that
///    takes the freed blocks keeps its own.
/// 3. The buffer is a mapping of the same file, shifted by one block.
/// 4. Four writers on parts of their own.
/// 5. Somebody changes the buffer while it is written and somebody reads the file: afterwards cache and disk have the same.
/// 6. A buffer that ends in the middle of a block: what got into the file is counted.
pub unsafe fn odwrite(dir: &[u8]) -> i32 {
    const N: usize = 256 * 1024;
    let (mut pb, mut qb) = ([0u8; 256], [0u8; 256]);
    let (p, q) = (path(&mut pb, dir, b"odw", None), path(&mut qb, dir, b"odw2", None));
    unlink(p); unlink(q);
    let (w, r) = (abuf(N), abuf(N));
    let sh = mmap(core::ptr::null_mut(), P, 3, 0x21, -1, 0) as *mut u32; // shared with the children
    if w.is_null() || r.is_null() || sh as isize == -1 { out(b"FAIL odwrite mmap\n"); return 1; }
    let mut ok = true;
    let fd = open(p, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    let dfd = open(p, O_RDWR | O_DIRECT, 0);
    if fd < 0 || dfd < 0 { out(b"FAIL odwrite open\n"); return 1; }
    // Each block holds one number.
    let put = |b: *mut u8, n: usize, v: u32| for i in 0..n / 4 { *(b as *mut u32).add(i) = v; };
    let all = |b: *const u8, n: usize, v: u32| (0..n / 4).all(|i| *(b as *const u32).add(i) == v);
    let sync = || { syscall3(SYS_SYNC, 0, 0, 0); };
    let reap = |pid: i32| { let mut st = 0i32; wait4(pid, &mut st, 0, core::ptr::null_mut()); st };
    put(w, N, 1);
    if pwrite(fd, w, N, 0) != N as isize { ok &= fail(b"odwrite setup", 0); }
    sync();

    // 1. (sh[0]: the newest version whose write returned; sh[1]: end)
    // A mapped range is copied, one that is only read goes without.
    for mapped in [true, false] {
    let m = if mapped { mmap(core::ptr::null_mut(), N, 1, 1, fd, 0) } else { core::ptr::null_mut() };
    *sh = 1; *sh.add(1) = 0;
    let pid = fork();
    if pid == 0 {
        let mut n = 0usize;
        while core::ptr::read_volatile(sh.add(1)) == 0 {
            let from = core::ptr::read_volatile(sh);
            let at = (n * 7 % (N / P)) * P;
            n += 1;
            let b = if mapped && n % 2 == 0 { m.add(at) as *const u8 } else { if pread(fd, r, P, at as u64) != P as isize { exit(2); } r as *const u8 };
            if core::ptr::read_volatile(b as *const u32) < from { exit(3); }
        }
        exit(0);
    }
    for v in 2..if mapped { 200 } else { 400u32 } {
        put(w, N, v);
        let n = pwrite(dfd, w, N, 0);
        if n != N as isize { ok &= fail(b"odwrite write", n); break; }
        core::ptr::write_volatile(sh, v);
        if mapped && !all(m, N, v) { ok &= fail(b"odwrite mapping after the write", v as isize); break; }
        if pread(fd, r, N, 0) != N as isize || !all(r, N, v) { ok &= fail(b"odwrite read after the write", v as isize); break; }
        if v % 50 == 0 {
            if v % 100 == 0 { sync(); } else { fsync(fd); }
            syscall4(SYS_FADVISE, dfd as usize, 0, 0, 4); // POSIX_FADV_DONTNEED
            if pread(dfd, r, N, 0) != N as isize || !all(r, N, v) { ok &= fail(b"odwrite direct read", v as isize); break; }
        }
    }
    *sh.add(1) = 1;
    let st = reap(pid);
    if st != 0 { ok &= fail(b"odwrite reader saw an old version, status", st as isize); }
    if mapped { munmap(m, N); }
    put(w, N, 1);
    if pwrite(fd, w, N, 0) != N as isize { ok &= fail(b"odwrite setup", 1); }
    sync();
    }

    // 2.
    put(r, N, 7_000_000);
    for round in 0..60u32 {
        put(w, N, 1000 + round);
        if pwrite(fd, w, N, 0) != N as isize { ok &= fail(b"odwrite refill", round as isize); break; }
        sync();
        let pid = fork();
        if pid == 0 {
            for _ in 0..4 { let n = pwrite(dfd, w, N, 0); if n != N as isize { exit(2); } }
            exit(0);
        }
        let zfd = match round % 3 {
            0 => { syscall3(nr::FTRUNC, fd as usize, 0, 0); open(q, O_CREAT | O_RDWR | O_TRUNC, 0o644) }
            1 => { syscall4(SYS_FALLOCATE, fd as usize, 3, 0, N); open(q, O_CREAT | O_RDWR | O_TRUNC, 0o644) }
            _ => { unlink(p); open(q, O_CREAT | O_RDWR | O_TRUNC, 0o644) }
        };
        let n = pwrite(zfd, r, N, 0);
        fsync(zfd);
        let st = reap(pid);
        sync();
        if n != N as isize || st != 0 { ok &= fail(b"odwrite round, status", st as isize); }
        syscall4(SYS_FADVISE, zfd as usize, 0, 0, 4);
        let o = abuf(N);
        if pread(zfd, o, N, 0) != N as isize || !all(o, N, 7_000_000) { ok &= fail(b"odwrite wrote into another file, round", round as isize); }
        let n = pread(fd, o, N, 0);
        for k in 0..(n.max(0) as usize) / P {
            let b = o.add(k * P);
            if !all(b, P, 0) && !all(b, P, 1000 + round) { ok &= fail(b"odwrite block after truncate, punch or unlink", k as isize); break; }
        }
        munmap(o, N);
        close(zfd);
        unlink(q);
        if !ok { break; }
    }

    // 3. Block k + 1 goes to block k.
    for k in 0..N / P { put(w.add(k * P), P, k as u32); }
    pwrite(fd, w, N, 0);
    sync();
    let m = mmap(core::ptr::null_mut(), N, 3, 1, fd, 0);
    let n = pwrite(dfd, m.add(P), N - P, 0);
    if n != (N - P) as isize { ok &= fail(b"odwrite shifted mapping", n); }
    pread(fd, r, N, 0);
    for k in 0..N / P - 1 {
        // (which of the two versions a block gets when the write runs over its own source is open; both are whole)
        let v = *(r.add(k * P) as *const u32);
        if (v as usize) <= k || !all(r.add(k * P), P, v) { ok &= fail(b"odwrite shifted mapping, block", k as isize); break; }
    }
    munmap(m, N);

    // 4.
    let part = N / 4;
    for v in 0..2u32 {
        let mut pids = [0i32; 4];
        for (t, pid) in pids.iter_mut().enumerate() {
            *pid = fork();
            if *pid == 0 {
                for i in 0..100 {
                    put(w, part, (v * 1000 + i) * 4 + t as u32);
                    if pwrite(dfd, w, part, (t * part) as u64) != part as isize { exit(2); }
                }
                exit(0);
            }
        }
        for pid in pids { let st = reap(pid); if st != 0 { ok &= fail(b"odwrite parallel writer", st as isize); } }
        pread(fd, r, N, 0);
        for t in 0..4 { if !all(r.add(t * part), part, (v * 1000 + 99) * 4 + t as u32) { ok &= fail(b"odwrite parallel result", t as isize); } }
        sync();
    }

    // 5.
    let b = mmap(core::ptr::null_mut(), N, 3, 0x21, -1, 0);
    if b as isize == -1 { ok &= fail(b"odwrite mmap", 5); }
    else {
        *sh.add(1) = 0;
        let kid = |f: &dyn Fn(u32)| { let pid = fork(); if pid == 0 { let mut v = 0; while core::ptr::read_volatile(sh.add(1)) == 0 { v += 1; f(v); } exit(0); } pid };
        let pids = [kid(&|v| for k in 0..N / 4 { core::ptr::write_volatile((b as *mut u32).add(k), v); }), kid(&|_| { pread(fd, r, N, 0); })];
        let o = abuf(N);
        for i in 0..200 {
            let n = pwrite(dfd, b, N, 0);
            if n != N as isize { ok &= fail(b"odwrite changing buffer", n); break; }
            // (what the cache has, and what the disk has once nothing is cached)
            pread(fd, r, N, 0);
            sync();
            syscall4(SYS_FADVISE, dfd as usize, 0, 0, 4);
            pread(dfd, o, N, 0);
            if (0..N).any(|k| *r.add(k) != *o.add(k)) { ok &= fail(b"odwrite cache and disk differ, round", i); break; }
        }
        *sh.add(1) = 1;
        for pid in pids { reap(pid); }
        munmap(o, N);
    }

    // 6.
    let b = mmap(core::ptr::null_mut(), 2 * P, 3, 0x22, -1, 0);
    put(b, P, 0x4242_4242);
    munmap(b.add(P), P);
    put(w, P, 0);
    pwrite(fd, w, P, 0);
    let n = pwrite(fd, b.add(P - 300), 700, 1000);
    pread(fd, r, P, 0);
    let c = (0..P).filter(|&k| *r.add(k) == 0x42).count() as isize;
    if n != 300 || c != n { ok &= fail(b"odwrite bad address: bytes changed", c); ok &= fail(b"odwrite bad address: bytes counted", n); }
    munmap(b, P);
    close(fd); close(dfd);
    unlink(p);
    if ok { out(b"PASS odwrite\n"); 0 } else { 1 }
}
