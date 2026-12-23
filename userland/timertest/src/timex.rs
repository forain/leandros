//! adjtimex and clock_adjtime: who may call them, what they refuse and answer,
//! and what the clocks do. Each case puts the frequency, the tick and the status
//! back as they were.

use super::*;

type Timex = [i64; 26];
const ADJ_FREQUENCY: i64 = 0x0002;
const ADJ_STATUS: i64 = 0x0010;
const ADJ_TAI: i64 = 0x0080;
const ADJ_SETOFFSET: i64 = 0x0100;
const ADJ_MICRO: i64 = 0x1000;
const ADJ_NANO: i64 = 0x2000;
const ADJ_TICK: i64 = 0x4000;
const ADJTIME_SET: i64 = 0x8001;
const ADJTIME_READ: i64 = 0xa001;
const STA_NANO: i64 = 0x2000;
const CLOCK_MONOTONIC_RAW: clockid_t = 4;
const CLOCK_TAI: clockid_t = 11;

/// The state of the clock, or -errno (`rt::syscall` hands out what the kernel answers).
unsafe fn call(t: &mut Timex) -> i64 { syscall(nr::ADJTIMEX, t.as_mut_ptr() as c_long) }
unsafe fn call_on(clock: i64, t: *mut Timex) -> i64 { syscall(nr::CLOCK_ADJTIME, clock, t as c_long) }
fn tx(modes: i64) -> Timex { let mut t = [0; 26]; t[0] = modes; t }
unsafe fn raw_ns() -> i64 { let mut ts = core::mem::zeroed::<timespec>(); clock_gettime(CLOCK_MONOTONIC_RAW, &mut ts); ts_to_ns(&ts) }

/// What the monotonic clock is ahead of the raw one, read around each other.
unsafe fn ahead() -> i64 {
    let (mut best, mut at) = (i64::MAX, 0);
    for _ in 0..50 {
        let a = now_ns(); let r = raw_ns(); let b = now_ns();
        if b - a < best { best = b - a; at = (a + b) / 2 - r; }
    }
    at
}

/// Frequency, tick and status as they were.
struct Saved(Timex);
impl Saved { unsafe fn new() -> Saved { let mut t = tx(0); call(&mut t); Saved(t) } }
impl Drop for Saved {
    fn drop(&mut self) {
        let mut t = self.0;
        t[0] = ADJ_FREQUENCY | ADJ_TICK | ADJ_STATUS | if t[5] & STA_NANO != 0 { ADJ_NANO } else { ADJ_MICRO };
        unsafe { call(&mut t); }
    }
}

unsafe fn reads() -> bool {
    let mut t = tx(0);
    let r = call(&mut t);
    let real = realtime_ns();
    let at = t[9] * 1_000_000_000 + t[10] * if t[5] & STA_NANO != 0 { 1 } else { 1000 };
    let mut ok = (0..=5).contains(&r) && t[7] == 1 && t[8] == 500 << 16 && (9_000..=11_000).contains(&t[11]);
    ok &= (0..1_000_000_000).contains(&(real - at));
    let mut c = tx(0);
    ok &= call_on(0, &mut c) == r;
    // Not a clock that can be steered, not a clock, not an address.
    ok &= call_on(1, &mut c) == -95 && call_on(4, &mut c) == -95 && call_on(99, &mut c) == -22;
    ok &= call_on(0, core::ptr::null_mut()) == -14;
    ok
}

unsafe fn refusals() -> bool {
    let mut ok = true;
    let mut no = |m: i64, w: usize, v: i64, want: i64| { let mut t = tx(m); t[w] = v; let r = call(&mut t); if r != want { print_kv(b"  refused wrongly, modes=\0", m as u64); ok = false; } };
    no(ADJ_TICK, 11, 8_999, -22);
    no(ADJ_TICK, 11, 11_001, -22);
    no(ADJ_SETOFFSET, 10, 1_000_000, -22);
    no(ADJ_SETOFFSET, 10, -1, -22);
    no(ADJ_SETOFFSET, 9, -(1 << 40), -22);
    no(ADJ_FREQUENCY, 2, i64::MAX, -22);
    no(0x8000, 1, 0, -22);
    // Without the capability only the reading calls work.
    let pid = fork();
    if pid == 0 {
        if setresuid(1000, 1000, 1000) != 0 { _exit(9); }
        let good = call(&mut tx(0)) >= 0 && call(&mut tx(ADJTIME_READ)) >= 0
            && call(&mut tx(ADJTIME_SET)) == -1 && call(&mut tx(ADJ_FREQUENCY)) == -1 && call(&mut tx(ADJ_SETOFFSET)) == -1;
        _exit(if good { 0 } else { 1 });
    }
    let mut st = -1;
    waitpid(pid, &mut st, 0);
    ok && st == 0
}

/// 500 ppm and a tick of 10100 us against the raw clock, both ways.
unsafe fn rates() -> bool {
    let _s = Saved::new();
    let mut ok = true;
    for (freq, tick, ppm) in [(500i64, 10_000i64, 500i64), (-500, 10_000, -500), (0, 10_100, 10_000), (0, 9_900, -10_000)] {
        let mut t = tx(ADJ_FREQUENCY | ADJ_TICK);
        t[2] = freq << 16;
        t[11] = tick;
        if call(&mut t) < 0 || t[2] != freq << 16 || t[11] != tick { return false; }
        let (a, r) = (ahead(), raw_ns());
        sleep_ms(1000);
        let gain = (ahead() - a) as f64 * 1e6 / (raw_ns() - r) as f64;
        let off = gain - ppm as f64;
        if !(-50.0..50.0).contains(&off) { print_kv(b"  rate wrong, ppm off=\0", if off < 0.0 { -off } else { off } as u64); ok = false; }
    }
    ok
}

static STOP: AtomicI32 = AtomicI32::new(0);
static BACK: AtomicI32 = AtomicI32::new(0);
extern "C" fn reader(clk: *mut c_void) -> *mut c_void {
    let mut last = 0;
    while STOP.load(Ordering::Relaxed) == 0 {
        for _ in 0..1000 {
            let mut ts = unsafe { core::mem::zeroed::<timespec>() };
            unsafe { clock_gettime(clk as usize as clockid_t, &mut ts); }
            let n = ts_to_ns(&ts);
            if n < last { BACK.fetch_add(1, Ordering::Relaxed); }
            last = n;
        }
    }
    core::ptr::null_mut()
}

/// Readers while the rate changes a thousand times: no clock goes back.
unsafe fn never_back() -> bool {
    let _s = Saved::new();
    STOP.store(0, Ordering::SeqCst);
    BACK.store(0, Ordering::SeqCst);
    let mut th = [core::ptr::null_mut(); 3];
    for (t, clk) in th.iter_mut().zip([1usize, 0, 4]) {
        if pthread_create(t, core::ptr::null(), reader, clk as *mut c_void) != 0 { return false; }
    }
    let mut ok = true;
    let mut last = 0;
    for i in 0..1000i64 {
        let mut t = tx(ADJ_FREQUENCY | ADJ_TICK);
        t[2] = ((i * 7919) % 1001 - 500) << 16;
        t[11] = 9_000 + (i * 7907) % 2001;
        ok &= call(&mut t) >= 0;
        let n = now_ns();
        ok &= n >= last;
        last = n;
    }
    STOP.store(1, Ordering::SeqCst);
    for t in th { pthread_join(t, core::ptr::null_mut()); }
    let back = BACK.load(Ordering::SeqCst);
    if back != 0 { print_kv(b"  readings that went back=\0", back as u64); }
    ok && back == 0
}

/// A sleep is not short on the clock it waits for, whatever the rate is.
unsafe fn sleeps() -> bool {
    let _s = Saved::new();
    let mut ok = true;
    for tick in [11_000i64, 9_000] {
        let mut t = tx(ADJ_TICK);
        t[11] = tick;
        ok &= call(&mut t) >= 0;
        for ms in [1i64, 7, 30] {
            let a = now_ns();
            sleep_ms(ms);
            let d = now_ns() - a;
            if d < ms * 1_000_000 || d > ms * 1_000_000 + 500_000_000 { print_kv(b"  slept ns=\0", d as u64); ok = false; }
        }
        // The rate changes while the sleep runs.
        let pid = fork();
        if pid == 0 { let a = now_ns(); sleep_ms(300); _exit(if now_ns() - a >= 300_000_000 { 0 } else { 1 }); }
        sleep_ms(50);
        t = tx(ADJ_TICK);
        t[11] = 20_000 - tick;
        ok &= call(&mut t) >= 0;
        let mut st = -1;
        waitpid(pid, &mut st, 0);
        ok &= st == 0;
    }
    ok
}

/// adjtime: 1 ms in two to three seconds, then it is over.
unsafe fn slews() -> bool {
    let _s = Saved::new();
    let mut t = tx(ADJ_FREQUENCY | ADJ_TICK);
    t[11] = 10_000;
    if call(&mut t) < 0 { return false; }
    let a = ahead();
    t = tx(ADJTIME_SET);
    t[1] = 1000;
    if call(&mut t) < 0 { return false; }
    t = tx(ADJTIME_READ);
    let mut ok = call(&mut t) >= 0 && t[1] == 500;
    sleep_ms(4000);
    t = tx(ADJTIME_READ);
    ok &= call(&mut t) >= 0 && t[1] == 0;
    let done = ahead() - a;
    if !(980_000..1_020_000).contains(&done) { print_kv(b"  slewed ns=\0", done.unsigned_abs()); ok = false; }
    sleep_ms(1000);
    let more = ahead() - a - done;
    ok && more.abs() < 20_000
}

/// ADJ_SETOFFSET steps the wall clock and only that; ADJ_TAI moves CLOCK_TAI.
unsafe fn steps() -> bool {
    let _s = Saved::new();
    let a = realtime_ns() - now_ns();
    let mut t = tx(ADJ_SETOFFSET | ADJ_NANO);
    (t[9], t[10]) = (100, 250_000_000);
    let mut ok = call(&mut t) >= 0;
    let b = realtime_ns() - now_ns();
    ok &= (b - a - 100_250_000_000).abs() < 100_000_000;
    t = tx(ADJ_SETOFFSET | ADJ_NANO);
    (t[9], t[10]) = (-101, 750_000_000);
    ok &= call(&mut t) >= 0;
    ok &= (realtime_ns() - now_ns() - a).abs() < 100_000_000;
    // The seconds between TAI and UTC, and back.
    let mut old = tx(0);
    ok &= call(&mut old) >= 0;
    t = tx(ADJ_TAI);
    t[6] = 37;
    ok &= call(&mut t) >= 0 && t[20] as i32 == 37;
    let r = realtime_ns();
    let mut ts = core::mem::zeroed::<timespec>();
    ok &= clock_gettime(CLOCK_TAI, &mut ts) == 0 && (0..1_000_000_000).contains(&(ts_to_ns(&ts) - r - 37_000_000_000));
    t = tx(ADJ_TAI);
    t[6] = old[20];
    ok &= call(&mut t) >= 0;
    ok
}

unsafe fn set_tai(secs: i64) -> bool { let mut t = tx(ADJ_TAI); t[6] = secs; call(&mut t) >= 0 }

/// An absolute sleep and an absolute timer on CLOCK_TAI end at their instant of that clock: with 37 seconds between TAI and
/// UTC, when these seconds change during the wait, and when the wall clock is stepped.
unsafe fn tai_waits() -> bool {
    let _s = Saved::new();
    let mut old = tx(0);
    let mut ok = call(&mut old) >= 0 && set_tai(37);
    let tai = || { let mut ts = core::mem::zeroed::<timespec>(); clock_gettime(CLOCK_TAI, &mut ts); ts_to_ns(&ts) };
    // (waits for, what happens after 150 ms, ends after about): ms.
    let wait = |ahead: i64, change: &dyn Fn() -> bool, end: i64| {
        let t0 = now_ns();
        let at = tai() + ahead * 1_000_000;
        let kids = [posixtime::spawn_rt_waiter(0, CLOCK_TAI, at), posixtime::spawn_rt_waiter(2, CLOCK_TAI, at)];
        sleep_ms(150);
        let mut ok = change();
        for k in kids {
            if k <= 0 { ok = false; continue; }
            let r = posixtime::reap_within(k, 5000);
            let ms = (now_ns() - t0) / 1_000_000;
            if r.is_none() { kill(k, 9); let mut st = 0; waitpid(k, &mut st, 0); }
            if r != Some(0) || ms < end || ms > end + 2000 { print_kv(b"  tai wait ended after ms=\0", ms as u64); ok = false; }
        }
        ok
    };
    ok &= wait(400, &|| true, 400);
    ok &= wait(60_000, &|| set_tai(137), 150);
    ok &= wait(60_000, &|| step_realtime(100_000_000_000), 150);
    ok &= step_realtime(-100_000_000_000);
    // One second less: a second later.
    ok &= wait(400, &|| set_tai(136), 1400);
    ok & set_tai(old[20] as i32 as i64)
}

extern "C" { fn setresuid(r: u32, e: u32, s: u32) -> c_int; fn geteuid() -> u32; }

pub unsafe fn all() -> i32 {
    let mut f = 0;
    if !report(b"adjtimex_reads\0", reads()) { f += 1; }
    if geteuid() != 0 { return f; } // the rest needs root
    if !report(b"adjtimex_refusals\0", refusals()) { f += 1; }
    if !report(b"adjtimex_rates\0", rates()) { f += 1; }
    if !report(b"adjtimex_never_back\0", never_back()) { f += 1; }
    if !report(b"adjtimex_sleeps\0", sleeps()) { f += 1; }
    if !report(b"adjtimex_slews\0", slews()) { f += 1; }
    if !report(b"adjtimex_steps\0", steps()) { f += 1; }
    if !report(b"adjtimex_tai_waits\0", tai_waits()) { f += 1; }
    f
}
