//! Lane xfslogstream: the log path (log_force, ail_push, evict_clean) allocates no block that grows with the size of the
//! checkpoint, the AIL or the cache. A counting allocator measures the largest single allocation and the peak of live
//! bytes made inside each call, for a CIL of thousands of items, an AIL of thousands and a cache at its limit.
//! And write-back of a long run of pages gets on when the allocator refuses every large block.
//! Needs XFS_SAFE_IMG (first path); nothing is written to it. LOGMEM_PRINT=1 prints the numbers.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fs::File;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use xfs_log::ops_ns::*;
use xfs_log::*;

mod common;
use common::nsmodel::*;
use common::sim::*;

struct Meter;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static BIG: AtomicUsize = AtomicUsize::new(0);
/// While armed: requests above this many bytes fail.
static REFUSE: AtomicUsize = AtomicUsize::new(usize::MAX);
static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
}

fn armed() -> bool {
    ARMED.try_with(|a| a.get()).unwrap_or(false)
}
fn add(n: usize) {
    if armed() {
        BIG.fetch_max(n, SeqCst);
        let l = LIVE.fetch_add(n, SeqCst) + n;
        PEAK.fetch_max(l, SeqCst);
    }
}
fn sub(n: usize) {
    if armed() {
        let _ = LIVE.fetch_update(SeqCst, SeqCst, |l| Some(l.saturating_sub(n)));
    }
}

unsafe impl GlobalAlloc for Meter {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if armed() && l.size() > REFUSE.load(SeqCst) {
            return std::ptr::null_mut();
        }
        add(l.size());
        System.alloc(l)
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        add(l.size());
        System.alloc_zeroed(l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        if armed() && n > REFUSE.load(SeqCst) {
            return std::ptr::null_mut();
        }
        add(n);
        sub(l.size());
        System.realloc(p, l, n)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        sub(l.size());
        System.dealloc(p, l)
    }
}
#[global_allocator]
static A: Meter = Meter;

/// The simulated device keeps a copy of every write for the crash tests: that copy is the test's, not the library's.
struct Quiet(SimDev);
fn unmetered<R>(f: impl FnOnce() -> R) -> R {
    let was = ARMED.with(|a| a.replace(false));
    let r = f();
    ARMED.with(|a| a.set(was));
    r
}
impl BlockDev for Quiet {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        unmetered(|| self.0.read(daddr, buf))
    }
}
impl LogDev for Quiet {
    fn write(&mut self, daddr: u64, data: &[u8], pre: bool, fua: bool) -> Result<()> {
        unmetered(|| self.0.write(daddr, data, pre, fua))
    }
    fn flush(&mut self) -> Result<()> {
        unmetered(|| self.0.flush())
    }
}

const NOW: (i64, u32) = (1_700_000_000, 5);

/// (largest single allocation, peak live bytes) made while `f` runs.
fn measure<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
    LIVE.store(0, SeqCst);
    PEAK.store(0, SeqCst);
    BIG.store(0, SeqCst);
    ARMED.with(|a| a.set(true));
    let r = f();
    ARMED.with(|a| a.set(false));
    (r, BIG.load(SeqCst), PEAK.load(SeqCst))
}

#[test]
fn log_path_allocations_are_bounded() {
    let Some(path) = std::env::var("XFS_SAFE_IMG").ok().map(|p| p.split(':').next().unwrap().to_string()) else {
        eprintln!("SKIP: XFS_SAFE_IMG not set");
        return;
    };
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let f = File::open(&path).unwrap();
    let sb = open_sb(&f);
    let mut xl = XLog::open(Quiet(SimDev::new(f)), sb).expect("open log");
    xl.cache_max = 0; // the test evicts by hand
    let root = xl.sb.rootino;
    let mut lim = 0usize;
    let print = std::env::var("LOGMEM_PRINT").is_ok();
    for round in 0..2 {
        // thousands of changed items: one directory per 200 files, so every create logs an inode, a dir block and an AG header
        let nfiles = if round == 0 { 1500 } else { 3000 };
        let d = mkdir(&mut xl, &CFG, root, format!("lm{round}").as_bytes(), 0o755, &CR, None, NOW).unwrap();
        let sub: Vec<u64> = (0..nfiles / 200 + 1).map(|k| mkdir(&mut xl, &CFG, d, format!("s{k}").as_bytes(), 0o755, &CR, None, NOW).unwrap()).collect();
        for k in 0..nfiles {
            create_file(&mut xl, &CFG, sub[k / 200], format!("file-{k:05}").as_bytes(), 0o644, &CR, None, NOW).unwrap();
        }
        let (r, big, peak) = measure(|| xl.log_force());
        r.unwrap();
        if print {
            println!("LOGMEM round={round} files={nfiles} log_force: largest={big} peak={peak}");
        }
        lim = lim.max(big);
        assert!(big <= 32768, "log_force allocated one block of {big} bytes for {nfiles} files");
        let (r, big, peak) = measure(|| xl.ail_push_all());
        r.unwrap();
        if print {
            println!("LOGMEM round={round} ail_push_all: largest={big} peak={peak}");
        }
        lim = lim.max(big);
        assert!(big <= 32768, "ail_push allocated one block of {big} bytes for {nfiles} files");
        let (gone, big, peak) = measure(|| xl.evict_clean(0));
        if print {
            println!("LOGMEM round={round} evict_clean({gone} gone): largest={big} peak={peak}");
        }
        lim = lim.max(big);
        assert!(big <= 32768, "evict_clean allocated one block of {big} bytes");
    }
    if print {
        println!("LOGMEM largest over the log path: {lim}");
    }
}

/// 2000 pages in one extent, and no block above 32 KiB to be had: the data still goes to the device, in pieces.
#[test]
fn writeback_gets_on_without_large_blocks() {
    let Some(path) = std::env::var("XFS_SAFE_IMG").ok().map(|p| p.split(':').next().unwrap().to_string()) else {
        eprintln!("SKIP: XFS_SAFE_IMG not set");
        return;
    };
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let f = File::open(&path).unwrap();
    let sb = open_sb(&f);
    let root = sb.rootino;
    for refuse in [usize::MAX, 32768] {
        let mut xl = XLog::open(Quiet(SimDev::new(f.try_clone().unwrap())), sb.clone()).expect("open log");
        let mut io = xfs_log::ops_data::DataIo::new(&xl);
        let ino = create_file(&mut xl, &CFG, root, b"wbmem", 0o644, &CR, None, NOW).unwrap();
        let data: Vec<u8> = (0..2000 * io.bs).map(|i| (i / 7 % 251) as u8).collect();
        assert_eq!(io.write(&mut xl, ino, 0, &data).unwrap(), data.len());
        REFUSE.store(refuse, SeqCst);
        let (r, big, _) = measure(|| io.fsync(&mut xl, ino, false));
        REFUSE.store(usize::MAX, SeqCst);
        r.unwrap();
        assert!(big <= refuse);
        // what the device holds, through a new cache
        let mut fresh = xfs_log::ops_data::DataIo::new(&xl);
        assert!(fresh.read(&xl, ino, 0, data.len()).unwrap() == data, "refuse {refuse}");
    }
}
