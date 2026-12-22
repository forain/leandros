//! conloss -- console output must be lossless (lane conloss).
//!
//! `conloss [lines] [burst] [sleep_ms]` writes `lines` numbered lines to fd 1
//! (default 20000), `burst` lines per write(2) call (default 40), sleeping
//! `sleep_ms` between bursts (default 0). Each line is
//! `CONLOSS <seq:06> <40 x 'x'>`. A write that returns short is continued
//! like any careful writer would (EAGAIN/EINTR retried), and the counts are
//! printed at the end:
//!
//!     CONLOSS-DONE lines=N bytes=B calls=C short=S retry=R
//!
//! `conloss split [lines]` prints lines of the same shape, each with three
//! write(2) calls: `CONSPLT `, the number, the rest with the newline. A kernel
//! line must wait for the end of such a line instead of cutting it in two.
//!
//! The host (`conlosstest.py`) checks the stream for a gap in the sequence.

#![no_std]
#![no_main]
#![feature(c_variadic)]

#[path = "../../muslrt/rt.rs"]
mod rt;

extern "C" {
    pub fn exit(status: i32) -> !;
    fn fork() -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
    fn signal(sig: i32, handler: usize) -> usize;
    fn _exit(status: i32) -> !;
    fn __errno_location() -> *mut i32;
    fn pipe(fds: *mut i32) -> i32;
    fn read(fd: i32, buf: *mut u8, n: usize) -> isize;
    fn open(path: *const u8, flags: i32, ...) -> i32;
    fn close(fd: i32) -> i32;
    fn siginterrupt(sig: i32, flag: i32) -> i32;
    fn pthread_create(t: *mut usize, attr: *const u8, f: extern "C" fn(*mut u8) -> *mut u8, arg: *mut u8) -> i32;
    fn sendfile(out: i32, inp: i32, off: *mut i64, n: usize) -> isize;
    fn lseek(fd: i32, off: i64, whence: i32) -> i64;
}

const WNOHANG: i32 = 1;
const BIG_LEN: usize = 4 << 20;
static mut BIG: [u8; BIG_LEN] = [0; BIG_LEN]; // bss; the holder fills it

/// Failure notes, printed once the holder is gone: a write now would queue
/// behind it.
static mut NOTES: [u8; 512] = [0; 512];
static mut NOTES_LEN: usize = 0;
unsafe fn msg(s: &[u8]) {
    let n = s.len().min(512 - NOTES_LEN);
    NOTES[NOTES_LEN..NOTES_LEN + n].copy_from_slice(&s[..n]);
    NOTES_LEN += n;
}

/// State letter of /proc/<pid>/stat (the field after the `(comm)`), 0 if unreadable.
unsafe fn proc_state(pid: i32) -> u8 {
    let mut path = [0u8; 40];
    path[..6].copy_from_slice(b"/proc/");
    let mut n = 6 + fmt_u(&mut path[6..], pid as u64);
    path[n..n + 6].copy_from_slice(b"/stat\0");
    n += 6;
    let _ = n;
    let fd = open(path.as_ptr(), 0);
    if fd < 0 { return 0; }
    let mut b = [0u8; 256];
    let r = read(fd, b.as_mut_ptr(), b.len());
    close(fd);
    if r <= 0 { return 0; }
    let mut i = r as usize;
    while i > 0 { i -= 1; if b[i] == b')' { break; } }
    if i + 2 < r as usize { b[i + 2] } else { 0 }
}

#[cfg(target_arch = "x86_64")]
mod nr {
    pub const WRITE: usize = 1;
    pub const NANOSLEEP: usize = 35;
}
#[cfg(target_arch = "aarch64")]
mod nr {
    pub const WRITE: usize = 64;
    pub const NANOSLEEP: usize = 101;
}

#[cfg(target_arch = "x86_64")]
unsafe fn sc3(n: usize, a: usize, b: usize, c: usize) -> isize {
    let r: isize;
    core::arch::asm!("syscall", inlateout("rax") n as isize => r, in("rdi") a, in("rsi") b,
        in("rdx") c, out("rcx") _, out("r11") _, options(nostack));
    r
}
#[cfg(target_arch = "aarch64")]
unsafe fn sc3(n: usize, a: usize, b: usize, c: usize) -> isize {
    let r: isize;
    core::arch::asm!("svc #0", in("x8") n, inlateout("x0") a as isize => r, in("x1") b,
        in("x2") c, options(nostack));
    r
}

static mut STATS: [u64; 4] = [0; 4]; // bytes, calls, short, retry

/// Write all of `s` to fd 1, continuing after short writes and retrying
/// EINTR/EAGAIN.
unsafe fn put_all(mut s: &[u8]) {
    while !s.is_empty() {
        let r = sc3(nr::WRITE, 1, s.as_ptr() as usize, s.len());
        STATS[1] += 1;
        if r < 0 {
            if r == -11 || r == -4 { STATS[3] += 1; continue; }
            return;
        }
        let n = r as usize;
        STATS[0] += n as u64;
        if n < s.len() { STATS[2] += 1; }
        s = &s[n..];
    }
}

unsafe fn sleep_ms(ms: u64) {
    if ms == 0 { return; }
    let ts = [ms / 1000, (ms % 1000) * 1_000_000];
    sc3(nr::NANOSLEEP, ts.as_ptr() as usize, 0, 0);
}

fn parse(p: *const u8, dflt: u64) -> u64 {
    if p.is_null() { return dflt; }
    let mut v = 0u64;
    let mut i = 0;
    unsafe {
        while *p.add(i) >= b'0' && *p.add(i) <= b'9' {
            v = v * 10 + (*p.add(i) - b'0') as u64;
            i += 1;
        }
        if i == 0 { dflt } else { v }
    }
}

fn arg(argc: i32, argv: *mut *mut u8, i: i32, dflt: u64) -> u64 {
    if i >= argc { dflt } else { parse(unsafe { *argv.offset(i as isize) }, dflt) }
}

fn fmt_u(buf: &mut [u8], mut n: u64) -> usize {
    let mut t = [0u8; 20];
    let mut i = t.len();
    if n == 0 { i -= 1; t[i] = b'0'; }
    while n > 0 { i -= 1; t[i] = b'0' + (n % 10) as u8; n /= 10; }
    let l = t.len() - i;
    buf[..l].copy_from_slice(&t[i..]);
    l
}

extern "C" fn on_usr1(_s: i32) {}

/// A thread that holds the console write lock nearly all the time.
extern "C" fn big_writer(_a: *mut u8) -> *mut u8 {
    unsafe {
        let big = core::ptr::addr_of_mut!(BIG) as *mut u8;
        for i in 0..BIG_LEN { *big.add(i) = if i % 64 == 63 { b'\n' } else { b'z' }; }
        loop { sc3(nr::WRITE, 1, big as usize, BIG_LEN); }
    }
}

/// A console write from a fresh process finishes within 5 s.
unsafe fn can_write() -> bool {
    let p = fork();
    if p == 0 {
        let l = b"CONATOM probe write\n";
        _exit(if sc3(nr::WRITE, 1, l.as_ptr() as usize, l.len()) == l.len() as isize { 0 } else { 1 });
    }
    let mut st = 1i32;
    for _ in 0..2500 {
        if waitpid(p, &mut st, WNOHANG) == p { return st == 0; }
        sleep_ms(2);
    }
    kill(p, 9);
    waitpid(p, &mut st, 0);
    false
}

/// The lock holder is a non-leader thread when its process ends or stops. The
/// group kill reaps an off-CPU sibling in place, without unwinding its kernel
/// stack, and a group stop parks it in place: neither may keep the lock.
unsafe fn threaded_holder() -> i32 {
    let mut bad = 0;
    for round in 0..24u32 {
        let h = fork();
        if h == 0 {
            let mut t = 0usize;
            if pthread_create(&mut t, core::ptr::null(), big_writer, core::ptr::null_mut()) != 0 { _exit(3); }
            if round % 3 == 0 { sleep_ms(40 + round as u64); _exit(0); } // exit_group by a sibling
            loop { sleep_ms(1000); }
        }
        sleep_ms(60 + round as u64);
        let mut st = 0i32;
        if round % 3 == 1 {
            kill(h, 19); // SIGSTOP
            sleep_ms(20);
            if !can_write() { bad += 1; msg(b"\nCONATOM stopped thread kept the lock\n"); }
        }
        if round % 3 != 0 { kill(h, 9); }
        waitpid(h, &mut st, 0);
        if !can_write() { bad += 1; msg(b"\nCONATOM killed thread kept the lock\n"); break; }
    }
    bad
}

/// sendfile(2) to the console, interrupted while it waits for the lock, must
/// leave the source's position where it was (a restart would skip data).
unsafe fn sendfile_waiter() -> i32 {
    let fd = open(b"/etc/passwd\0".as_ptr(), 0);
    if fd < 0 { return 3; }
    let r = sendfile(1, fd, core::ptr::null_mut(), 64);
    if r == -1 && *__errno_location() == 4 && lseek(fd, 0, 1) == 0 { 0 } else if r > 0 { 2 } else { 1 }
}

/// `conloss atomic`: two children each write ONE 64 KiB buffer (1024 lines of
/// 64 bytes, `CONATOM <A|B> <yyyy..>`) to the console; the host checks that
/// each buffer reaches the console whole, never interleaved with the other
/// (Linux atomic_write_lock). Then a third writer is signalled while it
/// waits behind a big write: it must return EINTR (or a count), never hang.
unsafe fn atomic_mode() -> i32 {
    const LINE: usize = 64;
    const N: usize = 1024;
    let mut buf = [0u8; LINE * N];
    let mut pids = [0i32; 2];
    for (k, who) in [b'A', b'B'].into_iter().enumerate() {
        let pid = fork();
        if pid == 0 {
            for i in 0..N {
                let l = &mut buf[i * LINE..(i + 1) * LINE];
                l[..8].copy_from_slice(b"CONATOM ");
                l[8] = who; l[9] = b' ';
                for j in 10..LINE - 1 { l[j] = b'y'; }
                l[LINE - 1] = b'\n';
            }
            let r = sc3(nr::WRITE, 1, buf.as_ptr() as usize, buf.len());
            _exit(if r == buf.len() as isize { 0 } else { 1 });
        }
        pids[k] = pid;
    }
    let mut bad = 0;
    for pid in pids {
        let mut st = 0i32;
        waitpid(pid, &mut st, 0);
        if st != 0 { bad += 1; }
    }
    // A writer blocked behind a long write must be interruptible. Proved, not
    // timed: the waiter tells us over a pipe that it is about to write(2), and
    // we then wait until /proc/<waiter>/stat shows it asleep (S) while the
    // holder is still alive: with nothing else for it to sleep on, that is the
    // write lock.
    signal(10, on_usr1 as *const () as usize);
    siginterrupt(10, 1); // musl's signal() is SA_RESTART: undo it
    let mut pf = [0i32; 2];
    pipe(pf.as_mut_ptr());
    let mut st = 0i32;
    let holder = fork();
    if holder == 0 {
        // One 4 MiB write: the lock is held for its whole duration.
        let big = core::ptr::addr_of_mut!(BIG) as *mut u8;
        for i in 0..BIG_LEN { *big.add(i) = if i % 64 == 63 { b'\n' } else { b'z' }; }
        for _ in 0..16 { sc3(nr::WRITE, 1, big as usize, BIG_LEN); }
        _exit(0);
    }
    sleep_ms(50); // let the holder start its first big write
    for mode in 0..2 {
    let waiter = fork();
    if waiter == 0 {
        if mode == 1 {
            sc3(nr::WRITE, pf[1] as usize, b"x".as_ptr() as usize, 1);
            _exit(sendfile_waiter());
        }
        let line = [b'w'; 256];
        sc3(nr::WRITE, pf[1] as usize, b"x".as_ptr() as usize, 1);
        let r = sc3(nr::WRITE, 1, line.as_ptr() as usize, line.len());
        // EINTR: interrupted before writing anything. Never a hang.
        _exit(if r == -4 { 0 } else if r == 256 { 2 } else { 1 });
    }
    let mut c = [0u8; 1];
    read(pf[0], c.as_mut_ptr(), 1);
    let mut blocked = false;
    for _ in 0..2000 {
        if waitpid(holder, &mut st, WNOHANG) != 0 { break; } // holder finished: no proof
        if proc_state(waiter) == b'S' { blocked = true; break; }
        sleep_ms(2);
    }
    if !blocked { bad += 1; msg(b"\nCONATOM waiter never observed blocked\n"); }
    kill(waiter, 10);
    let mut wst = 0i32;
    // Reap with a bound: a waiter that does not return is a lost wakeup.
    let mut got = 0;
    for _ in 0..2500 {
        got = waitpid(waiter, &mut wst, WNOHANG);
        if got != 0 { break; }
        sleep_ms(2);
    }
    if got != waiter {
        bad += 1; msg(b"\nCONATOM waiter not interrupted\n");
        kill(waiter, 9); waitpid(waiter, &mut wst, 0);
    } else if blocked {
        // 0 = EINTR with nothing written; 2 = it wrote (was not blocked); 1 = other errno.
        if wst != 0 { bad += 1; msg(b"\nCONATOM waiter returned wrong result\n"); }
        // Still behind the holder when it was interrupted?
        if waitpid(holder, &mut st, WNOHANG) != 0 { bad += 1; msg(b"\nCONATOM holder gone before the signal\n"); }
    }
    }
    // Kill the holder mid-write: its lock must be released, not leaked.
    kill(holder, 9);
    waitpid(holder, &mut st, 0);
    let after = fork();
    if after == 0 {
        let l = b"CONATOM after-kill write\n";
        let r = sc3(nr::WRITE, 1, l.as_ptr() as usize, l.len());
        _exit(if r == l.len() as isize { 0 } else { 1 });
    }
    let mut ast = 1i32;
    let mut done = 0;
    for _ in 0..2500 {
        done = waitpid(after, &mut ast, WNOHANG);
        if done != 0 { break; }
        sleep_ms(2);
    }
    if done != after || ast != 0 {
        bad += 1; msg(b"\nCONATOM write after killed holder hung\n");
        if done != after { kill(after, 9); waitpid(after, &mut ast, 0); }
    }
    bad += threaded_holder();
    put_all(&NOTES[..NOTES_LEN]);
    let mut o = [0u8; 64];
    let mut n = 0;
    o[..18].copy_from_slice(b"\nCONATOM-DONE bad=");
    n += 18;
    n += fmt_u(&mut o[n..], bad as u64);
    o[n] = b'\n';
    n += 1;
    put_all(&o[..n]);
    bad
}

/// `conloss split`: see the head of this file.
unsafe fn split_mode(lines: u64) -> i32 {
    for i in 1..=lines {
        let mut num = [b'0'; 7];
        num[6] = b' ';
        let mut d = i;
        for j in (0..6).rev() { num[j] = b'0' + (d % 10) as u8; d /= 10; }
        put_all(b"CONSPLT ");
        put_all(&num);
        put_all(b"ssssssssssssssss\n");
    }
    put_all(b"CONSPLT-DONE\n");
    0
}

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    if argc > 1 && *(*argv.offset(1)) == b'a' { return atomic_mode(); }
    if argc > 1 && *(*argv.offset(1)) == b's' { return split_mode(arg(argc, argv, 2, 5000)); }
    let lines = arg(argc, argv, 1, 20000);
    let burst = arg(argc, argv, 2, 40).clamp(1, 100);
    let slp = arg(argc, argv, 3, 0);
    const LINE: usize = 56;
    let mut buf = [0u8; LINE * 100];
    let mut seq = 1u64;
    while seq <= lines {
        let mut off = 0;
        let mut k = 0;
        while k < burst && seq <= lines {
            let l = &mut buf[off..off + LINE];
            l[..8].copy_from_slice(b"CONLOSS ");
            let mut d = seq;
            for j in (0..6).rev() { l[8 + j] = b'0' + (d % 10) as u8; d /= 10; }
            l[14] = b' ';
            for j in 15..LINE - 1 { l[j] = b'x'; }
            l[LINE - 1] = b'\n';
            off += LINE;
            seq += 1;
            k += 1;
        }
        put_all(&buf[..off]);
        sleep_ms(slp);
    }
    let mut o = [0u8; 160];
    let mut n = 0;
    let add = |o: &mut [u8; 160], n: &mut usize, s: &[u8]| { o[*n..*n + s.len()].copy_from_slice(s); *n += s.len(); };
    add(&mut o, &mut n, b"CONLOSS-DONE lines=");
    n += fmt_u(&mut o[n..], lines);
    for (name, i) in [(&b" bytes="[..], 0usize), (&b" calls="[..], 1), (&b" short="[..], 2), (&b" retry="[..], 3)] {
        add(&mut o, &mut n, name);
        n += fmt_u(&mut o[n..], STATS[i]);
    }
    add(&mut o, &mut n, b"\n");
    put_all(&o[..n]);
    exit(0)
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    unsafe { exit(101) }
}
