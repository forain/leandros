//! adjtimex and clock_adjtime: the clock is steered instead of set.
//!
//! `sched::ntp` has the rules, `sched::set_clock_rate` the clock. Here are the
//! calls, the one lock around the state, and the timer that hands out an offset
//! second by second. It is armed only while there is something to hand out or a
//! leap second is due, so an idle machine is not woken by it.

use alloc::boxed::Box;
use core::sync::atomic::{AtomicI64, Ordering};
use sched::hrtimer::{HrTimer, TimerMode};
use sched::ksync::KMutex;
use sched::ntp::{Now, Ntp, Timex, NS};
use sched::uaccess::{read_user, write_user};

/// Also held while the wall clock is set, so that a step and what it does to
/// the state are one. A sleeping lock: a step wakes timers.
static STATE: KMutex<Ntp> = KMutex::new(Ntp::new());
static TIMER: spin::Once<Box<HrTimer>> = spin::Once::new();
/// The rate the clock has. Written with `STATE` held.
static RATE: AtomicI64 = AtomicI64::new(0);

/// CLOCK_TAI - CLOCK_REALTIME as the state has it, ns.
fn tai(n: &Ntp) -> i64 { n.tai as i64 * NS }

fn now() -> Now { Now { mono: sched::monotonic_ns(), raw: sched::monotonic_raw_ns(), real: sched::realtime_ns() } }

/// Do what is due.
fn advance(n: &mut Ntp) {
    let leap = n.advance(now());
    if leap != 0 {
        crate::syscall::step_realtime(sched::realtime_offset_ns().saturating_add(leap as i64 * NS), tai(n));
        crate::serial_print_str(if leap < 0 { "[CLOCK] leap second inserted
" } else { "[CLOCK] leap second left out
" });
    }
}

/// Give the clock what the state says now, and arm the timer for the rest.
/// False if there is no timer: then nothing is worked off, since nobody would
/// end it.
fn apply(n: &mut Ntp) -> bool {
    let timer = TIMER.call_once(|| HrTimer::new(on_timer, 0, TimerMode::Worker));
    let armed = match n.wake(now()) {
        Some(at) => timer.start_at(at, 0),
        None => { timer.cancel(); true }
    };
    if !armed { n.stop(); }
    let rate = n.rate();
    if RATE.swap(rate, Ordering::Relaxed) != rate { sched::set_clock_rate(rate); }
    if tai(n) != sched::tai_offset_ns() { crate::syscall::step_realtime(sched::realtime_offset_ns(), tai(n)); }
    armed
}

extern "C" fn on_timer(_: usize) {
    let mut n = STATE.lock();
    advance(&mut n);
    apply(&mut n);
}

/// The wall clock is set to `ns` (clock_settime, settimeofday).
pub fn set_time(ns: u64) {
    let mut n = STATE.lock();
    crate::syscall::step_realtime((ns as i64).saturating_sub(sched::monotonic_ns() as i64), tai(&n));
    n.clear();
    apply(&mut n);
}

/// adjtimex(2) with the structure at `ptr`: the state of the clock, or an errno.
pub fn sys_adjtimex(ptr: usize) -> isize {
    let Some(mut t) = read_user::<Timex>(ptr) else { return -14 };
    if let Err(e) = Ntp::check(&t, sched::caps::host_capable(sched::caps::CAP_SYS_TIME)) { return e; }
    let state = {
        let mut n = STATE.lock();
        advance(&mut n);
        if let Some(by) = Ntp::step(&t) {
            // No time before 1970 or past the end of the clock.
            if (sched::realtime_ns() as i64).checked_add(by).map_or(true, |v| v < 0) { return -22; }
            crate::syscall::step_realtime(sched::realtime_offset_ns().saturating_add(by), tai(&n));
            n.clear();
        }
        let r = n.adjtimex(&mut t, now());
        n.set_time(&mut t, sched::realtime_ns());
        if apply(&mut n) { r as isize } else { -12 }
    };
    if write_user(ptr, t) { state } else { -14 }
}

/// clock_adjtime(2). Only the wall clock can be steered, as on Linux.
pub fn sys_clock_adjtime(clock: i32, ptr: usize) -> isize {
    match clock {
        0 => sys_adjtimex(ptr),
        _ if read_user::<Timex>(ptr).is_none() => -14,
        // The other clocks there are, and the CPU clocks of processes: EOPNOTSUPP.
        1..=9 | 11 => -95,
        c if c < 0 && c & 7 != 3 => -95,
        _ => -22,
    }
}
