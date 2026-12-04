//! Async page-flip geometry (lane i915wm, host-tested in drivers/i915-tests).
//!
//! The hardware latches PLANE_SURF alone on an async flip, so the buffer must
//! have the on-screen one's pitch and size (Linux's intel_async_flip_check).
//! The on-screen geometry is recorded from the framebuffer the last flip
//! armed (or from the GOP stride after a console restore), not looked up
//! through a framebuffer id that RMFB may have retired.

/// Pitch (bytes) and size (pixels) of a scanned-out buffer. A zero width and
/// height means the size is not known (the GOP surface): only the pitch is
/// compared.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Geom { pub pitch: u32, pub width: u32, pub height: u32 }

impl Geom {
    /// pitch (16 bits of 64-byte units would do; keep the bytes) | w | h.
    pub fn pack(self) -> u64 {
        (self.pitch as u64) << 32 | (self.width as u64 & 0xFFFF) << 16 | (self.height as u64 & 0xFFFF)
    }
    /// 0 = nothing on screen.
    pub fn unpack(v: u64) -> Option<Geom> {
        if v == 0 { return None; }
        Some(Geom { pitch: (v >> 32) as u32, width: (v >> 16) as u32 & 0xFFFF, height: v as u32 & 0xFFFF })
    }
}

/// May `new` be flipped asynchronously over `cur`?
pub fn async_check(cur: Option<Geom>, new: Geom) -> bool {
    let Some(c) = cur else { return false };
    if c.pitch != new.pitch { return false; }
    if c.width == 0 && c.height == 0 { return true; }
    c.width == new.width && c.height == new.height
}
