use crate::flip_fence::{FlipFences, FLIP_FENCE};

/// An eventfd's name: its number among all objects, over 18 bits of slot.
fn name(made: u64, slot: u64) -> u64 { made << 18 | slot }

#[test]
fn the_eventfd_comes_back_with_its_whole_name() {
    let mut t = FlipFences::<u64, 4>::new();
    for (i, fd) in [name(1, 0), name(5000, 37), name((1 << 46) - 1, (1 << 18) - 1)].into_iter().enumerate() {
        let id = FLIP_FENCE | (i as u64 + 1);
        assert!(t.add(id, fd));
        assert!(t.pending(id));
        assert_eq!(t.finish(id), Some(fd));
        assert!(!t.pending(id));
        t.signalled(id, true);
    }
}

#[test]
fn a_fence_is_handed_out_once() {
    let mut t = FlipFences::<u64, 2>::new();
    assert!(t.add(1, 10) && t.add(2, 20));
    assert_eq!(t.finish(1), Some(10));
    assert_eq!(t.finish(1), None);
    assert!(t.pending(2));
    t.signalled(1, true);
    assert_eq!(t.finish(1), None);
    assert_eq!(t.finish(3), None);
}

#[test]
fn a_failed_signal_is_tried_again_and_keeps_its_entry() {
    let mut t = FlipFences::<u64, 2>::new();
    assert!(t.add(1, 10) && t.add(2, 20));
    assert_eq!(t.retry(0), None);
    t.finish(1);
    assert_eq!(t.retry(0), None); // the one who finished it still signals
    t.signalled(1, false);
    assert!(!t.pending(1));
    assert!(!t.add(3, 30));
    assert_eq!(t.retry(0), Some((1, 10)));
    assert_eq!(t.retry(0), None);
    t.signalled(1, false);
    assert_eq!(t.retry(0), Some((1, 10)));
    t.signalled(1, true);
    assert_eq!(t.retry(0), None);
    assert_eq!(t.retry(9), None);
    assert!(t.add(3, 30));
}
