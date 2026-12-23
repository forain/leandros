//! Slot ids that wait for their device to be forgotten; probe against detach.

use crate::binding::{Bind, HeldSlots};

#[test]
fn held_slots_are_independent() {
    let mut h = HeldSlots::new();
    for s in [0u8, 1, 63, 64, 127, 128, 255] {
        assert!(!h.has(s));
        h.set(s, true);
        assert!(h.has(s));
        assert_eq!((0..=255u8).filter(|&x| h.has(x)).count(), 1);
        h.set(s, false);
        assert!(!h.has(s));
    }
}

/// Every order of "probe done" and the hot-plug scan's steps (the device is
/// marked as gone, then detached, perhaps twice): one detach, after the probe.
#[test]
fn detach_runs_once_and_after_the_probe() {
    // Position of the end of the probe among the scan's three steps.
    for probe_at in 0..=3 {
        let mut b = Bind::Probing;
        let (mut connected, mut done, mut detached) = (true, false, 0);
        for step in 0..=3 {
            if step == probe_at {
                done = true;
                if b.probed(connected) { detached += 1; }
            }
            match step {
                0 => connected = false,
                1 | 2 => if b.leave() { assert!(done); detached += 1; },
                _ => {}
            }
        }
        assert_eq!((detached, b), (1, Bind::Detached), "probe ends before step {probe_at}");
    }
    let mut b = Bind::Probing;
    assert!(!b.probed(true));
    assert_eq!(b, Bind::Bound);
}
