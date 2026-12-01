//! DP link configuration and link training, pure (lane lapmulti-dp, design
//! §2.1/§2.3; Linux intel_dp_link_training.c v6.6 and intel_dp.c).
//!
//! The state machine only talks to a `DpcdIo` (DPCD over AUX) and a `PhyIo`
//! (the DDI's training pattern and signal level), so the host tests drive it
//! against `SimHw` + `SimSink` and the kernel against the real MMIO.
//! No kernel dependencies: also compiled by drivers/i915-tests.

use alloc::vec::Vec;

pub const RBR: u8 = 0x06;
pub const HBR: u8 = 0x0A;
pub const HBR2: u8 = 0x14;
/// Link symbol clock of a DPCD rate code, in kHz.
pub const fn rate_khz(code: u8) -> u32 { code as u32 * 27_000 }

// DPCD addresses
pub const DPCD_REV: u32 = 0x000;
pub const DPCD_LINK_BW: u32 = 0x100;
pub const DPCD_LANE_COUNT: u32 = 0x101;
pub const DPCD_TRAIN_PAT: u32 = 0x102;
pub const DPCD_LANE_SET: u32 = 0x103;
pub const DPCD_DOWNSPREAD: u32 = 0x107;
pub const DPCD_CODING: u32 = 0x108;
pub const DPCD_SINK_COUNT: u32 = 0x200;
pub const DPCD_IRQ_VECTOR: u32 = 0x201;
pub const DPCD_LANE_STATUS: u32 = 0x202;
pub const DPCD_SET_POWER: u32 = 0x600;

pub const LANE_MAX_SWING: u8 = 0x04;
pub const LANE_MAX_PREEMPH: u8 = 0x20;
/// gen9 DDI with the 9-entry table: highest voltage swing level.
pub const VSWING_MAX: u8 = 2;
/// Highest pre-emphasis for a swing (Linux `intel_ddi_dp_pre_emphasis_max`).
pub const fn preemph_max(v: u8) -> u8 { 3 - v }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DpErr { Aux, Nack }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pattern { Tps1, Tps2, Tps3, Idle, Normal }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrainErr { Aux, Cr, Eq }

/// What the sink told us in DPCD 0x000..0x00F.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DpCaps {
    pub rev: u8,
    pub max_rate: u8,
    pub max_lanes: u8,
    pub enhanced: bool,
    pub tps3: bool,
    pub downspread: bool,
    pub dfp: bool,
    pub aux_interval: u8,
}

impl DpCaps {
    pub fn parse(b: &[u8; 16]) -> DpCaps {
        DpCaps { rev: b[0], max_rate: b[1], max_lanes: b[2] & 0x1f, enhanced: b[2] & 0x80 != 0, tps3: b[2] & 0x40 != 0,
                 downspread: b[3] & 1 != 0, dfp: b[5] & 1 != 0, aux_interval: b[0xE] & 0x7f }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Link { pub rate: u8, pub lanes: u8, pub enhanced: bool }

impl Link {
    pub fn khz(&self) -> u32 { rate_khz(self.rate) }
    /// `clock` kHz of 8 bpc RGB fits (Linux `intel_dp_link_required` <= max data rate).
    pub fn fits(&self, clock: u32) -> bool { clock as u64 * 3 <= self.khz() as u64 * self.lanes as u64 }
}

pub trait DpcdIo {
    fn read(&self, addr: u32, buf: &mut [u8]) -> Result<(), DpErr>;
    fn write(&self, addr: u32, data: &[u8]) -> Result<(), DpErr>;
}

pub trait PhyIo {
    /// Put `p` on the wire (DP_TP_CTL); Idle also waits for IDLE_DONE.
    fn set_pattern(&self, p: Pattern);
    /// Select DDI_BUF_TRANS entry `idx` (TRANS_SELECT and the iboost).
    fn set_level(&self, idx: usize);
    fn udelay(&self, us: u64);
}

/// Common rates up to HBR2 (the gen9 DDI limit).
fn rates(caps: &DpCaps) -> Vec<u8> {
    [RBR, HBR, HBR2].into_iter().filter(|&r| r <= caps.max_rate).collect()
}

/// Linux `intel_dp_compute_link_config_wide`: rates ascending outer, lanes
/// 1, 2, 4 inner, first fit. `force_*` = 0: free.
pub fn choose_link(clock: u32, caps: &DpCaps, force_rate: u8, force_lanes: u8) -> Option<Link> {
    for r in rates(caps) {
        if force_rate != 0 && r != force_rate { continue; }
        for l in [1u8, 2, 4] {
            if l > caps.max_lanes || (force_lanes != 0 && l != force_lanes) { continue; }
            let k = Link { rate: r, lanes: l, enhanced: caps.enhanced };
            if k.fits(clock) { return Some(k); }
        }
    }
    None
}

/// Linux `intel_dp_get_link_train_fallback_values`, then drop what no longer
/// fits: lower the rate at the same lanes, else halve the lanes and restart
/// at the highest rate.
pub fn fallback(cur: Link, caps: &DpCaps, clock: u32) -> Option<Link> {
    let rs = rates(caps);
    let mut k = cur;
    loop {
        let i = rs.iter().position(|&r| r == k.rate)?;
        if i > 0 { k.rate = rs[i - 1]; }
        else if k.lanes > 1 { k.lanes /= 2; k.rate = *rs.last()?; }
        else { return None; }
        if k.fits(clock) { return Some(k); }
    }
}

/// Linux `compute_m_n` (+ `intel_reduce_m_n_ratio`): M/N with N a power of two.
pub fn compute_m_n(m: u64, n: u64, const_n: u32) -> (u32, u32) {
    const MAX_N: u64 = 0x80_0000;
    let rn = if const_n != 0 { const_n as u64 } else { n.next_power_of_two().min(MAX_N) };
    let mut rm = m * rn / n;
    let mut rn = rn;
    while rm > 0xFF_FFFF || rn > 0xFF_FFFF { rm >>= 1; rn >>= 1; }
    (rm as u32, rn as u32)
}

/// (data_m, data_n, link_m, link_n) of `intel_link_compute_m_n`, 8 bpc RGB.
pub fn link_m_n(clock: u32, link: &Link) -> (u32, u32, u32, u32) {
    let (dm, dn) = compute_m_n(clock as u64 * 24, link.khz() as u64 * link.lanes as u64 * 8, 0);
    let (lm, ln) = compute_m_n(clock as u64, link.khz() as u64, 0);
    (dm, dn, lm, ln)
}

/// TRAINING_LANEx_SET byte of (voltage swing, pre-emphasis).
pub fn lane_set(v: u8, p: u8) -> u8 {
    v | p << 3 | if v >= VSWING_MAX { LANE_MAX_SWING } else { 0 } | if p >= preemph_max(v) { LANE_MAX_PREEMPH } else { 0 }
}

/// `drm_dp_link_train_clock_recovery_delay`, us.
pub fn cr_delay_us(caps: &DpCaps) -> u64 {
    if caps.aux_interval == 0 || caps.rev >= 0x14 { 100 } else { 4000 * caps.aux_interval.min(4) as u64 }
}
/// `drm_dp_link_train_channel_eq_delay`, us.
pub fn eq_delay_us(caps: &DpCaps) -> u64 {
    if caps.aux_interval == 0 { 400 } else { 4000 * caps.aux_interval.min(4) as u64 }
}

/// 0x202..0x207.
struct Status([u8; 6]);

impl Status {
    fn lane(&self, i: usize) -> u8 { (self.0[i / 2] >> (4 * (i % 2))) & 0xF }
    fn cr_ok(&self, lanes: u8) -> bool { (0..lanes as usize).all(|i| self.lane(i) & 1 != 0) }
    fn eq_ok(&self, lanes: u8) -> bool { (0..lanes as usize).all(|i| self.lane(i) & 7 == 7) && self.0[2] & 1 != 0 }
    /// Max over the lanes' requested (voltage swing, pre-emphasis), clamped
    /// (Linux `intel_dp_get_adjust_train` on gen9).
    fn adjust(&self, lanes: u8) -> (u8, u8) {
        let (mut v, mut p) = (0, 0);
        for i in 0..lanes as usize {
            let a = (self.0[4 + i / 2] >> (4 * (i % 2))) & 0xF;
            v = v.max(a & 3);
            p = p.max(a >> 2 & 3);
        }
        let v = v.min(VSWING_MAX);
        (v, p.min(preemph_max(v)))
    }
}

fn status(d: &dyn DpcdIo) -> Result<Status, TrainErr> {
    let mut b = [0u8; 6];
    d.read(DPCD_LANE_STATUS, &mut b).map_err(|_| TrainErr::Aux)?;
    Ok(Status(b))
}

fn level_idx(lv: (u8, u8)) -> usize { super::buf_trans::dp_level_index(lv.0, lv.1).unwrap_or(0) }

/// Write TRAINING_PATTERN_SET plus the lane sets in one AUX write.
fn set_pattern_levels(d: &dyn DpcdIo, pat: u8, lanes: u8, lv: (u8, u8)) -> Result<(), TrainErr> {
    let mut b = [0u8; 5];
    b[0] = pat;
    for i in 0..lanes as usize { b[1 + i] = lane_set(lv.0, lv.1); }
    d.write(DPCD_TRAIN_PAT, &b[..1 + lanes as usize]).map_err(|_| TrainErr::Aux)
}

fn update_levels(d: &dyn DpcdIo, p: &dyn PhyIo, lanes: u8, lv: (u8, u8)) -> Result<(), TrainErr> {
    p.set_level(level_idx(lv));
    let b = [lane_set(lv.0, lv.1); 4];
    d.write(DPCD_LANE_SET, &b[..lanes as usize]).map_err(|_| TrainErr::Aux)
}

/// Clock recovery. Err(Cr) = failed.
fn clock_recovery(d: &dyn DpcdIo, p: &dyn PhyIo, link: &Link, caps: &DpCaps, lv: &mut (u8, u8)) -> Result<(), TrainErr> {
    p.set_level(level_idx(*lv));
    p.set_pattern(Pattern::Tps1);
    set_pattern_levels(d, 0x21, link.lanes, *lv)?;
    let mut voltage = lv.0;
    let mut same = 1;
    for _ in 0..10 {
        p.udelay(cr_delay_us(caps));
        let st = status(d)?;
        if st.cr_ok(link.lanes) { return Ok(()); }
        if lv.0 >= VSWING_MAX { return Err(TrainErr::Cr); }
        *lv = st.adjust(link.lanes);
        update_levels(d, p, link.lanes, *lv)?;
        if lv.0 == voltage { same += 1; if same == 5 { return Err(TrainErr::Cr); } } else { same = 1; }
        voltage = lv.0;
    }
    Err(TrainErr::Cr)
}

enum EqEnd { Done, CrLost, Failed }

fn channel_eq(d: &dyn DpcdIo, p: &dyn PhyIo, link: &Link, caps: &DpCaps, tps3_ok: bool, lv: &mut (u8, u8)) -> Result<EqEnd, TrainErr> {
    let tps3 = caps.tps3 && link.rate == HBR2 && tps3_ok;
    p.set_pattern(if tps3 { Pattern::Tps3 } else { Pattern::Tps2 });
    set_pattern_levels(d, if tps3 { 0x23 } else { 0x22 }, link.lanes, *lv)?;
    for _ in 0..5 {
        p.udelay(eq_delay_us(caps));
        let st = status(d)?;
        if !st.cr_ok(link.lanes) { return Ok(EqEnd::CrLost); }
        if st.eq_ok(link.lanes) { return Ok(EqEnd::Done); }
        *lv = st.adjust(link.lanes);
        update_levels(d, p, link.lanes, *lv)?;
    }
    Ok(EqEnd::Failed)
}

/// CR then EQ, then the idle pattern. On Ok the link is trained and idle; the
/// caller clears TRAINING_PATTERN_SET and switches the DDI to normal.
pub fn train(d: &dyn DpcdIo, p: &dyn PhyIo, link: &Link, caps: &DpCaps, tps3_ok: bool) -> Result<(), TrainErr> {
    let mut lv = (0u8, 0u8);
    let mut again = false;
    loop {
        clock_recovery(d, p, link, caps, &mut lv)?;
        match channel_eq(d, p, link, caps, tps3_ok, &mut lv)? {
            EqEnd::Done => break,
            EqEnd::CrLost if !again => again = true,
            _ => return Err(TrainErr::Eq),
        }
    }
    p.set_pattern(Pattern::Idle);
    Ok(())
}

/// A lit link is healthy: CR + EQ + symbol lock + interlane align on every lane.
pub fn link_ok(d: &dyn DpcdIo, lanes: u8) -> Result<bool, DpErr> {
    let mut b = [0u8; 6];
    d.read(DPCD_LANE_STATUS, &mut b)?;
    Ok(Status(b).eq_ok(lanes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(rate: u8, lanes: u8) -> DpCaps { DpCaps { rev: 0x12, max_rate: rate, max_lanes: lanes, enhanced: true, ..Default::default() } }

    #[test]
    fn choose_examples() {
        // 1080p60 on a 4-lane HBR2 sink: RBR x4; on a 2-lane pin-D sink: HBR x2.
        assert_eq!(choose_link(148_500, &caps(HBR2, 4), 0, 0), Some(Link { rate: RBR, lanes: 4, enhanced: true }));
        assert_eq!(choose_link(148_500, &caps(HBR2, 2), 0, 0), Some(Link { rate: HBR, lanes: 2, enhanced: true }));
        assert_eq!(choose_link(148_500, &caps(HBR2, 4), HBR2, 1), Some(Link { rate: HBR2, lanes: 1, enhanced: true }));
        assert_eq!(choose_link(148_500, &caps(HBR2, 4), HBR, 1), None);
        assert_eq!(choose_link(594_000, &caps(HBR2, 2), 0, 0), None);
    }

    #[test]
    fn fallback_order() {
        let c = caps(HBR2, 4);
        let l = Link { rate: HBR2, lanes: 4, enhanced: true };
        let l = fallback(l, &c, 148_500).unwrap();
        assert_eq!((l.rate, l.lanes), (HBR, 4));
        let l = fallback(l, &c, 148_500).unwrap();
        assert_eq!((l.rate, l.lanes), (RBR, 4));
        let l = fallback(l, &c, 148_500).unwrap();
        assert_eq!((l.rate, l.lanes), (HBR2, 2));
        // 1080p60 does not fit 2 lanes at RBR (324000 < 445500)
        let l = fallback(Link { rate: HBR, lanes: 2, enhanced: true }, &c, 148_500).unwrap();
        assert_eq!((l.rate, l.lanes), (HBR2, 1));
        assert_eq!(fallback(Link { rate: HBR2, lanes: 1, enhanced: true }, &c, 148_500), None);
    }

    #[test]
    fn m_n_1080p_hbr() {
        // data: 148500*24 : 270000*4*8 -> n = 0x800000? n=8640000 -> pow2 8388608 (capped 0x800000)
        let (dm, dn, lm, ln) = link_m_n(148_500, &Link { rate: HBR, lanes: 4, enhanced: false });
        assert_eq!(dn, 0x80_0000);
        assert_eq!(dm as u64, 148_500u64 * 24 * 0x80_0000 / (270_000 * 4 * 8));
        assert_eq!(ln, 524_288); // roundup_pow_of_two(270000)
        assert_eq!(lm as u64, 148_500u64 * ln as u64 / 270_000);
    }

    #[test]
    fn lane_set_flags() {
        assert_eq!(lane_set(0, 0), 0);
        assert_eq!(lane_set(2, 1), 2 | 1 << 3 | 0x04 | 0x20);
        assert_eq!(lane_set(1, 2), 1 | 2 << 3 | 0x20);
        assert_eq!(lane_set(0, 3), 3 << 3 | 0x20);
    }

    #[test]
    fn delays() {
        let mut c = caps(HBR, 4);
        assert_eq!((cr_delay_us(&c), eq_delay_us(&c)), (100, 400));
        c.aux_interval = 2;
        assert_eq!((cr_delay_us(&c), eq_delay_us(&c)), (8000, 8000));
        c.rev = 0x14;
        assert_eq!(cr_delay_us(&c), 100);
        c.aux_interval = 9;
        assert_eq!(eq_delay_us(&c), 16000);
    }
}
