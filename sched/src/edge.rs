//! The edge counter of a source that is polled (EPOLLET).
//!
//! A poll answer carries what is ready and a counter. epoll reports an EPOLLET registration when something is ready and the
//! counter differs from the one of the last report. So the counter of an answer must not be newer than its readiness: an event
//! that arrives between the two would be paid for by an answer that does not show it, and the reader sleeps until the next one.
//!
//! [`EdgeSeq::probe`] is the only way to the counter for an answer, and it reads the counter first. A source that keeps the
//! counter and the state under one lock needs none of this.
//!
//! Only `core` is used here: `sched/edge-tests` runs this file on the host.
use core::sync::atomic::{AtomicU64, Ordering};

pub struct EdgeSeq(AtomicU64);

impl EdgeSeq {
    pub const fn new(v: u64) -> Self { Self(AtomicU64::new(v)) }

    /// `n` events: call it after the state shows them and before the wake.
    #[inline]
    pub fn add(&self, n: u64) { self.0.fetch_add(n, Ordering::AcqRel); }
    /// One event, as [`EdgeSeq::add`].
    #[inline]
    pub fn bump(&self) { self.add(1); }

    /// What `ready` finds, and the counter to answer with it.
    #[inline]
    pub fn probe<T>(&self, ready: impl FnOnce() -> T) -> (T, u64) {
        let seq = self.0.load(Ordering::Acquire);
        (ready(), seq)
    }

    /// How many events there were, for statistics. Not for a poll answer: that is [`EdgeSeq::probe`].
    pub fn total(&self) -> u64 { self.0.load(Ordering::Relaxed) }
}
