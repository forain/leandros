//! pthreadtest — standalone regression coverage for former work-tracker Phase 4 (Thread Management):
//! pthread_create/join, mutex contention, condvar wait/signal, thread-specific data
//! (TSD) destructors, and cleanup stack execution.
//!
//! Initializes via musl crt1 -> main to set up TLS (tcb / %fs_base / tpidr_el0) properly.
//!
//! Each check prints "<name>: PASS" or "<name>: FAIL" to stdout (serial
//! console); `pthread_main` returns the number of failures as the exit code.

#![no_std]
#![no_main]
#![feature(c_variadic)]
#![allow(non_camel_case_types)]

#[path = "../../muslrt/rt.rs"]
mod rt;
#[allow(unused_imports)]
use rt::syscall;

use core::ffi::c_void;

mod churn;
mod killwait;
mod unwind;

pub type pthread_t = *mut c_void;
pub type pthread_key_t = u32; // musl: unsigned int

/// musl 64-bit pthread_mutex_t is 40 bytes; over-sized and 8-aligned here.
#[repr(C, align(8))]
pub struct pthread_mutex_t([u64; 8]);

/// musl 64-bit pthread_cond_t is 48 bytes; over-sized and 8-aligned here.
#[repr(C, align(8))]
pub struct pthread_cond_t([u64; 8]);

/// musl `struct __ptcb { void (*__f)(void *); void *__x; struct __ptcb *__next; }`.
#[repr(C)]
pub struct CleanupLinkedListEntry {
    routine: extern "C" fn(*mut c_void),
    arg: *mut c_void,
    prev: *const c_void,
}

extern "C" {

    pub fn puts(s: *const u8) -> i32;
    pub fn write(fd: i32, buf: *const u8, count: usize) -> isize;
    pub fn exit(status: i32) -> !;
    pub fn usleep(usec: u32) -> i32;
    pub fn open(path: *const u8, flags: i32, ...) -> i32;
    pub fn read(fd: i32, buf: *mut u8, count: usize) -> isize;
    pub fn close(fd: i32) -> i32;
    pub fn fork() -> i32;
    pub fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;

    pub fn pthread_create(
        thread: *mut pthread_t,
        attr: *const c_void,
        start_routine: extern "C" fn(*mut c_void) -> *mut c_void,
        arg: *mut c_void,
    ) -> i32;

    pub fn pthread_join(thread: pthread_t, retval: *mut *mut c_void) -> i32;
    pub fn pthread_detach(thread: pthread_t) -> i32;
    pub fn pthread_cancel(thread: pthread_t) -> i32;

    pub fn pthread_mutex_init(mutex: *mut pthread_mutex_t, attr: *const c_void) -> i32;
    pub fn pthread_mutex_lock(mutex: *mut pthread_mutex_t) -> i32;
    pub fn pthread_mutex_unlock(mutex: *mut pthread_mutex_t) -> i32;
    pub fn pthread_mutex_destroy(mutex: *mut pthread_mutex_t) -> i32;

    pub fn pthread_cond_init(cond: *mut pthread_cond_t, attr: *const c_void) -> i32;
    pub fn pthread_cond_wait(cond: *mut pthread_cond_t, mutex: *mut pthread_mutex_t) -> i32;
    pub fn pthread_cond_signal(cond: *mut pthread_cond_t) -> i32;
    pub fn pthread_cond_destroy(cond: *mut pthread_cond_t) -> i32;

    pub fn pthread_key_create(
        key: *mut pthread_key_t,
        destructor: Option<unsafe extern "C" fn(*mut c_void)>,
    ) -> i32;
    pub fn pthread_setspecific(key: pthread_key_t, value: *const c_void) -> i32;
    pub fn pthread_getspecific(key: pthread_key_t) -> *mut c_void;

    pub fn _pthread_cleanup_push(
        cb: *mut CleanupLinkedListEntry,
        f: extern "C" fn(*mut c_void),
        x: *mut c_void,
    );
    pub fn _pthread_cleanup_pop(cb: *mut CleanupLinkedListEntry, execute: i32);
    pub fn pthread_exit(retval: *mut c_void) -> !;
    pub fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut c_void;
}

macro_rules! pthread_cleanup_push {
    ($entry:ident, $routine:expr, $arg:expr) => {
        let mut $entry = CleanupLinkedListEntry {
            routine: $routine,
            arg: $arg,
            prev: core::ptr::null(),
        };
        _pthread_cleanup_push(core::ptr::from_mut(&mut $entry), $routine, $arg);
    };
}

macro_rules! pthread_cleanup_pop {
    ($entry:ident, $execute:expr) => {
        _pthread_cleanup_pop(core::ptr::from_mut(&mut $entry), $execute);
    };
}

// ── Assembly Entry point ─────────────────────────────────────────────────────



#[no_mangle]
pub unsafe extern "C" fn main(argc_c: i32, argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    let argc = argc_c as isize;
    // Mode `pthreadtest exitkill`: regression coverage for "plain libc exit()
    // must kill sibling threads". A sibling parks in a long sleep; the main
    // thread calls libc exit(3). Correct (exit_group) semantics tear the whole
    // process down with status 3 before the sibling wakes, so its forbidden
    // marker never prints. If exit() only reaped the calling thread, the
    // sibling would wake and print SIBLING_ALIVE_AFTER_EXIT, and the process
    // would exit 0 (the sibling's own return) instead of 3.
    if argc >= 2 && arg_eq(argv, 1, b"exitkill") {
        run_exit_kills_siblings();
        // Reached only if exit(3) failed to terminate the process.
        let msg = b"EXITKILL: FAIL (exit returned)\n";
        write(1, msg.as_ptr(), msg.len());
        return 1;
    }

    // Modes for memtest's address-space teardown checks (lane memexact):
    //   `pthreadtest asfree_mt <readyfd>`: three sibling threads park, the
    //     leader writes one byte to `readyfd` and parks (memtest kills it);
    //   `pthreadtest asfree_leader <readyfd> <gofd>`: one worker blocks on
    //     `gofd`; the leader writes a byte to `readyfd` and pthread_exit()s
    //     FIRST; the worker, the last thread, exits once `gofd` delivers.
    if argc >= 3 && arg_eq(argv, 1, b"asfree_mt") {
        let rfd = arg_num(argv, 2);
        let mut t: pthread_t = core::ptr::null_mut();
        for _ in 0..3 {
            pthread_create(&mut t, core::ptr::null(), asfree_parker, core::ptr::null_mut());
        }
        usleep(50_000);
        write(rfd, b"r".as_ptr(), 1);
        loop { usleep(1_000_000); }
    }
    if argc >= 4 && arg_eq(argv, 1, b"asfree_leader") {
        let rfd = arg_num(argv, 2);
        let mut t: pthread_t = core::ptr::null_mut();
        ASFREE_GOFD = arg_num(argv, 3);
        if pthread_create(&mut t, core::ptr::null(), asfree_waiter, core::ptr::null_mut()) != 0 {
            return 1;
        }
        write(rfd, b"r".as_ptr(), 1);
        pthread_exit(core::ptr::null_mut());
    }

    // Lane lateleader: `pthreadtest late_leader <readyfd> <gofd> <nworkers> [x]`
    //   touches 8 MiB, starts `nworkers` threads that each block on one byte of
    //   `gofd` and return, writes a byte to `readyfd`, then pthread_exit()s the
    //   leader: at once, or with an extra `x` argument after taking one byte of
    //   `gofd` itself (so the leader leaves together with the workers).
    //   `pthreadtest late_leader_churn <rounds>`: knob-less barrier-exit churn.
    if argc >= 5 && arg_eq(argv, 1, b"late_leader") {
        let rfd = arg_num(argv, 2);
        ASFREE_GOFD = arg_num(argv, 3);
        let nw = arg_num(argv, 4);
        let lead_waits = argc >= 6;
        let big = core::ptr::addr_of_mut!(LL_BIG) as *mut u8;
        let mut pg = 0usize;
        while pg < LL_BIG_LEN { core::ptr::write_volatile(big.add(pg), 1); pg += 4096; }
        let mut t: pthread_t = core::ptr::null_mut();
        for _ in 0..nw {
            if pthread_create(&mut t, core::ptr::null(), ll_waiter, core::ptr::null_mut()) != 0 { return 1; }
        }
        write(rfd, b"r".as_ptr(), 1);
        if lead_waits {
            let mut b = [0u8; 1];
            read(ASFREE_GOFD, b.as_mut_ptr(), 1);
        }
        pthread_exit(core::ptr::null_mut());
    }
    if argc >= 2 && arg_eq(argv, 1, b"gkexit") {
        return if test_group_kill_exiting_sibling() { 0 } else { 1 };
    }
    if argc >= 2 && arg_eq(argv, 1, b"gkexit_effects") {
        return if test_group_kill_exiting_sibling_effects() { 0 } else { 1 };
    }
    if argc >= 2 && arg_eq(argv, 1, b"killwait") {
        return if killwait::test_killwait() { 0 } else { 1 };
    }
    // Mode `pthreadtest s3gs <core|none>`: the GS base over a suspend. Needs `nosmp pm.s3=1`.
    #[cfg(target_arch = "x86_64")]
    if argc >= 3 && arg_eq(argv, 1, b"s3gs") {
        return if test_gs_over_suspend(*argv.offset(2)) { 0 } else { 1 };
    }
    if argc >= 2 && arg_eq(argv, 1, b"killunwind") {
        return if unwind::test_killunwind() { 0 } else { 1 };
    }
    if argc >= 2 && arg_eq(argv, 1, b"killunwind_exec") { return unwind::exec_status(); }
    if argc >= 3 && arg_eq(argv, 1, b"late_leader_churn") {
        return churn_barrier_exit(arg_num(argv, 2));
    }

    // Mode `pthreadtest churn [N]`: only the thread-churn leak check.
    if argc >= 2 && arg_eq(argv, 1, b"churn") {
        let mut n = 5000u64;
        if argc >= 3 {
            let p = *argv.offset(2);
            let mut v = 0u64; let mut i = 0;
            while (*p.add(i)).is_ascii_digit() { v = v * 10 + (*p.add(i) - b'0') as u64; i += 1; }
            if v > 0 { n = v; }
        }
        return if churn::test_thread_churn_flat(n) { 0 } else { 1 };
    }

    let mut failures = 0;

    if !test_pthread_create_join() { failures += 1; }
    if !test_pthread_mutex() { failures += 1; }
    if !test_pthread_condvar() { failures += 1; }
    if !test_pthread_tsd() { failures += 1; }
    if !test_pthread_cleanup() { failures += 1; }
    if !test_thread_getpid_is_process() { failures += 1; }
    if !test_getrandom_distinct() { failures += 1; }
    if !test_getrandom_quality() { failures += 1; }
    if !test_futex_pi_basic() { failures += 1; }
    if !test_futex_pi_contended() { failures += 1; }
    if !test_futex_pi_timeout() { failures += 1; }
    if !test_group_kill_exiting_sibling() { failures += 1; }
    if !test_group_kill_exiting_sibling_effects() { failures += 1; }
    #[cfg(target_arch = "x86_64")]
    if !test_arch_gs_base() { failures += 1; }
    #[cfg(target_arch = "x86_64")]
    if !test_wrfsbase_fork() { failures += 1; }
    #[cfg(target_arch = "x86_64")]
    if !test_wrgsbase_kept() { failures += 1; }
    #[cfg(target_arch = "x86_64")]
    if !test_arch_prctl_get_pointer() { failures += 1; }
    #[cfg(target_arch = "x86_64")]
    if !test_exec_fs_base_zero() { failures += 1; }
    #[cfg(target_arch = "x86_64")]
    if !test_bad_return_address() { failures += 1; }
    #[cfg(target_arch = "x86_64")]
    if !test_user_wrgsbase() { failures += 1; }

    puts(b"--- pthreadtest done ---\n\0".as_ptr());
    failures
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    unsafe { exit(134); }
}

// ── 1. Create and Join ───────────────────────────────────────────────────────

extern "C" fn create_join_shim(arg: *mut c_void) -> *mut c_void {
    arg
}

unsafe fn test_pthread_create_join() -> bool {
    let name = b"pthread_create_join\0";
    let mut thread: pthread_t = core::ptr::null_mut();
    let magic = 0x12345678 as *mut c_void;

    let r = pthread_create(&mut thread, core::ptr::null(), create_join_shim, magic);
    if r != 0 { return report(name, false); }

    let mut retval: *mut c_void = core::ptr::null_mut();
    let r2 = pthread_join(thread, &mut retval);
    if r2 != 0 { return report(name, false); }

    report(name, retval == magic)
}

// ── 1b. getpid() from a thread names the process ────────────────────────────
//
// getpid(2)/getppid(2) are per-process: every thread of a process gets the
// same answers, and only gettid(2) differs. The kernel used to return the
// calling thread's id from getpid, which made Firefox's IPC layer abort
// (`MOZ_RELEASE_ASSERT(mMyProcInfo == ... EndpointProcInfo::Current())`).

#[cfg(target_arch = "x86_64")]
mod ids { pub const EXIT: i64 = 60; pub const GETPID: i64 = 39; pub const GETPPID: i64 = 110; pub const GETTID: i64 = 186; }
#[cfg(target_arch = "aarch64")]
mod ids { pub const EXIT: i64 = 93; pub const GETPID: i64 = 172; pub const GETPPID: i64 = 173; pub const GETTID: i64 = 178; }

static mut THREAD_IDS: [i64; 3] = [0; 3];

extern "C" fn ids_worker(_arg: *mut c_void) -> *mut c_void {
    unsafe {
        THREAD_IDS = [syscall(ids::GETPID), syscall(ids::GETPPID), syscall(ids::GETTID)];
    }
    core::ptr::null_mut()
}

unsafe fn test_thread_getpid_is_process() -> bool {
    let name = b"thread_getpid_is_process\0";
    let (pid, ppid, tid) = (syscall(ids::GETPID), syscall(ids::GETPPID), syscall(ids::GETTID));
    let mut thread: pthread_t = core::ptr::null_mut();
    if pthread_create(&mut thread, core::ptr::null(), ids_worker, core::ptr::null_mut()) != 0 {
        return report(name, false);
    }
    let mut rv: *mut c_void = core::ptr::null_mut();
    if pthread_join(thread, &mut rv) != 0 { return report(name, false); }
    let [tpid, tppid, ttid] = THREAD_IDS;
    report(name, pid == tid && tpid == pid && tppid == ppid && ttid != tid && ttid > 0)
}

// ── 1d. arch_prctl(ARCH_SET_GS) is a per-thread register that survives ──────
//
// wasm2c's "segue" sandboxes (Firefox's RLBox libraries on x86-64) keep their
// memory base in GS: they set it with arch_prctl(ARCH_SET_GS) and read memory
// through %gs. The kernel answered EINVAL and zeroed GS.base on every return
// to user mode, so Firefox aborted at startup. Check: the value reads back,
// %gs-relative loads see it across sleeps (context switches), a second thread
// keeps its own, and a forked child inherits it.

#[cfg(target_arch = "x86_64")]
unsafe fn gs_read_u64() -> u64 {
    let v: u64;
    core::arch::asm!("mov {}, qword ptr gs:[0]", out(reg) v, options(nostack, readonly));
    v
}

#[cfg(target_arch = "x86_64")]
static mut GS_CELL_MAIN: u64 = 0x1111_2222_3333_4444;
#[cfg(target_arch = "x86_64")]
static mut GS_CELL_WORKER: u64 = 0x5555_6666_7777_8888;
#[cfg(target_arch = "x86_64")]
static mut GS_WORKER_SAW: [u64; 2] = [0; 2];

#[cfg(target_arch = "x86_64")]
const ARCH_SET_GS: i64 = 0x1001;
#[cfg(target_arch = "x86_64")]
const ARCH_GET_GS: i64 = 0x1004;
#[cfg(target_arch = "x86_64")]
const SYS_ARCH_PRCTL: i64 = 158;

#[cfg(target_arch = "x86_64")]
extern "C" fn gs_worker(_arg: *mut c_void) -> *mut c_void {
    unsafe {
        let r = syscall(SYS_ARCH_PRCTL, ARCH_SET_GS, core::ptr::addr_of!(GS_CELL_WORKER) as u64);
        usleep(20_000);
        GS_WORKER_SAW = [r as u64, gs_read_u64()];
    }
    core::ptr::null_mut()
}

// ── 1e. A GS base loaded with `wrgsbase` survives the kernel ────────────────
//
// CR4.FSGSBASE lets user code load GS.base without a system call. Every kernel
// exit used to put back the last ARCH_SET_GS value. Check: the base holds over
// a system call, timer ticks and sleeps, ARCH_GET_GS reports it, a second
// thread keeps its own, a forked child inherits it, ARCH_SET_GS still wins.

#[cfg(target_arch = "x86_64")]
unsafe fn wrgsbase(v: u64) { core::arch::asm!("wrgsbase {}", in(reg) v, options(nostack)); }

#[cfg(target_arch = "x86_64")]
extern "C" fn wrgs_worker(_arg: *mut c_void) -> *mut c_void {
    unsafe {
        wrgsbase(core::ptr::addr_of!(GS_CELL_WORKER) as u64);
        for _ in 0..5 { usleep(3_000); }
        GS_WORKER_SAW = [0, gs_read_u64()];
    }
    core::ptr::null_mut()
}

#[cfg(target_arch = "x86_64")]
unsafe fn test_user_wrgsbase() -> bool {
    let name = b"user_wrgsbase\0";
    if core::arch::x86_64::__cpuid(0).eax < 7 || core::arch::x86_64::__cpuid_count(7, 0).ebx & 1 == 0 {
        let msg = b"[user_wrgsbase] CPU without FSGSBASE, skipped\n";
        write(1, msg.as_ptr(), msg.len());
        return report(name, true);
    }
    let cell = core::ptr::addr_of!(GS_CELL_MAIN) as u64;
    // Known to the kernel: 0. Everything below must come from the register.
    syscall(SYS_ARCH_PRCTL, ARCH_SET_GS, 0u64);
    wrgsbase(cell);
    syscall(39);  // getpid
    syscall(110); // getppid
    let mut bad: u32 = 0;
    // Compare the base itself first: a lost one (0) would fault on the load.
    let base = || { let v: u64; core::arch::asm!("rdgsbase {}", out(reg) v, options(nomem, nostack)); v };
    if base() != cell { bad |= 1; }
    let mut got: u64 = 0;
    if syscall(SYS_ARCH_PRCTL, ARCH_GET_GS, &mut got as *mut u64) != 0 || got != cell { bad |= 2; }
    // Timer ticks: about 50 ms and more in user mode.
    for i in 0..50_000_000u64 { core::hint::black_box(i); }
    if base() != cell { bad |= 4; }
    let mut thread: pthread_t = core::ptr::null_mut();
    GS_WORKER_SAW = [1, 0];
    if pthread_create(&mut thread, core::ptr::null(), wrgs_worker, core::ptr::null_mut()) != 0 {
        return report(name, false);
    }
    for _ in 0..10 {
        usleep(2_000);
        if base() != cell { bad |= 8; }
    }
    let mut rv: *mut c_void = core::ptr::null_mut();
    pthread_join(thread, &mut rv);
    if GS_WORKER_SAW != [0, GS_CELL_WORKER] { bad |= 16; }
    let child = fork();
    if child == 0 {
        usleep(3_000);
        exit(if base() == cell { 0 } else { 1 });
    }
    let mut st: i32 = -1;
    waitpid(child, &mut st, 0);
    if st != 0 { bad |= 32; }
    syscall(SYS_ARCH_PRCTL, ARCH_SET_GS, 0u64);
    if base() != 0 { bad |= 64; }
    if bad != 0 {
        let mut msg = *b"[user_wrgsbase] failed checks (bit mask): 000\n";
        msg[42] += (bad / 100) as u8; msg[43] += (bad / 10 % 10) as u8; msg[44] += (bad % 10) as u8;
        write(1, msg.as_ptr(), msg.len());
    }
    report(name, bad == 0)
}

/// The thread that asks for the suspend has a GS base of its own, loaded with ARCH_SET_GS and then with `wrgsbase`: after the
/// resume it is still there, and never a kernel address. `level` goes to /sys/power/pm_test: `core` = everything but the sleep
/// itself, `none` = a real S3 of a few seconds.
#[cfg(target_arch = "x86_64")]
unsafe fn test_gs_over_suspend(level: *const u8) -> bool {
    let name = b"gs_over_suspend\0";
    let put = |path: &[u8], v: *const u8| -> bool {
        let fd = open(path.as_ptr(), 1);
        if fd < 0 { return false; }
        let mut n = 0;
        while *v.add(n) != 0 { n += 1; }
        let ok = write(fd, v, n) == n as isize;
        close(fd);
        ok
    };
    let base = || { let v: u64; core::arch::asm!("rdgsbase {}", out(reg) v, options(nomem, nostack)); v };
    let cell = core::ptr::addr_of!(GS_CELL_MAIN) as u64;
    if !put(b"/sys/power/pm_test\0", level) { return report(name, false); }
    let has = core::arch::x86_64::__cpuid(0).eax >= 7 && core::arch::x86_64::__cpuid_count(7, 0).ebx & 1 != 0;
    for own in [false, true] {
        if own && !has { break; }
        syscall(SYS_ARCH_PRCTL, ARCH_SET_GS, if own { 0 } else { cell });
        if own { wrgsbase(cell); }
        put(b"/sys/class/rtc/rtc0/wakealarm\0", b"0\0".as_ptr());
        let slept = put(b"/sys/class/rtc/rtc0/wakealarm\0", b"+6\0".as_ptr()) && put(b"/sys/power/state\0", b"mem\0".as_ptr());
        let mut got = 0u64;
        let known = syscall(SYS_ARCH_PRCTL, ARCH_GET_GS, &mut got as *mut u64) == 0 && got == cell;
        if !slept || !known || (has && base() != cell) || gs_read_u64() != GS_CELL_MAIN {
            put(b"/sys/power/pm_test\0", b"none\0".as_ptr());
            return report(name, false);
        }
    }
    put(b"/sys/power/pm_test\0", b"none\0".as_ptr());
    report(name, true)
}

#[cfg(target_arch = "x86_64")]
unsafe fn test_arch_gs_base() -> bool {
    let name = b"arch_gs_base\0";
    let cell = core::ptr::addr_of!(GS_CELL_MAIN) as u64;
    if syscall(SYS_ARCH_PRCTL, ARCH_SET_GS, cell) != 0 { return report(name, false); }
    let mut got: u64 = 0;
    let get_ok = syscall(SYS_ARCH_PRCTL, ARCH_GET_GS, &mut got as *mut u64) == 0 && got == cell;
    let mut thread: pthread_t = core::ptr::null_mut();
    if pthread_create(&mut thread, core::ptr::null(), gs_worker, core::ptr::null_mut()) != 0 {
        return report(name, false);
    }
    let mut seen_ok = true;
    for _ in 0..10 {
        usleep(5_000);
        if gs_read_u64() != GS_CELL_MAIN { seen_ok = false; }
    }
    let mut rv: *mut c_void = core::ptr::null_mut();
    pthread_join(thread, &mut rv);
    let worker_ok = GS_WORKER_SAW == [0, GS_CELL_WORKER];
    let main_after = gs_read_u64() == GS_CELL_MAIN;
    // fork: the child inherits GS.base.
    let child = fork();
    if child == 0 {
        usleep(5_000);
        exit(if gs_read_u64() == GS_CELL_MAIN { 0 } else { 1 });
    }
    let mut st: i32 = -1;
    waitpid(child, &mut st, 0);
    let fork_ok = st == 0;
    syscall(SYS_ARCH_PRCTL, ARCH_SET_GS, 0u64);
    let ok = get_ok && seen_ok && worker_ok && main_after && fork_ok;
    if !ok {
        let msg = b"[arch_gs_base] get/seen/worker/after/fork mismatch\n";
        write(1, msg.as_ptr(), msg.len());
    }
    report(name, ok)
}

// ── 1d2. GS.base set by the wrgsbase instruction ────────────────────────────
//
// User mode may set it without a system call; the kernel put back the last arch_prctl value on its next return. Check: the
// value survives a system call, a sleep, and interrupts and time slices against a second busy process on the same CPU, which
// has a base of its own; ARCH_GET_GS and a forked child see it; a new image starts with 0.

#[cfg(target_arch = "x86_64")]
unsafe fn rdgsbase() -> u64 {
    let v: u64;
    core::arch::asm!("rdgsbase {}", out(reg) v, options(nostack, nomem));
    v
}

/// Set the base to `v` and look at it for about `ms` of this process' own running time without a system call in the loop.
#[cfg(target_arch = "x86_64")]
unsafe fn gs_spin(v: u64, ms: u64) -> bool {
    const SYS_CLOCK_GETTIME: i64 = 228;
    const CLOCK_PROCESS_CPUTIME_ID: u64 = 2;
    let cpu_ms = || {
        let mut t = [0u64; 2];
        raw2(SYS_CLOCK_GETTIME, CLOCK_PROCESS_CPUTIME_ID, t.as_mut_ptr() as u64);
        t[0] * 1000 + t[1] / 1_000_000
    };
    wrgsbase(v);
    let end = cpu_ms() + ms;
    while cpu_ms() < end {
        for _ in 0..200_000 { if rdgsbase() != v { return false; } }
    }
    true
}

#[cfg(target_arch = "x86_64")]
unsafe fn test_wrgsbase_kept() -> bool {
    const SYS_SCHED_YIELD: i64 = 24;
    const SYS_SETAFFINITY: i64 = 203;
    const SYS_GETAFFINITY: i64 = 204;
    const OLD: u64 = 0x1111_0000;
    const NEW: u64 = 0x2222_0000;
    const OTHER: u64 = 0x3333_0000;
    syscall(SYS_ARCH_PRCTL, ARCH_SET_GS, OLD);
    wrgsbase(NEW);
    raw2(SYS_SCHED_YIELD, 0, 0);
    let after_call = rdgsbase() == NEW;
    let mut out: u64 = 0;
    let get = raw2(SYS_ARCH_PRCTL, ARCH_GET_GS as u64, &mut out as *mut u64 as u64) == 0
        && core::ptr::read_volatile(&out) == NEW;
    usleep(20_000);
    let after_sleep = rdgsbase() == NEW;
    let pid = fork();
    if pid == 0 { syscall(231, if rdgsbase() == NEW { 0u64 } else { 1 }); }
    let mut st: i32 = -1;
    let child = pid > 0 && waitpid(pid, &mut st, 0) == pid && st == 0;

    // Both on one CPU: this thread's lowest allowed one.
    let mut mask = [0u64; 16];
    let have = syscall(SYS_GETAFFINITY, 0u64, 128u64, mask.as_mut_ptr()) > 0;
    let mut one = [0u64; 16];
    if let Some(i) = mask.iter().position(|&w| w != 0) { one[i] = mask[i] & mask[i].wrapping_neg(); }
    let pinned = have && syscall(SYS_SETAFFINITY, 0u64, 128u64, one.as_ptr()) == 0;
    let pid = fork();
    if pid == 0 { syscall(231, if gs_spin(OTHER, 150) { 0u64 } else { 1 }); }
    let mine = gs_spin(NEW, 150);
    let mut st: i32 = -1;
    let other = pid > 0 && waitpid(pid, &mut st, 0) == pid && st == 0;
    if pinned { syscall(SYS_SETAFFINITY, 0u64, 128u64, mask.as_ptr()); }

    // tiny: ARCH_GET_GS into its stack, exit code 1 if it is not 0.
    let from = core::ptr::addr_of!(tiny_gs);
    let code = core::slice::from_raw_parts(from, core::ptr::addr_of!(tiny_gs_end) as usize - from as usize);
    let exec = exec_tiny(0x40_0000, code) == Some(0);
    syscall(SYS_ARCH_PRCTL, ARCH_SET_GS, 0u64);

    let bits = [after_call, get, after_sleep, child, pinned, mine, other, exec];
    let ok = !bits.contains(&false);
    if !ok { print_bits(b"[wrgsbase_kept] call/get/sleep/child/pinned/mine/other/exec: ", &bits); }
    report(b"wrgsbase_kept\0", ok)
}

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(r#"
.section .rodata
.global tiny_gs
.global tiny_gs_end
tiny_gs:
    rdgsbase rax
    xor   edi, edi
    test  rax, rax
    setnz dil
    mov   eax, 231             // exit_group(base != 0)
    syscall
tiny_gs_end:
.text
"#);
#[cfg(target_arch = "x86_64")]
extern "C" { static tiny_gs: u8; static tiny_gs_end: u8; }

/// ARCH_GET_FS and ARCH_GET_GS write with put_user: any alignment is good, and an address that cannot be written is EFAULT.
#[cfg(target_arch = "x86_64")]
unsafe fn test_arch_prctl_get_pointer() -> bool {
    const ARCH_GET_FS: i64 = 0x1003;
    const EFAULT: i64 = 14;
    static READ_ONLY: [u64; 2] = [7; 2];
    let fs: u64;
    core::arch::asm!("rdfsbase {}", out(reg) fs, options(nostack, nomem));
    let mut ok = true;
    for (code, want) in [(ARCH_GET_FS, fs), (ARCH_GET_GS, rdgsbase())] {
        let mut buf = [0xa5u8; 24];
        let p = buf.as_mut_ptr().add(3);
        let unaligned = raw2(SYS_ARCH_PRCTL, code as u64, p as u64) == 0
            && core::ptr::read_volatile(p as *const [u8; 8]) == want.to_le_bytes();
        let ro = raw2(SYS_ARCH_PRCTL, code as u64, READ_ONLY.as_ptr() as u64) == -EFAULT;
        let null = raw2(SYS_ARCH_PRCTL, code as u64, 0) == -EFAULT;
        if !(unaligned && ro && null) {
            print_bits(b"[arch_prctl_get_pointer] unaligned/read-only/null: ", &[unaligned, ro, null]);
            ok = false;
        }
    }
    report(b"arch_prctl_get_pointer\0", ok)
}

// ── 1e. FS.base set by the wrfsbase instruction ─────────────────────────────
//
// User mode may set its thread pointer without a system call. The kernel kept a
// copy from the last arch_prctl(ARCH_SET_FS) and gave that to fork's child and
// to ARCH_GET_FS. No libc call runs while the new base is loaded. Also: a non-canonical base is refused (EPERM) by ARCH_SET_FS
// and by clone(CLONE_SETTLS); the kernel faulted when it loaded one.

#[cfg(target_arch = "x86_64")]
unsafe fn test_wrfsbase_fork() -> bool {
    let name = b"wrfsbase_fork\0";
    const ARCH_SET_FS: i64 = 0x1002;
    const ARCH_GET_FS: i64 = 0x1003;
    const SYS_CLONE: i64 = 56;
    const SYS_FORK: i64 = 57;
    const SYS_EXIT_GROUP: i64 = 231;
    const CLONE_SETTLS: u64 = 0x0008_0000;
    const NON_CANONICAL: u64 = 0x0000_8000_0000_0000;
    let refused = syscall(SYS_ARCH_PRCTL, ARCH_SET_FS, NON_CANONICAL) == -1;
    let pid = syscall(SYS_CLONE, CLONE_SETTLS | 17, 0u64, 0u64, 0u64, NON_CANONICAL);
    if pid == 0 { syscall(SYS_EXIT_GROUP, 0); }
    let mut st: i32 = -1;
    if pid > 0 { waitpid(pid as i32, &mut st, 0); }
    let clone_refused = pid == -1;

    let old: u64;
    core::arch::asm!("rdfsbase {}", out(reg) old, options(nostack, nomem));
    // A signal handler or the stack protector may still read the thread block: give it the same bytes.
    let mut block = [0u64; 64];
    core::ptr::copy_nonoverlapping(old as *const u64, block.as_mut_ptr(), 32);
    let new = block.as_mut_ptr() as u64;
    let (got_rc, got, child): (i64, u64, i64);
    let mut out: u64 = 0;
    core::arch::asm!("wrfsbase {}", in(reg) new, options(nostack));
    got_rc = raw2(SYS_ARCH_PRCTL, ARCH_GET_FS as u64, &mut out as *mut u64 as u64);
    child = raw2(SYS_FORK, 0, 0);
    if child == 0 {
        let mine: u64;
        core::arch::asm!("rdfsbase {}", out(reg) mine, options(nostack, nomem));
        raw2(SYS_EXIT_GROUP, if mine == new { 0 } else { 1 }, 0);
    }
    core::arch::asm!("wrfsbase {}", in(reg) old, options(nostack));
    got = core::ptr::read_volatile(&out);
    core::hint::black_box(&block);
    let mut st: i32 = -1;
    if child > 0 { waitpid(child as i32, &mut st, 0); }
    let ok = refused && clone_refused && got_rc == 0 && got == new && child > 0 && st == 0;
    if !ok {
        let msg = b"[wrfsbase_fork] refused/clone/get/child mismatch: ";
        write(1, msg.as_ptr(), msg.len());
        for v in [refused, clone_refused, got_rc == 0 && got == new, child > 0 && st == 0] {
            write(1, if v { b"1".as_ptr() } else { b"0".as_ptr() }, 1);
        }
        write(1, b"\n".as_ptr(), 1);
    }
    report(name, ok)
}

// ── exec starts with a thread pointer of 0 ──────────────────────────────────
//
// The FS base of the old program stayed in the register across execve; a program that reads it before its libc sets its own
// saw it. A static image of a few instructions asks with ARCH_GET_FS, as the first thing it does.

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(r#"
.section .rodata
.global tiny_get_fs
.global tiny_get_fs_end
tiny_get_fs:
    mov   edi, 0x1003          // ARCH_GET_FS
    lea   rsi, [rsp - 16]
    mov   eax, 158
    syscall
    xor   edi, edi
    or    rax, [rsp - 16]
    setne dil
    mov   eax, 231             // exit_group(0 if the call answered 0 and the base is 0)
    syscall
tiny_get_fs_end:
.text
"#);

/// Run `code` as a static program with one read-and-execute segment at `vaddr`. Its wait status, or None if exec refused it.
#[cfg(target_arch = "x86_64")]
unsafe fn exec_tiny(vaddr: u64, code: &[u8]) -> Option<i32> {
    const SYS_MEMFD: i64 = 319;
    const SYS_EXECVEAT: i64 = 322;
    const SYS_EXIT_GROUP: i64 = 231;
    const NO_EXEC: i32 = 113;
    const HDR: usize = 0x78;
    let mut img = [0u8; 512];
    let len = HDR + code.len();
    if len > img.len() { return None; }
    img[..20].copy_from_slice(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0\x02\0\x3e\0");
    img[20] = 1;                                                             // e_version
    img[24..32].copy_from_slice(&(vaddr.wrapping_add(HDR as u64)).to_le_bytes()); // e_entry
    img[32] = 64;                                                            // e_phoff
    img[52] = 64; img[54] = 56; img[56] = 1; img[58] = 64;                   // e_ehsize, e_phentsize, e_phnum, e_shentsize
    img[64] = 1; img[68] = 5;                                                // PT_LOAD, R+X
    img[80..88].copy_from_slice(&vaddr.to_le_bytes());                       // p_vaddr
    img[88..96].copy_from_slice(&vaddr.to_le_bytes());                       // p_paddr
    img[96..104].copy_from_slice(&(len as u64).to_le_bytes());               // p_filesz
    img[104..112].copy_from_slice(&(len as u64).to_le_bytes());              // p_memsz
    img[112..120].copy_from_slice(&0x1000u64.to_le_bytes());                 // p_align
    img[HDR..len].copy_from_slice(code);
    let fd = syscall(SYS_MEMFD, b"tiny\0".as_ptr(), 0u64);
    if fd < 0 { return None; }
    if write(fd as i32, img.as_ptr(), len) != len as isize { close(fd as i32); return None; }
    let pid = fork();
    if pid == 0 {
        let argv = [b"tiny\0".as_ptr(), core::ptr::null()];
        syscall(SYS_EXECVEAT, fd, b"\0".as_ptr(), argv.as_ptr(), argv.as_ptr().add(1), 0x1000u64 /* AT_EMPTY_PATH */);
        syscall(SYS_EXIT_GROUP, NO_EXEC as u64);
    }
    close(fd as i32);
    let mut st: i32 = -1;
    if pid < 0 || waitpid(pid, &mut st, 0) != pid || st == NO_EXEC << 8 { return None; }
    Some(st)
}

#[cfg(target_arch = "x86_64")]
extern "C" { static tiny_get_fs: u8; static tiny_get_fs_end: u8; }

#[cfg(target_arch = "x86_64")]
unsafe fn test_exec_fs_base_zero() -> bool {
    let (a, b) = (core::ptr::addr_of!(tiny_get_fs), core::ptr::addr_of!(tiny_get_fs_end));
    let code = core::slice::from_raw_parts(a, b as usize - a as usize);
    report(b"exec_fs_base_zero\0", exec_tiny(0x40_0000, code) == Some(0))
}

#[cfg(target_arch = "x86_64")]
unsafe fn print_bits(what: &[u8], bits: &[bool]) {
    write(1, what.as_ptr(), what.len());
    for &v in bits { write(1, if v { b"1".as_ptr() } else { b"0".as_ptr() }, 1); }
    write(1, b"\n".as_ptr(), 1);
}

// ── A program that is sent to an address it cannot run at ───────────────────
//
// By a jump and by a signal handler. Each time the program gets SIGSEGV, and nobody else notices.

#[cfg(target_arch = "x86_64")]
unsafe fn test_bad_return_address() -> bool {
    const BAD: u64 = 0x0000_8000_0000_0000;
    const SYS_SIGACTION: i64 = 13;
    const SYS_KILL: i64 = 62;
    const SIGUSR1: u64 = 10;
    const SIGSEGV: i32 = 11;
    let killed = |pid: i32| {
        let mut st: i32 = -1;
        pid > 0 && waitpid(pid, &mut st, 0) == pid && st & 0x7f == SIGSEGV
    };
    // handler, flags (SA_RESTORER), restorer, mask
    let act: [u64; 4] = [BAD, 0x0400_0000, BAD, 0];

    let pid = fork();
    if pid == 0 { core::arch::asm!("jmp {}", in(reg) BAD, options(noreturn)); }
    let jump = killed(pid);

    let pid = fork();
    if pid == 0 {
        syscall(SYS_SIGACTION, SIGUSR1, act.as_ptr(), 0u64, 8u64);
        syscall(SYS_KILL, raw2(ids::GETPID, 0, 0), SIGUSR1);
        syscall(231, 0u64);
    }
    let handler = killed(pid);

    let ok = jump && handler;
    if !ok { print_bits(b"[bad_return_address] jump/handler: ", &[jump, handler]); }
    report(b"bad_return_address\0", ok)
}

/// A system call that touches no thread-local (libc's wrapper writes errno).
#[cfg(target_arch = "x86_64")]
unsafe fn raw2(nr: i64, a: u64, b: u64) -> i64 {
    let r: i64;
    core::arch::asm!("syscall", inlateout("rax") nr => r, in("rdi") a, in("rsi") b, lateout("rcx") _, lateout("r11") _, options(nostack));
    r
}

// ── 1c. getrandom() never repeats back to back ──────────────────────────────
//
// getrandom(2) used to reseed from the 100 Hz tick on every call, so calls in
// the same tick returned identical bytes — Firefox drew two equal 128-bit IPC
// port names from it (`ERROR_PORT_EXISTS`). Draw 64 values in a tight loop,
// from this thread and a second one at once, and require them all distinct.

#[cfg(target_arch = "x86_64")]
const SYS_GETRANDOM: i64 = 318;
#[cfg(target_arch = "aarch64")]
const SYS_GETRANDOM: i64 = 278;

static mut RAND_WORKER: [u64; 32] = [0; 32];

extern "C" fn rand_worker(_arg: *mut c_void) -> *mut c_void {
    unsafe {
        for i in 0..32 {
            let mut v: u64 = 0;
            syscall(SYS_GETRANDOM, &mut v as *mut u64, 8usize, 0usize);
            RAND_WORKER[i] = v;
        }
    }
    core::ptr::null_mut()
}

unsafe fn test_getrandom_distinct() -> bool {
    let name = b"getrandom_distinct\0";
    let mut thread: pthread_t = core::ptr::null_mut();
    if pthread_create(&mut thread, core::ptr::null(), rand_worker, core::ptr::null_mut()) != 0 {
        return report(name, false);
    }
    let mut mine = [0u64; 32];
    let mut short = false;
    for v in mine.iter_mut() {
        if syscall(SYS_GETRANDOM, v as *mut u64, 8usize, 0usize) != 8 { short = true; }
    }
    let mut rv: *mut c_void = core::ptr::null_mut();
    if pthread_join(thread, &mut rv) != 0 { return report(name, false); }
    let mut all = [0u64; 64];
    all[..32].copy_from_slice(&mine);
    all[32..].copy_from_slice(&*core::ptr::addr_of!(RAND_WORKER));
    let mut distinct = true;
    for i in 0..64 {
        for j in i + 1..64 {
            if all[i] == all[j] { distinct = false; }
        }
    }
    report(name, !short && distinct)
}

// ── 1d. getrandom() / /dev/urandom output quality and flags ─────────────────
//
// A sanity net under the kernel CSPRNG (sched::random), not a proof:
//   * byte frequencies over 1 MiB pass a chi-square test (255 dof: mean 255,
//     sd ~22.6; accepted 170..350, which also rejects output that is TOO
//     even, e.g. a counter);
//   * 8192 successive 64-bit draws contain no repeat (no short cycle);
//   * GRND_NONBLOCK and GRND_RANDOM return full reads, an unknown flag and
//     GRND_INSECURE|GRND_RANDOM are rejected;
//   * /dev/urandom and /dev/random return bytes that differ from each other
//     and from the last getrandom draw.

static mut RAND_MIB: [u8; 1 << 20] = [0; 1 << 20];
static mut RAND_WORDS: [u64; 8192] = [0; 8192];

unsafe fn chi_square_x4096(buf: &[u8]) -> u64 {
    let mut counts = [0u64; 256];
    for &b in buf { counts[b as usize] += 1; }
    let expect = (buf.len() / 256) as i64;
    counts.iter().map(|&c| { let d = c as i64 - expect; (d * d) as u64 }).sum()
}

unsafe fn test_getrandom_quality() -> bool {
    let name = b"getrandom_quality\0";
    let mib = &mut *core::ptr::addr_of_mut!(RAND_MIB);
    let mut got = 0usize;
    while got < mib.len() {
        let r = syscall(SYS_GETRANDOM, mib.as_mut_ptr().add(got), mib.len() - got, 0usize);
        if r <= 0 { return report(name, false); }
        got += r as usize;
    }
    // sum((c - 4096)^2) / 4096 is the chi-square statistic for 1 MiB.
    let chi_x = chi_square_x4096(mib);
    let chi_ok = chi_x >= 170 * 4096 && chi_x <= 350 * 4096;

    let words = &mut *core::ptr::addr_of_mut!(RAND_WORDS);
    for w in words.iter_mut() {
        if syscall(SYS_GETRANDOM, w as *mut u64, 8usize, 0usize) != 8 { return report(name, false); }
    }
    let last = words[8191];
    words.sort_unstable();
    let no_repeat = words.windows(2).all(|p| p[0] != p[1]);

    let mut b = [0u8; 16];
    let nb = syscall(SYS_GETRANDOM, b.as_mut_ptr(), 16usize, 1usize) == 16;   // GRND_NONBLOCK
    let rnd = syscall(SYS_GETRANDOM, b.as_mut_ptr(), 16usize, 2usize) == 16;  // GRND_RANDOM
    let bad = syscall(SYS_GETRANDOM, b.as_mut_ptr(), 16usize, 0x40usize) < 0;
    let bad2 = syscall(SYS_GETRANDOM, b.as_mut_ptr(), 16usize, 6usize) < 0;   // INSECURE|RANDOM

    let mut u = [0u8; 4096];
    let mut r = [0u8; 4096];
    let fu = open(b"/dev/urandom\0".as_ptr(), 0);
    let fr = open(b"/dev/random\0".as_ptr(), 0);
    let nu = if fu >= 0 { read(fu, u.as_mut_ptr(), u.len()) } else { -1 };
    let nr = if fr >= 0 { read(fr, r.as_mut_ptr(), r.len()) } else { -1 };
    if fu >= 0 { close(fu); }
    if fr >= 0 { close(fr); }
    let dev_ok = nu == 4096 && nr == 4096 && u != r
        && u[..8] != last.to_le_bytes() && u.iter().any(|&x| x != 0);
    // 4 KiB is too little for a tight chi-square; allow a wide band.
    let mut dev_counts = [0u32; 256];
    for &x in u.iter() { dev_counts[x as usize] += 1; }
    let dev_spread = dev_counts.iter().filter(|&&c| c > 0).count() > 200;

    let say = |label: &[u8], v: u64| {
        write(1, label.as_ptr(), label.len());
        let mut buf = [0u8; 20]; let mut n = 0; let mut x = v;
        if x == 0 { buf[0] = b'0'; n = 1; }
        while x > 0 { buf[n] = b'0' + (x % 10) as u8; x /= 10; n += 1; }
        let mut o = [0u8; 20]; for i in 0..n { o[i] = buf[n - 1 - i]; }
        write(1, o.as_ptr(), n);
    };
    say(b"  getrandom chi2(1MiB)=", chi_x / 4096);
    say(b" no_repeat=", no_repeat as u64);
    say(b" flags nb/rnd/bad/bad2=", ((nb as u64) << 3) | ((rnd as u64) << 2) | ((bad as u64) << 1) | bad2 as u64);
    say(b" dev u/r=", ((nu.max(0) as u64) << 16) | nr.max(0) as u64);
    write(1, b"\n".as_ptr(), 1);
    report(name, chi_ok && no_repeat && nb && rnd && bad && bad2 && dev_ok && dev_spread)
}

// ── 2. Mutex Contention ─────────────────────────────────────────────────────

static mut MUTEX_SHARED_COUNTER: i32 = 0;
static mut MUTEX_LOCK: pthread_mutex_t = pthread_mutex_t([0; 8]);

extern "C" fn mutex_worker(_arg: *mut c_void) -> *mut c_void {
    unsafe {
        for _ in 0..2000 {
            pthread_mutex_lock(&raw mut MUTEX_LOCK);
            MUTEX_SHARED_COUNTER += 1;
            pthread_mutex_unlock(&raw mut MUTEX_LOCK);
        }
    }
    core::ptr::null_mut()
}

unsafe fn test_pthread_mutex() -> bool {
    let name = b"pthread_mutex\0";
    MUTEX_SHARED_COUNTER = 0;

    let r = pthread_mutex_init(&raw mut MUTEX_LOCK, core::ptr::null());
    if r != 0 { return report(name, false); }

    let mut t1: pthread_t = core::ptr::null_mut();
    let mut t2: pthread_t = core::ptr::null_mut();

    let r1 = pthread_create(&mut t1, core::ptr::null(), mutex_worker, core::ptr::null_mut());
    let r2 = pthread_create(&mut t2, core::ptr::null(), mutex_worker, core::ptr::null_mut());

    if r1 != 0 || r2 != 0 {
        pthread_mutex_destroy(&raw mut MUTEX_LOCK);
        return report(name, false);
    }

    pthread_join(t1, core::ptr::null_mut());
    pthread_join(t2, core::ptr::null_mut());

    let final_val = MUTEX_SHARED_COUNTER;
    pthread_mutex_destroy(&raw mut MUTEX_LOCK);

    report(name, final_val == 4000)
}

// ── 3. Condvar Wait/Signal ──────────────────────────────────────────────────

static mut COND_MUTEX: pthread_mutex_t = pthread_mutex_t([0; 8]);
static mut COND_VAR: pthread_cond_t = pthread_cond_t([0; 8]);
static mut COND_READY: i32 = 0;

extern "C" fn cond_worker(_arg: *mut c_void) -> *mut c_void {
    unsafe {
        pthread_mutex_lock(&raw mut COND_MUTEX);
        COND_READY = 1;
        pthread_cond_signal(&raw mut COND_VAR);
        pthread_mutex_unlock(&raw mut COND_MUTEX);
    }
    core::ptr::null_mut()
}

unsafe fn test_pthread_condvar() -> bool {
    let name = b"pthread_condvar\0";
    COND_READY = 0;

    pthread_mutex_init(&raw mut COND_MUTEX, core::ptr::null());
    pthread_cond_init(&raw mut COND_VAR, core::ptr::null());

    let mut t: pthread_t = core::ptr::null_mut();
    let r = pthread_create(&mut t, core::ptr::null(), cond_worker, core::ptr::null_mut());
    if r != 0 {
        pthread_mutex_destroy(&raw mut COND_MUTEX);
        pthread_cond_destroy(&raw mut COND_VAR);
        return report(name, false);
    }

    pthread_mutex_lock(&raw mut COND_MUTEX);
    while COND_READY == 0 {
        pthread_cond_wait(&raw mut COND_VAR, &raw mut COND_MUTEX);
    }
    pthread_mutex_unlock(&raw mut COND_MUTEX);

    pthread_join(t, core::ptr::null_mut());

    pthread_mutex_destroy(&raw mut COND_MUTEX);
    pthread_cond_destroy(&raw mut COND_VAR);

    report(name, true)
}

// ── 4. Thread-Specific Data (TSD) ──────────────────────────────────────────

static mut TSD_DESTRUCTOR_RUNS: i32 = 0;

unsafe extern "C" fn tsd_destructor(arg: *mut c_void) {
    if arg == 0xBAADF00D as *mut c_void {
        TSD_DESTRUCTOR_RUNS += 1;
    }
}

unsafe fn test_pthread_tsd() -> bool {
    let name = b"pthread_tsd\0";
    TSD_DESTRUCTOR_RUNS = 0;

    let mut key: pthread_key_t = 0;
    let r = pthread_key_create(&mut key, Some(tsd_destructor));
    if r != 0 { return report(name, false); }

    extern "C" fn tsd_worker(arg: *mut c_void) -> *mut c_void {
        let k = unsafe { *(arg as *mut pthread_key_t) };
        unsafe {
            pthread_setspecific(k, 0xBAADF00D as *mut c_void);
        }
        core::ptr::null_mut()
    }

    let mut t: pthread_t = core::ptr::null_mut();
    let r2 = pthread_create(&mut t, core::ptr::null(), tsd_worker, &mut key as *mut _ as *mut c_void);
    if r2 != 0 { return report(name, false); }

    pthread_join(t, core::ptr::null_mut());

    report(name, TSD_DESTRUCTOR_RUNS == 1)
}

// ── 5. Cleanup Handlers ─────────────────────────────────────────────────────

static mut CLEANUP_RUNS: i32 = 0;

extern "C" fn cleanup_routine(arg: *mut c_void) {
    let val = arg as usize;
    unsafe {
        CLEANUP_RUNS += val as i32;
    }
}

extern "C" fn cleanup_worker(_arg: *mut c_void) -> *mut c_void {
    unsafe {
        pthread_cleanup_push!(entry, cleanup_routine, 10 as *mut c_void);
        pthread_cleanup_pop!(entry, 1);

        pthread_cleanup_push!(entry2, cleanup_routine, 100 as *mut c_void);
        pthread_exit(core::ptr::null_mut());
    }
}

unsafe fn test_pthread_cleanup() -> bool {
    let name = b"pthread_cleanup\0";
    CLEANUP_RUNS = 0;

    let mut t: pthread_t = core::ptr::null_mut();
    let r = pthread_create(&mut t, core::ptr::null(), cleanup_worker, core::ptr::null_mut());
    if r != 0 { return report(name, false); }

    pthread_join(t, core::ptr::null_mut());

    report(name, CLEANUP_RUNS == 110)
}

// ── Helper ──────────────────────────────────────────────────────────────────

// ── PI futexes (FUTEX_LOCK_PI / UNLOCK_PI / TRYLOCK_PI) ──────────────────────
//
// musl's pthread_mutexattr_setprotocol(PTHREAD_PRIO_INHERIT) probes
// FUTEX_LOCK_PI on a zero word and fails the call on any error; libpulse's
// pa_mutex_new asserts on that and aborted Firefox's audio thread (the kernel
// answered ENOSYS). These drive the syscall directly with musl's protocol:
// user-space cas(0 -> tid) / cas(tid -> 0), the kernel only on contention.

#[cfg(target_arch = "x86_64")]
mod fx { pub const FUTEX: i64 = 202; pub const CLOCK_GETTIME: i64 = 228; }
#[cfg(target_arch = "aarch64")]
mod fx { pub const FUTEX: i64 = 98; pub const CLOCK_GETTIME: i64 = 113; }
const FUTEX_LOCK_PI: i64 = 6;
const FUTEX_UNLOCK_PI: i64 = 7;
const FUTEX_TRYLOCK_PI: i64 = 8;
const FUTEX_PRIVATE: i64 = 128;
const PI_WAITERS: u32 = 0x8000_0000;

use core::sync::atomic::{AtomicU32, AtomicI32, Ordering::SeqCst};

unsafe fn pi(word: &AtomicU32, op: i64, ts: *const [i64; 2]) -> i64 {
    syscall(fx::FUTEX, word as *const AtomicU32, op | FUTEX_PRIVATE, 0usize, ts, 0usize, 0usize)
}

unsafe fn say(msg: &[u8]) { write(1, msg.as_ptr(), msg.len()); }

unsafe fn test_futex_pi_basic() -> bool {
    let name = b"futex_pi_basic\0";
    let tid = syscall(ids::GETTID) as u32;
    let w = AtomicU32::new(0);
    // musl's probe: LOCK_PI on a free word takes it.
    let lock = pi(&w, FUTEX_LOCK_PI, core::ptr::null());
    let owned = w.load(SeqCst) == tid;
    let relock = pi(&w, FUTEX_LOCK_PI, core::ptr::null());   // EDEADLK
    let trylock = pi(&w, FUTEX_TRYLOCK_PI, core::ptr::null()); // EDEADLK
    let unlock = pi(&w, FUTEX_UNLOCK_PI, core::ptr::null());
    let freed = w.load(SeqCst) == 0;
    let unlock2 = pi(&w, FUTEX_UNLOCK_PI, core::ptr::null()); // EPERM: not ours
    let try2 = pi(&w, FUTEX_TRYLOCK_PI, core::ptr::null());
    let owned2 = w.load(SeqCst) == tid;
    let unlock3 = pi(&w, FUTEX_UNLOCK_PI, core::ptr::null());
    // Held by a TID that names no task: ESRCH.
    let dead = AtomicU32::new(0x3fff_fff0);
    let esrch = pi(&dead, FUTEX_LOCK_PI, core::ptr::null());
    let ok = lock == 0 && owned && relock == -35 && trylock == -35 && unlock == 0 && freed
        && unlock2 == -1 && try2 == 0 && owned2 && unlock3 == 0 && esrch == -3;
    if !ok { say(b"[futex_pi_basic] lock/owned/relock/try/unlock/freed/eperm/try2/esrch mismatch\n"); }
    report(name, ok)
}

static PI_WORD: AtomicU32 = AtomicU32::new(0);
static mut PI_COUNTER: u32 = 0;
static PI_KERNEL_LOCKS: AtomicI32 = AtomicI32::new(0);
static PI_ERRORS: AtomicI32 = AtomicI32::new(0);
/// First error seen, for the failure line: kind (1 lock errno, 2 lock word not ours, 3 unlock errno) << 32 | detail.
static PI_FIRST_ERR: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(0);

fn pi_err(kind: i64, detail: i64, word: u32) {
    PI_ERRORS.fetch_add(1, SeqCst);
    let _ = PI_FIRST_ERR.compare_exchange(0, (kind << 56) | ((detail & 0xffff) << 32) | word as i64, SeqCst, SeqCst);
}

unsafe fn pi_lock(tid: u32) {
    if PI_WORD.compare_exchange(0, tid, SeqCst, SeqCst).is_ok() { return; }
    PI_KERNEL_LOCKS.fetch_add(1, SeqCst);
    loop {
        let r = pi(&PI_WORD, FUTEX_LOCK_PI, core::ptr::null());
        if r == 0 { break; }
        if r != -4 { pi_err(1, r, PI_WORD.load(SeqCst)); break; }
    }
    let wv = PI_WORD.load(SeqCst);
    if wv & 0x3fff_ffff != tid { pi_err(2, 0, wv); }
}

unsafe fn pi_unlock(tid: u32) {
    if PI_WORD.compare_exchange(tid, 0, SeqCst, SeqCst).is_ok() { return; }
    let r = pi(&PI_WORD, FUTEX_UNLOCK_PI, core::ptr::null());
    if r != 0 { pi_err(3, r, PI_WORD.load(SeqCst)); }
}

extern "C" fn pi_worker(_arg: *mut c_void) -> *mut c_void {
    unsafe {
        let tid = syscall(ids::GETTID) as u32;
        for i in 0..3000u32 {
            pi_lock(tid);
            let v = PI_COUNTER;
            // Widen the critical section now and then so lockers really queue.
            if i % 64 == 0 { usleep(200); }
            PI_COUNTER = v + 1;
            pi_unlock(tid);
        }
    }
    core::ptr::null_mut()
}

unsafe fn test_futex_pi_contended() -> bool {
    let name = b"futex_pi_contended\0";
    PI_WORD.store(0, SeqCst);
    PI_COUNTER = 0;
    PI_KERNEL_LOCKS.store(0, SeqCst);
    PI_ERRORS.store(0, SeqCst);
    PI_FIRST_ERR.store(0, SeqCst);
    let mut t = [core::ptr::null_mut::<c_void>(); 4];
    for th in t.iter_mut() {
        if pthread_create(th, core::ptr::null(), pi_worker, core::ptr::null_mut()) != 0 {
            return report(name, false);
        }
    }
    for th in t.iter() { pthread_join(*th, core::ptr::null_mut()); }
    let ok = PI_COUNTER == 12000 && PI_ERRORS.load(SeqCst) == 0 && PI_WORD.load(SeqCst) == 0
        && PI_KERNEL_LOCKS.load(SeqCst) > 0;
    if !ok {
        say(b"[futex_pi_contended] counter/errors/final word/kernel-path mismatch\n");
        let f = PI_FIRST_ERR.load(SeqCst);
        use core::fmt::Write;
        struct B([u8; 200], usize);
        impl Write for B { fn write_str(&mut self, t: &str) -> core::fmt::Result {
            let n = t.len().min(self.0.len() - self.1); self.0[self.1..self.1 + n].copy_from_slice(&t.as_bytes()[..n]); self.1 += n; Ok(()) } }
        let mut b = B([0; 200], 0);
        let _ = write!(b, "[futex_pi_contended] counter={} errors={} final={:#x} kernel_locks={} first_err kind={} detail={} word={:#x}\n",
            { PI_COUNTER }, PI_ERRORS.load(SeqCst), PI_WORD.load(SeqCst), PI_KERNEL_LOCKS.load(SeqCst), f >> 56, ((f >> 32) & 0xffff) as i16, f as u32);
        say(&b.0[..b.1]);
    }
    report(name, ok)
}

static PI_T_WORD: AtomicU32 = AtomicU32::new(0);
static PI_T_RESULT: AtomicI32 = AtomicI32::new(1);

extern "C" fn pi_timeout_worker(_arg: *mut c_void) -> *mut c_void {
    unsafe {
        // LOCK_PI's timeout: absolute CLOCK_REALTIME, here now + 50 ms.
        let mut ts = [0i64; 2];
        syscall(fx::CLOCK_GETTIME, 0usize, &mut ts as *mut [i64; 2]);
        ts[1] += 50_000_000;
        if ts[1] >= 1_000_000_000 { ts[0] += 1; ts[1] -= 1_000_000_000; }
        PI_T_RESULT.store(pi(&PI_T_WORD, FUTEX_LOCK_PI, &ts) as i32, SeqCst);
    }
    core::ptr::null_mut()
}

unsafe fn test_futex_pi_timeout() -> bool {
    let name = b"futex_pi_timeout\0";
    let tid = syscall(ids::GETTID) as u32;
    PI_T_WORD.store(tid, SeqCst); // held by this thread for the whole wait
    let mut th: pthread_t = core::ptr::null_mut();
    if pthread_create(&mut th, core::ptr::null(), pi_timeout_worker, core::ptr::null_mut()) != 0 {
        return report(name, false);
    }
    pthread_join(th, core::ptr::null_mut());
    // The waiter must have left FUTEX_WAITERS behind, and the unlock goes
    // through the kernel and releases the word.
    let w = PI_T_WORD.load(SeqCst);
    let unlock = pi(&PI_T_WORD, FUTEX_UNLOCK_PI, core::ptr::null());
    let ok = PI_T_RESULT.load(SeqCst) == -110 && w == tid | PI_WAITERS && unlock == 0
        && PI_T_WORD.load(SeqCst) == 0;
    if !ok { say(b"[futex_pi_timeout] result/waiters bit/unlock mismatch\n"); }
    report(name, ok)
}

unsafe fn report(name: &[u8], passed: bool) -> bool {
    // One write(): a kernel console line must not splice into the verdict.
    let mut vline = [0u8; 160];
    let vn = (name.len() - 1).min(140);
    vline[..vn].copy_from_slice(&name[..vn]);
    let vsuf: &[u8] = if passed { b": PASS\n" } else { b": FAIL\n" };
    vline[vn..vn + 7].copy_from_slice(vsuf);
    write(1, vline.as_ptr(), vn + 7);
    passed
}

// ── exit()-kills-siblings regression (mode: `pthreadtest exitkill`) ──────────

unsafe fn arg_num(argv: *mut *mut u8, idx: isize) -> i32 {
    let p = *argv.offset(idx);
    let mut v = 0i32;
    let mut i = 0usize;
    while *p.add(i) >= b'0' && *p.add(i) <= b'9' { v = v * 10 + (*p.add(i) - b'0') as i32; i += 1; }
    v
}

extern "C" fn asfree_parker(_a: *mut c_void) -> *mut c_void {
    unsafe { loop { usleep(1_000_000); } }
}

static mut ASFREE_GOFD: i32 = -1;
const LL_BIG_LEN: usize = 8 << 20;
static mut LL_BIG: [u8; LL_BIG_LEN] = [0; LL_BIG_LEN];
static LL_ARRIVED: AtomicU32 = AtomicU32::new(0);
static LL_NEED: AtomicU32 = AtomicU32::new(0);

/// Every thread spins until all arrived, then leaves at once.
extern "C" fn ll_barrier_worker(_arg: *mut c_void) -> *mut c_void {
    LL_ARRIVED.fetch_add(1, SeqCst);
    while LL_ARRIVED.load(SeqCst) < LL_NEED.load(SeqCst) { core::hint::spin_loop(); }
    core::ptr::null_mut()
}

unsafe fn ll_now_ms() -> i64 {
    let mut ts = [0i64; 2];
    syscall(fx::CLOCK_GETTIME, 1i64, ts.as_mut_ptr() as i64);
    ts[0] * 1000 + ts[1] / 1_000_000
}

#[cfg(target_arch = "x86_64")]
mod llnr { pub const SIGPROCMASK: i64 = 14; pub const SIGTIMEDWAIT: i64 = 128; }
#[cfg(target_arch = "aarch64")]
mod llnr { pub const SIGPROCMASK: i64 = 135; pub const SIGTIMEDWAIT: i64 = 137; }

/// rt_sigtimedwait for SIGCHLD only: true when one was consumed within `ms`.
unsafe fn ll_take_sigchld(ms: i64) -> bool {
    let set: u64 = 1 << 16;
    let mut info = [0u8; 128];
    let ts = [ms / 1000, (ms % 1000) * 1_000_000];
    let r = syscall(llnr::SIGTIMEDWAIT, &set as *const u64 as i64, info.as_mut_ptr() as i64,
        ts.as_ptr() as i64, 8i64);
    r == 17
}

unsafe fn ll_print(tag: &[u8], v: i64) {
    let mut b = [0u8; 48];
    let mut n = 0;
    for &c in tag { b[n] = c; n += 1; }
    let mut d = [0u8; 20]; let mut k = 0; let mut x = v.max(0) as u64;
    loop { d[k] = b'0' + (x % 10) as u8; k += 1; x /= 10; if x == 0 { break; } }
    while k > 0 { k -= 1; b[n] = d[k]; n += 1; }
    b[n] = b'\n'; n += 1;
    write(1, b.as_ptr(), n);
}

/// `rounds` forked children, each with 1-3 workers leaving together with the
/// leader (which calls pthread_exit). The parent blocks SIGCHLD and per round
/// reaps the child within 3 s (WNOHANG polls), checks its status and takes
/// exactly one SIGCHLD; at the end no further SIGCHLD may be pending. Returns
/// 0 when clean, else 1 fork, 2 bad status, 3 not reapable in 3 s (leaked
/// leader), 4 SIGCHLD missing, 5 stray SIGCHLD. Counts are printed.
unsafe fn churn_barrier_exit(rounds: i32) -> i32 {
    let set: u64 = 1 << 16;
    syscall(llnr::SIGPROCMASK, 0i64, &set as *const u64 as i64, 0i64, 8i64);
    while ll_take_sigchld(0) {}
    let mut done = 0i32;
    let mut rc = 0;
    for r in 0..rounds {
        let nw = 1 + (r % 3) as u32;
        let pid = fork();
        if pid == 0 {
            LL_ARRIVED.store(0, SeqCst);
            LL_NEED.store(nw + 1, SeqCst);
            let mut t: pthread_t = core::ptr::null_mut();
            for _ in 0..nw {
                if pthread_create(&mut t, core::ptr::null(), ll_barrier_worker, core::ptr::null_mut()) != 0 { exit(3); }
            }
            ll_barrier_worker(core::ptr::null_mut());
            pthread_exit(core::ptr::null_mut());
        }
        if pid < 0 { rc = 1; break; }
        let t0 = ll_now_ms();
        loop {
            let mut st = -1i32;
            let w = waitpid(pid, &mut st, 1);
            if w == pid { if st != 0 { rc = 2; } break; }
            if w < 0 || ll_now_ms() - t0 > 3000 { rc = 3; break; }
            usleep(200);
        }
        if rc != 0 { break; }
        if !ll_take_sigchld(3000) { rc = 4; break; }
        done += 1;
    }
    if rc == 0 && ll_take_sigchld(200) { rc = 5; }
    ll_print(b"late_leader_churn rounds_done=", done as i64);
    ll_print(b"late_leader_churn rc=", rc as i64);
    rc
}

/// Blocks until one byte arrives on `ASFREE_GOFD`, then ends the last thread.
extern "C" fn asfree_waiter(_arg: *mut c_void) -> *mut c_void {
    unsafe {
        let mut b = [0u8; 1];
        read(ASFREE_GOFD, b.as_mut_ptr(), 1);
    }
    core::ptr::null_mut()
}

/// `asfree_waiter` for the late-leader cases: ends with a raw exit(2), not a
/// return. The libc's thread exit counts live threads and makes the LAST one
/// call exit_group, whose group kill then reaps a sibling that is still in the
/// kernel's exit barrier (the race never happens). A raw exit leaves the libc
/// count alone, so both workers reach the kernel's `exitrace` barrier.
extern "C" fn ll_waiter(_arg: *mut c_void) -> *mut c_void {
    unsafe {
        let mut b = [0u8; 1];
        read(ASFREE_GOFD, b.as_mut_ptr(), 1);
        syscall(ids::EXIT, 0i64);
    }
    core::ptr::null_mut()
}

/// True if `argv[idx]` is exactly the NUL-terminated string `want` (no NUL).
unsafe fn arg_eq(argv: *mut *mut u8, idx: isize, want: &[u8]) -> bool {
    let p = *argv.offset(idx);
    if p.is_null() {
        return false;
    }
    let mut i = 0usize;
    loop {
        let c = *p.add(i);
        if i == want.len() {
            return c == 0; // matched all of `want`; arg must end here
        }
        if c == 0 || c != want[i] {
            return false;
        }
        i += 1;
    }
}

/// Sibling thread: park past the moment the main thread calls `exit(3)`. If the
/// libc `exit()` reaped only its own thread (the bug), this wakes and prints the
/// forbidden marker; correct exit_group semantics kill it first, so the line
/// must never appear on the console. `write(2)` is used deliberately (not
/// buffered stdio) so a genuine survival cannot be hidden in an unflushed
/// buffer and produce a false PASS.
extern "C" fn exitkill_sibling(_arg: *mut c_void) -> *mut c_void {
    unsafe {
        usleep(500_000);
        let msg = b"EXITKILL: SIBLING_ALIVE_AFTER_EXIT\n";
        write(1, msg.as_ptr(), msg.len());
    }
    core::ptr::null_mut()
}

unsafe fn run_exit_kills_siblings() {
    let mut t: pthread_t = core::ptr::null_mut();
    let r = pthread_create(&mut t, core::ptr::null(), exitkill_sibling, core::ptr::null_mut());
    if r != 0 {
        let msg = b"EXITKILL: FAIL (pthread_create)\n";
        write(1, msg.as_ptr(), msg.len());
        return;
    }

    // Give the sibling time to reach its usleep park before we exit. Absolute
    // timing does not matter: the sibling is a live thread-group member the
    // instant pthread_create returns, so exit_group reaps it whether it has
    // parked, is still starting, or has not yet been scheduled.
    usleep(100_000);

    let msg = b"EXITKILL: main calling exit(3)\n";
    write(1, msg.as_ptr(), msg.len());
    exit(3);
}

// ── Lane groupkillexit: a group kill must not skip a mid-exit sibling's exit steps ──
// A thread T of process A is held inside exit() (`exithold`) before its
// clear_child_tid step; the leader calls exit_group meanwhile. T's TID word
// lives in shared memory and process B futex-waits on it: Linux wakes B and
// clears the word whatever the group kill does, so must we.

#[cfg(target_arch = "x86_64")]
mod gknr { pub const FUTEX: i64 = 202; pub const SET_TID_ADDRESS: i64 = 218; pub const EXIT: i64 = 60; }
#[cfg(target_arch = "aarch64")]
mod gknr { pub const FUTEX: i64 = 98; pub const SET_TID_ADDRESS: i64 = 96; pub const EXIT: i64 = 93; }

static mut GK_WORD: *mut u32 = core::ptr::null_mut();

extern "C" fn gk_thread(_arg: *mut c_void) -> *mut c_void {
    unsafe {
        syscall(gknr::SET_TID_ADDRESS, GK_WORD as i64);
        usleep(200_000); // the parent arms `exithold` meanwhile
        syscall(gknr::EXIT, 0i64); // raw thread exit: kernel exit() with clear_child_tid = word
    }
    core::ptr::null_mut()
}

unsafe fn test_group_kill_exiting_sibling() -> bool {
    let name = b"group_kill_exiting_sibling\0";
    let w = mmap(core::ptr::null_mut(), 4096, 3, 0x21, -1, 0) as *mut u32; // RW, SHARED|ANON
    if w as isize == -1 || w.is_null() { puts(b"gkexit: mmap failed\n\0".as_ptr()); return false; }
    core::ptr::write_volatile(w, 0x777);
    GK_WORD = w;
    let waiter = fork();
    if waiter == 0 {
        // Wait (shared futex) while the word is 0x777, at most 3 s in total.
        let ts = [3u64, 0u64];
        let r = syscall(gknr::FUTEX, w as i64, 0i64, 0x777i64, ts.as_ptr() as i64, 0i64, 0i64);
        let ok = core::ptr::read_volatile(w) == 0 && (r == 0 || r == -11 || r == -1);
        // r == -1: musl maps a -errno to -1; the word check is the real test,
        // a timeout leaves the word at 0x777.
        exit(if ok { 0 } else { 1 });
    }
    usleep(100_000);
    let victim = fork();
    if victim == 0 {
        let mut t: pthread_t = core::ptr::null_mut();
        if pthread_create(&mut t, core::ptr::null(), gk_thread, core::ptr::null_mut()) != 0 { exit(2); }
        usleep(300_000); // T is inside exit() by now (held 600 ms)
        exit(0); // exit_group while T is mid-exit
    }
    usleep(100_000);
    let mut armed = false;
    let fd = open(b"/proc/leandros_asfree\0".as_ptr(), 1);
    if fd >= 0 {
        let mut cmd = [0u8; 40];
        let pre = b"exithold ";
        cmd[..pre.len()].copy_from_slice(pre);
        let mut p = pre.len();
        let mut digits = [0u8; 12]; let mut n = 0; let mut v = victim as u32;
        while v > 0 { digits[n] = b'0' + (v % 10) as u8; v /= 10; n += 1; }
        while n > 0 { n -= 1; cmd[p] = digits[n]; p += 1; }
        let post = b" 600000";
        cmd[p..p + post.len()].copy_from_slice(post);
        p += post.len();
        armed = write(fd, cmd.as_ptr(), p) == p as isize;
        close(fd);
    }
    let (mut sv, mut sw) = (-1i32, -1i32);
    waitpid(victim, &mut sv, 0);
    waitpid(waiter, &mut sw, 0);
    let word = core::ptr::read_volatile(w);
    let ok = armed && sv == 0 && sw == 0 && word == 0;
    ll_print(b"gkexit armed=", armed as i64);
    ll_print(b"gkexit victim_status=", sv as i64);
    ll_print(b"gkexit waiter_status=", sw as i64);
    ll_print(b"gkexit word=", word as i64);
    let _ = name;
    puts(if ok { b"gkexit: PASS\n\0".as_ptr() } else { b"gkexit: FAIL\n\0".as_ptr() });
    ok
}

// ── Lane grpkilltest: the other exit effects of a group-killed mid-exit sibling ──
// Same `exithold` mechanism as `gkexit`. A thread T of process V forks a child,
// then is held inside exit() while V's leader calls exit_group. Observed from
// outside the group (this process, a subreaper and V's parent):
//   clear_comm:    T's tid is gone from /proc once V is dead;
//   thread_children_on_exit: T's child is reparented to the subreaper, waitable;
//   pidfd wake:    a pidfd on V's leader polls POLLIN while V dies mid-exit.

#[cfg(target_arch = "x86_64")]
mod gk2nr { pub const PRCTL: i64 = 157; pub const GETTID: i64 = 186; pub const PIPE2: i64 = 293; pub const POLL: i64 = 7; }
#[cfg(target_arch = "aarch64")]
mod gk2nr { pub const PRCTL: i64 = 167; pub const GETTID: i64 = 178; pub const PIPE2: i64 = 59; pub const POLL: i64 = 73; }
const GK2_PIDFD_OPEN: i64 = 434;

static mut GK2_PIPE_W: i32 = -1;

extern "C" fn gk2_thread(_arg: *mut c_void) -> *mut c_void {
    unsafe {
        syscall(gk2nr::PRCTL, 15i64, b"gkfxthread\0".as_ptr() as i64, 0i64, 0i64, 0i64); // PR_SET_NAME
        let child = fork();
        if child == 0 {
            usleep(1_500_000); // outlives the whole group
            exit(42);
        }
        let info = [syscall(gk2nr::GETTID) as i32, child];
        write(GK2_PIPE_W, info.as_ptr() as *const u8, 8);
        usleep(200_000); // the parent arms `exithold` meanwhile
        syscall(gknr::EXIT, 0i64); // raw thread exit
    }
    core::ptr::null_mut()
}

unsafe fn path_exists(prefix: &[u8], a: i32, mid: &[u8], b: i32, suffix: &[u8]) -> bool {
    let mut p = [0u8; 80];
    let mut n = 0;
    for &c in prefix { p[n] = c; n += 1; }
    let put = |p: &mut [u8; 80], n: &mut usize, mut v: u32| {
        let mut d = [0u8; 12]; let mut k = 0;
        loop { d[k] = b'0' + (v % 10) as u8; k += 1; v /= 10; if v == 0 { break; } }
        while k > 0 { k -= 1; p[*n] = d[k]; *n += 1; }
    };
    put(&mut p, &mut n, a as u32);
    for &c in mid { p[n] = c; n += 1; }
    if b > 0 { put(&mut p, &mut n, b as u32); }
    for &c in suffix { p[n] = c; n += 1; }
    let fd = open(p.as_ptr(), 0);
    if fd >= 0 { close(fd); true } else { false }
}

unsafe fn test_group_kill_exiting_sibling_effects() -> bool {
    let mut fds = [0i32; 2];
    if syscall(gk2nr::PIPE2, fds.as_mut_ptr() as i64, 0i64) != 0 { puts(b"gkfx: pipe failed\n\0".as_ptr()); return false; }
    GK2_PIPE_W = fds[1];
    let sub = syscall(gk2nr::PRCTL, 36i64, 1i64, 0i64, 0i64, 0i64); // PR_SET_CHILD_SUBREAPER
    let victim = fork();
    if victim == 0 {
        close(fds[0]);
        let mut t: pthread_t = core::ptr::null_mut();
        if pthread_create(&mut t, core::ptr::null(), gk2_thread, core::ptr::null_mut()) != 0 { exit(2); }
        usleep(300_000); // T is inside exit() by now (held 600 ms)
        exit(0); // exit_group while T is mid-exit
    }
    close(fds[1]);
    let mut info = [0i32; 2];
    let got = read(fds[0], info.as_mut_ptr() as *mut u8, 8);
    let (tid, child) = (info[0], info[1]);
    let pidfd = syscall(GK2_PIDFD_OPEN, victim as i64, 0i64);
    let mut armed = false;
    let fd = open(b"/proc/leandros_asfree\0".as_ptr(), 1);
    if fd >= 0 {
        let mut cmd = [0u8; 40];
        let pre = b"exithold ";
        cmd[..pre.len()].copy_from_slice(pre);
        let mut p = pre.len();
        let mut digits = [0u8; 12]; let mut n = 0; let mut v = victim as u32;
        while v > 0 { digits[n] = b'0' + (v % 10) as u8; v /= 10; n += 1; }
        while n > 0 { n -= 1; cmd[p] = digits[n]; p += 1; }
        let post = b" 600000";
        cmd[p..p + post.len()].copy_from_slice(post);
        p += post.len();
        armed = write(fd, cmd.as_ptr(), p) == p as isize;
        close(fd);
    }
    // pidfd wake: poll(pidfd, POLLIN) from outside while the group dies mid-exit.
    let mut pollin = false;
    if pidfd >= 0 {
        #[repr(C)] struct PollFd { fd: i32, events: i16, revents: i16 }
        let mut pf = PollFd { fd: pidfd as i32, events: 1, revents: 0 };
        #[cfg(target_arch = "x86_64")]
        let r = syscall(gk2nr::POLL, &mut pf as *mut PollFd as i64, 1i64, 4000i64);
        #[cfg(target_arch = "aarch64")]
        let r = { let ts = [4u64, 0u64]; syscall(gk2nr::POLL, &mut pf as *mut PollFd as i64, 1i64, ts.as_ptr() as i64, 0i64, 0i64) };
        pollin = r == 1 && (pf.revents & 1) != 0;
    }
    let (mut sv, mut sc) = (-1i32, -1i32);
    waitpid(victim, &mut sv, 0);
    // clear_comm: T's tid has no /proc entry once its group is dead and reaped,
    // and its comm entry is gone: clone3 set_tid can reuse the tid, and the new
    // process (no PR_SET_NAME of its own) must not read T's stale name.
    let mut tid_gone = tid > 0 && !path_exists(b"/proc/", tid, b"/comm", 0, b"\0")
        && !path_exists(b"/proc/", victim, b"/task/", tid, b"/comm\0");
    let mut comm_clear = false;
    {
        let tids = [tid as i64];
        let mut ca = [0u64; 11]; // struct clone_args: set_tid at 64, set_tid_size at 72
        ca[4] = 17; // exit_signal = SIGCHLD
        ca[8] = tids.as_ptr() as u64;
        ca[9] = 1;
        let r = syscall(435i64, ca.as_ptr() as i64, 88i64);
        if r == 0 {
            // Reused tid: report this process's comm through the exit status.
            let mut b = [0u8; 32];
            let f = open(b"/proc/self/comm\0".as_ptr(), 0);
            let n = if f >= 0 { read(f, b.as_mut_ptr(), 31) } else { -1 };
            let stale = n >= 10 && &b[..10] == b"gkfxthread";
            exit(if n > 0 && !stale { 0 } else { 3 });
        }
        if r > 0 {
            let mut cs = -1i32;
            waitpid(r as i32, &mut cs, 0);
            comm_clear = cs == 0;
            ll_print(b"gkfx reuse_tid_ok=", (r == tid as i64) as i64);
        } else {
            ll_print(b"gkfx clone3_set_tid_errno=", -(r as i64));
        }
    }
    tid_gone = tid_gone && comm_clear;
    // thread_children_on_exit: the dead thread's child is waitable here (subreaper).
    let wc = waitpid(child, &mut sc, 0);
    let children_ok = wc == child && (sc & 0x7f) == 0 && ((sc >> 8) & 0xff) == 42;
    ll_print(b"gkfx armed=", armed as i64);
    ll_print(b"gkfx subreaper_rc=", sub as i64 + 1);
    ll_print(b"gkfx pidfd_pollin=", pollin as i64);
    ll_print(b"gkfx tid_gone=", tid_gone as i64);
    ll_print(b"gkfx child_waitable=", children_ok as i64);
    let ok = got == 8 && sub == 0 && armed && sv == 0 && pollin && tid_gone && children_ok;
    puts(if ok { b"gkfx: PASS\n\0".as_ptr() } else { b"gkfx: FAIL\n\0".as_ptr() });
    ok
}
