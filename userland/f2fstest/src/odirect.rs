//! `f2fstest odirect DIR` (lane odirect): O_DIRECT on f2fs.
//!
//! Aligned read/write round trip, misaligned EINVAL (offset, length, buffer), hole reads as zeros,
//! write into a hole, short read at EOF, O_APPEND, buffered/direct coherency both ways, direct write
//! then mmap read, a PROT_READ buffer is EFAULT, concurrent fork + direct read of a buffer both
//! processes touch, a large (zero-copy size) direct read, statx STATX_DIOALIGN.

use leandros_libc::*;
use leandros_libc::syscall::{syscall3, syscall4, syscall5};
use crate::churn::{out, out_dec, path};

#[cfg(target_arch = "aarch64")]
mod nr { pub const PREAD: usize = 67; pub const PWRITE: usize = 68; pub const MPROTECT: usize = 226; pub const STATX: usize = 291; pub const FSYNC: usize = 82; pub const FTRUNC: usize = 46; }
#[cfg(target_arch = "x86_64")]
mod nr { pub const PREAD: usize = 17; pub const PWRITE: usize = 18; pub const MPROTECT: usize = 10; pub const STATX: usize = 332; pub const FSYNC: usize = 74; pub const FTRUNC: usize = 77; }
#[cfg(target_arch = "aarch64")]
const O_DIRECT: i32 = 0o200000;
#[cfg(target_arch = "x86_64")]
const O_DIRECT: i32 = 0o40000;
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

    // 7. PROT_READ destination buffer: EFAULT.
    let ro = abuf(P);
    syscall3(nr::MPROTECT, ro as usize, P, 1);
    let n = pread(fd, ro, P, 0); if n != EFAULT { ok &= fail(b"PROT_READ buffer", n); }
    munmap(ro, P);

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
