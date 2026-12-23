//! Virtual terminals — `tty1`..`tty6` sharing one framebuffer console.
//!
//! # What a VT is here
//!
//! The framebuffer console and the DRM scanout are the same surface (see the
//! "Scanout ownership" block in `drivers/src/framebuffer.rs`), and that file
//! already answers "who owns the display" for N=1 by claiming it from the
//! *present itself* rather than from an ioctl allow-list. A VT is that same
//! question for N=6: which console owns the surface right now.
//!
//! What N>1 adds is **memory**. With one console the surface is the state — a
//! yielded console has nothing to come back to, which is why reclaiming it used
//! to clear the screen and print a banner. With six, each console needs its own
//! text so a switch can put it back, so this module keeps a character-cell
//! mirror of every VT and repaints the target on switch. The framebuffer keeps
//! doing all the drawing; this module only decides *what* is on screen and
//! remembers what was.
//!
//! # Why the mirror is a mirror and not the renderer
//!
//! `Framebuffer::putc` is the tree's only VT emulator and it draws straight to
//! pixels — it has no cell memory to copy. Rather than move that parser here
//! (a rewrite of the one thing on the console path that is known to work), this
//! module runs a *second* pass of the same rules over the same byte stream and
//! stores the result. [`Screen::putc`] is therefore a deliberate transcription
//! of `Framebuffer::putc` + `handle_csi`; the two must move together, and the
//! scroll geometry is read back from the framebuffer at runtime
//! (`fb_vt_scroll_rows`) rather than duplicated as a constant, because that one
//! is a silent-divergence hazard: a mismatched scroll step desyncs the cursor
//! and every later repaint lands text on the wrong row.
//!
//! # Locks and contexts
//!
//! [`console_out`] runs wherever the kernel prints, which includes IRQ context
//! (the framebuffer console is driven from the timer IRQ drain). It therefore
//! never blocks and never calls into the `drivers` crate: it `try_lock`s
//! [`SCREENS`] and counts a drop if it loses, and it reads the console geometry
//! from a cache that only task context refreshes. [`switch_request`] is the
//! same story one step further — it is called from the input drain, so it is a
//! single atomic store and the real work happens later in [`poll_deferred`].
//!
//! # Storage
//!
//! Every static here is a zero image so the ~865 KB of cell buffers land in
//! `.bss`. A single non-zero byte anywhere in the aggregate makes LLVM emit the
//! whole thing as an explicit initialiser in `.data`, which is exactly the cost
//! former work-tracker item 15 recorded. Two fields would otherwise have non-zero defaults
//! and are encoded around it: foreground colour is stored XOR-inverted so the
//! default white is zero (see [`FG_XOR`]), and the keyboard mode is stored
//! biased by one so zero means "never set — `K_XLATE`".

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use crate::pty::PairId;
use spin::Mutex;

// ── Geometry ──────────────────────────────────────────────────────────────────

/// Number of virtual consoles: `/dev/tty1` .. `/dev/tty6`.
pub const VT_COUNT: usize = 6;

/// Cell-grid bound. The framebuffer console is 8x16 cells, so 1920x1080 is
/// 240x67 and 1280x800 is 160x50 (`fb_console_size`); this leaves headroom for
/// a wider mode without letting the table grow without bound. Text outside the
/// bound is dropped by the mirror, not by the console — a repaint of an
/// over-wide console loses the right-hand columns rather than corrupting.
pub const VT_COLS: usize = 256;
/// Cell-grid bound, rows. See [`VT_COLS`].
pub const VT_ROWS: usize = 72;

/// Geometry assumed until task context reads the real console size. Matches the
/// `kernel_console_winsize` fallback, so a mirror built before the framebuffer
/// exists agrees with what programs were told.
const DEFAULT_COLS: usize = 80;
const DEFAULT_ROWS: usize = 24;

/// Foreground colours are stored XOR'd with this so the console default
/// (0xFFFFFF, white) encodes as zero and the cell table is a zero image.
/// A plain "0 means default" sentinel would have made `SGR 30` (black) and
/// "unset" the same value; XOR is a bijection, so every colour round-trips.
const FG_XOR: u32 = 0x00FF_FFFF;

/// Blank cell: no glyph, default colour. Zero, which is the whole point.
const BLANK: u64 = 0;

fn cell(ch: u32, fg_enc: u32) -> u64 { ((fg_enc as u64) << 32) | ch as u64 }

// ── Framebuffer bridge ────────────────────────────────────────────────────────
//
// The tty crate depends on `ipc`, `sched` and `spin` only — deliberately, and
// adding `drivers` would invert the dependency (the framebuffer console is a
// driver, the VT layer is policy above it). The two halves talk through
// `#[no_mangle]` symbols, which is the same seam `kernel_set_console_enabled`
// and `kernel_console_winsize` already use for exactly this reason.

extern "C" {
    /// Clear the surface and reset the console cursor. Starts a repaint; does
    /// not flush.
    fn fb_vt_repaint_begin();
    /// Draw one row of `len` packed cells (`(fg_enc << 32) | ch`) at text row
    /// `row`. Blank cells are skipped — `fb_vt_repaint_begin` already blanked.
    fn fb_vt_paint_row(row: u32, cells: *const u64, len: u32);
    /// Park the console cursor at `(col, row)`, restore the SGR foreground and
    /// the tab stops, reset the escape parser, then flush the whole repaint in
    /// one transfer.
    fn fb_vt_repaint_end(col: u32, row: u32, fg: u32, sgr: u64, tabs: &crate::wcwidth::TabStops);
    /// Enable or disable framebuffer console output. No clear, no banner.
    fn fb_vt_console_gate(enabled: bool);
    /// True while a DRM open holds the scanout.
    fn fb_vt_scanout_owned() -> bool;
    /// Drop any DRM scanout claim, unconditionally.
    fn fb_vt_scanout_revoke();
    fn drm_vt_graphics_restore(vt: u32);
    /// Text rows the console advances per scroll (`SCROLL_ROWS`).
    fn fb_vt_scroll_rows() -> u32;
    /// Console size in character cells, or the 80x24 fallback.
    fn kernel_console_winsize(rows: *mut u16, cols: *mut u16);
    /// VT `n` (1-based) is now on screen: force `SYN_DROPPED` onto every evdev
    /// queue pinned to it, so a client that was gated off resynchronises
    /// instead of replaying state from before the switch.
    ///
    /// The seam runs this way round because `evdev-server` already depends on
    /// `tty-server` for [`chord_key`]; naming it back directly would be a
    /// cycle.
    fn evdev_vt_activated(n: u32);
    /// Tell the pollers of `/sys/class/tty/tty0/active`. Task context.
    fn sysfs_vt_switched();
    fn kernel_ctrl_alt_del();
    /// A session on VT `n` (1-based) begins or ends, see [`GRAPHICAL_ENDS`] ff.:
    /// revoke the input devices opened on it that are not to stay. `owner` is
    /// the graphical one's process, 0 when it is dead. Task context, no lock held.
    fn evdev_vt_session(n: u32, owner: u32, what: u32);
    fn evdev_logins_kept();
    /// Draw `len` bytes of a text session's output through the framebuffer
    /// console's own VT emulator and flush once. A no-op while the console is
    /// gated off. Task context only.
    fn kernel_vt_fb_write(p: *const u8, len: usize);
    fn arch_interrupt_save() -> usize;
    fn arch_interrupt_restore(f: usize);
}

// ── Per-VT text mirror ────────────────────────────────────────────────────────

/// Escape-parser states, mirroring `EscState` in `drivers/src/framebuffer.rs`.
/// Numeric rather than an enum so the zero value (Ground) is the zero image.
const ESC_GROUND: u8 = 0;
const ESC_ESC: u8 = 1;
const ESC_CSI: u8 = 2;
const ESC_OSC: u8 = 3;
const ESC_OSC_ESC: u8 = 4;
const ESC_DISCARD1: u8 = 5;

/// One VT's text plane: what a repaint puts back on screen.
struct Screen {
    /// Row-major, stride [`VT_COLS`] regardless of the live console width, so
    /// a geometry change only invalidates content, never indexing.
    cells: [u64; VT_COLS * VT_ROWS],
    cur_col: u32,
    cur_row: u32,
    /// Effective SGR colours: the low 24 bits are the foreground, XOR-encoded
    /// (see [`FG_XOR`]); the top byte is the background's xterm-256 palette
    /// index (0 = default black), so a cell's upper word is exactly this.
    fg_enc: u32,
    /// SGR state before bold/reverse are resolved into `fg_enc` (`sfg` XOR-encoded).
    sfg: u32,
    sbg: u8,
    bold: bool,
    rev: bool,
    /// SGR 2 / 4 / 5 pen state (resolved into colours by [`sgr_resolve`]).
    dim: bool,
    ul: bool,
    blink: bool,
    /// DECTCEM (`CSI ? 25 l`) hid the cursor.
    cursor_hidden: bool,
    /// DECSTBM margins `[reg_top, reg_bot)`; `reg_bot == 0` = whole screen.
    reg_top: u32,
    reg_bot: u32,
    /// DECOM.
    origin: bool,
    /// G0/G1 are DEC Special Graphics; `shift_out` selects G1 (SO/SI).
    g0_gfx: bool,
    g1_gfx: bool,
    shift_out: bool,
    cs_target: u8,
    /// `ESC 7` / `CSI s` save slot.
    saved_col: u32,
    saved_row: u32,
    esc: u8,
    params_len: u8,
    params: [u8; 32],
    /// UTF-8 continuation bytes still expected, and the accumulator.
    utf8_left: u8,
    utf8_acc: u32,
    /// Tab stops (`ESC H`, `CSI g`); every 8 columns until changed, and after `ESC c`.
    tabs: crate::wcwidth::TabStops,
    /// Last printed graphic character, for `CSI n b` (REP); 0 = none.
    last_char: u32,
    /// DECAWM (`CSI ? 7 h/l`); on by default.
    autowrap: bool,
    /// A character was just written in the last column: the cursor stays
    /// there and the wrap to the next line happens only when the next
    /// graphic character arrives (xterm / Linux `need_wrap`). Writing the
    /// bottom-right cell therefore does not scroll.
    wrap_pending: bool,
}

/// Low half of the second cell of a double-width character. Never a real code
/// point (above U+10FFFF), so it cannot collide with text.
pub const WIDE_CONT: u32 = 0x8000_0000;

impl Screen {
    const fn new() -> Self {
        Self {
            cells: [BLANK; VT_COLS * VT_ROWS],
            cur_col: 0,
            cur_row: 0,
            fg_enc: 0,
            sfg: 0,
            sbg: 0,
            bold: false,
            rev: false,
            dim: false,
            ul: false,
            blink: false,
            cursor_hidden: false,
            reg_top: 0,
            reg_bot: 0,
            origin: false,
            g0_gfx: false,
            g1_gfx: false,
            shift_out: false,
            cs_target: 0,
            saved_col: 0,
            saved_row: 0,
            esc: ESC_GROUND,
            params_len: 0,
            params: [0; 32],
            utf8_left: 0,
            utf8_acc: 0,
            tabs: crate::wcwidth::TabStops::default_stops(),
            last_char: 0,
            autowrap: true,
            wrap_pending: false,
        }
    }

    fn blank(&mut self) {
        self.cells = [BLANK; VT_COLS * VT_ROWS];
        self.cur_col = 0;
        self.cur_row = 0;
        self.fg_enc = 0;
        self.sfg = 0;
        self.sbg = 0;
        self.bold = false;
        self.rev = false;
        self.dim = false;
        self.ul = false;
        self.blink = false;
        self.cursor_hidden = false;
        self.reg_top = 0;
        self.reg_bot = 0;
        self.origin = false;
        self.g0_gfx = false;
        self.g1_gfx = false;
        self.shift_out = false;
        self.esc = ESC_GROUND;
        self.params_len = 0;
        self.utf8_left = 0;
        self.tabs = crate::wcwidth::TabStops::default_stops();
        self.last_char = 0;
        self.autowrap = true;
        self.wrap_pending = false;
    }

    /// An erased cell: no glyph, the current background.
    #[inline]
    fn blank_cell(&self) -> u64 { ((self.fg_enc >> 24) as u64) << 56 }

    /// Margins as `(top, bottom_exclusive)`.
    fn region(&self, rows: usize) -> (usize, usize) {
        let rows = rows.min(VT_ROWS);
        let b = if self.reg_bot == 0 { rows } else { (self.reg_bot as usize).min(rows) };
        ((self.reg_top as usize).min(b.saturating_sub(1)), b)
    }

    /// Scroll `[t, b)` up one row; the cursor stays.
    fn region_up(&mut self, t: usize, b: usize) {
        self.cells.copy_within((t + 1) * VT_COLS..b * VT_COLS, t * VT_COLS);
        self.blank_span(b - 1, 0, VT_COLS);
    }

    /// Scroll `[t, b)` down one row; the cursor stays.
    fn region_down(&mut self, t: usize, b: usize) {
        self.cells.copy_within(t * VT_COLS..(b - 1) * VT_COLS, (t + 1) * VT_COLS);
        self.blank_span(t, 0, VT_COLS);
    }

    /// Line feed: scroll the region at its bottom margin; with no region this
    /// is the console's multi-row scroll at the screen end.
    fn line_feed(&mut self, rows: usize, scroll_rows: usize) {
        let (t, b) = self.region(rows);
        if t == 0 && b == rows {
            self.cur_row += 1;
            if self.cur_row as usize >= rows { self.scroll(rows, scroll_rows); }
        } else if self.cur_row as usize + 1 == b {
            self.region_up(t, b);
        } else if (self.cur_row as usize) + 1 < rows {
            self.cur_row += 1;
        }
    }

    fn abs_row(&self, r: usize, rows: usize) -> usize {
        let (t, b) = self.region(rows);
        if self.origin { (t + r).min(b - 1) } else { r.min(rows - 1) }
    }

    #[inline]
    fn is_cont(&self, col: usize, row: usize) -> bool {
        col < VT_COLS && row < VT_ROWS && self.cells[row * VT_COLS + col] as u32 == WIDE_CONT
    }

    /// About to overwrite `[c0, c1)`: a double-width character that straddles
    /// either edge loses its other half, which is blanked so no half glyph
    /// survives.
    fn split_wide(&mut self, row: usize, c0: usize, c1: usize) {
        if row >= VT_ROWS { return; }
        if c0 > 0 && self.is_cont(c0, row) { { let b = self.blank_cell(); self.cells[row * VT_COLS + c0 - 1] = b; } }
        if c1 < VT_COLS && self.is_cont(c1, row) { { let b = self.blank_cell(); self.cells[row * VT_COLS + c1] = b; } }
    }

    #[inline]
    fn put_cell(&mut self, col: usize, row: usize, ch: u32) {
        if col >= VT_COLS || row >= VT_ROWS { return; }
        self.split_wide(row, col, col + 1);
        let fg = self.fg_enc;
        let i = row * VT_COLS + col;
        self.cells[i] = cell(ch, fg);
    }

    /// Blank `[c0, c1)` of `row`.
    fn blank_span(&mut self, row: usize, c0: usize, c1: usize) {
        if row >= VT_ROWS { return; }
        let c1 = c1.min(VT_COLS);
        self.split_wide(row, c0.min(c1), c1);
        let base = row * VT_COLS;
        let b = self.blank_cell();
        for c in c0.min(c1)..c1 { self.cells[base + c] = b; }
    }

    /// Mirror of `Framebuffer::scroll_px` in text terms: advance by
    /// `scroll_rows` rows at once, blanking what that exposes.
    ///
    /// The multi-row step is not an optimisation here — it is fidelity. The
    /// console really does jump `SCROLL_ROWS` rows per scroll (a full-surface
    /// copy costs the same whether it moves one row or eight, and that copy was
    /// the console's throughput ceiling), so a mirror that scrolled one row at a
    /// time would put the cursor eight rows off after the first overflow and
    /// every repaint afterwards would be wrong.
    fn scroll(&mut self, rows: usize, scroll_rows: usize) {
        let shift = scroll_rows.min(rows.saturating_sub(1)).max(1);
        if shift >= rows {
            self.blank();
            return;
        }
        let keep = rows - shift;
        self.cells.copy_within(shift * VT_COLS..(shift + keep) * VT_COLS, 0);
        for r in keep..rows { self.blank_span(r, 0, VT_COLS); }
        self.cur_row = self.cur_row.saturating_sub(shift as u32);
    }

    /// Feed one byte, mirroring `Framebuffer::putc`.
    fn putc(&mut self, c: u8, cols: usize, rows: usize, scroll_rows: usize) {
        if cols == 0 || rows == 0 { return; }

        if c == 0x1b {
            self.esc = if self.esc == ESC_OSC { ESC_OSC_ESC } else { ESC_ESC };
            self.params_len = 0;
            return;
        }

        match self.esc {
            ESC_GROUND => {}
            ESC_ESC => {
                self.wrap_pending = false;
                self.esc = match c {
                    b'[' => { self.params_len = 0; ESC_CSI }
                    b']' => ESC_OSC,
                    b'(' | b')' => { self.cs_target = c; ESC_DISCARD1 }
                    b'*' | b'+' | b'#' | b'%' => { self.cs_target = 0; ESC_DISCARD1 }
                    b'c' => { self.g0_gfx = false; self.g1_gfx = false; self.shift_out = false; self.cursor_hidden = false;
                              self.tabs = crate::wcwidth::TabStops::default_stops(); ESC_GROUND }
                    b'7' => { self.saved_col = self.cur_col; self.saved_row = self.cur_row; ESC_GROUND }
                    b'8' => { self.cur_col = self.saved_col; self.cur_row = self.saved_row; ESC_GROUND }
                    // ESC M — reverse index.
                    b'M' => {
                        let (t, b) = self.region(rows);
                        if self.cur_row as usize == t { self.region_down(t, b); }
                        else { self.cur_row = self.cur_row.saturating_sub(1); }
                        ESC_GROUND
                    }
                    b'D' => { self.line_feed(rows, scroll_rows); ESC_GROUND }
                    b'E' => { self.cur_col = 0; self.line_feed(rows, scroll_rows); ESC_GROUND }
                    // ESC H — HTS, set a tab stop at the cursor.
                    b'H' => { self.tabs.set(self.cur_col as usize); ESC_GROUND }
                    _ => ESC_GROUND,
                };
                return;
            }
            ESC_CSI => {
                if (0x20..=0x3f).contains(&c) {
                    let n = self.params_len as usize;
                    if n < self.params.len() {
                        self.params[n] = c;
                        self.params_len += 1;
                    }
                } else if (0x40..=0x7e).contains(&c) {
                    let (params, len) = (self.params, self.params_len as usize);
                    self.esc = ESC_GROUND;
                    if c == b'b' && params[..len].first() != Some(&b'?') {
                        // REP: print the last graphic character n more times.
                        let n = params[..len].iter().take_while(|b| b.is_ascii_digit())
                            .fold(0usize, |a, b| (a * 10 + (b - b'0') as usize).min(65535)).max(1);
                        let ch = self.last_char;
                        if let Some(chr) = char::from_u32(ch).filter(|_| ch != 0) {
                            let mut buf = [0u8; 4];
                            let bytes = chr.encode_utf8(&mut buf).as_bytes();
                            for _ in 0..n.min(cols * rows) {
                                for &b in bytes { self.putc(b, cols, rows, scroll_rows); }
                            }
                        }
                        return;
                    }
                    self.handle_csi(&params[..len], c, cols, rows);
                } else {
                    self.esc = ESC_GROUND;
                }
                return;
            }
            ESC_OSC => {
                if c == 0x07 { self.esc = ESC_GROUND; }
                return;
            }
            ESC_OSC_ESC => {
                self.esc = if c == b'\\' { ESC_GROUND } else { ESC_OSC };
                return;
            }
            _ => {
                if self.esc == ESC_DISCARD1 {
                    if self.cs_target == b'(' { self.g0_gfx = c == b'0'; }
                    else if self.cs_target == b')' { self.g1_gfx = c == b'0'; }
                }
                self.esc = ESC_GROUND;
                return;
            }
        }

        if c < 0x20 { self.wrap_pending = false; }
        if c == b'\n' {
            self.cur_col = 0;
            self.line_feed(rows, scroll_rows);
        } else if c == b'\r' {
            self.cur_col = 0;
        } else if c == b'\t' {
            self.cur_col = self.tabs.next(self.cur_col as usize, 1, cols) as u32;
        } else if c == 0x0e {
            self.shift_out = true;
        } else if c == 0x0f {
            self.shift_out = false;
        } else if c == 0x08 {
            if self.cur_col > 0 {
                self.cur_col -= 1;
            } else if self.cur_row > 0 {
                self.cur_row -= 1;
                self.cur_col = (cols - 1) as u32;
            }
            let (col, row) = (self.cur_col as usize, self.cur_row as usize);
            self.put_cell(col, row, 0);
        } else {
            let ch = if c < 0x80 {
                self.utf8_left = 0;
                let gfx = if self.shift_out { self.g1_gfx } else { self.g0_gfx };
                Some(if gfx { acs_map(c).unwrap_or(c as u32) } else { c as u32 })
            } else if c & 0xE0 == 0xC0 {
                self.utf8_left = 1; self.utf8_acc = (c & 0x1F) as u32; None
            } else if c & 0xF0 == 0xE0 {
                self.utf8_left = 2; self.utf8_acc = (c & 0x0F) as u32; None
            } else if c & 0xF8 == 0xF0 {
                self.utf8_left = 3; self.utf8_acc = (c & 0x07) as u32; None
            } else if c & 0xC0 == 0x80 && self.utf8_left > 0 {
                self.utf8_acc = (self.utf8_acc << 6) | (c & 0x3F) as u32;
                self.utf8_left -= 1;
                if self.utf8_left == 0 { Some(self.utf8_acc) } else { None }
            } else {
                self.utf8_left = 0;
                None
            };

            // Zero-width joiners/spaces and variation selectors take no cell
            // (the console drawing side skips them too: drivers::glyphs).
            // A combining mark folds into the cell before the cursor when the
            // pair has a precomposed form (the framebuffer draws those as base
            // plus overlay); otherwise it is dropped. Never moves the cursor.
            if let Some(m) = ch {
                if crate::wcwidth::is_combining(m) && self.cur_col > 0
                    && (self.cur_row as usize) < VT_ROWS && (self.cur_col as usize) <= VT_COLS {
                    let i = self.cur_row as usize * VT_COLS + self.cur_col as usize - 1;
                    if let Some(p) = crate::wcwidth::compose(self.cells[i] as u32, m) {
                        self.cells[i] = (self.cells[i] & !0xFFFF_FFFF) | p as u64;
                    }
                }
            }
            let ch = ch.filter(|&u| crate::wcwidth::width(u) != 0);
            if let Some(ch) = ch {
                self.last_char = ch;
                let w = crate::wcwidth::width(ch);
                if self.wrap_pending {
                    self.wrap_pending = false;
                    self.cur_col = 0;
                    self.line_feed(rows, scroll_rows);
                }
                // A double-width character that does not fit before the right
                // margin wraps whole; the stranded last cell stays blank.
                if w == 2 && self.cur_col as usize + 2 > cols && cols >= 2 {
                    self.cur_col = 0;
                    self.line_feed(rows, scroll_rows);
                }
                let (col, row) = (self.cur_col as usize, self.cur_row as usize);
                self.put_cell(col, row, ch);
                if w == 2 && col + 1 < cols {
                    self.put_cell(col + 1, row, WIDE_CONT);
                    self.cur_col += 1;
                }
                self.cur_col += 1;
                if self.cur_col as usize >= cols {
                    self.cur_col = (cols - 1) as u32;
                    self.wrap_pending = self.autowrap;
                }
            }
        }

        if self.cur_row as usize >= rows {
            self.scroll(rows, scroll_rows);
        }
    }

    /// Mirror of `Framebuffer::handle_csi`.
    fn handle_csi(&mut self, params: &[u8], final_byte: u8, cols: usize, rows: usize) {
        let mut nums = [0usize; 8];
        let mut present = [false; 8];
        let mut count = 0usize;
        let mut cur: Option<usize> = None;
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

        let (mut col, mut row) = (self.cur_col as usize, self.cur_row as usize);
        if !matches!(final_byte, b'm' | b'h' | b'l') { self.wrap_pending = false; }

        match final_byte {
            // DEC private modes: ?7 autowrap is the only one that changes the grid.
            b'h' | b'l' if private => {
                if params == b"?7" { self.autowrap = final_byte == b'h'; }
                if params == b"?25" { self.cursor_hidden = final_byte == b'l'; }
                if params == b"?6" {
                    self.origin = final_byte == b'h';
                    row = if self.origin { self.region(rows).0 } else { 0 };
                    col = 0;
                }
            }
            _ if private => {}
            b'A' => { let t = self.region(rows).0; row = row.saturating_sub(p(0, 1)); if row < t && self.cur_row as usize >= t { row = t; } }
            b'B' => { let bo = self.region(rows).1; let m = if (self.cur_row as usize) < bo { bo - 1 } else { rows - 1 }; row = (row + p(0, 1)).min(m); }
            b'C' => col = (col + p(0, 1)).min(cols - 1),
            b'D' => col = col.saturating_sub(p(0, 1)),
            b'E' => { let bo = self.region(rows).1; let m = if (self.cur_row as usize) < bo { bo - 1 } else { rows - 1 }; row = (row + p(0, 1)).min(m); col = 0; }
            b'F' => { let t = self.region(rows).0; row = row.saturating_sub(p(0, 1)); if row < t && self.cur_row as usize >= t { row = t; } col = 0; }
            b'G' | b'`' => col = p(0, 1).saturating_sub(1).min(cols - 1),
            b'd' => row = self.abs_row(p(0, 1).saturating_sub(1), rows),
            b'r' => {
                let (t, b) = (p(0, 1).max(1), p(1, rows).max(1));
                if t < b && b <= rows {
                    self.reg_top = (t - 1) as u32;
                    self.reg_bot = b as u32;
                    row = if self.origin { t - 1 } else { 0 };
                    col = 0;
                }
            }
            b'H' | b'f' => {
                row = self.abs_row(p(0, 1).saturating_sub(1), rows);
                col = p(1, 1).saturating_sub(1).min(cols - 1);
            }
            b'J' => self.erase_in_display(p(0, 0), cols, rows),
            b'K' => self.erase_in_line(p(0, 0), cols),
            b'm' => self.apply_sgr(&nums[..count], &present[..count]),
            b's' => { self.saved_col = self.cur_col; self.saved_row = self.cur_row; }
            b'u' => { self.cur_col = self.saved_col; self.cur_row = self.saved_row; }
            b'I' => col = self.tabs.next(col, p(0, 1), cols),
            b'Z' => col = self.tabs.prev(col, p(0, 1)),
            b'g' => match p(0, 0) {
                0 => self.tabs.clear(col),
                3 => self.tabs.clear_all(),
                _ => {}
            },
            // ICH / DCH / ECH: edit the cells of the cursor's row; the cursor stays.
            b'@' => self.insert_chars(row, col, p(0, 1).max(1), cols),
            b'P' => self.delete_chars(row, col, p(0, 1).max(1), cols),
            b'X' => { let n = p(0, 1).max(1); self.blank_span(row, col, (col + n).min(cols)); }
            // IL / DL: whole-screen region, cursor to column 0 (Linux).
            b'L' => { if self.in_region(row, rows) { self.insert_lines(row, p(0, 1).max(1), rows); col = 0; } }
            b'M' => { if self.in_region(row, rows) { self.delete_lines(row, p(0, 1).max(1), rows); col = 0; } }
            _ => {}
        }

        self.cur_col = col as u32;
        self.cur_row = row as u32;
    }

    /// ICH: insert `n` blanks at `col`, shifting the rest of the row right.
    fn insert_chars(&mut self, row: usize, col: usize, n: usize, cols: usize) {
        if row >= VT_ROWS || col >= cols { return; }
        let cols = cols.min(VT_COLS);
        let n = n.min(cols - col);
        self.split_wide(row, col, col);
        let base = row * VT_COLS;
        self.cells.copy_within(base + col..base + cols - n, base + col + n);
        let b = self.blank_cell();
        for c in col..col + n { self.cells[base + c] = b; }
        // A wide pair cut at the right edge leaves a stranded lead cell.
        if self.is_cont(cols - 1, row) { { let b = self.blank_cell(); self.cells[base + cols - 1] = b; } }
    }

    /// DCH: delete `n` cells at `col`, pulling the rest of the row left.
    fn delete_chars(&mut self, row: usize, col: usize, n: usize, cols: usize) {
        if row >= VT_ROWS || col >= cols { return; }
        let cols = cols.min(VT_COLS);
        let n = n.min(cols - col);
        self.split_wide(row, col, col + n);
        let base = row * VT_COLS;
        self.cells.copy_within(base + col + n..base + cols, base + col);
        let b = self.blank_cell();
        for c in cols - n..cols { self.cells[base + c] = b; }
        if self.is_cont(col, row) { { let b = self.blank_cell(); self.cells[base + col] = b; } }
    }

    fn in_region(&self, row: usize, rows: usize) -> bool {
        let (t, b) = self.region(rows);
        row >= t && row < b
    }

    /// IL: insert `n` blank rows at `row`; rows below shift down.
    fn insert_lines(&mut self, row: usize, n: usize, rows: usize) {
        let rows = self.region(rows).1;
        if row >= rows { return; }
        let n = n.min(rows - row);
        self.cells.copy_within(row * VT_COLS..(rows - n) * VT_COLS, (row + n) * VT_COLS);
        for r in row..row + n { self.blank_span(r, 0, VT_COLS); }
    }

    /// DL: delete `n` rows at `row`; rows below shift up.
    fn delete_lines(&mut self, row: usize, n: usize, rows: usize) {
        let rows = self.region(rows).1;
        if row >= rows { return; }
        let n = n.min(rows - row);
        self.cells.copy_within((row + n) * VT_COLS..rows * VT_COLS, row * VT_COLS);
        for r in rows - n..rows { self.blank_span(r, 0, VT_COLS); }
    }

    fn erase_in_display(&mut self, mode: usize, cols: usize, rows: usize) {
        let (col, row) = (self.cur_col as usize, self.cur_row as usize);
        match mode {
            0 => {
                self.blank_span(row, col, cols);
                for r in row + 1..rows { self.blank_span(r, 0, cols); }
            }
            1 => {
                for r in 0..row.min(rows) { self.blank_span(r, 0, cols); }
                self.blank_span(row, 0, col);
            }
            _ => for r in 0..rows { self.blank_span(r, 0, cols); },
        }
    }

    fn erase_in_line(&mut self, mode: usize, cols: usize) {
        let (col, row) = (self.cur_col as usize, self.cur_row as usize);
        match mode {
            0 => self.blank_span(row, col, cols),
            1 => self.blank_span(row, 0, col),
            _ => self.blank_span(row, 0, cols),
        }
    }

    fn apply_sgr(&mut self, nums: &[usize], _present: &[bool]) {
        let mut sfg = self.sfg ^ FG_XOR;
        let mut i = 0;
        while i < nums.len() {
            match nums[i] {
                0 => { sfg = 0xFFFFFF; self.sbg = 0; self.bold = false; self.rev = false; self.dim = false; self.ul = false; self.blink = false; }
                1 => self.bold = true,
                2 => self.dim = true,
                4 => self.ul = true,
                5 => self.blink = true,
                22 => { self.bold = false; self.dim = false; }
                24 => self.ul = false,
                25 => self.blink = false,
                7 => self.rev = true,
                27 => self.rev = false,
                30..=37 => sfg = SGR_BASE[nums[i] - 30],
                90..=97 => sfg = SGR_BRIGHT[nums[i] - 90],
                39 => sfg = 0xFFFFFF,
                40..=47 => self.sbg = (nums[i] - 40) as u8,
                100..=107 => self.sbg = (nums[i] - 100 + 8) as u8,
                49 => self.sbg = 0,
                38 | 48 => {
                    let is_fg = nums[i] == 38;
                    match nums.get(i + 1) {
                        Some(5) => {
                            if let Some(&n) = nums.get(i + 2) {
                                if is_fg { sfg = xterm256(n, &SGR_BASE, &SGR_BRIGHT); }
                                else { self.sbg = n.min(255) as u8; }
                            }
                            i += 2;
                        }
                        Some(2) => {
                            let r = nums.get(i + 2).copied().unwrap_or(0) as u32;
                            let g = nums.get(i + 3).copied().unwrap_or(0) as u32;
                            let b = nums.get(i + 4).copied().unwrap_or(0) as u32;
                            let c = (r << 16) | (g << 8) | b;
                            if is_fg { sfg = c; } else { self.sbg = nearest256(c); }
                            i += 4;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
            i += 1;
        }
        self.sfg = sfg ^ FG_XOR;
        let (fg, bgi) = sgr_resolve(sfg, self.sbg, self.bold, self.rev, self.dim, self.ul, self.blink);
        self.fg_enc = (fg ^ FG_XOR) | ((bgi as u32) << 24);
    }
}

const SGR_BASE: [u32; 8] = [
    0x000000, 0xCD0000, 0x00CD00, 0xCDCD00,
    0x0000EE, 0xCD00CD, 0x00CDCD, 0xE5E5E5,
];
const SGR_BRIGHT: [u32; 8] = [
    0x7F7F7F, 0xFF0000, 0x00FF00, 0xFFFF00,
    0x5C5CFF, 0xFF00FF, 0x00FFFF, 0xFFFFFF,
];

fn palette(n: u8) -> u32 { xterm256(n as usize, &SGR_BASE, &SGR_BRIGHT) }

/// Transcribed from `nearest256` in `drivers/src/framebuffer.rs`.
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

/// Transcribed from `sgr_resolve` in `drivers/src/framebuffer.rs`.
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

/// Transcribed from `xterm256` in `drivers/src/framebuffer.rs`; the mirror has
/// to resolve `SGR 38;5;n` to the same pixel value the console drew.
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
        0..=7 => base[n],
        8..=15 => bright[n - 8],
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

// ── Per-VT mode state ─────────────────────────────────────────────────────────

/// `KDSETMODE` values.
pub const KD_TEXT: u32 = 0x00;
pub const KD_GRAPHICS: u32 = 0x01;

/// `KDSKBMODE` values.
pub const K_RAW: u32 = 0x00;
pub const K_XLATE: u32 = 0x01;
pub const K_MEDIUMRAW: u32 = 0x02;
pub const K_UNICODE: u32 = 0x03;
pub const K_OFF: u32 = 0x04;

/// The keyboard mode every VT starts in: `K_UNICODE`, as on Linux with
/// `vt.default_utf8=1` (the default since 2.6.24) — keys are delivered as
/// UTF-8, which is what every program here expects of a terminal.
pub const K_DEFAULT: u32 = K_UNICODE;

/// True for the two modes in which the kernel translates keys into
/// characters (`K_XLATE`, `K_UNICODE`). The others hand keys to whoever set
/// them (`K_RAW`, `K_MEDIUMRAW`) or to nobody (`K_OFF`).
#[inline]
pub fn kb_mode_is_text(m: u32) -> bool { m == K_XLATE || m == K_UNICODE }

/// `struct vt_mode.mode` values.
const VT_AUTO: u8 = 0x00;
const VT_PROCESS: u8 = 0x01;
/// `VT_RELDISP` argument acknowledging an acquire.
const VT_ACKACQ: usize = 0x02;

/// Everything about a VT except its text.
struct VtState {
    /// Whether this console has ever been claimed. `VT_OPENQRY` hands out the
    /// first one that has not.
    allocated: bool,
    /// `KD_GRAPHICS` when a client has taken this VT for a DRM session. Stored
    /// as the non-default so the zero image means `KD_TEXT`.
    graphics: bool,
    /// Thread group that put this VT in `KD_GRAPHICS`; 0 = none. On Linux the
    /// session manager (logind, seatd) puts a VT back in `KD_TEXT` when the
    /// session that took it dies; this system's seat manager is the libseat
    /// shim *inside* the compositor, so when the compositor dies there is no
    /// one left to do it but the kernel — see [`cleanup_pid`].
    gfx_owner: u32,
    /// Thread group whose graphical session this VT belongs to; 0 = none: the
    /// first to set `KD_GRAPHICS`, until it sets `KD_TEXT` itself or dies (not
    /// when somebody else changes the mode). See [`graphical_vt_of`] and
    /// `evdev_vt_session`.
    session: u32,
    /// The login session (`sched::audit`) of that process, if it has one.
    login: Option<u32>,
    /// Keyboard mode biased by one: 0 means "never set", which is the boot
    /// default, [`K_DEFAULT`].
    kb_mode_p1: u8,
    /// `struct vt_mode.mode` — [`VT_AUTO`] or [`VT_PROCESS`].
    mode: u8,
    waitv: u8,
    relsig: u16,
    acqsig: u16,
    frsig: u16,
    /// Thread group that issued `VT_SETMODE(VT_PROCESS)`; 0 when unowned. The
    /// handshake signals go here, and a dead owner reverts the VT to
    /// [`VT_AUTO`] rather than wedging every future switch.
    owner: u32,
}

impl VtState {
    const fn new() -> Self {
        Self {
            allocated: false,
            graphics: false,
            gfx_owner: 0,
            session: 0,
            login: None,
            kb_mode_p1: 0,
            mode: VT_AUTO,
            waitv: 0,
            relsig: 0,
            acqsig: 0,
            frsig: 0,
            owner: 0,
        }
    }

    fn kb_mode(&self) -> u32 {
        if self.kb_mode_p1 == 0 { K_DEFAULT } else { (self.kb_mode_p1 - 1) as u32 }
    }
}

// ── Statics ───────────────────────────────────────────────────────────────────

static SCREENS: Mutex<[Screen; VT_COUNT]> =
    Mutex::new([const { Screen::new() }; VT_COUNT]);

static MODES: Mutex<[VtState; VT_COUNT]> =
    Mutex::new([const { VtState::new() }; VT_COUNT]);

/// Serialises whole switch transactions (request → signal → RELDISP →
/// complete). Task context only; nothing on the IRQ path takes it.
static SWITCH_LOCK: Mutex<()> = Mutex::new(());

/// The console on screen and its modes, in one word so that nobody sees the
/// number of one with the mode of another: a key that arrives during a switch
/// must not count as typed on a text console because the graphical one's mode
/// is stored a moment later.
///
/// Bits 0-7: its number, **zero-based**, so the zero image is `tty1` (the
/// public [`active`] returns the 1-based number userspace uses). Bit 8: mirror
/// of its `VtState::graphics`, so that the console gate and [`console_out`]
/// never take a lock to consult it. Bits 16-23: mirror of its `kb_mode_p1`,
/// with the same bias-by-one encoding, since the input drain runs in IRQ
/// context and must not touch [`MODES`], which task context holds.
///
/// Written with [`SWITCH_LOCK`] held, together with the `VtState` it mirrors;
/// only [`panic_front`] does without.
static ACTIVE: AtomicU32 = AtomicU32::new(0);
const ACTIVE_GFX: u32 = 1 << 8;
const ACTIVE_KB_SHIFT: u32 = 16;

fn active_word(idx: usize, graphics: bool, kb_p1: u8) -> u32 {
    idx as u32 | if graphics { ACTIVE_GFX } else { 0 } | (kb_p1 as u32) << ACTIVE_KB_SHIFT
}

/// Number of the console on screen, zero-based.
fn active_idx() -> usize { (ACTIVE.load(Ordering::Relaxed) & 0xff) as usize }

fn kb_mode_in(word: u32) -> u32 {
    let p1 = (word >> ACTIVE_KB_SHIFT) & 0xff;
    if p1 == 0 { K_DEFAULT } else { p1 - 1 }
}

/// Set once task context has read the real console geometry. Until then the
/// mirror runs at the 80x24 fallback and [`vt_console_reclaim`] declines, which
/// leaves the pre-VT reclaim behaviour in place during early boot.
static READY: AtomicBool = AtomicBool::new(false);

/// Console geometry cache: `(cols << 40) | (rows << 16) | scroll_rows`.
/// Zero means "not read yet". Refreshed only from task context — the hot path
/// must not call into the framebuffer, which would take `KERNEL_FB` from IRQ
/// context while a repaint on another CPU holds it.
static GRID: AtomicU64 = AtomicU64::new(0);

/// Deferred switch target (1-based), 0 = none. Written by [`switch_request`]
/// from the input drain, consumed by [`poll_deferred`].
static PENDING: AtomicUsize = AtomicUsize::new(0);

/// Who asked for the switch now in flight: `(source << 28) | tgid`, read by
/// [`complete_switch`] into [`stats::SWITCH_LOG`]. Measurement only (L12 #56:
/// "the active VT went back to 1 by itself" — this names who moved it).
static SWITCH_ORIGIN: AtomicU32 = AtomicU32::new(0);
const SRC_IOCTL: u32 = 1; // VT_ACTIVATE, tgid = caller
const SRC_KEY: u32 = 2; // Ctrl+Alt+Fn chord or a keymap Console_N entry
const SRC_RESCUE: u32 = 3; // Ctrl+Alt+Esc
const SRC_WATCHDOG: u32 = 4; // a stalled VT_PROCESS release forced through

fn set_origin(src: u32, tgid: u32) {
    SWITCH_ORIGIN.store((src << 28) | (tgid & 0x0fff_ffff), Ordering::Relaxed);
}

/// The VT that was on screen before the current one (zero-based), for the
/// keymap's `Last_Console` (Alt+PrintScreen in the default map).
static LAST_ACTIVE: AtomicUsize = AtomicUsize::new(0);

const PHASE_IDLE: u32 = 0;
const PHASE_WAIT_REL: u32 = 1;
const PHASE_WAIT_ACQ: u32 = 2;

static PHASE: AtomicU32 = AtomicU32::new(PHASE_IDLE);
/// Zero-based endpoints of the switch in flight.
static PHASE_FROM: AtomicUsize = AtomicUsize::new(0);
static PHASE_TO: AtomicUsize = AtomicUsize::new(0);
/// Tick the current phase was entered at, for the watchdog.
static PHASE_SINCE: AtomicU64 = AtomicU64::new(0);

/// Bytes [`console_out`] could not mirror because [`SCREENS`] was held.
/// The only holder is a switch repaint, so this should stay at or near zero;
/// a growing count means the repaint is holding the lock far longer than the
/// per-row snapshot it is written as.
static MIRROR_DROPS: AtomicU64 = AtomicU64::new(0);

/// Modifier keys currently held, as a bitmask — see [`chord_key`].
static CHORD_MODS: AtomicU32 = AtomicU32::new(0);

/// Ctrl+Alt+Esc was pressed and [`rescue`] is owed. Set from the input IRQ by
/// [`escape_key`], consumed by [`poll_deferred`] in task context, for exactly
/// the reason [`PENDING`] is.
static RESCUE: AtomicBool = AtomicBool::new(false);

/// A `VT_PROCESS` client that never answers must not own the display forever.
/// 5 s at the 100 Hz scheduler tick; long enough that no honest handshake trips
/// it, short enough that a wedged compositor is recoverable by hand — which is
/// the entire reason former work-tracker item 14 was reopened.
const HANDSHAKE_TIMEOUT_TICKS: u64 = 500;

// ── Errors ────────────────────────────────────────────────────────────────────

const EPERM: isize = -1;
const EINTR: isize = -4;
const EFAULT: isize = -14;
const EBUSY: isize = -16;
const EINVAL: isize = -22;
const ENOTTY: isize = -25;

// ── Geometry cache ────────────────────────────────────────────────────────────

#[inline]
fn grid() -> (usize, usize, usize) {
    let g = GRID.load(Ordering::Relaxed);
    if g == 0 { return (DEFAULT_COLS, DEFAULT_ROWS, 1); }
    (
        ((g >> 40) & 0xFFFFFF) as usize,
        ((g >> 16) & 0xFFFFFF) as usize,
        (g & 0xFFFF) as usize,
    )
}

/// Read the live console geometry. Task context only.
///
/// A geometry change cannot be reflowed — the mirror stores cells, not the
/// byte stream that produced them — so every screen is blanked when it moves.
/// In practice this happens exactly once, when the framebuffer console replaces
/// the 80x24 fallback during boot.
fn refresh_grid() {
    let (mut r, mut c) = (0u16, 0u16);
    unsafe { kernel_console_winsize(&mut r as *mut u16, &mut c as *mut u16) };
    let cols = (c as usize).min(VT_COLS).max(1);
    let rows = (r as usize).min(VT_ROWS).max(1);
    let scroll = (unsafe { fb_vt_scroll_rows() } as usize).max(1);
    let packed = ((cols as u64) << 40) | ((rows as u64) << 16) | scroll as u64;
    let prev = GRID.swap(packed, Ordering::Relaxed);
    if prev != 0 && (prev >> 16) != (packed >> 16) {
        let mut s = SCREENS.lock();
        for scr in s.iter_mut() { scr.blank(); }
    }
}

/// Bring the VT layer up: read the console geometry and claim `tty1`.
///
/// Idempotent. Must run in task context after the framebuffer console is
/// initialised; before it, [`console_out`] mirrors at 80x24 and the reclaim
/// path falls back to the pre-VT behaviour.
pub fn init() {
    refresh_grid();
    MODES.lock()[0].allocated = true;
    READY.store(true, Ordering::Release);
}

// ── Queries ───────────────────────────────────────────────────────────────────

/// The console currently on screen, 1-based (`tty1`..`tty6`).
pub fn active() -> usize { active_idx() + 1 }

/// True when the VT on screen is in KD_GRAPHICS (a compositor owns it).
pub fn active_is_graphics() -> bool { ACTIVE.load(Ordering::Relaxed) & ACTIVE_GFX != 0 }

/// True when the active VT is in `KD_TEXT`, i.e. the framebuffer console is
/// allowed to paint. Lock-free: the console gate consults this from contexts
/// that must not block.
pub fn is_text_console() -> bool { !active_is_graphics() }

/// Keyboard mode of the active VT ([`K_DEFAULT`] until set), readable from IRQ
/// context.
///
/// `_relaxed` is a contract, not decoration: this is the ONLY keyboard-mode
/// accessor, deliberately, because the input drain that needs it runs in IRQ
/// context and a `MODES`-taking twin sitting next to it under an inviting name
/// is a deadlock waiting for the next reader — task context holds that lock
/// across whole switch transactions. The value is mirrored into
/// [`ACTIVE`] wherever it can change, which is `KDSKBMODE` on the active
/// VT and every completed switch.
pub fn kb_mode_active_relaxed() -> u32 {
    kb_mode_in(ACTIVE.load(Ordering::Relaxed))
}

/// True when console keystrokes belong to the kernel's line discipline.
///
/// Two atomic loads, so the input drain can gate on it. The answer is no
/// when a compositor has taken the active VT with `KD_GRAPHICS`, no when the
/// VT's owner reads scancodes itself (`K_RAW`/`K_MEDIUMRAW`) or has asked for
/// nothing at all (`K_OFF`), and no while a DRM client holds the scanout — in
/// every one of those cases a keystroke belongs to that owner, and queueing a
/// copy for the console is what makes a shell replay everything typed into a
/// full-screen client after it exits.
///
/// The scanout test is the derived form of the first two. seatd puts the VT in
/// `KD_GRAPHICS`/`K_OFF` on the compositor's behalf; the libseat shim this
/// system runs sets `KD_GRAPHICS` (not `K_OFF`), but any other DRM client
/// (drmsmoke, a bare compositor started without the shim) announces nothing.
/// It does announce that it owns the display, on every present, and
/// the console is already gated off the framebuffer on exactly that signal
/// (`fb_vt_scanout_owned`). Keys typed into a graphical login screen must not
/// double as input to the serial getty underneath it, so the keyboard follows
/// the display. Serial bytes are exempt at the caller (they can only have come
/// from someone at the serial console).
pub fn console_keyboard_active() -> bool { front().keyboard_is_console() }

/// The console on screen with its modes at one moment, for a caller that takes
/// several decisions about the same key.
#[derive(Clone, Copy)]
pub struct Front(u32);

pub fn front() -> Front { Front(ACTIVE.load(Ordering::Relaxed)) }

impl Front {
    fn idx(self) -> usize { (self.0 & 0xff) as usize }
    fn unicode(self) -> bool { kb_mode_in(self.0) == K_UNICODE }
    /// Its number, 1-based.
    pub fn vt(self) -> usize { self.idx() + 1 }
    /// See [`console_keyboard_active`].
    pub fn keyboard_is_console(self) -> bool {
        self.0 & ACTIVE_GFX == 0 && kb_mode_is_text(kb_mode_in(self.0))
            && !unsafe { fb_vt_scanout_owned() }
    }
}

/// Console bytes lost from the mirror to lock contention. Diagnostic.
pub fn mirror_drops() -> u64 { MIRROR_DROPS.load(Ordering::Relaxed) }

// ── Console mirror ────────────────────────────────────────────────────────────

/// Record one console byte against **VT 1**, the console's own screen.
///
/// The console used to *follow* the foreground VT — every console byte was
/// mirrored into whichever screen was active — because there was only one text
/// session in the machine and no VT had a line discipline of its own. VTs 2..6
/// now each carry a real session (see "Text sessions" below), so the console
/// is just the session that lives on VT 1, and its bytes must stay there: a
/// serial shell's output painting over a `login:` prompt on VT 2 is two
/// terminals sharing one screen.
///
/// Called from the kernel's byte-at-a-time console writer, which runs in IRQ
/// context as well as task context, so this must never block and never call
/// into `drivers`. It is deliberately placed *before* the console-enabled gate
/// at its call site: a VT that is not on screen still accumulates its text, and
/// that accumulation is the entire thing a switch back has to repaint.
///
/// On lock contention the byte is dropped from the mirror rather than waited
/// for; the only holder is a repaint, which is itself about to overwrite the
/// screen. [`mirror_drops`] counts these so "the console came back wrong" has a
/// number attached instead of a theory.
pub fn console_out(b: u8) {
    let (cols, rows, scroll) = grid();
    match SCREENS.try_lock() {
        Some(mut s) => s[0].putc(b, cols, rows, scroll),
        None => { MIRROR_DROPS.fetch_add(1, Ordering::Relaxed); }
    }
}

/// True when console (VT 1) output may be drawn on the framebuffer — i.e. VT 1
/// is the one on screen. One relaxed load; the kernel's byte writer consults it
/// from any context. The text session on another VT draws its own output.
#[inline]
pub fn console_on_screen() -> bool { active_idx() == 0 }

/// A kernel panic is taking the display: make VT 1 the foreground VT, in text
/// mode, without a lock or a repaint (the panicking CPU may hold any of them).
pub fn panic_front() {
    ACTIVE.store(active_word(0, false, 0), Ordering::Relaxed);
}

// ── Repaint ───────────────────────────────────────────────────────────────────

/// Put VT `idx` (zero-based) back on screen.
///
/// [`SCREENS`] is taken and released once per text row rather than held across
/// the whole paint: a full 240x67 repaint is thousands of glyph draws, and
/// holding the lock for all of them would make every concurrent console byte a
/// [`mirror_drops`] entry. The snapshot buffer is one row — 2 KB — which keeps
/// the frame far below the 48 KiB the build enforces.
fn repaint(idx: usize) {
    stats::REPAINTS[idx].fetch_add(1, Ordering::Relaxed);
    let (cols, rows, _) = grid();
    unsafe { fb_vt_repaint_begin() };
    let mut row_buf = [0u64; VT_COLS];
    for r in 0..rows {
        {
            let s = SCREENS.lock();
            let base = r * VT_COLS;
            row_buf[..cols].copy_from_slice(&s[idx].cells[base..base + cols]);
        }
        unsafe { fb_vt_paint_row(r as u32, row_buf.as_ptr(), cols as u32) };
    }
    let (col, row, fg, sgr, tabs) = {
        let s = SCREENS.lock();
        let t = &s[idx];
        let sgr = ((t.sfg ^ FG_XOR) as u64) | (t.sbg as u64) << 24 | (t.bold as u64) << 32
            | (t.rev as u64) << 33 | (t.g0_gfx as u64) << 34 | (t.g1_gfx as u64) << 35
            | (t.shift_out as u64) << 36 | (t.dim as u64) << 37 | (t.ul as u64) << 38
            | (t.blink as u64) << 39 | (t.cursor_hidden as u64) << 40;
        (t.cur_col, t.cur_row, t.fg_enc ^ FG_XOR, sgr, t.tabs)
    };
    unsafe { fb_vt_repaint_end(col, row, fg, sgr, &tabs) };
}

/// Apply the console gate: the framebuffer console paints iff the active VT is
/// in `KD_TEXT` and no DRM open holds the scanout.
fn apply_gate() {
    let paint = is_text_console() && !unsafe { fb_vt_scanout_owned() };
    unsafe { fb_vt_console_gate(paint) };
}

/// The DRM scanout was released — hand the display back to the active VT.
///
/// Returns false when the VT layer is not up yet, which tells the framebuffer
/// to fall back to its pre-VT reclaim. Replaces that reclaim's clear-and-banner
/// once it is: a reclaim must show whatever text the console it is returning to
/// already had, and "[Console Resumed]" was the single-console assumption
/// written down — with one screen there was nothing to come back to, so
/// inventing a line was as good as anything.
#[no_mangle]
pub extern "C" fn vt_console_reclaim() -> bool {
    if !READY.load(Ordering::Acquire) { return false; }
    apply_gate();
    if is_text_console() { repaint(active_idx()); }
    true
}

/// The framebuffer console was replaced after boot (the virtio-gpu module attaches its surface late):
/// re-read the grid (a changed geometry blanks the screens, see [`refresh_grid`]) and repaint the active
/// VT onto the new surface. Nothing when the VT layer is not up yet (boot-time attach). Task context.
pub fn console_reattached() {
    if !READY.load(Ordering::Acquire) { return; }
    refresh_grid();
    apply_gate();
    if is_text_console() { repaint(active_idx()); }
}

// ── Switching ─────────────────────────────────────────────────────────────────

/// Ask for a switch to VT `n` (1-based) from a context that cannot block.
///
/// One atomic store and nothing else. The input drain runs in IRQ context and
/// the framebuffer console runs from the timer IRQ on the same CPU, so a
/// switch that took `SCREENS` or `KERNEL_FB` here would deadlock against a
/// console write it interrupted — the same shape as the `arch::putc` wedge.
/// [`poll_deferred`] performs the switch from task context.
///
/// The deferral is also a wake request (one more relaxed `fetch_or`, paid by
/// the next tick): a `VT_WAITACTIVE` waiter parked on `POLL_TAG_VT_SWITCH` is
/// woken to run [`poll_deferred`] itself rather than waiting for some other
/// task's syscall return to do it.
pub fn switch_request(n: usize) {
    if n >= 1 && n <= VT_COUNT { request(n); }
}

/// In `PENDING` instead of a VT: Ctrl+Alt+Del was pressed.
const PENDING_CAD: usize = usize::MAX;

/// Ctrl+Alt+Del restarts the machine at once (Linux `C_A_D`: reboot(2) CAD_ON/CAD_OFF, `kernel.ctrl-alt-del`), else init
/// gets a SIGINT and decides. On until init turns it off.
pub static CAD_ENABLED: AtomicBool = AtomicBool::new(true);

fn request(what: usize) {
    PENDING.store(what, Ordering::Relaxed);
    sched::request_poll_wake_tagged(sched::POLL_TAG_VT_SWITCH);
}

/// Service a deferred switch and the handshake watchdog. Task context.
///
/// Cheap enough for the syscall-return path: four relaxed atomic loads when
/// there is nothing to do.
pub fn poll_deferred() {
    if KBD_PENDING.load(Ordering::Relaxed) != 0 { pump_all(); }
    // Looked at first: a swap takes the cache line away from every other CPU, and this runs at the end of each system call.
    if RESCUE.load(Ordering::Relaxed) && RESCUE.swap(false, Ordering::AcqRel) { rescue(); }
    if PHASE.load(Ordering::Relaxed) != PHASE_IDLE { watchdog(); }
    let n = PENDING.load(Ordering::Relaxed);
    if n == 0 { return; }
    if PENDING.compare_exchange(n, 0, Ordering::AcqRel, Ordering::Relaxed).is_err() { return; }
    if n == PENDING_CAD { return unsafe { kernel_ctrl_alt_del() }; }
    set_origin(SRC_KEY, 0);
    if switch_to(n) == EBUSY {
        // A handshake was still outstanding. Re-arm rather than drop it: the
        // request came from a keypress, and silently losing the one chord a
        // user pressed to escape a wedged session is the failure this whole
        // item exists to prevent. The watchdog bounds how long it can bounce.
        let _ = PENDING.compare_exchange(0, n, Ordering::AcqRel, Ordering::Relaxed);
    }
}

/// Ctrl+Alt+Esc's deferred half: put **VT 1** back into a state a human can use
/// and move the display to it, asking nobody.
///
/// Every other path back from a graphical session is cooperative somewhere —
/// the release handshake asks the outgoing owner, [`chord_key`] asks the
/// keyboard mode, `KDSETMODE(KD_TEXT)` asks the client to issue it. This one is
/// the last resort, so it asks nothing:
///
/// * VT 1 is forced to `KD_TEXT` and its default keyboard mode, because releasing the keyboard
///   to a console that is still gated off behind someone else's `KD_GRAPHICS`
///   is a rescue nobody can see. This is the half [`crate::vt::escape_key`]'s
///   companion `release_all_grabs` cannot do.
/// * VT 1 is dropped to `VT_AUTO`, so a dead or wedged `VT_PROCESS` owner
///   cannot refuse the display.
/// * Any handshake in flight is abandoned rather than waited out — the whole
///   point is not to wait 5 s on the watchdog for a client that has already
///   proven it will not answer.
///
/// Only VT 1 is touched. A rescue that reset whichever VT happened to be on
/// screen would drop a *healthy* compositor out of graphics mode on its way
/// past, which is a rescue with collateral damage.
fn rescue() {
    let _guard = SWITCH_LOCK.lock();
    {
        let mut m = MODES.lock();
        let v = &mut m[0];
        v.allocated = true;
        v.graphics = false;
        v.gfx_owner = 0;
        v.kb_mode_p1 = 0; // the boot default
        v.mode = VT_AUTO;
        v.owner = 0;
    }
    PHASE.store(PHASE_IDLE, Ordering::Relaxed);
    PHASE_FROM.store(active_idx(), Ordering::Relaxed);
    PHASE_TO.store(0, Ordering::Relaxed);
    set_origin(SRC_RESCUE, 0);
    // Straight to `complete_switch`, not `switch_to`: the release handshake is
    // the thing being bypassed. It repaints VT 1, revokes the scanout claim and
    // — through `evdev_vt_activated` — releases every input grab a second time.
    complete_switch(0);
}

/// Force a stalled `VT_PROCESS` handshake through.
///
/// Linux has no timeout here; it drops a VT to `VT_AUTO` only when the signal
/// cannot be delivered at all. That is not enough for us, because the reason
/// this item exists is "switch away from a wedged compositor" — a compositor
/// that is alive enough to hold its signal handler off is exactly the case a
/// delivery check passes and a human still cannot get their screen back.
fn watchdog() {
    let since = PHASE_SINCE.load(Ordering::Relaxed);
    if sched::ticks().saturating_sub(since) < HANDSHAKE_TIMEOUT_TICKS { return; }
    let _guard = SWITCH_LOCK.lock();
    let phase = PHASE.load(Ordering::Relaxed);
    if phase == PHASE_IDLE { return; }
    let from = PHASE_FROM.load(Ordering::Relaxed);
    let to = PHASE_TO.load(Ordering::Relaxed);
    // A VT whose owner would not answer loses VT_PROCESS: leaving it set would
    // stall the next switch the same way, forever.
    let stuck = if phase == PHASE_WAIT_REL { from } else { to };
    {
        let mut m = MODES.lock();
        m[stuck].mode = VT_AUTO;
        m[stuck].owner = 0;
    }
    if phase == PHASE_WAIT_REL {
        let o = SWITCH_ORIGIN.load(Ordering::Relaxed);
        set_origin(SRC_WATCHDOG, o & 0x0fff_ffff);
        complete_switch(to);
    } else {
        PHASE.store(PHASE_IDLE, Ordering::Relaxed);
    }
}

/// Switch to VT `n` (1-based), running the full handshake.
///
/// Returns 0 when the switch has happened or has been started; a `VT_PROCESS`
/// console makes it asynchronous, exactly as `VT_ACTIVATE` is on Linux, and
/// `VT_WAITACTIVE` is how a caller finds out it finished.
pub fn switch_to(n: usize) -> isize {
    if n < 1 || n > VT_COUNT { return EINVAL; }
    let to = n - 1;
    let _guard = SWITCH_LOCK.lock();

    let from = active_idx();
    if to == from && PHASE.load(Ordering::Relaxed) == PHASE_IDLE { return 0; }

    // One switch at a time. A second request while a handshake is outstanding
    // would leave two owners believing they had been asked to release.
    if PHASE.load(Ordering::Relaxed) != PHASE_IDLE {
        return if PHASE_TO.load(Ordering::Relaxed) == to { 0 } else { EBUSY };
    }

    // Does the outgoing console want to be asked first?
    let (mode, relsig, owner) = {
        let m = MODES.lock();
        (m[from].mode, m[from].relsig, m[from].owner)
    };
    if mode == VT_PROCESS && owner != 0 && sched::exists_probe(owner) >= 0 && relsig != 0 {
        PHASE_FROM.store(from, Ordering::Relaxed);
        PHASE_TO.store(to, Ordering::Relaxed);
        PHASE_SINCE.store(sched::ticks(), Ordering::Relaxed);
        PHASE.store(PHASE_WAIT_REL, Ordering::Relaxed);
        // `MODES` was read in the scoped block above and is already released:
        // `deliver_signal_process` takes RUN_QUEUE, and no server lock may be
        // held across that.
        // SI_KERNEL: a VT switch has no originating process to name.
        sched::deliver_signal_process(owner, relsig as u32, sched::SigInfo::KERNEL);
        return 0;
    }
    if mode == VT_PROCESS {
        // The owner is gone (or never gave a release signal). Linux reverts to
        // VT_AUTO in exactly this case rather than blocking on a corpse.
        let mut m = MODES.lock();
        m[from].mode = VT_AUTO;
        m[from].owner = 0;
    }

    PHASE_FROM.store(from, Ordering::Relaxed);
    PHASE_TO.store(to, Ordering::Relaxed);
    complete_switch(to);
    0
}

/// Perform the display handoff to VT `to` (zero-based) and, if that console
/// runs `VT_PROCESS`, ask it to acknowledge.
///
/// Called with [`SWITCH_LOCK`] held.
fn complete_switch(to: usize) {
    // Modifier state is rebuilt from the held-key bitmap on every switch: the
    // VT about to take the keyboard must not inherit a stuck Ctrl/Alt.
    crate::keyboard::resync_irq();
    let (graphics, kb_p1, mode, acqsig, owner) = {
        let mut m = MODES.lock();
        m[to].allocated = true;
        (m[to].graphics, m[to].kb_mode_p1, m[to].mode, m[to].acqsig, m[to].owner)
    };

    // Held across the store and the repaint below so a text session's output
    // cannot be drawn for the outgoing VT after the incoming one has been
    // painted (see `render`). Task context only, never taken from an IRQ.
    let draw = DRAW_LOCK.lock();
    stats::SWITCHES.fetch_add(1, Ordering::Relaxed);

    let prev = (ACTIVE.swap(active_word(to, graphics, kb_p1), Ordering::Relaxed) & 0xff) as usize;
    if prev != to { LAST_ACTIVE.store(prev, Ordering::Relaxed); }
    stats::log_switch(prev, to, SWITCH_ORIGIN.load(Ordering::Relaxed));
    // A key held across the switch does not keep repeating into the new VT,
    // and VT 1's reader rebuilds its modifier state from the keys actually
    // held (see `keyboard::console_key`).
    crate::keyboard::repeat_cancel();
    if to == 0 { crate::keyboard::console_resync(); }

    // Input follows the display. AFTER the store, never before: the evdev gate
    // reads `active()` on the push path, so a resync issued while the old VT
    // was still published would be immediately followed by events the gate
    // still routed to the outgoing console.
    unsafe { evdev_vt_activated((to + 1) as u32) };

    if graphics {
        // Silence the console without touching a pixel. The outgoing VT's text
        // is in its mirror, and whatever the incoming session last drew is
        // still on the surface — clearing here would blank a live compositor
        // that is about to be handed the display back.
        unsafe { fb_vt_console_gate(false) };
        // ...and put that session's last frame back on the scanout now. The
        // surface still shows the outgoing text VT, and a compositor with no
        // damage may not flip for a long time (TODO L11.7).
        unsafe { drm_vt_graphics_restore((to + 1) as u32) };
    } else {
        // Taking the display back from a graphical session is the whole point
        // of the item: revoke the scanout claim through the same ownership
        // word the present path sets, so the console is not merely drawing
        // over a client that still believes it owns the surface. The client's
        // next present re-claims it — which is correct, because by then the
        // user has switched back to it.
        unsafe { fb_vt_scanout_revoke() };
        apply_gate();
        repaint(to);
    }
    drop(draw);

    if mode == VT_PROCESS && owner != 0 && sched::exists_probe(owner) >= 0 && acqsig != 0 {
        PHASE_SINCE.store(sched::ticks(), Ordering::Relaxed);
        PHASE.store(PHASE_WAIT_ACQ, Ordering::Relaxed);
        // SI_KERNEL, as for the release signal above.
        sched::deliver_signal_process(owner, acqsig as u32, sched::SigInfo::KERNEL);
    } else {
        PHASE.store(PHASE_IDLE, Ordering::Relaxed);
    }

    unsafe { sysfs_vt_switched() };

    // Wake VT_WAITACTIVE sleepers; they park on the poll wait-channel rather
    // than yield-spinning, so nothing else brings them back promptly. A
    // BROADCAST, not the DEVVT tag: `evdev_vt_activated` above queued a
    // SYN_DROPPED resync on every client of the new VT, which makes them
    // POLLIN under their own EVDEV tags, and an epoll waiter re-probes only
    // what a wake names (lane epollready). One per VT switch: rare. The
    // broadcast reaches every non-zero mask, so it also wakes the waiters
    // parked on `POLL_TAG_VT_SWITCH` (VT_WAITACTIVE, DevVt polls).
    sched::wake_poll();
}

/// The VT (1-based) of the graphical session `pid` belongs to: the one whose
/// `VtState::session` is `pid`'s process or an ancestor of it (greetd's
/// session worker, or a compositor for its clients), or is in the same login
/// session as `pid`. `None` outside of one.
/// Task context, no lock held.
pub fn graphical_vt_of(pid: u32) -> Option<usize> {
    let owners = { let m = MODES.lock(); core::array::from_fn::<u32, VT_COUNT, _>(|i| m[i].session) };
    if owners.iter().all(|&o| o == 0) { return None; }
    let mut next = Some(sched::tgid_of(pid));
    for _ in 0..64 {
        let Some(p) = next.filter(|&p| p > 1) else { break };
        if let Some(i) = owners.iter().position(|&o| o == p) { return Some(i + 1); }
        next = sched::task_ppid(p).map(sched::tgid_of);
    }
    vt_of_login(sched::audit::session_of(pid)?).filter(|v| v.1).map(|v| v.0)
}

/// The thread group whose graphical session VT `n` (1-based) belongs to, 0 for none.
pub fn session_holder(n: usize) -> u32 {
    let m = MODES.lock();
    n.checked_sub(1).and_then(|i| m.get(i)).map_or(0, |v| v.session)
}

/// True while a `VT_PROCESS` release is outstanding: the outgoing console has
/// been asked to let go of the display and has not yet answered. [`ACTIVE`]
/// still names the outgoing VT in that window, so anything derived from it (DRM
/// master) would still let the outgoing client present — onto a display the
/// user has already asked to leave, and, once the handshake completes, over the
/// incoming console. The DRM layer treats the window as "no master".
pub fn release_pending() -> bool {
    PHASE.load(Ordering::Acquire) == PHASE_WAIT_REL
}

/// `VT_RELDISP` — the client's half of the handshake.
///
/// `arg` 0 refuses a release, 1 grants it, [`VT_ACKACQ`] acknowledges an
/// acquire.
fn reldisp(idx: usize, arg: usize) -> isize {
    let _guard = SWITCH_LOCK.lock();
    let phase = PHASE.load(Ordering::Relaxed);
    if phase == PHASE_IDLE { return EINVAL; }

    if phase == PHASE_WAIT_REL {
        if idx != PHASE_FROM.load(Ordering::Relaxed) { return EINVAL; }
        if arg == 0 {
            // The owner refused. Abandon the switch; the display does not move.
            PHASE.store(PHASE_IDLE, Ordering::Relaxed);
            sched::wake_poll_tagged(sched::POLL_TAG_VT_SWITCH);
            return 0;
        }
        complete_switch(PHASE_TO.load(Ordering::Relaxed));
        return 0;
    }

    // PHASE_WAIT_ACQ — only VT_ACKACQ closes it.
    if idx != PHASE_TO.load(Ordering::Relaxed) { return EINVAL; }
    if arg != VT_ACKACQ { return EINVAL; }
    PHASE.store(PHASE_IDLE, Ordering::Relaxed);
    sched::wake_poll_tagged(sched::POLL_TAG_VT_SWITCH);
    0
}

/// `VT_WAITACTIVE` — block until VT `n` (1-based) is the one on screen.
///
/// Waits on the console being active, not on the acquire acknowledgement: a
/// `VT_PROCESS` client that never sends `VT_RELDISP(VT_ACKACQ)` would otherwise
/// hold every waiter on the system, and the display has genuinely moved by then.
/// The outstanding ack blocks the *next* switch (and the watchdog clears it),
/// which is the part that actually needs the client's consent.
fn wait_active(n: usize) -> isize {
    if n < 1 || n > VT_COUNT { return EINVAL; }
    let want = n - 1;
    loop {
        poll_deferred();
        if active_idx() == want { return 0; }
        if sched::has_deliverable_signal() { return EINTR; }
        // Park rather than yield-spin: a VT_WAITACTIVE'd session manager can
        // sit here for the whole life of another session, and a yield loop
        // there pins a CPU at 100% (the same defect sys_wait4 was fixed for).
        //
        // On the VT-switch tag, not broadcast: `ACTIVE` moves only in
        // `complete_switch` (which broadcasts after the store; the prepare
        // above the re-check below closes the lost-wake window), and the
        // deferred requests it waits on (`switch_request`, the rescue chord)
        // wake this tag. The deadline is only the backstop that keeps the
        // handshake watchdog (`poll_deferred`) running on an otherwise idle
        // system; it used to be 20 ms on a broadcast mask, so every poll wake
        // in the system woke this waiter too. Foreign: every wake of the tag
        // goes by its bit, so a keyed one (a pipe or socket whose key happens
        // to have the same bit) is never for this waiter.
        sched::block_on_poll_prepare_tag(sched::monotonic_ns() + 100_000_000,
                                         &sched::PollTag::foreign(sched::POLL_TAG_VT_SWITCH));
        if active_idx() == want {
            sched::block_on_poll_cancel();
            return 0;
        }
        sched::block_on_poll_commit();
    }
}

// ── Ctrl+Alt+Fn ───────────────────────────────────────────────────────────────

const KEY_LEFTCTRL: u16 = 29;
const KEY_RIGHTCTRL: u16 = 97;
const KEY_LEFTALT: u16 = 56;
const KEY_RIGHTALT: u16 = 100;
const KEY_F1: u16 = 59;
const KEY_ESC: u16 = 1;
const KEY_KPDOT: u16 = 83;
const KEY_DELETE: u16 = 111;

const MOD_CTRL: u32 = 1 << 0;
const MOD_ALT: u32 = 1 << 1;

/// Feed one evdev `EV_KEY` event to the chord recogniser: Ctrl+Alt+Fn, and Ctrl+Alt+Del (also on the keypad), which is
/// Linux's `Boot` key and like there works only where the kernel translates the keys.
///
/// Returns true when the event was consumed as one of them, so the caller can
/// keep it out of every client's input ring — otherwise the foreground
/// application also sees the F-key that moved the display out from under it.
///
/// Lock-free by construction: this runs on the input IRQ drain path. All it
/// does on a hit is [`switch_request`], which is one more atomic store, and the
/// keyboard-mode gate reads [`ACTIVE`] rather than `MODES` for the same
/// reason — see [`kb_mode_active_relaxed`].
///
/// # Three deliberate divergences from Linux
///
/// **1. Linux does not hide the chord from evdev clients; we do.** Its VT
/// switch runs in a separate input handler that sits alongside the evdev one
/// rather than in front of it, so an X server or libinput client sees the F-key
/// as well. Swallowing it is stricter, and defensible — the application that
/// just lost the display has no use for the keystroke that took it — but it is
/// a divergence, not a reimplementation, and anything that compares our event
/// counts against a Linux box will see it.
///
/// **2. Only the key-DOWN is swallowed, so clients see an unpaired release.**
/// That is a no-op for xkb, which tracks key state and ignores a release for a
/// key it never saw pressed. It is deliberate that the modifiers are NOT
/// swallowed: this returns false for Ctrl and Alt themselves, so both edges of
/// both keys reach every client and no client can be left holding a modifier
/// down. "Fixing" the unpaired release by also swallowing the modifiers would
/// manufacture exactly the stuck-modifier bug it looks like it prevents.
///
/// **3. `K_RAW`/`K_MEDIUMRAW` disable the chord entirely, as on Linux**, where
/// a raw-mode VT gets scancodes with no keysym translation and therefore no
/// switch. This costs us the "escape a wedged compositor" route for a client
/// that took the keyboard raw; `VT_ACTIVATE` from another process and the
/// release-handshake watchdog remain, and matching Linux is worth more than a
/// second escape hatch that no userspace would expect to exist.
pub fn chord_key(code: u16, value: i32) -> bool {
    let bit = match code {
        KEY_LEFTCTRL | KEY_RIGHTCTRL => MOD_CTRL,
        KEY_LEFTALT | KEY_RIGHTALT => MOD_ALT,
        _ => 0,
    };
    if bit != 0 {
        // Only real edges move the modifier state. value 2 is a repeat — or,
        // far more often, a serial byte: the UART drain pushes every byte as
        // EV_KEY with code = the byte and value 2 (arch/*/timer.rs), and
        // 'a' (97) = KEY_RIGHTCTRL, 'd' (100) = KEY_RIGHTALT, '8' (56) =
        // KEY_LEFTALT, 0x1d = KEY_LEFTCTRL. Counting those as presses latched
        // Ctrl+Alt for the rest of the boot after any serial command such as
        // `rm /etc/leandros/text-login`, so a later plain Esc was the
        // Ctrl+Alt+Esc rescue: it revoked the compositor's scanout and put
        // the text console on screen instead of reaching the workspaces
        // overview (or any other client).
        match value {
            1 => { CHORD_MODS.fetch_or(bit, Ordering::Relaxed); }
            0 => { CHORD_MODS.fetch_and(!bit, Ordering::Relaxed); }
            _ => {}
        }
        return false;
    }
    // Key-down only (value 1); autorepeat (2) would queue a switch per repeat.
    if value != 1 { return false; }
    let del = code == KEY_DELETE || code == KEY_KPDOT;
    if !del && (code < KEY_F1 || code >= KEY_F1 + VT_COUNT as u16) { return false; }
    if CHORD_MODS.load(Ordering::Relaxed) & (MOD_CTRL | MOD_ALT) != (MOD_CTRL | MOD_ALT) {
        return false;
    }
    // The active VT's owner does its own switching when it reads the keyboard
    // itself. Divergence 3 above.
    if !kb_mode_is_text(kb_mode_active_relaxed()) { return false; }
    if del { request(PENDING_CAD); } else { switch_request((code - KEY_F1) as usize + 1); }
    true
}

/// **Ctrl+Alt+Esc — the escape hatch.** Returns true when the event is that
/// chord's key-down, which the caller must consume.
///
/// WHY THIS EXISTS AND WHY IT IS NOT [`chord_key`]. `EVIOCGRAB` is enforced now
/// (former work-tracker item 20), and enforcing it is the one change in this tree whose
/// failure mode is a machine nobody can ask anything. The structural argument
/// that Ctrl+Alt+Fn is safe — it runs ahead of all per-client routing, so no
/// grab can swallow it — is an argument about the code as it stands today, and
/// the thing being defended against is a change nobody has made yet.
///
/// Ctrl+Alt+Fn is also not sufficient on its own, and the gap is exact rather
/// than hypothetical: [`chord_key`] deliberately disables itself outside
/// `K_XLATE`, matching Linux, so a client that sets `K_RAW` **and** grabs the
/// keyboard has closed the only keyboard route back. That client is trivial to
/// write by accident. This one carries **no keyboard-mode gate at all** — it is
/// the last resort, and a last resort with a precondition is not one.
///
/// It does two things, and needs both: release every evdev grab (the caller's
/// half, in `evdev-server`, immediately and on this IRQ) and put VT 1 back into
/// a usable state and move the display to it ([`rescue`], deferred to task
/// context because it repaints). Ungrabbing alone hands the keyboard back to a
/// console that is still gated off behind the wedged client's `KD_GRAPHICS`,
/// which is a rescue you cannot see.
///
/// Lock-free, IRQ-safe, and it reads [`CHORD_MODS`] rather than tracking its
/// own modifiers — [`chord_key`] runs first on every key and maintains that
/// state, so the two recognisers cannot disagree about whether Ctrl is down.
/// Only the key-down is consumed, for the reason divergence 2 gives on
/// [`chord_key`].
pub fn escape_key(code: u16, value: i32) -> bool {
    if value != 1 || code != KEY_ESC { return false; }
    if CHORD_MODS.load(Ordering::Relaxed) & (MOD_CTRL | MOD_ALT) != (MOD_CTRL | MOD_ALT) {
        return false;
    }
    RESCUE.store(true, Ordering::Relaxed);
    // As for `switch_request`: wake a VT_WAITACTIVE waiter to service it.
    sched::request_poll_wake_tagged(sched::POLL_TAG_VT_SWITCH);
    true
}

// ── Process teardown ──────────────────────────────────────────────────────────

/// The VT on screen (`idx`, zero-based) has just left `KD_GRAPHICS`: give the
/// console the display back now, the way `KDSETMODE(KD_TEXT)` does.
fn set_active_text_now(idx: usize) {
    let _d = DRAW_LOCK.lock();
    ACTIVE.fetch_and(!ACTIVE_GFX, Ordering::Relaxed);
    if idx == 0 { crate::keyboard::console_resync(); }
    unsafe { fb_vt_scanout_revoke() };
    apply_gate();
    repaint(idx);
}

/// What `evdev_vt_session` is told.
pub const GRAPHICAL_ENDS: u32 = 0;
pub const GRAPHICAL_STARTS: u32 = 1;
/// A text login's end leaves the devices of a graphical session on the same VT
/// alone, however late that one began.
pub const TEXT_ENDS: u32 = 2;

/// The virtual terminal (1-based) that session `sid` has as its controlling
/// one, 0 for none. The console is VT 1's.
pub(crate) fn text_vt_of(sid: u32) -> u32 {
    match crate::pty::ctty_of_sid(sid) {
        Some((_, vt, _)) => vt as u32,
        None => crate::console_is_ctty_of(sid) as u32,
    }
}

/// Session `sid` has lost VT `n` (0: none), its terminal. A graphical session
/// that a program of it began there ends as well, with the VT's modes, and so
/// do the input devices opened in either. `login` is its login session, taken
/// before the hangup; this runs after it, so that nothing new begins in the
/// session meanwhile. Task context, no lock held.
///
/// A graphical session of another login that has a right of its own to the VT
/// (greetd's worker) stays, and what belongs to it.
pub(crate) fn text_session_ended(n: u32, login: Option<u32>) {
    if n == 0 { return; }
    let i = n as usize - 1;
    let held = { let m = MODES.lock(); (m[i].session, m[i].login, m[i].gfx_owner, m[i].owner) };
    let (session, session_login, gfx_owner, owner) = held;
    let ended = |l: Option<u32>| l.is_some() && l == login;
    // Its right to the VT was the terminal, which it has no more.
    let lost = |p: u32| !sched::caps::host_capable_of(p, sched::caps::CAP_SYS_TTY_CONFIG)
        && sched::cred::sid_of(p).try_into().map_or(true, |sid| text_vt_of(sid) != n);
    let session_ends = session != 0 && (ended(session_login) || lost(session));
    let session_stays = session != 0 && !session_ends;
    let goes = |p: u32| p != 0 && ((p == session && session_ends)
        || ended(sched::audit::session_of(p)) || (!session_stays && lost(p)));
    let gone = [if session_ends { session } else { 0 },
                if goes(gfx_owner) { gfx_owner } else { 0 },
                if goes(owner) { owner } else { 0 }];
    if gone != [0; 3] { let_go(|p| gone.contains(&p), 1 << i, true); }
    unsafe { evdev_vt_session(n, 0, TEXT_ENDS) }
}

static LOGINS_KEPT: AtomicBool = AtomicBool::new(false);

/// Do this system's graphical sessions have login ids (`sched::audit`): has
/// one with an id begun since boot? Not with a greetd that knows none, whatever
/// login and sshd do.
pub fn logins_kept() -> bool { LOGINS_KEPT.load(Ordering::SeqCst) }

/// The login session (`sched::audit`) VT `idx` belongs to: the graphical one's,
/// else that of the text login whose terminal it is; and whether it is graphical.
fn login_on(idx: usize) -> Option<(u32, bool)> {
    let g = { let m = MODES.lock(); (m[idx].session != 0).then_some(m[idx].login) };
    if let Some(l) = g { return l.map(|l| (l, true)); }
    let sid = if idx == 0 { crate::console_sid() } else { crate::pty::sid_of_vt(idx as u8 + 1) };
    if sid == 0 { return None; }
    sched::audit::session_of(sid).map(|l| (l, false))
}

/// The VT (1-based) of login session `login`, and whether it is a graphical
/// one: the VT on screen if that is one of its, else another. None for a login
/// that has no virtual terminal, as over ssh. Task context, no lock held.
pub fn vt_of_login(login: u32) -> Option<(usize, bool)> {
    let front = active_idx();
    core::iter::once(front).chain((0..VT_COUNT).filter(|&i| i != front))
        .find_map(|i| login_on(i).filter(|l| l.0 == login).map(|l| (i + 1, l.1)))
}

/// A process exited — release any VT it held in `VT_PROCESS`.
///
/// Without this, a compositor that crashes mid-session leaves its VT waiting
/// for a release signal nobody will ever answer, and the watchdog is the only
/// way back. The watchdog is the backstop for a *live* process that will not
/// answer; a dead one should cost nothing.
pub fn cleanup_pid(pid: u32) {
    if pid != 0 { let_go(|p| p == pid, u32::MAX, false); }
}

/// Take from the processes `who` says what they hold of the VTs `vts` (bit i:
/// VT i): the graphical session, the graphics mode and the switch handshake;
/// with `keys` the keyboard mode of a VT that leaves the graphics mode too.
/// Task context, no lock held.
fn let_go(who: impl Fn(u32) -> bool, vts: u32, keys: bool) {
    let who = |i: usize, p: u32| p != 0 && vts & (1 << i) != 0 && who(p);
    let mut ended = 0u32; // bit i: VT i lost its graphical session
    {
        let mut m = MODES.lock();
        if !m.iter().enumerate().any(|(i, v)| who(i, v.owner) || who(i, v.gfx_owner) || who(i, v.session)) { return; }
        for (i, v) in m.iter_mut().enumerate() {
            if who(i, v.session) { v.session = 0; ended |= 1 << i; }
        }
    }
    // Before the VT is a text console again: what the session's processes left
    // open must not read what is typed there next.
    for i in 0..VT_COUNT {
        if ended & (1 << i) != 0 { unsafe { evdev_vt_session(i as u32 + 1, 0, GRAPHICAL_ENDS) }; }
    }

    let _guard = SWITCH_LOCK.lock();
    let mut touched = false;
    let mut text_again = 0u32; // bit i: VT i left KD_GRAPHICS
    {
        let mut m = MODES.lock();
        for (i, v) in m.iter_mut().enumerate() {
            if who(i, v.owner) {
                v.owner = 0;
                v.mode = VT_AUTO;
                touched = true;
            }
            // The process that took this VT into KD_GRAPHICS is gone. On Linux
            // its session manager would put the VT back in KD_TEXT (logind's
            // vt_restore, seatd's terminal_set_graphics(false)); here the seat
            // manager died with it. Without this the console of that VT stays
            // dark — and its keyboard stays away from the line discipline —
            // until someone happens to issue KD_TEXT by hand.
            if who(i, v.gfx_owner) {
                v.gfx_owner = 0;
                if v.graphics {
                    v.graphics = false;
                    if keys { v.kb_mode_p1 = 0; }
                    text_again |= 1 << i;
                }
            }
        }
    }
    if text_again != 0 {
        stats::GFX_REVERTED.fetch_add(text_again.count_ones() as u64, Ordering::Relaxed);
        let a = active_idx();
        if text_again & (1 << a) != 0 {
            if keys {
                ACTIVE.store(active_word(a, active_is_graphics(), 0), Ordering::Relaxed);
                crate::keyboard::repeat_cancel();
            }
            set_active_text_now(a);
        }
    }
    if !touched { return; }
    match PHASE.load(Ordering::Relaxed) {
        PHASE_WAIT_REL => complete_switch(PHASE_TO.load(Ordering::Relaxed)),
        PHASE_WAIT_ACQ => {
            PHASE.store(PHASE_IDLE, Ordering::Relaxed);
            sched::wake_poll_tagged(sched::POLL_TAG_VT_SWITCH);
        }
        _ => {}
    }
}

/// Give up VT `n` (1-based). `n == 0` frees every VT that is not on screen.
fn disallocate(n: usize) -> isize {
    let active = active_idx();
    if n == 0 {
        let mut m = MODES.lock();
        let mut s = SCREENS.lock();
        for i in 0..VT_COUNT {
            if i == 0 || i == active || m[i].owner != 0 || m[i].gfx_owner != 0 || m[i].session != 0 || session_busy(i) { continue; }
            m[i] = VtState::new();
            s[i].blank();
            crate::keyboard::reset_vt(i);
        }
        return 0;
    }
    if n > VT_COUNT { return EINVAL; }
    let idx = n - 1;
    // Linux answers EBUSY for a console that is open; a VT whose session is
    // logged in is exactly that, and so are VT 1 (the console is always open)
    // and a VT that a display server holds.
    if idx == 0 || idx == active || session_busy(idx) { return EBUSY; }
    {
        let mut m = MODES.lock();
        if m[idx].owner != 0 || m[idx].gfx_owner != 0 || m[idx].session != 0 { return EBUSY; }
        m[idx] = VtState::new();
    }
    SCREENS.lock()[idx].blank();
    crate::keyboard::reset_vt(idx);
    0
}

// ── ioctl ─────────────────────────────────────────────────────────────────────

// VT_* — <linux/vt.h>
const VT_OPENQRY: usize = 0x5600;
const VT_GETMODE: usize = 0x5601;
const VT_SETMODE: usize = 0x5602;
const VT_GETSTATE: usize = 0x5603;
const VT_RELDISP: usize = 0x5605;
const VT_ACTIVATE: usize = 0x5606;
const VT_WAITACTIVE: usize = 0x5607;
const VT_DISALLOCATE: usize = 0x5608;

// KD* — <linux/kd.h>
const KDGETLED: usize = 0x4B31;
const KDSETLED: usize = 0x4B32;
const KDGKBTYPE: usize = 0x4B33;
const KDSETMODE: usize = 0x4B3A;
const KDGETMODE: usize = 0x4B3B;
const KDGKBMODE: usize = 0x4B44;
const KDSKBMODE: usize = 0x4B45;
const KDGKBENT: usize = 0x4B46;
const KDSKBENT: usize = 0x4B47;
const KDGKBSENT: usize = 0x4B48;
const KDSKBSENT: usize = 0x4B49;
const KDKBDREP: usize = 0x4B52;
const KDGKBMETA: usize = 0x4B62;
const KDSKBMETA: usize = 0x4B63;
const KDGKBLED: usize = 0x4B64;
const KDSKBLED: usize = 0x4B65;

/// `kb_string` in `struct kbsentry`.
const KBSENT_STRING: usize = 512;

/// `KDGKBTYPE` — the only value Linux has reported for decades.
const KB_101: u8 = 0x02;

/// `struct vt_mode` is 8 bytes, not 6.
///
/// ```c
/// struct vt_mode { char mode; char waitv; short relsig, acqsig, frsig; };
/// ```
///
/// Two chars then three shorts, with the shorts 2-byte aligned: 1 + 1 + 2 + 2 +
/// 2 = 8. Counting the chars and shorts and stopping at 6 is the easy mistake,
/// and it is not a harmless one — a 6-byte copy drops `frsig` and, worse, a
/// 6-byte `VT_GETMODE` leaves two bytes of the caller's struct unwritten, so a
/// client that round-trips GETMODE→SETMODE feeds back stack garbage as its
/// acquire signal.
const VT_MODE_SIZE: usize = 8;
/// `struct vt_stat { unsigned short v_active, v_signal, v_state; }`.
const VT_STAT_SIZE: usize = 6;

/// Store `v` at user address `arg`: 0, or EFAULT for a pointer the copy
/// could not complete (see `sched::uaccess`).
fn put<T: Copy>(arg: usize, v: T) -> isize {
    if sched::uaccess::write_user(arg, v) { 0 } else { EFAULT }
}

/// Load a `T` from user address `arg`; None for a bad pointer.
fn get<T: Copy>(arg: usize) -> Option<T> { sched::uaccess::read_user(arg) }

/// Linux's `perm` in `vt_ioctl()`: may the caller change the state of VT `idx`
/// (0-based) or switch consoles through it? With CAP_SYS_TTY_CONFIG, or when
/// the VT is its controlling terminal.
///
/// VT 1 shares its screen with the console session, so while a process of
/// another session has taken it over (a display server: `VT_PROCESS` or
/// `KD_GRAPHICS`) it is not the console session's to change.
fn may_config(idx: usize) -> bool {
    if sched::caps::host_capable(sched::caps::CAP_SYS_TTY_CONFIG) { return true; }
    let (sid, _) = sched::current_sid_pgid();
    if sid == 0 { return false; }
    if idx != 0 {
        return session_pair(idx).is_some_and(|p| crate::pty::ctty_for_sid(sid) == Some(p));
    }
    if !crate::console_is_ctty_of(sid) { return false; }
    let (owner, gfx) = { let m = MODES.lock(); (m[0].owner, m[0].gfx_owner) };
    [owner, gfx].iter().all(|&p| p == 0 || sched::cred::sid_of(p) == sid as isize)
}

/// Handle a VT/KD ioctl against VT `vt` (1-based; 0 means "the active one",
/// which is what `/dev/tty0` names).
///
/// # Safety
///
/// `arg` is a user pointer for the commands that take one. The caller must
/// have validated it against the calling address space; this mirrors the rest
/// of the tty server's ioctl surface, which reads and writes user structs
/// directly. Every such access here happens with no lock held, per the tree's
/// standing rule that user memory is never touched under a spinlock — a
/// demand-paging fault under one re-enters the scheduler and freezes every CPU.
pub unsafe fn ioctl(vt: usize, cmd: usize, arg: usize) -> isize {
    if !READY.load(Ordering::Acquire) { init(); }

    let idx = if vt == 0 {
        active_idx()
    } else if vt <= VT_COUNT {
        vt - 1
    } else {
        return EINVAL;
    };

    if matches!(cmd, VT_SETMODE | VT_RELDISP | VT_ACTIVATE | VT_WAITACTIVE
                     | KDSETMODE | KDSKBMODE | KDSETLED | KDSKBLED) && !may_config(idx) {
        return EPERM;
    }

    match cmd {
        VT_OPENQRY => {
            if arg == 0 { return EFAULT; }
            let free = {
                let m = MODES.lock();
                (0..VT_COUNT).find(|&i| !m[i].allocated).map(|i| i as i32 + 1)
            };
            // Linux reports "none free" in the out-parameter as -1 and still
            // succeeds; callers test the value, not the return.
            put(arg, free.unwrap_or(-1))
        }

        VT_GETMODE => {
            if arg == 0 { return EFAULT; }
            let mut buf = [0u8; VT_MODE_SIZE];
            {
                let m = MODES.lock();
                buf[0] = m[idx].mode;
                buf[1] = m[idx].waitv;
                buf[2..4].copy_from_slice(&m[idx].relsig.to_ne_bytes());
                buf[4..6].copy_from_slice(&m[idx].acqsig.to_ne_bytes());
                buf[6..8].copy_from_slice(&m[idx].frsig.to_ne_bytes());
            }
            put(arg, buf)
        }

        VT_SETMODE => {
            if arg == 0 { return EFAULT; }
            let buf: [u8; VT_MODE_SIZE];
            buf = match get(arg) { Some(b) => b, None => return EFAULT };
            let mode = buf[0];
            if mode != VT_AUTO && mode != VT_PROCESS { return EINVAL; }
            let owner = sched::current_tgid();
            let mut m = MODES.lock();
            m[idx].mode = mode;
            m[idx].waitv = buf[1];
            m[idx].relsig = u16::from_ne_bytes([buf[2], buf[3]]);
            m[idx].acqsig = u16::from_ne_bytes([buf[4], buf[5]]);
            m[idx].frsig = u16::from_ne_bytes([buf[6], buf[7]]);
            m[idx].owner = if mode == VT_PROCESS { owner } else { 0 };
            m[idx].allocated = true;
            0
        }

        VT_GETSTATE => {
            if arg == 0 { return EFAULT; }
            let v_active = (active_idx() + 1) as u16;
            // v_state is a bitmask of "in use" consoles. Linux always sets bit
            // 0 (there is no VT 0 to be in use, and clients test bits 1..N).
            let mut v_state: u16 = 1;
            {
                let m = MODES.lock();
                for i in 0..VT_COUNT {
                    if m[i].allocated { v_state |= 1 << (i + 1); }
                }
            }
            let mut buf = [0u8; VT_STAT_SIZE];
            buf[0..2].copy_from_slice(&v_active.to_ne_bytes());
            buf[2..4].copy_from_slice(&0u16.to_ne_bytes()); // v_signal — unused
            buf[4..6].copy_from_slice(&v_state.to_ne_bytes());
            put(arg, buf)
        }

        VT_RELDISP => {
            let owner = { MODES.lock()[idx].owner };
            // Only the console's own VT_PROCESS owner may answer for it;
            // otherwise any process could complete somebody else's handshake.
            if owner != 0 && owner != sched::current_tgid() { return EPERM; }
            reldisp(idx, arg)
        }

        VT_ACTIVATE => { set_origin(SRC_IOCTL, sched::current_tgid()); switch_to(arg) }
        VT_WAITACTIVE => wait_active(arg),
        VT_DISALLOCATE => disallocate(arg),

        KDGETMODE => {
            if arg == 0 { return EFAULT; }
            let g = { MODES.lock()[idx].graphics };
            put(arg, if g { KD_GRAPHICS as i32 } else { KD_TEXT as i32 })
        }

        KDSETMODE => {
            let graphics = match arg as u32 {
                KD_TEXT => false,
                KD_GRAPHICS => true,
                _ => return EINVAL,
            };
            let me = sched::current_tgid();
            if !graphics {
                // First, as in `cleanup_pid`. The caller's own devices stay.
                let ended = {
                    let mut m = MODES.lock();
                    let e = m[idx].session == me;
                    if e { m[idx].session = 0; }
                    e
                };
                if ended { evdev_vt_session(idx as u32 + 1, me, GRAPHICAL_ENDS); }
            }
            let starts = graphics && graphical_vt_of(me) != Some(idx + 1);
            let login = if starts { sched::audit::session_of(sched::current_pid()) } else { None };
            // A switch reads the mode and publishes it with this lock held.
            let guard = SWITCH_LOCK.lock();
            let changed = {
                let mut m = MODES.lock();
                let prev = m[idx].graphics;
                m[idx].graphics = graphics;
                m[idx].gfx_owner = if graphics { me } else { 0 };
                if starts { (m[idx].session, m[idx].login) = (me, login); }
                m[idx].allocated = true;
                prev != graphics
            };
            if changed { stats::KD_SETS[graphics as usize].fetch_add(1, Ordering::Relaxed); }
            // KD_GRAPHICS on the console you are looking at is how a compositor
            // says "stop drawing on me"; KD_TEXT is how it hands the screen
            // back on the way out. Both must take effect now, not at the next
            // switch — cosmic-comp sets KD_GRAPHICS before its first present,
            // so waiting would leave the console painting over its opening
            // frames, which is the exact failure the scanout ownership block
            // documents.
            if changed && idx == active_idx() {
                if graphics {
                    ACTIVE.fetch_or(ACTIVE_GFX, Ordering::Relaxed);
                    crate::keyboard::repeat_cancel();
                    fb_vt_console_gate(false);
                } else {
                    set_active_text_now(idx);
                }
            }
            drop(guard);
            if starts { evdev_vt_session(idx as u32 + 1, me, GRAPHICAL_STARTS); }
            if login.is_some() && !LOGINS_KEPT.swap(true, Ordering::SeqCst) { evdev_logins_kept(); }
            0
        }

        KDGKBMODE => {
            if arg == 0 { return EFAULT; }
            let mode = { MODES.lock()[idx].kb_mode() };
            put(arg, mode as i32)
        }

        KDSKBMODE => {
            let mode = arg as u32;
            if mode > K_OFF { return EINVAL; }
            let _guard = SWITCH_LOCK.lock();
            MODES.lock()[idx].kb_mode_p1 = (mode + 1) as u8;
            // Publish to the IRQ-readable mirror on the same path that changes
            // it, not on the next switch: a client sets K_RAW immediately
            // before it starts reading, and a mode that lands one switch late
            // is a window in which its scancodes go to the line discipline.
            if idx == active_idx() {
                ACTIVE.store(active_word(idx, active_is_graphics(), (mode + 1) as u8), Ordering::Relaxed);
                crate::keyboard::repeat_cancel();
                if idx == 0 && kb_mode_is_text(mode) { crate::keyboard::console_resync(); }
            }
            0
        }

        KDGKBTYPE => {
            if arg == 0 { return EFAULT; }
            put(arg, KB_101)
        }

        KDGETLED => {
            if arg == 0 { return EFAULT; }
            put(arg, crate::keyboard::get_led(idx))
        }

        KDSETLED => {
            // Bits 0..2 drive the LEDs directly; any higher bit returns them
            // to showing the lock flags (Linux's setledstate). There are no
            // LEDs on the device either way; the state is what is reported.
            if arg > 0xff { return EINVAL; }
            crate::keyboard::set_led(idx, arg);
            0
        }

        KDGKBLED => {
            if arg == 0 { return EFAULT; }
            put(arg, crate::keyboard::get_kbled(idx))
        }

        KDSKBLED => crate::keyboard::set_kbled(idx, arg),

        KDGKBMETA => {
            if arg == 0 { return EFAULT; }
            put(arg, crate::keyboard::get_meta(idx) as i32)
        }

        KDSKBMETA => crate::keyboard::set_meta(idx, arg),

        KDGKBENT | KDSKBENT => {
            if arg == 0 { return EFAULT; }
            // struct kbentry { unsigned char kb_table, kb_index; unsigned short kb_value; }
            let e: [u8; 4] = match get(arg) { Some(e) => e, None => return EFAULT };
            let unicode = { MODES.lock()[idx].kb_mode() } == K_UNICODE;
            if cmd == KDGKBENT {
                let v = crate::keyboard::get_ent(e[0], e[1], unicode);
                put(arg + 2, v.to_ne_bytes())
            } else {
                if !sched::caps::host_capable(sched::caps::CAP_SYS_TTY_CONFIG) { return EPERM; }
                let v = u16::from_ne_bytes([e[2], e[3]]);
                crate::keyboard::set_ent(e[0], e[1], v, unicode)
            }
        }

        KDGKBSENT => {
            if arg == 0 { return EFAULT; }
            // struct kbsentry { unsigned char kb_func; unsigned char kb_string[512]; }
            let func: u8 = match get(arg) { Some(f) => f, None => return EFAULT };
            let mut b = [0u8; 64];
            let n = crate::keyboard::get_func(func, &mut b);
            if sched::uaccess::copy_to_user(arg + 1, b.as_ptr(), n + 1) != 0 { return EFAULT; }
            0
        }

        KDSKBSENT => {
            if arg == 0 { return EFAULT; }
            if !sched::caps::host_capable(sched::caps::CAP_SYS_TTY_CONFIG) { return EPERM; }
            let func: u8 = match get(arg) { Some(f) => f, None => return EFAULT };
            let mut b = [0u8; KBSENT_STRING];
            if sched::uaccess::copy_from_user(b.as_mut_ptr(), arg + 1, KBSENT_STRING) != 0 { return EFAULT; }
            let n = b.iter().position(|&c| c == 0).unwrap_or(KBSENT_STRING);
            crate::keyboard::set_func(func, &b[..n])
        }

        KDKBDREP => {
            if arg == 0 { return EFAULT; }
            // Linux asks for CAP_SYS_TTY_CONFIG: the rate is global.
            if !sched::caps::host_capable(sched::caps::CAP_SYS_TTY_CONFIG) { return EPERM; }
            // struct kbd_repeat { int delay; int period; } — positive fields
            // set, and the values in force come back either way.
            let mut r: [u8; 8] = match get(arg) { Some(r) => r, None => return EFAULT };
            let d = i32::from_ne_bytes([r[0], r[1], r[2], r[3]]);
            let p = i32::from_ne_bytes([r[4], r[5], r[6], r[7]]);
            let (d, p) = crate::keyboard::kbdrep(d, p);
            r[0..4].copy_from_slice(&d.to_ne_bytes());
            r[4..8].copy_from_slice(&p.to_ne_bytes());
            put(arg, r)
        }

        _ => ENOTTY,
    }
}

/// True for the commands [`ioctl`] answers, so the caller can route without
/// duplicating the table. Keeps the dispatch in syscall.rs to one predicate.
pub fn owns_ioctl(cmd: usize) -> bool {
    matches!(
        cmd,
        VT_OPENQRY | VT_GETMODE | VT_SETMODE | VT_GETSTATE | VT_RELDISP
            | VT_ACTIVATE | VT_WAITACTIVE | VT_DISALLOCATE
            | KDGETLED | KDSETLED | KDGKBTYPE | KDSETMODE | KDGETMODE
            | KDGKBMODE | KDSKBMODE | KDGKBENT | KDSKBENT | KDGKBSENT | KDSKBSENT
            | KDKBDREP | KDGKBMETA | KDSKBMETA | KDGKBLED | KDSKBLED
    )
}

/// Bytes `arg` may be read or written through for `cmd` (for the caller's
/// user-pointer validation); 8 covers every command but the string ones.
pub fn ioctl_arg_len(cmd: usize) -> usize {
    match cmd {
        KDGKBSENT | KDSKBSENT => 1 + KBSENT_STRING,
        _ => 8,
    }
}

// ── Text sessions (VT 2..6) ───────────────────────────────────────────────────
//
// VT 1 is the console: serial and keyboard unified, with the kernel's own fast
// paths for fd 0/1/2, and the serial `login:` the harness drives. VTs 2..6 are
// what Linux's are — independent terminals, each with its own line discipline,
// controlling-terminal session and screen — and the cheapest correct way to
// give them all of that is the pty pool, which already has every piece: full
// termios, ISIG/job control, `TIOCSCTTY`, `/dev/tty` resolution, poll, and the
// fd-table plumbing of a `VnodeKind::Pty`. A VT's pair is allocated on the first
// `open("/dev/ttyN")` and the kernel is its master for good:
//
// * **Input.** [`kbd_event`] runs on the input IRQ for every keyboard key that
//   is not a serial byte. While a text VT other than 1 is on screen in a
//   text keyboard mode, the key is translated through the keymap
//   ([`crate::keyboard`], Linux's `defkeymap` unless loadkmap replaced it;
//   autorepeat from [`kbd_tick`]) into a small per-VT queue and kept
//   away from the console tap entirely — that is the "typing on VT 2 must not
//   reach the serial shell" half. The queue is run through the discipline from
//   task context ([`pump_input`]): by the session's reader before it looks,
//   by its poller, and by the syscall-return hook for a job that is not
//   reading (so ^C reaches a busy foreground job).
// * **Output.** Whatever the slave writes (and the discipline echoes) is
//   drained straight into the VT's text plane by [`flush_output`], in the
//   writer's context, and drawn on the framebuffer only while that VT is on
//   screen. The console's own bytes now go to VT 1's plane and are drawn only
//   while VT 1 is on screen ([`console_on_screen`]).
// * **Queries.** The Linux console answers `CSI 6 n` (cursor position),
//   `CSI 5 n` (status) and `CSI c` (device attributes) itself; a line editor
//   (crossterm, so brush) waits for the first of those before it draws a
//   prompt. [`render`] answers them from the mirror's cursor, as the console's
//   `answer_cursor_position_report` does from the framebuffer's.

/// The pty pair backing VT `idx` (zero-based), `PairId::to_bits`; 0 = no session yet.
static VT_PAIR: [AtomicU64; VT_COUNT] = [const { AtomicU64::new(0) }; VT_COUNT];
/// Serialises session allocation, so two racing first opens share one pair.
static SESSION_LOCK: Mutex<()> = Mutex::new(());
/// Taken around "decide whether this VT is on screen, mirror, draw" by
/// [`render`], and around "publish the new active VT, repaint it" by
/// [`complete_switch`]. Task context only.
static DRAW_LOCK: Mutex<()> = Mutex::new(());
/// Serialises draining of session output, so two writers on two CPUs cannot
/// reorder one VT's byte stream between the drain and the paint.
static RENDER_LOCK: Mutex<()> = Mutex::new(());

fn session_pair(idx: usize) -> Option<PairId> {
    PairId::from_bits(VT_PAIR[idx].load(Ordering::Acquire))
}

/// Is `pair` the pair of VT `n` (2..=6)?
pub(crate) fn is_session(n: usize, pair: PairId) -> bool { VT_PAIR[n - 1].load(Ordering::Acquire) == pair.to_bits() }

/// True while some process holds VT `idx`'s session open.
fn session_busy(idx: usize) -> bool {
    session_pair(idx).map_or(false, |p| crate::pty::slave_refs(p) != 0)
}

/// Open the session on VT `n` (2..=6), allocating it on first use. Returns the
/// pty pair and the generation of the new descriptor, with one slave reference
/// taken for it.
pub fn session_open(n: usize) -> Result<(PairId, u32), i32> {
    if n < 2 || n > VT_COUNT { return Err(-6); } // ENXIO
    if !READY.load(Ordering::Acquire) { init(); }
    let idx = n - 1;
    let pair = match session_pair(idx) {
        Some(p) => p,
        None => {
            let _g = SESSION_LOCK.lock();
            match session_pair(idx) {
                Some(p) => p,
                None => {
                    let (cols, rows, _) = grid();
                    let p = crate::pty::alloc_vt(n as u8, rows as u16, cols as u16)
                        .ok_or(-23)?; // ENFILE: pty pool exhausted
                    VT_PAIR[idx].store(p.to_bits(), Ordering::Release);
                    MODES.lock()[idx].allocated = true;
                    p
                }
            }
        }
    };
    let gen = crate::pty::slave_open(pair)?;
    Ok((pair, gen))
}

// ── keyboard → session ────────────────────────────────────────────────────────

const KBD_QUEUE: usize = 256;

struct KbdQueue { buf: [u8; KBD_QUEUE], r: usize, n: usize }

static KBD: Mutex<[KbdQueue; VT_COUNT]> =
    Mutex::new([const { KbdQueue { buf: [0; KBD_QUEUE], r: 0, n: 0 } }; VT_COUNT]);
/// Bit `idx` set while VT `idx`'s queue may hold bytes.
static KBD_PENDING: AtomicU32 = AtomicU32::new(0);
/// Route one keyboard `EV_KEY` (never a serial byte) for the text sessions.
///
/// Returns true when the key belongs to a text VT other than 1 and must NOT be
/// queued for the console tap. `console_ok` is the caller's "the keyboard is
/// the line discipline's" verdict about `front`; when it is false
/// a graphical or raw-mode owner has the keys and they go to evdev clients only.
///
/// Every edge goes through the keymap ([`crate::keyboard`]), whatever is on
/// screen, so the modifier state is right when the keyboard comes back; only a
/// key on a text VT 2..6 produces bytes. Those land in a per-VT queue that task
/// context runs through the line discipline ([`pump_input`]).
///
/// IRQ context: atomics plus IRQ-masked spinlocks that task context takes with
/// interrupts masked too, and no wake: a true return makes evdev's end-of-drain
/// flush wake the session readers parked on their ptys ([`kbd_wake_tags`]).
pub fn kbd_event(front: Front, code: u16, value: i32, console_ok: bool, now_ns: u64) -> bool {
    let idx = front.idx();
    let routed = idx != 0 && console_ok;
    if routed { crate::keyboard::repeat_edge(code, value, now_ns); }
    else if value == 0 { crate::keyboard::repeat_edge(code, 0, now_ns); }
    let unicode = front.unicode();
    let mut out = crate::keyboard::Out::new();
    let to = if routed && session_pair(idx).is_some() { Some(idx) } else { None };
    crate::keyboard::irq_key(to, code, value, unicode, &mut out);
    if !routed { return false; }
    // A text VT other than the console is on screen: the key is its session's
    // or nobody's — never the serial shell's.
    if to.is_none() {
        if value == 1 { stats::KBD_NOSESSION.fetch_add(1, Ordering::Relaxed); }
        return true;
    }
    apply_key_switch(&out);
    queue_bytes(idx, out.bytes());
    true
}

/// Autorepeat, from the input drain at the end of every tick: if the held key
/// is due, run it through the keymap again as a repeat (value 2) for the text
/// VT on screen. Returns true when bytes were queued, so the caller wakes the
/// session's reader — a repeat has no input event of its own to do it.
pub fn kbd_tick(now_ns: u64) -> bool {
    let code = match crate::keyboard::repeat_due(now_ns) { Some(c) => c, None => return false };
    let front = front();
    let idx = front.idx();
    if idx == 0 || !front.keyboard_is_console() || session_pair(idx).is_none() { return false; }
    let unicode = front.unicode();
    let mut out = crate::keyboard::Out::new();
    crate::keyboard::irq_key(Some(idx), code, 2, unicode, &mut out);
    apply_key_switch(&out);
    queue_bytes(idx, out.bytes())
}

/// The console reader on VT 1 translating a key it popped from the console tap
/// (`read_input_byte` in kernel/src/syscall.rs). Task context. The keymap and
/// the lock state are VT 1's; the modifier state is the reader's own, in queue
/// order — see [`crate::keyboard::console_key`].
pub fn console_translate(code: u16, value: i32, out: &mut crate::keyboard::Out) {
    let unicode = { MODES.lock()[0].kb_mode() } == K_UNICODE;
    crate::keyboard::console_key(code, value, unicode, out);
    apply_key_switch(out);
}

/// A keymap entry asked for a console switch (`Console_N`, `Incr_Console`,
/// `Decr_Console`, `Last_Console`). One atomic store; IRQ-safe.
fn apply_key_switch(out: &crate::keyboard::Out) {
    let cur = active_idx();
    let n = match (out.switch_to, out.switch_rel) {
        (n, _) if n != 0 => n,
        (_, 1) => (cur + 1) % VT_COUNT + 1,
        (_, -1) => (cur + VT_COUNT - 1) % VT_COUNT + 1,
        (_, 2) => LAST_ACTIVE.load(Ordering::Relaxed) + 1,
        _ => return,
    };
    if n <= VT_COUNT { switch_request(n); }
}

/// Append `bytes` to VT `idx`'s keyboard queue. IRQ-safe.
fn queue_bytes(idx: usize, bytes: &[u8]) -> bool {
    if bytes.is_empty() { return false; }
    let f = unsafe { arch_interrupt_save() };
    {
        let mut q = KBD.lock();
        let q = &mut q[idx];
        for &b in bytes {
            if q.n >= KBD_QUEUE { stats::KBD_OVERFLOW.fetch_add(1, Ordering::Relaxed); break; }
            let w = (q.r + q.n) % KBD_QUEUE;
            q.buf[w] = b;
            q.n += 1;
        }
    }
    unsafe { arch_interrupt_restore(f) };
    KBD_PENDING.fetch_or(1 << idx, Ordering::Release);
    stats::KBD_ROUTED[idx].fetch_add(bytes.len() as u64, Ordering::Relaxed);
    true
}

/// The poll tags (`PTY`, pair) of the text sessions whose keystroke queue holds
/// bytes not yet run through the discipline: what evdev wakes at the end of an
/// input drain after a key was routed here or autorepeated ([`kbd_event`],
/// [`kbd_tick`]). A session reader polls or reads its pty slave, whose probe
/// pumps this queue and reports exactly that tag. IRQ context: atomics only.
pub fn kbd_wake_tags() -> u64 {
    let pend = KBD_PENDING.load(Ordering::Acquire);
    let mut tags = 0u64;
    for idx in 0..VT_COUNT {
        if pend & (1 << idx) == 0 { continue; }
        if let Some(p) = session_pair(idx) {
            tags |= sched::poll_tag(sched::poll_class::PTY, p.slot() as u32);
        }
    }
    tags
}

/// Drop VT `n`'s keystrokes that have not reached the line discipline: part of
/// a hangup. Called with the pty pool locked; nothing takes that under `KBD`.
pub(crate) fn drop_keys(n: usize) {
    if n < 1 || n > VT_COUNT { return; }
    let f = unsafe { arch_interrupt_save() };
    {
        let mut q = KBD.lock();
        q[n - 1].r = 0;
        q[n - 1].n = 0;
        KBD_PENDING.fetch_and(!(1 << (n - 1)), Ordering::AcqRel);
    }
    unsafe { arch_interrupt_restore(f) };
}

/// Run VT `n`'s queued keystrokes through its line discipline. Task context.
pub fn pump_input(n: usize) {
    if n < 2 || n > VT_COUNT { return; }
    let idx = n - 1;
    if KBD_PENDING.load(Ordering::Acquire) & (1 << idx) == 0 { return; }
    let pair = match session_pair(idx) { Some(p) => p, None => return };
    let mut buf = [0u8; KBD_QUEUE];
    let k = {
        let f = unsafe { arch_interrupt_save() };
        let k = {
            let mut q = KBD.lock();
            let q = &mut q[idx];
            let k = q.n;
            for i in 0..k { buf[i] = q.buf[(q.r + i) % KBD_QUEUE]; }
            q.r = 0;
            q.n = 0;
            KBD_PENDING.fetch_and(!(1 << idx), Ordering::AcqRel);
            k
        };
        unsafe { arch_interrupt_restore(f) };
        k
    };
    if k > 0 { crate::pty::kernel_input(pair, &buf[..k]); }
}

fn pump_all() {
    let pend = KBD_PENDING.load(Ordering::Acquire);
    for idx in 1..VT_COUNT {
        if pend & (1 << idx) != 0 { pump_input(idx + 1); }
    }
}

// ── session → screen ──────────────────────────────────────────────────────────

/// Query recogniser state for one VT: just enough of a CSI parser to spot the
/// three requests the Linux console answers itself.
#[derive(Clone, Copy)]
struct Query { st: u8, len: u8, params: [u8; 8] }
static QUERIES: Mutex<[Query; VT_COUNT]> =
    Mutex::new([const { Query { st: 0, len: 0, params: [0; 8] } }; VT_COUNT]);

/// Drain VT `n`'s session output onto its screen. Task context.
pub fn flush_output(n: usize) {
    if n < 2 || n > VT_COUNT { return; }
    let idx = n - 1;
    let pair = match session_pair(idx) { Some(p) => p, None => return };
    let mut replies = [0u8; 64];
    let mut rn = 0usize;
    {
        let _r = RENDER_LOCK.lock();
        let mut buf = [0u8; 512];
        loop {
            let k = crate::pty::drain_output(pair, &mut buf);
            if k == 0 { break; }
            render(idx, &buf[..k], &mut replies, &mut rn);
        }
    }
    // After RENDER_LOCK: the reply runs the input discipline, whose echo (if
    // the session left ECHO on) comes straight back through here.
    if rn > 0 { crate::pty::kernel_input(pair, &replies[..rn]); }
}

fn push_reply(replies: &mut [u8; 64], rn: &mut usize, bytes: &[u8]) {
    if *rn + bytes.len() <= replies.len() {
        replies[*rn..*rn + bytes.len()].copy_from_slice(bytes);
        *rn += bytes.len();
    }
}

fn push_dec(out: &mut [u8; 16], len: &mut usize, mut v: u32) {
    let mut d = [0u8; 10];
    let mut i = 0;
    if v == 0 { d[0] = b'0'; i = 1; }
    while v > 0 { d[i] = b'0' + (v % 10) as u8; v /= 10; i += 1; }
    while i > 0 { i -= 1; out[*len] = d[i]; *len += 1; }
}

fn render(idx: usize, bytes: &[u8], replies: &mut [u8; 64], rn: &mut usize) {
    let (cols, rows, scroll) = grid();
    let _d = DRAW_LOCK.lock();
    let on_screen = active_idx() == idx && is_text_console()
        && !unsafe { fb_vt_scanout_owned() };
    {
        let mut s = SCREENS.lock();
        let mut q = QUERIES.lock();
        let q = &mut q[idx];
        for &b in bytes {
            s[idx].putc(b, cols, rows, scroll);
            match (q.st, b) {
                (_, 0x1b) => { q.st = 1; }
                (1, b'[') => { q.st = 2; q.len = 0; }
                // DECKPAM / DECKPNM: the keypad's application mode, which the
                // keyboard needs (Linux keeps it in the same kbd_struct).
                (1, b'=') => { crate::keyboard::set_keypad_app(idx, true); q.st = 0; }
                (1, b'>') => { crate::keyboard::set_keypad_app(idx, false); q.st = 0; }
                (2, b'h') | (2, b'l') => {
                    let on = b == b'h';
                    let p = &q.params[..q.len as usize];
                    if p == b"?1" { crate::keyboard::set_cursor_app(idx, on); }   // DECCKM
                    else if p == b"20" { crate::keyboard::set_crlf(idx, on); }    // LNM
                    q.st = 0;
                }
                (2, b'0'..=b'9' | b';' | b'?' | b'>') => {
                    if (q.len as usize) < q.params.len() { q.params[q.len as usize] = b; q.len += 1; }
                }
                (2, b'n') => {
                    let p = &q.params[..q.len as usize];
                    if p == b"6" {
                        let mut r = [0u8; 16];
                        r[0] = 0x1b; r[1] = b'[';
                        let mut l = 2;
                        push_dec(&mut r, &mut l, s[idx].cur_row + 1);
                        r[l] = b';'; l += 1;
                        push_dec(&mut r, &mut l, s[idx].cur_col.min(cols as u32 - 1) + 1);
                        r[l] = b'R'; l += 1;
                        push_reply(replies, rn, &r[..l]);
                    } else if p == b"5" {
                        push_reply(replies, rn, b"\x1b[0n");
                    }
                    q.st = 0;
                }
                (2, b'c') => {
                    let p = &q.params[..q.len as usize];
                    if p.is_empty() || p == b"0" { push_reply(replies, rn, b"\x1b[?6c"); }
                    q.st = 0;
                }
                (2, _) => { q.st = 0; }
                (_, _) => { q.st = 0; }
            }
        }
    }
    if on_screen {
        unsafe { kernel_vt_fb_write(bytes.as_ptr(), bytes.len()) };
    }
}

// ── statistics (/proc/vtstat) ─────────────────────────────────────────────────

/// Counters for `/proc/vtstat`. Written by this module, by the DRM master gate
/// (`drivers/src/drm_device_interface.rs`) and by the evdev server; the VFS
/// renders them. Measurement, not policy: nothing reads them to decide.
pub mod stats {
    use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    pub static KBD_ROUTED: [AtomicU64; super::VT_COUNT] =
        [const { AtomicU64::new(0) }; super::VT_COUNT];
    pub static KBD_NOSESSION: AtomicU64 = AtomicU64::new(0);
    pub static KBD_OVERFLOW: AtomicU64 = AtomicU64::new(0);
    /// DRM master: grants by SET_MASTER, refusals of SET_MASTER (EBUSY, or
    /// EACCES while backgrounded), DROP_MASTER ok / EINVAL, implicit grants
    /// at a first master-only ioctl, and master-only ioctls refused EACCES.
    pub static MASTER_SET_OK: AtomicU64 = AtomicU64::new(0);
    pub static MASTER_SET_BUSY: AtomicU64 = AtomicU64::new(0);
    pub static MASTER_SET_ACCES: AtomicU64 = AtomicU64::new(0);
    pub static MASTER_DROP_OK: AtomicU64 = AtomicU64::new(0);
    pub static MASTER_DROP_INVAL: AtomicU64 = AtomicU64::new(0);
    pub static MASTER_IMPLICIT: AtomicU64 = AtomicU64::new(0);
    pub static MASTER_GATE_REFUSED: AtomicU64 = AtomicU64::new(0);
    pub static MASTER_CLEARED: AtomicU64 = AtomicU64::new(0);
    /// Legacy FLIP_PAGE (0x1004) presents that succeeded, and the fb id /
    /// card0 open of the last one: a scanout observable that needs no
    /// screenshot (lane gamevt, L12 #56).
    pub static FLIP_PRESENTS: AtomicU64 = AtomicU64::new(0);
    pub static FLIP_LAST_FB: AtomicU32 = AtomicU32::new(0);
    pub static FLIP_LAST_OPEN: AtomicU32 = AtomicU32::new(0);
    /// Last grant or release (card0 open id, 0 = none) and the VT it was on.
    pub static MASTER_HOLDER: AtomicU32 = AtomicU32::new(0);
    pub static MASTER_HOLDER_VT: AtomicU32 = AtomicU32::new(0);
    /// The master of each VT (card0 open id, 0 = none): one grant per VT.
    pub static MASTER_BY_VT: [AtomicU32; super::VT_COUNT] =
        [const { AtomicU32::new(0) }; super::VT_COUNT];
    /// evdev: EVIOCREVOKE calls that revoked an open, and reads/ioctls/polls
    /// refused ENODEV on a revoked open afterwards.
    pub static EV_REVOKES: AtomicU64 = AtomicU64::new(0);
    pub static EV_REVOKED_REFUSALS: AtomicU64 = AtomicU64::new(0);
    /// Events not delivered to a queue because an EVIOCGRAB held the node.
    pub static EV_GRAB_FILTERED: AtomicU64 = AtomicU64::new(0);
    /// Events not delivered to a queue pinned to an off-screen VT.
    pub static EV_VT_FILTERED: AtomicU64 = AtomicU64::new(0);
    /// Completed VT switches.
    pub static SWITCHES: AtomicU64 = AtomicU64::new(0);
    /// The last 8 completed switches: `tick << 24 | from << 20 | to << 16`
    /// in word 0 and the origin word in word 1 (see `SWITCH_ORIGIN`).
    pub static SWITCH_LOG: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];

    pub fn log_switch(from: usize, to: usize, origin: u32) {
        let n = SWITCHES.load(Ordering::Relaxed) as usize; // already counted
        let i = (n.wrapping_sub(1) % 8) * 2;
        let t = sched::ticks();
        SWITCH_LOG[i].store((t << 24) | ((from as u64 & 0xf) << 20) | ((to as u64 & 0xf) << 16),
            Ordering::Relaxed);
        SWITCH_LOG[i + 1].store(origin as u64, Ordering::Relaxed);
    }
    /// `KDSETMODE` transitions: [to KD_TEXT, to KD_GRAPHICS].
    pub static KD_SETS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    /// VTs put back in KD_TEXT because their KD_GRAPHICS owner died.
    pub static GFX_REVERTED: AtomicU64 = AtomicU64::new(0);
    /// Repaints of a VT's text plane onto the display, per VT (switches to a
    /// text VT, KD_TEXT, scanout reclaim). A repaint of VT 1 while a
    /// graphical session owns it is the "console flash" on return.
    pub static REPAINTS: [AtomicU64; super::VT_COUNT] =
        [const { AtomicU64::new(0) }; super::VT_COUNT];
}

struct SliceWriter<'a> { buf: &'a mut [u8], len: usize }
impl core::fmt::Write for SliceWriter<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let b = s.as_bytes();
        let n = b.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&b[..n]);
        self.len += n;
        Ok(())
    }
}

/// Render `/proc/vtgrid` (tests): the whole cell grid of VT index `vt`
/// (0-based) as hex code points, one `row <r>:` line per row with trailing
/// blanks trimmed, with `bg <row>:` palette indices for rows that set a background, after a `vtgrid <vt+1> <cur_col> <cur_row>` header.
/// `WIDE_CONT` shows as 80000000; a blank cell as 0.
pub fn grid_text(vt: usize, buf: &mut [u8]) -> usize {
    use core::fmt::Write;
    let mut w = SliceWriter { buf, len: 0 };
    if vt >= VT_COUNT { return 0; }
    let s = SCREENS.lock();
    let _ = writeln!(w, "vtgrid {} {} {} {}", vt + 1, s[vt].cur_col, s[vt].cur_row, !s[vt].cursor_hidden as u8);
    for r in 0..VT_ROWS {
        let row = &s[vt].cells[r * VT_COLS..(r + 1) * VT_COLS];
        let end = row.iter().rposition(|&c| c as u32 != 0).map_or(0, |i| i + 1);
        let _ = write!(w, "row {}:", r);
        for &c in &row[..end] { let _ = write!(w, " {:x}", c as u32); }
        let _ = writeln!(w);
        // Background palette index per cell, only for rows that use one.
        let fend = row.iter().rposition(|&c| (c >> 32) as u32 & FG_XOR != 0).map_or(0, |i| i + 1);
        if fend != 0 {
            let _ = write!(w, "fg {}:", r);
            for &c in &row[..fend] { let _ = write!(w, " {:x}", ((c >> 32) as u32 & FG_XOR) ^ FG_XOR); }
            let _ = writeln!(w);
        }
        let bend = row.iter().rposition(|&c| (c >> 56) != 0).map_or(0, |i| i + 1);
        if bend != 0 {
            let _ = write!(w, "bg {}:", r);
            for &c in &row[..bend] { let _ = write!(w, " {:x}", (c >> 56) as u32); }
            let _ = writeln!(w);
        }
    }
    w.len
}

/// Render `/proc/vtstat` into `buf`; returns the length.
pub fn stats_text(buf: &mut [u8]) -> usize {
    use core::fmt::Write;
    use stats::*;
    let r = |a: &AtomicU64| a.load(Ordering::Relaxed);
    let mut w = SliceWriter { buf, len: 0 };
    let _ = writeln!(w, "active {}", active());
    let _ = writeln!(w, "switches {}", r(&SWITCHES));
    {
        // Oldest first: "switch_log tick:from>to:src:tgid ...", 1-based VTs,
        // src ioctl|key|rescue|watchdog|-.
        let n = r(&SWITCHES) as usize;
        let _ = write!(w, "switch_log");
        for k in n.saturating_sub(8)..n {
            let i = (k % 8) * 2;
            let a = SWITCH_LOG[i].load(Ordering::Relaxed);
            let o = SWITCH_LOG[i + 1].load(Ordering::Relaxed) as u32;
            let src = match o >> 28 { 1 => "ioctl", 2 => "key", 3 => "rescue", 4 => "watchdog", _ => "-" };
            let _ = write!(w, " {}:{}>{}:{}:{}", a >> 24, ((a >> 20) & 0xf) + 1, ((a >> 16) & 0xf) + 1,
                src, o & 0x0fff_ffff);
        }
        let _ = writeln!(w);
    }
    {
        let m = MODES.lock();
        for i in 0..VT_COUNT {
            let pair = session_pair(i);
            let _ = writeln!(w,
                "vt{} alloc={} kd={} gfx_owner={} kb={} led={} mode={} owner={} session={} slaves={} kbd_bytes={} repaints={}",
                i + 1, m[i].allocated as u8, if m[i].graphics { "graphics" } else { "text" },
                m[i].gfx_owner, m[i].kb_mode(), crate::keyboard::get_led(i),
                if m[i].mode == VT_PROCESS { "process" } else { "auto" },
                m[i].owner, pair.map_or(-1, |p| p.slot() as i64),
                pair.map_or(0, crate::pty::slave_refs), r(&KBD_ROUTED[i]), r(&REPAINTS[i]));
        }
    }
    let _ = writeln!(w, "kbd_nosession {} kbd_overflow {}", r(&KBD_NOSESSION), r(&KBD_OVERFLOW));
    let (d, p) = crate::keyboard::repeat_params();
    let _ = writeln!(w, "kbd_repeat delay={} period={} repeats={}", d, p,
        crate::keyboard::REPEATS.load(Ordering::Relaxed));
    let _ = writeln!(w, "kd text={} graphics={} reverted={}", r(&KD_SETS[0]), r(&KD_SETS[1]),
        r(&GFX_REVERTED));
    let _ = writeln!(w, "master holder={} vt={}",
        MASTER_HOLDER.load(Ordering::Relaxed), MASTER_HOLDER_VT.load(Ordering::Relaxed));
    let _ = write!(w, "master_by_vt");
    for (i, h) in MASTER_BY_VT.iter().enumerate() {
        let _ = write!(w, " vt{}={}", i + 1, h.load(Ordering::Relaxed));
    }
    let _ = writeln!(w);
    let _ = writeln!(w,
        "master set_ok={} set_ebusy={} set_eacces={} drop_ok={} drop_einval={} implicit={} refused_eacces={} cleared={}",
        r(&MASTER_SET_OK), r(&MASTER_SET_BUSY), r(&MASTER_SET_ACCES), r(&MASTER_DROP_OK),
        r(&MASTER_DROP_INVAL), r(&MASTER_IMPLICIT), r(&MASTER_GATE_REFUSED), r(&MASTER_CLEARED));
    let _ = writeln!(w, "flip presents={} last_fb={} last_open={}", r(&FLIP_PRESENTS),
        FLIP_LAST_FB.load(Ordering::Relaxed), FLIP_LAST_OPEN.load(Ordering::Relaxed));
    let _ = writeln!(w, "evdev revokes={} revoked_refusals={} grab_filtered={} vt_filtered={}",
        r(&EV_REVOKES), r(&EV_REVOKED_REFUSALS), r(&EV_GRAB_FILTERED), r(&EV_VT_FILTERED));
    let _ = writeln!(w, "mirror_drops {}", mirror_drops());
    // Cell-grid readback for tests: cursor and the first rows of every VT with
    // a session, as hex code points (`WIDE_CONT` shows as 80000000).
    {
        let s = SCREENS.lock();
        for i in 1..VT_COUNT {
            if session_pair(i).is_none() { continue; }
            let _ = writeln!(w, "vtcur {} {} {}", i + 1, s[i].cur_col, s[i].cur_row);
            for r in 0..4 {
                let _ = write!(w, "vtrow {} {}:", i + 1, r);
                for c in 0..24 { let _ = write!(w, " {:x}", s[i].cells[r * VT_COLS + c] as u32); }
                let _ = writeln!(w);
            }
        }
    }
    let hook = STATS_HOOK.load(Ordering::Relaxed);
    if hook != 0 {
        // SAFETY: only `register_stats_hook` stores here, always a valid fn.
        let f: fn(&mut dyn core::fmt::Write) = unsafe { core::mem::transmute(hook) };
        f(&mut w);
    }
    w.len
}

/// Extra `/proc/vtstat` lines from crates below this one (drivers).
static STATS_HOOK: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Register a writer appended to `/proc/vtstat`.
pub fn register_stats_hook(f: fn(&mut dyn core::fmt::Write)) {
    STATS_HOOK.store(f as usize, Ordering::Relaxed);
}
