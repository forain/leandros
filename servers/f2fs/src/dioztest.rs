//! Direct writes without a copy (`diozc`): which blocks go that way, what the caches hold afterwards, a write that never completes,
//! and power cuts between and inside them, with an fsync writer beside them.
use super::*;
use core::sync::atomic::Ordering::Relaxed;
use crate::diozc::{self, Pin};

/// The buffers of this process are "frames" already: the direct map starts at 0 here.
struct Frames;
impl Pin for Frames {
    fn pin(&self, va: usize, out: &mut [u64]) -> bool { for (i, p) in out.iter_mut().enumerate() { *p = (va + i * BLOCK_SIZE - mm::phys_to_virt(0)) as u64; } true }
    fn unpin(&self, _: &[u64]) {}
}

/// `n` pages of the number `v`.
struct Buf(Vec<u8>, usize);
impl Buf {
    fn new(n: usize, v: u32) -> Buf {
        let mut b = vec![0u8; (n + 1) * BLOCK_SIZE];
        let at = b.as_ptr().align_offset(BLOCK_SIZE);
        for c in b[at..at + n * BLOCK_SIZE].chunks_exact_mut(4) { c.copy_from_slice(&v.to_le_bytes()); }
        Buf(b, at)
    }
    fn ptr(&self) -> u64 { self.0[self.1..].as_ptr() as u64 }
}
fn zc() -> u64 { vfs_server::F2FS_DIO_ZC_BYTES.load(Relaxed) }

/// A direct write of `n` blocks of `v` at block `at`; how many of them went without a copy.
fn direct(port: u32, i: Ino, h: Fh, at: usize, n: usize, v: u32) -> usize {
    let (b, had) = (Buf::new(n, v), zc());
    let r = diozc::write_from(port, h.0 as usize, i.0 as u32, b.ptr(), n * BLOCK_SIZE, (at * BLOCK_SIZE) as u64, 0, &Frames);
    assert_eq!(r, ((n * BLOCK_SIZE) as isize, ((at + n) * BLOCK_SIZE) as u64));
    (zc() - had) as usize / BLOCK_SIZE
}
fn copied(f: &F2fsFs, i: Ino, h: Fh, at: usize, n: usize, v: u32) {
    let b = Buf::new(n, v);
    assert_eq!(f.write_file(i, h, (at * BLOCK_SIZE) as u64, b.ptr() as *const u8, n * BLOCK_SIZE, &cx()), Ok(n * BLOCK_SIZE));
}
/// The number in each block. A block of two is a fault of its own.
fn blocks(b: &[u8]) -> Vec<u32> {
    b.chunks(BLOCK_SIZE).map(|b| {
        let v = u32::from_le_bytes(b[..4].try_into().unwrap());
        assert!(b.chunks_exact(4).all(|c| c == v.to_le_bytes()), "a mixed block");
        v
    }).collect()
}

pub(super) fn run() {
    drivers::nvidia_probe::set_cmdline("f2fs.diozc=1");
    if std::env::var_os("DIOZC_CUTS_ONLY").is_none() { which_blocks(); }
    assert_eq!(in_child(|| { buffer_changes(); 0 }), 0);
    assert_eq!(in_child(|| { never_completes(); 0 }), 0);
    for seed in 1..=std::env::var("DIOZC_SEEDS").map_or(2, |s| s.parse().unwrap()) { power_cuts(seed); }
    drivers::nvidia_probe::set_cmdline("");
}

fn which_blocks() {
    let tmp = Tmp::new();
    let (disk, f, port) = mount_image(tmp.mkfs());
    let i = mk(&f, f.root(), "db", false);
    let (h, _) = f.open(i, 2, &cx()).unwrap();
    let whole = |v: u32| assert_eq!(blocks(&read_all(&f, i)), vec![v; 64]);
    // Past the end of the file, and blocks that no checkpoint has: with a copy.
    assert_eq!(direct(port, i, h, 0, 64, 1), 0);
    assert_eq!(direct(port, i, h, 0, 64, 2), 0);
    f.sync_fs(true).unwrap();
    assert_eq!(direct(port, i, h, 0, 64, 3), 64);
    whole(3);
    // Blocks that only the record of an fsync has.
    let (j, _) = (mk(&f, f.root(), "rec", false), f.sync_fs(true).unwrap());
    let (g, _) = f.open(j, 2, &cx()).unwrap();
    copied(&f, j, g, 0, 64, 1);
    f.fsync(j, g, false).unwrap();
    assert_eq!(direct(port, j, g, 0, 64, 2), 0);
    // Their overwrite went through the journal of this checkpoint: a crash would put it back.
    f.sync_fs(true).unwrap();
    assert_eq!(direct(port, j, g, 0, 64, 3), 0);
    f.sync_fs(true).unwrap();
    assert_eq!(direct(port, j, g, 0, 64, 4), 64);
    assert_eq!(blocks(&read_all(&f, j)), vec![4; 64]);
    f.release(j, g);
    assert_eq!(direct(port, i, h, 0, 64, 5), 64);
    whole(5);
    let phys = with_mount(port, |ms| crate::inode_logical_to_phys(ms, i.0 as u32, 0)).unwrap() as usize;
    let on_disk = |k: usize| blocks(&disk.image()[(phys + k) * BLOCK_SIZE..][..BLOCK_SIZE])[0];
    assert_eq!((on_disk(0), on_disk(63)), (5, 5));
    // The file has new times, and the next fsync flushes the device for data that is not in the cache.
    disk.record();
    f.fsync(i, h, false).unwrap();
    assert!(!disk.recorded().1.is_empty(), "no flush");
    // One dirty block in the middle, and too few before it.
    copied(&f, i, h, 4, 1, 6);
    assert_eq!(direct(port, i, h, 0, 64, 7), 0);
    whole(7);
    f.sync_fs(true).unwrap();
    f.sync_fs(true).unwrap();
    assert_eq!(direct(port, i, h, 0, 64, 8), 64);
    // Not at a page, or shorter than what is worth it.
    assert_eq!(direct(port, i, h, 3, 7, 8), 0);
    f.sync_fs(true).unwrap();
    f.sync_fs(true).unwrap();
    // Somebody writes one of the blocks while the device does: the direct write ends later, so its data stays.
    let redone = diozc::REDONE.load(Relaxed);
    let g = F2fsFs::new(port, false);
    *IN_WRITE.lock().unwrap() = Some(Box::new(move || copied(&g, i, h, 9, 1, 9)));
    assert_eq!(direct(port, i, h, 0, 64, 10), 64);
    assert!(IN_WRITE.lock().unwrap().is_none() && diozc::REDONE.load(Relaxed) > redone);
    whole(10);
    f.sync_fs(true).unwrap();
    assert_eq!((on_disk(0), on_disk(9)), (10, 10));
    f.sync_fs(true).unwrap();
    // The device refuses: the copy does it.
    REFUSE.store(true, Relaxed);
    assert_eq!(direct(port, i, h, 0, 64, 11), 0);
    REFUSE.store(false, Relaxed);
    whole(11);
    // A read-only remount waits for the write that is under way, and there is none after it.
    f.sync_fs(true).unwrap();
    f.sync_fs(true).unwrap();
    let ro = std::sync::Arc::new(std::sync::Mutex::new(None));
    let r = ro.clone();
    *IN_WRITE.lock().unwrap() = Some(Box::new(move || {
        let t = std::thread::spawn(move || { kernel_like(); crate::remount_by_port(port, true, None) });
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!t.is_finished(), "the remount did not wait");
        *r.lock().unwrap() = Some(t);
    }));
    assert_eq!(direct(port, i, h, 0, 64, 12), 64);
    let t = ro.lock().unwrap().take().unwrap();
    assert_eq!(t.join().unwrap(), 0);
    whole(12);
    let b = Buf::new(64, 13);
    assert_eq!(diozc::write_from(port, h.0 as usize, i.0 as u32, b.ptr(), 64 * BLOCK_SIZE, 0, 0, &Frames).0, -30);
    f.release(i, h);
    assert!(crate::unmount("/m", port));
    tmp.fsck(&disk.image(), "direct writes");
    assert_eq!(after_crash(&disk.image(), |f| (blocks(&read_all(f, lk(f, f.root(), "db").unwrap())) != vec![12; 64]) as i32), 0);
}

/// The program changes its buffer while the device reads it, and somebody has the pages of the file in the cache: whatever mix of the
/// two gets into the file, the cached pages and the disk have the same one.
fn buffer_changes() {
    const N: usize = 64;
    let tmp = Tmp::new();
    let (disk, f, port) = mount_image(tmp.mkfs());
    let i = mk(&f, f.root(), "db", false);
    let (h, _) = f.open(i, 2, &cx()).unwrap();
    copied(&f, i, h, 0, N, 1);
    f.sync_fs(true).unwrap();
    let key = crate::page_cache_key(port, i.0 as u32);
    mm::pagecache::key_get(key);
    mm::pagecache::set_size(key, (N * BLOCK_SIZE) as u64);
    let cached: &'static Buf = Box::leak(Box::new(Buf::new(N, 1)));
    let frames: Vec<usize> = (0..N).map(|p| cached.ptr() as usize + p * BLOCK_SIZE - mm::phys_to_virt(0)).collect();
    // (a second reference, as a mapping has it)
    mm::pageref::inc_many(&frames);
    let fr = frames.clone();
    let fill = move || {
        let (token, n) = mm::pagecache::begin_fill(key, 0, N).unwrap();
        assert_eq!((n, mm::pagecache::end_fill(key, token, 0, &fr, N * BLOCK_SIZE)), (N, N));
    };
    let same = |what: &str| {
        for _ in 0..2 { f.sync_fs(true).unwrap(); }
        let img = disk.image();
        let page = |p: usize| unsafe { core::slice::from_raw_parts((cached.ptr() as usize + p * BLOCK_SIZE) as *const u8, BLOCK_SIZE) };
        let bad = (0..N).filter(|&p| {
            let b = with_mount(port, |ms| crate::inode_logical_to_phys(ms, i.0 as u32, p as u64)).unwrap() as usize;
            img[b * BLOCK_SIZE..][..BLOCK_SIZE] != *page(p)
        }).count();
        assert_eq!(bad, 0, "{what}: cached pages that are not what the disk has");
    };
    let write = |v: u32, first: Box<dyn Fn() + Send>| {
        let (b, had) = (Buf::new(N, v), zc());
        let at = b.ptr() as usize;
        *IN_WRITE.lock().unwrap() = Some(Box::new(move || {
            first();
            for k in 0..N * BLOCK_SIZE / 4 { unsafe { (at as *mut u32).add(k).write_volatile(v + 100) }; }
        }));
        let r = diozc::write_from(port, h.0 as usize, i.0 as u32, b.ptr(), N * BLOCK_SIZE, 0, 0, &Frames);
        assert_eq!(r.0, (N * BLOCK_SIZE) as isize);
        (IN_WRITE.lock().unwrap().take().is_none(), (zc() - had) as usize / BLOCK_SIZE)
    };
    // The pages come in while the device writes.
    assert_eq!(write(2, Box::new(fill)), (true, N));
    same("read during the write");
    // They are there, in use, from the start: such a range is copied.
    assert_eq!(write(3, Box::new(|| ())), (false, 0));
    same("mapped before the write");
    assert_eq!(mm::pagecache::drop_unused_range(key, 0, N as u64 - 1), N);
    // Nobody uses one of them any more. (Only one is given back: there is no page allocator behind it here.)
    mm::pageref::unref_or_free(frames[5], 0);
    assert_eq!(mm::pagecache::drop_unused_range(key, 0, N as u64 - 1), N - 1);
    mm::pagecache::invalidate_clean_range(key, 0, N as u64 - 1);
    assert_eq!(mm::pagecache::drop_unused_range(key, 0, N as u64 - 1), 0);
    assert_eq!(write(4, Box::new(|| ())), (true, N));
    // (blocks of 4 and of 104: the file is what the device took)
    let got = blocks(&read_all(&f, i));
    assert!(got[0] == 4 && got[N - 1] == 104, "{got:?}");
}

fn never_completes() {
    let tmp = Tmp::new();
    let d = Disk::new(tmp.mkfs());
    let dev = drivers::blkdev::register(d).unwrap();
    let mount = || { let p = crate::mount_with_opts(dev, "/m", 0, false, "").expect("mount"); (F2fsFs::new(p, false), p) };
    let (f, port) = mount();
    let i = mk(&f, f.root(), "db", false);
    let (h, _) = f.open(i, 2, &cx()).unwrap();
    copied(&f, i, h, 0, 64, 1);
    f.sync_fs(true).unwrap();
    HANG.store(true, Relaxed);
    let b = Buf::new(64, 2);
    assert_eq!(diozc::write_from(port, h.0 as usize, i.0 as u32, b.ptr(), 64 * BLOCK_SIZE, 0, 0, &Frames), (-5, 0));
    HANG.store(false, Relaxed);
    assert!(io_err(dev) && f.write_file(i, h, 0, b.ptr() as *const u8, 4096, &cx()).is_err());
    f.release(i, h);
    assert!(crate::unmount("/m", port));
    // The write may still land: nothing may get those blocks.
    let (_, port) = mount();
    assert!(lock_vol(port).unwrap().read_only);
    assert_eq!(crate::remount_by_port(port, false, None), -30);
    assert!(crate::unmount("/m", port));
    STOPS.fetch_add(1, Relaxed);
    let (f, port) = mount();
    assert!(!lock_vol(port).unwrap().read_only);
    assert_eq!(blocks(&read_all(&f, lk(&f, f.root(), "db").unwrap())), vec![1; 64]);
}

/// What an fsync promised: `at` writes were done then, and block `k` of file `file` had number `v[k]` or, later, a higher one.
struct Promise { at: usize, file: usize, v: Vec<u32> }

fn power_cuts(seed: u64) {
    let tmp = Tmp::new();
    let (disk, f, port) = mount_image(tmp.mkfs());
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut below = |n: usize| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; (x >> 20) as usize % n };
    let files: Vec<(Ino, Fh)> = ["a", "b"].iter().map(|n| { let i = mk(&f, f.root(), n, false); (i, f.open(i, 2, &cx()).unwrap().0) }).collect();
    let mut now = [vec![1u32; 96], vec![1u32; 96]];
    for &(i, h) in &files { copied(&f, i, h, 0, 96, 1); }
    f.sync_fs(true).unwrap();
    let base = disk.image();
    disk.record();
    let (mut promises, mut fast, mut slow) = (Vec::new(), 0, 0);
    promises.extend((0..2).map(|k| Promise { at: 0, file: k, v: now[k].clone() }));
    for v in (1..160u32).map(|v| 2 * v) {
        let k = below(2);
        let (i, h) = files[k];
        match below(8) {
            0..=3 => {
                let n = 8 + below(40);
                // (often where blocks are new)
                let end = now[k].len();
                let at = if below(3) == 0 { below(end - n) } else { end - n - below(n) };
                let z = direct(port, i, h, at, n, v);
                fast += z;
                slow += n - z;
                now[k][at..at + n].fill(v);
            }
            4 | 5 => {
                // (at the end the file gets new blocks, which first only the record of an fsync has)
                let (n, at) = if below(2) == 0 { (1 + below(6), below(now[k].len())) } else { (8 + below(24), now[k].len()) };
                copied(&f, i, h, at, n, v);
                if now[k].len() < at + n { now[k].resize(at + n, 0); }
                now[k][at..at + n].fill(v);
            }
            6 => {
                f.sync_fs(true).unwrap();
                if below(2) == 0 {
                    // New blocks that a record binds, written once more: the next checkpoint has them in its journal.
                    let at = now[k].len();
                    now[k].resize(at + 16, v);
                    copied(&f, i, h, at, 16, v);
                    f.fsync(i, h, false).unwrap();
                    copied(&f, i, h, at, 16, v);
                    f.sync_fs(true).unwrap();
                    promises.push(Promise { at: disk.written(), file: k, v: now[k].clone() });
                    let v = v + 1;
                    let z = direct(port, i, h, at, 16, v);
                    slow += 16 - z;
                    fast += z;
                    now[k][at..].fill(v);
                    f.fsync(i, h, false).unwrap();
                    promises.push(Promise { at: disk.written(), file: k, v: now[k].clone() });
                }
            }
            _ => {
                // The end of the file once more, through the cache.
                let at = now[k].len() - 8;
                copied(&f, i, h, at, 8, v);
                now[k][at..].fill(v);
            }
        }
        if below(2) == 0 {
            f.fsync(i, h, below(2) == 0).unwrap();
            promises.push(Promise { at: disk.written(), file: k, v: now[k].clone() });
        }
    }
    assert!(fast > 200 && slow > 100, "{fast} blocks without a copy, {slow} with one");
    let (log, flushes) = disk.recorded();
    let cuts = std::env::var("DIOZC_CUTS").map_or(250, |s| s.parse().unwrap());
    for c in 0..cuts {
        let n = if cuts >= log.len() { c % (log.len() + 1) } else { below(log.len() + 1) };
        // (all writes since the last flush, or some of them)
        let some = c % 3 != 0;
        let img = lxcptest::cut(&base, &log, &flushes, n, || !some || below(2) == 0);
        let r = after_crash_on(&img, |port| {
            if lock_vol(port).unwrap().read_only { return 2; }
            let f = F2fsFs::new(port, false);
            for (k, name) in ["a", "b"].iter().enumerate() {
                let got = blocks(&read_all(&f, lk(&f, f.root(), name).unwrap()));
                let p = promises.iter().rev().find(|p| p.at <= n && p.file == k).unwrap();
                if got.len() < p.v.len() { std::eprintln!("{name}: {} blocks, promised {}", got.len(), p.v.len()); return 3; }
                if let Some(b) = (0..p.v.len()).find(|&b| got[b] < p.v[b]) { std::eprintln!("{name}: block {b} is {}, promised {} after {} writes", got[b], p.v[b], p.at); return 4; }
            }
            0
        });
        assert_eq!(r, 0, "seed {seed}, cut after {n} of {} writes, some lost: {some}", log.len());
    }
    std::eprintln!("diozc: seed {seed}: {fast} blocks without a copy, {slow} with one, {cuts} power cuts in {} writes", log.len());
    for (i, h) in files { f.release(i, h); }
    assert!(crate::unmount("/m", port));
    tmp.fsck(&disk.image(), "direct writes and fsyncs");
}
