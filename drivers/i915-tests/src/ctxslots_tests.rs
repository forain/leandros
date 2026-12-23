//! Host tests for `ctxslots`: the limits on context memory, and the places in the global GTT.
use crate::ctxslots::*;

const KIB: usize = 144;
/// A machine with 2 GiB or more.
const ALL: usize = 256 << 10;

fn fill(l: &mut Ledger, gen: u32, uid: u32) -> usize {
    (0..2 * (ALL / KIB) as u32).filter(|&i| l.admit((i % 3) as usize, (gen, i, 0), uid, KIB, ALL)).count() * KIB
}
fn near(got: usize, limit: usize) -> bool { got <= limit && got + 2 * KIB > limit }

#[test]
fn the_total_is_a_share_of_low_memory() {
    assert_eq!(total(16 << 20), ALL);
    assert_eq!(total(2 << 20), ALL);
    assert_eq!(total(512 << 10), 64 << 10);
    assert!(per_open(ALL) < per_user(ALL) && per_user(ALL) < ALL);
}

#[test]
fn an_open_and_a_user_have_a_limit() {
    let mut l = Ledger::new();
    assert!(near(fill(&mut l, 1, 1000), per_open(ALL)));
    fill(&mut l, 2, 1000);
    fill(&mut l, 3, 1000);
    assert!(near(l.of_user(1000), per_user(ALL)));
    assert!(l.admit(0, (4, 1, 0), 1001, KIB, ALL), "another user still gets memory");
}

#[test]
fn a_context_keeps_what_it_has() {
    let mut l = Ledger::new();
    let had = fill(&mut l, 1, 1000);
    assert!(l.admit(0, (1, 0, 0), 1000, KIB, ALL));
    assert!(l.admit(0, (1, 0, 0), 1000, KIB / 2, ALL));
    assert_eq!(l.of_open(1), had, "not charged twice");
    assert!(!l.admit(0, (1, 0, 0), 1000, KIB * 4, ALL), "a bigger ring counts");
    assert_eq!(l.of_open(1), had);
}

#[test]
fn memory_comes_back() {
    let mut l = Ledger::new();
    let had = fill(&mut l, 1, 1000);
    for e in 0..3 { for k in l.select(e, 1, None) { l.put(e, k); l.put(e, k); } }
    assert_eq!((l.of_open(1), l.of_user(1000), l.of_all()), (0, 0, 0));
    assert_eq!(fill(&mut l, 2, 1000), had);
}

#[test]
fn the_sums_follow_every_charge() {
    let mut l = Ledger::new();
    assert!(l.admit(0, (1, 1, 0), 1000, KIB, ALL) && l.admit(1, (1, 1, 0), 1000, KIB, ALL) && l.admit(0, (2, 1, 0), 0, KIB, ALL));
    assert!(l.admit(0, (1, 1, 0), 0, 2 * KIB, ALL), "the larger charge goes to the first user");
    assert_eq!((l.of_open(1), l.of_open(2), l.of_user(1000), l.of_user(0), l.of_all()), (3 * KIB, KIB, 3 * KIB, KIB, 4 * KIB));
    l.put(0, (1, 1, 0));
    assert_eq!((l.of_open(1), l.of_user(1000), l.of_all()), (KIB, KIB, 2 * KIB));
}

#[test]
fn select_takes_one_context_or_one_open() {
    let mut l = Ledger::new();
    for k in [(1, 1, 0), (1, 1, 1), (1, 1, 1 << 8), (1, 2, 0), (2, 1, 0)] { assert!(l.admit(0, k, 0, KIB, ALL)); }
    l.admit(1, (1, 1, 0), 0, KIB, ALL);
    assert_eq!(l.select(0, 1, Some(1)), [(1, 1, 0), (1, 1, 1), (1, 1, 256)]);
    assert_eq!(l.select(0, 1, None), [(1, 1, 0), (1, 1, 1), (1, 1, 256), (1, 2, 0)]);
    assert_eq!(l.select(2, 1, None), []);
}

#[test]
fn never_more_than_the_total() {
    let mut l = Ledger::new();
    let n: usize = (1..8).map(|g| fill(&mut l, g, 0)).sum();
    assert!(near(n, ALL) && l.of_all() == n);
}

#[test]
fn the_longest_idle_context_gives_its_place() {
    let ctx = |i: u32| (0usize, (1u32, i, 0u32));
    let mut p = Places::new(5);
    assert_eq!(p.fix(), Some(0));
    for i in 0..4 { assert_eq!(p.take(ctx(i), |_| false), Some((i as usize + 1, None))); }
    p.touch(1);
    // Context 1 ran longest ago but is busy: context 2 gives way.
    assert_eq!(p.take(ctx(9), |w| w == ctx(1)), Some((3, Some(ctx(2)))));
    assert_eq!(p.take(ctx(2), |_| false), Some((2, Some(ctx(1)))));
    p.free(4);
    assert_eq!(p.take(ctx(1), |_| false), Some((4, None)));
}

#[test]
fn busy_contexts_and_the_driver_keep_their_places() {
    let mut p = Places::new(3);
    p.fix();
    p.take((0, (1, 1, 0)), |_| false);
    p.take((1, (1, 1, 0)), |_| false);
    assert_eq!(p.take((2, (1, 1, 0)), |_| true), None);
    assert_eq!(p.fix(), None);
}
