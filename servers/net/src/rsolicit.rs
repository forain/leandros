//! When to ask for the default router again (router solicitations after the first ones). Nothing of the kernel:
//! `servers/net/host-tests` includes this file and runs its tests.
//!
//! A router need not announce itself often enough to keep its own lifetime going, and on Wi-Fi an announcement, sent to
//! all, can be lost. NetworkManager (`nm-ndisc.c`) therefore solicits 60 s before what a router announced ends, at least
//! 4 s after the last solicitation, and then repeats as RFC 7559 says: after 4 s, twice as long each time, up to one hour,
//! all with a random part of 10 %. The same is done here for the router in use, with one difference: NetworkManager leaves
//! a lifetime below 120 s to end; here half of it is the time to ask.

use crate::rtrlist::Addr;

const SEC: u64 = 1_000_000_000;
/// How long before the end of the lifetime to ask (NM_NDISC_PRE_EXPIRY_TIME_MSEC).
const LEAD: u64 = 60 * SEC;
/// The first time between two solicitations, and the least there ever is (RFC 7559 2, IRT).
pub(crate) const IRT: u64 = 4 * SEC;
/// The longest (RFC 7559 2, MRT).
pub(crate) const MRT: u64 = 3600 * SEC;
pub(crate) const NEVER: u64 = u64::MAX;

/// `t` with the random part: 90 to 110 % for `r` from 0 to 255.
fn spread(t: u64, r: u8) -> u64 { t - t / 10 + t / 5 / 255 * r as u64 }

#[derive(Clone, Copy)]
pub(crate) struct Renew {
    /// The router in use, or the last one there was, and the end of its lifetime.
    router: Option<(Addr, u64)>,
    /// When to solicit next.
    next: u64,
    /// The time between the last two solicitations for this router, 0 before the second.
    wait: u64,
    /// The last solicitation sent, for whatever reason.
    last: Option<u64>,
}

impl Renew {
    pub(crate) const NONE: Renew = Renew { router: None, next: NEVER, wait: 0, last: None };

    /// Was there a default router? From then on this decides about solicitations, not the first ones of the link.
    pub(crate) fn active(&self) -> bool { self.next != NEVER }
    pub(crate) fn next(&self) -> u64 { self.next }
    pub(crate) fn due(&self, now: u64) -> bool { now >= self.next }

    /// The router in use after a look at the list: address and end of its lifetime. Without one the solicitations go on.
    pub(crate) fn uses(&mut self, cur: Option<(Addr, u64)>, now: u64, r: u8) {
        let Some((_, until)) = cur else { return };
        if self.router == cur { return; }
        self.router = cur;
        self.wait = 0;
        let lead = spread(LEAD.min(until.saturating_sub(now) / 2), r);
        self.next = until.saturating_sub(lead).max(self.last.map_or(0, |l| l + IRT));
    }

    /// `addr` announced that it is no default router (lifetime 0). If it was the one in use, there is nothing to renew: ask
    /// for another only after the longest time.
    pub(crate) fn ended(&mut self, addr: &Addr, now: u64) {
        if self.router.is_some_and(|x| x.0 == *addr) { *self = Renew { router: None, next: now + MRT, wait: MRT, last: self.last }; }
    }

    /// A solicitation was sent that this did not ask for.
    pub(crate) fn sent_first(&mut self, now: u64) { self.last = Some(now); }

    /// The solicitation that was due was sent.
    pub(crate) fn sent(&mut self, now: u64, r: u8) {
        self.last = Some(now);
        self.wait = if self.wait == 0 { spread(IRT, r).max(IRT) } else { self.wait + spread(self.wait, r) };
        if self.wait > MRT { self.wait = MRT; self.next = now + spread(MRT, r); } else { self.next = now + self.wait; }
    }

    /// It could not be sent: a little later.
    pub(crate) fn failed(&mut self, now: u64) { self.next = now + SEC; }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtrlist::{Router, Routers};
    const A: Addr = [0xa; 16];
    const B: Addr = [0xb; 16];

    /// One interface, stepped in tenths of a second. `answers(t)`: does the router hear and answer a solicitation at `t` (s)?
    struct Sim { l: Routers, cur: Option<Addr>, n: Renew, now: u64, sent: Vec<f64>, without: f64 }
    impl Sim {
        fn new() -> Sim { Sim { l: Routers::NONE, cur: None, n: Renew::NONE, now: 10 * SEC, sent: vec![], without: 0.0 } }
        fn heard(&mut self, addr: Addr, life: u64) {
            self.l.heard(Router { addr, until: self.now + life * SEC, pref: 0 }, self.now);
            if life == 0 { self.n.ended(&addr, self.now); }
            self.look();
        }
        fn look(&mut self) {
            self.l.expire(self.now);
            self.cur = self.l.pick(self.cur, |_| false);
            let u = self.cur.and_then(|a| self.l.iter().find(|r| r.addr == a)).map(|r| (r.addr, r.until));
            self.n.uses(u, self.now, 128);
        }
        fn run(&mut self, secs: u64, answer: impl Fn(f64) -> Option<(Addr, u64)>) {
            for _ in 0..secs * 10 {
                self.now += SEC / 10;
                self.look();
                if self.cur.is_none() { self.without += 0.1; }
                if self.n.due(self.now) {
                    let t = self.now as f64 / SEC as f64 - 10.0;
                    self.sent.push(t);
                    self.n.sent(self.now, 128);
                    if let Some((a, l)) = answer(t) { self.heard(a, l); }
                }
            }
        }
    }

    #[test]
    fn asks_a_minute_before_the_end_and_never_loses_the_router() {
        let mut s = Sim::new();
        s.heard(A, 180);
        s.run(3600, |_| Some((A, 180)));
        assert_eq!(s.without, 0.0);
        assert!((119.0..=121.0).contains(&s.sent[0]), "{:?}", s.sent);
        assert!((28..=31).contains(&s.sent.len()), "{}", s.sent.len());
    }

    #[test]
    fn announcements_that_come_in_time_need_no_question() {
        let mut s = Sim::new();
        for _ in 0..20 { s.heard(A, 1800); s.run(600, |_| None); }
        assert!(s.sent.is_empty());
    }

    #[test]
    fn several_questions_fit_before_the_end() {
        let mut s = Sim::new();
        s.heard(A, 180);
        // The first three are lost.
        s.run(400, |t| (t > 140.0).then_some((A, 180)));
        assert_eq!(s.without, 0.0);
    }

    #[test]
    fn goes_on_after_the_end_ever_more_seldom() {
        let mut s = Sim::new();
        s.heard(A, 180);
        s.run(8 * 3600, |_| None);
        assert!(s.sent.iter().any(|t| *t > 180.0));
        let gaps: Vec<f64> = s.sent.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(gaps[0] >= 4.0 && gaps.windows(2).all(|w| w[1] >= w[0] - 0.2), "{gaps:?}");
        assert!(gaps.iter().all(|g| *g <= 3961.0) && s.sent.len() < 20, "{gaps:?}");
        // It answers at last: the next question is again a minute before the end.
        let n = s.sent.len();
        s.heard(A, 180);
        s.run(119, |_| None);
        assert_eq!(s.sent.len(), n);
        s.run(3, |_| None);
        assert_eq!(s.sent.len(), n + 1);
    }

    #[test]
    fn a_short_lifetime_makes_no_storm() {
        for life in [1, 2, 5, 9, 20, 60, 119] {
            let mut s = Sim::new();
            s.heard(A, life);
            s.run(600, |_| Some((A, life)));
            assert!(s.sent.windows(2).all(|w| w[1] - w[0] >= 3.95), "{life}: {:?}", s.sent);
            assert!(s.sent.len() as u64 <= 600 / 4 + 1);
            if life >= 9 { assert_eq!(s.without, 0.0, "{life}"); }
        }
    }

    #[test]
    fn the_random_part_never_goes_below_the_least_time() {
        for r in [0, 255] {
            let mut n = Renew::NONE;
            n.uses(Some((A, 100 * SEC)), 0, r);
            for _ in 0..30 {
                let (t, before) = (n.next(), n.last);
                assert!(before.is_none_or(|b| t - b >= IRT && t - b <= MRT + MRT / 10));
                n.sent(t, r);
            }
        }
    }

    #[test]
    fn lifetime_zero_is_no_reason_to_ask() {
        let mut s = Sim::new();
        s.heard(A, 180);
        s.run(10, |_| None);
        s.heard(A, 0);
        assert_eq!(s.cur, None);
        s.run(3500, |_| None);
        assert!(s.sent.is_empty());
        // Another router that says so of itself changes nothing for the one in use.
        let mut s = Sim::new();
        s.heard(A, 180);
        s.heard(B, 0);
        s.run(130, |_| None);
        assert!(!s.sent.is_empty());
    }

    #[test]
    fn another_router_does_not_restart_the_questions() {
        let mut s = Sim::new();
        s.heard(A, 180);
        // B answers in place of A, which is gone.
        s.run(179, |_| Some((B, 1800)));
        assert!(s.sent.len() <= 5, "{:?}", s.sent);
        s.run(600, |_| Some((B, 1800)));
        assert_eq!((s.cur, s.without), (Some(B), 0.0));
        assert!(s.sent.len() <= 6, "{:?}", s.sent);
    }

    #[test]
    fn nothing_before_the_first_router() {
        let mut n = Renew::NONE;
        n.sent_first(5 * SEC);
        n.uses(None, 6 * SEC, 0);
        assert!(!n.active() && !n.due(1_000_000 * SEC));
        // The answer to the first ones, of a very short lifetime: the least time holds from them too.
        n.uses(Some((A, 7 * SEC)), 6 * SEC, 0);
        assert_eq!(n.next(), 9 * SEC);
        n.failed(9 * SEC);
        assert_eq!(n.next(), 10 * SEC);
    }
}
