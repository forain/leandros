//! DP short-pulse policy (lane hpddp): SINK_COUNT change counts as a long
//! pulse, link loss retrains, branch device with no sink is disconnected.

use crate::dp_irq::*;
use crate::sim::*;
use crate::sim_sink::*;

fn good(sc: u8) -> [u8; SERVICE_LEN] { [sc, 0, 0x77, 0x77, 1, 0] }

#[test]
fn sink_count_decode() {
    assert_eq!(sink_count(0), 0);
    assert_eq!(sink_count(1), 1);
    assert_eq!(sink_count(0x83), 0x43);
    assert_eq!(sink_count(0x40), 0); // reserved bit 6 ignored
}

#[test]
fn branch_with_no_sink_is_disconnected() {
    assert!(branch_disconnected(1, 0));
    assert!(!branch_disconnected(1, 1));
    assert!(!branch_disconnected(0, 0)); // plain sink: SINK_COUNT 0 is not a branch
    assert!(!branch_disconnected(1, 0x80)); // bit 7 is the MSB of the count
}

#[test]
fn sink_count_change_is_a_long_pulse() {
    let d = short_pulse(Some(1), &good(0), 4);
    assert_eq!(d.pulse, Pulse::FullDetect);
    assert_eq!(d.sink_count, 0);
    assert_eq!(short_pulse(Some(0), &good(1), 0).pulse, Pulse::FullDetect);
    // Change wins over a bad link.
    assert_eq!(short_pulse(Some(1), &[0, 0, 0, 0, 0, 0], 4).pulse, Pulse::FullDetect);
}

#[test]
fn unchanged_count_judges_the_link() {
    assert_eq!(short_pulse(Some(1), &good(1), 4).pulse, Pulse::Ignore);
    assert_eq!(short_pulse(Some(1), &[1, 0, 0x77, 0x07, 1, 0], 4).pulse, Pulse::Retrain); // lane 3 lost
    assert_eq!(short_pulse(Some(1), &[1, 0, 0x77, 0x77, 0, 0], 4).pulse, Pulse::Retrain); // align lost
    assert_eq!(short_pulse(Some(1), &[1, 0, 0, 0, 0, 0], 0).pulse, Pulse::Ignore); // link not up: not judged
    assert_eq!(short_pulse(Some(1), &[1, 0, 0x77, 0x00, 1, 0], 2).pulse, Pulse::Ignore); // only 2 lanes in use
}

#[test]
fn first_probe_claims_no_change() {
    assert_eq!(short_pulse(None, &good(0), 0).pulse, Pulse::Ignore);
}

#[test]
fn irq_vector_is_acked() {
    let mut st = good(1);
    st[1] = 0x04 | 0x40;
    assert_eq!(short_pulse(Some(1), &st, 4).ack, 0x44);
    assert_eq!(short_pulse(Some(1), &good(1), 4).ack, 0);
}

#[test]
fn sim_sink_branch_over_aux() {
    let sim = SimHw::new();
    let mut s = SimSink::new(1, 0x14, 4);
    s.set_branch(1);
    let h = s.into_handle();
    sim.set_sink(1, Box::new(h.clone()));
    assert!(h.borrow().dpcd[5] & 1 != 0);
    let regs = |_: u32| 0u32;
    let rd = |h: &SinkHandle| {
        let mut rx = [0u8; 20];
        let mut sk = h.clone();
        use crate::sim::AuxSink;
        sk.xfer(&regs, &[0x90, 0x02, 0x00, 5], &mut rx).unwrap();
        let mut st = [0u8; SERVICE_LEN];
        st.copy_from_slice(&rx[1..7]);
        st
    };
    assert_eq!(rd(&h)[0], 1);
    h.borrow_mut().set_sink_count(0);
    let st = rd(&h);
    assert_eq!(short_pulse(Some(1), &st, 0).pulse, Pulse::FullDetect);
    assert!(branch_disconnected(h.borrow().dpcd[5], st[0]));
}
