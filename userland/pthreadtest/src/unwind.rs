//! Threads killed in the middle of a system call must give back what the call held (`pthreadtest killunwind`).
//!
//! Eight threads sleep in poll() on 1000 descriptors each; the kernel keeps an array for them on its heap, owned by the
//! sleeping call. Then the process ends: SIGKILL, exit_group, execve by the leader, execve by another thread. The live
//! kernel objects of that size (`/proc/kmemstat`, `heap` lines) must be as many as before.
//!
//! With `sched.killunwind=0` the killer frees the sleepers' kernel stacks where they are and the arrays leak: about seven
//! per process. The test sees that first (a kernel without `/proc/leandros_killunwind` always works like that, and fails the
//! test there), then switches the mode on for the real check and back at the end.
//!
//! Then the wait status of processes that end in other ways, with threads that run in user mode, are stopped, or outlive the
//! leader. Then kill -9 of a process that waits for its vfork child, which used to ignore it. This holds in either mode.
//!
//! Last, an execve that meets a thread inside its own `exit()` (held there by `exithold` of `/proc/leandros_asfree`): one
//! that a SIGKILL beats meanwhile leaves no descriptor of a thread it had already removed, and one that takes over a leader
//! lets that leader finish.

use super::*;
use super::killwait::{counter, lines, num, wait_ms};

#[cfg(target_arch = "x86_64")]
mod nr { pub const KILL: i64 = 62; pub const CLONE: i64 = 56; pub const EXECVE: i64 = 59; pub const EXIT: i64 = 60; pub const EXIT_GROUP: i64 = 231; pub const UNSHARE: i64 = 272; }
#[cfg(target_arch = "aarch64")]
mod nr { pub const KILL: i64 = 129; pub const CLONE: i64 = 220; pub const EXECVE: i64 = 221; pub const EXIT: i64 = 93; pub const EXIT_GROUP: i64 = 94; pub const UNSHARE: i64 = 97; }

const CTL: &[u8] = b"/proc/leandros_killunwind\0";
const THREADS: usize = 8;
const FDS: usize = 1000;
const ROUNDS: usize = 5;
const EXEC_STATUS: i32 = 7;

#[repr(C)]
#[derive(Clone, Copy)]
struct PollFd { fd: i32, events: i16, revents: i16 }

static mut QUIET_FD: i32 = -1; // the read end of a pipe nobody writes to
static mut READY_FD: i32 = -1; // one byte per thread about to sleep
static mut SETS: [[PollFd; FDS]; THREADS] = [[PollFd { fd: -1, events: 1, revents: 0 }; FDS]; THREADS];

unsafe fn sleep_in_poll(i: usize) {
    let set = (core::ptr::addr_of_mut!(SETS) as *mut [PollFd; FDS]).add(i) as *mut PollFd;
    for k in 0..FDS { (*set.add(k)).fd = QUIET_FD; }
    write(READY_FD, b"r".as_ptr(), 1);
    #[cfg(target_arch = "x86_64")]
    syscall(gk2nr::POLL, set as i64, FDS as i64, -1i64);
    #[cfg(target_arch = "aarch64")]
    syscall(gk2nr::POLL, set as i64, FDS as i64, 0i64, 0i64, 0i64);
}

extern "C" fn poller(arg: *mut c_void) -> *mut c_void {
    unsafe { sleep_in_poll(arg as usize); }
    core::ptr::null_mut()
}

unsafe fn exec_self() {
    let argv = [b"pthreadtest\0".as_ptr(), b"killunwind_exec\0".as_ptr(), core::ptr::null()];
    let envp = [core::ptr::null::<u8>()];
    syscall(nr::EXECVE, b"/bin/pthreadtest\0".as_ptr() as i64, argv.as_ptr() as i64, envp.as_ptr() as i64);
    exit(9);
}

extern "C" fn late_exec(_arg: *mut c_void) -> *mut c_void {
    unsafe { usleep(400_000); exec_self(); }
    core::ptr::null_mut()
}

/// Live kernel objects of 32 to 64 KiB (the poll arrays take 48 bytes for each descriptor).
unsafe fn live() -> i64 {
    let mut sum = 0;
    let ok = lines(b"/proc/kmemstat\0", |l| {
        let Some(r) = l.strip_prefix(b"heap ") else { return };
        let Some(sp) = r.iter().position(|&c| c == b' ') else { return };
        if (32 * 1024..=64 * 1024).contains(&num(r)) { sum += num(&r[sp + 1..]); }
    });
    if ok { sum } else { -1 }
}

unsafe fn mode_is_on() -> bool {
    let mut on = false;
    lines(CTL, |l| on |= l == b"mode on");
    on
}

unsafe fn set_mode(on: bool) -> bool {
    let fd = open(CTL.as_ptr(), 1);
    if fd < 0 { return false; }
    let m: &[u8] = if on { b"on" } else { b"off" };
    let r = write(fd, m.as_ptr(), m.len());
    close(fd);
    r == m.len() as isize
}

#[derive(Clone, Copy, PartialEq)]
enum End { Kill, ExitGroup, ExecLeader, ExecThread }

/// One process with `THREADS` sleepers, ended by `how`. Its exit status must be right, and it must be gone soon.
unsafe fn round(how: End) -> bool {
    let (mut quiet, mut ready) = ([0i32; 2], [0i32; 2]);
    if syscall(gk2nr::PIPE2, quiet.as_mut_ptr() as i64, 0i64) != 0 { return false; }
    if syscall(gk2nr::PIPE2, ready.as_mut_ptr() as i64, 0i64) != 0 { return false; }
    let child = fork();
    if child == 0 {
        QUIET_FD = quiet[0];
        READY_FD = ready[1];
        let mut t: pthread_t = core::ptr::null_mut();
        // The leader sleeps too, unless it is the one that ends the process.
        let leader_sleeps = matches!(how, End::Kill | End::ExecThread);
        for i in leader_sleeps as usize..THREADS {
            if pthread_create(&mut t, core::ptr::null(), poller, i as *mut c_void) != 0 { exit(2); }
        }
        if how == End::ExecThread && pthread_create(&mut t, core::ptr::null(), late_exec, core::ptr::null_mut()) != 0 { exit(2); }
        if leader_sleeps { sleep_in_poll(0); }
        usleep(400_000);
        if how == End::ExecLeader { exec_self(); }
        exit(EXEC_STATUS);
    }
    close(quiet[0]); close(ready[1]);
    let (mut n, mut b) = (0, [0u8; 1]);
    while n < THREADS && read(ready[0], b.as_mut_ptr(), 1) == 1 { n += 1; }
    usleep(100_000); // they are asleep by now
    if how == End::Kill { syscall(nr::KILL, child as i64, 9i64); }
    let mut st = -1;
    let t = wait_ms(child, &mut st, 5_000);
    if t < 0 { ll_print(b"killunwind not_gone_after_ms=", 5_000); syscall(nr::KILL, child as i64, 9i64); waitpid(child, &mut st, 0); }
    close(quiet[1]); close(ready[0]);
    let want = if how == End::Kill { 9 } else { EXEC_STATUS << 8 };
    if st != want { ll_print(b"killunwind status=", st as i64); }
    n == THREADS && t >= 0 && st == want
}

/// Objects left behind by `ROUNDS` processes ended by `how`.
unsafe fn leaked(how: End, ok: &mut bool) -> i64 {
    *ok &= round(how); // whatever is allocated once
    usleep(200_000);
    let before = live();
    for _ in 0..ROUNDS { *ok &= round(how); }
    usleep(200_000);
    let after = live();
    *ok &= before >= 0;
    after - before
}

unsafe fn test_leak() -> bool {
    let all: [(End, &[u8]); 4] = [(End::Kill, b"killunwind leaked_by_kill="), (End::ExitGroup, b"killunwind leaked_by_exit_group="),
                                  (End::ExecLeader, b"killunwind leaked_by_exec="), (End::ExecThread, b"killunwind leaked_by_thread_exec=")];
    let was_on = mode_is_on();
    let mut ok = true;
    let can = set_mode(false);
    let off = leaked(End::Kill, &mut ok);
    ll_print(b"killunwind leaked_with_mode_off=", off);
    // The control: if this shows no leak, the check below proves nothing.
    ok &= off >= (ROUNDS * THREADS / 2) as i64;
    if !can || !set_mode(true) {
        puts(b"killunwind: this kernel cannot let killed threads unwind\n\0".as_ptr());
        return report(b"killunwind_leak\0", false);
    }
    let blocked = counter(CTL, b"in_place_blocked");
    for (how, tag) in all {
        let n = leaked(how, &mut ok);
        ll_print(tag, n);
        // Other programs own a few objects of this size too.
        ok &= n <= 2;
    }
    let blocked = counter(CTL, b"in_place_blocked") - blocked;
    ll_print(b"killunwind reaped_blocked=", blocked);
    ll_print(b"killunwind longest_kill_us=", counter(CTL, b"longest_kill_us"));
    set_mode(was_on);
    report(b"killunwind_leak\0", ok && blocked == 0)
}

extern "C" fn spinner(_arg: *mut c_void) -> *mut c_void { loop { core::hint::spin_loop(); } }

extern "C" fn late_exit(_arg: *mut c_void) -> *mut c_void {
    unsafe { usleep(200_000); syscall(nr::EXIT_GROUP, EXIT_CODE); }
    core::ptr::null_mut()
}

const EXIT_CODE: i64 = 11;
const SIGSTOP: i64 = 19;

/// poll() on nothing for `ms` milliseconds.
unsafe fn short_poll(ms: i64) {
    #[cfg(target_arch = "x86_64")]
    syscall(gk2nr::POLL, 0i64, 0i64, ms);
    #[cfg(target_arch = "aarch64")]
    { let ts = [0i64, ms * 1_000_000]; syscall(gk2nr::POLL, 0i64, 0i64, ts.as_ptr() as i64, 0i64, 0i64); }
}

static GO: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static mut CRASH_US: u32 = 0;

unsafe fn wait_go() {
    while !GO.load(core::sync::atomic::Ordering::Acquire) { core::hint::spin_loop(); }
}

extern "C" fn crasher(_arg: *mut c_void) -> *mut c_void {
    unsafe {
        wait_go();
        for _ in 0..CRASH_US * 50 { core::hint::spin_loop(); }
        core::ptr::write_volatile(8 as *mut u8, 1);
    }
    core::ptr::null_mut()
}

const EXEC_CRASH: u32 = 40;

/// A thread faults while the leader calls execve and others sleep: either the new image runs, or SIGSEGV ends the process.
/// It must never stay behind with its sleepers.
unsafe fn test_exec_crash() -> bool {
    let was_on = mode_is_on();
    let mut ok = set_mode(true);
    let (mut execs, mut crashes) = (0, 0);
    for k in 0..EXEC_CRASH {
        let child = fork();
        if child == 0 {
            CRASH_US = k * 5;
            let mut t: pthread_t = core::ptr::null_mut();
            for i in 0..5 {
                let f = if i == 0 { crasher } else { long_sleeper };
                if pthread_create(&mut t, core::ptr::null(), f, core::ptr::null_mut()) != 0 { exit(2); }
            }
            usleep(20_000);
            GO.store(true, core::sync::atomic::Ordering::Release);
            exec_self();
        }
        let mut st = -1;
        let t = wait_ms(child, &mut st, 5_000);
        if t < 0 { syscall(nr::KILL, child as i64, 9i64); waitpid(child, &mut st, 0); }
        if t >= 0 && st == EXEC_STATUS << 8 { execs += 1; }
        else if t >= 0 && st & 0x7f == 11 { crashes += 1; }
        else { ok = false; ll_print(b"killunwind exec_crash_round=", k as i64); ll_print(b"killunwind status=", st as i64); }
    }
    set_mode(was_on);
    ll_print(b"killunwind exec_crash_execs=", execs);
    ll_print(b"killunwind exec_crash_crashes=", crashes);
    report(b"killunwind_exec_crash\0", ok)
}

/// One process of a few threads that ends as `how` says: 0 = its leader ends first, then a thread calls exit_group; 1 = its
/// leader ends first, then SIGKILL; 2 = SIGKILL while its threads run in user mode; 3 = SIGKILL while it is stopped;
/// 4 = SIGTERM while its threads run in user mode; 5, 6 = SIGKILL while its leader calls poll() in a loop (without a timeout,
/// or for 1 ms each) and the others sleep: the signal goes to a sleeper, and the leader must notice too.
/// Its wait status must be the process's, not the one of a single thread.
unsafe fn status_round(how: i32) -> bool {
    let child = fork();
    if child == 0 {
        let mut t: pthread_t = core::ptr::null_mut();
        for i in 0..3 {
            let f = if how == 0 && i == 0 { late_exit } else if how >= 5 { long_sleeper } else { spinner };
            if pthread_create(&mut t, core::ptr::null(), f, core::ptr::null_mut()) != 0 { exit(2); }
        }
        if how < 2 { syscall(nr::EXIT, 3i64); }
        while how >= 5 { short_poll(how as i64 - 5); }
        loop { usleep(100_000); }
    }
    if how > 0 {
        usleep(300_000);
        if how == 3 { syscall(nr::KILL, child as i64, SIGSTOP); usleep(100_000); }
        syscall(nr::KILL, child as i64, if how == 4 { 15i64 } else { 9 });
    }
    let mut st = -1;
    let t = wait_ms(child, &mut st, 5_000);
    if t < 0 { syscall(nr::KILL, child as i64, 9i64); waitpid(child, &mut st, 0); }
    let want = match how { 0 => (EXIT_CODE as i32) << 8, 4 => 15, _ => 9 };
    if t < 0 || st != want { ll_print(b"killunwind round=", how as i64); ll_print(b"killunwind status=", st as i64); }
    t >= 0 && st == want
}

unsafe fn test_status() -> bool {
    let was_on = mode_is_on();
    let mut ok = set_mode(true);
    for how in 0..7 { for _ in 0..5 { ok &= status_round(how); } }
    set_mode(was_on);
    report(b"killunwind_status\0", ok)
}

const MANY: i32 = 5_000;
/// Fewer threads than this (memory, limits) prove nothing.
const MANY_MIN: i32 = 1_000;
const MANY_MS: i64 = 20_000;

extern "C" {
    fn pthread_attr_init(a: *mut u64) -> i32;
    fn pthread_attr_setstacksize(a: *mut u64, n: usize) -> i32;
}

extern "C" fn long_sleeper(_arg: *mut c_void) -> *mut c_void { loop { unsafe { usleep(1_000_000_000); } } }

/// SIGKILL of a process with thousands of sleeping threads: all gone soon.
unsafe fn test_many() -> bool {
    let was_on = mode_is_on();
    let on = set_mode(true);
    let mut p = [0i32; 2];
    if syscall(gk2nr::PIPE2, p.as_mut_ptr() as i64, 0i64) != 0 { return report(b"killunwind_many\0", false); }
    let child = fork();
    if child == 0 {
        let mut attr = [0u64; 16]; // larger than musl's pthread_attr_t
        pthread_attr_init(attr.as_mut_ptr());
        pthread_attr_setstacksize(attr.as_mut_ptr(), 16 * 1024);
        let mut t: pthread_t = core::ptr::null_mut();
        let mut n = 0i32;
        while n < MANY && pthread_create(&mut t, attr.as_ptr() as *const _, long_sleeper, core::ptr::null_mut()) == 0 { n += 1; }
        write(p[1], n.to_ne_bytes().as_ptr(), 4);
        loop { usleep(100_000_000); }
    }
    close(p[1]);
    let mut b = [0u8; 4];
    let n = if read(p[0], b.as_mut_ptr(), 4) == 4 { i32::from_ne_bytes(b) } else { -1 };
    close(p[0]);
    usleep(500_000);
    syscall(nr::KILL, child as i64, 9i64);
    let mut st = -1;
    let ms = wait_ms(child, &mut st, MANY_MS);
    if ms < 0 { waitpid(child, &mut st, 0); }
    ll_print(b"killunwind many_threads=", n as i64);
    ll_print(b"killunwind many_gone_after_ms=", ms);
    set_mode(was_on);
    report(b"killunwind_many\0", on && n >= MANY_MIN && ms >= 0 && st == 9)
}

/// kill -9 of a process that waits for its vfork child: gone at once, while the child lives on.
unsafe fn test_vfork() -> bool {
    let parent = fork();
    if parent == 0 {
        // CLONE_VFORK | SIGCHLD without CLONE_VM: the child may use the same stack addresses.
        if syscall(nr::CLONE, 0x4011i64, 0i64, 0i64, 0i64, 0i64) == 0 { usleep(4_500_000); exit(0); }
        exit(3);
    }
    usleep(300_000);
    syscall(nr::KILL, parent as i64, 9i64);
    let mut st = -1;
    let t = wait_ms(parent, &mut st, 3_000);
    if t < 0 { waitpid(parent, &mut st, 0); }
    report(b"killunwind_vfork\0", t >= 0 && st == 9)
}

/// Words shared by a test and its processes: 0 = a TID word (`set_tid_address`), 1 = how far the process is.
static mut SHARED: *mut u32 = core::ptr::null_mut();

unsafe fn step(v: u32) { core::ptr::write_volatile(SHARED.add(1), v); }
/// Wait until the process got to step `v`, at most 5 s.
unsafe fn wait_step(v: u32) -> bool {
    for _ in 0..500 {
        if core::ptr::read_volatile(SHARED.add(1)) >= v { return true; }
        usleep(10_000);
    }
    false
}
unsafe fn new_shared() -> bool {
    let w = mmap(core::ptr::null_mut(), 4096, 3, 0x21, -1, 0) as *mut u32; // RW, SHARED|ANON
    if w as isize == -1 { return false; }
    SHARED = w;
    core::ptr::write_volatile(w, 0x777);
    true
}

/// A thread of `pid` stays `us` inside its exit(): the first one that is not the leader, or the leader.
unsafe fn arm_hold(pid: i32, us: u32, leader: bool) -> bool {
    let mut cmd = [0u8; 48];
    let mut p = 0;
    let mut put = |s: &[u8]| for &c in s { cmd[p] = c; p += 1; };
    let dec = |mut v: u32, b: &mut [u8; 10]| -> usize { let mut k = 10; while v > 0 { k -= 1; b[k] = b'0' + (v % 10) as u8; v /= 10; } k };
    let mut b = [0u8; 10];
    put(b"exithold ");
    let k = dec(pid as u32, &mut b); put(&b[k..]);
    put(b" ");
    let k = dec(us, &mut b); put(&b[k..]);
    if leader { put(b" l"); }
    let fd = open(b"/proc/leandros_asfree\0".as_ptr(), 1);
    if fd < 0 { return false; }
    let r = write(fd, cmd.as_ptr(), p);
    close(fd);
    r == p as isize
}

/// Runs in user mode with a descriptor table of its own, the only one that still names the write end of the test's pipe.
extern "C" fn own_table(_arg: *mut c_void) -> *mut c_void {
    unsafe {
        if syscall(nr::UNSHARE, 0x400i64) != 0 { exit(4); }
        step(1);
    }
    loop { core::hint::spin_loop(); }
}

extern "C" fn exits_when_armed(_arg: *mut c_void) -> *mut c_void {
    unsafe {
        while core::ptr::read_volatile(SHARED.add(1)) < 3 { usleep(5_000); }
        step(4);
        syscall(nr::EXIT, 0i64);
    }
    core::ptr::null_mut()
}

/// execve removes a thread that runs in user mode, with a descriptor table of its own, and waits for another one inside
/// `exit()`. SIGKILL comes meanwhile. The files of the removed thread are closed with the process.
unsafe fn test_exec_tables() -> bool {
    let was_on = mode_is_on();
    let mut pp = [-1i32; 2];
    let mut ok = set_mode(true) && new_shared() && syscall(gk2nr::PIPE2, pp.as_mut_ptr() as i64, 0i64) == 0;
    let [r, w] = pp;
    let child = fork();
    if child == 0 {
        close(r);
        let mut t: pthread_t = core::ptr::null_mut();
        if pthread_create(&mut t, core::ptr::null(), own_table, core::ptr::null_mut()) != 0 { exit(2); }
        if !wait_step(1) { exit(3); }
        close(w);
        if pthread_create(&mut t, core::ptr::null(), exits_when_armed, core::ptr::null_mut()) != 0 { exit(2); }
        step(2);
        if !wait_step(4) { exit(3); }
        usleep(200_000); // the thread is inside exit() by now
        step(5);
        exec_self();
    }
    close(w);
    ok &= wait_step(2) && arm_hold(child, 2_000_000, false);
    step(3);
    ok &= wait_step(5);
    usleep(300_000); // the execve waits for the thread in exit()
    syscall(nr::KILL, child as i64, 9i64);
    let mut st = -1;
    let t = wait_ms(child, &mut st, 5_000);
    // Nobody has the write end any more: end of file.
    let mut p = PollFd { fd: r, events: 1, revents: 0 };
    #[cfg(target_arch = "x86_64")]
    let n = syscall(gk2nr::POLL, &mut p as *mut PollFd as i64, 1i64, 2000i64);
    #[cfg(target_arch = "aarch64")]
    let n = { let ts = [2i64, 0i64]; syscall(gk2nr::POLL, &mut p as *mut PollFd as i64, 1i64, ts.as_ptr() as i64, 0i64, 0i64) };
    close(r);
    set_mode(was_on);
    ll_print(b"killunwind exec_tables_status=", st as i64);
    ll_print(b"killunwind exec_tables_revents=", p.revents as i64);
    report(b"killunwind_exec_tables\0", ok && t >= 0 && st == 9 && n == 1 && p.revents & 0x10 != 0)
}

extern "C" fn exec_after_leader(_arg: *mut c_void) -> *mut c_void {
    unsafe {
        if !wait_step(3) { exit(3); }
        usleep(200_000); // the leader is inside exit() by now
        exec_self();
    }
    core::ptr::null_mut()
}

/// A thread calls execve while the leader is inside its own `exit()`: the leader gets to its end first, and that clears its
/// TID word, here in shared memory.
unsafe fn test_exec_leader_exit() -> bool {
    let was_on = mode_is_on();
    let mut ok = set_mode(true) && new_shared();
    let child = fork();
    if child == 0 {
        syscall(gknr::SET_TID_ADDRESS, SHARED as i64);
        let mut t: pthread_t = core::ptr::null_mut();
        if pthread_create(&mut t, core::ptr::null(), exec_after_leader, core::ptr::null_mut()) != 0 { exit(2); }
        step(1);
        if !wait_step(2) { exit(3); }
        step(3);
        syscall(nr::EXIT, 0i64);
    }
    ok &= wait_step(1) && arm_hold(child, 1_000_000, true);
    step(2);
    let mut st = -1;
    let t = wait_ms(child, &mut st, 5_000);
    if t < 0 { syscall(nr::KILL, child as i64, 9i64); waitpid(child, &mut st, 0); }
    set_mode(was_on);
    let word = core::ptr::read_volatile(SHARED);
    ll_print(b"killunwind exec_leader_exit_status=", st as i64);
    ll_print(b"killunwind exec_leader_exit_word=", word as i64);
    report(b"killunwind_exec_leader_exit\0", ok && t >= 0 && st == EXEC_STATUS << 8 && word == 0)
}

pub unsafe fn test_killunwind() -> bool {
    let a = test_leak();
    let b = test_status();
    let c = test_vfork();
    let d = test_many();
    let e = test_exec_crash();
    let f = test_exec_tables();
    let g = test_exec_leader_exit();
    a && b && c && d && e && f && g
}

pub fn exec_status() -> i32 { EXEC_STATUS }
