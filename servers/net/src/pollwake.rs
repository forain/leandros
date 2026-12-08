//! Per-stack datagram-edge state of `poll_stack` (lane loshardA).
//!
//! A smoltcp waker carries one data word. It names the stack and the socket's
//! position in that stack's set, so several stacks can be polled at the same
//! time (the daemon's NIC poll and a loopback inline poll, later loopback
//! shards) without their fired bits landing in one shared bitmap.

extern crate alloc;
use alloc::vec::Vec;

const _: () = assert!(usize::BITS == 64);

/// Waker data for socket position `pos` of stack `sid`: never null.
pub fn enc(sid: u8, pos: usize) -> usize {
    ((((sid as u64) << 32) | (pos as u64 & 0xffff_ffff)) + 1) as usize
}

/// The (stack, position) a waker word names.
pub fn dec(p: usize) -> (u8, usize) {
    let v = (p as u64).wrapping_sub(1);
    ((v >> 32) as u8, (v & 0xffff_ffff) as usize)
}

/// Bit `i`: the `i`-th socket of one stack was handed a datagram or sent one.
#[derive(Default)]
pub struct Fired { bits: Vec<u64> }

impl Fired {
    pub const fn new() -> Self { Fired { bits: Vec::new() } }
    /// Clear and size for a set of `n` sockets.
    pub fn reset(&mut self, n: usize) { self.bits.clear(); self.bits.resize((n + 63) / 64, 0); }
    pub fn set(&mut self, i: usize) { if let Some(w) = self.bits.get_mut(i / 64) { *w |= 1u64 << (i % 64); } }
    pub fn get(&self, i: usize) -> bool { self.bits.get(i / 64).map_or(false, |w| w & (1u64 << (i % 64)) != 0) }
}
