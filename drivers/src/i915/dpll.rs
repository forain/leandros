//! DPLL ownership and register helpers for gen9 (lane lapmulti-hdmi, D4).
//! DPLL0 is eDP's and drives CDCLK's VCO: it is never allocated or written.

pub const DPLL_CTRL1: u32 = 0x6C058;
pub const DPLL_CTRL2: u32 = 0x6C05C;
pub const DPLL_STATUS: u32 = 0x6C060;
pub const PLL_ENABLE: u32 = 1 << 31;

/// PLL enable register of DPLL1..3: LCPLL2_CTL, WRPLL_CTL1, WRPLL_CTL2.
pub const fn pll_ctl(id: u32) -> u32 { match id { 1 => 0x46014, 2 => 0x46040, _ => 0x46060 } }
pub const fn cfgcr1(id: u32) -> u32 { 0x6C040 + 8 * (id - 1) }
pub const fn cfgcr2(id: u32) -> u32 { cfgcr1(id) + 4 }
/// DPLL_STATUS lock bit.
pub const fn lock_bit(id: u32) -> u32 { 1 << (8 * id) }
/// DPLL_CTRL1 field of `id`: shift and mask.
pub const fn ctrl1_shift(id: u32) -> u32 { 6 * id }
pub const fn ctrl1_mask(id: u32) -> u32 { 0x3F << (6 * id) }
/// HDMI: OVERRIDE (bit 0) | HDMI_MODE (bit 5); the rate bits stay 0.
pub const fn ctrl1_hdmi(id: u32) -> u32 { 1 << (6 * id) | 1 << (6 * id + 5) }
/// DP: OVERRIDE | LINK_RATE (0 = 2700, 1 = 1350, 2 = 810) << 1.
pub const fn ctrl1_dp(id: u32, link_rate: u32) -> u32 { 1 << (6 * id) | (link_rate & 7) << (6 * id + 1) }

/// Who owns DPLL1..3 (index = id - 1): the extra pipe index (0 = B, 1 = C).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Dplls { pub owner: [Option<u8>; 3] }

impl Dplls {
    /// First free PLL of 1..3 that `busy` (hardware state) does not report
    /// as in use. No sharing in v1.
    pub fn alloc(&mut self, pipe_idx: u8, busy: [bool; 3]) -> Option<u32> {
        for i in 0..3 {
            if self.owner[i].is_none() && !busy[i] { self.owner[i] = Some(pipe_idx); return Some(i as u32 + 1); }
        }
        None
    }
    pub fn free(&mut self, id: u32) { if (1..=3).contains(&id) { self.owner[id as usize - 1] = None; } }
    pub fn peek(&self, busy: [bool; 3]) -> Option<u32> { (0..3).find(|&i| self.owner[i].is_none() && !busy[i]).map(|i| i as u32 + 1) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn alloc_never_zero_and_first_free() {
        let mut d = Dplls::default();
        assert_eq!(d.alloc(0, [false; 3]), Some(1));
        assert_eq!(d.alloc(1, [false; 3]), Some(2));
        d.free(1);
        assert_eq!(d.alloc(1, [false, false, false]), Some(1));
        assert_eq!(d.alloc(0, [false, false, true]), None);
    }
    #[test]
    fn ctrl1_fields() {
        assert_eq!(ctrl1_hdmi(1), 1 << 6 | 1 << 11);
        assert_eq!(ctrl1_dp(2, 2), 1 << 12 | 2 << 13);
        assert_eq!(ctrl1_mask(3), 0x3F << 18);
    }
}
