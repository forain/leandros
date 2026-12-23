//! Golden register-write traces and invariants for the extra-pipe HDMI
//! sequencer (lane lapmulti-hdmi). `UPDATE_GOLDEN=1 cargo test` rewrites the
//! files in golden/; review the diff before committing.

use crate::disphw::{DispHw, Guard, Pw};
use crate::extpipe::*;
use crate::sim::*;

fn req(pipe: u32, port: u32, t: Timing, dvi: bool) -> HdmiReq {
    HdmiReq { pipe, port, t, dvi, level: None, iboost: None, lane_rev: false, surf: 0x4000_0000 + 0x0100_0000 * pipe, pitch: t.hd * 4,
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
    assert_eq!(sim.raw(0x45404) & 0xA0000000 & 0x80000000, 0, "PW2 request cleared");
}

#[test]
fn hdmi_b_dvi_golden() {
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let mut x = ExtPipes::new();
    x.enable_hdmi(&g, req(1, 1, Timing::M1080, true)).unwrap();
    assert!(g.violations().is_empty(), "{:?}", g.violations());
    let on = sim.trace_text();
    golden("hdmi_b_dvi_enable", &on);
    // The checked-in dry-run plan is the golden: every plan write appears in
    // the trace in the same order and with the same value.
    let r = req(1, 1, Timing::M1080, true);
    let p = crate::wrpll::calculate(r.t.clock, crate::wrpll::REF_KHZ).unwrap();
    let plan: Vec<String> = hdmi_enable_groups(&r, 1, &p, &x.ports[0].as_ref().unwrap().alloc).iter().flat_map(|gr| gr.ops.iter())
        .filter_map(|o| if let Op::W(reg, v, _) = o { Some(format!("W {:05x} {:08x}", reg, v)) } else { None }).collect();
    let mut it = on.lines();
    for want in &plan { assert!(it.any(|l| l == want), "plan write {} missing or out of order", want); }
    assert_eq!(sim.latched(0), Some(((0, 438), (438, 446))));
    assert_eq!(sim.latched(1), Some(((446, 884), (884, 892))));
    assert!(!sim.sagv_on());
    assert_eq!(x.proc_line(&g, sim.sagv_on()), "extpipe: B DDI1/DPLL1 C off dpll 1:B 2:- 3:- refs PW2 1 DDI_B_IO 1 DDI_C_IO 0 sagv off tripped 0 underruns B/C 0/0");
    sim.clear_trace();
    x.disable_pipe(&g, 1);
    golden("hdmi_b_dvi_disable", &sim.trace_text());
    idle(&sim);
    assert_eq!(sim.latched(0), Some(((0, 860), (860, 892))));
    assert!(sim.sagv_on());
    assert_eq!(sim.r(0x46014) >> 31, 0, "PLL1 off");
}

#[test]
fn hdmi_b_infoframe_golden() {
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let mut x = ExtPipes::new();
    x.enable_hdmi(&g, req(1, 1, Timing::M1080, false)).unwrap();
    golden("hdmi_b_avi_enable", &sim.trace_text());
    // DIP data: VIC 16 in PB4 = byte 7
    assert_eq!(sim.raw(0x61220 + 4) >> 24, 16);
    assert_eq!(sim.raw(0x61200) & 1 << 12, 1 << 12);
    x.disable_pipe(&g, 1);
    assert_eq!(sim.raw(0x61200) & 1 << 12, 0);
    idle(&sim);
}

#[test]
fn two_pipes_ordered_ddb_no_overlap() {
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let mut x = ExtPipes::new();
    x.enable_hdmi(&g, req(1, 1, Timing::M1080, true)).unwrap();
    let mut t = Timing::M1080;
    t.hd = 1920;
    x.enable_hdmi(&g, req(2, 2, t, true)).unwrap();
    // three equal pipes: 892 * 1920 / 5760 = 297 -> A [0,297) B [297,594) C [594,892)
    assert_eq!(sim.latched(0).unwrap().0, (0, 289));
    assert_eq!(sim.latched(1).unwrap().0, (297, 586));
    assert_eq!(sim.latched(2).unwrap().0, (594, 884));
    assert_eq!(sim.violations(), Vec::<String>::new());
    assert_eq!(g.violations(), Vec::<String>::new());
    golden("hdmi_bc_enable", &sim.trace_text());
    // the two DPLLs differ and DPLL0 is untouched
    assert_ne!(x.ports[0].as_ref().unwrap().id, x.ports[1].as_ref().unwrap().id);
    assert_eq!(sim.raw(0x6C058) & 0x3F, 1);
    // B first, then C: pipe B went off while C stays lit: the DDB regrows without overlap
    x.disable_pipe(&g, 1);
    assert!(!sim.sagv_on(), "SAGV stays off while C is lit");
    x.disable_pipe(&g, 2);
    assert!(sim.sagv_on());
    idle(&sim);
    assert_eq!(sim.latched(0), Some(((0, 860), (860, 892))));
}

#[test]
fn failures_unwind_everything() {
    for (flag, err) in [(F_PLL_NOLOCK, ExtErr::PllLock), (F_TRANS_NOSTATE, ExtErr::TransState), (F_PW_NOSTATE, ExtErr::Power)] {
        let sim = SimHw::new();
        sim.fail.set(flag);
        let g = Guard::new(&sim);
        let mut x = ExtPipes::new();
        assert_eq!(x.enable_hdmi(&g, req(1, 1, Timing::M1080, false)).unwrap_err(), err);
        sim.fail.set(0);
        idle(&sim);
        assert!(x.ports.iter().all(|p| p.is_none()));
        assert_eq!(x.dplls.owner, [None; 3]);
        assert!(sim.sagv_on(), "SAGV restored after {:?}", err);
        assert_eq!(sim.latched(0), Some(((0, 860), (860, 892))), "pipe A DDB back after {:?}", err);
        assert_eq!(sim.latched(1), None);
        assert_eq!(sim.r(0x46014) >> 31, 0);
        assert_eq!(sim.r(0x6C058) & !0x3F, 0, "CTRL1 fields of DPLL1..3 cleared");
        assert_eq!(sim.r(0x6C05C) & 0x8007, 0);
        assert_eq!(sim.r(0x61008) >> 31, 0);
        assert_eq!(sim.r(0x64100) >> 31, 0);
    }
}

#[test]
fn wm_reject_writes_nothing() {
    let sim = SimHw::new();
    sim.fail.set(F_WM_NONE);
    let g = Guard::new(&sim);
    let mut x = ExtPipes::new();
    assert_eq!(x.enable_hdmi(&g, req(1, 1, Timing::M1080, true)).unwrap_err(), ExtErr::Wm);
    assert!(sim.trace().is_empty());
    assert_eq!(x.check_hdmi(&g, &req(1, 1, Timing::M1080, true)).unwrap_err(), ExtErr::Wm);
}

#[test]
fn check_rejects() {
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let mut x = ExtPipes::new();
    let mut r = req(1, 1, Timing::M1080, true);
    r.t.clock = 594_000;
    assert_eq!(x.check_hdmi(&g, &r).unwrap_err(), ExtErr::Inval, "over the TMDS limit");
    let mut r = req(1, 1, Timing::M1080, true);
    r.cdclk_khz = 100_000;
    assert_eq!(x.check_hdmi(&g, &r).unwrap_err(), ExtErr::Inval, "over cdclk");
    assert_eq!(x.check_hdmi(&g, &req(3, 1, Timing::M1080, true)).unwrap_err(), ExtErr::Inval);
    x.enable_hdmi(&g, req(1, 1, Timing::M1080, true)).unwrap();
    assert_eq!(x.check_hdmi(&g, &req(1, 2, Timing::M720, true)).unwrap_err(), ExtErr::Busy, "pipe in use");
    assert_eq!(x.check_hdmi(&g, &req(2, 1, Timing::M720, true)).unwrap_err(), ExtErr::Busy, "a DDI never drives two pipes");
    assert!(x.check_hdmi(&g, &req(2, 2, Timing::M720, true)).is_ok());
    // check predicts apply
    assert!(x.enable_hdmi(&g, req(2, 2, Timing::M720, true)).is_ok());
    x.trip(&g);
    assert!(x.tripped && x.ports.iter().all(|p| p.is_none()));
    assert_eq!(x.enable_hdmi(&g, req(1, 1, Timing::M1080, true)).unwrap_err(), ExtErr::Tripped);
    idle(&sim);
}

#[test]
fn guard_refuses_panel_registers_and_unpowered_mmio() {
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    g.w(0x70180, 0);                 // PLANE_CTL_1_A
    g.w(0x6F400, 0);                 // TRANS_DDI_FUNC_CTL_EDP
    g.w(0x64000, 0);                 // DDI_BUF_CTL_A
    g.w(0x6C058, 0);                 // DPLL_CTRL1: clears DPLL0's field
    g.w(0x45404, 1 << 31);           // power wells belong to power.rs
    g.w(0x71008, 1 << 31);           // TRANSCONF_B without PW2
    let _ = g.r(0x64100);            // DDI_BUF_CTL(B) without DDI_B_IO
    assert_eq!(g.violations().len(), 7, "{:?}", g.violations());
    assert!(sim.trace().is_empty(), "nothing reached the hardware");
    assert!(g.pw_get(Pw::Pw2));
    g.w(0x71008, 0);
    assert_eq!(g.violations().len(), 7);
    g.pw_put(Pw::Pw2);
}

#[test]
fn ddb_overlap_is_detected_by_the_simulator() {
    let sim = SimHw::new();
    sim.set_reg(0x71180, 1 << 31);
    sim.set_reg(0x7127C, crate::ddb::ddb_entry(400, 800));
    sim.w(0x7119C, 0x1000);           // B latches [400,800) while A is [0,860)
    assert_eq!(sim.violations().len(), 1, "{:?}", sim.violations());
}

#[test]
fn breaker_watches_pipe_a_underruns() {
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let mut x = ExtPipes::new();
    // Nothing lit: the watcher only follows the counter.
    assert!(!x.watch(&g, 100));
    x.enable_hdmi(&g, req(1, 1, Timing::M1080, true)).unwrap();
    assert!(!x.watch(&g, 100), "baseline is the count when the pipe went live");
    assert!(!x.watch(&g, 100 + BREAKER_UNDERRUNS - 1));
    assert!(!x.tripped);
    assert!(x.watch(&g, 100 + BREAKER_UNDERRUNS));
    assert!(x.tripped);
    assert!(x.ports[0].is_none(), "the breaker disabled the pipe");
    assert!(!x.watch(&g, 1000), "already tripped: no second trip");
    idle(&sim);
}

#[test]
fn breaker_baseline_resets_on_a_new_enable() {
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let mut x = ExtPipes::new();
    x.enable_hdmi(&g, req(1, 1, Timing::M1080, true)).unwrap();
    assert!(!x.watch(&g, 3));
    x.disable_pipe(&g, 1);
    assert!(!x.watch(&g, 50));
    x.enable_hdmi(&g, req(1, 1, Timing::M1080, true)).unwrap();
    assert!(!x.watch(&g, 50 + BREAKER_UNDERRUNS - 1));
}

#[test]
fn vbt_child_lane_reversal_and_iboost() {
    let mut c = [0u8; 0x28];
    assert_eq!(vbt_child_phy(&c), (false, None));
    c[0x17] = 1 << 1; // lane_reversal
    assert_eq!(vbt_child_phy(&c), (true, None));
    c[0x17] = 1 << 3; // iboost flag, level 0 -> 1
    c[0x25] = 0x00;
    assert_eq!(vbt_child_phy(&c), (false, Some(1)));
    c[0x25] = 0x10; // hdmi_iboost_level 1 -> 3
    assert_eq!(vbt_child_phy(&c), (false, Some(3)));
    c[0x25] = 0x20; // 2 -> 7
    assert_eq!(vbt_child_phy(&c), (false, Some(7)));
    c[0x25] = 0x30; // out of range: default table
    assert_eq!(vbt_child_phy(&c), (false, None));
    // Short child: no iboost bytes, no flags.
    assert_eq!(vbt_child_phy(&c[..0x20]), (false, None));
}

#[test]
fn lane_reversal_and_iboost_reach_the_registers() {
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let mut x = ExtPipes::new();
    let mut r = req(1, 1, Timing::M1080, true);
    r.lane_rev = true;
    r.iboost = Some(3);
    x.enable_hdmi(&g, r).unwrap();
    assert_eq!(sim.raw(0x64000 + 0x100) >> 16 & 1, 1, "DDI_BUF_CTL port reversal");
    assert_eq!(sim.raw(0x6C00C) >> 11 & 7, 3, "iboost field of port B");
}

fn m2160() -> Timing {
    Timing { clock: 297_000, hd: 3840, hss: 4016, hse: 4104, ht: 4400, vd: 2160, vss: 2168, vse: 2178, vt: 2250, phsync: true, pvsync: true }
}

#[test]
fn check_cfg_accepts_a_pipe_already_lit_as_asked() {
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let mut x = ExtPipes::new();
    let r = req(1, 1, m2160(), true);
    assert_eq!(r.pitch, 15360);
    x.enable_hdmi(&g, r).unwrap();
    // today's single-pipe check says Busy for the identical config ...
    assert_eq!(x.check_hdmi(&g, &r).err(), Some(ExtErr::Busy));
    // ... the commit-level check does not.
    assert_eq!(x.check_cfg(&g, &[(r, None)]), Ok(()));
    // a different fb/surface for the same mode is still the same pipe config
    let mut r2 = r;
    r2.surf += 0x0200_0000;
    assert_eq!(x.check_cfg(&g, &[(r2, None)]), Ok(()));
}

#[test]
fn check_cfg_checks_a_changed_mode_as_drop_then_enable() {
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let mut x = ExtPipes::new();
    x.enable_hdmi(&g, req(1, 1, m2160(), true)).unwrap();
    let r = req(1, 1, Timing::M1080, true);
    assert_eq!(x.check_cfg(&g, &[(r, None)]), Ok(()));
    // nothing was touched by the check
    assert_eq!(x.ports[0].as_ref().unwrap().req.t, m2160());
    // an impossible mode on the lit pipe is still refused
    let mut bad = r;
    bad.t.clock = 0;
    assert_eq!(x.check_cfg(&g, &[(bad, None)]), Err(ExtErr::Inval));
    // two pipes of one commit cannot share a port
    assert_eq!(x.check_cfg(&g, &[(req(1, 1, m2160(), true), None), (req(2, 1, Timing::M1080, true), None)]), Err(ExtErr::Busy));
    // the other pipe takes the port over when the commit leaves pipe B out (B goes off first) ...
    let moved = req(2, 1, Timing::M1080, true);
    assert_eq!(x.check_cfg(&g, &[(moved, None)]), Ok(()));
    // ... and the apply (drop, then enable) really can
    x.disable_pipe(&g, 1);
    x.enable_hdmi(&g, moved).unwrap();
    assert_eq!(sim.violations(), Vec::<String>::new());
}

/// Both new pipes of one commit count towards the display buffer: what fits
/// alone may not fit together, and the check must say so before the apply
/// lights the first of them.
#[test]
fn check_cfg_judges_new_pipes_together() {
    let sim = SimHw::new();
    let g = Guard::new(&sim);
    let mut x = ExtPipes::new();
    let mut t = Timing::M720;
    t.hd = 64;
    let (b, c) = (req(1, 1, t, true), req(2, 2, m2160(), true));
    assert_eq!(x.check_cfg(&g, &[(b, None)]), Ok(()));
    assert_eq!(x.check_cfg(&g, &[(c, None)]), Ok(()));
    let both = x.check_cfg(&g, &[(b, None), (c, None)]);
    assert!(matches!(both, Err(ExtErr::Wm) | Err(ExtErr::NoDdb)), "{:?}", both);
    // the prediction is the apply's: B lights up, C is then refused
    x.enable_hdmi(&g, b).unwrap();
    assert!(x.enable_hdmi(&g, c).is_err());
    // and a pipe the commit turns off no longer counts
    assert_eq!(x.check_cfg(&g, &[(c, None)]), Ok(()));
}

/// A flip is on screen when the counter moved and the surface shows, not before; it never waits
/// for ever.
#[test]
fn flip_state_follows_the_pipe() {
    use FlipState::*;
    let s = Some(0x4000_0000);
    assert_eq!(flip_state(7, 7, s, 0x4000_0000, 1000), Wait);
    assert_eq!(flip_state(7, 8, s, 0x4100_0000, 1000), Wait);
    assert_eq!(flip_state(7, 8, s, 0x4000_0004, 1000), Done);
    assert_eq!(flip_state(u32::MAX, 0, s, 0x4000_0000, 1000), Done);
    assert_eq!(flip_state(7, 10, s, 0x4100_0000, 1000), Stuck);
    // the pipe was turned off under the flip
    assert_eq!(flip_state(7, 7, s, 0x4000_0000, FLIP_STUCK_NS), Stuck);
    // event only
    assert_eq!(flip_state(7, 7, None, 0, 1000), Wait);
    assert_eq!(flip_state(7, 8, None, 0, 1000), Done);
}
