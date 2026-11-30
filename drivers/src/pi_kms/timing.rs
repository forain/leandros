//! Display modes and the register images a Pi 5 modeset writes (pure, host-tested).
//!
//! Layouts are Linux rpi-6.12.y `vc4_crtc_config_pv` (pixelvalve), `vc5_hdmi_set_timings` (HDMI
//! scheduler) and `vc4_hdmi_encoder_pre_crtc_configure` (clock rates). The pixelvalve counts its
//! horizontal fields in clocks of `ppc` pixels: measured on the first Pi, the firmware's 1080p60
//! has PV hactive 960 (so ppc = 2, `pv::infer_ppc`); the HDMI scheduler counts in pixels.

use super::pv::PvTiming;

pub const FLAG_PHSYNC: u32 = 1;
pub const FLAG_PVSYNC: u32 = 2;

/// One progressive mode (interlaced and pixel-doubled modes are not offered).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mode {
    pub clock_khz: u32,
    pub hdisplay: u32,
    pub hsync_start: u32,
    pub hsync_end: u32,
    pub htotal: u32,
    pub vdisplay: u32,
    pub vsync_start: u32,
    pub vsync_end: u32,
    pub vtotal: u32,
    pub flags: u32,
    /// CEA video identification code, 0 for DMT/other modes.
    pub vic: u8,
}

const fn m(clock_khz: u32, h: [u32; 4], v: [u32; 4], pos_h: bool, pos_v: bool, vic: u8) -> Mode {
    Mode {
        clock_khz, hdisplay: h[0], hsync_start: h[1], hsync_end: h[2], htotal: h[3],
        vdisplay: v[0], vsync_start: v[1], vsync_end: v[2], vtotal: v[3],
        flags: (if pos_h { FLAG_PHSYNC } else { 0 }) | (if pos_v { FLAG_PVSYNC } else { 0 }), vic,
    }
}

/// The CEA-861 progressive modes up to 4K30 (VIC from CTA-861) the driver can offer.
pub const CEA: [Mode; 15] = [
    m(25_175, [640, 656, 752, 800], [480, 490, 492, 525], false, false, 1),
    m(27_000, [720, 736, 798, 858], [480, 489, 495, 525], false, false, 2),
    m(74_250, [1280, 1390, 1430, 1650], [720, 725, 730, 750], true, true, 4),
    m(148_500, [1920, 2008, 2052, 2200], [1080, 1084, 1089, 1125], true, true, 16),
    m(27_000, [720, 732, 796, 864], [576, 581, 586, 625], false, false, 17),
    m(74_250, [1280, 1720, 1760, 1980], [720, 725, 730, 750], true, true, 19),
    m(148_500, [1920, 2448, 2492, 2640], [1080, 1084, 1089, 1125], true, true, 31),
    m(74_250, [1920, 2558, 2602, 2750], [1080, 1084, 1089, 1125], true, true, 32),
    m(74_250, [1920, 2448, 2492, 2640], [1080, 1084, 1089, 1125], true, true, 33),
    m(74_250, [1920, 2008, 2052, 2200], [1080, 1084, 1089, 1125], true, true, 34),
    m(297_000, [3840, 5116, 5204, 5500], [2160, 2168, 2178, 2250], true, true, 93),
    m(297_000, [3840, 4896, 4984, 5280], [2160, 2168, 2178, 2250], true, true, 94),
    m(297_000, [3840, 4016, 4104, 4400], [2160, 2168, 2178, 2250], true, true, 95),
    // 720x480 16:9 and 4:3 share timings; VIC 3 is listed so an SVD for it resolves.
    m(27_000, [720, 736, 798, 858], [480, 489, 495, 525], false, false, 3),
    m(25_200, [640, 656, 752, 800], [480, 490, 492, 525], false, false, 0),
];

/// VESA DMT modes at 60 Hz (the ones monitors list as established / standard timings).
pub const DMT: [Mode; 11] = [
    m(40_000, [800, 840, 968, 1056], [600, 601, 605, 628], true, true, 0),
    m(65_000, [1024, 1048, 1184, 1344], [768, 771, 777, 806], false, false, 0),
    m(108_000, [1280, 1328, 1440, 1688], [1024, 1025, 1028, 1066], true, true, 0),
    m(108_000, [1280, 1376, 1488, 1800], [960, 961, 964, 1000], true, true, 0),
    m(71_000, [1280, 1328, 1360, 1440], [800, 803, 809, 823], true, false, 0),
    m(88_750, [1440, 1488, 1520, 1600], [900, 903, 909, 926], true, false, 0),
    m(108_000, [1600, 1648, 1680, 1800], [900, 903, 908, 1000], true, true, 0),
    m(119_000, [1680, 1728, 1760, 1840], [1050, 1053, 1059, 1080], true, false, 0),
    m(154_000, [1920, 1968, 2000, 2080], [1200, 1203, 1209, 1235], true, false, 0),
    m(85_500, [1366, 1436, 1579, 1792], [768, 771, 774, 798], true, true, 0),
    m(162_000, [1600, 1664, 1856, 2160], [1200, 1201, 1204, 1250], true, true, 0),
];

/// The 1000/1001 variant of a 60/30/24 Hz CEA mode (the 59.94 Hz family): clock scaled, rounded
/// to the nearest kHz.
pub fn ntsc(mode: &Mode) -> Mode {
    Mode { clock_khz: ((mode.clock_khz as u64 * 1000 + 500) / 1001) as u32, ..*mode }
}

impl Mode {
    pub fn hfp(&self) -> u32 { self.hsync_start - self.hdisplay }
    pub fn hsw(&self) -> u32 { self.hsync_end - self.hsync_start }
    pub fn hbp(&self) -> u32 { self.htotal - self.hsync_end }
    pub fn vfp(&self) -> u32 { self.vsync_start - self.vdisplay }
    pub fn vsw(&self) -> u32 { self.vsync_end - self.vsync_start }
    pub fn vbp(&self) -> u32 { self.vtotal - self.vsync_end }
    pub fn phsync(&self) -> bool { self.flags & FLAG_PHSYNC != 0 }
    pub fn pvsync(&self) -> bool { self.flags & FLAG_PVSYNC != 0 }
    /// TMDS character rate in Hz at 8 bits per colour (RGB 4:4:4).
    pub fn tmds_hz(&self) -> u64 { self.clock_khz as u64 * 1000 }
    /// Refresh in millihertz.
    pub fn refresh_mhz(&self) -> u32 {
        let t = self.htotal as u64 * self.vtotal as u64;
        if t == 0 { 0 } else { (self.clock_khz as u64 * 1_000_000 / t) as u32 }
    }
    /// Same raster (not the clock)?
    pub fn same_size(&self, o: &Mode) -> bool { self.hdisplay == o.hdisplay && self.vdisplay == o.vdisplay }
}

/// Highest TMDS rate offered: above it HDMI needs scrambling (SCDC over DDC), not implemented.
pub const MAX_TMDS_HZ: u64 = 340_000_000;
/// The HVS channel's FWIDTH / LINES fields are 13 bits.
pub const MAX_ACTIVE: u32 = 8192;

/// Why a mode is refused, or None when `ppc` pixels per pixelvalve clock can show it.
pub fn unsupported(mode: &Mode, ppc: u32) -> Option<&'static str> {
    if mode.hdisplay == 0 || mode.vdisplay == 0 || mode.clock_khz == 0 { return Some("empty"); }
    if mode.hsync_start < mode.hdisplay || mode.hsync_end < mode.hsync_start || mode.htotal < mode.hsync_end { return Some("bad horizontal timing"); }
    if mode.vsync_start < mode.vdisplay || mode.vsync_end < mode.vsync_start || mode.vtotal < mode.vsync_end { return Some("bad vertical timing"); }
    if mode.tmds_hz() > MAX_TMDS_HZ { return Some("needs scrambling (> 340 MHz)"); }
    if mode.hdisplay > MAX_ACTIVE || mode.vdisplay > MAX_ACTIVE { return Some("larger than the HVS channel"); }
    let p = ppc.max(1);
    if [mode.hdisplay, mode.hfp(), mode.hsw(), mode.hbp()].iter().any(|v| v % p != 0) { return Some("horizontal timing not a multiple of the pixels per clock"); }
    if mode.hsw() > 2047 || mode.hbp() > 2047 || mode.hfp() > 1023 * p { return Some("horizontal blanking field overflows the HDMI scheduler"); }
    if mode.vsw() > 31 || mode.vfp() > 127 || mode.vbp() > 511 { return Some("vertical blanking field overflows the HDMI scheduler"); }
    None
}

/// Pixelvalve horizontal/vertical timing for `mode`.
pub fn pv_timing(mode: &Mode, ppc: u32) -> PvTiming {
    let p = ppc.max(1);
    PvTiming {
        hactive: mode.hdisplay / p, hsync: mode.hsw() / p, hbp: mode.hbp() / p, hfp: mode.hfp() / p,
        vactive: mode.vdisplay, vsync: mode.vsw(), vbp: mode.vbp(), vfp: mode.vfp(),
    }
}

/// `PV_V_CONTROL` before VIDEN: CONTINUOUS, plus ODD_TIMING when one pixel per clock (Linux).
pub fn pv_v_control(ppc: u32) -> u32 { 1 << 1 | if ppc == 1 { 1 << 29 } else { 0 } }

/// `PV_CONTROL` for HDMI (format 24, fifo depth 64, clk select DPI/SMI/HDMI), without EN.
pub fn pv_control() -> u32 {
    const FIFO_DEPTH: u32 = 64;
    const HVS_FIFO_LATENCY_PIX: u32 = 6;
    let level = FIFO_DEPTH - 3 * HVS_FIFO_LATENCY_PIX;
    (1 << 1) // FIFO_CLR
        | ((level >> 6) << 25) | ((level & 0x3f) << 15)
        | (1 << 14) // CLR_AT_START
        | (1 << 13) // TRIGGER_UNDERFLOW
        | (1 << 12) // WAIT_HSTART
        | (1 << 2) // CLK_SELECT = DPI_SMI_HDMI
}

/// `PV_PIPE_INIT_CTRL`: INIT_WIDTH(1) | INIT_IDLE(1) | INIT_EN.
pub const PV_PIPE_INIT: u32 = 1 << 8 | 1 << 4 | 1;
/// `PV_MUX_CFG` RGB_PIXEL_MUX_MODE_NO_SWAP.
pub const PV_MUX_NO_SWAP: u32 = 8 << 2;

/// The HDMI scheduler's timing registers (`vc5_hdmi_set_timings`, pixel repetition 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HdmiTiming { pub horza: u32, pub horzb: u32, pub verta: u32, pub vertb_even: u32, pub vertb_odd: u32 }

pub fn hdmi_timing(mode: &Mode) -> HdmiTiming {
    let horza = (if mode.pvsync() { 1 << 15 } else { 0 }) | (if mode.phsync() { 1 << 14 } else { 0 })
        | (mode.hdisplay & 0x3fff) | ((mode.hfp() & 0x1fff) << 16);
    let horzb = ((mode.hbp() & 0x7ff) << 16) | (mode.hsw() & 0x7ff);
    let verta = ((mode.vsw() & 0x1f) << 24) | ((mode.vfp() & 0x7f) << 16) | (mode.vdisplay & 0x1fff);
    // VSPO = htotal >> (2 - pixel_rep) = htotal / 2 for pixel_rep 1.
    let vertb_odd = (((mode.htotal >> 1) & 0x3fff) << 16) | (mode.vbp() & 0x1ff);
    HdmiTiming { horza, horzb, verta, vertb_even: mode.vbp() & 0x1ff, vertb_odd }
}

/// `HDMI_VID_CTL` polarity bits: VSYNC_LOW / HSYNC_LOW are set for NEGATIVE sync.
pub fn vid_ctl_polarity(mode: &Mode) -> u32 {
    (if mode.pvsync() { 0 } else { 1 << 28 }) | (if mode.phsync() { 0 } else { 1 << 27 })
}

/// HSM (HDMI state machine) clock the firmware must provide: 1 % above the TMDS rate, never
/// below 120 MHz (`HSM_MIN_CLOCK_FREQ`).
pub fn hsm_rate_hz(tmds_hz: u64) -> u64 { (tmds_hz / 100 * 101).max(120_000_000) }

/// BVB (pixel bridge) clock: 75 / 150 / 300 MHz for TMDS <= 148.5 / <= 297 / above.
pub fn bvb_rate_hz(tmds_hz: u64) -> u64 {
    if tmds_hz > 297_000_000 { 300_000_000 } else if tmds_hz > 148_500_000 { 150_000_000 } else { 75_000_000 }
}

/// Is the sink limited-range for this mode? CEA modes (VIC != 0, except 640x480) are limited,
/// DMT modes full (Linux `drm_default_rgb_quant_range`). The CSC unity matrix differs.
pub fn limited_range(mode: &Mode) -> bool { mode.vic > 1 }

/// CSC matrix words for RGB -> RGB (`vc5_hdmi_csc_full_rgb_to_rgb[lim]`) in the register order
/// 12_11, 14_13, 22_21, 24_23, 32_31, 34_33: word = (coeff[row][col+1] << 16) | coeff[row][col].
pub fn csc_rgb(limited: bool) -> [u32; 6] {
    let c: [[u32; 4]; 3] = if limited {
        [[0x1b80, 0, 0, 0x0400], [0, 0x1b80, 0, 0x0400], [0, 0, 0x1b80, 0x0400]]
    } else {
        [[0x2000, 0, 0, 0], [0, 0x2000, 0, 0], [0, 0, 0x2000, 0]]
    };
    [c[0][1] << 16 | c[0][0], c[0][3] << 16 | c[0][2], c[1][1] << 16 | c[1][0],
     c[1][3] << 16 | c[1][2], c[2][1] << 16 | c[2][0], c[2][3] << 16 | c[2][2]]
}

/// AVI InfoFrame (type 0x82, version 2, 13 data bytes) for RGB 4:4:4 output of `mode`: active
/// format valid, picture aspect from the raster, same-as-picture active aspect, RGB quantization
/// limited for CEA VICs (default otherwise), the VIC, no pixel repetition.
pub fn avi_infoframe(mode: &Mode) -> [u8; 17] {
    let mut b = [0u8; 17];
    b[0] = 0x82;
    b[1] = 2;
    b[2] = 13;
    b[4] = 0x10; // Y = RGB, A0 = active format information valid
    let (h, v) = (mode.hdisplay as i64, mode.vdisplay as i64);
    let aspect = if (h * 9 - v * 16).abs() * 50 < h * 9 { 2 } else if (h * 3 - v * 4).abs() * 50 < h * 3 { 1 } else { 0 };
    b[5] = (aspect << 4) | 8; // M, R = same as coded frame
    b[6] = if limited_range(mode) { 1 << 2 } else { 0 }; // Q
    b[7] = mode.vic;
    let sum = b.iter().fold(0u8, |s, &x| s.wrapping_add(x));
    b[3] = 0u8.wrapping_sub(sum);
    b
}
