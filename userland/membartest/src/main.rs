//! membartest — membarrier(2): the query tells exactly what works, the
//! registration rules, and that the call is a barrier on the other CPUs.
//!
//!   membartest               all cases
//!   membartest rate [secs]   calls per second alone and with a busy thread per CPU
//!
//! The barrier case is the store-buffer test: one thread stores x and loads y
//! with nothing but a compiler barrier between, the other stores y, calls
//! membarrier and loads x. Both loads returning 0 is what the barrier rules
//! out. The same rounds without the call are the control; where the hardware
//! never shows the reordering (one CPU, emulation) the case says so.
//!
//! Each case prints "<name>: PASS" or "<name>: FAIL ..."; the exit status is
//! the number of failures.

#![no_std]
#![no_main]
#![feature(c_variadic)]

#[path = "../../muslrt/rt.rs"]
mod rt;
use core::ffi::c_void;
use core::sync::atomic::{compiler_fence, AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use rt::raw_syscall;

extern "C" {
    fn printf(f: *const u8, ...) -> i32;
    fn exit(status: i32) -> !;
    fn _exit(status: i32) -> !;
    fn fork() -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn execv(path: *const u8, argv: *const *const u8) -> i32;
    fn strcmp(a: *const u8, b: *const u8) -> i32;
    fn atoi(s: *const u8) -> i32;
    fn sysconf(name: i32) -> i64;
    fn clock_gettime(clk: i32, ts: *mut [i64; 2]) -> i32;
    fn pthread_create(t: *mut usize, attr: *const c_void, f: extern "C" fn(*mut c_void) -> *mut c_void, arg: *mut c_void) -> i32;
    fn pthread_join(t: usize, ret: *mut *mut c_void) -> i32;
}

#[cfg(target_arch = "x86_64")]
const MEMBARRIER: i64 = 324;
#[cfg(target_arch = "aarch64")]
const MEMBARRIER: i64 = 283;

const QUERY: i64 = 0;
const GLOBAL: i64 = 1;
const GLOBAL_EXPEDITED: i64 = 2;
const PRIVATE: i64 = 8;
const REG_PRIVATE: i64 = 16;
const SYNC_CORE: i64 = 32;
const REG_SYNC_CORE: i64 = 64;
const GET_REGISTRATIONS: i64 = 512;

const EPERM: i64 = -1;
const EINVAL: i64 = -22;

static mut FAILED: i32 = 0;

unsafe fn mb(cmd: i64, flags: i64) -> i64 { raw_syscall(MEMBARRIER, [cmd, flags, 0, 0, 0, 0]) }

unsafe fn check(name: &[u8], got: i64, want: i64) {
    if got == want {
        printf(b"%s: PASS\n\0".as_ptr(), name.as_ptr());
    } else {
        FAILED += 1;
        printf(b"%s: FAIL (got %ld, want %ld)\n\0".as_ptr(), name.as_ptr(), got, want);
    }
}

unsafe fn now_ms() -> i64 {
    let mut t = [0i64; 2];
    clock_gettime(1, &mut t);
    t[0] * 1000 + t[1] / 1_000_000
}

/// The exit status of a child that runs `f`.
unsafe fn in_child(f: unsafe fn() -> i32) -> i64 {
    let p = fork();
    if p == 0 { _exit(f()); }
    let mut st = 0;
    if p < 0 || waitpid(p, &mut st, 0) != p { return -1; }
    if st & 0x7f != 0 { 1000 + (st & 0x7f) as i64 } else { (st >> 8 & 0xff) as i64 }
}

unsafe fn child_has_registration() -> i32 { (mb(GET_REGISTRATIONS, 0) & REG_PRIVATE == 0) as i32 }

unsafe fn child_execs() -> i32 {
    let argv = [b"membartest\0".as_ptr(), b"--exec-check\0".as_ptr(), core::ptr::null()];
    execv(b"/proc/self/exe\0".as_ptr(), argv.as_ptr());
    99
}

unsafe fn rules() {
    let q = mb(QUERY, 0);
    let arch = if cfg!(target_arch = "aarch64") { SYNC_CORE | REG_SYNC_CORE } else { 0 };
    check(b"query\0", q, 0x21f | arch);
    check(b"query_flags\0", mb(QUERY, 1), EINVAL);
    check(b"unknown_command\0", mb(1 << 20, 0), EINVAL);
    check(b"two_commands\0", mb(GLOBAL | PRIVATE, 0), EINVAL);
    check(b"rseq_not_offered\0", mb(128, 0), EINVAL);
    check(b"registrations_none\0", mb(GET_REGISTRATIONS, 0), 0);
    check(b"private_unregistered\0", mb(PRIVATE, 0), EPERM);
    check(b"global\0", mb(GLOBAL, 0), 0);
    check(b"global_expedited\0", mb(GLOBAL_EXPEDITED, 0), 0);
    check(b"register\0", mb(REG_PRIVATE, 0), 0);
    check(b"register_again\0", mb(REG_PRIVATE, 0), 0);
    check(b"registrations\0", mb(GET_REGISTRATIONS, 0), REG_PRIVATE);
    check(b"private\0", mb(PRIVATE, 0), 0);
    check(b"private_flags\0", mb(PRIVATE, 1), EINVAL);
    if arch != 0 {
        check(b"sync_core_unregistered\0", mb(SYNC_CORE, 0), EPERM);
        check(b"sync_core_register\0", mb(REG_SYNC_CORE, 0), 0);
        check(b"sync_core\0", mb(SYNC_CORE, 0), 0);
    } else {
        check(b"sync_core_not_offered\0", mb(SYNC_CORE, 0), EINVAL);
    }
    check(b"fork_keeps_registration\0", in_child(child_has_registration), 0);
    check(b"exec_clears_registration\0", in_child(child_execs), 0);
}

// ── Store buffer ──────────────────────────────────────────────────────────────

#[repr(align(128))]
struct Line(AtomicU32);
static X: Line = Line(AtomicU32::new(0));
static Y: Line = Line(AtomicU32::new(0));
/// Round the partner may run, the last it finished, and what it loaded.
static GO: Line = Line(AtomicU32::new(0));
static ENDED: Line = Line(AtomicU32::new(0));
static LOADED: Line = Line(AtomicU32::new(0));
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn partner(_: *mut c_void) -> *mut c_void {
    let mut n = 0;
    loop {
        n += 1;
        while GO.0.load(Acquire) != n {
            if STOP.load(Relaxed) { return core::ptr::null_mut(); }
            core::hint::spin_loop();
        }
        X.0.store(1, Relaxed);
        compiler_fence(SeqCst);
        let r = Y.0.load(Relaxed);
        LOADED.0.store(r, Relaxed);
        ENDED.0.store(n, Release);
    }
}

/// Rounds for `ms` milliseconds: (rounds, rounds in which both loads were 0, failed calls).
unsafe fn store_buffer(barrier: bool, ms: i64) -> (u32, u32, u32) {
    GO.0.store(0, Relaxed);
    ENDED.0.store(0, Relaxed);
    STOP.store(false, SeqCst);
    let mut t = 0;
    if pthread_create(&mut t, core::ptr::null(), partner, core::ptr::null_mut()) != 0 { return (0, 0, 1); }
    let (mut n, mut both, mut bad) = (0u32, 0, 0);
    let end = now_ms() + ms;
    while n & 63 != 0 || now_ms() < end {
        n += 1;
        X.0.store(0, Relaxed);
        Y.0.store(0, Relaxed);
        GO.0.store(n, Release);
        // Meet the partner at a different point of its two accesses each time.
        for _ in 0..n & 31 { core::hint::spin_loop(); }
        Y.0.store(1, Relaxed);
        compiler_fence(SeqCst);
        if barrier && mb(PRIVATE, 0) != 0 { bad += 1; }
        let r = X.0.load(Relaxed);
        while ENDED.0.load(Acquire) != n { core::hint::spin_loop(); }
        if r == 0 && LOADED.0.load(Relaxed) == 0 { both += 1; }
    }
    STOP.store(true, SeqCst);
    pthread_join(t, core::ptr::null_mut());
    (n, both, bad)
}

unsafe fn barrier_works() {
    if sysconf(84) < 2 { printf(b"store_buffer: SKIP (one CPU)\n\0".as_ptr()); return; }
    let (n0, both0, _) = store_buffer(false, 2000);
    let (n, both, bad) = store_buffer(true, 4000);
    printf(b"store_buffer: without the call %u of %u rounds reordered, with it %u of %u\n\0".as_ptr(), both0, n0, both, n);
    if both0 == 0 { printf(b"store_buffer: the control never reordered here, so a pass proves little\n\0".as_ptr()); }
    check(b"store_buffer_calls\0", bad as i64, 0);
    check(b"store_buffer\0", both as i64, 0);
}

// ── Several callers at once ───────────────────────────────────────────────────

static CALLS: AtomicU64 = AtomicU64::new(0);
static ERRORS: AtomicU64 = AtomicU64::new(0);

extern "C" fn caller(_: *mut c_void) -> *mut c_void {
    while !STOP.load(Relaxed) {
        if unsafe { mb(PRIVATE, 0) } != 0 { ERRORS.fetch_add(1, Relaxed); }
        CALLS.fetch_add(1, Relaxed);
    }
    core::ptr::null_mut()
}

extern "C" fn busy(_: *mut c_void) -> *mut c_void {
    while !STOP.load(Relaxed) { core::hint::spin_loop(); }
    core::ptr::null_mut()
}

/// `callers` threads that call and `others` that spin, for `ms`: calls made.
unsafe fn crowd(callers: usize, others: usize, ms: i64) -> u64 {
    let mut t = [0usize; 64];
    let total = (callers + others).min(t.len());
    STOP.store(false, SeqCst);
    CALLS.store(0, SeqCst);
    let mut started = 0;
    for i in 0..total {
        let f = if i < callers { caller } else { busy };
        if pthread_create(&mut t[started], core::ptr::null(), f, core::ptr::null_mut()) == 0 { started += 1; }
    }
    let end = now_ms() + ms;
    while now_ms() < end { let ts = [0i64, 10_000_000]; nanosleep(&ts, core::ptr::null_mut()); }
    STOP.store(true, SeqCst);
    for i in 0..started { pthread_join(t[i], core::ptr::null_mut()); }
    CALLS.load(SeqCst)
}

extern "C" { fn nanosleep(t: *const [i64; 2], rem: *mut [i64; 2]) -> i32; }

unsafe fn many_callers() {
    ERRORS.store(0, SeqCst);
    let n = crowd(8, 0, 1000);
    printf(b"many_callers: %lu calls from 8 threads in 1 s\n\0".as_ptr(), n);
    check(b"many_callers_ran\0", (n >= 8) as i64, 1);
    check(b"many_callers_errors\0", ERRORS.load(SeqCst) as i64, 0);
}

unsafe fn rate(secs: i64) {
    check(b"register\0", mb(REG_PRIVATE, 0), 0);
    let cpus = sysconf(84).clamp(1, 63) as usize;
    for others in [0, 1, cpus - 1] {
        let n = crowd(1, others, secs * 1000);
        printf(b"rate: %lu calls/s with %lu busy threads\n\0".as_ptr(), n / secs as u64, others as u64);
    }
}

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    if argc > 1 && strcmp(*argv.add(1), b"--exec-check\0".as_ptr()) == 0 {
        return (mb(GET_REGISTRATIONS, 0) != 0) as i32;
    }
    if argc > 1 && strcmp(*argv.add(1), b"rate\0".as_ptr()) == 0 {
        rate(if argc > 2 { atoi(*argv.add(2)).max(1) as i64 } else { 3 });
        return FAILED;
    }
    rules();
    barrier_works();
    many_callers();
    let n = FAILED;
    printf(b"membartest: %d failed\n\0".as_ptr(), n);
    n
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    unsafe { exit(134) }
}
