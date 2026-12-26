//! What is due at the return to user mode is done then, not at the next timer interrupt (10 ms): signals for a thread
//! that computes on another CPU, all pending signals at one return, what the restored mask of sigsuspend lets through,
//! the rseq CPU number at the first return of a child, and the switch to a real-time thread woken on the own CPU.

use crate::sys::*;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering::SeqCst};

/// Well under a tick and well above an interrupt between two CPUs of a loaded virtual machine.
const LATE_NS: u64 = 1_500_000;

/// What the processes of a case share.
#[repr(C)]
struct Shared { ready: AtomicU32, count: AtomicU32, at: AtomicU64, order: AtomicU32, sent: AtomicU64 }
static SH: AtomicU64 = AtomicU64::new(0);
fn sh() -> &'static Shared { unsafe { &*(SH.load(SeqCst) as *const Shared) } }
/// A fresh zeroed shared page as `sh()`.
fn new_shared() -> bool {
    let p = unsafe {
        libc::mmap(std::ptr::null_mut(), 4096, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED | libc::MAP_ANONYMOUS, -1, 0)
    };
    if p == libc::MAP_FAILED { return false; }
    SH.store(p as u64, SeqCst);
    true
}
fn free_shared() { unsafe { libc::munmap(SH.swap(0, SeqCst) as *mut c_void, 4096); } }

fn now_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}
fn affinity(m: u64) -> bool { unsafe { libc::syscall(libc::SYS_sched_setaffinity, 0usize, 8usize, &m as *const u64) == 0 } }
/// The first two CPUs this process may use.
fn two_cpus() -> Option<(u64, u64)> {
    let mut m = 0u64;
    if unsafe { libc::syscall(libc::SYS_sched_getaffinity, 0usize, 8usize, &mut m as *mut u64) } <= 0 { return None; }
    let a = m & m.wrapping_neg();
    let b = (m & !a) & (m & !a).wrapping_neg();
    (a != 0 && b != 0).then_some((a, b))
}
fn wait_for(ms: i64, mut f: impl FnMut() -> bool) -> bool {
    let end = now_ms() + ms;
    while !f() { if now_ms() > end { return false; } usleep(200); }
    true
}
fn handle(sig: c_int, f: extern "C" fn(c_int)) {
    unsafe {
        let mut a: libc::sigaction = zeroed();
        a.sa_sigaction = f as *const () as usize;
        libc::sigaction(sig, &a, std::ptr::null_mut());
    }
}
fn set_of(sigs: &[c_int]) -> libc::sigset_t {
    unsafe {
        let mut s: libc::sigset_t = zeroed();
        libc::sigemptyset(&mut s);
        for &x in sigs { libc::sigaddset(&mut s, x); }
        s
    }
}
fn end_child(p: pid_t) { unsafe { libc::kill(p, libc::SIGKILL); } waitpid(p, None, 0); }
fn median(v: &mut [u64]) -> u64 { v.sort_unstable(); v[v.len() / 2] }

extern "C" fn stamp(_s: c_int) { sh().at.store(now_ns(), SeqCst); sh().count.fetch_add(1, SeqCst); }
/// The order in which handlers run, one decimal digit each.
extern "C" fn note_order(s: c_int) {
    let d = if s == libc::SIGUSR1 { 1 } else { 2 };
    let o = sh().order.load(SeqCst);
    sh().order.store(o * 10 + d, SeqCst);
}

/// A signal for a thread that runs in user mode on another CPU: how long until its handler runs.
pub fn ret_signal_user_mode() {
    for (n, thread) in [("ret_signal_kill", false), ("ret_signal_tgkill", true)] {
        let Some((a, b)) = two_cpus() else { skip(n, "(one CPU)"); continue };
        if !new_shared() { fail!(n, "mmap: {}", strerror(errno())); continue; }
        let p = fork();
        if p == 0 {
            handle(libc::SIGUSR1, stamp);
            if !affinity(b) { exit_(3); }
            alarm(60);
            sh().ready.store(1, SeqCst);
            loop { std::hint::spin_loop(); }
        }
        let mut old = 0u64;
        unsafe { libc::syscall(libc::SYS_sched_getaffinity, 0usize, 8usize, &mut old as *mut u64); }
        affinity(a);
        let mut lat = Vec::new();
        if p > 0 && wait_for(5000, || sh().ready.load(SeqCst) == 1) {
            usleep(20_000);
            for i in 0..41u32 {
                // Not in step with the tick.
                usleep(3_000 + 700 * (i % 5));
                let t0 = now_ns();
                let r = unsafe {
                    if thread { libc::syscall(libc::SYS_tgkill, p, p, libc::SIGUSR1) as c_int } else { libc::kill(p, libc::SIGUSR1) }
                };
                if r != 0 || !wait_for(2000, || sh().count.load(SeqCst) == i + 1) { break; }
                lat.push(sh().at.load(SeqCst).saturating_sub(t0));
            }
        }
        affinity(old);
        if p > 0 { end_child(p); }
        free_shared();
        if lat.len() < 41 { fail!(n, "only {} of 41 signals arrived", lat.len()); continue; }
        let m = median(&mut lat);
        say!("  {}: median {} us, max {} us\n", n, m / 1000, lat[40] / 1000);
        if m < LATE_NS { pass(n); } else { fail!(n, "median {} us from kill to handler", m / 1000); }
    }
}

/// Two signals pending when both are unblocked: both frames are there before user code goes on, so the handler of the
/// second runs first. (With one frame per return the first handler would end before the second starts.)
pub fn ret_two_signals() {
    let n = "ret_two_signals";
    if !new_shared() { fail!(n, "mmap: {}", strerror(errno())); return; }
    let st = in_child(|| unsafe {
        handle(libc::SIGUSR1, note_order);
        handle(libc::SIGUSR2, note_order);
        let both = set_of(&[libc::SIGUSR1, libc::SIGUSR2]);
        // Each handler once before: a page fault in the first one would be a return to user mode of its own.
        libc::raise(libc::SIGUSR1);
        libc::raise(libc::SIGUSR2);
        sh().order.store(0, SeqCst);
        libc::sigprocmask(libc::SIG_BLOCK, &both, std::ptr::null_mut());
        libc::raise(libc::SIGUSR1);
        libc::kill(getpid(), libc::SIGUSR2);
        libc::sigprocmask(libc::SIG_UNBLOCK, &both, std::ptr::null_mut());
        0
    }, 10000);
    let o = sh().order.load(SeqCst);
    free_shared();
    // SIGUSR1 has the lower number and is taken first, so its frame lies below that of SIGUSR2.
    if exited_ok(st) && o == 21 { pass(n); } else { fail!(n, "status {} order {} (want 21)", hx(st as u32 as u64), o); }
}

/// SIGUSR2 is blocked by the mask of a sigsuspend only, which a stop and a continue interrupt: its handler runs under the
/// mask that comes back, and then the sigsuspend goes on waiting.
pub fn ret_sigsuspend_mask() {
    let n = "ret_sigsuspend_mask";
    if !new_shared() { fail!(n, "mmap: {}", strerror(errno())); return; }
    let p = fork();
    if p == 0 {
        handle(libc::SIGUSR1, note_order);
        handle(libc::SIGUSR2, note_order);
        alarm(30);
        sh().ready.store(1, SeqCst);
        unsafe { libc::sigsuspend(&set_of(&[libc::SIGUSR2])); }
        exit_(7);
    }
    let mut why = "child not ready";
    let mut st = 0;
    if p > 0 && wait_for(5000, || sh().ready.load(SeqCst) == 1 && proc_state(p).0 == 'S') {
        unsafe {
            libc::kill(p, libc::SIGUSR2);
            libc::kill(p, libc::SIGSTOP);
        }
        waitpid(p, Some(&mut st), libc::WUNTRACED);
        let early = sh().order.load(SeqCst);
        unsafe { libc::kill(p, libc::SIGCONT); }
        why = if !libc::WIFSTOPPED(st) { "not stopped" }
            else if early != 0 { "handler ran under the mask that blocks it" }
            else if !wait_for(2000, || sh().order.load(SeqCst) == 2) { "handler did not run after the continue" }
            else if !wait_for(2000, || proc_state(p).0 == 'S') { "sigsuspend did not go on" }
            else {
                unsafe { libc::kill(p, libc::SIGUSR1); }
                if waitpid_ms(p, &mut st, 5000) && wifexited(st) && wexitstatus(st) == 7 && sh().order.load(SeqCst) == 21 { "" }
                else { "SIGUSR1 did not end it" }
            };
    }
    if !why.is_empty() && p > 0 { end_child(p); }
    free_shared();
    if why.is_empty() { pass(n); } else { fail!(n, "{} (status {})", why, hx(st as u32 as u64)); }
}
fn waitpid_ms(p: pid_t, st: &mut c_int, ms: i64) -> bool { wait_for(ms, || waitpid(p, Some(st), libc::WNOHANG) == p) }

/// A real-time thread woken by a fair one on the same CPU runs before the fair one goes on in user mode. Needs `sched.rt=1`.
pub fn ret_rt_wake() {
    let n = "ret_rt_wake";
    if !new_shared() { fail!(n, "mmap: {}", strerror(errno())); return; }
    static P: [AtomicI32; 2] = [AtomicI32::new(-1), AtomicI32::new(-1)];
    let Some(fd) = pipe() else { fail!(n, "pipe: {}", strerror(errno())); return };
    P[0].store(fd[0], SeqCst); P[1].store(fd[1], SeqCst);
    let mut old = 0u64;
    unsafe { libc::syscall(libc::SYS_sched_getaffinity, 0usize, 8usize, &mut old as *mut u64); }
    affinity(old & old.wrapping_neg());
    let p = fork();
    if p == 0 {
        alarm(60);
        let prio = 10i32;
        if unsafe { libc::syscall(libc::SYS_sched_setscheduler, 0, libc::SCHED_FIFO, &prio as *const i32) } != 0 { exit_(3); }
        sh().ready.store(1, SeqCst);
        let mut b = [0u8; 1];
        while read_fd(P[0].load(SeqCst), &mut b) == 1 { stamp(0); }
        exit_(4);
    }
    let mut lat = Vec::new();
    if p > 0 && wait_for(5000, || sh().ready.load(SeqCst) == 1) {
        for i in 0..41u32 {
            // The reader sleeps again, and the tick is somewhere else each time.
            usleep(3_000 + 700 * (i % 5));
            sh().sent.store(now_ns(), SeqCst);
            write_fd(fd[1], b"x");
            // User mode only: this CPU is the reader's too.
            let end = now_ns() + 1_000_000_000;
            while sh().count.load(SeqCst) != i + 1 && now_ns() < end { std::hint::spin_loop(); }
            if sh().count.load(SeqCst) != i + 1 { break; }
            lat.push(sh().at.load(SeqCst).saturating_sub(sh().sent.load(SeqCst)));
        }
    }
    let mut st = 0;
    let gone = p > 0 && waitpid(p, Some(&mut st), libc::WNOHANG) == p;
    if p > 0 && !gone { end_child(p); }
    affinity(old);
    close(fd[0]); close(fd[1]);
    free_shared();
    if gone { fail!(n, "reader ended, status {}", hx(st as u32 as u64)); return; }
    if lat.len() < 41 { fail!(n, "only {} of 41 wakes", lat.len()); return; }
    let m = median(&mut lat);
    say!("  {}: median {} us, max {} us\n", n, m / 1000, lat[40] / 1000);
    if m < LATE_NS { pass(n); } else { fail!(n, "median {} us from the wake to the real-time thread", m / 1000); }
}

/// The cases that need no option of the kernel.
pub fn all() {
    ret_signal_user_mode();
    ret_two_signals();
    ret_sigsuspend_mask();
    crate::rseq::rseq_fork_cpu();
}
