//! Two volumes on two disks with a write cache: a block written in place on one must be on the medium before the next
//! record of that volume is written, whatever the other volume does in between.
#[path = "../../f2fs/src/evictflag.rs"]
mod evictflag;
use evictflag::EvictFlag;

struct Volume { flag: EvictFlag, cached: Vec<u32>, medium: Vec<u32>, flushes: u32 }

impl Volume {
    fn new() -> Self { Volume { flag: EvictFlag::new(), cached: Vec::new(), medium: Vec::new(), flushes: 0 } }
    fn flush(&mut self) { self.medium.append(&mut self.cached); self.flushes += 1; }
    fn evict(&mut self, blk: u32) { self.cached.push(blk); self.flag.note(); }
    /// Like `fsync_rf`: a flush in front if one is due, the record, a flush. Returns what was not yet on the
    /// medium when the record went out.
    fn fsync(&mut self, record: u32) -> Vec<u32> {
        if self.flag.take() { self.flush(); }
        let behind = self.cached.clone();
        self.cached.push(record);
        self.flush();
        behind
    }
}

#[test]
fn an_fsync_on_one_volume_keeps_the_flush_the_other_needs() {
    let (mut a, mut b) = (Volume::new(), Volume::new());
    a.evict(7);
    assert_eq!(b.fsync(100), []);
    assert_eq!(b.flushes, 1, "nothing was written in place on b: one flush, as always");
    assert_eq!(a.cached, [7], "b's flush does not reach a's disk");
    assert_eq!(a.fsync(200), [], "a's record outran the block written in place");
    assert_eq!(a.medium, [7, 200]);
}

#[test]
fn each_volume_flushes_once_for_its_own_blocks() {
    let (mut a, mut b) = (Volume::new(), Volume::new());
    a.evict(1);
    b.evict(2);
    a.evict(3);
    assert_eq!((a.fsync(10), b.fsync(20)), (vec![], vec![]));
    assert_eq!((a.flushes, b.flushes), (2, 2));
    assert_eq!((a.fsync(11), b.fsync(21)), (vec![], vec![]));
    assert_eq!((a.flushes, b.flushes), (3, 3), "a note is good for one flush");
}
