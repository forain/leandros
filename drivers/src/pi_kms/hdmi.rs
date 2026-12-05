//! BCM2712 HDMI encoder + pixelvalve bring-up for `pi.kms=2` (Linux rpi-6.12.y `vc4_hdmi.c`,
//! `vc4_crtc.c`, `vc4_hdmi_phy.c`; register layout `vc6_hdmi_hdmiN_fields`). The pure parts are in
//! `timing` / `hdmi_phy` / `clk` / `edid` / `ddc`; this file touches the hardware. Everything runs
//! in task context (sleeps are busy waits so the kexec stop hook can use them too).

use leandros_lib::mmio::{Mmio, MmioRd};
use mm::kva::{ioremap, CacheMode};

use super::hdmi_phy::{self, Block};
use super::{clk, ddc, edid, timing};
use super::regs::*;
use timing::Mode;

const BASE: u64 = 0x10_0000_0000;
/// Per port: hdmi, dvp (clock stop / vec cfg), phy, rm, csc, packet RAM.
const HDMI: [u64; 2] = [BASE + 0x7c70_1400, BASE + 0x7c70_6400];
const DVP: [u64; 2] = [BASE + 0x7c70_1000, BASE + 0x7c70_6000];
const PHY: [u64; 2] = [BASE + 0x7c70_1d00, BASE + 0x7c70_6d00];
const RM: [u64; 2] = [BASE + 0x7c70_2000, BASE + 0x7c70_7000];
const CSC: [u64; 2] = [BASE + 0x7c70_0100, BASE + 0x7c70_0180];
const PKT: [u64; 2] = [BASE + 0x7c70_3800, BASE + 0x7c70_8800];
/// Reset-line block (`brcm,brcm2711-dvp`): SW_INIT at +4, hdmi N reset = bit N+1.
const DVP_RST: u64 = BASE + 0x7c70_0000;

// hdmi block
const FIFO_CTL: usize = 0x07c;
const RAM_PACKET_CONFIG: usize = 0x0c4;
const SCHED: usize = 0x0e8;
const HORZA: usize = 0x0ec;
const HORZB: usize = 0x0f0;
const VERTA0: usize = 0x0f4;
const VERTB0: usize = 0x0f8;
const VERTA1: usize = 0x100;
const VERTB1: usize = 0x104;
const MISC_CONTROL: usize = 0x114;
const DEEP_COLOR_1: usize = 0x18c;
const GCP_CONFIG: usize = 0x194;
const GCP_WORD_1: usize = 0x198;
const HOTPLUG: usize = 0x1c8;
// hd block (shared)
const HD_DVP_CTL: usize = 0x00;
const HD_VID_CTL: [usize; 2] = [0x44, 0x48];
// dvp range
const CLOCK_STOP: usize = 0x0bc;
const VEC_CFG: usize = 0x0f0;
const VEC_XBAR: usize = 0x0f4;
// pixelvalve extras
const PV_VSYNCD_EVEN: usize = 0x08;
const PV_MUX_CFG: usize = 0x34;
const PV_PIPE_INIT_CTRL: usize = 0x94;

const SCHED_MODE_HDMI: u32 = 1 << 0;
const SCHED_HDMI_ACTIVE: u32 = 1 << 1;
const SCHED_MANUAL_FORMAT: u32 = 1 << 15;
const SCHED_IGNORE_VSYNC_PREDICTS: u32 = 1 << 5;
const VID_ENABLE: u32 = 1 << 31;
const VID_UNDERFLOW_EN: u32 = 1 << 30;
const VID_FRAME_COUNTER_RESET: u32 = 1 << 29;
const VID_CLRRGB: u32 = 1 << 23;
const VID_BLANKPIX: u32 = 1 << 18;
const VID_BLANK_INSERT_EN: u32 = 1 << 16;
const RAM_PACKET_ENABLE: u32 = 1 << 16;
const FIFO_MASTER_SLAVE_N: u32 = 1 << 0;
const FIFO_RECENTER: u32 = 1 << 6;
const FIFO_RECENTER_DONE: u32 = 1 << 14;
const FIFO_VALID_WRITE_MASK: u32 = 0xefff;
const CLOCK_STOP_PIXEL: u32 = 1 << 1;
const AVI_PACKET_ID: usize = 2;
pub const PACKET_STRIDE: usize = 0x24;

fn log(s: &str) { crate::pci::serial_debug(s); }

/// Mapped registers of one HDMI port.
#[derive(Clone, Copy)]
pub struct Port {
    pub n: usize,
    hdmi: usize, dvp: usize, phy: usize, rm: usize, csc: usize, pkt: usize, hd: usize, rst: usize,
}

fn rd(base: usize, off: usize) -> u32 { unsafe { ((base + off) as *const u32).mmio_read() } }
fn wr(base: usize, off: usize, v: u32) { unsafe { <u32 as Mmio>::mmio_write((base + off) as *mut u32, v) } }

/// Busy wait; also usable where sleeping is not (kexec stop hook).
pub fn delay_ns(ns: u64) {
    let t0 = sched::monotonic_ns();
    while sched::monotonic_ns().wrapping_sub(t0) < ns { core::hint::spin_loop(); }
}

pub fn map_port(n: usize, hd: usize) -> Option<Port> {
    let m = |p: u64, len: usize| ioremap(p, len, CacheMode::Uncached);
    Some(Port {
        n, hd,
        hdmi: m(HDMI[n], 0x300)?, dvp: m(DVP[n], 0x200)?, phy: m(PHY[n], 0x300)?, rm: m(RM[n], 0x80)?,
        csc: m(CSC[n], 0x30)?, pkt: m(PKT[n], 0x200)?, rst: m(DVP_RST, 0x10)?,
    })
}

impl Port {
    pub fn sched(&self) -> u32 { rd(self.hdmi, SCHED) }
    /// `HDMI_RM_OFFSET` readback (the PHY PLL ratio actually programmed).
    pub fn rm_offset_reg(&self) -> u32 { rd(self.rm, hdmi_phy::RM_OFFSET) }
    pub fn active(&self) -> bool { self.sched() & SCHED_HDMI_ACTIVE != 0 }
    pub fn connected(&self) -> bool { rd(self.hdmi, HOTPLUG) & 1 != 0 }
    pub fn frames(&self) -> u32 { rd(self.hd, HD_FRAME_COUNT[self.n]) }
    pub fn vid_ctl(&self) -> u32 { rd(self.hd, HD_VID_CTL[self.n]) }
    /// A one-line register summary for the logs.
    pub fn summary(&self) -> alloc::string::String {
        use alloc::format;
        format!("sched={:#x} vid_ctl={:#x} fifo={:#x} ram_cfg={:#x} horza={:#x} horzb={:#x} verta0={:#x} vertb0={:#x} vertb1={:#x} misc={:#x} dvp_ctl={:#x} clkstop={:#x} phy_reset={:#x} phy_pwr={:#x} pll_reset={:#x} rm={:#x}",
            self.sched(), self.vid_ctl(), rd(self.hdmi, FIFO_CTL), rd(self.hdmi, RAM_PACKET_CONFIG), rd(self.hdmi, HORZA), rd(self.hdmi, HORZB),
            rd(self.hdmi, VERTA0), rd(self.hdmi, VERTB0), rd(self.hdmi, VERTB1), rd(self.hdmi, MISC_CONTROL), rd(self.hd, HD_DVP_CTL), rd(self.dvp, CLOCK_STOP),
            rd(self.phy, hdmi_phy::PHY_RESET_CTL), rd(self.phy, hdmi_phy::PHY_POWERUP_CTL), rd(self.phy, hdmi_phy::PHY_PLL_RESET_CTL), rd(self.rm, hdmi_phy::RM_OFFSET))
    }
}

// ---- firmware ----

pub fn fw_set_clock(id: u32, hz: u64) -> Option<u32> {
    let v = crate::rpi_misc::fw_tag(crate::rpi_mailbox::TAG_SET_CLOCK_RATE, &clk::set_rate_vals(id, hz))?;
    Some(v[1])
}
pub fn fw_clock(id: u32, tag: u32) -> Option<u32> {
    crate::rpi_misc::fw_tag(tag, &[id, 0, 0]).map(|v| v[1])
}
/// `NOTIFY_DISPLAY_DONE`: no value words.
pub fn fw_notify_display_done() -> bool {
    let msg = [24u32, 0, crate::rpi_mailbox::TAG_NOTIFY_DISPLAY_DONE, 0, 0, 0];
    let mut out = [0u32; 8];
    matches!(crate::rpi_misc::fw_raw(&msg, &mut out), Ok(n) if n >= 5 && out[1] == 0x8000_0000)
}

/// Raise HSM to `plan.hsm_hz` and set BVB, as `vc4_hdmi_encoder_pre_crtc_configure`. Logs what the
/// firmware answered; a refusal is not fatal (the boot rates already serve the boot mode).
pub fn set_clocks(plan: &clk::Plan) {
    let cur = fw_clock(clk::CLK_HSM, crate::rpi_mailbox::TAG_GET_CLOCK_RATE).unwrap_or(0) as u64;
    let hsm = clk::hsm_request(cur, plan.hsm_hz);
    for id in [clk::CLK_HSM, clk::CLK_BVB] {
        let _ = crate::rpi_misc::fw_tag(crate::rpi_mailbox::TAG_SET_CLOCK_STATE, &clk::set_state_vals(id, true));
    }
    let r1 = hsm.map(|hz| fw_set_clock(clk::CLK_HSM, hz));
    let r2 = fw_set_clock(clk::CLK_BVB, plan.bvb_hz);
    log(&alloc::format!("[pikms] clocks: hsm cur={} want={} set={:?}; bvb want={} set={:?}\n", cur, plan.hsm_hz, r1, plan.bvb_hz, r2));
}

/// After a verified modeset to a smaller mode: lower HSM to `plan.hsm_hz` (`clk::hsm_lower`). Returns
/// (before, after) in Hz, None when nothing was requested. Never called while HDMI1 shares the clock.
pub fn lower_hsm(plan: &clk::Plan) -> Option<(u64, u64)> {
    let cur = fw_clock(clk::CLK_HSM, crate::rpi_mailbox::TAG_GET_CLOCK_RATE).unwrap_or(0) as u64;
    let want = clk::hsm_lower(cur, plan.hsm_hz)?;
    let r = fw_set_clock(clk::CLK_HSM, want);
    let after = fw_clock(clk::CLK_HSM, crate::rpi_mailbox::TAG_GET_CLOCK_RATE).unwrap_or(0) as u64;
    log(&alloc::format!("[pikms] hsm lowered: before={} want={} set={:?} after={}\n", cur, want, r, after));
    Some((cur, after))
}

/// The firmware's HSM clock is at least, and BVB exactly, what `plan` wants: bringing a second port
/// up then needs no clock request at all.
pub fn shared_clocks_serve(plan: &clk::Plan) -> bool {
    let hsm = fw_clock(clk::CLK_HSM, crate::rpi_mailbox::TAG_GET_CLOCK_RATE).unwrap_or(0) as u64;
    let bvb = fw_clock(clk::CLK_BVB, crate::rpi_mailbox::TAG_GET_CLOCK_RATE).unwrap_or(0) as u64;
    log(&alloc::format!("[pikms] shared clocks: hsm={} (want <= {}) bvb={} (want {})\n", hsm, plan.hsm_hz, bvb, plan.bvb_hz));
    clk::hsm_request(hsm, plan.hsm_hz).is_none() && bvb == plan.bvb_hz
}

/// Map the `hdmi` register block of port `n` alone (HPD polling needs nothing else).
pub fn map_hdmi_regs(n: usize) -> Option<usize> { ioremap(HDMI[n], 0x300, CacheMode::Uncached) }
/// `HDMI_HOTPLUG` bit 0 (CONNECTED) of a mapped `hdmi` block.
pub fn hotplug_connected(hdmi_base: usize) -> bool { rd(hdmi_base, HOTPLUG) & 1 != 0 }

// ---- DDC / EDID ----

struct Win(usize);
impl ddc::Bsc for Win {
    fn rd(&mut self, off: usize) -> u32 { rd(self.0, off) }
    fn wr(&mut self, off: usize, v: u32) { wr(self.0, off, v) }
    fn now_ns(&mut self) -> u64 { sched::monotonic_ns() }
}

/// The raw EDID of `port`: up to 4 blocks, block 0 first. Blocks that fail to read are left
/// zeroed (`blocks_ok` counts the valid prefix).
pub struct RawEdid { pub data: [u8; 512], pub blocks: usize }

pub fn read_edid(port: usize) -> Option<RawEdid> {
    let va = ioremap(ddc::PHYS[port], ddc::BLOCK_LEN, CacheMode::Uncached)?;
    let mut w = Win(va);
    ddc::init(&mut w);
    let mut out = RawEdid { data: [0; 512], blocks: 0 };
    let mut b0 = [0u8; 128];
    let mut ok = false;
    for _ in 0..3 {
        if ddc::read_block(&mut w, 0, &mut b0).is_ok() && edid::block_ok(&b0, true) { ok = true; break; }
        delay_ns(20_000_000);
    }
    if !ok { let _ = mm::kva::iounmap(va); return None; }
    out.data[..128].copy_from_slice(&b0);
    out.blocks = 1;
    let ext = (b0[126] as usize).min(3);
    for i in 1..=ext {
        let mut b = [0u8; 128];
        if ddc::read_block(&mut w, i as u32, &mut b).is_ok() && edid::block_ok(&b, false) {
            out.data[i * 128..(i + 1) * 128].copy_from_slice(&b);
            out.blocks = i + 1;
        } else { break; }
    }
    let _ = mm::kva::iounmap(va);
    Some(out)
}

// ---- pixelvalve ----

fn pv_wr(pv: usize, off: usize, v: u32) { wr(pv, off, v) }
fn pv_rd(pv: usize, off: usize) -> u32 { rd(pv, off) }

/// `vc4_crtc_disable` first half: stop video, drop the packets, blank, stop the pixelvalve.
pub fn disable_pre_hvs(p: &Port, pv: usize) {
    pv_wr(pv, PV_V_CONTROL, pv_rd(pv, PV_V_CONTROL) & !PV_VCONTROL_VIDEN);
    let t0 = sched::monotonic_ns();
    while pv_rd(pv, PV_V_CONTROL) & PV_VCONTROL_VIDEN != 0 && sched::monotonic_ns().wrapping_sub(t0) < 2_000_000 { core::hint::spin_loop(); }
    delay_ns(20_000_000); // stuck-pixel workaround (BCM2711), kept
    wr(p.hdmi, RAM_PACKET_CONFIG, RAM_PACKET_ENABLE);
    wr(p.hd, HD_VID_CTL[p.n], rd(p.hd, HD_VID_CTL[p.n]) | VID_CLRRGB);
    wr(p.hd, HD_VID_CTL[p.n], rd(p.hd, HD_VID_CTL[p.n]) | VID_BLANKPIX);
    delay_ns(1_000_000);
    pv_wr(pv, PV_CONTROL, pv_rd(pv, PV_CONTROL) & !PV_CONTROL_EN);
    pv_wr(pv, PV_CONTROL, pv_rd(pv, PV_CONTROL) | 2); // FIFO_CLR
}

/// `vc4_hdmi_encoder_post_crtc_powerdown`: blank, PHY off.
pub fn powerdown(p: &Port) {
    wr(p.hd, HD_VID_CTL[p.n], rd(p.hd, HD_VID_CTL[p.n]) | VID_BLANKPIX);
    for (b, o, v) in hdmi_phy::phy_disable_writes() {
        wr(if b == Block::Phy { p.phy } else { p.rm }, o, v);
    }
}

fn reset_pulse(p: &Port) {
    // reset-simple on the dvp block: the idle value of the line's SW_INIT bit is whatever it reads
    // now (the port runs); pulse it to the opposite and put the idle value back.
    let bit = 1u32 << (1 + p.n);
    let cur = rd(p.rst, 0x04);
    wr(p.rst, 0x04, cur ^ bit);
    delay_ns(1_000_000);
    wr(p.rst, 0x04, cur);
    delay_ns(1_000_000);
}

fn rmw(base: usize, off: usize, clear: u32, set: u32) { wr(base, off, (rd(base, off) & !clear) | set); }

fn play_phy(p: &Port, tmds: u64) {
    let mut img = [(Block::Phy, 0usize, 0u32); 40];
    let n = hdmi_phy::phy_writes(tmds, &mut img);
    for (b, o, v) in &img[..n] { wr(if *b == Block::Phy { p.phy } else { p.rm }, *o, *v); }
    rmw(p.phy, hdmi_phy::PHY_PLL_RESET_CTL, hdmi_phy::PLL_RESETB, 0);
    rmw(p.phy, hdmi_phy::PHY_PLL_RESET_CTL, 0, hdmi_phy::PLL_RESETB);
}

/// Everything after the HVS channel is running with a valid list: clocks, reset, PHY, HDMI
/// timings, pixelvalve, CSC, video on, scheduler mode, AVI InfoFrame, FIFO recenter. Err names the
/// step that failed to come up.
pub fn enable(p: &Port, pv: usize, mode: &Mode, ppc: u32, sink_hdmi: bool, tmds_hz: u64, pv_ctl: u32) -> Result<(), &'static str> {
    if p.n == 0 {
        set_clocks(&clk::plan(tmds_hz));
    } else if !shared_clocks_serve(&clk::plan(tmds_hz)) {
        // HSM / BVB are one pair of firmware clocks for both ports: never retune them under a live HDMI0.
        return Err("the shared hdmi clocks would have to change");
    }
    // vc5_hdmi_reset + pre_crtc_configure
    reset_pulse(p);
    if p.n == 0 { wr(p.hd, HD_DVP_CTL, 0); } // shared hd register: port 1 must not touch the live port 0
    rmw(p.dvp, CLOCK_STOP, 0, CLOCK_STOP_PIXEL);
    play_phy(p, tmds_hz);
    rmw(p.hdmi, SCHED, 0, SCHED_MANUAL_FORMAT | SCHED_IGNORE_VSYNC_PREDICTS);
    let t = timing::hdmi_timing(mode);
    wr(p.hdmi, HORZA, t.horza);
    wr(p.hdmi, HORZB, t.horzb);
    wr(p.hdmi, VERTA0, t.verta);
    wr(p.hdmi, VERTA1, t.verta);
    wr(p.hdmi, VERTB0, t.vertb_even);
    wr(p.hdmi, VERTB1, t.vertb_odd);
    rmw(p.hdmi, DEEP_COLOR_1, 0x707, 2 << 8); // INIT_PACK_PHASE 2, COLOR_DEPTH 0 (8 bpc)
    rmw(p.hdmi, GCP_WORD_1, 0xffff, 1 << 4); // subpacket byte 1 = 0, byte 0 = CLEAR_AVMUTE
    rmw(p.hdmi, GCP_CONFIG, 0, 1 << 31);
    rmw(p.hdmi, MISC_CONTROL, 0xf, 0); // pixel repetition 1
    wr(p.dvp, CLOCK_STOP, 0);
    // vc4_crtc_config_pv
    pv_wr(pv, PV_CONTROL, pv_rd(pv, PV_CONTROL) & !PV_CONTROL_EN);
    pv_wr(pv, PV_CONTROL, pv_rd(pv, PV_CONTROL) | 2);
    let pt = timing::pv_timing(mode, ppc);
    let (ha, hb, va, vb) = super::pv::encode(&pt);
    pv_wr(pv, 0x0c, ha);
    pv_wr(pv, 0x10, hb);
    pv_wr(pv, PV_V_CONTROL, timing::pv_v_control(ppc));
    pv_wr(pv, PV_VSYNCD_EVEN, 0);
    pv_wr(pv, 0x14, va);
    pv_wr(pv, 0x18, vb);
    pv_wr(pv, PV_MUX_CFG, timing::PV_MUX_NO_SWAP);
    pv_wr(pv, PV_PIPE_INIT_CTRL, timing::PV_PIPE_INIT);
    pv_wr(pv, PV_CONTROL, timing::pv_control(pv_ctl));
    pv_wr(pv, PV_CONTROL, pv_rd(pv, PV_CONTROL) | PV_CONTROL_EN);
    // pre_crtc_enable: CSC (RGB), FIFO
    let lim = timing::limited_range(mode);
    let csc = timing::csc_rgb(lim);
    for (i, w) in csc.iter().enumerate() { wr(p.csc, 0x04 + i * 4, *w); }
    wr(p.dvp, VEC_CFG, 0);
    wr(p.dvp, VEC_XBAR, 0x354021);
    wr(p.csc, 0x2c, 0);
    wr(p.csc, 0x00, (1 << 2) | 3); // ENABLE | MODE_CUSTOM
    wr(p.hdmi, FIFO_CTL, FIFO_MASTER_SLAVE_N);
    pv_wr(pv, PV_V_CONTROL, pv_rd(pv, PV_V_CONTROL) | PV_VCONTROL_VIDEN);
    // post_crtc_enable
    let vid = (rd(p.hd, HD_VID_CTL[p.n]) & !(1 << 28 | 1 << 27))
        | VID_ENABLE | VID_CLRRGB | VID_UNDERFLOW_EN | VID_FRAME_COUNTER_RESET | VID_BLANK_INSERT_EN | timing::vid_ctl_polarity(mode);
    wr(p.hd, HD_VID_CTL[p.n], vid);
    wr(p.hd, HD_VID_CTL[p.n], rd(p.hd, HD_VID_CTL[p.n]) & !VID_BLANKPIX);
    let want_active = sink_hdmi;
    if sink_hdmi { rmw(p.hdmi, SCHED, 0, SCHED_MODE_HDMI); } else { rmw(p.hdmi, SCHED, SCHED_MODE_HDMI, 0); }
    let t0 = sched::monotonic_ns();
    while (rd(p.hdmi, SCHED) & SCHED_HDMI_ACTIVE != 0) != want_active {
        if sched::monotonic_ns().wrapping_sub(t0) > 1_000_000_000 { return Err("hdmi scheduler HDMI_ACTIVE did not follow MODE_HDMI"); }
        core::hint::spin_loop();
    }
    if sink_hdmi { write_avi(p, mode); }
    recenter_fifo(p)
}

fn write_avi(p: &Port, mode: &Mode) {
    let words = crate::hdmi_audio::pure::infoframe_words(&timing::avi_infoframe(mode));
    let bit = 1u32 << AVI_PACKET_ID;
    let cfg = rd(p.hdmi, RAM_PACKET_CONFIG);
    wr(p.hdmi, RAM_PACKET_CONFIG, cfg & !bit);
    let t0 = sched::monotonic_ns();
    while rd(p.hdmi, 0x0cc) & bit != 0 && sched::monotonic_ns().wrapping_sub(t0) < 100_000_000 { core::hint::spin_loop(); }
    for (i, w) in words.iter().enumerate() { wr(p.pkt, AVI_PACKET_ID * PACKET_STRIDE + i * 4, *w); }
    wr(p.hdmi, RAM_PACKET_CONFIG, rd(p.hdmi, RAM_PACKET_CONFIG) | bit | RAM_PACKET_ENABLE);
}

fn recenter_fifo(p: &Port) -> Result<(), &'static str> {
    let drift = rd(p.hdmi, FIFO_CTL) & FIFO_VALID_WRITE_MASK;
    wr(p.hdmi, FIFO_CTL, drift & !FIFO_RECENTER);
    wr(p.hdmi, FIFO_CTL, drift | FIFO_RECENTER);
    delay_ns(1_050_000);
    wr(p.hdmi, FIFO_CTL, drift & !FIFO_RECENTER);
    wr(p.hdmi, FIFO_CTL, drift | FIFO_RECENTER);
    let t0 = sched::monotonic_ns();
    while rd(p.hdmi, FIFO_CTL) & FIFO_RECENTER_DONE == 0 {
        if sched::monotonic_ns().wrapping_sub(t0) > 5_000_000 { return Err("hdmi fifo recenter timed out"); }
        core::hint::spin_loop();
    }
    Ok(())
}
