//! Write-back against a daemon in this process: what it is sent, and in which order.
use crate::fs::{FuseCfg, FuseFs};
use crate::kenv::KSTORE;
use crate::proto::*;
use crate::transport::{Fail, FuseTransport, InitInfo, Wait};
use crate::Cr;
use alloc::sync::Arc;
use alloc::vec::Vec;
use alloc::{boxed::Box, vec};
use fscore::filemap::{PageStore, Run, PG};
use fscore::*;
use std::collections::HashMap;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Mutex;

std::thread_local! { static RELAYED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
fn p32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_le_bytes()); }
fn p64(b: &mut [u8], o: usize, v: u64) { b[o..o + 8].copy_from_slice(&v.to_le_bytes()); }

/// A daemon with one file, number 2. It does a request at once; the answers nobody waits for come with [`answer`].
#[derive(Default)]
struct Daemon {
    file: Mutex<Vec<u8>>,
    /// (operation, handle, offset, length, first byte)
    log: Mutex<Vec<(u32, u64, u64, usize, u8)>>,
    next: Mutex<u64>,
    replies: Mutex<HashMap<u64, (u32, Vec<u8>)>>,
    late: Mutex<Vec<(u32, [u64; 2], u64, Vec<u8>)>>,
    /// Of INIT.
    flags: u32,
    /// Runs once when the daemon has done this operation and its answer is on the way.
    then: Mutex<Option<(u32, Box<dyn FnOnce() + Send>)>>,
    /// The caller of the next such request is killed: this has what the daemon still has to do for it.
    leave: Mutex<Option<u32>>,
    /// (operation, mode, umask) of the requests to make a file.
    made: Mutex<Vec<(u32, u32, u32)>>,
    left: Mutex<Option<(Vec<u8>, [u64; 2], u64)>>,
    /// The answer to a WRITE of a write(2) comes when the next one has been sent.
    relay: std::sync::atomic::AtomicBool,
    asked: std::sync::atomic::AtomicU64,
}
impl Daemon {
    fn writes(&self) -> Vec<u8> { self.log.lock().unwrap().iter().filter(|l| l.0 == WRITE).map(|l| l.4).collect() }
}
impl FuseTransport for Daemon {
    fn push(&self, msg: Vec<u8>, held: [u64; 2], how: &Wait) -> Result<u64, i32> {
        let u = { let mut n = self.next.lock().unwrap(); *n += 2; *n };
        if self.leave.lock().unwrap().take_if(|op| *op == u32_at(&msg, 4)).is_some() {
            *self.left.lock().unwrap() = Some((msg, held, u));
            return Ok(u);
        }
        let (op, r) = self.serve(&msg);
        if op == WRITE && u32_at(&msg, 60) == 0 { self.asked.fetch_add(1, SeqCst); }
        if how.nowait { self.late.lock().unwrap().push((op, held, u, r)); } else { self.replies.lock().unwrap().insert(u, (op, r)); }
        Ok(u)
    }
    fn wait(&self, u: u64, _: &Wait) -> Result<Vec<u8>, Fail> {
        let Some((op, r)) = self.replies.lock().unwrap().remove(&u) else { return Err(Fail { err: -4, left: true }) };
        if op == WRITE && RELAYED.get() {
            let n = self.asked.load(SeqCst);
            let end = std::time::Instant::now() + std::time::Duration::from_millis(20);
            while self.relay.load(SeqCst) && self.asked.load(SeqCst) == n && std::time::Instant::now() < end { std::thread::yield_now(); }
        }
        let f = self.then.lock().unwrap().take_if(|t| t.0 == op);
        if let Some((_, f)) = f { f(); }
        Ok(r)
    }
    fn post(&self, _: u32, _: u64, _: &Cr, _: &[&[u8]]) {}
    fn init(&self) -> InitInfo { InitInfo { done: true, minor: 31, max_write: 1 << 17, max_pages: 32, flags: self.flags, ..InitInfo::default() } }
    fn dead(&self) -> bool { false }
}
impl Daemon {
    fn serve(&self, msg: &[u8]) -> (u32, Vec<u8>) {
        let op = u32_at(msg, 4);
        let b = &msg[40..];
        let (mut fh, mut off, mut len, mut byte) = (0, 0, 0, 0);
        let mut r = vec![0u8; 16];
        match op {
            OPEN => {
                r[..8].copy_from_slice(&(*self.next.lock().unwrap()).to_le_bytes());
                if u32_at(b, 0) & 0o1000 != 0 { self.file.lock().unwrap().clear(); }
            }
            SETATTR => {
                let mut f = self.file.lock().unwrap();
                if u32_at(b, 0) & 8 != 0 { f.resize(u64_at(b, 16) as usize, 0); }
                r = vec![0; 104];
                p64(&mut r, 16, F.0);
                p64(&mut r, 24, f.len() as u64);
                p32(&mut r, 76, 0o100644);
                p32(&mut r, 80, 1);
            }
            FALLOCATE => r.clear(),
            READ => {
                (fh, off, len) = (u64_at(b, 0), u64_at(b, 8), u32_at(b, 16) as usize);
                let f = self.file.lock().unwrap();
                r = f[f.len().min(off as usize)..f.len().min(off as usize + len)].to_vec();
            }
            WRITE => {
                (fh, off, len) = (u64_at(b, 0), u64_at(b, 8), u32_at(b, 16) as usize);
                byte = b[40];
                let mut f = self.file.lock().unwrap();
                let end = off as usize + len;
                if f.len() < end { f.resize(end, 0); }
                f[off as usize..end].copy_from_slice(&b[40..40 + len]);
                r[..4].copy_from_slice(&(len as u32).to_le_bytes());
            }
            RELEASE => fh = u64_at(b, 0),
            MKDIR => self.made.lock().unwrap().push((op, u32_at(b, 0), u32_at(b, 4))),
            MKNOD => self.made.lock().unwrap().push((op, u32_at(b, 0), u32_at(b, 8))),
            CREATE => self.made.lock().unwrap().push((op, u32_at(b, 4), u32_at(b, 8))),
            _ => {}
        }
        self.log.lock().unwrap().push((op, fh, off, len, byte));
        (op, r)
    }
}

const F: Ino = Ino(2);
fn mount(size: usize) -> (Arc<FuseFs>, Arc<Daemon>, u64) { mount_with(size, 0) }
fn mount_with(size: usize, flags: u32) -> (Arc<FuseFs>, Arc<Daemon>, u64) {
    let d = Arc::new(Daemon { flags, ..Daemon::default() });
    d.file.lock().unwrap().resize(size, 0);
    let fs = Arc::new(FuseFs::new(d.clone(), FuseCfg { default_perms: false, readdirplus: false, owner: None }));
    fs.know_file(F.0);
    fs.sv.size.store(size as u64, SeqCst);
    let key = fscore::fast::key_of(fs.sv.sb_id().unwrap(), F.0).unwrap();
    (fs, d, key)
}
fn answer(fs: &FuseFs, d: &Daemon) {
    loop {
        let v = std::mem::take(&mut *d.late.lock().unwrap());
        if v.is_empty() { return; }
        for (op, held, u, r) in v { fs.answered(op, held, u, Ok(&r)); }
    }
}
fn open(fs: &FuseFs) -> Fh { fs.open(F, 2, &Cx::root()).unwrap().0 }
fn close(fs: &FuseFs, fh: Fh) { fs.flush(F, fh).unwrap(); fs.release(F, fh); }
/// A store through a shared mapping: the fault brings the page in and marks it dirty.
fn store(fs: &FuseFs, key: u64, fh: Fh, pg: u64, v: u8) {
    let mut b = [0u8; 1];
    assert_eq!(fs.read_file(F, fh, pg * PG as u64, b.as_mut_ptr(), 1, &Cx::root()), Ok(1));
    let mut f = [0usize; 1];
    assert!(matches!(KSTORE.pin_run(key, pg, &mut f), Run::Hit(1)));
    assert!(KSTORE.mark_dirty(key, pg, f[0]));
    unsafe { KSTORE.page_ptr(f[0]).write(v); }
    KSTORE.unpin(&f);
}
fn hook(key: u64, f: impl FnOnce() + Send + 'static) { KSTORE.after_live.lock().push((key, Box::new(f))); }

/// A daemon that asked for FUSE_DONT_MASK gets the mode as the caller gave it and takes the umask off itself; fuse-overlayfs ends
/// when that is not offered.
#[test]
fn the_umask_is_left_to_a_daemon_that_asks_for_it() {
    assert!(WANT_FLAGS & F_DONT_MASK != 0);
    for (flags, dir, file) in [(0, 0o755, 0o644), (F_DONT_MASK, 0o777, 0o666)] {
        let (fs, d, _) = mount_with(0, flags);
        let mask = 0o022 << 16;
        // (The answers of this daemon are none; what it was sent counts.)
        let _ = fs.create(Ino(1), b"d", NewNode::Dir, 0o777 | mask, &Cx::root());
        let _ = fs.create(Ino(1), b"n", NewNode::Reg, 0o666 | mask, &Cx::root());
        let _ = fs.create_open(Ino(1), b"c", 0o666 | mask, 2, &Cx::root());
        assert_eq!(*d.made.lock().unwrap(), [(MKDIR, dir, 0o022), (MKNOD, S_IFREG | file, 0o022), (CREATE, S_IFREG | file, 0o022)]);
    }
}

/// drop_caches has taken a dirty page. Before it sends it, the file is closed, opened again (which drops the page), written,
/// closed and opened once more: the older bytes may not reach the daemon after the newer ones.
#[test]
fn an_older_write_does_not_overtake_a_newer_one() {
    let (fs, d, key) = mount(3 * PG);
    let fh = open(&fs);
    store(&fs, key, fh, 1, 1);
    let (fs2, d2) = (fs.clone(), d.clone());
    hook(key, move || {
        close(&fs2, fh);
        answer(&fs2, &d2);
        assert_eq!(d2.writes(), [1]);
        let fh = open(&fs2);
        store(&fs2, key, fh, 1, 2);
        close(&fs2, fh);
        // (without a handle to write through, the older write would fail)
        open(&fs2);
    });
    fs.drop_caches(3);
    answer(&fs, &d);
    assert!(KSTORE.after_live.lock().iter().all(|h| h.0 != key));
    assert_eq!(d.writes(), [1, 2]);
    assert_eq!(d.file.lock().unwrap()[PG], 2);
}

/// Between the last look at the page and the WRITE nobody else writes these bytes, and the handle stays.
#[test]
fn a_write_that_is_about_to_go_out_holds_up_the_others() {
    let (fs, d, key) = mount(3 * PG);
    let (fh, other) = (open(&fs), open(&fs));
    store(&fs, key, fh, 1, 1);
    let (fs2, d2) = (fs.clone(), d.clone());
    let t = Arc::new(Mutex::new(None));
    let t2 = t.clone();
    // (the last one runs first)
    hook(key, move || {
        *t2.lock().unwrap() = Some(std::thread::spawn({ let fs = fs2.clone(); move || { store(&fs, key, other, 1, 2); fs.flush(F, other).unwrap(); } }));
        fs2.release(F, fh);
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(d2.log.lock().unwrap().iter().all(|l| l.0 != WRITE && l.0 != RELEASE));
    });
    hook(key, || {});
    fs.drop_caches(3);
    let t = t.lock().unwrap().take().unwrap();
    while !t.is_finished() { answer(&fs, &d); std::thread::yield_now(); }
    t.join().unwrap();
    answer(&fs, &d);
    assert_eq!(d.file.lock().unwrap()[PG], 2);
    assert_eq!(KSTORE.dirty_in(key, key), 0);
    let log = d.log.lock().unwrap();
    let at = |op: u32| log.iter().position(|l| l.0 == op && l.1 == fh.0);
    assert!(at(WRITE).unwrap() < at(RELEASE).unwrap());
}

/// Cut in the middle of the page after it was taken: only what is left goes out.
#[test]
fn a_page_cut_meanwhile_is_written_up_to_the_new_end() {
    let (fs, d, key) = mount(2 * PG);
    let fh = open(&fs);
    store(&fs, key, fh, 0, 7);
    store(&fs, key, fh, 1, 8);
    hook(key, move || KSTORE.truncate(key, 100));
    hook(key, || {});
    fs.drop_caches(3);
    answer(&fs, &d);
    let w: Vec<_> = d.log.lock().unwrap().iter().filter(|l| l.0 == WRITE).map(|l| (l.2, l.3, l.4)).collect();
    assert_eq!(w, [(0, 100, 7)]);
}

/// Pages side by side go in one WRITE, others in one each; nothing stays dirty.
#[test]
fn neighbours_share_a_write() {
    let (fs, d, key) = mount(8 * PG);
    let fh = open(&fs);
    for pg in [0, 1, 2, 5, 7] { store(&fs, key, fh, pg, 10 + pg as u8); }
    fs.fsync(F, fh, false).unwrap();
    let w: Vec<_> = d.log.lock().unwrap().iter().filter(|l| l.0 == WRITE).map(|l| (l.2 / PG as u64, l.3 / PG)).collect();
    assert_eq!(w, [(0, 3), (5, 1), (7, 1)]);
    assert_eq!(KSTORE.dirty_in(key, key), 0);
}

fn write(fs: &FuseFs, fh: Fh, off: u64, d: &[u8]) -> R<usize> { fs.write_file(F, fh, off, d.as_ptr(), d.len(), &Cx::root()) }
/// Everybody else writes back while the daemon's answer to `op` is on the way.
fn while_answering(fs: &Arc<FuseFs>, d: &Daemon, op: u32, f: impl FnOnce(&FuseFs) + Send + 'static) {
    let fs = fs.clone();
    *d.then.lock().unwrap() = Some((op, Box::new(move || { f(&fs); let _ = fs.sync_fs(false); fs.drop_caches(1); })));
}

/// A mapping has dirtied the page that a write(2) without writeback cache goes to. Written back before the cached page has the
/// bytes of the write(2), the page would undo it.
#[test]
fn a_dirty_page_does_not_undo_a_write_through() {
    let (fs, d, key) = mount(3 * PG);
    let fh = open(&fs);
    store(&fs, key, fh, 1, 1);
    while_answering(&fs, &d, WRITE, |_| {});
    assert_eq!(write(&fs, fh, PG as u64 + 5, b"new"), Ok(3));
    assert!(d.then.lock().unwrap().is_none());
    answer(&fs, &d);
    fs.fsync(F, fh, false).unwrap();
    answer(&fs, &d);
    let f = d.file.lock().unwrap();
    assert_eq!((f[PG], &f[PG + 5..PG + 8]), (1, &b"new"[..]));
}

/// The writer is killed while the daemon works on its WRITE: a newer one waits, and the cache does not keep the old bytes.
#[test]
fn a_newer_write_waits_for_that_of_a_killed_writer() {
    let (fs, d, _) = mount(2 * PG);
    let fh = open(&fs);
    let mut b = [0u8; 3];
    assert_eq!(fs.read_file(F, fh, 0, b.as_mut_ptr(), 3, &Cx::root()), Ok(3));
    *d.leave.lock().unwrap() = Some(WRITE);
    assert_eq!(write(&fs, fh, 0, b"old"), Err(Errno(4)));
    let t = std::thread::spawn({ let fs = fs.clone(); move || write(&fs, fh, 1, b"new") });
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(d.writes(), []);
    let (msg, held, u) = d.left.lock().unwrap().take().unwrap();
    let (op, r) = d.serve(&msg);
    fs.answered(op, held, u, Ok(&r));
    assert_eq!(t.join().unwrap(), Ok(3));
    assert_eq!(d.file.lock().unwrap()[..4], *b"onew");
    assert_eq!(fs.read_file(F, fh, 0, b.as_mut_ptr(), 3, &Cx::root()), Ok(3));
    assert_eq!(b, *b"one");
}

/// A page that a mapping dirties while the daemon truncates the file is not written behind the new end.
#[test]
fn a_store_during_a_truncate_does_not_bring_the_old_size_back() {
    let (fs, d, key) = mount(3 * PG);
    let fh = open(&fs);
    store(&fs, key, fh, 1, 1);
    while_answering(&fs, &d, SETATTR, move |fs| { store(fs, key, fh, 1, 2); store(fs, key, fh, 0, 3); });
    fs.setattr(F, &SetAttr { mask: sa::SIZE, size: 100, ..SetAttr::default() }, &Cx::root()).unwrap();
    assert!(d.then.lock().unwrap().is_none());
    answer(&fs, &d);
    fs.fsync(F, fh, false).unwrap();
    answer(&fs, &d);
    // What is left of the file has its store.
    let f = d.file.lock().unwrap();
    assert_eq!((f.len(), f[0]), (100, 3));
    assert_eq!(KSTORE.dirty_in(key, key), 0);
}

/// The same for an open with O_TRUNC that the daemon does. (Without a writeback cache Linux does not stop the others.)
#[test]
fn a_store_during_an_open_that_truncates_is_cut_off() {
    for flags in [F_ATOMIC_O_TRUNC, F_ATOMIC_O_TRUNC | F_WRITEBACK_CACHE] {
        let (fs, d, key) = mount_with(3 * PG, flags);
        let fh = open(&fs);
        store(&fs, key, fh, 1, 1);
        if flags & F_WRITEBACK_CACHE != 0 {
            while_answering(&fs, &d, OPEN, move |fs| store(fs, key, fh, 1, 2));
        } else {
            let fs = fs.clone();
            *d.then.lock().unwrap() = Some((OPEN, Box::new(move || store(&fs, key, fh, 1, 2))));
        }
        fs.open(F, 0o1002, &Cx::root()).unwrap();
        assert!(d.then.lock().unwrap().is_none());
        answer(&fs, &d);
        fs.fsync(F, fh, false).unwrap();
        answer(&fs, &d);
        assert_eq!(d.file.lock().unwrap().len(), 0, "{flags:x}");
    }
}

/// Runs `f`, which must end although the WRITEs of others never do.
fn ends(what: &str, f: impl FnOnce() + Send + 'static) {
    let t = std::thread::spawn(f);
    let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !t.is_finished() { assert!(std::time::Instant::now() < end, "{what} still waits"); std::thread::yield_now(); }
    t.join().unwrap();
}

/// Writers beside each other leave no moment without a WRITE of the file on its way: here each one's answer comes only when the
/// next has sent its own. Two of them write to the page that the flush is about.
#[test]
fn a_flush_ends_while_others_go_on_writing() {
    let (fs, d, key) = mount(64 * PG);
    let fh = open(&fs);
    d.relay.store(true, SeqCst);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let w = [1u64, 1, 8, 9].map(|pg| std::thread::spawn({
        let (fs, stop) = (fs.clone(), stop.clone());
        move || { RELAYED.set(true); let mut n = 0; while !stop.load(SeqCst) { assert_eq!(write(&fs, fh, pg * PG as u64 + 64 + n % 64, b"x"), Ok(1)); n += 1; } }
    }));
    while d.asked.load(SeqCst) < 10 { std::thread::yield_now(); }
    let (fs2, d2) = (fs.clone(), d.clone());
    ends("a flush", move || {
        for i in 0..5 {
            store(&fs2, key, fh, 1, 1 + i);
            fs2.fsync(F, fh, false).unwrap();
            assert_eq!(d2.file.lock().unwrap()[PG], 1 + i);
            fs2.flush(F, fh).unwrap();
            let other = open(&fs2);
            close(&fs2, other);
        }
    });
    // (a truncate stops them, and they go on after it)
    let fs2 = fs.clone();
    ends("a truncate", move || { fs2.setattr(F, &SetAttr { mask: sa::SIZE, size: 60 * PG as u64, ..SetAttr::default() }, &Cx::root()).unwrap(); });
    d.relay.store(false, SeqCst);
    stop.store(true, SeqCst);
    for t in w { t.join().unwrap(); }
}

/// The daemon never answers the WRITE of a killed writer. Nothing of the file is dirty, so a sync has nothing to wait for; what goes to
/// the same bytes waits.
#[test]
fn a_sync_does_not_wait_for_a_killed_writer() {
    let (fs, d, key) = mount(4 * PG);
    let fh = open(&fs);
    store(&fs, key, fh, 2, 1);
    *d.leave.lock().unwrap() = Some(WRITE);
    assert_eq!(write(&fs, fh, 0, b"old"), Err(Errno(4)));
    let fs2 = fs.clone();
    ends("a sync", move || {
        fs2.sync_fs(true).unwrap();
        fs2.fsync(F, fh, false).unwrap();
        fs2.sync_fs(true).unwrap();
        fs2.fallocate_fh(F, fh, 3, 2 * PG as u64, PG as u64, &Cx::root()).unwrap();
    });
    assert_eq!(d.writes(), [1]);
    let t = std::thread::spawn({ let fs = fs.clone(); move || fs.fallocate_fh(F, fh, 3, 0, PG as u64, &Cx::root()) });
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(!t.is_finished());
    let (msg, held, u) = d.left.lock().unwrap().take().unwrap();
    let (op, r) = d.serve(&msg);
    fs.answered(op, held, u, Ok(&r));
    t.join().unwrap().unwrap();
    let log = d.log.lock().unwrap();
    assert_eq!(log.iter().map(|l| l.0).filter(|o| matches!(*o, WRITE | FALLOCATE)).collect::<Vec<_>>(), [WRITE, FALLOCATE, WRITE, FALLOCATE]);
}
