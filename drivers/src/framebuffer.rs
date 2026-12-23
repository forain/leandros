//! Linear framebuffer driver (UEFI GOP / VESA / multiboot2).
//!
//! Boot-time flow:
//!   1. The boot parser (multiboot2 / DTB) calls `set_boot_framebuffer()` with
//!      the parameters it found in the boot information structure.
//!   2. The driver server calls `probe()`.  If boot info was recorded it
//!      initialises `self` from that info; otherwise it returns `NotFound`.

use spin::Mutex;
use super::{Driver, DriverError};
use crate::vector_font::{VectorFont, get_fira_code_char};

// ── Boot-time registration ────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug)]
struct FramebufferInfo {
    base:   u64,
    width:  u32,
    height: u32,
    pitch:  u32,
}

static BOOT_FB: Mutex<Option<FramebufferInfo>> = Mutex::new(None);

/// Record framebuffer parameters discovered from boot information.
///
/// Must be called before the driver server runs `probe()`.  Safe to call
/// multiple times; only the last call takes effect.
pub fn set_boot_framebuffer(base: u64, width: u32, height: u32, pitch: u32) {
    *BOOT_FB.lock() = Some(FramebufferInfo { base, width, height, pitch });
}

/// Get hardware framebuffer information for DRM integration.
pub fn get_hardware_fb_info() -> Option<(u64, u32, u32, u32)> {
    crate::pci::rdebug("[FB] Locking BOOT_FB...\n");
    let lock = BOOT_FB.lock();
    crate::pci::rdebug("[FB] BOOT_FB locked\n");
    lock.as_ref().map(|fb| (fb.base, fb.width, fb.height, fb.pitch))
}

/// Resolve an xterm-256 colour index: 0-15 palette, 16-231 6×6×6 cube,
/// 232-255 greyscale ramp.
pub(crate) const SGR_BASE: [u32; 8] = [
    0x000000, 0xCD0000, 0x00CD00, 0xCDCD00,
    0x0000EE, 0xCD00CD, 0x00CDCD, 0xE5E5E5,
];
pub(crate) const SGR_BRIGHT: [u32; 8] = [
    0x7F7F7F, 0xFF0000, 0x00FF00, 0xFFFF00,
    0x5C5CFF, 0xFF00FF, 0x00FFFF, 0xFFFFFF,
];

/// Pixel value of palette index `n` (0 = the default black background).
fn palette(n: u8) -> u32 { xterm256(n as usize, &SGR_BASE, &SGR_BRIGHT) }

/// Nearest xterm-256 palette index to `c` (first on ties, so black is 0).
fn nearest256(c: u32) -> u8 {
    let (r, g, b) = ((c >> 16) as i32 & 255, (c >> 8) as i32 & 255, c as i32 & 255);
    let (mut best, mut bd) = (0u8, i32::MAX);
    for n in 0..=255u8 {
        let p = palette(n);
        let (pr, pg, pb) = ((p >> 16) as i32 & 255, (p >> 8) as i32 & 255, p as i32 & 255);
        let d = (r - pr) * (r - pr) + (g - pg) * (g - pg) + (b - pb) * (b - pb);
        if d < bd { bd = d; best = n; if d == 0 { break; } }
    }
    best
}

/// Resolve SGR state to the (foreground colour, background index) drawn:
/// bold brightens the eight base colours, reverse swaps the two.
fn sgr_resolve(sfg: u32, sbg: u8, bold: bool, rev: bool, dim: bool, ul: bool, blink: bool) -> (u32, u8) {
    let mut f = sfg;
    if bold { for i in 0..8 { if f == SGR_BASE[i] { f = SGR_BRIGHT[i]; break; } } }
    // Linux's console on a colour display: underline is the `vt.underline`
    // colour (cyan), half-bright is the `vc_halfcolor` (index 8, dark grey); underline wins over half-bright.
    if ul { f = SGR_BASE[6]; } else if dim { f = SGR_BRIGHT[0]; }
    let (f, b) = if rev { (palette(sbg), nearest256(f)) } else { (f, sbg) };
    // Blink is the bright-background bit, as Linux's fbcon renders it.
    (f, if blink && b < 8 { b + 8 } else { b })
}

/// DEC Special Graphics (`ESC ( 0`) → Unicode, for 0x5f..=0x7e.
fn acs_map(c: u8) -> Option<u32> {
    Some(match c {
        0x5f => 0x00A0, 0x60 => 0x25C6, 0x61 => 0x2592, 0x66 => 0x00B0, 0x67 => 0x00B1,
        0x6a => 0x2518, 0x6b => 0x2510, 0x6c => 0x250C, 0x6d => 0x2514, 0x6e => 0x253C,
        0x6f => 0x23BA, 0x70 => 0x23BB, 0x71 => 0x2500, 0x72 => 0x23BC, 0x73 => 0x23BD,
        0x74 => 0x251C, 0x75 => 0x2524, 0x76 => 0x2534, 0x77 => 0x252C, 0x78 => 0x2502,
        0x79 => 0x2264, 0x7a => 0x2265, 0x7b => 0x03C0, 0x7c => 0x2260, 0x7d => 0x00A3,
        0x7e => 0x00B7,
        _ => return None,
    })
}

fn xterm256(n: usize, base: &[u32; 8], bright: &[u32; 8]) -> u32 {
    match n {
        0..=7   => base[n],
        8..=15  => bright[n - 8],
        16..=231 => {
            const LEVELS: [u32; 6] = [0, 95, 135, 175, 215, 255];
            let i = n - 16;
            (LEVELS[i / 36] << 16) | (LEVELS[(i / 6) % 6] << 8) | LEVELS[i % 6]
        }
        232..=255 => {
            let v = 8 + (n as u32 - 232) * 10;
            (v << 16) | (v << 8) | v
        }
        _ => 0xFFFFFF,
    }
}

// ── Driver struct ─────────────────────────────────────────────────────────────

/// Where the escape-sequence parser is in a multi-byte sequence.
///
/// The console is the *only* VT emulator on the framebuffer path (serial hands
/// raw bytes to the host terminal, which does this itself), so anything a line
/// editor emits has to be understood here or it is lost.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EscState {
    /// Not in a sequence — bytes are printable/control.
    Ground,
    /// Saw ESC; the next byte selects the sequence type.
    Esc,
    /// Saw `ESC [` — collecting parameter/intermediate bytes (0x20..=0x3F)
    /// until a final byte (0x40..=0x7E).
    Csi,
    /// Saw `ESC ]` — swallow the string until BEL or ST (`ESC \`).
    Osc,
    /// Saw ESC inside an OSC string — `\` ends it, anything else resumes.
    OscEsc,
    /// Saw a two-byte escape like `ESC ( B` — swallow exactly one more byte.
    Discard1,
}

/// Text rows the double-width bitmap tracks.
const WIDE_ROWS: usize = 128;

pub struct Framebuffer {
    base:   *mut u32,
    /// Write-back copy of the surface that all drawing goes to, blitted to
    /// `base` a dirty rectangle at a time by [`fb_flush`]. Null before
    /// [`Framebuffer::alloc_shadow`] succeeds (or if it cannot), in which case
    /// drawing falls back to `base` directly.
    ///
    /// The framebuffer is uncached — necessarily, since the scanout reads it
    /// without participating in cache coherency. Uncached *stores* can at least
    /// be made to burst (that is what the Write Combining / Normal-NC mapping in
    /// each `arch::init` buys). Uncached *loads* cannot: no line fill, no
    /// prefetch, one transaction per access. And the console's dominant
    /// operation reads the surface — `scroll_px` copies it onto itself.
    ///
    /// Measured on x86_64/KVM at 1920x1080x4 (8.29 MB): `ls -l /bin` took ~40 s
    /// with the copy running on the framebuffer, and scaling `SCROLL_ROWS` from
    /// 8 to 32 cut it to ~6.9 s — i.e. cost tracked scroll count almost exactly,
    /// so the scroll was essentially the whole bill. Making the mapping WC moved
    /// it only 40 s → 38.7 s, because that only accelerated the copy's write
    /// half.
    ///
    /// With the shadow, that copy is an ordinary cached memmove and the surface
    /// is never read at all — only written, sequentially, in the mode the
    /// mapping is now good at.
    shadow: *mut u32,
    /// Buddy allocation backing `shadow`, kept for the free that never happens
    /// (the console lives for the life of the kernel) but which a future
    /// mode-set path will need.
    shadow_phys: usize,
    shadow_order: usize,
    width:  usize,
    height: usize,
    pitch:  usize, // bytes per row
    cursor_x: usize,
    cursor_y: usize,
    vector_font: Option<VectorFont>,
    char_width: usize,
    char_height: usize,
    /// Escape-sequence parser state.
    esc: EscState,
    /// Raw parameter/intermediate bytes of the CSI sequence being collected.
    params: [u8; 32],
    params_len: usize,
    /// Current SGR foreground colour; reset to white by `SGR 0`.
    fg: u32,
    /// Effective background colour and its palette index (0 = default black).
    bg: u32,
    bgi: u8,
    /// SGR state before bold/reverse are resolved into `fg`/`bgi`.
    sfg: u32,
    sbg: u8,
    bold: bool,
    rev: bool,
    dim: bool,
    ul: bool,
    blink: bool,
    /// DECSTBM margins in rows: `[reg_top, reg_bot)`; `reg_bot == 0` = whole screen.
    reg_top: usize,
    reg_bot: usize,
    /// G0/G1 are DEC Special Graphics; `shift_out` selects G1 (SO/SI).
    g0_gfx: bool,
    g1_gfx: bool,
    shift_out: bool,
    /// Which designator (`(` or `)`) the next charset byte belongs to.
    cs_target: u8,
    /// DECOM (`CSI ? 6 h`): CUP/VPA are relative to the top margin.
    origin: bool,
    /// Cursor saved by `ESC 7` / `CSI s`, restored by `ESC 8` / `CSI u`.
    saved_cursor: (usize, usize),
    /// DECTCEM (`CSI ? 25 l`): the text cursor is hidden.
    cur_hidden: bool,
    /// Blink phase of the text cursor: true = shown (fbcon: 200 ms on, 200 ms off).
    cur_on: bool,
    /// Pixel origin of the cell whose bottom rows are currently XOR-inverted in
    /// the surface for the text cursor, if any.
    cur_drawn: Option<(usize, usize)>,
    /// Tab stops (`ESC H`, `CSI g`); every 8 columns until changed.
    tabs: crate::wcwidth::TabStops,
    /// One bit per cell, set where a double-width character starts: the pixel
    /// surface cannot say which cells are halves of one, and overwriting or
    /// erasing half must blank the other.
    wide: [[u64; 4]; WIDE_ROWS],
    /// Last printed graphic character, for `CSI n b` (REP); 0 = none.
    last_char: u32,
    /// DECAWM (`CSI ? 7 h/l`); on by default.
    autowrap: bool,
    /// Deferred wrap (xterm / Linux `need_wrap`): a character written in the
    /// last column leaves the cursor there; the wrap happens when the next
    /// graphic character arrives, so the bottom-right cell does not scroll.
    wrap_pending: bool,
    /// Bounding box of pixels modified since the last flush, as
    /// `(min_x, min_y, max_x, max_y)` with the maxima exclusive.  Lets
    /// `fb_flush` transfer only the changed region to the GPU instead of the
    /// whole screen — cheap enough to flush on every character, which keeps the
    /// shell prompt and typed input visible on the VirtIO-GPU path.
    dirty: Option<(usize, usize, usize, usize)>,
}

// Safety: kernel owns the framebuffer exclusively.
unsafe impl Send for Framebuffer {}
unsafe impl Sync for Framebuffer {}

impl Framebuffer {
    const FALLBACK_FONT: [u8; 128 * 8] = include_font();

    /// Construct an uninitialised framebuffer driver.
    ///
    /// `probe()` must be called (and succeed) before any drawing methods.
    pub const fn new() -> Self {
        Self {
            base:   core::ptr::null_mut(),
            shadow: core::ptr::null_mut(),
            shadow_phys: 0,
            shadow_order: 0,
            width:  0,
            height: 0,
            pitch:  0,
            cursor_x: 0,
            cursor_y: 0,
            vector_font: None,
            char_width: 12,  // Vector font character width
            char_height: 20, // Vector font character height
            esc: EscState::Ground,
            params: [0; 32],
            params_len: 0,
            fg: 0xFFFFFF,
            bg: 0,
            bgi: 0,
            sfg: 0xFFFFFF,
            sbg: 0,
            bold: false,
            rev: false,
            dim: false,
            ul: false,
            blink: false,
            reg_top: 0,
            reg_bot: 0,
            origin: false,
            g0_gfx: false,
            g1_gfx: false,
            shift_out: false,
            cs_target: 0,
            saved_cursor: (0, 0),
            cur_hidden: false,
            cur_on: true,
            cur_drawn: None,
            tabs: crate::wcwidth::TabStops::default_stops(),
            wide: [[0; 4]; WIDE_ROWS],
            last_char: 0,
            autowrap: true,
            wrap_pending: false,
            dirty: None,
        }
    }

    /// Where drawing goes: the write-back shadow when there is one, the raw
    /// framebuffer otherwise. Every pixel write in this file must go through
    /// this — writing `base` directly bypasses the shadow and the next blit
    /// overwrites it.
    #[inline]
    fn surface(&self) -> *mut u32 {
        if self.shadow.is_null() { self.base } else { self.shadow }
    }

    /// Back this console with a write-back shadow sized to the current mode.
    ///
    /// Best-effort: if the buddy allocator cannot satisfy it (or has not been
    /// brought up yet), the console keeps drawing straight to the framebuffer,
    /// which is exactly the behaviour that shipped before the shadow existed.
    /// Never allocates twice for the same geometry.
    fn alloc_shadow(&mut self) {
        let bytes = self.pitch * self.height;
        if bytes == 0 || self.base.is_null() { return; }
        if !self.shadow.is_null() {
            if (1usize << self.shadow_order) * 4096 >= bytes { return; }
            mm::buddy::free(self.shadow_phys, self.shadow_order);
            self.shadow = core::ptr::null_mut();
        }
        let pages = (bytes + 4095) / 4096;
        let mut order = 0;
        while (1usize << order) < pages { order += 1; }
        if let Some(phys) = mm::buddy::alloc(order) {
            self.shadow_phys = phys;
            self.shadow_order = order;
            self.shadow = mm::phys_to_virt(phys) as *mut u32;
            // Start from the surface's current contents rather than black, so
            // enabling the shadow mid-session does not blank what boot already
            // painted. This is the one read of the framebuffer that remains, and
            // it happens once.
            unsafe { core::ptr::copy_nonoverlapping(self.base, self.shadow, bytes / 4); }
        }
    }

    /// Copy one dirty rectangle from the shadow into the real framebuffer.
    ///
    /// No-op when there is no shadow — drawing already went straight to `base`.
    /// Row by row rather than one call, because the rectangle is a sub-span of
    /// each row and the rows are `pitch` apart.
    fn blit_to_framebuffer(&mut self, x: usize, y: usize, w: usize, h: usize) {
        if self.shadow.is_null() || self.base.is_null() { return; }
        let stride = self.pitch / 4;
        for row in y..(y + h).min(self.height) {
            let off = row * stride + x;
            unsafe {
                copy_px_wide(self.base.add(off), self.shadow.add(off), w.min(self.width.saturating_sub(x)));
            }
            if (row - y) % BLIT_POLL_ROWS == BLIT_POLL_ROWS - 1 { rx_poll(); }
        }
    }

    /// Expand the dirty bounding box to include the `w`×`h` region at `(x, y)`.
    fn mark_dirty(&mut self, x: usize, y: usize, w: usize, h: usize) {
        let (x1, y1) = (x + w, y + h);
        self.dirty = Some(match self.dirty {
            Some((dx0, dy0, dx1, dy1)) => (dx0.min(x), dy0.min(y), dx1.max(x1), dy1.max(y1)),
            None => (x, y, x1, y1),
        });
    }

    /// Take the accumulated dirty region (clamped to the screen) and clear it.
    /// Returns `(x, y, width, height)`, or `None` if nothing changed.
    pub fn take_dirty(&mut self) -> Option<(usize, usize, usize, usize)> {
        let (x0, y0, x1, y1) = self.dirty.take()?;
        let x1 = x1.min(self.width);
        let y1 = y1.min(self.height);
        if x1 <= x0 || y1 <= y0 { return None; }
        Some((x0, y0, x1 - x0, y1 - y0))
    }

    /// Initialize vector font
    pub fn init_vector_font(&mut self) {
        // Temporarily disable vector font to debug boot crash
        // Use bitmap font only for now
        self.vector_font = None;
        self.char_width = 8;
        self.char_height = 16;
    }

    pub fn set_pixel(&mut self, x: usize, y: usize, color: u32) {
        if x < self.width && y < self.height {
            let dst = self.surface();
            unsafe {
                let offset = y * (self.pitch / 4) + x;
                dst.add(offset).write_volatile(color);
            }
            self.mark_dirty(x, y, 1, 1);
        }
    }

    pub fn clear(&mut self, color: u32) {
        if self.base.is_null() { return; }
        let total_words = self.height * (self.pitch / 4);
        let dst = self.surface();
        let chunk = MEM_POLL_ROWS * (self.pitch / 4);
        let mut i = 0;
        while i < total_words {
            let n = (total_words - i).min(chunk);
            unsafe {
                if color == 0 {
                    core::ptr::write_bytes(dst.add(i), 0, n);
                } else {
                    for k in i..i + n { dst.add(k).write_volatile(color); }
                }
            }
            i += n;
            rx_poll();
        }
        self.cursor_x = 0;
        self.cursor_y = 0;
        self.cur_drawn = None; // the clear overwrote the inverted rows
        self.wide = [[0; 4]; WIDE_ROWS];
        let (w, h) = (self.width, self.height);
        self.mark_dirty(0, 0, w, h);
    }

    /// Height in pixel rows of the underline text cursor (Linux fbcon
    /// `CUR_UNDERLINE`: a sixth of the cell, at least one row).
    fn cursor_rows(&self) -> usize { (self.char_height / 6).max(1) }

    /// XOR the bottom rows of the cell at pixel `(x, y)` (the cursor shape).
    fn cursor_xor(&mut self, x: usize, y: usize) {
        let (cw, ch, n) = (self.char_width, self.char_height, self.cursor_rows());
        if x + cw > self.width || y + ch > self.height || self.surface().is_null() { return; }
        let stride = self.pitch / 4;
        let dst = self.surface();
        for r in (ch - n)..ch {
            for c in 0..cw {
                unsafe {
                    let p = dst.add((y + r) * stride + x + c);
                    p.write_volatile(p.read_volatile() ^ 0x00FF_FFFF);
                }
            }
        }
        self.mark_dirty(x, y + ch - n, cw, n);
    }

    /// Take the cursor out of the surface (no-op when it is not drawn).
    fn cursor_erase(&mut self) {
        if let Some((x, y)) = self.cur_drawn.take() { self.cursor_xor(x, y); }
    }

    /// Bring the drawn cursor in line with the state: shown only while not
    /// hidden by DECTCEM, in its "on" blink phase, and while the console is
    /// what is on screen (active VT in KD_TEXT, no DRM scanout owner).
    fn cursor_sync(&mut self, visible: bool) {
        let want = visible && !self.cur_hidden && self.cur_on;
        let at = (self.cursor_x, self.cursor_y);
        if self.cur_drawn.is_some() && (!want || self.cur_drawn != Some(at)) { self.cursor_erase(); }
        if want && self.cur_drawn.is_none() && self.char_width != 0 && self.char_height != 0
            && at.0 + self.char_width <= self.width && at.1 + self.char_height <= self.height
        {
            self.cursor_xor(at.0, at.1);
            self.cur_drawn = Some(at);
        }
    }

    pub fn putc(&mut self, c: u8) {
        if self.base.is_null() { return; }

        static mut UTF8_STATE: (usize, u32) = (0, 0);

        // ESC restarts a sequence from any state (except inside an OSC string,
        // where it may be the first half of the ST terminator).
        if c == 0x1b {
            self.esc = if self.esc == EscState::Osc { EscState::OscEsc } else { EscState::Esc };
            self.params_len = 0;
            return;
        }

        match self.esc {
            EscState::Ground => {}
            EscState::Esc => {
                self.wrap_pending = false;
                self.esc = match c {
                    b'[' => { self.params_len = 0; EscState::Csi }
                    b']' => EscState::Osc,
                    // Charset / DEC selectors take one more byte: ESC ( B, ESC # 8, …
                    b'(' | b')' => { self.cs_target = c; EscState::Discard1 }
                    b'*' | b'+' | b'#' | b'%' => { self.cs_target = 0; EscState::Discard1 }
                    b'c' => { self.g0_gfx = false; self.g1_gfx = false; self.shift_out = false; self.cur_hidden = false;
                              self.tabs = crate::wcwidth::TabStops::default_stops(); EscState::Ground }
                    b'7' => { self.saved_cursor = (self.cursor_x, self.cursor_y); EscState::Ground }
                    b'8' => { let (x, y) = self.saved_cursor;
                              self.cursor_x = x; self.cursor_y = y; EscState::Ground }
                    b'M' => { self.reverse_index(); EscState::Ground }
                    b'D' => { self.line_feed(); EscState::Ground }
                    b'E' => { self.cursor_x = 0; self.line_feed(); EscState::Ground }
                    // ESC H — HTS, set a tab stop at the cursor.
                    b'H' => { let c = self.col(); self.tabs.set(c); EscState::Ground }
                    // ESC =, ESC >, ESC c, … — nothing we need to render.
                    _ => EscState::Ground,
                };
                return;
            }
            EscState::Csi => {
                if (0x20..=0x3f).contains(&c) {
                    // Parameter or intermediate byte — accumulate. Overlong
                    // sequences keep parsing; only the excess bytes are lost.
                    if self.params_len < self.params.len() {
                        self.params[self.params_len] = c;
                        self.params_len += 1;
                    }
                } else if (0x40..=0x7e).contains(&c) {
                    // Final byte — `params` is Copy, so take it by value to
                    // release the borrow before the &mut self dispatch.
                    let (params, len) = (self.params, self.params_len);
                    self.esc = EscState::Ground;
                    if c == b'b' && params[..len].first() != Some(&b'?') {
                        // REP: print the last graphic character n more times.
                        let n = params[..len].iter().take_while(|b| b.is_ascii_digit())
                            .fold(0usize, |a, b| (a * 10 + (b - b'0') as usize).min(65535)).max(1);
                        let ch = self.last_char;
                        if let Some(chr) = char::from_u32(ch).filter(|_| ch != 0) {
                            let mut buf = [0u8; 4];
                            let bytes = chr.encode_utf8(&mut buf).as_bytes();
                            let cap = (self.cols() * self.rows()).max(1);
                            for _ in 0..n.min(cap) {
                                for &b in bytes { self.putc(b); }
                            }
                        }
                        return;
                    }
                    self.handle_csi(&params[..len], c);
                } else {
                    // A C0 control aborted the sequence; drop it and resync.
                    self.esc = EscState::Ground;
                }
                return;
            }
            EscState::Osc => {
                // OSC strings (e.g. `ESC ]0;title BEL`) carry arbitrary text.
                // The old parser stopped at the first letter and spilled the
                // rest of the title onto the screen; swallow to BEL instead.
                if c == 0x07 { self.esc = EscState::Ground; }
                return;
            }
            EscState::OscEsc => {
                self.esc = if c == b'\\' { EscState::Ground } else { EscState::Osc };
                return;
            }
            EscState::Discard1 => {
                if self.cs_target == b'(' { self.g0_gfx = c == b'0'; }
                else if self.cs_target == b')' { self.g1_gfx = c == b'0'; }
                self.esc = EscState::Ground;
                return;
            }
        }

        if c < 0x20 { self.wrap_pending = false; }
        if c == b'\n' {
            self.cursor_x = 0;
            self.line_feed();
        } else if c == b'\r' {
            self.cursor_x = 0;
        } else if c == b'\t' {
            let cols = self.cols();
            if cols > 0 {
                let col = self.tabs.next(self.col(), 1, cols);
                self.cursor_x = col * self.char_width;
            }
        } else if c == 0x0e {
            self.shift_out = true;
        } else if c == 0x0f {
            self.shift_out = false;
        } else if c == b'\x08' {  // Backspace (ASCII 8)
            self.handle_backspace();
        } else {
            unsafe {
                // Handle UTF-8 decoding for Unicode box-drawing characters
                if c < 0x80 {
                    // ASCII character
                    UTF8_STATE = (0, 0);
                    let gfx = if self.shift_out { self.g1_gfx } else { self.g0_gfx };
                    if let Some(u) = if gfx { acs_map(c) } else { None } {
                        self.put_unicode(u);
                    } else {
                    self.apply_pending_wrap();
                    let (col, row) = (self.col(), self.row());
                    self.split_wide(row, col, col + 1);
                    self.draw_char_vector(self.cursor_x, self.cursor_y, c as char, self.fg);
                    self.last_char = c as u32;
                    self.cursor_x += self.char_width;
                    }
                } else if c & 0xE0 == 0xC0 {
                    // Start of 2-byte UTF-8
                    UTF8_STATE = (1, (c & 0x1F) as u32);
                } else if c & 0xF0 == 0xE0 {
                    // Start of 3-byte UTF-8
                    UTF8_STATE = (2, (c & 0x0F) as u32);
                } else if c & 0xF8 == 0xF0 {
                    // Start of 4-byte UTF-8
                    UTF8_STATE = (3, (c & 0x07) as u32);
                } else if c & 0xC0 == 0x80 && UTF8_STATE.0 > 0 {
                    // UTF-8 continuation byte
                    UTF8_STATE.1 = (UTF8_STATE.1 << 6) | (c & 0x3F) as u32;
                    UTF8_STATE.0 -= 1;

                    if UTF8_STATE.0 == 0 {
                        // Complete UTF-8 character
                        let unicode_char = UTF8_STATE.1;
                        self.put_unicode(unicode_char);
                        UTF8_STATE = (0, 0);
                    }
                } else {
                    // Invalid UTF-8, reset state
                    UTF8_STATE = (0, 0);
                }

                if self.cursor_x + self.char_width > self.width && !self.base.is_null() {
                    self.cursor_x = self.cols().saturating_sub(1) * self.char_width;
                    self.wrap_pending = self.autowrap;
                }
            }
        }

        if self.cursor_y + self.char_height > self.height {
            self.scroll_vector();
        }
    }

    /// Handle backspace character - move cursor back and clear the character
    fn handle_backspace(&mut self) {
        if self.cursor_x >= self.char_width {
            // Move cursor back one character
            self.cursor_x -= self.char_width;
            let (col, row) = (self.col(), self.row());
            self.split_wide(row, col, col + 1);

            // Clear the character at the cursor position by drawing a space (background color)
            for y in 0..self.char_height {
                for x in 0..self.char_width {
                    self.set_pixel(self.cursor_x + x, self.cursor_y + y, self.bg);
                }
            }
        } else if self.cursor_y >= self.char_height {
            // At beginning of line, move to end of previous line
            self.cursor_y -= self.char_height;
            // Find the rightmost position on the previous line by scanning backwards
            // For simplicity, just move to the end of the line
            self.cursor_x = (self.width / self.char_width - 1) * self.char_width;
            let (col, row) = (self.col(), self.row());
            self.split_wide(row, col, col + 1);

            // Clear the character at the cursor position
            for y in 0..self.char_height {
                for x in 0..self.char_width {
                    self.set_pixel(self.cursor_x + x, self.cursor_y + y, self.bg);
                }
            }
        }
        // If we're at position (0,0), do nothing
    }

    // ── Cell-grid helpers ─────────────────────────────────────────────────
    //
    // `cursor_x`/`cursor_y` are pixel coordinates, but CSI positioning is in
    // character cells, so convert at the boundary.

    fn cols(&self) -> usize { self.width / self.char_width }
    fn rows(&self) -> usize { self.height / self.char_height }
    fn col(&self)  -> usize { self.cursor_x / self.char_width }
    fn row(&self)  -> usize { self.cursor_y / self.char_height }

    fn set_cell(&mut self, col: usize, row: usize) {
        self.cursor_x = col * self.char_width;
        self.cursor_y = row * self.char_height;
    }

    /// Fill a pixel rectangle, marking the whole region dirty once instead of
    /// per pixel (erases cover thousands of pixels on every repaint).
    fn fill_rect(&mut self, x: usize, y: usize, w: usize, h: usize, color: u32) {
        if self.base.is_null() { return; }
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        if x >= x1 || y >= y1 { return; }
        let stride = self.pitch / 4;
        let dst = self.surface();
        unsafe {
            for yy in y..y1 {
                let row = dst.add(yy * stride);
                for xx in x..x1 { row.add(xx).write_volatile(color); }
            }
        }
        self.mark_dirty(x, y, x1 - x, y1 - y);
    }

    /// `ESC M` — move up one line, scrolling down if already at the top.
    /// Dispatch a CSI sequence given its raw parameter bytes and final byte.
    ///
    /// This replaces an exact-match on three literal sequences.  Parameterised
    /// forms are what line editors actually emit — reedline repaints with
    /// `CSI <row>;1 H` followed by `CSI J`, neither of which the literal match
    /// recognised, so the cursor never returned to the prompt and every
    /// keystroke appended a fresh prompt line.
    fn handle_csi(&mut self, params: &[u8], final_byte: u8) {
        if self.cols() == 0 || self.rows() == 0 { return; }

        // Parse `1;2;3` into numbers, tracking which were actually present so
        // omitted parameters can take their (per-sequence) default rather than 0.
        let mut nums = [0usize; 8];
        let mut present = [false; 8];
        let mut count = 0usize;
        let mut cur: Option<usize> = None;
        // A leading `?` marks a DEC private sequence (cursor visibility,
        // bracketed paste, …) — parsed, then ignored below.
        let private = params.first() == Some(&b'?');
        for &b in params {
            match b {
                b'0'..=b'9' => cur = Some(cur.unwrap_or(0) * 10 + (b - b'0') as usize),
                b';' => {
                    if count < nums.len() {
                        nums[count] = cur.unwrap_or(0);
                        present[count] = cur.is_some();
                        count += 1;
                    }
                    cur = None;
                }
                _ => {}
            }
        }
        if count < nums.len() {
            nums[count] = cur.unwrap_or(0);
            present[count] = cur.is_some();
            count += 1;
        }
        let p = |i: usize, default: usize| {
            if i < count && present[i] { nums[i] } else { default }
        };

        let (cols, rows) = (self.cols(), self.rows());
        let (mut col, mut row) = (self.col(), self.row());
        if !matches!(final_byte, b'm' | b'h' | b'l') { self.wrap_pending = false; }

        match final_byte {
            b'h' | b'l' if private => {                          // DECSET / DECRST
                if &params[..] == b"?7" { self.autowrap = final_byte == b'h'; }
                if &params[..] == b"?25" { self.cur_hidden = final_byte == b'l'; }
                if &params[..] == b"?6" {
                    self.origin = final_byte == b'h';
                    row = if self.origin { self.region().0 } else { 0 };
                    col = 0;
                }
            }
            _ if private => {}                                   // other DEC private modes
            b'A' => { let t = self.region().0; row = row.saturating_sub(p(0, 1)); if row < t && self.row() >= t { row = t; } } // CUU
            b'B' => { let bo = self.region().1; let m = if self.row() < bo { bo - 1 } else { rows - 1 }; row = (row + p(0, 1)).min(m); } // CUD
            b'C' => col = (col + p(0, 1)).min(cols - 1),          // CUF
            b'D' => col = col.saturating_sub(p(0, 1)),            // CUB
            b'E' => { let bo = self.region().1; let m = if self.row() < bo { bo - 1 } else { rows - 1 }; row = (row + p(0, 1)).min(m); col = 0; } // CNL
            b'F' => { let t = self.region().0; row = row.saturating_sub(p(0, 1)); if row < t && self.row() >= t { row = t; } col = 0; } // CPL
            b'G' | b'`' => col = p(0, 1).saturating_sub(1).min(cols - 1),    // CHA
            b'd' => row = self.abs_row(p(0, 1).saturating_sub(1)),           // VPA
            b'r' => {                                                        // DECSTBM
                let (t, b) = (p(0, 1).max(1), p(1, rows).max(1));
                if t < b && b <= rows {
                    self.reg_top = t - 1;
                    self.reg_bot = b;
                    row = if self.origin { t - 1 } else { 0 };
                    col = 0;
                }
            }
            b'H' | b'f' => {                                                 // CUP
                row = self.abs_row(p(0, 1).saturating_sub(1));
                col = p(1, 1).saturating_sub(1).min(cols - 1);
            }
            b'J' => self.erase_in_display(p(0, 0)),              // ED
            b'K' => self.erase_in_line(p(0, 0)),                 // EL
            b'm' => self.apply_sgr(&nums[..count], &present[..count]),       // SGR
            b's' => self.saved_cursor = (self.cursor_x, self.cursor_y),
            b'u' => { let (x, y) = self.saved_cursor; self.cursor_x = x; self.cursor_y = y; }
            b'I' => col = self.tabs.next(col, p(0, 1), cols),                // CHT
            b'Z' => col = self.tabs.prev(col, p(0, 1)),                      // CBT
            b'g' => match p(0, 0) {                                          // TBC
                0 => self.tabs.clear(col),
                3 => self.tabs.clear_all(),
                _ => {}
            },
            b'@' => self.insert_chars(row, col, p(0, 1).max(1)),             // ICH
            b'P' => self.delete_chars(row, col, p(0, 1).max(1)),             // DCH
            b'X' => {                                                        // ECH
                let end = (col + p(0, 1).max(1)).min(cols);
                self.erase_cells(row, col, end);
            }
            b'L' => { self.insert_lines(row, p(0, 1).max(1)); col = 0; }     // IL
            b'M' => { self.delete_lines(row, p(0, 1).max(1)); col = 0; }     // DL
            _ => {}                                              // unimplemented — drop
        }

        self.set_cell(col, row);
    }

    /// Row for a 0-based CUP/VPA row number: margin-relative under DECOM.
    fn abs_row(&self, r: usize) -> usize {
        let (t, b) = self.region();
        if self.origin { (t + r).min(b - 1) } else { r.min(self.rows() - 1) }
    }

    /// Blank cells `[c0, c1)` of `row` (ECH, and the blanks ICH/DCH expose).
    fn erase_cells(&mut self, row: usize, c0: usize, c1: usize) {
        let (cw, chh) = (self.char_width, self.char_height);
        if c0 >= c1 { return; }
        self.split_wide(row, c0, c1);
        self.fill_rect(c0 * cw, row * chh, (c1 - c0) * cw, chh, self.bg);
    }

    /// Move `cells` cells of `row` from column `src` to `dst` (overlap-safe),
    /// pixels and wide-start bits together.
    fn move_cells(&mut self, row: usize, src: usize, dst: usize, cells: usize) {
        if cells == 0 || src == dst { return; }
        let (cw, chh) = (self.char_width, self.char_height);
        let stride = self.pitch / 4;
        let surf = self.surface();
        if !self.base.is_null() {
            for y in row * chh..((row + 1) * chh).min(self.height) {
                unsafe {
                    core::ptr::copy(surf.add(y * stride + src * cw), surf.add(y * stride + dst * cw), cells * cw);
                }
            }
            self.mark_dirty(src.min(dst) * cw, row * chh, (cells + src.abs_diff(dst)) * cw, chh);
        }
        let mut bits = [false; 256];
        for k in 0..cells.min(256) { bits[k] = self.wide_bit(row, src + k); }
        for k in 0..cells.min(256) { self.wide_set(row, dst + k, bits[k]); }
    }

    /// `CSI n @` — insert blanks at the cursor, pushing the row's tail right.
    fn insert_chars(&mut self, row: usize, col: usize, n: usize) {
        let cols = self.cols();
        if col >= cols { return; }
        let n = n.min(cols - col);
        self.split_wide(row, col, col);
        self.move_cells(row, col, col + n, cols - col - n);
        self.erase_cells(row, col, col + n);
        // A wide pair pushed past the right edge leaves a stranded lead cell.
        if cols >= 2 && self.wide_bit(row, cols - 1) { self.erase_cells(row, cols - 1, cols); }
    }

    /// `CSI n P` — delete cells at the cursor, pulling the row's tail left.
    fn delete_chars(&mut self, row: usize, col: usize, n: usize) {
        let cols = self.cols();
        if col >= cols { return; }
        let n = n.min(cols - col);
        self.split_wide(row, col, col + n);
        self.move_cells(row, col + n, col, cols - col - n);
        self.erase_cells(row, cols - n, cols);
    }

    /// Bottom margin (exclusive) and top margin of the scroll region.
    fn region(&self) -> (usize, usize) {
        let rows = self.rows();
        let b = if self.reg_bot == 0 { rows } else { self.reg_bot.min(rows) };
        (self.reg_top.min(b.saturating_sub(1)), b)
    }

    fn region_full(&self) -> bool { let (t, b) = self.region(); t == 0 && b == self.rows() }

    /// `CSI n L` — insert blank rows at `row` inside the region.
    fn insert_lines(&mut self, row: usize, n: usize) {
        let (t, bot) = self.region();
        let chh = self.char_height;
        if row < t || row >= bot { return; }
        let n = n.min(bot - row);
        self.move_rows(row, row + n, bot - row - n);
        self.fill_rect(0, row * chh, self.width, n * chh, self.bg);
        for r in row..row + n { if r < WIDE_ROWS { self.wide[r] = [0; 4]; } }
    }

    /// `CSI n M` — delete rows at `row` inside the region.
    fn delete_lines(&mut self, row: usize, n: usize) {
        let (t, bot) = self.region();
        let chh = self.char_height;
        if row < t || row >= bot { return; }
        let n = n.min(bot - row);
        self.move_rows(row + n, row, bot - row - n);
        self.fill_rect(0, (bot - n) * chh, self.width, n * chh, self.bg);
        for r in bot - n..bot { if r < WIDE_ROWS { self.wide[r] = [0; 4]; } }
    }

    /// Line feed: move down one row, scrolling the region at its bottom margin.
    /// With no region this is the console's multi-row scroll at the screen end.
    fn line_feed(&mut self) {
        let (t, bot) = self.region();
        let row = self.row();
        if self.region_full() {
            self.cursor_y += self.char_height;
            if self.cursor_y + self.char_height > self.height { self.scroll_vector(); }
        } else if row + 1 == bot {
            self.delete_lines_at(t, bot);
        } else if row + 1 < self.rows() {
            self.cursor_y += self.char_height;
        }
    }

    /// Scroll `[t, bot)` up one row (the cursor stays).
    fn delete_lines_at(&mut self, t: usize, bot: usize) {
        let chh = self.char_height;
        self.move_rows(t + 1, t, bot - t - 1);
        self.fill_rect(0, (bot - 1) * chh, self.width, chh, self.bg);
        if bot - 1 < WIDE_ROWS { self.wide[bot - 1] = [0; 4]; }
    }

    /// Reverse index: move up one row, scrolling the region down at its top margin.
    fn reverse_index(&mut self) {
        let (t, bot) = self.region();
        let row = self.row();
        if row == t {
            let chh = self.char_height;
            self.move_rows(t, t + 1, bot - t - 1);
            self.fill_rect(0, t * chh, self.width, chh, self.bg);
            if t < WIDE_ROWS { self.wide[t] = [0; 4]; }
        } else if row > 0 {
            self.cursor_y -= self.char_height;
        }
    }

    /// Move `count` character rows from row `src` to row `dst` (overlap-safe).
    fn move_rows(&mut self, src: usize, dst: usize, count: usize) {
        if count == 0 || src == dst || self.base.is_null() { return; }
        let chh = self.char_height;
        let stride = self.pitch / 4;
        let surf = self.surface();
        unsafe {
            core::ptr::copy(surf.add(src * chh * stride), surf.add(dst * chh * stride), count * chh * stride);
        }
        let (w, y) = (self.width, src.min(dst) * chh);
        self.mark_dirty(0, y, w, (count + src.abs_diff(dst)) * chh);
        let tmp: [[u64; 4]; WIDE_ROWS] = self.wide;
        for k in 0..count {
            if src + k < WIDE_ROWS && dst + k < WIDE_ROWS { self.wide[dst + k] = tmp[src + k]; }
        }
    }

    /// `CSI <n> J` — 0: cursor to end of screen, 1: start of screen to cursor,
    /// 2/3: the whole screen.  The cursor does not move (both in-tree callers
    /// pair `CSI 2J` with an explicit `CSI H`).
    fn erase_in_display(&mut self, mode: usize) {
        let (w, h, ch) = (self.width, self.height, self.char_height);
        let (x, y) = (self.cursor_x, self.cursor_y);
        let (col, row, cols) = (self.col(), self.row(), self.cols());
        match mode {
            0 => {
                self.fill_rect(x, y, w - x.min(w), ch, self.bg);
                self.fill_rect(0, y + ch, w, h.saturating_sub(y + ch), self.bg);
                self.split_wide(row, col, cols);
                for r in row + 1..WIDE_ROWS { self.wide[r] = [0; 4]; }
            }
            1 => {
                self.fill_rect(0, 0, w, y, self.bg);
                self.fill_rect(0, y, x, ch, self.bg);
                self.split_wide(row, 0, col);
                for r in 0..row.min(WIDE_ROWS) { self.wide[r] = [0; 4]; }
            }
            _ => {
                self.fill_rect(0, 0, w, h, self.bg);
                self.wide = [[0; 4]; WIDE_ROWS];
            }
        }
    }

    /// `CSI <n> K` — 0: cursor to end of line, 1: start of line to cursor,
    /// 2: the whole line.
    fn erase_in_line(&mut self, mode: usize) {
        let (w, ch) = (self.width, self.char_height);
        let (x, y) = (self.cursor_x, self.cursor_y);
        let (col, row, cols) = (self.col(), self.row(), self.cols());
        match mode {
            0 => { self.fill_rect(x, y, w - x.min(w), ch, self.bg); self.split_wide(row, col, cols); }
            1 => { self.fill_rect(0, y, x, ch, self.bg); self.split_wide(row, 0, col); }
            _ => { self.fill_rect(0, y, w, ch, self.bg); self.split_wide(row, 0, cols); }
        }
    }

    /// `CSI ... m` — foreground colour only; the background stays black.
    /// Previously all text rendered hardcoded white, so a highlighting prompt
    /// lost its colours entirely.
    fn apply_sgr(&mut self, nums: &[usize], _present: &[bool]) {
        let mut i = 0;
        while i < nums.len() {
            match nums[i] {
                0 => { self.sfg = 0xFFFFFF; self.sbg = 0; self.bold = false; self.rev = false; self.dim = false; self.ul = false; self.blink = false; }
                1 => self.bold = true,
                2 => self.dim = true,
                4 => self.ul = true,
                5 => self.blink = true,
                22 => { self.bold = false; self.dim = false; }
                24 => self.ul = false,
                25 => self.blink = false,
                7 => self.rev = true,
                27 => self.rev = false,
                30..=37 => self.sfg = SGR_BASE[nums[i] - 30],
                90..=97 => self.sfg = SGR_BRIGHT[nums[i] - 90],
                39 => self.sfg = 0xFFFFFF,
                40..=47 => self.sbg = (nums[i] - 40) as u8,
                100..=107 => self.sbg = (nums[i] - 100 + 8) as u8,
                49 => self.sbg = 0,
                38 | 48 => {
                    let is_fg = nums[i] == 38;
                    match nums.get(i + 1) {
                        Some(5) => {
                            if let Some(&n) = nums.get(i + 2) {
                                if is_fg { self.sfg = xterm256(n, &SGR_BASE, &SGR_BRIGHT); }
                                else { self.sbg = n.min(255) as u8; }
                            }
                            i += 2;
                        }
                        Some(2) => {
                            let r = nums.get(i + 2).copied().unwrap_or(0) as u32;
                            let g = nums.get(i + 3).copied().unwrap_or(0) as u32;
                            let b = nums.get(i + 4).copied().unwrap_or(0) as u32;
                            let c = (r << 16) | (g << 8) | b;
                            if is_fg { self.sfg = c; } else { self.sbg = nearest256(c); }
                            i += 4;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
            i += 1;
        }
        let (fg, bgi) = sgr_resolve(self.sfg, self.sbg, self.bold, self.rev, self.dim, self.ul, self.blink);
        self.fg = fg;
        self.bgi = bgi;
        self.bg = palette(bgi);
    }

    /// Map Unicode box-drawing characters to ASCII equivalents
    fn map_unicode_to_ascii(&self, unicode: u32) -> char {
        match unicode {
            // Map to graphics characters using low ASCII range (1-31)
            0x2550 => 1 as char,  // ═ -> ASCII 1 (custom horizontal line)
            0x2551 => 2 as char,  // ║ -> ASCII 2 (custom vertical line)
            0x2554 => 3 as char,  // ╔ -> ASCII 3 (custom top-left corner)
            0x2557 => 4 as char,  // ╗ -> ASCII 4 (custom top-right corner)
            0x255A => 5 as char,  // ╚ -> ASCII 5 (custom bottom-left corner)
            0x255D => 6 as char,  // ╝ -> ASCII 6 (custom bottom-right corner)
            0x2569 => 7 as char,  // ╩ -> ASCII 7 (custom T junction up)
            0x2566 => 8 as char,  // ╦ -> ASCII 8 (custom T junction down)
            0x2560 => 9 as char,  // ╠ -> ASCII 9 (custom T junction right)
            0x2563 => 10 as char, // ╣ -> ASCII 10 (custom T junction left)
            0x2588 => 11 as char, // █ -> ASCII 11 (custom full block)
            _ => '?',              // Unknown Unicode -> question mark
        }
    }

    fn wide_bit(&self, row: usize, col: usize) -> bool {
        row < WIDE_ROWS && col < 256 && (self.wide[row][col / 64] >> (col % 64)) & 1 != 0
    }

    fn wide_set(&mut self, row: usize, col: usize, on: bool) {
        if row >= WIDE_ROWS || col >= 256 { return; }
        let m = 1u64 << (col % 64);
        if on { self.wide[row][col / 64] |= m } else { self.wide[row][col / 64] &= !m }
    }

    /// About to overwrite or erase cells `[c0, c1)` of `row`: a double-width
    /// character straddling either edge loses its other half, which is blanked
    /// so no half glyph survives; wide starts inside the range are forgotten.
    fn split_wide(&mut self, row: usize, c0: usize, c1: usize) {
        if row >= WIDE_ROWS { return; }
        let (cw, chh) = (self.char_width, self.char_height);
        if c0 > 0 && self.wide_bit(row, c0 - 1) {
            self.fill_rect((c0 - 1) * cw, row * chh, cw, chh, self.bg);
            self.wide_set(row, c0 - 1, false);
        }
        for k in c0..c1.min(256) {
            if self.wide_bit(row, k) {
                if k + 1 >= c1 { self.fill_rect((k + 1) * cw, row * chh, cw, chh, self.bg); }
                self.wide_set(row, k, false);
            }
        }
    }

    /// Draw a double-width cell pair at `(x, y)`. Fullwidth ASCII (U+FF01..)
    /// gets its ASCII glyph centred; CJK, kana, Hangul and emoji come from the
    /// 16x16 table in [`crate::glyphs::wide_glyph`]; a wide code point it lacks
    /// gets a placeholder box two cells wide.
    fn draw_wide(&mut self, x: usize, y: usize, u: u32, color: u32) {
        let (cw, ch) = (self.char_width, self.char_height);
        self.fill_rect(x, y, 2 * cw, ch, self.bg);
        if (0xFF01..=0xFF5E).contains(&u) {
            self.draw_char_vector(x + cw / 2, y, (u - 0xFEE0) as u8 as char, color);
            return;
        }
        if let Some(rows) = crate::glyphs::wide_glyph(u) {
            for (gy, &r) in rows.iter().enumerate().take(ch) {
                for gx in 0..16.min(2 * cw) {
                    if r & (0x8000 >> gx) != 0 { self.set_pixel(x + gx, y + gy, color); }
                }
            }
            return;
        }
        if cw < 3 || ch < 3 { return; }
        for dx in 1..2 * cw - 1 {
            self.set_pixel(x + dx, y + 1, color);
            self.set_pixel(x + dx, y + ch - 2, color);
        }
        for dy in 1..ch - 1 {
            self.set_pixel(x + 1, y + dy, color);
            self.set_pixel(x + 2 * cw - 2, y + dy, color);
        }
    }

    /// Place a decoded code point at the cursor and advance by its width.
    /// Perform a wrap deferred by a write in the last column.
    fn apply_pending_wrap(&mut self) {
        if !self.wrap_pending { return; }
        self.wrap_pending = false;
        self.cursor_x = 0;
        self.line_feed();
    }

    fn put_unicode(&mut self, u: u32) {
        let mut w = crate::wcwidth::width(u);
        if w == 0 {
            if crate::wcwidth::is_combining(u) { self.overlay_mark(u); }
            return;
        }
        self.apply_pending_wrap();
        self.last_char = u;
        let cols = self.cols();
        if w == 2 && cols < 2 { w = 1; }
        if w == 2 && self.col() + 2 > cols {
            // Does not fit before the right margin: wrap whole.
            self.cursor_x = 0;
            self.line_feed();
        }
        let (col, row) = (self.col(), self.row());
        self.split_wide(row, col, col + w);
        if w == 2 {
            self.draw_wide(self.cursor_x, self.cursor_y, u, self.fg);
            self.wide_set(row, col, true);
            self.cursor_x += 2 * self.char_width;
        } else {
            self.draw_unicode(self.cursor_x, self.cursor_y, u, self.fg);
            self.cursor_x += self.char_width;
        }
    }

    /// Draw combining mark `m` over the cell just before the cursor without
    /// moving it. The console font has no precomposed accented letters, so the
    /// mark is overlaid; capitals (ink in cell row 2) take it two rows higher.
    /// A mark with no bitmap, or at column 0, is ignored.
    fn overlay_mark(&mut self, m: u32) {
        let (cw, ch) = (self.char_width, self.char_height);
        let (col, row) = (self.col(), self.row());
        if col == 0 || ch < 16 { return; }
        let Some((bits, below)) = crate::glyphs::mark_overlay(m) else { return };
        let wide = col >= 2 && self.wide_bit(row, col - 2);
        let x0 = if wide { (col - 2) * cw + cw / 2 } else { (col - 1) * cw };
        let y0 = self.cursor_y;
        let tall = !below && (0..cw.min(8)).any(|gx| self.get_pixel(x0 + gx, y0 + 2) != 0);
        let top = if below { 13 } else if tall { 0 } else { 2 };
        let fg = self.fg;
        for (gy, &r) in bits.iter().enumerate() {
            for gx in 0..8.min(cw) {
                if r & (0x80 >> gx) != 0 { self.set_pixel(x0 + gx, y0 + top + gy, fg); }
            }
        }
    }

    fn get_pixel(&self, x: usize, y: usize) -> u32 {
        if x < self.width && y < self.height {
            unsafe { self.surface().add(y * (self.pitch / 4) + x).read_volatile() & 0xFFFFFF }
        } else { 0 }
    }

    /// Draw a non-ASCII code point: a generated glyph from [`crate::glyphs`]
    /// (box drawing, blocks, shades, common UI symbols), else an ASCII
    /// stand-in, else `?`.
    fn draw_unicode(&mut self, x: usize, y: usize, u: u32, color: u32) {
        if let Some(g) = crate::glyphs::glyph(u) {
            let (cw, ch) = (self.char_width, self.char_height);
            self.fill_rect(x, y, cw, ch, self.bg);
            for (gy, &row) in g.iter().enumerate().take(ch) {
                for gx in 0..8.min(cw) {
                    if row & (0x80 >> gx) != 0 { self.set_pixel(x + gx, y + gy, color); }
                }
            }
            return;
        }
        if let Some(rows) = crate::glyphs::narrow_glyph(u) {
            let (cw, ch) = (self.char_width, self.char_height);
            self.fill_rect(x, y, cw, ch, self.bg);
            for (gy, &row) in rows.iter().enumerate().take(ch) {
                for gx in 0..8.min(cw) {
                    if row & (0x80 >> gx) != 0 { self.set_pixel(x + gx, y + gy, color); }
                }
            }
            return;
        }
        if let Some((base, mark)) = crate::wcwidth::decompose(u) {
            self.draw_char_vector(x, y, base as char, color);
            // overlay_mark works at the cursor; position it by hand here.
            let (cw, _) = (self.char_width, 0);
            let (sx, sy) = (self.cursor_x, self.cursor_y);
            self.cursor_x = x + cw;
            self.cursor_y = y;
            self.overlay_mark(mark);
            self.cursor_x = sx;
            self.cursor_y = sy;
            return;
        }
        let c = match crate::glyphs::fallback_ascii(u) {
            Some(c) => c,
            None => self.map_unicode_to_ascii(u),
        };
        self.draw_char_vector(x, y, c, color);
    }

    fn draw_char(&mut self, x: usize, y: usize, c: u8, color: u32) {
        if (c as usize) * 8 + 8 > Self::FALLBACK_FONT.len() {
            return;
        }
        let glyph = &Self::FALLBACK_FONT[(c as usize) * 8 .. (c as usize) * 8 + 8];
        for (gy, &row) in glyph.iter().enumerate() {
            for gx in 0..8 {
                if (row & (1 << (7 - gx))) != 0 {
                    self.set_pixel(x + gx, y + gy, color);
                } else {
                    self.set_pixel(x + gx, y + gy, self.bg);
                }
            }
        }
    }

    /// Draw character using Fira Code bitmap font
    fn draw_char_vector(&mut self, x: usize, y: usize, c: char, color: u32) {
        // Clear the cell first: glyph rendering only lights set bits, so
        // overwriting one character with another would leave the previous
        // glyph's pixels behind.  Append-only output never hit this, but a
        // line editor repaints the same cells on every keystroke.
        let (cw, ch) = (self.char_width, self.char_height);
        self.fill_rect(x, y, cw, ch, self.bg);

        // Simplified to use bitmap font only during debugging
        if let Some(bitmap) = get_fira_code_char(c) {
            // Render Fira Code bitmap (16 rows)
            for (gy, &row) in bitmap.iter().enumerate() {
                for gx in 0..8 {
                    if (row & (1 << (7 - gx))) != 0 {
                        self.set_pixel(x + gx, y + gy, color);
                    }
                }
            }
        } else {
            // Fallback to original bitmap font
            self.draw_char(x, y, c as u8, color);
        }
    }

    #[allow(dead_code)]
    fn scroll(&mut self) {
        let shift = self.scroll_shift_px(8); // fallback char height
        self.scroll_px(shift);
    }

    /// Pixel rows one scroll advances by, for a console whose text rows are
    /// `char_h` pixels tall: [`SCROLL_ROWS`] of them, clamped so at least one
    /// text row of surface is left above the cursor.
    fn scroll_shift_px(&self, char_h: usize) -> usize {
        if char_h == 0 || self.height <= char_h { return 0; }
        let usable_rows = (self.height / char_h).saturating_sub(1).max(1);
        char_h * SCROLL_ROWS.min(usable_rows)
    }

    /// Shift the surface up by `shift_px` pixel rows and blank what that
    /// exposes at the bottom.
    ///
    /// This used to be the console's whole cost, because the copy both read and
    /// wrote the surface through the uncached framebuffer mapping. It now runs
    /// against the write-back shadow (see [`Framebuffer::shadow`]), so it is an
    /// ordinary cached memmove; what reaches the framebuffer is the blit in
    /// [`fb_flush`], which only ever writes.
    ///
    /// It still dirties the whole screen — every pixel really did move — so a
    /// scroll still costs one full-surface blit and one full-surface transfer.
    /// That is why [`SCROLL_ROWS`] still advances several rows at a time.
    fn scroll_px(&mut self, shift_px: usize) {
        if self.base.is_null() || shift_px == 0 || shift_px >= self.height { return; }
        let words_per_row = self.pitch / 4;
        let rows_to_copy = self.height - shift_px;
        let dst = self.surface();
        // In row chunks, lowest first (dst < src, so an ascending chunked
        // move never reads a row it already overwrote), with an RX poll in
        // between: a 1080p scroll moves ~8 MiB with IRQs masked.
        let mut r = 0;
        while r < rows_to_copy {
            let n = (rows_to_copy - r).min(MEM_POLL_ROWS);
            unsafe {
                core::ptr::copy(
                    dst.add((shift_px + r) * words_per_row),
                    dst.add(r * words_per_row),
                    n * words_per_row,
                );
            }
            r += n;
            rx_poll();
        }
        if self.bg == 0 {
            unsafe {
                core::ptr::write_bytes(
                    dst.add(rows_to_copy * words_per_row),
                    0,
                    shift_px * words_per_row,
                );
            }
        } else {
            let bg = self.bg;
            self.fill_rect(0, rows_to_copy, self.width, shift_px, bg);
        }
        self.cursor_y = self.cursor_y.saturating_sub(shift_px);
        if self.char_height > 0 {
            let n = (shift_px / self.char_height).min(WIDE_ROWS);
            self.wide.copy_within(n.., 0);
            for r in WIDE_ROWS - n..WIDE_ROWS { self.wide[r] = [0; 4]; }
        }
        // The scroll rewrote the whole surface via raw memory ops (bypassing
        // set_pixel), so the entire screen must be re-transmitted.
        let (w, h) = (self.width, self.height);
        self.mark_dirty(0, 0, w, h);
    }

    /// Scroll screen for vector font
    fn scroll_vector(&mut self) {
        let shift = self.scroll_shift_px(self.char_height);
        self.scroll_px(shift);
    }
}

impl Driver for Framebuffer {
    /// Initialise from boot-provided parameters.
    ///
    /// Returns `Err(DriverError::NotFound)` if the bootloader did not supply a
    /// linear framebuffer (e.g. text-mode boot, or the DTB has no /framebuffer
    /// node).
    fn probe(&mut self) -> Result<(), DriverError> {
        let info = (*BOOT_FB.lock()).ok_or(DriverError::NotFound)?;

        if info.base == 0 || info.width == 0 || info.height == 0 || info.pitch == 0 {
            return Err(DriverError::NotFound);
        }

        self.base   = mm::phys_to_virt(info.base as usize) as *mut u32;
        self.width  = info.width  as usize;
        self.height = info.height as usize;
        self.pitch  = info.pitch  as usize;
        Ok(())
    }

    fn handle(&mut self, msg: ipc::Message) -> ipc::Message {
        // Tag 1 = clear with colour in data[0..4].
        if msg.tag == 1 {
            let color = u32::from_le_bytes(msg.data[0..4].try_into().unwrap_or([0; 4]));
            self.clear(color);
        }
        ipc::Message::empty()
    }
}

// ── Kernel Integration ────────────────────────────────────────────────────────

static KERNEL_FB: Mutex<Framebuffer> = Mutex::new(Framebuffer::new());

// ── Scanout ownership ─────────────────────────────────────────────────────────
//
// The framebuffer console and the DRM scanout are the SAME surface. `kms.rs`
// points BOOT_FB and KERNEL_FB at the RAM buffer that backs virtio-gpu resource
// 1, and every DRM present composites into whatever `get_hardware_fb_info()`
// reports — see `perform_software_scaling` and `present_damaged` in
// `drivers/src/drm/device.rs`, which resolve their destination from exactly
// that call.
//
// So a console write during a live session is not an overlay that a repaint
// will cover: a single '\n' past the last text row runs `scroll_vector`, which
// memmoves the WHOLE surface up one row and blacks the bottom one. A
// compositor repaints only what it damaged, so everything static is scrolled
// off and never redrawn. Measured on a COSMIC session with a client logging one
// line per frame: 334503 distinct colours collapsed to 177, 79% of the screen
// went pure black, and the client's four previous frames were left smeared into
// bands an exact multiple of the text row apart. Running the same client quiet
// restored the wallpaper.
//
// The predicate that gates the console is therefore not "did a particular ioctl
// arrive". That is what this replaces: a hardcoded list of SETCRTC / PAGE_FLIP
// / two custom numbers, which missed DRM_IOCTL_MODE_ATOMIC — the path
// cosmic-comp actually drives — so an atomic compositor never turned the
// console off at all. The predicate is "has a DRM client composited into this
// surface and not yet given it back", claimed from the present path itself
// (`handle_ioctl` in drivers/src/drm_device_interface.rs), so a present path
// added later is covered without being listed anywhere.
//
// Ownership is per card0 *open*, not a global flag, because the other half of
// the same defect was that ANY card0 close handed the console back — and
// reclaim CLEARS the screen, so a short-lived second open of the node wiped a
// live compositor's display outright.

/// Nobody holds the scanout; the console owns it and paints normally.
const SCANOUT_UNOWNED: u32 = 0;
/// Claimed by a caller with no open identity (the legacy `Driver::handle`
/// path, which has no per-open cookie to key on). Any card0 close releases it,
/// which is what that path effectively did before ownership existed.
const SCANOUT_ANON: u32 = u32::MAX;

static SCANOUT_OWNER: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(SCANOUT_UNOWNED);

/// The card0 open currently scanning out, or [`SCANOUT_UNOWNED`].
pub fn scanout_owner() -> u32 {
    SCANOUT_OWNER.load(core::sync::atomic::Ordering::SeqCst)
}

/// A DRM present just composited into the shared surface on behalf of
/// `open_id`. Silences the console until that open gives the scanout back.
///
/// Called on every present, so it must stay cheap: one RMW and, only on the
/// first claim, the flag flip that stops `serial_write_byte` reaching
/// `fb_putc`.
pub fn drm_scanout_claim(open_id: u32) {
    let owner = if open_id == 0 { SCANOUT_ANON } else { open_id };
    if SCANOUT_OWNER.swap(owner, core::sync::atomic::Ordering::SeqCst) == SCANOUT_UNOWNED {
        set_console_disabled(true);
    }
}

/// A card0 open closed. Give the console back iff that open was the one
/// scanning out — closing some other open of the node must not resurrect the
/// console under a live master, because reclaim clears the screen.
///
/// `open_id` 0 means "no open identity" and releases unconditionally: it is
/// what the VFS_CLOSE_ALL path passes, and an anonymous claim has nothing
/// better to match against.
pub fn drm_scanout_release(open_id: u32) {
    let owner = SCANOUT_OWNER.load(core::sync::atomic::Ordering::SeqCst);
    if owner == SCANOUT_UNOWNED { return; }
    if open_id != 0 && owner != SCANOUT_ANON && owner != open_id { return; }
    if SCANOUT_OWNER.swap(SCANOUT_UNOWNED, core::sync::atomic::Ordering::SeqCst)
        != SCANOUT_UNOWNED
    {
        crate::gpu_kms::console_restore();
        console_reclaim();
    }
}

/// Hand the surface back to whichever console owns it now.
///
/// With one console there was nothing to hand back *to*: the surface WAS the
/// console's state, a DRM client had overwritten it, and so the reclaim cleared
/// the screen and printed "[Console Resumed]" — a line nobody wrote, invented
/// because the alternative was a screen full of somebody else's frame.
///
/// With virtual terminals there is a saved text plane per console, so the
/// correct reclaim is a repaint of it. `vt_console_reclaim` does that and
/// returns true; it returns false only before the VT layer is up (early boot),
/// where the old clear is still the best available answer — minus the banner,
/// which was a bring-up aid and is now just text in the middle of restored
/// output.
fn console_reclaim() {
    extern "C" { fn vt_console_reclaim() -> bool; }
    if unsafe { vt_console_reclaim() } { return; }
    set_console_disabled(false);
    {
        let mut fb = KERNEL_FB.lock();
        fb.clear(0x000000);
    }
    fb_flush();
}

/// Take the scanout back for a kernel panic, unconditionally.
///
/// A panic during a live session would otherwise be invisible on screen — the
/// console has yielded, and nothing is ever going to give it back. Deliberately
/// two atomic stores and no locks and no repaint: the panicking thread may
/// already hold `KERNEL_FB`, and a panic handler that blocks on it prints
/// nothing at all. The panic text simply overwrites the compositor's last
/// frame, which is the right outcome for a panic.
pub fn console_force_reclaim() {
    NOWAIT.store(true, core::sync::atomic::Ordering::SeqCst);
    SCANOUT_OWNER.store(SCANOUT_UNOWNED, core::sync::atomic::Ordering::SeqCst);
    crate::gpu_kms::console_restore();
    // The panic text is console output, which is drawn only while VT 1 is on
    // screen; bring it forward (atomics only, no repaint).
    tty_server::vt::panic_front();
    // And the master grant with it: taking the surface back while leaving a
    // master able to present would put the panic text one page flip away from
    // being overwritten by the session that just died under it.
    crate::drm_device_interface::drm_master_clear(0);
    extern "C" { fn kernel_set_console_enabled(enabled: bool); }
    unsafe { kernel_set_console_enabled(true); }
}

/// Disable or enable kernel console output to prevent blinking during DRM operations.
///
/// Pure gate: it flips the flag `serial_write_byte` tests and touches no
/// pixels. Re-enabling used to clear the screen and print a banner, which is
/// wrong the moment there is more than one console — see [`console_reclaim`],
/// which is where "what should be on screen now" belongs.
pub fn set_console_disabled(disabled: bool) {
    extern "C" { fn kernel_set_console_enabled(enabled: bool); }
    unsafe { kernel_set_console_enabled(!disabled); }
}

// ── VT bridge ─────────────────────────────────────────────────────────────────
//
// `servers/tty` owns the VT state machine and depends on `ipc`, `sched` and
// `spin` only — it cannot call `drivers`, and it should not: the console is a
// driver and the VT layer is policy above it. These `#[no_mangle]` entry points
// are that seam, matching the one `kernel_set_console_enabled` and
// `kernel_console_winsize` already use.

/// Begin a VT repaint: blank the surface and park the cursor at the origin.
/// Does not flush — [`fb_vt_repaint_end`] transfers the whole frame once.
#[no_mangle]
pub extern "C" fn fb_vt_repaint_begin() {
    KERNEL_FB.lock().clear(0x000000);
}

/// Draw one text row from `len` packed cells, `(fg ^ 0x00FF_FFFF) << 32 | ch`.
///
/// Blank cells are skipped rather than drawn as spaces: `fb_vt_repaint_begin`
/// already blacked the surface, and `draw_char_vector` fills each cell before
/// rendering, so drawing a space would cost a full-cell `fill_rect` per empty
/// column — on a mostly-empty 240x67 console that is the bulk of the repaint.
///
/// The colour arrives XOR-inverted because the VT layer's cell tables must be
/// a zero image to stay in `.bss`; the default white is 0 on the wire.
#[no_mangle]
pub extern "C" fn fb_vt_paint_row(row: u32, cells: *const u64, len: u32) {
    if cells.is_null() { return; }
    let mut fb = KERNEL_FB.lock();
    if fb.base.is_null() || fb.char_width == 0 || fb.char_height == 0 { return; }
    let (cw, chh, w, h) = (fb.char_width, fb.char_height, fb.width, fb.height);
    let y = row as usize * chh;
    if y + chh > h { return; }
    let saved_bg = fb.bg;
    for i in 0..len as usize {
        let x = i * cw;
        if x + cw > w { break; }
        let packed = unsafe { cells.add(i).read() };
        let ch = packed as u32;
        let bgi = (packed >> 56) as u8;
        fb.bg = palette(bgi);
        if ch == 0 || ch == 0x20 {
            if bgi != 0 { let bgc = fb.bg; fb.fill_rect(x, y, cw, chh, bgc); }
            continue;
        }
        if ch == 0x8000_0000 { continue; }
        let fg = (((packed >> 32) as u32) & 0x00FF_FFFF) ^ 0x00FF_FFFF;
        if ch >= 0x80 && crate::wcwidth::width(ch) == 2 && x + 2 * cw <= w {
            fb.draw_wide(x, y, ch, fg);
            fb.wide_set(row as usize, i, true);
        } else if ch < 0x80 {
            fb.draw_char_vector(x, y, ch as u8 as char, fg);
        } else {
            fb.draw_unicode(x, y, ch, fg);
        }
    }
    fb.bg = saved_bg;
}

/// Finish a VT repaint: park the console cursor on the restored VT's cell,
/// restore its SGR foreground and tab stops, resync the escape parser and transfer once.
///
/// The parser reset matters: a switch can land between the `ESC [` and the
/// final byte of a sequence the outgoing VT was mid-way through, and a console
/// left in `Csi` swallows the incoming VT's next few characters as parameters.
#[no_mangle]
pub extern "C" fn fb_vt_repaint_end(col: u32, row: u32, fg: u32, sgr: u64, tabs: &crate::wcwidth::TabStops) {
    {
        let mut fb = KERNEL_FB.lock();
        if fb.char_width == 0 || fb.char_height == 0 { return; }
        let (cols, rows) = (fb.cols(), fb.rows());
        if cols == 0 || rows == 0 { return; }
        fb.set_cell((col as usize).min(cols - 1), (row as usize).min(rows - 1));
        fb.fg = fg & 0x00FF_FFFF;
        fb.bgi = (fg >> 24) as u8;
        fb.bg = palette(fb.bgi);
        // `sgr` = sfg | sbg << 24 | bold << 32 | rev << 33 | g0 << 34 | g1 << 35 | SO << 36:
        // the pen as the VT left it, so bold/reverse and the charset survive a switch.
        fb.sfg = (sgr & 0x00FF_FFFF) as u32;
        fb.sbg = (sgr >> 24) as u8;
        fb.bold = sgr >> 32 & 1 != 0;
        fb.rev = sgr >> 33 & 1 != 0;
        fb.cur_hidden = sgr >> 40 & 1 != 0;
        fb.cur_on = true;
        fb.dim = sgr >> 37 & 1 != 0;
        fb.ul = sgr >> 38 & 1 != 0;
        fb.blink = sgr >> 39 & 1 != 0;
        fb.g0_gfx = sgr >> 34 & 1 != 0;
        fb.g1_gfx = sgr >> 35 & 1 != 0;
        fb.shift_out = sgr >> 36 & 1 != 0;
        let (efg, ebg) = sgr_resolve(fb.sfg, fb.sbg, fb.bold, fb.rev, fb.dim, fb.ul, fb.blink);
        fb.fg = efg;
        fb.bgi = ebg;
        fb.bg = palette(ebg);
        fb.tabs = *tabs;
        fb.esc = EscState::Ground;
        fb.params_len = 0;
    }
    fb_flush();
}

/// Enable or disable console painting on behalf of the VT layer.
#[no_mangle]
pub extern "C" fn fb_vt_console_gate(enabled: bool) {
    set_console_disabled(!enabled);
}

/// True while a DRM open holds the scanout.
#[no_mangle]
pub extern "C" fn fb_vt_scanout_owned() -> bool {
    SCANOUT_OWNER.load(core::sync::atomic::Ordering::SeqCst) != SCANOUT_UNOWNED
}

/// Drop any DRM scanout claim so a text VT can take the display back.
///
/// Same store [`console_force_reclaim`] makes, and for a related reason: a
/// switch to a text console is the user saying "give me the screen" over the
/// top of a client that will not give it up. It deliberately does NOT repaint
/// or re-enable anything — the caller is mid-switch and owns that decision —
/// and it deliberately does not consult `open_id`, because there is no open to
/// consult: the request came from a keyboard chord.
///
/// The client is not told, so its next present re-claims the scanout. That is
/// correct for the switch *back*, and it is the reason this is not the whole of
/// former work-tracker item 14: a real handoff also revokes DRM master and reopens the
/// input devices, which is that item's second piece.
#[no_mangle]
pub extern "C" fn fb_vt_scanout_revoke() {
    SCANOUT_OWNER.store(SCANOUT_UNOWNED, core::sync::atomic::Ordering::SeqCst);
    // Let a present already inside the DRM device lock finish BEFORE the
    // console takes the scanout back: the caller has moved `active`, so every
    // later present is dropped as stale, and the one in flight can no longer
    // land on top of the repaint (TODO L11.7, the VT-switch flash).
    crate::drm_device_interface::drm_vt_present_fence();
    crate::gpu_kms::console_restore();
}

/// Text rows the console advances per scroll.
///
/// Read by the VT mirror rather than duplicated there. The mirror has to model
/// scrolling to know where the cursor ends up, and a mirror that scrolled by a
/// different step would put every later repaint on the wrong row — a silent
/// divergence with no symptom until a switch.
#[no_mangle]
pub extern "C" fn fb_vt_scroll_rows() -> u32 { SCROLL_ROWS as u32 }

/// Console bytes printed from IRQ context that could not take `KERNEL_FB`
/// (a task holds it with IRQs on, so blocking would spin forever on this CPU).
/// Multi-producer, drained by whoever next holds `KERNEL_FB` (consumer side is
/// serialised by that lock). Slot value 0 = empty, 0x100|byte = full.
const IRQ_RING_N: usize = 4096;
static IRQ_RING: [core::sync::atomic::AtomicU16; IRQ_RING_N] =
    [const { core::sync::atomic::AtomicU16::new(0) }; IRQ_RING_N];
/// HEAD (IRQ producers) and TAIL (the lock holder) on separate cache lines.
static IRQ_RING_HEAD: sched::Pad<core::sync::atomic::AtomicUsize> = sched::Pad(core::sync::atomic::AtomicUsize::new(0));
static IRQ_RING_TAIL: sched::Pad<core::sync::atomic::AtomicUsize> = sched::Pad(core::sync::atomic::AtomicUsize::new(0));
/// Bytes dropped because the ring was full (serial and the VT buffer still have them).
pub static IRQ_RING_DROPPED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn irq_ring_push(c: u8) {
    use core::sync::atomic::Ordering::*;
    loop {
        let h = IRQ_RING_HEAD.0.load(Acquire);
        if h.wrapping_sub(IRQ_RING_TAIL.0.load(Acquire)) >= IRQ_RING_N {
            IRQ_RING_DROPPED.fetch_add(1, Relaxed);
            return;
        }
        if IRQ_RING_HEAD.0.compare_exchange(h, h.wrapping_add(1), AcqRel, Relaxed).is_ok() {
            IRQ_RING[h % IRQ_RING_N].store(0x100 | c as u16, Release);
            return;
        }
    }
}

#[inline]
fn irq_ring_pending() -> bool {
    IRQ_RING_HEAD.0.load(core::sync::atomic::Ordering::Acquire) != IRQ_RING_TAIL.0.load(core::sync::atomic::Ordering::Relaxed)
}

/// Draw the bytes IRQ context left behind. Caller holds `KERNEL_FB`. One drain
/// draws at most `IRQ_RING_N` bytes (bounded time with the lock held and, from
/// IRQ context, IRQs masked); the rest waits for the next holder or the 40 ms kick.
fn irq_ring_drain(fb: &mut Framebuffer) {
    use core::sync::atomic::Ordering::*;
    let mut t = IRQ_RING_TAIL.0.load(Relaxed);
    let mut budget = IRQ_RING_N;
    while budget != 0 && t != IRQ_RING_HEAD.0.load(Acquire) {
        budget -= 1;
        let v = IRQ_RING[t % IRQ_RING_N].load(Acquire);
        if v == 0 { break; } // producer between reserve and store: next drain
        IRQ_RING[t % IRQ_RING_N].store(0, Relaxed);
        t = t.wrapping_add(1);
        IRQ_RING_TAIL.0.store(t, Release);
        fb_putc_locked(fb, v as u8);
    }
}

fn fb_putc_locked(fb: &mut Framebuffer, c: u8) {
    // Without a shadow the console draws straight into the surface, which
    // the GPU driver's hold forbids: that output is lost (serial keeps it).
    if fb.shadow.is_null() && HW_HOLD.load(core::sync::atomic::Ordering::SeqCst) { return; }
    // Output restores the cursor to its "on" phase (as fbcon does) and takes it
    // out of the surface while text is drawn, so scrolling never copies it.
    fb.cursor_erase();
    fb.cur_on = true;
    fb.putc(c);
}

/// Output a character to the global kernel framebuffer.
///
/// `KERNEL_FB` for console paths in no-wait mode (`NOWAIT`): the panicking
/// context, the one it interrupted or a stopped CPU may hold the lock, so
/// never block on it. Bounded retry, then `None` (serial and klog keep the text).
fn fb_lock_nowait() -> Option<spin::MutexGuard<'static, Framebuffer>> {
    // After one bounded failure the holder is presumed dead: one try per call.
    let spins = if NOWAIT_GAVE_UP.load(core::sync::atomic::Ordering::Relaxed) { 1 } else { 20_000 };
    for _ in 0..spins {
        if let Some(g) = KERNEL_FB.try_lock() { return Some(g); }
        core::hint::spin_loop();
    }
    NOWAIT_GAVE_UP.store(true, core::sync::atomic::Ordering::Relaxed);
    None
}
static NOWAIT_GAVE_UP: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// From IRQ context this never blocks: `KERNEL_FB` is held with IRQs on by
/// task-context output, so a blocking take would spin forever. A failed
/// `try_lock` parks the byte in `IRQ_RING`; the next holder draws it first.
pub fn fb_putc(c: u8) {
    if sched::irqctx::in_irq() && !NOWAIT.load(core::sync::atomic::Ordering::Relaxed) {
        match KERNEL_FB.try_lock() {
            Some(mut fb) => {
                irq_ring_drain(&mut fb);
                // Bytes still queued (capped drain or a producer mid-store): this
                // byte goes behind them to keep the CPU's order.
                if irq_ring_pending() { irq_ring_push(c); } else { fb_putc_locked(&mut fb, c); }
            }
            None => irq_ring_push(c),
        }
        return;
    }
    let mut fb = if NOWAIT.load(core::sync::atomic::Ordering::Relaxed) {
        let Some(g) = fb_lock_nowait() else { return };
        g
    } else { fb_lock() };
    irq_ring_drain(&mut fb);
    fb_putc_locked(&mut fb, c);
}

/// Console cursor position in 1-based `(row, col)` character cells.
///
/// This is the authoritative answer to a `CSI 6 n` cursor-position report: the
/// framebuffer is the primary console, so its cursor — not whatever terminal
/// happens to be listening on the serial line — is what a line editor must be
/// told about.  Returns `(1, 1)` before the framebuffer is initialised.
pub fn fb_cursor_cell() -> (usize, usize) {
    let fb = KERNEL_FB.lock();
    if fb.char_width == 0 || fb.char_height == 0 { return (1, 1); }
    (fb.row() + 1, fb.col() + 1)
}

/// Console size in character cells as `(cols, rows)`, or `None` if the
/// framebuffer has not been initialised yet.
pub fn fb_console_size() -> Option<(usize, usize)> {
    let fb = KERNEL_FB.lock();
    if fb.width == 0 || fb.height == 0 || fb.char_width == 0 || fb.char_height == 0 {
        return None;
    }
    Some((fb.cols(), fb.rows()))
}

// ── GPU driver hold (lane fwintegrity) ────────────────────────────────────────
//
// On the PC the console surface is the UEFI GOP framebuffer, which lives in
// the RTX 3070's VRAM behind BAR1. While RM boots GSP (FWSEC/booter, WPR2,
// GSP-RM's FB and MMU init, BAR1 going from physical to virtual mode) the
// path behind BAR1 is being rebuilt, and RM brackets that with
// os_disable_console_access / os_enable_console_access, which on Linux take
// console_lock() so fbcon stops touching the framebuffer. Ours only logged.
// nvrm-boot14/15 printed 24-29 console lines (net-autotest's NIC dump; each
// scroll re-blits the whole 3 MiB surface through BAR1) inside the GSP boot
// window; every boot that kept KMS printed at most 6 there. Those two boots
// came back with BAR1 reading 0xbad0ac9d everywhere, the RC watchdog's
// GPPut garbage, and KMS unavailable.
//
// So the hold: while it is set nothing here writes or reads the surface.
// The console keeps drawing into its write-back shadow and accumulating the
// dirty box; the release repaints the whole console once.

static HW_HOLD: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// Flushes deferred by the current/last hold.
static HW_HOLD_DEFERRED: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Start (`true`) or end (`false`) the GPU driver's hold on the console
/// surface (see above). Starting waits for a blit already in progress (it
/// runs under `KERNEL_FB`). Ending repaints the console from its shadow if
/// the console is what is on screen. Returns the number of flushes the hold
/// deferred (0 when starting). Task context; takes `KERNEL_FB`.
pub fn hw_hold(on: bool) -> u32 {
    use core::sync::atomic::Ordering::SeqCst;
    if on {
        HW_HOLD_DEFERRED.store(0, SeqCst);
        HW_HOLD.store(true, SeqCst);
        // A flush that read HW_HOLD as clear may be mid-blit: it holds the
        // lock for the whole blit, so taking the lock waits it out.
        drop(KERNEL_FB.lock());
        publish_pixels();
        return 0;
    }
    if !HW_HOLD.swap(false, SeqCst) { return 0; }
    let deferred = HW_HOLD_DEFERRED.load(SeqCst);
    if tty_server::vt::is_text_console() && scanout_owner() == SCANOUT_UNOWNED {
        let mut fb = KERNEL_FB.lock();
        if !fb.shadow.is_null() && fb.width != 0 && fb.height != 0 {
            let (w, h) = (fb.width, fb.height);
            fb.mark_dirty(0, 0, w, h);
        }
    }
    fb_flush();
    deferred
}

/// True while the GPU driver holds the console surface.
pub fn hw_held() -> bool { HW_HOLD.load(core::sync::atomic::Ordering::SeqCst) }

/// Nesting depth of [`FlushBatch`]. Non-zero means "a caller is mid-burst;
/// accumulate into the dirty box and transfer once at the end".
static FLUSH_DEFER: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

/// Suppresses [`fb_flush`] for the lifetime of the guard, then flushes once.
///
/// Each flush is two *synchronous* virtqueue round-trips — TRANSFER_TO_HOST_2D
/// then RESOURCE_FLUSH, each allocating and freeing buddy pages, ringing the
/// notify register (a VM exit) and spinning until the host posts a used-ring
/// entry. `serial_write_byte` pays that per byte, so an 80-column line of `ls`
/// output cost 160 round-trips to deliver 80 characters.
///
/// The dirty region is a bounding box that already accumulates across
/// characters, so deferring changes nothing about what gets transferred for a
/// left-to-right run of text — the box after 80 characters is the same box, one
/// text row tall. It only stops re-transferring the growing prefix 80 times.
///
/// Hold this around a whole `write()` worth of output, not longer: the point at
/// which it drops is the point at which the user sees the text.

/// Copy `n` pixels to the linear surface eight bytes per store.
///
/// The kernel's `memcpy` (kernel/src/mem.rs) is a byte loop, and under QEMU
/// TCG every store into the x86_64 boot framebuffer is a separate access to
/// the VGA BAR: a full 1920x1080x4 blit after each scroll ran at ~52 MB/s
/// (~160 ms), 90% of what a console `write(2)` cost, and capped a shell
/// `echo` loop at ~40 lines/s (openbugs #69). `rep movsq` cuts the access
/// count eightfold. `cld` is explicit: an interrupt taken from user mode does
/// not clear DF.
#[inline]
unsafe fn copy_px_wide(dst: *mut u32, src: *const u32, n: usize) {
    #[cfg(target_arch = "x86_64")]
    {
        core::arch::asm!(
            "cld",
            "rep movsq",
            inout("rcx") n / 2 => _,
            inout("rdi") dst => _,
            inout("rsi") src => _,
            options(nostack),
        );
        if n & 1 != 0 {
            core::ptr::write_volatile(dst.add(n - 1), core::ptr::read(src.add(n - 1)));
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    core::ptr::copy_nonoverlapping(src, dst, n);
}

pub struct FlushBatch(());

impl FlushBatch {
    /// Begin deferring. Nests, so an inner batch does not flush early.
    pub fn new() -> Self {
        FLUSH_DEFER.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
        FlushBatch(())
    }
}

impl Drop for FlushBatch {
    fn drop(&mut self) {
        // Drop-based so an early return or a panic mid-burst cannot strand the
        // counter above zero and silence the console permanently.
        if FLUSH_DEFER.fetch_sub(1, core::sync::atomic::Ordering::SeqCst)
            <= FLUSH_DEFER_DEAD.load(core::sync::atomic::Ordering::Relaxed) + 1 {
            fb_flush();
        }
    }
}

/// Console RX service for the long framebuffer loops (scroll, clear, blit).
/// They run under `KERNEL_FB`, usually inside a syscall with IRQs masked; a
/// 1080p scroll plus its full-screen blit is ~16 MiB of memory traffic, far
/// longer than the console UART's 32-byte RX FIFO lasts at 115200 baud
/// (~2.8 ms), so a line typed during a scroll overran (openbugs #101). The
/// kernel points this at `arch_aarch64::uart::rx_poll`, which moves waiting
/// RX bytes into a software ring; it must not take `KERNEL_FB`.
static RX_POLL_HOOK: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
/// Rows between RX polls in the shadow (cached) loops: ~240 KiB at 1080p.
const MEM_POLL_ROWS: usize = 32;
/// Rows between RX polls in the blit to the (write-combining) scanout.
const BLIT_POLL_ROWS: usize = 8;

pub fn set_rx_poll_hook(f: fn()) {
    RX_POLL_HOOK.store(f as usize, core::sync::atomic::Ordering::Relaxed);
}

#[inline]
fn rx_poll() {
    let p = RX_POLL_HOOK.load(core::sync::atomic::Ordering::Relaxed);
    if p != 0 {
        let f: fn() = unsafe { core::mem::transmute(p) };
        f();
    }
}

/// Take a lock that a console write has to wait for, and keep the console's RX moving meanwhile. The holder may be in a
/// scroll with its blit, or wait for the host's answer to a flush: milliseconds in which this CPU spins with interrupts
/// masked. After about 0.1 s it is a plain `take`, whose wait the lock diagnostics know. Without an RX hook (x86_64) it
/// is that at once.
fn take_polling<G>(try_take: impl Fn() -> Option<G>, take: impl FnOnce() -> G) -> G {
    if RX_POLL_HOOK.load(core::sync::atomic::Ordering::Relaxed) != 0 {
        for i in 1..1u32 << 20 {
            if let Some(g) = try_take() { return g; }
            for _ in 0..16 { core::hint::spin_loop(); }
            if i % 64 == 0 { rx_poll(); }
        }
    }
    take()
}

/// `KERNEL_FB` for the console's output path.
fn fb_lock() -> spin::MutexGuard<'static, Framebuffer> { take_polling(|| KERNEL_FB.try_lock(), || KERNEL_FB.lock()) }

/// Flush the kernel framebuffer to the GPU if present.
///
/// Drops the KERNEL_FB lock before acquiring VIRTIO_GPU to avoid lock-order
/// inversions.  Skips the call if dimensions are still zero (framebuffer not
/// yet initialised) so that set_scanout(1, 0, 0) is never sent to the host.
///
/// A no-op while a [`FlushBatch`] is live; that guard flushes on drop.
#[no_mangle]
pub fn fb_flush() {
    if FLUSH_DEFER.load(core::sync::atomic::Ordering::SeqCst)
        > FLUSH_DEFER_DEAD.load(core::sync::atomic::Ordering::Relaxed) { return; }
    if HW_HOLD.load(core::sync::atomic::Ordering::SeqCst) {
        // The GPU driver owns the surface's memory path right now (see
        // `hw_hold`): keep drawing into the shadow, keep the dirty box, put
        // it on screen when the hold ends.
        HW_HOLD_DEFERRED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        return;
    }
    // IRQ context (a tick that reaches the console): never block on KERNEL_FB
    // (`fb_putc` holds it with IRQs on) nor on VIRTIO_GPU / HOST_RENDERED
    // (`submit` holds them across `irq_window`). The dirty box stays in the
    // framebuffer and `FLUSH_PENDING` makes the next `fb_flush_deferred` kick
    // (task context, every 40 ms) send it. In no-wait mode nothing blocks.
    if sched::irqctx::in_irq() && !NOWAIT.load(core::sync::atomic::Ordering::Relaxed) {
        FLUSH_DEFERRED_IRQ.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        FLUSH_PENDING.store(true, core::sync::atomic::Ordering::Release);
        return;
    }
    // Pull (and clear) the changed region under the KERNEL_FB lock, then release
    // it before taking the VIRTIO_GPU lock to preserve lock ordering.
    let nowait = NOWAIT.load(core::sync::atomic::Ordering::Relaxed);
    let rect = {
        let mut fb = if nowait {
            let Some(g) = fb_lock_nowait() else { return };
            g
        } else { fb_lock() };
        if fb.width == 0 || fb.height == 0 { return; }
        let visible = tty_server::vt::is_text_console() && scanout_owner() == SCANOUT_UNOWNED;
        irq_ring_drain(&mut fb);
        fb.cursor_sync(visible);
        let rect = fb.take_dirty();
        // Push the changed rows out of the shadow while still holding the lock,
        // so a concurrent writer cannot alter them between the blit and the
        // transfer below. Pure sequential stores into the framebuffer — the one
        // access pattern an uncached-but-write-combining mapping is good at, and
        // the reason `scroll_px` no longer touches it at all.
        if let Some((x, y, w, h)) = rect {
            fb.blit_to_framebuffer(x, y, w, h);
        }
        rect
    };
    if let Some((x, y, w, h)) = rect {
        publish_pixels();
        // The surface has the text; the GPU driver could wait (see `NOWAIT`).
        if nowait { return; }
        // Re-entry from inside a `VIRTIO_GPU` section on THIS CPU: a kernel
        // print made while the lock is held (the driver's own diagnostics, or
        // an IRQ/tick on top of a holder) stages its line and drains the
        // console outbox, whose write ends in this flush. Spinning for the
        // lock here was a self-deadlock (`[WDOG] ... spinning for VIRTIO_GPU
        // held by` this very CPU). A holder never switches away while it holds
        // the lock (its spin windows run with preemption off), so "held by
        // this CPU" means "held by this context or the one it interrupted":
        // put the rectangle back and let the next flush, or the periodic
        // `fb_flush_deferred` kick, send it.
        if gpu_held_here() {
            KERNEL_FB.lock().mark_dirty(x, y, w, h);
            FLUSH_DEFERRED_REENTRY.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            FLUSH_PENDING.store(true, core::sync::atomic::Ordering::Release);
            return;
        }
        if let Some(mut gpu) = take_polling(crate::vgpu::try_lock_held, crate::vgpu::lock_held).dev() {
            gpu.flush(1, x as u32, y as u32, w as u32, h as u32);
        }
    }
}

/// `stop.test_hold=fb`: take the console framebuffer for good, in a batch.
pub fn test_hold() {
    core::mem::forget(FlushBatch::new());
    core::mem::forget(KERNEL_FB.lock());
}

/// Switch the console to no-wait mode for good (see `NOWAIT`). Call before the
/// other CPUs are stopped.
pub fn console_nowait() { NOWAIT.store(true, core::sync::atomic::Ordering::SeqCst); }

/// Is the console in no-wait mode?
pub fn nowait() -> bool { NOWAIT.load(core::sync::atomic::Ordering::Relaxed) }

/// `FlushBatch`es open on CPUs that were stopped: nobody will close them.
static FLUSH_DEFER_DEAD: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// The other CPUs are stopped: from now on only batches opened later defer a
/// flush. One left open by a stopped CPU would keep the screen blank. A CPU that
/// missed the stop may still close a batch counted here, so the count can fall
/// below the mark: every comparison is an inequality.
pub fn console_after_stop() {
    use core::sync::atomic::Ordering::SeqCst;
    FLUSH_DEFER_DEAD.store(FLUSH_DEFER.load(SeqCst), SeqCst);
}

/// Send the whole console surface to a virtio-gpu host after a panic (on every
/// other display the text is already visible). Allocates, and so can wait for
/// a stopped CPU: the panic path calls it when nothing is left to do.
pub fn panic_present() {
    let (w, h) = {
        let Some(fb) = fb_lock_nowait() else { return };
        (fb.width as u32, fb.height as u32)
    };
    if w == 0 || h == 0 { return; }
    if let Some(mut g) = crate::vgpu::try_lock_held() {
        if let Some(mut gpu) = g.dev() { gpu.flush(1, 0, 0, w, h); }
    }
}

/// Blink tick for the text cursor (called every 200 ms from the console kick):
/// flip the phase and put the change on screen. Does nothing while the cursor
/// is hidden or the console is not on screen.
pub fn fb_cursor_tick() {
    {
        let mut fb = KERNEL_FB.lock();
        let visible = tty_server::vt::is_text_console() && scanout_owner() == SCANOUT_UNOWNED;
        if fb.cur_hidden || !visible { return; }
        fb.cur_on = !fb.cur_on;
    }
    fb_flush();
}

/// Flushes taken out of IRQ context and left to the next task-context kick.
pub static FLUSH_DEFERRED_IRQ: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// The console must not wait for any lock again: a panic took the scanout, or
/// the other CPUs are being stopped (reboot, power-off, halt, kexec) and one
/// of them may hold a lock for ever. Text still reaches the linear surface
/// when `KERNEL_FB` is free, from any context; the GPU driver (its lock, and
/// the heap behind it) is left out, see `panic_present`. Never cleared.
static NOWAIT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Flushes `fb_flush` put back because this CPU already held `VIRTIO_GPU`.
pub static FLUSH_DEFERRED_REENTRY: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// A re-entrant flush was put back and no flush has sent it yet.
static FLUSH_PENDING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// This CPU holds `VIRTIO_GPU` right now (taking it would self-deadlock).
#[inline]
pub fn gpu_held_here() -> bool {
    let me = unsafe { sched::cpu_id() };
    sched::lockwatch::holder(sched::lockwatch::L_VIRTIO_GPU) == Some(me)
}

/// Send a flush that [`fb_flush`] put back (see there). Task context with no
/// GPU lock held; the console's periodic kick calls it.
pub fn fb_flush_deferred() {
    if irq_ring_pending() { FLUSH_PENDING.store(true, core::sync::atomic::Ordering::Release); }
    if FLUSH_PENDING.swap(false, core::sync::atomic::Ordering::AcqRel) {
        fb_flush();
    }
}

/// `/dev/fb0` just wrote `len` bytes at byte `offset` of the console surface:
/// put those rows on screen.
///
/// fb0 writes go straight into the surface, bypassing the console, so
/// [`fb_flush`] — which transfers only the console's own dirty rectangle — never
/// sent them to the host: an fbdev program's frames reached the screen only
/// where console text happened to be redrawn, and the next blit of the console
/// shadow over those rows put the text back. This copies the written rows into
/// the shadow too (so the console's later blits keep them, as fbcon leaves an
/// fbdev program's pixels alone until it draws a glyph there) and transfers
/// them.
///
/// Only while the console surface is what is on screen: the active VT is in
/// `KD_TEXT` and no DRM open holds the scanout. Under a compositor the pixels
/// land in the surface and stay off screen, which is Linux's behaviour too — a
/// flush there would also point scanout 0 back at the console and pull the
/// display out from under the compositor.
#[no_mangle]
pub extern "C" fn fb_dev_written(offset: usize, len: usize) {
    if len == 0 || !tty_server::vt::is_text_console() || scanout_owner() != SCANOUT_UNOWNED {
        return;
    }
    // Reads the surface back: not while the GPU driver holds it (`hw_hold`).
    if HW_HOLD.load(core::sync::atomic::Ordering::SeqCst) { return; }
    let rect = {
        let mut fb = KERNEL_FB.lock();
        if fb.base.is_null() || fb.pitch == 0 || fb.width == 0 { return; }
        let y0 = offset / fb.pitch;
        let y1 = ((offset + len + fb.pitch - 1) / fb.pitch).min(fb.height);
        if y0 >= y1 { return; }
        // fb0 pixels replace the cursor's rows: forget it rather than XOR them back.
        if let Some((_, cy)) = fb.cur_drawn {
            if cy + fb.char_height > y0 && cy < y1 { fb.cur_drawn = None; }
        }
        if !fb.shadow.is_null() {
            let stride = fb.pitch / 4;
            unsafe {
                core::ptr::copy_nonoverlapping(
                    fb.base.add(y0 * stride),
                    fb.shadow.add(y0 * stride),
                    (y1 - y0) * stride,
                );
            }
        }
        (fb.width, y0, y1 - y0)
    };
    publish_pixels();
    if let Some(mut gpu) = crate::vgpu::lock_held().dev() {
        gpu.flush(1, 0, rect.1 as u32, rect.0 as u32, rect.2 as u32);
    }
}

/// Order every pixel store issued so far ahead of the doorbell that tells the
/// device to go read them.
///
/// The framebuffer is mapped Write Combining on x86_64 and Normal
/// Inner/Outer Non-cacheable on AArch64 (see each `arch::init`). Both are
/// uncached — no cache maintenance is needed and none is done here — but unlike
/// the strongly-ordered Device/UC- mappings they replaced, both are *weakly
/// ordered*: stores may sit in a write-combining buffer and may be observed out
/// of order. Without this fence the `TRANSFER_TO_HOST_2D` below can race the
/// pixels it is meant to transfer, and the host reads a partially written
/// surface — which shows up as torn or stale rectangles, not as a hang.
#[inline]
fn publish_pixels() {
    #[cfg(target_arch = "x86_64")]
    unsafe { core::arch::asm!("sfence", options(nostack, nomem, preserves_flags)); }
    #[cfg(target_arch = "aarch64")]
    unsafe { core::arch::asm!("dsb sy", options(nostack, nomem, preserves_flags)); }
}

/// Initialize the kernel-space framebuffer console.
pub unsafe fn init_kernel_fb(base: *mut u32, width: usize, height: usize, pitch: usize) {
    let mut fb = KERNEL_FB.lock();
    fb.base = base;
    fb.width = width;
    fb.height = height;
    fb.pitch = pitch;
    fb.init_vector_font(); // Initialize vector font
    fb.alloc_shadow();
    fb.clear(0);
    // `clear` only painted the shadow; put those pixels on screen now rather
    // than leaving whatever the bootloader left there until the first write.
    let (w, h) = (fb.width, fb.height);
    fb.blit_to_framebuffer(0, 0, w, h);
}

/// Initialize the kernel-space framebuffer console without clearing screen.
pub unsafe fn update_kernel_fb(base: *mut u32, width: usize, height: usize, pitch: usize) {
    let mut fb = KERNEL_FB.lock();
    fb.base = base;
    fb.width = width;
    fb.height = height;
    fb.pitch = pitch;
    fb.init_vector_font(); // Initialize vector font
    // Don't clear - preserve existing content. `alloc_shadow` seeds itself from
    // the current surface, so the existing content survives into the shadow too.
    fb.alloc_shadow();
}

/// Text rows the console advances per scroll, rather than one.
///
/// A scroll copies the WHOLE surface and then marks the whole surface dirty, so
/// it costs the same whether it advances one row or many — and because a full
/// screen scrolls on every newline, that cost was the console's throughput
/// ceiling. Measured on x86_64/KVM at 1920x1080x4 (8.29 MB, mapped uncached —
/// PAT UC-, see arch/x86_64/src/lib.rs): 100 lines of 41 characters took
/// 157.9 s and 220 lines of 1 character took 400.6 s. That is 1.58 s and 1.82 s
/// PER LINE for a 24x difference in bytes, which is what identifies the scroll
/// rather than the UART as the ceiling: the console was not dropping output, it
/// was delivering it at ~0.6 lines/s. Long test output therefore looked
/// truncated, and a harness reading it looked like it had lost bytes.
///
/// Advancing N rows per scroll divides that rate by N. The price is that the
/// console jumps N rows and leaves N blank rows under the cursor — the trade
/// fbcon makes when it has no panning. Removing the cost rather than dividing
/// it means never reading the surface back (a write-back shadow) AND giving it
/// a write-combining mapping; arch/x86_64/src/paging.rs is explicit that a
/// cached alias of host-visible memory is a bug, so that belongs to a lane that
/// can verify the memory type end to end.
const SCROLL_ROWS: usize = 8;

// ── Bitmap Font ───────────────────────────────────────────────────────────────

const fn include_font() -> [u8; 128 * 8] {
    let mut font = [0u8; 128 * 8];
    
    // Numbers 0-9
    font[b'0' as usize * 8 + 1] = 0x3c; font[b'0' as usize * 8 + 2] = 0x66; font[b'0' as usize * 8 + 3] = 0x6e; font[b'0' as usize * 8 + 4] = 0x76; font[b'0' as usize * 8 + 5] = 0x66; font[b'0' as usize * 8 + 6] = 0x3c;
    font[b'1' as usize * 8 + 1] = 0x18; font[b'1' as usize * 8 + 2] = 0x38; font[b'1' as usize * 8 + 3] = 0x18; font[b'1' as usize * 8 + 4] = 0x18; font[b'1' as usize * 8 + 5] = 0x18; font[b'1' as usize * 8 + 6] = 0x3c;
    font[b'2' as usize * 8 + 1] = 0x3c; font[b'2' as usize * 8 + 2] = 0x66; font[b'2' as usize * 8 + 3] = 0x06; font[b'2' as usize * 8 + 4] = 0x0c; font[b'2' as usize * 8 + 5] = 0x30; font[b'2' as usize * 8 + 6] = 0x7e;
    font[b'3' as usize * 8 + 1] = 0x3c; font[b'3' as usize * 8 + 2] = 0x66; font[b'3' as usize * 8 + 3] = 0x1c; font[b'3' as usize * 8 + 4] = 0x06; font[b'3' as usize * 8 + 5] = 0x66; font[b'3' as usize * 8 + 6] = 0x3c;
    font[b'4' as usize * 8 + 1] = 0x0c; font[b'4' as usize * 8 + 2] = 0x1c; font[b'4' as usize * 8 + 3] = 0x3c; font[b'4' as usize * 8 + 4] = 0x6c; font[b'4' as usize * 8 + 5] = 0x7e; font[b'4' as usize * 8 + 6] = 0x0c;
    font[b'5' as usize * 8 + 1] = 0x7e; font[b'5' as usize * 8 + 2] = 0x60; font[b'5' as usize * 8 + 3] = 0x7c; font[b'5' as usize * 8 + 4] = 0x06; font[b'5' as usize * 8 + 5] = 0x66; font[b'5' as usize * 8 + 6] = 0x3c;
    font[b'6' as usize * 8 + 1] = 0x3c; font[b'6' as usize * 8 + 2] = 0x60; font[b'6' as usize * 8 + 3] = 0x7c; font[b'6' as usize * 8 + 4] = 0x66; font[b'6' as usize * 8 + 5] = 0x66; font[b'6' as usize * 8 + 6] = 0x3c;
    font[b'7' as usize * 8 + 1] = 0x7e; font[b'7' as usize * 8 + 2] = 0x06; font[b'7' as usize * 8 + 3] = 0x0c; font[b'7' as usize * 8 + 4] = 0x18; font[b'7' as usize * 8 + 5] = 0x30; font[b'7' as usize * 8 + 6] = 0x30;
    font[b'8' as usize * 8 + 1] = 0x3c; font[b'8' as usize * 8 + 2] = 0x66; font[b'8' as usize * 8 + 3] = 0x3c; font[b'8' as usize * 8 + 4] = 0x66; font[b'8' as usize * 8 + 5] = 0x66; font[b'8' as usize * 8 + 6] = 0x3c;
    font[b'9' as usize * 8 + 1] = 0x3c; font[b'9' as usize * 8 + 2] = 0x66; font[b'9' as usize * 8 + 3] = 0x3e; font[b'9' as usize * 8 + 4] = 0x06; font[b'9' as usize * 8 + 5] = 0x0c; font[b'9' as usize * 8 + 6] = 0x38;

    // Letters (Uppercase A-Z)
    font[b'A' as usize * 8 + 1] = 0x18; font[b'A' as usize * 8 + 2] = 0x3c; font[b'A' as usize * 8 + 3] = 0x66; font[b'A' as usize * 8 + 4] = 0x7e; font[b'A' as usize * 8 + 5] = 0x66; font[b'A' as usize * 8 + 6] = 0x66;
    font[b'B' as usize * 8 + 1] = 0x7c; font[b'B' as usize * 8 + 2] = 0x66; font[b'B' as usize * 8 + 3] = 0x7c; font[b'B' as usize * 8 + 4] = 0x66; font[b'B' as usize * 8 + 5] = 0x66; font[b'B' as usize * 8 + 6] = 0x7c;
    font[b'C' as usize * 8 + 1] = 0x3c; font[b'C' as usize * 8 + 2] = 0x66; font[b'C' as usize * 8 + 3] = 0x60; font[b'C' as usize * 8 + 4] = 0x60; font[b'C' as usize * 8 + 5] = 0x66; font[b'C' as usize * 8 + 6] = 0x3c;
    font[b'D' as usize * 8 + 1] = 0x78; font[b'D' as usize * 8 + 2] = 0x6c; font[b'D' as usize * 8 + 3] = 0x66; font[b'D' as usize * 8 + 4] = 0x66; font[b'D' as usize * 8 + 5] = 0x6c; font[b'D' as usize * 8 + 6] = 0x78;
    font[b'E' as usize * 8 + 1] = 0x7e; font[b'E' as usize * 8 + 2] = 0x60; font[b'E' as usize * 8 + 3] = 0x7c; font[b'E' as usize * 8 + 4] = 0x60; font[b'E' as usize * 8 + 5] = 0x60; font[b'E' as usize * 8 + 6] = 0x7e;
    font[b'F' as usize * 8 + 1] = 0x7e; font[b'F' as usize * 8 + 2] = 0x60; font[b'F' as usize * 8 + 3] = 0x7c; font[b'F' as usize * 8 + 4] = 0x60; font[b'F' as usize * 8 + 5] = 0x60; font[b'F' as usize * 8 + 6] = 0x60;
    font[b'G' as usize * 8 + 1] = 0x3c; font[b'G' as usize * 8 + 2] = 0x66; font[b'G' as usize * 8 + 3] = 0x60; font[b'G' as usize * 8 + 4] = 0x6e; font[b'G' as usize * 8 + 5] = 0x66; font[b'G' as usize * 8 + 6] = 0x3c;
    font[b'H' as usize * 8 + 1] = 0x66; font[b'H' as usize * 8 + 2] = 0x66; font[b'H' as usize * 8 + 3] = 0x7e; font[b'H' as usize * 8 + 4] = 0x66; font[b'H' as usize * 8 + 5] = 0x66; font[b'H' as usize * 8 + 6] = 0x66;
    font[b'I' as usize * 8 + 1] = 0x3c; font[b'I' as usize * 8 + 2] = 0x18; font[b'I' as usize * 8 + 3] = 0x18; font[b'I' as usize * 8 + 4] = 0x18; font[b'I' as usize * 8 + 5] = 0x18; font[b'I' as usize * 8 + 6] = 0x3c;
    font[b'J' as usize * 8 + 1] = 0x1e; font[b'J' as usize * 8 + 2] = 0x0c; font[b'J' as usize * 8 + 3] = 0x0c; font[b'J' as usize * 8 + 4] = 0x0c; font[b'J' as usize * 8 + 5] = 0xcc; font[b'J' as usize * 8 + 6] = 0x78;
    font[b'K' as usize * 8 + 1] = 0x66; font[b'K' as usize * 8 + 2] = 0x6c; font[b'K' as usize * 8 + 3] = 0x78; font[b'K' as usize * 8 + 4] = 0x7c; font[b'K' as usize * 8 + 5] = 0x6e; font[b'K' as usize * 8 + 6] = 0x67;
    font[b'L' as usize * 8 + 1] = 0x60; font[b'L' as usize * 8 + 2] = 0x60; font[b'L' as usize * 8 + 3] = 0x60; font[b'L' as usize * 8 + 4] = 0x60; font[b'L' as usize * 8 + 5] = 0x60; font[b'L' as usize * 8 + 6] = 0x7e;
    font[b'M' as usize * 8 + 1] = 0x63; font[b'M' as usize * 8 + 2] = 0x77; font[b'M' as usize * 8 + 3] = 0x7f; font[b'M' as usize * 8 + 4] = 0x6b; font[b'M' as usize * 8 + 5] = 0x63; font[b'M' as usize * 8 + 6] = 0x63;
    font[b'N' as usize * 8 + 1] = 0x66; font[b'N' as usize * 8 + 2] = 0x76; font[b'N' as usize * 8 + 3] = 0x7e; font[b'N' as usize * 8 + 4] = 0x7e; font[b'N' as usize * 8 + 5] = 0x6e; font[b'N' as usize * 8 + 6] = 0x66;
    font[b'O' as usize * 8 + 1] = 0x3c; font[b'O' as usize * 8 + 2] = 0x66; font[b'O' as usize * 8 + 3] = 0x66; font[b'O' as usize * 8 + 4] = 0x66; font[b'O' as usize * 8 + 5] = 0x66; font[b'O' as usize * 8 + 6] = 0x3c;
    font[b'P' as usize * 8 + 1] = 0x7c; font[b'P' as usize * 8 + 2] = 0x66; font[b'P' as usize * 8 + 3] = 0x7c; font[b'P' as usize * 8 + 4] = 0x60; font[b'P' as usize * 8 + 5] = 0x60; font[b'P' as usize * 8 + 6] = 0x60;
    font[b'Q' as usize * 8 + 1] = 0x3c; font[b'Q' as usize * 8 + 2] = 0x66; font[b'Q' as usize * 8 + 3] = 0x66; font[b'Q' as usize * 8 + 4] = 0x66; font[b'Q' as usize * 8 + 5] = 0x3c; font[b'Q' as usize * 8 + 6] = 0x0e;
    font[b'R' as usize * 8 + 1] = 0x7c; font[b'R' as usize * 8 + 2] = 0x66; font[b'R' as usize * 8 + 3] = 0x7c; font[b'R' as usize * 8 + 4] = 0x6c; font[b'R' as usize * 8 + 5] = 0x66; font[b'R' as usize * 8 + 6] = 0x66;
    font[b'S' as usize * 8 + 1] = 0x3c; font[b'S' as usize * 8 + 2] = 0x60; font[b'S' as usize * 8 + 3] = 0x3c; font[b'S' as usize * 8 + 4] = 0x06; font[b'S' as usize * 8 + 5] = 0x66; font[b'S' as usize * 8 + 6] = 0x3c;
    font[b'T' as usize * 8 + 1] = 0x7e; font[b'T' as usize * 8 + 2] = 0x18; font[b'T' as usize * 8 + 3] = 0x18; font[b'T' as usize * 8 + 4] = 0x18; font[b'T' as usize * 8 + 5] = 0x18; font[b'T' as usize * 8 + 6] = 0x18;
    font[b'U' as usize * 8 + 1] = 0x66; font[b'U' as usize * 8 + 2] = 0x66; font[b'U' as usize * 8 + 3] = 0x66; font[b'U' as usize * 8 + 4] = 0x66; font[b'U' as usize * 8 + 5] = 0x66; font[b'U' as usize * 8 + 6] = 0x3c;
    font[b'V' as usize * 8 + 1] = 0x66; font[b'V' as usize * 8 + 2] = 0x66; font[b'V' as usize * 8 + 3] = 0x66; font[b'V' as usize * 8 + 4] = 0x66; font[b'V' as usize * 8 + 5] = 0x3c; font[b'V' as usize * 8 + 6] = 0x18;
    font[b'W' as usize * 8 + 1] = 0x63; font[b'W' as usize * 8 + 2] = 0x63; font[b'W' as usize * 8 + 3] = 0x6b; font[b'W' as usize * 8 + 4] = 0x7f; font[b'W' as usize * 8 + 5] = 0x77; font[b'W' as usize * 8 + 6] = 0x63;
    font[b'X' as usize * 8 + 1] = 0x66; font[b'X' as usize * 8 + 2] = 0x66; font[b'X' as usize * 8 + 3] = 0x3c; font[b'X' as usize * 8 + 4] = 0x3c; font[b'X' as usize * 8 + 5] = 0x66; font[b'X' as usize * 8 + 6] = 0x66;
    font[b'Y' as usize * 8 + 1] = 0x66; font[b'Y' as usize * 8 + 2] = 0x66; font[b'Y' as usize * 8 + 3] = 0x3c; font[b'Y' as usize * 8 + 4] = 0x18; font[b'Y' as usize * 8 + 5] = 0x18; font[b'Y' as usize * 8 + 6] = 0x18;
    font[b'Z' as usize * 8 + 1] = 0x7e; font[b'Z' as usize * 8 + 2] = 0x06; font[b'Z' as usize * 8 + 3] = 0x0c; font[b'Z' as usize * 8 + 4] = 0x18; font[b'Z' as usize * 8 + 5] = 0x30; font[b'Z' as usize * 8 + 6] = 0x7e;

    // Lowercase letters (a-z)
    font[b'a' as usize * 8 + 3] = 0x3c; font[b'a' as usize * 8 + 4] = 0x06; font[b'a' as usize * 8 + 5] = 0x3e; font[b'a' as usize * 8 + 6] = 0x66; font[b'a' as usize * 8 + 7] = 0x3b;
    font[b'b' as usize * 8 + 1] = 0x60; font[b'b' as usize * 8 + 2] = 0x60; font[b'b' as usize * 8 + 3] = 0x7c; font[b'b' as usize * 8 + 4] = 0x66; font[b'b' as usize * 8 + 5] = 0x66; font[b'b' as usize * 8 + 6] = 0x7c;
    font[b'c' as usize * 8 + 3] = 0x3c; font[b'c' as usize * 8 + 4] = 0x66; font[b'c' as usize * 8 + 5] = 0x60; font[b'c' as usize * 8 + 6] = 0x66; font[b'c' as usize * 8 + 7] = 0x3c;
    font[b'd' as usize * 8 + 1] = 0x06; font[b'd' as usize * 8 + 2] = 0x06; font[b'd' as usize * 8 + 3] = 0x3e; font[b'd' as usize * 8 + 4] = 0x66; font[b'd' as usize * 8 + 5] = 0x66; font[b'd' as usize * 8 + 6] = 0x3e;
    font[b'e' as usize * 8 + 3] = 0x3c; font[b'e' as usize * 8 + 4] = 0x66; font[b'e' as usize * 8 + 5] = 0x7e; font[b'e' as usize * 8 + 6] = 0x60; font[b'e' as usize * 8 + 7] = 0x3c;
    font[b'f' as usize * 8 + 1] = 0x1c; font[b'f' as usize * 8 + 2] = 0x30; font[b'f' as usize * 8 + 3] = 0x7c; font[b'f' as usize * 8 + 4] = 0x30; font[b'f' as usize * 8 + 5] = 0x30; font[b'f' as usize * 8 + 6] = 0x30;
    font[b'g' as usize * 8 + 3] = 0x3e; font[b'g' as usize * 8 + 4] = 0x66; font[b'g' as usize * 8 + 5] = 0x66; font[b'g' as usize * 8 + 6] = 0x3e; font[b'g' as usize * 8 + 7] = 0x06; font[b'g' as usize * 8 + 8] = 0x3c;
    font[b'h' as usize * 8 + 1] = 0x60; font[b'h' as usize * 8 + 2] = 0x60; font[b'h' as usize * 8 + 3] = 0x7c; font[b'h' as usize * 8 + 4] = 0x66; font[b'h' as usize * 8 + 5] = 0x66; font[b'h' as usize * 8 + 6] = 0x66;
    font[b'i' as usize * 8 + 1] = 0x18; font[b'i' as usize * 8 + 3] = 0x38; font[b'i' as usize * 8 + 4] = 0x18; font[b'i' as usize * 8 + 5] = 0x18; font[b'i' as usize * 8 + 6] = 0x3c;
    font[b'j' as usize * 8 + 1] = 0x0c; font[b'j' as usize * 8 + 3] = 0x1c; font[b'j' as usize * 8 + 4] = 0x0c; font[b'j' as usize * 8 + 5] = 0x0c; font[b'j' as usize * 8 + 6] = 0x0c; font[b'j' as usize * 8 + 7] = 0x4c; font[b'j' as usize * 8 + 8] = 0x38;
    font[b'k' as usize * 8 + 1] = 0x60; font[b'k' as usize * 8 + 2] = 0x60; font[b'k' as usize * 8 + 3] = 0x66; font[b'k' as usize * 8 + 4] = 0x6c; font[b'k' as usize * 8 + 5] = 0x78; font[b'k' as usize * 8 + 6] = 0x66;
    font[b'l' as usize * 8 + 1] = 0x30; font[b'l' as usize * 8 + 2] = 0x30; font[b'l' as usize * 8 + 3] = 0x30; font[b'l' as usize * 8 + 4] = 0x30; font[b'l' as usize * 8 + 5] = 0x30; font[b'l' as usize * 8 + 6] = 0x1c;
    font[b'm' as usize * 8 + 3] = 0x6c; font[b'm' as usize * 8 + 4] = 0xfe; font[b'm' as usize * 8 + 5] = 0xfe; font[b'm' as usize * 8 + 6] = 0xd6; font[b'm' as usize * 8 + 7] = 0xc6;
    font[b'n' as usize * 8 + 3] = 0x7c; font[b'n' as usize * 8 + 4] = 0x66; font[b'n' as usize * 8 + 5] = 0x66; font[b'n' as usize * 8 + 6] = 0x66; font[b'n' as usize * 8 + 7] = 0x66;
    font[b'o' as usize * 8 + 3] = 0x3c; font[b'o' as usize * 8 + 4] = 0x66; font[b'o' as usize * 8 + 5] = 0x66; font[b'o' as usize * 8 + 6] = 0x66; font[b'o' as usize * 8 + 7] = 0x3c;
    font[b'p' as usize * 8 + 3] = 0x7c; font[b'p' as usize * 8 + 4] = 0x66; font[b'p' as usize * 8 + 5] = 0x7c; font[b'p' as usize * 8 + 6] = 0x60; font[b'p' as usize * 8 + 7] = 0x60;
    font[b'q' as usize * 8 + 3] = 0x3e; font[b'q' as usize * 8 + 4] = 0x66; font[b'q' as usize * 8 + 5] = 0x3e; font[b'q' as usize * 8 + 6] = 0x06; font[b'q' as usize * 8 + 7] = 0x06;
    font[b'r' as usize * 8 + 3] = 0x7c; font[b'r' as usize * 8 + 4] = 0x66; font[b'r' as usize * 8 + 5] = 0x60; font[b'r' as usize * 8 + 6] = 0x60; font[b'r' as usize * 8 + 7] = 0x60;
    font[b's' as usize * 8 + 3] = 0x3e; font[b's' as usize * 8 + 4] = 0x60; font[b's' as usize * 8 + 5] = 0x3c; font[b's' as usize * 8 + 6] = 0x06; font[b's' as usize * 8 + 7] = 0x7c;
    font[b't' as usize * 8 + 1] = 0x18; font[b't' as usize * 8 + 2] = 0x18; font[b't' as usize * 8 + 3] = 0x7e; font[b't' as usize * 8 + 4] = 0x18; font[b't' as usize * 8 + 5] = 0x18; font[b't' as usize * 8 + 6] = 0x1c;
    font[b'u' as usize * 8 + 3] = 0x66; font[b'u' as usize * 8 + 4] = 0x66; font[b'u' as usize * 8 + 5] = 0x66; font[b'u' as usize * 8 + 6] = 0x66; font[b'u' as usize * 8 + 7] = 0x3e;
    font[b'v' as usize * 8 + 3] = 0x66; font[b'v' as usize * 8 + 4] = 0x66; font[b'v' as usize * 8 + 5] = 0x66; font[b'v' as usize * 8 + 6] = 0x3c; font[b'v' as usize * 8 + 7] = 0x18;
    font[b'w' as usize * 8 + 3] = 0x63; font[b'w' as usize * 8 + 4] = 0x6b; font[b'w' as usize * 8 + 5] = 0x7f; font[b'w' as usize * 8 + 6] = 0x3e; font[b'w' as usize * 8 + 7] = 0x36;
    font[b'x' as usize * 8 + 3] = 0x66; font[b'x' as usize * 8 + 4] = 0x3c; font[b'x' as usize * 8 + 5] = 0x18; font[b'x' as usize * 8 + 6] = 0x3c; font[b'x' as usize * 8 + 7] = 0x66;
    font[b'y' as usize * 8 + 3] = 0x66; font[b'y' as usize * 8 + 4] = 0x66; font[b'y' as usize * 8 + 5] = 0x3e; font[b'y' as usize * 8 + 6] = 0x06; font[b'y' as usize * 8 + 7] = 0x3c;
    font[b'z' as usize * 8 + 3] = 0x7e; font[b'z' as usize * 8 + 4] = 0x0c; font[b'z' as usize * 8 + 5] = 0x18; font[b'z' as usize * 8 + 6] = 0x30; font[b'z' as usize * 8 + 7] = 0x7e;

    // Symbols
    font[b'[' as usize * 8 + 1] = 0x3c; font[b'[' as usize * 8 + 2] = 0x30; font[b'[' as usize * 8 + 3] = 0x30; font[b'[' as usize * 8 + 4] = 0x30; font[b'[' as usize * 8 + 5] = 0x30; font[b'[' as usize * 8 + 6] = 0x3c;
    font[b']' as usize * 8 + 1] = 0x3c; font[b']' as usize * 8 + 2] = 0x0c; font[b']' as usize * 8 + 3] = 0x0c; font[b']' as usize * 8 + 4] = 0x0c; font[b']' as usize * 8 + 5] = 0x0c; font[b']' as usize * 8 + 6] = 0x3c;
    font[b'(' as usize * 8 + 1] = 0x0c; font[b'(' as usize * 8 + 2] = 0x18; font[b'(' as usize * 8 + 3] = 0x18; font[b'(' as usize * 8 + 4] = 0x18; font[b'(' as usize * 8 + 5] = 0x18; font[b'(' as usize * 8 + 6] = 0x0c;
    font[b')' as usize * 8 + 1] = 0x30; font[b')' as usize * 8 + 2] = 0x18; font[b')' as usize * 8 + 3] = 0x18; font[b')' as usize * 8 + 4] = 0x18; font[b')' as usize * 8 + 5] = 0x18; font[b')' as usize * 8 + 6] = 0x30;
    font[b'>' as usize * 8 + 2] = 0x60; font[b'>' as usize * 8 + 3] = 0x30; font[b'>' as usize * 8 + 4] = 0x18; font[b'>' as usize * 8 + 5] = 0x30; font[b'>' as usize * 8 + 6] = 0x60;
    font[b'-' as usize * 8 + 4] = 0x7e;
    font[b'/' as usize * 8 + 1] = 0x06; font[b'/' as usize * 8 + 2] = 0x0c; font[b'/' as usize * 8 + 3] = 0x18; font[b'/' as usize * 8 + 4] = 0x30; font[b'/' as usize * 8 + 5] = 0x60; font[b'/' as usize * 8 + 6] = 0xc0;
    font[b'_' as usize * 8 + 7] = 0xff;
    font[b'*' as usize * 8 + 2] = 0x66; font[b'*' as usize * 8 + 3] = 0x3c; font[b'*' as usize * 8 + 4] = 0xff; font[b'*' as usize * 8 + 5] = 0x3c; font[b'*' as usize * 8 + 6] = 0x66;
    font[b'+' as usize * 8 + 2] = 0x18; font[b'+' as usize * 8 + 3] = 0x18; font[b'+' as usize * 8 + 4] = 0x7e; font[b'+' as usize * 8 + 5] = 0x18; font[b'+' as usize * 8 + 6] = 0x18;
    font[b'=' as usize * 8 + 3] = 0x7e; font[b'=' as usize * 8 + 5] = 0x7e;
    font[b'?' as usize * 8 + 1] = 0x3c; font[b'?' as usize * 8 + 2] = 0x66; font[b'?' as usize * 8 + 3] = 0x06; font[b'?' as usize * 8 + 4] = 0x0c; font[b'?' as usize * 8 + 6] = 0x18;
    font[b'#' as usize * 8 + 2] = 0x66; font[b'#' as usize * 8 + 3] = 0x7e; font[b'#' as usize * 8 + 4] = 0x66; font[b'#' as usize * 8 + 5] = 0x7e; font[b'#' as usize * 8 + 6] = 0x66;
    font[b':' as usize * 8 + 2] = 0x18; font[b':' as usize * 8 + 5] = 0x18;
    font[b'.' as usize * 8 + 6] = 0x18;
    font[b',' as usize * 8 + 6] = 0x18; font[b',' as usize * 8 + 7] = 0x10;
    font[b'!' as usize * 8 + 1] = 0x18; font[b'!' as usize * 8 + 2] = 0x18; font[b'!' as usize * 8 + 3] = 0x18; font[b'!' as usize * 8 + 4] = 0x18; font[b'!' as usize * 8 + 6] = 0x18;
    font[b' ' as usize * 8 + 0] = 0x00;

    font
}
