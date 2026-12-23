//! The state of the kernel's clocks: how a reading of the free-running counter
//! becomes nanoseconds.
//!
//! ```text
//! CLOCK_MONOTONIC      ((counter - epoch) * mult) >> shift
//! CLOCK_MONOTONIC_RAW  the same with the epoch and mult of the boot
//! ```
//!
//! A new rate (adjtimex) is a new `(epoch, mult)` that gives the same time at
//! the moment of the change. CLOCK_REALTIME is monotonic plus an offset, so it
//! has the rate too, and every deadline, kept in monotonic nanoseconds, stays
//! right for both. The vDSO page holds the same numbers.
//!
//! Only `core` is used here: `sched/clock-tests` runs this file on the host.

use core::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering};

pub const NS: u64 = 1_000_000_000;

/// Bound of a rate, in ns << 32 per second: a quarter of the time. What
/// adjtimex can ask for together is below it.
pub const RATE_MAX: i64 = (NS as i64 / 4) << 32;

/// `(mult, shift)` turning counter cycles into nanoseconds as
/// `(cycles * mult) >> shift` (128-bit product) for a counter running at
/// `freq_hz`. The shift is the largest (<= 63) for which `mult` stays below
/// 2^63: the room above is for a clock that runs faster (`rated`).
pub fn clock_mult_shift(freq_hz: u64) -> (u64, u32) {
    let f = freq_hz.max(1) as u128;
    let mut s = 63u32;
    loop {
        let m = (((NS as u128) << s) + f - 1) / f;
        if m < (1u128 << 63) { return (m as u64, s); }
        s -= 1;
    }
}

/// Nanoseconds in `d` counts.
#[inline(always)]
pub fn to_ns(d: u64, mult: u64, shift: u32) -> u64 { ((d as u128 * mult as u128) >> shift) as u64 }

/// The first count at which `to_ns` gives at least `ns`.
#[inline]
pub fn to_count(ns: u64, mult: u64, shift: u32) -> u64 {
    ((((ns as u128) << shift) + (mult as u128 - 1)) / mult as u128).min(u64::MAX as u128 / 2) as u64
}

/// `mult` for a clock that gains `rate` (ns << 32 per second; loses, below 0).
pub fn rated(mult: u64, rate: i64) -> u64 {
    let rate = rate.clamp(-RATE_MAX, RATE_MAX) as i128;
    (mult as i128 + mult as i128 * rate / ((NS as i128) << 32)) as u64
}

/// One cache line, read on every clock call.
///
/// `seq` is odd while a writer changes the numbers, and readers wait for it as
/// Linux's do, however long it takes: only so does no reading of the old rate
/// come after one of the new. The writer has interrupts masked, so it is neither
/// interrupted nor preempted; if a host stops its virtual CPU, the readers wait
/// until it runs again. One reader cannot wait: an NMI or a fault on the
/// writer's own CPU. It takes the numbers from before the change, and so does
/// everybody once the other CPUs are being stopped for good (`others_stop`).
#[repr(C, align(64))]
pub struct Clock {
    seq: AtomicU32,
    shift: AtomicU32,
    epoch: AtomicU64,
    /// 0: the clock does not run yet.
    mult: AtomicU64,
    old_epoch: AtomicU64,
    old_mult: AtomicU64,
    raw_epoch: AtomicU64,
    raw_mult: AtomicU64,
    /// The CPU of the last writer.
    writer: AtomicU32,
    here: fn() -> u32,
    stopping: AtomicBool,
}

/// What the vDSO page needs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Params { pub epoch: u64, pub mult: u64, pub shift: u32, pub raw_epoch: u64, pub raw_mult: u64 }

/// The kernel's clock.
pub static CLOCK: Clock = Clock::new(super::clock_cpu);

impl Clock {
    /// `here` names the CPU it is called on.
    pub const fn new(here: fn() -> u32) -> Self {
        Clock {
            seq: AtomicU32::new(0), shift: AtomicU32::new(0), epoch: AtomicU64::new(0), mult: AtomicU64::new(0),
            old_epoch: AtomicU64::new(0), old_mult: AtomicU64::new(0), raw_epoch: AtomicU64::new(0), raw_mult: AtomicU64::new(0),
            writer: AtomicU32::new(0), here, stopping: AtomicBool::new(false),
        }
    }

    /// `f(epoch, mult, shift)` on numbers that belong together.
    #[inline(always)]
    fn with<R>(&self, f: impl Fn(u64, u64, u32) -> R) -> Option<R> {
        loop {
            let q = self.seq.load(Ordering::Acquire);
            let (e, m) = if q & 1 == 0 {
                (self.epoch.load(Ordering::Relaxed), self.mult.load(Ordering::Relaxed))
            } else if self.writer.load(Ordering::Relaxed) != (self.here)() && !self.stopping.load(Ordering::Relaxed) {
                core::hint::spin_loop();
                continue;
            } else {
                // Inside the writer: it goes on only after this reading.
                (self.old_epoch.load(Ordering::Relaxed), self.old_mult.load(Ordering::Relaxed))
            };
            let r = if m == 0 { None } else { Some(f(e, m, self.shift.load(Ordering::Relaxed))) };
            fence(Ordering::Acquire);
            if self.seq.load(Ordering::Relaxed) == q { return r; }
        }
    }

    /// The other CPUs are about to be stopped wherever they are (power off, a
    /// panic), also inside `change`: from here on nobody waits for a writer.
    pub fn others_stop(&self) { self.stopping.store(true, Ordering::SeqCst); }

    /// Monotonic nanoseconds now, `None` before `start`.
    #[inline(always)]
    pub fn now(&self, count: impl Fn() -> u64) -> Option<u64> {
        self.with(|e, m, s| to_ns(count().wrapping_sub(e), m, s))
    }

    /// Nanoseconds at the rate of the counter alone.
    pub fn raw_now(&self, count: impl Fn() -> u64) -> Option<u64> {
        self.with(|_, _, s| to_ns(count().wrapping_sub(self.raw_epoch.load(Ordering::Relaxed)), self.raw_mult.load(Ordering::Relaxed), s))
    }

    /// The first counter value at which the clock, at the rate it has now,
    /// shows at least `ns`.
    #[inline]
    pub fn count_at(&self, ns: u64) -> Option<u64> { self.with(|e, m, s| e.wrapping_add(to_count(ns, m, s))) }

    pub fn params(&self) -> Option<Params> {
        self.with(|epoch, mult, shift| Params {
            epoch, mult, shift, raw_epoch: self.raw_epoch.load(Ordering::Relaxed), raw_mult: self.raw_mult.load(Ordering::Relaxed),
        })
    }

    /// Change the numbers: `new` gets the current ones once no reader can start
    /// with them any more. One writer at a time, with interrupts masked.
    fn change(&self, new: impl FnOnce(u64, u64, u32) -> (u64, u64)) {
        let q = self.seq.load(Ordering::Relaxed);
        let (e, m, s) = (self.epoch.load(Ordering::Relaxed), self.mult.load(Ordering::Relaxed), self.shift.load(Ordering::Relaxed));
        // A reader still on the old numbers of the last change sees that `seq` went on.
        fence(Ordering::Release);
        self.old_epoch.store(e, Ordering::Relaxed);
        self.old_mult.store(m, Ordering::Relaxed);
        self.writer.store((self.here)(), Ordering::Relaxed);
        self.seq.store(q.wrapping_add(1), Ordering::Release);
        fence(Ordering::SeqCst);
        let (e, m) = new(e, m, s);
        self.epoch.store(e, Ordering::Relaxed);
        self.mult.store(m, Ordering::Relaxed);
        self.seq.store(q.wrapping_add(2), Ordering::Release);
    }

    /// The clock runs from 0 at counter value `count`, at `freq_hz`. Once.
    pub fn start(&self, count: u64, freq_hz: u64) {
        let (m, s) = clock_mult_shift(freq_hz);
        self.shift.store(s, Ordering::Relaxed);
        self.raw_epoch.store(count, Ordering::Relaxed);
        self.raw_mult.store(m, Ordering::Relaxed);
        self.change(|_, _, _| (count, m));
    }

    /// The clock gains `rate` (ns << 32 per second) against the counter from
    /// now on. Nothing jumps: the time at the change is the same, at most one
    /// count ahead. For the writer, see `change`.
    pub fn set_rate(&self, count: impl Fn() -> u64, rate: i64) {
        if self.mult.load(Ordering::Relaxed) == 0 { return; }
        let new = rated(self.raw_mult.load(Ordering::Relaxed), rate);
        self.change(|e, m, s| {
            let c = count();
            (c.wrapping_sub(to_count(to_ns(c.wrapping_sub(e), m, s), new, s)), new)
        });
    }

    /// The counter started again (resume from S3): the clocks go on from
    /// `mono_ns` and `raw_ns` at `count`. One CPU runs.
    pub fn rebase(&self, count: u64, mono_ns: u64, raw_ns: u64) {
        let s = self.shift.load(Ordering::Relaxed);
        self.raw_epoch.store(count.wrapping_sub(to_count(raw_ns, self.raw_mult.load(Ordering::Relaxed), s)), Ordering::Relaxed);
        self.change(|_, m, s| (count.wrapping_sub(to_count(mono_ns, m, s)), m));
    }
}
