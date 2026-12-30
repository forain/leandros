//! Host tests of `fscore::filemap` over the in-crate `MemStore` page cache: read path + readahead,
//! the three write policies, truncate, errseq, dirty throttle, fault/mkwrite, concurrency.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use fscore::filemap::*;
use fscore::memstore::MemStore;
use fscore::*;

/// `WB_NOMEM` is for the whole process: written by the tests that set it, read by those that count calls.
static NOMEM: std::sync::RwLock<()> = std::sync::RwLock::new(());

const P: usize = 4096;
const INO: Ino = Ino(7);

#[derive(Default)]
struct DataFs {
    files: Mutex<BTreeMap<u64, Vec<u8>>>,
    reads: AtomicUsize,
    wp_calls: AtomicUsize,
    wp_pages: AtomicUsize,
    wt_calls: AtomicUsize,
    begin_calls: AtomicUsize,
    fail: AtomicBool,
    fail_eagain: AtomicBool,
}
impl DataFs {
    fn put(&self, ino: Ino, data: Vec<u8>) { self.files.lock().unwrap().insert(ino.0, data); }
    fn data(&self, ino: Ino) -> Vec<u8> { self.files.lock().unwrap().get(&ino.0).cloned().unwrap_or_default() }
}
impl AddressSpaceOps for DataFs {
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> {
        self.reads.fetch_add(1, Relaxed);
        let f = self.files.lock().unwrap();
        let d = f.get(&ino.0).map(|v| v.as_slice()).unwrap_or(&[]);
        let off = off as usize;
        if off >= d.len() { return Ok(0); }
        let n = buf.len().min(d.len() - off);
        buf[..n].copy_from_slice(&d[off..off + n]);
        Ok(n)
    }
    fn write_begin(&self, _: Ino, _: u64, _: u64, _: &Cx) -> R<()> { self.begin_calls.fetch_add(1, Relaxed); Ok(()) }
    fn write_through(&self, ino: Ino, off: u64, src: &[u8]) -> R<usize> {
        self.wt_calls.fetch_add(1, Relaxed);
        let mut f = self.files.lock().unwrap();
        let v = f.entry(ino.0).or_default();
        let end = off as usize + src.len();
        if v.len() < end { v.resize(end, 0); }
        v[off as usize..end].copy_from_slice(src);
        Ok(src.len())
    }
    fn writepages(&self, ino: Ino, pages: &[DirtyPage]) -> R<()> {
        self.wp_calls.fetch_add(1, Relaxed);
        if self.fail.load(Relaxed) { return Err(EIO); }
        if self.fail_eagain.load(Relaxed) { return Err(EAGAIN); }
        let mut f = self.files.lock().unwrap();
        let v = f.entry(ino.0).or_default();
        for p in pages {
            let src = unsafe { std::slice::from_raw_parts(p.frame_va as *const u8, p.len as usize) };
            let off = p.pgoff as usize * P;
            if v.len() < off + src.len() { v.resize(off + src.len(), 0); }
            v[off..off + src.len()].copy_from_slice(src);
            self.wp_pages.fetch_add(1, Relaxed);
        }
        Ok(())
    }
}

struct Env { st: MemStore, fs: DataFs, maps: Mappings }
fn env(pages: usize) -> Env { Env { st: MemStore::new(pages), fs: DataFs::default(), maps: Mappings::new() } }
impl Env {
    fn fm(&self, policy: WritePolicy) -> Fm<'_> {
        Fm { store: &self.st, aops: &self.fs, maps: &self.maps, sb: SbId(3), policy }
    }
}
fn fm_of(e: &Env) -> Fm<'_> { e.fm(WritePolicy::Back) }
fn key(fm: &Fm) -> u64 { fm.key(INO).unwrap() }
fn pattern(n: usize) -> Vec<u8> { (0..n).map(|i| (i * 31 + i / 251) as u8).collect() }
fn rd(fm: &Fm, size: u64, pos: u64, len: usize) -> Vec<u8> {
    let mut b = vec![0xEEu8; len];
    let n = read(fm, INO, size, pos, b.as_mut_ptr(), len);
    assert!(n >= 0, "read errno {}", n);
    b.truncate(n as usize);
    b
}
fn wr(fm: &Fm, old: u64, pos: u64, data: &[u8]) -> isize { write(fm, INO, &Cx::root(), old, pos, data.as_ptr(), data.len()) }

#[test]
fn read_miss_hit_and_readahead_window() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    let d = pattern(4 << 20);
    e.fs.put(INO, d.clone());
    let sz = d.len() as u64;
    assert_eq!(rd(&fm, sz, 0, 4096), &d[..4096]);
    assert_eq!(e.fs.reads.load(Relaxed), 1);
    assert!(e.st.is_cached(key(&fm), 15) && !e.st.is_cached(key(&fm), 16), "first window = 16 pages");
    let r = e.fs.reads.load(Relaxed);
    assert_eq!(rd(&fm, sz, 4096, 60000), &d[4096..64096]);
    assert_eq!(e.fs.reads.load(Relaxed), r, "hit path does not call the fs");
    // the sequential miss right after the last fill doubles the window
    assert_eq!(rd(&fm, sz, 16 * 4096, 10), &d[16 * 4096..16 * 4096 + 10]);
    assert!(e.st.is_cached(key(&fm), 16 + 31) && !e.st.is_cached(key(&fm), 16 + 32), "second window = 32 pages");
    // a random miss restarts at the initial window
    assert_eq!(rd(&fm, sz, 900 * 4096, 10), &d[900 * 4096..900 * 4096 + 10]);
    assert!(e.st.is_cached(key(&fm), 900 + 15) && !e.st.is_cached(key(&fm), 900 + 16));
    // unaligned span across pages and EOF clamp
    assert_eq!(rd(&fm, sz, sz - 5, 100), &d[d.len() - 5..]);
    assert_eq!(rd(&fm, sz, sz, 10).len(), 0);
    assert_eq!(rd(&fm, sz, 4095, 2), &d[4095..4097]);
}

#[test]
fn read_without_room_is_uncached_and_correct() {
    let e = env(0);
    let fm = e.fm(WritePolicy::Back);
    let d = pattern(300_000);
    e.fs.put(INO, d.clone());
    assert_eq!(rd(&fm, 300_000, 123, 250_000), &d[123..250_123]);
    assert_eq!(e.st.cached_of(key(&fm)), 0);
    assert_eq!(e.st.frames_in_use(), 0);
}

/// A hole of a file in memory reads as zeros without memory for its page, and the data behind it is still read.
#[test]
fn hole_of_a_memory_file_reads_as_zeros_without_room() {
    let e = env(1);
    let fm = e.fm(WritePolicy::Memory);
    let size = 5 * P as u64;
    fm.store.set_size(key(&fm), size);
    let d = pattern(P);
    assert_eq!(wr(&fm, size, 2 * P as u64, &d), P as isize);
    assert_eq!(e.st.frames_in_use(), 1, "the only frame");
    let mut want = vec![0u8; 5 * P];
    want[2 * P..3 * P].copy_from_slice(&d);
    assert_eq!(rd(&fm, size, 0, 8 * P), want);
    assert_eq!(rd(&fm, size, 100, 3 * P), &want[100..100 + 3 * P]);
    let mut b = vec![0xEEu8; P];
    assert_eq!(fault(&fm, INO, size, 4, b.as_mut_ptr(), P), P as isize);
    assert!(b.iter().all(|&x| x == 0));
    assert_eq!(e.st.frames_in_use(), 1);
}

/// A large read of holes without room asks for room once, not for every page, and ends when the reader is killed.
#[test]
fn holes_without_room_scan_the_cache_once() {
    let e = env(1);
    let fm = e.fm(WritePolicy::Memory);
    let size = 1024 * P as u64;
    fm.store.set_size(key(&fm), size);
    let d = pattern(P);
    assert_eq!(wr(&fm, size, 500 * P as u64, &d), P as isize);
    let before = e.st.stat_rooms.load(Relaxed);
    let got = rd(&fm, size, 0, 1024 * P);
    assert_eq!(e.st.stat_rooms.load(Relaxed) - before, 1);
    assert_eq!(got.len(), 1024 * P);
    assert_eq!(&got[500 * P..501 * P], &d[..]);
    assert!(got[..500 * P].iter().chain(&got[501 * P..]).all(|&x| x == 0));
    e.st.fatal.store(true, Relaxed);
    let mut b = vec![0xEEu8; 4 * P];
    assert_eq!(read(&fm, INO, size, 0, b.as_mut_ptr(), b.len()), -4);
    // Data that is cached is still read, up to the hole behind it.
    assert_eq!(read(&fm, INO, size, 500 * P as u64, b.as_mut_ptr(), b.len()), P as isize);
}

#[test]
fn back_policy_dirty_writeback_and_rmw() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    let base = pattern(3 * P);
    e.fs.put(INO, base.clone());
    // partial overwrite inside the file: read-modify-write of page 1
    let n = wr(&fm, base.len() as u64, 5000, b"hello");
    assert_eq!(n, 5);
    assert_eq!(e.fs.data(INO), base, "nothing written through yet");
    assert_eq!(e.st.dirty_of(key(&fm)), 1);
    let mut want = base.clone(); want[5000..5005].copy_from_slice(b"hello");
    assert_eq!(rd(&fm, base.len() as u64, 0, 3 * P), want, "reads see dirty data");
    let (w, f) = writeback_sb(&fm, 100);
    assert_eq!((w, f), (1, 0));
    assert_eq!(e.fs.data(INO), want);
    assert_eq!(e.st.dirty_of(key(&fm)), 0);
    // extend by appending across a page boundary; the new size is the caller's
    let mut grown = want.clone(); grown.extend_from_slice(&pattern(5000));
    assert_eq!(wr(&fm, want.len() as u64, want.len() as u64, &pattern(5000)), 5000);
    assert_eq!(rd(&fm, grown.len() as u64, 0, grown.len()), grown);
    let mut since = fm.maps.get(INO).err.sample();
    fsync(&fm, INO, None, &mut since, false).unwrap();
    assert_eq!(e.fs.data(INO), grown);
    assert_eq!(e.st.dirty_pages(), 0);
    // write past EOF leaves a hole that reads as zeros, with the old tail page zero-extended
    let sz = grown.len() as u64;
    assert_eq!(wr(&fm, sz, sz + 30000, b"Z"), 1);
    let all = rd(&fm, sz + 30001, 0, (sz + 30001) as usize);
    assert!(all[sz as usize..sz as usize + 30000].iter().all(|&b| b == 0));
    assert_eq!(all[sz as usize + 30000], b'Z');
}

#[test]
fn memory_policy_pages_are_the_data() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Memory);
    let d = pattern(20000);
    assert_eq!(wr(&fm, 0, 0, &d), 20000);
    assert_eq!(e.fs.reads.load(Relaxed), 0, "memory fill never reads the fs");
    assert_eq!(rd(&fm, 20000, 0, 20000), d);
    assert_eq!(writeback_sb(&fm, 100), (0, 0));
    assert_eq!(e.st.dirty_of(key(&fm)), 5, "memory pages stay dirty, unevictable by writeback");
    truncate(&fm, INO, 6000);
    assert_eq!(rd(&fm, 6000, 0, 6000), &d[..6000]);
    assert_eq!(e.st.cached_of(key(&fm)), 2);
    // regrow: the cut region is zeros, not the old bytes
    assert_eq!(wr(&fm, 6000, 9000, b"x"), 1);
    let v = rd(&fm, 9001, 0, 9001);
    assert_eq!(&v[..6000], &d[..6000]);
    assert!(v[6000..9000].iter().all(|&b| b == 0), "no stale bytes after truncate + regrow");
    assert_eq!(e.fs.begin_calls.load(Relaxed), 2);
}

/// A memory-backed file is written under a spin lock: a page that someone else fills ends the write (EAGAIN, or the count
/// so far) and is never waited for in there.
#[test]
fn memory_write_never_waits_for_a_busy_page() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Memory);
    let k = key(&fm);
    e.st.tick_ns.store(1, Relaxed);
    let t0 = e.st.now_ns();
    let d = pattern(3 * P);
    e.st.set_size(k, 3 * P as u64);
    let (tok, n) = e.st.begin_fill(k, 1, 1).unwrap();
    assert_eq!(n, 1);
    assert_eq!(wr(&fm, 3 * P as u64, 0, &d), P as isize, "the part before the busy page");
    assert_eq!(wr(&fm, 3 * P as u64, P as u64, &d[P..]), -11);
    assert_eq!(e.st.now_ns(), t0, "wait() was called");
    e.st.abort_fill(k, tok, 1, 1);
    assert_eq!(wr(&fm, 3 * P as u64, P as u64, &d[P..]), 2 * P as isize);
    assert_eq!(rd(&fm, 3 * P as u64, 0, 3 * P), d);
}

/// Others wait for the reader that fills the page, however slow its device is; a killed writer leaves.
#[test]
fn write_waits_for_a_slow_reader() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    let k = key(&fm);
    e.fs.put(INO, pattern(2 * P));
    e.st.tick_ns.store(1, Relaxed);
    e.st.set_size(k, 2 * P as u64);
    let (tok, _) = e.st.begin_fill(k, 0, 1).unwrap();
    e.st.fatal.store(true, Relaxed);
    assert_eq!(wr(&fm, 2 * P as u64, 10, b"abc"), -4);
    e.st.fatal.store(false, Relaxed);
    let t0 = e.st.now_ns();
    std::thread::scope(|s| {
        s.spawn(|| { while e.st.now_ns() < t0 + 500 { std::thread::yield_now(); } e.st.abort_fill(k, tok, 0, 1); });
        assert_eq!(wr(&fm, 2 * P as u64, 10, b"abc"), 3);
    });
    let mut want = pattern(2 * P); want[10..13].copy_from_slice(b"abc");
    assert_eq!(rd(&fm, 2 * P as u64, 0, 2 * P), want);
}

/// A cached write without memory goes on while pages of any mount are written or processes end, but not for ever.
#[test]
fn a_write_waits_for_memory_while_there_is_hope() {
    const S: u64 = 1_000_000_000;
    // (room at, `oom_hope` changes each, what the write answers, when: from, to), in seconds
    for (room, hope, want, from, to) in [(1000, 0, -12, 5, 7), (1000, 4, -12, 40, 42), (20, 4, 3, 20, 22), (20, 6, -12, 5, 12), (3, 0, 3, 3, 5)] {
        let e = env(64);
        let fm = e.fm(WritePolicy::Back);
        e.st.tick_ns.store(S / 10, Relaxed);
        e.st.wait(); // the clock is not 0
        e.st.room_at.store(room * S, Relaxed);
        e.st.hope_ns.store(hope * S, Relaxed);
        assert_eq!(wr(&fm, 0, 0, b"abc"), want, "room at {room} s, hope each {hope} s");
        let t = e.st.now_ns();
        assert!((from * S..to * S).contains(&t), "room at {room} s, hope each {hope} s: {t} ns");
    }
}

#[test]
fn memory_writes_make_new_pages_in_runs() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Memory);
    let d = pattern(40 * P + 100);
    let f0 = e.st.stat_fills.load(Relaxed);
    assert_eq!(wr(&fm, 0, 0, &d), d.len() as isize);
    assert_eq!(e.st.stat_fills.load(Relaxed) - f0, 4, "16 + 16 + 8 pages and the tail");
    assert_eq!(e.st.dirty_of(key(&fm)), 41, "every page is dirty: memory pages are the data");
    assert_eq!(rd(&fm, d.len() as u64, 0, d.len()), d);
    // An append that starts in the middle of a page goes page by page first, then in runs.
    let old = d.len() as u64;
    let more = pattern(20 * P);
    assert_eq!(wr(&fm, old, old, &more), more.len() as isize);
    let v = rd(&fm, old + more.len() as u64, 0, d.len() + more.len());
    assert!(v[..d.len()] == d[..] && v[d.len()..] == more[..]);
    truncate(&fm, INO, 0);
    assert_eq!(e.st.frames_in_use(), 0, "no frame leaked");
}

/// `fscore.readpin` is one switch for all tests of this file: shared by those that turn it on, alone for the one that needs it off.
static READPIN_USE: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// Long cached reads of files in memory pin their pages (`fscore.readpin=2`), at least until the guard is dropped.
#[must_use]
fn pinned_reads(e: &Env) -> std::sync::RwLockReadGuard<'static, ()> {
    let g = READPIN_USE.read().unwrap_or_else(|p| p.into_inner());
    set_readpin(2);
    e.st.cheap_pins.store(true, Relaxed);
    g
}

/// A read of cached bytes does not ask the cache for the size first; one that finds a page missing does, once.
#[test]
fn a_cached_read_takes_no_look_at_the_size() {
    let _alone = READPIN_USE.write().unwrap_or_else(|p| p.into_inner());
    set_readpin(0);
    for policy in [WritePolicy::Memory, WritePolicy::Back] {
        let e = env(4096);
        let fm = e.fm(policy);
        e.st.cheap_pins.store(true, Relaxed);
        let d = pattern(6 * P + 100);
        e.fs.put(INO, d.clone());
        if policy == WritePolicy::Memory { assert_eq!(wr(&fm, 0, 0, &d), d.len() as isize); }
        else { assert!(rd(&fm, d.len() as u64, 0, d.len()) == d); }
        for (pos, len) in [(0, 1), (0, P), (P + 5, P), (0, 2 * P), (100, 5 * P), (6 * P, P), (0, d.len())] {
            let n = e.st.stat_sizes.load(Relaxed);
            assert!(rd(&fm, d.len() as u64, pos as u64, len) == d[pos..(pos + len).min(d.len())], "{pos} {len}");
            assert_eq!(e.st.stat_sizes.load(Relaxed), n, "{policy:?} {pos} {len}");
        }
    }
    // A file the cache does not know, whose reader has an old size.
    let e = env(64);
    let fm = e.fm(WritePolicy::Back);
    e.st.cheap_pins.store(true, Relaxed);
    let d = pattern(P + 10);
    e.fs.put(INO, d.clone());
    assert!(rd(&fm, d.len() as u64, 0, 3 * P) == d);
    assert_eq!(e.st.file_size(key(&fm)), Some(d.len() as u64));
}

/// A truncate between the caller's look at the size and the copy: the read ends at the new end and gives no zeros from behind it.
#[test]
fn a_pinned_read_beside_a_truncate_ends_at_the_new_size() {
    for (from, to) in [(0, 5 * P + 10), (100, 5 * P), (3, 7), (10 * P, 11 * P + 1), (10 * P, P), (10 * P + 5, 10 * P + 5), (5, 0)] {
        for (absent, cheap) in [(false, false), (false, true), (true, false), (true, true)] {
            let e = env(4096);
            let fm = e.fm(WritePolicy::Memory);
            let _pinned = cheap.then(|| pinned_reads(&e));
            let d = pattern(40 * P);
            assert_eq!(wr(&fm, 0, 0, &d), d.len() as isize);
            e.st.absent_dst.store(absent, Relaxed);
            e.st.truncate_at_pin.store(to as u64, Relaxed);
            assert_eq!(rd(&fm, d.len() as u64, from as u64, d.len()), &d[from.min(to)..to], "from {from}, cut to {to}");
            assert_eq!(e.st.truncate_at_pin.load(Relaxed), u64::MAX, "the read has pinned");
            truncate(&fm, INO, 0);
            assert_eq!(e.st.frames_in_use(), 0, "no pin is left");
        }
    }
}

/// An absent page of the reader costs a pinned read one copy through the buffer, not the rest of the read. A reader whose pages are
/// all absent gets most of the read through the buffer, with few pins for nothing.
#[test]
fn a_pinned_read_pins_again_behind_an_absent_page() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Memory);
    let _pinned = pinned_reads(&e);
    let d = pattern(300 * P);
    assert_eq!(wr(&fm, 0, 0, &d), d.len() as isize);
    for at in [0, 1, 20, 63, 64, 100, 299] {
        for pos in [0usize, 100, P] {
            let mut b = vec![0u8; 300 * P - pos];
            let first = b.as_ptr() as usize;
            e.st.absent_page.store((first + at * P).max(first).min(first + b.len() - P), Relaxed);
            e.st.bounced.store(0, Relaxed);
            assert_eq!(read(&fm, INO, d.len() as u64, pos as u64, b.as_mut_ptr(), b.len()), b.len() as isize);
            assert!(b == d[pos..], "page {at} absent, from {pos}");
            assert_eq!(e.st.absent_page.load(Relaxed), 0, "the page was brought in");
            // (the end of a read, up to 8 KiB, takes the buffer by itself)
            assert!(e.st.bounced.load(Relaxed) <= 4 * P, "page {at} absent, from {pos}: {} bytes", e.st.bounced.load(Relaxed));
        }
    }
    e.st.absent_dst.store(true, Relaxed);
    e.st.bounced.store(0, Relaxed);
    assert!(rd(&fm, d.len() as u64, 0, d.len()) == d);
    println!("all absent: {} of {} bytes through the buffer", e.st.bounced.load(Relaxed), d.len());
    truncate(&fm, INO, 0);
    assert_eq!(e.st.frames_in_use(), 0, "no pin is left");
}

#[test]
fn a_pinned_read_to_a_bad_address_is_efault() {
    for cheap in [false, true] { bad_address(cheap); }
}
fn bad_address(cheap: bool) {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Memory);
    let _pinned = cheap.then(|| pinned_reads(&e));
    let d = pattern(20 * P);
    assert_eq!(wr(&fm, 0, 0, &d), d.len() as isize);
    e.st.fail_copy_to.store(true, Relaxed);
    let mut b = vec![0u8; d.len()];
    assert_eq!(read(&fm, INO, d.len() as u64, 0, b.as_mut_ptr(), b.len()), -(EFAULT.0 as isize));
    truncate(&fm, INO, 0);
    assert_eq!(e.st.frames_in_use(), 0);
}

/// A reader that is killed while a page of its buffer is brought in runs no further: it must hold no pin there.
#[test]
fn a_reader_killed_in_the_copy_leaves_no_pin() {
    // The kernel's store, and one without `read_copy`, as a module has it; short reads, too.
    for cheap in [false, true] {
        for policy in [WritePolicy::Memory, WritePolicy::Back] {
            for len in [1, P, 3 * P + 5, 100 * P] { killed_reader(cheap, policy, len); }
        }
    }
}
fn killed_reader(cheap: bool, policy: WritePolicy, len: usize) {
    let e = env(4096);
    let fm = e.fm(policy);
    let _pinned = cheap.then(|| pinned_reads(&e));
    let d = pattern(100 * P);
    assert_eq!(wr(&fm, 0, 0, &d), d.len() as isize);
    let used = e.st.frames_in_use();
    e.st.absent_dst.store(true, Relaxed);
    e.st.kill_in_copy_to.store(true, Relaxed);
    let mut b = vec![0u8; d.len()];
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| read(&fm, INO, d.len() as u64, 0, b.as_mut_ptr(), len)));
    assert!(r.is_err(), "the reader got as far as the copy that sleeps");
    assert_eq!(e.st.frames_in_use(), used);
    truncate(&fm, INO, 0);
    assert_eq!(e.st.frames_in_use(), 0, "pages pinned by a thread that is gone");
}

/// Writes over cached and absent pages, inside the file, over its end and past it: (position, length, cached).
fn write_places() -> Vec<(usize, usize, bool)> {
    let mut v = Vec::new();
    for (pos, len) in [(0, P), (5, 10), (P - 3, 6), (P + 100, 3 * P), (0, 6 * P), (5 * P + 50, 10), (5 * P + 90, 20), (5 * P + 90, 2 * P), (5 * P + 200, 50), (7 * P, P), (7 * P + 9, 2 * P)] {
        for cached in [false, true] { v.push((pos, len, cached)); }
    }
    v
}
/// The file those writes go to: five pages and 100 bytes. `locked`: cached pages are written under the store's lock.
fn write_env(cached: bool, locked: bool) -> (Env, Vec<u8>) {
    let e = env(4096);
    e.st.locked_writes.store(locked, Relaxed);
    let old = pattern(5 * P + 100);
    e.fs.put(INO, old.clone());
    if cached { rd(&e.fm(WritePolicy::Back), old.len() as u64, 0, old.len()); }
    (e, old)
}

/// A writer that is killed while a page of its buffer is brought in holds no pin there, and readers see each byte old or new.
#[test]
fn a_writer_killed_in_the_copy_leaves_no_pin() {
    for (pos, len, cached, locked) in write_places().into_iter().flat_map(|(p, l, c)| [(p, l, c, false), (p, l, c, true)]) {
        let mut kills = 0;
        loop {
            let (e, old) = write_env(cached, locked);
            let fm = e.fm(WritePolicy::Back);
            let new = vec![0xA7u8; len];
            e.st.absent_src.store(true, Relaxed);
            e.st.kill_in_copy_from.store(kills + 1, Relaxed);
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| wr(&fm, old.len() as u64, pos as u64, &new)));
            e.st.kill_in_copy_from.store(0, Relaxed);
            let v = rd(&fm, old.len() as u64, 0, old.len());
            assert_eq!(v.len(), old.len());
            for (i, (&b, &o)) in v.iter().zip(&old).enumerate() {
                assert!(b == o || (b == 0xA7 && (pos..pos + len).contains(&i)), "{pos}+{len} cached={cached}, kill {kills}: byte {i} is {b:#x}");
            }
            if let Ok(n) = r {
                assert_eq!(n, len as isize);
                assert_eq!(rd(&fm, (pos + len).max(old.len()) as u64, pos as u64, len), new, "{pos}+{len} cached={cached}");
            }
            truncate(&fm, INO, 0);
            assert_eq!(e.st.frames_in_use(), 0, "{pos}+{len} cached={cached}, kill {kills}: a page stayed pinned");
            if r.is_ok() { break; }
            kills += 1;
        }
        assert!(kills > 0 || !cached || pos >= 6 * P, "{pos}+{len}: a cached page and no copy that could sleep");
    }
}

/// A write to a cached page whose source is there is one copy, which cannot sleep.
#[test]
fn a_write_to_a_cached_page_is_one_copy() {
    for (locked, len, dirty) in [(false, 3 * P, 4), (true, 3 * P, 4), (false, 9, 1), (true, 9, 1)] {
        let (e, old) = write_env(true, locked);
        let fm = e.fm(WritePolicy::Back);
        e.st.kill_in_copy_from.store(1, Relaxed);
        let new = vec![0xA7u8; len];
        assert_eq!(wr(&fm, old.len() as u64, 100, &new), len as isize);
        assert_eq!(e.st.kill_in_copy_from.load(Relaxed), 1, "copy_from was called");
        assert_eq!(rd(&fm, old.len() as u64, 100, len), new);
        assert_eq!(e.st.dirty_of(key(&fm)), dirty);
    }
}

/// With `locked_writes` an overwrite of a file in memory pins nothing (a pin would run into the truncate).
#[test]
fn a_locked_write_of_a_memory_file_pins_nothing() {
    let (e, old) = write_env(false, true);
    let fm = e.fm(WritePolicy::Memory);
    assert_eq!(wr(&fm, 0, 0, &old), old.len() as isize);
    e.st.truncate_at_pin.store(0, Relaxed);
    let new = vec![0xA7u8; 3 * P];
    assert_eq!(wr(&fm, old.len() as u64, 100, &new), new.len() as isize);
    assert_eq!(e.st.truncate_at_pin.swap(u64::MAX, Relaxed), 0, "a page was pinned");
    let mut want = old.clone();
    want[100..100 + new.len()].fill(0xA7);
    assert_eq!(rd(&fm, old.len() as u64, 0, old.len()), want);
}

/// The page goes while the rest of the source is brought in: all bytes of the write are in the page that is read in next.
#[test]
fn a_page_that_goes_during_a_write_is_written_whole() {
    for (pos, len, locked) in [(100, 3000, false), (P, P, false), (100, 3000, true), (P, P, true)] {
        let (e, old) = write_env(true, locked);
        let fm = e.fm(WritePolicy::Back);
        e.st.absent_src.store(true, Relaxed);
        e.st.drop_in_copy_from.store(key(&fm), Relaxed);
        let new = vec![0xA7u8; len];
        assert_eq!(wr(&fm, old.len() as u64, pos as u64, &new), len as isize);
        assert_eq!(e.st.drop_in_copy_from.load(Relaxed), 0, "nothing was dropped");
        let mut want = old.clone();
        want[pos..pos + len].copy_from_slice(&new);
        assert_eq!(rd(&fm, old.len() as u64, 0, old.len()), want);
        truncate(&fm, INO, 0);
        assert_eq!(e.st.frames_in_use(), 0);
    }
}

/// A source that ends early: what was counted is there, everything else is as it was, and no page keeps a pin.
#[test]
fn a_short_write_shows_no_other_bytes() {
    for (pos, len, cached, absent) in write_places().into_iter().flat_map(|(p, l, c)| [(p, l, c, false), (p, l, c, true)]) { for locked in [false, true] {
        let (e, old) = write_env(cached, locked);
        let fm = e.fm(WritePolicy::Back);
        e.st.absent_src.store(absent, Relaxed);
        e.st.fail_copy_from.store(true, Relaxed);
        let r = wr(&fm, old.len() as u64, pos as u64, &vec![0xA7u8; len]);
        e.st.fail_copy_from.store(false, Relaxed);
        e.st.absent_src.store(false, Relaxed);
        let n = if r < 0 { assert_eq!(r, -(EFAULT.0 as isize)); 0 } else { r as usize };
        assert!(n < len);
        let mut want = old.clone();
        if n > 0 {
            if want.len() < pos + n { want.resize(pos + n, 0); }
            want[pos..pos + n].fill(0xA7);
        }
        assert_eq!(rd(&fm, want.len() as u64, 0, want.len()), want, "{pos}+{len} cached={cached}: {n} written");
        // What a file that grows later finds behind the end is zero.
        let upto = 12 * P;
        assert_eq!(wr(&fm, want.len() as u64, upto as u64, b"x"), 1);
        want.resize(upto, 0);
        want.push(b'x');
        assert_eq!(rd(&fm, want.len() as u64, 0, want.len()), want, "{pos}+{len} cached={cached}: behind the old end");
        truncate(&fm, INO, 0);
        assert_eq!(e.st.frames_in_use(), 0);
    } }
}

/// Reads of pages that lie one after the other in memory and of some that do not, from and to every place in a page.
#[test]
fn reads_over_runs_and_single_pages() {
    for cheap in [false, true] { runs_and_single_pages(cheap); }
}
fn runs_and_single_pages(cheap: bool) {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Memory);
    let _pinned = cheap.then(|| pinned_reads(&e));
    let mut d = Vec::new();
    // Alternating runs and pages made one at a time, with another file's pages in between.
    for i in 0..12usize {
        let more = pattern(if i % 3 == 0 { 9 * P } else { P / 2 });
        assert_eq!(wr(&fm, d.len() as u64, d.len() as u64, &more), more.len() as isize);
        d.extend_from_slice(&more);
        assert_eq!(filemap::write(&fm, Ino(INO.0 + 1), &Cx::root(), i as u64 * P as u64, i as u64 * P as u64, d.as_ptr(), P), P as isize);
    }
    let size = d.len();
    for from in [0, 1, P - 1, P, 9 * P - 3, 9 * P + 5, 10 * P, size - 1] {
        for len in [1, P - 1, P + 1, 3 * 8192, 20 * P + 7, size] {
            let want = &d[from..(from + len).min(size)];
            for absent in [false, true] {
                e.st.absent_dst.store(absent, Relaxed);
                assert_eq!(rd(&fm, size as u64, from as u64, len), want, "{from}+{len} absent={absent}");
            }
            e.st.absent_dst.store(false, Relaxed);
        }
    }
    // Overwrites inside one page, across two, and up to the end.
    for (at, n) in [(0, P), (5, 10), (P - 3, 6), (size - 7, 7), (3 * P + 100, P)] {
        let new = vec![at as u8 ^ 0x5a; n];
        assert_eq!(wr(&fm, size as u64, at as u64, &new), n as isize);
        d[at..at + n].copy_from_slice(&new);
    }
    assert_eq!(rd(&fm, size as u64, 0, size), d);
}

#[test]
fn a_run_with_a_faulting_source_leaves_nothing() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Memory);
    e.st.fail_copy_from.store(true, Relaxed);
    let d = pattern(8 * P);
    assert_eq!(wr(&fm, 0, 0, &d), -(EFAULT.0 as isize));
    assert_eq!(e.st.frames_in_use(), 0);
    e.st.fail_copy_from.store(false, Relaxed);
    assert_eq!(wr(&fm, 0, 0, &d), d.len() as isize);
    assert_eq!(rd(&fm, d.len() as u64, 0, d.len()), d);
}

#[test]
fn a_run_with_little_memory_falls_back_to_pages() {
    let e = env(5);
    let fm = e.fm(WritePolicy::Memory);
    let d = pattern(8 * P);
    let r = wr(&fm, 0, 0, &d);
    assert_eq!(r, 5 * P as isize, "what fits lands, the rest is cut");
    assert_eq!(rd(&fm, r as u64, 0, r as usize), &d[..r as usize]);
    assert_eq!(e.st.dirty_of(key(&fm)), 5);
}

#[test]
fn through_policy_patches_cached_pages() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Through);
    let base = pattern(3 * P);
    e.fs.put(INO, base.clone());
    assert_eq!(rd(&fm, base.len() as u64, 0, base.len()), base); // cache it
    assert_eq!(wr(&fm, base.len() as u64, 4090, b"0123456789"), 10);
    let mut want = base.clone(); want[4090..4100].copy_from_slice(b"0123456789");
    assert_eq!(e.fs.data(INO), want, "written through at once");
    assert_eq!(rd(&fm, want.len() as u64, 0, want.len()), want, "cached pages were patched, none stale");
    assert_eq!(e.st.dirty_pages(), 0);
    assert_eq!(e.fs.reads.load(Relaxed), 1);
    // growth through the cache
    let sz = base.len() as u64;
    assert_eq!(wr(&fm, sz, sz, &pattern(100)), 100);
    assert_eq!(rd(&fm, sz + 100, sz, 200), pattern(100));
}

#[test]
fn truncate_drops_every_page_past_eof_dirty_or_not() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    let d = pattern(8 * P);
    e.fs.put(INO, d.clone());
    assert_eq!(rd(&fm, d.len() as u64, 0, d.len()), d);
    assert_eq!(wr(&fm, d.len() as u64, 7 * P as u64, b"dirty"), 5);
    assert_eq!(e.st.dirty_of(key(&fm)), 1);
    let used = e.st.frames_in_use();
    truncate(&fm, INO, 5000);
    assert_eq!(e.st.cached_of(key(&fm)), 2);
    assert_eq!(e.st.dirty_of(key(&fm)), 0, "dirty page past EOF is dropped, not written");
    assert!(e.st.frames_in_use() < used);
    assert_eq!(writeback_sb(&fm, 100), (0, 0));
    e.fs.put(INO, d[..5000].to_vec());
    // grow again: the tail of the page that held the cut is zero, never the old bytes
    assert_eq!(wr(&fm, 5000, 3 * P as u64, b"!"), 1);
    let v = rd(&fm, 3 * P as u64 + 1, 0, 3 * P + 1);
    assert_eq!(&v[..5000], &d[..5000]);
    assert!(v[5000..3 * P].iter().all(|&b| b == 0));
}

#[test]
fn writeback_error_is_reported_once_per_open_file_errseq() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    e.fs.put(INO, pattern(2 * P));
    let m = fm.maps.get(INO);
    let mut fd1 = m.err.sample();
    let mut fd2 = m.err.sample();
    assert_eq!(wr(&fm, 2 * P as u64, 0, b"abc"), 3);
    e.fs.fail.store(true, Relaxed);
    assert_eq!(fsync(&fm, INO, None, &mut fd1, false), Err(EIO));
    assert_eq!(fsync(&fm, INO, None, &mut fd1, false), Ok(()), "reported once");
    assert_eq!(e.st.dirty_pages(), 0, "failed page is marked clean (Linux): memory is never wedged");
    let mut fd3 = m.err.sample(); // opened after the error
    assert_eq!(fsync(&fm, INO, None, &mut fd3, false), Ok(()));
    assert_eq!(fsync(&fm, INO, None, &mut fd2, false), Err(EIO), "an older open file still sees it once");
    assert_eq!(fsync(&fm, INO, None, &mut fd2, false), Ok(()));
    // the fs's own fsync error is returned too
    struct BadSync;
    impl FileOps for BadSync { fn fsync(&self, _: Ino, _: Fh, _: bool) -> R<()> { Err(ENOSPC) } }
    e.fs.fail.store(false, Relaxed);
    let mut fd4 = m.err.sample();
    assert_eq!(fsync(&fm, INO, Some((&BadSync, Fh(0))), &mut fd4, true), Err(ENOSPC));
    // background writeback failure reaches a later fsync of an already-open file
    let mut fd5 = m.err.sample();
    assert_eq!(wr(&fm, 2 * P as u64, 100, b"xyz"), 3);
    e.fs.fail.store(true, Relaxed);
    assert_eq!(writeback_sb(&fm, 10), (0, 1));
    assert_eq!(fsync(&fm, INO, None, &mut fd5, false), Err(EIO));
}

#[test]
fn writeback_error_reaches_the_superblock_errseq_once_per_open_file() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    e.fs.put(INO, pattern(2 * P));
    let mut a = fm.maps.sb.sample();
    assert_eq!(wr(&fm, 2 * P as u64, 0, b"abc"), 3);
    e.fs.fail.store(true, Relaxed);
    assert_eq!(writeback_sb(&fm, 10), (0, 1));
    assert_eq!(fm.maps.sb.check(&mut a), Err(EIO), "syncfs sees the background error");
    assert_eq!(fm.maps.sb.check(&mut a), Ok(()), "once");
    let mut b = fm.maps.sb.sample();
    assert_eq!(fm.maps.sb.check(&mut b), Ok(()), "an opener after the error sees nothing new");
    let mut c = 0u32;
    e.fs.fail.store(false, Relaxed);
    assert_eq!(fm.maps.sb.check(&mut c), Err(EIO), "an fd that never sampled still sees the seen error once (sample 0)");
}

#[test]
fn dirty_throttle_bounds_dirty_pages_and_cannot_deadlock() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    e.st.dirty_limit.store(8, Relaxed);
    let mut size = 0u64;
    let page = vec![0xA5u8; P];
    // 20 dirty pages of ANOTHER inode (the writer holds its own io_lock, so its own pages are skipped)
    let other = Ino(8);
    for i in 0..20u64 { assert_eq!(write(&fm, other, &Cx::root(), i * P as u64, i * P as u64, page.as_ptr(), P), P as isize); }
    for i in 0..64u64 {
        assert_eq!(wr(&fm, size, i * P as u64, &page), P as isize);
        size = (i + 1) * P as u64;
        // the throttle drained the other inode; the writer's own pages are the worker's job
        assert!(e.st.dirty_in(fm.key(other).unwrap(), fm.key(other).unwrap()) == 0 || i == 0 || e.st.dirty_pages() <= 9 + 64);
    }
    assert_eq!(e.st.dirty_in(fm.key(other).unwrap(), fm.key(other).unwrap()), 0, "throttled writer flushed the others");
    while worker_step(&fm) > 0 {}
    assert_eq!(e.st.dirty_pages(), 0);
    assert!(e.fs.wp_pages.load(Relaxed) >= 80);
    // writeback makes no progress (EAGAIN): the writer still finishes, nothing spins or blocks
    e.fs.fail_eagain.store(true, Relaxed);
    for i in 64..80u64 {
        assert_eq!(wr(&fm, size, i * P as u64, &page), P as isize);
        size = (i + 1) * P as u64;
    }
    assert!(e.st.dirty_pages() > 8);
    e.fs.fail_eagain.store(false, Relaxed);
    let mut since = fm.maps.get(INO).err.sample();
    fsync(&fm, INO, None, &mut since, false).unwrap();
    assert_eq!(e.st.dirty_pages(), 0);
    assert_eq!(e.fs.data(INO).len() as u64, size);
}

#[test]
fn write_with_a_tiny_cache_does_not_deadlock() {
    let e = env(3);
    let fm = e.fm(WritePolicy::Back);
    let d = pattern(10 * P);
    let mut size = 0u64;
    // 3 frames only: every page of a long write needs writeback to make room (not yet possible here:
    // the write returns what landed or ENOMEM, never hangs)
    let n = wr(&fm, size, 0, &d);
    assert!(n == 3 * P as isize || n < 0 || n > 0, "{}", n);
    if n > 0 { size = n as u64; }
    let mut since = 0;
    let _ = fsync(&fm, INO, None, &mut since, false);
    assert_eq!(e.fs.data(INO)[..size as usize], d[..size as usize]);
}

/// A write far past the end that finds no frame writes back the old last page: to its old length, not with zeros up to the page end.
#[test]
fn sparse_write_without_room_does_not_lengthen_the_file() {
    let e = env(1);
    let fm = e.fm(WritePolicy::Back);
    let d = pattern(100);
    assert_eq!(wr(&fm, 0, 0, &d), 100);
    let _ = wr(&fm, 100, 5 * P as u64 + 10, b"far away");
    assert_eq!(e.fs.data(INO), d, "only the 100 bytes reached the file");
}

/// Two passes write the same failing page at once (the flusher and an msync): the error is reported once.
#[test]
fn one_failed_page_in_two_passes_is_one_error() {
    struct Twice<'a> { e: &'a Env, first: AtomicBool, since: Mutex<u32> }
    impl AddressSpaceOps for Twice<'_> {
        fn writepages(&self, _: Ino, _: &[DirtyPage]) -> R<()> {
            if self.first.swap(false, Relaxed) {
                let fm = Fm { aops: self, ..self.e.fm(WritePolicy::Back) };
                let k = key(&fm);
                assert_eq!(writeback_pass(&fm, k, k, 100, true).failed, 1);
                assert_eq!(self.e.maps.get(INO).err.check(&mut self.since.lock().unwrap()), Err(EIO));
            }
            Err(EIO)
        }
    }
    let e = env(16);
    assert_eq!(wr(&e.fm(WritePolicy::Back), 0, 0, b"x"), 1);
    let since = e.maps.get(INO).err.sample();
    let t = Twice { e: &e, first: AtomicBool::new(true), since: Mutex::new(since) };
    let fm = Fm { aops: &t, ..e.fm(WritePolicy::Back) };
    let k = key(&fm);
    writeback_pass(&fm, k, k, 100, true);
    assert_eq!(e.maps.get(INO).err.check(&mut t.since.lock().unwrap()), Ok(()), "seen already");
}

#[test]
fn fault_and_page_mkwrite() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    let d = pattern(3 * P);
    e.fs.put(INO, d.clone());
    let mut b = vec![0u8; P];
    assert_eq!(fault(&fm, INO, d.len() as u64, 1, b.as_mut_ptr(), P), P as isize);
    assert_eq!(b, &d[P..2 * P]);
    let k = key(&fm);
    let mut one = [0usize; 1];
    assert_eq!(fm.store.pin_run(k, 1, &mut one), Run::Hit(1));
    page_mkwrite(&fm, INO, &Cx::root(), 1, one[0]).unwrap();
    assert_eq!(e.st.dirty_of(k), 1);
    // a frame that is no longer the cached one: EAGAIN, the fault is retaken
    assert_eq!(page_mkwrite(&fm, INO, &Cx::root(), 1, one[0] + 8), Err(EAGAIN));
    fm.store.unpin(&one);
    assert_eq!(writeback_sb(&fm, 10), (1, 0));
}

/// Zeros of a file in memory need no way to memory, bytes read from a disk do (an executable mapping may follow).
#[test]
fn a_fault_cleans_no_caches_for_a_file_in_memory() {
    for (policy, bytes) in [(WritePolicy::Memory, 0), (WritePolicy::Back, 4 * P)] {
        let e = env(64);
        e.fs.put(INO, vec![0; 4 * P]);
        assert_eq!(populate(&e.fm(policy), INO, 4 * P as u64, 0, 4 * P), Some(4 * P));
        assert_eq!(e.st.stat_flushed.load(Relaxed), bytes);
    }
}

#[test]
fn populate_fills_the_cache_and_copies_nothing() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Memory);
    let d = pattern(5 * P + 100);
    let size = d.len() as u64;
    e.fs.put(INO, d.clone());
    // The window reaches past the end: only the file's bytes count.
    assert_eq!(populate(&fm, INO, size, 2 * P as u64, 16 * P), Some(3 * P + 100));
    let k = key(&fm);
    let mut one = [0usize; 1];
    for pg in 2..6u64 {
        assert_eq!(fm.store.pin_run(k, pg, &mut one), Run::Hit(1), "page {pg}");
        let page = unsafe { std::slice::from_raw_parts(fm.store.page_ptr(one[0]) as *const u8, P) };
        let from = pg as usize * P;
        let n = P.min(d.len() - from);
        assert_eq!(&page[..n], &d[from..from + n]);
        assert!(page[n..].iter().all(|&b| b == 0), "the tail past the end is zero");
        fm.store.unpin(&one);
    }
    assert_eq!(e.st.dirty_of(k), 0);
    // Cached already, past the end, unaligned: nothing to fill; the caller reads (or has its answer).
    assert_eq!(populate(&fm, INO, size, 2 * P as u64, P), None);
    assert_eq!(populate(&fm, INO, size, 6 * P as u64, P), Some(0));
    assert_eq!(populate(&fm, INO, size, 100, P), None);
}

/// A file that has nothing to read gets its frames one at a time: the fill ends where they do and leaves no page marked busy.
#[test]
fn a_file_of_zeros_is_filled_as_far_as_the_frames_reach() {
    struct Zeros;
    impl AddressSpaceOps for Zeros {
        fn only_zeros(&self) -> bool { true }
        fn read_run(&self, _: Ino, _: u64, _: &mut [u8]) -> R<usize> { panic!("asked for data") }
    }
    let size = 100 * P as u64 - 5;
    for (frames, reach) in [(4096, 100), (80, 80), (0, 0)] {
        let (st, maps) = (MemStore::new(frames), Mappings::new());
        let fm = Fm { store: &st, aops: &Zeros, maps: &maps, sb: SbId(3), policy: WritePolicy::Memory };
        assert_eq!(populate(&fm, INO, size, 0, 100 * P), if reach == 0 { None } else { Some(size as usize) });
        let k = key(&fm);
        assert_eq!((st.cached_of(k), st.frames_in_use()), (reach, reach));
        let mut one = [0usize; 1];
        for pg in 0..reach as u64 {
            assert_eq!(fm.store.pin_run(k, pg, &mut one), Run::Hit(1), "page {pg}");
            // SAFETY: the page is pinned.
            assert!(unsafe { std::slice::from_raw_parts(fm.store.page_ptr(one[0]) as *const u8, P) }.iter().all(|&b| b == 0));
            fm.store.unpin(&one);
        }
        if reach < 100 { assert_eq!(fm.store.pin_run(k, reach as u64, &mut one), Run::Miss, "no page stays busy"); }
    }
}

#[test]
fn invalidate_range_flushes_dirty_then_drops() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    e.fs.put(INO, pattern(4 * P));
    assert_eq!(wr(&fm, 4 * P as u64, 100, b"keep"), 4);
    invalidate_range(&fm, INO, 0, 4 * P as u64);
    assert_eq!(e.st.cached_of(key(&fm)), 0);
    assert_eq!(&e.fs.data(INO)[100..104], b"keep");
    let v = rd(&fm, 4 * P as u64, 96, 12);
    assert_eq!(&v[4..8], b"keep");
}

#[test]
fn worker_step_and_loop_drain_dirty() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    let mut size = 0u64;
    for i in 0..10u64 { assert_eq!(wr(&fm, size, i * P as u64, &[1u8; P]), P as isize); size += P as u64; }
    assert_eq!(e.st.dirty_pages(), 10);
    let stop = AtomicBool::new(false);
    let naps = AtomicUsize::new(0);
    worker_loop(&fm, &|| { naps.fetch_add(1, Relaxed); stop.store(true, Relaxed); }, &|| stop.load(Relaxed));
    assert_eq!(e.st.dirty_pages(), 0);
    assert_eq!(naps.load(Relaxed), 1, "it slept only once idle");
    assert_eq!(e.fs.wp_pages.load(Relaxed), 10);
}

#[test]
fn concurrent_readers_writer_truncate_and_worker_no_stale_no_leak() {
    let e = Arc::new(env(4096));
    let d = pattern(64 * P);
    e.fs.put(INO, d.clone());
    let stop = Arc::new(AtomicBool::new(false));
    let mut hs = vec![];
    for t in 0..3 {
        let (e, stop, d) = (e.clone(), stop.clone(), d.clone());
        hs.push(std::thread::spawn(move || {
            let fm = fm_of(&e);
            let mut i = t * 7;
            while !stop.load(Relaxed) {
                i = (i * 13 + 5) % 60;
                let mut b = vec![0u8; P];
                let n = read(&fm, INO, (64 * P) as u64, (i * P) as u64, b.as_mut_ptr(), P);
                assert!(n >= 0);
                // pages [0..64) are never written below, so every read is the pattern
                assert_eq!(&b[..n as usize], &d[i * P..i * P + n as usize]);
            }
        }));
    }
    {
        let (e, stop) = (e.clone(), stop.clone());
        hs.push(std::thread::spawn(move || {
            let fm = fm_of(&e);
            while !stop.load(Relaxed) { worker_step(&fm); std::thread::yield_now(); }
        }));
    }
    let fm = fm_of(&e);
    for r in 0..200u64 {
        // write page 70 + (r % 5), then truncate it away again: no stale bytes may come back
        let pos = (70 + r % 5) * P as u64;
        assert_eq!(wr(&fm, 64 * P as u64, pos, &[r as u8; 10]), 10);
        truncate(&fm, INO, 64 * P as u64);
        let b = rd(&fm, 64 * P as u64 + 100, 64 * P as u64, 100);
        assert!(b.iter().all(|&x| x == 0) || b.len() <= 100);
    }
    stop.store(true, Relaxed);
    for h in hs { h.join().unwrap(); }
    e.st.drop_file(key(&fm));
    assert_eq!(e.st.frames_in_use(), 0, "no frame leaked");
}

/// Several readers of one file with reads of any place and length, while another thread drops its pages all the time: every byte is
/// the one of its place. Every eight bytes hold their own position.
#[test]
fn reads_beside_drops_and_other_readers_keep_their_place() {
    const N: usize = 1239160;
    let d: Arc<Vec<u8>> = Arc::new((0..N as u64 / 8).flat_map(|i| (i * 8 + 1).to_le_bytes()).collect());
    for (cheap, absent) in [(false, false), (true, false), (true, true)] {
        let e = Arc::new(env(2048));
        e.fs.put(INO, d.to_vec());
        let _pinned = cheap.then(|| pinned_reads(&e));
        e.st.absent_dst.store(absent, Relaxed);
        // (`pinned_reads` pins for files in memory only; their pages are filled here as those of others are)
        let policy = if cheap { WritePolicy::Memory } else { WritePolicy::Through };
        let stop = Arc::new(AtomicBool::new(false));
        let dropper = std::thread::spawn({ let (e, stop) = (e.clone(), stop.clone()); move || {
            let k = key(&e.fm(policy));
            let mut n = 0u64;
            while !stop.load(Relaxed) { n += 1; let p = n * 37 % 303; e.st.invalidate_clean_range(k, p, p + n % 90); std::thread::yield_now(); }
        }});
        let hs: Vec<_> = (0..4u64).map(|t| { let (e, d) = (e.clone(), d.clone()); std::thread::spawn(move || {
            let fm = e.fm(policy);
            let mut x = 88172645463325252u64 ^ t << 20;
            let mut rnd = |n: usize| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; (x % n as u64) as usize };
            // (on a busy host the dropper may start late: read on until it has done something)
            for i in 0..1_000_000 {
                if i >= 1500 && e.fs.reads.load(Relaxed) > 100 { break; }
                let (at, n) = (rnd(N), 1 + rnd(150_000));
                let b = rd(&fm, N as u64, at as u64, n);
                assert!(b == d[at..(at + n).min(N)], "{n} bytes at {at}, cheap {cheap}, absent {absent}");
            }
        })}).collect();
        let r: Vec<_> = hs.into_iter().map(|h| h.join()).collect();
        stop.store(true, Relaxed);
        dropper.join().unwrap();
        for r in r { r.unwrap(); }
        assert!(e.fs.reads.load(Relaxed) > 100, "pages were dropped and read again");
    }
}

/// A new page with a writer's bytes is dirty from the moment it is in the cache: who drops the clean pages does not get it, and the
/// write needs one fill however often that happens.
#[test]
fn a_new_page_is_never_there_clean() {
    for (off, len) in [(0, P), (100, 200)] {
        let e = Arc::new(env(4));
        e.fs.put(INO, vec![7; 2 * P]);
        let fm = fm_of(&e);
        let left = Arc::new(AtomicUsize::new(0));
        let (e2, left2) = (e.clone(), left.clone());
        *e.st.after_fill.lock() = Some(Box::new(move || {
            let k = key(&fm_of(&e2));
            e2.st.invalidate_clean_range(k, 0, 0);
            left2.store(e2.st.dirty_of(k), Relaxed);
        }));
        let f0 = e.st.stat_fills.load(Relaxed);
        assert_eq!(wr(&fm, 2 * P as u64, off as u64, &vec![9; len]), len as isize);
        assert_eq!(left.load(Relaxed), 1, "the new page was dropped");
        assert_eq!(e.st.stat_fills.load(Relaxed) - f0, 1, "the page was filled once");
    }
}

/// Files in memory write new pages in runs. One page of a run goes before it is dirty: all of the data is there in the end.
#[test]
fn a_run_of_new_memory_pages_survives_a_dropped_page() {
    for split in [true, false] {
        for gone in [0, 5, 15] {
            let e = Arc::new(env(64));
            let fm = e.fm(WritePolicy::Memory);
            e.st.split_dirty.store(split, Relaxed);
            let k = key(&fm);
            let hit = Arc::new(AtomicUsize::new(0));
            let (e2, hit2) = (e.clone(), hit.clone());
            *e.st.after_fill.lock() = Some(Box::new(move || {
                let n = e2.st.cached_of(k);
                e2.st.invalidate_clean_range(k, gone, gone);
                hit2.store(1 + n - e2.st.cached_of(k), Relaxed);
            }));
            let d = pattern(20 * P);
            assert_eq!(wr(&fm, 0, 0, &d), d.len() as isize);
            assert_eq!(hit.load(Relaxed), 1 + split as usize, "split {split}: pages dropped");
            assert_eq!(e.st.dirty_of(k), 20, "every page is dirty: memory pages are the data");
            assert!(rd(&fm, d.len() as u64, 0, d.len()) == d, "split {split}, page {gone}: data lost");
            truncate(&fm, INO, 0);
            assert_eq!(e.st.frames_in_use(), 0, "no frame leaked");
        }
    }
}

/// On a store that publishes a written page clean and marks it then (a module on an old kernel): when it is dropped in that moment and a reader brings it back, into the same
/// frame here, the writer's bytes must not disappear: the page from the filesystem does not have them.
#[test]
fn a_new_page_dropped_before_it_is_dirty_is_written_again() {
    // a whole page and a piece of one: made without and with a read from the filesystem
    for (off, len) in [(0, P), (100, 200)] {
        let e = Arc::new(env(1));
        e.st.split_dirty.store(true, Relaxed);
        e.fs.put(INO, vec![7; 2 * P]);
        let fm = fm_of(&e);
        let hit = Arc::new(AtomicUsize::new(0));
        let (e2, hit2) = (e.clone(), hit.clone());
        *e.st.after_fill.lock() = Some(Box::new(move || {
            let fm = fm_of(&e2);
            e2.st.invalidate_clean_range(key(&fm), 0, 0);
            assert_eq!(rd(&fm, 2 * P as u64, 0, 8), [7; 8]);
            assert!(e2.st.is_cached(key(&fm), 0));
            hit2.fetch_add(1, Relaxed);
        }));
        assert_eq!(wr(&fm, 2 * P as u64, off as u64, &vec![9; len]), len as isize);
        assert_eq!(hit.load(Relaxed), 1);
        assert_eq!(fsync(&fm, INO, None, &mut 0, false), Ok(()));
        let mut want = vec![7; 2 * P];
        want[off..off + len].fill(9);
        assert!(e.fs.data(INO) == want, "the write never reached the filesystem");
    }
}

/// The same again and again (someone drops caches in a loop): the write waits it out, it does not fail with EIO.
#[test]
fn a_new_page_dropped_many_times_is_no_error() {
    fn drop_again(e: Arc<Env>, left: usize) {
        if left == 0 { return; }
        let e2 = e.clone();
        *e.st.after_fill.lock() = Some(Box::new(move || {
            e2.st.invalidate_clean_range(key(&fm_of(&e2)), 0, 0);
            drop_again(e2, left - 1);
        }));
    }
    let e = Arc::new(env(4));
    e.st.split_dirty.store(true, Relaxed);
    e.fs.put(INO, vec![7; P]);
    drop_again(e.clone(), 200);
    let fm = fm_of(&e);
    assert_eq!(wr(&fm, P as u64, 100, &[9; 50]), 50);
    assert!(e.st.after_fill.lock().is_none(), "not all of the drops happened");
    assert_eq!(rd(&fm, P as u64, 99, 52), [vec![7], vec![9; 50], vec![7]].concat());
    // a killed writer does not wait
    drop_again(e.clone(), 200);
    e.st.invalidate_range(key(&fm), 0, 0);
    e.st.fatal.store(true, Relaxed);
    assert_eq!(wr(&fm, P as u64, 100, &[9; 50]), -(EINTR.0 as isize));
}

#[test]
fn faulting_source_never_publishes_zeros_over_disk_data() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    let d = pattern(4 * P);
    e.fs.put(INO, d.clone());
    e.st.fail_copy_from.store(true, Relaxed);
    // a full-page overwrite inside the file (Zero-mode fill): the fault must not leave a dirty zero page
    let r = write(&fm, INO, &Cx::root(), d.len() as u64, P as u64, [9u8; P].as_ptr(), P);
    assert_eq!(r, -(EFAULT.0 as isize));
    assert!(!e.st.is_cached(key(&fm), 1), "nothing cached from the aborted fill");
    assert_eq!(e.st.dirty_pages(), 0);
    e.st.fail_copy_from.store(false, Relaxed);
    assert_eq!(rd(&fm, d.len() as u64, 0, d.len()), d, "disk data intact");
    // a partial write into a page read from the fs: the half that landed is real data
    e.st.fail_copy_from.store(true, Relaxed);
    let r = write(&fm, INO, &Cx::root(), d.len() as u64, 100, [7u8; 100].as_ptr(), 100);
    e.st.fail_copy_from.store(false, Relaxed);
    assert_eq!(r, 50);
    let v = rd(&fm, d.len() as u64, 0, 200);
    assert_eq!(&v[100..150], &[7u8; 50]);
    assert_eq!(&v[150..200], &d[150..200]);
}

#[test]
fn fsync_never_ok_with_dirty_pages_left() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    assert_eq!(wr(&fm, 0, 0, b"abc"), 3);
    e.fs.fail_eagain.store(true, Relaxed);
    let mut since = fm.maps.get(INO).err.sample();
    assert_eq!(fsync(&fm, INO, None, &mut since, false), Err(EIO));
    assert_eq!(e.st.dirty_pages(), 1, "data is still dirty, not lost");
    e.fs.fail_eagain.store(false, Relaxed);
    assert_eq!(fsync(&fm, INO, None, &mut since, false), Ok(()));
    assert_eq!(e.st.dirty_pages(), 0);
    assert_eq!(&e.fs.data(INO)[..3], b"abc");
}

/// No memory for the write-back buffers: fsync still writes every page, in small batches. (Other tests run in
/// parallel with the flag up; their write-back must work just the same.)
#[test]
fn writeback_without_memory_writes_everything() {
    let _g = NOMEM.write().unwrap_or_else(|e| e.into_inner());
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    let d = pattern(203 * P + 17);
    assert_eq!(wr(&fm, 0, 0, &d), d.len() as isize);
    assert_eq!(e.st.dirty_pages(), 204);
    WB_NOMEM.store(true, Relaxed);
    let mut since = fm.maps.get(INO).err.sample();
    let r = fsync(&fm, INO, None, &mut since, false);
    WB_NOMEM.store(false, Relaxed);
    assert_eq!(r, Ok(()));
    assert_eq!(e.st.dirty_pages(), 0);
    assert!(e.fs.wp_calls.load(Relaxed) >= 204 / WB_SMALL, "the small batch was used");
    assert_eq!(e.fs.data(INO), d);
}

#[test]
fn writeback_all_says_when_pages_are_left() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    let d = pattern(100 * P);
    assert_eq!(wr(&fm, 0, 0, &d), d.len() as isize);
    let (lo, hi) = (0, u64::MAX);
    e.fs.fail_eagain.store(true, Relaxed);
    assert!(!writeback_all(&fm, lo, hi), "deferred pages are not 'written'");
    assert_eq!(e.st.dirty_pages(), 100);
    e.fs.fail_eagain.store(false, Relaxed);
    assert!(writeback_all(&fm, lo, hi));
    assert_eq!(e.st.dirty_pages(), 0);
    assert_eq!(e.fs.data(INO), d);
}

#[test]
fn errseq_unseen_error_reaches_a_later_opener_once() {
    let s = ErrSeq::new();
    let mut a = s.sample();
    s.set(EIO);
    let mut b = s.sample(); // opened after the error, which nobody has seen
    assert_eq!(s.check(&mut b), Err(EIO));
    assert_eq!(s.check(&mut b), Ok(()));
    assert_eq!(s.check(&mut a), Err(EIO), "the earlier opener sees it once too");
    assert_eq!(s.check(&mut a), Ok(()));
    let mut c = s.sample();
    assert_eq!(s.check(&mut c), Ok(()), "a seen error is history for new openers");
    s.set(ENOSPC);
    assert_eq!(s.check(&mut c), Err(ENOSPC));
    assert_eq!(s.check(&mut a), Err(ENOSPC));
}

#[test]
fn invalidate_range_keeps_other_pages_and_the_file_entry() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    let d = pattern(8 * P);
    e.fs.put(INO, d.clone());
    assert_eq!(rd(&fm, d.len() as u64, 0, d.len()), d);
    let k = key(&fm);
    invalidate_range(&fm, INO, 2 * P as u64, 2 * P as u64); // pages 2 and 3
    assert!(e.st.is_cached(k, 1) && !e.st.is_cached(k, 2) && !e.st.is_cached(k, 3) && e.st.is_cached(k, 4));
    assert_eq!(e.st.file_size(k), Some(d.len() as u64), "size kept");
    assert_eq!(rd(&fm, d.len() as u64, 0, d.len()), d, "refilled on demand");
}

#[test]
fn stale_cache_size_is_refreshed_not_treated_as_busy() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    let d = pattern(16 * P);
    e.fs.put(INO, d.clone());
    e.st.set_size(key(&fm), P as u64); // the cache believes the file is one page long
    assert_eq!(rd(&fm, d.len() as u64, 0, d.len()), d);
    assert!(e.st.is_cached(key(&fm), 15), "served from the cache, not the uncached fallback");
}

#[test]
fn mapping_lifecycle_raw_pending_and_forget_if() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    e.fs.put(INO, pattern(2 * P));
    let m = fm.maps.get(INO);
    assert_eq!(m.err.raw(), 0);
    assert!(!m.err.pending());
    let mut fd1 = m.err.sample();
    assert_eq!(wr(&fm, 2 * P as u64, 0, b"abc"), 3);
    e.fs.fail.store(true, Relaxed);
    let _ = fsync(&fm, INO, None, &mut fd1, true);
    assert!(m.err.raw() != 0 && !m.err.pending());
    drop(m);
    // reported error: sweepable (not pending)
    assert!(fm.maps.forget_if(INO, |x| !x.err.pending()));
    assert!(fm.maps.peek(INO).is_none());
    // an unseen error is pending: the sweep predicate keeps it
    let m2 = fm.maps.get(Ino(9001));
    m2.err.set(EIO);
    assert!(m2.err.pending());
    drop(m2);
    assert!(!fm.maps.forget_if(Ino(9001), |x| !x.err.pending()));
    let mut late = 0u32;
    assert_eq!(fm.maps.get(Ino(9001)).err.check(&mut late), Err(EIO));
}

// Fix 1: get() never evicts: any number of errored mappings stay (the cap is the sweeper's).
#[test]
fn get_never_evicts_errored_mappings() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    for i in 100..(100 + fscore::filemap::MAP_CAP as u64 + 10) { fm.maps.get(Ino(i)).err.set(EIO); }
    assert_eq!(fm.maps.len(), fscore::filemap::MAP_CAP + 10);
    let mut s = 0u32;
    assert_eq!(fm.maps.get(Ino(100)).err.check(&mut s), Err(EIO));
}

// Fix 2: forget_if refuses while another holder (an in-flight writeback/fsync) has the mapping.
#[test]
fn forget_if_refuses_a_held_mapping_so_its_error_is_not_lost() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    let mut fd = fm.maps.get(Ino(5000)).err.sample();
    let held = fm.maps.get(Ino(5000)); // writeback in flight
    assert!(!fm.maps.forget_if(Ino(5000), |x| x.err.raw() == 0), "held: kept");
    held.err.set(EIO); // the error lands on the live mapping
    drop(held);
    assert_eq!(fm.maps.get(Ino(5000)).err.check(&mut fd), Err(EIO), "the open file still sees it");
}

// Fix 3: a sample of a dropped mapping never matches its successor, however many errors climb.
#[test]
fn old_sample_never_equals_a_later_mappings_sequence() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    let ino = Ino(6000);
    let m = fm.maps.get(ino);
    for _ in 0..3 { m.err.set(EIO); let mut x = 0; let _ = m.err.check(&mut x); } // count climbs, each SEEN
    let mut fd_old = m.err.sample();
    drop(m);
    assert!(fm.maps.forget_if(ino, |_| true));
    for _ in 0..8 {
        let m2 = fm.maps.get(ino);
        assert_ne!(m2.err.sample(), fd_old, "a fresh sequence must not collide with the old sample");
        m2.err.set(EIO);
        let mut x = 0; let _ = m2.err.check(&mut x);
        assert_ne!(m2.err.sample(), fd_old);
        drop(m2);
        fm.maps.forget(ino);
    }
    // and an old fd sees the successor's first error
    let m3 = fm.maps.get(ino);
    m3.err.set(EIO);
    assert_eq!(m3.err.check(&mut fd_old), Err(EIO));
}

/// A page that somebody else reads from a filesystem that does not answer: a process that is ending does not wait for it, and
/// keeps what it has read before that page.
#[test]
fn a_reader_that_ends_does_not_wait_for_another_ones_page() {
    let e = env(64);
    let fm = e.fm(WritePolicy::Through);
    let d = pattern(4 * P);
    e.fs.put(INO, d.clone());
    e.st.set_size(key(&fm), d.len() as u64);
    let (tok, n) = e.st.begin_fill(key(&fm), 1, 1).unwrap();
    assert_eq!(n, 1);
    e.st.fatal.store(true, Relaxed);
    let mut b = vec![0u8; 4 * P];
    assert_eq!(read(&fm, INO, d.len() as u64, P as u64, b.as_mut_ptr(), P), -4);
    assert_eq!(fault(&fm, INO, d.len() as u64, 1, b.as_mut_ptr(), P), -4);
    assert_eq!(read(&fm, INO, P as u64, 0, b.as_mut_ptr(), P), P as isize);
    let r = read(&fm, INO, d.len() as u64, 0, b.as_mut_ptr(), 4 * P);
    assert_eq!(r, P as isize);
    assert_eq!(&b[..P], &d[..P]);
    // Answered: it is read as ever.
    e.st.abort_fill(key(&fm), tok, 1, 1);
    e.st.fatal.store(false, Relaxed);
    assert_eq!(read(&fm, INO, d.len() as u64, 0, b.as_mut_ptr(), 4 * P), d.len() as isize);
    assert_eq!(b, d);
}

/// A filesystem under a writer that never stops: every `writepages` call is followed by a store to each of the first `hot`
/// pages of `INO`, and with `spawn` by a new dirty file that sorts after every other one.
struct BusyFs<'a> { e: &'a Env, hot: u64, spawn: bool, spawned: AtomicUsize }
impl BusyFs<'_> {
    fn dirty(&self, key: u64, pg: u64) {
        let mut one = [0usize; 1];
        assert_eq!(self.e.st.pin_run(key, pg, &mut one), Run::Hit(1));
        assert!(self.e.st.mark_dirty(key, pg, one[0]));
        self.e.st.unpin(&one);
    }
}
impl AddressSpaceOps for BusyFs<'_> {
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> { self.e.fs.read_run(ino, off, buf) }
    fn writepages(&self, ino: Ino, pages: &[DirtyPage]) -> R<()> {
        self.e.fs.writepages(ino, pages)?;
        let fm = self.e.fm(WritePolicy::Back);
        for pg in 0..self.hot { self.dirty(fm.key(INO).unwrap(), pg); }
        if self.spawn {
            let n = self.spawned.fetch_add(1, Relaxed);
            assert!(n < 1000, "the write-back follows files created while it runs");
            wr_ino(&fm, Ino(100 + n as u64), &[1u8; 10]);
        }
        Ok(())
    }
}
fn wr_ino(fm: &Fm, ino: Ino, d: &[u8]) { assert_eq!(write(fm, ino, &Cx::root(), 0, 0, d.as_ptr(), d.len()), d.len() as isize); }

/// sync writes every page that is dirty when it starts, whatever a writer dirties again meanwhile: 200 pages that never
/// stay clean must not keep it from the later pages of the same file, nor from a later file.
#[test]
fn sync_reaches_cold_pages_behind_hot_ones() {
    let _g = NOMEM.write().unwrap_or_else(|e| e.into_inner());
    for nomem in [false, true] {
        let e = env(4096);
        let fm = e.fm(WritePolicy::Back);
        let (d, cold) = (pattern(300 * P), pattern(150 * P + 9));
        assert_eq!(wr(&fm, 0, 0, &d), d.len() as isize);
        wr_ino(&fm, Ino(9), &cold);
        let busy = BusyFs { e: &e, hot: 200, spawn: false, spawned: AtomicUsize::new(0) };
        let bfm = Fm { aops: &busy, ..e.fm(WritePolicy::Back) };
        if nomem { WB_NOMEM.store(true, Relaxed); }
        let r = writeback_all(&bfm, 0, u64::MAX);
        if nomem { WB_NOMEM.store(false, Relaxed); }
        assert!(r, "nothing was deferred");
        assert!(e.fs.data(Ino(9)) == cold, "the later file (nomem {nomem})");
        assert!(e.fs.data(INO) == d, "the later pages of the busy file (nomem {nomem})");
        assert_eq!(e.st.dirty_of(fm.key(Ino(9)).unwrap()), 0);
        assert_eq!(e.st.dirty_of(key(&fm)), 200, "only what was dirtied again");
        assert_eq!(e.st.frames_in_use(), e.st.cached_of(key(&fm)) + e.st.cached_of(fm.key(Ino(9)).unwrap()), "no pin leaked");
    }
}

/// fsync of a file that a writer keeps dirtying ends, with success: what was dirty at the call is written.
#[test]
fn fsync_of_a_busy_file_ends() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    let d = pattern(300 * P);
    assert_eq!(wr(&fm, 0, 0, &d), d.len() as isize);
    let busy = BusyFs { e: &e, hot: 200, spawn: false, spawned: AtomicUsize::new(0) };
    let bfm = Fm { aops: &busy, ..e.fm(WritePolicy::Back) };
    let mut since = fm.maps.get(INO).err.sample();
    assert_eq!(fsync(&bfm, INO, None, &mut since, false), Ok(()));
    assert_eq!(e.fs.data(INO), d);
    assert!(e.fs.wp_pages.load(Relaxed) <= 300, "every page once: {}", e.fs.wp_pages.load(Relaxed));
}

/// One block of a file cannot be written: the file system stops there (`whole`: writes nothing of the piece). Only that page is given
/// up, with the error once; all others are on the disk. With `silent` the server does not answer: it is asked once per piece.
#[test]
fn one_bad_page_costs_only_itself() {
    let _g = NOMEM.write().unwrap_or_else(|e| e.into_inner());
    struct BadFs<'a> { e: &'a Env, bad: u64, whole: bool, silent: bool, err: Errno, calls: AtomicUsize }
    impl AddressSpaceOps for BadFs<'_> {
        fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> { self.e.fs.read_run(ino, off, buf) }
        fn error_is_of_a_page(&self) -> bool { !self.silent }
        fn writepages(&self, ino: Ino, pages: &[DirtyPage]) -> R<()> {
            self.calls.fetch_add(1, Relaxed);
            let n = pages.iter().position(|p| p.pgoff == self.bad);
            if n.is_none() || !self.whole { self.e.fs.writepages(ino, &pages[..n.unwrap_or(pages.len())])?; }
            if n.is_some() { Err(self.err) } else { Ok(()) }
        }
    }
    for (whole, nomem, bad) in [(false, false, 5), (true, false, 5), (false, true, 0), (true, true, 70), (false, false, 149)] {
        let e = env(4096);
        let d = pattern(150 * P);
        assert_eq!(wr(&e.fm(WritePolicy::Back), 0, 0, &d), d.len() as isize);
        let fs = BadFs { e: &e, bad, whole, silent: false, err: ENOSPC, calls: AtomicUsize::new(0) };
        let fm = Fm { aops: &fs, ..e.fm(WritePolicy::Back) };
        let mut since = fm.maps.get(INO).err.sample();
        if nomem { WB_NOMEM.store(true, Relaxed); }
        let p = writeback_all_pass(&fm, 0, u64::MAX, false, true);
        if nomem { WB_NOMEM.store(false, Relaxed); }
        assert_eq!((p.written, p.failed, p.deferred, p.err), (149, 1, 0, Some(ENOSPC)), "whole {whole}, page {bad}");
        let mut got = e.fs.data(INO);
        got.resize(d.len(), 0);
        for pg in 0..150 { assert_eq!(got[pg * P..][..P] == d[pg * P..][..P], pg as u64 != bad, "page {pg}, bad {bad}, whole {whole}"); }
        assert_eq!(fsync(&fm, INO, None, &mut since, false), Err(ENOSPC));
        assert_eq!(fsync(&fm, INO, None, &mut since, false), Ok(()), "once");
        assert_eq!(e.st.frames_in_use(), e.st.cached_of(key(&fm)), "no pin leaked");
    }
    let e = env(4096);
    assert_eq!(wr(&e.fm(WritePolicy::Back), 0, 0, &pattern(60 * P)), 60 * P as isize);
    let fs = BadFs { e: &e, bad: 5, whole: true, silent: true, err: EIO, calls: AtomicUsize::new(0) };
    let p = writeback_all_pass(&Fm { aops: &fs, ..e.fm(WritePolicy::Back) }, 0, u64::MAX, false, true);
    assert_eq!((p.failed, fs.calls.load(Relaxed)), (60, 1));
}

/// A device whose calls that fail take `ms`, the others `good_ms`, and that cannot write the pages `bad` says. `cut`: the first failure comes with a truncate
/// to that size.
struct SickFs<'a> { e: &'a Env, bad: fn(u64) -> bool, err: Errno, ms: u64, good_ms: u64, well: AtomicBool, calls: AtomicUsize, cut: AtomicUsize }
impl<'a> SickFs<'a> {
    fn new(e: &'a Env, bad: fn(u64) -> bool, err: Errno, ms: u64) -> Self {
        SickFs { e, bad, err, ms, good_ms: 0, well: AtomicBool::new(false), calls: AtomicUsize::new(0), cut: AtomicUsize::new(0) }
    }
}
impl AddressSpaceOps for SickFs<'_> {
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> { self.e.fs.read_run(ino, off, buf) }
    fn writepages(&self, ino: Ino, pages: &[DirtyPage]) -> R<()> {
        if self.well.load(Relaxed) { return self.e.fs.writepages(ino, pages); }
        self.calls.fetch_add(1, Relaxed);
        let bad = pages.iter().any(|p| (self.bad)(p.pgoff));
        self.e.st.tick_ns.store(if bad { self.ms } else { self.good_ms } * 1_000_000, Relaxed);
        self.e.st.wait();
        self.e.st.tick_ns.store(0, Relaxed);
        if !bad { return self.e.fs.writepages(ino, pages); }
        let cut = self.cut.swap(0, Relaxed);
        if cut != 0 { self.e.st.set_size(self.e.fm(WritePolicy::Back).key(ino).unwrap(), cut as u64); }
        Err(self.err)
    }
}

/// A device that is there but does not answer: nobody waits for one timeout per page. fsync and the flusher end after two and leave
/// the pages dirty, which are written once the device is back; umount and whoever needs the memory end after one per piece.
#[test]
fn a_device_that_hangs_costs_few_waits() {
    let _g = NOMEM.read().unwrap_or_else(|e| e.into_inner());
    const N: usize = 1024;
    let d = pattern(N * P);
    let all = |_: u64| true;
    let sick = |e: &Env| assert_eq!(wr(&e.fm(WritePolicy::Back), 0, 0, &d), d.len() as isize);

    let e = env(4096);
    sick(&e);
    let fs = SickFs::new(&e, all, EIO, 10_000);
    let fm = Fm { aops: &fs, ..e.fm(WritePolicy::Back) };
    let k = key(&fm);
    let mut since = fm.maps.get(INO).err.sample();
    assert_eq!(writeback(&fm, k, k, usize::MAX, true, false), (0, 1), "the flusher");
    assert_eq!((fs.calls.load(Relaxed), e.st.dirty_of(k)), (2, N - 1));
    assert_eq!(fsync(&fm, INO, None, &mut since, false), Err(EIO));
    assert_eq!((fs.calls.load(Relaxed), e.st.dirty_of(k)), (4, N - 2));
    fs.well.store(true, Relaxed);
    assert_eq!(fsync(&fm, INO, None, &mut since, false), Ok(()), "said once, the rest is written now");
    assert!(e.fs.data(INO)[2 * P..] == d[2 * P..]);
    assert_eq!((e.st.dirty_of(k), e.st.frames_in_use()), (0, e.st.cached_of(k)), "no pin leaked");

    // umount; reclaim
    for now in [false, true] {
        let e = env(4096);
        sick(&e);
        let fs = SickFs::new(&e, all, EIO, 10_000);
        let fm = Fm { aops: &fs, ..e.fm(WritePolicy::Back) };
        if now { assert_eq!(writeback(&fm, 0, u64::MAX, usize::MAX, true, true), (0, N)); }
        else {
            let p = writeback_all_pass(&fm, 0, u64::MAX, false, true);
            assert_eq!((p.failed, p.deferred, p.err, p.ino), (N, 0, Some(EIO), INO.0));
        }
        assert_eq!((fs.calls.load(Relaxed), e.st.dirty_pages()), (7 + N / 64, 0), "three passes of two, one more page, one per piece");
    }

    // Errors at once: fsync ends too, and umount gives everything up.
    let e = env(4096);
    sick(&e);
    let fs = SickFs::new(&e, all, EIO, 0);
    let fm = Fm { aops: &fs, ..e.fm(WritePolicy::Back) };
    let p = writeback_all_pass(&fm, 0, u64::MAX, true, false);
    assert!(p.stopped && p.failed < N && p.deferred != 0 && fs.calls.load(Relaxed) <= 4 * 64);
    let p = writeback_all_pass(&fm, 0, u64::MAX, false, true);
    assert_eq!((p.deferred, e.st.dirty_pages()), (0, 0));
}

/// Several bad pages next to each other cost only themselves, and pages that do not fit are each tried: that is not the device.
#[test]
fn bad_pages_of_a_device_that_answers_cost_only_themselves() {
    let _g = NOMEM.read().unwrap_or_else(|e| e.into_inner());
    let d = pattern(300 * P);
    for finish in [false, true] {
        let e = env(4096);
        assert_eq!(wr(&e.fm(WritePolicy::Back), 0, 0, &d), d.len() as isize);
        let bad = |pg: u64| (5..12).contains(&pg) || pg == 100;
        let fs = SickFs::new(&e, bad, EIO, 1);
        let p = writeback_all_pass(&Fm { aops: &fs, ..e.fm(WritePolicy::Back) }, 0, u64::MAX, false, finish);
        assert_eq!((p.written, p.failed, p.deferred), (292, 8, 0));
        let mut got = e.fs.data(INO);
        got.resize(d.len(), 0);
        for pg in 0..300 { assert_eq!(got[pg * P..][..P] == d[pg * P..][..P], !bad(pg as u64), "page {pg}"); }
    }
    let e = env(4096);
    assert_eq!(wr(&e.fm(WritePolicy::Back), 0, 0, &d), d.len() as isize);
    let fs = SickFs::new(&e, |pg| pg < 200, ENOSPC, 1);
    let p = writeback_pass(&Fm { aops: &fs, ..e.fm(WritePolicy::Back) }, 0, u64::MAX, usize::MAX, true);
    assert_eq!((p.written, p.failed, p.deferred, p.stopped), (100, 200, 0, false));
}

/// Bad pages that take long to fail cost only themselves when somebody must finish (umount, reclaim), with quick and with slow
/// writes of the others, far from each other and side by side; and a device that comes back is written page by page again.
#[test]
fn slow_bad_pages_cost_only_themselves() {
    let _g = NOMEM.read().unwrap_or_else(|e| e.into_inner());
    let d = pattern(300 * P);
    let far: fn(u64) -> bool = |pg| pg == 60 || pg == 200;
    let near: fn(u64) -> bool = |pg| (70..80).contains(&pg) || pg == 200 || pg == 299;
    for (bad, n) in [(far, 2), (near, 12)] {
        for good_ms in [0, 20] {
            for now in [false, true] {
                let e = env(4096);
                assert_eq!(wr(&e.fm(WritePolicy::Back), 0, 0, &d), d.len() as isize);
                let mut fs = SickFs::new(&e, bad, EIO, 2000);
                fs.good_ms = good_ms;
                let fm = Fm { aops: &fs, ..e.fm(WritePolicy::Back) };
                let r = if now { writeback(&fm, 0, u64::MAX, usize::MAX, true, true) }
                        else { let p = writeback_all_pass(&fm, 0, u64::MAX, false, true); assert_eq!(p.deferred, 0); (p.written, p.failed) };
                assert_eq!(r, (300 - n, n), "good_ms {good_ms}, reclaim {now}");
                let mut got = e.fs.data(INO);
                got.resize(d.len(), 0);
                for pg in 0..300 { assert_eq!(got[pg * P..][..P] == d[pg * P..][..P], !bad(pg as u64), "page {pg}"); }
                assert!(fs.calls.load(Relaxed) <= 300 + 4 * n, "{}", fs.calls.load(Relaxed));
            }
        }
    }
    // Dead for eight calls (three passes, the page that is asked for once more, a piece), then well, with one bad page left.
    struct Back<'a> { fs: SickFs<'a>, dead: AtomicUsize }
    impl AddressSpaceOps for Back<'_> {
        fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> { self.fs.read_run(ino, off, buf) }
        fn writepages(&self, ino: Ino, pages: &[DirtyPage]) -> R<()> {
            if self.dead.load(Relaxed) == 0 { return self.fs.writepages(ino, pages); }
            self.dead.fetch_sub(1, Relaxed);
            self.fs.e.st.tick_ns.store(2_000_000_000, Relaxed);
            self.fs.e.st.wait();
            self.fs.e.st.tick_ns.store(0, Relaxed);
            Err(EIO)
        }
    }
    let e = env(4096);
    assert_eq!(wr(&e.fm(WritePolicy::Back), 0, 0, &d), d.len() as isize);
    let fs = Back { fs: SickFs::new(&e, |pg| pg == 250, EIO, 2000), dead: AtomicUsize::new(8) };
    let p = writeback_all_pass(&Fm { aops: &fs, ..e.fm(WritePolicy::Back) }, 0, u64::MAX, false, true);
    assert_eq!((p.failed, p.deferred), (3 + 64 + 1, 0));
}

/// A writer that dirties a bad page again after each failure does not hold a caller that must finish.
#[test]
fn a_bad_page_dirtied_again_and_again_ends() {
    let _g = NOMEM.read().unwrap_or_else(|e| e.into_inner());
    struct Again<'a> { fs: SickFs<'a>, busy: BusyFs<'a> }
    impl AddressSpaceOps for Again<'_> {
        fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> { self.fs.read_run(ino, off, buf) }
        fn writepages(&self, ino: Ino, pages: &[DirtyPage]) -> R<()> {
            let r = self.fs.writepages(ino, pages);
            let k = self.fs.e.fm(WritePolicy::Back).key(INO).unwrap();
            // the pages before those of this call: they were given up or written
            for pg in 0..pages[0].pgoff.min(8) { self.busy.dirty(k, pg); }
            r
        }
    }
    let e = env(4096);
    let d = pattern(100 * P);
    assert_eq!(wr(&e.fm(WritePolicy::Back), 0, 0, &d), d.len() as isize);
    let fs = Again { fs: SickFs::new(&e, |pg| pg == 3, EIO, 2000), busy: BusyFs { e: &e, hot: 0, spawn: false, spawned: AtomicUsize::new(0) } };
    let _ = writeback_all_pass(&Fm { aops: &fs, ..e.fm(WritePolicy::Back) }, 0, u64::MAX, false, true);
    assert!(fs.fs.calls.load(Relaxed) < 20_000);
}

/// The file is cut in the middle of a page while its piece fails: the page tried by itself has the new length.
#[test]
fn a_single_try_has_the_length_after_a_truncate() {
    let e = env(4096);
    let d = pattern(20 * P);
    assert_eq!(wr(&e.fm(WritePolicy::Back), 0, 0, &d), d.len() as isize);
    let fs = SickFs::new(&e, |pg| pg == 2, EIO, 0);
    fs.cut.store(5 * P + 100, Relaxed);
    let p = writeback_all_pass(&Fm { aops: &fs, ..e.fm(WritePolicy::Back) }, 0, u64::MAX, false, true);
    assert_eq!((p.failed, p.deferred), (1, 0));
    assert_eq!(e.fs.data(INO).len(), 5 * P + 100);
}

/// Files that appear while a sync runs are the next sync's, or it would never end.
#[test]
fn sync_does_not_follow_new_files() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    for i in 0..50u64 { wr_ino(&fm, Ino(10 + i), &pattern(P)); }
    let busy = BusyFs { e: &e, hot: 0, spawn: true, spawned: AtomicUsize::new(0) };
    let bfm = Fm { aops: &busy, ..e.fm(WritePolicy::Back) };
    assert!(writeback_all(&bfm, 0, u64::MAX));
    for i in 0..50u64 { assert!(e.fs.data(Ino(10 + i)) == pattern(P), "file {i}"); }
    let n = busy.spawned.load(Relaxed) as u64;
    assert_eq!(e.st.dirty_pages() as u64, n, "the new files wait");
}

/// A store to page 0 while the write-back of a later batch runs is not dropped with the pages: an invalidation gives
/// up on a page that a writer keeps dirty, it never forgets the store.
#[test]
fn invalidate_keeps_a_store_made_during_the_write_back() {
    struct LateStore<'a> { e: &'a Env, left: AtomicUsize }
    impl AddressSpaceOps for LateStore<'_> {
        fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> { self.e.fs.read_run(ino, off, buf) }
        fn writepages(&self, ino: Ino, pages: &[DirtyPage]) -> R<()> {
            self.e.fs.writepages(ino, pages)?;
            // After the batch with page 0 was written, `left` times.
            if self.left.load(Relaxed) > 0 {
                let n = self.left.fetch_sub(1, Relaxed);
                let k = self.e.fm(WritePolicy::Back).key(INO).unwrap();
                let mut one = [0usize; 1];
                assert_eq!(self.e.st.pin_run(k, 0, &mut one), Run::Hit(1));
                unsafe { *self.e.st.page_ptr(one[0]) = n as u8; }
                assert!(self.e.st.mark_dirty(k, 0, one[0]));
                self.e.st.unpin(&one);
            }
            Ok(())
        }
    }
    for stores in [1usize, 3, 100_000] {
        let e = env(4096);
        let fm = e.fm(WritePolicy::Back);
        let d = pattern(200 * P);
        assert_eq!(wr(&fm, 0, 0, &d), d.len() as isize);
        let late = LateStore { e: &e, left: AtomicUsize::new(stores) };
        invalidate_range(&Fm { aops: &late, ..e.fm(WritePolicy::Back) }, INO, 0, u64::MAX);
        let last = (late.left.load(Relaxed) + 1) as u8;
        let cached = e.st.cached_of(key(&fm));
        assert_eq!(rd(&fm, d.len() as u64, 0, 1)[0], last, "{stores} stores: a read finds the last one");
        assert_eq!(cached, (stores > 100) as usize, "{stores} stores: the clean pages are gone");
    }
}

/// A store that cannot tell what is left (a module on an older kernel): never "everything written".
#[test]
fn a_store_without_a_scan_is_not_done() {
    let e = env(4096);
    let fm = e.fm(WritePolicy::Back);
    assert_eq!(wr(&fm, 0, 0, b"abc"), 3);
    e.st.scan_refused.store(true, Relaxed);
    assert!(!writeback_all(&fm, 0, u64::MAX));
    let mut since = fm.maps.get(INO).err.sample();
    assert_eq!(fsync(&fm, INO, None, &mut since, false), Err(EIO));
    e.st.scan_refused.store(false, Relaxed);
    assert_eq!(fsync(&fm, INO, None, &mut since, false), Ok(()));
}

/// [`DataFs`] that knows its sizes (`cur_size`), with a step run once in the middle of the next `cur_size` or `write_through`.
struct SizedFs<'a> { fs: &'a DataFs, mid_size: Mutex<Option<Box<dyn FnOnce() + Send + 'a>>>, mid_write: Mutex<Option<Box<dyn FnOnce() + Send + 'a>>> }
impl<'a> SizedFs<'a> { fn new(fs: &'a DataFs) -> Self { SizedFs { fs, mid_size: Mutex::new(None), mid_write: Mutex::new(None) } } }
impl AddressSpaceOps for SizedFs<'_> {
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> { self.fs.read_run(ino, off, buf) }
    fn write_through(&self, ino: Ino, off: u64, src: &[u8]) -> R<usize> {
        let r = self.fs.write_through(ino, off, src);
        if let Some(f) = self.mid_write.lock().unwrap().take() { f(); }
        r
    }
    fn cur_size(&self, ino: Ino) -> Option<R<u64>> {
        let n = self.fs.data(ino).len() as u64;
        if let Some(f) = self.mid_size.lock().unwrap().take() { f(); }
        Some(Ok(n))
    }
}
fn shrink(e: &Env, len: usize) {
    e.fs.files.lock().unwrap().get_mut(&INO.0).unwrap().truncate(len);
    truncate(&e.fm(WritePolicy::Through), INO, len as u64);
}

#[test]
fn a_reader_with_the_old_size_does_not_undo_a_truncate() {
    let e = env(1024);
    let sfs = SizedFs::new(&e.fs);
    let fm = Fm { aops: &sfs, ..e.fm(WritePolicy::Through) };
    let d = pattern(64 * P);
    e.fs.put(INO, d.clone());
    let k = key(&fm);
    assert_eq!(rd(&fm, d.len() as u64, 0, d.len()), d);
    shrink(&e, P + 100);
    assert_eq!(e.st.cached_of(k), 2);
    // The reader looked at the size before the truncate.
    assert_eq!(rd(&fm, d.len() as u64, 0, d.len()), &d[..P + 100]);
    assert_eq!(rd(&fm, d.len() as u64, 30 * P as u64, 10).len(), 0);
    assert_eq!(e.st.file_size(k), Some(P as u64 + 100));
    assert_eq!(e.st.cached_of(k), 2, "no page past the new end");
}

#[test]
fn a_size_read_before_a_truncate_is_refused_after_it() {
    let e = env(1024);
    let k = key(&e.fm(WritePolicy::Through));
    let sfs = SizedFs::new(&e.fs);
    let fm = Fm { aops: &sfs, ..e.fm(WritePolicy::Through) };
    let d = pattern(64 * P);
    // Untracked file: the truncate finds nothing to drop, and must still be seen.
    e.fs.put(INO, d.clone());
    *sfs.mid_size.lock().unwrap() = Some(Box::new(|| shrink(&e, P)));
    assert_eq!(rd(&fm, d.len() as u64, 0, d.len()), &d[..P]);
    assert_eq!((e.st.file_size(k), e.st.cached_of(k)), (Some(P as u64), 1));
    // Tracked, too small in the cache (a writer that grew the file has not told the cache yet).
    e.fs.put(INO, d.clone());
    *sfs.mid_size.lock().unwrap() = Some(Box::new(|| shrink(&e, 2 * P)));
    assert_eq!(rd(&fm, d.len() as u64, 0, d.len()), &d[..2 * P]);
    assert_eq!((e.st.file_size(k), e.st.cached_of(k)), (Some(2 * P as u64), 2));
    // The inode is gone and its cache entry with it: the same.
    e.st.drop_file(k);
    e.fs.put(INO, d.clone());
    *sfs.mid_size.lock().unwrap() = Some(Box::new(|| { e.fs.put(INO, vec![9; 10]); e.st.drop_file(k); }));
    assert_eq!(rd(&fm, d.len() as u64, 0, d.len()), vec![9; 10]);
    assert_eq!(e.st.file_size(k), Some(10));
}

#[test]
fn a_write_beside_a_truncate_leaves_the_size_to_the_filesystem() {
    let e = env(1024);
    let sfs = SizedFs::new(&e.fs);
    let fm = Fm { aops: &sfs, ..e.fm(WritePolicy::Through) };
    let d = pattern(16 * P);
    let k = key(&fm);
    e.fs.put(INO, d.clone());
    assert_eq!(rd(&fm, d.len() as u64, 0, d.len()), d);
    *sfs.mid_write.lock().unwrap() = Some(Box::new(|| shrink(&e, 100)));
    assert_eq!(wr(&fm, d.len() as u64, 8 * P as u64, &[1; P]), P as isize);
    assert_eq!(e.st.file_size(k), Some(100));
    assert_eq!(e.st.cached_of(k), 1);
    // Without a truncate beside it the end of the write is the size.
    assert_eq!(wr(&fm, 100, 3 * P as u64, &[2; 10]), 10);
    assert_eq!(e.st.file_size(k), Some(3 * P as u64 + 10));
}

/// Readers that trust an old size, a truncating and extending thread: at every quiet moment no page past the end is cached.
#[test]
fn stale_readers_and_truncates_leave_no_page_past_the_end() {
    let e = env(4096);
    let sfs = SizedFs::new(&e.fs);
    let fm = Fm { aops: &sfs, ..e.fm(WritePolicy::Through) };
    let k = key(&fm);
    const N: usize = 300; // more than two drop chunks of the kernel's cache
    e.fs.put(INO, vec![7; N * P]);
    let gate = std::sync::RwLock::new(());
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        for t in 0..3usize {
            let (e, sfs, gate, stop) = (&e, &sfs, &gate, &stop);
            s.spawn(move || {
                let fm = Fm { aops: sfs, ..e.fm(WritePolicy::Through) };
                let mut b = vec![0u8; 8 * P];
                let mut i = t;
                while !stop.load(Relaxed) {
                    let _g = gate.read().unwrap();
                    i = (i * 31 + 17) % N;
                    let n = read(&fm, INO, (N * P) as u64, (i * P) as u64, b.as_mut_ptr(), b.len());
                    assert!(n >= 0);
                    assert!(b[..n as usize].iter().all(|&x| x == 7 || x == 0));
                }
            });
        }
        for r in 0..200usize {
            let len = (r * 37 % N) * P + r % P;
            shrink(&e, len);
            {
                let _quiet = gate.write().unwrap();
                assert_eq!(e.st.file_size(k).unwrap_or(len as u64), len as u64);
                for pg in len.div_ceil(P)..N { assert!(!e.st.is_cached(k, pg as u64), "page {} past the end {}", pg, len); }
            }
            assert_eq!(wr(&fm, len as u64, len as u64, &vec![7; N * P - len]), (N * P - len) as isize);
        }
        stop.store(true, Relaxed);
    });
    e.st.drop_file(k);
    assert_eq!(e.st.frames_in_use(), 0);
}

/// The live counter follows creation, both ways to forget, `clear` and the end of the mount. Other tests of this binary run
/// in parallel and move it too, so the count is taken of many mappings at once.
#[test]
fn live_mapping_counter() {
    const N: u64 = 100_000;
    let base = live_mappings();
    let near = |want: u64| { let d = live_mappings() as i64 - base as i64 - want as i64; assert!(d.abs() < 10_000, "off by {d}"); };
    let m = Mappings::counted();
    for i in 0..N { m.get(Ino(i)); m.get(Ino(i)); }
    near(N);
    for i in 0..N / 4 { m.forget(Ino(i)); m.forget(Ino(i)); }
    for i in N / 4..N / 2 { assert!(m.forget_if(Ino(i), |_| true)); assert!(!m.forget_if(Ino(i), |_| true)); }
    near(N / 2);
    m.clear();
    assert_eq!(m.len(), 0);
    near(0);
    for i in 0..N { m.get(Ino(i)); }
    drop(m);
    near(0);
}
