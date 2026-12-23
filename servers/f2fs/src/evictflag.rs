//! "A block was written in place outside a checkpoint and may still be only in the disk's write cache": the next
//! roll-forward record of the same volume needs a flush in front of it. One per volume, in its block cache: a flush
//! reaches one disk, so an fsync on another volume must not take the note away. A checkpoint takes it too, and gives
//! it back when it fails.
//!
//! Pure state, included verbatim by the host tests in `servers/f2fs-tests`.

pub(crate) struct EvictFlag(bool);

impl EvictFlag {
    pub(crate) const fn new() -> Self { Self(false) }

    /// A block of this volume was just written in place.
    pub(crate) fn note(&mut self) { self.0 = true; }

    /// Is a flush due? An fsync that finds nothing to write must not answer before one: it takes a checkpoint.
    pub(crate) fn due(&self) -> bool { self.0 }

    /// For the fsync that writes this volume's next record: must it flush first? Whoever gets `true` does it, or
    /// writes no record.
    pub(crate) fn take(&mut self) -> bool { core::mem::take(&mut self.0) }
}
