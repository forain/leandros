//! `f2fstest crash DIR SEED` / `f2fstest crashscan DIR` — crash consistency
//! (lane f2fsync). Driven by `.claude/skills/run-leandros/f2fscrashtest.py`.
//!
//! `crash` creates DIR and runs until it is killed (or an fsync fails), mixing
//! appends, in-place block rewrites, new files, rename-replace and directory
//! churn, and prints one line for every operation whose durability it may
//! claim, *after* the fsync returned:
//!
//!   A k size        a<k> (append-only) is durable up to `size`
//!   W k g b n       blocks [b, b+n) of o<k> are being rewritten with gen g
//!   Z k g b n       ... are being punched (PUNCH_HOLE) or zeroed (ZERO_RANGE) as gen g (lane
//!                   fsrange; an `O` line for g follows once fsynced); half of them are then reserved again with
//!                   fallocate, which reads as zeros as well
//!   O k g b n       ... and that rewrite was fsynced
//!   N id size       new file n<id> was created, written and fsynced
//!   U id            n<id> was unlinked (not durable)
//!   T k g size      tmp t<k> written with gen g (then fsynced, renamed to r<k>)
//!   R k g           the rename of gen g to r<k> returned (not durable)
//!   Y n             the n-th RENAME_EXCHANGE of p0/e (first a directory) and p1/e (first a file) is about to be made
//!   X n             ... and an fsync of the file made it durable
//!   HN e            new file h<e> was created, filled and fsynced; h<e-1> goes after that
//!   H e i at len    these bytes of h<e> are being punched or zeroed, the i-th time; the range begins and ends anywhere
//!   HF e m          the first m of them were fsynced
//!
//! `crashscan` prints what survived (`SA`, `SO`, `SN`, `SR`, `SX`, `SH` lines; `bad`
//! marks content that is not the pattern it should be) and the harness
//! compares it with those claims.
//!
//! Content: append files are `fill(key k)` by offset; every other file
//! carries a header word (`MARK | gen`) at the start of each 4 KiB block
//! (o<k>) or of the file (n, r) followed by `fill(key, gen)` words.

use leandros_libc::*;
use crate::churn::{fill, word, out, out_dec, errno, path, Rng};

const NA: usize = 6;
const NO: usize = 3;
const NR: usize = 3;
const OBLK: u64 = 64;

/// First block of the rewritten range of `o<k>`. The last file's lies behind a hole, past the inode and both direct nodes
/// (923 + 2 * 1018 blocks at most): its blocks hang below an indirect node.
const fn obase(k: usize) -> u64 { if k == NO - 1 { 4000 } else { 0 } }
const MARK: u64 = 0xC0DE_0000_0000_0000;
/// The "gen" `crashscan` reports (`SO k b ZGEN`) for a block that is all zeros: it was punched or zeroed.
const ZGEN: u64 = 1 << 40;

#[cfg(target_arch = "aarch64")] const SYS_FALLOCATE: usize = 47;
#[cfg(target_arch = "x86_64")]  const SYS_FALLOCATE: usize = 285;

#[cfg(target_arch = "aarch64")] const SYS_SYNC: usize = 81;
#[cfg(target_arch = "x86_64")]  const SYS_SYNC: usize = 162;

#[cfg(target_arch = "aarch64")] const SYS_RENAMEAT2: usize = 276;
#[cfg(target_arch = "x86_64")]  const SYS_RENAMEAT2: usize = 316;

/// Bytes of a file h<e>, and how often it is punched before the next one.
const HLEN: u64 = 12 * 4096;
const HOPS: u64 = 24;
fn hkey(e: u64) -> u64 { 0x400_0000_0000 + e }
/// Make h<e> and claim it.
unsafe fn new_h(dir: &[u8], e: u64, buf: &mut [u8]) -> Result<(), i32> {
    let mut pb = [0u8; 256];
    let fd = open(path(&mut pb, dir, b"h", Some(e)), O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return Err(fail(b"CRASH create")); }
    fill(&mut buf[..HLEN as usize], hkey(e), 0);
    if !write_all(fd, &buf[..HLEN as usize]) { return Err(fail(b"WRITE_FAIL")); }
    if !fsync(fd) { out(b"FSYNC_FAIL\n"); return Err(3); }
    close(fd);
    line(b"HN", &[e]);
    Ok(())
}

static mut CBUF: [u8; 65536] = [0; 65536];

fn okey(k: usize, g: u64) -> u64 { 0x100_0000_0000 + ((k as u64) << 32) + g }
fn nkey(id: u64) -> u64 { 0x200_0000_0000 + id }
fn rkey(k: usize, g: u64) -> u64 { 0x300_0000_0000 + ((k as u64) << 32) + g }

#[cfg(target_arch = "aarch64")]
const SYS_FSYNC: usize = 82;
#[cfg(target_arch = "x86_64")]
const SYS_FSYNC: usize = 74;

unsafe fn fsync(fd: i32) -> bool {
    leandros_libc::syscall::syscall1(SYS_FSYNC, fd as usize) == 0
}

unsafe fn line(tag: &[u8], v: &[u64]) {
    let mut b = [0u8; 128];
    let mut n = 0;
    for &c in tag { b[n] = c; n += 1; }
    for &x in v {
        b[n] = b' '; n += 1;
        let mut d = [0u8; 20];
        let mut i = d.len();
        let mut y = x;
        loop { i -= 1; d[i] = b'0' + (y % 10) as u8; y /= 10; if y == 0 { break; } }
        for &c in &d[i..] { b[n] = c; n += 1; }
    }
    b[n] = b'\n'; n += 1;
    out(&b[..n]);
}

/// A whole marked file/block: `MARK|gen`, then the pattern of `key` from
/// byte 8 (`off` = the block's byte offset within its file).
fn marked(buf: &mut [u8], key: u64, gen: u64, off: u64) {
    fill(buf, key, off);
    buf[..8].copy_from_slice(&(MARK | gen).to_le_bytes());
}

/// `dio_zc_bytes` of /proc/f2fsstat: what direct I/O moved without a copy.
unsafe fn zc_bytes() -> u64 {
    let fd = open(b"/proc/f2fsstat\0".as_ptr(), O_RDONLY, 0);
    if fd < 0 { return 0; }
    let mut b = [0u8; 4096];
    let n = read(fd, b.as_mut_ptr(), b.len());
    close(fd);
    let b = &b[..n.max(0) as usize];
    let key = b"dio_zc_bytes";
    let Some(i) = b.windows(key.len()).position(|w| w == key) else { return 0 };
    b[i + key.len()..].iter().skip_while(|c| !c.is_ascii_digit()).take_while(|c| c.is_ascii_digit()).fold(0, |v, &c| v * 10 + (c - b'0') as u64)
}

unsafe fn write_all(fd: i32, b: &[u8]) -> bool {
    write(fd, b.as_ptr(), b.len()) == b.len() as isize
}

unsafe fn fail(what: &[u8]) -> i32 {
    out(what); out(b" errno="); out_dec(errno()); out(b"\n");
    4
}

#[cfg(target_arch = "aarch64")] const SYS_IOCTL: usize = 29;
#[cfg(target_arch = "x86_64")]  const SYS_IOCTL: usize = 16;

/// `buf` to byte `at` of file `p` through loop device `dev`; `sync` 1: made durable by fsync of the device, 2: by
/// O_DSYNC. 0, 1 (the write failed) or 2 (the fsync failed).
unsafe fn loop_write(dev: *const u8, p: *const u8, buf: &[u8], at: u64, sync: u64) -> i32 {
    let ioctl = |fd: i32, cmd: usize, arg: usize| leandros_libc::syscall::syscall3(SYS_IOCTL, fd as usize, cmd, arg);
    let file = open(p, O_RDWR, 0);
    let fd = open(dev, O_RDWR | if sync == 2 { 0o10000 } else { 0 }, 0);
    if file < 0 || fd < 0 || ioctl(fd, 0x4C00, file as usize) != 0 { return 1; } // LOOP_SET_FD
    close(file);
    let r = if lseek(fd, at as off_t, SEEK_SET) != at as off_t || !write_all(fd, buf) { if sync == 2 { 2 } else { 1 } }
        else if sync == 1 && !fsync(fd) { 2 } else { 0 };
    ioctl(fd, 0x4C01, 0); // LOOP_CLR_FD
    close(fd);
    r
}

/// `looped`: only the rewrites of o<k>, through a loop device on the file, so that nothing but the flush of that device
/// makes them durable.
/// `direct`: most rewrites of o<k> are O_DIRECT writes of up to 32 blocks from a page-aligned buffer, and now and then
/// everything is synced, because only blocks that a checkpoint has can be written without a copy (`f2fs.diozc=1`). `ZC n`
/// lines say how many bytes went that way so far.
pub unsafe fn crash(dir: &[u8], seed: u64, looped: bool, direct: bool) -> i32 {
    let mut pb = [0u8; 256];
    let mut pc = [0u8; 256];
    let buf = &mut *core::ptr::addr_of_mut!(CBUF);
    let dirz = path(&mut pb, dir, b"", None);
    // `path` appends "/": strip it for mkdir.
    let dl = dir.len();
    pb[dl] = 0;
    if mkdir(dirz, 0o755) != 0 { return fail(b"CRASH mkdir"); }
    let mut asz = [0u64; NA];
    for k in 0..NA {
        let fd = open(path(&mut pb, dir, b"a", Some(k as u64)), O_CREAT | O_RDWR | O_TRUNC, 0o644);
        if fd < 0 { return fail(b"CRASH create"); }
        if !fsync(fd) { out(b"FSYNC_FAIL\n"); return 3; }
        close(fd);
    }
    for k in 0..NO {
        let fd = open(path(&mut pb, dir, b"o", Some(k as u64)), O_CREAT | O_RDWR | O_TRUNC, 0o644);
        if fd < 0 { return fail(b"CRASH create"); }
        if lseek(fd, (obase(k) * 4096) as off_t, SEEK_SET) < 0 { return fail(b"CRASH lseek"); }
        for b in 0..OBLK {
            marked(&mut buf[..4096], okey(k, 0), 0, b * 4096);
            if !write_all(fd, &buf[..4096]) { return fail(b"WRITE_FAIL"); }
        }
        if !fsync(fd) { out(b"FSYNC_FAIL\n"); return 3; }
        close(fd);
    }
    // The pair that is exchanged: p0/e a directory with one file in it, p1/e a file.
    for k in 0..2 { if mkdir(path(&mut pb, dir, b"p", Some(k)), 0o755) != 0 { return fail(b"CRASH mkdir"); } }
    if mkdir(path(&mut pb, dir, b"p0/e", None), 0o755) != 0 { return fail(b"CRASH mkdir"); }
    for n in [&b"p0/e/m"[..], b"p1/e"] {
        let fd = open(path(&mut pb, dir, n, None), O_CREAT | O_RDWR | O_TRUNC, 0o644);
        if fd < 0 { return fail(b"CRASH create"); }
        if !write_all(fd, b"pair") { return fail(b"WRITE_FAIL"); }
        if !fsync(fd) { out(b"FSYNC_FAIL\n"); return 3; }
        close(fd);
    }
    if !looped { if let Err(r) = new_h(dir, 0, buf) { return r; } }
    let (mut he, mut hn) = (0u64, 0u64);
    let mut nx = 0u64;
    let mut dev = *b"/dev/loop\0\0\0\0";
    if looped {
        let c = open(b"/dev/loop-control\0".as_ptr(), O_RDWR, 0);
        let n = leandros_libc::syscall::syscall3(SYS_IOCTL, c as usize, 0x4C82, 0) as i64; // LOOP_CTL_GET_FREE
        if c < 0 || n < 0 || n > 99 { return fail(b"CRASH loop"); }
        close(c);
        let i = if n > 9 { dev[9] = b'0' + (n / 10) as u8; 10 } else { 9 };
        dev[i] = b'0' + (n % 10) as u8;
    }
    let dbuf = if direct { mmap(core::ptr::null_mut(), 32 * 4096, 3, 0x22, -1, 0) } else { core::ptr::null_mut() };
    if dbuf as isize == -1 { return fail(b"CRASH mmap"); }
    out(b"SETUP\n");
    let mut rng = Rng(0x5EED_C0DE_0000_0000 ^ seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let mut gen = 0u64;
    let mut rgen = [0u64; NR];
    let mut nid = 0u64;
    let mut live: [u64; 32] = [u64::MAX; 32];
    let mut op = 0u64;
    loop {
        op += 1;
        if direct && op % 16 == 0 {
            leandros_libc::syscall::syscall3(SYS_SYNC, 0, 0, 0);
            if op % 64 == 0 { line(b"ZC", &[zc_bytes()]); }
        }
        let r = if looped || direct && rng.below(2) == 0 { 40 } else { rng.below(106) };
        if r < 40 {
            // Append.
            let k = rng.below(NA as u64) as usize;
            let len = 8 * (1 + rng.below(2500)) as usize;
            fill(&mut buf[..len], k as u64, asz[k]);
            let fd = open(path(&mut pb, dir, b"a", Some(k as u64)), O_WRONLY | O_APPEND, 0);
            if fd < 0 { return fail(b"CRASH open"); }
            if !write_all(fd, &buf[..len]) { return fail(b"WRITE_FAIL"); }
            asz[k] += len as u64;
            if rng.below(2) == 0 {
                if !fsync(fd) { out(b"FSYNC_FAIL\n"); return 3; }
                line(b"A", &[k as u64, asz[k]]);
            }
            close(fd);
        } else if r < 65 {
            // Rewrite blocks of o<k> in place.
            let k = rng.below(NO as u64) as usize;
            let b = rng.below(OBLK);
            let n = 1 + rng.below(16.min(OBLK - b));
            gen += 1;
            if direct && rng.below(4) != 0 {
                let n = 8 + rng.below(25);
                let b = rng.below(OBLK - n + 1);
                line(b"W", &[k as u64, gen, b, n]);
                let d = core::slice::from_raw_parts_mut(dbuf, n as usize * 4096);
                for (q, c) in d.chunks_mut(4096).enumerate() { marked(c, okey(k, gen), gen, (b + q as u64) * 4096); }
                let dsync = rng.below(5) == 0;
                let fd = open(path(&mut pb, dir, b"o", Some(k as u64)), O_RDWR | crate::odirect::O_DIRECT | if dsync { 0o10000 } else { 0 }, 0);
                if fd < 0 { return fail(b"CRASH open"); }
                let at = ((obase(k) + b) * 4096) as off_t;
                if lseek(fd, at, SEEK_SET) != at || !write_all(fd, d) { return fail(b"WRITE_FAIL"); }
                if dsync || rng.below(10) < 5 {
                    if !dsync && !fsync(fd) { out(b"FSYNC_FAIL\n"); return 3; }
                    line(b"O", &[k as u64, gen, b, n]);
                }
                close(fd);
                if op % 64 == 0 { line(b"TICK", &[op]); }
                continue;
            }
            if !looped && rng.below(4) == 0 {
                // Punch a hole or zero the blocks (KEEP_SIZE: the file stays OBLK blocks long).
                let mode = if rng.below(2) == 0 { 0x02 | 0x01 } else { 0x10 | 0x01 };
                line(b"Z", &[k as u64, gen, b, n]);
                let fd = open(path(&mut pb, dir, b"o", Some(k as u64)), O_RDWR, 0);
                if fd < 0 { return fail(b"CRASH open"); }
                let at = ((obase(k) + b) * 4096) as usize;
                if leandros_libc::syscall::syscall4(SYS_FALLOCATE, fd as usize, mode, at, (n * 4096) as usize) != 0 {
                    return fail(b"FALLOC_FAIL");
                }
                // Half of them become a reservation, which reads as zeros too; a later rewrite allocates it. (ENOSPC on a
                // full volume leaves the hole, or part of it reserved.)
                if rng.below(2) == 0 && !matches!(leandros_libc::syscall::syscall4(SYS_FALLOCATE, fd as usize, 0, at, (n * 4096) as usize), 0 | -28) {
                    return fail(b"FALLOC_FAIL");
                }
                if rng.below(10) < 6 {
                    if !fsync(fd) { out(b"FSYNC_FAIL\n"); return 3; }
                    line(b"O", &[k as u64, gen, b, n]);
                }
                close(fd);
                continue;
            }
            line(b"W", &[k as u64, gen, b, n]);
            if looped {
                for q in 0..n as usize {
                    marked(&mut buf[q * 4096..(q + 1) * 4096], okey(k, gen), gen, (b + q as u64) * 4096);
                }
                let sync = rng.below(3);
                match loop_write(&dev as *const u8, path(&mut pb, dir, b"o", Some(k as u64)), &buf[..n as usize * 4096], (obase(k) + b) * 4096, sync) {
                    0 => if sync != 0 { line(b"O", &[k as u64, gen, b, n]); },
                    1 => return fail(b"WRITE_FAIL"),
                    _ => { out(b"FSYNC_FAIL\n"); return 3; }
                }
                if op % 64 == 0 { line(b"TICK", &[op]); }
                continue;
            }
            let fd = open(path(&mut pb, dir, b"o", Some(k as u64)), O_RDWR, 0);
            if fd < 0 { return fail(b"CRASH open"); }
            for q in 0..n as usize {
                marked(&mut buf[q * 4096..(q + 1) * 4096], okey(k, gen), gen, (b + q as u64) * 4096);
            }
            let at = ((obase(k) + b) * 4096) as off_t;
            if lseek(fd, at, SEEK_SET) != at
                || !write_all(fd, &buf[..n as usize * 4096]) { return fail(b"WRITE_FAIL"); }
            if rng.below(10) < 6 {
                if !fsync(fd) { out(b"FSYNC_FAIL\n"); return 3; }
                line(b"O", &[k as u64, gen, b, n]);
            }
            close(fd);
        } else if r < 80 {
            // A new file, fsynced; sometimes an older one goes.
            let id = nid;
            nid += 1;
            let size = 8 * (1 + rng.below(6000)) as usize;
            marked(&mut buf[..size], nkey(id), id, 0);
            let fd = open(path(&mut pb, dir, b"n", Some(id)), O_CREAT | O_RDWR | O_TRUNC, 0o644);
            if fd < 0 { return fail(b"CRASH create"); }
            if !write_all(fd, &buf[..size]) { return fail(b"WRITE_FAIL"); }
            if !fsync(fd) { out(b"FSYNC_FAIL\n"); return 3; }
            close(fd);
            line(b"N", &[id, size as u64]);
            let slot = (id % 32) as usize;
            let old = live[slot];
            live[slot] = id;
            if old != u64::MAX || rng.below(10) < 3 {
                let victim = if old != u64::MAX { old } else { live[rng.below(32) as usize] };
                if victim != u64::MAX && victim != id {
                    if unlink(path(&mut pb, dir, b"n", Some(victim))) == 0 { line(b"U", &[victim]); }
                    for v in live.iter_mut() { if *v == victim { *v = u64::MAX; } }
                }
            }
        } else if r < 90 {
            // Replace r<k> through a fsynced temporary.
            let k = rng.below(NR as u64) as usize;
            rgen[k] += 1;
            let g = rgen[k];
            let size = 8 * (1 + rng.below(3000)) as usize;
            line(b"T", &[k as u64, g, size as u64]);
            marked(&mut buf[..size], rkey(k, g), g, 0);
            let t = path(&mut pb, dir, b"t", Some(k as u64));
            let fd = open(t, O_CREAT | O_RDWR | O_TRUNC, 0o644);
            if fd < 0 { return fail(b"CRASH create"); }
            if !write_all(fd, &buf[..size]) { return fail(b"WRITE_FAIL"); }
            if !fsync(fd) { out(b"FSYNC_FAIL\n"); return 3; }
            close(fd);
            if rename(t, path(&mut pc, dir, b"r", Some(k as u64))) != 0 { return fail(b"CRASH rename"); }
            line(b"R", &[k as u64, g]);
        } else if r < 95 {
            // Exchange the pair; fsync the file at times.
            nx += 1;
            line(b"Y", &[nx]);
            if leandros_libc::syscall::syscall5(SYS_RENAMEAT2, -100isize as usize, path(&mut pb, dir, b"p0/e", None) as usize,
                                                -100isize as usize, path(&mut pc, dir, b"p1/e", None) as usize, 2) != 0 { return fail(b"CRASH exchange"); }
            if rng.below(2) == 0 {
                let fd = open(path(&mut pb, dir, if nx % 2 == 1 { b"p0/e" } else { b"p1/e" }, None), O_RDWR, 0);
                if fd < 0 { return fail(b"CRASH open"); }
                if !fsync(fd) { out(b"FSYNC_FAIL\n"); return 3; }
                close(fd);
                line(b"X", &[nx]);
            }
        } else if r >= 100 {
            // Punch or zero bytes of h<e>, from anywhere to anywhere: the blocks at the ends stay, with zeros in them.
            if hn == HOPS {
                if let Err(r) = new_h(dir, he + 1, buf) { return r; }
                unlink(path(&mut pb, dir, b"h", Some(he)));
                he += 1;
                hn = 0;
                continue;
            }
            let at = 8 * rng.below(HLEN / 8);
            let len = 8 * (1 + rng.below(((HLEN - at) / 8).min(2000)));
            let mode = if rng.below(2) == 0 { 0x02 | 0x01 } else { 0x10 | 0x01 };
            line(b"H", &[he, hn, at, len]);
            let fd = open(path(&mut pb, dir, b"h", Some(he)), O_RDWR, 0);
            if fd < 0 { return fail(b"CRASH open"); }
            if leandros_libc::syscall::syscall4(SYS_FALLOCATE, fd as usize, mode, at as usize, len as usize) != 0 { return fail(b"FALLOC_FAIL"); }
            hn += 1;
            if rng.below(2) == 0 {
                if !fsync(fd) { out(b"FSYNC_FAIL\n"); return 3; }
                line(b"HF", &[he, hn]);
            }
            close(fd);
        } else {
            // Directory churn (link counts).
            let j = rng.below(6);
            let d = path(&mut pb, dir, b"d", Some(j));
            if mkdir(d, 0o755) != 0 {
                let mut sub = [0u8; 256];
                let dl = strlen(d);
                sub[..dl].copy_from_slice(&pb[..dl]);
                sub[dl..dl + 3].copy_from_slice(b"/e\0");
                if rng.below(2) == 0 { let _ = mkdir(sub.as_ptr(), 0o755); } else {
                    let _ = rmdir(sub.as_ptr());
                    let _ = rmdir(d);
                }
            }
        }
        if op % 64 == 0 { line(b"TICK", &[op]); }
    }
}

/// Bytes of `p` into `buf` (whole file, up to its size); None if absent.
unsafe fn slurp(p: *const u8, buf: &mut [u8]) -> Option<usize> { slurp_at(p, 0, buf) }

/// [`slurp`] from byte `at` on.
unsafe fn slurp_at(p: *const u8, at: u64, buf: &mut [u8]) -> Option<usize> {
    let fd = open(p, O_RDONLY, 0);
    if fd < 0 { return None; }
    if lseek(fd, at as off_t, SEEK_SET) < 0 { close(fd); return None; }
    let mut n = 0usize;
    loop {
        if n == buf.len() { break; }
        let r = read(fd, buf[n..].as_mut_ptr(), buf.len() - n);
        if r <= 0 { break; }
        n += r as usize;
    }
    close(fd);
    Some(n)
}

/// Does `b` (a whole marked file or block) hold the data of `key` (which includes the generation) at `off`?
fn check_marked(b: &[u8], key: u64, off: u64) -> bool {
    for (i, c) in b.chunks(8).enumerate().skip(1) {
        let w = word(key, off / 8 + i as u64).to_le_bytes();
        if c != &w[..c.len()] { return false; }
    }
    true
}

fn gen_of(b: &[u8]) -> Option<u64> {
    if b.len() < 8 { return None; }
    let w = u64::from_le_bytes(b[..8].try_into().unwrap());
    if w & 0xFFFF_0000_0000_0000 != MARK { return None; }
    Some(w & 0x0000_FFFF_FFFF_FFFF)
}

pub unsafe fn crashscan(dir: &[u8]) -> i32 {
    static mut BIG: [u8; 1 << 20] = [0; 1 << 20];
    let big = &mut *core::ptr::addr_of_mut!(BIG);
    let mut pb = [0u8; 256];
    for k in 0..NA {
        let fd = open(path(&mut pb, dir, b"a", Some(k as u64)), O_RDONLY, 0);
        if fd < 0 { line(b"SA", &[k as u64, u64::MAX]); continue; }
        let mut want = [0u8; 4096];
        let mut off = 0usize;
        let mut ok = true;
        loop {
            let r = read(fd, big.as_mut_ptr(), big.len());
            if r <= 0 { break; }
            let n = r as usize;
            let mut q = 0;
            while q < n {
                let m = (n - q).min(4096);
                fill(&mut want[..(m + 7) & !7], k as u64, (off + q) as u64);
                if big[q..q + m] != want[..m] { ok = false; break; }
                q += m;
            }
            if !ok { off += q; break; }
            off += n;
        }
        close(fd);
        if ok { line(b"SA", &[k as u64, off as u64]); } else { line(b"SA_BAD", &[k as u64, 0, off as u64]); }
    }
    for k in 0..NO {
        match slurp_at(path(&mut pb, dir, b"o", Some(k as u64)), obase(k) * 4096, big) {
            None => line(b"SO_MISSING", &[k as u64]),
            Some(n) => {
                if n != (OBLK * 4096) as usize { line(b"SO_SIZE", &[k as u64, n as u64]); continue; }
                for b in 0..OBLK as usize {
                    let blk = &big[b * 4096..(b + 1) * 4096];
                    if blk.iter().all(|&c| c == 0) { line(b"SO", &[k as u64, b as u64, ZGEN]); continue; }
                    match gen_of(blk) {
                        Some(g) if check_marked(blk, okey(k, g), b as u64 * 4096) => line(b"SO", &[k as u64, b as u64, g]),
                        _ => line(b"SO_BAD", &[k as u64, b as u64]),
                    }
                }
            }
        }
    }
    // What p0/e and p1/e are: 1 the directory, 2 the file, 0 neither.
    let mut is = [0u64; 2];
    for (k, v) in is.iter_mut().enumerate() {
        let (e, m): (&[u8], &[u8]) = if k == 0 { (b"p0/e", b"p0/e/m") } else { (b"p1/e", b"p1/e/m") };
        if slurp(path(&mut pb, dir, m, None), &mut big[..8]) == Some(4) && &big[..4] == b"pair" { *v = 1; }
        else if slurp(path(&mut pb, dir, e, None), &mut big[..8]) == Some(4) && &big[..4] == b"pair" { *v = 2; }
    }
    line(b"SX", &is);
    // n<id>: every name in DIR.
    // (no O_DIRECTORY: its value is not the same on both architectures, and on aarch64 Linux the x86_64 one is O_DIRECT)
    let fd = open(path(&mut pb, dir, b"", None), O_RDONLY, 0);
    if fd < 0 { out(b"SCAN no dir\n"); return 1; }
    let mut ents = [0u8; 8192];
    let mut names: alloc_free::Names = alloc_free::Names::new();
    loop {
        let n = getdents64(fd, ents.as_mut_ptr(), ents.len());
        if n <= 0 { break; }
        let mut o = 0usize;
        while o < n as usize {
            let reclen = u16::from_le_bytes([ents[o + 16], ents[o + 17]]) as usize;
            let name = &ents[o + 19..o + reclen];
            let nl = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            names.push(&name[..nl]);
            o += reclen;
        }
    }
    close(fd);
    for i in 0..names.len() {
        let nm = names.get(i);
        if nm.len() < 2 { continue; }
        let num = nm[1..].iter().try_fold(0u64, |a, &c| if c.is_ascii_digit() { Some(a * 10 + (c - b'0') as u64) } else { None });
        let Some(id) = num else { continue };
        if nm[0] == b'h' {
            // Every run of zeros; what is neither zero nor the pattern is wrong.
            let n = slurp(path(&mut pb, dir, b"h", Some(id)), big).unwrap_or(0);
            let (mut from, mut bad) = (None, None);
            for i in 0..n / 8 {
                let w = u64::from_le_bytes(big[i * 8..i * 8 + 8].try_into().unwrap());
                let zero = w == 0;
                if !zero && w != word(hkey(id), i as u64) && bad.is_none() { bad = Some(i * 8); }
                if zero && from.is_none() { from = Some(i * 8); }
                if !zero { if let Some(f) = from.take() { line(b"SH", &[id, f as u64, i as u64 * 8]); } }
            }
            if let Some(f) = from { line(b"SH", &[id, f as u64, n as u64]); }
            if let Some(b) = bad { line(b"SH_BAD", &[id, b as u64]); }
            line(b"SH_END", &[id, n as u64]);
            continue;
        }
        if nm[0] == b'n' || nm[0] == b'r' {
            let n = slurp(path(&mut pb, dir, &nm[..1], Some(id)), big).unwrap_or(0);
            let g = gen_of(&big[..n]);
            let ok = match (nm[0], g) {
                (b'n', Some(g)) => g == id && check_marked(&big[..n], nkey(id), 0),
                (b'r', Some(g)) => check_marked(&big[..n], rkey(id as usize, g), 0),
                _ => false,
            };
            let tag: &[u8] = if nm[0] == b'n' { if ok { b"SN" } else { b"SN_BAD" } } else if ok { b"SR" } else { b"SR_BAD" };
            line(tag, &[id, n as u64, g.unwrap_or(u64::MAX)]);
        }
    }
    out(b"SCAN_DONE\n");
    0
}

/// A fixed-capacity list of names (no allocator in this test).
mod alloc_free {
    pub struct Names { buf: [u8; 32768], off: [u16; 1024], n: usize, used: usize }
    impl Names {
        pub fn new() -> Self { Names { buf: [0; 32768], off: [0; 1024], n: 0, used: 0 } }
        pub fn push(&mut self, s: &[u8]) {
            if self.n + 1 >= self.off.len() || self.used + s.len() > self.buf.len() { return; }
            self.buf[self.used..self.used + s.len()].copy_from_slice(s);
            self.off[self.n] = self.used as u16;
            self.used += s.len();
            self.n += 1;
            self.off[self.n] = self.used as u16;
        }
        pub fn len(&self) -> usize { self.n }
        pub fn get(&self, i: usize) -> &[u8] { &self.buf[self.off[i] as usize..self.off[i + 1] as usize] }
    }
}
