//! `rxpolicy::rx_next`: a NIC's receive run passes over frames that go elsewhere.
use crate::rxpolicy::{rx_next, Rx};
use std::collections::VecDeque;

const MAX: u32 = 64;

/// A receive queue: `false` = goes elsewhere, `true` = for the stack. Frames are numbered.
struct Q { q: VecDeque<(u32, bool)>, elsewhere: Vec<u32>, deepest: usize }

impl Q {
    fn new(f: impl IntoIterator<Item = bool>) -> Q {
        Q { q: f.into_iter().enumerate().map(|(i, b)| (i as u32, b)).collect(), elsewhere: Vec::new(), deepest: usize::MAX }
    }
    #[inline(never)]
    fn take(&mut self) -> Rx<u32> {
        let mark = 0u8;
        self.deepest = self.deepest.min(std::hint::black_box(&mark) as *const u8 as usize);
        match self.q.pop_front() {
            None => Rx::Empty,
            Some((n, true)) => Rx::Frame(n),
            Some((n, false)) => { self.elsewhere.push(n); Rx::Elsewhere }
        }
    }
}

#[test]
fn a_full_run_of_forwarded_frames_needs_no_more_stack_than_one() {
    let low = |n: usize| {
        let mut q = Q::new(vec![false; n]);
        assert_eq!(rx_next(&mut 0, MAX, || q.take()), None);
        assert_eq!(q.elsewhere.len(), n);
        q.deepest
    };
    assert_eq!(low(1), low(64));
}

#[test]
fn order_is_kept_and_stack_frames_are_found_between_the_others() {
    let mut q = Q::new([false, true, false, false, true, true, false]);
    let mut b = 0;
    let mut got = Vec::new();
    while let Some(n) = rx_next(&mut b, MAX, || q.take()) { got.push(n); }
    assert_eq!(got, [1, 4, 5]);
    assert_eq!(q.elsewhere, [0, 2, 3, 6]);
    assert_eq!(b, 7);
}

#[test]
fn a_flood_ends_the_run_at_the_limit_and_the_rest_waits() {
    let mut q = Q::new(vec![false; 150]);
    let mut b = 0;
    for left in [86, 22, 0] {
        assert_eq!(rx_next(&mut b, MAX, || q.take()), None);
        assert_eq!(q.q.len(), left);
    }
    assert_eq!(b, 22); // the last run ended on an empty queue
    assert!(q.elsewhere.iter().copied().eq(0..150));
}

#[test]
fn a_dropped_frame_ends_the_run_and_counts() {
    let mut b = 3;
    let mut n = 0;
    assert_eq!(rx_next::<u32>(&mut b, MAX, || { n += 1; Rx::Dropped }), None);
    assert_eq!((n, b), (1, 4));
}
