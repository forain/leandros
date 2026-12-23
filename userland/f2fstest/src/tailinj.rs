//! `f2fstest tailinj DIR SITE N umount|sync|bigumount|bigsync|coldumount|coldsync|coldtrim`: files in rounds (each round deletes a third of the previous one's and ends
//! with a checkpoint, so both checkpoint packs hold valid, different summaries), then one more round whose checkpoint
//! runs with the N-th `SITE` failure of /proc/sys/vm/failnth armed (0: none; `N+`: all from the N-th). The big ones add
//! 2400 empty files to the first round and change the mode of every other one in the last: 1200 old inode blocks, none
//! next to another, so the journal needs a second index block and the write batch 1200 pieces.
//! The cold ones drop f2fs's clean blocks before the failure is armed: the checkpoint reads its tables again.
//! coldtrim syncs first, so that not the checkpoint but the search for free blocks of FITRIM reads them. The host (f2fstailtest.py) checks the
//! volume with Linux. Prints `TAILINJ op=<result> fired=<failures>`.

use leandros_libc::*;
use crate::churn::{out, out_dec};

#[cfg(target_arch = "aarch64")]
const SYS_SYNCFS: usize = 267;
#[cfg(target_arch = "aarch64")]
const SYS_IOCTL: usize = 29;
#[cfg(target_arch = "x86_64")]
const SYS_SYNCFS: usize = 306;
#[cfg(target_arch = "x86_64")]
const SYS_IOCTL: usize = 16;

const ROUNDS: usize = 5;
const FILES: usize = 40;
const BLOCKS: usize = 3;
const BIG: usize = 2400;

/// `DIR/e<i>` as a C string.
fn big_name(b: &mut [u8; 256], dir: &[u8], i: usize) -> *const u8 {
    let n = dir.len();
    b[..n].copy_from_slice(dir);
    b[n] = b'/'; b[n + 1] = b'e';
    for (k, d) in [1000, 100, 10, 1].into_iter().enumerate() { b[n + 2 + k] = b'0' + (i / d % 10) as u8; }
    b[n + 6] = 0;
    b.as_ptr()
}

/// `DIR/f<r>_<i>` as a C string.
fn name(b: &mut [u8; 256], dir: &[u8], r: usize, i: usize) -> *const u8 {
    let mut n = dir.len();
    b[..n].copy_from_slice(dir);
    for &c in b"/f" { b[n] = c; n += 1; }
    b[n] = b'0' + r as u8; b[n + 1] = b'_'; b[n + 2] = b'0' + (i / 10) as u8; b[n + 3] = b'0' + (i % 10) as u8; b[n + 4] = 0;
    b.as_ptr()
}

unsafe fn round(dir: &[u8], r: usize) -> bool {
    let mut nb = [0u8; 256];
    if r > 0 { for i in (0..FILES).step_by(3) { if unlink(name(&mut nb, dir, r - 1, i)) != 0 { return false; } } }
    for i in 0..FILES {
        let fd = open(name(&mut nb, dir, r, i), O_CREAT | O_RDWR | O_TRUNC, 0o644);
        if fd < 0 { return false; }
        for b in 0..BLOCKS {
            let d = [(r * 31 + i * 7 + b * 3 + 1) as u8; 4096];
            if write(fd, d.as_ptr(), 4096) != 4096 { return false; }
        }
        close(fd);
    }
    true
}

unsafe fn syncfs(dir: *const u8) -> isize {
    let fd = open(dir, O_RDONLY, 0);
    if fd < 0 { return -9; }
    let r = leandros_libc::syscall::syscall2(SYS_SYNCFS, fd as usize, 0) as isize;
    close(fd);
    r
}

/// FITRIM over the whole volume.
unsafe fn fitrim(dir: *const u8) -> isize {
    const FITRIM: usize = 0xC018_5879;
    let mut range = [0u64, u64::MAX, 0];
    let fd = open(dir, O_RDONLY, 0);
    if fd < 0 { return -9; }
    let r = leandros_libc::syscall::syscall3(SYS_IOCTL, fd as usize, FITRIM, range.as_mut_ptr() as usize) as isize;
    close(fd);
    r
}

/// The failures fired so far, all sites (every number of failnth but the first).
unsafe fn fired() -> u64 {
    let fd = open(b"/proc/sys/vm/failnth\0".as_ptr(), O_RDONLY, 0);
    if fd < 0 { return 0; }
    let mut b = [0u8; 256];
    let n = read(fd, b.as_mut_ptr(), b.len()).max(0) as usize;
    close(fd);
    b[..n].split(|c| !c.is_ascii_digit()).filter(|t| !t.is_empty()).skip(1)
        .map(|t| t.iter().fold(0u64, |v, c| v * 10 + (c - b'0') as u64)).sum()
}

pub unsafe fn tailinj(dir: &[u8], site: &[u8], n: &[u8], op: &[u8]) -> i32 {
    let mut db = [0u8; 256];
    if dir.len() > 200 || site.len() + n.len() > 40 { return 2; }
    db[..dir.len()].copy_from_slice(dir);
    let (big, op) = match op.strip_prefix(b"big") { Some(o) => (true, o), None => (false, op) };
    let (cold, op) = match op.strip_prefix(b"cold") { Some(o) => (true, o), None => (false, op) };
    let mut nb = [0u8; 256];
    if big {
        for i in 0..BIG {
            let fd = open(big_name(&mut nb, dir, i), O_CREAT | O_RDWR | O_TRUNC, 0o644);
            if fd < 0 { out(b"TAILINJ setup failed\n"); return 2; }
            close(fd);
        }
    }
    for r in 0..ROUNDS - 1 {
        if !round(dir, r) || syncfs(db.as_ptr()) != 0 { out(b"TAILINJ setup failed\n"); return 2; }
    }
    if !round(dir, ROUNDS - 1) { out(b"TAILINJ setup failed\n"); return 2; }
    if big { for i in (0..BIG).step_by(2) { if chmod(big_name(&mut nb, dir, i), 0o600) != 0 { out(b"TAILINJ setup failed\n"); return 2; } } }
    if op == b"trim" && syncfs(db.as_ptr()) != 0 { out(b"TAILINJ setup failed\n"); return 2; }
    if cold {
        let fd = open(b"/proc/f2fsdropcache\0".as_ptr(), O_RDONLY, 0);
        if fd < 0 { out(b"TAILINJ setup failed\n"); return 2; }
        close(fd);
        // The server drops them at its next request.
        if op != b"trim" && chmod(db.as_ptr(), 0o700) != 0 { out(b"TAILINJ setup failed\n"); return 2; }
    }
    let before = fired();
    if n != b"0" {
        let mut c = [0u8; 48];
        c[..n.len()].copy_from_slice(n);
        c[n.len()] = b' ';
        c[n.len() + 1..n.len() + 1 + site.len()].copy_from_slice(site);
        let l = n.len() + 1 + site.len();
        let fd = open(b"/proc/sys/vm/failnth\0".as_ptr(), O_RDWR, 0);
        if fd < 0 || write(fd, c.as_ptr(), l) != l as _ { out(b"TAILINJ cannot arm\n"); return 2; }
        close(fd);
    }
    let r = match op {
        b"umount" => umount2(db.as_ptr(), 0) as isize,
        b"trim" => fitrim(db.as_ptr()),
        _ => syncfs(db.as_ptr()),
    };
    if n != b"0" {
        // The failures belong to the page table root of this process: "N+" would go on in a later one that gets the same.
        let fd = open(b"/proc/sys/vm/failnth\0".as_ptr(), O_RDWR, 0);
        if fd < 0 || write(fd, b"0".as_ptr(), 1) != 1 { out(b"TAILINJ cannot disarm\n"); return 2; }
        close(fd);
    }
    out(if r == 0 { b"TAILINJ op=ok" } else { b"TAILINJ op=failed" });
    out(b" fired="); out_dec(fired() - before); out(b"\n");
    0
}
