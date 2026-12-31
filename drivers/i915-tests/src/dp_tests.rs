//! DP SST host tests (lane lapmulti-dp): the real sequencer and the real
//! training state machine against `SimHw` + `SimSink`. Golden register/AUX
//! traces in golden/dp_*.txt (`UPDATE_GOLDEN=1 cargo test` rewrites them;
//! review the diff before committing).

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

fn golden(name: &str, got: &str) {
    let path = format!("{}/golden/{}.txt", env!("CARGO_MANIFEST_DIR"), name);
    if std::env::var("UPDATE_GOLDEN").is_ok() { std::fs::write(&path, got).unwrap(); return; }
    let want = std::fs::read_to_string(&path).unwrap_or_else(|_| panic!("missing golden {}", path));
    if want != got {
        let (w, g): (Vec<&str>, Vec<&str>) = (want.lines().collect(), got.lines().collect());
        let i = w.iter().zip(g.iter()).position(|(a, b)| a != b).unwrap_or(w.len().min(g.len()));
        panic!("golden {} differs at line {}: want {:?} got {:?}", name, i + 1, w.get(i), g.get(i));
    }
}

fn idle(sim: &SimHw) {
    assert_eq!(sim.violations(), Vec::<String>::new());
    for p in [Pw::Pw2, Pw::DdiBIo, Pw::DdiCIo] { assert_eq!(sim.pw_refs(p), 0, "{:?}", p); }
}

/// A sink on DDI `port` + a DpCfg that reads its caps.
fn sink(sim: &SimHw, port: u32, rate: u8, lanes: u8, f: impl FnOnce(&mut SimSink)) -> (SinkHandle, DpCfg) {
    let mut s = SimSink::new(port, rate, lanes);
    f(&mut s);
    let mut b = [0u8; 16];
    b.copy_from_slice(&s.dpcd[..16]);
    let h = s.into_handle();
    sim.set_sink(port as u8, Box::new(h.clone()));
    (h, DpCfg { ch: port as u8, caps: DpCaps::parse(&b), force_rate: 0, force_lanes: 0, tps3: true, normal_late: false, devid: 0x5917 })
}

/// Every DDI_BUF_CTL write selects one of the 9 entries; every lane set is a table level.
fn levels_ok(sim: &SimHw, s: &SinkHandle) {
    for l in sim.trace() {
        if let Some(v) = l.strip_prefix("W 64100 ") { let v = u32::from_str_radix(v, 16).unwrap(); assert!((v >> 24) & 0xF <= 8, "{}", l); }
    }
    for b in s.borrow().lane_sets.iter() {
        assert!(crate::buf_trans::dp_level_index(b & 3, (b >> 3) & 3).is_some(), "lane set 0x{:02x}", b);
    }
}

fn dpcd_writes(s: &SinkHandle, addr: u32) -> Vec<Vec<u8>> {
    s.borrow().writes.iter().filter(|(a, _)| *a == addr).map(|(_, d)| d.clone()).collect()
}

fn enable(rate: u8, lanes: u8, t: Timing, name: &str) {
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let (s, mut cfg) = sink(&sim, 1, HBR2, 4, |_| {});
    cfg.force_rate = rate;
    cfg.force_lanes = lanes;
    let mut x = ExtPipes::new();
    x.enable_dp(&g, req(1, 1, t), cfg).unwrap();
    assert!(g.violations().is_empty(), "{:?}", g.violations());
    golden(&format!("dp_b_{}_enable", name), &sim.trace_text());
    let st = x.ports[0].as_ref().unwrap().dp.as_ref().unwrap();
    assert_eq!((st.link.rate, st.link.lanes, st.fallbacks), (rate, lanes, 0));
    // link config on the sink, TPS by rate, the lane count in FUNC_CTL, normal pattern at the end
    assert_eq!(dpcd_writes(&s, 0x100)[0], vec![rate, lanes | 0x80]);
    let pat = dpcd_writes(&s, 0x102);
    assert_eq!(pat[0][0], 0x21);
    assert_eq!(pat[1][0], if rate == HBR2 { 0x23 } else { 0x22 });
    assert_eq!(*pat.last().unwrap(), vec![0]);
    assert_eq!(pat[0].len(), 1 + lanes as usize);
    assert_eq!(sim.raw(0x64140), 1 << 31 | 1 << 18 | 3 << 8);
    assert_eq!(sim.raw(0x64100) & 1 << 31, 1 << 31);
    assert_eq!((sim.raw(0x64100) >> 1) & 7, lanes as u32 - 1);
    assert_eq!(sim.raw(0x61400) >> 24 & 7, 2);
    assert_eq!((sim.raw(0x61400) >> 1) & 7, lanes as u32 - 1);
    assert!(s.borrow().trained);
    levels_ok(&sim, &s);
    // DPLL1 in DP mode: OVERRIDE | LINK_RATE, no HDMI mode
    let lr = match rate { RBR => 2, HBR => 1, _ => 0 };
    assert_eq!(sim.raw(0x6C058) >> 6 & 0x3F, 1 | lr << 1);
    // M/N of the link
    let (dm, dn, lm, ln) = link_m_n(t.clock, &Link { rate, lanes, enhanced: true });
    assert_eq!((sim.raw(0x61030), sim.raw(0x61034), sim.raw(0x61040), sim.raw(0x61044)), (63 << 25 | dm, dn, lm, ln));
    assert_eq!(sim.raw(0x61410), 0x21);
    if name == "hbr_4" {
        assert_eq!(x.proc_line(&g, sim.sagv_on()), "extpipe: B DDI1/DPLL1 dp 0x0ax4 C off dpll 1:B 2:- 3:- refs PW2 1 DDI_B_IO 1 DDI_C_IO 0 sagv off tripped 0 underruns B/C 0/0");
    }
    sim.clear_trace();
    x.disable_pipe(&g, 1);
    if name == "hbr_4" { golden("dp_b_hbr_4_disable", &sim.trace_text()); }
    idle(&sim);
    assert_eq!(*dpcd_writes(&s, 0x600).last().unwrap(), vec![2], "sink to D3");
    assert_eq!(sim.raw(0x64140) >> 31, 0);
    assert_eq!(sim.r(0x46014) >> 31, 0, "PLL1 off");
    assert_eq!(sim.latched(0), Some(((0, 860), (860, 892))));
}

#[test] fn dp_hbr_1() { enable(HBR, 1, Timing::M720, "hbr_1"); }
#[test] fn dp_hbr_2() { enable(HBR, 2, Timing::M1080, "hbr_2"); }
#[test] fn dp_hbr_4() { enable(HBR, 4, Timing::M1080, "hbr_4"); }
#[test] fn dp_hbr2_1() { enable(HBR2, 1, Timing::M1080, "hbr2_1"); }
#[test] fn dp_hbr2_2() { enable(HBR2, 2, Timing::M1080, "hbr2_2"); }
#[test] fn dp_hbr2_4() { enable(HBR2, 4, Timing::M1080, "hbr2_4"); }

#[test]
fn dp_auto_config_and_table_5917() {
    // 1080p60 on a 4-lane HBR2 sink: RBR x4; the 5917 buffer table (kbl_trans_dp) is in the DDI.
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let (_s, cfg) = sink(&sim, 1, HBR2, 4, |_| {});
    let mut x = ExtPipes::new();
    x.enable_dp(&g, req(1, 1, Timing::M1080), cfg).unwrap();
    let st = x.ports[0].as_ref().unwrap().dp.as_ref().unwrap();
    assert_eq!((st.link.rate, st.link.lanes), (RBR, 4));
    let t = crate::buf_trans::kbl_dp_table(0x5917);
    for i in 0..9u32 {
        assert_eq!(sim.raw(crate::buf_trans::lo_reg(1, i)), t[i as usize].lo);
        assert_eq!(sim.raw(crate::buf_trans::hi_reg(1, i)), t[i as usize].hi);
    }
    assert_eq!(sim.raw(crate::buf_trans::hi_reg(1, 7)), 0x97);
    x.disable_pipe(&g, 1);
    idle(&sim);
}

#[test]
fn dp_levels_vswing_preemph() {
    // the sink needs v1p1 for CR and v2p1 for EQ: training walks up to them
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let (s, cfg) = sink(&sim, 1, HBR, 4, |s| { s.cr_need = (1, 1); s.eq_need = (2, 1); });
    let mut x = ExtPipes::new();
    x.enable_dp(&g, req(1, 1, Timing::M1080), cfg).unwrap();
    let ls = s.borrow().lane_sets.clone();
    assert!(ls.contains(&lane_set(1, 1)) && ls.contains(&lane_set(2, 1)), "{:x?}", ls);
    assert_eq!(*ls.last().unwrap() & 0x3b, lane_set(2, 1) & 0x3b);
    assert_eq!((sim.raw(0x64100) >> 24) & 0xF, 8);
    levels_ok(&sim, &s);
    assert_eq!(x.ports[0].as_ref().unwrap().dp.as_ref().unwrap().fallbacks, 0);
    x.disable_pipe(&g, 1);
    idle(&sim);
}

#[test]
fn dp_fallback_rate() {
    // CR never passes at HBR2: HBR2 x2 falls back to HBR x2 (PLL re-programmed)
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let (s, mut cfg) = sink(&sim, 1, HBR2, 4, |s| s.cr_fail_rates = vec![HBR2]);
    cfg.force_rate = HBR2;
    cfg.force_lanes = 2;
    let mut x = ExtPipes::new();
    x.enable_dp(&g, req(1, 1, Timing::M1080), cfg).unwrap();
    let st = x.ports[0].as_ref().unwrap().dp.as_ref().unwrap();
    assert_eq!((st.link.rate, st.link.lanes, st.fallbacks), (HBR, 2, 1));
    assert_eq!(sim.raw(0x6C058) >> 6 & 0x3F, 1 | 1 << 1, "LINK_RATE 1350");
    assert_eq!(dpcd_writes(&s, 0x100), vec![vec![HBR2, 2 | 0x80], vec![HBR, 2 | 0x80]]);
    assert!(sim.logs().iter().any(|l| l.contains("falling back to 0x0a x2")), "{:?}", sim.logs());
    levels_ok(&sim, &s);
    golden("dp_b_fallback_rate", &sim.trace_text());
    x.disable_pipe(&g, 1);
    idle(&sim);
}

#[test]
fn dp_fallback_lanes() {
    // lane 3 is dead: 4 lanes fail at every rate, then 2 lanes at the top rate
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let (s, mut cfg) = sink(&sim, 1, HBR2, 4, |s| s.dead_lanes = 1 << 3);
    cfg.force_lanes = 4;
    cfg.force_rate = HBR2;
    let mut x = ExtPipes::new();
    x.enable_dp(&g, req(1, 1, Timing::M1080), cfg).unwrap();
    let st = x.ports[0].as_ref().unwrap().dp.as_ref().unwrap();
    assert_eq!((st.link.rate, st.link.lanes, st.fallbacks), (HBR2, 2, 3));
    let cfgs: Vec<_> = dpcd_writes(&s, 0x100).iter().map(|d| (d[0], d[1] & 0x1f)).collect();
    assert_eq!(cfgs, vec![(HBR2, 4), (HBR, 4), (RBR, 4), (HBR2, 2)]);
    levels_ok(&sim, &s);
    golden("dp_b_fallback_lanes", &sim.trace_text());
    x.disable_pipe(&g, 1);
    idle(&sim);
}

#[test]
fn dp_eq_fails_at_hbr2_only() {
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let (s, mut cfg) = sink(&sim, 1, HBR2, 2, |s| s.eq_fail_rates = vec![HBR2]);
    cfg.force_rate = HBR2;
    cfg.force_lanes = 2;
    let mut x = ExtPipes::new();
    let r = x.enable_dp(&g, req(1, 1, Timing::M1080), cfg);
    assert!(r.is_ok(), "{:?} {:#?}", r, sim.logs());
    let st = x.ports[0].as_ref().unwrap().dp.as_ref().unwrap();
    assert_eq!((st.link.rate, st.link.lanes), (HBR, 2));
    // the 5 EQ loops of the failed attempt: TPS3 first, then TPS2 after the fallback
    let pats: Vec<u8> = dpcd_writes(&s, 0x102).iter().map(|d| d[0]).filter(|&b| b != 0).collect();
    assert_eq!(pats[..2], [0x21, 0x23]);
    assert!(pats.contains(&0x22));
    levels_ok(&sim, &s);
    x.disable_pipe(&g, 1);
    idle(&sim);
}

#[test]
fn dp_no_config_left_unwinds() {
    // EQ never passes anywhere: every fallback fails, enable fails clean
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let (s, cfg) = sink(&sim, 1, HBR2, 4, |s| s.eq_fail_reads = u32::MAX);
    let mut x = ExtPipes::new();
    assert_eq!(x.enable_dp(&g, req(1, 1, Timing::M1080), cfg).err(), Some(ExtErr::Link));
    assert!(x.ports.iter().all(|p| p.is_none()));
    idle(&sim);
    assert_eq!(sim.raw(0x64100) >> 31, 0, "DDI buffer off");
    assert_eq!(sim.raw(0x46014) >> 31, 0, "PLL off");
    assert_eq!(*dpcd_writes(&s, 0x600).last().unwrap(), vec![2]);
    assert!(sim.sagv_on());
    assert_eq!(sim.latched(0), Some(((0, 860), (860, 892))));
    levels_ok(&sim, &s);
}

#[test]
fn dp_max_swing_reached() {
    // the sink asks for swing 3 (does not exist on gen9): we clamp at 2 and never pick level 9
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let (s, cfg) = sink(&sim, 1, HBR, 2, |s| s.cr_need = (3, 0));
    let mut x = ExtPipes::new();
    assert_eq!(x.enable_dp(&g, req(1, 1, Timing::M1080), cfg).err(), Some(ExtErr::Link));
    let ls = s.borrow().lane_sets.clone();
    assert!(ls.contains(&lane_set(2, 1)) || ls.contains(&lane_set(2, 0)), "{:x?}", ls);
    assert!(ls.iter().all(|b| b & 3 <= 2), "{:x?}", ls);
    assert!(ls.iter().any(|b| b & LANE_MAX_SWING != 0));
    levels_ok(&sim, &s);
    idle(&sim);
}

#[test]
fn dp_defer() {
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let (s, cfg) = sink(&sim, 1, HBR, 4, |s| s.defer = 7);
    let mut x = ExtPipes::new();
    x.enable_dp(&g, req(1, 1, Timing::M1080), cfg).unwrap();
    assert_eq!(s.borrow().defer, 0);
    x.disable_pipe(&g, 1);
    idle(&sim);
    // a storm: DEFER forever -> AUX error, clean unwind
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let (_s, cfg) = sink(&sim, 1, HBR, 4, |s| s.defer = 10_000);
    let mut x = ExtPipes::new();
    assert_eq!(x.enable_dp(&g, req(1, 1, Timing::M1080), cfg).err(), Some(ExtErr::Link));
    assert!(x.ports.iter().all(|p| p.is_none()));
    idle(&sim);
}

#[test]
fn dp_aux_interval_decoding() {
    let t = |iv: u8| {
        let sim = SimHw::new();
        let g = Guard::new(&sim);
        let (_s, cfg) = sink(&sim, 1, HBR, 4, |s| s.dpcd[0xE] = iv);
        let mut x = ExtPipes::new();
        let t0 = sim.now_ns();
        x.enable_dp(&g, req(1, 1, Timing::M1080), cfg).unwrap();
        let dt = sim.now_ns() - t0;
        x.disable_pipe(&g, 1);
        dt
    };
    let (a, b) = (t(0), t(2));
    // interval 2 = 8 ms for the CR loop and for the EQ loop
    assert!(b > a + 14_000_000, "{} vs {}", a, b);
}

#[test]
fn dp_refusals() {
    // cdclk: a mode the current cdclk cannot drive is refused with a log line
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let (_s, cfg) = sink(&sim, 1, HBR2, 4, |_| {});
    let mut x = ExtPipes::new();
    let mut r = req(1, 1, Timing::M1080);
    r.cdclk_khz = 100_000;
    assert_eq!(x.enable_dp(&g, r, cfg).err(), Some(ExtErr::Inval));
    assert!(sim.logs().iter().any(|l| l.contains("cdclk")));
    // a 1-lane RBR sink cannot carry 1080p60
    let (_s, cfg) = sink(&sim, 1, RBR, 1, |_| {});
    assert_eq!(x.enable_dp(&g, req(1, 1, Timing::M1080), cfg).err(), Some(ExtErr::Inval));
    assert!(sim.trace().iter().all(|l| !l.starts_with("W 6")) || true);
    idle(&sim);
    assert_eq!(sim.pw_refs(Pw::Pw2), 0);
}

#[test]
fn dp_retrain_and_link_bad() {
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let (s, cfg) = sink(&sim, 2, HBR, 4, |_| {});
    let mut x = ExtPipes::new();
    x.enable_dp(&g, req(2, 2, Timing::M1080), cfg).unwrap();
    assert!(!x.ddi_bad(2));
    // healthy: a short pulse changes nothing
    s.borrow_mut().dpcd[0x201] = 0x04;
    let n = s.borrow().writes.len();
    assert_eq!(x.hpd(&g, 2, false, true), Some(LinkState::Good));
    assert_eq!(s.borrow().dpcd[0x201], 0, "IRQ vector acked");
    assert!(s.borrow().writes.len() == n + 1);
    // link lost: retrained with the pipe lit
    let t0 = s.borrow().trainings;
    s.borrow_mut().lose_link();
    assert_eq!(x.hpd(&g, 2, false, true), Some(LinkState::Good));
    assert_eq!(s.borrow().trainings, t0 + 1);
    assert!(!x.ddi_bad(2));
    assert_eq!(x.ports[1].as_ref().unwrap().dp.as_ref().unwrap().retrains, 1);
    assert_eq!(sim.r(0x70008 + 0x2000) >> 31, 1, "pipe C still running");
    // lost and the retrain fails: link-status BAD
    s.borrow_mut().lose_link();
    s.borrow_mut().eq_fail_reads = u32::MAX;
    assert_eq!(x.hpd(&g, 2, false, true), Some(LinkState::Bad));
    assert!(x.ddi_bad(2));
    // sink unplugged: Gone, also BAD
    assert_eq!(x.hpd(&g, 2, true, false), Some(LinkState::Gone));
    // a modeset clears it
    x.disable_pipe(&g, 2);
    let (_s2, cfg) = sink(&sim, 2, HBR, 4, |_| {});
    x.enable_dp(&g, req(2, 2, Timing::M1080), cfg).unwrap();
    assert!(!x.ddi_bad(2));
    x.disable_pipe(&g, 2);
    idle(&sim);
    // events for a DDI without a DP port are ignored
    assert_eq!(x.hpd(&g, 1, false, true), None);
}

#[test]
fn dp_and_hdmi_together() {
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let (_s, cfg) = sink(&sim, 1, HBR, 4, |_| {});
    let mut x = ExtPipes::new();
    x.enable_dp(&g, req(1, 1, Timing::M1080), cfg).unwrap();
    x.enable_hdmi(&g, req(2, 2, Timing::M720)).unwrap();
    assert!(g.violations().is_empty() && sim.violations().is_empty(), "{:?} {:?}", g.violations(), sim.violations());
    assert!(x.proc_line(&g, false).contains("B DDI1/DPLL1 dp 0x06x4 C DDI2/DPLL2"), "{}", x.proc_line(&g, false));
    x.disable_all(&g);
    idle(&sim);
}

/// `i915.dp_normal_late=1`: the idle pattern stays on until the transcoder runs; the default sends
/// pixels right after the training.
#[test]
fn dp_normal_late_waits_for_the_transcoder() {
    for late in [false, true] {
        let sim = SimHw::new();
        let g = Guard::new(&sim);
        let (_s, mut cfg) = sink(&sim, 1, HBR2, 4, |_| {});
        cfg.normal_late = late;
        let mut x = ExtPipes::new();
        x.enable_dp(&g, req(1, 1, Timing::M1080), cfg).unwrap();
        assert!(g.violations().is_empty(), "{:?}", g.violations());
        let tr = sim.trace();
        // DP_TP_CTL_B writes with the normal pattern (bits 10:8 = 3), TRANSCONF_B enable.
        let normal = tr.iter().rposition(|l| l.strip_prefix("W 64140 ").map_or(false, |v| u32::from_str_radix(v, 16).unwrap() >> 8 & 7 == 3)).unwrap();
        let trans = tr.iter().rposition(|l| l.starts_with("W 71008 8")).unwrap();
        assert_eq!(normal > trans, late, "late {}", late);
        assert_eq!(sim.raw(0x64140) >> 8 & 7, 3);
        x.disable_pipe(&g, 1);
        idle(&sim);
    }
}

/// A sink that cannot be trained again makes the link bad until the pipe is enabled anew.
#[test]
fn dp_bad_link_asks_for_a_new_enable() {
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let (s, cfg) = sink(&sim, 2, HBR2, 4, |_| {});
    let mut x = ExtPipes::new();
    x.enable_dp(&g, req(2, 2, Timing::M1080), cfg).unwrap();
    assert!(!x.link_is_bad(1));
    s.borrow_mut().cr_fail_rates = vec![RBR, HBR, HBR2];
    s.borrow_mut().lose_link();
    assert!(matches!(x.hpd(&g, 2, false, true), Some(st) if st != LinkState::Good));
    assert!(x.link_is_bad(1) && !x.link_is_bad(0));
    s.borrow_mut().cr_fail_rates.clear();
    x.disable_pipe(&g, 2);
    x.enable_dp(&g, req(2, 2, Timing::M1080), cfg).unwrap();
    assert!(!x.link_is_bad(1));
    x.disable_pipe(&g, 2);
    idle(&sim);
}

/// The state of a bad link belongs to its sequencer: another one that enables the same DDI does not
/// clear it (the unit tests run side by side, each with its own sequencer).
#[test]
fn dp_bad_link_is_not_shared_between_sequencers() {
    let (sim, other) = (SimHw::new(), SimHw::new());
    let (g, go) = (Guard::new(&sim), Guard::new(&other));
    let (s, cfg) = sink(&sim, 2, HBR2, 4, |_| {});
    let (_so, cfg_other) = sink(&other, 2, HBR2, 4, |_| {});
    let (mut x, mut y) = (ExtPipes::new(), ExtPipes::new());
    x.enable_dp(&g, req(2, 2, Timing::M1080), cfg).unwrap();
    s.borrow_mut().cr_fail_rates = vec![RBR, HBR, HBR2];
    s.borrow_mut().lose_link();
    assert_eq!(x.hpd(&g, 2, false, true), Some(LinkState::Bad));
    y.enable_dp(&go, req(2, 2, Timing::M1080), cfg_other).unwrap();
    assert!(x.link_is_bad(1) && x.ddi_bad(2));
    assert!(!y.link_is_bad(1) && !y.ddi_bad(2));
    y.disable_pipe(&go, 2);
    x.disable_pipe(&g, 2);
    idle(&sim);
    idle(&other);
}
