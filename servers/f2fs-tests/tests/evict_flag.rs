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

/// All of a file's blocks were evicted: its fsync finds nothing dirty, but the blocks are only in the disk's cache.
#[test]
fn an_fsync_with_nothing_dirty_waits_for_evicted_blocks() {
    let mut v = Volume::new();
    // `p1_clean` and the checkpoint it asks for, which fails the first time
    let checkpoint = |v: &mut Volume, ok: bool| {
        let evicted = v.flag.take();
        if ok { v.flush(); } else if evicted { v.flag.note(); }
        ok
    };
    let clean_fsync = |v: &mut Volume, disk_ok: bool| !v.flag.due() || checkpoint(v, disk_ok);
    assert!(clean_fsync(&mut v, true));
    assert_eq!(v.flushes, 0, "nothing was evicted: no flush");
    v.evict(7);
    assert!(!clean_fsync(&mut v, false));
    assert!(v.flag.due(), "a failed checkpoint leaves the flush due");
    assert!(clean_fsync(&mut v, true));
    assert_eq!((&v.medium[..], v.flushes), (&[7][..], 1));
    assert!(clean_fsync(&mut v, true));
    assert_eq!(v.flushes, 1, "one flush is enough");
}
