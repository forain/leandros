//! `fscore::detach::wait_begun`: what sync(2) waits for. In a program of its own: the list of unmounts under way is a global.
use std::cell::Cell;
use fscore::detach::{self, Finalizing, Who};

/// `wait_begun` with a clock that stands still and nothing to write.
fn wait(pause: &mut dyn FnMut() -> bool) { detach::wait_begun(pause, &|| 0, &|_| 0) }

#[test]
fn sync_waits_for_the_unmounts_under_way_and_for_no_later_ones() {
    // Nothing under way: no wait.
    wait(&mut || panic!("nothing to wait for"));

    // Two unmounts; one more begins with every look, so there is always one: only the first two count.
    let (mut a, mut b) = (Some(Finalizing::new(Some(1))), Some(Finalizing::new(Some(2))));
    let (mut later, mut looks) = (Vec::new(), 0);
    wait(&mut || {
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
    wait(&mut || {
        looks += 1;
        match looks { 1 => marks.push(Finalizing::new(Some(7))), 2 | 3 => { marks.pop(); } _ => panic!("the device is free") }
        assert_eq!(detach::dev_busy(7), looks < 3);
        true
    });
    assert_eq!(looks, 3);

    // A mount of that device waits for the same two marks, and not for another device's.
    let other = Finalizing::new(Some(8));
    let mut marks = vec![Finalizing::new(Some(7))];
    let mut looks = 0;
    assert!(detach::wait_dev(7, &mut || {
        looks += 1;
        match looks { 1 => marks.push(Finalizing::new(Some(7))), 2 | 3 => { marks.pop(); } _ => panic!("the device is free") }
        true
    }));
    assert_eq!((looks, detach::dev_busy(7)), (3, false));
    // Killed meanwhile: it gives up and says so. Without an unmount it does not even sleep, nor for a daemon.
    let mut looks = 0;
    assert!(!detach::wait_dev(8, &mut || { looks += 1; looks < 4 }));
    assert_eq!(looks, 4);
    drop(other);
    let daemon = Finalizing::of(Who::Served(8, 4));
    assert!(detach::wait_dev(8, &mut || panic!("nothing to wait for")) && detach::dev_busy(8));
    drop(daemon);

    // The mount of a daemon or a network server: it is known by its port, takes no device and does not hold a reboot.
    assert_eq!((Who::of(Some(3), 4, false), Who::of(None, 4, true), Who::of(Some(3), 4, true)), (Who::Dev(3), Who::Port(4), Who::Served(3, 4)));
    let mut nodev = Some(Finalizing::of(Who::Port(4)));
    assert!(!detach::finalizing() && !detach::dev_busy(4));
    let mut looks = 0;
    wait(&mut || { looks += 1; if looks == 2 { nodev = None; } true });
    assert_eq!(looks, 2);

    // Without a device nothing is marked. A killed sync gives up.
    drop(Finalizing::new(None));
    let stuck = Finalizing::new(Some(9));
    let mut looks = 0;
    wait(&mut || { looks += 1; looks < 4 });
    assert_eq!(looks, 4);
    drop(stuck);

    // A server that does nothing holds nobody for more than a second. Each page written and each unmount that ends starts it anew.
    let (time, pages) = (Cell::new(0u64), Cell::new(5usize));
    let mut marks = vec![Finalizing::of(Who::Port(4)), Finalizing::of(Who::Port(5))];
    let dirty = |p| if p == 4 { pages.get() } else { 0 };
    let mut looks = 0u64;
    detach::wait_begun(&mut || {
        looks += 1;
        time.set(time.get() + 100_000_000);
        match looks { 9 => pages.set(4), 18 => { marks.pop(); } 25 => pages.set(9), _ => {} }
        assert!(looks < 100);
        true
    }, &|| time.get(), &dirty);
    assert_eq!((looks, marks.len()), (18 + 11, 1));

    // A daemon that writes a device: the device is taken, but sync(2) and a reboot are not held up.
    let served = Finalizing::of(Who::Served(3, 4));
    assert!(detach::dev_busy(3) && !detach::dev_busy_here(3) && !detach::finalizing());
    let t0 = time.get();
    detach::wait_begun(&mut || { time.set(time.get() + 100_000_000); assert!(time.get() - t0 < 5_000_000_000); true }, &|| time.get(), &dirty);
    drop(served);
    assert!(!detach::dev_busy(3));

    // A disk is waited for all the same, however long nothing moves.
    let mut disk = Some(Finalizing::new(Some(9)));
    let mut looks = 0;
    detach::wait_begun(&mut || {
        looks += 1;
        time.set(time.get() + 100_000_000);
        if looks == 50 { disk = None; marks.clear(); }
        true
    }, &|| time.get(), &dirty);
    assert_eq!(looks, 50);
}
