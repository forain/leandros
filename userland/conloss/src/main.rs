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
    // Signal while blocked behind a long write.
    signal(10, on_usr1 as usize); // SIGUSR1, no SA_RESTART
    let holder = fork();
    if holder == 0 {
        let big = [b'z'; 4096 * 16];
        for _ in 0..8 { sc3(nr::WRITE, 1, big.as_ptr() as usize, big.len()); }
        _exit(0);
    }
    let waiter = fork();
    if waiter == 0 {
        sleep_ms(20);
        let line = [b'w'; 256];
        let r = sc3(nr::WRITE, 1, line.as_ptr() as usize, line.len());
        _exit(if r == 256 || r == -4 || (r > 0 && r < 256) { 0 } else { 1 });
    }
    sleep_ms(40);
    kill(waiter, 10);
    let mut st = 0i32;
    waitpid(waiter, &mut st, 0);
    if st != 0 { bad += 1; }
    waitpid(holder, &mut st, 0);
    let _ = __errno_location;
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

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    if argc > 1 && *(*argv.offset(1)) == b'a' { return atomic_mode(); }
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
    let mut add = |o: &mut [u8; 160], n: &mut usize, s: &[u8]| { o[*n..*n + s.len()].copy_from_slice(s); *n += s.len(); };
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
