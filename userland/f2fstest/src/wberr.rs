//! `f2fstest wberr DIR` (lane f2fswb): a background writeback failure (ENOSPC) is reported once per open file
//! by fsync (per-inode errseq) and by syncfs (per-mount errseq), and never wedges the flusher.
//!
//! Create the file for the failed write, fill the volume to ~98%, open a syncfs fd (`fd_a`) and an fsync fd (`fd_b`), dirty a sparse file larger than the
//! free space through a shared mapping, unmap and close it, wait out the 1 s / 10 s flusher, then:
//! syncfs(fd_a) = ENOSPC then 0; fsync(fd_b) = ENOSPC then 0; a file opened after that sees nothing; sync() returns.
//! Then a forced remount to read-only that meets such pages: ENOSPC, and the volume stays read-write; a program
//! that goes on storing there keeps only one remount from its way. DIR is right below the mount point.
//! Prints `WBERR_PASS` or `FAIL ...`.

use leandros_libc::*;
use crate::churn::{out, out_dec, path};

const PROT_RW: i32 = 3;
const MAP_SHARED: i32 = 1;
const ENOSPC: u64 = 28;
const BIG: usize = 6 << 20;

#[cfg(target_arch = "aarch64")]
mod nr { pub const FSYNC: usize = 82; pub const SYNC: usize = 81; pub const SYNCFS: usize = 267; pub const FTRUNCATE: usize = 46; pub const MOUNT: usize = 40; pub const KILL: usize = 129; }
#[cfg(target_arch = "x86_64")]
mod nr { pub const FSYNC: usize = 74; pub const SYNC: usize = 162; pub const SYNCFS: usize = 306; pub const FTRUNCATE: usize = 77; pub const MOUNT: usize = 165; pub const KILL: usize = 62; }

/// `f2fstest wberr2 DIR`: syncfs on a fresh open of the (re)mounted volume reports no stale error.
pub unsafe fn wberr2(dir: &[u8]) -> i32 {
    let mut db = [0u8; 256];
    for (i, &c) in dir.iter().enumerate().take(200) { db[i] = c; }
    let fd = open(db.as_ptr(), O_RDONLY, 0);
    if fd < 0 { out(b"FAIL open\n"); return 1; }
    let r = rc(leandros_libc::syscall::syscall1(nr::SYNCFS, fd as usize));
    close(fd);
    if r != 0 { out(b"FAIL syncfs-after-remount got="); out_dec(r); out(b"\n"); return 1; }
    out(b"WBERR2_PASS\n"); 0
}

/// 0 or the errno.
unsafe fn rc(r: isize) -> u64 { if r >= 0 { 0 } else { (-r) as u64 } }

unsafe fn fill_one(p: *const u8) -> bool {
    let fd = open(p, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return false; }
    let b = [0x33u8; 4096];
    let mut ok = true;
    for _ in 0..256 { if write(fd, b.as_ptr(), 4096) != 4096 { ok = false; break; } }
    leandros_libc::syscall::syscall1(nr::FSYNC, fd as usize);
    close(fd);
    ok
}

pub unsafe fn wberr(dir: &[u8]) -> i32 {
    let mut db = [0u8; 256];
    let (mut pb, mut pb2) = ([0u8; 256], [0u8; 256]);
    for (i, &c) in dir.iter().enumerate().take(200) { db[i] = c; }
    mkdir(db.as_ptr(), 0o755);
    let b0 = match crate::statfs_bfree(db.as_ptr()) { Some(v) => v, None => { out(b"FAIL statfs\n"); return 1; } };
    // Made before the volume is full: a new file needs a block for its inode, and there may be none left.
    let pbig = path(&mut pb2, dir, b"big", None);
    let fd_m = open(pbig, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd_m < 0 { out(b"FAIL create\n"); return 1; }
    let mut n = 0u64;
    loop {
        let free = crate::statfs_bfree(db.as_ptr()).unwrap_or(0);
        if free * 100 <= b0 * 2 { break; }
        if !fill_one(path(&mut pb, dir, b"f", Some(n))) { break; }
        n += 1;
    }
    let free = crate::statfs_bfree(db.as_ptr()).unwrap_or(0);
    out(b"FILLED "); out_dec(n); out(b" free="); out_dec(free); out(b"\n");
    let pa = path(&mut pb, dir, b"f", Some(0));
    let fd_a = open(pa, O_RDWR, 0);
    let fd_b = open(pbig, O_RDWR, 0);
    if fd_a < 0 || fd_b < 0 { out(b"FAIL open\n"); return 1; }
    if rc(leandros_libc::syscall::syscall2(nr::FTRUNCATE, fd_m as usize, BIG)) != 0 { out(b"FAIL ftruncate\n"); return 1; }
    let m = mmap(core::ptr::null_mut(), BIG, PROT_RW, MAP_SHARED, fd_m, 0);
    if m.is_null() || m as isize == -1 { out(b"FAIL mmap\n"); return 1; }
    let mut off = 0;
    while off < BIG { core::ptr::write_volatile(m.add(off), 0xA5); off += 4096; }
    munmap(m, BIG);
    close(fd_m);
    usleep(12_000_000);
    let mut bad = 0;
    let mut chk = |what: &[u8], got: u64, want: u64| {
        if got != want { out(b"FAIL "); out(what); out(b" got="); out_dec(got); out(b" want="); out_dec(want); out(b"\n"); bad += 1; }
    };
    chk(b"syncfs#1", rc(leandros_libc::syscall::syscall1(nr::SYNCFS, fd_a as usize)), ENOSPC);
    chk(b"syncfs#2", rc(leandros_libc::syscall::syscall1(nr::SYNCFS, fd_a as usize)), 0);
    chk(b"fsync-other-fd#1", rc(leandros_libc::syscall::syscall1(nr::FSYNC, fd_b as usize)), ENOSPC);
    chk(b"fsync-other-fd#2", rc(leandros_libc::syscall::syscall1(nr::FSYNC, fd_b as usize)), 0);
    let fd_c = open(pbig, O_RDWR, 0);
    chk(b"fsync-new-opener", rc(leandros_libc::syscall::syscall1(nr::FSYNC, fd_c as usize)), 0);
    let fd_d = open(pa, O_RDWR, 0);
    chk(b"syncfs-new-opener", rc(leandros_libc::syscall::syscall1(nr::SYNCFS, fd_d as usize)), 0);
    leandros_libc::syscall::syscall0(nr::SYNC);
    // lane f2fsmap: the error was reported on every open file; with all of them closed the sweeper (30 s) drops the
    // mapping, and a reopen sees no stale error. An errored file that is unlinked leaves nothing behind either.
    close(fd_a); close(fd_b); close(fd_c); close(fd_d);
    usleep(32_000_000);
    let fd_e = open(pbig, O_RDWR, 0);
    chk(b"fsync-after-sweep", rc(leandros_libc::syscall::syscall1(nr::FSYNC, fd_e as usize)), 0);
    // A forced remount to read-only that meets such pages: ENOSPC, still read-write, fsync says it once, the next one goes through.
    // (The background write-back may be faster: then another round.)
    let up = dir.iter().rposition(|&c| c == b'/').unwrap_or(0).max(1);
    let mut mp = [0u8; 256];
    for i in 0..up.min(200) { mp[i] = dir[i]; }
    let remnt = |fl: usize| {
        let d = if fl == 0 { core::ptr::null() } else { b"f2fs_ro=force\0".as_ptr() };
        rc(leandros_libc::syscall::syscall5(nr::MOUNT, b"none\0".as_ptr() as usize, mp.as_ptr() as usize, b"f2fs\0".as_ptr() as usize, 32 | fl, d as usize))
    };
    let m = mmap(core::ptr::null_mut(), BIG, PROT_RW, MAP_SHARED, fd_e, 0);
    if m.is_null() || m as isize == -1 { out(b"FAIL second mmap\n"); return 1; }
    let mut r = 0;
    for round in 0..3u8 {
        let mut off = 0;
        while off < BIG { core::ptr::write_volatile(m.add(off), round); off += 4096; }
        r = remnt(1);
        if r != 0 { break; }
        chk(b"read-write", remnt(0), 0);
        leandros_libc::syscall::syscall1(nr::FSYNC, fd_e as usize);
    }
    chk(b"remount with pages that do not fit", r, ENOSPC);
    let w = open(pbig, O_RDWR, 0);
    chk(b"open for writing after it", (w < 0) as u64, 0);
    close(w);
    chk(b"fsync after the remount", rc(leandros_libc::syscall::syscall1(nr::FSYNC, fd_e as usize)), ENOSPC);
    chk(b"fsync after the remount, again", rc(leandros_libc::syscall::syscall1(nr::FSYNC, fd_e as usize)), 0);
    chk(b"second remount", remnt(1), 0);
    chk(b"read-write at the end", remnt(0), 0);
    // The same while a program stores into the holes all the time: at most one forced remount fails, which ends it.
    let kid = fork();
    if kid == 0 {
        let mut v = 0u8;
        loop { v = v.wrapping_add(1); let mut off = 0; while off < BIG { core::ptr::write_volatile(m.add(off), v); off += 4096; } }
    }
    usleep(200_000);
    let first = remnt(1);
    if first != 0 { chk(b"remount under a writer", first, ENOSPC); chk(b"remount after the writer", remnt(1), 0); }
    let mut st = 0i32;
    usleep(200_000);
    let gone = wait4(kid, &mut st, 1, core::ptr::null_mut()); // WNOHANG
    chk(b"the writer's SIGBUS", if gone == kid { (st & 0x7f) as u64 } else { 0 }, 7);
    if gone != kid { leandros_libc::syscall::syscall2(nr::KILL, kid as usize, 9); wait4(kid, &mut st, 0, core::ptr::null_mut()); }
    chk(b"read-write after the writer", remnt(0), 0);
    munmap(m, BIG);
    close(fd_e);
    unlink(pbig);
    let mut k = 0;
    while k < n { unlink(path(&mut pb, dir, b"f", Some(k))); k += 1; }
    leandros_libc::syscall::syscall0(nr::SYNC);
    if bad == 0 { out(b"WBERR_PASS\n"); 0 } else { 1 }
}
