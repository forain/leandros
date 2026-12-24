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
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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

/// A number made of others, in their order: it differs when one of them does.
pub struct Mix(u64);

impl Mix {
    pub const fn new() -> Self { Self(0xcbf2_9ce4_8422_2325) }
    pub fn add(&mut self, v: u64) {
        self.0 = (self.0 ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 ^= self.0 >> 29;
    }
    pub fn get(&self) -> u64 { self.0 }
}

/// The counter of an instance that watches other sources (epoll in epoll). Nobody has to count for it.
pub struct EdgeFold { of: Mix, level: bool }

impl EdgeFold {
    pub const fn new() -> Self { Self { of: Mix::new(), level: false } }

    /// A source that has something to report: the number of its registration and its counter. One without a counter makes
    /// the whole answer one without: that is reported too often, and never too seldom. What has nothing to report is left
    /// out, so it is no edge that somebody registers it, takes it away or counts for it.
    pub fn add(&mut self, id: u64, seq: Option<u64>) {
        self.level |= seq.is_none();
        self.of.add(id);
        self.of.add(seq.unwrap_or(0));
    }

    /// The counter to answer with. Never `u64::MAX`, which stands for "nothing reported yet".
    pub fn seq(&self) -> Option<u64> { (!self.level).then_some(self.of.get() & (u64::MAX >> 1)) }
}

/// The end of a source that says at every look that it is gone: news only once.
pub struct GoneOnce(AtomicBool);

impl GoneOnce {
    pub const fn new() -> Self { Self(AtomicBool::new(false)) }
    /// The source is there (again).
    pub fn back(&self) { self.0.store(false, Ordering::Release); }
    /// Is there something to tell: `other` events, or that it is `gone` for the first time?
    pub fn news(&self, other: bool, gone: bool) -> bool {
        let first = gone && !self.0.swap(true, Ordering::AcqRel);
        other || first
    }
}
