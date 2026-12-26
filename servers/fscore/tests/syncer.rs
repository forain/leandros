//! Host tests of the whole-mount sync / flusher / finalise layer (xfsrw-wiring W3): a fake `Back` server (`RamFs` with its
//! `probe` knobs) records the order of `writepages`, `sync_fs` and `finish`; the page cache is the in-crate `MemStore`.
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use fscore::filemap::{self, Fm, Mappings, PageStore};
use fscore::memstore::MemStore;
use fscore::serve::{Host, Serve};
use fscore::syncer::{self, FinalJob, FlushState, Outcome, Waiter};
use fscore::testfs::RamFs;
use fscore::*;

const P: usize = 4096;
const SB: SbId = SbId(3);

struct FakeHost;
impl Host for FakeHost {
    fn cred(&self, _: u32) -> xattr::Cred { xattr::Cred::ROOT }
    fn cstr<'a>(&self, _: u64) -> &'a [u8] { b"" }
    fn put(&self, _: u64, _: &[u8]) -> bool { true }
    fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
    fn write_statfs(&self, _: u64, _: &StatFs) {}
    fn now_ns(&self) -> u64 { 0 }
    fn strict_links(&self) -> bool { false }
    fn redirect(&self, _: &[u8], _: &[u8]) {}
}

struct Env { st: MemStore, ram: Arc<RamFs>, maps: Mappings }
fn env(pages: usize) -> Env {
    let ram = RamFs::new();
    ram.probe.back.store(true, SeqCst);
    Env { st: MemStore::new(pages), ram, maps: Mappings::new() }
}
impl Env {
    fn fm(&self) -> Fm<'_> { Fm { store: &self.st, aops: &*self.ram, maps: &self.maps, sb: SB, policy: WritePolicy::Back } }
    /// Dirty `pages` whole pages of inode `ino` (a new file: no read-modify-write).
    fn dirty(&self, ino: u64, pages: usize) {
        let buf = vec![0xA5u8; pages * P];
        let n = filemap::write(&self.fm(), Ino(ino), &Cx::root(), 0, 0, buf.as_ptr(), buf.len());
        assert_eq!(n, buf.len() as isize);
    }
    fn dirty_of(&self, ino: u64) -> usize { self.st.dirty_of(self.fm().key(Ino(ino)).unwrap()) }
    fn log(&self) -> Vec<&'static str> { self.ram.probe.log.lock().clone() }
    fn clear(&self) { self.ram.probe.log.lock().clear(); }
}

// ── sync(2) / syncfs(2) ───────────────────────────────────────────────────────────────────────

#[test]
fn sync_writes_dirty_data_before_sync_fs() {
    let e = env(256);
    e.dirty(7, 3);
    assert_eq!(e.dirty_of(7), 3);
    syncer::sync_mount(&e.fm(), &*e.ram, true).unwrap();
    assert_eq!(e.dirty_of(7), 0);
    assert_eq!(e.log(), vec!["wp", "sync(wait)"], "data first, then the server's sync_fs");
    // control: sync_fs alone (the old behaviour of a generic mount) leaves the data dirty
    let e = env(256);
    e.dirty(7, 3);
    e.ram.sync_fs(true).unwrap();
    assert_eq!(e.dirty_of(7), 3);
    assert_eq!(e.log(), vec!["sync(wait)"]);
}

#[test]
fn sync_reaches_every_dirty_file_of_the_mount() {
    let e = env(256);
    for ino in [7, 8, 9] { e.dirty(ino, 2); }
    syncer::sync_mount(&e.fm(), &*e.ram, true).unwrap();
    for ino in [7, 8, 9] { assert_eq!(e.dirty_of(ino), 0, "inode {ino}"); }
    let log = e.log();
    assert_eq!(*log.last().unwrap(), "sync(wait)");
    assert!(log.iter().filter(|l| **l == "wp").count() >= 3 && log[..log.len() - 1].iter().all(|l| *l == "wp"));
    // control: another mount's pages (other superblock id) are not this mount's business
    let e2 = env(256);
    let other = Fm { sb: SbId(4), ..e2.fm() };
    let buf = vec![1u8; P];
    assert_eq!(filemap::write(&other, Ino(7), &Cx::root(), 0, 0, buf.as_ptr(), P), P as isize);
    syncer::sync_mount(&e2.fm(), &*e2.ram, true).unwrap();
    assert_eq!(e2.st.dirty_of(other.key(Ino(7)).unwrap()), 1);
    assert_eq!(e2.log(), vec!["sync(wait)"]);
}

#[test]
fn sync_fs_error_is_returned_after_the_data_was_written() {
    let e = env(256);
    e.dirty(7, 2);
    e.ram.probe.sync_err.store(EIO.0, SeqCst);
    assert_eq!(syncer::sync_mount(&e.fm(), &*e.ram, true), Err(EIO));
    assert_eq!(e.log(), vec!["wp", "sync(wait)"], "sync_fs ran even though it fails");
    assert_eq!(e.dirty_of(7), 0);
    // control: no error knob, no error
    let e = env(256);
    e.dirty(7, 2);
    assert_eq!(syncer::sync_mount(&e.fm(), &*e.ram, true), Ok(()));
}

#[test]
fn pages_the_server_keeps_deferring_fail_the_sync_but_still_commit() {
    let e = env(256);
    e.dirty(7, 1);
    e.ram.probe.wp_fail.store(EAGAIN.0, SeqCst);
    assert_eq!(syncer::sync_mount(&e.fm(), &*e.ram, true), Err(EIO), "dirty pages left: never Ok");
    assert_eq!(e.dirty_of(7), 1);
    assert_eq!(*e.log().last().unwrap(), "sync(wait)");
}

#[test]
fn syncfs_reports_a_writeback_error_once_per_opener() {
    let e = env(256);
    let (mut a, mut b) = (e.maps.sb.sample(), e.maps.sb.sample());
    e.dirty(7, 1);
    e.ram.probe.wp_fail.store(EIO.0, SeqCst);
    assert_eq!(syncer::syncfs(&e.fm(), &*e.ram, &mut a), Err(EIO), "first opener sees it");
    e.ram.probe.wp_fail.store(0, SeqCst);
    assert_eq!(syncer::syncfs(&e.fm(), &*e.ram, &mut a), Ok(()), "and only once");
    assert_eq!(syncer::syncfs(&e.fm(), &*e.ram, &mut b), Err(EIO), "an opener that has not seen it still gets it");
    assert_eq!(syncer::syncfs(&e.fm(), &*e.ram, &mut b), Ok(()));
    let mut c = e.maps.sb.sample();
    assert_eq!(syncer::syncfs(&e.fm(), &*e.ram, &mut c), Ok(()), "opened after the error: clean");
    // control: no failing writepages, no error
    let e = env(256);
    let mut a = e.maps.sb.sample();
    e.dirty(7, 1);
    assert_eq!(syncer::syncfs(&e.fm(), &*e.ram, &mut a), Ok(()));
}

// ── the Serve message path ───────────────────────────────────────────────────────────────────

fn fsync_msg(fid: u64, kind: u64) -> ipc::Message {
    let mut m = ipc::Message::empty();
    m.tag = fscore::proto::VFS_FSYNC;
    m.data[0..8].copy_from_slice(&fid.to_le_bytes());
    m.data[8..16].copy_from_slice(&kind.to_le_bytes());
    m
}
fn rv(m: &ipc::Message) -> i64 { i64::from_le_bytes(m.data[0..8].try_into().unwrap()) }

fn serve_env() -> (Arc<RamFs>, Arc<Serve>, MemStore) {
    let ram = RamFs::new();
    ram.probe.back.store(true, SeqCst);
    ram.create(Ino(1), b"f", NewNode::Reg, 0o644, &Cx::root()).unwrap();
    let sv = Serve::new(ram.clone(), "/");
    sv.bind_sb(SB);
    (ram, sv, MemStore::new(256))
}

#[test]
fn serve_sync_message_syncs_the_mount_not_file_zero() {
    let (ram, sv, _) = serve_env();
    let r = sv.handle(&FakeHost, &fsync_msg(0, fscore::proto::FSYNC_KIND_SYNC), 1);
    assert_eq!(rv(&r), 0);
    assert_eq!(ram.probe.log.lock().clone(), vec!["sync(wait)"]);
    // control: a per-file fsync of an unknown id is still EBADF and syncs nothing
    ram.probe.log.lock().clear();
    let r = sv.handle(&FakeHost, &fsync_msg(0, fscore::proto::FSYNC_KIND_FILE), 1);
    assert_eq!(rv(&r), -9);
    assert!(ram.probe.log.lock().is_empty());
    // sync_fs failing is the reply of syncfs on a real descriptor
    let fid = sv.open_direct(&FakeHost, b"/f", 2, 1).unwrap();
    assert!(fid >= 0);
    ram.probe.sync_err.store(EIO.0, SeqCst);
    let r = sv.handle(&FakeHost, &fsync_msg(fid as u64, fscore::proto::FSYNC_KIND_SYNCFS), 1);
    assert_eq!(rv(&r), -5);
    // syncfs on a descriptor that is not open: EBADF, never a silent success
    ram.probe.sync_err.store(0, SeqCst);
    let r = sv.handle(&FakeHost, &fsync_msg(9999, fscore::proto::FSYNC_KIND_SYNCFS), 1);
    assert_eq!(rv(&r), -9);
}

#[test]
fn serve_syncfs_error_once_per_open_file() {
    let (ram, sv, st) = serve_env();
    let a = sv.open_direct(&FakeHost, b"/f", 2, 1).unwrap() as u64; // opened before the error
    let e = Env { st: MemStore::new(256), ram: ram.clone(), maps: Mappings::new() };
    // dirty page of this mount's key range, written by a failing writepages during the Serve's own sync
    let fm = Fm { store: &st, aops: &*ram, maps: &e.maps, sb: SB, policy: WritePolicy::Back };
    let buf = vec![3u8; P];
    assert_eq!(filemap::write(&fm, Ino(2), &Cx::root(), 0, 0, buf.as_ptr(), P), P as isize);
    ram.probe.wp_fail.store(EIO.0, SeqCst);
    assert_eq!(sv.syncfs_with(&st, a), Err(EIO));
    ram.probe.wp_fail.store(0, SeqCst);
    assert_eq!(sv.syncfs_with(&st, a), Ok(()), "once");
    let b = sv.open_direct(&FakeHost, b"/f", 2, 1).unwrap() as u64; // opened after
    assert_eq!(sv.syncfs_with(&st, b), Ok(()));
    assert_eq!(sv.syncfs_with(&st, 777), Err(EBADF));
}

#[test]
fn serve_finalize_stops_mutations_syncs_then_finishes() {
    let (ram, sv, st) = serve_env();
    assert!(!sv.is_ro());
    sv.finalize_with(&st).unwrap();
    assert!(sv.is_ro());
    assert_eq!(ram.probe.log.lock().clone(), vec!["sync(wait)", "finish"]);
    // control: already read-only (or finished): nothing again
    sv.finalize_with(&st).unwrap();
    assert_eq!(ram.probe.log.lock().len(), 2);
    // a failing finish is reported; the mount is read-only all the same (nothing may dirty it any more)
    let (ram, sv, st) = serve_env();
    ram.probe.finish_err.store(EIO.0, SeqCst);
    assert_eq!(sv.finalize_with(&st), Err(EIO));
    assert!(sv.is_ro());
    // a failing sync_fs: the server is not told to finish a volume it could not commit
    let (ram, sv, st) = serve_env();
    ram.probe.sync_err.store(EIO.0, SeqCst);
    assert_eq!(sv.finalize_with(&st), Err(EIO));
    assert_eq!(ram.probe.log.lock().clone(), vec!["sync(wait)"]);
}

#[test]
fn remount_ro_preparation_keeps_the_mount_writable_on_error() {
    let (ram, sv, st) = serve_env();
    sv.prepare_ro_with(&st).unwrap();
    assert_eq!(ram.probe.log.lock().clone(), vec!["sync(wait)", "finish"]);
    assert!(sv.is_ro(), "no mutation may follow the server's finish");
    let (ram, sv, st) = serve_env();
    let fid = sv.open_direct(&FakeHost, b"/f", 2, 1).unwrap();
    assert!(fid >= 0);
    assert_eq!(sv.prepare_ro_with(&st), Err(EBUSY), "a file open for writing");
    assert!(!sv.is_ro() && ram.probe.log.lock().is_empty());
    let (ram, sv, st) = serve_env();
    st.mapped_rw.store(true, SeqCst);
    assert_eq!(sv.prepare_ro_with(&st), Err(EBUSY), "a file mapped shared and writable, its descriptor closed");
    assert!(!sv.is_ro() && ram.probe.log.lock().is_empty());
    st.mapped_rw.store(false, SeqCst);
    assert_eq!(sv.prepare_ro_with(&st), Ok(()), "unmapped");
    let (ram, sv, st) = serve_env();
    ram.probe.sync_err.store(EIO.0, SeqCst);
    assert_eq!(sv.prepare_ro_with(&st), Err(EIO));
    assert!(!sv.is_ro());
    assert_eq!(ram.probe.log.lock().clone(), vec!["sync(wait)"]);
}

#[test]
fn a_server_that_cannot_write_again_stays_read_only() {
    let (_ram, sv, st) = serve_env();
    assert_eq!(sv.back_to_rw_with(&st), Ok(()), "it is read-write");
    sv.prepare_ro_with(&st).unwrap();
    assert_eq!(sv.back_to_rw_with(&st), Err(EROFS));
    assert!(sv.is_ro());
}

/// A store whose writer always has a fatal signal pending and whose `wait` can end a sync running elsewhere.
#[test]
fn umount_waits_for_a_running_sync_and_nothing_reaches_the_server_afterwards() {
    let (ram, sv, st) = serve_env();
    let (st, sv2) = (Arc::new(st), sv.clone());
    let (entered, in_sync) = mpsc::channel::<()>();
    let (go, gate) = mpsc::channel::<()>();
    let gate = Mutex::new(gate);
    *ram.probe.on_sync.lock() = Some(Arc::new(move || { let _ = entered.send(()); let _ = gate.lock().unwrap().recv(); }));
    let st2 = st.clone();
    let syncer = std::thread::spawn(move || sv2.sync_with(&*st2, true));
    in_sync.recv().unwrap(); // the sync is inside the server
    *ram.probe.on_sync.lock() = None;
    let (sv3, st3, done) = (sv.clone(), st.clone(), Arc::new(AtomicBool::new(false)));
    let d2 = done.clone();
    let um = std::thread::spawn(move || { let r = sv3.umount_sync_with(&*st3); d2.store(true, SeqCst); r });
    std::thread::sleep(Duration::from_millis(50));
    assert!(!done.load(SeqCst), "the teardown waits for the running sync");
    go.send(()).unwrap();
    assert_eq!(syncer.join().unwrap(), Ok(()));
    assert_eq!(um.join().unwrap(), Some(Ok(())));
    assert_eq!(ram.probe.log.lock().clone(), vec!["sync(wait)", "sync(wait)"]);
    // from here on the server may be gone
    ram.probe.log.lock().clear();
    let mut fs = FlushState::new(0);
    assert_eq!(sv.sync_with(&*st, true), Ok(()));
    assert_eq!(sv.flush_tick_with(&*st, &mut fs, 10 * S), 0);
    assert_eq!(sv.finalize_with(&*st), Ok(()));
    assert!(ram.probe.log.lock().is_empty());
}

/// A server whose sync takes long (a FAT that fills a gap): the caller can be killed out of sync, syncfs, a remount and an unmount,
/// and the mount is as it was; the sync of the teardown itself runs to the end.
#[test]
fn a_fatal_signal_ends_a_long_sync_in_the_server_and_leaves_the_mount() {
    let (ram, sv, st) = serve_env();
    ram.probe.sync_steps.store(3, SeqCst);
    st.fatal.store(true, SeqCst);
    assert_eq!(sv.sync_with(&st, true), Err(Errno(4)));
    assert_eq!(sv.sync_before_umount_with(&st), Err(Errno(4)));
    assert_eq!(sv.prepare_ro_with(&st), Err(Errno(4)));
    assert!(!sv.is_ro() && ram.probe.log.lock().is_empty(), "nothing was finished");
    st.fatal.store(false, SeqCst);
    assert_eq!(sv.sync_with(&st, true), Ok(()));
    assert_eq!(sv.sync_before_umount_with(&st), Ok(()));
    assert_eq!(ram.probe.log.lock().clone(), vec!["sync(wait)", "sync(wait)"]);
    // an error is the teardown's to report, it does not stop the unmount
    ram.probe.sync_err.store(EIO.0, SeqCst);
    assert_eq!(sv.sync_before_umount_with(&st), Ok(()));
    ram.probe.sync_err.store(0, SeqCst);
    st.fatal.store(true, SeqCst);
    ram.probe.log.lock().clear();
    assert_eq!(sv.umount_sync_with(&st), Some(Ok(())));
    assert_eq!(ram.probe.log.lock().clone(), vec!["sync(wait)"]);
}

#[test]
fn a_fatal_signal_stops_sync_but_not_the_teardown() {
    let e = env(256);
    e.dirty(7, 3);
    e.st.fatal.store(true, SeqCst);
    assert_eq!(syncer::sync_mount(&e.fm(), &*e.ram, true), Err(Errno(4)));
    assert_eq!(e.dirty_of(7), 3);
    assert_eq!(syncer::sync_mount_final(&e.fm(), &*e.ram), Ok(()));
    assert_eq!(e.dirty_of(7), 0, "umount by a killed process loses nothing");
}

// ── data loss is reported, a busy writer does not hold the sync ───────────────────────────────

/// One dirty page of file `f` (inode 2) of the mount, through the mount's own page-cache keys.
fn dirty_f(ram: &Arc<RamFs>, st: &MemStore) {
    let maps = Mappings::new();
    let fm = Fm { store: st, aops: &**ram, maps: &maps, sb: SB, policy: WritePolicy::Back };
    let buf = vec![3u8; P];
    assert_eq!(filemap::write(&fm, Ino(2), &Cx::root(), 0, 0, buf.as_ptr(), P), P as isize);
}

/// A store that had its permission before the mount went read-only, and dirties its page only then, is written before the end.
#[test]
fn finalize_waits_for_the_faults_under_way() {
    let (ram, sv, st) = serve_env();
    dirty_f(&ram, &st);
    assert_eq!(sv.sync_with(&st, true), Ok(()));
    ram.probe.log.lock().clear();
    *st.late_store.lock() = fscore::fast::key_of(SB, 2).map(|k| (k, 0));
    assert_eq!(sv.finalize_with(&st), Ok(()));
    assert!(st.late_store.lock().is_none());
    assert_eq!(ram.probe.log.lock().clone(), vec!["wp", "sync(wait)", "finish"]);
}

#[test]
fn a_page_that_cannot_be_written_fails_sync_finalize_and_remount_ro() {
    let e = env(256);
    e.dirty(7, 1);
    e.ram.probe.wp_fail.store(ENOSPC.0, SeqCst);
    assert_eq!(syncer::sync_mount(&e.fm(), &*e.ram, true), Err(ENOSPC), "the page is clean and lost: never Ok");
    assert_eq!(e.dirty_of(7), 0);
    assert_eq!(*e.log().last().unwrap(), "sync(wait)", "the rest is committed all the same");
    assert_eq!(syncer::sync_mount(&e.fm(), &*e.ram, true), Ok(()), "nothing left to lose");
    e.dirty(7, 1);
    e.ram.probe.wp_fail.store(EIO.0, SeqCst);
    assert_eq!(syncer::sync_mount_final(&e.fm(), &*e.ram), Err(EIO));
    // reboot: reported, and the server is not told that the volume is complete
    let (ram, sv, st) = serve_env();
    dirty_f(&ram, &st);
    ram.probe.wp_fail.store(EIO.0, SeqCst);
    assert_eq!(sv.finalize_with(&st), Err(EIO));
    assert_eq!(ram.probe.log.lock().clone(), vec!["wp", "sync(wait)"], "no finish");
    // remount read-only: refused, still writable
    let (ram, sv, st) = serve_env();
    dirty_f(&ram, &st);
    ram.probe.wp_fail.store(EIO.0, SeqCst);
    assert_eq!(sv.prepare_ro_with(&st), Err(EIO));
    assert!(!sv.is_ro());
    assert!(!ram.probe.log.lock().contains(&"finish"));
    // umount
    dirty_f(&ram, &st);
    assert_eq!(sv.umount_sync_with(&st), Some(Err(EIO)));
}

#[test]
fn a_sync_ends_while_pages_are_dirtied_again_and_misses_none() {
    // every write-back of inode 7 dirties its first 100 pages again (more than a batch); 7 has one more page behind them
    let st = Arc::new(MemStore::new(1024));
    let e = env(8);
    let maps = Mappings::new();
    let fm = Fm { store: &*st, aops: &*e.ram, maps: &maps, sb: SB, policy: WritePolicy::Back };
    let buf = vec![1u8; 101 * P];
    for (ino, n) in [(7, 101), (8, 1)] { assert_eq!(filemap::write(&fm, Ino(ino), &Cx::root(), 0, 0, buf.as_ptr(), n * P), (n * P) as isize); }
    let (k7, k8) = (fm.key(Ino(7)).unwrap(), fm.key(Ino(8)).unwrap());
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (s2, c2) = (st.clone(), calls.clone());
    let phys: Vec<usize> = { let mut v = Vec::new(); st.take_dirty(k7, k7, true, 100, &mut v); for d in &v { st.writeback_done(d, false); } v.iter().map(|d| d.phys).collect() };
    *e.ram.probe.on_wp.lock() = Some(Arc::new(move |ino, _| {
        if c2.fetch_add(1, SeqCst) < 2000 && ino == 7 { for (pg, &ph) in phys.iter().enumerate() { s2.mark_dirty(k7, pg as u64, ph); } }
    }));
    assert_eq!(syncer::sync_mount(&fm, &*e.ram, true), Ok(()));
    assert!(calls.load(SeqCst) <= 4, "each page once, not until the writer stops: {} calls", calls.load(SeqCst));
    let mut left = Vec::new();
    st.take_dirty(k7, k8, true, 1000, &mut left);
    assert!(left.iter().all(|d| d.key == k7 && d.pgoff < 100), "the page behind the busy ones and the next file were written");
    assert!(st.dirty_of(k7) > 0, "control: the busy pages are dirty again");
}

#[test]
fn a_sync_ends_while_a_file_grows() {
    let st = Arc::new(MemStore::new(4096));
    let e = env(8);
    let (ram2, s2, calls) = (e.ram.clone(), st.clone(), Arc::new(std::sync::atomic::AtomicUsize::new(0)));
    let grow = move |n: u64| {
        let maps = Mappings::new();
        let fm = Fm { store: &*s2, aops: &*ram2, maps: &maps, sb: SB, policy: WritePolicy::Back };
        let b = vec![1u8; P];
        assert_eq!(filemap::write(&fm, Ino(7), &Cx::root(), n * P as u64, n * P as u64, b.as_ptr(), P), P as isize);
    };
    grow(0);
    let c2 = calls.clone();
    *e.ram.probe.on_wp.lock() = Some(Arc::new(move |_, _| { let n = c2.fetch_add(1, SeqCst) as u64; if n < 2000 { grow(n + 1); } }));
    let maps = Mappings::new();
    let fm = Fm { store: &*st, aops: &*e.ram, maps: &maps, sb: SB, policy: WritePolicy::Back };
    assert_eq!(syncer::sync_mount(&fm, &*e.ram, true), Ok(()));
    assert!(calls.load(SeqCst) <= 4, "{} calls", calls.load(SeqCst));
}

#[test]
fn a_sync_writes_the_last_file_while_new_ones_are_dirtied_before_it() {
    // every write-back dirties one more new file between the position and the last file, far more than the dirty limit
    let st = Arc::new(MemStore::new(4096));
    st.dirty_limit.store(1, SeqCst);
    let e = env(8);
    let (ram2, s2, calls) = (e.ram.clone(), st.clone(), Arc::new(std::sync::atomic::AtomicUsize::new(0)));
    let dirty = move |ino: u64| {
        let maps = Mappings::new();
        let fm = Fm { store: &*s2, aops: &*ram2, maps: &maps, sb: SB, policy: WritePolicy::Through };
        let key = fm.key(Ino(ino)).unwrap();
        s2.set_size(key, P as u64);
        let (tok, n) = s2.begin_fill(key, 0, 1).unwrap();
        let (ph, got) = s2.alloc_run(n);
        assert_eq!((n, got), (1, 1));
        s2.end_fill(key, tok, 0, &[ph], P);
        assert!(s2.mark_dirty(key, 0, ph));
    };
    dirty(7);
    dirty(100_000);
    let c2 = calls.clone();
    *e.ram.probe.on_wp.lock() = Some(Arc::new(move |ino, _| { let n = c2.fetch_add(1, SeqCst) as u64; if ino < 100_000 && n < 2000 { dirty(8 + n); } }));
    let maps = Mappings::new();
    let fm = Fm { store: &*st, aops: &*e.ram, maps: &maps, sb: SB, policy: WritePolicy::Back };
    assert_eq!(syncer::sync_mount(&fm, &*e.ram, true), Ok(()));
    assert_eq!(st.dirty_of(fm.key(Ino(100_000)).unwrap()), 0, "dirty at the start: written before sync says Ok");
    assert_eq!(calls.load(SeqCst), 2, "the files dirtied meanwhile are the next sync's");
    assert_eq!(st.dirty_of(fm.key(Ino(8)).unwrap()), 1);
}

#[test]
fn a_store_that_cannot_tell_fails_the_sync() {
    let e = env(256);
    e.dirty(7, 3);
    e.st.scan_refused.store(true, SeqCst);
    assert_eq!(syncer::sync_mount(&e.fm(), &*e.ram, true), Err(EIO));
    assert_eq!(e.dirty_of(7), 3);
}

/// msync(MS_SYNC) has an inode only. On a mount that keeps its pages in memory it writes nothing and is no error.
#[test]
fn msync_writes_the_files_pages_through_their_own_file_system() {
    let (ram, sv, st) = serve_env();
    let ino = 2; // /f
    assert_eq!(sv.msync_with(&st, ino), Ok(()), "no local read-write mount");
    sv.set_local_rw();
    dirty_f(&ram, &st);
    ram.probe.log.lock().clear();
    assert_eq!(sv.msync_with(&st, ino), Ok(()));
    assert_eq!(ram.probe.log.lock().clone(), vec!["wp", "fsync"]);
    dirty_f(&ram, &st);
    ram.probe.wp_fail.store(ENOSPC.0, SeqCst);
    assert_eq!(sv.msync_with(&st, ino), Err(ENOSPC));
    ram.probe.wp_fail.store(0, SeqCst);
    assert_eq!(sv.msync_with(&st, ino), Ok(()));
}

// ── fsync of one file ────────────────────────────────────────────────────────────────────────

#[test]
fn fsync_writes_the_files_pages_and_reports_the_flushers_error_once_per_open() {
    let (ram, sv, st) = serve_env();
    sv.set_local_rw();
    let a = sv.open_direct(&FakeHost, b"/f", 2, 1).unwrap() as u64;
    let b = sv.open_direct(&FakeHost, b"/f", 2, 1).unwrap() as u64;
    dirty_f(&ram, &st);
    ram.probe.log.lock().clear();
    assert_eq!(sv.fsync_with(&st, a, false), Ok(()));
    assert_eq!(ram.probe.log.lock().clone(), vec!["wp", "fsync"], "data, then the server's commit");
    // the flusher fails to write a page; nobody was told yet
    dirty_f(&ram, &st);
    ram.probe.wp_fail.store(EIO.0, SeqCst);
    let mut fs = FlushState::new(0);
    sv.flush_tick_with(&st, &mut fs, 5 * S);
    assert_eq!(sv.flush_tick_with(&st, &mut fs, 10 * S), 1);
    ram.probe.wp_fail.store(0, SeqCst);
    assert_eq!(sv.fsync_with(&st, a, false), Err(EIO), "the data of an earlier write is gone");
    assert_eq!(sv.fsync_with(&st, a, false), Ok(()), "once");
    let c = sv.open_direct(&FakeHost, b"/f", 2, 1).unwrap() as u64;
    assert_eq!(sv.fsync_with(&st, c, false), Ok(()), "opened after it was reported");
    assert_eq!(sv.fsync_with(&st, b, true), Err(EIO), "every open file that was there gets it");
    // an error of the fsync's own write-back is reported once, not again as the recorded one
    dirty_f(&ram, &st);
    ram.probe.wp_fail.store(ENOSPC.0, SeqCst);
    assert_eq!(sv.fsync_with(&st, a, false), Err(ENOSPC));
    ram.probe.wp_fail.store(0, SeqCst);
    assert_eq!(sv.fsync_with(&st, a, false), Ok(()));
    assert_eq!(sv.fsync_with(&st, 999, false), Err(EBADF));
}

// ── going read-only waits for the changes under way ──────────────────────────────────────────

struct PathHost;
impl Host for PathHost {
    fn cred(&self, _: u32) -> xattr::Cred { xattr::Cred::ROOT }
    fn cstr<'a>(&self, _: u64) -> &'a [u8] { b"/new" }
    fn put(&self, _: u64, _: &[u8]) -> bool { true }
    fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
    fn write_statfs(&self, _: u64, _: &StatFs) {}
    fn now_ns(&self) -> u64 { 0 }
    fn strict_links(&self) -> bool { false }
    fn redirect(&self, _: &[u8], _: &[u8]) {}
}

#[test]
fn a_change_past_the_read_only_check_ends_before_finish() {
    let (ram, sv, st) = serve_env();
    sv.set_local_rw();
    let st = Arc::new(st);
    let (entered, inside) = mpsc::channel::<()>();
    let (go, gate) = mpsc::channel::<()>();
    let gate = Mutex::new(gate);
    let r2 = Arc::downgrade(&ram);
    *ram.after_create.lock() = Some(Arc::new(move |_| {
        let _ = entered.send(());
        let _ = gate.lock().unwrap().recv();
        r2.upgrade().unwrap().probe.log.lock().push("mkdir");
    }));
    let sv2 = sv.clone();
    let mk = std::thread::spawn(move || { let mut m = ipc::Message::empty(); m.tag = fscore::proto::VFS_MKDIR; m.data[8] = 0o55; rv(&sv2.handle(&PathHost, &m, 1)) });
    inside.recv().unwrap(); // the mkdir is past the check, inside the server
    // a killed remount gives up and leaves the mount writable
    st.fatal.store(true, SeqCst);
    assert_eq!(sv.prepare_ro_with(&*st), Err(Errno(4)));
    assert!(!sv.is_ro());
    st.fatal.store(false, SeqCst);
    let (sv3, s3) = (sv.clone(), st.clone());
    let fin = std::thread::spawn(move || sv3.finalize_with(&*s3));
    std::thread::sleep(Duration::from_millis(50));
    assert!(sv.is_ro() && !fin.is_finished());
    assert!(ram.probe.log.lock().is_empty(), "neither sync nor finish before the mkdir ended");
    go.send(()).unwrap();
    assert_eq!(mk.join().unwrap(), 0);
    assert_eq!(fin.join().unwrap(), Ok(()));
    assert_eq!(ram.probe.log.lock().clone(), vec!["mkdir", "sync(wait)", "finish"]);
    *ram.after_create.lock() = None;
    // from here on every change is refused, and refused ones do not leave the count raised
    // (a name that is there already is found first, as on Linux)
    let mut m = ipc::Message::empty(); m.tag = fscore::proto::VFS_MKDIR;
    assert_eq!(rv(&sv.handle(&PathHost, &m, 1)), EEXIST.neg());
    m.tag = fscore::proto::VFS_UNLINK;
    assert_eq!(rv(&sv.handle(&PathHost, &m, 1)), EROFS.neg());
    assert_eq!(sv.umount_sync_with(&*st), Some(Ok(())));
}

/// Start a sync of `sv` that stays inside the server until the sender is used.
fn held_sync(ram: &Arc<RamFs>, sv: &Arc<Serve>, st: &Arc<MemStore>) -> (std::thread::JoinHandle<R<()>>, mpsc::Sender<()>) {
    let (entered, in_sync) = mpsc::channel::<()>();
    let (go, gate) = mpsc::channel::<()>();
    let gate = Mutex::new(gate);
    *ram.probe.on_sync.lock() = Some(Arc::new(move || { let _ = entered.send(()); let _ = gate.lock().unwrap().recv(); }));
    let (sv, st) = (sv.clone(), st.clone());
    let t = std::thread::spawn(move || sv.sync_with(&*st, true));
    in_sync.recv().unwrap();
    *ram.probe.on_sync.lock() = None;
    (t, go)
}

#[test]
fn a_killed_umount_has_done_nothing_and_a_later_one_finishes() {
    let (ram, sv, st) = serve_env();
    let st = Arc::new(st);
    let (syncer, go) = held_sync(&ram, &sv, &st);
    assert_eq!(st.critical.load(SeqCst), 1, "a running sync is a critical section");
    dirty_f(&ram, &st);
    st.fatal.store(true, SeqCst);
    // The other sync ends right after: whoever looks at `syncing` now would take the mount for finished.
    let r = sv.umount_sync_with(&*st);
    go.send(()).unwrap();
    assert_eq!(syncer.join().unwrap(), Ok(()));
    assert!(!sv.syncing());
    assert_eq!(r, None, "the caller must not go on");
    assert_eq!(ram.probe.log.lock().clone(), vec!["sync(wait)"], "nothing of the teardown has happened");
    let key = fscore::filemap::Fm { store: &*st, aops: &*ram, maps: &Mappings::new(), sb: SB, policy: WritePolicy::Back }.key(Ino(2)).unwrap();
    assert_eq!(st.dirty_in(key, key), 1, "the page is still to be written");
    assert_eq!(sv.sync_with(&*st, true), Ok(()), "closing: refused, and not counted");
    assert_eq!(st.critical.load(SeqCst), 0);
    // The one that goes on has nobody to wait for: a fatal signal does not stop it.
    assert_eq!(sv.umount_sync_with(&*st), Some(Ok(())));
    assert_eq!(ram.probe.log.lock().clone(), vec!["sync(wait)", "wp", "sync(wait)"]);
    assert_eq!(st.dirty_in(key, key), 0);
}

#[test]
fn the_end_of_the_last_sync_wakes_the_reaper_of_a_detached_mount() {
    use fscore::detach::{self, Detached};
    static KICKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    struct Lazy(Arc<Serve>, AtomicBool);
    impl Detached for Lazy {
        fn port(&self) -> u32 { 4_000_001 }
        fn dev(&self) -> Option<usize> { Some(91) }
        fn busy(&self) -> bool { self.0.syncing() }
        // The first time it cannot finish and registers itself again.
        fn finalize(self: Arc<Self>) { if !self.1.swap(true, SeqCst) { detach::register(self); } }
    }
    detach::set_kick_hook(|| { KICKS.fetch_add(1, SeqCst); });
    let (ram, sv, st) = serve_env();
    let st = Arc::new(st);
    let (syncer, go) = held_sync(&ram, &sv, &st);
    let m = Arc::new(Lazy(sv.clone(), AtomicBool::new(false)));
    detach::register(m.clone()); // umount -l: nothing has closed the mount for new syncs
    detach::reap();
    assert!(detach::has(4_000_001), "a sync is inside");
    let before = KICKS.load(SeqCst);
    go.send(()).unwrap();
    assert_eq!(syncer.join().unwrap(), Ok(()));
    assert!(KICKS.load(SeqCst) > before, "nobody else would look at it again");
    detach::reap();
    assert!(m.1.load(SeqCst) && detach::has(4_000_001) && detach::dev_busy(91));
    detach::reap();
    assert!(!detach::has(4_000_001) && !detach::dev_busy(91));
}

#[test]
fn a_stuck_change_does_not_hold_the_reboot_the_remount_or_the_umount() {
    let (ram, sv, st) = serve_env();
    sv.set_local_rw();
    st.tick_ns.store(100_000_000, SeqCst);
    let stuck = sv.changing().unwrap();
    assert_eq!(sv.prepare_ro_with(&st), Err(EBUSY));
    assert!(!sv.is_ro() && ram.probe.log.lock().is_empty(), "nothing happened to the mount");
    dirty_f(&ram, &st);
    assert_eq!(sv.finalize_with(&st), Err(EBUSY));
    assert_eq!(ram.probe.log.lock().clone(), vec!["wp", "sync(wait)"], "what is there is written; no finish under a change");
    drop(stuck);
    let (ram, sv, st) = serve_env();
    sv.set_local_rw();
    st.tick_ns.store(100_000_000, SeqCst);
    let _stuck = sv.changing().unwrap();
    dirty_f(&ram, &st);
    assert_eq!(sv.umount_sync_with(&st), Some(Err(EBUSY)));
    assert_eq!(ram.probe.log.lock().clone(), vec!["wp", "sync(wait)"]);
}

#[test]
fn only_real_changes_are_counted() {
    // tasks that keep opening for reading do not hold a remount
    let (ram, sv, st) = serve_env();
    sv.set_local_rw();
    st.tick_ns.store(2 * fscore::serve::DRAIN_LIMIT_NS, SeqCst); // the first wait of a drain is already its limit
    let (n, stop) = (Arc::new(std::sync::atomic::AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
    let hammer = |f: fn(&Serve)| -> Vec<std::thread::JoinHandle<()>> { (0..4).map(|_| { let (sv, n, stop) = (sv.clone(), n.clone(), stop.clone()); std::thread::spawn(move || {
        while !stop.load(SeqCst) { f(&sv); n.fetch_add(1, SeqCst); }
    }) }).collect() };
    let ts = hammer(|sv| { let f = sv.open_direct(&FakeHost, b"/f", 0, 1).unwrap(); assert!(f >= 0); sv.close(f as u64); });
    while n.load(SeqCst) < 100 { std::hint::spin_loop(); }
    for _ in 0..200 { assert_eq!(sv.prepare_ro_with(&st), Ok(())); sv.set_ro(false); }
    stop.store(true, SeqCst);
    for t in ts { t.join().unwrap(); }
    // nor do tasks that keep trying to change the mount once it is read-only: a real change is under way, finalise waits for it
    // while the others are refused, and ends when it does
    stop.store(false, SeqCst);
    st.tick_ns.store(0, SeqCst);
    let real = sv.changing().unwrap();
    let st = Arc::new(st);
    let (sv2, st2) = (sv.clone(), st.clone());
    let fin = std::thread::spawn(move || sv2.finalize_with(&*st2));
    while !sv.is_ro() { std::hint::spin_loop(); }
    n.store(0, SeqCst);
    let ts = hammer(|sv| { let mut m = ipc::Message::empty(); m.tag = fscore::proto::VFS_MKDIR; assert_eq!(rv(&sv.handle(&PathHost, &m, 1)), EROFS.neg()); });
    while n.load(SeqCst) < 100 { std::hint::spin_loop(); }
    assert!(!fin.is_finished());
    drop(real);
    let t = Instant::now();
    while !fin.is_finished() && t.elapsed() < Duration::from_secs(5) { std::thread::sleep(Duration::from_millis(1)); }
    assert!(fin.is_finished(), "held by calls that are refused");
    let r = fin.join().unwrap();
    stop.store(true, SeqCst);
    for t in ts { t.join().unwrap(); }
    assert!(r == Ok(()), "{r:?}");
    assert_eq!(*ram.probe.log.lock().last().unwrap(), "finish");
    // an open for writing is a change
    let (_ram, sv, _st) = serve_env();
    sv.set_local_rw();
    sv.set_ro(true);
    assert_eq!(sv.open_direct(&FakeHost, b"/f", 2, 1), Some(EROFS.neg()));
    assert!(sv.open_direct(&FakeHost, b"/f", 0, 1).unwrap() >= 0);
    assert!(sv.changing().is_none());
}

// ── page_mkwrite ─────────────────────────────────────────────────────────────────────────────

#[test]
fn page_mkwrite_is_asked_only_when_wanted_and_its_error_is_the_stores() {
    let ram = RamFs::new();
    assert!(!ram.wants_page_mkwrite(), "default: the page is dirtied at once, nothing asked");
    ram.probe.mkwrite_on.store(true, SeqCst);
    assert!(ram.wants_page_mkwrite());
    assert_eq!(ram.page_mkwrite(Ino(5), 2, &Cx::root()), Ok(()));
    ram.probe.mkwrite_err.store(ENOSPC.0, SeqCst);
    assert_eq!(ram.page_mkwrite(Ino(5), 3, &Cx::root()), Err(ENOSPC));
    assert_eq!(ram.probe.mkwrite_calls.load(SeqCst), 2);
}

// ── periodic flusher (fake clock) ────────────────────────────────────────────────────────────

const S: u64 = 1_000_000_000;

#[test]
fn flusher_writes_aged_pages_at_the_period_and_forces_the_log() {
    let e = env(256);
    let mut st = FlushState::new(0);
    e.dirty(7, 3);
    assert_eq!(syncer::flush_tick(&e.fm(), &*e.ram, &mut st, S, false), 0, "before the first period: nothing");
    assert_eq!(syncer::flush_tick(&e.fm(), &*e.ram, &mut st, 5 * S - 1, false), 0);
    assert!(e.log().is_empty());
    assert_eq!(syncer::flush_tick(&e.fm(), &*e.ram, &mut st, 5 * S, false), 0, "first sight: too young");
    assert_eq!(e.dirty_of(7), 3);
    assert_eq!(e.log(), vec!["sync(nowait)"], "the log is forced every period, data or not");
    e.clear();
    assert_eq!(syncer::flush_tick(&e.fm(), &*e.ram, &mut st, 7 * S, false), 0, "not due again yet");
    assert!(e.log().is_empty());
    assert_eq!(syncer::flush_tick(&e.fm(), &*e.ram, &mut st, 10 * S, false), 3, "dirty a whole period: written");
    assert_eq!(e.dirty_of(7), 0);
    assert_eq!(e.log(), vec!["wp", "sync(nowait)"]);
    e.clear();
    assert_eq!(syncer::flush_tick(&e.fm(), &*e.ram, &mut st, 15 * S, false), 0, "clean: no data");
    assert_eq!(e.log(), vec!["sync(nowait)"], "a change of metadata alone still reaches the log");
    // pages dirtied after a round are again young for one period
    e.dirty(8, 1);
    assert_eq!(syncer::flush_tick(&e.fm(), &*e.ram, &mut st, 20 * S, false), 0);
    assert_eq!(syncer::flush_tick(&e.fm(), &*e.ram, &mut st, 25 * S, false), 1);
}

#[test]
fn a_round_for_short_memory_writes_young_pages_and_leaves_the_log_alone() {
    let e = env(256);
    e.dirty(7, 3);
    assert_eq!(syncer::flush_now(&e.fm(), true, 100), 0, "read-only");
    assert_eq!(e.dirty_of(7), 3);
    assert_eq!(syncer::flush_now(&e.fm(), false, 100), 3, "not one period old, written all the same");
    assert_eq!(e.dirty_of(7), 0);
    assert_eq!(e.log(), vec!["wp"], "no sync_fs: it frees no page");
    assert_eq!(syncer::flush_now(&e.fm(), false, 100), 0, "nothing left: the caller goes on to the OOM killer");
}

#[test]
fn flusher_amount_limit_and_per_round_cap() {
    // heavy: more than half the dirty limit is written at the first due tick, no waiting for age
    let e = env(256);
    e.st.dirty_limit.store(4, SeqCst);
    let mut st = FlushState::new(0);
    e.dirty(7, 3);
    assert_eq!(syncer::flush_tick(&e.fm(), &*e.ram, &mut st, 5 * S, false), 3);
    // control: below half the limit it waits for age
    let e = env(256);
    e.st.dirty_limit.store(100, SeqCst);
    let mut st = FlushState::new(0);
    e.dirty(7, 3);
    assert_eq!(syncer::flush_tick(&e.fm(), &*e.ram, &mut st, 5 * S, false), 0);
    // a round writes about FLUSH_MAX_PAGES, the rest waits for the next one
    let n = syncer::FLUSH_MAX_PAGES + 600;
    let e = env(n + 64);
    let mut st = FlushState::new(0);
    e.dirty(7, n);
    assert_eq!(syncer::flush_tick(&e.fm(), &*e.ram, &mut st, 5 * S, false), 0);
    let w = syncer::flush_tick(&e.fm(), &*e.ram, &mut st, 10 * S, false);
    assert!(w >= syncer::FLUSH_MAX_PAGES && w < n, "capped round, wrote {w}");
    assert!(e.dirty_of(7) > 0);
    assert!(syncer::flush_tick(&e.fm(), &*e.ram, &mut st, 15 * S, false) > 0);
    assert_eq!(e.dirty_of(7), 0);
}

#[test]
fn flusher_skips_read_only_and_non_back_mounts() {
    let e = env(256);
    let mut st = FlushState::new(0);
    e.dirty(7, 2);
    for t in [5, 10, 15] { assert_eq!(syncer::flush_tick(&e.fm(), &*e.ram, &mut st, t * S, true), 0); }
    assert_eq!(e.dirty_of(7), 2, "read-only: never written by the flusher");
    // control: the same state, writable, is written (aged by now)
    assert_eq!(syncer::flush_tick(&e.fm(), &*e.ram, &mut st, 20 * S, false), 0, "age restarts after the read-only rounds");
    assert_eq!(syncer::flush_tick(&e.fm(), &*e.ram, &mut st, 25 * S, false), 2);
    // Through / Memory policies have nothing for a flusher to do
    let e = env(256);
    let mut st = FlushState::new(0);
    e.dirty(7, 2);
    let mem = Fm { policy: WritePolicy::Memory, ..e.fm() };
    for t in [5, 10, 15] { assert_eq!(syncer::flush_tick(&mem, &*e.ram, &mut st, t * S, false), 0); }
    assert_eq!(e.dirty_of(7), 2);
    assert!(e.log().is_empty());
}

// ── finalise at reboot ───────────────────────────────────────────────────────────────────────

struct Job { name: &'static str, res: Result<(), Errno>, gate: Option<Mutex<mpsc::Receiver<()>>>, ran: AtomicBool }
impl FinalJob for Job {
    fn name(&self) -> String { self.name.to_string() }
    fn run(&self) -> R<()> {
        if let Some(g) = &self.gate { let _ = g.lock().unwrap().recv(); }
        self.ran.store(true, SeqCst);
        self.res
    }
}
fn job(name: &'static str, res: Result<(), Errno>) -> Arc<Job> { Arc::new(Job { name, res, gate: None, ran: AtomicBool::new(false) }) }

fn thread_start(body: Box<dyn FnOnce() + Send>) -> Option<Waiter> {
    let (tx, rx) = mpsc::channel::<()>();
    std::thread::spawn(move || { body(); let _ = tx.send(()); });
    Some(Box::new(move |ns| rx.recv_timeout(Duration::from_nanos(ns)).is_ok()))
}

#[test]
fn finalize_reports_each_mount_and_does_not_wait_for_a_stuck_one() {
    let t0 = Instant::now();
    let clock = move || t0.elapsed().as_nanos() as u64;
    let (release, gate) = mpsc::channel::<()>();
    let stuck = Arc::new(Job { name: "stuck", res: Ok(()), gate: Some(Mutex::new(gate)), ran: AtomicBool::new(false) });
    let jobs: Vec<Arc<dyn FinalJob>> = vec![job("ok", Ok(())), stuck.clone(), job("bad", Err(EIO)), job("late", Ok(()))];
    let out = syncer::finalize_all(jobs, &thread_start, &clock, 150_000_000);
    assert!(t0.elapsed() < Duration::from_secs(5), "the stuck mount cost the limit, not forever");
    assert_eq!(out, vec![("ok".into(), Outcome::Done), ("stuck".into(), Outcome::TimedOut),
                         ("bad".into(), Outcome::Failed(EIO)), ("late".into(), Outcome::Done)]);
    assert!(!stuck.ran.load(SeqCst), "abandoned, still running");
    release.send(()).unwrap();
    let t = Instant::now();
    while !stuck.ran.load(SeqCst) && t.elapsed() < Duration::from_secs(5) { std::thread::sleep(Duration::from_millis(5)); }
    assert!(stuck.ran.load(SeqCst));
}

#[test]
fn finalize_without_a_stuck_mount_is_prompt_and_without_threads_runs_inline() {
    let t0 = Instant::now();
    let clock = move || t0.elapsed().as_nanos() as u64;
    let jobs: Vec<Arc<dyn FinalJob>> = vec![job("a", Ok(())), job("b", Err(ENOSPC))];
    let out = syncer::finalize_all(jobs, &thread_start, &clock, 5_000_000_000);
    assert_eq!(out, vec![("a".into(), Outcome::Done), ("b".into(), Outcome::Failed(ENOSPC))]);
    assert!(t0.elapsed() < Duration::from_secs(2), "no stuck mount: no waiting for the limit");
    let a = job("inline", Ok(()));
    let out = syncer::finalize_all(vec![a.clone() as Arc<dyn FinalJob>], &|_| None, &clock, 1_000_000);
    assert_eq!(out, vec![("inline".into(), Outcome::Done)]);
    assert!(a.ran.load(SeqCst));
    assert!(syncer::finalize_all(Vec::new(), &thread_start, &clock, 1).is_empty());
}
