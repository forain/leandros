//! Host tests: `edge.rs`, and `klogpos.rs`, `keptlog.rs` and `pauses.rs` (the kernel) and memtest's `teardown.rs` included verbatim.
extern crate alloc;
#[path = "../../src/edge.rs"]
pub mod edge;
#[path = "../../../kernel/src/klogpos.rs"]
pub mod klogpos;
#[path = "../../../kernel/src/keptlog.rs"]
pub mod keptlog;
#[cfg(test)]
mod keptlog_tests;
#[path = "../../../kernel/src/pauses.rs"]
pub mod pauses;
#[cfg(test)]
mod pauses_tests;

#[cfg(test)]
mod tests {
    use super::edge::{EdgeFold, EdgeSeq, GoneOnce};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};

    const IN: u64 = 1;
    const OUT: u64 = 4;

    /// What epoll does with an answer: the events to report, if any.
    struct Et(Option<u64>);
    impl Et {
        fn take(&mut self, (ev, seq): (u64, u64)) -> u64 {
            if ev == 0 || self.0 == Some(seq) { return 0; }
            self.0 = Some(seq);
            ev
        }
    }

    /// Input arrives at every point of a probe of a source that can always be written to: the state and the counter move
    /// together or with the probe in between.
    #[test]
    fn input_in_the_window_is_reported() {
        for (set_at, bump_at) in [(0, 0), (0, 1), (0, 2), (0, 3), (1, 1), (1, 2), (1, 3), (2, 2), (2, 3), (3, 3)] {
            let (state, seq) = (AtomicU64::new(OUT), EdgeSeq::new(1));
            let step = |at| {
                if set_at == at { state.fetch_or(IN, SeqCst); }
                if bump_at == at { seq.bump(); }
            };
            let mut et = Et(None);
            assert_eq!(et.take(seq.probe(|| state.load(SeqCst))), OUT, "the registration reports the space");
            step(0);
            let a = seq.probe(|| { step(1); let ev = state.load(SeqCst); step(2); ev });
            let mut seen = et.take(a);
            step(3);
            // The wake that follows the counter brings the poller back.
            seen |= et.take(seq.probe(|| state.load(SeqCst)));
            assert!(seen & IN != 0, "set at {set_at}, counted at {bump_at}: the input was never reported");
            assert_eq!(et.take(seq.probe(|| state.load(SeqCst))), 0, "and not again");
        }
    }

    fn fold(of: &[(u64, Option<u64>, bool)]) -> Option<u64> {
        let mut f = EdgeFold::new();
        for &(id, seq, ready) in of { if ready { f.add(id, seq); } }
        f.seq()
    }

    /// An instance in another one: an edge of any source is one of the instance, a second look is none.
    #[test]
    fn an_instance_has_the_edges_of_its_sources() {
        let was = [(7, Some(1), true), (9, Some(4), true)];
        let mut et = Et(None);
        let mut report = |of: &[(u64, Option<u64>, bool)]| et.take((IN, fold(of).unwrap())) == IN;
        assert!(report(&was) && !report(&was));
        for now in [&[(7, Some(2), true), (9, Some(4), true)][..], &[(7, Some(2), true), (9, Some(5), true)],
                    &[(8, Some(2), true), (9, Some(5), true)], &[(8, Some(2), true)], &[(8, Some(2), true), (3, Some(0), true)]] {
            assert!(report(now) && !report(now), "{now:?}");
        }
        // Another source stays ready. One with nothing to report comes, counts and goes: no edge.
        for now in [&[(8, Some(2), true), (3, Some(0), true), (4, Some(1), false)][..], &[(8, Some(2), true), (3, Some(0), true), (4, Some(2), false)],
                    &[(8, Some(2), true), (3, Some(0), true), (5, None, false)], &[(8, Some(2), true), (3, Some(0), true)]] {
            assert!(!report(now), "{now:?}");
        }
        // Counters that change places or cancel out.
        assert_ne!(fold(&[(1, Some(2), true), (3, Some(4), true)]), fold(&[(1, Some(4), true), (3, Some(2), true)]));
        assert_ne!(fold(&[(1, Some(2), true)]), fold(&[(2, Some(1), true)]));
        for n in 0..10_000 { assert_ne!(fold(&[(1, Some(n), true)]), Some(u64::MAX)); }
    }

    /// A source without a counter is reported as long as it has something.
    #[test]
    fn a_source_without_a_counter_keeps_the_level() {
        assert_eq!(fold(&[(1, Some(2), true), (3, None, true)]), None);
        assert!(fold(&[(1, Some(2), true), (3, None, false)]).is_some());
    }

    /// A camera that was pulled out says so at every tick, and its pollers hear of it once per stream.
    #[test]
    fn gone_is_told_once() {
        let g = GoneOnce::new();
        assert!(!g.news(false, false) && g.news(true, false) && g.news(true, false), "frames");
        assert!(g.news(false, true) && !g.news(false, true) && !g.news(false, false) && !g.news(false, true));
        assert!(g.news(true, true), "a last frame");
        g.back();
        assert!(g.news(false, true), "the next stream");
    }

    /// The same with threads: whatever is counted is seen by the answer that carries the count.
    #[test]
    fn a_count_never_runs_ahead_of_the_state() {
        let (state, seq, stop) = (AtomicU64::new(0), EdgeSeq::new(0), AtomicBool::new(false));
        std::thread::scope(|s| {
            s.spawn(|| {
                for n in 1..=200_000u64 { state.store(n, SeqCst); seq.bump(); }
                stop.store(true, SeqCst);
            });
            loop {
                let last = stop.load(SeqCst);
                let (n, c) = seq.probe(|| state.load(SeqCst));
                assert!(n >= c, "the counter {c} is newer than the state {n}");
                if last { assert_eq!((n, c, seq.total()), (200_000, 200_000, 200_000)); break; }
            }
        });
    }
}

#[cfg(test)]
mod log {
    use super::klogpos::Pos;
    use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering::SeqCst};

    /// Two writers at work, the younger ends its line first: the reader it wakes finds nothing yet, and the older one, which
    /// ends no line, has to wake it again.
    #[test]
    fn the_older_writer_wakes_who_looked_in_vain() {
        let p = Pos::new();
        assert_eq!(p.reserve(1), 0);
        assert_eq!(p.reserve(6), 1);
        assert!(!p.done(), "nobody looked");
        assert_eq!(p.stable(3), 0, "the older one is not done");
        assert!(p.done(), "a reader stopped short of this end");
        assert_eq!(p.stable(3), 7);
        p.reserve(1);
        assert!(!p.done(), "and only once");
    }

    /// The log device in small: a ring, the wish to be woken, the wake, and an edge-triggered reader with nothing else to wake it.
    /// One writer writes lines, each after the one before was seen, the other single bytes that end no line, as a console does.
    #[test]
    fn every_line_is_seen_with_two_writers() {
        const LINES: usize = 20_000;
        static RING: [AtomicU8; 1 << 16] = [const { AtomicU8::new(0) }; 1 << 16];
        let (pos, wanted, wake, seen, stop) = (Pos::new(), AtomicBool::new(false), AtomicBool::new(false), AtomicUsize::new(0), AtomicBool::new(false));
        let push = |b: &[u8], pause: bool| {
            let i = pos.reserve(b.len());
            if pause { std::thread::yield_now(); }
            for (k, &c) in b.iter().enumerate() { RING[(i + k) % RING.len()].store(c, SeqCst); }
            let held = pos.done();
            if (held || b.contains(&b'\n')) && wanted.swap(false, SeqCst) { wake.store(true, SeqCst); }
        };
        std::thread::scope(|s| {
            s.spawn(|| for n in 1..=LINES {
                push(b"line\n", false);
                while seen.load(SeqCst) < n && !stop.load(SeqCst) { std::thread::yield_now(); }
            });
            s.spawn(|| while !stop.load(SeqCst) { push(b"x", true); std::thread::yield_now(); });
            let (mut at, mut last, mut lost) = (0, None, false);
            while seen.load(SeqCst) < LINES && !lost {
                wanted.store(true, SeqCst);
                let seq = pos.stable(3);
                let end = pos.stable(3);
                let ready = (at..end).any(|i| RING[i % RING.len()].load(SeqCst) == b'\n');
                if ready && last != Some(seq) {
                    last = Some(seq);
                    loop {
                        wanted.store(true, SeqCst);
                        let end = pos.stable(3);
                        let Some(nl) = (at..end).find(|&i| RING[i % RING.len()].load(SeqCst) == b'\n') else { break };
                        at = nl + 1;
                        seen.fetch_add(1, SeqCst);
                    }
                    continue;
                }
                let t = std::time::Instant::now();
                while !wake.swap(false, SeqCst) {
                    if t.elapsed().as_secs() >= 2 { lost = true; break; }
                    std::thread::yield_now();
                }
            }
            stop.store(true, SeqCst);
            assert!(!lost, "line {} was written and nobody woke the reader", seen.load(SeqCst) + 1);
        });
    }
}

#[path = "../../../userland/memtest/src/teardown.rs"]
#[cfg(test)]
mod teardown;
#[cfg(test)]
mod teardown_tests;
