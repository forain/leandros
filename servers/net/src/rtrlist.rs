//! The default routers of one interface (RFC 4861 6.3.4, RFC 4191), learned from their advertisements. Nothing of the
//! kernel: `servers/net/host-tests` includes this file and runs its tests.
//!
//! A network may have several routers, and each advertises for itself only: the lifetime in an advertisement is that of
//! its sender, so a lifetime of 0 ends that one and no other, and a router that is heard later replaces none.

pub(crate) type Addr = [u8; 16];

/// Default routers kept per interface.
pub(crate) const MAX: usize = 4;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) struct Router {
    pub(crate) addr: Addr,
    /// When its lifetime ends.
    pub(crate) until: u64,
    /// 1 high, 0 medium, -1 low.
    pub(crate) pref: i8,
}

/// The preference in the flags byte of a router advertisement; the reserved value counts as medium (RFC 4191 2.2).
pub(crate) fn pref_of(flags: u8) -> i8 {
    match flags >> 3 & 3 { 1 => 1, 3 => -1, _ => 0 }
}

#[derive(Clone, Copy)]
pub(crate) struct Routers { v: [Option<Router>; MAX] }

impl Routers {
    pub(crate) const NONE: Routers = Routers { v: [None; MAX] };

    pub(crate) fn iter(&self) -> impl Iterator<Item = Router> + '_ { self.v.iter().flatten().copied() }

    /// An advertisement from `r.addr`: its lifetime ends at `r.until`, `now` or earlier = it is no default router (any more).
    /// With the list full a router of lower preference makes room.
    pub(crate) fn heard(&mut self, r: Router, now: u64) {
        let mine = self.v.iter().position(|x| x.is_some_and(|x| x.addr == r.addr));
        if r.until <= now {
            if let Some(i) = mine { self.v[i] = None; }
            return;
        }
        let slot = mine.or_else(|| self.v.iter().position(|x| x.is_none())).or_else(|| {
            let (i, low) = self.v.iter().enumerate().filter_map(|(i, x)| x.map(|x| (i, x.pref))).min_by_key(|x| x.1)?;
            (low < r.pref).then_some(i)
        });
        if let Some(i) = slot { self.v[i] = Some(r); }
    }

    /// Forget the routers whose lifetime is over.
    pub(crate) fn expire(&mut self, now: u64) {
        for x in &mut self.v { if x.is_some_and(|x| x.until <= now) { *x = None; } }
    }

    /// The router to use: one that is not `dead` before one that is, then the highest preference, then the one in use
    /// (`cur`), then the first.
    pub(crate) fn pick(&self, cur: Option<Addr>, dead: impl Fn(&Addr) -> bool) -> Option<Addr> {
        let score = |r: &Router| (!dead(&r.addr), r.pref, cur == Some(r.addr));
        let mut best: Option<((bool, i8, bool), Addr)> = None;
        for r in self.iter() {
            let s = score(&r);
            if best.map_or(true, |b| s > b.0) { best = Some((s, r.addr)); }
        }
        best.map(|b| b.1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const A: Addr = [0xa; 16];
    const B: Addr = [0xb; 16];
    fn r(addr: Addr, until: u64, pref: i8) -> Router { Router { addr, until, pref } }
    fn alive(_: &Addr) -> bool { false }

    #[test]
    fn preference_bits() {
        for (flags, p) in [(0x00, 0), (0x08, 1), (0x10, 0), (0x18, -1), (0xc8, 1), (0xc0, 0)] { assert_eq!(pref_of(flags), p); }
    }

    #[test]
    fn another_router_neither_ends_nor_replaces_the_one_in_use() {
        let mut l = Routers::NONE;
        l.heard(r(A, 100, 0), 1);
        l.heard(r(B, 0, 0), 2);
        assert_eq!(l.pick(Some(A), alive), Some(A));
        l.heard(r(B, 100, 0), 3);
        assert_eq!(l.pick(Some(A), alive), Some(A));
        l.heard(r(A, 0, 0), 4);
        assert_eq!(l.pick(Some(A), alive), Some(B));
        l.heard(r(B, 0, 0), 5);
        assert_eq!(l.pick(Some(B), alive), None);
    }

    #[test]
    fn the_higher_preference_is_used() {
        let mut l = Routers::NONE;
        l.heard(r(A, 100, 1), 1);
        l.heard(r(B, 100, 0), 2);
        assert_eq!(l.pick(None, alive), Some(A));
        assert_eq!(l.pick(Some(B), alive), Some(A));
        // It lowers its own.
        l.heard(r(A, 100, -1), 3);
        assert_eq!(l.pick(Some(A), alive), Some(B));
    }

    #[test]
    fn a_dead_router_is_the_last_choice() {
        let mut l = Routers::NONE;
        l.heard(r(A, 100, 1), 1);
        assert_eq!(l.pick(Some(A), |x| *x == A), Some(A));
        l.heard(r(B, 100, -1), 1);
        assert_eq!(l.pick(Some(A), |x| *x == A), Some(B));
        assert_eq!(l.pick(Some(B), alive), Some(A));
    }

    #[test]
    fn lifetimes_end_one_by_one() {
        let mut l = Routers::NONE;
        l.heard(r(A, 50, 1), 1);
        l.heard(r(B, 100, 0), 1);
        l.expire(50);
        assert_eq!(l.pick(Some(A), alive), Some(B));
        l.expire(100);
        assert_eq!(l.iter().count(), 0);
    }

    #[test]
    fn a_full_list_keeps_the_better_ones() {
        let mut l = Routers::NONE;
        for i in 0..MAX as u8 { l.heard(r([i; 16], 100, if i == 2 { -1 } else { 0 }), 1); }
        l.heard(r(A, 100, -1), 1);
        assert!(l.iter().all(|x| x.addr != A));
        l.heard(r(A, 100, 1), 1);
        assert_eq!(l.pick(None, alive), Some(A));
        assert!(l.iter().all(|x| x.addr != [2; 16]));
        assert_eq!(l.iter().count(), MAX);
    }
}
