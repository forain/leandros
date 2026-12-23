//! `vfstest discard <disk> yes|no`: BLKDISCARD on a scratch disk of at least 8 MiB (its first 4 MiB are overwritten).
//! `yes`: the disk can discard (NVMe with Dataset Management, virtio-blk that offers F_DISCARD), `no`: it cannot (EOPNOTSUPP). Needs root.

use crate::{diskstats_cols, report};
use leandros_libc::syscall::{nr, syscall3};
use leandros_libc::*;

const BLKDISCARD: usize = 0x1277;
const BLKGETSIZE64: usize = 0x8008_1272;
#[cfg(target_arch = "aarch64")] const FSYNC: usize = 82;
#[cfg(target_arch = "x86_64")] const FSYNC: usize = 74;
const MB: u64 = 1 << 20;

static mut BUF: [u8; 65536] = [0; 65536];

unsafe fn discard(fd: i32, off: u64, len: u64) -> isize {
    let r = [off, len];
    syscall3(nr::IOCTL, fd as usize, BLKDISCARD, r.as_ptr() as usize) as isize
}

unsafe fn flushed(fd: i32) -> bool { syscall3(FSYNC, fd as usize, 0, 0) as isize == 0 }

/// The byte every 64 KiB block of the pattern holds.
fn tag(block: u64) -> u8 { (block % 251) as u8 + 1 }

/// Write (or check) the pattern over `[from, to)`.
unsafe fn pattern(fd: i32, from: u64, to: u64, put: bool) -> bool {
    let b = core::slice::from_raw_parts_mut(core::ptr::addr_of_mut!(BUF) as *mut u8, 65536);
    if lseek(fd, from as _, 0) != from as i64 as _ { return false; }
    for k in from / 65536..to / 65536 {
        if put {
            b.fill(tag(k));
            if write(fd, b.as_ptr(), b.len()) != b.len() as isize { return false; }
        } else {
            b.fill(0);
            if read(fd, b.as_mut_ptr(), b.len()) != b.len() as isize || b.iter().any(|&x| x != tag(k)) { return false; }
        }
    }
    true
}

pub unsafe fn run(dev: *const u8, can: bool) -> i32 {
    let mut bad = 0;
    let mut t = |name: &[u8], ok: bool| if !report(name, ok) { bad += 1; };
    let ro = open(dev, O_RDONLY, 0);
    let fd = open(dev, O_RDWR, 0);
    if fd < 0 || ro < 0 { t(b"discard_open\0", false); return 1; }
    let mut size = 0u64;
    let r = syscall3(nr::IOCTL, fd as usize, BLKGETSIZE64, &mut size as *mut u64 as usize) as isize;
    if r != 0 || size < 8 * MB { t(b"discard_size\0", false); return 1; }
    t(b"discard_readonly_fd_ebadf\0", discard(ro, 0, MB) == -9);
    if !can {
        t(b"discard_unsupported\0", discard(fd, 0, MB) == -95);
        return bad;
    }
    t(b"discard_efault\0", syscall3(nr::IOCTL, fd as usize, BLKDISCARD, 0) as isize == -14);
    t(b"discard_unaligned_einval\0", discard(fd, 100, MB) == -22 && discard(fd, 0, 100) == -22 && discard(fd, 0, 0) == -22);
    t(b"discard_range_einval\0", discard(fd, size, MB) == -22 && discard(fd, size - MB, 2 * MB) == -22 && discard(fd, !511, 1024) == -22);
    let put = pattern(fd, 0, 4 * MB, true) && flushed(fd);
    let a = diskstats_cols();
    let r = discard(fd, MB, 2 * MB);
    let b = diskstats_cols();
    // Counters after the name: 4 write ios, 11 discard ios, 13 discard sectors.
    t(b"discard_ok\0", put && r == 0);
    t(b"discard_diskstats\0", b[11] == a[11] + 1 && b[13] == a[13] + 2 * MB / 512);
    // What the range reads as is the disk's choice; its neighbours are untouched and it takes new data.
    t(b"discard_neighbours_kept\0", pattern(fd, 0, MB, false) && pattern(fd, 3 * MB, 4 * MB, false));
    t(b"discard_rewrite\0", pattern(fd, MB, 3 * MB, true) && flushed(fd) && pattern(fd, 0, 4 * MB, false));
    close(fd);
    close(ro);
    bad
}
