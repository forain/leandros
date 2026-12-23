//! Display buffer (DDB) split, pure arithmetic (host-tested in
//! drivers/i915-tests). Linux gen9 skl_ddb_get_pipe_allocation_limits and the
//! single-plane-plus-cursor case of skl_crtc_allocate_plane_ddb.

/// skl_ddb_entry_write: start | (end - 1) << 16, end exclusive; 0 = empty.
pub fn ddb_entry(start: u32, end: u32) -> u32 { if end == 0 { 0 } else { (end - 1) << 16 | start } }

/// The pipe's slice of the DDB: each active pipe is weighted by its
/// hdisplay (`widths[p] == 0` = pipe off). `[start, end)`.
pub fn pipe_limits(ddb_size: u32, widths: &[u32], pipe: usize) -> Option<(u32, u32)> {
    let total: u64 = widths.iter().map(|&w| w as u64).sum();
    if pipe >= widths.len() || widths[pipe] == 0 { return None; }
    let before: u64 = widths[..pipe].iter().map(|&w| w as u64).sum();
    let start = (ddb_size as u64 * before / total) as u32;
    let end = (ddb_size as u64 * (before + widths[pipe] as u64) / total) as u32;
    Some((start, end))
}

/// skl_ddb_get_pipe_allocation_limits (display 9: no DBuf slices) and
/// skl_crtc_allocate_plane_ddb for one universal plane plus the cursor: the
/// cursor gets max(32 with one active pipe else 8, `cursor_min`) blocks at
/// the top of the pipe's range, the single plane everything below it (the
/// data-rate split of the left-over blocks gives one plane all of them).
/// Returns `(plane, cursor)` as `[start, end)`.
pub fn skl_ddb_plan(ddb_size: u32, widths: &[u32], pipe: usize, cursor_min: u32) -> Option<((u32, u32), (u32, u32))> {
    let (start, end) = pipe_limits(ddb_size, widths, pipe)?;
    let active = widths.iter().filter(|&&w| w != 0).count();
    let cur = cursor_min.max(if active == 1 { 32 } else { 8 });
    if end <= start + cur { return None; }
    Some(((start, end - cur), (end - cur, end)))
}

/// Do two `[start, end)` ranges share a block?
pub fn overlaps(a: (u32, u32), b: (u32, u32)) -> bool { a.0 < b.1 && b.0 < a.1 && a.0 < a.1 && b.0 < b.1 }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_pipe_takes_everything() {
        assert_eq!(skl_ddb_plan(892, &[1920], 0, 0), Some(((0, 860), (860, 892))));
        assert_eq!(skl_ddb_plan(892, &[1920, 0, 0], 0, 0), Some(((0, 860), (860, 892))));
        assert_eq!(skl_ddb_plan(892, &[0, 1920], 0, 0), None);
    }

    #[test]
    fn equal_widths_split_in_half() {
        // Linux: 892 * 1920 / 3840 = 446 per pipe, cursor 8.
        assert_eq!(pipe_limits(892, &[1920, 1920], 0), Some((0, 446)));
        assert_eq!(pipe_limits(892, &[1920, 1920], 1), Some((446, 892)));
        assert_eq!(skl_ddb_plan(892, &[1920, 1920], 0, 0), Some(((0, 438), (438, 446))));
        assert_eq!(skl_ddb_plan(892, &[1920, 1920], 1, 0), Some(((446, 884), (884, 892))));
    }

    #[test]
    fn proportional_to_width() {
        // 1920 + 1280: A = 892*1920/3200 = 535, B = rest.
        assert_eq!(pipe_limits(892, &[1920, 1280], 0), Some((0, 535)));
        assert_eq!(pipe_limits(892, &[1920, 1280], 1), Some((535, 892)));
        // three pipes: ranges tile the DDB without gaps or overlaps
        let w = [1920, 1366, 3840];
        let mut prev = 0;
        for p in 0..3 {
            let (s, e) = pipe_limits(892, &w, p).unwrap();
            assert_eq!(s, prev);
            assert!(e > s);
            prev = e;
        }
        assert_eq!(prev, 892);
    }

    #[test]
    fn cursor_min_and_too_small() {
        assert_eq!(skl_ddb_plan(892, &[1920, 1920], 0, 16), Some(((0, 430), (430, 446))));
        assert_eq!(skl_ddb_plan(10, &[1, 1], 0, 8), None);
    }

    #[test]
    fn entry_encoding_and_overlap() {
        assert_eq!(ddb_entry(0, 446), 445 << 16);
        assert_eq!(ddb_entry(446, 892), 891 << 16 | 446);
        assert_eq!(ddb_entry(0, 0), 0);
        assert!(!overlaps((0, 446), (446, 892)));
        assert!(overlaps((0, 447), (446, 892)));
        assert!(!overlaps((5, 5), (0, 10)));
    }
}

/// skl_compute_plane_wm + skl_allocate_plane_ddb's level check, for one
/// linear (not X/Y-tiled, not rotated, unscaled) 4-byte-per-pixel plane on
/// display version 9 without IPC: levels 0..7 then WM_TRANS (off: gen9 has
/// a transition WM only with IPC). `clk` pixel rate kHz, `ddb` the plane's
/// DDB blocks. Fixed16 math as Linux's (values * 65536).
pub fn skl_plane_wm(lat: &[u32; 8], clk: u64, htot: u32, width: u32, ddb: u32) -> [u32; 9] {
    skl_plane_wm_lx(lat, clk, htot, width, ddb, false)
}

/// The same for an X-tiled plane: every enabled level's latency is 15 us longer (Linux
/// `skl_compute_plane_wm`, the gen9 memory bandwidth workaround `skl_needs_memory_bw_wa`) and a
/// line has no extra block (`skl_compute_wm_params`, below display version 10).
pub fn skl_plane_wm_x(lat: &[u32; 8], clk: u64, htot: u32, width: u32, ddb: u32) -> [u32; 9] {
    skl_plane_wm_lx(lat, clk, htot, width, ddb, true)
}

fn skl_plane_wm_lx(lat: &[u32; 8], clk: u64, htot: u32, width: u32, ddb: u32, x_tiled: bool) -> [u32; 9] {
    const CPP: u64 = 4;
    const BLK: u64 = 512;
    let mut out = [0u32; 9];
    if clk == 0 || htot == 0 || ddb == 0 { return out; }
    let htot = htot as u64;
    let bytes_per_line = width as u64 * CPP;
    // Linear: DIV_ROUND_UP(bytes, 512) + 1.
    let pbpl = (bytes_per_line + BLK - 1) / BLK + !x_tiled as u64;
    let linetime_us = (htot * 1000 + clk - 1) / clk;
    for level in 0..8 {
        let latency = lat[level] as u64;
        if latency == 0 { break; }
        let latency = if x_tiled { latency + 15 } else { latency };
        // skl_wm_method1: latency * rate * cpp / (1000 * 512), fixed16.
        let m1 = (latency * clk * CPP << 16) / (1000 * BLK);
        // skl_wm_method2: DIV_ROUND_UP(latency * rate, htotal * 1000) * pbpl.
        let m2 = ((latency * clk + htot * 1000 - 1) / (htot * 1000)) * (pbpl << 16);
        let sel = if CPP * htot / BLK < 1 && bytes_per_line / BLK < 1 { m2 }
                  else if latency >= linetime_us { m1.min(m2) } // display version 9
                  else { m1 };
        let mut blocks = ((sel + 0xFFFF) >> 16) + 1;
        if level >= 1 { blocks += 1; } // Display WA #1126 (not Y-tiled)
        let lines = (sel + (pbpl << 16) - 1) / (pbpl << 16);
        let min_ddb = blocks + (blocks + 9) / 10;
        // Bspec: lines <= 31; a level must fit the DDB (else it and every
        // level above are disabled).
        if lines > 31 || min_ddb > ddb as u64 || blocks > 0x3FF { break; }
        out[level] = 1 << 31 | (lines as u32) << 14 | blocks as u32;
    }
    out
}

/// skl_compute_wm_params + skl_compute_plane_wm for one Y-tiled 4-byte-per-pixel
/// plane on display version 9 (Linux v6.6, skl_watermark.c). `y_min_scanlines`
/// is 4 doubled by the gen9 memory-bandwidth workaround (skl_needs_memory_bw_wa),
/// so 8; plane_blocks_per_line = ceil(bytes_per_line * 8 / 512) / 8 (fixed16,
/// rounded up) with no +1 below display version 10; y_tile_minimum =
/// y_min_scanlines * plane_blocks_per_line; the selected result is
/// max(method2, y_tile_minimum); level >= 1 adds Display WA #1126 (blocks +=
/// ceil(y_tile_minimum), lines += y_min_scanlines) and is at least the level
/// below. Level 0 carries no line count (skl_wm_has_lines). A level fits when
/// blocks + 10 % <= `ddb`, the same bound the linear function uses (stricter
/// than Linux's blocks + 1), else it and every level above stay disabled.
pub fn skl_plane_wm_y(lat: &[u32; 8], clk: u64, htot: u32, width: u32, ddb: u32) -> [u32; 9] {
    skl_plane_wm_y_rc(lat, clk, htot, width, ddb, false)
}

/// `skl_plane_wm_y`; with `rc` (a render-compressed, Y_TILED_CCS surface) level 0
/// also adds y_tile_minimum blocks (Display WA #1125, Linux skl_compute_plane_wm
/// `level == 0 && rc_surface`).
pub fn skl_plane_wm_y_rc(lat: &[u32; 8], clk: u64, htot: u32, width: u32, ddb: u32, rc: bool) -> [u32; 9] {
    const CPP: u64 = 4;
    const BLK: u64 = 512;
    const YMIN: u64 = 8;
    let mut out = [0u32; 9];
    if clk == 0 || htot == 0 || ddb == 0 { return out; }
    let htot = htot as u64;
    let bytes_per_line = width as u64 * CPP;
    let interm = (bytes_per_line * YMIN + BLK - 1) / BLK;
    let pbl = ((interm << 16) + YMIN - 1) / YMIN; // fixed16, div_fixed16 rounds up
    let ytmin = YMIN * pbl;
    let up16 = |v: u64| (v + 0xFFFF) >> 16;
    let mut prev_blocks = 0u64;
    for level in 0..8 {
        let latency = lat[level] as u64;
        if latency == 0 { break; }
        let m2 = ((latency * clk + htot * 1000 - 1) / (htot * 1000)) * pbl;
        let sel = m2.max(ytmin);
        let mut blocks = up16(sel) + 1;
        if level >= 1 { blocks = blocks.max(up16(pbl)); }
        if level == 0 && rc { blocks += up16(ytmin); }
        let mut lines = (sel + pbl - 1) / pbl;
        if level >= 1 {
            blocks += up16(ytmin);
            lines += YMIN;
            blocks = blocks.max(prev_blocks);
        }
        let min_ddb = blocks + (blocks + 9) / 10;
        let reg_lines = if level == 0 { 0 } else { lines };
        if reg_lines > 31 || min_ddb > ddb as u64 || blocks > 0x3FF { break; }
        prev_blocks = blocks;
        out[level] = 1 << 31 | (reg_lines as u32) << 14 | blocks as u32;
    }
    out
}

/// Watermarks of a primary plane that may be scanned out linear, X-tiled or
/// Y-tiled by the same modeset (the modifier of a later flip is not known when
/// they are programmed): per level the largest of the linear, X-tiled and Y-tiled
/// blocks and lines, enabled only where all fit. Safe for every modifier;
/// linear and X-tiled pay with possibly fewer enabled levels, never an underrun.
pub fn skl_plane_wm_scanout(lat: &[u32; 8], clk: u64, htot: u32, width: u32, ddb: u32) -> [u32; 9] {
    // Render-compressed Y (CCS) is among the modifiers a later flip may use.
    let all = [skl_plane_wm(lat, clk, htot, width, ddb), skl_plane_wm_x(lat, clk, htot, width, ddb), skl_plane_wm_y_rc(lat, clk, htot, width, ddb, true)];
    // Level 0 of a tiled one does not fit (only a very wide pipe with a tiny DDB share):
    // keep the linear levels so the modeset still works.
    if all.iter().any(|w| w[0] >> 31 == 0) { return all[0]; }
    let mut out = [0u32; 9];
    for i in 0..8 {
        if all.iter().any(|w| w[i] >> 31 == 0) { break; }
        let max = |f: fn(u32) -> u32| all.iter().map(|w| f(w[i])).max().unwrap_or(0);
        out[i] = 1 << 31 | max(|v| v >> 14 & 0x1F) << 14 | max(|v| v & 0x3FF);
    }
    out
}

/// The cursor's own watermarks (skl_compute_wm for the cursor plane): a
/// `size`-wide ARGB8888 linear cursor against its `ddb` blocks, with every
/// level above the lowest the pipe's plane (`plane_levels` enabled levels)
/// has disabled, as Linux enables a level only if all planes fit it.
pub fn cursor_wm(lat: &[u32; 8], clk: u64, htot: u32, size: u32, ddb: u32, plane_levels: usize) -> [u32; 9] {
    let mut w = skl_plane_wm(lat, clk, htot, size, ddb);
    let n = (0..8).take_while(|&i| w[i] >> 31 != 0).count().min(plane_levels);
    for v in w[n..].iter_mut() { *v = 0; }
    w
}
