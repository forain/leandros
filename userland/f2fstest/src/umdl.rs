//! Unmount-while-opens test helper (lane f2fsumdl): `f2fstest umspin DIR [SECS]` creates `DIR/u0` if missing, then
//! opens and closes it until the open fails 300 times in a row (the volume was unmounted under it) or SECS (default
//! 30) pass. Exit 0 either way: the host decides about the unmount. Knob-independent (a plain O_RDONLY open loop).

use leandros_libc::*;
use leandros_libc::syscall::syscall4;
use crate::churn::{out, out_dec, path};

unsafe fn now_ms() -> u64 {
    let mut ts: timespec = core::mem::zeroed();
    clock_gettime(1, &mut ts);
    ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000
}

pub unsafe fn umspin(dir: &[u8], secs: u64) -> i32 {
    let mut pb = [0u8; 256];
    let p = path(&mut pb, dir, b"u", Some(0));
    let fd = open(p, O_RDWR | O_CREAT, 0o644);
    if fd >= 0 { close(fd); }
    let end_ms = now_ms() + secs * 1000;
    let (mut fails, mut ok) = (0u32, 0u64);
    while now_ms() < end_ms && fails < 300 {
        let fd = open(p, O_RDONLY, 0);
        if fd < 0 { fails += 1; usleep(1000); continue; }
        fails = 0;
        ok += 1;
        close(fd);
    }
    out(b"umspin: done opens "); out_dec(ok); out(b" fails "); out_dec(fails as u64); out(b"\n");
    0
}

#[cfg(target_arch = "aarch64")]
const SYS_PREAD: usize = 67;
#[cfg(not(target_arch = "aarch64"))]
const SYS_PREAD: usize = 17;
const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_SHARED: i32 = 1;
const DP: usize = 4096;
const DPAGES: usize = 64;

/// `f2fstest umdirty DIR K [SECS]`: stores a round number into all 64 pages of `DIR/dK` through a shared mapping, then
/// unmaps and closes it, again and again until the open fails 300 times in a row (unmounted). Prints the last round whose
/// close(2) returned: an unmount that succeeds must have written it, also when it was dirtied behind the unmount's first
/// flush.
pub unsafe fn umdirty(dir: &[u8], k: u64, secs: u64) -> i32 {
    let mut pb = [0u8; 256];
    let p = path(&mut pb, dir, b"d", Some(k));
    let fd = open(p, O_RDWR | O_CREAT | O_TRUNC, 0o644);
    if fd < 0 || !crate::ftruncate(fd, (DPAGES * DP) as _) { out(b"umdirty: setup failed\n"); return 1; }
    close(fd);
    out(b"umdirty: ready\n");
    let end_ms = now_ms() + secs * 1000;
    let (mut fails, mut round) = (0u32, 0u64);
    while now_ms() < end_ms && fails < 300 {
        let fd = open(p, O_RDWR, 0);
        if fd < 0 { fails += 1; usleep(1000); continue; }
        fails = 0;
        let m = mmap(core::ptr::null_mut(), DPAGES * DP, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0) as *mut u8;
        if m as isize == -1 { close(fd); out(b"umdirty: mmap failed\n"); return 1; }
        for i in 0..DPAGES { core::ptr::write_volatile(m.add(i * DP + 8) as *mut u64, round + 1); }
        munmap(m as _, DPAGES * DP);
        close(fd);
        round += 1;
        if round % 16 == 0 { usleep(500); } // a gap for the unmount
    }
    out(b"umdirty: file "); out_dec(k); out(b" last "); out_dec(round); out(b"\n");
    0
}

/// `f2fstest umcheck DIR K N`: every page of `DIR/dK` holds round N (after `umdirty` said so and the volume was mounted again).
pub unsafe fn umcheck(dir: &[u8], k: u64, want: u64) -> i32 {
    let mut pb = [0u8; 256];
    let fd = open(path(&mut pb, dir, b"d", Some(k)), O_RDONLY, 0);
    if fd < 0 { out(b"umcheck: open failed\n"); return 1; }
    let mut bad = 0u64;
    for i in 0..DPAGES {
        let mut v = [0u8; 8];
        let got = syscall4(SYS_PREAD, fd as usize, v.as_mut_ptr() as usize, 8, i * DP + 8);
        let v = u64::from_le_bytes(v);
        if got != 8 || v != want {
            if bad == 0 { out(b"umcheck: page "); out_dec(i as u64); out(b" holds "); out_dec(v); out(b" want "); out_dec(want); out(b"\n"); }
            bad += 1;
        }
    }
    close(fd);
    out(if bad == 0 { b"umcheck: PASS\n" } else { b"umcheck: FAIL\n" });
    (bad != 0) as i32
}
