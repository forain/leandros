//! DRM format plumbing shared by the KMS core (pure: `core` + `alloc` only, so
//! `drivers/uapi-tests` includes this file verbatim and tests the code the
//! kernel runs).
//!
//!   * `format_info` -- the `drm_format_info` rows the core knows (plane count,
//!     chars per block, subsampling), Linux `drm_format_info()` semantics.
//!   * `framebuffer_check` -- ADDFB2 argument validation, Linux
//!     `drm_internal_framebuffer_create()` + `framebuffer_check()`.
//!   * `encode_in_formats` / `decode_in_formats` -- the IN_FORMATS property
//!     blob (`struct drm_format_modifier_blob`) of one plane's format x
//!     modifier table, Linux `drm_plane_create_format_modifiers` layout.

use alloc::vec::Vec;

pub const fn fourcc(a: u8, b: u8, c: u8, d: u8) -> u32 {
    (a as u32) | ((b as u32) << 8) | ((c as u32) << 16) | ((d as u32) << 24)
}

pub const XR24: u32 = fourcc(b'X', b'R', b'2', b'4');
pub const AR24: u32 = fourcc(b'A', b'R', b'2', b'4');
pub const RG16: u32 = fourcc(b'R', b'G', b'1', b'6');
pub const NV12: u32 = fourcc(b'N', b'V', b'1', b'2');
pub const NV21: u32 = fourcc(b'N', b'V', b'2', b'1');
pub const NV16: u32 = fourcc(b'N', b'V', b'1', b'6');
pub const NV61: u32 = fourcc(b'N', b'V', b'6', b'1');
pub const NV24: u32 = fourcc(b'N', b'V', b'2', b'4');
pub const NV42: u32 = fourcc(b'N', b'V', b'4', b'2');
pub const P010: u32 = fourcc(b'P', b'0', b'1', b'0');
pub const P030: u32 = fourcc(b'P', b'0', b'3', b'0');
pub const YUYV: u32 = fourcc(b'Y', b'U', b'Y', b'V');
pub const UYVY: u32 = fourcc(b'U', b'Y', b'V', b'Y');
pub const YU12: u32 = fourcc(b'Y', b'U', b'1', b'2');
pub const YV12: u32 = fourcc(b'Y', b'V', b'1', b'2');

pub const MOD_LINEAR: u64 = 0;
pub const MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
const MOD_VENDOR_BROADCOM: u64 = 0x07;
/// `fourcc_mod_broadcom_code(val, params)` (Linux `drm_fourcc.h`): the layout code sits in bits 0..8,
/// its 48-bit parameter (the column height of a SAND layout) in bits 8..56.
const BROADCOM_CODE_MASK: u64 = 0xff;
const BROADCOM_PARAM_SHIFT: u32 = 8;
const BROADCOM_PARAM_MASK: u64 = 0xffff_ffff_ffff;

/// `DRM_FORMAT_MOD_BROADCOM_SAND128_COL_HEIGHT(param)`.
pub const fn mod_sand128(param: u64) -> u64 {
    (MOD_VENDOR_BROADCOM << 56) | ((param & BROADCOM_PARAM_MASK) << BROADCOM_PARAM_SHIFT) | 4
}
/// `DRM_FORMAT_MOD_BROADCOM_SAND128`: no column height in the modifier (the pitch carries it).
pub const MOD_SAND128: u64 = mod_sand128(0);

/// SAND32/64/128/256 (Broadcom, any parameter): the pitch of such a plane is
/// the column height, not a row length, so the generic minimum-pitch rule does
/// not apply (Linux vc4 patches the command before the core check for this).
pub fn is_broadcom_sand(m: u64) -> bool {
    (m >> 56) == MOD_VENDOR_BROADCOM && matches!(m & BROADCOM_CODE_MASK, 2..=5)
}

/// Column width in bytes of a Broadcom SAND modifier (codes 2..=5 = SAND32/64/128/256).
pub fn sand_col_width(m: u64) -> Option<u64> {
    if is_broadcom_sand(m) { Some(8u64 << (m & BROADCOM_CODE_MASK)) } else { None }
}

/// The column height parameter (lines) of a SAND modifier.
pub fn sand_param(m: u64) -> u64 { (m >> BROADCOM_PARAM_SHIFT) & BROADCOM_PARAM_MASK }

/// `fourcc_mod_broadcom_mod`: the modifier without its parameter.
pub fn broadcom_base(m: u64) -> u64 { m & !(BROADCOM_PARAM_MASK << BROADCOM_PARAM_SHIFT) }

pub const FB_INTERLACED: u32 = 1 << 0;
pub const FB_MODIFIERS: u32 = 1 << 1;

/// A `drm_format_info` row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatInfo {
    pub fourcc: u32,
    pub num_planes: u8,
    pub char_per_block: [u8; 3],
    pub block_w: [u8; 3],
    pub block_h: [u8; 3],
    pub hsub: u8,
    pub vsub: u8,
}

const fn fi(f: u32, n: u8, cpb: [u8; 3], bw: [u8; 3], bh: [u8; 3], hsub: u8, vsub: u8) -> FormatInfo {
    FormatInfo { fourcc: f, num_planes: n, char_per_block: cpb, block_w: bw, block_h: bh, hsub, vsub }
}

const ONE: [u8; 3] = [1, 1, 1];
static FORMATS: [FormatInfo; 15] = [
    fi(XR24, 1, [4, 0, 0], [1, 0, 0], [1, 0, 0], 1, 1),
    fi(AR24, 1, [4, 0, 0], [1, 0, 0], [1, 0, 0], 1, 1),
    fi(RG16, 1, [2, 0, 0], [1, 0, 0], [1, 0, 0], 1, 1),
    fi(YUYV, 1, [4, 0, 0], [2, 0, 0], [1, 0, 0], 2, 1),
    fi(UYVY, 1, [4, 0, 0], [2, 0, 0], [1, 0, 0], 2, 1),
    fi(NV12, 2, [1, 2, 0], ONE, ONE, 2, 2),
    fi(NV21, 2, [1, 2, 0], ONE, ONE, 2, 2),
    fi(NV16, 2, [1, 2, 0], ONE, ONE, 2, 1),
    fi(NV61, 2, [1, 2, 0], ONE, ONE, 2, 1),
    fi(NV24, 2, [1, 2, 0], ONE, ONE, 1, 1),
    fi(NV42, 2, [1, 2, 0], ONE, ONE, 1, 1),
    fi(P010, 2, [2, 4, 0], ONE, ONE, 2, 2),
    // P030: 3 x 10-bit samples per 32-bit word (Linux: char_per_block {4, 8}, block_w {3, 3}).
    fi(P030, 2, [4, 8, 0], [3, 3, 0], ONE, 2, 2),
    fi(YU12, 3, ONE, ONE, ONE, 2, 2),
    fi(YV12, 3, ONE, ONE, ONE, 2, 2),
];

/// `I915_FORMAT_MOD_Y_TILED_CCS`: a 32-bit format gets a second plane, the
/// compression control surface (Linux `intel_fb_get_format_info`). The i915
/// backend checks that plane's layout and size.
pub const MOD_Y_TILED_CCS: u64 = (0x01 << 56) | 4;

/// ADDFB's bpp/depth to a fourcc (Linux `drm_mode_legacy_fb_format`), for the
/// formats a plane here can show.
pub fn legacy_format(bpp: u32, depth: u32) -> Option<u32> {
    match (bpp, depth) { (32, 24) => Some(XR24), (32, 32) => Some(AR24), (16, 16) => Some(RG16), _ => None }
}

pub fn format_info(f: u32) -> Option<&'static FormatInfo> { FORMATS.iter().find(|i| i.fourcc == f) }

impl FormatInfo {
    /// Width of `plane` in samples for a framebuffer `width` wide.
    pub fn plane_width(&self, width: u32, plane: usize) -> u32 {
        if plane == 0 { width } else { width / self.hsub as u32 }
    }
    pub fn plane_height(&self, height: u32, plane: usize) -> u32 {
        if plane == 0 { height } else { height / self.vsub as u32 }
    }
    /// `drm_format_info_min_pitch`: bytes of one row of `plane`.
    pub fn min_pitch(&self, plane: usize, width: u32) -> u64 {
        let w = self.plane_width(width, plane) as u64;
        let blk = self.block_w[plane] as u64 * self.block_h[plane] as u64;
        if blk == 0 { return 0; }
        (w * self.char_per_block[plane] as u64 + blk - 1) / blk
    }
    /// Smallest BO a plane of this framebuffer may sit in (Linux
    /// `drm_gem_fb_init_with_funcs`): `offset + (rows-1)*pitch + min_pitch`.
    pub fn plane_min_size(&self, plane: usize, width: u32, height: u32, pitch: u32, offset: u32) -> u64 {
        let rows = self.plane_height(height, plane) as u64;
        offset as u64 + rows.saturating_sub(1) * pitch as u64 + self.min_pitch(plane, width)
    }
}

/// Smallest BO plane `plane` of `r` may sit in. Linear: Linux
/// `drm_gem_fb_init_with_funcs`, `offset + (rows-1)*pitch + min_pitch`.
///
/// Broadcom SAND, as the scanout engine reads it (raspberrypi/linux rpi-6.12.y
/// drivers/gpu/drm/vc4/vc4_plane.c, `vc4_plane_mode_set` and `vc6_plane_mode_set`,
/// the `DRM_FORMAT_MOD_BROADCOM_SAND*` case; `vc4_plane_format_mod_supported`
/// for the format x modifier table): the plane is `ncols = ceil(row bytes /
/// column width)` columns of `col_w` bytes per line. The distance between two
/// columns is `col_lines * col_w` where `col_lines = param` (the modifier's
/// column height) for EVERY plane, chroma included (no division by the
/// subsampling), or `fb->pitches[plane]` when `param` is 0 (`pitch[i] = param ?
/// VC4_SET_FIELD(param, SCALER_TILE_HEIGHT) : fb->pitches[i]`; the plane's
/// start is `offsets[i] + pitch[i] * tile * tile_width + y * tile_width`). The
/// engine reads `plane rows` lines of each column, so the last byte is
/// `offset + (ncols-1) * col_lines * col_w + rows * col_w`. This is the tight
/// bound: a chroma plane that shares its columns with luma (the rpi-ffmpeg
/// layout, `offsets[1] = luma lines * col_w`) must not be asked for a whole
/// extra column height.
pub fn plane_min_bo_size(info: &FormatInfo, r: &Fb2, plane: usize) -> u64 {
    let mods = r.flags & FB_MODIFIERS != 0;
    if mods {
        if let Some(cw) = sand_col_width(r.modifier[plane]) {
            let ncols = (info.min_pitch(plane, r.width) + cw - 1) / cw;
            let param = sand_param(r.modifier[plane]);
            let lines = if param != 0 { param } else { r.pitches[plane] as u64 };
            let rows = info.plane_height(r.height, plane) as u64;
            // The column height is a 48-bit field of the caller's modifier: saturate, never wrap.
            return (ncols.saturating_sub(1) * cw).saturating_mul(lines).saturating_add(r.offsets[plane] as u64 + rows * cw);
        }
    }
    info.plane_min_size(plane, r.width, r.height, r.pitches[plane], r.offsets[plane])
}

/// Linux `drm_gem_fb_size_check`: every plane must fit its BO (`sizes[i]` =
/// byte size of plane i's GEM object), else -EINVAL.
pub fn fb_size_check(info: &FormatInfo, r: &Fb2, sizes: &[u64; 4]) -> Result<(), FbErr> {
    for i in 0..info.num_planes as usize {
        if plane_min_bo_size(info, r, i) > sizes[i] { return Err(FbErr::Inval); }
    }
    Ok(())
}

/// The ADDFB2 command (`struct drm_mode_fb_cmd2` minus fb_id).
#[derive(Clone, Copy, Debug, Default)]
pub struct Fb2 {
    pub width: u32,
    pub height: u32,
    pub pixel_format: u32,
    pub flags: u32,
    pub handles: [u32; 4],
    pub pitches: [u32; 4],
    pub offsets: [u32; 4],
    pub modifier: [u64; 4],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FbErr {
    /// -EINVAL
    Inval,
    /// -ERANGE
    Range,
}

/// Linux `drm_internal_framebuffer_create` + `framebuffer_check`.
/// `max_w`/`max_h` are the mode config limits; interlaced framebuffers are
/// not supported (Linux: `!allow_interlaced`... EINVAL).
pub fn framebuffer_check(r: &Fb2, max_w: u32, max_h: u32) -> Result<&'static FormatInfo, FbErr> {
    if r.width == 0 || r.height == 0 || r.width > max_w || r.height > max_h { return Err(FbErr::Inval); }
    if r.flags & !(FB_INTERLACED | FB_MODIFIERS) != 0 || r.flags & FB_INTERLACED != 0 { return Err(FbErr::Inval); }
    let info = format_info(r.pixel_format).ok_or(FbErr::Inval)?;
    if r.width % info.hsub as u32 != 0 || r.height % info.vsub as u32 != 0 { return Err(FbErr::Inval); }
    let mods = r.flags & FB_MODIFIERS != 0;
    let sand = mods && is_broadcom_sand(r.modifier[0]);
    let aux = mods && r.modifier[0] == MOD_Y_TILED_CCS && info.num_planes == 1 && info.char_per_block[0] == 4;
    if aux && (r.handles[1] == 0 || r.pitches[1] == 0 || r.modifier[1] != r.modifier[0]) { return Err(FbErr::Inval); }
    for i in 0..info.num_planes as usize {
        if r.handles[i] == 0 { return Err(FbErr::Inval); }
        let min_pitch = info.min_pitch(i, r.width);
        if min_pitch > u32::MAX as u64 { return Err(FbErr::Range); }
        let ph = info.plane_height(r.height, i) as u64;
        if ph * r.pitches[i] as u64 + r.offsets[i] as u64 > u32::MAX as u64 { return Err(FbErr::Range); }
        if !sand && (r.pitches[i] as u64) < min_pitch { return Err(FbErr::Inval); }
        if sand && r.pitches[i] == 0 { return Err(FbErr::Inval); }
        if r.modifier[i] != 0 && !mods { return Err(FbErr::Inval); }
        if mods && r.modifier[i] != r.modifier[0] { return Err(FbErr::Inval); }
    }
    for i in info.num_planes as usize + aux as usize..4 {
        if r.modifier[i] != 0 { return Err(FbErr::Inval); }
        if !mods { continue; }
        if r.handles[i] != 0 || r.pitches[i] != 0 || r.offsets[i] != 0 { return Err(FbErr::Inval); }
    }
    Ok(info)
}

/// One plane's formats and, per modifier, the bitmask of `formats` indices it
/// is valid for (bit i = formats[i]; at most 64 formats per plane).
#[derive(Clone, Copy, Debug)]
pub struct PlaneFmts {
    pub formats: &'static [u32],
    pub mods: &'static [(u64, u64)],
}

impl PlaneFmts {
    /// Linux `drm_plane_check_pixel_format`: is (fourcc, modifier) listed.
    pub fn supports(&self, fourcc: u32, modifier: u64) -> bool {
        let Some(i) = self.formats.iter().position(|&f| f == fourcc) else { return false };
        i < 64 && self.mods.iter().any(|&(m, mask)| m == modifier && (mask >> i) & 1 != 0)
    }
}

/// Encode `struct drm_format_modifier_blob`: header (version 1, flags 0,
/// count_formats, formats_offset 24, count_modifiers, modifiers_offset), the
/// formats, then 8-aligned `{ u64 formats; u32 offset; u32 pad; u64 modifier }`
/// (offset 0: a plane lists at most 64 formats).
pub fn encode_in_formats(formats: &[u32], mods: &[(u64, u64)]) -> Vec<u8> {
    let ents: Vec<(u64, u32, u64)> = mods.iter().map(|&(m, mask)| (mask, 0, m)).collect();
    build_blob(formats, &ents)
}

fn build_blob(formats: &[u32], ents: &[(u64, u32, u64)]) -> Vec<u8> {
    let fmt_off = 24usize;
    let mod_off = (fmt_off + formats.len() * 4 + 7) & !7;
    let mut buf = alloc::vec![0u8; mod_off + ents.len() * 24];
    let mut put32 = |at: usize, v: u32| buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
    put32(0, 1);
    put32(4, 0);
    put32(8, formats.len() as u32);
    put32(12, fmt_off as u32);
    put32(16, ents.len() as u32);
    put32(20, mod_off as u32);
    for (i, f) in formats.iter().enumerate() { put32(fmt_off + i * 4, *f); }
    for (i, &(mask, off, m)) in ents.iter().enumerate() {
        let at = mod_off + i * 24;
        buf[at..at + 8].copy_from_slice(&mask.to_le_bytes());
        buf[at + 8..at + 12].copy_from_slice(&off.to_le_bytes());
        buf[at + 16..at + 24].copy_from_slice(&m.to_le_bytes());
    }
    buf
}

/// Decode an IN_FORMATS blob back to its (fourcc, modifier) pairs (what libdrm
/// / smithay do), in modifier-then-format order.
pub fn decode_in_formats(b: &[u8]) -> Option<Vec<(u32, u64)>> {
    let rd32 = |at: usize| b.get(at..at + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap()));
    let rd64 = |at: usize| b.get(at..at + 8).map(|s| u64::from_le_bytes(s.try_into().unwrap()));
    if rd32(0)? != 1 { return None; }
    let (nf, fo, nm, mo) = (rd32(8)? as usize, rd32(12)? as usize, rd32(16)? as usize, rd32(20)? as usize);
    let mut out = Vec::new();
    for k in 0..nm {
        let at = mo + k * 24;
        let (mask, off, m) = (rd64(at)?, rd32(at + 8)? as usize, rd64(at + 16)?);
        for bit in 0..64 {
            if (mask >> bit) & 1 != 0 && off + bit < nf { out.push((rd32(fo + (off + bit) * 4)?, m)); }
        }
    }
    Some(out)
}
