//! Phase 9: the position lock of an open file whose daemon never answers. A reader holds it while it waits for the
//! daemon; who waits for the lock must still be killable, must go on when the reader is gone, and must not wait at all on
//! a stream (FOPEN_STREAM), which has no position.
use super::*;
use super::phase8::{daemon8, wait_ms};

const M9: &[u8] = b"/tmp/fusemnt9\0";

unsafe fn read1(fd: i32) -> ! { let mut b = [0u8; 16]; let r = read(fd, b.as_mut_ptr(), 16); exit(if r >= 0 { 0 } else { 1 }) }
unsafe fn child(f: impl FnOnce() -> i32) -> i32 { let p = fork(); if p == 0 { exit(f()); } p }

pub unsafe fn phase9() {
    mkdir(M9.as_ptr(), 0o755);
    let dev = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    let dp = fork();
    if dp == 0 { daemon8(dev); }
    let mut opts = *b"fd=000,rootmode=40000,user_id=0,group_id=0,allow_other\0";
    opts[3] = b'0' + (dev / 100 % 10) as u8; opts[4] = b'0' + (dev / 10 % 10) as u8; opts[5] = b'0' + (dev % 10) as u8;
    let m = mount(b"hang9\0".as_ptr(), M9.as_ptr(), b"fuse.hang9\0".as_ptr(), 0, opts.as_ptr());
    close(dev);
    let f = open(b"/tmp/fusemnt9/rhang\0".as_ptr(), O_RDWR, 0);
    if m != 0 || f < 0 { say(b"  mount or open errno="); num(get_errno() as i64); say(b"\n"); }

    // parent and children share one description
    let holder = child(|| read1(f));
    let held = wait_ms(holder, 300) == -1;
    let seeker = child(|| if lseek(f, 0, 1) == 0 { 0 } else { 1 });
    let victim = child(|| read1(f));
    let waits = wait_ms(seeker, 300) == -1 && wait_ms(victim, 1) == -1;
    syscall2(SYS_KILL, victim as usize, 9);
    let died = wait_ms(victim, 3000) != -1 && wait_ms(holder, 1) == -1;
    syscall2(SYS_KILL, holder as usize, 9);
    let gone = wait_ms(holder, 3000) != -1;
    let went_on = wait_ms(seeker, 3000) == 0;
    say(b"  held="); num(held as i64); say(b" waits="); num(waits as i64); say(b" waiter killed="); num(died as i64);
    say(b" holder killed="); num(gone as i64); say(b" next went on="); num(went_on as i64); say(b"\n");
    verdict(b"fpos_hung_reader_waiters", f >= 0 && held && waits && died && gone && went_on);

    // threads of one process: one holds the lock and the others wait, or a process outside holds it and all wait. A kill
    // ends the process at once
    let mut num3 = [b'0' + (f / 100 % 10) as u8, b'0' + (f / 10 % 10) as u8, b'0' + (f % 10) as u8, 0];
    let holder = child(|| read1(f));
    let outside = wait_ms(holder, 300) == -1;
    let mut ok = f >= 0 && outside;
    for (i, arg) in [b"/tmp/fusemnt9/rhang\0".as_ptr(), num3.as_mut_ptr() as *const u8].into_iter().enumerate() {
        let p = child(|| {
            let av = [b"fpostest\0".as_ptr(), b"-x\0".as_ptr(), arg, core::ptr::null()];
            execve(b"/bin/fpostest\0".as_ptr(), av.as_ptr(), [core::ptr::null()].as_ptr());
            2
        });
        let early = wait_ms(p, 1000);
        syscall2(SYS_KILL, p as usize, 9);
        let r = if early == -1 { wait_ms(p, 3000) } else { early };
        say(b"  threads, holder "); say(if i == 0 { b"inside" } else { b"outside" });
        say(b": ended early="); num(early as i64); say(b" ended after kill="); num(r as i64); say(b"\n");
        ok &= early == -1 && r != -1;
    }
    verdict(b"fpos_hung_reader_threads_die", ok && wait_ms(holder, 1) == -1);
    syscall2(SYS_KILL, holder as usize, 9); wait_ms(holder, 3000);

    // a stream: a write goes through while a read hangs
    let s = open(b"/tmp/fusemnt9/stream\0".as_ptr(), O_RDWR, 0);
    let holder = child(|| read1(s));
    let held = wait_ms(holder, 300) == -1;
    let w = child(|| if write(s, b"x".as_ptr(), 1) == 1 { 0 } else { 1 });
    let r = wait_ms(w, 3000);
    say(b"  stream open="); num(s as i64); say(b" held="); num(held as i64); say(b" write="); num(r as i64); say(b"\n");
    verdict(b"fpos_stream_takes_no_lock", s >= 0 && held && r == 0);
    syscall2(SYS_KILL, holder as usize, 9); syscall2(SYS_KILL, w as usize, 9);
    wait_ms(holder, 3000); if r == -1 { wait_ms(w, 3000); }
    close(f); close(s);
    kill_child(dp);
    for _ in 0..40 { if umount2(M9.as_ptr(), 0) == 0 { break; } usleep(100_000); }
}
