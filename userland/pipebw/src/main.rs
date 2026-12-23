//! pipebw — pipe read throughput must not depend on the read buffer size
//! (lane pipefix).
//!
//! sys_read used to prefault the WHOLE user buffer on every call while a pipe
//! read delivers at most 4 KiB, and every prefaulted page cost two linear VMA
//! scans: 1 MiB reads crawled at a few MB/s in a process with many VMAs.
//! This pushes 64 MiB through a pipe with 4 KiB and with 1 MiB reads in a
//! reader that owns ~500 separate VMAs, and asserts rate(1 MiB) >= rate(4 KiB)/2.
//! Before that: buffers with absent and unusable pages, whole writes of up to PIPE_BUF bytes from several writers.
//! Prints `pipebw: 4k=<MB/s> 1m=<MB/s>`; exits with the number of failures.

#![no_std]
#![no_main]
#![feature(c_variadic)]

#[path = "../../muslrt/rt.rs"]
mod rt;

extern "C" {
    pub fn fork() -> i32;
    pub fn waitpid(pid: i32, stat_loc: *mut i32, options: i32) -> i32;
    pub fn _exit(status: i32) -> !;
    pub fn exit(status: i32) -> !;
}

#[cfg(target_arch = "x86_64")]
mod nr {
    pub const READ: usize = 0;
    pub const WRITE: usize = 1;
    pub const CLOSE: usize = 3;
    pub const MMAP: usize = 9;
    pub const MUNMAP: usize = 11;
    pub const OPENAT: usize = 257;
    pub const PIPE2: usize = 293;
    pub const CLOCK_GETTIME: usize = 228;
    pub const NANOSLEEP: usize = 35;
}
#[cfg(target_arch = "aarch64")]
mod nr {
    pub const READ: usize = 63;
    pub const WRITE: usize = 64;
    pub const CLOSE: usize = 57;
    pub const MMAP: usize = 222;
    pub const MUNMAP: usize = 215;
    pub const OPENAT: usize = 56;
    pub const PIPE2: usize = 59;
    pub const CLOCK_GETTIME: usize = 113;
    pub const NANOSLEEP: usize = 101;
}

#[cfg(target_arch = "x86_64")]
unsafe fn sc6(n: usize, a: usize, b: usize, c: usize, d: usize, e: usize, f: usize) -> isize {
    let r: isize;
    core::arch::asm!("syscall", inlateout("rax") n as isize => r, in("rdi") a, in("rsi") b,
        in("rdx") c, in("r10") d, in("r8") e, in("r9") f, out("rcx") _, out("r11") _,
        options(nostack));
    r
}
#[cfg(target_arch = "aarch64")]
unsafe fn sc6(n: usize, a: usize, b: usize, c: usize, d: usize, e: usize, f: usize) -> isize {
    let r: isize;
    core::arch::asm!("svc #0", in("x8") n, inlateout("x0") a as isize => r, in("x1") b,
        in("x2") c, in("x3") d, in("x4") e, in("x5") f, options(nostack));
    r
}

const TOTAL: usize = 64 << 20;
const PROT_RW: usize = 3;
const PROT_R: usize = 1;
const MAP_PRIVATE_ANON: usize = 0x22;

unsafe fn puts(s: &[u8]) { sc6(nr::WRITE, 1, s.as_ptr() as usize, s.len(), 0, 0, 0); }
unsafe fn putn(mut n: u64) {
    let mut b = [0u8; 24];
    let mut i = b.len();
    if n == 0 { i -= 1; b[i] = b'0'; }
    while n > 0 { i -= 1; b[i] = b'0' + (n % 10) as u8; n /= 10; }
    puts(&b[i..]);
}
unsafe fn now_ns() -> u64 {
    let mut ts = [0u64; 2];
    sc6(nr::CLOCK_GETTIME, 1, ts.as_mut_ptr() as usize, 0, 0, 0, 0);
    ts[0] * 1_000_000_000 + ts[1]
}
unsafe fn map(len: usize, prot: usize) -> usize {
    sc6(nr::MMAP, 0, len, prot, MAP_PRIVATE_ANON, usize::MAX, 0) as usize
}

/// Push TOTAL bytes through a fresh pipe, reading with `bs`-byte reads; MB/s.
unsafe fn run(bs: usize, buf: usize) -> u64 {
    let mut p = [0i32; 2];
    if sc6(nr::PIPE2, p.as_mut_ptr() as usize, 0, 0, 0, 0, 0) < 0 { return 0; }
    let pid = fork();
    if pid == 0 {
        sc6(nr::CLOSE, p[0] as usize, 0, 0, 0, 0, 0);
        let src = map(16384, PROT_RW);
        let mut sent = 0;
        while sent < TOTAL {
            let n = sc6(nr::WRITE, p[1] as usize, src, (TOTAL - sent).min(16384), 0, 0, 0);
            if n <= 0 { _exit(1); }
            sent += n as usize;
        }
        _exit(0);
    }
    sc6(nr::CLOSE, p[1] as usize, 0, 0, 0, 0, 0);
    let t0 = now_ns();
    let mut got = 0usize;
    loop {
        let n = sc6(nr::READ, p[0] as usize, buf, bs, 0, 0, 0);
        if n <= 0 { break; }
        got += n as usize;
    }
    let dt = now_ns() - t0;
    sc6(nr::CLOSE, p[0] as usize, 0, 0, 0, 0, 0);
    let mut st = 0i32;
    waitpid(pid, &mut st, 0);
    if got != TOTAL || dt == 0 {
        puts(b"pipebw: bad run bs="); putn(bs as u64); puts(b" got="); putn(got as u64); puts(b" dt="); putn(dt); puts(b"\n");
        return 0;
    }
    (got as u64) * 1000 / dt // bytes/ns * 1000 = MB/s
}

/// A blocking 1 MiB write() to a slow reader must return the full count.
unsafe fn full_write(buf: usize) -> bool {
    let mut p = [0i32; 2];
    if sc6(nr::PIPE2, p.as_mut_ptr() as usize, 0, 0, 0, 0, 0) < 0 { return false; }
    let pid = fork();
    if pid == 0 {
        sc6(nr::CLOSE, p[0] as usize, 0, 0, 0, 0, 0);
        let n = sc6(nr::WRITE, p[1] as usize, buf, 1 << 20, 0, 0, 0);
        _exit(if n == (1 << 20) { 0 } else { 1 });
    }
    sc6(nr::CLOSE, p[1] as usize, 0, 0, 0, 0, 0);
    let mut got = 0usize;
    loop {
        let n = sc6(nr::READ, p[0] as usize, buf, 4096, 0, 0, 0);
        if n <= 0 { break; }
        got += n as usize;
        // slow reader: yield now and then so the writer fills the ring
        if got % (64 << 10) == 0 { let ts = [0u64, 1_000_000]; sc6(nr::NANOSLEEP, ts.as_ptr() as usize, 0, 0, 0, 0, 0); }
    }
    sc6(nr::CLOSE, p[0] as usize, 0, 0, 0, 0, 0);
    let mut st = 0i32;
    waitpid(pid, &mut st, 0);
    puts(b"pipebw: full_write got="); putn(got as u64); puts(b" status="); putn(st as u64); puts(b"\n");
    got == (1 << 20) && st == 0
}

const EFAULT: isize = -14;
const PAGE: usize = 4096;
unsafe fn rd(fd: i32, b: usize, n: usize) -> isize { sc6(nr::READ, fd as usize, b, n, 0, 0, 0) }
unsafe fn wr(fd: i32, b: usize, n: usize) -> isize { sc6(nr::WRITE, fd as usize, b, n, 0, 0, 0) }
fn pat(i: usize) -> u8 { (i ^ (i >> 8)) as u8 }
/// `n` bytes from `fd` in as many reads as it takes, each to a page never touched before: are they pat(from..)?
unsafe fn drain(fd: i32, from: usize, n: usize) -> bool {
    let mut got = 0;
    while got < n {
        let b = map(PAGE, PROT_RW);
        let r = rd(fd, b, (n - got).min(PAGE));
        if r <= 0 { return false; }
        for k in 0..r as usize { if *((b + k) as *const u8) != pat(from + got + k) { return false; } }
        sc6(nr::MUNMAP, b, PAGE, 0, 0, 0, 0);
        got += r as usize;
    }
    true
}

/// Buffers that are not all there. A page that only has to be brought in costs time and nothing else; one that cannot be
/// used ends the transfer, and a read leaves the bytes it could not deliver in the pipe.
/// (Linux answers EFAULT where the good part of the buffer is moved here, so the two cases with a hole fail there; vfstest
/// partial_fault_pipe has the same rule.)
unsafe fn absent_buffers() -> bool {
    let mut p = [0i32; 2];
    if sc6(nr::PIPE2, p.as_mut_ptr() as usize, 0o4000, 0, 0, 0, 0) < 0 { return false; } // O_NONBLOCK
    let mut all = true;
    let mut check = |name: &[u8], ok: bool| {
        puts(b"pipebw: "); puts(name); puts(if ok { b" PASS\n" } else { b" FAIL\n" });
        all &= ok;
    };
    // Two pages with a pattern, then a hole.
    let src = map(3 * PAGE, PROT_RW);
    for i in 0..2 * PAGE { *((src + i) as *mut u8) = pat(i); }
    sc6(nr::MUNMAP, src + 2 * PAGE, PAGE, 0, 0, 0, 0);
    check(b"write_short_at_hole", wr(p[1], src + 2 * PAGE - 100, 200) == 100 && drain(p[0], 2 * PAGE - 100, 100));
    check(b"write_efault", wr(p[1], src + 2 * PAGE, 10) == EFAULT && rd(p[0], src, 1) == -11);
    let zero = map(4 * PAGE, PROT_RW);
    let b = map(4 * PAGE, PROT_RW);
    let mut n = 0usize;
    let w = wr(p[1], zero, 4 * PAGE);
    while n < 4 * PAGE { let r = rd(p[0], b + n, PAGE); if r <= 0 { break; } n += r as usize; }
    check(b"write_untouched", w == 4 * PAGE as isize && n == 4 * PAGE && (0..n).all(|k| *((b + k) as *const u8) == 0));
    // A read-only page and a hole behind the buffer.
    let ro = map(PAGE, PROT_R);
    let hole = map(2 * PAGE, PROT_RW);
    sc6(nr::MUNMAP, hole + PAGE, PAGE, 0, 0, 0, 0);
    let w = wr(p[1], src, 300);
    let e = rd(p[0], ro, 300);
    let s = rd(p[0], hole + PAGE - 100, 300);
    let data = s == 100 && (0..100).all(|k| *((hole + PAGE - 100 + k) as *const u8) == pat(k));
    check(b"read_bad_buffer_keeps_bytes", w == 300 && e == EFAULT && data && drain(p[0], 100, 200));
    // `mm.failinj=1`: every copy with the ring locked meets a missing page.
    let inj = sc6(nr::OPENAT, -100isize as usize, b"/proc/sys/vm/failnth\0".as_ptr() as usize, 1, 0, 0, 0);
    if inj >= 0 {
        let inj = inj as i32;
        let arm = b"1+ uaccess";
        wr(inj, arm.as_ptr() as usize, arm.len());
        let w1 = wr(p[1], src, PAGE);
        let w2 = wr(p[1], src + PAGE, PAGE);
        let d = drain(p[0], 0, 2 * PAGE);
        let e = wr(p[1], src + 2 * PAGE, 10);
        // More than PIPE_BUF: some of it, and what is counted has arrived.
        let w3 = wr(p[1], src, 2 * PAGE);
        let d3 = w3 > 0 && drain(p[0], 0, w3 as usize) && rd(p[0], b, 1) == -11;
        // No room for all of a small write: none of it goes in.
        let mut fill = 0;
        while wr(p[1], src, PAGE) == PAGE as isize { fill += 1; }
        let one = rd(p[0], b, 100) == 100;
        let full = wr(p[1], src, PAGE);
        let mut left = 0;
        loop { let r = rd(p[0], b, PAGE); if r <= 0 { break; } left += r as usize; }
        wr(inj, b"0".as_ptr() as usize, 1);
        sc6(nr::CLOSE, inj as usize, 0, 0, 0, 0, 0);
        check(b"injected_write_read", w1 == PAGE as isize && w2 == PAGE as isize && d && e == EFAULT);
        check(b"injected_large_write", d3);
        check(b"injected_write_atomic", one && full == -11 && left == fill * PAGE - 100);
    } else { puts(b"pipebw: injected SKIPPED (no mm.failinj=1)\n"); }
    sc6(nr::CLOSE, p[0] as usize, 0, 0, 0, 0, 0);
    sc6(nr::CLOSE, p[1] as usize, 0, 0, 0, 0, 0);
    all
}

/// Four writers send whole pages of their own letter, from memory that is absent each time; every page read by the one
/// reader (reads deliver up to 4096 bytes, and nobody writes less) must be of one letter.
unsafe fn atomic_writers() -> bool {
    const EACH: usize = 500;
    let mut p = [0i32; 2];
    if sc6(nr::PIPE2, p.as_mut_ptr() as usize, 0, 0, 0, 0, 0) < 0 { return false; }
    let mut kids = [0i32; 4];
    for (k, kid) in kids.iter_mut().enumerate() {
        *kid = fork();
        if *kid == 0 {
            let b = map(2 * PAGE, PROT_RW);
            core::ptr::write_bytes((b + 100) as *mut u8, b'a' + k as u8, PAGE);
            for _ in 0..EACH {
                // Copy on write again, so that the source changes its pages under way.
                let c = fork();
                if c == 0 { _exit(if wr(p[1], b + 100, PAGE) == PAGE as isize { 0 } else { 1 }); }
                let mut st = 0i32;
                waitpid(c, &mut st, 0);
                if st != 0 { _exit(1); }
            }
            _exit(0);
        }
    }
    sc6(nr::CLOSE, p[1] as usize, 0, 0, 0, 0, 0);
    let (mut seen, mut whole) = ([0usize; 4], true);
    loop {
        let b = map(PAGE, PROT_RW);
        let n = rd(p[0], b, PAGE);
        if n <= 0 { break; }
        let c = *(b as *const u8);
        whole &= n == PAGE as isize && (0..PAGE).all(|k| *((b + k) as *const u8) == c);
        if (b'a'..b'e').contains(&c) { seen[(c - b'a') as usize] += 1; }
        sc6(nr::MUNMAP, b, PAGE, 0, 0, 0, 0);
    }
    sc6(nr::CLOSE, p[0] as usize, 0, 0, 0, 0, 0);
    let mut ok = whole && seen == [EACH; 4];
    for k in kids { let mut st = 0i32; waitpid(k, &mut st, 0); ok &= st == 0; }
    puts(if ok { b"pipebw: atomic_writers PASS\n" } else { b"pipebw: atomic_writers FAIL\n" });
    ok
}

/// `pairs` pipes at the same time, each with its writer and reader; MB/s of all together. One lock for all pipes
/// showed as no gain from more pairs.
unsafe fn parallel(pairs: usize) -> u64 {
    const EACH: usize = 256 << 20;
    let t0 = now_ns();
    let mut kids = [0i32; 16];
    let pairs = pairs.min(8);
    for k in 0..pairs {
        let mut p = [0i32; 2];
        if sc6(nr::PIPE2, p.as_mut_ptr() as usize, 0, 0, 0, 0, 0) < 0 { return 0; }
        for w in 0..2 {
            kids[2 * k + w] = fork();
            if kids[2 * k + w] == 0 {
                sc6(nr::CLOSE, p[1 - w] as usize, 0, 0, 0, 0, 0);
                let b = map(PAGE, PROT_RW);
                let mut n = 0;
                while n < EACH {
                    let r = if w == 1 { wr(p[1], b, PAGE) } else { rd(p[0], b, PAGE) };
                    if r <= 0 { break; }
                    n += r as usize;
                }
                _exit((n != EACH) as i32);
            }
        }
        sc6(nr::CLOSE, p[0] as usize, 0, 0, 0, 0, 0);
        sc6(nr::CLOSE, p[1] as usize, 0, 0, 0, 0, 0);
    }
    let mut ok = true;
    for k in 0..2 * pairs { let mut st = 0i32; waitpid(kids[k], &mut st, 0); ok &= st == 0; }
    if ok { (pairs * EACH) as u64 * 1000 / (now_ns() - t0) } else { 0 }
}

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, _argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    // `pipebw par`: the rates of 1, 2, 4 and 8 pipes at once, nothing else (a measurement, no verdict).
    if argc > 1 {
        for n in [1usize, 2, 4, 8] { puts(b"pipebw: pairs="); putn(n as u64); puts(b" MB/s="); putn(parallel(n)); puts(b"\n"); }
        return 0;
    }
    let absent = absent_buffers();
    let atomic = atomic_writers();
    // ~500 separate VMAs (alternating protections defeat merging), touched.
    for i in 0..500 {
        let a = map(8192, if i & 1 == 0 { PROT_RW } else { PROT_R });
        if i & 1 == 0 && (a as isize) > 0 { *(a as *mut u8) = 1; }
    }
    let buf = map(1 << 20, PROT_RW);
    // The regression this guards (whole-buffer prefault) is a >10x crawl on every
    // 1 MiB read, so it shows in every attempt; a descheduled vCPU on a loaded
    // host can skew a single 4k/1m pair (queue run 2026-12-07: 2.7 s, one
    // failure on aarch64 TCG), so take the best of up to 3 pairs.
    let (mut r4k, mut r1m) = (0, 0);
    for _ in 0..3 {
        r4k = run(4096, buf);
        r1m = run(1 << 20, buf);
        puts(b"pipebw: 4k="); putn(r4k); puts(b" 1m="); putn(r1m); puts(b" MB/s\n");
        if r4k != 0 && r1m != 0 && r1m * 2 >= r4k { break; }
    }
    let fw = full_write(buf);
    puts(if fw { b"pipebw: full_write PASS\n" } else { b"pipebw: full_write FAIL\n" });
    let ok = absent && atomic && fw && r4k != 0 && r1m != 0 && r1m * 2 >= r4k;
    puts(if ok { b"pipebw: PASS\n" } else { b"pipebw: FAIL\n" });
    if ok { 0 } else { 1 }
}


#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    unsafe { exit(134); }
}
