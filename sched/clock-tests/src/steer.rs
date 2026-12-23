//! `ntp.rs` on a clock that the test runs: the counter, the rate, the timer.

use super::clock::{Clock, NS};
use super::ntp::*;
use std::cell::Cell;

const HZ: u64 = 1_000_000_000;
/// 2026-01-01 00:00:00 UTC, in seconds.
const NEWYEAR: u64 = 1_767_225_600;

struct Sim {
    clock: Clock,
    at: Cell<u64>,
    ntp: Ntp,
    off: i64,
    /// How late the timer is, in turn.
    late: u64,
    wakes: u64,
    leaps: Vec<(u64, i32)>,
}

fn tx(modes: u32) -> Timex { let mut t = [0; WORDS]; t[0] = modes as i64; t }

impl Sim {
    fn new(real_s: u64) -> Sim {
        let s = Sim { clock: Clock::new(super::clock_cpu), at: Cell::new(77), ntp: Ntp::new(), off: (real_s * NS) as i64, late: 0, wakes: 0, leaps: vec![] };
        s.clock.start(77, HZ);
        s
    }
    fn now(&self) -> Now {
        let mono = self.clock.now(|| self.at.get()).unwrap();
        Now { mono, raw: self.clock.raw_now(|| self.at.get()).unwrap(), real: (mono as i64 + self.off) as u64 }
    }
    fn advance(&mut self) {
        let now = self.now();
        let l = self.ntp.advance(now);
        if l != 0 { self.leaps.push((now.real, l)); self.off += l as i64 * NS as i64; }
    }
    fn apply(&mut self) { self.clock.set_rate(|| self.at.get(), self.ntp.rate()); }
    /// The call; the state of the clock.
    fn call(&mut self, t: &mut Timex) -> i32 {
        Ntp::check(t, true).unwrap();
        self.advance();
        if let Some(by) = Ntp::step(t) { self.off += by; self.ntp.clear(); }
        let r = self.ntp.adjtimex(t, self.now());
        self.ntp.set_time(t, self.now().real);
        self.apply();
        r
    }
    /// `s` seconds of the counter, with the timer.
    fn run(&mut self, s: f64) {
        let end = self.at.get() + (s * HZ as f64) as u64;
        loop {
            let at = match self.ntp.wake(self.now()) {
                Some(w) => self.clock.count_at(w).unwrap().max(self.at.get() + 1) + self.late * (1 + self.wakes % 3),
                None => u64::MAX,
            };
            if at > end { self.at.set(end); return; }
            self.at.set(at);
            self.wakes += 1;
            self.advance();
            self.apply();
        }
    }
    /// What the clock gained against the counter, ns.
    fn gained(&self) -> i64 { let n = self.now(); n.mono as i64 - n.raw as i64 }
}

fn near(a: i64, b: i64, tol: i64, what: &str) { assert!((a - b).abs() <= tol, "{what}: {a}, not {b}"); }

#[test]
fn first_answer() {
    let mut s = Sim::new(NEWYEAR);
    let mut t = tx(0);
    t[25] = 0x1234; // not ours
    assert_eq!(s.call(&mut t), TIME_ERROR);
    assert_eq!((t[1], t[2], t[3], t[4], t[5], t[6]), (0, 0, 16_000_000, 16_000_000, STA_UNSYNC as i64, 2));
    assert_eq!((t[7], t[8], t[9], t[10], t[11], t[20], t[25]), (1, 32_768_000, NEWYEAR as i64, 0, 10_000, 0, 0x1234));
    assert_eq!((s.ntp.rate(), s.ntp.wake(s.now())), (0, None));
}

#[test]
fn what_is_refused() {
    let set = |m: u32, w: usize, v: i64| { let mut t = tx(m); t[w] = v; t };
    for (t, cap, want) in [
        (tx(0), false, Ok(())),
        (tx(0xa001), false, Ok(())), // adjtime reads
        (tx(0x8001), false, Err(-1)),
        (tx(0x8000), true, Err(-22)),
        (tx(0x8001), true, Ok(())),
        (tx(ADJ_OFFSET), false, Err(-1)),
        (tx(ADJ_MAXERROR), false, Err(-1)),
        (set(ADJ_TICK, 11, 8_999), true, Err(-22)),
        (set(ADJ_TICK, 11, 11_001), true, Err(-22)),
        (set(ADJ_TICK, 11, 11_000), true, Ok(())),
        (set(ADJ_TICK, 11, 0), false, Err(-1)),
        (set(ADJ_FREQUENCY, 2, i64::MIN), true, Err(-22)),
        (set(ADJ_FREQUENCY, 2, i64::MAX), true, Err(-22)),
        (set(ADJ_SETOFFSET, 10, 999_999), true, Ok(())),
        (set(ADJ_SETOFFSET, 10, 1_000_000), true, Err(-22)),
        (set(ADJ_SETOFFSET | ADJ_NANO, 10, 1_000_000), true, Ok(())),
        (set(ADJ_SETOFFSET, 10, -1), true, Err(-22)),
        (tx(ADJ_SETOFFSET), false, Err(-1)),
    ] {
        assert_eq!(Ntp::check(&t, cap), want, "{:#x} {:?} {cap}", t[0], t);
    }
}

#[test]
fn frequency_and_tick() {
    let mut s = Sim::new(NEWYEAR);
    let mut t = tx(ADJ_FREQUENCY);
    t[2] = 100 << 16;
    s.call(&mut t);
    assert_eq!(t[2], 100 << 16);
    s.run(1000.0);
    near(s.gained(), 100_000_000, 100, "100 ppm for 1000 s");
    t = tx(ADJ_FREQUENCY);
    t[2] = -9_000 << 16; // more than there is
    s.call(&mut t);
    assert_eq!(t[2], -500 << 16);
    t = tx(ADJ_FREQUENCY | ADJ_TICK);
    t[11] = 10_100;
    s.call(&mut t);
    let g = s.gained();
    s.run(100.0);
    near(s.gained() - g, 1_000_000_000, 100, "a tick of 10100 us for 100 s");
    assert_eq!(s.wakes, 0, "a rate needs no timer");
}

#[test]
fn adjtime_is_500_us_a_second() {
    for late in [0, 400_000, 90_000_000] {
        for us in [1_000i64, -1_000, 1, 2_300, -700] {
            let mut s = Sim::new(NEWYEAR);
            s.late = late;
            let mut t = tx(0x8001);
            t[1] = us;
            s.call(&mut t);
            assert_eq!(t[1], 0, "what was left before");
            t = tx(0xa001);
            s.call(&mut t);
            assert_eq!(t[1], us - us.clamp(-500, 500));
            s.run(1.0);
            if late == 0 { near(s.gained(), us.clamp(-500, 500) * 1000, 2, "the first second"); }
            s.run(30.0);
            near(s.gained(), us * 1000, 3, "all of it");
            t = tx(0xa001);
            s.call(&mut t);
            assert_eq!((t[1], s.ntp.rate(), s.ntp.wake(s.now())), (0, 0, None), "{us} us, {late} ns late");
            assert!(s.wakes < 30);
        }
    }
}

#[test]
fn an_offset_is_worked_off() {
    for (c, late) in [(0, 0), (2, 0), (0, 50_000_000)] {
        for ns in [3_000_000i64, -3_000_000, 400_000_000] {
            let mut s = Sim::new(NEWYEAR);
            s.late = late;
            let mut t = tx(ADJ_STATUS | ADJ_NANO | ADJ_TIMECONST | ADJ_OFFSET);
            t[5] = (STA_PLL | STA_FREQHOLD) as i64;
            t[6] = c;
            t[1] = ns;
            assert_eq!(s.call(&mut t), TIME_OK);
            assert_eq!(t[5], (STA_PLL | STA_FREQHOLD | STA_NANO) as i64);
            s.run(1.0);
            // A second of the clock that is steered, so not quite one of the counter.
            let part = ns >> (2 + c);
            if late == 0 { near(s.gained(), part, part * part / NS as i64 + 2, "the first second"); }
            s.run(1000.0);
            // Each change of the rate may add up to one count, here 1 ns.
            near(s.gained(), ns, 5 + s.wakes as i64, "all of it");
            assert_eq!((s.ntp.rate(), s.ntp.wake(s.now())), (0, None));
        }
    }
}

/// A daemon that tells the offset it measures: the clock ends up right, and so
/// does the frequency.
#[test]
fn the_pll_finds_the_frequency() {
    for (poll, c) in [(16.0, 0i64), (64.0, 2)] {
        let mut s = Sim::new(NEWYEAR);
        // The true time runs 37 ppm faster than the counter.
        let truth = |s: &Sim| { let r = s.now().raw as i128; (r + r * 37 / 1_000_000 + 2_000_000) as i64 };
        let mut last = 0;
        for _ in 0..2000 {
            let mut t = tx(ADJ_STATUS | ADJ_NANO | ADJ_TIMECONST | ADJ_OFFSET);
            t[5] = STA_PLL as i64;
            t[6] = c;
            t[1] = truth(&s) - s.now().mono as i64;
            last = t[1];
            s.call(&mut t);
            s.run(poll);
        }
        let mut t = tx(0);
        s.call(&mut t);
        near(last, 0, 2_000, "offset, ns");
        near(t[2], 37 << 16, 1 << 14, "frequency, 2^-16 ppm");
    }
}

#[test]
fn microseconds_and_bounds() {
    let mut s = Sim::new(NEWYEAR);
    let mut t = tx(ADJ_OFFSET);
    t[1] = 1000;
    s.call(&mut t);
    assert_eq!((t[1], s.ntp.wake(s.now())), (0, None), "no PLL, no offset");
    t = tx(ADJ_STATUS | ADJ_OFFSET | ADJ_TIMECONST);
    t[5] = STA_PLL as i64;
    t[6] = 3;
    t[1] = i64::MAX;
    s.call(&mut t);
    assert_eq!(t[6], 7, "4 more without STA_NANO");
    assert_eq!(t[1], 500_000, "half a second at most");
    t = tx(ADJ_STATUS);
    s.call(&mut t);
    assert_eq!(t[5], 0);
    t = tx(ADJ_MAXERROR | ADJ_ESTERROR | ADJ_TAI);
    t[3] = 1 << 40;
    t[4] = 17;
    t[6] = 37;
    s.call(&mut t);
    assert_eq!((t[3], t[4], t[20]), (16_000_000, 17, 37));
}

/// Without news from the daemon the clock counts as wrong in the end.
#[test]
fn the_error_grows() {
    let mut s = Sim::new(NEWYEAR);
    let mut t = tx(ADJ_MAXERROR | ADJ_STATUS);
    t[3] = 1000;
    assert_eq!(s.call(&mut t), TIME_OK);
    s.run(100.0);
    t = tx(0);
    assert_eq!(s.call(&mut t), TIME_OK);
    near(t[3], 51_000, 500, "maxerror");
    s.run(40_000.0);
    t = tx(0);
    assert_eq!(s.call(&mut t), TIME_ERROR);
    assert_eq!((t[3], t[5]), (16_000_000, STA_UNSYNC as i64));
}

#[test]
fn a_step_ends_the_slewing() {
    let mut s = Sim::new(NEWYEAR);
    let mut t = tx(0x8001);
    t[1] = 100_000;
    s.call(&mut t);
    s.run(3.5);
    t = tx(ADJ_SETOFFSET);
    (t[9], t[10]) = (-1, 250_000);
    let before = s.now().real as i64;
    assert_eq!(s.call(&mut t), TIME_ERROR);
    assert_eq!(s.now().real as i64 - before, -750_000_000);
    assert_eq!((s.ntp.rate(), s.ntp.wake(s.now())), (0, None));
}

#[test]
fn leap_seconds() {
    for (flag, state, by) in [(STA_INS, TIME_INS, -1i32), (STA_DEL, TIME_DEL, 1)] {
        let mut s = Sim::new(NEWYEAR - 7_250); // two hours before midnight
        let mut t = tx(ADJ_STATUS | ADJ_TAI | ADJ_MAXERROR);
        t[5] = flag as i64;
        t[6] = 37;
        assert_eq!(s.call(&mut t), TIME_OK);
        s.run(5.0);
        assert_eq!(s.call(&mut tx(0)), state);
        assert!(s.leaps.is_empty());
        s.run(7_245.5);
        // The last second twice, or not at all.
        assert_eq!(s.leaps, [((NEWYEAR - (by == 1) as u64) * NS, by)]);
        let mut t = tx(0);
        let r = s.call(&mut t);
        assert_eq!((r, t[20]), (if by < 0 { TIME_OOP } else { TIME_WAIT }, 37 - by as i64));
        near(s.now().real as i64, ((NEWYEAR as i64 + by as i64) * NS as i64) + 500_000_000, 1000, "the time");
        s.run(2.0);
        assert_eq!(s.call(&mut tx(0)), TIME_WAIT);
        let w = s.wakes;
        s.run(90_000.0); // not again the next day
        assert_eq!((s.leaps.len(), s.wakes), (1, w));
        t = tx(ADJ_STATUS | ADJ_MAXERROR);
        s.call(&mut t);
        assert_eq!(s.call(&mut tx(0)), TIME_OK);
    }
    // Called off, and a step in between.
    let mut s = Sim::new(NEWYEAR - 100);
    let mut t = tx(ADJ_STATUS);
    t[5] = STA_INS as i64;
    s.call(&mut t);
    s.run(10.0);
    s.call(&mut tx(ADJ_STATUS));
    s.run(200.0);
    assert!(s.leaps.is_empty());
    assert_eq!(s.ntp.wake(s.now()), None);
}

/// The longest rate that can be asked for is one the clock can have.
#[test]
fn the_largest_rate_fits() {
    let mut s = Sim::new(NEWYEAR);
    let mut t = tx(ADJ_STATUS | ADJ_NANO | ADJ_TIMECONST | ADJ_OFFSET | ADJ_FREQUENCY | ADJ_TICK);
    t[5] = STA_PLL as i64;
    t[1] = 500_000_000;
    t[2] = 500 << 16;
    t[11] = 11_000;
    s.call(&mut t);
    t = tx(0x8001);
    t[1] = 1 << 50;
    s.late = 900_000_000;
    for _ in 0..50 {
        s.call(&mut t.clone());
        assert!(s.ntp.rate().abs() <= super::clock::RATE_MAX);
        s.run(1.7);
    }
}
