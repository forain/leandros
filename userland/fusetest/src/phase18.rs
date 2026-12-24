//! Phase 18: the end of a process does not cut its closes short. The daemon answers a FLUSH after half a second and leaves
//! the file `FLUSHED` just before; a process that ends with a file open must still be there until then. A daemon that never
//! answers (the file `SILENT` exists) does not keep the process. Then phase 11 again: its killed writers end in this mode, too. And a process
//! that ends by itself sends no FLUSH before its WRITEs are answered.
//!
//! Run by `fusetest killunwind` only: it switches `sched.killunwind` on for itself, where a process that exits counts as killed for the waits of its threads.
use super::*;

#[cfg(target_arch = "x86_64")] const SYS_EXIT: usize = 60;
#[cfg(target_arch = "aarch64")] const SYS_EXIT: usize = 93;
#[cfg(target_arch = "x86_64")] const SYS_EXIT_GROUP: usize = 231;
#[cfg(target_arch = "aarch64")] const SYS_EXIT_GROUP: usize = 94;
const M18: &[u8] = b"/tmp/fusemnt18\0";
const FLUSHED: &[u8] = b"/tmp/fuse-flushed\0";
const SILENT: &[u8] = b"/tmp/fuse-silent\0";
const MODE: &[u8] = b"/proc/leandros_killunwind\0";

/// A root with the file "f" (node 2). It takes every WRITE.
unsafe fn daemon16(fd: i32) -> ! {
    static mut REQ: [u8; 70000] = [0; 70000];
    static mut OUT: [u8; 256] = [0; 256];
    let at = |b: &mut [u8], n: u64| { p64(b, 0, n); p32(b, 60, if n == 1 { 0o040755 } else { 0o100644 }); p32(b, 64, 1); p32(b, 80, 4096); };
    loop {
        let n = read(fd, (&raw mut REQ).cast::<u8>(), 70000);
        if n < 40 { exit(0); }
        let rq = &REQ[..n as usize];
        let (op, uniq, node) = (u32at(rq, 4), u64at(rq, 8), u64at(rq, 16));
        let out = &mut *(&raw mut OUT);
        for x in out.iter_mut() { *x = 0; }
        let (mut err, mut blen) = (0i32, 0usize);
        match op {
            26 => { p32(&mut out[16..], 0, 7); p32(&mut out[16..], 4, 31); p32(&mut out[16..], 8, 65536); p32(&mut out[16..], 20, 65536); blen = 64; }
            2 | 36 | 42 => continue,
            1 => if node == 1 && &rq[40..] == b"f\0" { p64(&mut out[16..], 0, 2); at(&mut out[56..], 2); blen = 128; } else { err = -2; },
            3 | 4 => { p64(&mut out[16..], 0, 1000); at(&mut out[32..], node); blen = 104; }
            16 => { p32(&mut out[16..], 0, u32at(rq, 40 + 16)); blen = 8; }
            14 | 27 => { p64(&mut out[16..], 0, 1); blen = 16; }
            17 => { p32(&mut out[16..], 40, 4096); p32(&mut out[16..], 44, 255); blen = 80; }
            25 if { let f = open(SILENT.as_ptr(), O_RDONLY, 0); if f >= 0 { close(f); } f >= 0 } => continue,
            25 => { usleep(500_000); let f = open(FLUSHED.as_ptr(), O_RDWR | O_CREAT, 0o644); if f >= 0 { close(f); } }
            18 | 28 | 29 | 38 => {}
            _ => err = -38,
        }
        p32(out, 0, (16 + blen) as u32); p32(out, 4, err as u32); p64(out, 8, uniq);
        write(fd, out.as_ptr(), 16 + blen);
    }
}

unsafe fn set_mode(on: bool) -> bool {
    let f = open(MODE.as_ptr(), O_RDWR, 0);
    if f < 0 { return false; }
    let m: &[u8] = if on { b"on" } else { b"off" };
    let ok = write(f, m.as_ptr(), m.len()) == m.len() as isize;
    close(f);
    ok
}

unsafe fn mode_is_on() -> bool {
    let mut b = [0u8; 7];
    let f = open(MODE.as_ptr(), O_RDONLY, 0);
    let n = read(f, b.as_mut_ptr(), 7);
    if f >= 0 { close(f); }
    n == 7 && &b == b"mode on"
}

/// A process writes to the file and ends with it open: by system call `end` with status 0, or it sleeps (`end` = 0). SIGKILL
/// after `kill_ms` (0 = none). Its wait status must be `want`, and the FLUSH must have been answered when it is gone (`flushed`;
/// else never).
unsafe fn ends(what: &[u8], end: usize, kill_ms: u32, want: i32, flushed: bool) -> bool {
    unlink(FLUSHED.as_ptr());
    let p = fork();
    if p == 0 {
        let f = open(b"/tmp/fusemnt18/f\0".as_ptr(), O_RDWR, 0);
        if f < 0 || write(f, b"data".as_ptr(), 4) != 4 { exit(3); }
        if end != 0 { syscall1(end, 0); }
        loop { usleep(100_000); }
    }
    if kill_ms != 0 { usleep(kill_ms * 1000); syscall2(SYS_KILL, p as usize, 9); }
    let (mut st, mut gone) = (-1i32, false);
    for _ in 0..1500 { if wait4(p, &mut st, 1, core::ptr::null_mut()) == p { gone = true; break; } usleep(10_000); }
    let f = open(FLUSHED.as_ptr(), O_RDONLY, 0);
    if f >= 0 { close(f); }
    say(b"  "); say(what); say(b": gone="); num(gone as i64); say(b" status="); num(st as i64); say(b" flushed="); num((f >= 0) as i64); say(b"\n");
    if !gone { syscall2(SYS_KILL, p as usize, 9); }
    gone && st == want && (f >= 0) == flushed
}

pub unsafe fn phase18() {
    mkdir(M18.as_ptr(), 0o755);
    let dev = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    let dp = fork();
    if dp == 0 { daemon16(dev); }
    let mut opts = *b"fd=000,rootmode=40000,user_id=0,group_id=0,allow_other\0";
    opts[3] = b'0' + (dev / 100 % 10) as u8; opts[4] = b'0' + (dev / 10 % 10) as u8; opts[5] = b'0' + (dev % 10) as u8;
    let m = mount(b"flush16\0".as_ptr(), M18.as_ptr(), b"fuse.flush16\0".as_ptr(), 0, opts.as_ptr());
    close(dev);
    if m != 0 { say(b"  mount errno="); num(get_errno() as i64); say(b"\n"); }
    let was = mode_is_on();
    let on = set_mode(true);
    verdict(b"exit_group_waits_for_flush", m == 0 && on && ends(b"exit_group", SYS_EXIT_GROUP, 0, 0, true));
    verdict(b"sigkill_waits_for_flush", m == 0 && on && ends(b"SIGKILL", 0, 200, 9, true));
    // The last thread is in exit() already when the signal comes: the process has ended with status 0.
    verdict(b"sigkill_during_exit_keeps_status", m == 0 && on && ends(b"exit, then SIGKILL", SYS_EXIT, 200, 0, true));
    let s = open(SILENT.as_ptr(), O_RDWR | O_CREAT, 0o644);
    if s >= 0 { close(s); }
    verdict(b"silent_daemon_does_not_keep_the_killed", m == 0 && on && s >= 0 && ends(b"SIGKILL, no answer", 0, 200, 9, false));
    unlink(SILENT.as_ptr());
    unlink(FLUSHED.as_ptr());
    kill_child(dp);
    for _ in 0..40 { if umount2(M18.as_ptr(), 0) == 0 { break; } usleep(100_000); }
    if on { phase11::phase11(); phase11::exit_keeps_order(); set_mode(was); }
}
