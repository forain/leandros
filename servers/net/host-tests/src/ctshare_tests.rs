//! The shares of containers and outside hosts in the tables of translated flows.

use crate::ctshare::{assured, room, Holder, Room, Row, Talk, CT_CAP};

const CAP: usize = 64;
/// Let `holder` begin a flow at `now`; what was given up for it, `Err` when refused.
fn enter(t: &mut Vec<Row>, holder: Holder, now: u64) -> Result<Option<Row>, ()> {
    let out = match room(t.iter().copied(), holder, CAP) {
        Room::Free => None,
        Room::Evict(i) => Some(t.remove(i)),
        Room::Refuse => return Err(()),
    };
    t.push(Row { holder, assured: false, last: now });
    assert!(t.len() <= CAP);
    Ok(out)
}
fn count(t: &[Row], holder: Holder) -> usize { t.iter().filter(|r| r.holder == holder).count() }
fn from(n: u32) -> Holder { Holder::Out4(n.to_be_bytes()) }
const A: Holder = Holder::Port(1);
const B: Holder = Holder::Port(2);
const C: Holder = Holder::Port(3);

/// One container's flows take at most half of the table, and then the place of each other.
#[test]
fn a_container_has_half() {
    let mut t = Vec::new();
    for now in 0..10 { enter(&mut t, B, now).unwrap(); }
    for now in 10..1000 {
        let gone = enter(&mut t, A, now).unwrap();
        if now >= 10 + 32 {
            let g = gone.unwrap();
            assert_eq!((g.holder, g.last), (A, now - 32), "its own oldest");
        }
    }
    assert_eq!((count(&t, A), count(&t, B)), (32, 10));
    // With all of them answered there is nothing to give up, for this holder only.
    for r in t.iter_mut() { r.assured = true; }
    assert_eq!(enter(&mut t, A, 2000), Err(()));
    assert_eq!(enter(&mut t, B, 2000), Ok(None));
}

/// One outside host with all the answered connections it can have leaves room for the others.
#[test]
fn an_outside_host_has_an_eighth() {
    let mut t = Vec::new();
    for now in 0..8 { assert_eq!(enter(&mut t, from(1), now), Ok(None)); }
    assert_eq!(enter(&mut t, from(1), 8).unwrap().unwrap().last, 0);
    for r in t.iter_mut() { r.assured = true; }
    for now in 10..100 { assert_eq!(enter(&mut t, from(1), now), Err(())); }
    for n in 2..26 { assert_eq!(enter(&mut t, from(n), 100), Ok(None)); }
    // One closed: its place is taken again.
    t[0].assured = false;
    assert!(enter(&mut t, from(1), 200).unwrap().is_some());
    assert_eq!(count(&t, from(1)), 8);
}

/// A table full of unanswered flows still takes a new one; the holder with the most gives way.
#[test]
fn a_full_table_takes_new_flows() {
    let mut t = Vec::new();
    for now in 0..4 { enter(&mut t, C, now).unwrap(); }
    for now in 4..32 { enter(&mut t, A, now).unwrap(); }
    for now in 32..64 { enter(&mut t, B, now).unwrap(); }
    for r in t.iter_mut().filter(|r| r.holder == C) { r.assured = true; }
    let g = enter(&mut t, Holder::Port(4), 100).unwrap().expect("full");
    assert_eq!((g.holder, g.last), (B, 32));
    for now in 101..140 { assert_ne!(enter(&mut t, Holder::Port(4), now).unwrap().unwrap().holder, C); }
    assert_eq!(count(&t, C), 4, "answered flows stay");
    for r in t.iter_mut() { r.assured = true; }
    assert_eq!(enter(&mut t, Holder::Port(5), 200), Err(()));
}

/// Flows from outside, each from another address, leave half of the table to the containers and
/// never take the place of a container's flow.
#[test]
fn flows_from_outside_have_half() {
    let mut t = Vec::new();
    enter(&mut t, from(1), 0).unwrap();
    t[0].assured = true;
    for now in 1..5000u64 { enter(&mut t, from(now as u32 * 77 + 1), now).unwrap(); }
    assert_eq!((t.len(), count(&t, from(1))), (32, 1));
    for now in 5000..5032 { assert_eq!(enter(&mut t, A, now), Ok(None)); }
    for now in 6000..7000 {
        assert!(matches!(enter(&mut t, from(now as u32 * 77), now), Ok(Some(Row { holder: Holder::Out4(_), .. }))));
    }
    assert_eq!((count(&t, A), count(&t, from(1))), (32, 1));
    // Containers have the whole table: nothing from outside to give up, and theirs stay.
    let mut t: Vec<Row> = (0..64).map(|i| Row { holder: if i < 32 { A } else { B }, assured: false, last: i }).collect();
    assert_eq!(enter(&mut t, from(9), 100), Err(()));
}

/// Another host's unanswered flow outlives many of one host, and most of a crowd.
#[test]
fn an_unanswered_flow_of_another_host_stays() {
    let mut t = Vec::new();
    for h in 1..5 { for now in 0..7 { enter(&mut t, from(h), 10 + now).unwrap(); } }
    for h in 5..9 { enter(&mut t, from(h), 1).unwrap(); }
    assert_eq!(t.len(), 32);
    for now in 100..108 {
        let g = enter(&mut t, from(100), now).unwrap().expect("half is full");
        assert!([1, 2, 3, 4, 100].iter().any(|&h| g.holder == from(h)), "one of those with the most");
    }
    for h in 5..9 { assert_eq!(count(&t, from(h)), 1, "the oldest, but the only one of its host"); }
}

#[test]
fn who_holds_a_flow() {
    let v6 = |net: u8, host: u8| { let mut a = [0x20u8; 16]; a[7] = net; a[15] = host; a };
    assert_eq!(Holder::out6(&v6(1, 1)), Holder::out6(&v6(1, 2)), "one IPv6 network");
    assert_ne!(Holder::out6(&v6(1, 1)), Holder::out6(&v6(2, 1)));
    assert!(CT_CAP <= u16::MAX as usize, "what `room` counts with");
}

/// A TCP connection stays between the handshake and the end, whenever it was answered.
#[test]
fn which_connections_stay() {
    for (replied, tst, want) in [(true, 0, false), (true, 1, false), (true, 2, true), (true, 3, true), (true, 4, false), (false, 2, false)] {
        assert_eq!(assured(6, replied, tst, Talk::new(0)), want, "{replied} {tst}");
    }
}

/// `packets`: (milliseconds after the first one, from the opener).
fn talk(packets: &[(u64, bool)]) -> Talk {
    let start = 77_000_000_000;
    let mut t = Talk::new(start);
    t.packet(start, true);
    for &(ms, opener) in packets { t.packet(start + ms * 1_000_000, opener); }
    t
}

/// A UDP flow stays once both sides still send after two seconds; an echo never does.
#[test]
fn which_other_flows_stay() {
    for (packets, want) in [
        (&[][..], false),
        (&[(1, false)], false),
        (&[(1, false), (1000, true), (1999, false)], false),
        (&[(1, false), (2000, true)], false),
        (&[(1, false), (5000, false)], false),
        (&[(2000, false), (2001, true)], true),
        (&[(1, false), (2500, true), (90_000, false)], true),
    ] {
        assert_eq!(assured(17, true, 0, talk(packets)), want, "{packets:?}");
        for echo in [1, 58] { assert!(!assured(echo, true, 0, talk(packets))); }
    }
}

/// Answered queries, each a flow of its own, take the place of each other and refuse nobody.
#[test]
fn answered_queries_do_not_fill_a_share() {
    for (holder, share) in [(A, 32), (from(1), 8)] {
        let mut t = Vec::new();
        for now in 0..500 {
            enter(&mut t, holder, now).unwrap();
            t.last_mut().unwrap().assured = assured(17, true, 0, talk(&[(1, false)]));
        }
        assert_eq!(count(&t, holder), share);
    }
}
