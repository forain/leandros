//! `parkdue`: no timer is lost between a loopback poll and the parking daemon, and a running daemon is not kicked.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Barrier};

use crate::parkdue::{ParkDue, StackDue, UPKEEP_NS};

#[test]
fn a_running_daemon_is_not_kicked_and_reads_the_timer() {
    let p = ParkDue::new();
    p.running();
    assert!(!p.note(500));
    assert!(!p.note(300));
    assert!(!p.note(400));
    assert_eq!(p.park(1000), 300);
    // Read once: the next park has its own deadline.
    p.running();
    assert_eq!(p.park(1000), 1000);
}

#[test]
fn a_parked_daemon_is_kicked_for_an_earlier_timer_only() {
    let p = ParkDue::new();
    p.running();
    assert_eq!(p.park(1000), 1000);
    assert!(!p.note(1000));
    assert!(!p.note(2000));
    assert!(p.note(999));
}

#[test]
fn a_new_pass_forgets_what_it_will_see_itself() {
    let p = ParkDue::new();
    p.running();
    p.note(10);
    p.running();
    assert_eq!(p.park(1000), 1000);
}

/// A note that meets a park is either read by it or asks for the kick.
#[test]
fn a_note_during_a_park_is_not_lost() {
    const ROUNDS: usize = 200_000;
    let p = Arc::new(ParkDue::new());
    let (go, end) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
    let kicked = Arc::new(AtomicBool::new(false));
    let turn = Arc::new(AtomicU64::new(0));
    let t = {
        let (p, go, end, kicked, turn) = (p.clone(), go.clone(), end.clone(), kicked.clone(), turn.clone());
        std::thread::spawn(move || {
            go.wait();
            for r in 1..=ROUNDS as u64 {
                while turn.load(SeqCst) != 2 * r - 1 { std::hint::spin_loop(); }
                kicked.store(p.note(500), SeqCst);
                turn.store(2 * r, SeqCst);
            }
            end.wait();
        })
    };
    go.wait();
    for r in 1..=ROUNDS as u64 {
        p.running();
        turn.store(2 * r - 1, SeqCst);
        for _ in 0..r % 64 { std::hint::spin_loop(); }
        let until = p.park(1000);
        while turn.load(SeqCst) != 2 * r { std::hint::spin_loop(); }
        assert!(until == 500 || kicked.load(SeqCst), "round {r}: parked until {until} and not kicked");
    }
    end.wait();
    t.join().unwrap();
}

#[test]
fn a_shard_rests_until_its_timer_a_kick_or_the_upkeep() {
    let d = StackDue::new();
    let t = 5 * UPKEEP_NS;
    assert_eq!(d.rests(t, false), None, "never looked at");
    d.looked(t, t + 100);
    assert_eq!(d.rests(t + 99, false), Some(t + 100));
    assert_eq!(d.rests(t + 99, true), None, "kicked");
    assert_eq!(d.rests(t + 100, false), None, "due");
    d.polled(t + 300);
    assert_eq!(d.rests(t + 200, false), Some(t + 300));
    d.polled(u64::MAX);
    assert_eq!(d.rests(t + UPKEEP_NS - 1, false), Some(u64::MAX));
    assert_eq!(d.rests(t + UPKEEP_NS, false), None, "upkeep");
}
