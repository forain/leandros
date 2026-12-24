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

/// A daemon with one file, number 2. It does a request at once; the answers nobody waits for come with [`answer`].
#[derive(Default)]
struct Daemon {
    file: Mutex<Vec<u8>>,
    /// (operation, handle, offset, length, first byte)
    log: Mutex<Vec<(u32, u64, u64, usize, u8)>>,
    next: Mutex<u64>,
    replies: Mutex<HashMap<u64, Vec<u8>>>,
    late: Mutex<Vec<(u32, [u64; 2], u64, Vec<u8>)>>,
}
impl Daemon {
    fn writes(&self) -> Vec<u8> { self.log.lock().unwrap().iter().filter(|l| l.0 == WRITE).map(|l| l.4).collect() }
}
impl FuseTransport for Daemon {
    fn push(&self, msg: Vec<u8>, held: [u64; 2], how: &Wait) -> Result<u64, i32> {
        let op = u32_at(&msg, 4);
        let b = &msg[40..];
        let u = { let mut n = self.next.lock().unwrap(); *n += 2; *n };
        let (mut fh, mut off, mut len, mut byte) = (0, 0, 0, 0);
        let mut r = vec![0u8; 16];
        match op {
            OPEN => r[..8].copy_from_slice(&u.to_le_bytes()),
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
            _ => {}
        }
        self.log.lock().unwrap().push((op, fh, off, len, byte));
        if how.nowait { self.late.lock().unwrap().push((op, held, u, r)); } else { self.replies.lock().unwrap().insert(u, r); }
        Ok(u)
    }
    fn wait(&self, u: u64, _: &Wait) -> Result<Vec<u8>, Fail> { Ok(self.replies.lock().unwrap().remove(&u).unwrap()) }
    fn post(&self, _: u32, _: u64, _: &Cr, _: &[&[u8]]) {}
    fn init(&self) -> InitInfo { InitInfo { done: true, minor: 31, max_write: 1 << 17, max_pages: 32, ..InitInfo::default() } }
    fn dead(&self) -> bool { false }
}

const F: Ino = Ino(2);
fn mount(size: usize) -> (Arc<FuseFs>, Arc<Daemon>, u64) {
    let d = Arc::new(Daemon::default());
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
