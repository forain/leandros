//! Display-list walking, building and allocation for `pi_kms` (pure, host-tested).
//!
//! Gen-6 plane layout (Linux `vc6_plane_mode_set`): CTL0, POS0, CTL2, [POS1 when scaled], POS2,
//! POS3 (context), then PTR0/PTR1/PTR2 per pixel plane, then any scaler/CSC words. CTL0.NEXT is
//! the plane's word count. A list ends with a CTL0 that has END set.

use super::regs::*;

/// Planes recorded per list; the firmware uses one, Linux composes at most a handful.
pub const MAX_PLANES: usize = 8;
/// The most words walked per list (guards a corrupt list).
pub const MAX_WORDS: usize = 256;
/// Words of a unity linear single-pixel-plane entry: CTL0 POS0 CTL2 POS2 POS3 PTR0 PTR1 PTR2.
pub const PLANE_WORDS: usize = 8;

/// One plane of a walked list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlaneInfo {
    /// Word offset of its CTL0 inside the list.
    pub at: usize,
    pub words: usize,
    pub ctl0: u32,
    pub unity: bool,
    pub linear: bool,
    /// UPM base / handle / buffer-size code from PTR0 (0 for unity RGB linear planes).
    pub upm_base: u32,
    pub upm_handle: u32,
    pub upm_size: u32,
    pub phys: u64,
    pub pitch: u32,
    pub src_w: u32,
    pub src_h: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListInfo {
    pub planes: [PlaneInfo; MAX_PLANES],
    pub n: usize,
    /// Words from the list head through the END word.
    pub total: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WalkError { NoEnd, TooManyPlanes, BadNext, Invalid }

/// Walk a list starting at `words[0]` (`words` is a snapshot of dlist RAM from the head).
pub fn walk(words: &[u32]) -> Result<ListInfo, WalkError> {
    let mut li = ListInfo { planes: [PlaneInfo::default(); MAX_PLANES], n: 0, total: 0 };
    let mut at = 0usize;
    loop {
        let c0 = *words.get(at).ok_or(WalkError::NoEnd)?;
        if c0 & CTL0_END != 0 { li.total = at + 1; return Ok(li); }
        if c0 & CTL0_VALID == 0 {
            // Measured: after the firmware's plane comes a not-valid entry (0x20000000, NEXT 32)
            // instead of END, then free-space padding. Whatever follows a valid plane is the
            // firmware's tail; stop there (it is never copied into our lists).
            if li.n > 0 { li.total = at; return Ok(li); }
            return Err(WalkError::Invalid);
        }
        let next = ((c0 & CTL0_NEXT_MASK) >> CTL0_NEXT_SHIFT) as usize;
        if next < PLANE_WORDS || at + next >= words.len().min(MAX_WORDS) { return Err(WalkError::BadNext); }
        if li.n == MAX_PLANES { return Err(WalkError::TooManyPlanes); }
        let unity = c0 & CTL0_UNITY != 0;
        let mut p = PlaneInfo { at, words: next, ctl0: c0, unity, linear: c0 & CTL0_ADDR_MODE_MASK == 0, ..Default::default() };
        // Unity RGB plane: POS2 is the 4th word, PTR0..2 are the last three of the entry's first
        // pixel plane. A non-unity plane inserts POS1 (and scaler words), so only the unity
        // single-plane form is decoded further.
        if unity && next >= PLANE_WORDS {
            let w = &words[at..at + next];
            p.src_w = (w[3] & 0x1fff) + 1;
            p.src_h = ((w[3] >> 16) & 0x1fff) + 1;
            p.upm_base = (w[5] & PTR0_UPM_BASE_MASK) >> PTR0_UPM_BASE_SHIFT;
            p.upm_handle = (w[5] & PTR0_UPM_HANDLE_MASK) >> PTR0_UPM_HANDLE_SHIFT;
            p.upm_size = (w[5] & PTR0_UPM_SIZE_MASK) >> PTR0_UPM_SIZE_SHIFT;
            p.phys = (((w[5] & PTR0_UPPER_ADDR_MASK) as u64) << 32) | w[6] as u64;
            p.pitch = w[7] & PTR2_PITCH_MASK;
        }
        li.planes[li.n] = p;
        li.n += 1;
        at += next;
    }
}

/// The plane `pi_kms` re-points: the list's first entry (lowest z), when it is unity, linear and
/// valid with a nonzero address and a pitch that covers its rows (XRGB8888: 4 bytes per pixel).
/// Further entries (the firmware may leave padding or extra planes) are not carried over, as
/// `hvs_plane` did.
pub fn primary_of(li: &ListInfo) -> Option<PlaneInfo> {
    if li.n < 1 { return None; }
    let p = li.planes[0];
    if !p.unity || !p.linear || p.words < PLANE_WORDS || p.phys == 0 || p.pitch < p.src_w * 4 { return None; }
    Some(p)
}

/// The list showing the BO at `phys`/`pitch`, from the firmware plane words `fw`: a fresh context
/// word, the 40-bit address and the pitch replaced, then END. Everything else (format, size,
/// position, alpha) is the firmware's.
pub fn build_primary(fw: &[u32; PLANE_WORDS], phys: u64, pitch: u32) -> [u32; PLANE_WORDS + 1] {
    let mut l = [0u32; PLANE_WORDS + 1];
    l[..PLANE_WORDS].copy_from_slice(fw);
    l[0] = (l[0] & !CTL0_NEXT_MASK) | ((PLANE_WORDS as u32) << CTL0_NEXT_SHIFT);
    l[4] = POS3_CONTEXT;
    l[5] = (l[5] & !PTR0_UPPER_ADDR_MASK) | ((phys >> 32) as u32 & PTR0_UPPER_ADDR_MASK);
    l[6] = phys as u32;
    l[7] = (l[7] & !PTR2_PITCH_MASK) | (pitch & PTR2_PITCH_MASK);
    l[PLANE_WORDS] = CTL0_END;
    l
}

/// Like `build_primary` for a BO window of `w`x`h` pixels (unity, top-left): POS2 carries the
/// BO size so a BO smaller or larger than the firmware plane (after a modeset to another size)
/// is shown 1:1; the channel clips what lies outside the mode.
pub fn build_primary_sized(fw: &[u32; PLANE_WORDS], phys: u64, pitch: u32, w: u32, h: u32) -> [u32; PLANE_WORDS + 1] {
    let mut l = build_primary(fw, phys, pitch);
    l[3] = ((h.saturating_sub(1) & 0x1fff) << 16) | (w.saturating_sub(1) & 0x1fff);
    l
}

/// May a BO window of any size be scanned out unscaled at the top-left of the channel? (phase B:
/// the mode no longer equals the firmware plane.) Same address / pitch rules as `bo_matches`.
pub fn bo_fits(w: u32, h: u32, phys: u64, pitch: u32) -> bool {
    w >= 1 && h >= 1 && w <= 8192 && h <= 8192
        && phys != 0 && phys & 0xf == 0 && phys >> 40 == 0
        && pitch >= w * 4 && pitch & 3 == 0 && pitch <= PTR2_PITCH_MASK
}

/// May a BO window be scanned out by `fw` as is? Same size as the firmware plane, 16-byte aligned
/// linear layout within the 40-bit address / 17-bit pitch reach of the plane words.
pub fn bo_matches(fw: &PlaneInfo, w: u32, h: u32, phys: u64, pitch: u32) -> bool {
    w == fw.src_w && h == fw.src_h && phys != 0 && phys & 0xf == 0 && phys >> 40 == 0
        && pitch >= w * 4 && pitch & 3 == 0 && pitch <= PTR2_PITCH_MASK
}

/// Is this 9-word window one of OUR lists (or `hvs_plane`'s): a valid unity plane entry of
/// exactly 8 words followed by END? (POS3 is not compared: the HVS overwrites that context word
/// while it scans the list; measured 0x80000437 where we wrote 0xc0c0c0c0.) Such lists left in dlist RAM by an
/// earlier kernel that did not clean up are reclaimed at init (the firmware's own plane has a
/// different context word and a 32-word entry, so it never matches).
pub fn is_our_list(w: &[u32; PLANE_WORDS + 1]) -> bool {
    w[0] & (CTL0_VALID | CTL0_END | CTL0_UNITY) == CTL0_VALID | CTL0_UNITY
        && (w[0] & CTL0_NEXT_MASK) >> CTL0_NEXT_SHIFT == PLANE_WORDS as u32
        && w[8] == CTL0_END
}

/// Is a dlist RAM region unused (the firmware's free pattern, or zeros)?
pub fn region_free(words: &[u32]) -> bool { words.iter().all(|&x| x == DLIST_FREE || x == 0) }

/// First-fit allocator for display lists inside `[lo, hi)` words of dlist RAM. A list is freed by
/// the caller only after `DL.LACT` moved past it and one more vblank (`Stale`).
pub struct DlistAlloc<const N: usize> {
    lo: usize,
    hi: usize,
    used: [(usize, usize); N],
}

impl<const N: usize> DlistAlloc<N> {
    pub const fn new(lo: usize, hi: usize) -> Self { DlistAlloc { lo, hi, used: [(0, 0); N] } }
    pub fn used_words(&self) -> usize { self.used.iter().map(|u| u.1).sum() }
    /// Reserve `len` words, 8-word aligned; `free_ok(at, len)` confirms the RAM there is unused.
    pub fn alloc(&mut self, len: usize, mut free_ok: impl FnMut(usize, usize) -> bool) -> Option<usize> {
        let slot = self.used.iter().position(|u| u.1 == 0)?;
        let mut at = (self.lo + 7) & !7;
        while at + len <= self.hi {
            let clash = self.used.iter().find(|u| u.1 != 0 && at < u.0 + u.1 && u.0 < at + len);
            if let Some(u) = clash { at = (u.0 + u.1 + 7) & !7; continue; }
            if free_ok(at, len) { self.used[slot] = (at, len); return Some(at); }
            at += 8;
        }
        None
    }
    pub fn free(&mut self, at: usize) {
        for u in self.used.iter_mut() { if u.0 == at && u.1 != 0 { *u = (0, 0); } }
    }
    pub fn is_allocated(&self, at: usize) -> bool { self.used.iter().any(|u| u.0 == at && u.1 != 0) }
}
