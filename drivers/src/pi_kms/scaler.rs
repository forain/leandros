//! The HVS6 scaler words of a plane entry (pure, host-tested), after Linux `vc4_get_scaling_mode`,
//! `vc4_write_ppf`, `vc4_write_tpz` and `__vc6_lbm_size` (rpi-6.12.y).
//!
//! Each direction of each channel is unscaled, goes through the polyphase filter (PPF: enlarging, and
//! shrinking down to two thirds) or the trapezoidal one (TPZ: shrinking further). A source position or
//! size with a fraction only means something to a filter: an unscaled direction drops the fraction.

const PPF_AGC: u32 = 1 << 30;
const PPF_SCALE_SHIFT: u32 = 8;
const PPF_IPHASE_MASK: u32 = 0x7f;
const PPF_KERNEL_MASK: u32 = 0x3fff;
const PHASE_BITS: i32 = 6;
const CONTEXT: u32 = 0xc0c0_c0c0;
/// TPZ0.SCALE is 21 bits wide, 16 of them the fraction.
const TPZ_SCALE_BITS: u32 = 21;

/// Most words an entry can take: six position words, two buffer pointers of three words, the LBM base,
/// 9 words of filter parameters, four kernel pointers, and the optional END.
pub const MAX_WORDS: usize = 27;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode { None, Ppf, Tpz }

/// `src` in 16.16 pixels to `dst` pixels.
fn mode(src: u32, dst: u32) -> Mode {
    if dst == src >> 16 { Mode::None }
    else if src <= 1 << 16 { Mode::Tpz }
    else if 3 * dst as u64 >= 2 * (src >> 16) as u64 { Mode::Ppf }
    else { Mode::Tpz }
}

/// One direction of a plane, clipped: where the source starts and how much of it is shown (16.16
/// pixels), on how many pixels of the screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Axis { pub pos: u32, pub len: u32, pub dst: u32 }

impl Axis {
    /// `None`: shrunk by more than the scaler's registers can say.
    pub fn new(pos: u32, len: u32, dst: u32) -> Option<Axis> {
        if dst == 0 || len == 0 || (len / dst) >> TPZ_SCALE_BITS != 0 { return None; }
        if mode(len, dst) == Mode::None { return Some(Axis { pos: pos & !0xffff, len: dst << 16, dst }); }
        Some(Axis { pos, len, dst })
    }
    /// Unscaled, from pixel `pos`.
    pub const fn unity(pos: u32, dst: u32) -> Axis { Axis { pos: pos << 16, len: dst << 16, dst } }
    pub fn mode(&self) -> Mode { mode(self.len, self.dst) }
    /// The first source pixel.
    pub fn first(&self) -> u32 { self.pos >> 16 }
    /// Source pixels touched, the ones only partly shown at both ends included.
    pub fn pixels(&self) -> u32 { ((self.pos as u64 + self.len as u64 + 0xffff) >> 16) as u32 - self.first() }
    /// The CbCr channel of a 4:2:0 plane: half the source. It is always filtered, unscaled ones too.
    /// The position stays in luma pixels, as the phase calculation wants it.
    pub fn chroma(&self) -> Channel {
        let len = self.len / 2;
        let m = match mode(len, self.dst) { Mode::None => Mode::Ppf, m => m };
        Channel { pos: self.pos, len, dst: self.dst, mode: m, half: true }
    }
    /// The luma or RGB channel.
    pub fn full(&self) -> Channel { Channel { pos: self.pos, len: self.len, dst: self.dst, mode: self.mode(), half: false } }
}

/// One direction of one channel, as its filter words need it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Channel { pos: u32, len: u32, dst: u32, pub mode: Mode, half: bool }

/// The part of `[src, src + len)` (16.16) shown on `[at, at + dst)` that stays inside `0..limit`, with its
/// place there (Linux `drm_rect_clip_scaled`: rounding never turns enlarging into shrinking). `flip`: the
/// source runs the other way, so what is cut at the start of the screen is its end. `None`: nothing is left.
pub fn clip(src: u32, len: u32, at: i32, dst: u32, limit: u32, flip: bool) -> Option<(u32, u32, u32, u32)> {
    let (start, end) = (at as i64, at as i64 + dst as i64);
    let head = (-start).clamp(0, dst as i64) as u32;
    let tail = (end - limit as i64).clamp(0, dst as i64) as u32;
    if dst == 0 || head as u64 + tail as u64 >= dst as u64 { return None; }
    let keep = |len: u32, dst: u32, cut: u32| -> u32 {
        let t = len as u64 * (dst - cut) as u64;
        if (len as u64) < (dst as u64) << 16 { t.div_ceil(dst as u64) as u32 } else { (t / dst as u64) as u32 }
    };
    let (mut src, mut len, mut dst) = (src, len, dst);
    for (cut, at_start) in [(head, true), (tail, false)] {
        if cut == 0 { continue; }
        let n = keep(len, dst, cut);
        if at_start != flip { src += len - n; }
        len = n;
        dst -= cut;
    }
    if len == 0 { return None; }
    Some((src, len, (start + head as i64) as u32, dst))
}

/// CTL0's SCLn_MODE value (Linux `vc4_get_scl_field`).
pub fn scl_field(h: Mode, v: Mode) -> u32 {
    match (h, v) {
        (Mode::Ppf, Mode::Ppf) => 0,
        (Mode::Tpz, Mode::Ppf) => 1,
        (Mode::Ppf, Mode::Tpz) => 2,
        (Mode::Tpz, Mode::Tpz) => 3,
        (Mode::Ppf, Mode::None) => 4,
        (Mode::None, Mode::Ppf) => 5,
        (Mode::None, Mode::Tpz) => 6,
        (Mode::Tpz, Mode::None) => 7,
        (Mode::None, Mode::None) => 0,
    }
}

/// What a SCLn_MODE value of a scaled channel stands for.
fn scl_modes(f: u32) -> (Mode, Mode) {
    match f & 7 {
        0 => (Mode::Ppf, Mode::Ppf),
        1 => (Mode::Tpz, Mode::Ppf),
        2 => (Mode::Ppf, Mode::Tpz),
        3 => (Mode::Tpz, Mode::Tpz),
        4 => (Mode::Ppf, Mode::None),
        5 => (Mode::None, Mode::Ppf),
        6 => (Mode::None, Mode::Tpz),
        _ => (Mode::Tpz, Mode::None),
    }
}

/// Words behind the buffer pointers of an entry whose channels have these SCLn_MODE values (`None`: the
/// channel is not scaled): LBM base, filter parameters, kernel pointers.
pub fn tail_words(channels: [Option<u32>; 2]) -> usize {
    let (mut n, mut ppf, mut lbm) = (0, false, false);
    for (h, v) in channels.into_iter().flatten().map(scl_modes) {
        n += match h { Mode::None => 0, Mode::Ppf => 1, Mode::Tpz => 2 };
        n += match v { Mode::None => 0, Mode::Ppf => 2, Mode::Tpz => 3 };
        ppf |= h == Mode::Ppf || v == Mode::Ppf;
        lbm |= v != Mode::None;
    }
    n + lbm as usize + if ppf { 4 } else { 0 }
}

/// LBM lines a channel needs: `width` source pixels of the plane, `components` per pixel, `hsub` 2 for a
/// 4:2:0 plane. A channel that is not scaled vertically needs none.
pub fn lbm_lines(width: u32, vertical: Mode, components: u32, hsub: u32) -> u32 {
    let words = match vertical { Mode::None => return 0, Mode::Ppf => 4, Mode::Tpz => 2 };
    ((width / hsub).max(1).next_multiple_of(4) * words * components).div_ceil(128 / hsub)
}

/// An entry being written.
pub struct Words { pub w: [u32; MAX_WORDS], pub n: usize }

impl Words {
    pub fn new() -> Words { Words { w: [0; MAX_WORDS], n: 0 } }
    pub fn push(&mut self, v: u32) -> usize { self.w[self.n] = v; self.n += 1; self.n - 1 }

    fn ppf(&mut self, c: &Channel) {
        let mut scale = c.len / c.dst;
        // The filter starts half a pixel before the first one; a quarter (of a luma pixel) for CbCr.
        let offset = if c.half {
            ((c.pos & 0x1ffff) >> (16 - PHASE_BITS) >> 1) as i32 - ((1 << PHASE_BITS) >> 2)
        } else {
            // Even, so that luma and CbCr advance at exactly the same rate.
            scale &= !1;
            ((c.pos & 0xffff) >> (16 - PHASE_BITS)) as i32 - ((1 << PHASE_BITS) >> 1)
        };
        // Half of what the rounded scale loses over the whole line.
        let lost = (c.len - c.dst * scale) as i32 >> (16 - PHASE_BITS);
        let phase = (offset + (lost >> 1)).min((1 << PHASE_BITS) - 1);
        self.push(PPF_AGC | (scale << PPF_SCALE_SHIFT) | (phase as u32 & PPF_IPHASE_MASK));
    }

    fn tpz(&mut self, c: &Channel) {
        let (scale, recip) = if (c.dst as u64) << 16 < c.len as u64 {
            let s = c.len / c.dst;
            (s, u32::MAX / s)
        } else { ((1 << 16) + 1, (1 << 16) - 1) };
        self.push(scale << 8);
        self.push(recip & 0xffff);
    }

    /// The parameters of one channel.
    pub fn channel(&mut self, h: &Channel, v: &Channel) {
        if h.mode == Mode::Ppf { self.ppf(h); }
        if v.mode == Mode::Ppf { self.ppf(v); self.push(CONTEXT); }
        if h.mode == Mode::Tpz { self.tpz(h); }
        if v.mode == Mode::Tpz { self.tpz(v); self.push(CONTEXT); }
    }

    /// The four kernel pointers, present as soon as one filter is a PPF.
    pub fn kernels(&mut self, kernel: u32, used: &[&Channel]) {
        if used.iter().any(|c| c.mode == Mode::Ppf) { for _ in 0..4 { self.push(kernel & PPF_KERNEL_MASK); } }
    }
}
