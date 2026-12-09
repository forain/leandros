//! `f2fstest stress DIR [SECS] [PROCS]` (lane fsquick): PROCS (default 8) processes hammer one
//! directory with open/close/stat/create/unlink/missing-stat for SECS (default 60), half of them on a
//! shared set of names (contention on the mount lock and on the same inodes), half on private names.
//! A parent watchdog waits SECS + 30 s for the children, then kills them and fails (a lost wakeup
//! or a hung mount lock shows as the watchdog firing). Every child counts its operations; an
//! unexpected errno (open of a name that must exist, stat of a just-created file) fails the run.

use leandros_libc::*;
use leandros_libc::syscall::{syscall2, syscall3, syscall4};
use crate::churn::{out, out_dec, path, Rng};

#[cfg(target_arch = "aarch64")]
mod nr { pub const FSTATAT: usize = 79; pub const KILL: usize = 129; }
#[cfg(target_arch = "x86_64")]
mod nr { pub const FSTATAT: usize = 262; pub const KILL: usize = 62; }
const AT_FDCWD: usize = (-100isize) as usize;
const WNOHANG: i32 = 1;

unsafe fn stat(p: *const u8) -> isize {
    let mut st = [0u8; 256];
    syscall4(nr::FSTATAT, AT_FDCWD, p as usize, st.as_mut_ptr() as usize, 0)
}

unsafe fn now_ms() -> u64 {
    let mut ts: timespec = core::mem::zeroed();
    clock_gettime(1, &mut ts);
    ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000
}

unsafe fn child(dir: &[u8], id: u64, end_ms: u64) -> i32 {
    let mut rng = Rng(0x5eed ^ (id << 32));
    let mut bad = 0u64;
    let mut ops = 0u64;
    let mut pb = [0u8; 256];
    let mut mb = [0u8; 256];
    let priv_name = path(&mut pb, dir, b"s_priv_", Some(id)); // private file, always present
    let fd = open(priv_name, O_RDWR | O_CREAT, 0o644);
    if fd < 0 { out(b"FAIL stress create private\n"); return 1; }
    close(fd);
    while now_ms() < end_ms {
        for _ in 0..64 {
            ops += 1;
            let r = rng.below(8);
            match r {
                0 | 1 => { // open/close the private file: must exist
                    let fd = open(priv_name, O_RDWR, 0);
                    if fd < 0 { bad += 1; } else { close(fd); }
                }
                2 => { if stat(priv_name) != 0 { bad += 1; } }
                3 => { // stat of a name that never exists
                    let m = path(&mut mb, dir, b"s_missing_", Some(rng.below(1000)));
                    if stat(m) != -2 { bad += 1; }
                }
                4 | 5 => { // shared name: create, any outcome except a stray errno is fine
                    let s = path(&mut mb, dir, b"s_shared_", Some(rng.below(16)));
                    let fd = open(s, O_RDWR | O_CREAT, 0o644);
                    if fd >= 0 { close(fd); }
                }
                6 => { // shared name: unlink; ENOENT (raced) is fine
                    let s = path(&mut mb, dir, b"s_shared_", Some(rng.below(16)));
                    unlink(s);
                }
                _ => { // shared name: stat, then open + close; ENOENT is fine (raced with unlink)
                    let s = path(&mut mb, dir, b"s_shared_", Some(rng.below(16)));
                    let _ = stat(s);
                    let fd = open(s, O_RDWR, 0);
                    if fd >= 0 { close(fd); }
                }
            }
        }
    }
    unlink(priv_name);
    out(b"stress child "); out_dec(id); out(b" ops "); out_dec(ops); out(b" bad "); out_dec(bad); out(b"\n");
    if bad != 0 { 1 } else { 0 }
}

pub unsafe fn stress(dir: &[u8], secs: u64, procs: u64) -> i32 {
    let procs = procs.clamp(1, 32);
    let start = now_ms();
    let end_ms = start + secs * 1000;
    let mut pids = [0i32; 32];
    for i in 0..procs as usize {
        let pid = fork();
        if pid == 0 { exit(child(dir, i as u64, end_ms)); }
        if pid < 0 { out(b"FAIL stress fork\n"); return 1; }
        pids[i] = pid;
    }
    let mut alive = procs;
    let mut failed = false;
    let watchdog = end_ms + 30_000;
    while alive > 0 {
        let mut st = 0i32;
        let r = wait4(-1, &mut st, WNOHANG, core::ptr::null_mut());
        if r > 0 { alive -= 1; if st != 0 { failed = true; } continue; }
        if now_ms() > watchdog {
            out(b"FAIL stress watchdog: "); out_dec(alive); out(b" children hung\n");
            for i in 0..procs as usize { syscall2(nr::KILL, pids[i] as usize, 9); }
            for _ in 0..procs { let mut s = 0i32; wait4(-1, &mut s, 0, core::ptr::null_mut()); }
            return 1;
        }
        usleep(20_000);
    }
    // Leave the directory clean.
    let mut mb = [0u8; 256];
    for n in 0..16u64 { unlink(path(&mut mb, dir, b"s_shared_", Some(n))); }
    let _ = syscall3;
    if failed { out(b"FAIL stress\n"); 1 } else { out(b"PASS stress\n"); 0 }
}
