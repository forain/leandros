//! SAND128 (Broadcom column format, V4L2 `NV12MT_COL128`) helpers shared by every front-end of
//! the HEVC core (the stateless V4L2 decoder, the stateful one, the in-kernel self-test).
//!
//! 8-bit layout: the frame is a sequence of 128-byte wide columns. Each column holds `align(h,64)`
//! rows of luma followed by `align(h,64)/2` rows of interleaved CbCr, `col_stride` bytes in all.
//! Pure functions, host-testable, no hardware access.

#[inline]
pub fn align(x: u32, a: u32) -> u32 { (x + a - 1) / a * a }

/// Rows of luma per column (the chroma plane starts this many rows into the column).
pub fn luma_rows(h: u32) -> u32 { align(h, 64) }

/// Bytes of one column for a frame of height `h`.
pub fn col_stride(h: u32) -> usize { luma_rows(h) as usize * 3 / 2 * 128 }

/// Bytes of a whole frame of `w` x `h`.
pub fn frame_bytes(w: u32, h: u32) -> usize { (align(w, 128) / 128) as usize * col_stride(h) }

/// De-SAND an 8-bit frame into linear NV12: luma rows at `dst[y*bpl ..]`, the interleaved
/// chroma plane at `dst[uv_off + c*bpl ..]`. `dst` must hold `uv_off + (h/2)*bpl` bytes and
/// `bpl >= w`. Returns false (nothing written) when a buffer is too small.
pub fn sand8_to_nv12(src: &[u8], w: u32, h: u32, dst: &mut [u8], bpl: usize, uv_off: usize) -> bool {
    let (w, h) = (w as usize, h as usize);
    let cs = col_stride(h as u32);
    let hh = luma_rows(h as u32) as usize;
    if src.len() < frame_bytes(w as u32, h as u32) || bpl < w || dst.len() < uv_off + (h / 2) * bpl || uv_off < h * bpl {
        return false;
    }
    let cols = (w + 127) / 128;
    for c in 0..cols {
        let x0 = c * 128;
        let n = (w - x0).min(128);
        let col = &src[c * cs..(c + 1) * cs];
        for r in 0..h {
            dst[r * bpl + x0..r * bpl + x0 + n].copy_from_slice(&col[r * 128..r * 128 + n]);
        }
        for r in 0..h / 2 {
            dst[uv_off + r * bpl + x0..uv_off + r * bpl + x0 + n].copy_from_slice(&col[(hh + r) * 128..(hh + r) * 128 + n]);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn sand8_roundtrip_layout() {
        let (w, h) = (200u32, 70u32);
        let cs = col_stride(h);
        let mut src = vec![0u8; frame_bytes(w, h)];
        let hh = luma_rows(h) as usize;
        for x in 0..w as usize { for y in 0..h as usize { src[(x / 128) * cs + y * 128 + x % 128] = (x * 7 + y * 3) as u8; } }
        for x in 0..w as usize { for y in 0..h as usize / 2 { src[(x / 128) * cs + (hh + y) * 128 + x % 128] = (x * 5 + y * 11) as u8; } }
        let bpl = 224usize;
        let uv = bpl * h as usize;
        let mut dst = vec![0u8; uv + bpl * h as usize / 2];
        assert!(sand8_to_nv12(&src, w, h, &mut dst, bpl, uv));
        for x in 0..w as usize { for y in 0..h as usize { assert_eq!(dst[y * bpl + x], (x * 7 + y * 3) as u8); } }
        for x in 0..w as usize { for y in 0..h as usize / 2 { assert_eq!(dst[uv + y * bpl + x], (x * 5 + y * 11) as u8); } }
        assert!(!sand8_to_nv12(&src[..10], w, h, &mut dst, bpl, uv));
    }
}
