//! `f2fstest fsbench DIR` (lane f2fs2): data-path micro benchmarks, printed as `fsbench: <name> <ms> ms`:
//! 1 MiB sequential write, 1 MiB sequential read (64 MiB, cached), 4 KiB random pread (20000), mmap read of the
//! 64 MiB file, stat storm (20000 stat calls).

use leandros_libc::*;
use crate::churn::{out, out_dec, path};

#[cfg(target_arch = "aarch64")]
const SYS_NEWFSTATAT: usize = 79;
#[cfg(target_arch = "x86_64")]
const SYS_STAT: usize = 4;
#[cfg(target_arch = "aarch64")]
const SYS_FSYNC: usize = 82;
#[cfg(target_arch = "x86_64")]
const SYS_FSYNC: usize = 74;
#[cfg(target_arch = "aarch64")]
const SYS_PREAD: usize = 67;
#[cfg(target_arch = "x86_64")]
const SYS_PREAD: usize = 17;

const MB: usize = 1 << 20;
const TOTAL: usize = 64 * MB;
static mut BUF: [u8; MB] = [0x5a; MB];

unsafe fn now_us() -> u64 {
    let mut t = timespec { tv_sec: 0, tv_nsec: 0 };
    clock_gettime(1, &mut t);
    t.tv_sec as u64 * 1_000_000 + t.tv_nsec as u64 / 1000
}

unsafe fn report(name: &[u8], t0: u64) {
    out(b"fsbench: "); out(name); out(b" "); out_dec((now_us() - t0) / 1000); out(b" ms\n");
}

pub unsafe fn fsbench(dir: &[u8]) -> i32 {
    let mut p = [0u8; 256];
    let name = path(&mut p, dir, b"fsbench.dat", None);
    unlink(name);
    let buf = core::ptr::addr_of_mut!(BUF) as *mut u8;
    let fd = open(name, O_RDWR | O_CREAT | O_TRUNC, 0o644);
    if fd < 0 { out(b"fsbench: open failed\n"); return 1; }
    let t = now_us();
    for _ in 0..TOTAL / MB { if write(fd, buf, MB) != MB as isize { out(b"fsbench: write failed\n"); return 1; } }
    report(b"seqwrite_64MiB", t);
    leandros_libc::syscall::syscall1(SYS_FSYNC, fd as usize);
    lseek(fd, 0, 0);
    let t = now_us();
    for _ in 0..TOTAL / MB { if read(fd, buf, MB) != MB as isize { out(b"fsbench: read failed\n"); return 1; } }
    report(b"seqread_64MiB_cached", t);
    let mut rng = 0x9E3779B97F4A7C15u64;
    let t = now_us();
    for _ in 0..20000 {
        rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17;
        let off = (rng % (TOTAL as u64 / 4096)) * 4096;
        #[cfg(target_arch = "x86_64")]
        let r = leandros_libc::syscall::syscall4(SYS_PREAD, fd as usize, buf as usize, 4096, off as usize);
        #[cfg(target_arch = "aarch64")]
        let r = leandros_libc::syscall::syscall4(SYS_PREAD, fd as usize, buf as usize, 4096, off as usize);
        if r != 4096 { out(b"fsbench: pread failed\n"); return 1; }
    }
    report(b"randpread_4KiB_x20000", t);
    let t = now_us();
    let m = mmap(core::ptr::null_mut(), TOTAL, 1, 1, fd, 0);
    if m as isize == -1 { out(b"fsbench: mmap failed\n"); return 1; }
    let mut sum = 0u64;
    let mut i = 0;
    while i < TOTAL { sum = sum.wrapping_add(core::ptr::read_volatile(m.add(i)) as u64); i += 4096; }
    munmap(m, TOTAL);
    report(b"mmapread_64MiB", t);
    close(fd);
    let mut st = [0u8; 256];
    let t = now_us();
    for _ in 0..20000 {
        #[cfg(target_arch = "x86_64")]
        let r = leandros_libc::syscall::syscall2(SYS_STAT, name as usize, st.as_mut_ptr() as usize);
        #[cfg(target_arch = "aarch64")]
        let r = leandros_libc::syscall::syscall4(SYS_NEWFSTATAT, (-100isize) as usize, name as usize, st.as_mut_ptr() as usize, 0);
        if r != 0 { out(b"fsbench: stat failed\n"); return 1; }
    }
    report(b"stat_x20000", t);
    unlink(name);
    if sum == 1 { out(b""); }
    0
}
