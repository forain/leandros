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
//! An overlay may also show a 2-plane YUV buffer (`Fb::yuv`): its entry is `yuv.rs`'s 19 words and
//! needs a second UPM block (CbCr), line-buffer memory (LBM) and the PPF filter kernel.

use super::regs::*;
use crate::fx16::Fx16;
use super::yuv;

/// Words of one unity plane entry.
pub const WORDS: usize = 8;
/// Overlay planes per CRTC (zpos 1..=2); the cursor is the top plane.
pub const OVERLAYS: usize = 2;
/// Overlays + the cursor.
pub const SLOTS: usize = OVERLAYS + 1;
/// Slot index of the cursor.
pub const CURSOR: usize = OVERLAYS;
/// Most words of one plane entry (a YUV overlay).
pub const ENTRY_MAX: usize = yuv::BODY_WORDS;
/// Longest list: the primary, every overlay as YUV, the cursor, END.
pub const LIST_MAX: usize = WORDS + ENTRY_MAX * OVERLAYS + WORDS + 1;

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
    /// A 2-plane YUV buffer; `phys` is then its luma plane and `pitch` / `argb` are not used.
    pub yuv: Option<yuv::Fb>,
}

/// One plane's requested state: source rectangle (x, y, w, h), CRTC rectangle, alpha (16 bit, 0xffff
/// opaque), blend 0 premultiplied / 1 coverage / 2 none (Linux values).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Req {
    pub fb: Fb,
    pub src: [Fx16; 4],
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
    /// No UPM space or handle left for the plane's fetch buffer.
    NoUpm,
    /// No line-buffer memory left for a YUV plane, or no filter kernel loaded (YUV planes off).
    NoLbm,
}

/// A plane after clipping to the CRTC: visible rectangle and the address of its first pixel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Placed {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub phys: u64,
    /// First visible source pixel inside the framebuffer.
    pub src_x: u32,
    pub src_y: u32,
}

/// Validate `r` and clip it to a `cw` x `ch` CRTC. `Ok(None)`: entirely off screen (no entry).
pub fn place(r: &Req, cw: u32, ch: u32) -> Result<Option<Placed>, PlaneErr> {
    let f = &r.fb;
    if f.phys == 0 || f.phys & 3 != 0 || f.phys >> 40 != 0 { return Err(PlaneErr::BadAddress); }
    if f.yuv.is_none() && (f.pitch < 4 || f.pitch & 3 != 0 || f.pitch > PTR2_PITCH_MASK) {
        return Err(PlaneErr::BadAddress);
    }
    // Linux filters a sub-pixel source with the scaler, which is not programmed here: refused, the client composes.
    let [Some(sx), Some(sy), Some(sw), Some(sh)] = r.src.map(Fx16::whole) else { return Err(PlaneErr::Fractional) };
    if sw == 0 || sh == 0 || r.w == 0 || r.h == 0 { return Ok(None); }
    if sw != r.w || sh != r.h { return Err(PlaneErr::Scaled); }
    if sw > POS_MASK + 1 || sh > POS_MASK + 1 { return Err(PlaneErr::TooBig); }
    if sx.checked_add(sw).map_or(true, |e| e > f.w) || sy.checked_add(sh).map_or(true, |e| e > f.h) { return Err(PlaneErr::OutsideFb); }
    if f.yuv.is_none() && f.pitch < f.w * 4 { return Err(PlaneErr::BadAddress); }
    let (x0, y0) = (r.x as i64, r.y as i64);
    let (x1, y1) = (x0 + r.w as i64, y0 + r.h as i64);
    let (cx0, cy0, cx1, cy1) = (x0.max(0), y0.max(0), x1.min(cw as i64), y1.min(ch as i64));
    if cx0 >= cx1 || cy0 >= cy1 { return Ok(None); }
    let (left, top) = ((cx0 - x0) as u64, (cy0 - y0) as u64);
    // A YUV entry computes its own plane addresses (tiled layouts) from the source origin.
    let phys = if f.yuv.is_some() { f.phys } else { f.phys + (sy as u64 + top) * f.pitch as u64 + (sx as u64 + left) * 4 };
    Ok(Some(Placed { x: cx0 as u32, y: cy0 as u32, w: (cx1 - cx0) as u32, h: (cy1 - cy0) as u32, phys,
        src_x: sx + left as u32, src_y: sy + top as u32 }))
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

/// One plane's entry words, whatever its length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry { words: [u32; ENTRY_MAX], len: usize }

impl Entry {
    fn of(w: &[u32]) -> Entry {
        let mut e = Entry { words: [0; ENTRY_MAX], len: w.len() };
        e.words[..w.len()].copy_from_slice(w);
        e
    }
    pub fn as_slice(&self) -> &[u32] { &self.words[..self.len] }
}

/// The entry of a YUV plane. Colour: BT.709 limited range, the default of Linux vc4's
/// COLOR_ENCODING / COLOR_RANGE plane properties (which are not offered here).
fn encode_yuv(r: &Req, fb: &yuv::Fb, p: &Placed, a: &yuv::Alloc) -> Result<Entry, PlaneErr> {
    let q = yuv::Req {
        fb: *fb, src_x: p.src_x, src_y: p.src_y, w: p.w, h: p.h, x: p.x, y: p.y, alpha: r.alpha, blend: r.blend,
        enc: yuv::Encoding::Bt709, range: yuv::Range::Limited, plane_end: false,
    };
    yuv::encode(&q, a).map(|e| Entry::of(e.as_slice()))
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
    build_list_ordered(out, primary, &planes.map(|p| p.map(|w| Entry::of(&w))), &[0, 1, CURSOR])
}

/// The cursor's zpos: always on top, not changeable.
pub const CURSOR_ZPOS: u32 = 255;

/// Stacking order of the slots, bottom first: overlays by (zpos, index), the cursor last.
pub fn stack_order(zpos: &[u32; SLOTS]) -> [usize; SLOTS] {
    let mut o = [0, 1, CURSOR];
    if zpos[1] < zpos[0] { o.swap(0, 1); }
    o
}

/// `build_list` with the planes entered in `order`.
pub fn build_list_ordered(out: &mut [u32; LIST_MAX], primary: &[u32; WORDS], planes: &[Option<Entry>; SLOTS], order: &[usize; SLOTS]) -> (usize, [Option<usize>; SLOTS]) {
    let mut at = 0;
    let mut offs = [None; SLOTS];
    out[..WORDS].copy_from_slice(primary);
    at += WORDS;
    for &i in order.iter() {
        if let Some(w) = &planes[i] {
            out[at..at + w.len].copy_from_slice(w.as_slice());
            offs[i] = Some(at);
            at += w.len;
        }
    }
    out[at] = CTL0_END;
    (at + 1, offs)
}

/// Length of one of OUR lists at `words[0]` (a chain of valid unity entries of 8 words, or 19 for a YUV plane, then END), for
/// reclaiming lists an earlier kernel left behind. POS3 is not compared (the HVS rewrites it).
pub fn our_list_len(words: &[u32]) -> Option<usize> {
    let mut at = 0;
    let mut n = 0;
    loop {
        let c = *words.get(at)?;
        if c == CTL0_END { return if n > 0 { Some(at + 1) } else { None }; }
        if c & (CTL0_VALID | CTL0_END | CTL0_UNITY) != CTL0_VALID | CTL0_UNITY
        { return None; }
        let next = ((c & CTL0_NEXT_MASK) >> CTL0_NEXT_SHIFT) as usize;
        if next != WORDS && !(n > 0 && next == ENTRY_MAX) { return None; }
        at += next;
        n += 1;
        if n > 1 + SLOTS { return None; }
    }
}

/// LBM lines of the 2712-D HVS (Linux `vc4_hvs_alloc`).
pub const LBM_LINES: u32 = 1024;
/// The "handle" of an LBM block, so that UPM and LBM blocks share the release path.
pub const LBM_HANDLE: u32 = 0xff;

/// UPM allocator: 1024 units of 256 bytes, 32 handles (PTR0 handle field 0..31). It also owns the
/// HVS's other per-plane memory: the line buffers (LBM) of the YUV planes of every CRTC, and the
/// place of the PPF filter kernel in dlist RAM (`None`: YUV planes are off).
#[derive(Clone, Copy, Debug)]
pub struct UpmAlloc {
    used: [(u32, u32, u32); 34],
    handles: u32,
    lbm: [(u32, u32); 12],
    pub kernel: Option<u32>,
}

impl UpmAlloc {
    pub const fn new() -> Self { UpmAlloc { used: [(0, 0, 0); 34], handles: 0, lbm: [(0, 0); 12], kernel: None } }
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
    /// First fit of `lines` LBM lines; `Some((base, LBM_HANDLE))`.
    pub fn alloc_lbm(&mut self, lines: u32) -> Option<(u32, u32)> {
        if lines == 0 || lines > LBM_LINES { return None; }
        let slot = self.lbm.iter().position(|u| u.1 == 0)?;
        let mut at = 0;
        while at + lines <= LBM_LINES {
            match self.lbm.iter().find(|u| u.1 != 0 && at < u.0 + u.1 && u.0 < at + lines) {
                Some(u) => at = u.0 + u.1,
                None => { self.lbm[slot] = (at, lines); return Some((at, LBM_HANDLE)); }
            }
        }
        None
    }
    /// Free a UPM block, or an LBM block (`handle` = `LBM_HANDLE`).
    pub fn free(&mut self, base: u32, handle: u32) {
        if handle == LBM_HANDLE {
            for u in self.lbm.iter_mut() { if u.0 == base && u.1 != 0 { *u = (0, 0); } }
            return;
        }
        for u in self.used.iter_mut() {
            if u.0 == base && u.2 == handle && u.1 != 0 { *u = (0, 0, 0); if handle < UPM_HANDLES { self.handles &= !(1 << handle); } }
        }
    }
    pub fn used_units(&self) -> u32 { self.used.iter().map(|u| u.1).sum() }
    pub fn used_lbm(&self) -> u32 { self.lbm.iter().map(|u| u.1).sum() }
}

/// A block of HVS memory a slot holds: (base, units, handle).
pub type Block = (u32, u32, u32);

/// `slot`'s block of at least `units`: kept when big enough, else handed to `retire` and replaced.
fn ensure(slot: &mut Option<Block>, units: u32, retire: &mut dyn FnMut(u32, u32), alloc: impl FnOnce(u32) -> Option<(u32, u32)>) -> Option<(u32, u32)> {
    if let Some((b, u, h)) = *slot {
        if u >= units { return Some((b, h)); }
        retire(b, h);
        *slot = None;
    }
    let (b, h) = alloc(units)?;
    *slot = Some((b, units, h));
    Some((b, h))
}

/// `possible_crtcs` of the overlay / cursor planes of CRTC index `crtc` (0 = A / HDMI0, 1 = B / HDMI1):
/// each CRTC owns its planes, so the mask is that CRTC's bit.
pub const fn plane_possible_crtcs(crtc: usize) -> u32 { 1 << crtc }

/// One CRTC's overlay + cursor planes: requests, the BO behind each and its UPM block
/// `(base units, units, handle)`. The UPM allocator is shared by every CRTC on the HVS.
#[derive(Clone, Copy, Debug)]
pub struct SlotSet {
    pub req: [Option<Req>; SLOTS],
    pub obj: [u32; SLOTS],
    pub upm: [Option<Block>; SLOTS],
    /// YUV overlays only: the CbCr plane's UPM block and the line buffers.
    pub upm_c: [Option<Block>; SLOTS],
    pub lbm: [Option<Block>; SLOTS],
    /// Stacking value per slot (overlays changeable, the cursor fixed at `CURSOR_ZPOS`).
    pub zpos: [u32; SLOTS],
}

/// What one commit asks of the overlay planes, kept apart from the slots until the list that also shows the
/// commit's primary is written: planes and primary change in the same frame.
#[derive(Clone, Copy, Debug)]
pub struct Staged {
    /// Per overlay: untouched, or hide (`None`) / show (BO, request).
    plane: [Option<Option<(u32, Req)>>; OVERLAYS],
    zpos: [Option<u32>; OVERLAYS],
}

impl Staged {
    pub const fn new() -> Self { Staged { plane: [None; OVERLAYS], zpos: [None; OVERLAYS] } }
    /// Overlay `i` of the commit; `zpos` None keeps its stacking value.
    pub fn set(&mut self, i: usize, plane: Option<(u32, Req)>, zpos: Option<u32>) {
        self.plane[i] = Some(plane);
        self.zpos[i] = zpos.map(|z| z.min(CURSOR_ZPOS - 1));
    }
    /// Nothing staged that changes the picture.
    pub fn is_empty(&self) -> bool { self.plane.iter().all(|p| p.is_none()) && self.zpos.iter().all(|z| z.is_none()) }
}

/// The requests of the slots before `SlotSet::apply`.
#[derive(Clone, Copy, Debug)]
pub struct Saved { req: [Option<Req>; SLOTS], obj: [u32; SLOTS], zpos: [u32; SLOTS] }

/// A composed list: words, per-plane entry offsets, the BO of every plane that made it in, and the
/// cursor entry (offset of its CTL0 in `out`, placement).
pub struct Composed {
    pub out: [u32; LIST_MAX],
    pub len: usize,
    pub offs: [Option<usize>; SLOTS],
    pub ov: [u32; SLOTS],
    pub cursor: Option<(usize, Placed)>,
    /// A visible plane was left out for want of HVS memory.
    pub no_mem: bool,
}

impl SlotSet {
    pub const fn new() -> Self { SlotSet { req: [None; SLOTS], obj: [0; SLOTS], upm: [None; SLOTS], upm_c: [None; SLOTS], lbm: [None; SLOTS], zpos: [1, 2, CURSOR_ZPOS] } }

    /// Slot `i`'s UPM block for a plane of `pitch`; a block too small is handed to `retire` (still
    /// allocated: the HVS may fetch from it until the old list is gone) and replaced.
    pub fn ensure_upm(&mut self, i: usize, pitch: u32, alloc: &mut UpmAlloc, retire: &mut dyn FnMut(u32, u32)) -> Option<(u32, u32)> {
        ensure(&mut self.upm[i], upm_units(pitch, 0), retire, |u| alloc.alloc(u))
    }

    /// The HVS memory of a YUV plane `src_w` pixels wide in slot `i` (one UPM block per pixel plane,
    /// the line buffers), and the filter kernel. What was obtained before a refusal stays with the slot.
    fn ensure_yuv(&mut self, i: usize, fb: &yuv::Fb, src_w: u32, alloc: &mut UpmAlloc, retire: &mut dyn FnMut(u32, u32)) -> Result<yuv::Alloc, PlaneErr> {
        let kernel = alloc.kernel.ok_or(PlaneErr::NoLbm)?;
        let y = ensure(&mut self.upm[i], yuv::upm_units(fb, 0, 0), retire, |u| alloc.alloc(u)).ok_or(PlaneErr::NoUpm)?;
        let c = ensure(&mut self.upm_c[i], yuv::upm_units(fb, 1, 0), retire, |u| alloc.alloc(u)).ok_or(PlaneErr::NoUpm)?;
        let l = ensure(&mut self.lbm[i], yuv::lbm_lines(src_w), retire, |u| alloc.alloc_lbm(u)).ok_or(PlaneErr::NoLbm)?;
        Ok(yuv::Alloc { upm_base: [y.0, c.0], upm_handle: [y.1, c.1], upm_lines: 0, lbm_base: l.0, kernel })
    }

    /// Every block the slots hold (the CRTC goes down: free them all).
    pub fn blocks(&self) -> impl Iterator<Item = Block> + '_ {
        self.upm.iter().chain(self.upm_c.iter()).chain(self.lbm.iter()).flatten().copied()
    }

    /// Hide slot `i`: its request goes, its blocks (up to three) are handed to `retire`.
    pub fn hide(&mut self, i: usize, retire: &mut dyn FnMut(u32, u32)) {
        self.req[i] = None;
        self.obj[i] = 0;
        for s in [&mut self.upm[i], &mut self.upm_c[i], &mut self.lbm[i]] {
            if let Some((b, _, h)) = s.take() { retire(b, h); }
        }
    }

    /// Take a commit's overlay planes over. Returns the requests they replace (for `undo`) and whether the
    /// picture changes: hiding a hidden plane or restacking one does not.
    pub fn apply(&mut self, st: &Staged, retire: &mut dyn FnMut(u32, u32)) -> (Saved, bool) {
        let old = Saved { req: self.req, obj: self.obj, zpos: self.zpos };
        let mut changed = false;
        for i in 0..OVERLAYS {
            if let Some(z) = st.zpos[i] { self.zpos[i] = z; }
            match st.plane[i] {
                None => {}
                Some(Some((obj, r))) => { self.req[i] = Some(r); self.obj[i] = obj; changed = true; }
                Some(None) => if self.req[i].is_some() { self.hide(i, retire); changed = true; },
            }
        }
        (old, changed)
    }

    /// The list for `apply` could not be shown: the overlays as they were (their HVS memory is obtained again
    /// by the next list). The cursor slot is not part of a commit's overlays and stays.
    pub fn undo(&mut self, old: &Saved) {
        self.req[..OVERLAYS].copy_from_slice(&old.req[..OVERLAYS]);
        self.obj[..OVERLAYS].copy_from_slice(&old.obj[..OVERLAYS]);
        self.zpos[..OVERLAYS].copy_from_slice(&old.zpos[..OVERLAYS]);
    }

    /// Atomic check of a request for slot `i` on a `cw` x `ch` CRTC against the current UPM state;
    /// allocates nothing.
    pub fn check(&self, i: usize, r: &Req, cw: u32, ch: u32, alloc: &UpmAlloc) -> Result<(), PlaneErr> {
        let Some(pl) = place(r, cw, ch)? else { return Ok(()) };
        if let Some(y) = &r.fb.yuv {
            if i == CURSOR { return Err(PlaneErr::BadAddress); }
            let (mut s, mut t) = (*self, *alloc);
            let a = s.ensure_yuv(i, y, r.w, &mut t, &mut |_, _| {})?;
            return encode_yuv(r, y, &pl, &a).map(|_| ());
        }
        let units = upm_units(r.fb.pitch, 0);
        if self.upm[i].map_or(false, |u| u.1 >= units) { return Ok(()); }
        let mut t = *alloc;
        if t.alloc(units).is_none() { return Err(PlaneErr::NoUpm); }
        Ok(())
    }

    /// Compose the list for `primary` plus every visible slot. `take(slot, obj)` pins a plane's BO
    /// (false: the plane is left out); a plane without UPM space is left out too.
    pub fn compose(&mut self, primary: &[u32; WORDS], cw: u32, ch: u32, alloc: &mut UpmAlloc,
                   retire: &mut dyn FnMut(u32, u32), take: &mut dyn FnMut(usize, u32) -> bool) -> Composed {
        let mut words: [Option<Entry>; SLOTS] = [None; SLOTS];
        let mut no_mem = false;
        let mut ov = [0u32; SLOTS];
        let mut placed_cursor = None;
        for i in 0..SLOTS {
            let Some(req) = self.req[i] else { continue };
            let Some(pl) = place(&req, cw, ch).ok().flatten() else { continue };
            let entry = if let Some(y) = &req.fb.yuv {
                let Ok(a) = self.ensure_yuv(i, y, req.w, alloc, retire) else { no_mem = true; continue };
                let Ok(e) = encode_yuv(&req, y, &pl, &a) else { continue };
                e
            } else {
                // The slot showed YUV before: that memory is not needed any more.
                for s in [&mut self.upm_c[i], &mut self.lbm[i]] { if let Some((b, _, h)) = s.take() { retire(b, h); } }
                let Some((base, handle)) = self.ensure_upm(i, req.fb.pitch, alloc, retire) else { no_mem = true; continue };
                Entry::of(&encode(&req, &pl, base, handle))
            };
            let o = self.obj[i];
            if o != 0 && !take(i, o) { continue; }
            ov[i] = o;
            words[i] = Some(entry);
            if i == CURSOR { placed_cursor = Some(pl); }
        }
        let mut out = [0u32; LIST_MAX];
        let (len, offs) = build_list_ordered(&mut out, primary, &words, &stack_order(&self.zpos));
        let cursor = match (offs[CURSOR], placed_cursor) { (Some(o), Some(pl)) => Some((o, pl)), _ => None };
        Composed { out, len, offs, ov, cursor, no_mem }
    }
}
