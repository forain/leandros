//! Slot ids that wait for their device to be forgotten; probe against detach.

use crate::binding::{Bind, HeldSlots, Left, Unload};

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

/// The device of a claim left and its slot went to another one, which the same driver has: a late report takes only
/// the first.
#[test]
fn a_late_departure_spares_the_next_device_on_the_slot() {
    let (old, new) = ((0x1000, 3, 7), (0x1000, 3, 8));
    let is = |l: Left, f: (usize, u8, u32)| l.is(f.0, f.1, f.2);
    let late = Left { hc: 0x1000, slot: 3, serial: Some(7) };
    assert!(is(late, old) && !is(late, new));
    let scan = Left { serial: None, ..late };
    assert!(is(scan, old) && is(scan, new));
    for l in [late, scan] { assert!(!l.is(0x2000, 3, 7) && !l.is(0x1000, 4, 7)); }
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

/// The unload runs `detach` for a function once, and never beside another thread that does it.
#[test]
fn unload_detaches_once() {
    let mut b = Bind::Probing;
    assert_eq!(b.unload(false), Unload::Wait); // the probe has returned, its result is not noted yet
    assert!(!b.probed(true));
    assert_eq!(b.unload(false), Unload::Detach);
    assert!(!b.leave(), "a departure after that must not detach again");
    assert_eq!(b.unload(false), Unload::Wait);

    // The device left just before: the scan has the detach.
    let mut b = Bind::Bound;
    assert!(b.leave());
    assert_eq!(b.unload(false), Unload::Wait);
    // The module refused it, so nobody has run it.
    assert_eq!(b.unload(true), Unload::DetachLeft);
}
