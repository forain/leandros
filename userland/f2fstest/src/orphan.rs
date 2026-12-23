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

#[cfg(target_arch = "aarch64")]
const SYS_FALLOCATE: usize = 47;
#[cfg(target_arch = "x86_64")]
const SYS_FALLOCATE: usize = 285;

const FA_BLOCKS: usize = 256;
const FA_WRITTEN: usize = 7;

/// `f2fstest fallocdur_write DIR` (lane f2fsrange): fallocate 1 MiB (a reservation: NEW_ADDR slots, no
/// device blocks), write one block into it, fsync. statfs f_bfree must have dropped by the whole range
/// right after the fallocate. Prints SYNCED and sleeps; the host test powers the machine off and
/// `fallocdur_verify` checks the result after the next mount.
pub unsafe fn fallocdur_write(dir: &[u8]) -> i32 {
    let mut db = [0u8; 256];
    let mut pb = [0u8; 256];
    for (i, &c) in dir.iter().enumerate().take(200) { db[i] = c; }
    let p = path(&mut pb, dir, b"fa", None);
    let base = match crate::statfs_bfree(db.as_ptr()) { Some(v) => v, None => { out(b"FAIL fallocdur statfs\n"); return 1; } };
    let fd = open(p, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { out(b"FAIL fallocdur open\n"); return 1; }
    if leandros_libc::syscall::syscall4(SYS_FALLOCATE, fd as usize, 0, 0, FA_BLOCKS * 4096) != 0 { out(b"FAIL fallocdur fallocate\n"); return 1; }
    let after = crate::statfs_bfree(db.as_ptr()).unwrap_or(0);
    out(b"fallocdur base="); out_dec(base); out(b" after="); out_dec(after); out(b"\n");
    if after + (FA_BLOCKS as u64 - 2) > base { out(b"FAIL fallocdur bfree did not drop at fallocate\n"); return 1; }
    let mut buf = [0u8; 4096];
    for b in buf.iter_mut() { *b = pat(FA_WRITTEN); }
    if pwrite_all(fd, &buf, FA_WRITTEN * 4096) != 4096 { out(b"FAIL fallocdur write\n"); return 1; }
    let w = crate::statfs_bfree(db.as_ptr()).unwrap_or(0);
    // The write consumed one reservation: free space stays (a node block may move it by one).
    if w + 2 < after || w > after + 2 { out(b"FAIL fallocdur bfree moved at write\n"); return 1; }
    if leandros_libc::syscall::syscall1(SYS_FSYNC, fd as usize) != 0 { out(b"FAIL fallocdur fsync\n"); return 1; }
    out(b"SYNCED\n");
    let ts = [60i64, 0i64];
    loop { leandros_libc::syscall::syscall2(SYS_NANOSLEEP, ts.as_ptr() as usize, 0); }
}

unsafe fn pwrite_all(fd: i32, buf: &[u8], off: usize) -> isize {
    #[cfg(target_arch = "aarch64")]
    const SYS_PWRITE: usize = 68;
    #[cfg(target_arch = "x86_64")]
    const SYS_PWRITE: usize = 18;
    leandros_libc::syscall::syscall4(SYS_PWRITE, fd as usize, buf.as_ptr() as usize, buf.len(), off)
}

/// `f2fstest fallocdur_verify DIR`: after the power cut the file is 1 MiB, block 7 holds its pattern,
/// every other block reads zero, a write into a reserved block works, and removing the file gives the
/// remaining reservation back to statfs (the count survived the crash).
pub unsafe fn fallocdur_verify(dir: &[u8]) -> i32 {
    let mut db = [0u8; 256];
    let mut pb = [0u8; 256];
    for (i, &c) in dir.iter().enumerate().take(200) { db[i] = c; }
    let p = path(&mut pb, dir, b"fa", None);
    let fd = open(p, O_RDWR, 0);
    if fd < 0 { out(b"FAIL fallocdur verify: file lost\n"); return 1; }
    let end = lseek(fd, 0, 2);
    if end != (FA_BLOCKS * 4096) as _ { out(b"FAIL fallocdur verify: size "); out_dec(end as u64); out(b"\n"); return 1; }
    lseek(fd, 0, 0);
    let mut buf = [0u8; 4096];
    for i in 0..FA_BLOCKS {
        if read(fd, buf.as_mut_ptr(), 4096) != 4096 { out(b"FAIL fallocdur verify: short file at block "); out_dec(i as u64); out(b"\n"); return 1; }
        let want = if i == FA_WRITTEN { pat(i) } else { 0 };
        if buf.iter().any(|&b| b != want) { out(b"FAIL fallocdur verify: bad data at block "); out_dec(i as u64); out(b"\n"); return 1; }
    }
    for b in buf.iter_mut() { *b = 0xc3; }
    if pwrite_all(fd, &buf, 100 * 4096) != 4096 { out(b"FAIL fallocdur verify: write into reservation\n"); return 1; }
    close(fd);
    let before = crate::statfs_bfree(db.as_ptr()).unwrap_or(0);
    if unlink(p) != 0 { out(b"FAIL fallocdur verify: unlink\n"); return 1; }
    let after = crate::statfs_bfree(db.as_ptr()).unwrap_or(0);
    out(b"fallocdur verify: before="); out_dec(before); out(b" after="); out_dec(after); out(b"\n");
    if after < before + (FA_BLOCKS as u64 - 8) { out(b"FAIL fallocdur verify: reservation not refunded\n"); return 1; }
    out(b"fallocdur verify: PASS\n");
    0
}

#[cfg(target_arch = "aarch64")]
const SYS_FTRUNCATE: usize = 46;
#[cfg(target_arch = "x86_64")]
const SYS_FTRUNCATE: usize = 77;

/// `f2fstest rsvcut DIR MODE` (lane f2fsreserve): leave a crash image with fallocate reservations in
/// each state the mount-time reservation count must reconstruct, print SYNCED/HELD and sleep; the host
/// test powers the machine off. MODE: `new` (fallocate + fsync of a new file), `inplace` (a checkpoint
/// holds the reservation, then one write into it + fsync), `punch` (a checkpoint holds it, then a
/// punched hole + truncate + fsync), `orphan` (reservation + one write + fsync, unlinked while open,
/// checkpoint), `multi` (several files, several fsyncs each, see `rsvcut_multi`), `full` (names
/// restored on a volume over-full with reservations, see `rsvcut_full`).
pub unsafe fn rsvcut(dir: &[u8], mode: &[u8]) -> i32 {
    if mode == b"multi" || mode == b"full" {
        let r = if mode == b"multi" { rsvcut_multi(dir) } else { rsvcut_full(dir) };
        if r != 0 { return r; }
        out(b"SYNCED\n");
        let ts = [60i64, 0i64];
        loop { leandros_libc::syscall::syscall2(SYS_NANOSLEEP, ts.as_ptr() as usize, 0); }
    }
    let mut pb = [0u8; 256];
    let mut nb = [0u8; 32];
    nb[..3].copy_from_slice(b"rc-");
    let ml = mode.len().min(20);
    nb[3..3 + ml].copy_from_slice(&mode[..ml]);
    if mode == b"new" {
        // The first fsync of a mount takes a checkpoint: spend it on another file, so the fsync below
        // writes a roll-forward record (with the new file's name).
        let mut pb2 = [0u8; 256];
        let pre = open(path(&mut pb2, dir, b"rc-pre", None), O_CREAT | O_RDWR | O_TRUNC, 0o644);
        if pre < 0 || pwrite_all(pre, b"pre", 0) != 3 || leandros_libc::syscall::syscall1(SYS_FSYNC, pre as usize) != 0 {
            out(b"FAIL rsvcut pre\n"); return 1;
        }
    }
    let p = path(&mut pb, dir, &nb[..3 + ml], None);
    let fd = open(p, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { out(b"FAIL rsvcut open\n"); return 1; }
    let fa = |mode: usize, off: usize, len: usize| leandros_libc::syscall::syscall4(SYS_FALLOCATE, fd as usize, mode, off, len);
    if fa(0, 0, FA_BLOCKS * 4096) != 0 { out(b"FAIL rsvcut fallocate\n"); return 1; }
    let mut buf = [0u8; 4096];
    for b in buf.iter_mut() { *b = 0x6d; }
    let fsync = || leandros_libc::syscall::syscall1(SYS_FSYNC, fd as usize);
    let done: &[u8] = match mode {
        b"new" => { if fsync() != 0 { out(b"FAIL rsvcut fsync\n"); return 1; } b"SYNCED\n" }
        b"inplace" => {
            leandros_libc::syscall::syscall0(SYS_SYNC);
            if pwrite_all(fd, &buf, 10 * 4096) != 4096 { out(b"FAIL rsvcut write\n"); return 1; }
            if fsync() != 0 { out(b"FAIL rsvcut fsync\n"); return 1; }
            b"SYNCED\n"
        }
        b"punch" => {
            leandros_libc::syscall::syscall0(SYS_SYNC);
            // FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE over blocks 64..128, then cut the file to 200 blocks.
            if fa(3, 64 * 4096, 64 * 4096) != 0 { out(b"FAIL rsvcut punch\n"); return 1; }
            if leandros_libc::syscall::syscall2(SYS_FTRUNCATE, fd as usize, 200 * 4096) != 0 { out(b"FAIL rsvcut truncate\n"); return 1; }
            if fsync() != 0 { out(b"FAIL rsvcut fsync\n"); return 1; }
            b"SYNCED\n"
        }
        b"orphan" => {
            if pwrite_all(fd, &buf, 3 * 4096) != 4096 { out(b"FAIL rsvcut write\n"); return 1; }
            if fsync() != 0 { out(b"FAIL rsvcut fsync\n"); return 1; }
            if unlink(p) != 0 { out(b"FAIL rsvcut unlink\n"); return 1; }
            leandros_libc::syscall::syscall0(SYS_SYNC);
            b"HELD\n"
        }
        _ => { out(b"FAIL rsvcut mode\n"); return 1; }
    };
    out(done);
    let ts = [60i64, 0i64];
    loop { leandros_libc::syscall::syscall2(SYS_NANOSLEEP, ts.as_ptr() as usize, 0); }
}

unsafe fn resv(fd: i32, blocks: usize) -> bool {
    leandros_libc::syscall::syscall4(SYS_FALLOCATE, fd as usize, 0, 0, blocks * 4096) == 0
}
unsafe fn fsynced(fd: i32) -> bool { leandros_libc::syscall::syscall1(SYS_FSYNC, fd as usize) == 0 }

/// One replay with several records of several inodes, all with reservations: six files, each
/// fallocate + fsync, a write into it + fsync, a punched hole + fsync (45 of 64 blocks stay reserved).
/// The even ones are in the checkpoint already, the odd ones come with their names.
unsafe fn rsvcut_multi(dir: &[u8]) -> i32 {
    let mut pb = [0u8; 256];
    let buf = [0x6du8; 4096];
    let mut fds = [-1i32; 6];
    for round in 0..2 {
        for i in (round..6).step_by(2) {
            fds[i] = open(path(&mut pb, dir, b"rcm-", Some(i as u64)), O_CREAT | O_RDWR | O_TRUNC, 0o644);
            if fds[i] < 0 { out(b"FAIL rsvcut multi open\n"); return 1; }
        }
        if round == 0 { leandros_libc::syscall::syscall0(SYS_SYNC); }
    }
    for &fd in &fds { if !resv(fd, 64) || !fsynced(fd) { out(b"FAIL rsvcut multi fallocate\n"); return 1; } }
    for &fd in &fds {
        for b in 0..3 { if pwrite_all(fd, &buf, b * 9 * 4096) != 4096 { out(b"FAIL rsvcut multi write\n"); return 1; } }
        if !fsynced(fd) { out(b"FAIL rsvcut multi fsync\n"); return 1; }
    }
    for &fd in &fds {
        // FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE
        if leandros_libc::syscall::syscall4(SYS_FALLOCATE, fd as usize, 3, 32 * 4096, 16 * 4096) != 0 || !fsynced(fd) {
            out(b"FAIL rsvcut multi punch\n"); return 1;
        }
    }
    0
}

/// A name must come back although the replay leaves no free space. The checkpoint holds file A with
/// 60 % of the free blocks reserved; A is then unlinked and B takes 60 % and is fsynced, so the replay
/// has both. New files in directories of 176 to 186 names follow, one fsync each: for at least one of
/// them the directory is at the end of its inline entries and the restored name needs new blocks.
unsafe fn rsvcut_full(dir: &[u8]) -> i32 {
    let mut db = [0u8; 256];
    for (i, &c) in dir.iter().enumerate().take(200) { db[i] = c; }
    let (mut pb, mut sb) = ([0u8; 256], [0u8; 256]);
    for d in 176..=186u64 {
        let sub = path(&mut sb, dir, b"rcf-d", Some(d));
        if mkdir(sub, 0o755) != 0 { out(b"FAIL rsvcut full mkdir\n"); return 1; }
        let n = (0..256).take_while(|&i| *sub.add(i) != 0).count();
        for f in 0..d {
            let fd = open(path(&mut pb, core::slice::from_raw_parts(sub, n), b"f", Some(f)), O_CREAT | O_RDWR, 0o644);
            if fd < 0 { out(b"FAIL rsvcut full fill\n"); return 1; }
            close(fd);
        }
    }
    let free = match crate::statfs_bfree(db.as_ptr()) { Some(v) => v as usize, None => { out(b"FAIL rsvcut full statfs\n"); return 1; } };
    let want = free / 10 * 6;
    let a = path(&mut pb, dir, b"rcf-a", None);
    let fd = open(a, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 || !resv(fd, want) { out(b"FAIL rsvcut full reserve a\n"); return 1; }
    close(fd);
    leandros_libc::syscall::syscall0(SYS_SYNC);
    if unlink(a) != 0 { out(b"FAIL rsvcut full unlink\n"); return 1; }
    let fd = open(path(&mut pb, dir, b"rcf-b", None), O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 || !resv(fd, want) || !fsynced(fd) { out(b"FAIL rsvcut full reserve b\n"); return 1; }
    for d in 176..=186u64 {
        let sub = path(&mut sb, dir, b"rcf-d", Some(d));
        let n = (0..256).take_while(|&i| *sub.add(i) != 0).count();
        let fd = open(path(&mut pb, core::slice::from_raw_parts(sub, n), b"new", None), O_CREAT | O_RDWR, 0o644);
        if fd < 0 || !fsynced(fd) { out(b"FAIL rsvcut full new file\n"); return 1; }
        close(fd);
    }
    0
}
