//! timertest — standalone regression coverage for former work-tracker Phase 8 (POSIX
//! Timers): timer_create/settime/gettime/delete/getoverrun, setitimer/
//! getitimer, alarm(), and real end-to-end SIGALRM delivery.
//!
//! Initializes via musl crt1 -> main (same as pthreadtest) so TLS is set up
//! properly — errno and the sigaction SA_RESTORER trampoline both need it.
//!
//! Each check prints "<name>: PASS" or "<name>: FAIL" to stdout (serial
//! console); `timer_main` returns the number of failures as the exit code.

#![no_std]
#![no_main]
#![feature(c_variadic)]
#![allow(non_camel_case_types)]

#[path = "../../muslrt/rt.rs"]
mod rt;
#[allow(unused_imports)]
use rt::syscall;

use core::ffi::c_void;
use core::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

mod posixtime;
mod timex;

type c_int = i32;
type c_long = i64;
type time_t = i64;
type clockid_t = c_int;
type timer_t = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct timespec {
    pub tv_sec: time_t,
    pub tv_nsec: c_long,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct itimerspec {
    pub it_interval: timespec,
    pub it_value: timespec,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct timeval {
    pub tv_sec: time_t,
    pub tv_usec: time_t,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct itimerval {
    pub it_interval: timeval,
    pub it_value: timeval,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union sigval {
    pub sival_int: c_int,
    pub sival_ptr: *mut c_void,
}

/// Matches musl's `#[cfg(any(target_os = "linux", target_os = "leandros"))]`
/// layout in header/signal/mod.rs exactly (64 bytes on 64-bit).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct sigevent {
    pub sigev_value: sigval,
    pub sigev_signo: c_int,
    pub sigev_notify: c_int,
    pub sigev_notify_thread_id: c_int,
    pub __unused1: [c_int; 11],
}

pub type sigset_t = u64;

#[repr(C)]
pub struct sigaction {
    pub sa_handler: Option<extern "C" fn(c_int)>,
    pub sa_mask: sigset_t,
    pub _mask_pad: [u64; 15], // musl sigset_t is 1024 bits
    pub sa_flags: c_int,
    pub sa_restorer: Option<unsafe extern "C" fn()>,
}

const SIGEV_SIGNAL: c_int = 0;
const SIGEV_THREAD_ID: c_int = 4;
const SIGALRM: c_int = 14;
const CLOCK_REALTIME: clockid_t = 0;
const CLOCK_MONOTONIC: clockid_t = 1;
const TICK_NS: i64 = 10_000_000; // one 100 Hz scheduler tick
const ITIMER_REAL: c_int = 0;
const EAGAIN: c_int = 11;
const MAX_TIMERS: usize = 8;

// timerfd_create/timerfd_settime have no libc C wrapper (same as
// idletest/wakepolltest) — issued via the raw `syscall` vararg thunk.
#[cfg(target_arch = "x86_64")]
mod nr {
    pub const TIMERFD_CREATE: i64 = 283;
    pub const TIMERFD_SETTIME: i64 = 286;
    pub const TIMERFD_GETTIME: i64 = 287;
    pub const FUTEX: i64 = 202;
    pub const EPOLL_CREATE1: i64 = 291;
    pub const EPOLL_WAIT: i64 = 232;
    pub const GETTIMEOFDAY: i64 = 96;
    pub const TIME: i64 = 201;
    pub const CLOCK_NANOSLEEP: i64 = 230;
    pub const PIPE2: i64 = 293;
    pub const SELECT: i64 = 23;
    pub const PSELECT6: i64 = 270;
    pub const EPOLL_PWAIT2: i64 = 441;
    pub const GETTID: i64 = 186;
    pub const CLOCK_SETTIME: i64 = 227;
    pub const ADJTIMEX: i64 = 159;
    pub const CLOCK_ADJTIME: i64 = 305;
}
#[cfg(target_arch = "aarch64")]
mod nr {
    pub const TIMERFD_CREATE: i64 = 85;
    pub const TIMERFD_SETTIME: i64 = 86;
    pub const TIMERFD_GETTIME: i64 = 87;
    pub const FUTEX: i64 = 98;
    pub const EPOLL_CREATE1: i64 = 20;
    pub const EPOLL_WAIT: i64 = 22; // epoll_pwait
    pub const GETTIMEOFDAY: i64 = 169;
    pub const TIME: i64 = -1; // no time(2) on AArch64
    pub const CLOCK_NANOSLEEP: i64 = 115;
    pub const PIPE2: i64 = 59;
    pub const SELECT: i64 = -1; // no select(2) on AArch64
    pub const PSELECT6: i64 = 72;
    pub const EPOLL_PWAIT2: i64 = 441;
    pub const GETTID: i64 = 178;
    pub const CLOCK_SETTIME: i64 = 112;
    pub const ADJTIMEX: i64 = 171;
    pub const CLOCK_ADJTIME: i64 = 266;
}

const TFD_TIMER_ABSTIME: i64 = 1;
const TFD_TIMER_CANCEL_ON_SET: i64 = 2;
const POLLIN: i16 = 0x0001;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct pollfd {
    pub fd: c_int,
    pub events: i16,
    pub revents: i16,
}

extern "C" {
    pub fn sched_setaffinity(pid: c_int, size: usize, mask: *const c_void) -> c_int;

    pub fn puts(s: *const u8) -> i32;
    pub fn write(fd: i32, buf: *const u8, count: usize) -> isize;
    pub fn read(fd: c_int, buf: *mut u8, count: usize) -> isize;
    pub fn open(path: *const u8, flags: c_int, ...) -> c_int;
    pub fn close(fd: c_int) -> c_int;
    pub fn exit(status: i32) -> !;
    pub fn __errno_location() -> *mut c_int;

    pub fn nanosleep(rqtp: *const timespec, rmtp: *mut timespec) -> c_int;
    pub fn poll(fds: *mut pollfd, nfds: u64, timeout: c_int) -> c_int;
    pub fn clock_gettime(clockid: clockid_t, tp: *mut timespec) -> c_int;
    pub fn clock_getres(clockid: clockid_t, res: *mut timespec) -> c_int;
    pub fn sigaction(sig: c_int, act: *const sigaction, oact: *mut sigaction) -> c_int;

    pub fn timer_create(clockid: clockid_t, evp: *mut sigevent, timerid: *mut timer_t) -> c_int;
    pub fn timer_settime(
        timerid: timer_t,
        flags: c_int,
        value: *const itimerspec,
        ovalue: *mut itimerspec,
    ) -> c_int;
    pub fn timer_gettime(timerid: timer_t, value: *mut itimerspec) -> c_int;
    pub fn timer_getoverrun(timerid: timer_t) -> c_int;
    pub fn timer_delete(timerid: timer_t) -> c_int;

    pub fn setitimer(which: c_int, value: *const itimerval, ovalue: *mut itimerval) -> c_int;
    pub fn getitimer(which: c_int, value: *mut itimerval) -> c_int;
    pub fn alarm(seconds: u32) -> u32;

    pub fn fork() -> c_int;
    pub fn getpid() -> c_int;
    pub fn getppid() -> c_int;
    pub fn kill(pid: c_int, sig: c_int) -> c_int;
    pub fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    pub fn _exit(status: c_int) -> !;
    pub fn pipe(fds: *mut c_int) -> c_int;
    pub fn pause() -> c_int;
    pub fn sigprocmask(how: c_int, set: *const sigset_t, oset: *mut sigset_t) -> c_int;
    pub fn sigsuspend(mask: *const sigset_t) -> c_int;
    pub fn sigwaitinfo(set: *const sigset_t, info: *mut u8) -> c_int;

    pub fn pthread_create(
        thread: *mut pthread_t,
        attr: *const c_void,
        start_routine: extern "C" fn(*mut c_void) -> *mut c_void,
        arg: *mut c_void,
    ) -> c_int;
    pub fn pthread_join(thread: pthread_t, retval: *mut *mut c_void) -> c_int;
}

pub type pthread_t = *mut c_void;

// ── Assembly entry point (identical to pthreadtest's) ───────────────────────



#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *mut *mut u8, _envp: *mut *mut u8) -> i32 {
    let mut failures = 0;

    // `timertest deadtick`: only the dead-local-tick test (needs the kernel
    // command line `timer.dead_delay=<cpu>`; run by runtests suite deadtimer).
    if argc > 1 && *(*argv.add(1)) == b'd' {
        return if test_dead_local_tick() { 0 } else { 1 };
    }

    // `timertest cputime [N]`: only cpu_time_timers, N times (flake repro loop).
    if argc > 1 && *(*argv.add(1)) == b'c' {
        let mut n = 1;
        if argc > 2 { n = 0; let mut q = *argv.add(2); while (*q).is_ascii_digit() { n = n * 10 + (*q - b'0') as usize; q = q.add(1); } }
        let mut f = 0;
        for _ in 0..n { if !posixtime::test_cpu_time_timers() { f += 1; } }
        return f;
    }

    // `timertest adjtimex`: only the calls that steer the clock.
    if argc > 1 && *(*argv.add(1)) == b'a' { return timex::all(); }

    if !test_timer_create_delete_slot_zero() { failures += 1; }
    if !test_timer_oneshot_signal_delivery() { failures += 1; }
    if !test_timer_periodic_overrun() { failures += 1; }
    if !test_timer_max_and_eagain() { failures += 1; }
    if !test_alarm_and_setitimer_no_leak() { failures += 1; }
    if !test_clock_monotonic_subtick() { failures += 1; }
    if !test_clock_monotonic_tsc_scale() { failures += 1; }
    if !test_timerfd_subtick_interval() { failures += 1; }
    if !test_timerfd_abstime_future() { failures += 1; }
    if !test_timerfd_abstime_past() { failures += 1; }
    if !test_timerfd_relative_unchanged() { failures += 1; }
    if !test_nanosleep_500us_never_early() { failures += 1; }
    if !test_futex_wait_relative_3ms() { failures += 1; }
    if !test_poll_1ms_never_early() { failures += 1; }
    if !test_epoll_wait_1ms_never_early() { failures += 1; }
    if !test_select_1ms_never_early() { failures += 1; }
    if !test_gettimeofday_matches_realtime() { failures += 1; }
    if !test_realtime_is_not_uptime() { failures += 1; }
    if !test_timerfd_realtime_vs_monotonic() { failures += 1; }
    if !test_clock_nanosleep_realtime_abstime() { failures += 1; }
    if !test_timerfd_cancel_on_set() { failures += 1; }
    if !test_timerfd_far_values() { failures += 1; }
    if !test_timerfd_create_flags() { failures += 1; }
    if !test_itimer_subtick_arms_never_early() { failures += 1; }
    if !test_alarm_wakes_pause() { failures += 1; }
    if !test_setitimer_wakes_sigsuspend() { failures += 1; }
    if !test_sigsuspend_ignored_signal_sleeps_on() { failures += 1; }
    if !test_sigsuspend_stop_cont_sleeps_on() { failures += 1; }
    if !test_timer_create_rt_sigwaitinfo() { failures += 1; }
    if !test_timer_create_sigev_value() { failures += 1; }
    if !test_timer_create_sigev_thread_id() { failures += 1; }
    if !test_itimer_periodic_sigsuspend_never_early() { failures += 1; }
    if !test_blocked_read_sa_restart() { failures += 1; }
    if !posixtime::test_timer_create_clockids() { failures += 1; }
    if !posixtime::test_timerfd_alarm_settime() { failures += 1; }
    if !posixtime::test_timerfd_settime_thread() { failures += 1; }
    if !posixtime::test_timerfd_settime_thread_fires() { failures += 1; }
    if !posixtime::test_timer_settime_abstime() { failures += 1; }
    if !posixtime::test_cpu_time_timers() { failures += 1; }
    if !posixtime::test_sigev_thread_notify_thread() { failures += 1; }
    if !posixtime::test_sigev_thread_callback() { failures += 1; }
    if !posixtime::test_clock_step_moves_realtime_waiters() { failures += 1; }
    if !posixtime::test_times_and_loadavg() { failures += 1; }
    failures += timex::all();

    puts(b"--- timertest done ---\n\0".as_ptr());
    failures
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    unsafe { exit(134); }
}

// ── Shared SIGALRM handler ───────────────────────────────────────────────────

static SIGALRM_COUNT: AtomicI32 = AtomicI32::new(0);

extern "C" fn sigalrm_handler(_sig: c_int) {
    SIGALRM_COUNT.fetch_add(1, Ordering::SeqCst);
}

unsafe fn install_sigalrm_handler() -> bool {
    let act = sigaction {
        sa_handler: Some(sigalrm_handler),
        sa_flags: 0,
        sa_restorer: None,
        sa_mask: 0, _mask_pad: [0; 15],
    };
    sigaction(SIGALRM, &act, core::ptr::null_mut()) == 0
}

fn zeroed_sigevent(signo: c_int) -> sigevent {
    sigevent {
        sigev_value: sigval { sival_int: 0 },
        sigev_signo: signo,
        sigev_notify: SIGEV_SIGNAL,
        sigev_notify_thread_id: 0,
        __unused1: [0; 11],
    }
}

fn sleep_ms(ms: i64) {
    let req = timespec { tv_sec: ms / 1000, tv_nsec: (ms % 1000) * 1_000_000 };
    unsafe { nanosleep(&req, core::ptr::null_mut()); }
}

// ── 1. Slot-0 round trip ─────────────────────────────────────────────────────
//
// The very first timer any process creates lands in table slot 0.  musl's
// timer_settime/gettime/delete/getoverrun all reject a NULL `timer_t` as
// EFAULT, and slot 0 cast to a raw pointer *is* NULL unless the server
// offsets its handles by one — this is a regression test for that fix.

unsafe fn test_timer_create_delete_slot_zero() -> bool {
    let name = b"timer_create_delete_slot_zero\0";

    let mut evp = zeroed_sigevent(SIGALRM);
    let mut tid: timer_t = core::ptr::null_mut();
    if timer_create(CLOCK_REALTIME, &mut evp, &mut tid) != 0 { return report(name, false); }
    if tid.is_null() { return report(name, false); } // would collide with EFAULT checks

    let far_future = itimerspec {
        it_interval: timespec { tv_sec: 0, tv_nsec: 0 },
        it_value: timespec { tv_sec: 10, tv_nsec: 0 },
    };
    if timer_settime(tid, 0, &far_future, core::ptr::null_mut()) != 0 {
        timer_delete(tid);
        return report(name, false);
    }

    let mut cur = core::mem::zeroed::<itimerspec>();
    if timer_gettime(tid, &mut cur) != 0 || cur.it_value.tv_sec == 0 {
        timer_delete(tid);
        return report(name, false);
    }

    let ok = timer_delete(tid) == 0;
    report(name, ok)
}

// ── 2. Real one-shot SIGALRM delivery ────────────────────────────────────────

unsafe fn test_timer_oneshot_signal_delivery() -> bool {
    let name = b"timer_oneshot_signal_delivery\0";
    SIGALRM_COUNT.store(0, Ordering::SeqCst);
    if !install_sigalrm_handler() { return report(name, false); }

    let mut evp = zeroed_sigevent(SIGALRM);
    let mut tid: timer_t = core::ptr::null_mut();
    if timer_create(CLOCK_REALTIME, &mut evp, &mut tid) != 0 { return report(name, false); }

    let spec = itimerspec {
        it_interval: timespec { tv_sec: 0, tv_nsec: 0 },
        it_value: timespec { tv_sec: 0, tv_nsec: 200_000_000 }, // 200ms, one-shot
    };
    if timer_settime(tid, 0, &spec, core::ptr::null_mut()) != 0 {
        timer_delete(tid);
        return report(name, false);
    }

    // Each syscall return re-checks timer expiry, so a series of short
    // sleeps guarantees delivery gets noticed rather than a single sleep
    // racing the deadline. Bounded at ~2s total.
    let mut fired = false;
    for _ in 0..200 {
        sleep_ms(10);
        if SIGALRM_COUNT.load(Ordering::SeqCst) > 0 { fired = true; break; }
    }

    timer_delete(tid);
    report(name, fired && SIGALRM_COUNT.load(Ordering::SeqCst) == 1)
}

// ── 3. Periodic timer: missed-interval catch-up + overrun accounting ────────

// `timer_getoverrun` twice, in the handler: SIGALRM is blocked there, so no other expiry is dequeued between the reads or before
// them, however late the thread runs. Outside, the timer goes on and its next signal changes the count.
static OVERRUN_TIMER: AtomicUsize = AtomicUsize::new(0);
static OVERRUN: [AtomicI32; 2] = [AtomicI32::new(-1), AtomicI32::new(-1)];

extern "C" fn overrun_handler(_sig: c_int) {
    if SIGALRM_COUNT.fetch_add(1, Ordering::SeqCst) != 0 { return; }
    for o in &OVERRUN { o.store(unsafe { timer_getoverrun(OVERRUN_TIMER.load(Ordering::SeqCst) as timer_t) }, Ordering::SeqCst); }
}

unsafe fn test_timer_periodic_overrun() -> bool {
    let name = b"timer_periodic_overrun\0";
    SIGALRM_COUNT.store(0, Ordering::SeqCst);
    let act = sigaction { sa_handler: Some(overrun_handler), sa_flags: 0, sa_restorer: None, sa_mask: 0, _mask_pad: [0; 15] };
    if sigaction(SIGALRM, &act, core::ptr::null_mut()) != 0 { return report(name, false); }

    let mut evp = zeroed_sigevent(SIGALRM);
    let mut tid: timer_t = core::ptr::null_mut();
    if timer_create(CLOCK_REALTIME, &mut evp, &mut tid) != 0 { return report(name, false); }
    OVERRUN_TIMER.store(tid as usize, Ordering::SeqCst);

    // 20ms period with SIGALRM BLOCKED for ~300 ms: the first expiry stays
    // pending and the ~14 later ones must be folded into the overrun count
    // (POSIX: an expiry while the timer's signal is still pending is an
    // overrun). Unblocking then runs the handler once. This used to rely on
    // the expiry being invisible to a sleeping process — expiry now
    // interrupts the sleep, so an unblocked run would see ~0 overrun, as on
    // Linux.
    let blk = 1u64 << (SIGALRM - 1);
    let mut old_mask: sigset_t = 0;
    sigprocmask(0 /* SIG_BLOCK */, &blk, &mut old_mask);
    let spec = itimerspec {
        it_interval: timespec { tv_sec: 0, tv_nsec: 20_000_000 },
        it_value:    timespec { tv_sec: 0, tv_nsec: 20_000_000 },
    };
    if timer_settime(tid, 0, &spec, core::ptr::null_mut()) != 0 {
        timer_delete(tid);
        sigprocmask(2, &old_mask, core::ptr::null_mut());
        return report(name, false);
    }

    let t0 = now_ns();
    while now_ns() - t0 < 300_000_000 { sleep_ms(10); }
    sigprocmask(2 /* SIG_SETMASK */, &old_mask, core::ptr::null_mut());

    let fired_once = SIGALRM_COUNT.load(Ordering::SeqCst) >= 1;
    // timer_getoverrun is the overrun count of the last DEQUEUED signal (the
    // one the handler just ran for): ~14 here, and the same on a second read
    // — it changes only at the next dequeue (Linux `it_overrun_last`; 14 and
    // 14 on Linux 7.2 for exactly this sequence). It used to be a running
    // count that each read reset to 0.
    let (overrun, overrun_again) = (OVERRUN[0].load(Ordering::SeqCst), OVERRUN[1].load(Ordering::SeqCst));

    timer_delete(tid);
    print_kv(b"  periodic_overrun=\0", overrun.max(0) as u64);
    report(name, fired_once && overrun >= 5 && overrun_again == overrun)
}

// ── 4. MAX_TIMERS exhaustion / EAGAIN boundary ───────────────────────────────

unsafe fn test_timer_max_and_eagain() -> bool {
    let name = b"timer_max_and_eagain\0";
    let mut ids = [core::ptr::null_mut::<c_void>(); MAX_TIMERS];
    let mut created = 0usize;

    for slot in ids.iter_mut() {
        let mut evp = zeroed_sigevent(SIGALRM);
        let mut tid: timer_t = core::ptr::null_mut();
        if timer_create(CLOCK_REALTIME, &mut evp, &mut tid) != 0 { break; }
        *slot = tid;
        created += 1;
    }

    let all_slots_used = created == MAX_TIMERS;

    // One more should fail with EAGAIN (table full), not silently succeed.
    let mut extra_evp = zeroed_sigevent(SIGALRM);
    let mut extra_tid: timer_t = core::ptr::null_mut();
    let extra_rc = timer_create(CLOCK_REALTIME, &mut extra_evp, &mut extra_tid);
    let rejected_with_eagain = extra_rc != 0 && *__errno_location() == EAGAIN;

    for &tid in ids.iter().take(created) {
        timer_delete(tid);
    }

    report(name, all_slots_used && rejected_with_eagain)
}

// ── 5. alarm()/setitimer() share one reserved slot, no leak ─────────────────
//
// alarm() and setitimer(ITIMER_REAL) both rearm one implicit per-process
// timer distinct from timer_create()'d ones. A prior bug re-created that
// timer from scratch on every call instead of reusing it, leaking a table
// slot each time until timer_create() started failing with EAGAIN even
// with none of the caller's own timers outstanding.

unsafe fn test_alarm_and_setitimer_no_leak() -> bool {
    let name = b"alarm_and_setitimer_no_leak\0";

    let first = alarm(2);
    let second = alarm(2); // rearm — must report the ~2s left on the first call
    let rearm_reported_remaining = first == 0 && second > 0;

    let disarm = itimerval {
        it_interval: timeval { tv_sec: 0, tv_usec: 0 },
        it_value:    timeval { tv_sec: 0, tv_usec: 0 },
    };
    let mut old = core::mem::zeroed::<itimerval>();
    let setitimer_ok = setitimer(ITIMER_REAL, &disarm, &mut old) == 0;
    // The alarm() calls above should be reflected as the "old" value here —
    // same underlying slot, not a second independent timer.
    let shared_slot = old.it_value.tv_sec > 0 || old.it_value.tv_usec > 0;

    let mut confirm = core::mem::zeroed::<itimerval>();
    let getitimer_ok = getitimer(ITIMER_REAL, &mut confirm) == 0
        && confirm.it_value.tv_sec == 0 && confirm.it_value.tv_usec == 0;

    // alarm()/setitimer() have their own reserved timer: all MAX_TIMERS
    // timer_create() slots stay free (alarm used to take slot 0, and to
    // re-arm a timer_create() timer that had taken slot 0 first).
    let mut ids = [core::ptr::null_mut::<c_void>(); MAX_TIMERS];
    let mut created = 0usize;
    for slot in ids.iter_mut() {
        let mut evp = zeroed_sigevent(SIGALRM);
        let mut tid: timer_t = core::ptr::null_mut();
        if timer_create(CLOCK_REALTIME, &mut evp, &mut tid) != 0 { break; }
        *slot = tid;
        created += 1;
    }
    for &tid in ids.iter().take(created) {
        timer_delete(tid);
    }
    let no_leak = created == MAX_TIMERS;
    print_kv(b"  alarm_first=\0", first as u64);
    print_kv(b"  alarm_second=\0", second as u64);
    print_kv(b"  alarm_old_us=\0", (old.it_value.tv_sec * 1_000_000 + old.it_value.tv_usec) as u64);
    print_kv(b"  alarm_flags=\0", (setitimer_ok as u64) | (getitimer_ok as u64) << 1 | (no_leak as u64) << 2);

    report(name, rearm_reported_remaining && setitimer_ok && shared_slot && getitimer_ok && no_leak)
}

// ── 6. CLOCK_MONOTONIC advances *inside* a scheduler tick ───────────────────
//
// sys_clock_gettime used to derive the answer from the 100 Hz tick counter
// alone, so CLOCK_MONOTONIC moved in 10 ms steps and clock_getres claimed
// 10 ms.  Nothing above catches that: every check here is a *duration* test
// with milliseconds of slack, and a 10 ms-granular clock satisfies all of
// them.  Userspace nevertheless acts on the difference between two closely
// spaced readings — Mesa's venus ring suppresses its "wake the idle
// renderer" notify whenever this clock says under 1 ms has elapsed since the
// last one, and a clock that cannot resolve 1 ms withholds that notify for a
// whole tick, ten times the renderer's idle timeout.  So assert the property
// directly rather than a duration: sample in a tight loop and require the
// clock to land strictly between tick boundaries and to advance by less than
// a tick, while never stepping backwards.

unsafe fn test_clock_monotonic_subtick() -> bool {
    let name = b"clock_monotonic_subtick\0";

    // Resolution must not claim the whole tick, and must be a real duration.
    let mut res = core::mem::zeroed::<timespec>();
    if clock_getres(CLOCK_MONOTONIC, &mut res) != 0 { return report(name, false); }
    let res_ns = res.tv_sec * 1_000_000_000 + res.tv_nsec;
    let res_ok = res_ns > 0 && res_ns < TICK_NS;

    let mut prev: i64 = -1;
    let mut monotonic = true;      // never steps backwards
    let mut off_boundary = false;  // some reading is not a whole tick
    let mut subtick_step = false;  // some advance is smaller than a tick
    let mut min_step: i64 = i64::MAX;
    let mut first: i64 = 0;
    let mut last: i64 = 0;

    // ~4000 back-to-back readings; even under TCG this spans several ticks,
    // so a tick-granular clock would still show its steps here.
    for i in 0..4000 {
        let mut ts = core::mem::zeroed::<timespec>();
        if clock_gettime(CLOCK_MONOTONIC, &mut ts) != 0 { return report(name, false); }
        let ns = ts.tv_sec * 1_000_000_000 + ts.tv_nsec;
        if i == 0 { first = ns; }
        last = ns;
        if ns % TICK_NS != 0 { off_boundary = true; }
        if prev >= 0 {
            let d = ns - prev;
            if d < 0 { monotonic = false; }
            if d > 0 && d < TICK_NS {
                subtick_step = true;
                if d < min_step { min_step = d; }
            }
        }
        prev = ns;
    }

    // The loop must actually have taken time; otherwise "no backward step"
    // is vacuous.
    let advanced = last > first;

    // Sanity-check the scale as well as the granularity: the interpolated
    // fraction is clamped below one tick, so it can never make the clock
    // drift, but a wildly wrong anchor would show up as an elapsed time that
    // does not resemble the sleep.
    let mut a = core::mem::zeroed::<timespec>();
    let mut b = core::mem::zeroed::<timespec>();
    clock_gettime(CLOCK_MONOTONIC, &mut a);
    sleep_ms(200);
    clock_gettime(CLOCK_MONOTONIC, &mut b);
    let slept = (b.tv_sec * 1_000_000_000 + b.tv_nsec) - (a.tv_sec * 1_000_000_000 + a.tv_nsec);
    let sleep_plausible = slept >= 150_000_000 && slept <= 2_000_000_000;

    print_kv(b"  clock_getres_ns=\0", res_ns as u64);
    print_kv(b"  sleep200ms_measured_ns=\0", slept.max(0) as u64);
    print_kv(b"  min_subtick_step_ns=\0", if min_step == i64::MAX { 0 } else { min_step as u64 });
    print_kv(b"  loop_span_ns=\0", (last - first).max(0) as u64);

    report(name, res_ok && monotonic && off_boundary && subtick_step && advanced && sleep_plausible)
}

// ── 6b. CLOCK_MONOTONIC runs at the TSC frequency the kernel reports ────────
//
// x86_64's CLOCK_MONOTONIC is the TSC against a frequency the kernel resolves
// once at boot (CPUID-stated, else PIT-measured — the `[TSC]` boot line), and
// the same scale is what every kernel `*_us` diagnostic and stall threshold
// runs on. Until 2026-09-18 those diagnostics divided a raw `rdtsc` by an
// assumed 1 GHz, 1.9× wrong on a 1.9 GHz laptop and 4.5× on a 4.5 GHz desktop.
// The kernel now publishes the resolved frequency as `cpu MHz` in
// /proc/cpuinfo; this test reads it back and requires that a raw `rdtsc`,
// counted over ~300 ms of CLOCK_MONOTONIC, runs at that frequency to 1 %.
// A wrong published frequency (the old hardcoded 1000.000) or a wrong
// monotonic scale both fail it. Only x86_64 exposes its counter to EL0 this
// way; aarch64 has its own variant below (the EL0 virtual counter).

#[cfg(target_arch = "x86_64")]
unsafe fn test_clock_monotonic_tsc_scale() -> bool {
    let name = b"clock_monotonic_tsc_scale\0";

    // /proc/cpuinfo → first "cpu MHz\t\t: NNNN.FFF" → kHz.
    let fd = open(b"/proc/cpuinfo\0".as_ptr(), 0);
    if fd < 0 { return report(name, false); }
    let mut buf = [0u8; 1024];
    let mut len = 0usize;
    loop {
        let n = read(fd, buf.as_mut_ptr().add(len), buf.len() - len);
        if n <= 0 { break; }
        len += n as usize;
        if len == buf.len() { break; }
    }
    close(fd);
    let text = &buf[..len];
    let key = b"cpu MHz";
    let mut reported_khz: u64 = 0;
    if let Some(at) = text.windows(key.len()).position(|w| w == key) {
        let mut i = at + key.len();
        while i < len && text[i] != b':' { i += 1; }
        i += 1;
        while i < len && text[i] == b' ' { i += 1; }
        let mut mhz: u64 = 0;
        while i < len && text[i].is_ascii_digit() { mhz = mhz * 10 + (text[i] - b'0') as u64; i += 1; }
        let mut frac: u64 = 0;
        let mut digits = 0;
        if i < len && text[i] == b'.' {
            i += 1;
            while i < len && text[i].is_ascii_digit() && digits < 3 {
                frac = frac * 10 + (text[i] - b'0') as u64; digits += 1; i += 1;
            }
        }
        while digits < 3 { frac *= 10; digits += 1; }
        reported_khz = mhz * 1000 + frac;
    }

    // ~300 ms of CLOCK_MONOTONIC against the raw counter.
    let mut a = core::mem::zeroed::<timespec>();
    let mut b = core::mem::zeroed::<timespec>();
    clock_gettime(CLOCK_MONOTONIC, &mut a);
    let c0 = core::arch::x86_64::_rdtsc();
    sleep_ms(300);
    clock_gettime(CLOCK_MONOTONIC, &mut b);
    let c1 = core::arch::x86_64::_rdtsc();
    let dns = (b.tv_sec * 1_000_000_000 + b.tv_nsec) - (a.tv_sec * 1_000_000_000 + a.tv_nsec);
    let measured_khz = if dns > 0 {
        ((c1.wrapping_sub(c0) as u128 * 1_000_000u128) / dns as u128) as u64
    } else { 0 };

    // 1 %: a stated frequency is exact and a PIT-measured one is good to
    // ~0.05 %; the sleep spans 30 ticks so the two clock reads add ~nothing.
    let plausible = reported_khz >= 100_000 && reported_khz <= 10_000_000;
    let agree = plausible && measured_khz.abs_diff(reported_khz) * 100 <= reported_khz;

    print_kv(b"  cpuinfo_tsc_khz=\0", reported_khz);
    print_kv(b"  measured_tsc_khz=\0", measured_khz);
    print_kv(b"  span_ns=\0", dns.max(0) as u64);
    report(name, agree)
}

// aarch64: the generic timer's virtual counter is the EL0-visible clock, as
// it is on Linux (arch_counter_set_user_access sets CNTKCTL_EL1.EL0VCTEN on
// every CPU; glibc's vDSO and libraries such as Highway's timer read
// CNTVCT_EL0 directly). This kernel used to leave CNTKCTL_EL1 at its reset
// value, so the first `mrs x, cntvct_el0` in a process trapped (EC 0x18) and
// killed it with SIGILL — every Firefox RDD/utility process that loaded
// the system libavcodec (-> libjxl -> libhwy) died at startup that way. A
// regression kills this test with SIGILL before it can report. Otherwise:
// CNTFRQ_EL0 is plausible and the counter, read from EL0 across ~300 ms of
// CLOCK_MONOTONIC, never steps back and runs at CNTFRQ to 1 %.
#[cfg(target_arch = "aarch64")]
unsafe fn test_clock_monotonic_tsc_scale() -> bool {
    let name = b"clock_monotonic_el0_cntvct\0";
    #[inline(always)]
    unsafe fn cntvct() -> u64 {
        let c: u64;
        core::arch::asm!("isb", "mrs {}, cntvct_el0", out(reg) c, options(nomem, nostack));
        c
    }
    let frq: u64;
    core::arch::asm!("mrs {}, cntfrq_el0", out(reg) frq, options(nomem, nostack));

    let mut a = core::mem::zeroed::<timespec>();
    let mut b = core::mem::zeroed::<timespec>();
    clock_gettime(CLOCK_MONOTONIC, &mut a);
    let c0 = cntvct();
    let mut prev = c0;
    let mut monotonic = true;
    for _ in 0..1000 {
        let c = cntvct();
        if c < prev { monotonic = false; }
        prev = c;
    }
    sleep_ms(300);
    clock_gettime(CLOCK_MONOTONIC, &mut b);
    let c1 = cntvct();
    if c1 < prev { monotonic = false; }
    let dns = (b.tv_sec * 1_000_000_000 + b.tv_nsec) - (a.tv_sec * 1_000_000_000 + a.tv_nsec);
    let measured_hz = if dns > 0 {
        ((c1.wrapping_sub(c0) as u128 * 1_000_000_000u128) / dns as u128) as u64
    } else { 0 };

    let plausible = frq >= 1_000_000 && frq <= 10_000_000_000;
    let agree = plausible && measured_hz.abs_diff(frq) * 100 <= frq;

    print_kv(b"  cntfrq_hz=\0", frq);
    print_kv(b"  measured_cntvct_hz=\0", measured_hz);
    print_kv(b"  span_ns=\0", dns.max(0) as u64);
    report(name, monotonic && agree)
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
unsafe fn test_clock_monotonic_tsc_scale() -> bool {
    report(b"clock_monotonic_tsc_scale (n/a on this arch)\0", true)
}

// ── 7. timerfd sub-tick periodic interval must not decay to one-shot ────────
//
// handle_timerfd_settime converts it_interval from nanoseconds to 100 Hz
// scheduler ticks by dividing by NS_PER_TICK (10ms). A 5ms interval used to
// truncate to 0 ticks, and 0 ticks means one-shot to the rest of the timerfd
// machinery (timerfd_poll_expirations, fold_expired_timerfds), so a timerfd
// armed with a sub-tick period fired once and never rearmed. Regression for
// the fix: it_interval floors at 1 tick whenever a nonzero interval_ns was
// requested.

unsafe fn test_timerfd_subtick_interval() -> bool {
    let name = b"timerfd_subtick_interval\0";

    let tfd = syscall(nr::TIMERFD_CREATE, CLOCK_MONOTONIC as c_long, 0i64) as c_int;
    if tfd < 0 { return report(name, false); }

    // 5ms value and interval — both shorter than the 10ms scheduler tick.
    let its = itimerspec {
        it_interval: timespec { tv_sec: 0, tv_nsec: 5_000_000 },
        it_value:    timespec { tv_sec: 0, tv_nsec: 5_000_000 },
    };
    if syscall(nr::TIMERFD_SETTIME, tfd as c_long, 0i64,
        &its as *const itimerspec as c_long, 0i64) != 0 {
        close(tfd);
        return report(name, false);
    }

    // ~100ms at a 5ms period should yield well over one expiration if the
    // timer keeps rearming; a decayed one-shot would report exactly 1.
    sleep_ms(100);

    let mut count: u64 = 0;
    let n = read(tfd, &mut count as *mut u64 as *mut u8, 8);

    close(tfd);
    report(name, n == 8 && count >= 2)
}

// ── 8–10. timerfd TFD_TIMER_ABSTIME ─────────────────────────────────────────
//
// sys_timerfd_settime used to drop its flags argument, so an absolute
// it_value (a CLOCK_MONOTONIC reading) was armed as a *relative* interval and
// fired at `now + now + delta` — roughly "uptime from now", growing with
// uptime. The same landmine class as clock_nanosleep's TIMER_ABSTIME and
// FUTEX_WAIT_BITSET before their fixes. These cases compute every expected
// value from clock_gettime at run time so they hold at any uptime: run them
// a few seconds after boot at least, when the bug's error would be seconds,
// not the tens of milliseconds the bounds tolerate.

unsafe fn now_ns() -> i64 {
    let mut ts = core::mem::zeroed::<timespec>();
    clock_gettime(CLOCK_MONOTONIC, &mut ts);
    ts.tv_sec * 1_000_000_000 + ts.tv_nsec
}

fn ts_from_ns(ns: i64) -> timespec {
    timespec { tv_sec: ns / 1_000_000_000, tv_nsec: ns % 1_000_000_000 }
}

fn ts_to_ns(ts: &timespec) -> i64 { ts.tv_sec * 1_000_000_000 + ts.tv_nsec }

unsafe fn tfd_settime(tfd: c_int, flags: i64, its: *const itimerspec, old: *mut itimerspec) -> c_long {
    syscall(nr::TIMERFD_SETTIME, tfd as c_long, flags, its as c_long, old as c_long)
}

unsafe fn tfd_gettime(tfd: c_int) -> Option<itimerspec> {
    let mut cur = core::mem::zeroed::<itimerspec>();
    if syscall(nr::TIMERFD_GETTIME, tfd as c_long, &mut cur as *mut itimerspec as c_long) != 0 {
        return None;
    }
    Some(cur)
}

/// Wait up to `timeout_ms` for the timerfd to become readable, then read it.
/// Returns (expiration count, elapsed ns since `t0`), or None on failure.
unsafe fn tfd_wait_read(tfd: c_int, t0: i64, timeout_ms: c_int) -> Option<(u64, i64)> {
    let mut pfd = pollfd { fd: tfd, events: POLLIN, revents: 0 };
    let pr = poll(&mut pfd, 1, timeout_ms);
    let elapsed = now_ns() - t0;
    if pr != 1 || pfd.revents & POLLIN == 0 { return None; }
    let mut count: u64 = 0;
    if read(tfd, &mut count as *mut u64 as *mut u8, 8) != 8 { return None; }
    Some((count, elapsed))
}

// 8. An absolute deadline 300 ms ahead fires in [300, 400) ms, and gettime
//    reports the remaining time (not the absolute timestamp) while armed.
unsafe fn test_timerfd_abstime_future() -> bool {
    let name = b"timerfd_abstime_future\0";

    let tfd = syscall(nr::TIMERFD_CREATE, CLOCK_MONOTONIC as c_long, 0i64) as c_int;
    if tfd < 0 { return report(name, false); }

    let t0 = now_ns();
    let its = itimerspec {
        it_interval: timespec { tv_sec: 0, tv_nsec: 0 },
        it_value:    ts_from_ns(t0 + 300_000_000),
    };
    // CANCEL_ON_SET rides along: it must be accepted (ignored), not EINVAL.
    if tfd_settime(tfd, TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET, &its, core::ptr::null_mut()) != 0 {
        close(tfd);
        return report(name, false);
    }

    // Remaining time must be relative and within the deadline: an
    // implementation that stored the absolute value as an interval reports
    // ~uptime here.
    let armed = match tfd_gettime(tfd) { Some(c) => c, None => { close(tfd); return report(name, false); } };
    let remaining = ts_to_ns(&armed.it_value);
    let remaining_ok = remaining > 0 && remaining <= 300_000_000 + 2 * TICK_NS
        && ts_to_ns(&armed.it_interval) == 0;

    let fired = tfd_wait_read(tfd, t0, 2000);
    let after = tfd_gettime(tfd);
    close(tfd);

    let (count, elapsed) = match fired { Some(v) => v, None => (0, -1) };
    let fired_ok = count == 1 && elapsed >= 300_000_000 && elapsed < 400_000_000;
    // One-shot: disarmed after the expiry was read.
    let disarmed_ok = match after { Some(c) => ts_to_ns(&c.it_value) == 0, None => false };

    print_kv(b"  abstime_future_remaining_ns=\0", remaining.max(0) as u64);
    print_kv(b"  abstime_future_elapsed_ns=\0", elapsed.max(0) as u64);
    print_kv(b"  abstime_future_count=\0", count);
    report(name, remaining_ok && fired_ok && disarmed_ok)
}

// 9. An absolute deadline already in the past fires immediately, exactly
//    once, and leaves the one-shot disarmed.
unsafe fn test_timerfd_abstime_past() -> bool {
    let name = b"timerfd_abstime_past\0";

    let tfd = syscall(nr::TIMERFD_CREATE, CLOCK_MONOTONIC as c_long, 0i64) as c_int;
    if tfd < 0 { return report(name, false); }

    let t0 = now_ns();
    // Half of uptime ago, floored at 1 ns (0 would mean "disarm").
    let past = (t0 / 2).max(1);
    let its = itimerspec {
        it_interval: timespec { tv_sec: 0, tv_nsec: 0 },
        it_value:    ts_from_ns(past),
    };
    if tfd_settime(tfd, TFD_TIMER_ABSTIME, &its, core::ptr::null_mut()) != 0 {
        close(tfd);
        return report(name, false);
    }

    let fired = tfd_wait_read(tfd, t0, 2000);
    let after = tfd_gettime(tfd);
    close(tfd);

    let (count, elapsed) = match fired { Some(v) => v, None => (0, -1) };
    // "Immediately": well under the 300 ms a live deadline would take, with
    // room for a couple of scheduler ticks of wake latency.
    let fired_ok = count == 1 && elapsed >= 0 && elapsed < 100_000_000;
    let disarmed_ok = match after { Some(c) => ts_to_ns(&c.it_value) == 0, None => false };

    print_kv(b"  abstime_past_elapsed_ns=\0", elapsed.max(0) as u64);
    print_kv(b"  abstime_past_count=\0", count);
    report(name, fired_ok && disarmed_ok)
}

// 10. A relative 300 ms one-shot still fires in [300, 400) ms, and the
//     old_value out-parameter reports the setting being replaced.
unsafe fn test_timerfd_relative_unchanged() -> bool {
    let name = b"timerfd_relative_unchanged\0";

    let tfd = syscall(nr::TIMERFD_CREATE, CLOCK_MONOTONIC as c_long, 0i64) as c_int;
    if tfd < 0 { return report(name, false); }

    // Arm a far-off timer first so the real arming below has something to
    // report back through old_value.
    let far = itimerspec {
        it_interval: timespec { tv_sec: 0, tv_nsec: 0 },
        it_value:    timespec { tv_sec: 10, tv_nsec: 0 },
    };
    if tfd_settime(tfd, 0, &far, core::ptr::null_mut()) != 0 { close(tfd); return report(name, false); }

    let t0 = now_ns();
    let its = itimerspec {
        it_interval: timespec { tv_sec: 0, tv_nsec: 0 },
        it_value:    timespec { tv_sec: 0, tv_nsec: 300_000_000 },
    };
    let mut old = core::mem::zeroed::<itimerspec>();
    if tfd_settime(tfd, 0, &its, &mut old) != 0 { close(tfd); return report(name, false); }
    let old_ns = ts_to_ns(&old.it_value);
    let old_ok = old_ns > 9_000_000_000 && old_ns <= 10_000_000_000 + 2 * TICK_NS;

    let armed = match tfd_gettime(tfd) { Some(c) => c, None => { close(tfd); return report(name, false); } };
    let remaining = ts_to_ns(&armed.it_value);
    let remaining_ok = remaining > 0 && remaining <= 300_000_000 + 2 * TICK_NS;

    let fired = tfd_wait_read(tfd, t0, 2000);
    close(tfd);

    let (count, elapsed) = match fired { Some(v) => v, None => (0, -1) };
    let fired_ok = count == 1 && elapsed >= 300_000_000 && elapsed < 400_000_000;

    print_kv(b"  relative_old_value_ns=\0", old_ns.max(0) as u64);
    print_kv(b"  relative_remaining_ns=\0", remaining.max(0) as u64);
    print_kv(b"  relative_elapsed_ns=\0", elapsed.max(0) as u64);
    report(name, old_ok && remaining_ok && fired_ok)
}


// ── Timespec family: one monotonic source, one realtime source ─────────────
//
// Every deadline below used to be derived from the 100 Hz tick counter while
// CLOCK_MONOTONIC was read from the free-running counter: a relative timeout
// was floored to whole ticks (sub-tick waits became 0 → return at once) and a
// deadline of "tick N" fired at the next tick edge, up to 10 ms before the
// requested interval had elapsed by clock_gettime's reckoning. These cases
// measure with CLOCK_MONOTONIC and demand the POSIX "at least" guarantee.

/// How late a timed wake may be before the case fails: several ticks, since
/// the tick that releases a waiter can lose `RUN_QUEUE.try_lock()` a few times
/// in a row under a live desktop, and an idle vCPU's exit through the
/// hypervisor adds milliseconds. The cases are about *early*, never *late*.
const LATE_BOUND_NS: i64 = 50_000_000;

unsafe fn realtime_ns() -> i64 {
    let mut ts = core::mem::zeroed::<timespec>();
    clock_gettime(CLOCK_REALTIME, &mut ts);
    ts.tv_sec * 1_000_000_000 + ts.tv_nsec
}

/// Burn a little CPU so successive samples do not sit on the same tick phase
/// (a sleep between samples would re-sync to the tick edge).
fn busy_ns(ns: i64) {
    let t0 = unsafe { now_ns() };
    let mut x = 0u64;
    while unsafe { now_ns() } - t0 < ns {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        core::hint::black_box(x);
    }
}

// 11. A 500 us nanosleep must sleep at least 500 us, every time. 40 samples
//     at random tick phases: the tick-derived sleep woke at the next tick
//     edge, so roughly one sample in twenty came back short.
unsafe fn test_nanosleep_500us_never_early() -> bool {
    let name = b"nanosleep_500us_never_early\0";
    let mut min = i64::MAX;
    let mut max = 0i64;
    for i in 0..40 {
        // Spread the samples across the whole 10 ms tick: each sleep wakes on
        // a tick edge, so a fixed busy phase would only ever probe one point.
        busy_ns((i * 1_234_567) % 10_000_000);
        let req = timespec { tv_sec: 0, tv_nsec: 500_000 };
        let t0 = now_ns();
        let r = nanosleep(&req, core::ptr::null_mut());
        let dt = now_ns() - t0;
        if r != 0 { return report(name, false); }
        if dt < min { min = dt; }
        if dt > max { max = dt; }
    }
    print_kv(b"  nanosleep_500us_min_ns=\0", min as u64);
    print_kv(b"  nanosleep_500us_max_ns=\0", max as u64);
    // At least the request — that is the property. Lateness is wake latency
    // (tick granularity, RUN_QUEUE contention on the tick, hypervisor idle
    // exit) and only sanity-bounded.
    report(name, min >= 500_000 && max < 500_000 + LATE_BOUND_NS)
}

// 12. A relative FUTEX_WAIT of 3 ms on an unchanged word returns ETIMEDOUT no
//     sooner than 3 ms later. The tick-derived path floored 3 ms to 0 ticks
//     and the very next tick released the waiter.
unsafe fn test_futex_wait_relative_3ms() -> bool {
    let name = b"futex_wait_relative_3ms\0";
    const FUTEX_WAIT: c_long = 0;
    const FUTEX_PRIVATE: c_long = 128;
    const ETIMEDOUT: c_int = 110;
    let word: u32 = 7;
    let mut min = i64::MAX;
    let mut max = 0i64;
    for i in 0..10 {
        busy_ns(700_000 * (i % 5 + 1));
        let to = timespec { tv_sec: 0, tv_nsec: 3_000_000 };
        let t0 = now_ns();
        let r = syscall(nr::FUTEX, &word as *const u32 as c_long, FUTEX_WAIT | FUTEX_PRIVATE,
                        7 as c_long, &to as *const timespec as c_long, 0 as c_long, 0 as c_long);
        let dt = now_ns() - t0;
        // musl's syscall() returns the raw kernel value (-errno).
        if r != -(ETIMEDOUT as c_long) { return report(name, false); }
        if dt < min { min = dt; }
        if dt > max { max = dt; }
    }
    print_kv(b"  futex_3ms_min_ns=\0", min as u64);
    print_kv(b"  futex_3ms_max_ns=\0", max as u64);
    report(name, min >= 3_000_000 && max < 3_000_000 + LATE_BOUND_NS)
}

/// A pipe whose read end never becomes readable: the fd every timed wait
/// below parks on.
unsafe fn idle_pipe() -> Option<[c_int; 2]> {
    let mut fds = [0 as c_int; 2];
    if syscall(nr::PIPE2, fds.as_mut_ptr() as c_long, 0 as c_long) != 0 { return None; }
    Some(fds)
}

// 13. poll(1 ms) on an idle fd takes at least 1 ms — and so does the
//     `poll(NULL, 0, ms)` sleep idiom, which used to return at once.
unsafe fn test_poll_1ms_never_early() -> bool {
    let name = b"poll_1ms_never_early\0";
    let fds = match idle_pipe() { Some(f) => f, None => return report(name, false) };
    let mut min = i64::MAX;
    let mut max = 0i64;
    let mut ok = true;
    for i in 0..10 {
        busy_ns(600_000 * (i % 6 + 1));
        let mut pfd = pollfd { fd: fds[0], events: POLLIN, revents: 0 };
        let t0 = now_ns();
        let r = poll(&mut pfd, 1, 1);
        let dt = now_ns() - t0;
        if r != 0 { ok = false; }
        if dt < min { min = dt; }
        if dt > max { max = dt; }
    }
    let t0 = now_ns();
    let r0 = poll(core::ptr::null_mut(), 0, 5);
    let dt0 = now_ns() - t0;
    close(fds[0]); close(fds[1]);
    print_kv(b"  poll_1ms_min_ns=\0", min as u64);
    print_kv(b"  poll_1ms_max_ns=\0", max as u64);
    print_kv(b"  poll_nfds0_5ms_ns=\0", dt0.max(0) as u64);
    report(name, ok && min >= 1_000_000 && max < 1_000_000 + LATE_BOUND_NS
        && r0 == 0 && dt0 >= 5_000_000 && dt0 < 5_000_000 + LATE_BOUND_NS)
}

// 14. epoll_wait(1 ms) with nothing ready takes at least 1 ms.
unsafe fn test_epoll_wait_1ms_never_early() -> bool {
    let name = b"epoll_wait_1ms_never_early\0";
    let ep = syscall(nr::EPOLL_CREATE1, 0 as c_long) as c_int;
    if ep < 0 { return report(name, false); }
    let fds = match idle_pipe() { Some(f) => f, None => { close(ep); return report(name, false) } };
    // EPOLL_CTL_ADD the idle read end so the interest set is not empty.
    #[cfg(target_arch = "x86_64")]
    #[repr(C, packed)]
    #[derive(Clone, Copy)]
    struct epoll_event { events: u32, data: u64 }
    #[cfg(not(target_arch = "x86_64"))]
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct epoll_event { events: u32, data: u64 }
    let mut ev = epoll_event { events: POLLIN as u32, data: 0 };
    #[cfg(target_arch = "x86_64")] const EPOLL_CTL: c_long = 233;
    #[cfg(target_arch = "aarch64")] const EPOLL_CTL: c_long = 21;
    if syscall(EPOLL_CTL, ep as c_long, 1 as c_long, fds[0] as c_long, &mut ev as *mut epoll_event as c_long) != 0 {
        close(ep); close(fds[0]); close(fds[1]);
        return report(name, false);
    }
    let mut min = i64::MAX;
    let mut max = 0i64;
    let mut ok = true;
    for i in 0..10 {
        busy_ns(600_000 * (i % 6 + 1));
        let mut out = [epoll_event { events: 0, data: 0 }; 4];
        let t0 = now_ns();
        let r = syscall(nr::EPOLL_WAIT, ep as c_long, out.as_mut_ptr() as c_long, 4 as c_long,
                        1 as c_long, 0 as c_long, 8 as c_long);
        let dt = now_ns() - t0;
        if r != 0 { ok = false; }
        if dt < min { min = dt; }
        if dt > max { max = dt; }
    }
    // epoll_pwait2 takes a timespec, not milliseconds: 2 ms must not be read
    // as 2 000 000 ms.
    let ts = timespec { tv_sec: 0, tv_nsec: 2_000_000 };
    let mut out = [epoll_event { events: 0, data: 0 }; 4];
    let t0 = now_ns();
    let r2 = syscall(nr::EPOLL_PWAIT2, ep as c_long, out.as_mut_ptr() as c_long, 4 as c_long,
                     &ts as *const timespec as c_long, 0 as c_long, 8 as c_long);
    let dt2 = now_ns() - t0;
    close(ep); close(fds[0]); close(fds[1]);
    print_kv(b"  epoll_wait_1ms_min_ns=\0", min as u64);
    print_kv(b"  epoll_wait_1ms_max_ns=\0", max as u64);
    print_kv(b"  epoll_pwait2_2ms_ns=\0", dt2.max(0) as u64);
    report(name, ok && min >= 1_000_000 && max < 1_000_000 + LATE_BOUND_NS
        && r2 == 0 && dt2 >= 2_000_000 && dt2 < 2_000_000 + LATE_BOUND_NS)
}

// 15. select/pselect6 with a 1 ms timeout takes at least 1 ms, and pselect6's
//     timeout is a timespec (nanoseconds), not a timeval.
unsafe fn test_select_1ms_never_early() -> bool {
    let name = b"select_1ms_never_early\0";
    let fds = match idle_pipe() { Some(f) => f, None => return report(name, false) };
    let mut set = [0u64; 16];
    set[(fds[0] as usize) / 64] |= 1u64 << ((fds[0] as usize) % 64);
    let nfds = (fds[0] + 1) as c_long;
    let mut ok = true;
    let mut min = i64::MAX;
    let mut max = 0i64;
    for i in 0..6 {
        busy_ns(900_000 * (i % 4 + 1));
        let mut rs = set;
        let ts = timespec { tv_sec: 0, tv_nsec: 1_000_000 };
        let t0 = now_ns();
        let r = syscall(nr::PSELECT6, nfds, rs.as_mut_ptr() as c_long, 0 as c_long, 0 as c_long,
                        &ts as *const timespec as c_long, 0 as c_long);
        let dt = now_ns() - t0;
        if r != 0 { ok = false; }
        if dt < min { min = dt; }
        if dt > max { max = dt; }
    }
    let mut sel_ok = true;
    let mut sel_dt = 0i64;
    if nr::SELECT >= 0 {
        let mut rs = set;
        let tv = timeval { tv_sec: 0, tv_usec: 1_000 };
        let t0 = now_ns();
        let r = syscall(nr::SELECT, nfds, rs.as_mut_ptr() as c_long, 0 as c_long, 0 as c_long,
                        &tv as *const timeval as c_long);
        sel_dt = now_ns() - t0;
        sel_ok = r == 0 && sel_dt >= 1_000_000 && sel_dt < 1_000_000 + LATE_BOUND_NS;
    }
    close(fds[0]); close(fds[1]);
    print_kv(b"  pselect6_1ms_min_ns=\0", min as u64);
    print_kv(b"  pselect6_1ms_max_ns=\0", max as u64);
    print_kv(b"  select_1ms_ns=\0", sel_dt.max(0) as u64);
    report(name, ok && min >= 1_000_000 && max < 1_000_000 + LATE_BOUND_NS && sel_ok)
}

// 16. gettimeofday, time(2) and clock_gettime(CLOCK_REALTIME) are the same
//     clock: within 1 ms of each other, sampled at spread tick phases. They
//     used to be two clocks (ticks × 10 ms vs the counter) up to 10 ms apart.
unsafe fn test_gettimeofday_matches_realtime() -> bool {
    let name = b"gettimeofday_matches_realtime\0";
    let mut worst = 0i64;
    let mut time_ok = true;
    for i in 0..10 {
        busy_ns(400_000 * (i % 9 + 1));
        let r0 = realtime_ns();
        let mut tv = core::mem::zeroed::<timeval>();
        if syscall(nr::GETTIMEOFDAY, &mut tv as *mut timeval as c_long, 0 as c_long) != 0 {
            return report(name, false);
        }
        let g = tv.tv_sec * 1_000_000_000 + tv.tv_usec * 1_000;
        let r1 = realtime_ns();
        // gettimeofday was read between r0 and r1, so it must land inside
        // [r0 - 1 ms, r1 + 1 ms] (the 1 ms is its own microsecond rounding
        // plus syscall latency).
        let d = if g < r0 { r0 - g } else if g > r1 { g - r1 } else { 0 };
        if d > worst { worst = d; }
        if nr::TIME >= 0 {
            let t = syscall(nr::TIME, 0 as c_long);
            let sec = r1 / 1_000_000_000;
            if t < sec - 1 || t > sec + 1 { time_ok = false; }
        }
    }
    print_kv(b"  gettimeofday_worst_skew_ns=\0", worst as u64);
    report(name, worst < 1_000_000 && time_ok)
}

// 17. CLOCK_REALTIME carries an epoch: on QEMU both boards expose a
//     battery-clock (PL031 / CMOS) the kernel reads at boot, so REALTIME
//     reads as a date after 2020, and REALTIME - MONOTONIC is a constant
//     offset (no drift between the two sources).
/// REALTIME - MONOTONIC from the narrowest of 16 bracketed samples
/// (mono, realtime, mono): the two clock reads are separate syscalls, so a vCPU
/// preemption between them (a loaded TCG host) shifts one sample by far more
/// than the bound below without any clock drift. The tightest bracket is the
/// sample not hit by that; real drift survives all 16.
unsafe fn realtime_offset_best() -> i64 {
    let mut best_w = i64::MAX;
    let mut best_off = 0;
    for _ in 0..16 {
        let a = now_ns();
        let r = realtime_ns();
        let b = now_ns();
        if b - a < best_w { best_w = b - a; best_off = r - (a + (b - a) / 2); }
    }
    best_off
}

unsafe fn test_realtime_is_not_uptime() -> bool {
    let name = b"realtime_is_not_uptime\0";
    let off0 = realtime_offset_best();
    busy_ns(20_000_000);
    let off1 = realtime_offset_best();
    let drift = (off1 - off0).abs();
    let sec = realtime_ns() / 1_000_000_000;
    print_kv(b"  realtime_sec=\0", sec.max(0) as u64);
    print_kv(b"  realtime_offset_drift_ns=\0", drift as u64);
    // 2020-01-01 = 1577836800.
    report(name, sec > 1_577_836_800 && drift < 100_000)
}

// 18. timerfd_create honours its clockid: an absolute deadline on
//     CLOCK_REALTIME is read on the realtime clock (a kernel that treats it
//     as monotonic would wait ~56 years), an absolute deadline on
//     CLOCK_MONOTONIC on the monotonic one, and gettime reports the remaining
//     interval for both.
unsafe fn test_timerfd_realtime_vs_monotonic() -> bool {
    let name = b"timerfd_realtime_vs_monotonic\0";
    let mut all_ok = true;
    for (clk, label) in [(CLOCK_REALTIME, b"  tfd_realtime_elapsed_ns=\0" as &[u8]),
                         (CLOCK_MONOTONIC, b"  tfd_monotonic_elapsed_ns=\0")] {
        let tfd = syscall(nr::TIMERFD_CREATE, clk as c_long, 0i64) as c_int;
        if tfd < 0 { return report(name, false); }
        let base = if clk == CLOCK_REALTIME { realtime_ns() } else { now_ns() };
        let t0 = now_ns();
        let its = itimerspec {
            it_interval: timespec { tv_sec: 0, tv_nsec: 0 },
            it_value:    ts_from_ns(base + 50_000_000),
        };
        if tfd_settime(tfd, TFD_TIMER_ABSTIME, &its, core::ptr::null_mut()) != 0 {
            close(tfd);
            return report(name, false);
        }
        let armed = match tfd_gettime(tfd) { Some(c) => c, None => { close(tfd); return report(name, false); } };
        let remaining = ts_to_ns(&armed.it_value);
        let remaining_ok = remaining > 0 && remaining <= 50_000_000 + TICK_NS;
        let fired = tfd_wait_read(tfd, t0, 1000);
        close(tfd);
        let (count, elapsed) = match fired { Some(v) => v, None => (0, -1) };
        let fired_ok = count == 1 && elapsed >= 50_000_000 && elapsed < 50_000_000 + LATE_BOUND_NS;
        print_kv(label, elapsed.max(0) as u64);
        if !(remaining_ok && fired_ok) { all_ok = false; }
    }
    report(name, all_ok)
}

// 19. clock_nanosleep(CLOCK_REALTIME, TIMER_ABSTIME) sleeps until a realtime
//     instant — [20, 40) ms for now + 20 ms. A SIGALRM is armed first so a
//     kernel that reads the deadline on the wrong clock (≈ 56 years) fails
//     with EINTR after one second instead of hanging the test.
unsafe fn test_clock_nanosleep_realtime_abstime() -> bool {
    let name = b"clock_nanosleep_realtime_abstime\0";
    if !install_sigalrm_handler() { return report(name, false); }
    alarm(1);
    let t0 = now_ns();
    let target = ts_from_ns(realtime_ns() + 20_000_000);
    let r = syscall(nr::CLOCK_NANOSLEEP, CLOCK_REALTIME as c_long, 1 as c_long,
                    &target as *const timespec as c_long, 0 as c_long);
    let dt = now_ns() - t0;
    alarm(0);
    print_kv(b"  clock_nanosleep_realtime_ns=\0", dt.max(0) as u64);
    report(name, r == 0 && dt >= 20_000_000 && dt < 20_000_000 + LATE_BOUND_NS)
}

// 20. TFD_TIMER_CANCEL_ON_SET (Linux semantics). An absolute CLOCK_REALTIME
//     timerfd armed with it is cancelled by a discontinuous clock step: a
//     reader blocked in read() wakes with ECANCELED, a poller wakes with
//     POLLIN and its read answers ECANCELED, and a new settime clears the
//     cancellation. Without TFD_TIMER_ABSTIME, or on CLOCK_MONOTONIC, the
//     flag does nothing. An absolute CLOCK_REALTIME timer WITHOUT the flag
//     keeps its wall instant: stepping the clock past it fires it at once.
//     Needs root (clock_settime); the clock is stepped +10 s and back.
const ECANCELED: c_int = 125;
const TFD_NONBLOCK: i64 = 0o4000;

unsafe fn step_realtime(delta_ns: i64) -> bool {
    let ts = ts_from_ns(realtime_ns() + delta_ns);
    syscall(nr::CLOCK_SETTIME, CLOCK_REALTIME as c_long, &ts as *const timespec as c_long) == 0
}

unsafe fn tfd_arm(tfd: c_int, flags: i64, value_ns: i64) -> bool {
    let its = itimerspec {
        it_interval: timespec { tv_sec: 0, tv_nsec: 0 },
        it_value:    ts_from_ns(value_ns),
    };
    tfd_settime(tfd, flags, &its, core::ptr::null_mut()) == 0
}

unsafe fn tfd_readable(tfd: c_int, timeout_ms: c_int) -> bool {
    let mut pfd = pollfd { fd: tfd, events: POLLIN, revents: 0 };
    poll(&mut pfd, 1, timeout_ms) == 1 && pfd.revents & POLLIN != 0
}

/// read() a timerfd: Ok(count) or Err(errno).
unsafe fn tfd_read(tfd: c_int) -> Result<u64, c_int> {
    let mut count: u64 = 0;
    if read(tfd, &mut count as *mut u64 as *mut u8, 8) == 8 { Ok(count) } else { Err(*__errno_location()) }
}

/// Values up to the end of the type: an interval that never ends gives one
/// expiry and no second one, an instant or a delay that far away is not due.
unsafe fn test_timerfd_far_values() -> bool {
    let name = b"timerfd_far_values\0";
    const FAR: timespec = timespec { tv_sec: i64::MAX, tv_nsec: 999_999_999 };
    const NONE: timespec = timespec { tv_sec: 0, tv_nsec: 0 };
    let mut ok = true;
    for clk in [CLOCK_REALTIME, CLOCK_MONOTONIC] {
        let tfd = syscall(nr::TIMERFD_CREATE, clk as c_long, TFD_NONBLOCK) as c_int;
        if tfd < 0 { return report(name, false); }
        for iv in [FAR, timespec { tv_sec: i64::MAX / 1_000_000_000, tv_nsec: 0 }, timespec { tv_sec: 18_446_744_073, tv_nsec: 0 }] {
            let its = itimerspec { it_interval: iv, it_value: timespec { tv_sec: 0, tv_nsec: 20_000_000 } };
            ok &= tfd_settime(tfd, 0, &its, core::ptr::null_mut()) == 0;
            ok &= tfd_readable(tfd, 2000) && tfd_read(tfd) == Ok(1);
            ok &= !tfd_readable(tfd, 100) && tfd_read(tfd).is_err();
            ok &= tfd_gettime(tfd).map_or(false, |c| c.it_value.tv_sec > 1_000_000_000);
        }
        for flags in [0, TFD_TIMER_ABSTIME] {
            let its = itimerspec { it_interval: NONE, it_value: FAR };
            ok &= tfd_settime(tfd, flags, &its, core::ptr::null_mut()) == 0;
            ok &= !tfd_readable(tfd, 100);
        }
        close(tfd);
    }
    report(name, ok)
}

/// timerfd_create takes TFD_NONBLOCK and TFD_CLOEXEC, anything else is EINVAL.
unsafe fn test_timerfd_create_flags() -> bool {
    const TFD_CLOEXEC: i64 = 0o2000000;
    let good = syscall(nr::TIMERFD_CREATE, CLOCK_MONOTONIC as c_long, TFD_NONBLOCK | TFD_CLOEXEC) as c_int;
    let mut ok = good >= 0;
    close(good);
    for f in [1i64, 0o2, 0o2000, 1 << 30] {
        let r = syscall(nr::TIMERFD_CREATE, CLOCK_MONOTONIC as c_long, f | TFD_NONBLOCK) as c_int;
        ok &= r == -22; // `syscall` gives the kernel's own result
        if r >= 0 { close(r); }
    }
    report(b"timerfd_create_flags\0", ok)
}

/// Fork a child that waits on `tfd` (blocking read, or poll then read when
/// `use_poll`) and exits 0 iff the read answered ECANCELED within 3 s.
unsafe fn cancel_waiter(tfd: c_int, use_poll: bool) -> c_int {
    let pid = fork();
    if pid == 0 {
        // SIG_DFL, so a hang is killed by the alarm (→ FAIL), not EINTR'd.
        let dfl = sigaction { sa_handler: None, sa_flags: 0, sa_restorer: None, sa_mask: 0, _mask_pad: [0; 15] };
        sigaction(SIGALRM, &dfl, core::ptr::null_mut());
        alarm(3);
        if use_poll && !tfd_readable(tfd, 3000) { _exit(2); }
        _exit(if tfd_read(tfd) == Err(ECANCELED) { 0 } else { 3 });
    }
    pid
}

unsafe fn test_timerfd_cancel_on_set() -> bool {
    let name = b"timerfd_cancel_on_set\0";
    let rt = CLOCK_REALTIME as c_long;
    let t1 = syscall(nr::TIMERFD_CREATE, rt, 0i64) as c_int;               // blocking
    let t2 = syscall(nr::TIMERFD_CREATE, rt, TFD_NONBLOCK) as c_int;
    let t3 = syscall(nr::TIMERFD_CREATE, CLOCK_MONOTONIC as c_long, TFD_NONBLOCK) as c_int;
    let t4 = syscall(nr::TIMERFD_CREATE, rt, TFD_NONBLOCK) as c_int;
    if t1 < 0 || t2 < 0 || t3 < 0 || t4 < 0 { return report(name, false); }
    let cancel = TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET;
    let mut ok = tfd_arm(t1, cancel, realtime_ns() + 100_000_000_000)
        && tfd_arm(t2, TFD_TIMER_ABSTIME, realtime_ns() + 5_000_000_000)
        && tfd_arm(t3, cancel, now_ns() + 100_000_000_000)
        && tfd_arm(t4, TFD_TIMER_CANCEL_ON_SET, 100_000_000_000);
    // Armed and nothing stepped: nothing is readable.
    let quiet0 = !tfd_readable(t1, 0) && !tfd_readable(t2, 0);

    // A: blocked reader, clock stepped forward 10 s.
    let a = cancel_waiter(t1, false);
    sleep_ms(100);
    let t0 = now_ns();
    let stepped_fwd = step_realtime(10_000_000_000);
    let mut st: c_int = -1;
    waitpid(a, &mut st, 0);
    let a_ns = now_ns() - t0;
    let a_ok = st == 0;
    // t2's wall instant (now + 5 s) is now in the past: it fires.
    let t2_fired = tfd_readable(t2, 1000) && tfd_read(t2) == Ok(1);
    // No ABSTIME / not REALTIME: the flag is inert.
    let t3_quiet = !tfd_readable(t3, 0) && tfd_read(t3) == Err(11);
    let t4_quiet = !tfd_readable(t4, 0) && tfd_read(t4) == Err(11);

    // A new settime clears the cancellation (the child already consumed it).
    let rearm = tfd_arm(t1, cancel, realtime_ns() + 100_000_000_000);
    let quiet1 = !tfd_readable(t1, 0);

    // B: poller, clock stepped back.
    let b = cancel_waiter(t1, true);
    sleep_ms(100);
    let t0 = now_ns();
    let stepped_back = step_realtime(-10_000_000_000);
    let mut st2: c_int = -1;
    waitpid(b, &mut st2, 0);
    let b_ns = now_ns() - t0;
    let b_ok = st2 == 0;
    // Consumed by the child's read: quiet again until the next step.
    let quiet2 = !tfd_readable(t1, 0);

    close(t1); close(t2); close(t3); close(t4);
    if !stepped_fwd {
        write(1, b"  cancel_on_set: clock_settime refused (not root?)\n".as_ptr(), 51);
    }
    print_kv(b"  cancel_blocked_read_wake_us=\0", a_ns.max(0) as u64 / 1000);
    print_kv(b"  cancel_poll_wake_us=\0", b_ns.max(0) as u64 / 1000);
    print_kv(b"  cancel_child_status_a=\0", st as u32 as u64);
    print_kv(b"  cancel_child_status_b=\0", st2 as u32 as u64);
    ok = ok && quiet0 && stepped_fwd && a_ok && t2_fired && t3_quiet && t4_quiet
        && rearm && quiet1 && stepped_back && b_ok && quiet2
        && a_ns < 1_000_000_000 && b_ns < 1_000_000_000;
    if !ok {
        print_kv(b"  cancel_flags=\0",
            (quiet0 as u64) | (stepped_fwd as u64) << 1 | (a_ok as u64) << 2 | (t2_fired as u64) << 3
            | (t3_quiet as u64) << 4 | (t4_quiet as u64) << 5 | (rearm as u64) << 6
            | (quiet1 as u64) << 7 | (stepped_back as u64) << 8 | (b_ok as u64) << 9 | (quiet2 as u64) << 10);
    }
    report(name, ok)
}

// ── Dead local tick (program_periodic one-shot window) ──────────────────────
//
// With `timer.dead_delay=<cpu>` the kernel stalls 15 ms once between the two
// LAPIC writes of its next one-shot -> periodic switch on that CPU. Unfixed,
// the CPU's tick never comes back. Poll deadlines pinned to that CPU provoke
// the switch; afterwards its per-CPU interrupt count (/proc/leandros_timer)
// must keep rising at ~100 Hz. Skips (passes) where the line is absent.

unsafe fn slurp(path: &[u8], buf: &mut [u8]) -> usize {
    let fd = open(path.as_ptr(), 0);
    if fd < 0 { return 0; }
    let mut n = 0;
    loop {
        let r = read(fd, buf.as_mut_ptr().add(n), buf.len() - n);
        if r <= 0 { break; }
        n += r as usize;
        if n == buf.len() { break; }
    }
    close(fd);
    n
}

/// Field `idx` (0 = first number) of the `key` line, or None.
fn field_of(buf: &[u8], key: &[u8], idx: usize) -> Option<u64> {
    let mut i = 0;
    while i + key.len() < buf.len() {
        if (i == 0 || buf[i - 1] == b'\n') && &buf[i..i + key.len()] == key && buf[i + key.len()] == b' ' {
            let mut j = i + key.len();
            let mut k = 0;
            loop {
                while j < buf.len() && buf[j] == b' ' { j += 1; }
                let mut v = 0u64;
                let st = j;
                while j < buf.len() && buf[j].is_ascii_digit() { v = v * 10 + (buf[j] - b'0') as u64; j += 1; }
                if j == st { return None; }
                if k == idx { return Some(v); }
                k += 1;
            }
        }
        i += 1;
    }
    None
}

unsafe fn local_irqs(cpu: usize) -> Option<u64> {
    let mut b = [0u8; 4096];
    let n = slurp(b"/proc/leandros_timer\0", &mut b);
    let mut key = *b"cpuN irqs";
    if cpu > 9 { return None; }
    key[3] = b'0' + cpu as u8;
    field_of(&b[..n], &key, 0)
}

/// Value of the `key=` kernel command line knob (decimal), or None.
unsafe fn cmdline_num(key: &[u8]) -> Option<usize> {
    let mut b = [0u8; 4096];
    let n = slurp(b"/proc/cmdline\0", &mut b);
    let mut i = 0;
    while i + key.len() < n {
        if &b[i..i + key.len()] == key && (i == 0 || b[i - 1] == b' ') {
            let mut v = 0usize;
            let mut j = i + key.len();
            let st = j;
            while j < n && b[j].is_ascii_digit() { v = v * 10 + (b[j] - b'0') as usize; j += 1; }
            return if j == st { None } else { Some(v) };
        }
        i += 1;
    }
    None
}

unsafe fn pin(cpu: usize) -> bool {
    let m: u64 = 1u64 << cpu;
    sched_setaffinity(0, 8, &m as *const u64 as *const c_void) == 0
}

/// Guest runs under KVM (CPUID hypervisor leaf), as opposed to TCG, which
/// cannot reproduce the dead tick (its timer model re-arms differently).
#[cfg(target_arch = "x86_64")]
fn under_kvm() -> bool {
    let r = core::arch::x86_64::__cpuid(0x4000_0000);
    let mut sig = [0u8; 12];
    sig[0..4].copy_from_slice(&r.ebx.to_le_bytes());
    sig[4..8].copy_from_slice(&r.ecx.to_le_bytes());
    sig[8..12].copy_from_slice(&r.edx.to_le_bytes());
    &sig == b"KVMKVMKVM\0\0\0"
}
#[cfg(not(target_arch = "x86_64"))]
fn under_kvm() -> bool { false }

unsafe fn statn(key: &[u8], idx: usize) -> Option<u64> {
    let mut b = [0u8; 4096];
    let n = slurp(b"/proc/leandros_timer\0", &mut b);
    field_of(&b[..n], key, idx)
}
unsafe fn stat(key: &[u8]) -> Option<u64> { statn(key, 0) }

unsafe fn fail(msg: &[u8]) -> bool {
    write(1, b"dead_local_tick: FAIL: ".as_ptr(), 23);
    write(1, msg.as_ptr(), msg.len());
    write(1, b"\n".as_ptr(), 1);
    report(b"dead_local_tick\0", false)
}

/// One measurement: a child pinned to `c` provokes one-shot -> periodic switches, then the
/// per-CPU interrupt rate over 1 s. None if the child could not pin.
unsafe fn run_attempt(c: usize) -> Option<u64> {
    let child = fork();
    if child == 0 {
        if !pin(c) { exit(3); }
        // Short poll deadlines: each takes the CPU through a one-shot and back
        // to periodic mode, where the stalled switch happens.
        for _ in 0..300 { sleep_ms(2); }
        // Then a nearly idle CPU: only its periodic tick can fire now.
        loop { sleep_ms(200); }
    }
    sleep_ms(1500);
    let a = local_irqs(c).unwrap_or(0);
    sleep_ms(1000);
    let b = local_irqs(c).unwrap_or(0);
    let mut st: c_int = 0;
    let dead_child = waitpid(child, &mut st, 1) == child; // WNOHANG: child exited early (pin failed)
    kill(child, 9);
    waitpid(child, core::ptr::null_mut(), 0);
    if dead_child { return None; }
    Some(b.wrapping_sub(a))
}

/// Re-arm the kernel's one-shot stall on `c` (`stall <cpu>` to /proc/leandros_timer, root only).
unsafe fn rearm_stall(c: usize) -> bool {
    let fd = open(b"/proc/leandros_timer\0".as_ptr(), 1);
    if fd < 0 { return false; }
    let msg = [b's', b't', b'a', b'l', b'l', b' ', b'0' + c as u8];
    let r = write(fd, msg.as_ptr(), msg.len());
    close(fd);
    r == msg.len() as isize
}

unsafe fn test_dead_local_tick() -> bool {
    let name = b"dead_local_tick\0";
    // x86_64 only: aarch64 has no LAPIC. runtests only runs this suite on
    // x86_64 (HOST_ARCH_ONLY); this SKIP would count as a failure there.
    if !cfg!(target_arch = "x86_64") {
        write(1, b"dead_local_tick: SKIP: x86_64 only (no LAPIC); the desktop regress gate counts a skip as FAILURE\n".as_ptr(), 98);
        return report(name, true);
    }
    let c = match cmdline_num(b"timer.dead_delay=") {
        Some(c) => c,
        None => return fail(b"kernel cmdline has no timer.dead_delay=<cpu>"),
    };
    let fixmask = cmdline_num(b"timer.fixmask=").unwrap_or(3);
    let kvm = under_kvm();
    print_kv(b"dead_local_tick: cpu = \0", c as u64);
    print_kv(b"dead_local_tick: fixmask = \0", fixmask as u64);
    print_kv(b"dead_local_tick: kvm = \0", kvm as u64);
    if !kvm {
        let m = b"NOTE: not KVM (TCG): it cannot reproduce the dead tick, strict recovery checks are NOT applied\n";
        write(1, m.as_ptr(), m.len());
    }
    if local_irqs(c).is_none() { return fail(b"CPU absent from /proc/leandros_timer"); }
    if stat(b"dead_recovered").is_none() { return fail(b"no dead_recovered line"); }
    let other = if c == 0 { 1 } else { 0 };
    if local_irqs(other).is_none() { return fail(b"helper CPU absent from /proc/leandros_timer"); }
    if !pin(other) { return fail(b"sched_setaffinity(helper) failed"); }
    let rate = match run_attempt(c) { Some(r) => r, None => return fail(b"worker could not pin to the CPU (sched_setaffinity failed)") };
    let consumed = stat(b"stall_consumed").unwrap_or(0);
    // Absolute: the stall hits during early boot tests, before this one starts.
    let rec = stat(b"dead_recovered").unwrap_or(0);
    print_kv(b"dead_local_tick: irqs in 1s = \0", rate);
    print_kv(b"dead_local_tick: stall_consumed = \0", consumed);
    print_kv(b"dead_local_tick: dead_recovered = \0", rec);
    for (i, nm) in [&b"dead_local_tick: recovered_by_state periodic = \0"[..], &b"dead_local_tick: recovered_by_state deadline = \0"[..], &b"dead_local_tick: recovered_by_state realign = \0"[..]].iter().enumerate() {
        print_kv(nm, statn(b"recovered_by_state", i).unwrap_or(99));
    }
    print_kv(b"dead_local_tick: stale_ignored = \0", stat(b"stale_ignored").unwrap_or(99));
    if consumed != 1 { return fail(b"the stall did not run exactly once (stall_consumed != 1)"); }
    if !kvm { return report(name, rate >= 50); }
    // KVM, strict. fix 1 (count reload after the flip) keeps the tick alive,
    // so no recovery is needed; without it the stall kills the tick and fix 2
    // (check_alive on a periodic CPU) must bring it back exactly once; with
    // neither the tick stays dead (the red case, which deadtimertest.py expects).
    if fixmask & 1 != 0 {
        if rec != 0 { return fail(b"fix 1 active but dead_recovered != 0 (stall did not hit, or fix 1 ineffective)"); }
        if rate < 50 { return fail(b"tick below 50 Hz with fix 1"); }
    } else if fixmask & 2 != 0 {
        // The stall only sometimes kills the tick (a pending one-shot IRQ can re-enter
        // program_periodic and revive it), so retry the stall in this boot until one kills the
        // tick and fix 2 recovers it. Per attempt: killed (countdown 0 at the flip), recovered, alive.
        let (mut r0, mut p0, mut k0, mut rate) = (0u64, 0u64, 0u64, rate);
        let mut attempt = 0u64;
        loop {
            let rec = stat(b"dead_recovered").unwrap_or(0);
            let rec_per = statn(b"recovered_by_state", 0).unwrap_or(99);
            let killed = stat(b"stall_killed").unwrap_or(0);
            print_kv(b"dead_local_tick: attempt = \0", attempt);
            print_kv(b"dead_local_tick:   killed = \0", killed - k0);
            print_kv(b"dead_local_tick:   recovered = \0", rec - r0);
            print_kv(b"dead_local_tick:   alive_rate = \0", rate);
            let (dr, dp) = (rec - r0, rec_per.wrapping_sub(p0));
            if rate < 50 { return fail(b"tick below 50 Hz (fix 2 did not recover a dead tick)"); }
            if dr > 1 || dr != dp { return fail(b"fix 2 only: recovery count wrong (rec > 1 or not all periodic-state)"); }
            if dr == 1 { return report(name, true); }
            // dr == 0 and alive: the stall did not kill the tick: inconclusive, try again.
            if attempt >= 11 || !rearm_stall(c) { break; }
            r0 = rec; p0 = rec_per; k0 = killed;
            attempt += 1;
            rate = match run_attempt(c) { Some(r) => r, None => return fail(b"worker could not pin to the CPU (sched_setaffinity failed)") };
        }
        write(1, b"dead_local_tick: INCONCLUSIVE: the stall never killed the tick\n".as_ptr(), 63);
        return report(name, false);
    } else {
        // Neither fix: the stall is repeated for the same reason, until the tick is dead.
        let (mut rate, mut attempt) = (rate, 0u64);
        loop {
            print_kv(b"dead_local_tick: attempt = \0", attempt);
            print_kv(b"dead_local_tick:   killed in all = \0", stat(b"stall_killed").unwrap_or(0));
            print_kv(b"dead_local_tick:   alive_rate = \0", rate);
            if rate < 50 { return fail(b"tick is dead (no fix active)"); }
            if stat(b"dead_recovered") != Some(0) { return fail(b"dead_recovered != 0 without recovery"); }
            if attempt >= 11 || !rearm_stall(c) { break; }
            attempt += 1;
            rate = match run_attempt(c) { Some(r) => r, None => return fail(b"worker could not pin to the CPU (sched_setaffinity failed)") };
        }
        write(1, b"dead_local_tick: INCONCLUSIVE: the stall never killed the tick\n".as_ptr(), 63);
        return report(name, false);
    }
    report(name, true)
}

// ── Helpers ─────────────────────────────────────────────────────────────────

/// Print `label` followed by `v` in decimal and a newline — no libc formatting
/// available in this no_std binary.
unsafe fn print_kv(label: &[u8], v: u64) {
    write(1, label.as_ptr(), label.len() - 1);
    let mut buf = [0u8; 20];
    let mut n = 0;
    let mut x = v;
    loop {
        buf[n] = b'0' + (x % 10) as u8;
        n += 1;
        x /= 10;
        if x == 0 { break; }
    }
    let mut out = [0u8; 20];
    for i in 0..n { out[i] = buf[n - 1 - i]; }
    write(1, out.as_ptr(), n);
    write(1, b"\n".as_ptr(), 1);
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

// ── itimer/POSIX timer values below one tick ────────────────────────────────
//
// setitimer/timer_settime used to convert to 100 Hz ticks, flooring: a 5 ms
// it_value became 0 ticks, which is "disarm" — the timer silently never
// fired — and any sub-tick remainder made the expiry up to 10 ms early. Now
// in ns: a 5 ms ITIMER_REAL must read back armed (0 < remaining <= 5 ms) and
// SIGALRM must not arrive before 5 ms have elapsed; a 3 ms POSIX timer the
// same. (Delivery is still noticed at syscall return, hence the 1 ms sleeps.)
unsafe fn test_itimer_subtick_arms_never_early() -> bool {
    let name = b"itimer_subtick_arms_never_early\0";
    if !install_sigalrm_handler() { return report(name, false); }

    SIGALRM_COUNT.store(0, Ordering::SeqCst);
    let v = itimerval {
        it_interval: timeval { tv_sec: 0, tv_usec: 0 },
        it_value:    timeval { tv_sec: 0, tv_usec: 5_000 },
    };
    let t0 = now_ns();
    let set_ok = setitimer(ITIMER_REAL, &v, core::ptr::null_mut()) == 0;
    let mut cur = core::mem::zeroed::<itimerval>();
    let got = getitimer(ITIMER_REAL, &mut cur) == 0;
    let armed = got && cur.it_value.tv_sec == 0 && cur.it_value.tv_usec > 0
        && cur.it_value.tv_usec <= 5_000;
    let mut it_el = -1i64;
    for _ in 0..200 {
        if SIGALRM_COUNT.load(Ordering::SeqCst) > 0 { it_el = now_ns() - t0; break; }
        sleep_ms(1);
    }
    let it_ok = set_ok && armed && it_el >= 5_000_000;

    SIGALRM_COUNT.store(0, Ordering::SeqCst);
    let mut evp = zeroed_sigevent(SIGALRM);
    let mut tid: timer_t = core::ptr::null_mut();
    let mut pt_el = -1i64;
    if timer_create(CLOCK_MONOTONIC, &mut evp, &mut tid) == 0 {
        let spec = itimerspec {
            it_interval: timespec { tv_sec: 0, tv_nsec: 0 },
            it_value:    timespec { tv_sec: 0, tv_nsec: 3_000_000 },
        };
        let t1 = now_ns();
        if timer_settime(tid, 0, &spec, core::ptr::null_mut()) == 0 {
            for _ in 0..200 {
                if SIGALRM_COUNT.load(Ordering::SeqCst) > 0 { pt_el = now_ns() - t1; break; }
                sleep_ms(1);
            }
        }
        timer_delete(tid);
    }
    let pt_ok = pt_el >= 3_000_000;

    print_kv(b"  itimer_5ms_elapsed_us=\0", it_el.max(0) as u64 / 1000);
    print_kv(b"  timer_settime_3ms_elapsed_us=\0", pt_el.max(0) as u64 / 1000);
    report(name, it_ok && pt_ok)
}

// ── Timer signals wake a thread that is parked in the kernel ────────────────
//
// Expiry used to be noticed only on the owner's next syscall RETURN, so a
// process asleep in pause()/sigsuspend()/sigwaitinfo() with no other wake
// source never saw its own SIGALRM. Each case below parks with nothing but
// the timer to wake it. A forked watchdog sends SIGUSR1 (handled, so it
// interrupts any of these waits) after WATCHDOG_MS, so a regression FAILs
// instead of hanging the suite.

const SIGUSR1: c_int = 10;
const SIG_BLOCK: c_int = 0;
const SIG_SETMASK: c_int = 2;
const SA_RESTART: c_int = 0x1000_0000;
const EINTR: c_int = 4;
const SI_TIMER: c_int = -2;
const SIGRT_TEST: c_int = 40; // a real-time signal, clear of musl's reserved pair
const WATCHDOG_MS: i64 = 3000;

static SIGUSR1_COUNT: AtomicI32 = AtomicI32::new(0);
static SIGRT_COUNT: AtomicI32 = AtomicI32::new(0);
extern "C" fn sigusr1_handler(_sig: c_int) { SIGUSR1_COUNT.fetch_add(1, Ordering::SeqCst); }
extern "C" fn sigrt_handler(_sig: c_int) { SIGRT_COUNT.fetch_add(1, Ordering::SeqCst); }

fn bit(sig: c_int) -> sigset_t { 1u64 << (sig - 1) }

unsafe fn set_handler(sig: c_int, h: extern "C" fn(c_int), flags: c_int) -> bool {
    let act = sigaction { sa_handler: Some(h), sa_flags: flags, sa_restorer: None, sa_mask: 0, _mask_pad: [0; 15] };
    sigaction(sig, &act, core::ptr::null_mut()) == 0
}

/// Fork a child that SIGUSR1s us after `ms`. Returns its pid (or -1).
unsafe fn start_watchdog(ms: i64) -> c_int {
    SIGUSR1_COUNT.store(0, Ordering::SeqCst);
    if !set_handler(SIGUSR1, sigusr1_handler, 0) { return -1; }
    let parent = getpid();
    let pid = fork();
    if pid == 0 {
        sleep_ms(ms);
        kill(parent, SIGUSR1);
        _exit(0);
    }
    pid
}

unsafe fn stop_watchdog(pid: c_int) {
    if pid > 0 {
        kill(pid, 9);
        let mut st = 0;
        waitpid(pid, &mut st, 0);
    }
}

unsafe fn disarm_itimer() {
    let z = core::mem::zeroed::<itimerval>();
    setitimer(ITIMER_REAL, &z, core::ptr::null_mut());
}

/// alarm(1) + pause(): pause returns -1/EINTR after the handler ran, at
/// >= 1 s (never early) and well before the watchdog.
unsafe fn test_alarm_wakes_pause() -> bool {
    let name = b"alarm_wakes_pause\0";
    if !install_sigalrm_handler() { return report(name, false); }
    SIGALRM_COUNT.store(0, Ordering::SeqCst);
    let wd = start_watchdog(WATCHDOG_MS);
    let t0 = now_ns();
    alarm(1);
    let r = pause();
    let err = *__errno_location();
    let el = now_ns() - t0;
    alarm(0);
    stop_watchdog(wd);
    let got = SIGALRM_COUNT.load(Ordering::SeqCst);
    print_kv(b"  alarm1_pause_elapsed_us=\0", el.max(0) as u64 / 1000);
    report(name, wd > 0 && r == -1 && err == EINTR && got == 1
        && SIGUSR1_COUNT.load(Ordering::SeqCst) == 0
        && el >= 1_000_000_000 && el < 1_500_000_000)
}

/// SIGALRM blocked, setitimer(20 ms), sigsuspend(empty): the handler runs
/// inside sigsuspend, which returns EINTR with the old (blocking) mask back.
unsafe fn test_setitimer_wakes_sigsuspend() -> bool {
    let name = b"setitimer_wakes_sigsuspend\0";
    if !install_sigalrm_handler() { return report(name, false); }
    SIGALRM_COUNT.store(0, Ordering::SeqCst);
    let mut old: sigset_t = 0;
    let blk = bit(SIGALRM);
    sigprocmask(SIG_BLOCK, &blk, &mut old);
    let wd = start_watchdog(WATCHDOG_MS);
    let v = itimerval {
        it_interval: timeval { tv_sec: 0, tv_usec: 0 },
        it_value:    timeval { tv_sec: 0, tv_usec: 20_000 },
    };
    let t0 = now_ns();
    setitimer(ITIMER_REAL, &v, core::ptr::null_mut());
    let empty: sigset_t = 0;
    let r = sigsuspend(&empty);
    let err = *__errno_location();
    let el = now_ns() - t0;
    stop_watchdog(wd);
    disarm_itimer();
    let mut after: sigset_t = 0;
    sigprocmask(SIG_SETMASK, &old, &mut after);
    let restored = after & blk != 0;
    print_kv(b"  itimer20_sigsuspend_elapsed_us=\0", el.max(0) as u64 / 1000);
    report(name, wd > 0 && r == -1 && err == EINTR && restored
        && SIGALRM_COUNT.load(Ordering::SeqCst) == 1
        && SIGUSR1_COUNT.load(Ordering::SeqCst) == 0
        && el >= 20_000_000 && el < 500_000_000)
}

/// Signals that the process ignores by default (SIGURG, and SIGCHLD of a child
/// that exits) arrive while it sleeps in sigsuspend: only the SIGALRM 200 ms
/// after the start may end the wait. The kernel used to return EINTR for them
/// with no handler run, so a SIGCHLD that came late (the child of the watchdog
/// of the test before) made setitimer_wakes_sigsuspend fail now and then.
unsafe fn test_sigsuspend_ignored_signal_sleeps_on() -> bool {
    const SIGURG: c_int = 23;
    let name = b"sigsuspend_ignored_signal_sleeps_on\0";
    if !install_sigalrm_handler() { return report(name, false); }
    SIGALRM_COUNT.store(0, Ordering::SeqCst);
    let mut old: sigset_t = 0;
    let blk = bit(SIGALRM);
    sigprocmask(SIG_BLOCK, &blk, &mut old);
    let v = itimerval {
        it_interval: timeval { tv_sec: 0, tv_usec: 0 },
        it_value:    timeval { tv_sec: 0, tv_usec: 200_000 },
    };
    let t0 = now_ns();
    setitimer(ITIMER_REAL, &v, core::ptr::null_mut());
    let parent = getpid();
    let pid = fork();
    if pid == 0 {
        sleep_ms(50);
        kill(parent, SIGURG);
        _exit(0);
    }
    let empty: sigset_t = 0;
    let r = sigsuspend(&empty);
    let err = *__errno_location();
    let el = now_ns() - t0;
    disarm_itimer();
    if pid > 0 { let mut st = 0; waitpid(pid, &mut st, 0); }
    sigprocmask(SIG_SETMASK, &old, core::ptr::null_mut());
    print_kv(b"  ignored_signal_sigsuspend_elapsed_us=\0", el.max(0) as u64 / 1000);
    report(name, pid > 0 && r == -1 && err == EINTR
        && SIGALRM_COUNT.load(Ordering::SeqCst) == 1 && el >= 200_000_000)
}

/// SIGSTOP and SIGCONT to a process in sigsuspend: no handler runs, so the call
/// goes on (Linux ERESTARTNOHAND) until the SIGALRM 400 ms after the start.
/// It used to return EINTR after the SIGCONT.
unsafe fn test_sigsuspend_stop_cont_sleeps_on() -> bool {
    let name = b"sigsuspend_stop_cont_sleeps_on\0";
    if !install_sigalrm_handler() { return report(name, false); }
    let mut old: sigset_t = 0;
    let blk = bit(SIGALRM);
    sigprocmask(SIG_BLOCK, &blk, &mut old);
    let pid = fork();
    if pid == 0 {
        SIGALRM_COUNT.store(0, Ordering::SeqCst);
        let v = itimerval {
            it_interval: timeval { tv_sec: 0, tv_usec: 0 },
            it_value:    timeval { tv_sec: 0, tv_usec: 400_000 },
        };
        let t0 = now_ns();
        setitimer(ITIMER_REAL, &v, core::ptr::null_mut());
        let empty: sigset_t = 0;
        let r = sigsuspend(&empty);
        let err = *__errno_location();
        let el = now_ns() - t0;
        let mut after: sigset_t = 0;
        sigprocmask(SIG_SETMASK, &old, &mut after);
        let ok = r == -1 && err == EINTR && SIGALRM_COUNT.load(Ordering::SeqCst) == 1
            && el >= 400_000_000 && after & blk != 0;
        _exit(if ok { 0 } else { 1 });
    }
    sigprocmask(SIG_SETMASK, &old, core::ptr::null_mut());
    if pid < 0 { return report(name, false); }
    sleep_ms(100);
    kill(pid, 19); // SIGSTOP
    let mut st = 0;
    let stopped = waitpid(pid, &mut st, 2) == pid && st & 0xff == 0x7f; // WUNTRACED
    sleep_ms(50);
    kill(pid, 18); // SIGCONT
    let ended = waitpid(pid, &mut st, 0) == pid;
    report(name, stopped && ended && st == 0)
}

/// timer_create(SIGEV_SIGNAL, real-time signal) + sigwaitinfo on it while
/// blocked: returns that signal with si_code SI_TIMER, never early.
unsafe fn test_timer_create_rt_sigwaitinfo() -> bool {
    let name = b"timer_create_rt_sigwaitinfo\0";
    SIGRT_COUNT.store(0, Ordering::SeqCst);
    set_handler(SIGRT_TEST, sigrt_handler, 0); // must NOT run: sigwaitinfo takes it
    let mut old: sigset_t = 0;
    let blk = bit(SIGRT_TEST);
    sigprocmask(SIG_BLOCK, &blk, &mut old);
    let mut evp = zeroed_sigevent(SIGRT_TEST);
    let mut tid: timer_t = core::ptr::null_mut();
    if timer_create(CLOCK_MONOTONIC, &mut evp, &mut tid) != 0 {
        sigprocmask(SIG_SETMASK, &old, core::ptr::null_mut());
        return report(name, false);
    }
    let wd = start_watchdog(WATCHDOG_MS);
    let spec = itimerspec {
        it_interval: timespec { tv_sec: 0, tv_nsec: 0 },
        it_value:    timespec { tv_sec: 0, tv_nsec: 15_000_000 },
    };
    let t0 = now_ns();
    timer_settime(tid, 0, &spec, core::ptr::null_mut());
    let mut info = [0u8; 128];
    let r = sigwaitinfo(&blk, info.as_mut_ptr());
    let el = now_ns() - t0;
    stop_watchdog(wd);
    timer_delete(tid);
    sigprocmask(SIG_SETMASK, &old, core::ptr::null_mut());
    let signo = i32::from_ne_bytes(info[0..4].try_into().unwrap());
    let code  = i32::from_ne_bytes(info[8..12].try_into().unwrap());
    print_kv(b"  rt_timer15_sigwaitinfo_elapsed_us=\0", el.max(0) as u64 / 1000);
    report(name, wd > 0 && r == SIGRT_TEST && signo == SIGRT_TEST && code == SI_TIMER
        && SIGRT_COUNT.load(Ordering::SeqCst) == 0
        && SIGUSR1_COUNT.load(Ordering::SeqCst) == 0
        && el >= 15_000_000 && el < 500_000_000)
}

/// timer_create(SIGEV_SIGNAL) with a non-zero sigev_value: the delivered
/// siginfo carries it back as si_value (`siginfo_t._sifields._timer`),
/// alongside si_code == SI_TIMER, the timer_t handle as si_tid, and a fresh
/// one-shot timer's si_overrun == 0.
unsafe fn test_timer_create_sigev_value() -> bool {
    let name = b"timer_create_sigev_value\0";
    SIGRT_COUNT.store(0, Ordering::SeqCst);
    set_handler(SIGRT_TEST, sigrt_handler, 0); // must NOT run: sigwaitinfo takes it
    let mut old: sigset_t = 0;
    let blk = bit(SIGRT_TEST);
    sigprocmask(SIG_BLOCK, &blk, &mut old);
    // A pointer-sized sigev_value so all 8 bytes are deterministic (a union
    // literal naming only `sival_int` leaves the upper 4 bytes unspecified).
    const SIVAL: usize = 0x5a5a;
    let mut evp = sigevent {
        sigev_value: sigval { sival_ptr: SIVAL as *mut c_void },
        sigev_signo: SIGRT_TEST,
        sigev_notify: SIGEV_SIGNAL,
        sigev_notify_thread_id: 0,
        __unused1: [0; 11],
    };
    let mut tid: timer_t = core::ptr::null_mut();
    if timer_create(CLOCK_MONOTONIC, &mut evp, &mut tid) != 0 {
        sigprocmask(SIG_SETMASK, &old, core::ptr::null_mut());
        return report(name, false);
    }
    let wd = start_watchdog(WATCHDOG_MS);
    let spec = itimerspec {
        it_interval: timespec { tv_sec: 0, tv_nsec: 0 },
        it_value:    timespec { tv_sec: 0, tv_nsec: 15_000_000 },
    };
    timer_settime(tid, 0, &spec, core::ptr::null_mut());
    let mut info = [0u8; 128];
    let r = sigwaitinfo(&blk, info.as_mut_ptr());
    stop_watchdog(wd);
    timer_delete(tid);
    sigprocmask(SIG_SETMASK, &old, core::ptr::null_mut());
    let signo    = i32::from_ne_bytes(info[0..4].try_into().unwrap());
    let code     = i32::from_ne_bytes(info[8..12].try_into().unwrap());
    let si_tid   = i32::from_ne_bytes(info[16..20].try_into().unwrap());
    let overrun  = u32::from_ne_bytes(info[20..24].try_into().unwrap());
    let si_value = u64::from_ne_bytes(info[24..32].try_into().unwrap());
    report(name, r == SIGRT_TEST && signo == SIGRT_TEST && code == SI_TIMER
        && si_tid == tid as i32 && overrun == 0 && si_value == SIVAL as u64
        && SIGRT_COUNT.load(Ordering::SeqCst) == 0)
}

const SIGRT_TID_TEST: c_int = 41; // distinct real-time signal, SIGEV_THREAD_ID only

static SIGEV_TID_HANDLER_TID:   AtomicI32 = AtomicI32::new(0);
static SIGEV_TID_HANDLER_COUNT: AtomicI32 = AtomicI32::new(0);
static SIGEV_TID_WORKER_TID:    AtomicI32 = AtomicI32::new(0);

/// Runs on whichever thread actually receives `SIGRT_TID_TEST` — recording
/// its own tid is how the test tells apart "delivered to the named thread"
/// from "delivered to the tgid leader" (the process-directed heuristic's
/// pick, since the leader is created first and scanned first).
extern "C" fn sigev_tid_handler(_sig: c_int) {
    SIGEV_TID_HANDLER_TID.store(unsafe { syscall(nr::GETTID, 0 as c_long) } as i32, Ordering::SeqCst);
    SIGEV_TID_HANDLER_COUNT.fetch_add(1, Ordering::SeqCst);
}

extern "C" fn sigev_tid_worker(_arg: *mut c_void) -> *mut c_void {
    SIGEV_TID_WORKER_TID.store(unsafe { syscall(nr::GETTID, 0 as c_long) } as i32, Ordering::SeqCst);
    // Busy-wait (short sleeps, never blocking on the signal itself) for the
    // handler to run, bounded by the caller's watchdog.
    for _ in 0..500 {
        if SIGEV_TID_HANDLER_COUNT.load(Ordering::SeqCst) != 0 { break; }
        sleep_ms(2);
    }
    core::ptr::null_mut()
}

/// timer_create(SIGEV_THREAD_ID) delivers to the *named thread* — not the
/// tgid leader the process-directed heuristic would otherwise pick (it scans
/// `0..MAX_TASKS` and the leader, created first, is found first). Both the
/// main thread and the worker are unmasked and unblocked for
/// `SIGRT_TID_TEST` here, so a delivery that fell back to process-directed
/// routing would land on the main thread; this only passes if it lands on
/// the worker specifically.
unsafe fn test_timer_create_sigev_thread_id() -> bool {
    let name = b"timer_create_sigev_thread_id\0";
    SIGEV_TID_HANDLER_TID.store(0, Ordering::SeqCst);
    SIGEV_TID_HANDLER_COUNT.store(0, Ordering::SeqCst);
    SIGEV_TID_WORKER_TID.store(0, Ordering::SeqCst);
    if !set_handler(SIGRT_TID_TEST, sigev_tid_handler, 0) { return report(name, false); }

    let mut thread: pthread_t = core::ptr::null_mut();
    if pthread_create(&mut thread, core::ptr::null(), sigev_tid_worker, core::ptr::null_mut()) != 0 {
        return report(name, false);
    }
    let wd = start_watchdog(WATCHDOG_MS);
    let mut worker_tid = 0i32;
    for _ in 0..200 {
        worker_tid = SIGEV_TID_WORKER_TID.load(Ordering::SeqCst);
        if worker_tid != 0 { break; }
        sleep_ms(2);
    }
    let mut evp = sigevent {
        sigev_value: sigval { sival_int: 0 },
        sigev_signo: SIGRT_TID_TEST,
        sigev_notify: SIGEV_THREAD_ID,
        sigev_notify_thread_id: worker_tid,
        __unused1: [0; 11],
    };
    let mut tid: timer_t = core::ptr::null_mut();
    let created = worker_tid != 0 && timer_create(CLOCK_MONOTONIC, &mut evp, &mut tid) == 0;
    if created {
        let spec = itimerspec {
            it_interval: timespec { tv_sec: 0, tv_nsec: 0 },
            it_value:    timespec { tv_sec: 0, tv_nsec: 15_000_000 },
        };
        timer_settime(tid, 0, &spec, core::ptr::null_mut());
    }
    let mut retval: *mut c_void = core::ptr::null_mut();
    pthread_join(thread, &mut retval);
    stop_watchdog(wd);
    if created { timer_delete(tid); }
    let handler_tid   = SIGEV_TID_HANDLER_TID.load(Ordering::SeqCst);
    let handler_count = SIGEV_TID_HANDLER_COUNT.load(Ordering::SeqCst);
    report(name, wd > 0 && created && handler_count == 1 && handler_tid == worker_tid)
}

/// A 5 ms periodic ITIMER_REAL waking sigsuspend 10 times: the k-th wake is
/// never before k * 5 ms after arming, and the run is not tick-paced.
unsafe fn test_itimer_periodic_sigsuspend_never_early() -> bool {
    let name = b"itimer_periodic_sigsuspend_never_early\0";
    if !install_sigalrm_handler() { return report(name, false); }
    SIGALRM_COUNT.store(0, Ordering::SeqCst);
    let mut old: sigset_t = 0;
    let blk = bit(SIGALRM);
    sigprocmask(SIG_BLOCK, &blk, &mut old);
    let wd = start_watchdog(WATCHDOG_MS);
    let v = itimerval {
        it_interval: timeval { tv_sec: 0, tv_usec: 5_000 },
        it_value:    timeval { tv_sec: 0, tv_usec: 5_000 },
    };
    let empty: sigset_t = 0;
    let t0 = now_ns();
    setitimer(ITIMER_REAL, &v, core::ptr::null_mut());
    let mut early = 0u64;
    let mut max_late = 0i64;
    let mut done = 0i64;
    while done < 10 && SIGUSR1_COUNT.load(Ordering::SeqCst) == 0 {
        sigsuspend(&empty);
        let el = now_ns() - t0;
        let k = SIGALRM_COUNT.load(Ordering::SeqCst) as i64;
        if k == 0 { continue; }
        // k expirations have been delivered, the k-th due at k * 5 ms.
        if el < k * 5_000_000 { early += 1; }
        max_late = max_late.max(el - k * 5_000_000);
        done = k;
    }
    let total = now_ns() - t0;
    disarm_itimer();
    stop_watchdog(wd);
    sigprocmask(SIG_SETMASK, &old, core::ptr::null_mut());
    print_kv(b"  periodic5ms_x10_total_us=\0", total.max(0) as u64 / 1000);
    print_kv(b"  periodic5ms_max_late_us=\0", max_late.max(0) as u64 / 1000);
    print_kv(b"  periodic5ms_early=\0", early);
    report(name, wd > 0 && done >= 10 && early == 0
        && SIGUSR1_COUNT.load(Ordering::SeqCst) == 0 && total < 500_000_000)
}

/// A blocking pipe read interrupted by a timer signal: with SA_RESTART it is
/// transparently restarted and returns the byte a child writes at ~150 ms
/// (measured from before the fork);
/// without it, it fails EINTR at the timer (~20 ms).
unsafe fn test_blocked_read_sa_restart() -> bool {
    let name = b"blocked_read_sa_restart\0";
    let mut ok = true;
    for &restart in &[true, false] {
        SIGALRM_COUNT.store(0, Ordering::SeqCst);
        if !set_handler(SIGALRM, sigalrm_handler, if restart { SA_RESTART } else { 0 }) {
            return report(name, false);
        }
        let mut fds = [0 as c_int; 2];
        if pipe(fds.as_mut_ptr()) != 0 { return report(name, false); }
        // Start the clock before fork: the child's 150 ms sleep begins after
        // this point, so a restarted read cannot legitimately return before
        // el = 150 ms. Taking t0 after fork let the child's sleep start first
        // and failed the bound by the fork-return latency (144 ms seen).
        let t0 = now_ns();
        let child = fork();
        if child == 0 {
            close(fds[0]);
            sleep_ms(150);
            write(fds[1], b"x".as_ptr(), 1);
            _exit(0);
        }
        close(fds[1]);
        let v = itimerval {
            it_interval: timeval { tv_sec: 0, tv_usec: 0 },
            it_value:    timeval { tv_sec: 0, tv_usec: 20_000 },
        };
        setitimer(ITIMER_REAL, &v, core::ptr::null_mut());
        let mut b = 0u8;
        let r = read(fds[0], &mut b, 1);
        let err = *__errno_location();
        let el = now_ns() - t0;
        disarm_itimer();
        let mut st = 0;
        waitpid(child, &mut st, 0);
        close(fds[0]);
        let got = SIGALRM_COUNT.load(Ordering::SeqCst);
        let case_ok = if restart {
            r == 1 && b == b'x' && got == 1 && el >= 150_000_000
        } else {
            r == -1 && err == EINTR && got == 1 && el >= 20_000_000 && el < 140_000_000
        };
        print_kv(if restart { b"  sa_restart_read_elapsed_us=\0" } else { b"  no_restart_read_elapsed_us=\0" },
                 el.max(0) as u64 / 1000);
        ok &= case_ok;
    }
    install_sigalrm_handler();
    report(name, ok)
}
