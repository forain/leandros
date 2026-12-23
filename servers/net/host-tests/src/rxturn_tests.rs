//! `rxturn.rs`: no stack of a wildcard UDP server waits for ever.

use crate::rxturn::{after, next, TURN};

#[test]
fn order_goes_round() {
    let v = |mask, lead| after(mask, lead).collect::<Vec<_>>();
    assert_eq!(v(0b1110, 1), [2, 3]);
    assert_eq!(v(0b1110, 2), [3, 1]);
    assert_eq!(v(0b1110, 3), [1, 2]);
    // The lead need not be in the mask, and the ends of the mask count.
    assert_eq!(v(0b1010, 2), [3, 1]);
    assert_eq!(v(1 << 63 | 1, 63), [0]);
    assert_eq!(v(1 << 63 | 1, 0), [63]);
    assert!(v(1 << 5, 5).is_empty());
}

/// Receives until the queues are empty (a `busy` stack is filled again each time); returns the stacks served.
fn serve(queues: &mut [u32; 64], busy: u32, rounds: u32) -> Vec<u32> {
    let mask = 0b1110u64;
    let (mut first, mut count, mut out) = (busy, 0u32, Vec::new());
    for _ in 0..rounds {
        queues[busy as usize] = 5;
        let order: Vec<u32> = [first].into_iter().chain(after(mask, first)).collect();
        let took = *order.iter().find(|s| queues[**s as usize] > 0).unwrap();
        queues[took as usize] -= 1;
        out.push(took);
        if let Some(n) = next(order[0], order[1], took, || { count += 1; count - 1 }) { first = n; }
    }
    out
}

/// One of three stacks is busy without a pause, one has nothing, one has datagrams waiting.
#[test]
fn a_waiting_stack_is_served_next_to_a_busy_one() {
    for busy in 1..=3 {
        for waiting in (1..=3).filter(|w| *w != busy) {
            let mut q = [0; 64];
            q[waiting as usize] = 3;
            let served = serve(&mut q, busy, 3 * TURN);
            let at = served.iter().position(|s| *s == waiting);
            assert!(at.map_or(false, |i| i <= TURN as usize), "busy {busy}, waiting {waiting}: {at:?}");
            assert_eq!(served.iter().filter(|s| **s == waiting).count(), 3, "busy {busy}, waiting {waiting}");
        }
    }
    // Both others wait: each has its turn.
    let mut q = [0; 64];
    (q[2], q[3]) = (200, 200);
    let served = serve(&mut q, 1, 4 * TURN);
    for s in 1..=3 { assert!(served.iter().filter(|x| **x == s).count() >= TURN as usize, "{s}"); }
}
