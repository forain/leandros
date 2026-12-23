//! Extra-pipe (B/C) sequencer for the HP laptop's external ports (lane
//! lapmulti-hdmi, design artifacts lapmulti-design.md §1/§3/§6.1).
//!
//! Hardware-independent: everything goes through `DispHw` (real MMIO,
//! `sim::SimHw`, host tests).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use super::buf_trans;
use super::ddb::{ddb_entry, skl_ddb_plan};
use super::disphw::{DispHw, Pw};
use super::dp;
use super::dp_train;
use super::dpll::{self, Dplls};
use super::hdmi;
use super::wrpll::{self, Params};

pub const DDB_SIZE: u32 = 892;

/// Why an extra-pipe operation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtErr {
    Inval, Busy, NoPll, Power, PllLock, TransState, DdiIdle, Wm, NoDdb, Timeout, Tripped, Unsupported,
    /// DP: AUX failure or link training failed at every rate/lane count.
    Link,
}

impl ExtErr {
    /// The errno the DRM glue returns.
    pub fn errno(self) -> i32 {
        match self {
            ExtErr::Inval | ExtErr::Wm | ExtErr::NoDdb | ExtErr::Unsupported => 22,
            ExtErr::Busy => 16,
            _ => 5,
        }
    }
}

/// Link state of a lit port, as `PortDriver::check_link` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkState { Good, Bad, Gone }

/// One per output type (HDMI here, DP in lane lapmulti-dp). The manager calls
/// the stages in Linux's order: pre_enable (PLL, clocks, timings, DDI mode),
/// DDB move, enable (plane, transcoder, DDI buffer), later disable
/// (plane, transcoder) and post_disable (DDI buffer, clocks, PLL).
pub trait PortDriver {
    fn pre_enable(&mut self, h: &dyn DispHw) -> Result<(), ExtErr>;
    fn enable(&mut self, h: &dyn DispHw) -> Result<(), ExtErr>;
    fn disable(&mut self, h: &dyn DispHw);
    fn post_disable(&mut self, h: &dyn DispHw);
    /// A DP short pulse (or a long pulse with the sink present). HDMI: Good.
    fn check_link(&mut self, h: &dyn DispHw) -> LinkState;
}

static HPD_EVENTS: AtomicU32 = AtomicU32::new(0);
static HPD_LAST: AtomicU32 = AtomicU32::new(0);
static HPD_HOOK: AtomicUsize = AtomicUsize::new(0);
/// Bit per DDI (1 = B, 2 = C): the DP link of that port is bad (the
/// connector's `link-status` property reads BAD until a modeset retrains it).
static LINK_BAD: AtomicU32 = AtomicU32::new(0);

/// Called by the HPD thread for every DDI B/C event: counts it and, if the
/// kernel registered a hook, lets the DP code check the link.
pub fn hpd_event(ddi: u32, long_pulse: bool, connected: bool) {
    HPD_EVENTS.fetch_add(1, Ordering::Relaxed);
    HPD_LAST.store(ddi | (long_pulse as u32) << 8 | (connected as u32) << 9, Ordering::Relaxed);
    let h = HPD_HOOK.load(Ordering::Acquire);
    if h != 0 {
        // SAFETY: only `set_hpd_hook` stores here, always a `fn(u32, bool, bool)`.
        let f: fn(u32, bool, bool) = unsafe { core::mem::transmute(h) };
        f(ddi, long_pulse, connected);
    }
}

/// Register the DP link checker (kernel: pipeb.rs, which owns the live `ExtPipes`).
pub fn set_hpd_hook(f: fn(u32, bool, bool)) { HPD_HOOK.store(f as usize, Ordering::Release); }

/// `link-status` of DDI `ddi` is BAD.
pub fn link_bad(ddi: u32) -> bool { LINK_BAD.load(Ordering::Relaxed) & (1 << ddi) != 0 }
pub fn set_link_bad(ddi: u32, bad: bool) {
    if bad { LINK_BAD.fetch_or(1 << ddi, Ordering::Relaxed); } else { LINK_BAD.fetch_and(!(1 << ddi), Ordering::Relaxed); }
}

/// (events seen, last packed event) for /proc/i915 and tests.
pub fn hpd_stats() -> (u32, u32) { (HPD_EVENTS.load(Ordering::Relaxed), HPD_LAST.load(Ordering::Relaxed)) }


// ---------------------------------------------------------------------------
// Requests and plans

/// Pipe timings (CEA/EDID numbers: *_start/end are the sync pulse bounds).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    pub clock: u32,
    pub hd: u32, pub hss: u32, pub hse: u32, pub ht: u32,
    pub vd: u32, pub vss: u32, pub vse: u32, pub vt: u32,
    pub phsync: bool, pub pvsync: bool,
}

impl Timing {
    /// CEA VIC 16: 1920x1080@60, +hsync +vsync.
    pub const M1080: Timing = Timing { clock: 148_500, hd: 1920, hss: 2008, hse: 2052, ht: 2200, vd: 1080, vss: 1084, vse: 1089, vt: 1125, phsync: true, pvsync: true };
    /// CEA VIC 4: 1280x720@60.
    pub const M720: Timing = Timing { clock: 74_250, hd: 1280, hss: 1390, hse: 1430, ht: 1650, vd: 720, vss: 725, vse: 730, vt: 750, phsync: true, pvsync: true };
}

/// An HDMI output request for extra pipe `pipe` (1 = B, 2 = C) on DDI `port`
/// (1 = B, 2 = C).
#[derive(Clone, Copy, Debug)]
pub struct HdmiReq {
    pub pipe: u32,
    pub port: u32,
    pub t: Timing,
    /// DVI mode (no infoframes).
    pub dvi: bool,
    /// VBT hdmi_level_shifter / hdmi_iboost / lane reversal.
    pub level: Option<u32>,
    pub iboost: Option<u32>,
    pub lane_rev: bool,
    /// GGTT address of the first framebuffer and its pitch in bytes.
    pub surf: u32,
    pub pitch: u32,
    /// Limits (0 = none): the sink/adaptor TMDS limit and CDCLK.
    pub max_tmds_khz: u32,
    pub cdclk_khz: u32,
    pub wide: bool,
}

/// DDB + watermark allocation of one pipe's plane 1 and cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaneAlloc {
    pub plane: (u32, u32),
    pub cursor: (u32, u32),
    pub wm: Option<[u32; 9]>,
}

/// Steps of an enable, in order. A bit is set before its ops run so that a
/// failure unwinds it (every disable op is idempotent).
pub const S_PW2: u32 = 1 << 0;
pub const S_IO: u32 = 1 << 1;
pub const S_PLL: u32 = 1 << 2;
pub const S_CLK: u32 = 1 << 3;
pub const S_TIMING: u32 = 1 << 4;
pub const S_DIP: u32 = 1 << 5;
pub const S_FUNC: u32 = 1 << 6;
pub const S_PLANE: u32 = 1 << 7;
pub const S_TRANS: u32 = 1 << 8;
pub const S_DDI: u32 = 1 << 9;
pub const S_IRQ: u32 = 1 << 10;

#[derive(Clone, Debug)]
pub enum Op {
    W(u32, u32, String),
    Rmw { reg: u32, clear: u32, set: u32, what: String },
    Post(u32),
    Wait { reg: u32, mask: u32, val: u32, us: u64, what: String },
    Get(Pw),
    Put(Pw),
    Iboost { port: u32, val: u32 },
    /// Wait for `n` frames of pipe `pipe` (skipped when its transcoder is off).
    Frames { pipe: u32, n: u32 },
}

impl Op {
    fn w(r: u32, v: u32, what: impl Into<String>) -> Op { Op::W(r, v, what.into()) }
    fn rmw(reg: u32, clear: u32, set: u32, what: impl Into<String>) -> Op { Op::Rmw { reg, clear, set, what: what.into() } }
    fn wait(reg: u32, mask: u32, val: u32, us: u64, what: impl Into<String>) -> Op { Op::Wait { reg, mask, val, us, what: what.into() } }
    /// One log line for dry-runs.
    pub fn describe(&self) -> String {
        match self {
            Op::W(r, v, w) => format!("0x{:05x} <- 0x{:08x}  {}", r, v, w),
            Op::Rmw { reg, clear, set, what } => format!("0x{:05x} &= !0x{:08x}; |= 0x{:08x}  {}", reg, clear, set, what),
            Op::Post(r) => format!("0x{:05x} posting read", r),
            Op::Wait { reg, mask, val, us, what } => format!("wait 0x{:05x} & 0x{:08x} == 0x{:08x} <= {} us  {}", reg, mask, val, us, what),
            Op::Get(p) => format!("power get {}", p.name()),
            Op::Put(p) => format!("power put {}", p.name()),
            Op::Iboost { port, val } => format!("DISPIO_CR_TX_BMU_CR0 iboost {} port {}", val, port),
            Op::Frames { pipe, n } => format!("wait {} frame(s) of pipe {}", n, pipe),
        }
    }
}

pub struct Group { pub step: u32, pub ops: Vec<Op> }

const fn b(a: u32, pipe: u32) -> u32 { a + 0x1000 * pipe }
const TRANS_HTOTAL: u32 = 0x60000;
const PIPEMISC: u32 = 0x70030;
const TRANSCONF: u32 = 0x70008;
const FRMCOUNT: u32 = 0x70040;
const TRANS_FUNC: u32 = 0x60400;
const DIP_CTL: u32 = 0x60200;
const DIP_AVI_DATA: u32 = 0x60220;
const WM_LINETIME: u32 = 0x45270;
const TRANS_CLK_SEL: u32 = 0x46140;
const DDI_BUF_CTL: u32 = 0x64000;
const PLANE_CTL: u32 = 0x70180;
const PLANE_STRIDE: u32 = 0x70188;
const PLANE_POS: u32 = 0x7018C;
const PLANE_SIZE: u32 = 0x70190;
const PLANE_SURF: u32 = 0x7019C;
const PLANE_OFFSET: u32 = 0x701A4;
const PLANE_BUF_CFG: u32 = 0x7027C;
const CUR_BUF_CFG: u32 = 0x7017C;
const PLANE_WM: u32 = 0x70240;
const PLANE_WM_TRANS: u32 = 0x70268;
const CUR_WM: u32 = 0x70140;
const CUR_WM_TRANS: u32 = 0x70168;
pub const DE_PIPE_IMR: u32 = 0x44404;
const DE_PIPE_IIR: u32 = 0x44408;
pub const DE_PIPE_IER: u32 = 0x4440C;
/// FIFO_UNDERRUN (31) | PLANE1_FLIP_DONE (3); VBLANK belongs to flipq.
pub const PIPE_IRQ_MASK: u32 = 1 << 31 | 1 << 3;
pub const PIPE_VBLANK: u32 = 1 << 0;

/// What an armed flip of an extra pipe is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlipState { Wait, Done, Stuck }

/// Longest a flip is waited for once armed: the pipe was turned off under it (unplug, breaker).
pub const FLIP_STUCK_NS: u64 = 100_000_000;

/// A flip armed in hardware frame `armed` is on screen once the frame counter moved and
/// PLANE_SURFLIVE shows its surface (`vblank.rs::check`, the same rule on pipe A). Three frames on
/// without the surface, or a counter that stands still, is `Stuck`: the event is delivered anyway.
/// `surf`: None for a commit that only wants the next vblank.
pub fn flip_state(armed: u32, frame: u32, surf: Option<u32>, live: u32, since_ns: u64) -> FlipState {
    let d = frame.wrapping_sub(armed);
    if d != 0 && surf.map_or(true, |s| s & !0xFFF == live & !0xFFF) { return FlipState::Done; }
    if d >= 3 || since_ns >= FLIP_STUCK_NS { FlipState::Stuck } else { FlipState::Wait }
}

fn pw_get_group(step: u32, p: Pw) -> Group { Group { step, ops: alloc::vec![Op::Get(p)] } }

/// The plane-1 DDB/WM register writes of pipe `pipe` (also used to move a
/// live pipe's allocation: no PLANE_SURF here).
pub fn plane_alloc_ops(pipe: u32, a: &PlaneAlloc, t: &Timing) -> Vec<Op> {
    let l = ['B', 'C'][pipe as usize - 1];
    let mut v = Vec::new();
    v.push(Op::w(b(PLANE_BUF_CFG, pipe), ddb_entry(a.plane.0, a.plane.1), format!("PLANE_BUF_CFG_1_{} [{},{})", l, a.plane.0, a.plane.1)));
    v.push(Op::w(b(CUR_BUF_CFG, pipe), ddb_entry(a.cursor.0, a.cursor.1), format!("CUR_BUF_CFG_{} [{},{})", l, a.cursor.0, a.cursor.1)));
    match a.wm {
        Some(w) => {
            for i in 0..8 { v.push(Op::w(b(PLANE_WM, pipe) + 4 * i as u32, w[i], format!("PLANE_WM_1_{} level {}", l, i))); }
            v.push(Op::w(b(PLANE_WM_TRANS, pipe), w[8], format!("PLANE_WM_TRANS_1_{}", l)));
        }
        None => v.push(Op::w(b(PLANE_WM, pipe), 0, format!("PLANE_WM_1_{}: latencies unavailable, not computed", l))),
    }
    let _ = t;
    v
}

/// Pipe timings, PIPESRC, PIPEMISC and linetime of extra pipe `pipe` (steps 6-7).
pub fn timing_ops(pipe: u32, t: &Timing) -> Vec<Op> {
    let l = ['B', 'C'][pipe as usize - 1];
    let tt = |o: u32, v: u32, n: &str| Op::w(b(TRANS_HTOTAL, pipe) + o, v, format!("{}_{}", n, l));
    alloc::vec![
        tt(0x00, (t.ht - 1) << 16 | (t.hd - 1), "HTOTAL"),
        tt(0x04, (t.ht - 1) << 16 | (t.hd - 1), "HBLANK"),
        tt(0x08, (t.hse - 1) << 16 | (t.hss - 1), "HSYNC"),
        tt(0x0C, (t.vt - 1) << 16 | (t.vd - 1), "VTOTAL"),
        tt(0x10, (t.vt - 1) << 16 | (t.vd - 1), "VBLANK"),
        tt(0x14, (t.vse - 1) << 16 | (t.vss - 1), "VSYNC"),
        tt(0x1C, (t.hd - 1) << 16 | (t.vd - 1), "PIPESRC"),
        Op::w(b(PIPEMISC, pipe), 0, format!("PIPEMISC_{} 8 bpc, no dither", l)),
        Op::w(WM_LINETIME + 4 * pipe, (t.ht * 1000 * 8 + t.clock / 2) / t.clock, format!("WM_LINETIME_{} (1/8 us, DIV_ROUND_CLOSEST)", l)),
    ]
}

/// Plane 1 and cursor-off setup of extra pipe `pipe` (step 11).
pub fn plane_group(pipe: u32, pitch: u32, surf: u32, t: &Timing, a: &PlaneAlloc) -> Group {
    let l = ['B', 'C'][pipe as usize - 1];
    let mut ops = plane_alloc_ops(pipe, a, t);
    for i in 0..8 { ops.push(Op::w(b(CUR_WM, pipe) + 4 * i, 0, format!("CUR_WM_{} level {} (cursor off)", l, i))); }
    ops.push(Op::w(b(CUR_WM_TRANS, pipe), 0, format!("CUR_WM_TRANS_{}", l)));
    ops.push(Op::w(b(PLANE_STRIDE, pipe), pitch / 64, format!("PLANE_STRIDE_1_{} (64 B units, linear)", l)));
    ops.push(Op::w(b(PLANE_POS, pipe), 0, format!("PLANE_POS_1_{}", l)));
    ops.push(Op::w(b(PLANE_SIZE, pipe), (t.vd - 1) << 16 | (t.hd - 1), format!("PLANE_SIZE_1_{}", l)));
    ops.push(Op::w(b(PLANE_OFFSET, pipe), 0, format!("PLANE_OFFSET_1_{}", l)));
    ops.push(Op::w(b(PLANE_CTL, pipe), 1 << 31 | 0x4 << 24, format!("PLANE_CTL_1_{} enable, XRGB8888, linear", l)));
    ops.push(Op::w(b(PLANE_SURF, pipe), surf, format!("PLANE_SURF_1_{} = GGTT address of the fb (arms)", l)));
    Group { step: S_PLANE, ops }
}

/// TRANSCONF on (step 12).
pub fn trans_group(pipe: u32) -> Group {
    let l = ['B', 'C'][pipe as usize - 1];
    Group { step: S_TRANS, ops: alloc::vec![
        Op::w(b(TRANSCONF, pipe), 1 << 31, format!("TRANSCONF_{} enable", l)),
        Op::wait(b(TRANSCONF, pipe), 1 << 30, 1 << 30, 1000, "TRANSCONF state <= 1 ms"),
    ] }
}

/// Pipe interrupts and two frames (steps 14-15).
pub fn irq_group(pipe: u32) -> Group {
    let l = ['B', 'C'][pipe as usize - 1];
    Group { step: S_IRQ, ops: alloc::vec![
        Op::w(b(DE_PIPE_IIR, 0) + 0x10 * pipe, !0, format!("DE_PIPE_{} IIR clear", l)),
        Op::w(DE_PIPE_IMR + 0x10 * pipe, !PIPE_IRQ_MASK, format!("DE_PIPE_{} IMR unmask underrun + flip done", l)),
        Op::w(DE_PIPE_IER + 0x10 * pipe, PIPE_IRQ_MASK, format!("DE_PIPE_{} IER underrun + flip done", l)),
        Op::Frames { pipe, n: 2 },
    ] }
}

/// The whole enable plan of an HDMI/DVI output (design §1.1), in order.
pub fn hdmi_enable_groups(r: &HdmiReq, id: u32, p: &Params, a_: &PlaneAlloc) -> Vec<Group> {
    let (pipe, port, t) = (r.pipe, r.port, &r.t);
    let l = ['B', 'C'][pipe as usize - 1];
    let mut g: Vec<Group> = Vec::new();
    // 0: power
    g.push(pw_get_group(S_PW2, Pw::Pw2));
    g.push(pw_get_group(S_IO, Pw::ddi_io(port).unwrap_or(Pw::DdiBIo)));
    // 2: DPLL (HDMI mode)
    g.push(Group { step: S_PLL, ops: alloc::vec![
        Op::rmw(dpll::DPLL_CTRL1, dpll::ctrl1_mask(id), dpll::ctrl1_hdmi(id), format!("DPLL_CTRL1 DPLL{} OVERRIDE|HDMI_MODE", id)),
        Op::w(dpll::cfgcr1(id), p.cfgcr1(), "DPLL_CFGCR1 FREQ_ENABLE|fraction|integer"),
        Op::w(dpll::cfgcr2(id), p.cfgcr2(), "DPLL_CFGCR2 qdiv|kdiv|pdiv|central"),
        Op::Post(dpll::cfgcr2(id)),
        Op::rmw(dpll::pll_ctl(id), 0, dpll::PLL_ENABLE, format!("PLL{} enable", id)),
        Op::wait(dpll::DPLL_STATUS, dpll::lock_bit(id), dpll::lock_bit(id), 5000, "DPLL lock <= 5 ms"),
    ] });
    // 3-5: DDI clock select, buffer translation, transcoder clock select
    let (idx, en) = buf_trans::hdmi_entry(r.level);
    let ib = r.iboost.unwrap_or(en.iboost);
    g.push(Group { step: S_CLK, ops: alloc::vec![
        Op::rmw(dpll::DPLL_CTRL2, 1 << (port + 15) | 7 << (port * 3), id << (port * 3 + 1) | 1 << (port * 3),
                format!("DPLL_CTRL2 clear DDI_CLK_OFF({}), DDI_CLK_SEL={} | SEL_OVERRIDE", port, id)),
        Op::w(buf_trans::lo_reg(port, buf_trans::HDMI_HW_ENTRY), en.lo, format!("DDI_BUF_TRANS_LO slot 9 = skl_trans_hdmi[{}]", idx)),
        Op::w(buf_trans::hi_reg(port, buf_trans::HDMI_HW_ENTRY), en.hi, "DDI_BUF_TRANS_HI slot 9"),
        Op::Iboost { port, val: ib },
        Op::w(TRANS_CLK_SEL + 4 * pipe, (port + 1) << 29, format!("TRANS_CLK_SEL_{}", l)),
    ] });
    // 6-7: timings, PIPESRC, PIPEMISC, linetime
    g.push(Group { step: S_TIMING, ops: timing_ops(pipe, t) });
    // 8: AVI infoframe (HDMI mode only)
    if !r.dvi {
        let vic = hdmi::cea_vic(t.hd, t.vd, t.clock, t.ht, t.vt);
        let d = hdmi::pack_dwords(&hdmi::avi_infoframe(vic, r.wide, true));
        let mut ops = alloc::vec![Op::rmw(b(DIP_CTL, pipe), 1 << 12, 0, format!("HSW_TVIDEO_DIP_CTL_{} AVI off", l))];
        for (i, w) in d.iter().enumerate() { ops.push(Op::w(b(DIP_AVI_DATA, pipe) + 4 * i as u32, *w, format!("AVI data dword {} (VIC {})", i, vic))); }
        ops.push(Op::rmw(b(DIP_CTL, pipe), 0, 1 << 12, format!("HSW_TVIDEO_DIP_CTL_{} AVI on", l)));
        ops.push(Op::Post(b(DIP_CTL, pipe)));
        g.push(Group { step: S_DIP, ops });
    }
    // 9: transcoder DDI function
    g.push(Group { step: S_FUNC, ops: alloc::vec![
        Op::w(b(TRANS_FUNC, pipe), 1 << 31 | port << 28 | (r.dvi as u32) << 24 | (t.pvsync as u32) << 17 | (t.phsync as u32) << 16,
              format!("TRANS_DDI_FUNC_CTL_{} enable, port {}, {}, 8 bpc", l, port, if r.dvi { "DVI" } else { "HDMI" })),
    ] });
    // 11: plane 1 (the DDB move of the other pipes happened before this)
    g.push(plane_group(pipe, r.pitch, r.surf, t, a_));
    // 12: transcoder
    g.push(trans_group(pipe));
    // 13: DDI buffer
    g.push(Group { step: S_DDI, ops: alloc::vec![
        Op::w(DDI_BUF_CTL + 0x100 * port, 1 << 31 | (r.lane_rev as u32) << 16, format!("DDI_BUF_CTL({}) enable", port)),
    ] });
    // 14-15: interrupts, two frames
    g.push(irq_group(pipe));
    g
}

/// The disable ops of one completed step (design §1.3).
pub fn hdmi_disable_ops(step: u32, r: &HdmiReq, id: u32) -> Vec<Op> {
    let (pipe, port) = (r.pipe, r.port);
    let l = ['B', 'C'][pipe as usize - 1];
    match step {
        S_PLANE => alloc::vec![
            Op::w(b(PLANE_CTL, pipe), 0, format!("PLANE_CTL_1_{} off", l)),
            Op::w(b(PLANE_SURF, pipe), 0, format!("PLANE_SURF_1_{} 0 (arms)", l)),
            Op::Frames { pipe, n: 1 },
        ],
        S_TRANS => alloc::vec![
            Op::rmw(b(TRANSCONF, pipe), 1 << 31 | 1 << 30, 0, format!("TRANSCONF_{} off", l)),
            Op::wait(b(TRANSCONF, pipe), 1 << 30, 0, 50_000, "TRANSCONF state clear <= 50 ms"),
        ],
        S_FUNC => alloc::vec![Op::w(b(TRANS_FUNC, pipe), 0, format!("TRANS_DDI_FUNC_CTL_{} off", l))],
        S_DIP => alloc::vec![Op::rmw(b(DIP_CTL, pipe), 1 << 12, 0, format!("HSW_TVIDEO_DIP_CTL_{} AVI off", l))],
        S_DDI => alloc::vec![
            Op::rmw(DDI_BUF_CTL + 0x100 * port, 1 << 31, 0, format!("DDI_BUF_CTL({}) disable", port)),
            Op::wait(DDI_BUF_CTL + 0x100 * port, 1 << 7, 1 << 7, 100, "DDI_BUF_IS_IDLE"),
        ],
        S_CLK => alloc::vec![
            Op::w(TRANS_CLK_SEL + 4 * pipe, 0, format!("TRANS_CLK_SEL_{} 0", l)),
            Op::rmw(dpll::DPLL_CTRL2, 0, 1 << (port + 15), format!("DPLL_CTRL2 DDI_CLK_OFF({})", port)),
        ],
        S_PLL => alloc::vec![
            Op::rmw(dpll::pll_ctl(id), dpll::PLL_ENABLE, 0, format!("PLL{} disable", id)),
            Op::wait(dpll::DPLL_STATUS, dpll::lock_bit(id), 0, 5000, "DPLL unlock <= 5 ms"),
            Op::rmw(dpll::DPLL_CTRL1, dpll::ctrl1_mask(id), 0, format!("DPLL_CTRL1 DPLL{} field cleared", id)),
        ],
        S_IRQ => alloc::vec![
            Op::w(DE_PIPE_IER + 0x10 * pipe, 0, format!("DE_PIPE_{} IER off", l)),
            Op::w(DE_PIPE_IMR + 0x10 * pipe, !0, format!("DE_PIPE_{} IMR masked", l)),
            Op::w(DE_PIPE_IIR + 0x10 * pipe, !0, format!("DE_PIPE_{} IIR clear", l)),
        ],
        S_IO => alloc::vec![Op::Put(Pw::ddi_io(port).unwrap_or(Pw::DdiBIo))],
        S_PW2 => alloc::vec![Op::Put(Pw::Pw2)],
        _ => Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Executor

fn wait_frames<H: DispHw + ?Sized>(h: &H, pipe: u32, n: u32) -> bool {
    if h.r(b(TRANSCONF, pipe)) >> 31 == 0 { return true; }
    let f0 = h.r(b(FRMCOUNT, pipe));
    let mut waited = 0u64;
    loop {
        if h.r(b(FRMCOUNT, pipe)).wrapping_sub(f0) >= n { return true; }
        if waited > 50_000 + 20_000 * n as u64 { return false; }
        h.udelay(500);
        waited += 500;
    }
}

fn wait_err(reg: u32) -> ExtErr {
    match reg {
        dpll::DPLL_STATUS => ExtErr::PllLock,
        0x70008 | 0x71008 | 0x72008 => ExtErr::TransState,
        0x64100 | 0x64200 => ExtErr::DdiIdle,
        _ => ExtErr::Timeout,
    }
}

pub fn run<H: DispHw + ?Sized>(h: &H, ops: &[Op]) -> Result<(), ExtErr> {
    for op in ops {
        match op {
            Op::W(r, v, _) => h.w(*r, *v),
            Op::Rmw { reg, clear, set, .. } => { let v = h.r(*reg); h.w(*reg, (v & !clear) | set); }
            Op::Post(r) => { let _ = h.r(*r); }
            Op::Wait { reg, mask, val, us, what } => {
                if h.wait(*reg, *mask, *val, *us).is_err() { h.log(&format!("extpipe: timeout: {}", what)); return Err(wait_err(*reg)); }
            }
            Op::Get(p) => { if !h.pw_get(*p) { h.log(&format!("extpipe: power well {} did not come up", p.name())); return Err(ExtErr::Power); } }
            Op::Put(p) => h.pw_put(*p),
            Op::Iboost { port, val } => { let o = h.r(buf_trans::DISPIO_CR_TX_BMU_CR0); h.w(buf_trans::DISPIO_CR_TX_BMU_CR0, buf_trans::iboost_value(o, *port, *val)); }
            Op::Frames { pipe, n } => { if !wait_frames(h, *pipe, *n) { h.log("extpipe: frame counter did not advance"); return Err(ExtErr::Timeout); } }
        }
    }
    Ok(())
}

/// Best-effort run (disable paths): every op runs, failures are logged.
pub fn run_all<H: DispHw + ?Sized>(h: &H, ops: &[Op]) {
    for op in ops { if run(h, core::slice::from_ref(op)).is_err() { h.log(&format!("extpipe: disable step failed: {}", op.describe())); } }
}

/// Underruns latched in the pipe's IIR since enable.
pub fn pipe_underrun<H: DispHw + ?Sized>(h: &H, pipe: u32) -> bool { h.r(DE_PIPE_IIR + 0x10 * pipe) >> 31 != 0 }

// ---------------------------------------------------------------------------
// HDMI port driver (one lit output)

pub struct HdmiPort {
    pub req: HdmiReq,
    pub id: u32,
    /// WRPLL dividers (HDMI only).
    pub params: Option<Params>,
    pub alloc: PlaneAlloc,
    pub steps: u32,
    /// Some: this is a DP output (lane lapmulti-dp, dp.rs drives the link).
    pub dp: Option<dp::DpState>,
}

const PRE: [u32; 7] = [S_PW2, S_IO, S_PLL, S_CLK, S_TIMING, S_DIP, S_FUNC];
const MAIN: [u32; 4] = [S_PLANE, S_TRANS, S_DDI, S_IRQ];
/// DP: the DDI buffer is already on (link training), so no S_DDI here.
const MAIN_DP: [u32; 3] = [S_PLANE, S_TRANS, S_IRQ];

impl HdmiPort {
    pub fn new(req: HdmiReq, id: u32, params: Params, alloc: PlaneAlloc) -> Self { HdmiPort { req, id, params: Some(params), alloc, steps: 0, dp: None } }
    pub fn new_dp(req: HdmiReq, id: u32, dp: dp::DpState, alloc: PlaneAlloc) -> Self { HdmiPort { req, id, params: None, alloc, steps: 0, dp: Some(dp) } }

    pub(super) fn groups(&self) -> Vec<Group> {
        match &self.dp {
            Some(d) => dp::dp_enable_groups(&self.req, self.id, d, &self.alloc),
            None => hdmi_enable_groups(&self.req, self.id, self.params.as_ref().expect("hdmi port without WRPLL params"), &self.alloc),
        }
    }

    pub(super) fn run_steps(&mut self, h: &dyn DispHw, which: &[u32]) -> Result<(), ExtErr> {
        for gr in self.groups() {
            if !which.contains(&gr.step) { continue; }
            self.steps |= gr.step;
            run(h, &gr.ops)?;
        }
        Ok(())
    }

    fn disable_ops(&self, s: u32) -> Vec<Op> {
        match &self.dp { Some(_) => dp::dp_disable_ops(s, &self.req, self.id), None => hdmi_disable_ops(s, &self.req, self.id) }
    }

    pub(super) fn undo(&mut self, h: &dyn DispHw, order: &[u32]) {
        for &s in order {
            if self.steps & s != 0 {
                // DP: the sink goes to D3 before the DDI buffer stops.
                if s == S_DDI { dp::sink_off(self, h); }
                run_all(h, &self.disable_ops(s));
                self.steps &= !s;
            }
        }
    }
}

impl PortDriver for HdmiPort {
    fn pre_enable(&mut self, h: &dyn DispHw) -> Result<(), ExtErr> {
        let r = if self.dp.is_some() { dp::pre_enable(self, h) } else { self.run_steps(h, &PRE) };
        if r.is_err() { self.post_disable(h); }
        r
    }
    fn enable(&mut self, h: &dyn DispHw) -> Result<(), ExtErr> {
        let r = if self.dp.as_ref().map_or(false, |d| d.cfg.normal_late) {
            self.run_steps(h, &[S_PLANE, S_TRANS]).and_then(|_| { dp::send_pixels(self, h); self.run_steps(h, &[S_IRQ]) })
        } else { self.run_steps(h, if self.dp.is_some() { &MAIN_DP } else { &MAIN }) };
        if r.is_err() { self.disable(h); self.post_disable(h); }
        r
    }
    /// Plane and transcoder off, the function/infoframe off (before the DDB
    /// grow of the neighbours).
    fn disable(&mut self, h: &dyn DispHw) { self.undo(h, &[S_PLANE, S_TRANS, S_FUNC, S_DIP]); }
    /// DDI buffer, clocks, PLL, IRQs, then the power refs.
    fn post_disable(&mut self, h: &dyn DispHw) {
        self.undo(h, &[S_PLANE, S_TRANS, S_FUNC, S_DIP, S_DDI, S_CLK, S_PLL, S_IRQ]);
        self.steps &= !S_TIMING;
        dp::sink_off(self, h);
    }
    fn check_link(&mut self, h: &dyn DispHw) -> LinkState {
        if self.dp.is_some() { dp::check_link(self, h) } else { LinkState::Good }
    }
}

impl HdmiPort {
    /// The power refs go last (after the neighbours' DDB grew).
    pub fn release_power(&mut self, h: &dyn DispHw) { self.undo(h, &[S_IO, S_PW2]); }
}

// ---------------------------------------------------------------------------
// Manager: DPLLs, DDB split across pipes, SAGV, breaker

pub struct ExtPipes {
    pub ports: [Option<HdmiPort>; 2],
    pub dplls: Dplls,
    pub sagv_taken: bool,
    pub tripped: bool,
    pub underruns: [u32; 2],
    /// Pipe A underrun count when the first extra pipe went live (the watcher's baseline).
    pub a_base: u32,
}

/// Pipe A frames that underran while extra pipes are lit before the breaker trips.
pub const BREAKER_UNDERRUNS: u32 = 4;

/// VBT child device bytes -> (lane reversal, HDMI iboost value): flags byte 0x17
/// (bit 1 lane_reversal, bit 3 iboost), `hdmi_iboost_level` in the high nibble of
/// byte 0x25 mapped as Linux `translate_iboost` ({1, 3, 7}; else the table default).
pub fn vbt_child_phy(c: &[u8]) -> (bool, Option<u32>) {
    let Some(&f) = c.get(0x17) else { return (false, None) };
    let ib = if f & (1 << 3) != 0 {
        c.get(0x25).and_then(|&b| [1u32, 3, 7].get((b >> 4) as usize).copied())
    } else { None };
    (f & (1 << 1) != 0, ib)
}

impl ExtPipes {
    pub const fn new() -> Self {
        ExtPipes { ports: [None, None], dplls: Dplls { owner: [None; 3] }, sagv_taken: false, tripped: false, underruns: [0; 2], a_base: 0 }
    }

    fn busy_dplls<H: DispHw + ?Sized>(h: &H) -> [bool; 3] {
        let (c2, st) = (h.r(dpll::DPLL_CTRL2), h.r(dpll::DPLL_STATUS));
        let mut out = [false; 3];
        for i in 0..3u32 {
            let id = i + 1;
            let mapped = (0..5u32).any(|p| c2 & (1 << (3 * p)) != 0 && (c2 >> (3 * p + 1)) & 3 == id);
            out[i as usize] = h.r(dpll::pll_ctl(id)) & dpll::PLL_ENABLE != 0 || st & dpll::lock_bit(id) != 0 || mapped;
        }
        out
    }

    /// Per-pipe widths as the DDB plan sees them: A, B, C.
    fn widths<H: DispHw + ?Sized>(&self, h: &H, add: Option<&HdmiReq>, drop_pipe: Option<u32>) -> [u32; 3] {
        let mut w = [h.a_width(), 0, 0];
        for i in 0..2 {
            if let Some(p) = &self.ports[i] { if drop_pipe != Some(i as u32 + 1) { w[i + 1] = p.req.t.hd; } }
        }
        if let Some(r) = add { w[r.pipe as usize] = r.t.hd; }
        w
    }

    /// Allocation of every lit pipe for `widths` (None = off). Err when a
    /// pipe's level-0 watermark does not fit (Linux -EINVAL from skl_build_pipe_wm).
    /// `new`: the requests of pipes about to change; the others keep their lit timing.
    fn allocs<H: DispHw + ?Sized>(&self, h: &H, widths: [u32; 3], new: &[HdmiReq]) -> Result<[Option<PlaneAlloc>; 3], ExtErr> {
        let mut out = [None; 3];
        for p in 0..3 {
            if widths[p] == 0 { continue; }
            let Some((plane, cursor)) = skl_ddb_plan(DDB_SIZE, &widths, p, 0) else { return Err(ExtErr::NoDdb) };
            let blocks = plane.1 - plane.0;
            let wm = if p == 0 { h.a_wm(blocks) } else {
                let t = match new.iter().find(|r| r.pipe as usize == p) { Some(r) => r.t, None => self.ports[p - 1].as_ref().ok_or(ExtErr::Inval)?.req.t };
                h.plane_wm(t.clock, t.ht, t.hd, blocks)
            };
            if wm.map_or(true, |w| w[0] >> 31 == 0) { return Err(ExtErr::Wm); }
            out[p] = Some(PlaneAlloc { plane, cursor, wm });
        }
        Ok(out)
    }

    /// Everything `enable_hdmi` would reject, without touching hardware
    /// (backs TEST_ONLY).
    pub fn check_hdmi<H: DispHw + ?Sized>(&self, h: &H, r: &HdmiReq) -> Result<(u32, Params), ExtErr> {
        self.check_hdmi_ex(h, r, None)
    }

    /// `all`: the whole state a commit asks for (every pipe that is on afterwards). Pipes it leaves
    /// out or changes are dropped before anything is enabled, so what is lit now does not count.
    fn check_hdmi_ex<H: DispHw + ?Sized>(&self, h: &H, r: &HdmiReq, all: Option<&[HdmiReq]>) -> Result<(u32, Params), ExtErr> {
        if self.tripped { return Err(ExtErr::Tripped); }
        if !(1..=2).contains(&r.pipe) || !(1..=2).contains(&r.port) { return Err(ExtErr::Inval); }
        self.check_free(r, all)?;
        let mut lim = 300_000u32;
        if r.max_tmds_khz != 0 { lim = lim.min(r.max_tmds_khz); }
        if r.cdclk_khz != 0 { lim = lim.min(r.cdclk_khz); }
        let t = &r.t;
        if t.clock == 0 || t.clock > lim || t.hd == 0 || t.ht <= t.hd || t.vd == 0 || t.vt <= t.vd || r.pitch < t.hd * 4 { return Err(ExtErr::Inval); }
        let p = wrpll::calculate(t.clock, wrpll::REF_KHZ).ok_or(ExtErr::NoPll)?;
        let id = self.dplls.peek(Self::busy_dplls(h)).ok_or(ExtErr::NoPll)?;
        self.check_ddb(h, r, all)?;
        Ok((id, p))
    }

    /// The pipe and DDI of `r` are free, or (with `all`) no other pipe of the commit wants the DDI.
    fn check_free(&self, r: &HdmiReq, all: Option<&[HdmiReq]>) -> Result<(), ExtErr> {
        let taken = match all {
            Some(a) => a.iter().any(|q| q.pipe != r.pipe && q.port == r.port),
            None => self.ports[r.pipe as usize - 1].is_some() || self.ports.iter().flatten().any(|p| p.req.port == r.port),
        };
        if taken { Err(ExtErr::Busy) } else { Ok(()) }
    }

    /// The DDB split and level-0 watermarks of every pipe once `r` (or the whole of `all`) is on.
    fn check_ddb<H: DispHw + ?Sized>(&self, h: &H, r: &HdmiReq, all: Option<&[HdmiReq]>) -> Result<(), ExtErr> {
        match all {
            Some(a) => {
                let mut w = [h.a_width(), 0, 0];
                for q in a { w[q.pipe as usize] = q.t.hd; }
                self.allocs(h, w, a)?;
            }
            None => { self.allocs(h, self.widths(h, Some(r), None), core::slice::from_ref(r))?; }
        }
        Ok(())
    }

    /// Pipe `r.pipe` is already lit on `r.port` with exactly this mode: a
    /// commit asking for it again changes nothing.
    pub fn lit_as_asked(&self, r: &HdmiReq) -> bool {
        (1..=2).contains(&r.pipe) && self.ports[r.pipe as usize - 1].as_ref().map_or(false, |p| p.req.port == r.port && p.req.t == r.t)
    }

    /// TEST_ONLY for a whole commit: `reqs` holds every extra pipe that is on afterwards (HDMI, or
    /// DP with its config). Each one not already lit as asked must be enableable beside the others,
    /// after the pipes the commit changes or leaves out have been dropped, as the apply does it.
    pub fn check_cfg<H: DispHw + ?Sized>(&self, h: &H, reqs: &[(HdmiReq, Option<dp::DpCfg>)]) -> Result<(), ExtErr> {
        let all: Vec<HdmiReq> = reqs.iter().map(|q| q.0).collect();
        for (r, d) in reqs {
            if self.lit_as_asked(r) { continue; }
            match d { Some(c) => self.check_dp_ex(h, r, c, Some(&all)).map(|_| ())?, None => self.check_hdmi_ex(h, r, Some(&all)).map(|_| ())? }
        }
        Ok(())
    }

    fn range(p: &PlaneAlloc) -> (u32, u32) { (p.plane.0.min(p.cursor.0), p.plane.1.max(p.cursor.1)) }

    /// Move the live pipes (A and lit extras except `skip`) to `targets`,
    /// ordered so that no new range covers another live pipe's current one.
    fn transition<H: DispHw + ?Sized>(&mut self, h: &H, targets: &[Option<PlaneAlloc>; 3], skip: Option<usize>) -> Result<(), ExtErr> {
        let cur = |s: &Self, p: usize| -> Option<(u32, u32)> {
            if p == 0 { Some(Self::range(&PlaneAlloc { plane: range_of(h.r(PLANE_BUF_CFG)), cursor: range_of(h.r(CUR_BUF_CFG)), wm: None })).filter(|r| r.0 < r.1) }
            else { s.ports[p - 1].as_ref().map(|q| Self::range(&q.alloc)) }
        };
        let mut pending: Vec<usize> = (0..3).filter(|&p| Some(p) != skip && targets[p].is_some() && (p == 0 || self.ports[p - 1].is_some())).collect();
        pending.retain(|&p| {
            let t = targets[p].unwrap();
            if p == 0 { true } else { self.ports[p - 1].as_ref().map_or(false, |q| q.alloc.plane != t.plane || q.alloc.cursor != t.cursor) }
        });
        // Pipe A: skip when its allocation already is the target.
        if let Some(t) = targets[0] {
            let (pl, cu) = (range_of(h.r(PLANE_BUF_CFG)), range_of(h.r(CUR_BUF_CFG)));
            if pl == t.plane && cu == t.cursor { pending.retain(|&p| p != 0); }
        }
        while !pending.is_empty() {
            let mut progressed = false;
            let mut i = 0;
            while i < pending.len() {
                let p = pending[i];
                let t = targets[p].unwrap();
                let nr = Self::range(&t);
                let clash = (0..3).any(|o| o != p && Some(o) != skip && cur(self, o).map_or(false, |r| super::ddb::overlaps(r, nr)));
                if clash { i += 1; continue; }
                if p == 0 {
                    if !h.ddb_reconfigure_a(t.plane, t.cursor, t.wm) { return Err(ExtErr::Timeout); }
                } else {
                    let port = self.ports[p - 1].as_mut().unwrap();
                    let mut ops = plane_alloc_ops(p as u32, &t, &port.req.t);
                    ops.push(Op::W(b(PLANE_SURF, p as u32), h.r(b(PLANE_SURF, p as u32)), String::from("PLANE_SURF re-arm")));
                    ops.push(Op::Frames { pipe: p as u32, n: 1 });
                    run(h, &ops)?;
                    port.alloc = t;
                }
                pending.remove(i);
                progressed = true;
            }
            if !progressed { return Err(ExtErr::NoDdb); }
        }
        Ok(())
    }

    /// Light up HDMI on extra pipe `r.pipe` (design §1.1). On failure every
    /// completed step is unwound and nothing is left behind.
    pub fn enable_hdmi<H: DispHw>(&mut self, h: &H, r: HdmiReq) -> Result<(), ExtErr> {
        let (id, params) = self.check_hdmi(h, &r)?;
        self.enable_port(h, r, id, |alloc| HdmiPort::new(r, id, params, alloc), "")
    }

    /// Everything `enable_dp` would reject, without touching hardware: the
    /// DPLL (any of 1..3), the link configuration and the DDB plan.
    pub fn check_dp<H: DispHw + ?Sized>(&self, h: &H, r: &HdmiReq, cfg: &dp::DpCfg) -> Result<(u32, dp_train::Link), ExtErr> {
        self.check_dp_ex(h, r, cfg, None)
    }

    fn check_dp_ex<H: DispHw + ?Sized>(&self, h: &H, r: &HdmiReq, cfg: &dp::DpCfg, all: Option<&[HdmiReq]>) -> Result<(u32, dp_train::Link), ExtErr> {
        if self.tripped { return Err(ExtErr::Tripped); }
        if !(1..=2).contains(&r.pipe) || !(1..=2).contains(&r.port) { return Err(ExtErr::Inval); }
        self.check_free(r, all)?;
        let t = &r.t;
        if t.clock == 0 || t.hd == 0 || t.ht <= t.hd || t.vd == 0 || t.vt <= t.vd || r.pitch < t.hd * 4 { return Err(ExtErr::Inval); }
        if r.cdclk_khz != 0 && t.clock > r.cdclk_khz {
            h.log(&format!("extpipe: DP {} kHz exceeds the current cdclk {} kHz (cdclk is not raised); refused", t.clock, r.cdclk_khz));
            return Err(ExtErr::Inval);
        }
        let Some(link) = dp_train::choose_link(t.clock, &cfg.caps, cfg.force_rate, cfg.force_lanes) else {
            h.log(&format!("extpipe: DP {} kHz fits no link (sink max rate 0x{:02x} x{})", t.clock, cfg.caps.max_rate, cfg.caps.max_lanes));
            return Err(ExtErr::Inval);
        };
        let id = self.dplls.peek(Self::busy_dplls(h)).ok_or(ExtErr::NoPll)?;
        self.check_ddb(h, r, all)?;
        Ok((id, link))
    }

    /// Light up DP SST on extra pipe `r.pipe` / DDI `r.port` (design §2.2).
    pub fn enable_dp<H: DispHw>(&mut self, h: &H, r: HdmiReq, cfg: dp::DpCfg) -> Result<(), ExtErr> {
        let (id, link) = self.check_dp(h, &r, &cfg)?;
        let st = dp::DpState::new(cfg, link);
        self.enable_port(h, r, id, |alloc| HdmiPort::new_dp(r, id, st, alloc), " DP")
    }

    fn enable_port<H: DispHw>(&mut self, h: &H, r: HdmiReq, id: u32, mk: impl FnOnce(PlaneAlloc) -> HdmiPort, kind: &str) -> Result<(), ExtErr> {
        let idx = r.pipe as usize - 1;
        let first = self.ports.iter().all(|p| p.is_none());
        let widths = self.widths(h, Some(&r), None);
        let allocs = self.allocs(h, widths, core::slice::from_ref(&r))?;
        let alloc = allocs[r.pipe as usize].ok_or(ExtErr::Inval)?;
        self.dplls.owner[id as usize - 1] = Some(idx as u8);
        let mut port = mk(alloc);
        if let Err(e) = port.pre_enable(h) { port.release_power(h); self.dplls.free(id); return Err(e); }
        // SAGV off before the first extra pipe's DDB transition.
        let sagv_now = if first { h.sagv_off() } else { false };
        if sagv_now { self.sagv_taken = true; }
        // Shrink the live pipes; the new pipe is not live yet.
        if let Err(e) = self.transition(h, &allocs, Some(r.pipe as usize)) {
            port.disable(h); port.post_disable(h); port.release_power(h); self.dplls.free(id);
            self.sagv_unwind(h, first);
            return Err(e);
        }
        if let Err(e) = port.enable(h) {
            port.release_power(h); self.dplls.free(id);
            self.ports[idx] = None;
            let _ = self.regrow(h);
            self.sagv_unwind(h, first);
            return Err(e);
        }
        if pipe_underrun(h, r.pipe) { self.underruns[idx] += 1; h.log("extpipe: underrun while enabling"); }
        let link = port.dp.as_ref().map(|d| format!(" link 0x{:02x} x{}", d.link.rate, d.link.lanes)).unwrap_or_default();
        self.ports[idx] = Some(port);
        set_link_bad(r.port, false);
        h.log(&format!("extpipe: pipe {} DDI {} DPLL{} {}x{} {} kHz{}{} up", ['B', 'C'][idx], r.port, id, r.t.hd, r.t.vd, r.t.clock, kind, link));
        Ok(())
    }

    /// An HPD event on DDI `ddi` (kernel: from `hpd_event`'s hook). DP: a short
    /// pulse, or a long one with the sink still there, checks the link of a lit
    /// port; a failed retrain sets `link-status` BAD.
    pub fn hpd<H: DispHw>(&mut self, h: &H, ddi: u32, _long_pulse: bool, connected: bool) -> Option<LinkState> {
        let port = self.ports.iter_mut().flatten().find(|p| p.req.port == ddi && p.dp.is_some())?;
        let st = if connected { port.check_link(h) } else { LinkState::Gone };
        set_link_bad(ddi, st != LinkState::Good);
        if st != LinkState::Good { h.log(&format!("extpipe: DDI {} link {:?}: link-status BAD", ddi, st)); }
        Some(st)
    }

    /// The DP link of the lit extra pipe `idx` (0 = B) is bad: only a new enable brings it back.
    pub fn link_is_bad(&self, idx: usize) -> bool {
        self.ports[idx].as_ref().map_or(false, |p| p.dp.is_some() && link_bad(p.req.port))
    }

    fn sagv_unwind<H: DispHw + ?Sized>(&mut self, h: &H, first: bool) {
        if first && self.sagv_taken && self.ports.iter().all(|p| p.is_none()) { h.sagv_restore(); self.sagv_taken = false; }
    }

    /// Grow the remaining pipes back to their share (after a disable).
    fn regrow<H: DispHw + ?Sized>(&mut self, h: &H) -> Result<(), ExtErr> {
        let widths = self.widths(h, None, None);
        let allocs = self.allocs(h, widths, &[])?;
        self.transition(h, &allocs, None)
    }

    /// Turn extra pipe `pipe` (1 = B, 2 = C) off (design §1.3).
    pub fn disable_pipe<H: DispHw>(&mut self, h: &H, pipe: u32) {
        let idx = pipe as usize - 1;
        let Some(mut port) = self.ports[idx].take() else { return };
        port.post_disable(h);
        self.dplls.free(port.id);
        // DDB: grow the neighbours only after the plane-off latched.
        let _ = self.regrow(h);
        port.release_power(h);
        self.sagv_unwind(h, true);
        h.log(&format!("extpipe: pipe {} off", ['B', 'C'][idx]));
    }

    /// Disable every extra pipe (console restore, breaker, suspend, kexec).
    pub fn disable_all<H: DispHw>(&mut self, h: &H) {
        for pipe in [2u32, 1] { self.disable_pipe(h, pipe); }
    }

    /// The circuit breaker: pipe A underruns seen while extra pipes are lit.
    pub fn trip<H: DispHw>(&mut self, h: &H) {
        self.tripped = true;
        h.log("extpipe: breaker tripped");
        self.disable_all(h);
    }

    /// The pipe-A underrun watcher: `total` is the running pipe A underrun count.
    /// Follows the counter while no extra pipe is lit; trips the breaker once
    /// `BREAKER_UNDERRUNS` more frames underran since the pipes went live.
    /// Returns true when it tripped now.
    pub fn watch<H: DispHw>(&mut self, h: &H, total: u32) -> bool {
        if self.ports.iter().all(|p| p.is_none()) || self.tripped { self.a_base = total; return false; }
        if total.wrapping_sub(self.a_base) >= BREAKER_UNDERRUNS { self.trip(h); return true; }
        false
    }

    /// The `/proc/i915 extpipe:` line.
    pub fn proc_line<H: DispHw + ?Sized>(&self, h: &H, sagv_on: bool) -> String {
        let st = |i: usize| match &self.ports[i] { Some(p) => match &p.dp { Some(d) => format!("DDI{}/DPLL{} dp 0x{:02x}x{}", p.req.port, p.id, d.link.rate, d.link.lanes), None => format!("DDI{}/DPLL{}", p.req.port, p.id) }, None => String::from("off") };
        let own = |i: usize| match self.dplls.owner[i] { Some(p) => format!("{}", ['B', 'C'][p as usize]), None => String::from("-") };
        format!("extpipe: B {} C {} dpll 1:{} 2:{} 3:{} refs PW2 {} DDI_B_IO {} DDI_C_IO {} sagv {} tripped {} underruns B/C {}/{}",
                st(0), st(1), own(0), own(1), own(2), h.pw_refs(Pw::Pw2), h.pw_refs(Pw::DdiBIo), h.pw_refs(Pw::DdiCIo),
                if sagv_on { "on" } else { "off" }, self.tripped as u8, self.underruns[0], self.underruns[1])
    }
}

fn range_of(v: u32) -> (u32, u32) { if v == 0 { (0, 0) } else { (v & 0x7FF, ((v >> 16) & 0x7FF) + 1) } }

// ---------------------------------------------------------------------------
// Lane hpdpipe: policy for lit extra pipes whose sink went away, and for
// suspend/resume. Pure: the kernel shell (`pipeb.rs`) feeds it the cached
// connector state. Connector ids are opaque (`usize`).

/// Last close of the DRM master / nobody holds the display: which lit pipes to
/// turn off. A pipe whose connector is gone goes (Linux lastclose -> fbdev restore);
/// a pipe with a live sink stays lit.
pub fn dead_pipes(lit: [Option<usize>; 2], connected: &dyn Fn(usize) -> bool) -> [bool; 2] {
    [lit[0].map_or(false, |c| !connected(c)), lit[1].map_or(false, |c| !connected(c))]
}

/// The sweep, run with the pipe locks held: take the connector of every lit slot of `cur` (the
/// live state, read after the locks were taken, so a concurrent relight is seen), clear the slots
/// whose sink is gone and return which they were.
pub fn sweep_cur<T>(cur: &mut [Option<T>; 2], conn: &dyn Fn(&T) -> usize, connected: &dyn Fn(usize) -> bool) -> [bool; 2] {
    let dead = dead_pipes([cur[0].as_ref().map(conn), cur[1].as_ref().map(conn)], connected);
    for p in 0..2 { if dead[p] { cur[p] = None; } }
    dead
}

/// Resume: which saved pipes (connector, EDID signature at suspend) come back.
/// `now(conn)` gives the connector's present `(connected, signature)`. A pipe
/// returns only when the same sink is still there (Linux `intel_display_resume`
/// recommits the duplicated state; a changed or removed sink is left to the
/// compositor, which learns of it through the uevent).
pub fn restore_pipes(saved: [Option<(usize, u64)>; 2], now: &dyn Fn(usize) -> Option<(bool, u64)>) -> [bool; 2] {
    let ok = |s: Option<(usize, u64)>| s.map_or(false, |(c, sig)| now(c) == Some((true, sig)));
    [ok(saved[0]), ok(saved[1])]
}

/// FNV-1a 64: the EDID signature of a connector.
pub fn sig_of(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes { h ^= b as u64; h = h.wrapping_mul(0x0000_0100_0000_01b3); }
    h
}
