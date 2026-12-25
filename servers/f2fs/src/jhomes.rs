//! Which main-area blocks a checkpoint journal holds an image of (`f2fs.jguard=0` without `f2fs.diozc=1`: empty and unused).
//!
//! After a crash the mount writes the images of the durable pack's journal over their homes (`durable::replay_journal`). A block that
//! got new contents in place since that checkpoint would go back to the image. So what is in one of these lists may be written in
//! place only if nobody is promised that it stays before the next checkpoint has committed: a direct write without a copy does not
//! take it, and an fsync that has to write it, or that follows its eviction, is a checkpoint instead of a record.

use alloc::vec::Vec;

#[derive(Default)]
struct List {
    /// Sorted.
    v: Vec<u32>,
    /// Not known: every block counts as listed.
    all: bool,
    /// One of them was written in place since.
    stale: bool,
}
impl List {
    fn fill(&mut self, homes: impl Iterator<Item = u32> + Clone, main: u32) {
        *self = List::default();
        let keep = homes.filter(|&h| h >= main);
        if self.v.try_reserve_exact(keep.clone().count()).is_err() { self.all = true; return; }
        self.v.extend(keep);
        self.v.sort_unstable();
    }
    fn has(&self, blk: u32) -> bool { self.all || self.v.binary_search(&blk).is_ok() }
}

pub(crate) struct JHomes {
    on: bool,
    /// The journal of the durable checkpoint, and of the one in flight.
    cur: List,
    next: List,
}
impl JHomes {
    pub(crate) fn new(on: bool) -> Self { JHomes { on, cur: List::default(), next: List::default() } }
    pub(crate) fn on(&self) -> bool { self.on }
    /// The mount found this journal in the durable pack (also what was home already: a crash replays it again).
    pub(crate) fn mounted(&mut self, homes: &[u32], main: u32) { if self.on { self.cur.fill(homes.iter().copied(), main); } }
    /// A checkpoint in flight journals these.
    pub(crate) fn prepared(&mut self, homes: &[u32], main: u32) { if self.on { self.next.fill(homes.iter().copied(), main); } }
    /// The same without memory for a list.
    pub(crate) fn prepared_unknown(&mut self) { if self.on { self.next = List { all: true, ..List::default() }; } }
    /// The checkpoint in flight is the durable one now.
    pub(crate) fn committed(&mut self) { self.cur = core::mem::take(&mut self.next); }
    /// It failed; `unknown`: it may be on the medium all the same.
    pub(crate) fn failed(&mut self, unknown: bool) {
        let next = core::mem::take(&mut self.next);
        if self.on && unknown { self.cur.all = true; self.cur.stale |= next.stale; }
    }
    pub(crate) fn has(&self, blk: u64) -> bool { self.on && (self.cur.has(blk as u32) || self.next.has(blk as u32)) }
    /// `blk` got new contents in place.
    pub(crate) fn written(&mut self, blk: u64) {
        if !self.on { return; }
        for l in [&mut self.cur, &mut self.next] { if l.has(blk as u32) { l.stale = true; } }
    }
    /// A crash now would undo a write in place: only a checkpoint makes that one last.
    pub(crate) fn stale(&self) -> bool { self.cur.stale || self.next.stale }
}

#[cfg(test)]
mod test {
    use super::JHomes;
    #[test]
    fn lists_follow_the_checkpoints() {
        let mut j = JHomes::new(true);
        j.mounted(&[900, 5, 700], 100);
        assert!(j.has(700) && j.has(900) && !j.has(5) && !j.has(701) && !j.stale());
        j.prepared(&[800], 100);
        assert!(j.has(700) && j.has(800));
        j.written(700);
        assert!(j.stale());
        // the commit retires the first journal, and what was written over it
        j.committed();
        assert!(!j.stale() && !j.has(700) && j.has(800));
        j.prepared(&[700], 100);
        j.written(700);
        j.committed();
        assert!(j.stale() && j.has(700) && !j.has(800));
        // a failed one leaves the durable list as it is; an unknown one leaves nothing certain
        j.prepared(&[600], 100);
        j.failed(false);
        assert!(j.stale() && j.has(700) && !j.has(600));
        j.prepared(&[600], 100);
        j.failed(true);
        assert!(j.has(1));
        j.prepared_unknown();
        j.committed();
        assert!(j.has(1) && !j.stale());
        j.prepared(&[], 100);
        j.committed();
        assert!(!j.has(1));
        let mut off = JHomes::new(false);
        off.mounted(&[700], 100);
        off.prepared_unknown();
        off.written(700);
        assert!(!off.has(700) && !off.stale());
    }
}
