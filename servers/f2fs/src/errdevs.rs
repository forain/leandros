//! The disks a volume had a failed read or write-back on: f2fs writes nothing to them any more, because what it has
//! in memory may be derived from the zeros it got instead of the block.
//!
//! One bit per device id. Ids grow with every disk that is plugged in, so there is no highest one: ids `BITS` apart
//! share a bit. The other one then stops writing, too; no id is ever ignored. A fresh mount clears the mark: nothing
//! that was in memory then is left.

use core::sync::atomic::{AtomicU64, Ordering};

const WORDS: usize = 64;
pub(crate) const BITS: usize = WORDS * 64;

pub(crate) struct ErrDevs([AtomicU64; WORDS]);

impl ErrDevs {
    pub(crate) const fn new() -> Self { Self([const { AtomicU64::new(0) }; WORDS]) }

    fn at(&self, dev: usize) -> (&AtomicU64, u64) { (&self.0[dev % BITS / 64], 1 << (dev % 64)) }

    /// Mark `dev`; true when it was not marked before.
    pub(crate) fn mark(&self, dev: usize) -> bool {
        let (w, bit) = self.at(dev);
        w.fetch_or(bit, Ordering::AcqRel) & bit == 0
    }

    /// A volume on `dev` starts from what is on the disk again: forget the error. `others`: the devices with a volume
    /// still mounted. One that shares the bit keeps the mark, which may be its own.
    pub(crate) fn clear(&self, dev: usize, others: impl Iterator<Item = usize>) {
        for o in others { if o % BITS == dev % BITS { return; } }
        let (w, bit) = self.at(dev);
        w.fetch_and(!bit, Ordering::AcqRel);
    }

    #[inline]
    pub(crate) fn has(&self, dev: usize) -> bool {
        let (w, bit) = self.at(dev);
        w.load(Ordering::Acquire) & bit != 0
    }
}
