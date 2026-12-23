//! `filemap::late_once`: one open file hears of a failed write once, however many fsyncs of it run at the same time.
use fscore::filemap::{late_once, ErrSeq};
use fscore::testfs::RamFs;
use fscore::*;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Barrier, Mutex};

/// A RamFs with one sequence of write errors. While `meet` is set the callers of `late_error` meet after it has answered.
struct Late { ram: Arc<RamFs>, err: ErrSeq, meet: AtomicBool, at: Barrier }
impl SuperOps for Late {
    fn info(&self) -> FsInfo { self.ram.info() }
    fn root(&self) -> Ino { self.ram.root() }
    fn statfs(&self) -> R<StatFs> { self.ram.statfs() }
    fn sync_fs(&self, w: bool) -> R<()> { self.ram.sync_fs(w) }
    fn iget(&self, i: Ino, g: Gen) -> R<Attr> { self.ram.iget(i, g) }
}
impl InodeOps for Late {
    fn lookup(&self, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { self.ram.lookup(d, n, cx) }
    fn getattr(&self, i: Ino) -> R<Attr> { self.ram.getattr(i) }
    fn setattr(&self, i: Ino, s: &SetAttr, cx: &Cx) -> R<Attr> { self.ram.setattr(i, s, cx) }
    fn readdir(&self, i: Ino, c: u64, p: bool, s: &mut dyn DirSink) -> R<()> { self.ram.readdir(i, c, p, s) }
    fn readlink(&self, i: Ino, o: &mut Vec<u8>) -> R<()> { self.ram.readlink(i, o) }
    fn create(&self, d: Ino, n: &[u8], k: NewNode<'_>, m: u32, cx: &Cx) -> R<Entry> { self.ram.create(d, n, k, m, cx) }
    fn link(&self, i: Ino, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { self.ram.link(i, d, n, cx) }
    fn unlink(&self, d: Ino, n: &[u8], r: bool, cx: &Cx) -> R<()> { self.ram.unlink(d, n, r, cx) }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> { self.ram.rename(od, on, nd, nn, f, cx) }
}
impl FileOps for Late {
    fn fsync(&self, i: Ino, f: Fh, d: bool) -> R<()> { self.ram.fsync(i, f, d) }
    fn late_sample(&self, _: Ino) -> u32 { self.err.sample() }
    fn late_error(&self, _: Ino, since: &mut u32) -> R<()> {
        let r = self.err.check(since);
        if self.meet.load(SeqCst) { self.at.wait(); self.meet.store(false, SeqCst); self.at.wait(); }
        r
    }
}
impl AddressSpaceOps for Late {}

#[test]
fn one_of_two_fsyncs_at_once_has_the_error() {
    let fs = Arc::new(Late { ram: RamFs::new(), err: ErrSeq::new(), meet: AtomicBool::new(false), at: Barrier::new(2) });
    let (a, b) = (Mutex::new(fs.late_sample(Ino(1))), Mutex::new(fs.late_sample(Ino(1))));
    let ask = |t: &Mutex<u32>| late_once(&*fs, Ino(1), |f| f(&mut t.lock().unwrap()));
    assert_eq!(ask(&a), Ok(()));
    for round in 0..20 {
        fs.err.set(Errno(5));
        fs.meet.store(true, SeqCst);
        // Both have asked with the same sample before either moves it.
        let r = std::thread::scope(|s| { let x = s.spawn(|| ask(&a)); let y = s.spawn(|| ask(&a)); [x.join().unwrap(), y.join().unwrap()] });
        assert_eq!(r.iter().filter(|r| r.is_err()).count(), 1, "round {round}: {r:?}");
        assert_eq!(ask(&a), Ok(()));
        // Another open file has it for itself.
        assert_eq!((ask(&b), ask(&b)), (Err(Errno(5)), Ok(())));
    }
}

#[test]
fn a_closed_file_reports_nothing() {
    let fs = Late { ram: RamFs::new(), err: ErrSeq::new(), meet: AtomicBool::new(false), at: Barrier::new(2) };
    fs.err.set(Errno(5));
    assert_eq!(late_once(&fs, Ino(1), |_| ()), Ok(()));
}
