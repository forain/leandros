//! 10-bit SAND128 ("SAND30", V4L2 `NV12_10_COL128` = `NC30`, DRM `P030` + `SAND128`) layout, sizing
//! and the SAND30 <-> P010 reference converters. Pure, host-testable, no hardware access.
//!
//! Layout (Linux rpi-hevc-dec / FFmpeg rpi sand30): the frame is a sequence of 128-byte wide
//! columns. A byte row of a column is 32 little-endian 32-bit words; each word packs three 10-bit
//! samples (bits 0-9, 10-19, 20-29, bits 30-31 zero), so a column is 96 samples wide. Luma rows
//! come first (`luma_rows` of them), then the interleaved CbCr rows (96 samples = 48 chroma pairs
//! per row, `luma_rows/2` rows). Our decoder keeps the CTB-aligned `luma_rows = align(h, 64)` of
//! the 8-bit layout, a valid Linux instance (column height `bytesperline` >= `align(h,8)*3/2`).

use super::sand::align;

/// Samples per 128-byte column row.
pub const PX_PER_COL: u32 = 96;
/// Bytes per column row.
pub const COL_BYTES: usize = 128;

/// Number of columns for a frame `w` samples wide.
pub fn cols(w: u32) -> u32 { (w + PX_PER_COL - 1) / PX_PER_COL }

/// Rows of luma per column in our layout (the chroma plane starts this many rows in).
pub fn luma_rows(h: u32) -> u32 { align(h, 64) }

/// Rows per column (luma + chroma) in our layout: the V4L2 "column height" / `bytesperline`.
pub fn col_rows(h: u32) -> u32 { luma_rows(h) * 3 / 2 }

/// Bytes of one column in our layout.
pub fn col_stride(h: u32) -> usize { col_rows(h) as usize * COL_BYTES }

/// Bytes of a whole frame in our layout.
pub fn frame_bytes(w: u32, h: u32) -> usize { cols(w) as usize * col_stride(h) }

/// Linux CAPTURE width for NC30: `ALIGN((w+2)/3, 32) * 3` (whole 96-sample columns).
pub fn linux_width(w: u32) -> u32 { align((w + 2) / 3, 32) * 3 }

/// Linux minimum column height (`bytesperline`) for NC30: `ALIGN(h, 8) * 3 / 2`.
pub fn linux_col_rows(h: u32) -> u32 { align(h, 8) * 3 / 2 }

/// Linux `sizeimage` for NC30 given a column height `bpl`: `bpl * width * 4 / 3`.
pub fn linux_sizeimage(w: u32, h: u32, bpl: u32) -> usize {
    let bpl = bpl.max(linux_col_rows(h));
    bpl as usize * linux_width(w) as usize * 4 / 3
}

/// Linear P010 sizes for `w` x `h`: (bytes per line, chroma plane offset, total bytes).
pub fn p010_layout(w: u32, h: u32) -> (usize, usize, usize) {
    let bpl = w as usize * 2;
    let uv = bpl * h as usize;
    (bpl, uv, uv + bpl * ((h as usize + 1) / 2))
}

/// Unpack one 128-byte column row (96 samples) into `dst` (at most `n <= 96` samples written),
/// MSB-aligned (`<< 6`) as P010 wants.
#[inline]
fn unpack_row(src: &[u8], dst: &mut [u16], n: usize) {
    for i in 0..n {
        let wd = u32::from_le_bytes([src[i / 3 * 4], src[i / 3 * 4 + 1], src[i / 3 * 4 + 2], src[i / 3 * 4 + 3]]);
        dst[i] = (((wd >> (10 * (i % 3))) & 0x3ff) as u16) << 6;
    }
}

/// Pack up to 96 MSB-aligned samples (`>> 6`) into one 128-byte column row; missing samples are 0.
#[inline]
fn pack_row(src: &[u16], dst: &mut [u8]) {
    for wi in 0..32 {
        let mut wd = 0u32;
        for k in 0..3 {
            let i = wi * 3 + k;
            if i < src.len() { wd |= ((src[i] >> 6) as u32 & 0x3ff) << (10 * k); }
        }
        dst[wi * 4..wi * 4 + 4].copy_from_slice(&wd.to_le_bytes());
    }
}

/// De-SAND a 10-bit frame into linear P010 (`u16` samples, value `<< 6`). Luma row `y` is at
/// `dst[y*stride ..]`, the interleaved chroma plane at `dst[uv_off + r*stride ..]`; `stride` and
/// `uv_off` are in u16 units, `stride >= w`, `w` even is not required but chroma pairs need `w`
/// rounded up to even. `dst` must hold `uv_off + ceil(h/2)*stride` samples and `uv_off >= h*stride`.
/// Returns false (nothing written) when a buffer is too small.
pub fn sand30_to_p010(src: &[u8], w: u32, h: u32, dst: &mut [u16], stride: usize, uv_off: usize) -> bool {
    let (w, h) = (w as usize, h as usize);
    let cs = col_stride(h as u32);
    let hh = luma_rows(h as u32) as usize;
    let cw = (w + 1) & !1;
    if src.len() < frame_bytes(w as u32, h as u32) || stride < cw || uv_off < h * stride
        || dst.len() < uv_off + (h + 1) / 2 * stride { return false; }
    for c in 0..cols(w as u32) as usize {
        let x0 = c * PX_PER_COL as usize;
        let n = (w - x0).min(PX_PER_COL as usize);
        let nc = (cw - x0).min(PX_PER_COL as usize);
        let col = &src[c * cs..(c + 1) * cs];
        for r in 0..h {
            unpack_row(&col[r * COL_BYTES..], &mut dst[r * stride + x0..], n);
        }
        for r in 0..(h + 1) / 2 {
            unpack_row(&col[(hh + r) * COL_BYTES..], &mut dst[uv_off + r * stride + x0..], nc);
        }
    }
    true
}

/// Inverse of [`sand30_to_p010`]: pack linear P010 into our SAND30 layout (test vectors, and the
/// reference for an encoder-side/test-pattern generator). Padding is zeroed.
pub fn p010_to_sand30(src: &[u16], w: u32, h: u32, stride: usize, uv_off: usize, dst: &mut [u8]) -> bool {
    let (w, h) = (w as usize, h as usize);
    let cs = col_stride(h as u32);
    let hh = luma_rows(h as u32) as usize;
    let cw = (w + 1) & !1;
    if dst.len() < frame_bytes(w as u32, h as u32) || stride < cw || uv_off < h * stride
        || src.len() < uv_off + (h + 1) / 2 * stride { return false; }
    dst[..frame_bytes(w as u32, h as u32)].fill(0);
    for c in 0..cols(w as u32) as usize {
        let x0 = c * PX_PER_COL as usize;
        let n = (w - x0).min(PX_PER_COL as usize);
        let nc = (cw - x0).min(PX_PER_COL as usize);
        let col = &mut dst[c * cs..(c + 1) * cs];
        for r in 0..h {
            pack_row(&src[r * stride + x0..r * stride + x0 + n], &mut col[r * COL_BYTES..(r + 1) * COL_BYTES]);
        }
        for r in 0..(h + 1) / 2 {
            pack_row(&src[uv_off + r * stride + x0..uv_off + r * stride + x0 + nc], &mut col[(hh + r) * COL_BYTES..(hh + r + 1) * COL_BYTES]);
        }
    }
    true
}
