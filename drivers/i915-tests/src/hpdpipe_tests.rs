//! Lane hpdpipe: policy for lit extra pipes whose sink is gone (lastclose / unplug
//! sweep), the resume restore decision, the EDID signature, and the bounded DP
//! disable against a sink that no longer answers.

use crate::disphw::{DispHw, Guard, Pw};
use crate::dp::*;
use crate::dp_train::*;
use crate::extpipe::*;
use crate::sim::*;
use crate::sim_sink::*;

fn req(pipe: u32, port: u32, t: Timing) -> HdmiReq {
    HdmiReq { pipe, port, t, dvi: false, level: None, iboost: None, lane_rev: false, surf: 0x4000_0000 + 0x0100_0000 * pipe, pitch: t.hd * 4,
              max_tmds_khz: 0, cdclk_khz: 337_500, wide: true }
}

#[test]
fn dead_pipes_only_the_disconnected() {
    let up = |c: usize| c == 0x101;
    assert_eq!(dead_pipes([None, None], &up), [false, false]);
    assert_eq!(dead_pipes([Some(0x101), Some(0x102)], &up), [false, true], "the live sink stays");
    assert_eq!(dead_pipes([Some(0x100), Some(0x101)], &up), [true, false]);
    assert_eq!(dead_pipes([Some(0x100), None], &|_| false), [true, false]);
}

#[test]
fn restore_needs_the_same_sink() {
    let s = sig_of(b"edid-a");
    assert_ne!(s, sig_of(b"edid-b"));
    assert_eq!(s, sig_of(b"edid-a"));
    let saved = [Some((0x101, s)), Some((0x102, s))];
    // B: same sink back. C: swapped monitor during sleep.
    let now = |c: usize| match c { 0x101 => Some((true, s)), 0x102 => Some((true, sig_of(b"other"))), _ => None };
    assert_eq!(restore_pipes(saved, &now), [true, false]);
    // unplugged during sleep, unknown connector, nothing saved
    assert_eq!(restore_pipes(saved, &|_| Some((false, s))), [false, false]);
    assert_eq!(restore_pipes(saved, &|_| None), [false, false]);
    assert_eq!(restore_pipes([None, None], &now), [false, false]);
}

/// A sink that stopped answering (cable pulled): counts the AUX attempts.
struct Dead(std::rc::Rc<std::cell::Cell<u32>>);
// SimHw holds `Box<dyn AuxSink>` which is `Send`; the counter is only touched on one thread in this test.
unsafe impl Send for Dead {}
impl AuxSink for Dead {
    fn xfer(&mut self, _r: &dyn Fn(u32) -> u32, _tx: &[u8], _rx: &mut [u8; 20]) -> Result<usize, &'static str> { self.0.set(self.0.get() + 1); Err("timeout") }
}

/// Enable a DP pipe, optionally unplug the sink, disable: (disable time in us, AUX attempts after the unplug).
fn disable_time(gone: bool) -> (u64, u32) {
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let s = SimSink::new(1, HBR2, 4);
    let mut b = [0u8; 16];
    b.copy_from_slice(&s.dpcd[..16]);
    sim.set_sink(1, Box::new(s.into_handle()));
    let cfg = DpCfg { ch: 1, caps: DpCaps::parse(&b), force_rate: 0, force_lanes: 0, tps3: true, normal_late: false, devid: 0x5917 };
    let mut x = ExtPipes::new();
    x.enable_dp(&g, req(1, 1, Timing::M1080), cfg).unwrap();
    let n = std::rc::Rc::new(std::cell::Cell::new(0));
    if gone { sim.set_sink(1, Box::new(Dead(n.clone()))); }
    let t0 = sim.now_ns();
    x.disable_pipe(&g, 1);
    let us = (sim.now_ns() - t0) / 1000;
    assert!(x.ports[0].is_none());
    assert_eq!(sim.violations(), Vec::<String>::new());
    for p in [Pw::Pw2, Pw::DdiBIo, Pw::DdiCIo] { assert_eq!(sim.pw_refs(p), 0, "{:?}", p); }
    if gone { assert!(sim.logs().iter().any(|l| l.contains("SET_POWER D3 failed"))); }
    (us, n.get())
}

#[test]
fn dp_disable_with_the_sink_gone_is_bounded() {
    let (live, _) = disable_time(false);
    let (dead, tries) = disable_time(true);
    assert!(tries <= 2, "SET_POWER D3 tried {} times", tries);
    assert!(dead <= live + 5000, "dead sink added {} us (live {} us)", dead.saturating_sub(live), live);
}

#[test]
fn sweep_decides_from_the_state_under_the_lock() {
    let up = |c: usize| c == 0x101;
    // Stale view (pipe B on a dead sink) vs. the state after a new master relit it on the live one.
    let mut cur: [Option<(usize, u32)>; 2] = [Some((0x100, 1)), None];
    assert_eq!(dead_pipes([Some(0x100), None], &up), [true, false], "the pre-lock snapshot says dead");
    cur[0] = Some((0x101, 2)); // relit in between
    assert_eq!(sweep_cur(&mut cur, &|c| c.0, &up), [false, false]);
    assert_eq!(cur[0], Some((0x101, 2)), "the relit pipe stays on");
    let mut cur = [Some((0x100, 1)), Some((0x101, 1))];
    assert_eq!(sweep_cur(&mut cur, &|c| c.0, &up), [true, false]);
    assert_eq!(cur[0], None);
    assert!(cur[1].is_some());
}
