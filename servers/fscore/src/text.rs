//! [`Text`]: text built by the kernel for a reader, in pieces of one page.
//!
//! A `Vec<u8>` that grows past 32 KiB needs several pages in a row; on fragmented memory that fails, and an infallible
//! `push` then stops the kernel. `Text` never asks for more than one page at a time for the bytes and never panics: a
//! failed allocation sets [`Text::oom`], everything after it is dropped, and the caller answers ENOMEM.
use alloc::alloc::{alloc, dealloc, Layout};
use alloc::vec::Vec;
use core::ptr::NonNull;

pub const PIECE: usize = 4096;
type Piece = [u8; PIECE];

/// Append-only text in page-sized pieces. The list of pieces takes 8 bytes per page (32 KiB for 16 MiB of text).
#[derive(Default)]
pub struct Text { pieces: Vec<NonNull<Piece>>, len: usize, oom: bool }

// SAFETY: the pieces are owned by the Text alone and only reached through it.
unsafe impl Send for Text {}
// SAFETY: a shared Text only gives out shared slices.
unsafe impl Sync for Text {}

impl Text {
    pub const fn new() -> Text { Text { pieces: Vec::new(), len: 0, oom: false } }
    pub fn len(&self) -> usize { self.len }
    pub fn is_empty(&self) -> bool { self.len == 0 }
    /// An allocation failed: the text is incomplete.
    pub fn oom(&self) -> bool { self.oom }
    /// Mark the text as incomplete (a generator could not get memory for something else it needed).
    pub fn set_oom(&mut self) { self.oom = true; }

    fn grow(&mut self) -> bool {
        if self.pieces.try_reserve(1).is_err() { return false; }
        // SAFETY: the layout has a non-zero size.
        let p = unsafe { alloc(Layout::new::<Piece>()) } as *mut Piece;
        match NonNull::new(p) { Some(p) => { self.pieces.push(p); true } None => false }
    }
    /// Get pieces for `n` more bytes now, so that [`Text::push_within`] needs no memory. False: only some of them.
    pub fn reserve(&mut self, n: usize) -> bool {
        while self.pieces.len() * PIECE < self.len + n { if !self.grow() { return false; } }
        true
    }
    /// Append as much of `b` as the pieces already there can take, without allocating. False: some of it was dropped.
    pub fn push_within(&mut self, mut b: &[u8]) -> bool {
        while !b.is_empty() {
            let (i, at) = (self.len / PIECE, self.len % PIECE);
            let Some(p) = self.pieces.get(i) else { return false };
            let n = (PIECE - at).min(b.len());
            // SAFETY: `at + n <= PIECE`, the piece is ours, and `b` cannot overlap it.
            unsafe { core::ptr::copy_nonoverlapping(b.as_ptr(), (p.as_ptr() as *mut u8).add(at), n); }
            self.len += n;
            b = &b[n..];
        }
        true
    }
    #[inline]
    pub fn extend_from_slice(&mut self, b: &[u8]) {
        let at = self.len % PIECE;
        // The common case: it fits into the piece begun last.
        if at != 0 && b.len() <= PIECE - at && !self.oom {
            // SAFETY: `at != 0` means piece `len / PIECE` exists; `at + b.len() <= PIECE`, the piece is ours and `b` cannot overlap it.
            unsafe {
                let p = self.pieces.get_unchecked(self.len / PIECE).as_ptr() as *mut u8;
                core::ptr::copy_nonoverlapping(b.as_ptr(), p.add(at), b.len());
            }
            self.len += b.len();
            return;
        }
        self.extend_slow(b);
    }
    #[inline(never)]
    fn extend_slow(&mut self, b: &[u8]) {
        if self.oom { return; }
        if !self.reserve(b.len()) { self.oom = true; return; }
        self.push_within(b);
    }
    pub fn push_str(&mut self, t: &str) { self.extend_from_slice(t.as_bytes()); }
    /// `v` in decimal.
    pub fn push_u32(&mut self, mut v: u32) {
        let (mut d, mut n) = ([0u8; 10], 10);
        loop { n -= 1; d[n] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
        self.extend_from_slice(&d[n..]);
    }
    pub fn push(&mut self, b: u8) { self.extend_from_slice(&[b]); }
    /// Drop everything after the first `n` bytes.
    pub fn truncate(&mut self, n: usize) { self.len = self.len.min(n); }
    /// The bytes from `off` to the end of its piece (empty at and past the end).
    pub fn at(&self, off: usize) -> &[u8] {
        if off >= self.len { return &[]; }
        let (i, at) = (off / PIECE, off % PIECE);
        let end = (self.len - i * PIECE).min(PIECE);
        // SAFETY: the bytes below `len` were written by `push_within`.
        unsafe { core::slice::from_raw_parts((self.pieces[i].as_ptr() as *const u8).add(at), end - at) }
    }
    /// The pieces in order.
    pub fn pieces(&self) -> impl Iterator<Item = &[u8]> { (0..self.len.div_ceil(PIECE)).map(move |i| self.at(i * PIECE)) }
}

impl Drop for Text {
    fn drop(&mut self) {
        // SAFETY: every piece came from `alloc` with this layout.
        for p in self.pieces.drain(..) { unsafe { dealloc(p.as_ptr() as *mut u8, Layout::new::<Piece>()); } }
    }
}

impl core::fmt::Write for Text {
    /// Never an error: a failed allocation is reported by [`Text::oom`].
    fn write_str(&mut self, t: &str) -> core::fmt::Result { self.push_str(t); Ok(()) }
}
