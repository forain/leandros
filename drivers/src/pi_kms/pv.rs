//! Pixelvalve timing math and vblank-interrupt decisions for `pi_kms` (pure, host-tested).
//! Layout from Linux `vc4_crtc_config_pv` (ppc = 1 on BCM2712, so no pixel division).

use super::regs::*;

/// A mode as the pixelvalve registers hold it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PvTiming {
    pub hactive: u32, pub hsync: u32, pub hbp: u32, pub hfp: u32,
    pub vactive: u32, pub vsync: u32, pub vbp: u32, pub vfp: u32,
}

impl PvTiming {
    pub fn htotal(&self) -> u32 { self.hactive + self.hsync + self.hbp + self.hfp }
    pub fn vtotal(&self) -> u32 { self.vactive + self.vsync + self.vbp + self.vfp }
    /// Refresh in millihertz for a TMDS/pixel clock of `clock_khz` (0 when unknown).
    pub fn refresh_mhz(&self, clock_khz: u32) -> u32 {
        let t = self.htotal() as u64 * self.vtotal() as u64;
        if t == 0 { 0 } else { (clock_khz as u64 * 1_000_000 / t) as u32 }
    }
    /// Pixel clock (kHz) that gives `refresh_mhz` for this raster.
    pub fn clock_for_refresh(&self, refresh_mhz: u32) -> u32 {
        (self.htotal() as u64 * self.vtotal() as u64 * refresh_mhz as u64 / 1_000_000) as u32
    }
}

pub fn decode(horza: u32, horzb: u32, verta: u32, vertb: u32) -> PvTiming {
    PvTiming {
        hsync: horza & 0xffff, hbp: horza >> 16,
        hactive: horzb & 0xffff, hfp: horzb >> 16,
        vsync: verta & 0xffff, vbp: verta >> 16,
        vactive: vertb & 0xffff, vfp: vertb >> 16,
    }
}

/// (HORZA, HORZB, VERTA, VERTB), the exact values `vc4_crtc_config_pv` writes.
pub fn encode(t: &PvTiming) -> (u32, u32, u32, u32) {
    (t.hbp << 16 | t.hsync, t.hfp << 16 | t.hactive, t.vbp << 16 | t.vsync, t.vfp << 16 | t.vactive)
}

/// Is the pixelvalve running video: CONTROL.EN and V_CONTROL.VIDEN.
pub fn pv_running(control: u32, v_control: u32) -> bool {
    control & PV_CONTROL_EN != 0 && v_control & PV_VCONTROL_VIDEN != 0
}

/// What the interrupt handler does for one INTSTAT read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IrqAction { pub ack: u32, pub vblank: bool }

/// Only VFP_START is ours; any other pending bit is left alone (the firmware may use it).
pub fn irq_action(intstat: u32) -> IrqAction {
    let v = intstat & PV_INT_VFP_START;
    IrqAction { ack: v, vblank: v != 0 }
}

/// INTEN value while we want vblank interrupts: the firmware's bits plus VFP_START.
pub fn inten_on(fw_inten: u32) -> u32 { fw_inten | PV_INT_VFP_START }
/// INTEN value to restore when vblank interrupts are no longer wanted.
pub fn inten_off(fw_inten: u32) -> u32 { fw_inten }

/// Wrapping vblank counter advance between two 32-bit HD FRAME_COUNT reads.
pub fn frames_between(prev: u32, now: u32) -> u32 { now.wrapping_sub(prev) }

/// Pixels per clock the pixelvalve runs at: the PV counts `hactive` in clocks, the HVS channel in
/// pixels (measured on the Pi 5: 1080p60 has PV hactive 960 + total 1100, i.e. 2 pixels per clock).
pub fn infer_ppc(channel_width: u32, pv_hactive: u32) -> Option<u32> {
    if pv_hactive == 0 { return None; }
    match channel_width / pv_hactive {
        r @ (1 | 2 | 4) if r * pv_hactive == channel_width => Some(r),
        _ => None,
    }
}

impl PvTiming {
    /// The timing in pixels (every horizontal field times `ppc`).
    pub fn in_pixels(&self, ppc: u32) -> PvTiming {
        PvTiming { hactive: self.hactive * ppc, hsync: self.hsync * ppc, hbp: self.hbp * ppc, hfp: self.hfp * ppc, ..*self }
    }
}
