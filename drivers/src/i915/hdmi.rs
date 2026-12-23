//! HDMI mode helpers (lane lapmulti-hdmi, design §1.2): sink detection from
//! the EDID CEA block and the AVI infoframe (CEA-861, v2, length 13).

use alloc::vec::Vec;

/// Does the EDID (base block + extensions) carry a CEA-861 extension with an
/// HDMI vendor-specific data block (OUI 00-0C-03)? Otherwise: DVI.
pub fn edid_hdmi_sink(edid: &[u8]) -> bool {
    for blk in edid.chunks_exact(128).skip(1) {
        if blk[0] != 0x02 { continue; }
        let end = (blk[2] as usize).clamp(4, 127);
        let mut i = 4;
        while i < end {
            let (tag, len) = (blk[i] >> 5, (blk[i] & 0x1F) as usize);
            if i + 1 + len > 128 { break; }
            if tag == 3 && len >= 3 && blk[i + 1] == 0x03 && blk[i + 2] == 0x0C && blk[i + 3] == 0x00 { return true; }
            i += 1 + len;
        }
    }
    false
}

/// Highest TMDS clock (kHz) the sink's vendor blocks state: Max_TMDS_Clock of the HDMI VSDB (byte 7,
/// in 5 MHz) or, larger, Max_TMDS_Character_Rate of the HDMI Forum VSDB (OUI C4-5D-D8, byte 5).
/// 0: not stated (Linux `drm_parse_hdmi_vsdb_video` / `drm_parse_hdmi_forum_scds`).
pub fn edid_max_tmds_khz(edid: &[u8]) -> u32 {
    let mut best = 0u32;
    for blk in edid.chunks_exact(128).skip(1) {
        if blk[0] != 0x02 { continue; }
        let end = (blk[2] as usize).clamp(4, 127);
        let mut i = 4;
        while i < end {
            let (tag, len) = (blk[i] >> 5, (blk[i] & 0x1F) as usize);
            if i + 1 + len > 128 { break; }
            let d = &blk[i + 1..i + 1 + len];
            if tag == 3 && len >= 7 && d[..3] == [0x03, 0x0C, 0x00] { best = best.max(d[6] as u32 * 5000); }
            if tag == 3 && len >= 5 && d[..3] == [0xD8, 0x5D, 0xC4] { best = best.max(d[4] as u32 * 5000); }
            i += 1 + len;
        }
    }
    best
}

/// Pixel clock limit of a single-link DVI cable and of a passive (type 1) DP++ adaptor.
pub const TMDS_165: u32 = 165_000;

/// Highest TMDS clock (kHz) of the DP++ adaptor on a dual-mode port, 0 = no adaptor in the way.
/// `regs`: the first 32 bytes at DDC address 0x40, None when nothing answered. As Linux
/// `intel_hdmi_dp_dual_mode_detect`: a type 1 DVI adaptor need not answer, so silence on a port the
/// VBT calls dual-mode counts as one; on a native HDMI port whatever answers there is part of the sink or
/// the cable and sets no limit.
pub fn dual_mode_max_khz(regs: Option<&[u8; 32]>, vbt_dual: bool) -> u32 {
    if !vbt_dual { return 0; }
    let Some(r) = regs else { return TMDS_165 };
    // Type 2: ADAPTOR_ID (0x10) is 0xA0 (type) | 0 (revision), the limit in 2.5 MHz at 0x1D.
    if r[0x10] == 0xA0 && r[0x1D] != 0 && r[0x1D] != 0xFF { return r[0x1D] as u32 * 2500; }
    TMDS_165
}

/// The pixel clock limit (kHz, 0 = the platform's) of an HDMI-A connector: VBT, adaptor, sink. A
/// sink without an HDMI vendor block is DVI (Linux `hdmi_port_clock_limit`).
pub fn port_limit_khz(vbt: u32, adaptor: u32, edid: &[u8]) -> u32 {
    let sink = if edid_hdmi_sink(edid) { edid_max_tmds_khz(edid) } else { TMDS_165 };
    [vbt, adaptor, sink].into_iter().filter(|&v| v != 0).min().unwrap_or(0)
}

/// VBT device type of a DP++ port (Linux `DEVICE_TYPE_DP_DUAL_MODE`, compared over its class bits).
pub fn vbt_dual_mode(device_type: u16) -> bool { device_type & 0x163F == 0x60D6 & 0x163F }

/// Quantization-select (VCDB QS) of the CEA block: true = selectable range
/// and full is the sink's choice. v1 always outputs full-range pixels.
pub fn edid_vcdb_qs(edid: &[u8]) -> bool {
    for blk in edid.chunks_exact(128).skip(1) {
        if blk[0] != 0x02 { continue; }
        let end = (blk[2] as usize).clamp(4, 127);
        let mut i = 4;
        while i < end {
            let (tag, len) = (blk[i] >> 5, (blk[i] & 0x1F) as usize);
            if i + 1 + len > 128 { break; }
            if tag == 7 && len >= 2 && blk[i + 1] == 0 { return blk[i + 2] & 0x40 != 0; }
            i += 1 + len;
        }
    }
    false
}

/// CEA-861 VIC for a mode, 0 when it is not one of the common ones.
pub fn cea_vic(hd: u32, vd: u32, clock_khz: u32, ht: u32, vt: u32) -> u8 {
    match (hd, vd, ht, vt, clock_khz) {
        (1920, 1080, 2200, 1125, 148_500) => 16,
        (1920, 1080, 2640, 1125, 148_500) => 31,
        (1280, 720, 1650, 750, 74_250) => 4,
        (1280, 720, 1980, 750, 74_250) => 19,
        (720, 480, 858, 525, 27_000) => 2,
        (720, 576, 864, 625, 27_000) => 17,
        (3840, 2160, 4400, 2250, 297_000) => 95,
        (3840, 2160, 4400, 2250, 296_703) => 95,
        _ => 0,
    }
}

/// The 17-byte AVI infoframe: type 0x82, version 2, length 13, checksum,
/// then PB1..PB13. RGB, active format valid, VIC `vic`, 16:9 or 4:3 picture
/// aspect, same-as-picture active aspect, full-range RGB quantization.
pub fn avi_infoframe(vic: u8, wide: bool, full_range: bool) -> [u8; 17] {
    let mut f = [0u8; 17];
    f[0] = 0x82; f[1] = 2; f[2] = 13;
    f[4] = 1 << 4;                                   // PB1: Y=RGB, A0 active format valid
    f[5] = (if wide { 2 } else { 1 }) << 4 | 0x8;    // PB2: M, R=8 (same as picture)
    f[6] = if full_range { 2 << 2 } else { 0 };      // PB3: Q
    f[7] = vic;                                      // PB4
    let sum = f.iter().fold(0u8, |a, &b| a.wrapping_add(b));
    f[3] = 0u8.wrapping_sub(sum);
    f
}

/// Little-endian dwords of the frame, zero-filled to the 32-byte DIP data
/// buffer (Linux hsw_write_infoframe).
pub fn pack_dwords(f: &[u8; 17]) -> [u32; 8] {
    let mut d = [0u32; 8];
    for (i, b) in f.iter().enumerate() { d[i / 4] |= (*b as u32) << (8 * (i % 4)); }
    d
}

#[allow(dead_code)]
fn _v(_: Vec<u8>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avi_checksum_and_layout() {
        let f = avi_infoframe(16, true, true);
        assert_eq!(f.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
        assert_eq!(&f[..3], &[0x82, 2, 13]);
        assert_eq!(f[7], 16);
        let d = pack_dwords(&f);
        assert_eq!(d[0] & 0xFF, 0x82);
        assert_eq!(d[5..], [0, 0, 0]);
    }

    #[test]
    fn vics() {
        assert_eq!(cea_vic(1920, 1080, 148_500, 2200, 1125), 16);
        assert_eq!(cea_vic(1280, 720, 74_250, 1650, 750), 4);
        assert_eq!(cea_vic(1024, 768, 65_000, 1344, 806), 0);
    }

    fn edid_with(vsdb: bool) -> Vec<u8> {
        let mut e = alloc::vec![0u8; 256];
        e[126] = 1;
        e[128] = 0x02; e[129] = 3;
        let mut i = 4;
        if vsdb { e[128 + i] = 3 << 5 | 5; e[128 + i + 1] = 3; e[128 + i + 2] = 0x0C; e[128 + i + 3] = 0; e[128 + i + 4] = 0x10; e[128 + i + 5] = 0x00; i += 6; }
        e[128 + i] = 7 << 5 | 2; e[128 + i + 1] = 0; e[128 + i + 2] = 0x40; i += 3;
        e[130] = i as u8;
        e
    }

    #[test]
    fn sink_detection() {
        assert!(edid_hdmi_sink(&edid_with(true)));
        assert!(!edid_hdmi_sink(&edid_with(false)));
        assert!(!edid_hdmi_sink(&[0u8; 128]));
        assert!(edid_vcdb_qs(&edid_with(true)));
    }

    /// An EDID whose CEA block holds the vendor block `v`.
    fn edid_vendor(v: &[u8]) -> Vec<u8> {
        let mut e = alloc::vec![0u8; 256];
        e[126] = 1;
        e[128] = 0x02; e[129] = 3;
        e[132] = 3 << 5 | v.len() as u8;
        e[133..133 + v.len()].copy_from_slice(v);
        e[130] = 5 + v.len() as u8;
        e
    }

    #[test]
    fn tmds_limits() {
        let hdmi14 = edid_vendor(&[3, 0x0C, 0, 0x10, 0, 0, 60]);
        assert_eq!(edid_max_tmds_khz(&hdmi14), 300_000);
        assert_eq!(edid_max_tmds_khz(&edid_vendor(&[0xD8, 0x5D, 0xC4, 1, 120])), 600_000);
        assert_eq!(edid_max_tmds_khz(&edid_with(true)), 0);
        // A sink that states nothing leaves the platform's limit, a DVI sink is single link.
        assert_eq!(port_limit_khz(0, 0, &edid_with(true)), 0);
        assert_eq!(port_limit_khz(0, 0, &edid_with(false)), TMDS_165);
        assert_eq!(port_limit_khz(297_000, 0, &hdmi14), 297_000);
        assert_eq!(port_limit_khz(297_000, TMDS_165, &hdmi14), TMDS_165);
    }

    #[test]
    fn dual_mode_adaptors() {
        assert_eq!(dual_mode_max_khz(None, false), 0);
        assert_eq!(dual_mode_max_khz(None, true), TMDS_165);
        let mut r = [0u8; 32];
        r[..16].copy_from_slice(b"DP-HDMI ADAPTOR\x04");
        assert_eq!(dual_mode_max_khz(Some(&r), true), TMDS_165);
        r[0x10] = 0xA0;
        assert_eq!(dual_mode_max_khz(Some(&r), true), TMDS_165);
        r[0x1D] = 120;
        assert_eq!(dual_mode_max_khz(Some(&r), true), 300_000);
        r[0x1D] = 0xFF;
        assert_eq!(dual_mode_max_khz(Some(&r), true), TMDS_165);
        // A native HDMI port: 4K30 (297 MHz) stays available whatever answers at the adaptor's address.
        assert_eq!(dual_mode_max_khz(Some(&r), false), 0);
        r[0x1D] = 120;
        assert_eq!(dual_mode_max_khz(Some(&r), false), 0);
        assert!(vbt_dual_mode(0x60D6) && !vbt_dual_mode(0x60D2) && !vbt_dual_mode(0x68C6));
    }
}
