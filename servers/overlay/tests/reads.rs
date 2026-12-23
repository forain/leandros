//! A layer that reads by handle (FUSE) is read by the handle that is open, and that one stays open while somebody reads.
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Barrier, Mutex};
use fscore::stack::Layer;
use fscore::testfs::RamFs;
use fscore::*;
use overlay_server::OvlFs;

fn cx() -> Cx { Cx::root() }

/// A RamFs that counts its handles. `bare`: reads without one. While `slow` is set a read meets the test twice at `at`.
struct Handles { ram: Arc<RamFs>, next: AtomicU64, open: Mutex<BTreeSet<u64>>, bare: AtomicU64, slow: AtomicBool, at: Barrier }
impl SuperOps for Handles {
    fn info(&self) -> FsInfo { self.ram.info() }
    fn root(&self) -> Ino { self.ram.root() }
    fn statfs(&self) -> R<StatFs> { self.ram.statfs() }
    fn sync_fs(&self, w: bool) -> R<()> { self.ram.sync_fs(w) }
    fn iget(&self, i: Ino, g: Gen) -> R<Attr> { self.ram.iget(i, g) }
}
impl InodeOps for Handles {
    fn lookup(&self, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { self.ram.lookup(d, n, cx) }
    fn getattr(&self, i: Ino) -> R<Attr> { self.ram.getattr(i) }
    fn setattr(&self, i: Ino, s: &SetAttr, cx: &Cx) -> R<Attr> { self.ram.setattr(i, s, cx) }
    fn readdir(&self, d: Ino, c: u64, p: bool, s: &mut dyn DirSink) -> R<()> { self.ram.readdir(d, c, p, s) }
    fn readlink(&self, i: Ino, o: &mut Vec<u8>) -> R<()> { self.ram.readlink(i, o) }
    fn create(&self, d: Ino, n: &[u8], k: NewNode<'_>, m: u32, cx: &Cx) -> R<Entry> { self.ram.create(d, n, k, m, cx) }
    fn link(&self, i: Ino, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { self.ram.link(i, d, n, cx) }
    fn unlink(&self, d: Ino, n: &[u8], r: bool, cx: &Cx) -> R<()> { self.ram.unlink(d, n, r, cx) }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> { self.ram.rename(od, on, nd, nn, f, cx) }
}
impl FileOps for Handles {
    fn open(&self, _: Ino, _: u32, _: &Cx) -> R<(Fh, OpenFlags)> {
        let h = self.next.fetch_add(1, SeqCst) + 1;
        self.open.lock().unwrap().insert(h);
        Ok((Fh(h), OpenFlags(0)))
    }
    fn release(&self, _: Ino, fh: Fh) { assert!(self.open.lock().unwrap().remove(&fh.0), "released twice"); }
    fn read_file(&self, i: Ino, fh: Fh, off: u64, dst: *mut u8, len: usize, _: &Cx) -> R<usize> {
        if self.slow.load(SeqCst) { self.at.wait(); self.at.wait(); }
        assert!(self.open.lock().unwrap().contains(&fh.0), "read by a handle that is gone");
        self.ram.read_user(i, off, dst, len)
    }
    fn read_user(&self, i: Ino, off: u64, dst: *mut u8, len: usize) -> R<usize> { self.bare.fetch_add(1, SeqCst); self.ram.read_user(i, off, dst, len) }
    fn fsync(&self, i: Ino, f: Fh, d: bool) -> R<()> { self.ram.fsync(i, f, d) }
}
impl AddressSpaceOps for Handles {}

fn setup() -> (Arc<Handles>, Arc<OvlFs>, Ino) {
    let ram = RamFs::new();
    ram.create(ram.root(), b"f", NewNode::Reg, 0o644, &cx()).unwrap();
    let low = Arc::new(Handles { ram, next: AtomicU64::new(0), open: Mutex::default(), bare: AtomicU64::new(0), slow: AtomicBool::new(false), at: Barrier::new(2) });
    let empty = RamFs::new();
    let layers = vec![Layer { by_path: true, ..Layer::new(low.clone(), low.root()) }, Layer::new(empty.clone(), empty.root())];
    let o = OvlFs::new_for(layers, false, false, cx(), None, false).unwrap();
    let i = o.lookup(o.root(), b"f", &cx()).unwrap().ino;
    (low, o, i)
}

#[test]
fn an_open_file_is_read_by_its_handle() {
    let (low, o, i) = setup();
    let mut b = [0u8; 16];
    let (fh, _) = o.open(i, 0, &cx()).unwrap();
    for _ in 0..5 {
        o.read_file(i, fh, 0, b.as_mut_ptr(), 16, &cx()).unwrap();
        o.read_run(i, 0, &mut b).unwrap(); // for the page cache: no handle is given
    }
    assert_eq!((low.next.load(SeqCst), low.bare.load(SeqCst)), (1, 0));
    o.release(i, fh);
    assert!(low.open.lock().unwrap().is_empty());
    o.read_run(i, 0, &mut b).unwrap();
    assert_eq!(low.bare.load(SeqCst), 1);
}

#[test]
fn a_close_during_a_read_waits_with_the_release() {
    let (low, o, i) = setup();
    let (fh, _) = o.open(i, 0, &cx()).unwrap();
    low.slow.store(true, SeqCst);
    std::thread::scope(|s| {
        let r = s.spawn(|| { let mut b = [0u8; 16]; o.read_run(i, 0, &mut b) });
        low.at.wait(); // the read is inside
        o.release(i, fh);
        assert_eq!(low.open.lock().unwrap().len(), 1, "the reader still has it");
        low.at.wait();
        assert!(r.join().unwrap().is_ok());
    });
    assert!(low.open.lock().unwrap().is_empty());
}
