//! `fscore::detach::wait_begun`: what sync(2) waits for. In a program of its own: the list of unmounts under way is a global.
use fscore::detach::{self, Finalizing};

#[test]
fn sync_waits_for_the_unmounts_under_way_and_for_no_later_ones() {
    // Nothing under way: no wait.
    detach::wait_begun(&mut || panic!("nothing to wait for"));

    // Two unmounts; one more begins with every look, so there is always one: only the first two count.
    let (mut a, mut b) = (Some(Finalizing::new(Some(1))), Some(Finalizing::new(Some(2))));
    let (mut later, mut looks) = (Vec::new(), 0);
    detach::wait_begun(&mut || {
        looks += 1;
        later.push(Finalizing::new(Some(100 + looks)));
        if looks == 3 { b = None; }
        if looks == 5 { a = None; }
        true
    });
    assert_eq!(looks, 5);
    assert!(a.is_none() && b.is_none() && detach::finalizing());
    drop(later);
    assert!(!detach::finalizing());

    // An umount that was killed marks its device, the reaper that takes over marks it again: the wait ends with the second.
    let mut marks = vec![Finalizing::new(Some(7))];
    let mut looks = 0;
    detach::wait_begun(&mut || {
        looks += 1;
        match looks { 1 => marks.push(Finalizing::new(Some(7))), 2 | 3 => { marks.pop(); } _ => panic!("the device is free") }
        assert_eq!(detach::dev_busy(7), looks < 3);
        true
    });
    assert_eq!(looks, 3);

    // A mount without a device is marked nowhere. A killed sync gives up.
    drop(Finalizing::new(None));
    let _stuck = Finalizing::new(Some(9));
    let mut looks = 0;
    detach::wait_begun(&mut || { looks += 1; looks < 4 });
    assert_eq!(looks, 4);
}
