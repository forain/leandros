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
}
