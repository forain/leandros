//! The parts of the V4L2 stateless HEVC controls that need checking before they
//! become a job (layouts: `v4l2-controls.h`). Pure, for the host tests in
//! `drivers/hevc-tests`.
use super::job::{self, ScalingMatrix};
use alloc::vec::Vec;

/// Size of `v4l2_ctrl_hevc_scaling_matrix`.
pub const MATRIX_SIZE: usize = 1000;

/// Column and row boundaries in CTBs of a `v4l2_ctrl_hevc_pps`.
pub fn tile_bounds(pps: &[u8], flags: u64, ctb_w: u32, ctb_h: u32) -> Result<(Vec<u32>, Vec<u32>), &'static str> {
    if flags & (1 << 11) == 0 { return Ok(job::single_tile(ctb_w, ctb_h)); }
    let (nc, nr) = (pps[8] as usize + 1, pps[9] as usize + 1);
    if nc > 20 || nr > 22 || nc as u32 > ctb_w || nr as u32 > ctb_h { return Err("tile count"); }
    let bd = |n: usize, total: u32, base: usize, max: usize| -> Result<Vec<u32>, &'static str> {
        let mut v = alloc::vec![0u32];
        let mut acc = 0u32;
        for i in 0..n {
            if flags & (1 << 20) != 0 { acc = ((i as u32 + 1) * total) / n as u32; }
            else if i + 1 < n { if i >= max { return Err("tile table"); } acc += pps[base + i] as u32 + 1; }
            else { acc = total; }
            // The last tile takes what the others leave, which must be something.
            if acc > total || v.last().is_some_and(|&p| p >= acc) { return Err("tile sum"); }
            v.push(acc);
        }
        Ok(v)
    };
    Ok((bd(nc, ctb_w, 10, 20)?, bd(nr, ctb_h, 30, 22)?))
}

/// Entries in use of the DPB of a `v4l2_ctrl_hevc_decode_params`.
pub fn dpb_count(dec: &[u8]) -> Result<usize, &'static str> {
    match dec.get(8) {
        Some(&n) if n <= 16 => Ok(n as usize),
        _ => Err("dpb entries"),
    }
}

/// Is there a whole scaling matrix control?
pub fn matrix_present(b: Option<&[u8]>) -> bool { b.is_some_and(|b| b.len() >= MATRIX_SIZE) }

/// `b`: at least `MATRIX_SIZE` bytes.
pub fn scaling_matrix(b: &[u8]) -> ScalingMatrix {
    let mut m = ScalingMatrix { l4: [[0; 16]; 6], l8: [[0; 64]; 6], l16: [[0; 64]; 6], dc16: [0; 6], l32: [[0; 64]; 6], dc32: [0; 6] };
    for i in 0..6 {
        m.l4[i].copy_from_slice(&b[i * 16..i * 16 + 16]);
        m.l8[i].copy_from_slice(&b[96 + i * 64..96 + i * 64 + 64]);
        m.l16[i].copy_from_slice(&b[480 + i * 64..480 + i * 64 + 64]);
    }
    for i in 0..2 { m.l32[i].copy_from_slice(&b[864 + i * 64..864 + i * 64 + 64]); }
    m.dc16.copy_from_slice(&b[992..998]);
    m.dc32[..2].copy_from_slice(&b[998..1000]);
    m
}
