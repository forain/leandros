//! EDID block reading policy and mode parsing (Linux drm_edid.c semantics):
//! drm_do_get_edid (base block, then up to 3 extension blocks, each checksum
//! validated and retried), the base block and CEA-861 detailed timings,
//! CEA short video descriptors (add_cea_modes), HDMI VSDB 4K VICs
//! (do_hdmi_vsdb_modes) and the YCbCr 4:2:0-only exclusion (VICs listed in a
//! YCbCr 4:2:0 video data block are not offered: no 4:2:0 output here).
//! Pure data code: no MMIO, host-tested in drivers/i915-tests.

use alloc::vec::Vec;

/// One timing: `h`/`v` = [active, sync start, sync end, total]; `flags` = DRM
/// PHSYNC 1, NHSYNC 2, PVSYNC 4, NVSYNC 8.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Mode {
    pub clock_khz: u32,
    pub h: [u16; 4],
    pub v: [u16; 4],
    pub flags: u32,
    /// Base-block DTD 0 (EDID 1.3: preferred timing).
    pub preferred: bool,
}

impl Mode {
    pub fn vrefresh(&self) -> u32 {
        let tot = self.h[3] as u64 * self.v[3] as u64;
        if tot == 0 { 0 } else { ((self.clock_khz as u64 * 1000 + tot / 2) / tot) as u32 }
    }
    fn area(&self) -> u32 { self.h[0] as u32 * self.v[0] as u32 }
}

const HDR: [u8; 8] = [0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0];

pub fn checksum_ok(b: &[u8]) -> bool { b.len() >= 128 && b[..128].iter().fold(0u8, |a, x| a.wrapping_add(*x)) == 0 }

/// Total EDID blocks (base + extensions) the base block announces, at most 4.
pub fn block_count(b0: &[u8]) -> usize { 1 + (b0[126] as usize).min(3) }

/// drm_do_get_edid: `rd(block, buf)` reads one 128-byte block (E-DDC: segment
/// pointer 0x30 for blocks >= 2, offset 0x80 for odd blocks). The base block
/// must have the header and a valid checksum (4 tries); an extension is tried
/// 4 times and, when it never validates, the EDID is cut there (Linux drops the
/// bad extension and keeps the rest). Returns 128..=512 bytes.
pub fn read_all(mut rd: impl FnMut(usize, &mut [u8; 128]) -> Result<(), &'static str>) -> Result<Vec<u8>, &'static str> {
    let mut b0 = [0u8; 128];
    let mut ok = false;
    let mut last = "bad EDID";
    for _ in 0..4 {
        match rd(0, &mut b0) {
            Ok(()) if b0[..8] == HDR && checksum_ok(&b0) => { ok = true; break; }
            Ok(()) => last = "bad EDID",
            Err(e) => last = e,
        }
    }
    if !ok { return Err(last); }
    let mut out = Vec::from(&b0[..]);
    for blk in 1..block_count(&b0) {
        let mut b = [0u8; 128];
        let mut good = false;
        for _ in 0..4 {
            if rd(blk, &mut b).is_ok() && checksum_ok(&b) { good = true; break; }
        }
        if !good { break; }
        out.extend_from_slice(&b);
    }
    // Keep byte 126 honest about what we hold (sysfs/clients parse by it).
    let n = (out.len() / 128 - 1) as u8;
    if out[126] != n {
        out[126] = n;
        let sum = out[..127].iter().fold(0u8, |a, x| a.wrapping_add(*x));
        out[127] = 0u8.wrapping_sub(sum);
    }
    Ok(out)
}

/// An 18-byte detailed timing descriptor; interlaced and non-timing descriptors give None.
pub fn dtd(d: &[u8]) -> Option<Mode> {
    let clk = u16::from_le_bytes([d[0], d[1]]) as u32 * 10;
    if clk == 0 { return None; }
    let ha = d[2] as u32 | (d[4] as u32 >> 4) << 8;
    let hb = d[3] as u32 | (d[4] as u32 & 0xf) << 8;
    let va = d[5] as u32 | (d[7] as u32 >> 4) << 8;
    let vb = d[6] as u32 | (d[7] as u32 & 0xf) << 8;
    let hso = d[8] as u32 | ((d[11] as u32 >> 6) & 3) << 8;
    let hsw = d[9] as u32 | ((d[11] as u32 >> 4) & 3) << 8;
    let vso = (d[10] as u32 >> 4) | ((d[11] as u32 >> 2) & 3) << 4;
    let vsw = (d[10] as u32 & 0xf) | (d[11] as u32 & 3) << 4;
    if ha == 0 || va == 0 || d[17] & 0x80 != 0 { return None; }
    let f = d[17];
    let mut flags = 0;
    if f & 0x18 == 0x18 {
        flags |= if f & 2 != 0 { 1 } else { 2 };
        flags |= if f & 4 != 0 { 4 } else { 8 };
    }
    Some(Mode {
        clock_khz: clk,
        h: [ha as u16, (ha + hso) as u16, (ha + hso + hsw) as u16, (ha + hb) as u16],
        v: [va as u16, (va + vso) as u16, (va + vso + vsw) as u16, (va + vb) as u16],
        flags, preferred: false,
    })
}

/// (vic, clock kHz, [hact, hfp, hsync, htotal], [vact, vfp, vsync, vtotal], flags): progressive CTA-861 VICs.
const NN: u32 = 2 | 8; // -hsync -vsync
const PP: u32 = 1 | 4; // +hsync +vsync
type V = (u8, u32, [u16; 4], [u16; 4], u32);
const CEA: &[V] = &[
    (1, 25175, [640, 16, 96, 800], [480, 10, 2, 525], NN),
    (2, 27000, [720, 16, 62, 858], [480, 9, 6, 525], NN),
    (3, 27000, [720, 16, 62, 858], [480, 9, 6, 525], NN),
    (4, 74250, [1280, 110, 40, 1650], [720, 5, 5, 750], PP),
    (16, 148500, [1920, 88, 44, 2200], [1080, 4, 5, 1125], PP),
    (17, 27000, [720, 12, 64, 864], [576, 5, 5, 625], NN),
    (18, 27000, [720, 12, 64, 864], [576, 5, 5, 625], NN),
    (19, 74250, [1280, 440, 40, 1980], [720, 5, 5, 750], PP),
    (31, 148500, [1920, 528, 44, 2640], [1080, 4, 5, 1125], PP),
    (32, 74250, [1920, 638, 44, 2750], [1080, 4, 5, 1125], PP),
    (33, 74250, [1920, 528, 44, 2640], [1080, 4, 5, 1125], PP),
    (34, 74250, [1920, 88, 44, 2200], [1080, 4, 5, 1125], PP),
    (35, 108000, [2880, 64, 248, 3432], [480, 9, 6, 525], NN),
    (36, 108000, [2880, 64, 248, 3432], [480, 9, 6, 525], NN),
    (37, 108000, [2880, 48, 256, 3456], [576, 5, 5, 625], NN),
    (38, 108000, [2880, 48, 256, 3456], [576, 5, 5, 625], NN),
    (41, 148500, [1280, 440, 40, 1980], [720, 5, 5, 750], PP),
    (42, 54000, [720, 12, 64, 864], [576, 5, 5, 625], NN),
    (43, 54000, [720, 12, 64, 864], [576, 5, 5, 625], NN),
    (47, 148500, [1280, 110, 40, 1650], [720, 5, 5, 750], PP),
    (48, 54000, [720, 16, 62, 858], [480, 9, 6, 525], NN),
    (49, 54000, [720, 16, 62, 858], [480, 9, 6, 525], NN),
    (52, 108000, [720, 12, 64, 864], [576, 5, 5, 625], NN),
    (53, 108000, [720, 12, 64, 864], [576, 5, 5, 625], NN),
    (56, 108000, [720, 16, 62, 858], [480, 9, 6, 525], NN),
    (57, 108000, [720, 16, 62, 858], [480, 9, 6, 525], NN),
    (60, 59400, [1280, 1760, 40, 3300], [720, 5, 5, 750], PP),
    (61, 74250, [1280, 2420, 40, 3960], [720, 5, 5, 750], PP),
    (62, 74250, [1280, 1760, 40, 3300], [720, 5, 5, 750], PP),
    (63, 297000, [1920, 88, 44, 2200], [1080, 4, 5, 1125], PP),
    (64, 297000, [1920, 528, 44, 2640], [1080, 4, 5, 1125], PP),
    (93, 297000, [3840, 1276, 88, 5500], [2160, 8, 10, 2250], PP),
    (94, 297000, [3840, 1056, 88, 5280], [2160, 8, 10, 2250], PP),
    (95, 297000, [3840, 176, 88, 4400], [2160, 8, 10, 2250], PP),
    (96, 594000, [3840, 1056, 88, 5280], [2160, 8, 10, 2250], PP),
    (97, 594000, [3840, 176, 88, 4400], [2160, 8, 10, 2250], PP),
    (98, 297000, [4096, 1020, 88, 5500], [2160, 8, 10, 2250], PP),
    (99, 297000, [4096, 968, 88, 5280], [2160, 8, 10, 2250], PP),
    (100, 297000, [4096, 88, 88, 4400], [2160, 8, 10, 2250], PP),
    (101, 594000, [4096, 968, 88, 5280], [2160, 8, 10, 2250], PP),
    (102, 594000, [4096, 88, 88, 4400], [2160, 8, 10, 2250], PP),
];

fn vic_mode(vic: u8) -> Option<Mode> {
    let &(_, clock_khz, h, v, flags) = CEA.iter().find(|e| e.0 == vic)?;
    Some(Mode {
        clock_khz,
        h: [h[0], h[0] + h[1], h[0] + h[1] + h[2], h[3]],
        v: [v[0], v[0] + v[1], v[0] + v[1] + v[2], v[3]],
        flags, preferred: false,
    })
}

/// HDMI VSDB extended resolution VIC (HDMI 1.4b table 8-14).
fn hdmi_vic_mode(vic: u8) -> Option<Mode> {
    match vic { 1 => vic_mode(95), 2 => vic_mode(94), 3 => vic_mode(93), 4 => vic_mode(98), _ => None }
}

/// The VIC an SVD byte names: 7-bit for 1..=64 (bit 7 = native), 8-bit otherwise.
fn svd_vic(b: u8) -> u8 { if (1..=64).contains(&(b & 0x7f)) { b & 0x7f } else { b } }

fn cea_blocks(edid: &[u8]) -> impl Iterator<Item = &[u8]> {
    edid.chunks_exact(128).skip(1).filter(|b| b[0] == 0x02 && b[1] >= 1)
}

/// The built-in panel's preferred timing (base DTD 0) when the block is valid
/// and its active size equals the native `w`x`h` the pipe runs; `None` keeps
/// the transcoder-derived mode.
pub fn panel_preferred(edid: &[u8], w: u32, h: u32) -> Option<Mode> {
    if edid.len() < 128 || edid[..8] != [0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0] || !checksum_ok(edid) { return None; }
    let m = dtd(&edid[54..72])?;
    if m.h[0] as u32 == w && m.v[0] as u32 == h { Some(m) } else { None }
}

/// All timings of the EDID: base DTDs (the first is flagged preferred), then
/// CEA extension DTDs, SVD VICs (minus 4:2:0-only ones) and HDMI VSDB 4K VICs.
pub fn modes(edid: &[u8]) -> Vec<Mode> {
    let mut out = Vec::new();
    if edid.len() < 128 { return out; }
    for k in 0..4 {
        let d = &edid[54 + 18 * k..72 + 18 * k];
        if let Some(mut m) = dtd(d) { m.preferred = k == 0; out.push(m); }
    }
    for blk in cea_blocks(edid) {
        let end = (blk[2] as usize).clamp(4, 127);
        let mut only420: Vec<u8> = Vec::new();
        let mut i = 4;
        while i < end {
            let (tag, len) = (blk[i] >> 5, (blk[i] & 0x1f) as usize);
            if i + 1 + len > 128 { break; }
            // Extended tag 14: YCbCr 4:2:0 video data block (4:2:0-only VICs).
            if tag == 7 && len >= 1 && blk[i + 1] == 14 { only420.extend(blk[i + 2..i + 1 + len].iter().map(|&b| svd_vic(b))); }
            i += 1 + len;
        }
        i = 4;
        while i < end {
            let (tag, len) = (blk[i] >> 5, (blk[i] & 0x1f) as usize);
            if i + 1 + len > 128 { break; }
            let db = &blk[i + 1..i + 1 + len];
            if tag == 2 {
                for &b in db {
                    let vic = svd_vic(b);
                    if only420.contains(&vic) { continue; }
                    if let Some(m) = vic_mode(vic) { out.push(m); }
                }
            } else if tag == 3 && len >= 8 && db[..3] == [0x03, 0x0c, 0x00] && db[7] & 0x20 != 0 {
                // Payload: OUI(3) PA(2) flags max-TMDS, then [7] latency/video-present flags.
                let mut k = 8;
                if db[7] & 0x80 != 0 { k += 2; }
                if db[7] & 0x40 != 0 { k += 2; }
                if len > k + 1 {
                    let nvic = (db[k + 1] >> 5) as usize;
                    for j in 0..nvic {
                        if let Some(&v) = db.get(k + 2 + j) { if let Some(m) = hdmi_vic_mode(v) { out.push(m); } }
                    }
                }
            }
            i += 1 + len;
        }
        // Detailed timings after the data blocks.
        let mut d = end;
        while d + 18 <= 127 {
            if blk[d] == 0 && blk[d + 1] == 0 { break; }
            if let Some(m) = dtd(&blk[d..d + 18]) { out.push(m); }
            d += 18;
        }
    }
    out
}

/// Filter with `ok`, drop duplicates, order like drm_mode_sort: a valid
/// preferred DTD first, then by area and refresh, largest first. When the
/// preferred timing is rejected (over the link limit) the first mode of the
/// sorted list (highest resolution at its highest refresh) takes its place.
/// Returns (modes, number rejected).
pub fn select(all: Vec<Mode>, ok: impl Fn(&Mode) -> bool) -> (Vec<Mode>, usize) {
    let mut v: Vec<Mode> = Vec::new();
    let mut dropped = 0;
    for m in all {
        if v.iter().any(|x| x.h == m.h && x.v == m.v && x.clock_khz == m.clock_khz) { continue; }
        if !ok(&m) { dropped += 1; continue; }
        v.push(m);
    }
    v.sort_by(|a, b| b.preferred.cmp(&a.preferred).then(b.area().cmp(&a.area())).then(b.vrefresh().cmp(&a.vrefresh())));
    if let Some(f) = v.first_mut() { f.preferred = true; }
    (v, dropped)
}
