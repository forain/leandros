//! Host tests: `edge.rs` included verbatim.
#[path = "../../src/edge.rs"]
pub mod edge;

#[cfg(test)]
mod tests {
    use super::edge::EdgeSeq;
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
