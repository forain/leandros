//! `f2fstest odreuse DIR prep`, `f2fstest odreuse DIR punch|zero|trunc` and `f2fstest renamedir DIR`: blocks freed
//! under a running O_DIRECT read must not show another file's data. For a small (64 MiB) volume of its own whose disk
//! reads slowly; `f2fsdiotest.py` provides both, and remounts after `prep` so that no block is cached.
//!
//! The data log moves forward, so on a large volume a freed block is not used again for a long time and no test can
//! fail. `prep` therefore writes DIR/ody (24 MiB of 0x11) and fills the rest of the volume but for about 4 MiB (of what
//! statfs shows: the file system keeps some 12 MiB more to itself, which odz can get as well). The
//! run reads ody with one direct pread into shared memory, frees its blocks once the first ones have arrived, writes
//! DIR/odz (0x77), which has to take the freed blocks, and watches the buffer until the read ends. FIEMAP tells
//! whether odz really got blocks that had not arrived when they were freed. If not, the run is `NO VERDICT`, exit code 2.
//!
//! `renamedir`: a directory that is replaced by rename while it is open gives its blocks back at the last close.

use leandros_libc::*;
use leandros_libc::syscall::{syscall3, syscall4};
use crate::churn::{out, out_dec, path};

#[cfg(target_arch = "aarch64")]
mod nr { pub const PREAD: usize = 67; pub const FSYNC: usize = 82; pub const FTRUNC: usize = 46; pub const IOCTL: usize = 29; pub const FALLOCATE: usize = 47; }
#[cfg(target_arch = "x86_64")]
mod nr { pub const PREAD: usize = 17; pub const FSYNC: usize = 74; pub const FTRUNC: usize = 77; pub const IOCTL: usize = 16; pub const FALLOCATE: usize = 285; }
#[cfg(target_arch = "aarch64")]
const O_DIRECT: i32 = 0o200000;
#[cfg(target_arch = "x86_64")]
const O_DIRECT: i32 = 0o40000;

const BLK: usize = 4096;
/// Size of ody, of odz, and what `prep` leaves free at most: with the file system's own reserve that is up to 16 MiB outside ody, so
/// at least 6 MiB of odz come out of ody.
const YS: usize = 24 << 20;
const ZS: usize = 22 << 20;
const LEFT: u64 = 4 << 20;
const PIECE: usize = 256 * 1024;
const FS_IOC_FIEMAP: usize = 0xc020_660b;
const MAX_EXT: usize = 512;

/// The device extents of a file, as (first block, blocks) in file order.
pub struct Extents { pub e: [(u64, u64); MAX_EXT], pub n: usize }

/// FIEMAP of `fd` from byte `from` to its end. None = the call failed.
pub unsafe fn extents(fd: i32, from: u64) -> Option<Extents> {
    const LEN: usize = 32 + MAX_EXT * 56;
    let m = mmap(core::ptr::null_mut(), LEN, 3, 0x22, -1, 0);
    if m as isize == -1 { return None; }
    let w = m as *mut u64;
    *w = from;
    *w.add(1) = u64::MAX - from;
    *(m.add(24) as *mut u32) = MAX_EXT as u32;
    let mut r = Extents { e: [(0, 0); MAX_EXT], n: 0 };
    let rc = syscall3(nr::IOCTL, fd as usize, FS_IOC_FIEMAP, m as usize);
    if rc == 0 {
        for i in 0..(*(m.add(20) as *const u32) as usize).min(MAX_EXT) {
            let x = m.add(32 + i * 56) as *const u64;
            let (phys, len) = (*x.add(1) / BLK as u64, (*x.add(2) + BLK as u64 - 1) / BLK as u64);
            if phys != 0 { r.e[r.n] = (phys, len); r.n += 1; } // 0: inline or unwritten
        }
    }
    munmap(m, LEN);
    if rc == 0 { Some(r) } else { None }
}

/// Leave out the first `n` blocks of a file without holes.
pub fn skip_blocks(x: &mut Extents, mut n: u64) {
    for e in &mut x.e[..x.n] {
        let k = n.min(e.1);
        *e = (e.0 + k, e.1 - k);
        n -= k;
    }
}

/// Blocks that are in both lists.
pub fn shared_blocks(a: &Extents, b: &Extents) -> u64 {
    let mut n = 0;
    for &(p, l) in &a.e[..a.n] {
        for &(q, k) in &b.e[..b.n] { n += (p + l).min(q + k).saturating_sub(p.max(q)); }
    }
    n
}

unsafe fn shared_map(n: usize) -> *mut u8 {
    let p = mmap(core::ptr::null_mut(), n, 3, 0x21, -1, 0); // MAP_SHARED | MAP_ANONYMOUS
    if p as isize == -1 { core::ptr::null_mut() } else { p }
}

/// Write `n` bytes of `v` and fsync. Returns what fitted.
unsafe fn put(p: *const u8, v: u8, n: usize) -> usize {
    let fd = open(p, O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return 0; }
    let b = shared_map(PIECE);
    if b.is_null() { close(fd); return 0; }
    for i in 0..PIECE { *b.add(i) = v; }
    let mut done = 0;
    while done < n {
        let w = write(fd, b, PIECE.min(n - done));
        if w <= 0 { break; }
        done += w as usize;
    }
    syscall3(nr::FSYNC, fd as usize, 0, 0);
    munmap(b, PIECE);
    close(fd);
    done
}

unsafe fn fail(what: &[u8]) -> i32 { out(b"FAIL odreuse "); out(what); out(b"\n"); 1 }

unsafe fn free_bytes(dir: &[u8]) -> u64 {
    let mut b = [0u8; 256];
    for (d, &c) in b.iter_mut().zip(dir).take(255) { *d = c; }
    crate::statfs_bfree(b.as_ptr()).unwrap_or(0) * BLK as u64
}

unsafe fn prep(dir: &[u8]) -> i32 {
    let (mut yb, mut zb, mut fb) = ([0u8; 256], [0u8; 256], [0u8; 256]);
    let (yp, zp, fp) = (path(&mut yb, dir, b"ody", None), path(&mut zb, dir, b"odz", None), path(&mut fb, dir, b"odfill", None));
    unlink(yp); unlink(zp); unlink(fp);
    if put(yp, 0x11, YS) != YS { return fail(b"prep: no room for ody (volume too small)"); }
    let free = free_bytes(dir);
    if free > 256 << 20 { unlink(yp); return fail(b"prep: volume too large, use one of 64 MiB"); }
    let want = free.saturating_sub(LEFT) as usize;
    let got = put(fp, 0x22, want);
    out(b"odreuse: filler "); out_dec(got as u64); out(b" bytes, free "); out_dec(free_bytes(dir)); out(b"\nPASS odreuse prep\n");
    0
}

unsafe fn race(dir: &[u8], op: &[u8]) -> i32 {
    let (mut yb, mut zb) = ([0u8; 256], [0u8; 256]);
    let (yp, zp) = (path(&mut yb, dir, b"ody", None), path(&mut zb, dir, b"odz", None));
    let f = open(yp, O_RDWR, 0);
    if f < 0 { return fail(b"open ody (run prep first)"); }
    let Some(mut before) = extents(f, 0) else { return fail(b"FIEMAP of ody") };
    // The buffer, then one page: read ended, its result.
    let sh = shared_map(YS + BLK);
    if sh.is_null() { return fail(b"shared buffer"); }
    let ended = sh.add(YS) as *mut u64;
    let result = ended.add(1) as *mut i64;
    let rd = fork();
    if rd == 0 {
        let d = open(yp, O_RDONLY | O_DIRECT, 0);
        let n = syscall4(nr::PREAD, d as usize, sh as usize, YS, 0);
        core::ptr::write_volatile(result, n as i64);
        core::ptr::write_volatile(ended, 1);
        exit(0);
    }
    if rd < 0 { return fail(b"fork"); }
    let running = || core::ptr::read_volatile(ended) == 0;
    while running() && core::ptr::read_volatile(sh) == 0 { usleep(1000); }
    let racing = running();
    // Only a block that has not arrived can bring foreign data.
    let arrived = (0..YS / BLK).rev().find(|&i| core::ptr::read_volatile(sh.add(i * BLK)) != 0).map_or(0, |i| i as u64 + 1);
    skip_blocks(&mut before, arrived);
    let e = match op {
        b"punch" => syscall4(nr::FALLOCATE, f as usize, 3, 0, YS),    // PUNCH_HOLE | KEEP_SIZE
        b"zero" => syscall4(nr::FALLOCATE, f as usize, 0x10, 0, YS),  // ZERO_RANGE
        _ => syscall3(nr::FTRUNC, f as usize, 0, 0),
    };
    let wrote = put(zp, 0x77, ZS);
    let z = open(zp, O_RDONLY, 0);
    let after = extents(z, 0);
    let foreign = || { let mut i = 0; while i < YS { if core::ptr::read_volatile(sh.add(i)) == 0x77 { return true; } i += BLK; } false };
    let mut seen = false;
    while running() && !seen { seen = foreign(); usleep(1000); }
    let mut st = 0i32;
    wait4(rd, &mut st, 0, core::ptr::null_mut());
    let left = foreign();
    let reused = after.map_or(0, |a| shared_blocks(&before, &a));
    let n = core::ptr::read_volatile(result);
    out(b"odreuse "); out(op); out(b": "); out_dec(reused); out(b" blocks reused after the first "); out_dec(arrived);
    out(b", "); out_dec(wrote as u64); out(b" bytes written\n");
    close(z); close(f); unlink(zp); unlink(yp);
    munmap(sh, YS + BLK);
    if e != 0 { return fail(b"the operation failed during the direct read"); }
    if n < 0 { return fail(b"the direct read failed"); }
    if seen { return fail(b"foreign data in the buffer of a running direct read"); }
    if left { return fail(b"foreign data returned by a direct read"); }
    if !racing || reused == 0 {
        out(b"NO VERDICT odreuse "); out(op);
        out(if racing { b": no freed block was used again\n" as &[u8] } else { b": the read ended too early\n" });
        return 2;
    }
    out(b"PASS odreuse "); out(op); out(b"\n");
    0
}

pub unsafe fn odreuse(dir: &[u8], op: &[u8]) -> i32 {
    match op {
        b"prep" => prep(dir),
        b"punch" | b"zero" | b"trunc" => race(dir, op),
        _ => fail(b"usage: odreuse DIR prep|punch|zero|trunc"),
    }
}

pub unsafe fn renamedir(dir: &[u8]) -> i32 {
    const ROUNDS: u64 = 64;
    let (mut ab, mut bb) = ([0u8; 256], [0u8; 256]);
    let (a, b) = (path(&mut ab, dir, b"rda", None), path(&mut bb, dir, b"rdb", None));
    rmdir(a); rmdir(b);
    let mut bad = 0u64;
    let mut round = || {
        if mkdir(a, 0o755) != 0 || mkdir(b, 0o755) != 0 { bad += 1; }
        let d = open(b, O_RDONLY, 0);
        if d < 0 || rename(a, b) != 0 { bad += 1; }
        close(d);
        if rmdir(b) != 0 { bad += 1; }
    };
    round(); // the directory's own growth
    let free0 = free_bytes(dir);
    for _ in 0..ROUNDS { round(); }
    if bad != 0 { out(b"FAIL renamedir: an operation failed\n"); return 1; }
    // Reclaimed by the close, or by the reaper within about a second.
    let lost = || free0.saturating_sub(free_bytes(dir)) / BLK as u64;
    for _ in 0..50 { if lost() < ROUNDS / 2 { break; } usleep(100_000); }
    let l = lost();
    out(b"renamedir: "); out_dec(l); out(b" blocks not given back\n");
    if l >= ROUNDS / 2 { out(b"FAIL renamedir\n"); return 1; }
    out(b"PASS renamedir\n");
    0
}
