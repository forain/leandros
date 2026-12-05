//! EDID parsing for `pi_kms` mode lists (pure, host-tested): block 0 detailed / established /
//! standard timings and the CEA-861 extension (video data block VICs, HDMI vendor block, detailed
//! timings). Modes the HDMI path cannot show (`timing::unsupported`: above 340 MHz, odd timing
//! fields, interlaced) are dropped.

use super::timing::{self, Mode, CEA, DMT, FLAG_PHSYNC, FLAG_PVSYNC};

pub const MAX_MODES: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Edid {
    pub modes: [Mode; MAX_MODES],
    pub n: usize,
    /// The sink has an HDMI vendor-specific block (so it takes InfoFrames and audio); false = DVI.
    pub hdmi: bool,
    /// Extension blocks the EDID advertises (block 0 byte 126).
    pub extensions: u8,
    /// Block 0 had a valid header and checksum.
    pub valid: bool,
    /// Index in `modes` of the preferred (first detailed) timing.
    pub preferred: Option<usize>,
}

impl Edid {
    pub fn modes(&self) -> &[Mode] { &self.modes[..self.n] }

    fn push(&mut self, m: Mode, ppc: u32) {
        if timing::unsupported(&m, ppc).is_some() { return; }
        if self.modes[..self.n].iter().any(|x| x.hdisplay == m.hdisplay && x.vdisplay == m.vdisplay && x.clock_khz == m.clock_khz && x.htotal == m.htotal) { return; }
        if self.n < MAX_MODES { self.modes[self.n] = m; self.n += 1; }
    }
}

pub const HEADER: [u8; 8] = [0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0];

/// Header + checksum of one 128-byte block (header only for block 0).
pub fn block_ok(b: &[u8], block0: bool) -> bool {
    b.len() >= 128 && (!block0 || b[..8] == HEADER) && b[..128].iter().fold(0u8, |a, x| a.wrapping_add(*x)) == 0
}

/// A detailed timing descriptor (18 bytes), None for monitor descriptors, interlaced timings, or junk.
pub fn parse_dtd(d: &[u8]) -> Option<Mode> {
    if d.len() < 18 { return None; }
    let clock = u16::from_le_bytes([d[0], d[1]]) as u32 * 10;
    if clock == 0 { return None; }
    let hact = d[2] as u32 | (d[4] as u32 & 0xf0) << 4;
    let hblank = d[3] as u32 | (d[4] as u32 & 0x0f) << 8;
    let vact = d[5] as u32 | (d[7] as u32 & 0xf0) << 4;
    let vblank = d[6] as u32 | (d[7] as u32 & 0x0f) << 8;
    let hfp = d[8] as u32 | (d[11] as u32 & 0xc0) << 2;
    let hsw = d[9] as u32 | (d[11] as u32 & 0x30) << 4;
    let vfp = (d[10] as u32 >> 4) | (d[11] as u32 & 0x0c) << 2;
    let vsw = (d[10] as u32 & 0xf) | (d[11] as u32 & 0x03) << 4;
    let flags = d[17];
    if flags & 0x80 != 0 || hact == 0 || vact == 0 { return None; }
    let mut f = 0;
    if flags & 0x1e == 0x1e { f |= FLAG_PHSYNC | FLAG_PVSYNC; } // digital separate, +v +h
    else if flags & 0x18 == 0x18 { if flags & 0x04 != 0 { f |= FLAG_PVSYNC; } if flags & 0x02 != 0 { f |= FLAG_PHSYNC; } }
    else { if flags & 0x04 != 0 { f |= FLAG_PVSYNC; } if flags & 0x02 != 0 { f |= FLAG_PHSYNC; } }
    Some(Mode {
        clock_khz: clock, hdisplay: hact, hsync_start: hact + hfp, hsync_end: hact + hfp + hsw, htotal: hact + hblank,
        vdisplay: vact, vsync_start: vact + vfp, vsync_end: vact + vfp + vsw, vtotal: vact + vblank, flags: f, vic: 0,
    })
}

fn dmt_by_size(w: u32, h: u32) -> Option<Mode> {
    DMT.iter().chain(CEA.iter()).find(|m| m.hdisplay == w && m.vdisplay == h && m.refresh_mhz() > 59_000 && m.refresh_mhz() < 61_000).copied()
}

/// The CEA mode of a VIC (short video descriptor), plus its 59.94 Hz twin for the 60/30/24 Hz VICs.
pub fn cea_by_vic(vic: u8) -> Option<Mode> { CEA.iter().find(|m| m.vic == vic).copied() }
pub fn has_ntsc_twin(vic: u8) -> bool { matches!(vic, 4 | 16 | 32 | 34 | 93 | 95) }

fn parse_cea(b: &[u8], e: &mut Edid, ppc: u32) {
    if b.len() < 128 || b[0] != 0x02 { return; }
    let dtd = b[2] as usize;
    let end = dtd.min(127);
    let mut i = 4;
    while i < end {
        let tag = b[i] >> 5;
        let len = (b[i] & 0x1f) as usize;
        if i + 1 + len > end { break; }
        let d = &b[i + 1..i + 1 + len];
        match tag {
            2 => for s in d {
                let vic = if (129..=192).contains(s) { s - 128 } else { *s & 0x7f };
                if let Some(m) = cea_by_vic(vic) {
                    e.push(m, ppc);
                    if has_ntsc_twin(vic) { e.push(timing::ntsc(&m), ppc); }
                }
            },
            3 if len >= 3 && d[0] == 0x03 && d[1] == 0x0c && d[2] == 0x00 => e.hdmi = true,
            _ => {}
        }
        i += 1 + len;
    }
    if dtd >= 4 {
        let mut p = dtd;
        while p + 18 <= 127 {
            if let Some(m) = parse_dtd(&b[p..p + 18]) { e.push(m, ppc); }
            p += 18;
        }
    }
}

/// Parse block 0 and any extension blocks (`blocks[1..]`). `ppc` = pixelvalve pixels per clock.
pub fn parse(blocks: &[&[u8]], ppc: u32) -> Edid {
    let mut e = Edid { modes: [Mode::default(); MAX_MODES], n: 0, hdmi: false, extensions: 0, valid: false, preferred: None };
    let Some(b0) = blocks.first() else { return e };
    if !block_ok(b0, true) { return e; }
    e.valid = true;
    e.extensions = b0[126];
    // Detailed timings (the first is the preferred mode).
    let mut pref = None;
    for k in 0..4 {
        let at = 54 + k * 18;
        if let Some(m) = parse_dtd(&b0[at..at + 18]) {
            if pref.is_none() { pref = Some(m); }
            e.push(m, ppc);
        }
    }
    if let Some(p) = pref {
        e.preferred = e.modes[..e.n].iter().position(|m| m.hdisplay == p.hdisplay && m.vdisplay == p.vdisplay && m.clock_khz == p.clock_khz);
    }
    // Established timings.
    let est = [(35usize, 0x20u8, (640u32, 480u32)), (35, 0x01, (800, 600)), (36, 0x08, (1024, 768)), (36, 0x80, (1280, 1024))];
    for (byte, bit, (w, h)) in est {
        if b0[byte] & bit != 0 { if let Some(m) = dmt_by_size(w, h) { e.push(m, ppc); } }
    }
    // Standard timings (60 Hz only: the table has no other refresh rates).
    for k in 0..8 {
        let (a, b) = (b0[38 + k * 2], b0[39 + k * 2]);
        if a == 0x01 && b == 0x01 { continue; }
        let w = (a as u32 + 31) * 8;
        let h = match b >> 6 { 0 => w * 10 / 16, 1 => w * 3 / 4, 2 => w * 4 / 5, _ => w * 9 / 16 };
        if (b & 0x3f) as u32 + 60 != 60 { continue; }
        if let Some(m) = dmt_by_size(w, h) { e.push(m, ppc); }
    }
    for blk in &blocks[1..] { if block_ok(blk, false) { parse_cea(blk, &mut e, ppc); } }
    // Preferred first, then largest area, highest refresh.
    let pref_mode = e.preferred.map(|i| e.modes[i]);
    let n = e.n;
    e.modes[..n].sort_by(|a, b| (b.hdisplay * b.vdisplay, b.refresh_mhz()).cmp(&(a.hdisplay * a.vdisplay, a.refresh_mhz())));
    if let Some(p) = pref_mode {
        if let Some(i) = e.modes[..n].iter().position(|m| *m == p) { e.modes[..=i].rotate_right(1); e.preferred = Some(0); }
    }
    e
}

/// Fall-back list when the monitor gave no usable EDID: 1080p60, 720p60, 480p60 (HDMI sink assumed
/// false: a DVI-style signal without InfoFrames or audio, which every sink accepts).
pub fn fallback(ppc: u32) -> Edid {
    let mut e = Edid { modes: [Mode::default(); MAX_MODES], n: 0, hdmi: false, extensions: 0, valid: false, preferred: None };
    for vic in [16u8, 4, 2, 1] { if let Some(m) = cea_by_vic(vic) { e.push(m, ppc); } }
    e.preferred = Some(0);
    e
}

/// `pi.kms.mode=WxH[@Hz]` -> (w, h, Some(hz)). `None` for anything malformed or zero.
pub fn parse_mode_knob(v: &str) -> Option<(u32, u32, Option<u32>)> {
    let (dim, hz) = match v.split_once('@') { Some((d, h)) => (d, Some(h.parse::<u32>().ok().filter(|&x| x > 0)?)), None => (v, None) };
    let (w, h) = dim.split_once('x')?;
    let (w, h) = (w.parse::<u32>().ok().filter(|&x| x > 0)?, h.parse::<u32>().ok().filter(|&x| x > 0)?);
    Some((w, h, hz))
}

/// Make the listed `w`x`h` mode (nearest to `hz`, or to 60 Hz when absent) the preferred one: rotated to
/// index 0 with `preferred = Some(0)`. Returns the mode, or `None` (list untouched) when it is not listed.
pub fn force_preferred(e: &mut Edid, w: u32, h: u32, hz: Option<u32>) -> Option<Mode> {
    let want = hz.unwrap_or(60) as i64 * 1000;
    let n = e.n;
    let i = (0..n).filter(|&i| e.modes[i].hdisplay == w && e.modes[i].vdisplay == h)
        .min_by_key(|&i| (e.modes[i].refresh_mhz() as i64 - want).abs())?;
    e.modes[..=i].rotate_right(1);
    e.preferred = Some(0);
    Some(e.modes[0])
}

/// Does the list contain `m` (same raster and clock)?
pub fn contains(e: &Edid, m: &Mode) -> bool {
    e.modes().iter().any(|x| x.hdisplay == m.hdisplay && x.vdisplay == m.vdisplay && x.htotal == m.htotal && x.clock_khz == m.clock_khz)
}

/// `1920x1080` + refresh in Hz (rounded), for logs and `modes` files.
pub fn describe(m: &Mode, out: &mut alloc_free::Buf) { out.mode(m); }

pub mod alloc_free {
    //! A tiny fixed buffer so mode names need no allocation (and no `alloc` in the host tests).
    use super::Mode;
    pub struct Buf { pub b: [u8; 40], pub n: usize }
    impl Buf {
        pub fn new() -> Buf { Buf { b: [0; 40], n: 0 } }
        pub fn s(&self) -> &str { core::str::from_utf8(&self.b[..self.n]).unwrap_or("?") }
        fn num(&mut self, mut v: u32) {
            let mut t = [0u8; 10]; let mut k = 0;
            if v == 0 { t[0] = b'0'; k = 1; }
            while v > 0 { t[k] = b'0' + (v % 10) as u8; v /= 10; k += 1; }
            while k > 0 { k -= 1; self.put(t[k]); }
        }
        fn put(&mut self, c: u8) { if self.n < self.b.len() { self.b[self.n] = c; self.n += 1; } }
        pub fn mode(&mut self, m: &Mode) {
            self.num(m.hdisplay); self.put(b'x'); self.num(m.vdisplay); self.put(b'@');
            let r = m.refresh_mhz();
            self.num(r / 1000); self.put(b'.'); self.num((r % 1000) / 100);
        }
    }
}
