//! Short-term reference picture sets (7.3.7 / 7.4.8), incl. inter-RPS prediction.
use crate::bits::BitReader;
use crate::util::{rd, wr};
use crate::{Error, Result};

/// Maximum entries per direction.
pub const MAX_RPS_PICS: usize = 16;

/// A decoded `st_ref_pic_set`: DeltaPocS0/S1 and used-by-curr flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StRps {
    /// NumNegativePics.
    pub num_negative: u8,
    /// NumPositivePics.
    pub num_positive: u8,
    /// DeltaPocS0 (negative, closest first).
    pub delta_poc_s0: [i16; MAX_RPS_PICS],
    /// DeltaPocS1 (positive, closest first).
    pub delta_poc_s1: [i16; MAX_RPS_PICS],
    /// Bit i = UsedByCurrPicS0[i].
    pub used_s0: u16,
    /// Bit i = UsedByCurrPicS1[i].
    pub used_s1: u16,
}

impl StRps {
    /// NumDeltaPocs.
    pub fn num_delta_pocs(&self) -> usize {
        usize::from(self.num_negative) + usize::from(self.num_positive)
    }
    /// UsedByCurrPicS0[i].
    pub fn used0(&self, i: usize) -> bool {
        i < 16 && (self.used_s0 >> i) & 1 == 1
    }
    /// UsedByCurrPicS1[i].
    pub fn used1(&self, i: usize) -> bool {
        i < 16 && (self.used_s1 >> i) & 1 == 1
    }
    /// Number of entries used by the current picture.
    pub fn num_used(&self) -> usize {
        (self.used_s0.count_ones() + self.used_s1.count_ones()) as usize
    }
    fn push0(&mut self, d: i32, used: bool) -> Result<()> {
        let i = usize::from(self.num_negative);
        if i >= MAX_RPS_PICS {
            return Err(Error::Invalid);
        }
        wr(&mut self.delta_poc_s0, i, clip16(d)?);
        if used {
            self.used_s0 |= 1 << i;
        }
        self.num_negative += 1;
        Ok(())
    }
    fn push1(&mut self, d: i32, used: bool) -> Result<()> {
        let i = usize::from(self.num_positive);
        if i >= MAX_RPS_PICS {
            return Err(Error::Invalid);
        }
        wr(&mut self.delta_poc_s1, i, clip16(d)?);
        if used {
            self.used_s1 |= 1 << i;
        }
        self.num_positive += 1;
        Ok(())
    }
}

fn clip16(d: i32) -> Result<i16> {
    i16::try_from(d).map_err(|_| Error::Invalid)
}

/// Parse `st_ref_pic_set(idx)`. `sets` holds the already parsed SPS sets (needed
/// for prediction); `num_sets` is `num_short_term_ref_pic_sets` (equal to `idx`
/// for the slice-header instance).
pub fn parse_st_rps(
    r: &mut BitReader<'_>,
    idx: usize,
    num_sets: usize,
    sets: &[StRps],
) -> Result<StRps> {
    let inter = if idx != 0 { r.flag()? } else { false };
    let mut out = StRps::default();
    if inter {
        let delta_idx = if idx == num_sets {
            r.ue_max(idx as u32 - 1)? as usize + 1
        } else {
            1
        };
        let sign = r.bit()? as i32;
        let abs = r.ue_max(1 << 15)? as i32 + 1;
        let delta_rps = (1 - 2 * sign) * abs;
        let ref_idx = idx.checked_sub(delta_idx).ok_or(Error::Invalid)?;
        let rf = sets.get(ref_idx).ok_or(Error::Invalid)?;
        let nneg = usize::from(rf.num_negative);
        let npos = usize::from(rf.num_positive);
        let nd = nneg + npos;
        let mut used = [false; 33];
        let mut use_delta = [true; 33];
        for j in 0..=nd {
            let u = r.flag()?;
            wr(&mut used, j, u);
            if !u {
                let ud = r.flag()?;
                wr(&mut use_delta, j, ud);
            }
        }
        for j in (0..npos).rev() {
            let d = i32::from(rd(&rf.delta_poc_s1, j)) + delta_rps;
            if d < 0 && rd(&use_delta, nneg + j) {
                out.push0(d, rd(&used, nneg + j))?;
            }
        }
        if delta_rps < 0 && rd(&use_delta, nd) {
            out.push0(delta_rps, rd(&used, nd))?;
        }
        for j in 0..nneg {
            let d = i32::from(rd(&rf.delta_poc_s0, j)) + delta_rps;
            if d < 0 && rd(&use_delta, j) {
                out.push0(d, rd(&used, j))?;
            }
        }
        for j in (0..nneg).rev() {
            let d = i32::from(rd(&rf.delta_poc_s0, j)) + delta_rps;
            if d > 0 && rd(&use_delta, j) {
                out.push1(d, rd(&used, j))?;
            }
        }
        if delta_rps > 0 && rd(&use_delta, nd) {
            out.push1(delta_rps, rd(&used, nd))?;
        }
        for j in 0..npos {
            let d = i32::from(rd(&rf.delta_poc_s1, j)) + delta_rps;
            if d > 0 && rd(&use_delta, nneg + j) {
                out.push1(d, rd(&used, nneg + j))?;
            }
        }
    } else {
        let nneg = r.ue_max(MAX_RPS_PICS as u32)?;
        let npos = r.ue_max(MAX_RPS_PICS as u32)?;
        if nneg + npos > MAX_RPS_PICS as u32 {
            return Err(Error::Invalid);
        }
        let mut prev = 0i32;
        for _ in 0..nneg {
            let d = r.ue_max((1 << 15) - 1)? as i32 + 1;
            prev -= d;
            let u = r.flag()?;
            out.push0(prev, u)?;
        }
        prev = 0;
        for _ in 0..npos {
            let d = r.ue_max((1 << 15) - 1)? as i32 + 1;
            prev += d;
            let u = r.flag()?;
            out.push1(prev, u)?;
        }
    }
    Ok(out)
}
