# Framebuffer console

The kernel's framebuffer console is the machine's primary console: a VT emulator drawn into the surface that the display scans out. The serial port mirrors it approximately. The console gives the scanout to a DRM client that presents and takes it back when that client lets go.

## How it works

### Text planes and glyphs

Six virtual terminals each keep a text plane, and the console draws the plane of the terminal on screen. Switching, PTYs and the line discipline are described in [TTY and VT](../servers/tty-and-vt.md).

ASCII glyphs come from an embedded 8×16 bitmap font derived from Fira Code (`get_fira_code_char`). Other characters come from [`drivers/src/glyphs.rs`](../../drivers/src/glyphs.rs): box-drawing lines and block elements are generated from their structure, and tables made from GNU Unifont and Noto Emoji hold the other single-width characters (8×16) and the double-width ones (16×16). At 1920×1080 the grid is 240×67 cells. `vector_font.rs` also holds a TrueType outline parser and rasteriser, but `init_vector_font` disables it and the image carries no TrueType font.

### The emulator

| Feature | Behaviour |
|---|---|
| Cursor reports | `ESC[6n` and the device status and attribute queries are answered from the framebuffer's own cursor, in the kernel's console-write path. The query never reaches the UART, where a host terminal of another size would answer. |
| Window size | `TIOCGWINSZ` reports the real cell grid (`kernel_console_winsize`). |
| Editing | ICH, DCH, ECH, REP, IL, DL, and DECAWM (`CSI ? 7 h/l`). |
| Autowrap | Deferred, as in xterm and Linux: writing the last column sets a pending-wrap flag, and the wrap happens when the next printable character arrives. |
| Tab stops | A bitmap, every 8 columns by default; `ESC H` sets one, `CSI g` clears, `HT`, `CHT` and `CBT` move. |
| Wide characters | CJK, fullwidth forms and emoji take two cells. One that does not fit before the right margin wraps whole. Overwriting one half blanks the other. |
| Zero-width marks | A combining mark is drawn over the previous cell. A mark without a bitmap, and any other zero-width character, is dropped. |
| Escape sequences | The CSI final bytes are limited to those the console implements. A reader gets a multi-byte sequence in one `read`. |
| Synthetic input | A reply such as a cursor report counts for `poll` and `epoll`, not only for `read`. |

The width table and the tab-stop logic are in [`drivers/src/wcwidth.rs`](../../drivers/src/wcwidth.rs), which is compiled into the console and, through `#[path]`, into the tty server's text mirror of each terminal. The two must agree to the cell, or a switch would repaint a plane differently from how it was drawn.

The framebuffer wins where it and the serial port differ in geometry: one byte stream cannot be right for two sizes.

### Log lines

- Console and kernel log lines carry an uptime stamp. `printk.time=0` on the kernel command line turns it off.
- Kernel log lines go to the plane of VT 1 only.
- Writes are atomic. Kernel log lines are printed whole through a per-CPU outbox. `sched::conline` collects the lines that servers write in pieces, per task, and such a line waits up to about two seconds while a program is in the middle of a line that it prints with several writes.

### Drawing

The framebuffer mapping is uncached so that the scanout sees it, and reads from such a mapping are very slow. Therefore:

- All drawing goes to a cached shadow, and `fb_flush` copies only the dirty rectangle to the framebuffer. The framebuffer is read once, when the shadow is seeded. If the shadow cannot be allocated, the console draws directly.
- A scroll moves eight rows at once (`SCROLL_ROWS`), because a scroll costs one copy of the whole surface however far it moves. Up to eight blank rows can stand below the cursor.
- Both architectures map the console write-combining (Normal non-cacheable on aarch64). On x86_64 every processor adopts the boot processor's PAT, so the mapping has one memory type on all of them (see [x86_64](../kernel/arch-x86_64.md)).

On virtio-gpu the surface is the RAM behind resource 1, and each flush is sent to the host as a dirty rectangle.

### Sharing the scanout with DRM clients

| Event | Effect |
|---|---|
| A DRM client presents (any present path, atomic included) | The open of `card0` that presented claims the scanout (`drm_scanout_claim`). The console stops drawing. |
| That open releases or closes | The console repaints the text plane of the terminal on screen. Another open of the node that closes changes nothing. |
| VT switch | The claim is revoked (`fb_vt_scanout_revoke`), so a text terminal gets the display. The DRM master rules keep the client in the background from claiming it again (see [DRM master](drm-kms.md#drm-master-one-per-vt)). |
| A `VT_PROCESS` release is outstanding | The DRM layer sees no master (`release_pending()` in the tty server), so the outgoing client cannot present onto a display the user has left. |
| Kernel panic | The console takes the scanout with two atomic stores and no lock, and brings VT 1 forward. |

### `/dev/fb0`

Writes to `/dev/fb0` are copied into the shadow and shown while the console surface is on screen, that is on a text terminal with no DRM owner. Under a compositor they do nothing, as on Linux.

## Limits

- Only bitmap fonts ship. A double-width character without a glyph (CJK Extension B to F, Tangut) shows a placeholder box, and emoji are 1-bit.
- A scroll copies and transfers the whole surface.

## Code and tests

| Part | Place |
|---|---|
| Surface, emulator, shadow, scanout arbitration | [`drivers/src/framebuffer.rs`](../../drivers/src/framebuffer.rs) |
| Glyphs | [`drivers/src/vector_font.rs`](../../drivers/src/vector_font.rs), [`drivers/src/glyphs.rs`](../../drivers/src/glyphs.rs) |
| Virtual terminals | [`servers/tty/src/vt.rs`](../../servers/tty/src/vt.rs) |
| Test of planes, switching, reports and the cell grid | [`userland/vttest`](../../userland/vttest). It reads `/proc/vtgrid`, which prints the cell grid of a terminal (code points as hex, `80000000` for the second cell of a wide character). |
| Test of the handoff that an atomic commit causes | [`userland/drmsmoke`](../../userland/drmsmoke/src/main.rs); `--hold` leaves a frame on the scanout. |

## See also

- [DRM/KMS](drm-kms.md), [Input](../input.md), [Debugging](../development/debugging.md).
