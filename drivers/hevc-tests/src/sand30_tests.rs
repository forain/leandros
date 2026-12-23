use super::sand30::*;

fn pattern(w: u32, h: u32) -> (Vec<u16>, usize, usize) {
    let stride = ((w as usize + 1) & !1) + 6;
    let uv = stride * h as usize;
    let mut v = vec![0u16; uv + stride * ((h as usize + 1) / 2)];
    let mut s = 0x1234_5678u32;
    for p in v.iter_mut() { s = s.wrapping_mul(1664525).wrapping_add(1013904223); *p = ((s >> 16) as u16 & 0x3ff) << 6; }
    (v, stride, uv)
}

fn roundtrip(w: u32, h: u32) {
    let (src, stride, uv) = pattern(w, h);
    let mut sand = vec![0xa5u8; frame_bytes(w, h)];
    assert!(p010_to_sand30(&src, w, h, stride, uv, &mut sand));
    let mut out = vec![0u16; src.len()];
    assert!(sand30_to_p010(&sand, w, h, &mut out, stride, uv));
    let cw = (w as usize + 1) & !1;
    for y in 0..h as usize { assert_eq!(&out[y * stride..y * stride + w as usize], &src[y * stride..y * stride + w as usize], "luma {w}x{h} y{y}"); }
    for r in 0..(h as usize + 1) / 2 { assert_eq!(&out[uv + r * stride..uv + r * stride + cw], &src[uv + r * stride..uv + r * stride + cw], "chroma {w}x{h} r{r}"); }
}

#[test]
fn roundtrip_sizes() {
    for &(w, h) in &[(16, 16), (96, 64), (97, 65), (200, 70), (208, 120), (1280, 720), (1920, 1080), (333, 177), (3840, 2160)] { roundtrip(w, h); }
}

#[test]
fn word_packing_known() {
    // sample i of a row: word i/3, bits 10*(i%3); P010 value is the 10-bit sample << 6.
    let (w, h) = (96u32, 8u32);
    let stride = 96usize;
    let uv = stride * h as usize;
    let mut p = vec![0u16; uv + stride * 4];
    p[0] = 1 << 6; p[1] = 2 << 6; p[2] = 3 << 6; p[3] = 0x3ff << 6;
    let mut sand = vec![0u8; frame_bytes(w, h)];
    assert!(p010_to_sand30(&p, w, h, stride, uv, &mut sand));
    assert_eq!(u32::from_le_bytes(sand[0..4].try_into().unwrap()), 1 | 2 << 10 | 3 << 20);
    assert_eq!(u32::from_le_bytes(sand[4..8].try_into().unwrap()), 0x3ff);
}

#[test]
fn too_small_buffers_refused() {
    let (src, stride, uv) = pattern(100, 40);
    let mut sand = vec![0u8; frame_bytes(100, 40)];
    assert!(!p010_to_sand30(&src[..10], 100, 40, stride, uv, &mut sand));
    assert!(!p010_to_sand30(&src, 100, 40, stride, uv, &mut sand[..100]));
    let mut out = vec![0u16; src.len()];
    assert!(!sand30_to_p010(&sand[..100], 100, 40, &mut out, stride, uv));
    assert!(!sand30_to_p010(&sand, 100, 40, &mut out[..10], stride, uv));
}

#[test]
fn sizes() {
    // our layout
    assert_eq!(cols(1920), 20); assert_eq!(cols(3840), 40); assert_eq!(cols(1280), 14); assert_eq!(cols(4096), 43);
    assert_eq!(luma_rows(1080), 1088); assert_eq!(col_rows(1080), 1632);
    assert_eq!(frame_bytes(1920, 1080), 20 * 1632 * 128);
    assert_eq!(frame_bytes(3840, 2160), 40 * (2176 * 3 / 2) * 128);
    assert_eq!(frame_bytes(97, 65), 2 * (128 * 3 / 2) * 128);
    // Linux formulas
    assert_eq!(linux_width(1920), 1920); assert_eq!(linux_width(1280), 1344); assert_eq!(linux_width(4096), 4128);
    assert_eq!(linux_width(3840), 3840); assert_eq!(linux_width(1), 96); assert_eq!(linux_width(97), 192);
    assert_eq!(linux_col_rows(1080), 1620); assert_eq!(linux_col_rows(720), 1080); assert_eq!(linux_col_rows(2160), 3240);
    assert_eq!(linux_sizeimage(1920, 1080, 1620), 1620 * 1920 * 4 / 3);
    assert_eq!(linux_sizeimage(1920, 1080, 0), 1620 * 1920 * 4 / 3);
    assert_eq!(linux_sizeimage(3840, 2160, 3240), 3240 * 3840 * 4 / 3);
    // sizeimage == cols * col_rows * 128 when the column height is the Linux minimum
    for &(w, h) in &[(1280u32, 720u32), (1920, 1080), (3840, 2160), (4096, 2160), (333, 177)] {
        assert_eq!(linux_sizeimage(w, h, linux_col_rows(h)), cols(w) as usize * linux_col_rows(h) as usize * 128);
        assert!(frame_bytes(w, h) >= linux_sizeimage(w, h, linux_col_rows(h)));
    }
    assert_eq!(p010_layout(1920, 1080), (3840, 3840 * 1080, 3840 * 1080 * 3 / 2));
    assert_eq!(p010_layout(101, 51).2, 202 * 51 + 202 * 26);
}

/// The decoder programs one column stride and one chroma offset for both depths.
#[test]
fn both_depths_share_the_column_geometry() {
    for (w, h) in [(208, 120), (1280, 720), (1920, 1080), (3840, 2160), (4096, 2176)] {
        assert_eq!(col_stride(h), super::sand::col_stride(h));
        assert_eq!(luma_rows(h), super::sand::luma_rows(h));
        // What the V4L2 node reports is Linux's sizeimage for that column height.
        assert_eq!(frame_bytes(w, h), linux_sizeimage(w, h, col_rows(h)));
        assert!(frame_bytes(w, h) > super::sand::frame_bytes(w, h));
    }
}

/// The stateful node's converter gives what `sand30_to_p010` gives, with a cropped start and a widened chroma row, too.
#[test]
fn desand_p010_equals_the_reference() {
    use crate::front::{desand_p010, frame_layout, Geom};
    for (w, h) in [(16u32, 16u32), (96, 64), (98, 66), (200, 70), (416, 240)] {
        let (bpl, uv) = (2 * (w as usize + 6), h as usize + 2);
        let mut src = vec![0u16; w as usize * (h + h / 2) as usize];
        let mut s = 7u32;
        for v in src.iter_mut() { s = s.wrapping_mul(1_103_515_245).wrapping_add(12345); *v = ((s >> 16) as u16) << 6; }
        let g = Geom { w, h, x0: 0, y0: 0, vw: w, vh: h, ten: true };
        let (cs, hh, bytes) = frame_layout(&g);
        let mut sand = vec![0u8; bytes];
        assert!(p010_to_sand30(&src, w, h, w as usize, w as usize * h as usize, &mut sand));
        let at = |d: &[u8], o: usize| u16::from_le_bytes([d[o], d[o + 1]]);
        for (x0, y0, vw, vh) in [(0, 0, w, h), (2, 2, w - 2, h - 2), (4, 0, w - 7, h - 3)] {
            let g = Geom { x0, y0, vw, vh, ..g };
            let mut dst = vec![0xEEu8; bpl * (uv + uv.div_ceil(2))];
            assert!(desand_p010(&sand, cs, hh, &g, &mut dst, bpl, uv));
            for y in 0..vh as usize { for x in 0..vw as usize {
                assert_eq!(at(&dst, y * bpl + 2 * x), src[(y0 as usize + y) * w as usize + x0 as usize + x]);
            } }
            for y in 0..vh.div_ceil(2) as usize { for x in 0..(vw + vw % 2) as usize {
                assert_eq!(at(&dst, (uv + y) * bpl + 2 * x), src[(h as usize + y0 as usize / 2 + y) * w as usize + x0 as usize + x]);
            } }
            // nothing behind a row
            assert_eq!(at(&dst, 2 * vw as usize), 0xEEEE);
            // too small in any way: refused
            assert!(!desand_p010(&sand, cs, hh, &g, &mut dst, 2 * vw as usize - 2, uv));
            let n = dst.len();
            assert!(!desand_p010(&sand, cs, hh, &g, &mut dst[..n / 2], bpl, uv));
        }
        let mut dst = vec![0u8; bpl * 2 * uv];
        assert!(!desand_p010(&sand[..bytes / 2], cs, hh, &g, &mut dst, bpl, uv));
    }
}
