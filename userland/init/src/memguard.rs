//! When init's memory guard acts (pure, host-testable: `cd userland/init/rootspec-tests && cargo test`). Reading the figures,
//! choosing the process and ending it is in main.rs (`mem_guard`).

/// The floor of MemAvailable: the larger of a fixed minimum and a fraction of RAM.
const MIN_KIB: u64 = 96 * 1024;
const DIVISOR: u64 = 10;
/// Sampling period while memory is plentiful and not falling fast.
const PERIOD_MS: u64 = 2000;
/// Sampling period once MemAvailable is near/below the floor or falling fast enough to reach it within `HORIZON_MS`: the
/// supervisor loop's own tick, so it costs no extra wakeups.
const FAST_MS: u64 = 250;
const HORIZON_MS: u64 = 2 * PERIOD_MS + 1000;
/// How long MemAvailable must stay below the floor before a kill, unless it is falling so fast that it would be gone within
/// `URGENT_MS`.
const PERSIST_MS: u64 = 1000;
const URGENT_MS: u64 = 2000;
/// After a kill, by the guard or by the kernel, the victim gets this long to return its memory before the guard judges again.
const GRACE_MS: u64 = 2000;

/// State of the guard between supervisor iterations.
pub struct MemGuard {
    /// Time (monotonic ms) and MemAvailable (KiB) of the previous sample.
    last_ms: u64,
    last_avail: u64,
    /// When MemAvailable first went below the floor (0: it is not).
    below_since: u64,
    /// Sample every `FAST_MS` instead of `PERIOD_MS`.
    fast: bool,
    /// No action before this time (a victim is still being torn down).
    grace_until: u64,
    /// Processes the kernel had ended for memory when that was last read.
    kernel_kills: u64,
    /// Single processes killed in the current low-memory episode (reset once MemAvailable is back above the floor).
    pub victims: u32,
}

/// Something has to go: the floor (KiB) and how fast MemAvailable fell since the last sample (KiB/s, 0 if it rose).
#[derive(Debug, PartialEq)]
pub struct Low { pub floor: u64, pub falling: u64 }

impl MemGuard {
    pub const fn new() -> Self {
        MemGuard { last_ms: 0, last_avail: 0, below_since: 0, fast: false, grace_until: 0, kernel_kills: 0, victims: 0 }
    }

    pub fn due(&self, now: u64) -> bool { now >= self.last_ms + if self.fast { FAST_MS } else { PERIOD_MS } }

    /// One sample, sizes in KiB. `kills`: how many processes the kernel has ended for memory since boot; asked only when memory
    /// starts to run short and before a kill, since the file it comes from is long.
    pub fn sample(&mut self, now: u64, total: u64, avail: u64, kills: impl FnOnce() -> Option<u64>) -> Option<Low> {
        let dt = now - self.last_ms;
        let falling = if self.last_ms != 0 && self.last_avail > avail && dt > 0 { (self.last_avail - avail) * 1000 / dt } else { 0 };
        self.last_ms = now;
        self.last_avail = avail;
        let floor = MIN_KIB.max(total / DIVISOR);
        if avail >= floor {
            self.below_since = 0;
            self.victims = 0;
            // Near the floor, or heading there before two slow samples could confirm it: watch closely.
            let was = self.fast;
            self.fast = avail < floor + floor / 4 || (falling > 0 && (avail - floor) * 1000 / falling < HORIZON_MS);
            if self.fast && !was { self.kernel_kills = kills().unwrap_or(self.kernel_kills); }
            return None;
        }
        self.fast = true;
        if self.below_since == 0 { self.below_since = now; }
        if now < self.grace_until { return None; }
        let urgent = falling > 0 && avail * 1000 / falling < URGENT_MS;
        if !urgent && now - self.below_since < PERSIST_MS { return None; }
        self.below_since = 0;
        self.grace_until = now + GRACE_MS;
        // The kernel was faster: its victim no longer shows a size, but returns its memory only now (15 GiB take a while), and
        // the next largest process would be ended for nothing.
        if let Some(n) = kills() {
            if n != self.kernel_kills { self.kernel_kills = n; return None; }
        }
        Some(Low { floor, falling })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const MIB: u64 = 1024;
    const TOTAL: u64 = 16301 * MIB;

    /// Feeds (ms, MemAvailable in MiB, kernel kills so far); returns the times at which the guard acted.
    fn run(samples: &[(u64, u64, u64)]) -> Vec<u64> {
        let mut g = MemGuard::new();
        samples.iter().filter(|s| g.due(s.0) && g.sample(s.0, TOTAL, s.1 * MIB, || Some(s.2)).is_some()).map(|s| s.0).collect()
    }

    /// A Raspberry Pi 5 with 16 GB: the kernel ended a 15 GiB program between two samples, and the guard then ended the greeter.
    #[test]
    fn the_kernels_victim_is_enough() {
        assert_eq!(run(&[(10_000, 15_900, 2), (12_000, 7_000, 2), (12_250, 5_900, 2), (13_250, 1_120, 3), (13_500, 4_000, 3), (14_000, 15_000, 3)]), []);
        // Also when no sample saw memory run short before.
        assert_eq!(run(&[(10_000, 15_900, 2), (12_000, 393, 3), (12_250, 3_000, 3), (13_000, 15_000, 3)]), []);
    }

    #[test]
    fn a_fast_hog_is_ended_at_once() {
        assert_eq!(run(&[(10_000, 15_900, 2), (12_000, 7_000, 2), (12_250, 5_900, 2), (13_250, 1_487, 2)]), [13_250]);
    }

    /// The kernel's kill did not help: the guard acts when the grace is over.
    #[test]
    fn a_kernel_kill_only_delays() {
        let mut s = vec![(10_000, 15_900, 2), (12_000, 5_000, 2), (12_250, 1_200, 3)];
        s.extend((1..=20).map(|i| (12_250 + i * 250, 1_200, 3)));
        assert_eq!(run(&s)[0], 14_250);
    }

    #[test]
    fn slow_shortage_needs_a_second() {
        let s: Vec<_> = (0..12).map(|i| (10_000 + i * 250, 1_600 - i, 0)).collect();
        assert_eq!(run(&s), [11_000]);
    }

    #[test]
    fn an_unreadable_counter_changes_nothing() {
        let mut g = MemGuard::new();
        assert_eq!(g.sample(10_000, TOTAL, 9_000 * MIB, || None), None);
        assert!(g.sample(12_000, TOTAL, 1_000 * MIB, || None).is_some());
    }
}
