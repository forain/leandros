//! `kenv` for host tests: disks in memory over an image file (the file is only read), threads instead of tasks, std locks instead
//! of the kernel's sleeping ones, `fscore`'s heap page cache instead of the kernel's. Memory never runs out here and no file is mapped.
//! A disk can keep a journal of its writes, from which a test builds what a power loss at any point leaves.
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::{Mutex, MutexGuard, PoisonError, RwLock};

/// What a test sees of the machine.
pub mod host {
    use super::*;

    pub(super) struct Disk {
        base: File,
        sectors: RwLock<BTreeMap<u64, [u8; 512]>>,
        pub(super) writes: AtomicU64,
        journal: Mutex<Option<Vec<Ev>>>,
        /// Bytes in `journal`.
        noted: AtomicU64,
    }
    /// No test needs more: a journal beyond this is a loop without an end, and must not take the machine's memory.
    const JOURNAL_MAX: u64 = 1 << 30;
    /// One request to a disk, in the order they were made.
    #[derive(Clone)]
    pub enum Ev { Write { byte: u64, data: Vec<u8>, preflush: bool, fua: bool }, Flush }
    impl Disk {
        /// A request, noted before it takes effect.
        pub(super) fn note(&self, e: impl FnOnce() -> Ev) {
            let mut g = self.journal.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(j) = g.as_mut() else { return };
            let e = e();
            let n = 64 + if let Ev::Write { data, .. } = &e { data.len() as u64 } else { 0 };
            assert!(self.noted.fetch_add(n, Ordering::Relaxed) + n <= JOURNAL_MAX, "the journal of a test disk has no end");
            j.push(e);
        }
        pub(super) fn read(&self, byte: u64, buf: &mut [u8]) -> bool {
            buf.fill(0);
            if self.base.read_at(buf, byte).is_err() { return false; }
            let g = self.sectors.read().unwrap();
            for (s, d) in g.range(byte / 512..(byte + buf.len() as u64).div_ceil(512)) {
                let at = s * 512;
                let (from, to) = (at.max(byte), (at + 512).min(byte + buf.len() as u64));
                buf[(from - byte) as usize..(to - byte) as usize].copy_from_slice(&d[(from - at) as usize..(to - at) as usize]);
            }
            true
        }
        pub(super) fn write(&self, byte: u64, buf: &[u8]) -> bool {
            if byte % 512 != 0 || buf.len() % 512 != 0 { return false; }
            self.writes.fetch_add(1, Ordering::Relaxed);
            let mut g = self.sectors.write().unwrap();
            for (i, c) in buf.chunks_exact(512).enumerate() { g.insert(byte / 512 + i as u64, c.try_into().unwrap()); }
            true
        }
    }
    static DISKS: Mutex<Vec<Arc<Disk>>> = Mutex::new(Vec::new());
    pub(super) fn disk(dev: usize) -> Arc<Disk> { DISKS.lock().unwrap()[dev].clone() }

    /// A disk with the contents of the image `base`; its number.
    pub fn add_disk(base: File) -> usize {
        let mut g = DISKS.lock().unwrap();
        g.push(Arc::new(Disk { base, sectors: RwLock::new(BTreeMap::new()), writes: AtomicU64::new(0), journal: Mutex::new(None), noted: AtomicU64::new(0) }));
        g.len() - 1
    }
    /// Nobody uses disk `dev` any more: free what was written to it, and its journal. (A copy is tens of MiB, a test makes hundreds.)
    pub fn forget(dev: usize) {
        let d = disk(dev);
        d.sectors.write().unwrap().clear();
        *d.journal.lock().unwrap() = None;
    }
    /// Lay what was written to disk `dev` over `copy`, a copy of its image.
    pub fn save(dev: usize, copy: &File) -> std::io::Result<()> {
        for (s, d) in disk(dev).sectors.read().unwrap().iter() { copy.write_all_at(d, s * 512)?; }
        Ok(())
    }
    /// Start a journal of disk `dev`; returns a new disk that stays as this one is now.
    pub fn record(dev: usize) -> usize {
        let d = disk(dev);
        *d.journal.lock().unwrap() = Some(Vec::new());
        copy(&d)
    }
    fn copy(d: &Disk) -> usize {
        let n = add_disk(d.base.try_clone().unwrap());
        *disk(n).sectors.write().unwrap() = d.sectors.read().unwrap().clone();
        n
    }
    /// How many requests the journal of disk `dev` holds.
    pub fn events(dev: usize) -> usize { disk(dev).journal.lock().unwrap().as_ref().map_or(0, |j| j.len()) }
    /// What the journal holds from request `from` on: the flushes of their own, and whether the last request is a write that
    /// flushes first and is written through, as a commit record is.
    pub fn flushes_since(dev: usize, from: usize) -> (usize, bool) {
        let d = disk(dev);
        let g = d.journal.lock().unwrap();
        let j = g.as_ref().map_or(&[][..], |j| &j[from..]);
        (j.iter().filter(|e| matches!(e, Ev::Flush)).count(), matches!(j.last(), Some(Ev::Write { preflush: true, fua: true, .. })))
    }
    /// The disk `from` (see [`record`]) after the first `cut` requests of `dev`'s journal and a power loss: what a completed flush
    /// covers is there, FUA writes too, and of every other write each sector is there when `luck` says so. The request at
    /// the cut may have landed in part.
    pub fn power_loss(dev: usize, from: usize, cut: usize, mut luck: impl FnMut() -> bool) -> usize {
        let n = copy(&disk(from));
        let (d, src) = (disk(n), disk(dev));
        let g = src.journal.lock().unwrap();
        let j = g.as_ref().unwrap();
        let safe = j[..cut].iter().rposition(|e| matches!(e, Ev::Flush | Ev::Write { preflush: true, .. })).unwrap_or(0);
        let mut s = d.sectors.write().unwrap();
        for (i, e) in j.iter().enumerate().take(cut + 1) {
            let Ev::Write { byte, data, preflush, fua } = e else { continue };
            // (a write that asks for a flush first has not landed before the flush was done, which is not known at the cut)
            if i == cut && *preflush { continue; }
            for (k, c) in data.chunks_exact(512).enumerate() {
                if i < safe || (*fua && i < cut) || luck() { s.insert(byte / 512 + k as u64, c.try_into().unwrap()); }
            }
        }
        drop(s);
        n
    }

    /// The page cache of one mount: `fscore::filemap` over a store on the heap.
    pub struct Cache { store: fscore::memstore::MemStore, maps: fscore::filemap::Mappings, fs: std::sync::OnceLock<alloc::sync::Weak<dyn fscore::Fs>> }
    impl Cache {
        /// Attach a cache of `pages` pages to `fs`. It lives as long as the caller keeps it.
        pub fn attach(fs: &Arc<dyn fscore::Fs>, pages: usize) -> Arc<Cache> {
            let c = Arc::new(Cache { store: fscore::memstore::MemStore::new(pages), maps: fscore::filemap::Mappings::new(), fs: std::sync::OnceLock::new() });
            let _ = c.fs.set(Arc::downgrade(fs));
            let any: Arc<dyn core::any::Any + Send + Sync> = c.clone();
            fs.bind_serve(Arc::downgrade(&any));
            c
        }
        pub(super) fn with<T>(&self, f: impl FnOnce(&fscore::filemap::Fm) -> T) -> Option<T> {
            let fs = self.fs.get()?.upgrade()?;
            let aops: &dyn fscore::AddressSpaceOps = &*fs;
            Some(f(&fscore::filemap::Fm { store: &self.store, aops, maps: &self.maps, sb: fscore::SbId(1), policy: fscore::WritePolicy::Back }))
        }
        pub(super) fn store(&self) -> &dyn fscore::filemap::PageStore { &self.store }
        /// read(2).
        pub fn read(&self, ino: u64, size: u64, pos: u64, buf: &mut [u8]) -> isize {
            self.with(|fm| fscore::filemap::read(fm, fscore::Ino(ino), size, pos, buf.as_mut_ptr(), buf.len())).unwrap()
        }
        /// The dirty pages of the file (None: of all) to the disk.
        pub fn write_back(&self, ino: Option<u64>) -> fscore::R<()> {
            self.with(|fm| match ino {
                Some(i) => { let k = key(i); fscore::syncer::write_back(fm, k, k, false) }
                None => fscore::syncer::write_back_all(fm, false),
            }).unwrap()
        }
        /// A store through a shared mapping, as the kernel's fault path makes it: the page is held, the file system asked, the
        /// page made dirty. False: the page left the cache meanwhile, or it does not belong to the file any more.
        pub fn store_mapped(&self, ino: u64, size: u64, pg: u64, val: u8) -> bool {
            let mut b = [0u8; 1];
            if self.read(ino, size, pg * 4096, &mut b) != 1 { return false; }
            let mut one = [0usize; 1];
            if !matches!(self.store().pin_run(key(ino), pg, &mut one), fscore::filemap::Run::Hit(_)) { return false; }
            let ok = self.fs.get().and_then(|f| f.upgrade()).is_some_and(|fs| fs.page_mkwrite(fscore::Ino(ino), pg, &fscore::Cx::root()).is_ok())
                && {
                    // SAFETY: a pinned frame of the store, a whole page.
                    unsafe { self.store().page_ptr(one[0]).write_volatile(val); }
                    self.store().mark_dirty(key(ino), pg, one[0])
                };
            self.store().unpin(&one);
            ok
        }
        pub(super) fn first_dirty(&self, ino: u64, from: u64) -> Option<u64> { self.store.first_dirty(key(ino), from) }
        /// Forget the clean pages, as reclaim does.
        pub fn drop_clean(&self, ino: u64) { self.store().invalidate_clean_range(key(ino), 0, u64::MAX); }
    }
    pub(super) fn key(ino: u64) -> u64 { fscore::fast::key_of(fscore::SbId(1), ino).unwrap() }

    /// Write requests disk `dev` got so far.
    pub fn writes(dev: usize) -> u64 { disk(dev).writes.load(Ordering::Relaxed) }

    std::thread_local! { pub(super) static SECTIONS: core::cell::Cell<i32> = const { core::cell::Cell::new(0) }; }
    /// Sections a kill must wait for that the calling thread is in.
    pub fn sections() -> i32 { SECTIONS.with(|c| c.get()) }
}

/// Whole sectors, at least one: the kernel's block layer refuses anything else (`raw_locate`).
pub fn blk_read(dev: usize, byte: u64, buf: &mut [u8]) -> bool { !buf.is_empty() && byte % 512 == 0 && buf.len() % 512 == 0 && host::disk(dev).read(byte, buf) }
pub fn blk_has_xfs(dev: usize) -> bool { let mut b = [0u8; 512]; blk_read(dev, 0, &mut b) && &b[..4] == b"XFSB" }

pub struct FenceOwner;
pub const WRITE_FUA: u32 = 1;
pub const WRITE_PREFLUSH: u32 = 2;
pub fn blk_writable(_dev: usize) -> bool { true }
pub fn fence_owned(_dev: usize) -> FenceOwner { FenceOwner }
pub fn fence_release(_o: &FenceOwner) {}
pub fn blk_write(dev: usize, byte: u64, buf: &[u8], flags: u32, _o: &FenceOwner) -> bool {
    let d = host::disk(dev);
    d.note(|| host::Ev::Write { byte, data: buf.to_vec(), preflush: flags & WRITE_PREFLUSH != 0, fua: flags & WRITE_FUA != 0 });
    d.write(byte, buf)
}
pub fn blk_flush(dev: usize) -> bool { host::disk(dev).note(|| host::Ev::Flush); true }
pub fn realtime() -> (i64, u32) {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    (d.as_secs() as i64, d.subsec_nanos())
}

/// A lock that stays usable after a panic: the panic of the one thread is the test's failure, not those of all others.
pub struct TxMutex<T>(Mutex<T>);
impl<T> TxMutex<T> {
    pub fn new(v: T) -> TxMutex<T> { TxMutex(Mutex::new(v)) }
    pub fn lock(&self) -> MutexGuard<'_, T> { self.0.lock().unwrap_or_else(PoisonError::into_inner) }
}
pub fn must_finish(on: bool) { host::SECTIONS.with(|c| c.set(c.get() + if on { 1 } else { -1 })) }

pub struct NoPool;
pub struct NoScope<'a>(core::marker::PhantomData<&'a NoPool>);
pub fn nopool_new(_blocks: usize) -> Option<NoPool> { Some(NoPool) }
pub fn nopool_refill(_p: &NoPool) -> bool { true }
pub fn nopool_coalesce(_p: &NoPool, ms: u64) -> u64 { ms.max(1) * 1_000_000 }
pub fn noscope<'a>(_p: &'a NoPool, _min: usize, _min_hi: usize) -> Option<NoScope<'a>> { Some(NoScope(core::marker::PhantomData)) }
pub fn noscope_taken(_s: &NoScope<'_>) -> usize { 0 }
pub fn in_noscope() -> bool { false }
pub fn can_noscope() -> bool { true }
pub fn has_nofail() -> bool { true }
pub fn nosleep_is_exit() -> bool { false }
pub fn nosleep_reason() -> &'static str { "host" }

/// The pages of a [`host::Cache`]; without one nothing is cached and nothing can be written.
pub struct Pages(std::sync::OnceLock<alloc::sync::Weak<dyn core::any::Any + Send + Sync>>);
impl Pages {
    pub const fn new() -> Pages { Pages(std::sync::OnceLock::new()) }
    pub fn bind(&self, serve: alloc::sync::Weak<dyn core::any::Any + Send + Sync>) { let _ = self.0.set(serve); }
    fn cache(&self) -> Option<Arc<host::Cache>> { self.0.get()?.upgrade()?.downcast::<host::Cache>().ok() }
    pub fn mapped(&self, _ino: u64) -> bool { false }
    pub fn forget(&self, ino: u64) { if let Some(c) = self.cache() { c.store().drop_file(host::key(ino)); } }
    pub fn dirty(&self, ino: u64) -> bool { self.cache().is_some_and(|c| c.store().dirty_in(host::key(ino), host::key(ino)) != 0) }
    pub fn still_dirty(&self, ino: u64, pg: u64, va: usize) -> bool { self.cache().is_some_and(|c| c.store().still_dirty(host::key(ino), pg, va)) }
    pub fn first_dirty(&self, ino: u64, from: u64) -> Option<u64> { self.cache()?.first_dirty(ino, from) }
    pub fn redirty(&self, ino: u64, pg: u64) -> bool {
        self.cache().is_some_and(|c| {
            let mut one = [0usize; 1];
            if !matches!(c.store().pin_run(host::key(ino), pg, &mut one), fscore::filemap::Run::Hit(_)) { return false; }
            let ok = c.store().mark_dirty(host::key(ino), pg, one[0]);
            c.store().unpin(&one);
            ok
        })
    }
    pub fn write(&self, ino: u64, cx: &fscore::Cx, size: u64, pos: u64, src: *const u8, len: usize) -> isize {
        self.cache().and_then(|c| c.with(|fm| fscore::filemap::write(fm, fscore::Ino(ino), cx, size, pos, src, len))).unwrap_or(-5)
    }
    pub fn resize(&self, ino: u64, old: u64, new: u64) {
        let (Some(c), k) = (self.cache(), host::key(ino)) else { return };
        if new < old { c.store().truncate(k, new); } else if new > old { c.store().extend(k, old, new); c.store().note_size(k, new); }
    }
    pub fn drop_range(&self, ino: u64, first: u64, last: u64) { if let Some(c) = self.cache() { c.store().invalidate_range(host::key(ino), first, last); } }
    pub fn write_back(&self, ino: u64) -> bool { self.cache().is_some_and(|c| c.write_back(Some(ino)).is_ok()) }
}
pub fn killed() -> bool { false }

pub fn free_bytes() -> usize { 1 << 30 }
pub fn makedev(major: u32, minor: u32) -> u64 { (major as u64 & 0xfff) << 8 | minor as u64 & 0xff | (minor as u64 & !0xff) << 12 }
pub fn dev_major_minor(dev: u64) -> (u32, u32) { ((dev >> 8 & 0xfff) as u32, (dev & 0xff | dev >> 12 & !0xff) as u32) }

static LINE: Mutex<String> = Mutex::new(String::new());
pub fn log(s: &str) {
    let mut l = LINE.lock().unwrap();
    for c in s.chars() { if c == '\n' { std::eprintln!("{l}"); l.clear(); } else { l.push(c); } }
}
pub fn log_dec(v: u64) { LINE.lock().unwrap().push_str(&alloc::format!("{v}")); }
