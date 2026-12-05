//! BCM2712 HDMI PHY (vc6) programming, a port of Linux `vc6_hdmi_phy_init` / `vc6_phy_get_vco_freq`
//! from rpi-6.12.y `vc4_hdmi_phy.c`. Pure: `phy_writes` returns the ordered register image, the
//! hardware layer in `hdmi.rs` plays it. Lane mapping is the identity on both ports on the vc6.

// PHY block offsets (`vc6_hdmi_hdmiN_fields`, VC5_PHY_REG).
pub const PHY_RESET_CTL: usize = 0x000;
pub const PHY_POWERUP_CTL: usize = 0x004;
pub const PHY_CTL_0: usize = 0x008;
pub const PHY_CTL_1: usize = 0x00c;
pub const PHY_CTL_2: usize = 0x010;
pub const PHY_CTL_CK: usize = 0x014;
pub const PHY_PLL_REFCLK: usize = 0x01c;
pub const PHY_PLL_POST_KDIV: usize = 0x028;
pub const PHY_PLL_VCOCLK_DIV: usize = 0x02c;
pub const PHY_PLL_CFG: usize = 0x044;
pub const PHY_TMDS_CLK_WORD_SEL: usize = 0x054;
pub const PHY_PLL_MISC_0: usize = 0x060;
pub const PHY_PLL_RESET_CTL: usize = 0x190;
pub const PHY_PLL_POWERUP_CTL: usize = 0x194;
/// Rate-manager block (`HDMI_RM_OFFSET`), a different range from the PHY.
pub const RM_OFFSET: usize = 0x018;

pub const PLL_RESETB: u32 = 1 << 0;
pub const PLL_PWRUP: u32 = 1 << 0;
pub const KDIV_BYPASS_EN: u32 = 1 << 4;

/// Crystal frequency the rate manager divides (`OSCILLATOR_FREQUENCY`).
pub const OSCILLATOR_HZ: u64 = 54_000_000;
pub const VCO_MIN_HZ: u64 = 8_000_000_000;
pub const VCO_MAX_HZ: u64 = 12_000_000_000;

/// `vc6_phy_get_vco_freq`: (vco frequency, vco divider).
pub fn vco_freq(tmds_hz: u64) -> (u64, u32) {
    let mut div = 0u32;
    while tmds_hz * div as u64 * 10 < VCO_MIN_HZ { div += 1; }
    let min_div = div;
    while tmds_hz * (div as u64 + 1) * 10 < VCO_MAX_HZ { div += 1; }
    let max_div = div;
    let d = min_div + (max_div - min_div) / 2;
    (tmds_hz * d as u64 * 10, d)
}

/// `phy_get_rm_offset`: the 9.22 fixed-point VCO / reference ratio.
pub fn rm_offset(vco_hz: u64) -> u32 {
    let off = ((vco_hz * 2) << 22) / OSCILLATOR_HZ;
    (off >> 2) as u32
}

/// Inverse of `rm_offset`: the VCO frequency a `HDMI_RM_OFFSET` register value makes the PLL run at.
pub fn rm_reg_vco_hz(reg: u32) -> u64 { ((reg & 0x7fff_ffff) as u64 * OSCILLATOR_HZ) >> 21 }

/// The TMDS clock (Hz) a readback of `HDMI_RM_OFFSET` produces for `want_hz` (same divider choice as
/// `vco_freq`), and its error against `want_hz` in parts per billion (signed).
pub fn rm_reg_tmds(reg: u32, want_hz: u64) -> (u64, i64) {
    let (_, div) = vco_freq(want_hz);
    if div == 0 { return (0, 0); }
    let tmds = rm_reg_vco_hz(reg) / (div as u64 * 10);
    (tmds, ((tmds as i64 - want_hz as i64) * 1_000_000_000) / want_hz.max(1) as i64)
}

/// `HDMI_RM_OFFSET` register value (`VC4_HDMI_RM_OFFSET_ONLY` | offset).
pub fn rm_offset_reg(vco_hz: u64) -> u32 { (1 << 31) | (rm_offset(vco_hz) & 0x7fff_ffff) }

/// The four lane control words (CTL_0, CTL_1, CTL_2, CTL_CK) for a TMDS rate; above the last
/// range the last settings are used (Linux does the same).
pub fn lane_words(tmds_hz: u64) -> [u32; 4] {
    for (lo, hi, w) in VC6_PHY_SETTINGS.iter() {
        if tmds_hz >= *lo && tmds_hz <= *hi { return *w; }
    }
    VC6_PHY_SETTINGS[VC6_PHY_SETTINGS.len() - 1].2
}

/// Where a register of the image lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Block { Phy, Rm }

/// Ordered writes of `vc6_hdmi_phy_init` up to (not including) the PLL reset pulse, which the
/// caller performs as read-modify-write of `PHY_PLL_RESET_CTL` bit 0 (clear, then set).
pub fn phy_writes(tmds_hz: u64, out: &mut [(Block, usize, u32); 40]) -> usize {
    let (vco, div) = vco_freq(tmds_hz);
    let lanes = lane_words(tmds_hz);
    let misc: [u32; 9] = [0x810c6000, 0x00b8c451, 0x46402e31, 0x00b8c005, 0x42410261, 0xcc021001, 0xc8301c80, 0xb0804444, 0xf80f8000];
    let mut n = 0;
    let mut put = |b: Block, o: usize, v: u32| { out[n] = (b, o, v); n += 1; };
    // vc6_hdmi_reset_phy
    put(Block::Phy, PHY_RESET_CTL, 0);
    put(Block::Phy, PHY_POWERUP_CTL, 0);
    put(Block::Phy, PHY_PLL_POST_KDIV, KDIV_BYPASS_EN);
    for (i, v) in misc.iter().enumerate() { put(Block::Phy, PHY_PLL_MISC_0 + i * 4, *v); }
    put(Block::Phy, PHY_PLL_REFCLK, (1 << 13) | 54); // REFCLK_SEL_CMOS | REFFRQ(54)
    put(Block::Phy, PHY_RESET_CTL, 0x7f);
    put(Block::Rm, RM_OFFSET, rm_offset_reg(vco));
    put(Block::Phy, PHY_PLL_VCOCLK_DIV, (1 << 10) | (div & 0x3ff)); // VCODIV_EN | VCODIV
    put(Block::Phy, PHY_PLL_CFG, 0); // PDIV 0
    put(Block::Phy, PHY_PLL_POST_KDIV, (2 << 2) | 1); // CLK0_SEL 2, KDIV 1
    put(Block::Phy, PHY_CTL_0, lanes[0]);
    put(Block::Phy, PHY_CTL_1, lanes[1]);
    put(Block::Phy, PHY_CTL_2, lanes[2]);
    put(Block::Phy, PHY_CTL_CK, lanes[3]);
    put(Block::Phy, PHY_TMDS_CLK_WORD_SEL, if tmds_hz >= 340_000_000 { 3 } else { 0 });
    // BG | LDO | BIAS | TX_CK | TX_2 | TX_1 | TX_0 power-up
    put(Block::Phy, PHY_POWERUP_CTL, (1 << 8) | (1 << 7) | (1 << 6) | (1 << 3) | (1 << 2) | (1 << 1) | 1);
    put(Block::Phy, PHY_PLL_POWERUP_CTL, PLL_PWRUP);
    n
}

/// `vc6_hdmi_phy_disable` (= `vc6_hdmi_reset_phy`).
pub fn phy_disable_writes() -> [(Block, usize, u32); 3] {
    [(Block::Phy, PHY_RESET_CTL, 0), (Block::Phy, PHY_POWERUP_CTL, 0), (Block::Phy, PHY_PLL_POST_KDIV, KDIV_BYPASS_EN)]
}

/// Generated by scratchpad gen_phy.py from Linux vc4_hdmi_phy.c `vc6_hdmi_phy_settings`: (min_rate, max_rate, [CTL_0, CTL_1, CTL_2, CTL_CK]).
pub const VC6_PHY_SETTINGS: [(u64, u64, [u32; 4]); 3] = [
    (0, 222000000, [0x80828700, 0x80828700, 0x80828700, 0x80828700]),
    (222000001, 297000000, [0xc0870000, 0xc0870000, 0xc0870000, 0xc0870800]),
    (297000001, 597000044, [0x848f8700, 0x848f8700, 0x848f8700, 0x849f8f00]),
];
