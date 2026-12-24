use crate::teardown::Teardown;

fn round(teardown: usize, gap: usize, late: usize) -> Teardown { Teardown { ok: true, teardown, gap, late: Some(late), late_fill: 0 } }

#[test]
fn a_quiet_round_passes() {
    let r = round(193, 40, 20);
    assert!(r.passes() && !r.doubtful());
}

#[test]
fn a_gap_from_a_stretch_without_ticks_is_measured_again() {
    // As on a loaded machine: 90 of the 135 ms without a tick, and 70 ms before the teardown began.
    let r = round(193, 135, 90);
    assert!(!r.passes() && r.doubtful());
}

#[test]
fn a_gap_while_the_ticks_came_fails_at_once() {
    for late in [0, 20] {
        let r = round(193, 135, late);
        assert!(!r.passes() && !r.doubtful(), "late {late}");
    }
}

#[test]
fn a_teardown_that_holds_its_cpu_fails_at_once() {
    let r = round(900, 880, 870);
    assert!(!r.passes() && !r.doubtful());
    // The gap alone is within the limit.
    assert!(!round(900, 300, 260).passes() && !round(900, 300, 260).doubtful());
}

#[test]
fn a_failed_victim_is_never_doubtful() {
    let r = Teardown { ok: false, ..round(193, 135, 90) };
    assert!(!r.passes() && !r.doubtful());
}

#[test]
fn the_line_has_the_numbers_and_their_limits() {
    let line = |r: Teardown| { let mut b = [0u8; 101]; let n = r.why(&mut b); String::from_utf8(b[..n].to_vec()).unwrap() };
    assert_eq!(line(round(193, 135, 90)), "spinner gap ms 135 (limit 100), late tick ms 90 (limit 250), while filling 0");
    assert!(line(Teardown { ok: false, ..round(9, 1, 0) }).starts_with("the victim failed; spinner gap ms 1 (limit 100)"));
    assert!(line(Teardown { ok: false, ..round(usize::MAX, usize::MAX, usize::MAX) }).len() == 100);
}
