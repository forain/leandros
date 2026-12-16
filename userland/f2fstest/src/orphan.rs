//! `f2fstest mmaporphan DIR` / `f2fstest mmapfault FILE [DELAY_S]` (lane f2fsfu).
//!
//! mmaporphan: an unlinked file held only by a mapping must give its blocks
//! back once the mapping goes (the f2fs-pcache thread reaps it).
//! mmapfault: map a file, sleep, then touch every page; the host test
//! `blkfaulttest.py` kills the virtio-blk device in between and expects SIGBUS.

use leandros_libc::*;
use crate::churn::{out, out_dec, path};

const PROT_READ: i32 = 1;
const MAP_SHARED: i32 = 1;
const LEN: usize = 1 << 20;

#[cfg(target_arch = "aarch64")]
const SYS_FSYNC: usize = 82;
#[cfg(target_arch = "x86_64")]
const SYS_FSYNC: usize = 74;

unsafe fn failed(m: *mut u8) -> bool { m.is_null() || m as isize == -1 }

pub unsafe fn mmaporphan(dir: &[u8]) -> i32 {
    let mut db = [0u8; 256];
    let mut pb = [0u8; 256];
    for (i, &c) in dir.iter().enumerate().take(200) { db[i] = c; }
    let d = db.as_ptr();
    let p = path(&mut pb, dir, b"mo", None);
    let base = match crate::statfs_bfree(d) { Some(v) => v, None => { out(b"FAIL mmaporphan statfs\n"); return 1; } };
    let fd = open(p, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { out(b"FAIL mmaporphan open\n"); return 1; }
    let buf = [0x5Au8; 4096];
    for _ in 0..256 {
        if write(fd, buf.as_ptr(), 4096) != 4096 { out(b"FAIL mmaporphan write\n"); return 1; }
    }
    leandros_libc::syscall::syscall1(SYS_FSYNC, fd as usize);
    let s_fsync = crate::statfs_bfree(d).unwrap_or(0);
    let m = mmap(core::ptr::null_mut(), LEN, PROT_READ, MAP_SHARED, fd, 0);
    if failed(m) { out(b"FAIL mmaporphan mmap\n"); return 1; }
    close(fd);
    let s_close = crate::statfs_bfree(d).unwrap_or(0);
    unlink(p);
    let s_unlink = crate::statfs_bfree(d).unwrap_or(0);
    // Right after a fresh boot fsync() alone left f_bfree unchanged (9 of 10 boots,
    // base == held, measured before the unlink): the 256 data blocks only show in
    // statfs once sync(2) has committed them. Commit first, then measure.
    leandros_libc::syscall::syscall0(SYS_SYNC);
    let s_sync = crate::statfs_bfree(d).unwrap_or(0);
    if core::ptr::read_volatile(m.add(LEN - 1)) != 0x5A { out(b"FAIL mmaporphan content\n"); return 1; }
    let held = crate::statfs_bfree(d).unwrap_or(0);
    if held + 200 > base {
        out(b"FAIL mmaporphan file took no space base="); out_dec(base);
        out(b" held="); out_dec(held);
        out(b" fsync="); out_dec(s_fsync); out(b" close="); out_dec(s_close);
        out(b" unlink="); out_dec(s_unlink);
        out(b" sync="); out_dec(s_sync); out(b"\n");
        return 1;
    }
    munmap(m, LEN);
    let mut now = 0;
    for _ in 0..30 {
        now = crate::statfs_bfree(d).unwrap_or(0);
        // Background writers on the same volume (klogpersist's 10 s fsync appends to
        // /var/log/klog.persist, node/dnode blocks) legitimately move valid blocks by
        // a few dozen; a leak of the mapped file is 256 blocks (checked above: held+200
        // <= base), so 64 still catches it.
        if now + 64 >= base {
            out(b"PASS mmaporphan\n");
            return 0;
        }
        usleep(500_000);
    }
    out(b"FAIL mmaporphan base="); out_dec(base);
    out(b" held="); out_dec(held);
    out(b" now="); out_dec(now);
    out(b"\n");
    1
}

pub unsafe fn mmapfault(file: &[u8], delay: u64) -> i32 {
    let mut pb = [0u8; 256];
    for (i, &c) in file.iter().enumerate().take(250) { pb[i] = c; }
    let fd = open(pb.as_ptr(), O_RDONLY, 0);
    if fd < 0 { out(b"FAIL mmapfault open\n"); return 1; }
    let m = mmap(core::ptr::null_mut(), LEN, PROT_READ, MAP_SHARED, fd, 0);
    if failed(m) { out(b"FAIL mmapfault mmap\n"); return 1; }
    close(fd);
    out(b"MAPPED\n");
    for _ in 0..delay * 2 { usleep(500_000); }
    let mut sum = 0u64;
    for k in 0..256 { sum += core::ptr::read_volatile(m.add(k * 4096)) as u64; }
    out(b"READ_OK sum="); out_dec(sum); out(b"\n");
    0
}

#[cfg(target_arch = "aarch64")]
const SYS_SYNC: usize = 81;
#[cfg(target_arch = "x86_64")]
const SYS_SYNC: usize = 162;
#[cfg(target_arch = "aarch64")]
const SYS_NANOSLEEP: usize = 101;
#[cfg(target_arch = "x86_64")]
const SYS_NANOSLEEP: usize = 35;

/// `f2fstest holdorphan DIR` (lane f2fsorphan): write a 2 MiB file, fsync,
/// unlink it while open, sync (a checkpoint is cut with the inode orphaned),
/// print HELD and keep it open forever. The host test powers the machine off
/// and expects the next mount to reap the inode.
#[cfg(target_arch = "aarch64")]
const SYS_IOCTL: usize = 29;
#[cfg(target_arch = "x86_64")]
const SYS_IOCTL: usize = 16;

/// `f2fstest getflags DIR`: FS_IOC_GETFLAGS on DIR itself; must succeed even on a read-only mount.
pub unsafe fn getflags(dir: &[u8]) -> i32 {
    let mut db = [0u8; 256];
    for (i, &c) in dir.iter().enumerate().take(200) { db[i] = c; }
    let fd = open(db.as_ptr(), 0, 0);
    if fd < 0 { out(b"FAIL getflags open\n"); return 1; }
    let mut fl: u32 = 0;
    let r = leandros_libc::syscall::syscall3(SYS_IOCTL, fd as usize, 0x8008_6601, &mut fl as *mut u32 as usize) as isize;
    if r != 0 { out(b"FAIL getflags ioctl\n"); return 1; }
    out(b"GETFLAGS_OK\n");
    0
}

pub unsafe fn holdorphan(dir: &[u8]) -> i32 {
    let mut pb = [0u8; 256];
    let p = path(&mut pb, dir, b"ho", None);
    let fd = open(p, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { out(b"FAIL holdorphan open\n"); return 1; }
    let buf = [0x5Au8; 4096];
    for _ in 0..512 {
        if write(fd, buf.as_ptr(), 4096) != 4096 { out(b"FAIL holdorphan write\n"); return 1; }
    }
    leandros_libc::syscall::syscall1(SYS_FSYNC, fd as usize);
    if unlink(p) != 0 { out(b"FAIL holdorphan unlink\n"); return 1; }
    leandros_libc::syscall::syscall0(SYS_SYNC);
    out(b"HELD\n");
    let ts = [60i64, 0i64];
    loop { leandros_libc::syscall::syscall2(SYS_NANOSLEEP, ts.as_ptr() as usize, 0); }
}

fn pat(blk: usize) -> u8 { (blk as u8).wrapping_mul(7).wrapping_add(0x31) }

/// `f2fstest fsyncdur write DIR` (lane fsyncbfree): write a 1 MiB file whose
/// 4 KiB block `i` is filled with `pat(i)`, fsync it, then require statfs
/// f_bfree to have dropped by ~256 blocks right after fsync (Linux
/// valid_user_blocks counts a block from its allocation). Prints SYNCED and
/// sleeps; the host test then powers the machine off and `fsyncdur verify`
/// checks the contents after the next mount.
pub unsafe fn fsyncdur_write(dir: &[u8], hold: bool) -> i32 {
    let mut db = [0u8; 256];
    let mut pb = [0u8; 256];
    for (i, &c) in dir.iter().enumerate().take(200) { db[i] = c; }
    let p = path(&mut pb, dir, b"fd", None);
    let base = match crate::statfs_bfree(db.as_ptr()) { Some(v) => v, None => { out(b"FAIL fsyncdur statfs\n"); return 1; } };
    let fd = open(p, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { out(b"FAIL fsyncdur open\n"); return 1; }
    let mut buf = [0u8; 4096];
    for i in 0..256 {
        for b in buf.iter_mut() { *b = pat(i); }
        if write(fd, buf.as_ptr(), 4096) != 4096 { out(b"FAIL fsyncdur write\n"); return 1; }
    }
    if leandros_libc::syscall::syscall1(SYS_FSYNC, fd as usize) != 0 { out(b"FAIL fsyncdur fsync\n"); return 1; }
    let after = crate::statfs_bfree(db.as_ptr()).unwrap_or(0);
    out(b"fsyncdur base="); out_dec(base); out(b" after="); out_dec(after); out(b"\n");
    if after + 200 > base { out(b"FAIL fsyncdur bfree unchanged after fsync\n"); return 1; }
    out(b"SYNCED\n");
    if hold {
        let ts = [60i64, 0i64];
        loop { leandros_libc::syscall::syscall2(SYS_NANOSLEEP, ts.as_ptr() as usize, 0); }
    }
    close(fd);
    unlink(p);
    out(b"FSYNCDUR_DONE\n");
    0
}

/// `f2fstest fsyncdur verify DIR`: after a power cut, the fsynced file must
/// exist with all 1 MiB and the right bytes.
pub unsafe fn fsyncdur_verify(dir: &[u8]) -> i32 {
    let mut pb = [0u8; 256];
    let p = path(&mut pb, dir, b"fd", None);
    let fd = open(p, O_RDONLY, 0);
    if fd < 0 { out(b"FAIL fsyncdur verify: file lost\n"); return 1; }
    let mut buf = [0u8; 4096];
    for i in 0..256 {
        if read(fd, buf.as_mut_ptr(), 4096) != 4096 { out(b"FAIL fsyncdur verify: short file at block "); out_dec(i as u64); out(b"\n"); return 1; }
        if buf.iter().any(|&b| b != pat(i)) { out(b"FAIL fsyncdur verify: bad data at block "); out_dec(i as u64); out(b"\n"); return 1; }
    }
    out(b"fsyncdur verify: PASS\n");
    0
}
