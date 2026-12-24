//! `epolltest race`: a descriptor becomes ready at the very moment it is added to an instance another thread is parked on. Whichever
//! comes first, the parked thread hears of it: the add finds the descriptor ready, or its later edge reaches the thread. The writer's
//! delay goes through the length of the add, so that the write falls into every part of it in some rounds.
//!
//! A round without an event in time fails, and says why: a wake that was lost ends with the thread's own time limit (or with nothing
//! at all), while a late CPU shows as a late write, a late wake or a gap in the clock of a thread that never sleeps for long.

use crate::*;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, Ordering::SeqCst};

const ROUNDS: u32 = 20_000;
/// Enough rounds by then where the threads have to share a CPU.
const MAX_MS: i64 = 20_000;
/// The longest delay of the writer, in turns of its loop.
const SWEEP: u32 = 4_000;

static EP: AtomicI32 = AtomicI32::new(-1);
static FD: AtomicI32 = AtomicI32::new(-1);
static GO: AtomicU32 = AtomicU32::new(0);
static SEEN: AtomicU32 = AtomicU32::new(0);
/// How long the main thread waits for the event of a round, and the waiter for any.
const LIMIT_US: i64 = 1_000_000;
const WAIT_MS: c_int = 3_000;
/// For the report of a failed round, in us of the clock: when the waiter began its wait, from when to when the last one that
/// ended had lasted, and how many ended without an event; when the writer had written, and the longest time between two of its
/// looks at the clock.
static WAIT_FROM: AtomicI64 = AtomicI64::new(0);
static LAST_FROM: AtomicI64 = AtomicI64::new(0);
static WAIT_TO: AtomicI64 = AtomicI64::new(0);
static EMPTY: AtomicU32 = AtomicU32::new(0);
static WROTE: AtomicU32 = AtomicU32::new(0);
static WROTE_AT: AtomicI64 = AtomicI64::new(0);
static WRITER_GAP: AtomicI64 = AtomicI64::new(0);
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn waiter(_a: *mut c_void) -> *mut c_void {
    unsafe {
        let mut ev = [epoll_event { events: 0, data: epoll_data { u64: 0 } }; 1];
        // Longer than the main thread waits for an answer: only a wake can make it in time.
        while !STOP.load(SeqCst) {
            let from = now_us();
            WAIT_FROM.store(from, SeqCst);
            let got = epoll_wait(EP.load(SeqCst), ev.as_mut_ptr(), 1, WAIT_MS) == 1;
            // Before SEEN and EMPTY, after which the main thread reads them.
            LAST_FROM.store(from, SeqCst);
            WAIT_TO.store(now_us(), SeqCst);
            if got { SEEN.store(ev[0].data.u64 as u32, SeqCst); } else { EMPTY.fetch_add(1, SeqCst); }
        }
    }
    core::ptr::null_mut()
}

extern "C" fn writer(_a: *mut c_void) -> *mut c_void {
    let mut last = 0;
    let (mut before, mut turns) = (unsafe { now_us() }, 0u32);
    let look = |before: &mut i64| {
        let t = unsafe { now_us() };
        WRITER_GAP.fetch_max(t - *before, SeqCst);
        *before = t;
    };
    while !STOP.load(SeqCst) {
        let n = GO.load(SeqCst);
        if n == last {
            // Not at every turn: the write should follow the start of a round at once.
            turns = turns.wrapping_add(1);
            if turns % 256 == 0 { look(&mut before); }
            core::hint::spin_loop();
            continue;
        }
        last = n;
        WRITER_GAP.store(0, SeqCst);
        for _ in 0..n.wrapping_mul(37) % SWEEP { core::hint::spin_loop(); }
        unsafe { efd_bump(FD.load(SeqCst)); }
        look(&mut before);
        WROTE_AT.store(before, SeqCst);
        WROTE.store(n, SeqCst);
    }
    core::ptr::null_mut()
}

unsafe fn now_us() -> i64 {
    let mut t: timespec = core::mem::zeroed();
    clock_gettime(CLOCK_MONOTONIC, &mut t);
    t.tv_sec as i64 * 1_000_000 + t.tv_nsec as i64 / 1000
}

/// One line of text and numbers, which are times in us and are shown in ms.
struct Line { b: [u8; 200], n: usize }
impl Line {
    fn new() -> Line { Line { b: [0; 200], n: 0 } }
    fn text(mut self, s: &[u8]) -> Line {
        for &c in s { if self.n < self.b.len() - 1 { self.b[self.n] = c; self.n += 1; } }
        self
    }
    fn num(self, v: u64) -> Line {
        let (mut d, mut i, mut v) = ([0u8; 20], 20, v);
        loop { i -= 1; d[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
        self.text(&d[i..])
    }
    fn ms(self, us: i64) -> Line {
        let l = if us < 0 { self.text(b"-") } else { self };
        let us = us.unsigned_abs();
        l.num(us / 1000).text(&[b'.', b'0' + (us / 100 % 10) as u8]).text(b" ms")
    }
    fn say(mut self) {
        self.b[self.n] = b'\n';
        unsafe { write(1, self.b.as_ptr(), self.n + 1); }
    }
}

#[repr(C)]
struct PollFd { fd: c_int, events: i16, revents: i16 }
extern "C" { fn poll(fds: *mut PollFd, n: u64, ms: c_int) -> c_int; }

/// Round `n`, whose add ran from `t0` to `t1`, had no event within the limit. `gap`: the longest time between two looks at the
/// clock of the main thread, `empty`: `EMPTY` before the round. The event may still come: wait until the waiter's own limit is over.
unsafe fn explain(n: u32, t0: i64, t1: i64, mut gap: i64, empty: u32) {
    // Does the instance have it? This look takes nothing away.
    let mut p = PollFd { fd: EP.load(SeqCst), events: EPOLLIN as i16, revents: 0 };
    let ready = poll(&mut p, 1, 0) == 1 && p.revents & EPOLLIN as i16 != 0;
    let since = WAIT_FROM.load(SeqCst);
    let mut last = now_us();
    let end = last + WAIT_MS as i64 * 1000 + LIMIT_US;
    // A wait that ends empty and began before the add would have been the one to hear of it.
    while SEEN.load(SeqCst) != n && EMPTY.load(SeqCst) == empty && last < end {
        usleep(1000);
        let t = now_us();
        gap = gap.max(t - last);
        last = t;
    }
    let (from, to) = (LAST_FROM.load(SeqCst), WAIT_TO.load(SeqCst));
    let l = Line::new().text(b"  round ").num(n as u64);
    let l = if SEEN.load(SeqCst) == n {
        let l = if to - from >= WAIT_MS as i64 * 1000 { l.text(b": LOST WAKE, the event came only with the end of the wait, ") }
                else { l.text(b": LATE, the event came by a wake, ") };
        l.ms(to - t0).text(b" after the add; that wait had lasted ").ms(to - from)
    } else if EMPTY.load(SeqCst) != empty {
        l.text(b": NO EVENT, the wait ended without one ").ms(to - t0).text(b" after the add, it had lasted ").ms(to - from)
    } else {
        l.text(b": NO EVENT, and the wait does not end either; it began ").ms(t0 - since).text(b" before the add")
    };
    l.say();
    let l = Line::new().text(b"  the add took ").ms(t1 - t0);
    let l = if WROTE.load(SeqCst) == n { l.text(b", the write was done ").ms(WROTE_AT.load(SeqCst) - t0).text(b" after its start") }
            else { l.text(b", the write is NOT DONE") };
    l.text(if ready { b"; at the limit the instance was ready" } else { b"; at the limit the instance was NOT ready" }).say();
    Line::new().text(b"  longest gap in the clock: main thread ").ms(gap).text(b", writer ").ms(WRITER_GAP.load(SeqCst))
        .text(b" (a gap near the limit: the CPU was away, not the wake)").say();
}

pub unsafe fn race_main() -> i32 {
    let (ep, fd) = (epoll_create1(0), efd_new());
    if ep < 0 || fd < 0 { report(b"epoll race: setup\0", false); return 1; }
    EP.store(ep, SeqCst); FD.store(fd, SeqCst);
    let mut th: [pthread_t; 2] = [core::ptr::null_mut(); 2];
    if pthread_create(&mut th[0], core::ptr::null(), waiter, core::ptr::null_mut()) != 0
        || pthread_create(&mut th[1], core::ptr::null(), writer, core::ptr::null_mut()) != 0 {
        report(b"epoll race: setup\0", false);
        return 1;
    }
    let mut ok = true;
    let start = now_ms();
    for n in 1..=ROUNDS {
        if now_ms() - start > MAX_MS { break; }
        usleep(100); // the waiter parks again
        let mut ev = epoll_event { events: EPOLLIN | EPOLLET, data: epoll_data { u64: n as u64 } };
        let empty = EMPTY.load(SeqCst);
        let t0 = now_us();
        GO.store(n, SeqCst);
        if epoll_ctl(ep, EPOLL_CTL_ADD, fd, &mut ev) != 0 { ok = false; break; }
        let t1 = now_us();
        let (mut last, mut gap) = (t1, t1 - t0);
        while SEEN.load(SeqCst) != n && last - t1 < LIMIT_US {
            usleep(20);
            let t = now_us();
            gap = gap.max(t - last);
            last = t;
        }
        if SEEN.load(SeqCst) != n { explain(n, t0, t1, gap, empty); ok = false; break; }
        epoll_ctl(ep, 2 /* EPOLL_CTL_DEL */, fd, &mut ev);
        efd_drain(fd);
    }
    STOP.store(true, SeqCst);
    for t in th { pthread_join(t, core::ptr::null_mut()); }
    report(b"epoll race: a descriptor that becomes ready while it is added wakes the parked thread\0", ok);
    !ok as i32
}
