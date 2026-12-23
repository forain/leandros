//! Host tests of `iostats.rs`, which names the kernel's `sched` crate: this crate stands in for it,
//! with a clock the tests set.
extern crate self as sched;

use std::cell::Cell;
thread_local!(static NOW: Cell<u64> = const { Cell::new(1) });
pub fn monotonic_ns() -> u64 { NOW.get() }

#[path = "../../src/iostats.rs"]
pub mod iostats;

#[cfg(test)]
mod tests {
    use super::iostats::{IoStats, Kind, NSTAT};
    use super::NOW;

    const MS: u64 = 1_000_000;

    fn io<const N: usize>(s: &IoStats<N>, dev: usize, kind: Kind, bytes: usize, ms: u64, ok: bool) {
        s.timed(dev, kind, bytes, || { NOW.set(NOW.get() + ms * MS); ok });
    }

    #[test]
    fn counts_reads_writes_and_flushes() {
        let s: IoStats<3> = IoStats::new();
        assert_eq!(s.get(1), [0; NSTAT]);
        io(&s, 1, Kind::Read, 4096, 2, true);
        io(&s, 1, Kind::Read, 8192, 3, true);
        io(&s, 1, Kind::Write, 4096, 4, true);
        io(&s, 1, Kind::Flush, 0, 5, true);
        assert_eq!(s.get(1), [2, 24, 1, 8, 5, 4, 1, 5, 0, 14, 14]);
        assert_eq!(s.get(0), [0; NSTAT]);
    }

    #[test]
    fn a_failed_request_costs_time_but_is_not_counted() {
        let s: IoStats<1> = IoStats::new();
        io(&s, 0, Kind::Write, 4096, 7, false);
        assert_eq!(s.get(0), [0, 0, 0, 0, 0, 0, 0, 0, 0, 7, 7]);
    }

    #[test]
    fn overlapping_requests_weigh_the_queue_time() {
        let s: IoStats<1> = IoStats::new();
        let a = s.begin(0);
        NOW.set(NOW.get() + 10 * MS);
        let b = s.begin(0);
        NOW.set(NOW.get() + 10 * MS);
        // Two in flight for 10 ms, one for the 10 ms before: 20 ms busy, 30 ms weighted.
        assert_eq!(s.get(0)[8..], [2, 20, 30]);
        s.end(0, Kind::Read, 512, a, true);
        s.end(0, Kind::Read, 512, b, true);
        assert_eq!(s.get(0), [2, 2, 0, 0, 30, 0, 0, 0, 0, 20, 30]);
    }

    #[test]
    fn merges_are_kept_apart() {
        let s: IoStats<2> = IoStats::new();
        s.account_merges(1, 3);
        assert_eq!((s.merges(0), s.merges(1), s.get(1)), (0, 3, [0; NSTAT]));
    }

    #[test]
    fn discards_are_kept_apart() {
        let s: IoStats<2> = IoStats::new();
        io(&s, 1, Kind::Discard, 1 << 20, 3, true);
        io(&s, 1, Kind::Discard, 4096, 2, false);
        // Not a write; the time counts as busy time, also that of the failed one.
        assert_eq!(s.get(1), [0, 0, 0, 0, 0, 0, 0, 0, 0, 5, 5]);
        assert_eq!((s.discards(1), s.discards(0), s.discards(2)), ([1, 2048, 3], [0; 3], [0; 3]));
    }

    #[test]
    fn out_of_range_is_ignored() {
        let s: IoStats<2> = IoStats::new();
        io(&s, 2, Kind::Write, 4096, 1, true);
        s.account_merges(2, 1);
        assert_eq!((s.get(2), s.merges(2)), ([0; NSTAT], 0));
        assert_eq!(s.get(0), [0; NSTAT]);
    }
}
