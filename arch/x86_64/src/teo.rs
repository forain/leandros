//! Timer events oriented idle governor (Linux drivers/cpuidle/governors/teo.c).
//!
//! The next timer event bounds how long a CPU can sleep; most other wake-ups
//! come earlier. Every state owns a bin: the idle times from its target
//! residency up to the next state's. After a sleep the bin gets a "hit" when
//! the measured time fell into the bin the timer had promised, else the bin of
//! the measured time gets an "intercept". When the states shallower than the
//! timer's choice collected most of the recent weight as intercepts, the
//! governor takes the deepest of them that still covers half of it.
//!
//! Pure and allocation-free, one instance per CPU, called with IRQs masked.
//! Host tests: `rustc --test arch/x86_64/src/teo.rs`.
#![cfg_attr(test, allow(dead_code))]

const PULSE: u32 = 1024;
const DECAY_SHIFT: u32 = 3;

#[derive(Clone, Copy)]
pub struct Limits { pub target_ns: u64, pub exit_ns: u64 }

#[derive(Clone, Copy)]
struct Bin { hits: u32, intercepts: u32 }

pub struct Teo<const N: usize> {
    bins: [Bin; N],
    total: u32,
    sleep_ns: u64,
}

impl<const N: usize> Teo<N> {
    pub const fn new() -> Self { Teo { bins: [Bin { hits: 0, intercepts: 0 }; N], total: 0, sleep_ns: 0 } }

    /// The state for a sleep that a timer ends in `sleep_ns`. `usable` has one
    /// bit per state; state 1 must be usable and is the shallowest answer
    /// (state 0 spins, which no prediction is worth).
    pub fn select(&mut self, st: &[Limits; N], usable: u32, max_exit_ns: u64, sleep_ns: u64) -> usize {
        self.sleep_ns = sleep_ns;
        let ok = |i: usize| i > 0 && usable & (1 << i) != 0 && st[i].exit_ns <= max_exit_ns;
        let (mut idx, mut hits, mut icpt) = (1, 0u32, 0u32);
        let (mut below_hits, mut below_icpt) = (0u32, 0u32);
        for i in 1..N {
            below_hits += self.bins[i - 1].hits;
            below_icpt += self.bins[i - 1].intercepts;
            if st[i].target_ns > sleep_ns { break; }
            if ok(i) { idx = i; hits = below_hits; icpt = below_icpt; }
        }
        if 2 * icpt > self.total.saturating_sub(hits) {
            let mut sum = 0u32;
            for i in (0..idx).rev() {
                sum += self.bins[i].intercepts;
                if 2 * sum > icpt { return (1..=i).rev().find(|&j| ok(j)).unwrap_or(1); }
            }
        }
        idx
    }

    /// The sleep chosen last, in state `entered`, took `slept_ns` with the exit.
    pub fn reflect(&mut self, st: &[Limits; N], entered: usize, slept_ns: u64) {
        let measured = if slept_ns >= self.sleep_ns {
            u64::MAX // the timer ended it
        } else {
            // The exit is part of what was measured, on average half of the worst case.
            let lat = st[entered].exit_ns;
            if slept_ns >= lat { slept_ns - lat / 2 } else { slept_ns / 2 }
        };
        let (mut by_timer, mut by_time) = (0, 0);
        self.total = 0;
        for (i, b) in self.bins.iter_mut().enumerate() {
            b.hits -= b.hits >> DECAY_SHIFT;
            b.intercepts -= b.intercepts >> DECAY_SHIFT;
            self.total += b.hits + b.intercepts;
            if st[i].target_ns <= self.sleep_ns {
                by_timer = i;
                if st[i].target_ns <= measured { by_time = i; }
            }
        }
        if by_time == by_timer { self.bins[by_timer].hits += PULSE; } else { self.bins[by_time].intercepts += PULSE; }
        self.total += PULSE;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const US: u64 = 1000;
    const fn l(e: u64, t: u64) -> Limits { Limits { exit_ns: e * US, target_ns: t * US } }
    const ST: [Limits; 5] = [l(0, 0), l(2, 2), l(10, 20), l(85, 200), l(890, 5000)];
    const ALL: u32 = 0b11111;

    fn run(g: &mut Teo<5>, n: usize, sleep: u64, woke: u64) -> usize {
        let mut last = 0;
        for _ in 0..n { last = g.select(&ST, ALL, u64::MAX, sleep); g.reflect(&ST, last, woke); }
        last
    }

    #[test]
    fn without_history_the_timer_decides() {
        for (us, want) in [(0, 1), (1, 1), (2, 1), (19, 1), (20, 2), (199, 2), (200, 3), (4999, 3), (5000, 4), (100_000, 4)] {
            assert_eq!(Teo::<5>::new().select(&ST, ALL, u64::MAX, us * US), want, "{us} us");
        }
    }

    #[test]
    fn timer_wakeups_keep_the_deep_state() {
        assert_eq!(run(&mut Teo::new(), 200, 10_000 * US, 10_100 * US), 4);
    }

    #[test]
    fn early_wakeups_move_to_the_state_that_fits_and_back() {
        let mut g = Teo::new();
        // the timer says 10 ms, an interrupt comes after 300 us each time
        assert_eq!(run(&mut g, 50, 10_000 * US, 300 * US), 3);
        // and after 30 us
        assert_eq!(run(&mut g, 50, 10_000 * US, 30 * US), 2);
        // the interrupts stop: deep again within a few sleeps
        assert_eq!(run(&mut g, 20, 10_000 * US, 10_100 * US), 4);
    }

    #[test]
    fn a_few_early_wakeups_change_nothing() {
        let mut g = Teo::new();
        run(&mut g, 50, 10_000 * US, 10_100 * US);
        assert_eq!(run(&mut g, 2, 10_000 * US, 300 * US), 4);
    }

    #[test]
    fn never_the_polling_state_and_never_one_that_is_off() {
        let mut g = Teo::new();
        assert_eq!(run(&mut g, 50, 10_000 * US, 1 * US), 1);
        let mut g = Teo::<5>::new();
        for _ in 0..50 { let s = g.select(&ST, 0b10111, u64::MAX, 10_000 * US); assert_ne!(s, 3); g.reflect(&ST, s, 300 * US); }
        assert_eq!(g.select(&ST, 0b10111, u64::MAX, 10_000 * US), 2);
        assert_eq!(Teo::<5>::new().select(&ST, 0b00011, u64::MAX, 10_000 * US), 1);
    }

    #[test]
    fn the_latency_limit_holds() {
        assert_eq!(Teo::<5>::new().select(&ST, ALL, 100 * US, 10_000 * US), 3);
        assert_eq!(Teo::<5>::new().select(&ST, ALL, 9 * US, 10_000 * US), 1);
    }

    #[test]
    fn the_sums_stay_bounded() {
        let mut g = Teo::new();
        for i in 0..100_000u64 { run(&mut g, 1, (i % 9000) * US, (i * 7 % 9000) * US); }
        assert!(g.total <= PULSE << DECAY_SHIFT << 1);
    }
}
