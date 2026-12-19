//! Open-slot magazine tests (lane f2fsmag, kernel knob `f2fs.fastopen=3`: plain O_RDONLY opens take their slot
//! from a per-mount magazine of reserved slots). Every file's content names it, so a wrong slot/inode shows as a
//! wrong tag.
//!
//! - `f2fstest mag DIR [SECS] [PROCS]`: PROCS processes (default 8) hold a ring of read-only fds on 16 shared
//!   files and on private files they unlink while open (orphan close through a magazine slot), mixed with
//!   writable opens, for SECS (default 20). Any wrong tag or unexpected errno fails.
//! - `f2fstest magfd DIR`: one process opens 700 read-only fds (past the magazine and a table chunk), reads every
//!   tag, closes all of them in a shuffled order, and repeats.
//! - `f2fstest magspin DIR [SECS]`: opens and closes `DIR/m0` until it fails 300 times in a row (the volume was
//!   unmounted under it) or SECS (default 30) pass. Exit 0 either way: the host decides about the unmount.
//! - `f2fstest magchk DIR`: every shared file reads back its tag (run after a remount).
//! - `f2fstest magprep DIR`: creates the shared files.
//! Prints `mag: PASS` / `magfd: PASS` / `magchk: PASS` or `... FAIL <what>`.

use leandros_libc::*;
use leandros_libc::syscall::syscall2;

#[cfg(target_arch = "aarch64")]
const KILL: usize = 129;
#[cfg(target_arch = "x86_64")]
const KILL: usize = 62;
use crate::churn::{out, out_dec, path, Rng};

const SHARED: u64 = 16;

unsafe fn now_ms() -> u64 {
    let mut ts: timespec = core::mem::zeroed();
    clock_gettime(1, &mut ts);
    ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000
}

/// Tag text "mag:<tag>\n" into `b`; returns its length.
fn tag(b: &mut [u8; 32], t: &[u8], n: u64) -> usize {
    let mut k = 0;
    for &c in b"mag:".iter().chain(t.iter()) { b[k] = c; k += 1; }
    let mut d = [0u8; 20];
    let mut i = d.len();
    let mut v = n;
    loop { i -= 1; d[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
    for &c in &d[i..] { b[k] = c; k += 1; }
    b[k] = b'\n';
    k + 1
}

/// Read `fd` from the start and compare it with the tag.
unsafe fn check(fd: i32, want: &[u8]) -> bool {
    let mut b = [0u8; 32];
    if lseek(fd, 0, 0) != 0 { return false; }
    let n = read(fd, b.as_mut_ptr(), b.len());
    n == want.len() as isize && &b[..n as usize] == want
}

unsafe fn make(dir: &[u8], name: &[u8], n: u64, t: &[u8]) -> bool {
    let mut pb = [0u8; 256];
    let p = path(&mut pb, dir, name, Some(n));
    let fd = open(p, O_RDWR | O_CREAT | O_TRUNC, 0o644);
    if fd < 0 { return false; }
    let mut b = [0u8; 32];
    let l = tag(&mut b, t, n);
    let ok = write(fd, b.as_ptr(), l) == l as isize;
    close(fd);
    ok
}

pub unsafe fn magprep(dir: &[u8]) -> i32 {
    for n in 0..SHARED { if !make(dir, b"m", n, b"m") { out(b"mag: FAIL prep\n"); return 1; } }
    out(b"magprep: PASS\n");
    0
}

pub unsafe fn magchk(dir: &[u8]) -> i32 {
    let mut pb = [0u8; 256];
    let mut tb = [0u8; 32];
    for round in 0..8u64 {
        for n in 0..SHARED {
            let l = tag(&mut tb, b"m", n);
            let fd = open(path(&mut pb, dir, b"m", Some(n)), O_RDONLY, 0);
            if fd < 0 { out(b"magchk: FAIL open round "); out_dec(round); out(b"\n"); return 1; }
            let ok = check(fd, &tb[..l]);
            close(fd);
            if !ok { out(b"magchk: FAIL tag\n"); return 1; }
        }
    }
    out(b"magchk: PASS\n");
    0
}

unsafe fn child(dir: &[u8], id: u64, end_ms: u64) -> i32 {
    let mut rng = Rng(0xa5a5 ^ (id << 32));
    let (mut bad, mut ops) = (0u64, 0u64);
    let mut ring = [(-1i32, 0u64); 6]; // (fd, shared index)
    let (mut pb, mut tb) = ([0u8; 256], [0u8; 32]);
    while now_ms() < end_ms {
        for _ in 0..64 {
            ops += 1;
            let r = rng.below(10);
            match r {
                0..=4 => { // read-only open of a shared file, hold it in the ring
                    let n = rng.below(SHARED);
                    let fd = open(path(&mut pb, dir, b"m", Some(n)), O_RDONLY, 0);
                    if fd < 0 { bad += 1; continue; }
                    let l = tag(&mut tb, b"m", n);
                    if !check(fd, &tb[..l]) { bad += 1; }
                    let k = rng.below(ring.len() as u64) as usize;
                    if ring[k].0 >= 0 {
                        let l = tag(&mut tb, b"m", ring[k].1);
                        if !check(ring[k].0, &tb[..l]) { bad += 1; }
                        close(ring[k].0);
                    }
                    ring[k] = (fd, n);
                }
                5 | 6 => { // close one held fd
                    let k = rng.below(ring.len() as u64) as usize;
                    if ring[k].0 >= 0 { close(ring[k].0); ring[k].0 = -1; }
                }
                7 => { // writable open of the private file (the locked, non-magazine path)
                    let p = path(&mut pb, dir, b"mp_", Some(id));
                    let fd = open(p, O_RDWR | O_CREAT, 0o644);
                    if fd < 0 { bad += 1; } else { close(fd); }
                }
                8 | 9 => { // unlink while open through a magazine slot, read, close: the orphan is reclaimed
                    if !make(dir, b"mq_", id, b"q") { bad += 1; continue; }
                    let p = path(&mut pb, dir, b"mq_", Some(id));
                    let fd = open(p, O_RDONLY, 0);
                    if fd < 0 { bad += 1; continue; }
                    if unlink(p) != 0 { bad += 1; }
                    let l = tag(&mut tb, b"q", id);
                    if !check(fd, &tb[..l]) { bad += 1; }
                    close(fd);
                    if open(p, O_RDONLY, 0) >= 0 { bad += 1; }
                }
                _ => {}
            }
        }
    }
    for k in 0..ring.len() { if ring[k].0 >= 0 { close(ring[k].0); } }
    unlink(path(&mut pb, dir, b"mp_", Some(id)));
    out(b"mag child "); out_dec(id); out(b" ops "); out_dec(ops); out(b" bad "); out_dec(bad); out(b"\n");
    if bad != 0 { 1 } else { 0 }
}

pub unsafe fn mag(dir: &[u8], secs: u64, procs: u64) -> i32 {
    let procs = procs.clamp(1, 32);
    if magprep(dir) != 0 { return 1; }
    let end_ms = now_ms() + secs * 1000;
    let mut pids = [0i32; 32];
    for i in 0..procs as usize {
        let pid = fork();
        if pid == 0 { exit(child(dir, i as u64, end_ms)); }
        if pid < 0 { out(b"mag: FAIL fork\n"); return 1; }
        pids[i] = pid;
    }
    let (mut alive, mut failed) = (procs, false);
    let watchdog = end_ms + 60_000;
    while alive > 0 {
        let mut st = 0i32;
        if wait4(-1, &mut st, 1, core::ptr::null_mut()) > 0 { alive -= 1; if st != 0 { failed = true; } continue; }
        if now_ms() > watchdog {
            out(b"mag: FAIL watchdog, children hung\n");
            for i in 0..procs as usize { syscall2(KILL, pids[i] as usize, 9); }
            for _ in 0..procs { let mut s = 0i32; wait4(-1, &mut s, 0, core::ptr::null_mut()); }
            return 1;
        }
        usleep(20_000);
    }
    if failed { out(b"mag: FAIL\n"); 1 } else { out(b"mag: PASS\n"); 0 }
}

pub unsafe fn magfd(dir: &[u8]) -> i32 {
    const N: usize = 700;
    let mut fds = [(-1i32, 0u64); N];
    let (mut pb, mut tb) = ([0u8; 256], [0u8; 32]);
    let mut rng = Rng(7);
    if magprep(dir) != 0 { return 1; }
    for round in 0..3u64 {
        for i in 0..N {
            let n = rng.below(SHARED);
            let fd = open(path(&mut pb, dir, b"m", Some(n)), O_RDONLY, 0);
            if fd < 0 { out(b"magfd: FAIL open #"); out_dec(i as u64); out(b" round "); out_dec(round); out(b"\n"); return 1; }
            fds[i] = (fd, n);
        }
        for i in 0..N {
            let l = tag(&mut tb, b"m", fds[i].1);
            if !check(fds[i].0, &tb[..l]) { out(b"magfd: FAIL tag\n"); return 1; }
        }
        // close in a shuffled order
        for i in (1..N).rev() { let j = rng.below(i as u64 + 1) as usize; fds.swap(i, j); }
        for i in 0..N { if close(fds[i].0) != 0 { out(b"magfd: FAIL close\n"); return 1; } }
    }
    out(b"magfd: PASS\n");
    0
}

pub unsafe fn magspin(dir: &[u8], secs: u64) -> i32 {
    let end_ms = now_ms() + secs * 1000;
    let mut pb = [0u8; 256];
    let (mut fails, mut ok) = (0u32, 0u64);
    while now_ms() < end_ms && fails < 300 {
        let fd = open(path(&mut pb, dir, b"m", Some(0)), O_RDONLY, 0);
        if fd < 0 { fails += 1; usleep(1000); continue; }
        fails = 0;
        ok += 1;
        close(fd);
    }
    out(b"magspin: done opens "); out_dec(ok); out(b" fails "); out_dec(fails as u64); out(b"\n");
    0
}

/// `f2fstest magmax DIR`: 24 processes hold 700 read-write fds each (the non-magazine open path), so the volume's
/// open-file table (16384 slots) fills up while the magazine still holds the slots parked by the read-only opens
/// before. Those parked slots must be handed out before ENFILE (convert), so at least 16370 opens succeed; the
/// next open fails; everything is released and the volume opens again.
pub unsafe fn magmax(dir: &[u8]) -> i32 {
    const KIDS: usize = 24;
    const PER: usize = 700;
    if magprep(dir) != 0 { return 1; }
    let (mut up, mut down) = ([0i32; 2], [0i32; 2]);
    if pipe(up.as_mut_ptr()) != 0 || pipe(down.as_mut_ptr()) != 0 { out(b"magmax: FAIL pipe\n"); return 1; }
    let mut pb = [0u8; 256];
    for i in 0..40u64 { // prime the magazine with parked slots
        let fd = open(path(&mut pb, dir, b"m", Some(i % SHARED)), O_RDONLY, 0);
        if fd >= 0 { close(fd); }
    }
    for k in 0..KIDS {
        let pid = fork();
        if pid < 0 { out(b"magmax: FAIL fork\n"); return 1; }
        if pid == 0 {
            close(up[0]); close(down[1]);
            let mut fds = [-1i32; PER];
            let mut n = 0usize;
            for i in 0..PER {
                let fd = open(path(&mut pb, dir, b"m", Some((k + i) as u64 % SHARED)), O_RDWR, 0);
                if fd < 0 { break; }
                fds[n] = fd; n += 1;
            }
            let b = [(n >> 8) as u8, n as u8];
            write(up[1], b.as_ptr(), 2);
            let mut x = [0u8; 1];
            read(down[0], x.as_mut_ptr(), 1); // blocks until the parent closes its end
            for i in 0..n { close(fds[i]); }
            exit(0);
        }
    }
    close(up[1]); close(down[0]);
    let mut total = 0usize;
    for _ in 0..KIDS {
        let mut b = [0u8; 2];
        if read(up[0], b.as_mut_ptr(), 2) != 2 { out(b"magmax: FAIL kid report\n"); return 1; }
        total += ((b[0] as usize) << 8) | b[1] as usize;
    }
    out(b"magmax: opened "); out_dec(total as u64); out(b"\n");
    let extra = open(path(&mut pb, dir, b"m", Some(0)), O_RDONLY, 0);
    let ok_extra_fails = extra < 0;
    if extra >= 0 { close(extra); }
    close(down[1]); // release the children
    for _ in 0..KIDS { let mut s = 0i32; wait4(-1, &mut s, 0, core::ptr::null_mut()); }
    if total < 16370 { out(b"magmax: FAIL too few opens (parked slots not handed out)\n"); return 1; }
    if !ok_extra_fails { out(b"magmax: FAIL open past the table\n"); return 1; }
    let fd = open(path(&mut pb, dir, b"m", Some(1)), O_RDONLY, 0);
    if fd < 0 { out(b"magmax: FAIL open after release\n"); return 1; }
    close(fd);
    out(b"magmax: PASS\n");
    0
}
