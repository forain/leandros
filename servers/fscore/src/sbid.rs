//! Which superblock ids are free.
//!
//! An id is the upper 24 bits of a page-cache key (`fast::key_of`), so ids have to be used again on a machine that mounts a lot.
//! They go round: 1, 2, ... to the last one and from the beginning, `WIN` at a time. Before the ids of a window are given out,
//! the owner looks once who still has one of them (a mount, a slot of the fast table, a file in the page cache) and `refill`s. In a
//! window that is not the current one no id can become used, so that look needs no lock.

/// Ids per window.
pub const WIN: u32 = 4096;
const WORDS: usize = WIN as usize / 64;
/// The largest id with a page-cache key.
pub const LAST: u32 = (1 << 24) - 2;
/// Windows there are.
pub const WINS: u32 = (1 << 24) / WIN;
/// For a mount when every id is taken (16.7 million file systems at a time): it has no keys.
pub const NONE: u32 = u32::MAX - 1;

/// The ids of one window that are used.
pub struct Used { base: u32, bits: [u64; WORDS] }
impl Used {
    fn new(base: u32) -> Self {
        let mut u = Used { base, bits: [0; WORDS] };
        u.mark(0);
        u.mark(LAST + 1);
        u
    }
    /// `id` is used; one of another window does not matter.
    pub fn mark(&mut self, id: u32) {
        let i = id.wrapping_sub(self.base);
        if i < WIN { self.bits[i as usize / 64] |= 1 << (i % 64); }
    }
    #[cfg(any(test, feature = "kstore"))]
    pub fn first(&self) -> u32 { self.base }
    #[cfg(any(test, feature = "kstore"))]
    pub fn last(&self) -> u32 { self.base + WIN - 1 }
}

pub struct Ids {
    base: u32,
    /// Bit n = id `base + n` can be given out.
    free: [u64; WORDS],
}
impl Ids {
    /// Nothing to give yet; the first window comes next.
    pub const fn new() -> Self { Ids { base: LAST + 1 - (WIN - 1), free: [0; WORDS] } }
    /// As if the last window were the only one left before the beginning.
    #[cfg(test)]
    pub fn near_the_end() -> Self { Ids { base: LAST + 1 - (2 * WIN - 1), free: [0; WORDS] } }
    /// Whether `take` has one.
    pub fn ready(&self) -> bool { self.free.iter().any(|w| *w != 0) }
    pub fn take(&mut self) -> Option<u32> {
        let i = self.free.iter().position(|w| *w != 0)?;
        let b = self.free[i].trailing_zeros();
        self.free[i] &= self.free[i] - 1;
        Some(self.base + i as u32 * 64 + b)
    }
    /// The window after this one, to be marked.
    pub fn next(&self) -> Used { Used::new(if self.base + WIN > LAST { 0 } else { self.base + WIN }) }
    /// Go on with the window `u`, unless somebody else was faster.
    pub fn refill(&mut self, u: &Used) {
        if self.ready() || self.next().base != u.base { return; }
        self.base = u.base;
        for (f, b) in self.free.iter_mut().zip(&u.bits) { *f = !b; }
    }
}

/// Mount ids that go round: counted up, and from the second round on only those that nothing knows any more.
pub struct Round { next: core::sync::atomic::AtomicU64, span: u32 }
impl Round {
    /// Gives out `1..=span`.
    pub const fn new(span: u32) -> Self { Round { next: core::sync::atomic::AtomicU64::new(0), span } }
    /// The next id for which `known` is false. It is asked in later rounds only, and must become true once the id is used; at most
    /// `span` - 1 ids can be known. Any number of callers at once, each gets an id of its own.
    pub fn take(&self, known: impl Fn(u32) -> bool) -> u32 { self.run(1, |id, _| known(id)) }
    /// The first of `n` consecutive ids (`n` much smaller than `span`): `known(first, n)` is false, no one of them is known.
    pub fn run(&self, n: u32, known: impl Fn(u32, u32) -> bool) -> u32 {
        let span = self.span as u64;
        loop {
            let at = self.next.fetch_add(n as u64, core::sync::atomic::Ordering::Relaxed);
            let first = at % span;
            if first + n as u64 > span { continue; } // across the end
            let first = first as u32 + 1;
            if at < span || !known(first, n) { return first; }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Twice around: in order, never one that is used, and all others.
    #[test]
    fn ids_go_round_and_skip_what_is_used() {
        let mut ids = Ids::new();
        let used = |id: u32| id == 7 || id == LAST || (WIN * 3..WIN * 5 + 9).contains(&id);
        let mut want = (1..=LAST).filter(|i| !used(*i)).chain((1..=LAST).filter(|i| !used(*i)));
        while let Some(w) = want.next() {
            while !ids.ready() {
                let mut u = ids.next();
                for id in u.first()..=u.last() { if used(id) { u.mark(id); } }
                ids.refill(&u);
            }
            assert_eq!(ids.take(), Some(w));
        }
    }

    #[test]
    fn a_late_refill_changes_nothing() {
        let mut ids = Ids::new();
        let (a, b) = (ids.next(), ids.next());
        ids.refill(&a);
        assert_eq!(ids.take(), Some(1));
        ids.refill(&b);
        assert_eq!(ids.take(), Some(2));
        while ids.take().is_some() {}
        ids.refill(&b);
        assert!(!ids.ready());
        assert_eq!(ids.next().first(), WIN);
    }

    #[test]
    fn mount_ids_go_round_and_skip_what_is_known() {
        let r = Round::new(5);
        assert_eq!([0; 5].map(|_| r.take(|_| panic!("asked in the first round"))), [1, 2, 3, 4, 5]);
        assert_eq!([0; 4].map(|_| r.take(|id| id == 2 || id == 5)), [1, 3, 4, 1]);
    }

    #[test]
    fn runs_of_mount_ids_stay_together() {
        let r = Round::new(10);
        assert_eq!([r.run(4, |_, _| panic!("asked in the first round")), r.run(4, |_, _| panic!("asked in the first round"))], [1, 5]);
        // 9..=12 does not exist; 3..=6 has a known one.
        assert_eq!(r.run(4, |f, n| (f..f + n).contains(&4)), 7);
        assert_eq!(r.run(4, |_, _| false), 1);
    }
}
