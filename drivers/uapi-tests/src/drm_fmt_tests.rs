//! Host tests for `drm_fmt`: ADDFB2 validation (Linux framebuffer_check) and
//! the per-plane IN_FORMATS blob encoder.
use super::drm_fmt::*;

fn nv12(w: u32, h: u32) -> Fb2 {
    Fb2 { width: w, height: h, pixel_format: NV12, flags: FB_MODIFIERS,
          handles: [1, 1, 0, 0], pitches: [w, w, 0, 0], offsets: [0, w * h, 0, 0], modifier: [0; 4] }
}

#[test]
fn fourcc_values() {
    assert_eq!(XR24, 0x3432_5258);
    assert_eq!(AR24, 0x3432_5241);
    assert_eq!(NV12, 0x3231_564E);
    assert_eq!(P030, 0x3033_3050);
}

#[test]
fn nv12_two_plane_accepted() {
    assert!(framebuffer_check(&nv12(1920, 1080), 16384, 16384).is_ok());
    // Without the modifiers flag the unused-plane fields are not inspected.
    let mut r = nv12(64, 64);
    r.flags = 0;
    r.handles[2] = 9;
    assert!(framebuffer_check(&r, 16384, 16384).is_ok());
}

#[test]
fn nv12_rejections() {
    let ok = nv12(64, 64);
    let bad = |f: &dyn Fn(&mut Fb2)| { let mut r = ok; f(&mut r); framebuffer_check(&r, 16384, 16384) };
    assert_eq!(bad(&|r| r.handles[1] = 0), Err(FbErr::Inval));            // plane 1 needs a handle
    assert_eq!(bad(&|r| r.pitches[1] = 32), Err(FbErr::Inval));           // pitch below min_pitch
    assert_eq!(bad(&|r| r.width = 63), Err(FbErr::Inval));                // odd width, hsub 2
    assert_eq!(bad(&|r| r.height = 63), Err(FbErr::Inval));
    assert_eq!(bad(&|r| r.width = 0), Err(FbErr::Inval));
    assert_eq!(bad(&|r| r.handles[2] = 5), Err(FbErr::Inval));            // third plane on a 2-plane format
    assert_eq!(bad(&|r| r.pitches[3] = 5), Err(FbErr::Inval));
    assert_eq!(bad(&|r| r.offsets[2] = 5), Err(FbErr::Inval));
    assert_eq!(bad(&|r| r.modifier[1] = MOD_SAND128), Err(FbErr::Inval)); // modifiers must match plane 0
    assert_eq!(bad(&|r| r.modifier[2] = 1), Err(FbErr::Inval));
    assert_eq!(bad(&|r| r.flags = FB_INTERLACED | FB_MODIFIERS), Err(FbErr::Inval));
    assert_eq!(bad(&|r| r.flags = 4), Err(FbErr::Inval));                 // unknown flag
    assert_eq!(bad(&|r| r.pixel_format = fourcc(b'Z', b'Z', b'Z', b'Z')), Err(FbErr::Inval));
    assert_eq!(bad(&|r| { r.flags = 0; r.modifier[0] = MOD_SAND128; }), Err(FbErr::Inval)); // modifier without the flag
    assert_eq!(bad(&|r| r.offsets[1] = u32::MAX), Err(FbErr::Range));
}

#[test]
fn size_limits() {
    assert_eq!(framebuffer_check(&nv12(2048, 64), 1024, 1024), Err(FbErr::Inval));
}

#[test]
fn p030_min_pitch() {
    let i = format_info(P030).unwrap();
    assert_eq!(i.num_planes, 2);
    // 1920 px = 640 words of 3 samples = 2560 bytes, luma and chroma alike.
    assert_eq!(i.min_pitch(0, 1920), 2560);
    assert_eq!(i.min_pitch(1, 1920), 2560);
    assert_eq!(format_info(NV12).unwrap().min_pitch(1, 1920), 1920);
    let mut r = nv12(1920, 1080);
    r.pixel_format = P030;
    r.pitches = [2560, 2560, 0, 0];
    assert!(framebuffer_check(&r, 16384, 16384).is_ok());
    r.pitches[0] = 2559;
    assert_eq!(framebuffer_check(&r, 16384, 16384), Err(FbErr::Inval));
}

#[test]
fn sand128_pitch_is_column_height() {
    assert!(is_broadcom_sand(MOD_SAND128));
    assert!(is_broadcom_sand(mod_sand128(1632)));
    // The numbers of Linux drm_fourcc.h: DRM_FORMAT_MOD_BROADCOM_SAND128 and _COL_HEIGHT(1632).
    assert_eq!(MOD_SAND128, 0x0700_0000_0000_0004);
    assert_eq!(mod_sand128(1632), 0x0700_0000_0006_6004);
    assert_eq!(sand_param(mod_sand128(1632)), 1632);
    assert_eq!(broadcom_base(mod_sand128(1632)), MOD_SAND128);
    // SAND32/64/256, and the neighbours that are not SAND (VC4_T_TILED = 1, UIF = 6).
    assert_eq!([2u64, 3, 5].map(|c| sand_col_width((7 << 56) | c)), [Some(32), Some(64), Some(256)]);
    assert!(!is_broadcom_sand((7 << 56) | 1) && !is_broadcom_sand((7 << 56) | 6));
    assert!(!is_broadcom_sand(MOD_LINEAR));
    assert!(!is_broadcom_sand(MOD_INVALID));
    let mut r = nv12(1920, 1080);
    r.modifier = [mod_sand128(1632); 4];
    r.modifier[2] = mod_sand128(1632);
    r.modifier[3] = mod_sand128(1632);
    // unused planes may not carry a modifier: only plane 0/1 do
    r.modifier[2] = 0; r.modifier[3] = 0;
    r.pitches = [1632, 1632, 0, 0];
    assert!(framebuffer_check(&r, 16384, 16384).is_ok());
    r.pitches[0] = 0;
    assert_eq!(framebuffer_check(&r, 16384, 16384), Err(FbErr::Inval));
}

#[test]
fn bo_min_size() {
    let i = format_info(NV12).unwrap();
    assert_eq!(i.plane_min_size(0, 64, 64, 64, 0), 64 * 64);
    assert_eq!(i.plane_min_size(1, 64, 64, 64, 4096), 4096 + 31 * 64 + 64);
}

#[test]
fn three_plane_formats_check() {
    let r = Fb2 { width: 64, height: 64, pixel_format: YU12, flags: FB_MODIFIERS,
                  handles: [1, 1, 1, 0], pitches: [64, 32, 32, 0], offsets: [0, 4096, 5120, 0], modifier: [0; 4] };
    assert_eq!(framebuffer_check(&r, 16384, 16384).unwrap().num_planes, 3);
}

// The i915 plane: XR24/AR24, both valid for every modifier. These bytes are
// what the pre-refactor in_formats_blob() wrote (hand-derived from its layout).
#[test]
fn i915_blob_bytes_unchanged() {
    let b = encode_in_formats(&[XR24, AR24], &[(0, 3), (0x0100_0000_0000_0001, 3)]);
    let mut want: Vec<u8> = Vec::new();
    for v in [1u32, 0, 2, 24, 2, 32] { want.extend_from_slice(&v.to_le_bytes()); }
    want.extend_from_slice(&XR24.to_le_bytes());
    want.extend_from_slice(&AR24.to_le_bytes());
    for (m, ) in [(0u64,), (0x0100_0000_0000_0001u64,)] {
        want.extend_from_slice(&3u64.to_le_bytes());
        want.extend_from_slice(&[0u8; 8]);
        want.extend_from_slice(&m.to_le_bytes());
    }
    assert_eq!(b, want);
    assert_eq!(b.len(), 32 + 48);
}

#[test]
fn pi_table_roundtrip() {
    // NV12 x {LINEAR, SAND128}, P030 x {SAND128}, RGB x {LINEAR}.
    const F: [u32; 4] = [XR24, AR24, NV12, P030];
    const M: [(u64, u64); 2] = [(MOD_LINEAR, 0b0111), (MOD_SAND128, 0b1100)];
    let t = PlaneFmts { formats: &F, mods: &M };
    let got = decode_in_formats(&encode_in_formats(t.formats, t.mods)).unwrap();
    assert_eq!(got, vec![(XR24, 0), (AR24, 0), (NV12, 0), (NV12, MOD_SAND128), (P030, MOD_SAND128)]);
    assert!(t.supports(NV12, MOD_SAND128));
    assert!(t.supports(NV12, MOD_LINEAR));
    assert!(!t.supports(P030, MOD_LINEAR));
    assert!(!t.supports(XR24, MOD_SAND128));
    assert!(!t.supports(RG16, MOD_LINEAR));
}

#[test]
fn per_plane_tables_differ() {
    const A: [u32; 2] = [XR24, AR24];
    const B: [u32; 1] = [AR24];
    let a = encode_in_formats(&A, &[(0, 3)]);
    let b = encode_in_formats(&B, &[(0, 1)]);
    assert_ne!(a, b);
    assert_eq!(decode_in_formats(&b).unwrap(), vec![(AR24, 0)]);
}

// ---- BO size check (Linux drm_gem_fb_size_check) ----

fn p030(w: u32, h: u32, pitch: u32) -> Fb2 {
    Fb2 { width: w, height: h, pixel_format: P030, flags: FB_MODIFIERS,
          handles: [1, 2, 0, 0], pitches: [pitch, pitch, 0, 0], offsets: [0, 0, 0, 0], modifier: [0; 4] }
}

#[test]
fn size_nv12_exact_and_off_by_one() {
    let r = nv12(64, 64);
    let info = format_info(NV12).unwrap();
    // plane 0: 64 rows x 64; plane 1: offset 4096 + 31 rows x 64 + 64 bytes
    assert_eq!(plane_min_bo_size(info, &r, 0), 4096);
    assert_eq!(plane_min_bo_size(info, &r, 1), 4096 + 31 * 64 + 64);
    assert_eq!(fb_size_check(info, &r, &[4096, 6144, 0, 0]), Ok(()));
    assert_eq!(fb_size_check(info, &r, &[4095, 6144, 0, 0]), Err(FbErr::Inval));
    assert_eq!(fb_size_check(info, &r, &[4096, 6143, 0, 0]), Err(FbErr::Inval));
}

#[test]
fn size_nv12_pitch_larger_than_row() {
    // The last row only needs the row's bytes, not a full pitch.
    let mut r = nv12(30, 20);
    r.pitches = [64, 64, 0, 0];
    r.offsets = [0, 64 * 20, 0, 0];
    let info = format_info(NV12).unwrap();
    assert_eq!(plane_min_bo_size(info, &r, 0), 19 * 64 + 30);
    assert_eq!(plane_min_bo_size(info, &r, 1), 64 * 20 + 9 * 64 + 30);
}

#[test]
fn size_odd_sizes() {
    // 2x2 NV12: 2 rows of 2, then one row of one 2-byte chroma pair.
    let mut r = nv12(2, 2);
    r.pitches = [2, 2, 0, 0];
    r.offsets = [0, 4, 0, 0];
    let info = format_info(NV12).unwrap();
    assert_eq!(plane_min_bo_size(info, &r, 0), 4);
    assert_eq!(plane_min_bo_size(info, &r, 1), 4 + 2);
    assert_eq!(fb_size_check(info, &r, &[4, 6, 0, 0]), Ok(()));
    assert_eq!(fb_size_check(info, &r, &[4, 5, 0, 0]), Err(FbErr::Inval));
}

#[test]
fn size_p030() {
    // 96 px wide: 32 words of 4 bytes = 128 bytes on plane 0.
    let r = p030(96, 8, 128);
    let info = format_info(P030).unwrap();
    assert_eq!(info.min_pitch(0, 96), 128);
    assert_eq!(plane_min_bo_size(info, &r, 0), 7 * 128 + 128);
    assert_eq!(plane_min_bo_size(info, &r, 1), 3 * 128 + info.min_pitch(1, 96));
    let need0 = plane_min_bo_size(info, &r, 0);
    let need1 = plane_min_bo_size(info, &r, 1);
    assert_eq!(fb_size_check(info, &r, &[need0, need1, 0, 0]), Ok(()));
    assert_eq!(fb_size_check(info, &r, &[need0 - 1, need1, 0, 0]), Err(FbErr::Inval));
    assert_eq!(fb_size_check(info, &r, &[need0, need1 - 1, 0, 0]), Err(FbErr::Inval));
}

#[test]
fn size_sand128_column_height() {
    // 256 px wide NV12 = 2 columns of 128 bytes; column height 64 lines (vc4: the same
    // `param` is the column stride of EVERY plane, chroma included).
    let m = mod_sand128(64);
    let mut r = nv12(256, 64);
    r.modifier = [m; 4];
    r.pitches = [64, 64, 0, 0];
    r.offsets = [0, 0, 0, 0];
    let info = format_info(NV12).unwrap();
    assert_eq!(sand_col_width(m), Some(128));
    // plane 0: (2-1) column strides + 64 lines
    assert_eq!(plane_min_bo_size(info, &r, 0), 64 * 128 + 64 * 128);
    // chroma: 32 lines read per column, column stride still 64 lines
    assert_eq!(plane_min_bo_size(info, &r, 1), 64 * 128 + 32 * 128);
    assert_eq!(fb_size_check(info, &r, &[2 * 64 * 128, 64 * 128 + 32 * 128, 0, 0]), Ok(()));
    assert_eq!(fb_size_check(info, &r, &[2 * 64 * 128 - 1, 64 * 128 + 32 * 128, 0, 0]), Err(FbErr::Inval));
    assert_eq!(fb_size_check(info, &r, &[2 * 64 * 128, 64 * 128 + 32 * 128 - 1, 0, 0]), Err(FbErr::Inval));
    // A 129-byte-wide plane needs a second column.
    let mut r2 = r;
    r2.width = 130;
    assert_eq!(plane_min_bo_size(info, &r2, 0), 2 * 64 * 128);
    r2.width = 128;
    assert_eq!(plane_min_bo_size(info, &r2, 0), 64 * 128);
    // Offsets add on top.
    r2.offsets[0] = 4096;
    assert_eq!(plane_min_bo_size(info, &r2, 0), 4096 + 64 * 128);
}

#[test]
fn size_sand_ffmpeg_layout_fits_exactly() {
    // rpi-ffmpeg: column height 1.5 * H lines, luma then chroma in each column,
    // plane 1 at offset H * col_w. The whole frame is ncols * lines * col_w and must fit.
    let m = mod_sand128(96);
    let mut r = nv12(256, 64);
    r.modifier = [m; 4];
    r.pitches = [96, 96, 0, 0];
    r.offsets = [0, 64 * 128, 0, 0];
    let info = format_info(NV12).unwrap();
    assert_eq!(plane_min_bo_size(info, &r, 0), 96 * 128 + 64 * 128);
    assert_eq!(plane_min_bo_size(info, &r, 1), 64 * 128 + 96 * 128 + 32 * 128);
    let total = 2 * 96 * 128;
    assert_eq!(plane_min_bo_size(info, &r, 1), total);
    assert_eq!(fb_size_check(info, &r, &[total, total, 0, 0]), Ok(()));
    assert_eq!(fb_size_check(info, &r, &[total, total - 1, 0, 0]), Err(FbErr::Inval));
}

#[test]
fn size_sand_param_zero_uses_pitch() {
    // param 0: pitches[i] is the plane's own column height in lines.
    let mut r = nv12(128, 16);
    r.modifier = [MOD_SAND128; 4];
    r.pitches = [48, 24, 0, 0];
    r.offsets = [0; 4];
    let info = format_info(NV12).unwrap();
    assert_eq!(plane_min_bo_size(info, &r, 0), 16 * 128); // one column: only the 16 lines read
    assert_eq!(plane_min_bo_size(info, &r, 1), 8 * 128);
    r.width = 256; // two columns: the second starts one column stride in
    assert_eq!(plane_min_bo_size(info, &r, 0), 48 * 128 + 16 * 128);
    assert_eq!(plane_min_bo_size(info, &r, 1), 24 * 128 + 8 * 128);
}

#[test]
fn size_sand_p030() {
    // P030 SAND128: a 128-byte column holds 96 pixels; 192 px = 2 columns.
    let m = mod_sand128(32);
    let mut r = p030(192, 16, 0);
    r.modifier = [m; 4];
    let info = format_info(P030).unwrap();
    assert_eq!(plane_min_bo_size(info, &r, 0), 32 * 128 + 16 * 128);
    assert_eq!(plane_min_bo_size(info, &r, 1), 32 * 128 + 8 * 128);
}

#[test]
fn size_sand_huge_column_height_does_not_wrap() {
    let mut r = nv12_sand_huge();
    let info = framebuffer_check(&r, 16384, 16384).unwrap();
    assert_eq!(fb_size_check(info, &r, &[u32::MAX as u64; 4]), Err(FbErr::Inval));
    r.modifier = [mod_sand128(64), mod_sand128(64), 0, 0];
    assert!(fb_size_check(info, &r, &[u32::MAX as u64; 4]).is_ok());
}

fn nv12_sand_huge() -> Fb2 {
    let m = mod_sand128(u64::MAX);
    Fb2 { width: 16384, height: 64, pixel_format: NV12, flags: FB_MODIFIERS,
          handles: [1, 1, 0, 0], pitches: [64, 64, 0, 0], offsets: [0, 0, 0, 0], modifier: [m, m, 0, 0] }
}

fn xr24(w: u32, h: u32, pitch: u32) -> Fb2 {
    Fb2 { width: w, height: h, pixel_format: XR24, handles: [1, 0, 0, 0], pitches: [pitch, 0, 0, 0], ..Default::default() }
}

#[test]
fn single_plane_checks() {
    let chk = |r: &Fb2| framebuffer_check(r, 16384, 16384).map(|_| ());
    assert_eq!(chk(&xr24(1920, 1080, 7680)), Ok(()));
    assert_eq!(chk(&xr24(1920, 1080, 7676)), Err(FbErr::Inval));
    assert_eq!(chk(&xr24(1920, 1080, 0)), Err(FbErr::Inval));
    assert_eq!(chk(&xr24(1 << 30, 1, 0)), Err(FbErr::Inval));
    assert_eq!(chk(&xr24(16384, 16384, 1 << 18)), Err(FbErr::Range));
    assert_eq!(chk(&xr24(16384, 16384, 65536)), Ok(()));
}

#[test]
fn single_plane_size() {
    let i = format_info(XR24).unwrap();
    let fits = |r: &Fb2, sz: u64| fb_size_check(i, r, &[sz, 0, 0, 0]).is_ok();
    assert!(fits(&xr24(128, 128, 512), 65536));
    assert!(!fits(&xr24(128, 128, 512), 65535));
    assert!(!fits(&xr24(16384, 16384, 65536), 65536)); // 1 GiB, no wrap
    let mut r = xr24(128, 64, 512);
    r.offsets[0] = 512 * 64;
    assert!(fits(&r, 65536));
    r.offsets[0] += 4;
    assert!(!fits(&r, 65536));
}

#[test]
fn ccs_has_an_aux_plane() {
    let mut r = xr24(1920, 1080, 7680);
    r.flags = FB_MODIFIERS;
    r.modifier = [MOD_Y_TILED_CCS, MOD_Y_TILED_CCS, 0, 0];
    r.handles[1] = 1; r.pitches[1] = 256; r.offsets[1] = 7680 * 1088;
    assert!(framebuffer_check(&r, 16384, 16384).is_ok());
    let mut b = r; b.handles[1] = 0;
    assert_eq!(framebuffer_check(&b, 16384, 16384), Err(FbErr::Inval));
    let mut b = r; b.modifier[1] = 0;
    assert_eq!(framebuffer_check(&b, 16384, 16384), Err(FbErr::Inval));
    // A second plane without the modifier is refused.
    let mut b = r; b.modifier = [0; 4];
    assert_eq!(framebuffer_check(&b, 16384, 16384), Err(FbErr::Inval));
}

#[test]
fn legacy_formats() {
    assert_eq!(legacy_format(32, 24), Some(XR24));
    assert_eq!(legacy_format(32, 32), Some(AR24));
    assert_eq!(legacy_format(16, 16), Some(RG16));
    assert_eq!(legacy_format(32, 0), None);
    assert_eq!(legacy_format(24, 24), None);
}
