//! Phase 9: the position lock of an open file whose daemon never answers. A reader holds it while it waits for the
//! daemon; who waits for the lock must still be killable, must go on when the reader is gone, and must not wait at all on
//! a stream (FOPEN_STREAM), which has no position. Also a truncate of a file whose O_TRUNC open was killed.
use super::*;
use super::phase8::{daemon8, wait_ms, RELEASED};

#[cfg(target_arch = "x86_64")] const SYS_FTRUNCATE9: usize = 77;
#[cfg(target_arch = "aarch64")] const SYS_FTRUNCATE9: usize = 46;
const M9: &[u8] = b"/tmp/fusemnt9\0";

unsafe fn read1(fd: i32) -> ! { let mut b = [0u8; 16]; let r = read(fd, b.as_mut_ptr(), 16); exit(if r >= 0 { 0 } else { 1 }) }
unsafe fn child(f: impl FnOnce() -> i32) -> i32 { let p = fork(); if p == 0 { exit(f()); } p }

pub unsafe fn phase9() {
    mkdir(M9.as_ptr(), 0o755);
    let dev = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    let dp = fork();
    if dp == 0 { daemon8(dev, 1 << 3 | 1 << 16); } // FUSE_ATOMIC_O_TRUNC | FUSE_WRITEBACK_CACHE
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

    // threads of one process: one holds the lock and the others wait, or a process outside holds it and all wait. The
    // process ends at once: killed, by a signal, by exit_group or execve of a thread (the first or another one)
    let num3 = [b'0' + (f / 100 % 10) as u8, b'0' + (f / 10 % 10) as u8, b'0' + (f % 10) as u8, 0];
    let threads = |arg: *const u8, how: &[u8]| child(|| {
        let av = [b"fpostest\0".as_ptr(), b"-x\0".as_ptr(), arg, how.as_ptr(), core::ptr::null()];
        execve(b"/bin/fpostest\0".as_ptr(), av.as_ptr(), [core::ptr::null()].as_ptr());
        2
    });
    let holder = child(|| read1(f));
    let outside = wait_ms(holder, 300) == -1;
    let mut ok = f >= 0 && outside;
    for (i, arg) in [b"/tmp/fusemnt9/rhang\0".as_ptr(), num3.as_ptr()].into_iter().enumerate() {
        // (what the threads' process does, signal from here, exit status; a signal reads as status 0)
        for (how, sig, want) in [(&b"kill\0"[..], 9, 0), (b"term\0", 15, 0), (b"exit\0", 0, 7), (b"exec\0", 0, 9), (b"texec\0", 0, 9)] {
            let p = threads(arg, how);
            let early = wait_ms(p, 250);
            if sig != 0 { usleep(200_000); syscall2(SYS_KILL, p as usize, sig); }
            let r = if early == -1 { wait_ms(p, 4000) } else { early };
            let good = early == -1 && r == want;
            say(b"  threads, holder "); say(if i == 0 { b"inside, " } else { b"outside, " }); say(&how[..how.len() - 1]);
            say(b": ended early="); num(early as i64); say(b" status="); num(r as i64); say(if good { b"\n" } else { b" FAIL\n" });
            if r == -1 { syscall2(SYS_KILL, p as usize, 9); wait_ms(p, 1000); }
            ok &= good;
        }
    }
    verdict(b"fpos_hung_reader_threads_die", ok && wait_ms(holder, 1) == -1);
    syscall2(SYS_KILL, holder as usize, 9); wait_ms(holder, 3000);

    // a call goes on after its descriptor was closed: it still counts as a user of the position. Two processes share
    // the description, one has threads that hang in read and closes its descriptor; the other, now the only one with a
    // descriptor, waits all the same
    let g = open(b"/tmp/fusemnt9/rhang\0".as_ptr(), O_RDWR, 0);
    let gs = [b'0' + (g / 100 % 10) as u8, b'0' + (g / 10 % 10) as u8, b'0' + (g % 10) as u8, 0];
    let p = threads(gs.as_ptr(), b"close\0");
    let seeker = child(|| { usleep(1_000_000); if lseek(g, 0, 1) == 0 { 0 } else { 1 } });
    close(g);
    let r = wait_ms(seeker, 1800);
    syscall2(SYS_KILL, p as usize, 9);
    let pd = wait_ms(p, 3000);
    let after = wait_ms(seeker, 3000);
    say(b"  closed during read: other process waits="); num((r == -1) as i64); say(b" reader killed="); num((pd != -1) as i64);
    say(b" other went on="); num((after == 0) as i64); say(b"\n");
    verdict(b"fpos_closed_during_read_counts", g >= 0 && r == -1 && pd != -1 && after == 0);

    // the daemon hears of the close (RELEASE) only when the last call on the open file is over, as on Linux: the file is
    // in use as long as threads hang in a read of it (the position lock), a pread or a read of a stream (no lock)
    let mut ok = true;
    for (file, how) in [(&b"/tmp/fusemnt9/rhang\0"[..], &b"close\0"[..]), (b"/tmp/fusemnt9/rhang\0", b"pclose\0"), (b"/tmp/fusemnt9/stream\0", b"close\0")] {
        usleep(200_000); // a RELEASE of the step before
        unlink(RELEASED.as_ptr());
        let there = || { let f = open(RELEASED.as_ptr(), O_RDONLY, 0); if f >= 0 { close(f); } f >= 0 };
        let p = threads(file.as_ptr(), how);
        let runs = wait_ms(p, 1500) == -1;
        let early = there();
        syscall2(SYS_KILL, p as usize, 9);
        let died = wait_ms(p, 3000) != -1;
        let mut late = false;
        for _ in 0..30 { late = there(); if late { break; } usleep(100_000); }
        say(b"  "); say(&file[..file.len() - 1]); say(b" "); say(&how[..how.len() - 1]); say(b": runs="); num(runs as i64); say(b" released during the read="); num(early as i64);
        say(b" killed="); num(died as i64); say(b" released after="); num(late as i64); say(b"\n");
        ok &= runs && !early && died && late;
    }
    unlink(RELEASED.as_ptr());
    verdict(b"fpos_release_after_last_call", ok);

    // an execve whose argument is in a mapped page that never comes waits alone: another program starts meanwhile, and a
    // kill ends the one that waits. The mmap itself reads nothing.
    let page = open(b"/tmp/fusemnt9/page\0".as_ptr(), O_RDONLY, 0);
    let map = mmap(core::ptr::null_mut(), 4096, 1, 2, page, 0) as *const u8;
    let run = |arg: *const u8| child(|| {
        let av = [b"fusetest\0".as_ptr(), arg, core::ptr::null()];
        execve(b"/bin/fusetest\0".as_ptr(), av.as_ptr(), [core::ptr::null()].as_ptr());
        2
    });
    let waiter = run(map);
    let waits = wait_ms(waiter, 500) == -1;
    let other = run(b"f4x\0".as_ptr());
    let r = wait_ms(other, 3000);
    syscall2(SYS_KILL, waiter as usize, 9);
    let died = wait_ms(waiter, 3000) != -1;
    if r == -1 { wait_ms(other, 3000); }
    say(b"  execve waits="); num(waits as i64); say(b" another="); num(r as i64); say(b" killed="); num(died as i64); say(b"\n");
    verdict(b"exec_args_wait_alone", page >= 0 && map as isize > 0 && waits && r == 77 && died);
    if map as isize > 0 { munmap(map as *mut u8, 4096); }
    close(page);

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

    // the daemon never answers an open of "trunc" with O_TRUNC. With a writeback cache such an open keeps other size changes of
    // the file out while it waits; when it is killed, a truncate goes on. (ftruncate: truncate(2) opens the file here.)
    let name = b"/tmp/fusemnt9/trunc\0";
    let t = open(name.as_ptr(), O_RDWR, 0);
    let opener = child(|| { let f = open(name.as_ptr(), O_RDWR | O_TRUNC, 0); if f >= 0 { 0 } else { 1 } });
    let held = wait_ms(opener, 300) == -1;
    let waiter = child(|| { syscall2(SYS_FTRUNCATE9, t as usize, 10); 0 });
    let waits = wait_ms(waiter, 300) == -1;
    syscall2(SYS_KILL, opener as usize, 9);
    let died = wait_ms(opener, 3000) != -1;
    let went_on = wait_ms(waiter, 3000) != -1;
    let next = child(|| { syscall2(SYS_FTRUNCATE9, t as usize, 10); 0 });
    let again = wait_ms(next, 3000) != -1;
    say(b"  truncating open: held="); num(held as i64); say(b" truncate waits="); num(waits as i64); say(b" open killed="); num(died as i64);
    say(b" truncate went on="); num(went_on as i64); say(b" next truncate="); num(again as i64); say(b"\n");
    verdict(b"fuse_killed_trunc_open_frees_file", t >= 0 && held && waits && died && went_on && again);
    for (p, done) in [(waiter, went_on), (next, again)] { if !done { syscall2(SYS_KILL, p as usize, 9); wait_ms(p, 3000); } }
    close(t);
    kill_child(dp);
    for _ in 0..40 { if umount2(M9.as_ptr(), 0) == 0 { break; } usleep(100_000); }
}
