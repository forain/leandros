//! DP SST on DDI B/C for the extra pipes (lane lapmulti-dp, design §2;
//! Linux intel_ddi_pre_enable_dp / intel_dp.c / intel_dp_link_training.c v6.6).
//!
//! The enable plan is the same `Group` list the HDMI path uses (so the dry-run
//! and the golden traces cover it); only the link bring-up (DPCD, DDI buffer,
//! training with rate/lane fallback) runs code between the groups. USB-C
//! DP-in goes through the same DDI: nothing here is Type-C specific.
//!
//! Everything goes through `DispHw`, so it runs unchanged on the real MMIO,
//! on `SimHw` + `SimSink` (QEMU `i915.pipeb_stub=2`, host tests) and behind
//! `Guard`. No kernel dependencies: also compiled by drivers/i915-tests.

use alloc::format;
use alloc::vec::Vec;

use super::buf_trans::{self, Entry};
use super::disphw::{DispHw, Pw};
use super::dp_train::*;
use super::dpll;
use super::extpipe::*;

const DDI_BUF_CTL: u32 = 0x64000;
const DP_TP_CTL: u32 = 0x64040;
const DP_TP_STATUS: u32 = 0x64044;
const TRANS_CLK_SEL: u32 = 0x46140;
const TRANS_FUNC: u32 = 0x60400;
const PIPE_DATA_M1: u32 = 0x60030;
const TRANS_MSA_MISC: u32 = 0x60410;
const TP_ENABLE: u32 = 1 << 31;
const TP_ENHANCED: u32 = 1 << 18;
const TP_PAT1: u32 = 0;
const TP_PAT2: u32 = 1 << 8;
const TP_PAT3: u32 = 4 << 8;
const TP_IDLE: u32 = 2 << 8;
const TP_NORMAL: u32 = 3 << 8;

const fn blk(a: u32, pipe: u32) -> u32 { a + 0x1000 * pipe }

/// What the caller knows about the sink and the knobs (`i915.dp_rate`,
/// `dp_lanes`, `dp_tps3`).
#[derive(Clone, Copy, Debug)]
pub struct DpCfg {
    /// AUX channel of the port (1 = B, 2 = C).
    pub ch: u8,
    pub caps: DpCaps,
    pub force_rate: u8,
    pub force_lanes: u8,
    /// `i915.dp_tps3` != 0: use TPS3 at HBR2 when the sink supports it.
    pub tps3: bool,
    /// `i915.dp_normal_late=1`: the idle pattern after training, pixels only once the transcoder
    /// runs (Linux before gen9; gen9 sends pixels right after training, the default here).
    pub normal_late: bool,
    /// PCI device id (selects the DDI_BUF_TRANS table).
    pub devid: u16,
}

#[derive(Clone, Debug)]
pub struct DpState {
    pub cfg: DpCfg,
    pub link: Link,
    /// Training failures that moved to a lower config.
    pub fallbacks: u32,
    /// Sink is in D0 (we owe it a D3).
    pub powered: bool,
    pub retrains: u32,
}

impl DpState {
    pub fn new(cfg: DpCfg, link: Link) -> Self { DpState { cfg, link, fallbacks: 0, powered: false, retrains: 0 } }
}

/// The DDI_BUF_TRANS DP table for this device (Linux `*_get_buf_trans`).
pub fn dp_table(devid: u16) -> &'static [Entry; 9] {
    if devid >> 8 == 0x59 { buf_trans::kbl_dp_table(devid) } else { &buf_trans::SKL_DP }
}

/// DPLL_CTRL1 LINK_RATE field of a DPCD rate code (Linux `skl_ddi_dp_set_dpll_hw_state`).
fn ctrl1_rate(rate: u8) -> u32 { match rate { RBR => 2, HBR => 1, _ => 0 } }

// ---------------------------------------------------------------------------
// AUX / PHY access on a DispHw

pub struct HwIo<'a> {
    pub h: &'a dyn DispHw,
    pub ch: u8,
    pub port: u32,
    pub enhanced: bool,
    pub table: &'static [Entry; 9],
    /// Sink possibly gone (teardown): one AUX timeout or two DEFERs end a transaction (about 5 ms at most).
    pub quick: bool,
}

impl<'a> HwIo<'a> {
    pub fn new(h: &'a dyn DispHw, req: &HdmiReq, cfg: &DpCfg, enhanced: bool) -> Self {
        HwIo { h, ch: cfg.ch, port: req.port, enhanced, table: dp_table(cfg.devid), quick: false }
    }
    fn tp(&self) -> u32 { DP_TP_CTL + 0x100 * self.port }
    fn buf(&self) -> u32 { DDI_BUF_CTL + 0x100 * self.port }

    /// One native AUX transaction with DEFER retries (x7) and a couple of
    /// timeout retries. `cmd`: 8 write, 9 read.
    fn xfer(&self, cmd: u8, addr: u32, data: &[u8], rlen: usize, out: &mut [u8]) -> Result<usize, DpErr> {
        let mut tx = [0u8; 20];
        tx[0] = cmd << 4 | ((addr >> 16) & 0xf) as u8;
        tx[1] = (addr >> 8) as u8;
        tx[2] = addr as u8;
        let len = if cmd & 1 != 0 { rlen } else { data.len() };
        tx[3] = (len - 1) as u8;
        tx[4..4 + data.len()].copy_from_slice(data);
        let n = 4 + data.len();
        let mut timeouts = 0;
        let (tries, max_to) = if self.quick { (2, 0) } else { (8, 2) };
        for _ in 0..tries {
            let mut rx = [0u8; 20];
            match self.h.aux(self.ch, &tx[..n], &mut rx) {
                Ok(k) => match (rx[0] >> 4) & 3 {
                    0 => { let got = k.saturating_sub(1).min(out.len()); out[..got].copy_from_slice(&rx[1..1 + got]); return Ok(got); }
                    1 => return Err(DpErr::Nack),
                    _ => self.h.udelay(500),
                },
                Err(_) => { timeouts += 1; if timeouts > max_to { return Err(DpErr::Aux); } self.h.udelay(400); }
            }
        }
        Err(DpErr::Aux)
    }
}

impl<'a> DpcdIo for HwIo<'a> {
    fn read(&self, addr: u32, buf: &mut [u8]) -> Result<(), DpErr> {
        let mut o = 0;
        while o < buf.len() {
            let n = (buf.len() - o).min(16);
            let got = self.xfer(9, addr + o as u32, &[], n, &mut buf[o..o + n])?;
            if got == 0 { return Err(DpErr::Aux); }
            o += got;
        }
        Ok(())
    }
    fn write(&self, addr: u32, data: &[u8]) -> Result<(), DpErr> {
        for (i, c) in data.chunks(16).enumerate() { self.xfer(8, addr + 16 * i as u32, c, 0, &mut [])?; }
        Ok(())
    }
}

impl<'a> PhyIo for HwIo<'a> {
    fn set_pattern(&self, p: Pattern) {
        let v = match p { Pattern::Tps1 => TP_PAT1, Pattern::Tps2 => TP_PAT2, Pattern::Tps3 => TP_PAT3, Pattern::Idle => TP_IDLE, Pattern::Normal => TP_NORMAL };
        self.h.w(self.tp(), TP_ENABLE | if self.enhanced { TP_ENHANCED } else { 0 } | v);
        let _ = self.h.r(self.tp());
        if p == Pattern::Idle && self.h.wait(DP_TP_STATUS + 0x100 * self.port, 1 << 25, 1 << 25, 1000).is_err() {
            self.h.log(&format!("extpipe: DP DDI {}: DP_TP_STATUS idle-done timeout", self.port));
        }
    }
    fn set_level(&self, idx: usize) {
        let idx = idx.min(8);
        let o = self.h.r(self.buf());
        self.h.w(self.buf(), (o & !(0xF << 24)) | (idx as u32) << 24);
        let c = self.h.r(buf_trans::DISPIO_CR_TX_BMU_CR0);
        self.h.w(buf_trans::DISPIO_CR_TX_BMU_CR0, buf_trans::iboost_value(c, self.port, self.table[idx].iboost));
    }
    fn udelay(&self, us: u64) { self.h.udelay(us) }
}

/// DPCD 0x000..0x00F.
pub fn read_caps(h: &dyn DispHw, ch: u8, req_port: u32) -> Result<DpCaps, DpErr> {
    let io = HwIo { h, ch, port: req_port, enhanced: false, table: &buf_trans::SKL_DP, quick: false };
    let mut b = [0u8; 16];
    io.read(DPCD_REV, &mut b)?;
    Ok(DpCaps::parse(&b))
}

/// DPCD SET_POWER, 3 tries 1 ms apart (Linux `intel_dp_set_power`).
fn set_power(io: &HwIo, on: bool) -> Result<(), DpErr> {
    let mut r = Err(DpErr::Aux);
    for _ in 0..3 {
        r = io.write(DPCD_SET_POWER, &[if on { 1 } else { 2 }]);
        if r.is_ok() { break; }
        io.h.udelay(1000);
    }
    r
}

// ---------------------------------------------------------------------------
// The plan

/// The enable plan of a DP output, all steps in order. The link bring-up
/// (DPCD, DDI buffer, training) is not an op list: `pre_enable` runs it
/// between `S_CLK` and `S_TIMING`, and `S_DDI` is set there.
pub fn dp_enable_groups(r: &HdmiReq, id: u32, st: &DpState, a: &PlaneAlloc) -> Vec<Group> {
    let (pipe, port, t) = (r.pipe, r.port, &r.t);
    let l = ['B', 'C'][pipe as usize - 1];
    let link = st.link;
    let mut g: Vec<Group> = Vec::new();
    g.push(Group { step: S_PW2, ops: alloc::vec![Op::Get(Pw::Pw2)] });
    g.push(Group { step: S_IO, ops: alloc::vec![Op::Get(Pw::ddi_io(port).unwrap_or(Pw::DdiBIo))] });
    // 2': DPLL, DP mode (no CFGCR)
    g.push(Group { step: S_PLL, ops: alloc::vec![
        Op::Rmw { reg: dpll::DPLL_CTRL1, clear: dpll::ctrl1_mask(id), set: dpll::ctrl1_dp(id, ctrl1_rate(link.rate)),
                  what: format!("DPLL_CTRL1 DPLL{} OVERRIDE|LINK_RATE {}", id, ctrl1_rate(link.rate)) },
        Op::Post(dpll::DPLL_CTRL1),
        Op::Rmw { reg: dpll::pll_ctl(id), clear: 0, set: dpll::PLL_ENABLE, what: format!("PLL{} enable", id) },
        Op::Wait { reg: dpll::DPLL_STATUS, mask: dpll::lock_bit(id), val: dpll::lock_bit(id), us: 5000, what: format!("DPLL lock <= 5 ms") },
    ] });
    // 3, 4', 5: DDI clock select, the 9 DP buffer entries, transcoder clock select
    let tbl = dp_table(st.cfg.devid);
    let mut ops = alloc::vec![Op::Rmw { reg: dpll::DPLL_CTRL2, clear: 1 << (port + 15) | 7 << (port * 3), set: id << (port * 3 + 1) | 1 << (port * 3),
        what: format!("DPLL_CTRL2 clear DDI_CLK_OFF({}), DDI_CLK_SEL={} | SEL_OVERRIDE", port, id) }];
    for (i, e) in tbl.iter().enumerate() {
        ops.push(Op::W(buf_trans::lo_reg(port, i as u32), e.lo, format!("DDI_BUF_TRANS_LO slot {}", i)));
        ops.push(Op::W(buf_trans::hi_reg(port, i as u32), e.hi, format!("DDI_BUF_TRANS_HI slot {}", i)));
    }
    ops.push(Op::W(TRANS_CLK_SEL + 4 * pipe, (port + 1) << 29, format!("TRANS_CLK_SEL_{}", l)));
    g.push(Group { step: S_CLK, ops });
    // e + 6/7: M/N, MSA, timings
    let (dm, dn, lm, ln) = link_m_n(t.clock, &link);
    let mut ops = alloc::vec![
        Op::W(blk(PIPE_DATA_M1, pipe), 63 << 25 | dm, format!("PIPE_DATA_M1_{} TU 64 data_m", l)),
        Op::W(blk(PIPE_DATA_M1, pipe) + 4, dn, format!("PIPE_DATA_N1_{}", l)),
        Op::W(blk(PIPE_DATA_M1, pipe) + 0x10, lm, format!("PIPE_LINK_M1_{}", l)),
        Op::W(blk(PIPE_DATA_M1, pipe) + 0x14, ln, format!("PIPE_LINK_N1_{}", l)),
        Op::W(blk(TRANS_MSA_MISC, pipe), 1 | 1 << 5, format!("TRANS_MSA_MISC_{} SYNC_CLK | 8 bpc", l)),
    ];
    ops.extend(timing_ops(pipe, t));
    g.push(Group { step: S_TIMING, ops });
    // 9': transcoder function, DP SST
    g.push(Group { step: S_FUNC, ops: alloc::vec![
        Op::W(blk(TRANS_FUNC, pipe), 1 << 31 | port << 28 | 2 << 24 | (t.pvsync as u32) << 17 | (t.phsync as u32) << 16 | ((link.lanes as u32 - 1) << 1),
              format!("TRANS_DDI_FUNC_CTL_{} enable, port {}, DP SST, {} lane(s), 8 bpc", l, port, link.lanes)),
    ] });
    g.push(plane_group(pipe, r.pitch, r.surf, t, a));
    g.push(trans_group(pipe));
    g.push(irq_group(pipe));
    g
}

/// The disable ops of one completed step: HDMI's, except the DDI buffer.
pub fn dp_disable_ops(step: u32, r: &HdmiReq, id: u32) -> Vec<Op> {
    if step != S_DDI { return hdmi_disable_ops(step, r, id); }
    let port = r.port;
    alloc::vec![
        Op::Rmw { reg: DDI_BUF_CTL + 0x100 * port, clear: 1 << 31, set: 0, what: format!("DDI_BUF_CTL({}) disable", port) },
        Op::W(DP_TP_CTL + 0x100 * port, TP_PAT1, format!("DP_TP_CTL({}) PAT1, disabled", port)),
        Op::Wait { reg: DDI_BUF_CTL + 0x100 * port, mask: 1 << 7, val: 1 << 7, us: 100, what: format!("DDI_BUF_IS_IDLE") },
    ]
}

// ---------------------------------------------------------------------------
// Bring-up

fn io_of<'a>(p: &HdmiPort, h: &'a dyn DispHw) -> HwIo<'a> {
    let d = p.dp.as_ref().expect("dp port");
    HwIo::new(h, &p.req, &d.cfg, d.link.enhanced)
}

/// Sink to D3 (best effort), once.
pub(super) fn sink_off(p: &mut HdmiPort, h: &dyn DispHw) {
    if !p.dp.as_ref().map_or(false, |d| d.powered) { return; }
    // The sink may be gone (unplug): one bounded try, failure ignored (Linux does not wait on a dead sink either).
    let mut io = io_of(p, h);
    io.quick = true;
    if io.write(DPCD_SET_POWER, &[2]).is_err() { h.log("extpipe: DP: SET_POWER D3 failed (sink gone?)"); }
    if let Some(d) = p.dp.as_mut() { d.powered = false; }
}

/// One bring-up attempt at `st.link`: steps b, c, d, f of design §2.2.
fn link_up(p: &mut HdmiPort, h: &dyn DispHw) -> Result<(), TrainErr> {
    let (link, cfg) = { let d = p.dp.as_ref().unwrap(); (d.link, d.cfg) };
    let io = io_of(p, h);
    let aux = |r: Result<(), DpErr>| r.map_err(|_| TrainErr::Aux);
    // b: LINK_BW_SET + LANE_COUNT_SET, then DOWNSPREAD_CTRL + MAIN_LINK_CHANNEL_CODING_SET
    aux(io.write(DPCD_LINK_BW, &[link.rate, link.lanes | if link.enhanced { 0x80 } else { 0 }]))?;
    aux(io.write(DPCD_DOWNSPREAD, &[0, 1]))?;
    // c: DP_TP_CTL pattern 1, DDI buffer on (a live buffer is turned off first)
    let buf = io.buf();
    if h.r(buf) >> 31 != 0 {
        h.w(buf, h.r(buf) & !(1 << 31));
        let _ = h.wait(buf, 1 << 7, 1 << 7, 100);
    }
    h.w(io.tp(), TP_ENABLE | if link.enhanced { TP_ENHANCED } else { 0 } | TP_PAT1);
    p.steps |= S_DDI;
    h.w(buf, 1 << 31 | (link.lanes as u32 - 1) << 1 | (p.req.lane_rev as u32) << 16);
    let _ = h.r(buf);
    h.udelay(600);
    // d: training, then f: leave training mode
    if let Err(e) = train(&io, &io, &link, &cfg.caps, cfg.tps3) {
        let _ = io.write(DPCD_TRAIN_PAT, &[0]);
        return Err(e);
    }
    aux(io.write(DPCD_TRAIN_PAT, &[0]))?;
    // A retrain happens with the transcoder on: pixels at once.
    io.set_pattern(if cfg.normal_late && p.steps & S_TRANS == 0 { Pattern::Idle } else { Pattern::Normal });
    Ok(())
}

/// The switch to pixels that `normal_late` left for after the transcoder enable.
pub(super) fn send_pixels(p: &HdmiPort, h: &dyn DispHw) { io_of(p, h).set_pattern(Pattern::Normal); }

/// Steps 0-9' of the enable, including training with fallback.
pub(super) fn pre_enable(p: &mut HdmiPort, h: &dyn DispHw) -> Result<(), ExtErr> {
    p.run_steps(h, &[S_PW2, S_IO])?;
    {
        let io = io_of(p, h);
        if set_power(&io, true).is_err() { h.log("extpipe: DP: SET_POWER D0 failed"); return Err(ExtErr::Link); }
        p.dp.as_mut().unwrap().powered = true;
    }
    let mut first = true;
    loop {
        // the PLL runs at the current link rate: a fallback re-programs it
        if p.steps & S_DDI != 0 { run_all(h, &dp_disable_ops(S_DDI, &p.req, p.id)); p.steps &= !S_DDI; }
        if p.steps & S_PLL != 0 { p.undo(h, &[S_PLL]); }
        p.run_steps(h, &[S_PLL])?;
        if first { p.run_steps(h, &[S_CLK])?; first = false; }
        match link_up(p, h) {
            Ok(()) => break,
            Err(TrainErr::Aux) => { h.log("extpipe: DP: AUX failure during link bring-up"); return Err(ExtErr::Link); }
            Err(e) => {
                let d = p.dp.as_mut().unwrap();
                let nx = fallback(d.link, &d.cfg.caps, p.req.t.clock);
                h.log(&format!("extpipe: DP DDI {}: training failed at 0x{:02x} x{} ({:?}): {}", p.req.port, d.link.rate, d.link.lanes, e,
                               match nx { Some(l) => format!("falling back to 0x{:02x} x{}", l.rate, l.lanes), None => format!("no config left") }));
                match nx { Some(l) => { d.link = l; d.fallbacks += 1; } None => return Err(ExtErr::Link) }
            }
        }
    }
    let d = p.dp.as_ref().unwrap();
    h.log(&format!("extpipe: DP DDI {}: link trained 0x{:02x} x{}{}", p.req.port, d.link.rate, d.link.lanes,
                   if d.fallbacks != 0 { format!(" after {} fallback(s)", d.fallbacks) } else { alloc::string::String::new() }));
    p.run_steps(h, &[S_TIMING, S_FUNC])
}

/// A DP short pulse (or a long one with the sink present): read the sink's
/// status, ack the IRQ vector, retrain a link that lost channel EQ.
pub(super) fn check_link(p: &mut HdmiPort, h: &dyn DispHw) -> LinkState {
    let (lanes, caps) = { let d = p.dp.as_ref().unwrap(); (d.link.lanes, d.cfg.caps) };
    let io = io_of(p, h);
    let mut b = [0u8; 2];
    if io.read(DPCD_SINK_COUNT, &mut b).is_err() && io.read(DPCD_SINK_COUNT, &mut b).is_err() { return LinkState::Gone; }
    if b[1] != 0 { let _ = io.write(DPCD_IRQ_VECTOR, &[b[1]]); }
    if b[0] & 0x3f == 0 && caps.dfp { return LinkState::Gone; }
    match link_ok(&io, lanes) {
        Ok(true) => LinkState::Good,
        Err(_) => LinkState::Gone,
        Ok(false) => {
            p.dp.as_mut().unwrap().retrains += 1;
            h.log(&format!("extpipe: DP DDI {}: link lost channel EQ, retraining", p.req.port));
            match link_up(p, h) {
                Ok(()) => LinkState::Good,
                Err(e) => { h.log(&format!("extpipe: DP DDI {}: retrain failed ({:?})", p.req.port, e)); LinkState::Bad }
            }
        }
    }
}
