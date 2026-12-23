//! Names of pool slots. A descriptor whose object lives in a pool names it by slot number and by the object's own number,
//! which is never given twice. After the object is gone the name finds nothing.

use alloc::vec::Vec;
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

/// A pool of objects that descriptors share by name. An object lives as long as it has references (one per descriptor, dup
/// and fork included, and what the kernel holds); its slot is used again, its name never.
pub(crate) struct Slots<T> {
    v: Vec<Slot<T>>,
    /// No slot below this is free.
    low: usize,
}
struct Slot<T> { id: SlotId, refs: u32, t: T }

impl<T: Copy> Slots<T> {
    pub const fn new() -> Self { Slots { v: Vec::new(), low: 0 } }
    /// A new object with one reference. None: `max` are in use, or no memory.
    pub fn add(&mut self, max: usize, t: T) -> Option<SlotId> {
        let i = self.v[self.low..].iter().position(|s| s.refs == 0).map_or(self.v.len(), |i| self.low + i);
        if i >= max.min(MAX_SLOTS) { return None; }
        let s = Slot { id: SlotId::new(i), refs: 1, t };
        let id = s.id;
        if i < self.v.len() { self.v[i] = s; } else {
            if self.v.try_reserve(1).is_err() { return None; }
            self.v.push(s);
        }
        self.low = i + 1;
        Some(id)
    }
    fn slot(&mut self, id: SlotId) -> Option<&mut Slot<T>> { self.v.get_mut(id.index()).filter(|s| s.id == id && s.refs != 0) }
    #[inline]
    pub fn get(&mut self, id: SlotId) -> Option<&mut T> { self.slot(id).map(|s| &mut s.t) }
    /// One more reference; nothing if the object is gone.
    pub fn hold(&mut self, id: SlotId) { if let Some(s) = self.slot(id) { s.refs += 1; } }
    /// Drop a reference. True: it was the last one.
    pub fn put(&mut self, id: SlotId) -> bool {
        let Some(s) = self.slot(id) else { return false };
        s.refs -= 1;
        if s.refs != 0 { return false; }
        self.low = self.low.min(id.index());
        true
    }
    pub fn live(&mut self) -> impl Iterator<Item = (SlotId, &mut T)> { self.v.iter_mut().filter(|s| s.refs != 0).map(|s| (s.id, &mut s.t)) }
}
