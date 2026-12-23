//! Host tests for `drm_quota`: buffer pages per user.
use super::drm_quota::Ledger;

#[test]
fn charges_up_to_the_limit_and_gives_back() {
    let mut l = Ledger::new();
    assert!(l.charge(1000, 1, 60, 100));
    assert!(!l.charge(1000, 2, 41, 100));
    assert_eq!(l.used(1000), 60);
    assert!(l.charge(1000, 2, 40, 100));
    assert!(l.charge(1001, 3, 100, 100), "another user has a limit of their own");
    l.uncharge(1);
    assert_eq!(l.used(1000), 40);
    l.uncharge(1);
    assert_eq!(l.used(1000), 40, "an object is given back once");
    l.uncharge(2);
    assert_eq!(l.used(1000), 0);
}

#[test]
fn an_object_without_pages_counts_as_one() {
    let mut l = Ledger::new();
    for i in 0..10 { assert!(l.charge(1, i, 0, 10)); }
    assert!(!l.charge(1, 10, 0, 10));
    assert!(!l.charge(1, 11, usize::MAX, usize::MAX - 5));
}
