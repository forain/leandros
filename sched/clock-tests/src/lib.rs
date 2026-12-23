//! Host tests: `clock.rs` and `ntp.rs` included verbatim.
#[path = "../../src/clock.rs"]
pub mod clock;
#[cfg(not(test))]
fn clock_cpu() -> u32 { 0 }
#[cfg(test)]
use tests::cpu as clock_cpu;
#[path = "../../src/ntp.rs"]
pub mod ntp;

#[cfg(test)]
mod steer;

#[cfg(test)]
mod tests {
    use super::clock::*;
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};

    /// Counters from a Raspberry Pi 5 to a fast TSC.
    const FREQS: [u64; 6] = [19_200_000, 54_000_000, 1_000_000_000, 2_599_998_000, 3_417_600_000, 5_800_000_000];
    const PPM: i64 = 1000 << 32;

    /// Each thread is a CPU.
    pub fn cpu() -> u32 {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
        thread_local!(static ME: u32 = NEXT.fetch_add(1, SeqCst));
        ME.with(|m| *m)
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; self.0 }
        fn below(&mut self, n: u64) -> u64 { self.next() % n }
    }

    #[test]
    fn scale_is_exact_and_has_room() {
        for f in FREQS {
            let (m, s) = clock_mult_shift(f);
            assert!(m < 1 << 63 && s <= 63 && (s == 63 || m >= 1 << 62), "{f}: {m:#x} {s}");
            // A day is right to a microsecond, and the fastest clock still fits.
            let day = to_ns(f * 86400, m, s);
            assert!(day.abs_diff(86400 * NS) < 1000, "{f}: {day}");
            assert!(rated(m, RATE_MAX) > m && rated(m, -RATE_MAX) < m && rated(m, 0) == m);
        }
    }

    #[test]
    fn a_deadline_is_never_early() {
        let mut r = Rng(1);
        for f in FREQS {
            let (m, s) = clock_mult_shift(f);
            for _ in 0..200_000 {
                let ns = r.next() >> (r.below(50) + 4);
                let m = rated(m, (r.below(200_000) as i64 - 100_000) * PPM);
                let c = to_count(ns, m, s);
                assert!(to_ns(c, m, s) >= ns && (c == 0 || to_ns(c - 1, m, s) < ns), "{f}: {ns}");
            }
            assert_eq!(to_count(u64::MAX, m, s) as u128, ((u64::MAX as u128) << s).div_ceil(m as u128).min(u64::MAX as u128 / 2));
        }
    }

    /// Reads and rate changes in one thread: never back, at most one count ahead.
    #[test]
    fn a_change_does_not_jump() {
        let mut r = Rng(7);
        for f in FREQS {
            let c = Clock::new(cpu);
            let at = Cell::new(r.next());
            assert_eq!((c.now(|| at.get()), c.raw_now(|| at.get()), c.params(), c.count_at(5)), (None, None, None, None));
            c.set_rate(|| at.get(), 5 * PPM); // before the start: nothing
            c.start(at.get(), f);
            assert_eq!((c.now(|| at.get()), c.raw_now(|| at.get())), (Some(0), Some(0)));
            let (mut last, mut last_raw) = (0, 0);
            for i in 0..1_500_000u64 {
                at.set(at.get().wrapping_add(r.below(f / 1000)));
                let (n, w) = (c.now(|| at.get()).unwrap(), c.raw_now(|| at.get()).unwrap());
                assert!(n >= last && w >= last_raw, "{f} step {i}: {last} then {n}");
                (last, last_raw) = (n, w);
                if i % 8 == 0 {
                    c.set_rate(|| at.get(), (r.below(200_001) as i64 - 100_000) * PPM);
                    let n = c.now(|| at.get()).unwrap();
                    // One count, of a clock that may be 10 % fast.
                    assert!(n >= last && n - last <= NS * 11 / 10 / f + 2, "{f} change {i}: {last} then {n}");
                    last = n;
                    assert_eq!(c.raw_now(|| at.get()), Some(last_raw));
                }
            }
        }
    }

    #[test]
    fn the_rate_is_the_one_asked_for() {
        for f in FREQS {
            for ppm in [-100_000i64, -500, -1, 0, 1, 500, 100_000] {
                let (c, at) = (Clock::new(cpu), Cell::new(12345u64));
                c.start(at.get(), f);
                at.set(at.get() + 77 * f);
                c.set_rate(|| at.get(), ppm * PPM);
                let n0 = c.now(|| at.get()).unwrap();
                at.set(at.get() + 1000 * f);
                let gain = (c.now(|| at.get()).unwrap() - n0) as i64 - 1000 * NS as i64;
                assert!((gain - ppm * 1_000_000).abs() < 100, "{f} {ppm} ppm: {gain}");
                assert!(c.raw_now(|| at.get()).unwrap().abs_diff(1077 * NS) < 100);
            }
        }
    }

    #[test]
    fn deadlines_and_a_new_counter() {
        let (c, at) = (Clock::new(cpu), Cell::new(9u64));
        c.start(at.get(), 2_599_998_000);
        at.set(3_000_000_000_000);
        c.set_rate(|| at.get(), -400 * PPM);
        let n = c.now(|| at.get()).unwrap();
        let d = c.count_at(n + 1_000_000).unwrap();
        assert!(c.now(|| d).unwrap() >= n + 1_000_000 && c.now(|| d - 1).unwrap() < n + 1_000_000);
        let w = c.raw_now(|| at.get()).unwrap();
        at.set(500); // the counter is near 0 after S3, long before the epochs
        c.rebase(at.get(), n, w);
        let (n2, w2) = (c.now(|| at.get()).unwrap(), c.raw_now(|| at.get()).unwrap());
        assert!(n2 - n <= 1 && w2 - w <= 1, "{n} {n2}, {w} {w2}");
        at.set(500 + 2_599_998_000);
        assert!((c.now(|| at.get()).unwrap() - n2).abs_diff(NS - 400_000) < 10);
    }

    /// Readers on other CPUs while the rate changes: what one has seen, no other
    /// one is behind. The counter is one number, so that its order is certain.
    #[test]
    fn readers_and_a_writer() {
        let (c, count, seen, stop) = (Clock::new(cpu), AtomicU64::new(1000), AtomicU64::new(0), AtomicBool::new(false));
        c.start(1000, 1_000_000_000);
        let tick = || count.fetch_add(3, SeqCst);
        std::thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| while !stop.load(SeqCst) {
                    let before = seen.load(SeqCst);
                    let n = c.now(tick).unwrap();
                    assert!(n >= before, "{before} then {n}");
                    seen.fetch_max(n, SeqCst);
                });
            }
            let mut r = Rng(3);
            for i in 0..200_000 {
                // Now and then the writer stops after it has read the counter,
                // as on a virtual CPU that the host takes away.
                let stopping = || {
                    let n = tick();
                    if i % 1000 == 0 { std::thread::sleep(std::time::Duration::from_micros(300)); }
                    n
                };
                c.set_rate(stopping, (r.below(200_001) as i64 - 100_000) * PPM);
                for _ in 0..r.below(60) { std::hint::spin_loop(); }
            }
            stop.store(true, SeqCst);
        });
    }

    /// A writer that stops after it has read the counter: a reader at a much
    /// later count waits for it, else it would answer with the old, faster rate
    /// and the next reading would be behind.
    #[test]
    fn a_stopped_writer_is_waited_for() {
        use std::{thread::sleep, time::Duration};
        let c = Clock::new(cpu);
        c.start(0, 1_000_000_000);
        let (read, started) = (AtomicU64::new(0), AtomicBool::new(false));
        std::thread::scope(|s| {
            let writer = || {
                s.spawn(|| {
                    started.store(true, SeqCst);
                    read.store(c.now(|| 2_000_000_000).unwrap(), SeqCst);
                });
                while !started.load(SeqCst) { sleep(Duration::from_millis(1)); }
                sleep(Duration::from_millis(100));
                assert_eq!(read.load(SeqCst), 0, "the reader did not wait");
                1_000_000_000
            };
            c.set_rate(writer, -100_000 * PPM);
        });
        let n = read.load(SeqCst);
        assert!(n.abs_diff(1_900_000_000) <= 2, "{n}");
        assert!(c.now(|| 2_000_000_001).unwrap() >= n);
    }

    /// A reader that interrupts the writer gets an answer.
    #[test]
    fn a_reader_inside_the_writer() {
        let c = Clock::new(cpu);
        c.start(0, 1_000_000_000);
        let inner = Cell::new(None);
        c.set_rate(|| { inner.set(c.now(|| 5_000)); 5_000 }, 100 * PPM);
        assert_eq!(inner.get(), Some(5_000));
        assert_eq!(c.now(|| 5_000), Some(5_000));
        // The writer is stopped for good: another CPU does not wait for it.
        let other = |c: &Clock| std::thread::scope(|s| s.spawn(|| c.now(|| 6_000)).join().unwrap());
        c.set_rate(|| { c.others_stop(); inner.set(other(&c)); 6_000 }, 0);
        assert_eq!(inner.get(), Some(6_000));
    }
}
