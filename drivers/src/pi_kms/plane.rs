//! HVS overlay and cursor planes for `pi_kms` (pure, host-tested).
//!
//! Gen-6 D plane words as Linux `vc6_plane_mode_set` writes them for a unity linear RGB plane
//! (rpi-6.12.y): CTL0 POS0 CTL2 POS2 POS3 PTR0 PTR1 PTR2 (8 words, POS1 only exists when scaled).
//! Scaled planes are refused here (`PlaneErr::Scaled`): userspace falls back to composing, as it does
//! for any plane the atomic check refuses. Linux semantics kept: formats XRGB8888/ARGB8888,
//! 2712-D fixed alpha through CTL0.ALPHA_MASK, premultiplied blend sets CTL2.ALPHA_PREMULT,
//! plane alpha != opaque on an alpha format sets CTL2.ALPHA_MIX, the UPM buffer is
//! `ALIGN(((pitch + 62) / 32) * 32 * (2 << lines_code), 256)` with the 2-lines code, clipping
//! against the CRTC moves the first fetched pixel (offset into the BO) and trims the size.

use super::regs::*;

/// Words of one unity plane entry.
pub const WORDS: usize = 8;
/// Overlay planes per CRTC (zpos 1..=2); the cursor is the top plane.
pub const OVERLAYS: usize = 2;
/// Overlays + the cursor.
pub const SLOTS: usize = OVERLAYS + 1;
/// Slot index of the cursor.
pub const CURSOR: usize = OVERLAYS;
/// Longest list: the primary, every slot, END.
pub const LIST_MAX: usize = WORDS * (1 + SLOTS) + 1;

pub const UPM_UNIT: u32 = 256;
pub const UPM_UNITS: u32 = 1024;
pub const UPM_HANDLES: u32 = 32;

const PIXEL_FORMAT_RGBA8888: u32 = 7;
const ORDER_ARGB: u32 = 2;
const ALPHA_MASK_FIXED: u32 = 3;
/// CTL2.ALPHA_MODE = fixed: what the firmware's own XRGB plane carries (measured), harmless beside
/// CTL0.ALPHA_MASK = fixed.
const CTL2_MODE_FIXED: u32 = 1 << 30;
const CTL2_PREMULT: u32 = 1 << 29;
const CTL2_MIX: u32 = 1 << 28;
const POS_MASK: u32 = 0x1fff;

/// The framebuffer behind a plane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fb {
    pub phys: u64,
    pub pitch: u32,
    pub w: u32,
    pub h: u32,
    /// ARGB8888 (alpha used) as opposed to XRGB8888.
    pub argb: bool,
}

/// One plane's requested state: source rectangle 16.16, CRTC rectangle, alpha (16 bit, 0xffff
/// opaque), blend 0 premultiplied / 1 coverage / 2 none (Linux values).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Req {
    pub fb: Fb,
    pub src: [u32; 4],
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub alpha: u16,
    pub blend: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaneErr {
    /// Source and CRTC rectangles differ in size (the HVS scaler words are not written).
    Scaled,
    /// Sub-pixel source offset or size.
    Fractional,
    /// The source rectangle leaves the framebuffer.
    OutsideFb,
    /// Address / pitch the plane words cannot carry.
    BadAddress,
    /// A rectangle the 13-bit position fields cannot hold.
    TooBig,
}

/// A plane after clipping to the CRTC: visible rectangle and the address of its first pixel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Placed {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub phys: u64,
}

/// Validate `r` and clip it to a `cw` x `ch` CRTC. `Ok(None)`: entirely off screen (no entry).
pub fn place(r: &Req, cw: u32, ch: u32) -> Result<Option<Placed>, PlaneErr> {
    let f = &r.fb;
    if f.phys == 0 || f.phys & 3 != 0 || f.phys >> 40 != 0 || f.pitch < 4 || f.pitch & 3 != 0 || f.pitch > PTR2_PITCH_MASK {
        return Err(PlaneErr::BadAddress);
    }
    if r.src.iter().any(|v| v & 0xffff != 0) { return Err(PlaneErr::Fractional); }
    let (sx, sy, sw, sh) = (r.src[0] >> 16, r.src[1] >> 16, r.src[2] >> 16, r.src[3] >> 16);
    if sw == 0 || sh == 0 || r.w == 0 || r.h == 0 { return Ok(None); }
    if sw != r.w || sh != r.h { return Err(PlaneErr::Scaled); }
    if sw > POS_MASK + 1 || sh > POS_MASK + 1 { return Err(PlaneErr::TooBig); }
    if sx.checked_add(sw).map_or(true, |e| e > f.w) || sy.checked_add(sh).map_or(true, |e| e > f.h) { return Err(PlaneErr::OutsideFb); }
    if f.pitch < f.w * 4 { return Err(PlaneErr::BadAddress); }
    let (x0, y0) = (r.x as i64, r.y as i64);
    let (x1, y1) = (x0 + r.w as i64, y0 + r.h as i64);
    let (cx0, cy0, cx1, cy1) = (x0.max(0), y0.max(0), x1.min(cw as i64), y1.min(ch as i64));
    if cx0 >= cx1 || cy0 >= cy1 { return Ok(None); }
    let (left, top) = ((cx0 - x0) as u64, (cy0 - y0) as u64);
    let phys = f.phys + (sy as u64 + top) * f.pitch as u64 + (sx as u64 + left) * 4;
    Ok(Some(Placed { x: cx0 as u32, y: cy0 as u32, w: (cx1 - cx0) as u32, h: (cy1 - cy0) as u32, phys }))
}

/// POS0: START_Y, START_X.
pub fn pos0(x: u32, y: u32) -> u32 { ((y & POS_MASK) << 16) | (x & POS_MASK) }

/// The 8 plane words (Linux `vc6_plane_mode_set`, unity). `upm_base` in 256-byte units,
/// `upm_handle` the PTR0 field value (Linux handle - 1).
pub fn encode(r: &Req, p: &Placed, upm_base: u32, upm_handle: u32) -> [u32; WORDS] {
    let has_alpha = r.fb.argb;
    let mask_fixed = !has_alpha || r.blend == 2;
    let mix = r.alpha != 0xffff && has_alpha;
    let ctl0 = CTL0_VALID | CTL0_UNITY | ((WORDS as u32) << CTL0_NEXT_SHIFT)
        | if mask_fixed { ALPHA_MASK_FIXED << 18 } else { 0 }
        | (ORDER_ARGB << 13) | PIXEL_FORMAT_RGBA8888;
    let ctl2 = if mask_fixed { CTL2_MODE_FIXED } else { 0 } | if r.blend == 0 { CTL2_PREMULT } else { 0 } | if mix { CTL2_MIX } else { 0 } | (((r.alpha >> 4) as u32) << 4);
    [
        ctl0,
        pos0(p.x, p.y),
        ctl2,
        (((p.h - 1) & POS_MASK) << 16) | ((p.w - 1) & POS_MASK),
        POS3_CONTEXT,
        ((upm_base << PTR0_UPM_BASE_SHIFT) & PTR0_UPM_BASE_MASK)
            | ((upm_handle << PTR0_UPM_HANDLE_SHIFT) & PTR0_UPM_HANDLE_MASK)
            | (((p.phys >> 32) as u32) & PTR0_UPPER_ADDR_MASK),
        p.phys as u32,
        r.fb.pitch & PTR2_PITCH_MASK,
    ]
}

/// UPM units (256 bytes) a plane of `pitch` needs with `lines_code` (0 = 2 lines .. 3 = 16 lines).
pub fn upm_units(pitch: u32, lines_code: u32) -> u32 {
    let fetch = ((pitch + 62) / 32) * 32;
    let bytes = fetch * (2u32 << lines_code.min(3));
    (bytes + UPM_UNIT - 1) / UPM_UNIT
}

/// Compose a list: the primary entry, the planes in order, END. Returns the word count and, per
/// plane, its entry offset (`None` when absent).
pub fn build_list(out: &mut [u32; LIST_MAX], primary: &[u32; WORDS], planes: &[Option<[u32; WORDS]>; SLOTS]) -> (usize, [Option<usize>; SLOTS]) {
    let mut at = 0;
    let mut offs = [None; SLOTS];
    out[..WORDS].copy_from_slice(primary);
    at += WORDS;
    for (i, p) in planes.iter().enumerate() {
        if let Some(w) = p {
            out[at..at + WORDS].copy_from_slice(w);
            offs[i] = Some(at);
            at += WORDS;
        }
    }
    out[at] = CTL0_END;
    (at + 1, offs)
}

/// Length of one of OUR lists at `words[0]` (a chain of valid unity 8-word entries then END), for
/// reclaiming lists an earlier kernel left behind. POS3 is not compared (the HVS rewrites it).
pub fn our_list_len(words: &[u32]) -> Option<usize> {
    let mut at = 0;
    let mut n = 0;
    loop {
        let c = *words.get(at)?;
        if c == CTL0_END { return if n > 0 { Some(at + 1) } else { None }; }
        if c & (CTL0_VALID | CTL0_END | CTL0_UNITY) != CTL0_VALID | CTL0_UNITY
            || (c & CTL0_NEXT_MASK) >> CTL0_NEXT_SHIFT != WORDS as u32 { return None; }
        at += WORDS;
        n += 1;
        if n > 1 + SLOTS { return None; }
    }
}

/// UPM allocator: 1024 units of 256 bytes, 32 handles (PTR0 handle field 0..31).
#[derive(Clone, Copy, Debug)]
pub struct UpmAlloc {
    used: [(u32, u32, u32); 34],
    handles: u32,
}

impl UpmAlloc {
    pub const fn new() -> Self { UpmAlloc { used: [(0, 0, 0); 34], handles: 0 } }
    /// Mark a range / handle taken (the firmware's planes).
    pub fn reserve(&mut self, base: u32, units: u32, handle: u32) -> bool {
        let Some(i) = self.used.iter().position(|u| u.1 == 0) else { return false };
        if units == 0 || base >= UPM_UNITS { return false; }
        self.used[i] = (base, units.min(UPM_UNITS - base), handle);
        if handle < UPM_HANDLES { self.handles |= 1 << handle; }
        true
    }
    /// First fit; `Some((base, handle))`.
    pub fn alloc(&mut self, units: u32) -> Option<(u32, u32)> {
        if units == 0 || units > UPM_UNITS { return None; }
        let slot = self.used.iter().position(|u| u.1 == 0)?;
        let handle = (0..UPM_HANDLES).find(|h| self.handles & (1 << h) == 0)?;
        let mut at = 0;
        'next: while at + units <= UPM_UNITS {
            for u in self.used.iter().filter(|u| u.1 != 0) {
                if at < u.0 + u.1 && u.0 < at + units { at = u.0 + u.1; continue 'next; }
            }
            self.used[slot] = (at, units, handle);
            self.handles |= 1 << handle;
            return Some((at, handle));
        }
        None
    }
    pub fn free(&mut self, base: u32, handle: u32) {
        for u in self.used.iter_mut() {
            if u.0 == base && u.2 == handle && u.1 != 0 { *u = (0, 0, 0); if handle < UPM_HANDLES { self.handles &= !(1 << handle); } }
        }
    }
    pub fn used_units(&self) -> u32 { self.used.iter().map(|u| u.1).sum() }
}
