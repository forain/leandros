//! Annex-B byte stream splitting, NAL unit header and emulation prevention.
use crate::{Error, Result};

/// NAL unit type codes (Table 7-1) used by this crate.
pub mod nal_type {
    pub const TRAIL_N: u8 = 0;
    pub const TRAIL_R: u8 = 1;
    pub const RADL_N: u8 = 6;
    pub const RADL_R: u8 = 7;
    pub const RASL_N: u8 = 8;
    pub const RASL_R: u8 = 9;
    pub const BLA_W_LP: u8 = 16;
    pub const BLA_N_LP: u8 = 18;
    pub const IDR_W_RADL: u8 = 19;
    pub const IDR_N_LP: u8 = 20;
    pub const CRA: u8 = 21;
    pub const VPS: u8 = 32;
    pub const SPS: u8 = 33;
    pub const PPS: u8 = 34;
    pub const AUD: u8 = 35;
    pub const EOS: u8 = 36;
    pub const EOB: u8 = 37;
}

/// Parsed two-byte NAL unit header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NalHeader {
    /// `nal_unit_type` (0..=63).
    pub nal_type: u8,
    /// `nuh_layer_id`.
    pub layer_id: u8,
    /// `TemporalId` (= nuh_temporal_id_plus1 - 1).
    pub temporal_id: u8,
}

impl NalHeader {
    /// Parse the header from the first two bytes of a NAL unit.
    pub fn parse(nal: &[u8]) -> Result<NalHeader> {
        let b0 = *nal.first().ok_or(Error::Overrun)?;
        let b1 = *nal.get(1).ok_or(Error::Overrun)?;
        if b0 & 0x80 != 0 {
            return Err(Error::Invalid);
        }
        let tid_plus1 = b1 & 7;
        if tid_plus1 == 0 {
            return Err(Error::Invalid);
        }
        Ok(NalHeader {
            nal_type: (b0 >> 1) & 0x3f,
            layer_id: ((b0 & 1) << 5) | (b1 >> 3),
            temporal_id: tid_plus1 - 1,
        })
    }
    /// VCL NAL unit (slice segment).
    pub fn is_vcl(&self) -> bool {
        self.nal_type < 32
    }
    /// IRAP picture (types 16..=23).
    pub fn is_irap(&self) -> bool {
        (16..=23).contains(&self.nal_type)
    }
    /// IDR picture.
    pub fn is_idr(&self) -> bool {
        self.nal_type == 19 || self.nal_type == 20
    }
    /// BLA picture.
    pub fn is_bla(&self) -> bool {
        (16..=18).contains(&self.nal_type)
    }
    /// CRA picture.
    pub fn is_cra(&self) -> bool {
        self.nal_type == 21
    }
    /// RASL picture.
    pub fn is_rasl(&self) -> bool {
        self.nal_type == 8 || self.nal_type == 9
    }
    /// RADL picture.
    pub fn is_radl(&self) -> bool {
        self.nal_type == 6 || self.nal_type == 7
    }
    /// Sub-layer non-reference picture (even types below 16).
    pub fn is_sub_layer_non_ref(&self) -> bool {
        self.nal_type < 16 && self.nal_type & 1 == 0
    }
}

/// Iterator over the NAL units (start code stripped, trailing zeros trimmed)
/// of an Annex-B byte stream. Empty units are skipped.
#[derive(Clone, Debug)]
pub struct NalIter<'a> {
    data: &'a [u8],
    pos: usize,
}

/// Split an Annex-B byte stream (3- or 4-byte start codes).
pub fn split_annexb(data: &[u8]) -> NalIter<'_> {
    NalIter { data, pos: 0 }
}

impl<'a> Iterator for NalIter<'a> {
    type Item = &'a [u8];
    fn next(&mut self) -> Option<&'a [u8]> {
        let d = self.data;
        let n = d.len();
        loop {
            let mut i = self.pos;
            // find 00 00 01
            let start = loop {
                match (d.get(i), d.get(i + 1), d.get(i + 2)) {
                    (Some(0), Some(0), Some(1)) => break i + 3,
                    (_, _, None) => {
                        self.pos = n;
                        return None;
                    }
                    _ => i += 1,
                }
            };
            // find the next 00 00 00 / 00 00 01 (cannot occur inside a NAL)
            let mut j = start;
            let end = loop {
                match (d.get(j), d.get(j + 1), d.get(j + 2)) {
                    (Some(0), Some(0), Some(x)) if *x <= 1 => break j,
                    (None, _, _) => break n,
                    (_, _, None) => break n,
                    _ => j += 1,
                }
            };
            self.pos = end;
            let mut nal = d.get(start..end).unwrap_or(&[]);
            while let Some((&0, rest)) = nal.split_last() {
                nal = rest;
            }
            if !nal.is_empty() {
                return Some(nal);
            }
        }
    }
}

fn unescape_impl(
    src: &[u8],
    dst: &mut [u8],
    mut pos: Option<&mut [u32]>,
    truncate: bool,
) -> Result<(usize, usize)> {
    let mut zeros = 0u32;
    let mut o = 0usize;
    let mut np = 0usize;
    for (i, &b) in src.iter().enumerate() {
        if zeros >= 2 && b == 3 {
            if let Some(p) = pos.as_deref_mut() {
                let s = p.get_mut(np).ok_or(Error::BufferTooSmall)?;
                *s = u32::try_from(i).map_err(|_| Error::TooLarge)?;
            }
            np += 1;
            zeros = 0;
            continue;
        }
        match dst.get_mut(o) {
            Some(s) => *s = b,
            None => {
                if truncate {
                    break;
                }
                return Err(Error::BufferTooSmall);
            }
        }
        o += 1;
        zeros = if b == 0 { zeros.saturating_add(1) } else { 0 };
    }
    Ok((o, np))
}

/// Remove emulation prevention bytes (`00 00 03` -> `00 00`) from `src` into `dst`.
/// Returns the RBSP length, or `BufferTooSmall`.
pub fn unescape(src: &[u8], dst: &mut [u8]) -> Result<usize> {
    unescape_impl(src, dst, None, false).map(|r| r.0)
}

/// Like [`unescape`] but stops silently when `dst` is full (use for slice headers,
/// which are bounded, when the NAL is larger than the scratch buffer).
pub fn unescape_prefix(src: &[u8], dst: &mut [u8]) -> usize {
    unescape_impl(src, dst, None, true)
        .map(|r| r.0)
        .unwrap_or(0)
}

/// Like [`unescape`] but also records, in `positions`, the index in `src` of every
/// removed 0x03 byte (escaped coordinates). Returns `(rbsp_len, removed_count)`.
pub fn unescape_with_positions(
    src: &[u8],
    dst: &mut [u8],
    positions: &mut [u32],
) -> Result<(usize, usize)> {
    unescape_impl(src, dst, Some(positions), false)
}

/// Convert an escaped offset (index into the NAL data) to an RBSP offset, given the
/// removed-byte positions from [`unescape_with_positions`].
pub fn escaped_to_rbsp(positions: &[u32], escaped: usize) -> usize {
    let removed = positions
        .iter()
        .filter(|&&p| (p as usize) < escaped)
        .count();
    escaped.saturating_sub(removed)
}

/// Convert an RBSP offset to an escaped offset (index into the NAL data).
pub fn rbsp_to_escaped(positions: &[u32], rbsp: usize) -> usize {
    let mut esc = rbsp;
    for &p in positions {
        if (p as usize) <= esc {
            esc += 1;
        } else {
            break;
        }
    }
    esc
}
