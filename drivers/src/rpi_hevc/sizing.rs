//! Buffer sizing for the HEVC core, dependency-free so the host tests can `#[path]` it
//! (lib/hevcparse/tests/hevc_sizing.rs).
//!
//! Everything here mirrors Linux rpi-6.12.y `drivers/media/platform/raspberrypi/hevc_dec`:
//! - `hevc_d_round_up_size` (hevc_d_video.c): 3 or 4 times a power of two, never below 768.
//! - `hevc_d_h265_start` (hevc_d_h265.c): `w`/`h` are the CAPTURE format size (width aligned to 128
//!   and height to 8 by `hevc_d_prepare_dst_format`), 0 means 1920x1088, both capped at 4096;
//!   `coeff = round_up(w*h)`, `pu = round_up(w*h/4)`.
//! - `phase1_claimed`: `stride = ALIGN_DOWN(size / pic_height_in_ctbs_y, 64)` for PU and coeff.
//!   The decoder writes row `r` of the stream at `base + r*stride` and stops with
//!   STATUS_PU_EXHAUSTED / STATUS_COEFF_EXHAUSTED when a row is full: the stride IS the hardware
//!   limit (there is no separate end register). Linux then grows the buffer to `next_size` and
//!   re-runs phase 1.
//! - `setup_colmv`: `stride = ALIGN(w, 64)`, `picsize = stride * (ALIGN(h, 64) >> 4)`.
//! - SAND (NV12_COL128): columns of 128 bytes; Linux column height `>= ALIGN(h, 8) * 3 / 2`, luma
//!   stride `height_col * 128`, chroma at `ALIGN(h, 8) * 128`. We use the larger CTB-aligned layout.

/// Guard region after every hardware-written buffer: at least this much (64 KiB) ...
pub const GUARD_MIN: usize = 64 * 1024;
/// ... and never more than this is filled/checked per buffer.
pub const GUARD_MAX: usize = 256 * 1024;
/// STATUS register bits after a failed phase 1 (Linux `STATUS_COEFF_EXHAUSTED`, `STATUS_PU_EXHAUSTED`).
pub const STATUS_COEFF_EXHAUSTED: u32 = 8;
pub const STATUS_PU_EXHAUSTED: u32 = 16;
/// Upper bound for a grown scratch buffer (stops a hostile stream from eating memory).
pub const SCRATCH_MAX: usize = 96 << 20;

/// FNV-1a over 8-byte words (and the bytes left over): did a buffer change?
pub fn checksum(b: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut w = b.chunks_exact(8);
    for c in &mut w { h = (h ^ u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]])).wrapping_mul(0x0000_0100_0000_01b3); }
    for c in w.remainder() { h = (h ^ *c as u64).wrapping_mul(0x0000_0100_0000_01b3); }
    h
}

/// Timeouts in a row after which the decoder stays off, even if the jobs ended late.
pub const RESETS_MAX: u32 = 3;

/// `hevc.test` goes on to the next clip after `bad` bad frames: only after a timeout whose job ended late: the next
/// clips show that the decoder still works.
pub fn test_goes_on(bad: usize, ended_late: bool) -> bool { bad == 0 || ended_late }

/// Did a job end after its timeout? `busy`: the status bit of its phase (the block's active line), `at` / `now`: the interrupt
/// register at the timeout and later. `done`: the completion bit of the phase, which `now` holds as well when the interrupt
/// handler took it. Only a status bit that was seen set and is clear now counts, and only with the completion: a bit that never
/// moves tells nothing, one that drops alone may be a pause, and the job may go on writing to its buffers.
pub fn job_ended(busy: u32, done: u32, at: u32, now: u32) -> bool {
    busy != 0 && at & busy != 0 && now & busy == 0 && done != 0 && now & done == done
}

pub const fn align_up(x: usize, a: usize) -> usize { (x + a - 1) / a * a }

/// Linux `hevc_d_round_up_size`.
pub fn round_up_size(x: usize) -> usize {
    let n = if x < 256 { 8 } else { (usize::BITS - 1 - x.leading_zeros()) as usize };
    if x >= (3usize << n) { 4usize << n } else { 3usize << n }
}

/// Linux `next_size`: the next step up after an exhausted stream.
pub fn next_size(x: usize) -> usize { round_up_size(x + 1) }

/// `(pu_bytes, coeff_bytes)` for a picture of `w` x `h` luma samples (SPS size; the Linux
/// CAPTURE-format alignment is applied here).
pub fn pu_coeff_sizes(w: u32, h: u32) -> (usize, usize) {
    let w = if w == 0 { 1920 } else { align_up(w as usize, 128).min(4096) };
    let h = if h == 0 { 1088 } else { align_up(h as usize, 8).min(4096) };
    (round_up_size(w * h / 4), round_up_size(w * h))
}

/// Number of CTB rows of a `h`-high picture.
pub fn ctb_rows(h: u32, log2_ctb: u32) -> u32 { (h + (1 << log2_ctb) - 1) >> log2_ctb }

/// Per-CTB-row stride (bytes) of a PU or coeff stream in a buffer of `size` bytes.
pub fn row_stride(size: usize, rows: u32) -> u32 { ((size / rows.max(1) as usize) & !63) as u32 }

/// Height (rows of 128 bytes) of one SAND column: CTB-aligned luma plus half of that in chroma.
pub fn sand_col_rows(h: u32) -> usize { align_up(h as usize, 64) * 3 / 2 }
/// Byte stride between SAND columns.
pub fn sand_col_stride(h: u32) -> usize { sand_col_rows(h) * 128 }
/// Byte offset of the chroma plane inside a column.
pub fn sand_chroma_off(h: u32) -> usize { align_up(h as usize, 64) * 128 }
/// Total bytes of one SAND frame.
pub fn sand_frame_bytes(w: u32, h: u32) -> usize { align_up(w as usize, 128) / 128 * sand_col_stride(h) }
/// Linux's smallest frame (`ALIGN(h, 8) * 3 / 2` column rows, `ALIGN(w, 128)` wide).
pub fn linux_frame_bytes(w: u32, h: u32) -> usize { align_up(h as usize, 8) * 3 / 2 * align_up(w as usize, 128) }

pub fn colmv_stride(w: u32) -> usize { align_up(w as usize, 64) }
pub fn colmv_picsize(w: u32, h: u32) -> usize { colmv_stride(w) * (align_up(h as usize, 64) >> 4) }

/// Bytes of the block behind a buffer of `len` bytes: whole pages and the smallest guard, rounded up to a power of two.
pub fn block_bytes(len: usize) -> usize { (align_up(len.max(1), 4096) + GUARD_MIN).next_power_of_two() }

/// What the frames of all stateful sessions together may take on a machine with `ram` bytes: a quarter, at most 1 GiB
/// (about 60 frames of 3840x2160).
pub fn frame_limit(ram: usize) -> usize { (ram / 4).min(1 << 30) }

/// Guard length for a block of `block` bytes holding `len` usable bytes.
pub fn guard_len(block: usize, len: usize) -> usize { block.saturating_sub(len).min(GUARD_MAX) }

/// Guard bytes behind a frame of `frame` bytes that the hardware writes straight into a buffer of `cap` bytes
/// at `phys`; `None`: it must not (out of the decoder's reach below `limit`, not page aligned, or no room for a
/// guard, so an overrun would leave the buffer).
pub fn direct_guard(phys: usize, cap: usize, frame: usize, limit: usize) -> Option<usize> {
    if phys == 0 || phys & 4095 != 0 || frame == 0 || phys.checked_add(cap)? > limit { return None; }
    let slack = cap.checked_sub(frame)?;
    if slack < GUARD_MIN { None } else { Some(slack.min(GUARD_MAX)) }
}

/// Guard byte `i` (a rolling pattern so neither a zero fill nor a constant fill passes).
pub const fn guard_byte(i: usize) -> u8 { (i as u8).wrapping_mul(31) ^ 0xA5 }

pub fn fill_guard(g: &mut [u8]) { for (i, b) in g.iter_mut().enumerate() { *b = guard_byte(i); } }
pub fn guard_intact(g: &[u8]) -> bool { g.iter().enumerate().all(|(i, &b)| b == guard_byte(i)) }

/// Is the CAPTURE-format column height of `bytesperline` rows enough for `h`? (Linux min.)
pub fn sand_min_rows(h: u32) -> usize { align_up(h as usize, 8) * 3 / 2 }
