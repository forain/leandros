//! Host tests for `ctxslots`: the limits on engine context places.
use crate::ctxslots::*;

const TOTAL: usize = 1021;

fn fill(l: &mut Ledger, gen: u32, uid: u32) -> usize {
    (0..2 * TOTAL as u32).filter(|&i| l.admit((i % 3) as usize, (gen, i, 0), uid, TOTAL)).count()
}

#[test]
fn an_open_and_a_user_have_a_limit() {
    let mut l = Ledger::new();
    assert_eq!(fill(&mut l, 1, 1000), PER_OPEN);
    assert_eq!(fill(&mut l, 2, 1000), PER_USER - PER_OPEN);
    assert_eq!(fill(&mut l, 3, 1000), 0);
    assert!(l.admit(0, (4, 1, 0), 1001, TOTAL), "another user still gets a place");
}

#[test]
fn a_context_that_has_a_place_keeps_it() {
    let mut l = Ledger::new();
    fill(&mut l, 1, 1000);
    assert!(l.admit(0, (1, 0, 0), 1000, TOTAL));
    assert_eq!(l.of_open(1), PER_OPEN, "not charged twice");
}

#[test]
fn places_come_back() {
    let mut l = Ledger::new();
    fill(&mut l, 1, 1000);
    for e in 0..3 { for k in l.select(e, |k| k.0 == 1) { l.put(e, k); l.put(e, k); } }
    assert_eq!((l.of_open(1), l.of_user(1000)), (0, 0));
    assert_eq!(fill(&mut l, 2, 1000), PER_OPEN);
}

#[test]
fn never_more_than_there_are() {
    let mut l = Ledger::new();
    let n: usize = (1..8).map(|g| fill(&mut l, g, 0)).sum();
    assert_eq!(n, TOTAL);
}
