//! Host tests for `drm_quota`: buffer pages and objects per user.
use super::drm_quota::{Ledger, Users};

#[test]
fn charges_up_to_the_limit_and_gives_back() {
    let mut l = Ledger::new();
    assert!(l.charge(1000, 0x100, 60, 100));
    assert!(!l.charge(1000, 0x200, 41, 100));
    assert!(!l.is_charged(0x200));
    assert_eq!(l.used(1000), 60);
    assert!(l.charge(1000, 0x200, 40, 100));
    assert!(l.charge(1001, 0x300, 100, 100), "another user has a limit of their own");
    l.uncharge(0x100, 60);
    assert_eq!(l.used(1000), 40);
    l.uncharge(0x100, 60);
    assert_eq!(l.used(1000), 40, "a block is given back once");
    l.uncharge(0x200, 40);
    assert_eq!(l.used(1000), 0);
}

#[test]
fn a_block_can_come_back_in_pieces() {
    let mut l = Ledger::new();
    assert!(l.charge(1, 0x400, 7, 100));
    l.uncharge(0x404, 2);
    l.uncharge(0x400, 4);
    assert_eq!(l.used(1), 1);
    assert!(l.is_charged(0x406) && !l.is_charged(0x407) && !l.is_charged(0x3ff));
    l.uncharge(0x407, 1);
    assert_eq!(l.used(1), 1, "the page after the block is not part of it");
    l.uncharge(0x406, 1);
    assert_eq!(l.used(1), 0);
    assert!(!l.is_charged(0x400));
}

#[test]
fn an_object_without_pages_counts_as_one() {
    let mut l = Ledger::new();
    for i in 0..10 { assert!(l.charge_obj(1, i, 10)); }
    assert!(!l.charge_obj(1, 10, 10));
    assert!(!l.charge(1, 0, usize::MAX, usize::MAX - 5));
    l.uncharge_obj(3);
    l.uncharge_obj(3);
    assert_eq!(l.used(1), 9);
}

#[test]
fn users_are_counted_apart() {
    let mut u = Users::new();
    assert!(u.add(1, 3, 3) && !u.add(1, 1, 3) && u.add(2, 3, 3));
    u.sub(1, 1);
    assert!(u.add(1, 1, 3) && !u.add(1, 1, 3));
    u.sub(1, 9);
    assert_eq!((u.used(1), u.used(2)), (0, 3));
}
