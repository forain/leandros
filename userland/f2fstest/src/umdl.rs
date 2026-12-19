//! Unmount-while-opens test helper (lane f2fsumdl): `f2fstest umspin DIR [SECS]` creates `DIR/u0` if missing, then
//! opens and closes it until the open fails 300 times in a row (the volume was unmounted under it) or SECS (default
//! 30) pass. Exit 0 either way: the host decides about the unmount. Knob-independent (a plain O_RDONLY open loop).

use leandros_libc::*;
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
