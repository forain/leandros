//! Host tests of the Pi 5 HEVC core buffer sizing (drivers/src/rpi_hevc/sizing.rs) against values
//! computed independently from the Linux rpi-6.12.y hevc_dec formulas.
#[path = "../../../drivers/src/rpi_hevc/sizing.rs"]
#[allow(dead_code)]
mod sizing;
use sizing::*;

/// Linux `hevc_d_round_up_size` written with plain u64 arithmetic (ilog2 by loop).
fn linux_round(x: u64) -> u64 {
    let mut n = 0u32;
    while (1u64 << (n + 1)) <= x { n += 1; }
    let n = if x < 256 { 8 } else { n };
    if x >= (3u64 << n) { 4u64 << n } else { 3u64 << n }
}

fn linux_sizes(w: u64, h: u64) -> (u64, u64) {
    // hevc_d_prepare_dst_format (NV12_COL128): width ALIGN 128, height ALIGN 8; hevc_d_h265_start: clamp.
    let w = if w == 0 { 1920 } else { ((w + 127) / 128 * 128).min(4096) };
    let h = if h == 0 { 1088 } else { ((h + 7) / 8 * 8).min(4096) };
    (linux_round(w * h / 4), linux_round(w * h))
}

const SHAPES: [(u32, u32); 16] = [
    (64, 64), (208, 120), (320, 240), (352, 288), (640, 360), (854, 480), (1280, 720), (1366, 768),
    (1920, 1080), (1920, 1088), (2560, 1440), (3840, 2160), (4096, 2304), (4096, 4096), (4000, 2250), (1000, 1000),
];

#[test]
fn round_up_matches_linux() {
    for x in (0usize..70000).chain((0..40).map(|k| 1usize << k % 31)).chain([3 << 20, (3 << 20) + 1, (4 << 20) - 1, 4 << 20, 100_000_000]) {
        assert_eq!(round_up_size(x) as u64, linux_round(x as u64), "x={x}");
        assert!(round_up_size(x) >= x && round_up_size(x) >= 768);
        assert!(next_size(x) > x);
    }
}

#[test]
fn pu_coeff_match_linux_for_all_shapes() {
    for &(w, h) in &SHAPES {
        let (pu, co) = pu_coeff_sizes(w, h);
        let (lp, lc) = linux_sizes(w as u64, h as u64);
        assert_eq!((pu as u64, co as u64), (lp, lc), "{w}x{h}");
    }
    // Sweep: every 8-aligned size 64x64 .. 4096x2304.
    let mut w = 64;
    while w <= 4096 {
        let mut h = 64;
        while h <= 2304 {
            let (pu, co) = pu_coeff_sizes(w + 2, h + 1); // unaligned input is rounded up first
            let (lp, lc) = linux_sizes(w as u64 + 2, h as u64 + 1);
            assert_eq!((pu as u64, co as u64), (lp, lc), "{w}x{h}");
            h += 136;
        }
        w += 192;
    }
    assert_eq!(pu_coeff_sizes(1920, 1080), (786432, 3145728));
    assert_eq!(pu_coeff_sizes(3840, 2160), (3145728, 12582912));
    assert_eq!(pu_coeff_sizes(0, 0), pu_coeff_sizes(1920, 1088));
    assert_eq!(pu_coeff_sizes(9000, 9000), pu_coeff_sizes(4096, 4096));
}

#[test]
fn sizes_never_below_picture_need_and_strides_stay_inside() {
    for &(w, h) in &SHAPES {
        let (pu, co) = pu_coeff_sizes(w, h);
        // Never rounded down: at least the raw linear formula.
        assert!(co >= (w as usize).min(4096) * (h as usize).min(4096));
        assert!(pu >= (w as usize).min(4096) * (h as usize).min(4096) / 4);
        for log2_ctb in [4u32, 5, 6] {
            let rows = ctb_rows(h, log2_ctb);
            for size in [pu, co] {
                let s = row_stride(size, rows) as usize;
                assert!(s % 64 == 0 && s > 0, "{w}x{h} ctb{}", 1 << log2_ctb);
                // The hardware writes row r at base + r*stride and stops at the stride: the last
                // row ends inside the buffer.
                assert!(s * rows as usize <= size, "{w}x{h} ctb{}", 1 << log2_ctb);
                assert!(size - s * (rows as usize) < (rows as usize) * 64 + 64, "stride rounds down by < 64 per row");
            }
        }
    }
    assert_eq!(ctb_rows(1080, 6), 17);
    assert_eq!(ctb_rows(1080, 4), 68);
    assert_eq!(ctb_rows(2304, 5), 72);
    assert_eq!(row_stride(786432, 17), 46208);
}

#[test]
fn frame_layouts_cover_linux() {
    for &(w, h) in &SHAPES {
        // Our CTB-aligned SAND frame is at least Linux's, and chroma starts after the whole luma.
        assert!(sand_frame_bytes(w, h) >= linux_frame_bytes(w, h), "{w}x{h}");
        assert!(sand_col_rows(h) >= sand_min_rows(h));
        assert_eq!(sand_col_stride(h) % 128, 0);
        // luma rows (CTB aligned) + chroma rows (half) fit one column
        assert!(sand_chroma_off(h) / 128 + align_up(h as usize, 64) / 2 <= sand_col_rows(h));
        // Colocated MV buffer = Linux setup_colmv.
        assert_eq!(colmv_picsize(w, h), ((w as usize + 63) / 64 * 64) * (((h as usize + 63) / 64 * 64) >> 4));
    }
    assert_eq!(sand_frame_bytes(1920, 1080), 15 * 128 * 1088 * 3 / 2);
}

#[test]
fn guard_pattern_and_length() {
    assert_eq!(guard_len(1 << 20, 786432), GUARD_MAX.min((1 << 20) - 786432));
    assert!(guard_len(786432 + GUARD_MIN, 786432) >= GUARD_MIN);
    assert_eq!(guard_len(100, 200), 0);
    let mut g = vec![0u8; GUARD_MIN];
    assert!(!guard_intact(&g));
    fill_guard(&mut g);
    assert!(guard_intact(&g));
    for i in [0, 1, 4095, GUARD_MIN - 1] { let o = g[i]; g[i] ^= 1; assert!(!guard_intact(&g)); g[i] = o; }
    // a constant fill (typical overrun payload) is caught
    for fill in [0u8, 0xff, 0xA5] { assert!(!guard_intact(&vec![fill; GUARD_MIN])); }
}
