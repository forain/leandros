//! HVS6 (BCM2712 "D" revision) display-list words for 2-plane YUV planes (pure, host-tested).
//!
//! Follows Linux `vc6_plane_mode_set` / `vc6_plane_get_csc_mode` (rpi-6.12.y) for NV12 LINEAR, NV12
//! SAND128 and P030 SAND128 planes. Linux forces the chroma channel through a scaler even at 1:1, so
//! a unity YUV entry is longer than an RGB one: CTL0 POS0 CTL2 POS2 POS3, PTR0..2 of Y, PTR0..2 of
//! CbCr, the LBM base word, the chroma H-PPF word, the chroma V-PPF word + context, and the four PPF
//! kernel pointer words (19 words). Scaled luma adds POS1 and its own filter words (`scaler.rs`).
//! Source rectangles are already clipped to the CRTC.
//!
//! Linux appends a per-plane `SCALER6_CTL0_END` word and counts it in CTL0.NEXT; the in-tree RGB
//! entries (`plane.rs`) leave it out and let the list terminator end the chain. `Req::plane_end`
//! selects: false (default for our lists) = no END word, NEXT = body words; true = Linux literally.
//!
//! The words that need an allocator (UPM base/handle, LBM base, PPF kernel offset) are inputs.

use super::plane::PlaneErr;
use super::regs::*;
use super::scaler::{self, Axis, Mode, Words};

/// Most words an entry can take (both channels scaled, the optional END).
pub const MAX_WORDS: usize = scaler::MAX_WORDS;
/// Body words of a unity 2-plane YUV entry (without the optional END).
pub const BODY_WORDS: usize = 19;

pub const PIXEL_FORMAT_YUV420_2PLANE: u32 = 9;
pub const PIXEL_FORMAT_YCBCR_10BIT: u32 = 17;
const ORDER_XYCBCR: u32 = 0;
const ADDR_LINEAR: u32 = 0;
const ADDR_128B: u32 = 1;
const ALPHA_MASK_FIXED: u32 = 3;
const CTL2_PREMULT: u32 = 1 << 29;
const CTL2_CSC_ENABLE_D: u32 = 1 << 19;
const CTL2_CFC_SHIFT_D: u32 = 20;
const POS_MASK: u32 = 0x1fff;
const PTR2_PITCH_SAND: u32 = 0xffff;
const PTR2_FETCH_SHIFT: u32 = 16;
/// `SCALER_TILE_HEIGHT_MASK`: the largest SAND column height Linux accepts.
pub const TILE_HEIGHT_MAX: u32 = 0xffff;

/// DRM colour encoding (values of `enum drm_color_encoding`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Encoding { Bt601 = 0, #[default] Bt709 = 1, Bt2020 = 2 }

impl Encoding {
    pub fn from_drm(v: u8) -> Option<Encoding> {
        match v { 0 => Some(Encoding::Bt601), 1 => Some(Encoding::Bt709), 2 => Some(Encoding::Bt2020), _ => None }
    }
}

/// DRM colour range (values of `enum drm_color_range`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Range { #[default] Limited = 0, Full = 1 }

impl Range {
    pub fn from_drm(v: u8) -> Option<Range> { match v { 0 => Some(Range::Limited), 1 => Some(Range::Full), _ => None } }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// DRM_FORMAT_NV12: 8 bit, interleaved CbCr at half resolution.
    Nv12,
    /// DRM_FORMAT_P030: 10 bit, 3 samples per 32-bit word (SAND128 only here).
    P030,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    Linear,
    /// DRM_FORMAT_MOD_BROADCOM_SAND128 with `param` (column height in rows, 0 = take the pitches).
    Sand128 { param: u32 },
}

/// The framebuffer: per plane the bus address of the plane's first byte (BO address +
/// `fb->offsets[i]`) and `fb->pitches[i]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fb {
    pub fmt: Format,
    pub layout: Layout,
    pub phys: [u64; 2],
    pub pitch: [u32; 2],
    pub w: u32,
    pub h: u32,
}

/// Allocator results for one entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Alloc {
    /// Per pixel plane: UPM base in 256-byte units and PTR0 handle field value (Linux handle - 1).
    pub upm_base: [u32; 2],
    pub upm_handle: [u32; 2],
    /// PTR0.UPM_BUFF_SIZE (0 = 2 lines, what Linux uses).
    pub upm_lines: u32,
    /// LBM base word (`lbm.start`, in LBM lines).
    pub lbm_base: u32,
    /// PPF kernel offset (`filter->start`, 14 bit).
    pub kernel: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Req {
    pub fb: Fb,
    /// The clipped source rectangle and its size on the CRTC.
    pub xs: Axis,
    pub ys: Axis,
    pub x: u32,
    pub y: u32,
    /// Mirrored left to right / top to bottom.
    pub flip: [bool; 2],
    /// Plane alpha (16 bit, 0xffff opaque) and blend mode (0 premultiplied / 1 coverage / 2 none).
    pub alpha: u16,
    pub blend: u8,
    pub enc: Encoding,
    pub range: Range,
    pub plane_end: bool,
}

/// An encoded entry and where the allocator-owned words sit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub words: [u32; MAX_WORDS],
    pub len: usize,
    /// Index of each pixel plane's PTR0 word.
    pub ptr0: [usize; 2],
    /// Index of the LBM base word.
    pub lbm: usize,
}

impl Entry {
    pub fn as_slice(&self) -> &[u32] { &self.words[..self.len] }
}

/// CTL2 CSC bits (`vc6_plane_get_csc_mode`, 2712-D): enable + BRCM_CFC_CONTROL = enc + 3 * range.
pub fn csc_word(enc: Encoding, range: Range) -> u32 {
    CTL2_CSC_ENABLE_D | (((enc as u32) + 3 * (range as u32)) << CTL2_CFC_SHIFT_D)
}

/// Samples per 256-bit fetch word of the format's luma plane.
fn components_per_word(f: Format) -> u32 { if f == Format::P030 { 24 } else { 32 } }

/// UPM bytes per fetch region (`vc6_upm_size`) -> 256-byte units for plane `plane`.
pub fn upm_units(fb: &Fb, plane: usize, lines_code: u32) -> u32 {
    let stride = match fb.layout {
        Layout::Sand128 { .. } => if fb.fmt == Format::P030 { (align(fb.w, 96) * 4) / 3 } else { align(fb.w, 128) },
        Layout::Linear => fb.pitch[plane],
    };
    let fetch = ((stride + 62) / 32) * 32;
    let bytes = fetch * (2u32 << lines_code.min(3));
    (bytes + 255) / 256
}

/// LBM lines of the CbCr channel of a 4:2:0 plane whose source is `src_w` pixels wide, at up to one and a
/// half times its size (`__vc6_lbm_size`): half the width, 2 components, 4 words each.
pub fn lbm_lines(src_w: u32) -> u32 { scaler::lbm_lines(src_w, Mode::Ppf, 2, 2) }

/// LBM lines of a plane whose source is `src_w` pixels wide, shown `dst_w` wide, with the vertical scaling
/// `ys`. The channels share the lines; CbCr always counts by the source's width.
pub fn plane_lbm_lines(src_w: u32, dst_w: u32, ys: &Axis) -> u32 {
    let c = match ys.chroma().mode { Mode::Ppf => lbm_lines(src_w), m => scaler::lbm_lines(src_w, m, 2, 2) };
    c.max(scaler::lbm_lines(src_w.min(dst_w), ys.mode(), 1, 2))
}

/// Words of the PPF filter kernel in dlist RAM.
pub const KERNEL_WORDS: usize = 11;

/// The Mitchell/Netravali filter (B = C = 1/3) as Linux `vc4_hvs_upload_linear_kernel` stores it:
/// coefficients 0..16 packed three per word, then the first five words mirrored.
pub fn kernel_words() -> [u32; KERNEL_WORDS] {
    const C: [i32; 16] = [0, -2, -6, -8, -10, -8, -3, 2, 18, 50, 82, 119, 155, 187, 213, 227];
    let word = |a: i32, b: i32, c: i32| (a as u32 & 0x1ff) | ((b as u32 & 0x1ff) << 9) | ((c as u32 & 0x1ff) << 18);
    let mut out = [0u32; KERNEL_WORDS];
    for i in 0..5 { out[i] = word(C[3 * i], C[3 * i + 1], C[3 * i + 2]); }
    out[5] = word(C[15], C[15], 0);
    for i in 6..KERNEL_WORDS { out[i] = out[KERNEL_WORDS - 1 - i]; }
    out
}

fn align(v: u32, a: u32) -> u32 { (v + a - 1) / a * a }

/// Encode one 2-plane YUV entry.
pub fn encode(r: &Req, a: &Alloc) -> Result<Entry, PlaneErr> {
    let f = &r.fb;
    let (xs, ys) = (&r.xs, &r.ys);
    let (width, height) = (xs.pixels(), ys.pixels());
    if xs.dst == 0 || ys.dst == 0 || width == 0 || height == 0 { return Err(PlaneErr::TooBig); }
    if [width, height, xs.dst, ys.dst].iter().any(|&v| v > POS_MASK + 1) || r.x > POS_MASK || r.y > POS_MASK { return Err(PlaneErr::TooBig); }
    if xs.first() + width > f.w || ys.first() + height > f.h { return Err(PlaneErr::OutsideFb); }
    if f.phys.iter().any(|&p| p == 0 || p >> 40 != 0) { return Err(PlaneErr::BadAddress); }
    // YUV420: chroma is half size, so odd origins/sizes are fine for Linux (it floors); keep them.
    // Upside down, the HVS starts with the last line.
    let (src_x, src_y) = (xs.first(), ys.first() + if r.flip[1] { height - 1 } else { 0 });
    let mut offs = [0u64; 2];
    let mut ptr2 = [0u32; 2];
    let (tiling, hvs_format);
    match (f.layout, f.fmt) {
        (Layout::Linear, Format::Nv12) => {
            tiling = ADDR_LINEAR;
            hvs_format = PIXEL_FORMAT_YUV420_2PLANE;
            for i in 0..2 {
                if f.pitch[i] == 0 || f.pitch[i] > PTR2_PITCH_MASK { return Err(PlaneErr::BadAddress); }
                let (hs, vs, cpp) = if i == 0 { (1, 1, 1u64) } else { (2, 2, 2u64) };
                offs[i] = (src_y / vs) as u64 * f.pitch[i] as u64 + (src_x / hs) as u64 * cpp;
                ptr2[i] = f.pitch[i] & PTR2_PITCH_MASK;
            }
        }
        (Layout::Linear, Format::P030) => return Err(PlaneErr::BadAddress),
        (Layout::Sand128 { param }, fmt) => {
            if param > TILE_HEIGHT_MAX { return Err(PlaneErr::TooBig); }
            tiling = ADDR_128B;
            hvs_format = if fmt == Format::P030 { PIXEL_FORMAT_YCBCR_10BIT } else { PIXEL_FORMAT_YUV420_2PLANE };
            let cpw = components_per_word(fmt);
            let starting = src_x % cpw;
            let fetch_count = (width + starting + cpw - 1) / cpw;
            for i in 0..2 {
                let pitch = if param == 0 { f.pitch[i] } else { param };
                if pitch == 0 || pitch > PTR2_PITCH_SAND || fetch_count == 0 || fetch_count > 0x7ff { return Err(PlaneErr::BadAddress); }
                let (x_off, pix_per_tile) = if fmt == Format::P030 {
                    let rem = src_x % 96;
                    ((rem / 24) * 32 + rem % 24, 96)
                } else {
                    // cpp = 1 (luma) / 2 (CbCr), chroma x halved
                    (if i == 0 { src_x % 128 } else { (src_x % 128) / 2 * 2 }, 128)
                };
                let tile = src_x / pix_per_tile;
                let vs = if i == 0 { 1 } else { 2 };
                offs[i] = pitch as u64 * tile as u64 * 128 + (src_y / vs) as u64 * 128
                    + (x_off & if i == 1 { !1 } else { !0 }) as u64;
                ptr2[i] = pitch | ((fetch_count - 1) << PTR2_FETCH_SHIFT);
            }
        }
    }
    let (xc, yc, xl, yl) = (xs.chroma(), ys.chroma(), xs.full(), ys.full());
    let unity = xl.mode == Mode::None && yl.mode == Mode::None;
    let mut w = Words::new();
    // CTL0: VALID, ADDR_MODE, ALPHA_MASK fixed (no alpha in YUV), UNITY (luma), ORDER, SCL1 = luma,
    // SCL0 = chroma, PIXEL_FORMAT.
    let ctl0 = w.push(CTL0_VALID | (tiling << 20) | (ALPHA_MASK_FIXED << 18) | if unity { CTL0_UNITY } else { 0 } | (ORDER_XYCBCR << 13)
        | (scaler::scl_field(xl.mode, yl.mode) << CTL0_SCL1_SHIFT) | (scaler::scl_field(xc.mode, yc.mode) << CTL0_SCL0_SHIFT) | hvs_format);
    w.push(((r.y & POS_MASK) << 16) | if r.flip[0] { POS0_HFLIP } else { 0 } | (r.x & POS_MASK));
    w.push(csc_word(r.enc, r.range) | if r.blend == 0 { CTL2_PREMULT } else { 0 } | (((r.alpha >> 4) as u32) << 4));
    if !unity { w.push((((ys.dst - 1) & POS_MASK) << 16) | ((xs.dst - 1) & POS_MASK)); }
    w.push((((height - 1) & POS_MASK) << 16) | ((width - 1) & POS_MASK));
    w.push(POS3_CONTEXT);
    let mut ptr0 = [0usize; 2];
    for i in 0..2 {
        let phys = f.phys[i] + offs[i];
        if phys >> 40 != 0 { return Err(PlaneErr::BadAddress); }
        ptr0[i] = w.push(((a.upm_base[i] << PTR0_UPM_BASE_SHIFT) & PTR0_UPM_BASE_MASK)
            | ((a.upm_handle[i] << PTR0_UPM_HANDLE_SHIFT) & PTR0_UPM_HANDLE_MASK)
            | ((a.upm_lines << PTR0_UPM_SIZE_SHIFT) & PTR0_UPM_SIZE_MASK)
            | if r.flip[1] { PTR0_VFLIP } else { 0 }
            | (((phys >> 32) as u32) & PTR0_UPPER_ADDR_MASK));
        w.push(phys as u32);
        w.push(ptr2[i]);
    }
    // LBM base (the chroma channel always scales vertically), the filter words of chroma, then of luma.
    let lbm = w.push(a.lbm_base);
    w.channel(&xc, &yc);
    w.channel(&xl, &yl);
    w.kernels(a.kernel, &[&xc, &yc, &xl, &yl]);
    if r.plane_end { w.push(CTL0_END); }
    w.w[ctl0] |= (w.n as u32) << CTL0_NEXT_SHIFT;
    Ok(Entry { words: w.w, len: w.n, ptr0, lbm })
}
