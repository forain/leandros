//! The name of an object in one of the VFS' pools (eventfds, timerfds, message queues). It is here because drivers hold the
//! names of the eventfds they signal, and they do not know the VFS. The pools: servers/vfs/src/slotid.rs.

use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

const IDX_BITS: u32 = 18;
/// Most slots a pool may have.
pub const MAX_SLOTS: usize = 1 << IDX_BITS;

/// Low 18 bits: the slot. The rest counts all objects ever made in any of the pools; 46 bits last for years of nothing else.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SlotId(u64);
impl SlotId {
    /// The name of a new object in slot `idx`.
    pub fn new(idx: usize) -> SlotId {
        static MADE: AtomicU64 = AtomicU64::new(1);
        SlotId(MADE.fetch_add(1, Relaxed) << IDX_BITS | idx as u64)
    }
    /// All 64 bits count: a part of them names nothing. Only for where the type cannot go (messages, the KVM module, `TaskKept`).
    pub fn to_bits(self) -> u64 { self.0 }
    /// What `to_bits` gave.
    pub fn from_bits(b: u64) -> SlotId { SlotId(b) }
    #[inline]
    pub fn index(self) -> usize { (self.0 & (MAX_SLOTS as u64 - 1)) as usize }
}
