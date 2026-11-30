//! scaling_list_data() (7.3.4) with default lists and list prediction.
use crate::bits::BitReader;
use crate::util::{rd, wr};
use crate::{Error, Result};

#[allow(clippy::indexing_slicing)]
const fn build_diag() -> [(u8, u8); 64] {
    let mut t = [(0u8, 0u8); 64];
    let mut i = 0usize;
    let mut x = 0i32;
    let mut y = 0i32;
    while i < 64 {
        while y >= 0 {
            if x < 8 && y < 8 && i < 64 {
                t[i] = (x as u8, y as u8);
                i += 1;
            }
            y -= 1;
            x += 1;
        }
        y = x;
        x = 0;
    }
    t
}
const DIAG8: [(u8, u8); 64] = build_diag();

const DEFAULT_INTRA: [u8; 64] = [
    16, 16, 16, 16, 17, 18, 21, 24, 16, 16, 16, 16, 17, 19, 22, 25, 16, 16, 17, 18, 20, 22, 25, 29,
    16, 16, 18, 21, 24, 27, 31, 36, 17, 17, 20, 24, 30, 35, 41, 47, 18, 19, 22, 27, 35, 44, 54, 65,
    21, 22, 25, 31, 41, 54, 70, 88, 24, 25, 29, 36, 47, 65, 88, 115,
];
const DEFAULT_INTER: [u8; 64] = [
    16, 16, 16, 16, 17, 18, 20, 24, 16, 16, 16, 17, 18, 20, 24, 25, 16, 16, 17, 18, 20, 24, 25, 28,
    16, 17, 18, 20, 24, 25, 28, 33, 17, 18, 20, 24, 25, 28, 33, 41, 18, 20, 24, 25, 28, 33, 41, 54,
    20, 24, 25, 28, 33, 41, 54, 71, 24, 25, 28, 33, 41, 54, 71, 91,
];

fn default_value(size_id: usize, matrix_id: usize, i: usize) -> u8 {
    if size_id == 0 {
        return 16;
    }
    let (x, y) = DIAG8.get(i).copied().unwrap_or((0, 0));
    let t = if matrix_id < 3 {
        &DEFAULT_INTRA
    } else {
        &DEFAULT_INTER
    };
    rd(t, usize::from(y) * 8 + usize::from(x))
}

/// Scaling list data. Lists are stored in up-right diagonal scan order exactly as
/// `ScalingList[sizeId][matrixId][i]` in the specification; size 0 uses 16
/// entries, sizes 1..=3 use 64 entries. For sizeId 3 all six matrices are filled
/// (chroma ones derived from sizeId 2 as for ChromaArrayType 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScalingList {
    coef: [u8; 4 * 6 * 64],
    dc: [u8; 24],
}

impl ScalingList {
    /// The default lists (Tables 7-5/7-6).
    pub fn default_lists() -> Self {
        let mut s = ScalingList {
            coef: [16; 4 * 6 * 64],
            dc: [16; 24],
        };
        for size in 0..4usize {
            for m in 0..6usize {
                s.set_default(size, m);
            }
        }
        s
    }
    fn set_default(&mut self, size: usize, m: usize) {
        for i in 0..64usize {
            wr(
                &mut self.coef,
                (size * 6 + m) * 64 + i,
                default_value(size, m, i),
            );
        }
        wr(&mut self.dc, size * 6 + m, 16);
    }
    /// The coefficient list for (`size_id` 0..=3, `matrix_id` 0..=5).
    pub fn list(&self, size_id: usize, matrix_id: usize) -> &[u8] {
        let n = if size_id == 0 { 16 } else { 64 };
        let s = (size_id * 6 + matrix_id) * 64;
        self.coef.get(s..s + n).unwrap_or(&[])
    }
    /// `scaling_list_dc_coef_minus8 + 8` for sizeId 2/3 (16 for other sizes).
    pub fn dc(&self, size_id: usize, matrix_id: usize) -> u8 {
        rd(&self.dc, size_id * 6 + matrix_id)
    }
    /// Parse `scaling_list_data()`.
    pub fn parse(r: &mut BitReader<'_>, chroma_format_idc: u8) -> Result<Self> {
        let mut s = Self::default_lists();
        for size in 0..4usize {
            let step = if size == 3 { 3 } else { 1 };
            let mut m = 0usize;
            while m < 6 {
                let pred_mode = r.flag()?;
                if !pred_mode {
                    let delta = r.ue_max(m as u32)? as usize;
                    let delta = if size == 3 {
                        delta.checked_mul(3).ok_or(Error::Invalid)?
                    } else {
                        delta
                    };
                    if delta == 0 {
                        s.set_default(size, m);
                    } else {
                        let rm = m.checked_sub(delta).ok_or(Error::Invalid)?;
                        for i in 0..64usize {
                            let v = rd(&s.coef, (size * 6 + rm) * 64 + i);
                            wr(&mut s.coef, (size * 6 + m) * 64 + i, v);
                        }
                        let dcv = rd(&s.dc, size * 6 + rm);
                        wr(&mut s.dc, size * 6 + m, dcv);
                    }
                } else {
                    let mut next: i32 = 8;
                    let num = if size == 0 { 16 } else { 64 };
                    if size > 1 {
                        let d = r.se_range(-7, 247)?;
                        next = d + 8;
                        wr(&mut s.dc, size * 6 + m, next as u8);
                    }
                    for i in 0..num {
                        let d = r.se_range(-128, 127)?;
                        next = (next + d).rem_euclid(256);
                        if next == 0 {
                            return Err(Error::Invalid);
                        }
                        wr(&mut s.coef, (size * 6 + m) * 64 + i, next as u8);
                    }
                }
                m += step;
            }
        }
        if chroma_format_idc == 3 {
            for m in [1usize, 2, 4, 5] {
                for i in 0..64usize {
                    let v = rd(&s.coef, (2 * 6 + m) * 64 + i);
                    wr(&mut s.coef, (3 * 6 + m) * 64 + i, v);
                }
                let dcv = rd(&s.dc, 2 * 6 + m);
                wr(&mut s.dc, 3 * 6 + m, dcv);
            }
        }
        Ok(s)
    }
}
