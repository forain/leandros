//! `kenv` for host tests: disks in memory over an image file (the file is only read), threads instead of tasks, std locks instead
//! of the kernel's sleeping ones. Memory never runs out here and no file is mapped.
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
    }
    impl Disk {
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
        g.push(Arc::new(Disk { base, sectors: RwLock::new(BTreeMap::new()), writes: AtomicU64::new(0) }));
        g.len() - 1
    }
    /// Lay what was written to disk `dev` over `copy`, a copy of its image.
    pub fn save(dev: usize, copy: &File) -> std::io::Result<()> {
        for (s, d) in disk(dev).sectors.read().unwrap().iter() { copy.write_all_at(d, s * 512)?; }
        Ok(())
    }
    /// Write requests disk `dev` got so far.
    pub fn writes(dev: usize) -> u64 { disk(dev).writes.load(Ordering::Relaxed) }

    std::thread_local! { pub(super) static SECTIONS: core::cell::Cell<i32> = const { core::cell::Cell::new(0) }; }
    /// Sections a kill must wait for that the calling thread is in.
    pub fn sections() -> i32 { SECTIONS.with(|c| c.get()) }
}

pub fn blk_read(dev: usize, byte: u64, buf: &mut [u8]) -> bool { host::disk(dev).read(byte, buf) }
pub fn blk_has_xfs(dev: usize) -> bool { let mut b = [0u8; 512]; blk_read(dev, 0, &mut b) && &b[..4] == b"XFSB" }

pub struct FenceOwner;
pub const WRITE_FUA: u32 = 1;
pub const WRITE_PREFLUSH: u32 = 2;
pub fn blk_writable(_dev: usize) -> bool { true }
pub fn fence_owned(_dev: usize) -> FenceOwner { FenceOwner }
pub fn fence_release(_o: &FenceOwner) {}
pub fn blk_write(dev: usize, byte: u64, buf: &[u8], _flags: u32, _o: &FenceOwner) -> bool { host::disk(dev).write(byte, buf) }
pub fn blk_flush(_dev: usize) -> bool { true }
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

pub struct Pages;
impl Pages {
    pub const fn new() -> Pages { Pages }
    pub fn bind(&self, _serve: alloc::sync::Weak<dyn core::any::Any + Send + Sync>) {}
    pub fn mapped(&self, _ino: u64) -> bool { false }
    pub fn forget(&self, _ino: u64) {}
}

pub fn free_bytes() -> usize { 1 << 30 }
pub fn makedev(major: u32, minor: u32) -> u64 { (major as u64 & 0xfff) << 8 | minor as u64 & 0xff | (minor as u64 & !0xff) << 12 }
pub fn dev_major_minor(dev: u64) -> (u32, u32) { ((dev >> 8 & 0xfff) as u32, (dev & 0xff | dev >> 12 & !0xff) as u32) }

static LINE: Mutex<String> = Mutex::new(String::new());
pub fn log(s: &str) {
    let mut l = LINE.lock().unwrap();
    for c in s.chars() { if c == '\n' { std::eprintln!("{l}"); l.clear(); } else { l.push(c); } }
}
pub fn log_dec(v: u64) { LINE.lock().unwrap().push_str(&alloc::format!("{v}")); }
