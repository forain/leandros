//! Names of pool slots. A descriptor whose object lives in a pool names it by slot number and by the object's own number,
//! which is never given twice. After the object is gone the name finds nothing.

use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

const IDX_BITS: u32 = 18;
/// Most slots a pool may have.
pub(crate) const MAX_SLOTS: usize = 1 << IDX_BITS;

/// Low 18 bits: the slot. The rest counts all objects ever made in any of the pools; 46 bits last for years of nothing else.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SlotId(u64);
impl SlotId {
    /// The name of a new object in slot `idx`.
    pub(crate) fn new(idx: usize) -> SlotId {
        static MADE: AtomicU64 = AtomicU64::new(1);
        SlotId(MADE.fetch_add(1, Relaxed) << IDX_BITS | idx as u64)
    }
    pub fn to_bits(self) -> u64 { self.0 }
    pub fn from_bits(b: u64) -> SlotId { SlotId(b) }
    #[inline]
    pub fn index(self) -> usize { (self.0 & (MAX_SLOTS as u64 - 1)) as usize }
}
