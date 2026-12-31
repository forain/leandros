//! The f2fs server on the host: a volume made by `scripts/mkfs-f2fs-home.py` on a RAM disk, driven through `F2fsFs`, checked by
//! `scripts/fsck-f2fs.py`, and cut at every block written. x86_64 Linux only:
//! `cargo test -p f2fs-server --target x86_64-unknown-linux-gnu` (needs python3).
//!
//! The server runs in kernel context, so the process pretends to be one: GS points at a per-CPU block of zeros (CPU 0, no
//! task), `cli`/`sti` are skipped by a SIGSEGV handler, and `stubs` stands for the platform's functions.
use super::*;
use crate::fsimpl::F2fsFs;
use drivers::blockdev::{BlkErr, BlockDevice};
use fscore::*;
use std::{format, path::PathBuf, prelude::v1::*, process::Command, sync::Mutex as Lock};

extern "C" {
    fn sigaction(sig: i32, act: *const u64, old: *mut u64) -> i32;
    fn _exit(code: i32) -> !;
    fn fork() -> i32;
    fn waitpid(pid: i32, st: *mut i32, flags: i32) -> i32;
    fn mprotect(at: *mut u8, len: usize, prot: i32) -> i32;
    fn __uaccess_start();
    fn __uaccess_end();
}
static PER_CPU: [u64; 1024] = [0; 1024];
extern "C" fn on_segv(_sig: i32, _info: *const u8, uc: *mut u8) {
    unsafe {
        let rip = uc.add(168) as *mut u64; // ucontext_t.uc_mcontext.gregs[REG_RIP]
        // A copy from a bad address ends with the bytes left in rcx, as the kernel's fault handler has it.
        if *rip == __uaccess_start as *const () as u64 { *rip = __uaccess_end as *const () as u64; }
        else if matches!(*(*rip as *const u8), 0xFA | 0xFB) { *rip += 1; } else { _exit(139) }
    }
}
fn kernel_like() {
    unsafe {
        let mut sa = [0u64; 19]; // struct sigaction: handler, mask[16], flags, restorer
        sa[0] = on_segv as *const () as u64;
        sa[17] = 4 | 0x4000_0000; // SA_SIGINFO | SA_NODEFER
        assert_eq!(sigaction(11, sa.as_ptr(), core::ptr::null_mut()), 0);
        let r: i64;
        core::arch::asm!("syscall", inlateout("rax") 158i64 => r, in("rdi") 0x1001, in("rsi") PER_CPU.as_ptr(), out("rcx") _, out("r11") _);
        assert_eq!(r, 0); // arch_prctl(ARCH_SET_GS)
    }
}

/// `img` in memory of its own that takes pages only where a block is not all zeros. The test forks thousands of times and leaks
/// every disk (a mount keeps it): with whole images each fork copied the page tables of gigabytes, and the test ran for many
/// minutes, most of them in the kernel.
fn sparse(img: &[u8]) -> Vec<u8> {
    let mut v = vec![0u8; img.len()];
    for (to, from) in v.chunks_mut(4096).zip(img.chunks(4096)) {
        if from.iter().any(|&b| b != 0) { to.copy_from_slice(from); }
    }
    v
}

/// A RAM disk that can record what is written, block by block.
/// A read command of more than one block that starts with these eight bytes comes back as a card's did once: from 2048 bytes on
/// the next 4096 are those that belong 2048 bytes further on. 0: none does. Reset by the command it hits.
static SHIFTED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Runs in the middle of each read command, as another CPU would.
static IN_READ: Lock<Option<Box<dyn FnMut() + Send>>> = Lock::new(None);
/// Runs once, while a direct write without a copy is under way.
static IN_WRITE: Lock<Option<Box<dyn FnMut() + Send>>> = Lock::new(None);
/// Runs once, before the write command that so many others come before.
static AT_WRITE: Lock<Option<(usize, Box<dyn FnMut() + Send>)>> = Lock::new(None);
/// Runs once, between the writes of an unlocked checkpoint and its last phase.
static IN_GAP: Lock<Option<Box<dyn FnMut() + Send>>> = Lock::new(None);
pub(crate) fn in_gap() { let f = IN_GAP.lock().unwrap().take(); if let Some(mut f) = f { f(); } }
/// Such a write fails, or never completes; and how often the controller was stopped.
static REFUSE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static HANG: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static STOPS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Block that cannot be read (of any disk).
static UNREADABLE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(usize::MAX);
/// Compare the kept count of free segments with a scan of the SIT at each checkpoint, and how often that was done.
pub(crate) static SCAN_SIT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);
pub(crate) static SCANS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// The blocks read, if someone wants to know.
static READS: Lock<Option<Vec<usize>>> = Lock::new(None);
struct Disk { data: Lock<Vec<u8>>, log: Lock<Option<Vec<(usize, Vec<u8>)>>>, flushes: Lock<Vec<usize>>, writes_left: core::sync::atomic::AtomicUsize }
impl Disk {
    fn new(img: Vec<u8>) -> &'static Disk {
        Box::leak(Box::new(Disk { data: Lock::new(sparse(&img)), log: Lock::new(None), flushes: Lock::new(Vec::new()), writes_left: core::sync::atomic::AtomicUsize::new(usize::MAX) }))
    }
    fn image(&self) -> Vec<u8> { sparse(&self.data.lock().unwrap()) }
    /// Record from now on: the blocks written, and how many there were at each flush.
    fn record(&self) { *self.log.lock().unwrap() = Some(Vec::new()); self.flushes.lock().unwrap().clear(); }
    fn recorded(&self) -> (Vec<(usize, Vec<u8>)>, Vec<usize>) { (self.log.lock().unwrap().take().unwrap(), core::mem::take(&mut *self.flushes.lock().unwrap())) }
    fn written(&self) -> usize { self.log.lock().unwrap().as_ref().map_or(0, |l| l.len()) }
}
impl BlockDevice for Disk {
    fn sector_size(&self) -> u32 { 4096 }
    fn capacity_sectors(&self) -> u64 { self.data.lock().unwrap().len() as u64 / 4096 }
    fn read_sectors(&self, lba: u64, b: &mut [u8]) -> core::result::Result<(), BlkErr> {
        let o = lba as usize * 4096;
        if let Some(r) = &mut *READS.lock().unwrap() { r.extend(lba as usize..lba as usize + b.len() / 4096); }
        if (lba as usize..lba as usize + b.len() / 4096).contains(&UNREADABLE.load(core::sync::atomic::Ordering::Relaxed)) { return Err(BlkErr::Io); }
        b.copy_from_slice(&self.data.lock().unwrap()[o..o + b.len()]);
        let first = u64::from_le_bytes(b[..8].try_into().unwrap());
        if b.len() >= 8192 && first != 0 && SHIFTED.compare_exchange(first, 0, core::sync::atomic::Ordering::Relaxed, core::sync::atomic::Ordering::Relaxed).is_ok() {
            b.copy_within(4096..8192, 2048);
        }
        // (it may read, too)
        let f = IN_READ.lock().unwrap().take();
        if let Some(mut f) = f { f(); IN_READ.lock().unwrap().get_or_insert(f); }
        Ok(())
    }
    fn write_sectors(&self, lba: u64, b: &[u8]) -> core::result::Result<(), BlkErr> {
        let o = lba as usize * 4096;
        use core::sync::atomic::Ordering::Relaxed;
        let f = { let mut g = AT_WRITE.lock().unwrap(); match &mut *g { Some((0, _)) => g.take(), Some((n, _)) => { *n -= 1; None } None => None } };
        if let Some((_, mut f)) = f { f(); }
        // (`writes_left`: from then on every write fails)
        if self.writes_left.fetch_update(Relaxed, Relaxed, |n| if n == usize::MAX { Some(n) } else { n.checked_sub(1) }).is_err() { return Err(BlkErr::Io); }
        self.data.lock().unwrap()[o..o + b.len()].copy_from_slice(b);
        if let Some(v) = &mut *self.log.lock().unwrap() { v.extend(b.chunks(4096).enumerate().map(|(i, c)| (o + i * 4096, c.to_vec()))); }
        Ok(())
    }
    fn rw_pages(&self, write: bool, lba: u64, pages: &[u64]) -> Option<core::result::Result<(), BlkErr>> {
        use core::sync::atomic::Ordering::Relaxed;
        if !write { return None; }
        if REFUSE.load(Relaxed) { return Some(Err(BlkErr::Io)); }
        if HANG.load(Relaxed) { return Some(Err(BlkErr::Hung)); }
        for (i, &p) in pages.iter().enumerate() {
            // SAFETY: `dioztest` gives pages of its buffers.
            let b = unsafe { core::slice::from_raw_parts(mm::phys_to_virt(p as usize) as *const u8, 4096) };
            if let Err(e) = self.write_sectors(lba + i as u64, b) { return Some(Err(e)); }
            let f = if i == pages.len() / 2 { IN_WRITE.lock().unwrap().take() } else { None };
            if let Some(mut f) = f { f(); }
        }
        Some(Ok(()))
    }
    fn dma_epoch(&self) -> u64 { STOPS.load(core::sync::atomic::Ordering::Relaxed) }
    fn flush(&self) -> core::result::Result<(), BlkErr> {
        if let Some(v) = &*self.log.lock().unwrap() { self.flushes.lock().unwrap().push(v.len()); }
        Ok(())
    }
    /// What was discarded reads as something else, and like a write it may or may not be on the disk before the next flush.
    fn discard(&self, lba: u64, n: u32) -> core::result::Result<(), BlkErr> { self.write_sectors(lba, &vec![0xDD; n as usize * 4096]) }
    fn discard_limits(&self) -> Option<drivers::blockdev::DiscardLimits> { Some(drivers::blockdev::DiscardLimits { granularity: 1, alignment: 0, max: 1024 }) }
    fn has_volatile_cache(&self) -> bool { true }
    fn removable(&self) -> bool { false }
    fn name_class(&self) -> &'static str { "vd" }
}

#[path = "lxcptest.rs"]
mod lxcptest;
#[path = "dioztest.rs"]
mod dioztest;
#[path = "cperrtest.rs"]
mod cperrtest;

fn repo() -> PathBuf { PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..") }
/// Files of this run; removed with the value (not in a forked child, which leaves by `_exit`).
struct Tmp(PathBuf);
impl Drop for Tmp { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }
impl Tmp {
    fn new() -> Tmp { let d = std::env::temp_dir().join(format!("f2fs-hosttest-{}", std::process::id())); std::fs::create_dir_all(&d).unwrap(); Tmp(d) }
    fn mkfs(&self) -> Vec<u8> { self.mkfs_size("64M") }
    fn mkfs_size(&self, size: &str) -> Vec<u8> {
        let p = self.0.join("new");
        let o = Command::new("python3").arg(repo().join("scripts/mkfs-f2fs-home.py")).arg("create").arg(&p).args(["--size", size]).output().unwrap();
        assert!(o.status.success(), "{o:?}");
        sparse(&std::fs::read(p).unwrap())
    }
    /// A volume that Linux's mkfs.f2fs makes, with these features. None: the tool is not here.
    fn linux_mkfs(&self, features: &str, mb: u64) -> Option<Vec<u8>> {
        let p = self.0.join("linux");
        std::fs::File::create(&p).unwrap().set_len(mb << 20).unwrap();
        let o = Command::new("mkfs.f2fs").args(["-f", "-O", features]).arg(&p).output().ok()?;
        assert!(o.status.success(), "{o:?}");
        Some(std::fs::read(p).unwrap())
    }
    /// A volume of mkfs.f2fs with these arguments, into which sload.f2fs put `files` (name, contents). None: the tools are not here.
    fn linux_volume(&self, args: &[&str], mb: u64, files: &[(&str, &[u8])]) -> Option<Vec<u8>> {
        let (p, dir) = (self.0.join("linux"), self.0.join("files"));
        std::fs::File::create(&p).unwrap().set_len(mb << 20).unwrap();
        let o = Command::new("mkfs.f2fs").arg("-f").args(args).arg(&p).output().ok()?;
        assert!(o.status.success(), "{o:?}");
        std::fs::create_dir_all(&dir).unwrap();
        for (n, b) in files { std::fs::write(dir.join(n), b).unwrap(); }
        let o = Command::new("sload.f2fs").arg("-f").arg(&dir).arg(&p).output().ok()?;
        assert!(o.status.success(), "{o:?}");
        std::fs::remove_dir_all(&dir).unwrap();
        Some(std::fs::read(p).unwrap())
    }
    fn fsck(&self, img: &[u8], what: &str) {
        let p = self.0.join("img");
        std::fs::write(&p, img).unwrap();
        let o = Command::new("python3").arg(repo().join("scripts/fsck-f2fs.py")).arg(&p).args(["--strict-links", "--strict-leaks"]).output().unwrap();
        assert!(o.status.success(), "{what}: {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    }
}

fn mount_image(img: Vec<u8>) -> (&'static Disk, F2fsFs, u32) {
    mount_opts(img, "")
}
fn mount_opts(img: Vec<u8>, opts: &str) -> (&'static Disk, F2fsFs, u32) {
    let d = Disk::new(img);
    let port = crate::mount_with_opts(drivers::blkdev::register(d).unwrap(), "/m", 0, false, opts).expect("mount");
    (d, F2fsFs::new(port, false), port)
}
/// `f` in a child process that has mounted `img`.
fn after_crash(img: &[u8], f: impl Fn(&F2fsFs) -> i32 + std::panic::RefUnwindSafe) -> i32 { after_crash_on(img, |port| f(&F2fsFs::new(port, false))) }
/// The same with the port of the mount.
fn after_crash_on(img: &[u8], f: impl Fn(u32) -> i32 + std::panic::RefUnwindSafe) -> i32 { in_child(|| f(mount_image(img.to_vec()).2)) }
fn in_child(f: impl Fn() -> i32 + std::panic::RefUnwindSafe) -> i32 {
    match unsafe { fork() } {
        0 => {
            let r = std::panic::catch_unwind(|| f()).unwrap_or(99);
            unsafe { _exit(r) }
        }
        pid => { let mut st = 0; unsafe { assert_eq!(waitpid(pid, &mut st, 0), pid) }; assert_eq!(st & 0x7F, 0, "child died"); st >> 8 }
    }
}

fn cx() -> Cx { Cx::default() }
fn mk(f: &F2fsFs, d: Ino, n: &str, dir: bool) -> Ino { f.create(d, n.as_bytes(), if dir { NewNode::Dir } else { NewNode::Reg }, 0o755, &cx()).unwrap().ino }
fn lk(f: &F2fsFs, d: Ino, n: &str) -> Option<Ino> { f.lookup(d, n.as_bytes(), &cx()).ok().map(|e| e.ino) }
fn xchg(f: &F2fsFs, a: Ino, an: &str, b: Ino, bn: &str) -> R<()> { f.rename_x(a, an.as_bytes(), b, bn.as_bytes(), RenameFlags(RenameFlags::EXCHANGE), &cx()).map(|_| ()) }
fn links(f: &F2fsFs, i: Ino) -> u32 { f.getattr(i).unwrap().nlink }

/// One test: the GS base belongs to the thread that set it, the mounts to the process, and it forks.
#[test]
fn on_the_host() {
    kernel_like();
    if std::env::var_os("DIOZC_ONLY").is_some() {
        for evict in [false, true] { journal_keeps_later_fsync(evict); }
        evicted_node_needs_a_checkpoint();
        bad_address_in_a_block();
        dioztest::run();
        return;
    }
    if std::env::var_os("CPERR_ONLY").is_some() { cperrtest::run(); return; }
    if std::env::var_os("SSAFIX_ONLY").is_some() { wrong_owners(); return; }
    rename_exchange();
    for opts in ["", "lxcp"] {
        full_volume(opts);
        full_reservation(opts);
    }
    torn_linux_checkpoint();
    compact_summaries();
    linux_journals();
    large_nat_bitmap();
    linux_ro_volume();
    wrong_owners();
    volumes_do_not_wait();
    reads_keep_their_place();
    write_from_own_mapping();
    overlay_replaces_a_whiteout_in_one_step();
    linux_reserve_is_that_of_mkfs();
    extra_area();
    without_extra_area();
    inline_sizes();
    for reserve in [false, true] { linux_room(reserve); }
    lxcptest::run();
    for evict in [false, true] { journal_keeps_later_fsync(evict); }
    evicted_node_needs_a_checkpoint();
    bad_address_in_a_block();
    dioztest::run();
    cperrtest::run();
}

/// The cache had to write a new node of a file in place, so it is not dirty when the file is fsynced: a record without it would
/// lose the node, since only the memory knows where it is.
fn evicted_node_needs_a_checkpoint() {
    let tmp = Tmp::new();
    let (disk, f, port) = mount_image(tmp.mkfs());
    let i = mk(&f, f.root(), "db", false);
    let (h, _) = f.open(i, 2, &cx()).unwrap();
    f.write_through(i, 0, &[b'A'; 4096]).unwrap();
    f.sync_fs(true).unwrap();
    // (a block that the inode has no room for)
    let at = 1500 * 4096u64;
    f.write_through(i, at, &[b'B'; 4096]).unwrap();
    {
        let mut g = lock_vol(port).unwrap();
        let ms = &mut *g;
        let ia = nat_lookup(ms, i.0 as u32);
        let nid = inode_get_nid(ms.cache.read(ms.dev, ia as u64), 0);
        let na = nat_lookup(ms, nid);
        let (c, dev) = (&mut ms.cache, ms.dev);
        let s = c.find(na as u64).unwrap();
        assert!(nid != 0 && c.meta[s].dirty && !c.meta[s].udata && c.write_victim(dev, s, "test") == s);
        c.lru_unlink(s);
        c.lru_push_back(s);
    }
    let last = |img: &[u8]| after_crash(img, |f| read_all(f, lk(f, f.root(), "db").unwrap()).get(1500 * 4096).map_or(1, |&b| b as i32)) as u8 as char;
    f.fsync(i, h, false).unwrap();
    assert_eq!(last(&disk.image()), 'B', "the fsynced block is gone");
    // That was one checkpoint: the next fsync is a record again.
    let records = || crate::durable::RF_COUNT.load(core::sync::atomic::Ordering::Relaxed);
    let n = records();
    f.write_through(i, at + 4096, &[b'C'; 4096]).unwrap();
    f.fsync(i, h, false).unwrap();
    assert_eq!(records(), n + 1, "the fsync after the checkpoint was no record");
    f.release(i, h);
    assert!(crate::unmount("/m", port));
    tmp.fsck(&disk.image(), "a node written in place");
}

/// write() of a part of a block from a buffer that ends in the middle: the bytes that got into the block are counted, and the
/// cached page has them, too.
fn bad_address_in_a_block() {
    let tmp = Tmp::new();
    let (_, f, port) = mount_image(tmp.mkfs());
    let i = mk(&f, f.root(), "part", false);
    let (h, _) = f.open(i, 2, &cx()).unwrap();
    f.write_through(i, 0, &[b'A'; 4096]).unwrap();
    let mem: &'static mut [u8] = Box::leak(vec![b'B'; 3 * BLOCK_SIZE].into_boxed_slice());
    let bad = unsafe { mem.as_mut_ptr().add(mem.as_ptr().align_offset(BLOCK_SIZE) + BLOCK_SIZE) };
    unsafe { assert_eq!(mprotect(bad, BLOCK_SIZE, 0), 0); }
    let r = f.write_file(i, h, 1000, unsafe { bad.sub(300) }, 700, &cx());
    let none = f.write_file(i, h, 2000, bad, 700, &cx());
    unsafe { assert_eq!(mprotect(bad, BLOCK_SIZE, 3), 0); }
    let got = read_all(&f, i);
    let n = got.iter().filter(|&&b| b == b'B').count();
    assert_eq!((r, n), (Ok(300), 300), "bytes counted, bytes changed");
    assert!(got[1000..1300].iter().all(|&b| b == b'B') && none.is_err());
    f.release(i, h);
    assert!(crate::unmount("/m", port));
}

/// A data block that a checkpoint wrote through its journal (it was bound by a record then), changed and fsynced again after
/// that checkpoint: a crash must not bring the journal's image back. `evict`: the cache wrote it in place before the fsync.
fn journal_keeps_later_fsync(evict: bool) {
    let tmp = Tmp::new();
    let (disk, f, port) = mount_image(tmp.mkfs());
    let i = mk(&f, f.root(), "db", false);
    f.sync_fs(true).unwrap();
    let (h, _) = f.open(i, 2, &cx()).unwrap();
    let put = |b: u8| assert_eq!(f.write_through(i, 0, &[b; 4096]), Ok(4096));
    let blk = || crate::run_mutating(port, |ms| crate::inode_logical_to_phys(ms, i.0 as u32, 0)).unwrap() as u64;
    let listed = || { let b = blk(); lock_vol(port).unwrap().cache.jh.has(b) };
    put(b'A');
    f.fsync(i, h, false).unwrap();
    assert!(!listed());
    put(b'B');
    f.sync_fs(true).unwrap();
    assert!(listed(), "the checkpoint did not journal the block");
    put(b'C');
    if evict {
        let b = blk();
        let mut g = lock_vol(port).unwrap();
        let (c, dev) = { let ms = &mut *g; (&mut ms.cache, ms.dev) };
        let s = c.find(b).unwrap();
        assert!(c.meta[s].dirty && c.write_victim(dev, s, "test") == s);
        c.lru_unlink(s);
        c.lru_push_back(s);
        assert!(c.jh.stale());
    }
    let guarded = || crate::durable::RF_JGUARD.load(core::sync::atomic::Ordering::Relaxed);
    let g = guarded();
    f.fsync(i, h, false).unwrap();
    assert_eq!(guarded(), g + 1, "the checkpoint in place of a record was not counted");
    assert!(!listed(), "the fsync left the journal in force");
    let last = |img: &[u8]| after_crash(img, |f| read_all(f, lk(f, f.root(), "db").unwrap())[0] as i32) as u8 as char;
    assert_eq!(last(&disk.image()), 'C', "fsynced data went back to an older state");
    // That was one checkpoint: the next fsync of the block is a record again.
    let records = || crate::durable::RF_COUNT.load(core::sync::atomic::Ordering::Relaxed);
    let n = records();
    put(b'D');
    f.fsync(i, h, false).unwrap();
    assert_eq!(records(), n + 1, "the fsync after the checkpoint was no record");
    assert_eq!(guarded(), g + 1, "a record was counted as a checkpoint of the guard");
    assert_eq!(last(&disk.image()), 'D', "fsynced data went back to an older state");
}

/// write() from a shared mapping of the same file, some pages further on: the cached pages and the blocks end up the same, so the
/// file does not change when its pages leave the cache.
fn write_from_own_mapping() {
    const N: usize = 64;
    let tmp = Tmp::new();
    let (disk, f, port) = mount_image(tmp.mkfs());
    let i = mk(&f, f.root(), "own", false);
    let (h, _) = f.open(i, 2, &cx()).unwrap();
    // The file's cached pages, one behind the other in memory, as the mapping shows them. (The direct map starts at 0 here.)
    let mem: &'static mut [u8] = Box::leak(vec![0u8; (N + 1) * BLOCK_SIZE].into_boxed_slice());
    let at = mem.as_ptr().align_offset(BLOCK_SIZE);
    let map = mem[at..].as_mut_ptr();
    for p in 0..N { unsafe { map.add(p * BLOCK_SIZE).write_bytes(p as u8 + 1, BLOCK_SIZE) }; }
    let cached = || unsafe { core::slice::from_raw_parts(map, N * BLOCK_SIZE) }.to_vec();
    assert_eq!(f.write_file(i, h, 0, map, N * BLOCK_SIZE, &cx()), Ok(N * BLOCK_SIZE));
    let key = crate::page_cache_key(port, i.0 as u32);
    mm::pagecache::key_get(key);
    mm::pagecache::set_size(key, (N * BLOCK_SIZE) as u64);
    let frames: Vec<usize> = (0..N).map(|p| map as usize + p * BLOCK_SIZE - mm::phys_to_virt(0)).collect();
    // (a reference of our own: the cache never frees them)
    mm::pageref::inc_many(&frames);
    let (token, n) = mm::pagecache::begin_fill(key, 0, N).unwrap();
    assert_eq!((n, mm::pagecache::end_fill(key, token, 0, &frames, N * BLOCK_SIZE)), (N, N));
    // From page, to byte, bytes: whole pages up and down, and parts of pages.
    for (from, to, len) in [(0, 4 * BLOCK_SIZE, 40 * BLOCK_SIZE), (9, 2 * BLOCK_SIZE, 30 * BLOCK_SIZE), (1, 3 * BLOCK_SIZE + 700, 20 * BLOCK_SIZE + 99)] {
        let mut want = cached();
        want.copy_within(from * BLOCK_SIZE..from * BLOCK_SIZE + len, to);
        assert_eq!(f.write_file(i, h, to as u64, unsafe { map.add(from * BLOCK_SIZE) }, len, &cx()), Ok(len));
        f.sync_fs(true).unwrap();
        let (img, cache) = (disk.image(), cached());
        let bad = (0..N).filter(|&p| {
            let b = with_mount(port, |ms| crate::inode_logical_to_phys(ms, i.0 as u32, p as u64)).unwrap() as usize;
            img[b * BLOCK_SIZE..][..BLOCK_SIZE] != cache[p * BLOCK_SIZE..][..BLOCK_SIZE]
        }).count();
        assert_eq!(bad, 0, "pages {from}.. to byte {to}: cached pages that are not what the disk has");
        assert!(cache == want, "pages {from}.. to byte {to}: not what the pages had before the call");
    }
    mm::pagecache::drop_file(key);
}

/// `user_block_count` of the newest finished checkpoint.
fn user_blocks(img: &[u8]) -> u64 {
    let at = |k: usize| -> &[u8; BLOCK_SIZE] { img[k * BLOCK_SIZE..][..BLOCK_SIZE].try_into().unwrap() };
    let sb = SbInfo::parse(at(0)).unwrap();
    [0, 1].map(|k| (sb.cp_blkaddr + k * (sb.seg_cnt_ckpt / 2 * sb.blocks_per_seg)) as usize).into_iter()
        .filter(|&p| { let n = r32(at(p), CP_PACK_TOTAL) as usize; (3..=512).contains(&n) && durable::cp_block_valid(at(p)) && durable::cp_block_valid(at(p + n - 1)) && r64(at(p), CP_VER) == r64(at(p + n - 1), CP_VER) })
        .map(|p| (r64(at(p), CP_VER), r64(at(p), CP_USER_BLOCK_CNT))).max().unwrap().1
}

/// `linux_reserve` against the source of mkfs.f2fs 1.16.0, in its own arithmetic.
fn linux_reserve_is_that_of_mkfs() {
    let mkfs = |main: u32| -> (u32, u32) {
        let m = main as f64;
        let (mut c, end, step) = if main < 256 { (10.0, 95.0, 5.0) } else { (0.01, 10.0, 0.01) };
        let (mut best, mut most) = (0.0, 0.0);
        while c <= end {
            let r: f64 = 100.0 / c + 7.0;
            let o = (m - r) * c / 100.0;
            if o >= 0.0 && m - r.max(o) - 2.0 > most { most = m - r.max(o) - 2.0; best = c; }
            c += step;
        }
        let r = (100.0 / best + 7.0) as u32;
        (r, r.max(((main - r) as f64 * best / 100.0) as u32) + 6)
    };
    // (with fewer segments the room for fsyncs counts already)
    for main in (19..4000).chain((4000..400_000).step_by(997)) {
        let (want, (r, o, user)) = (mkfs(main), crate::linux_reserve(main, 512, 100, 0));
        assert_eq!(user, (main - o) as u64 * 512);
        let off = if main <= 2892 { 0 } else { 1 };
        assert!(r.abs_diff(want.0) <= off && o.abs_diff(want.1) <= off, "{main} segments: {:?}, mkfs.f2fs {want:?}", (r, o));
    }
    // What Linux checks when it mounts, at every fill level, and the room for fsyncs.
    for main in [2, 9, 15, 19, 25, 100, 255, 256, 3000] {
        let all = main as u64 * 512;
        for valid in (0..all - 512).step_by(if main > 300 { 1777 } else { 61 }) {
            let (r, o, user) = crate::linux_reserve(main, 512, 7, valid);
            assert!(r > 0 && o >= r && user < all && valid <= user, "{main} segments, {valid} used: {r} {o} {user}");
            assert!(user >= valid + 1024 || user as i64 >= (main as i64 - 11) * 512, "{main} segments, {valid} used: no room in {user}");
        }
    }
    // The image scripts have the same numbers.
    let tmp = Tmp::new();
    let img = tmp.mkfs();
    let sb = SbInfo::parse(img[..BLOCK_SIZE].try_into().unwrap()).unwrap();
    let cp: &[u8; BLOCK_SIZE] = img[sb.cp_blkaddr as usize * BLOCK_SIZE..][..BLOCK_SIZE].try_into().unwrap();
    let meta = (sb.main_blkaddr - sb.cp_blkaddr) / sb.blocks_per_seg;
    assert_eq!((r32(cp, 24), r32(cp, 28), r64(cp, CP_USER_BLOCK_CNT)), crate::linux_reserve(sb.seg_cnt_main, 512, meta, r64(cp, CP_VALID_BLOCK_CNT)));
}

/// On a volume with the feature for it, a new inode has the extra area. With `flexible_inline_xattr` Linux reads a field of that
/// area in every inode: without the area the field is a part of the first block address, and Linux takes the addresses behind it wrong.
fn extra_area() {
    let tmp = Tmp::new();
    let Some(img) = tmp.linux_mkfs("extra_attr,inode_checksum,flexible_inline_xattr,inode_crtime", 64) else { std::eprintln!("extra_area: no mkfs.f2fs here"); return };
    sched::register_clock_ns(|| 1_700_000_000_000_000_000);
    let (disk, f, port) = mount_image(img);
    let b = vec![0x5Au8; 1000 * BLOCK_SIZE];
    let d = mk(&f, f.root(), "dir", true);
    let mut made = vec![d];
    for (n, len) in [("reserved", 0), ("short", BLOCK_SIZE), ("long", b.len())] {
        let i = mk(&f, d, n, false);
        let h = f.open(i, 2, &cx()).unwrap().0;
        if len == 0 { f.fallocate_fh(i, h, 0, 0, 64 * BLOCK_SIZE as u64, &cx()).unwrap(); }
        else { assert_eq!(f.write_file(i, h, 0, b.as_ptr(), len, &cx()).unwrap(), len); }
        f.fsync(i, h, false).unwrap();
        f.release(i, h);
        made.push(i);
    }
    made.push(f.create(d, b"link", NewNode::Symlink(b"short"), 0o777, &cx()).unwrap().ino);
    // (more than 255: the number is in the second word)
    let dev = |a: u64, b: u64| (a << 8) | (b & 0xFF) | ((b & !0xFF) << 12);
    for (n, d2) in [("chr", dev(1, 3)), ("wide", dev(259, 70000))] {
        let i = f.create(d, n.as_bytes(), NewNode::Chr(d2), 0o600, &cx()).unwrap().ino;
        assert_eq!(f.getattr(i).unwrap().rdev, d2);
        made.push(i);
    }
    f.sync_fs(true).unwrap();
    let img = disk.image();
    for i in made {
        let at = { let mut m = lock_vol(port).unwrap(); crate::nat_lookup(&mut m, i.0 as u32) } as usize * BLOCK_SIZE;
        let b: &[u8; BLOCK_SIZE] = img[at..at + BLOCK_SIZE].try_into().unwrap();
        // i_inline, i_extra_isize, i_inline_xattr_size, i_crtime
        assert_eq!((b[3], r16(b, 360), r16(b, 362)), (0x20, 36, 0), "inode {i:?}");
        assert!(r64(b, 372) >= 1_700_000_000, "inode {i:?}: no creation time");
    }
    tmp.fsck(&img, "extra area");
    let p = tmp.0.join("img");
    let o = Command::new("fsck.f2fs").arg("--dry-run").arg(&p).output().unwrap();
    let t = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success() && !t.contains("[Fail]") && !t.contains("ASSERT") && !t.contains("[FIX]"), "fsck.f2fs: {:?} {t}", o.status);
    // ... and after a mount every address is found again
    let r = after_crash(&img, |f| {
        let d = lk(f, f.root(), "dir").unwrap();
        let i = lk(f, d, "long").unwrap();
        let mut got = vec![0u8; 1000 * BLOCK_SIZE];
        let h = f.open(i, 0, &cx()).unwrap().0;
        (f.read_file(i, h, 0, got.as_mut_ptr(), got.len(), &cx()).unwrap() != got.len() || got.iter().any(|&x| x != 0x5A)) as i32
    });
    assert_eq!(r, 0);
}

/// Inodes that older versions made on such a volume, without the extra area: they work here as before, and the checker names each of
/// them, also those that Linux still reads right.
fn without_extra_area() {
    let tmp = Tmp::new();
    let Some(img) = tmp.linux_mkfs("extra_attr,inode_checksum,flexible_inline_xattr", 64) else { return };
    let (disk, f, port) = mount_image(img);
    let d = mk(&f, f.root(), "dir", true);
    let (i, j) = (mk(&f, d, "old", false), mk(&f, d, "new", false));
    with_mount(port, |ms| {
        let a = nat_lookup(ms, i.0 as u32);
        let b = ms.cache.get_mut(ms.dev, a as u64);
        b[INO_INLINE] = 0;
        b[360..396].fill(0);
    }).unwrap();
    let data: Vec<u8> = (0..1500 * BLOCK_SIZE as u32 / 4).flat_map(|k| k.wrapping_mul(0x9E37_79B1).to_le_bytes()).collect();
    for n in [i, j] {
        let h = f.open(n, 2, &cx()).unwrap().0;
        // (extended over the end of the addresses in the inode)
        for part in [0..900 * BLOCK_SIZE, 900 * BLOCK_SIZE..data.len()] { assert_eq!(f.write_file(n, h, part.start as u64, data[part.clone()].as_ptr(), part.len(), &cx()).unwrap(), part.len()); }
        f.release(n, h);
        assert!(read_all(&f, n) == data);
    }
    let check = |bad: bool, line: &str| {
        f.sync_fs(true).unwrap();
        let p = tmp.0.join("img");
        std::fs::write(&p, disk.image()).unwrap();
        let o = Command::new("python3").arg(repo().join("scripts/fsck-f2fs.py")).arg(&p).args(["--strict-links", "--strict-leaks"]).output().unwrap();
        let t = String::from_utf8_lossy(&o.stdout);
        assert_eq!(o.status.success(), !bad, "{t}");
        assert_eq!(t.lines().filter(|l| l.contains("no extra area")).count(), !line.is_empty() as usize, "{t}");
        assert!(t.contains(line) && t.contains("Do NOT let fsck.f2fs repair") != line.is_empty(), "{t}");
    };
    check(false, &format!("warning: ino {} /dir/old: no extra area", i.0));
    // Its first block gets another "address".
    f.setattr(i, &SetAttr { mask: fscore::sa::SIZE, size: 0, ..SetAttr::default() }, &cx()).unwrap();
    let h = f.open(i, 2, &cx()).unwrap().0;
    f.fallocate_fh(i, h, 0, 0, BLOCK_SIZE as u64, &cx()).unwrap();
    f.release(i, h);
    check(true, &format!("ERROR: ino {} /dir/old: no extra area", i.0));
    f.unlink(d, b"old", false, &cx()).unwrap();
    check(false, "");
    assert!(read_all(&f, j) == data);
}

/// The size of the inline xattr area is that of the inode: what lies there is never taken for block addresses.
fn inline_sizes() {
    let user = fscore::XattrNs::User;
    // Where Linux 7.3 had the entries of a folder: without the feature for the size it leaves the 50 slots free in any case.
    let mut b = [0u8; BLOCK_SIZE];
    b[INO_INLINE] = F2FS_INLINE_DENTRY;
    assert_eq!((inline_dir_area(false, &b), inline_dir_area(true, &b)), ((364, 3852), (364, 4052)));
    b[INO_INLINE] |= F2FS_EXTRA_ATTR;
    w16(&mut b, 360, 36);
    assert_eq!((inline_dir_area(false, &b), inline_dir_area(true, &b)), ((400, 3852), (400, 4052)));
    b[INO_INLINE] |= F2FS_INLINE_XATTR;
    for (n, end) in [(0, 3852), (6, 4028), (201, 3248), (903, 440)] { w16(&mut b, 362, n); assert_eq!((inline_dir_area(true, &b).1, inline_xattr_bad(&b)), (end, false)); }
    for n in [5, 904, 0xFFFF] { w16(&mut b, 362, n); assert!(inline_xattr_bad(&b)); inline_dir_area(true, &b); }

    let tmp = Tmp::new();
    if let Some(img) = tmp.linux_mkfs("extra_attr,inode_checksum,flexible_inline_xattr", 64) {
        // An inode as `-o inline_xattr_size=300` makes it.
        let (disk, f, port) = mount_image(img);
        let i = mk(&f, f.root(), "file", false);
        let set = |n: u16| with_mount(port, |ms| {
            let a = nat_lookup(ms, i.0 as u32);
            let b = ms.cache.get_mut(ms.dev, a as u64);
            b[INO_INLINE] |= F2FS_INLINE_XATTR;
            w16(b, 362, n);
        }).unwrap();
        set(300);
        let data: Vec<u8> = (0..1000 * BLOCK_SIZE as u32 / 4).flat_map(|k| k.wrapping_mul(0x9E37_79B1).to_le_bytes()).collect();
        let x = [b'x'; 1100];
        f.xattr_set(i, user, b"before", &x, 0).unwrap();
        let h = f.open(i, 2, &cx()).unwrap().0;
        assert_eq!(f.write_file(i, h, 0, data.as_ptr(), data.len(), &cx()).unwrap(), data.len());
        f.release(i, h);
        f.xattr_set(i, user, b"after", &x, 0).unwrap();
        f.sync_fs(true).unwrap();
        for n in [&b"before"[..], b"after"] { let mut v = Vec::new(); f.xattr_get(i, user, n, &mut v).unwrap(); assert!(v == x); }
        let img = disk.image();
        tmp.fsck(&img, "inline xattrs of 300 slots");
        let o = Command::new("fsck.f2fs").arg("--dry-run").arg(tmp.0.join("img")).output().unwrap();
        let t = String::from_utf8_lossy(&o.stdout);
        assert!(o.status.success() && !t.contains("[Fail]") && !t.contains("ASSERT") && !t.contains("[FIX]"), "fsck.f2fs: {:?} {t}", o.status);
        let r = after_crash(&img, |f| (read_all(f, lk(f, f.root(), "file").unwrap()) != data) as i32);
        assert_eq!(r, 0);
        // Linux refuses an inode with such a size.
        set(904);
        assert_eq!((f.getattr(i).err(), f.open(i, 0, &cx()).err()), (Some(fscore::Errno(117)), Some(fscore::Errno(117))));
    }

    // Volumes that a real Linux filled (scripts/f2fslx/inlinesizes.py).
    let Ok(dir) = std::env::var("F2FS_LINUX_IMAGES") else { return };
    let mut n = 0;
    for p in std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|e| e == "img")) {
        let img = std::fs::read(&p).unwrap();
        let r = in_child(|| of_linux(&img, &p));
        assert_eq!(r, 0, "{p:?}");
        n += 1;
    }
    assert!(n > 0, "no volumes in {dir}");
}

struct Listed(Vec<String>);
impl fscore::DirSink for Listed {
    fn push(&mut self, name: &[u8], _: Ino, _: fscore::DirKind, _: u64, _: Option<fscore::Entry>) -> bool { self.0.push(String::from_utf8(name.to_vec()).unwrap()); true }
}

fn read_all(f: &F2fsFs, i: Ino) -> Vec<u8> {
    let mut v = vec![0u8; f.getattr(i).unwrap().size as usize];
    let h = f.open(i, 0, &cx()).unwrap().0;
    let n = f.read_file(i, h, 0, v.as_mut_ptr(), v.len(), &cx()).unwrap();
    f.release(i, h);
    v.truncate(n);
    v
}

/// What inlinesizes.py wrote is there, before and after changes to it.
fn of_linux(img: &[u8], p: &std::path::Path) -> i32 {
    let user = fscore::XattrNs::User;
    let (disk, f, port) = mount_image(img.to_vec());
    assert!(!lock_vol(port).unwrap().read_only);
    let r = f.root();
    let seq: Vec<u8> = (1..=700000).flat_map(|k: u32| format!("{k}\n").into_bytes()).collect();
    let mut names: Vec<String> = (0..6).map(|k| format!("n{k}")).chain([String::from("a name of some more letters")]).collect();
    let mut small = b"small file".to_vec();
    let (a, b, c) = (vec![b'A'; 700], vec![b'B'; 1500], vec![b'C'; 300]);
    for changed in [false, true] {
        for (n, want) in [("big", &seq[..4096000]), ("mid", &seq[..2400]), ("small", &small[..])] { assert!(read_all(&f, lk(&f, r, n).unwrap()) == want, "{n}, changed: {changed}"); }
        for n in ["big", "mid", "small", "d"] {
            let get = |x: &[u8]| { let mut v = Vec::new(); f.xattr_get(lk(&f, r, n).unwrap(), user, x, &mut v).ok().map(|_| v) };
            assert!(get(b"a").as_ref() == Some(&a), "{n}");
            assert!(get(b"b").as_ref() == (n == "big").then_some(&b), "{n}");
            assert!(get(b"c").as_ref() == (changed && (n == "big" || n == "small")).then_some(&c), "{n}");
        }
        let d = lk(&f, r, "d").unwrap();
        let mut l = Listed(Vec::new());
        f.readdir(d, 0, false, &mut l).unwrap();
        l.0.retain(|n| n != "." && n != "..");
        l.0.sort();
        names.sort();
        assert_eq!(l.0, names);
        for n in &names { assert!(lk(&f, d, n).is_some(), "{n}"); }
        if changed { break; }
        assert!(f.unlink(r, b"d", true, &cx()).is_err());
        for n in ["big", "small"] { f.xattr_set(lk(&f, r, n).unwrap(), user, b"c", &c, 0).unwrap(); }
        let i = lk(&f, r, "small").unwrap();
        let h = f.open(i, 2, &cx()).unwrap().0;
        assert_eq!(f.write_file(i, h, 10, b"more".as_ptr(), 4, &cx()).unwrap(), 4);
        f.release(i, h);
        small.extend_from_slice(b"more");
        mk(&f, d, "new", false);
        names.push("new".into());
    }
    f.sync_fs(true).unwrap();
    assert!(crate::unmount("/m", port));
    std::fs::write(p.with_extension("out"), disk.image()).unwrap();
    0
}

/// On a volume that is fuller than Linux fills it, everything that fsync promised since the last checkpoint fits when Linux recovers it.
/// Our own recovery applies the same records, so what is in use after it is what Linux would need.
/// `reserve`: by fallocate. Linux reserves those blocks again in its recovery, and they count there like written ones.
fn linux_room(reserve: bool) {
    let tmp = Tmp::new();
    let (disk, f, port) = mount_image(tmp.mkfs());
    let b = vec![0x5Au8; 1 << 20];
    let main = lock_vol(port).unwrap().sb.seg_cnt_main as usize;
    let fill = mk(&f, f.root(), "fill", false);
    let h = f.open(fill, 2, &cx()).unwrap().0;
    for k in 0..((main - 14) * 512 - 300) / 256 { assert_eq!(f.write_file(fill, h, (k << 20) as u64, b.as_ptr(), b.len(), &cx()).unwrap(), b.len()); }
    f.release(fill, h);
    let log = mk(&f, f.root(), "log", false);
    f.sync_fs(true).unwrap();
    let h = f.open(log, 2, &cx()).unwrap().0;
    for k in 0..20u64 {
        let n = 70 * BLOCK_SIZE;
        if reserve { f.fallocate_fh(log, h, 0, k * n as u64, n as u64, &cx()).unwrap(); }
        else { assert_eq!(f.write_file(log, h, k * n as u64, b.as_ptr(), n, &cx()).unwrap(), n); }
        f.fsync(log, h, false).unwrap();
        fits(&disk.image(), &format!("{} and fsync {k}", if reserve { "fallocate" } else { "write" }));
    }
}

/// A child mounts `img`: what is in use then is within the limit that the newest checkpoint of `img` gives Linux.
fn fits(img: &[u8], what: &str) {
    let user = user_blocks(img);
    let r = after_crash_on(img, |port| {
        let m = lock_vol(port).unwrap();
        let has = m.valid_blocks + m.reserved_blocks;
        if has > user { std::eprintln!("{has} blocks after the recovery, but Linux may use {user}"); }
        (has > user) as i32
    });
    assert_eq!(r, 0, "{what}");
}

/// An overlay with f2fs as its upper layer: a directory takes the place of a whiteout (mkdir, rename). The volume is committed
/// and a crash follows after each step the overlay takes there: the lower directory never shows again.
fn overlay_replaces_a_whiteout_in_one_step() {
    use fscore::stack::Layer;
    use overlay_server::OvlFs;
    use std::sync::Arc;
    type Shots = Arc<Lock<Vec<Vec<u8>>>>;
    fn overlay(f: Arc<dyn Fs>, shots: Option<(&'static Disk, Shots)>) -> Arc<OvlFs> {
        let r = f.root();
        let at = |n: &[u8]| Layer::new(f.clone(), f.lookup(r, n, &cx()).unwrap().ino);
        let mut up = at(b"up");
        if let Some((disk, shots)) = shots {
            let f = f.clone();
            up.notify = Some(Arc::new(move |_, name| if name.is_some() { f.sync_fs(true).unwrap(); shots.lock().unwrap().push(disk.image()); }));
        }
        let mounter = Cx { caps: u64::MAX, ..cx() };
        OvlFs::new_rw(vec![up, at(b"low")], false, mounter, at(b"work")).unwrap()
    }
    let tmp = Tmp::new();
    let (disk, f, _) = mount_image(tmp.mkfs());
    let r = f.root();
    let low = mk(&f, r, "low", true);
    for n in ["a", "b"] { let d = mk(&f, low, n, true); mk(&f, d, "x", false); }
    mk(&f, r, "up", true);
    mk(&f, r, "work", true);
    let shots = Shots::default();
    let o = overlay(Arc::new(f), Some((disk, shots.clone())));
    let (c, root) = (cx(), o.root());
    let ino = |n: &[u8]| o.lookup(root, n, &c).unwrap().ino;
    for n in [&b"a"[..], b"b"] {
        o.unlink(ino(n), b"x", false, &c).unwrap();
        o.unlink(root, n, true, &c).unwrap();
    }
    o.create(root, b"new", NewNode::Dir, 0o755, &c).unwrap();
    *shots.lock().unwrap() = vec![disk.image()];
    o.create(root, b"a", NewNode::Dir, 0o755, &c).unwrap();
    o.rename(root, b"new", root, b"b", RenameFlags(0), &c).unwrap();
    let shots = core::mem::take(&mut *shots.lock().unwrap());
    // Bit 0/1: `a`/`b` is there. 8: with what was in the lower one.
    let seen: Vec<i32> = shots.iter().map(|img| after_crash_on(img, |port| {
        let o = overlay(Arc::new(F2fsFs::new(port, false)), None);
        let mut st = 0;
        for (bit, n) in [&b"a"[..], b"b"].into_iter().enumerate() {
            if let Ok(e) = o.lookup(o.root(), n, &cx()) { st |= 1 << bit; if o.lookup(e.ino, b"x", &cx()).is_ok() { st |= 8; } }
        }
        st
    })).collect();
    assert!(seen.first() == Some(&0) && seen.last() == Some(&3) && seen.windows(2).all(|w| w[0] & !w[1] == 0), "{seen:?}");
}

/// A write that finds no block answers ENOSPC, not 0, and leaves size and times alone; what fits is a short count first. Without
/// the files as many blocks are free as before: a failed write loses none.
fn full_volume(opts: &str) {
    const O_WRONLY: u32 = 1;
    let tmp = Tmp::new();
    let (disk, f, _) = mount_opts(tmp.mkfs(), opts);
    let r = f.root();
    let names = ["big", "small", "old", "rest"];
    let free = || { f.sync_fs(true).unwrap(); f.statfs().unwrap().bfree };
    let all = free();
    let [big, small, old, rest] = names.map(|n| mk(&f, r, n, false));
    let open = |i, fl| f.open(i, O_WRONLY | fl, &cx()).unwrap().0;
    let (hb, hs, ho, hr) = (open(big, 0), open(small, 0), open(old, 0), open(rest, 0));
    let hd = open(small, crate::O_DIRECT as u32);
    let mem = vec![0x5Au8; 65 * BLOCK_SIZE];
    let buf = &mem[mem.as_ptr().align_offset(BLOCK_SIZE)..][..64 * BLOCK_SIZE];
    let write = |i, h, off, n: usize| f.write_file(i, h, off, buf.as_ptr(), n, &cx());
    assert_eq!(write(old, ho, 0, 10 * BLOCK_SIZE), Ok(10 * BLOCK_SIZE));
    // Until nothing fits; the end of the last write, which was short or whole.
    let fill = |i, h, mut at: u64| loop {
        match write(i, h, at, buf.len()) {
            Ok(0) => std::panic!("a write of nothing at {at}"),
            Ok(n) => at += n as u64,
            Err(e) => { assert_eq!((e, f.getattr(i).unwrap().size), (ENOSPC, at)); break at }
        }
        assert!(at < 64 << 20);
    };
    let mut at = fill(big, hb, 0);
    // Nine blocks free: a short count, then the error.
    f.setattr(old, &SetAttr { mask: sa::SIZE, size: BLOCK_SIZE as u64, ..SetAttr::default() }, &cx()).unwrap();
    f.sync_fs(true).unwrap(); // (a program's write does this itself)
    let n = write(big, hb, at, buf.len()).unwrap();
    assert!((8..=9).contains(&(n / BLOCK_SIZE)) && n % BLOCK_SIZE == 0, "{n}");
    at = fill(big, hb, at + n as u64);
    let left = f.statfs().unwrap().bfree;
    assert!(left < 64, "statfs promises {left} blocks on a full volume");

    let before = f.getattr(small).unwrap();
    let far = 8u64 << 20; // needs a node block, too
    for off in [0, 1 << 20, far] {
        assert_eq!(write(small, hs, off, 100), Err(ENOSPC));
        assert_eq!(write(small, hd, off, BLOCK_SIZE), Err(ENOSPC));
        assert_eq!(f.write_through(small, off, buf), Err(ENOSPC));
    }
    assert_eq!(f.write_append(small, hs, buf.as_ptr(), 100, &cx()), Err(ENOSPC));
    assert_eq!(f.write_through(small, 1 << 50, buf), Err(EFBIG));
    let after = f.getattr(small).unwrap();
    assert_eq!((after.size, before.size), (0, 0));
    assert_eq!((write(small, hs, 0, 0), write(old, ho, 0, BLOCK_SIZE)), (Ok(0), Ok(BLOCK_SIZE))); // needs no block
    assert_eq!(f.getattr(big).unwrap().size, at);

    // A reservation that does not fit, and a write to its place.
    assert_eq!(f.fallocate_fh(rest, hr, 0, 0, far, &cx()), Err(ENOSPC));
    let held = f.getattr(rest).unwrap().size;
    assert_eq!(write(rest, hr, 0, BLOCK_SIZE), Err(ENOSPC));
    assert_eq!(f.getattr(rest).unwrap().size, held);

    f.sync_fs(true).unwrap();
    tmp.fsck(&disk.image(), "a full volume");
    for (i, h) in [(big, hb), (small, hs), (small, hd), (old, ho), (rest, hr)] { f.release(i, h); }
    for n in names { f.unlink(r, n.as_bytes(), false, &cx()).unwrap(); }
    assert_eq!(free(), all, "blocks are missing");
    tmp.fsck(&disk.image(), "an emptied volume");
}

/// fallocate takes what statfs shows, and every block it reserved can be written: also when the free blocks between old inodes are
/// no use to data, and new files take all the node blocks they can get in between.
fn full_reservation(opts: &str) {
    let tmp = Tmp::new();
    let (disk, f, _) = mount_opts(tmp.mkfs(), opts);
    let r = f.root();
    let big = mk(&f, r, "big", false);
    let h = f.open(big, 1, &cx()).unwrap().0;
    let all = f.statfs().unwrap().bfree;
    let reserve = || {
        assert_eq!(f.fallocate_fh(big, h, 0, 0, 64 << 20, &cx()), Err(ENOSPC));
        f.getattr(big).unwrap().size / BLOCK_SIZE as u64
    };
    let (end, left) = (reserve(), f.statfs().unwrap().bfree);
    assert!(end + 64 > all && left < 64, "{end} of {all} reserved, {left} left");
    f.setattr(big, &SetAttr { mask: sa::SIZE, size: 0, ..SetAttr::default() }, &cx()).unwrap();

    // Inodes in three segments, all but the first few gone again; the directory keeps the room for their names.
    for i in 0..1200 { mk(&f, r, &format!("n{i}"), false); }
    for i in 0..1200 { f.unlink(r, format!("n{i}").as_bytes(), false, &cx()).unwrap(); }
    f.sync_fs(true).unwrap();
    let end = reserve();
    let mut n = 0;
    while n < 1200 {
        match f.create(r, format!("n{n}").as_bytes(), NewNode::Reg, 0o644, &cx()) { Ok(_) => n += 1, Err(e) => { assert_eq!(e, ENOSPC); break } }
    }
    assert!(n > 100 && n < 1200, "{n} files beside the reservation");
    let buf = vec![0xA5u8; BLOCK_SIZE];
    for i in 0..end {
        assert_eq!(f.write_file(big, h, i * BLOCK_SIZE as u64, buf.as_ptr(), BLOCK_SIZE, &cx()), Ok(BLOCK_SIZE), "block {i} of {end}");
    }
    f.sync_fs(true).unwrap();
    tmp.fsck(&disk.image(), "a written reservation");
    f.release(big, h);
}

/// Linux writes the commit block of its checkpoint first and the pack's last block last. A pack whose blocks do not both
/// have their CRC and the same version is not finished: the older one counts, and the volume can be written on it.
fn torn_linux_checkpoint() {
    const B: usize = BLOCK_SIZE;
    fn put(img: &mut [u8], at: usize, b: &[u8; B]) { img[at * B..][..B].copy_from_slice(b); }
    fn get(img: &[u8], at: usize) -> [u8; B] { img[at * B..][..B].try_into().unwrap() }
    fn version(img: &[u8]) -> i32 {
        after_crash_on(img, |port| lock_vol(port).unwrap().cp.ver as i32)
    }
    fn mounts(img: &[u8]) -> bool {
        match unsafe { fork() } {
            0 => {
                let d = Disk::new(img.to_vec());
                let r = std::panic::catch_unwind(|| crate::mount(drivers::blkdev::register(d).unwrap(), "/m", 0).is_some() as i32);
                unsafe { _exit(r.unwrap_or(99)) }
            }
            pid => { let mut st = 0; unsafe { assert_eq!(waitpid(pid, &mut st, 0), pid) }; assert_eq!(st & 0x7F, 0); assert!(st >> 8 < 2); st >> 8 == 1 }
        }
    }
    let tmp = Tmp::new();
    let new = tmp.mkfs();
    let sb = SbInfo::parse(&get(&new, 0)).unwrap();
    let (p0, len) = (sb.cp_blkaddr as usize, (sb.seg_cnt_ckpt / 2 * sb.blocks_per_seg) as usize);
    // A checkpoint as Linux writes it over one of ours: the next version, everything else as it was, our copy of the version too.
    let linux = |img: &[u8], from: usize, to: usize, ver: u64| {
        let mut img = img.to_vec();
        img.copy_within(from * B..(from + len) * B, to * B);
        let mut c = get(&img, from);
        w64(&mut c, CP_VER, ver);
        durable::cp_seal(&mut c);
        put(&mut img, to, &c);
        put(&mut img, to + r32(&c, CP_PACK_TOTAL) as usize - 1, &c);
        img
    };
    let p1 = p0 + len;
    let two = linux(&new, p0, p1, 2);
    let three = linux(&two, p1, p0, 3);
    let last = |img: &[u8], at: usize| at + r32(&get(img, at), CP_PACK_TOTAL) as usize - 1;
    // (the import of a checkpoint of Linux is a checkpoint itself)
    assert_eq!((version(&new), version(&two), version(&three)), (1, 3, 4));

    for (whole, before, at, old) in [(&two, &new, p1, 1), (&three, &two, p0, 3)] {
        // The power went before the last block: it is the one of the checkpoint this pack had before, or of none.
        let (mut torn, z) = (whole.clone(), last(whole, at));
        put(&mut torn, z, &get(before, z));
        assert_eq!(version(&torn), old, "old last block");
        put(&mut torn, z, &[0; B]);
        assert_eq!(version(&torn), old, "no last block");
        // One of the two is damaged, or the length leads out of the pack.
        for x in [at, z] {
            let mut bad = whole.clone();
            bad[x * B + 300] ^= 1;
            assert_eq!(version(&bad), old, "wrong CRC in block {x}");
        }
        for total in [0, 2, sb.blocks_per_seg + 1, u32::MAX] {
            let mut bad = whole.clone();
            let mut c = get(&bad, at);
            w32(&mut c, CP_PACK_TOTAL, total);
            durable::cp_seal(&mut c);
            put(&mut bad, at, &c);
            assert_eq!(version(&bad), old, "a pack of {total} blocks");
        }
        // Written on, from the older one.
        let (disk, f, _) = mount_image(torn);
        mk(&f, f.root(), "after", false);
        f.sync_fs(true).unwrap();
        let img = disk.image();
        tmp.fsck(&img, "after a torn checkpoint");
        assert_eq!(after_crash(&img, |f| lk(f, f.root(), "after").is_some() as i32), 1);
    }
    // The last block cannot be read: with or without a finished checkpoint beside it, the volume can be looked at only.
    let state = |img: &[u8]| after_crash_on(img, |port| {
        let m = lock_vol(port).unwrap();
        m.cp.ver as i32 * 2 + m.read_only as i32
    });
    let mut alone = two.clone();
    alone[p0 * B..][..B].fill(0);
    for (img, at, ver) in [(&three, p0, 2), (&alone, p1, 2)] {
        UNREADABLE.store(last(img, at), core::sync::atomic::Ordering::Relaxed);
        assert_eq!(state(img), ver * 2 + 1, "unreadable last block");
    }
    UNREADABLE.store(usize::MAX, core::sync::atomic::Ordering::Relaxed);

    // The CRC in front of the version bitmaps: checked as well, in both blocks.
    let mut large = two.clone();
    let mut c = get(&large, p1);
    let fl = r32(&c, CP_CKPT_FLAGS) | cpflags::CP_LARGE_NAT_BITMAP_FLAG;
    w32(&mut c, CP_CKPT_FLAGS, fl);
    w32(&mut c, durable::CP_CHKSUM_FIELD, CP_VER_BITMAP as u32);
    let crc = durable::large_nat_crc(&c);
    w32(&mut c, CP_VER_BITMAP, crc);
    for at in [p1, last(&two, p1)] { put(&mut large, at, &c); }
    assert_eq!(state(&large), 2 * 2 + 1, "large bitmap");
    for x in [p1, last(&two, p1)] {
        let mut bad = large.clone();
        bad[x * B + 300] ^= 1;
        assert_eq!(state(&bad), 1 * 2, "large bitmap, wrong CRC in block {x}");
    }

    // A checkpoint of ours whose journal is damaged, beside the pack mkfs left as version 0: not that one, and read-only.
    let (disk, f, _) = mount_image(new.clone());
    mk(&f, f.root(), "file", false);
    f.sync_fs(true).unwrap();
    let mut img = disk.image();
    assert!(r64(&get(&img, p1), CP_VER) == 2 && r32(&get(&img, p1), durable::CPJ_BLOCKS_OFF) > 0);
    img[p0 * B..][..B].fill(0);
    assert_eq!(state(&img) >> 1, 2);
    img[(p1 + 1 + sb.cp_payload as usize) * B + 100] ^= 1;
    assert_eq!(state(&img), 2 * 2 + 1, "damaged journal");
    // With a whole checkpoint before it: that one, read-only as well, and nothing is written.
    let (disk, f, _) = mount_image(new.clone());
    for n in ["one", "two"] {
        mk(&f, f.root(), n, false);
        f.sync_fs(true).unwrap();
    }
    let mut img = disk.image();
    for (at, ver) in [(p1, 2), (p0, 3)] {
        assert!(r64(&get(&img, at), CP_VER) == ver && r32(&get(&img, at), durable::CPJ_BLOCKS_OFF) > 0);
    }
    assert_eq!(state(&img) >> 1, 3);
    img[(p0 + 1 + sb.cp_payload as usize) * B + 100] ^= 1;
    assert_eq!(state(&img), 2 * 2 + 1, "damaged journal beside a whole checkpoint");
    let (disk, f, _) = mount_image(img.clone());
    assert!(f.create(f.root(), b"three", NewNode::Reg, 0o644, &cx()).is_err_and(|e| e == EROFS));
    let _ = f.sync_fs(true);
    assert!(disk.image() == img, "a read-only mount wrote");

    // No finished checkpoint at all.
    let mut none = two.clone();
    for at in [p0, p1] { none[at * B + 300] ^= 1; }
    assert!(mounts(&two) && !mounts(&none));
}

/// Linux packs the summaries of its three data logs into one or two blocks when they fit: of a new segment as many as it has used, of
/// a reused one (`alloc_type` SSR) all, wherever the log is in it. After our mount the summary area has them, each where it belongs.
fn compact_summaries() {
    const B: usize = BLOCK_SIZE;
    const ENTS: usize = 512 * SSA_ENTRY;
    let tmp = Tmp::new();
    let (disk, f, port) = mount_image(tmp.mkfs());
    let i = mk(&f, f.root(), "file", false);
    let h = f.open(i, 2, &cx()).unwrap().0;
    let data: Vec<u8> = (0..5 << 20).map(|k: u32| (k / 4096 + k) as u8).collect();
    assert_eq!(f.write_file(i, h, 0, data.as_ptr(), data.len(), &cx()).unwrap(), data.len());
    f.release(i, h);
    f.sync_fs(true).unwrap();
    assert!(crate::unmount("/m", port));
    let img = disk.image();
    tmp.fsck(&img, "before Linux");
    let sb = SbInfo::parse(&img[..B].try_into().unwrap()).unwrap();
    let (p0, len) = (sb.cp_blkaddr as usize, (sb.seg_cnt_ckpt / 2 * sb.blocks_per_seg) as usize);
    let ssa = |seg: u32| ((sb.main_blkaddr - sb.seg_cnt_ssa * sb.blocks_per_seg + seg) as usize) * B;
    let (from, to) = if r64(&img, p0 * B) > r64(&img, (p0 + len) * B) { (p0, p0 + len) } else { (p0 + len, p0) };
    let ents = |seg: u32| &img[ssa(seg)..][..ENTS];
    // Two segments that the file fills, and one with nothing in it.
    let full: Vec<u32> = (0..sb.seg_cnt_main).filter(|&s| img[ssa(s) + SSA_FOOTER] == 0 && ents(s).chunks(SSA_ENTRY).all(|e| r32(e, 0) != 0)).take(2).collect();
    let none = (0..sb.seg_cnt_main).rev().find(|&s| ents(s).iter().all(|&b| b == 0)).unwrap();
    assert_eq!(full.len(), 2);
    let (a, b) = (full[0], full[1]);
    // Per data log: segment, place in it, reused?
    for logs in [[(a, 100, false), (b, 480, false), (none, 0, false)], [(a, 7, true), (b, 300, false), (none, 0, false)],
                 [(a, 300, false), (b, 0, true), (none, 0, false)], [(none, 9, true), (a, 200, false), (b, 211, false)]] {
        let mut l = img.clone();
        let mut c: [u8; B] = img[from * B..][..B].try_into().unwrap();
        w64(&mut c, CP_VER, r64(&img, from * B) + 1);
        // The two journals, both empty, and the entries: as many as fit in front of the footer, the rest in the next block.
        let mut packed = vec![0u8; 2 * 507];
        for (t, &(seg, at, reused)) in logs.iter().enumerate() {
            w32(&mut c, CP_CUR_DATA_SEGNO + 4 * t, seg);
            w16(&mut c, CP_CUR_DATA_BLKOFF + 2 * t, at);
            c[CP_ALLOC_TYPE + t] = reused as u8;
            for e in ents(seg).chunks(SSA_ENTRY).take(if reused { 512 } else { at as usize }) {
                if packed.len() % B + SSA_ENTRY > SSA_FOOTER { packed.resize(packed.len().next_multiple_of(B), 0); }
                packed.extend_from_slice(e);
            }
            // The summary area still has what was there before the log came to this segment.
            if !reused { l[ssa(seg)..][..ENTS].fill(0); }
        }
        packed.resize(packed.len().next_multiple_of(B), 0);
        assert!(packed.len() <= 2 * B);
        for t in 0..3 {
            let seg = r32(&c, CP_CUR_NODE_SEGNO + 4 * t);
            packed.extend_from_slice(&img[ssa(seg)..][..B]);
        }
        let start = 1 + sb.cp_payload as usize;
        let total = start + packed.len() / B + 1;
        w32(&mut c, CP_CKPT_FLAGS, CP_UMOUNT_FLAG | CP_COMPACT_SUM | cpflags::CP_CRC_RECOVERY_FLAG);
        w32(&mut c, CP_START_SUM, start as u32);
        w32(&mut c, CP_PACK_TOTAL, total as u32);
        durable::cp_seal(&mut c);
        l.copy_within((from + 1) * B..(from + start) * B, (to + 1) * B);
        l[(to + start) * B..][..packed.len()].copy_from_slice(&packed);
        for at in [to, to + total - 1] { l[at * B..][..B].copy_from_slice(&c); }

        let out = tmp.0.join("compact");
        assert_eq!(in_child(|| {
            let (disk, f, port) = mount_image(l.clone());
            assert!(!lock_vol(port).unwrap().read_only);
            assert!(read_all(&f, lk(&f, f.root(), "file").unwrap()) == data);
            assert!(crate::unmount("/m", port));
            std::fs::write(&out, disk.image()).unwrap();
            0
        }), 0);
        let got = std::fs::read(&out).unwrap();
        for &(seg, at, reused) in &logs {
            let n = if reused { ENTS } else { at as usize * SSA_ENTRY };
            assert!(got[ssa(seg)..][..n] == ents(seg)[..n], "summary of segment {seg}, logs {logs:?}");
        }
    }
}

/// A checkpoint of Linux that is not from an unmount has its journals and summaries elsewhere in the pack than one that is, but on a
/// volume mounted with `fastboot` in the same place. A pack that does not fit what it says is not used: read-only, with the one before.
fn linux_journals() {
    const B: usize = BLOCK_SIZE;
    let tmp = Tmp::new();
    let (disk, f, port) = mount_image(tmp.mkfs());
    for n in ["one", "two"] {
        let i = mk(&f, f.root(), n, false);
        let h = f.open(i, 2, &cx()).unwrap().0;
        assert_eq!(f.write_file(i, h, 0, n.repeat(3000).as_ptr(), 9000, &cx()).unwrap(), 9000);
        f.release(i, h);
        f.sync_fs(true).unwrap();
    }
    let nids = ["one", "two"].map(|n| lk(&f, f.root(), n).unwrap().0 as u32);
    assert!(crate::unmount("/m", port));
    let img = disk.image();
    let sb = SbInfo::parse(&img[..B].try_into().unwrap()).unwrap();
    let (p0, len) = (sb.cp_blkaddr as usize, (sb.seg_cnt_ckpt / 2 * sb.blocks_per_seg) as usize);
    let ssa = |seg: u32| ((sb.main_blkaddr - sb.seg_cnt_ssa * sb.blocks_per_seg + seg) as usize) * B;
    let (from, to) = if r64(&img, p0 * B) > r64(&img, (p0 + len) * B) { (p0, p0 + len) } else { (p0 + len, p0) };
    let old: [u8; B] = img[from * B..][..B].try_into().unwrap();
    let ver = r64(&old, CP_VER) + 1;
    let nat = |nid: u32| sb.nat_addr(nid / NAT_ENTRY_PER_BLK as u32) as usize * B + nid as usize % NAT_ENTRY_PER_BLK * NAT_ENTRY_SIZE;
    let logs: Vec<u32> = (0..6).map(|t| r32(&old, if t < 3 { CP_CUR_DATA_SEGNO + 4 * t } else { CP_CUR_NODE_SEGNO + 4 * (t - 3) })).collect();
    // A pack as Linux writes it with these flags; the address of file "two" is in the NAT journal only, what the SIT has of the hot
    // data log in the SIT journal only, and both tables have something older.
    let pack = |flags: u32, change: &dyn Fn(&mut [u8; B], &mut Vec<u8>)| -> Vec<u8> {
        let mut l = img.clone();
        let mut c = old;
        w64(&mut c, CP_VER, ver);
        let mut sums: Vec<u8> = Vec::new();
        for t in 0..if flags & (CP_UMOUNT_FLAG | cpflags::CP_FASTBOOT_FLAG) != 0 { 6 } else { 3 } { sums.extend_from_slice(&img[ssa(logs[t])..][..B]); }
        for b in sums.chunks_mut(B) { b[SUM_JOFF..][..SUM_JSZ].fill(0); }
        w16(&mut sums, SUM_JOFF, 1);
        w32(&mut sums, SUM_JOFF + 2, nids[1]);
        sums[SUM_JOFF + 6..][..NAT_ENTRY_SIZE].copy_from_slice(&img[nat(nids[1])..][..NAT_ENTRY_SIZE]);
        l.copy_within(nat(nids[0])..nat(nids[0]) + NAT_ENTRY_SIZE, nat(nids[1]));
        let sit = sb.sit_addr(logs[0] / SIT_PER_BLK as u32) as usize * B + logs[0] as usize % SIT_PER_BLK * SIT_ENTRY_SIZE;
        w16(&mut sums, 2 * B + SUM_JOFF, 1);
        w32(&mut sums, 2 * B + SUM_JOFF + 2, logs[0]);
        sums[2 * B + SUM_JOFF + 6..][..SIT_ENTRY_SIZE].copy_from_slice(&img[sit..][..SIT_ENTRY_SIZE]);
        l[sit..][..SIT_ENTRY_SIZE].fill(0);
        // The NAT block of the two files and the SIT block of the log are in copy 1; copy 0 has what the checkpoint before needs.
        let (na, sa) = (sb.nat_addr(nids[1] / NAT_ENTRY_PER_BLK as u32) as usize, sb.sit_addr(logs[0] / SIT_PER_BLK as u32) as usize);
        let (nb, sit_bm) = (nids[1] as usize / NAT_ENTRY_PER_BLK, r32(&c, CP_SIT_BM_SIZE) as usize);
        for (a, away, at, i) in [(na, sb.blocks_per_seg, CP_VER_BITMAP + sit_bm, nb),
                                 (sa, sb.seg_cnt_sit / 2 * sb.blocks_per_seg, CP_VER_BITMAP, logs[0] as usize / SIT_PER_BLK)] {
            l.copy_within(a * B..(a + 1) * B, (a + away as usize) * B);
            l[a * B..][..B].copy_from_slice(&img[a * B..][..B]);
            c[at + i / 8] |= 0x80 >> (i % 8);
        }
        // A new owner behind the place of the log is in the pack only.
        sums[511 * SSA_ENTRY..][..SSA_ENTRY].copy_from_slice(&[7, 0, 0, 0, 0, 3, 0]);
        let start = 1 + sb.cp_payload as usize;
        w32(&mut c, CP_CKPT_FLAGS, flags | cpflags::CP_CRC_RECOVERY_FLAG);
        w32(&mut c, CP_START_SUM, start as u32);
        w32(&mut c, CP_PACK_TOTAL, (start + sums.len() / B + 1) as u32);
        change(&mut c, &mut sums);
        durable::cp_seal(&mut c);
        l.copy_within((from + 1) * B..(from + start) * B, (to + 1) * B);
        l[(to + start) * B..][..sums.len()].copy_from_slice(&sums);
        for at in [to, to + start + sums.len() / B] { l[at * B..][..B].copy_from_slice(&c); }
        l
    };
    let none = |_: &mut [u8; B], _: &mut Vec<u8>| ();
    let out = tmp.0.join("journals");
    // What a mount shows of file "two", and whether it is read-only. (0: another file's contents)
    let look = |l: &[u8]| in_child(|| {
        let (disk, f, port) = mount_image(l.to_vec());
        let ro = lock_vol(port).unwrap().read_only as i32;
        let got = lk(&f, f.root(), "two").map(|i| f.getattr(i).ok().filter(|a| a.size == 9000).map_or(Vec::new(), |_| read_all(&f, i)));
        let right = got.is_some_and(|g| g == "two".repeat(3000).as_bytes()) as i32;
        if ro == 0 { assert!(crate::unmount("/m", port)); }
        std::fs::write(&out, disk.image()).unwrap();
        2 * right + ro
    });
    // An unmount. A checkpoint after which the power went, with and without the node summaries: nothing tells that no fsync is lost
    // there, so it is read-only, but it shows the newest state.
    for (flags, want) in [(CP_UMOUNT_FLAG, 2), (CP_UMOUNT_FLAG | cpflags::CP_FASTBOOT_FLAG, 2), (cpflags::CP_FASTBOOT_FLAG, 3), (0, 3)] {
        let l = pack(flags, &none);
        assert_eq!(look(&l), want, "flags {flags:#x}");
        if want == 2 {
            let got = std::fs::read(&out).unwrap();
            tmp.fsck(&got, "after journals of Linux");
            assert_eq!(got[ssa(logs[0]) + 511 * SSA_ENTRY..][..SSA_ENTRY], [7, 0, 0, 0, 0, 3, 0], "an owner behind the log");
        }
    }
    let up = CP_UMOUNT_FLAG;
    let field = |at: usize, v: u32| move |c: &mut [u8; B], _: &mut Vec<u8>| w32(c, at, v);
    // The checkpoint before has no journal of Linux: the volume as it was then.
    let bad: [(&str, Vec<u8>); 10] = [
        ("no node summaries in a pack with that flag", pack(up, &|c, s| { s.truncate(3 * B); let n = r32(c, CP_PACK_TOTAL) - 3; w32(c, CP_PACK_TOTAL, n); })),
        ("compacted summaries behind the end", pack(up | CP_COMPACT_SUM, &field(CP_START_SUM, 9))),
        ("compacted summaries in the commit block", pack(up | CP_COMPACT_SUM, &field(CP_START_SUM, 0))),
        ("more entries in the NAT journal than fit", pack(up, &|_, s| w16(s, SUM_JOFF, 39))),
        ("a node number that the table has not", pack(up, &|_, s| w32(s, SUM_JOFF + 2, u32::MAX))),
        ("a short SIT bitmap", pack(up, &|c, _| { let n = r32(c, CP_SIT_BM_SIZE) / 2; w32(c, CP_SIT_BM_SIZE, n); })),
        ("a short NAT bitmap", pack(up, &|c, _| { let n = r32(c, CP_NAT_BM_SIZE) / 2; w32(c, CP_NAT_BM_SIZE, n); })),
        ("a log outside of the volume", pack(up, &field(CP_CUR_DATA_SEGNO + 4, sb.seg_cnt_main))),
        ("a log behind its segment", pack(up, &|c, _| w16(c, CP_CUR_NODE_BLKOFF, 512))),
        ("two logs in one segment", pack(up, &field(CP_CUR_DATA_SEGNO + 4, logs[4]))),
    ];
    for (what, l) in &bad {
        let r = look(l);
        assert_eq!(r & 1, 1, "{what}: writable");
        assert!(std::fs::read(&out).unwrap() == *l, "{what}: written");
    }
    // A flag from the future, a resize that was cut, a SIT journal that is none: the files are right, but nothing is written.
    for (what, l) in [("an unknown flag", pack(up | 0x8000, &none)), ("a resize", pack(up | 0x4000, &none)),
                      ("a wrong SIT journal", pack(up, &|_, s| w16(s, 2 * B + SUM_JOFF, 7)))] {
        assert_eq!(look(&l), 3, "{what}");
        assert!(std::fs::read(&out).unwrap() == l, "{what}: written");
    }

    // Several logs of a volume that can only be read are in segment 0: mkfs.f2fs makes it so, and Linux takes it.
    if let Some(v) = tmp.linux_mkfs("ro", 64) {
        let sb = SbInfo::parse(&v[..B].try_into().unwrap()).unwrap();
        let p = LinuxPack::of(&sb, &v[sb.cp_blkaddr as usize * B..][..B].try_into().unwrap());
        assert!(p.is_ok_and(|p| (1..6).any(|t| p.logs[t].0 == p.logs[0].0)), "a volume of mkfs.f2fs -O ro");
    }

    // Volumes that a real Linux left like that (scripts/f2fslx/fastboot.py).
    let Ok(dir) = std::env::var("F2FS_LINUX_FASTBOOT") else { return };
    for kind in ["normal", "compact"] {
        let img = std::fs::read(format!("{dir}/{kind}.img")).unwrap();
        let r = in_child(|| {
            let (disk, f, port) = mount_image(img.clone());
            assert!(!lock_vol(port).unwrap().read_only);
            let d = lk(&f, f.root(), "d").unwrap();
            for k in 1..=60 {
                let (n, want) = (format!("f{k}"), if k % 3 == 0 { format!("changed {k}\n") } else { format!("file {k}\n") });
                assert_eq!(lk(&f, d, &n).map(|i| String::from_utf8(read_all(&f, i)).unwrap()), Some(want), "{kind}: {n}");
            }
            assert!(read_all(&f, lk(&f, d, "after").unwrap()) == vec![b'x'; 12288], "{kind}: what fsync promised");
            assert!(crate::unmount("/m", port));
            std::fs::write(format!("{dir}/{kind}.out"), disk.image()).unwrap();
            0
        });
        assert_eq!(r, 0, "{kind}");
        tmp.fsck(&std::fs::read(format!("{dir}/{kind}.out")).unwrap(), kind);
    }
}

/// What a mount shows of `files`, and whether it is read-only; it must not write. (2: all are right, 1: read-only)
fn look_at(img: &[u8], files: &[(&str, &[u8])]) -> i32 {
    in_child(|| {
        let (disk, f, port) = mount_image(img.to_vec());
        let ro = lock_vol(port).unwrap().read_only;
        let right = files.iter().all(|(n, want)| lk(&f, f.root(), n).is_some_and(|i| f.getattr(i).is_ok_and(|a| a.size == want.len() as u64) && read_all(&f, i) == *want));
        if ro {
            assert_eq!(f.create(f.root(), b"new", NewNode::Reg, 0o644, &cx()).err(), Some(EROFS));
            assert!(crate::remount_by_port(port, false, Some(&|| false)) != 0, "writable after a remount");
            assert!(crate::unmount("/m", port));
            assert!(disk.image() == img, "a read-only mount wrote");
        }
        2 * right as i32 + ro as i32
    })
}

/// A volume of mkfs.f2fs -i has its version bitmaps the other way round, behind the checksum. Read-only, it shows the newest copy of
/// each table block.
fn large_nat_bitmap() {
    const B: usize = BLOCK_SIZE;
    // Where the bitmaps are, for each layout that Linux has: with the NAT's bits 1 and the SIT's 2.
    let mut sb = SbInfo::parse(&Tmp::new().mkfs()[..B].try_into().unwrap()).unwrap();
    let at = CP_VER_BITMAP;
    for (large, crc_at, payload, nat_len, nat, sit) in [
        (false, durable::CP_CRC_OFF, 0, 128, at + 64, at), (false, durable::CP_CRC_OFF, 1, 128, at, B),
        (true, at, 0, 128, at + 4, at + 4 + 128), (true, durable::CP_CRC_OFF, 0, 128, at, at + 128),
        (true, at, 2, 3840, at + 4, at + 4 + 3840), (true, at, 2, 4032, at + 4, at + 4 + 4032),
    ] {
        let mut img = vec![0u8; 8 * B];
        img[nat..][..nat_len].fill(1);
        img[sit..][..64].fill(2);
        w32(&mut img, CP_CKPT_FLAGS, if large { cpflags::CP_LARGE_NAT_BITMAP_FLAG } else { 0 });
        w32(&mut img, durable::CP_CHKSUM_FIELD, crc_at as u32);
        w32(&mut img, CP_SIT_BM_SIZE, 64);
        w32(&mut img, CP_NAT_BM_SIZE, nat_len as u32);
        sb.cp_payload = payload;
        let c: [u8; B] = img[..B].try_into().unwrap();
        let dev = drivers::blkdev::register(Disk::new(img)).unwrap();
        let mut lost = false;
        let got = linux_bitmaps(dev, &sb, &c, 0, true, &mut lost);
        assert!(got.is_ok_and(|(s, n)| s == [2; 64] && n == vec![1; nat_len]) && !lost, "large {large}, checksum at {crc_at}, payload {payload}");
        let mut c = c;
        w32(&mut c, CP_NAT_BM_SIZE, 3 * B as u32);
        assert!(linux_bitmaps(dev, &sb, &c, 0, true, &mut lost).is_err(), "bitmaps behind the end");
    }

    let tmp = Tmp::new();
    let text = "a file\n".repeat(3000);
    let files: [(&str, &[u8]); 2] = [("one", text.as_bytes()), ("two", b"small")];
    let Some(img) = tmp.linux_volume(&["-i"], 64, &files) else { return };
    let sb = SbInfo::parse(&img[..B].try_into().unwrap()).unwrap();
    let p = [0, 1].map(|k| (sb.cp_blkaddr + k * (sb.seg_cnt_ckpt / 2 * sb.blocks_per_seg)) as usize).into_iter().max_by_key(|&p| r64(&img, p * B)).unwrap();
    assert!(cp_crc_in_front(&img[p * B..][..B].try_into().unwrap()), "mkfs.f2fs -i");
    assert_eq!(look_at(&img, &files), 3, "as sload.f2fs left it");
    // As Linux leaves it: the newest NAT block 0 is in one copy, the bit names it, and the other copy is older.
    let (a0, a1) = (sb.nat_addr(0) as usize, (sb.nat_addr(0) + sb.blocks_per_seg) as usize);
    let bit = p * B + CP_VER_BITMAP + 4;
    let newest = if img[bit] & 0x80 == 0 { a0 } else { a1 };
    let end = p + r32(&img, p * B + CP_PACK_TOTAL) as usize - 1;
    for one in [false, true] {
        let mut l = img.clone();
        l[a0 * B..][..B].fill(0);
        l[a1 * B..][..B].fill(0);
        l[if one { a1 } else { a0 } * B..][..B].copy_from_slice(&img[newest * B..][..B]);
        l[bit] = l[bit] & 0x7F | (one as u8) << 7;
        // (sload.f2fs leaves the same checkpoint in both packs)
        w64(&mut l, p * B + CP_VER, r64(&img, p * B + CP_VER) + 1);
        let crc = durable::large_nat_crc(&l[p * B..][..B].try_into().unwrap());
        w32(&mut l, p * B + CP_VER_BITMAP, crc);
        l.copy_within(p * B..(p + 1) * B, end * B);
        assert_eq!(look_at(&l, &files), 3, "the newest NAT block in copy {}", one as u8);
    }
}

/// A volume of mkfs.f2fs -O ro has several logs in one segment, no summary area and no overprovision: read-only, as on Linux.
fn linux_ro_volume() {
    let tmp = Tmp::new();
    let text = "a file\n".repeat(300_000);
    let files: [(&str, &[u8]); 2] = [("one", text.as_bytes()), ("two", b"small")];
    let Some(img) = tmp.linux_volume(&["-O", "ro"], 64, &files) else { return };
    assert_eq!(look_at(&img, &files), 3);
}

/// Owner entries that an earlier import left wrong: the mount option `ssafix` puts them right. Without it nothing looks at them, and with
/// it a volume is never worse off than without.
fn wrong_owners() {
    const B: usize = BLOCK_SIZE;
    use atomic::Ordering::Relaxed;
    let tmp = Tmp::new();
    let fill = |f: &F2fsFs, files: &[(String, usize)], data: &[u8]| for (n, len) in files {
        let i = mk(f, f.root(), n, false);
        let h = f.open(i, 2, &cx()).unwrap().0;
        assert_eq!(f.write_file(i, h, 0, data.as_ptr(), *len, &cx()).unwrap(), *len);
        f.release(i, h);
    };
    let data: Vec<u8> = (0..9 << 20).map(|k: u32| (k / 4096 + k) as u8).collect();
    // One file with two nodes of its own for addresses, and some small ones.
    let files: Vec<(String, usize)> = core::iter::once((format!("big"), data.len())).chain((0..40).map(|k| (format!("s{k}"), 5000 + k))).collect();
    let (disk, f, port) = mount_image(tmp.mkfs());
    fill(&f, &files, &data);
    f.sync_fs(true).unwrap();
    let nids: Vec<u32> = files.iter().map(|(n, _)| lk(&f, f.root(), n).unwrap().0 as u32).collect();
    assert!(crate::unmount("/m", port));
    let img = disk.image();
    let sb = SbInfo::parse(&img[..B].try_into().unwrap()).unwrap();
    assert!(!sb.big_cp() && sb.feat & SB_FEAT_INODE_CHKSUM == 0);
    let (p0, len) = (sb.cp_blkaddr as usize, (sb.seg_cnt_ckpt / 2 * sb.blocks_per_seg) as usize);
    let newest = |img: &[u8]| if r64(img, p0 * B) > r64(img, (p0 + len) * B) { (p0, p0 + len) } else { (p0 + len, p0) };
    let ssa0 = (sb.main_blkaddr - sb.seg_cnt_ssa * sb.blocks_per_seg) as usize;
    let ssa = |seg: u32| (ssa0 + seg as usize) * B;
    // Where the entry of block `a` is, and where node `nid` is.
    let entry = |a: u32| { let r = a - sb.main_blkaddr; ssa(r / sb.blocks_per_seg) + (r % sb.blocks_per_seg) as usize * SSA_ENTRY };
    let node = |img: &[u8], nid: u32| r32(img, sb.nat_addr(nid / NAT_ENTRY_PER_BLK as u32) as usize * B + nid as usize % NAT_ENTRY_PER_BLK * NAT_ENTRY_SIZE + 5);
    let block = |img: &[u8], a: u32| -> [u8; B] { img[a as usize * B..][..B].try_into().unwrap() };
    let marked = |img: &[u8]| [p0, p0 + len].map(|at| r32(img, at * B + ssafix::CP_SSA_SIG) != 0);
    let out = tmp.0.join("owners");
    let n = tmp.0.join("n");
    // A mount with these options, the walk, and a new file: what the walk says, and the volume afterwards. `lost`: a block that cannot be read
    // from the walk on. The volume can always be written after it.
    let walk = |img: &[u8], opts: &str, lost: usize| {
        assert_eq!(in_child(|| {
            let (disk, f, port) = mount_opts(img.to_vec(), opts);
            let dev = { let mut g = lock_vol(port).unwrap(); g.cache.drop_clean(); g.dev };
            UNREADABLE.store(lost, Relaxed);
            let r = ssafix::run(port);
            std::fs::write(&n, format!("{r:?}")).unwrap();
            assert!(!io_err(dev) && !lock_vol(port).unwrap().read_only, "the walk made the volume unwritable");
            let after = (0..).map(|k| format!("after{k}")).find(|n| lk(&f, f.root(), n).is_none()).unwrap();
            fill(&f, &[(after.clone(), 20000)], &data);
            f.sync_fs(true).unwrap();
            assert!(!io_err(dev));
            assert!(read_all(&f, lk(&f, f.root(), &after).unwrap()) == data[..20000]);
            UNREADABLE.store(usize::MAX, Relaxed);
            if let Some(i) = lk(&f, f.root(), "big") { assert!(read_all(&f, i) == data); }
            assert!(crate::unmount("/m", port));
            std::fs::write(&out, disk.image()).unwrap();
            0
        }), 0);
        (std::fs::read_to_string(&n).unwrap(), std::fs::read(&out).unwrap())
    };
    let none = usize::MAX;
    let said = |fixed: usize, unread: usize, left: usize| format!("{:?}", Some(ssafix::Report { fixed: fixed as u32, unread: unread as u32, left: left as u32 }));

    // Empty entries, other owners, and another place in the owner, in every kind of segment.
    let mut bad = img.clone();
    let mut at = Vec::new();
    for s in 0..sb.seg_cnt_main {
        for k in 0..512 {
            let a = sb.main_blkaddr + s * sb.blocks_per_seg + k as u32;
            let sit = sb.sit_addr(s / SIT_PER_BLK as u32) as usize * B + s as usize % SIT_PER_BLK * SIT_ENTRY_SIZE + SIT_VMAP_OFF;
            if img[sit + k / 8] & sit_vbit(k) == 0 || a % 4 == 0 { continue; }
            let e = &mut bad[entry(a)..][..SSA_ENTRY];
            match a % 4 { 1 => e.fill(0), 2 => e[..4].copy_from_slice(&77u32.to_le_bytes()), _ => e[5] ^= 1 }
            at.push(a);
        }
    }
    let broken = at.len();
    assert!(broken > 1000);
    // The entries that were wrong or not, of blocks that the volume had before `walk` wrote its file.
    let right = |got: &[u8]| at.iter().filter(|&&a| got[entry(a)..][..SSA_ENTRY] == img[entry(a)..][..SSA_ENTRY]).count();

    // Off: no walk, no entry changed, no mark. The mark of an earlier walk does not outlive a mount without it either.
    assert_eq!(marked(&img), [false, false]);
    let (r, got) = walk(&bad, "", none);
    assert!(r == "None" && right(&got) == 0 && marked(&got) == [false, false], "off: {r}");
    let (r, good) = walk(&bad, "ssafix", none);
    assert_eq!(r, said(broken, 0, 0));
    assert!(right(&good) == broken && marked(&good)[(newest(&good).0 != p0) as usize]);
    tmp.fsck(&good, "after the repair");
    let (r, again) = walk(&good, "ssafix", none);
    assert!(r == "None" && marked(&again)[(newest(&again).0 != p0) as usize], "{r}: only once");
    let (_, off) = walk(&good, "nossafix", none);
    assert!(!marked(&off)[(newest(&off).0 != p0) as usize]);
    assert_eq!(walk(&off, "ssafix", none).0, said(0, 0, 0));

    // Who may vouch for the entries.
    let known = |img: &[u8]| in_child(|| lock_vol(mount_opts(img.to_vec(), "ssafix").2).unwrap().ssa_ok as i32) == 1;
    let linux = |f: &dyn Fn(&mut [u8; B])| {
        let (mut img, (new, old)) = (good.clone(), newest(&good));
        let mut c = block(&img, new as u32);
        f(&mut c);
        let v = r64(&c, CP_VER);
        w64(&mut c, CP_VER, v + 1);
        durable::cp_seal(&mut c);
        let total = r32(&c, CP_PACK_TOTAL) as usize;
        img.copy_within(new * B..(new + total) * B, old * B);
        for b in [old, old + total - 1] { img[b * B..][..B].copy_from_slice(&c); }
        img
    };
    assert!(known(&good) && known(&linux(&|_| ())), "a walk, and Linux after it");
    assert!(!known(&img) && !known(&linux(&|c| c[ssafix::CP_SSA_SIG..][..4].fill(0))), "no walk, and Linux after that");
    // (resize.f2fs clears the private area, too)
    assert!(!known(&linux(&|c| c[2048..3072].fill(0))), "nothing says so");
    let c = block(&linux(&|_| ()), newest(&good).1 as u32);
    assert!(ssafix::known_good(&c, true, false) && !ssafix::known_good(&c, true, true), "version bitmaps in the place of the mark");

    // Something that cannot be read, and that only the walk wants: the inode of a file that nobody uses, a node of the large file, a
    // block of the summaries, one of the file table. The rest is put right, there is no mark, and the volume works.
    let (s9, big) = (node(&img, nids[10]), node(&img, nids[0]));
    let dnode = node(&img, inode_get_nid(&block(&img, big), 0));
    let full = (inode_get_blkaddr(&block(&img, big), 600) - sb.main_blkaddr) / sb.blocks_per_seg;
    for (what, lost) in [("an inode", s9 as usize), ("a node", dnode as usize), ("a summary block", ssa(full) / B), ("the file table", sb.nat_addr(1) as usize)] {
        let (r, got) = walk(&bad, "ssafix", lost);
        let n = right(&got);
        assert!(r.starts_with(&format!("Some(Report {{ fixed: {n}, unread: 1, left: ")), "{what}: {r}, {n} right");
        assert!(n > broken / 3 && (n < broken || what == "the file table") && marked(&got) == [false, false], "{what}");
    }

    // Damage: it stays as it is, nothing right is lost to it, and there is no mark.
    let damage = |what: &str, img: &[u8], entries: &[u32], fixed: usize, left: usize| {
        let (r, got) = walk(img, "ssafix", none);
        assert_eq!(r, said(fixed, 0, left), "{what}");
        for &a in entries { assert_eq!(got[entry(a)..][..SSA_ENTRY], img[entry(a)..][..SSA_ENTRY], "{what}: the entry of {a}"); }
        assert_eq!(marked(&got), [false, false], "{what}");
    };
    let (s5, s6) = (node(&img, nids[6]), node(&img, nids[7]));
    let (own, other) = (inode_get_blkaddr(&block(&img, s5), 1), inode_get_blkaddr(&block(&img, s6), 0));
    let set = |slot: u32| { let mut l = img.clone(); inode_set_blkaddr(&mut l[s5 as usize * B..][..B], 1, slot); l };
    // (before and behind the file that has the block)
    damage("a block of another file", &set(other), &[other, own], 0, 1);
    damage("a block of a file before", &set(inode_get_blkaddr(&block(&img, node(&img, nids[2])), 0)), &[own], 0, 1);
    damage("a node block as data", &set(s6), &[s6], 0, 1);
    damage("no block at all", &set(sb.block_count as u32 + 5), &[own], 0, 1);
    let mut l = img.clone();
    w32(&mut l, s5 as usize * B + NODE_FOOTER, 4000);
    damage("a node that is another one", &l, &[s5, own], 0, 1);
    // The owner that is named has the block: whatever else is wrong with the entry, it is not touched.
    let mut l = img.clone();
    l[entry(own) + 4] ^= 1;
    damage("another version", &l, &[own], 0, 1);
    // Two entries of one node block.
    let mut l = img.clone();
    l.copy_within(s6 as usize * B..(s6 as usize + 1) * B, s5 as usize * B);
    damage("a node twice", &l, &[s5, s6], 0, 1);

    // An inode with a wrong checksum is passed over like one that cannot be read.
    if let Some(v) = tmp.linux_mkfs("extra_attr,inode_checksum", 64) {
        assert_eq!(in_child(|| {
            let (disk, f, port) = mount_image(v.clone());
            fill(&f, &files[1..], &data);
            f.sync_fs(true).unwrap(); // (so that the journal of the unmount has no summaries, which would undo the damage below)
            let nids: Vec<u8> = files[1..].iter().flat_map(|(n, _)| (lk(&f, f.root(), n).unwrap().0 as u32).to_le_bytes()).collect();
            assert!(crate::unmount("/m", port));
            std::fs::write(&out, disk.image()).unwrap();
            std::fs::write(&n, nids).unwrap();
            0
        }), 0);
        let (mut l, ids) = (std::fs::read(&out).unwrap(), std::fs::read(&n).unwrap());
        let sb = SbInfo::parse(&l[..B].try_into().unwrap()).unwrap();
        let at = |l: &[u8], k: usize| { let nid = r32(&ids, k * 4); r32(l, sb.nat_addr(nid / NAT_ENTRY_PER_BLK as u32) as usize * B + nid as usize % NAT_ENTRY_PER_BLK * NAT_ENTRY_SIZE + 5) as usize * B };
        let entry = |a: u32| { let r = a - sb.main_blkaddr; (sb.main_blkaddr - sb.seg_cnt_ssa * sb.blocks_per_seg + r / sb.blocks_per_seg) as usize * B + (r % sb.blocks_per_seg) as usize * SSA_ENTRY };
        let last = inode_get_blkaddr(&l[at(&l, 30)..][..B], 0);
        assert!(r32(&l, entry(last)) == r32(&ids, 30 * 4));
        let want = l[entry(last)..][..SSA_ENTRY].to_vec();
        l[entry(last)..][..SSA_ENTRY].fill(0);
        let x = at(&l, 3) + 70;
        l[x] ^= 1; // (i_generation)
        let (r, got) = walk(&l, "ssafix", none);
        assert_eq!(r, said(1, 1, 0));
        assert!(got[entry(last)..][..SSA_ENTRY] == want[..], "nothing behind the bad inode was put right");
    }

    // A volume that is right is walked without a block more in the cache.
    assert_eq!(in_child(|| {
        let (_, _, port) = mount_opts(img.clone(), "ssafix");
        let cached = || lock_vol(port).unwrap().cache.meta.iter().filter(|m| m.blk_no != NULL_BLK).count();
        lock_vol(port).unwrap().cache.drop_clean();
        let before = cached();
        assert_eq!(ssafix::run(port), Some(ssafix::Report::default()));
        assert_eq!(cached(), before);
        0
    }), 0);

    // The walk begins with a mount that may write, or when a read-only one gets to; not without the option, nor for a volume with the mark.
    let begun = |img: &[u8], ro: bool, opts: &str| in_child(|| {
        let before = ssafix::STARTS.load(Relaxed);
        let n = || (ssafix::STARTS.load(Relaxed) - before) as i32;
        let port = crate::mount_with_opts(drivers::blkdev::register(Disk::new(img.to_vec())).unwrap(), "/m", 0, ro, opts).expect("mount");
        let first = n();
        assert!(!ro || ssafix::run(port).is_none());
        assert_eq!(remount_by_port(port, false, None), 0);
        10 * first + n()
    });
    assert_eq!([(&bad, false), (&bad, true), (&good, false), (&good, true)].map(|(i, ro)| begun(i, ro, "ssafix")), [11, 1, 0, 0]);
    assert_eq!([begun(&bad, false, ""), begun(&bad, true, "nossafix"), begun(&bad, false, "ssafix,nossafix")], [0, 0, 0]);

    // The same with checkpoints in Linux's form: their mark says it, too, before the walk and after it, to every kind of mount.
    for walk in [false, true] {
        assert_eq!(in_child(|| {
            let (disk, f, port) = mount_opts(bad.clone(), "lxcp,ssafix");
            assert!(lock_vol(port).unwrap().dur.lx.is_some());
            mk(&f, f.root(), "new", false);
            f.sync_fs(true).unwrap();
            if walk { assert!(ssafix::run(port).is_some_and(|r| r.fixed > 1000 && r.unread + r.left == 0)); }
            mk(&f, f.root(), "newer", false);
            f.sync_fs(true).unwrap();
            std::fs::write(&out, disk.image()).unwrap();
            0
        }), 0);
        let img = std::fs::read(&out).unwrap();
        for (opts, know) in [("lxcp,ssafix", walk), ("nolxcp,ssafix", walk), ("lxcp", false)] {
            assert_eq!(in_child(|| {
                let (_, _, port) = mount_opts(img.clone(), opts);
                assert_eq!(lock_vol(port).unwrap().ssa_ok, know, "{opts}");
                lock_vol(port).unwrap().ssa_ok = false;
                let r = ssafix::run(port);
                assert!(if opts == "lxcp" { r.is_none() } else { (r.unwrap().fixed == 0) == walk }, "{opts}: {r:?}");
                0
            }), 0);
        }
    }

    // Every file's inode moves just after the walk has read the file table, and its old block gets other contents: the entries of its
    // blocks are looked at all the same.
    assert_eq!(in_child(|| {
        let (disk, f, port) = mount_opts(bad.clone(), "lxcp,ssafix");
        mk(&f, f.root(), "new", false);
        f.sync_fs(true).unwrap();
        lock_vol(port).unwrap().cache.drop_clean();
        let ids: Vec<Ino> = files.iter().map(|(n, _)| lk(&f, f.root(), n).unwrap()).collect();
        let places = move || { let mut g = lock_vol(port).unwrap(); ids.iter().map(|&i| nat_lookup(&mut g, i.0 as u32)).collect::<Vec<u32>>() };
        let first = places();
        lock_vol(port).unwrap().cache.drop_clean();
        let mut reads = 0;
        let (old, p2) = (first.clone(), places.clone());
        *IN_READ.lock().unwrap() = Some(Box::new(move || {
            reads += 1;
            if reads != 2 { return; }
            for (n, _) in (0..41).map(|k| (if k == 0 { format!("big") } else { format!("s{}", k - 1) }, 0)) {
                let i = lk(&f, f.root(), &n).unwrap();
                f.setattr(i, &SetAttr { mask: sa::MODE, mode: 0o600, ..SetAttr::default() }, &cx()).unwrap();
            }
            f.sync_fs(true).unwrap();
            let new = p2();
            assert!(old.iter().zip(&new).all(|(o, n)| o != n), "the inodes did not move");
            let mut d = disk.data.lock().unwrap();
            for &a in &old { d[a as usize * B..][..B].fill(0xA5); }
        }));
        let r = ssafix::run(port);
        *IN_READ.lock().unwrap() = None;
        assert!(places() != first, "nothing moved");
        assert!(r.is_some_and(|r| r.unread + r.left == 0) && lock_vol(port).unwrap().ssa_ok, "{r:?}");
        lock_vol(port).unwrap().ssa_ok = false;
        assert_eq!(ssafix::run(port), Some(ssafix::Report::default()), "the first walk said {r:?} and passed something over");
        0
    }), 0);

    // Every entry of a block in use emptied: how many.
    let clear = |img: &mut [u8]| {
        let mut n = 0;
        for a in sb.main_blkaddr..sb.main_blkaddr + sb.seg_cnt_main * sb.blocks_per_seg {
            let (s, k) = ((a - sb.main_blkaddr) / sb.blocks_per_seg, ((a - sb.main_blkaddr) % sb.blocks_per_seg) as usize);
            let sit = sb.sit_addr(s / SIT_PER_BLK as u32) as usize * B + s as usize % SIT_PER_BLK * SIT_ENTRY_SIZE + SIT_VMAP_OFF;
            if img[sit + k / 8] & sit_vbit(k) != 0 { img[entry(a)..][..SSA_ENTRY].fill(0); n += 1; }
        }
        n
    };

    // A walk that is cut goes on where it was, after an unmount and after a crash: files in four blocks of the file table.
    assert_eq!(in_child(|| {
        let (disk, f, port) = mount_image(tmp.mkfs());
        fill(&f, &(0..1600).map(|k| (format!("m{k}"), if k % 8 == 0 { 5000 } else { 0 })).collect::<Vec<_>>(), &data);
        f.sync_fs(true).unwrap();
        assert!(crate::unmount("/m", port));
        std::fs::write(&out, disk.image()).unwrap();
        0
    }), 0);
    let mut many = std::fs::read(&out).unwrap();
    let all = clear(&mut many);
    assert!(all > 2000);
    const PER: u32 = NAT_ENTRY_PER_BLK as u32;
    let place = |img: &[u8]| ssafix::place_in(&block(img, newest(img).0 as u32), false, false);
    // Nodes `from..to` whose own entry is right, and all of them. (Only of an unmounted volume, which has no journal.)
    let nodes = |img: &[u8], from: u32, to: u32| {
        let used: Vec<u32> = (from.max(3)..to).filter(|&n| !matches!(node(img, n), 0 | NEW_ADDR)).collect();
        (used.iter().filter(|&&n| r32(img, entry(node(img, n))) == n).count(), used.len())
    };
    // A mount of `img` that does `act` (told the port) and is unmounted: the volume afterwards.
    let then = |img: &[u8], opts: &str, act: &(dyn Fn(u32) + std::panic::RefUnwindSafe)| {
        assert_eq!(in_child(|| {
            let (disk, _, port) = mount_opts(img.to_vec(), opts);
            act(port);
            assert!(crate::unmount("/m", port));
            std::fs::write(&out, disk.image()).unwrap();
            0
        }), 0);
        std::fs::read(&out).unwrap()
    };
    for opts in ["ssafix", "lxcp,ssafix"] {
        for crash in [false, true] {
            // Cut in the third block, by the unmount itself or by a crash after a sync.
            assert_eq!(in_child(|| {
                let (disk, f, port) = mount_opts(many.clone(), opts);
                lock_vol(port).unwrap().cache.drop_clean();
                let (o, mut cut) = (out.clone(), false);
                *IN_READ.lock().unwrap() = Some(Box::new(move || {
                    if cut || lock_vol(port).is_none_or(|g| g.ssa_at < 2) { return; }
                    cut = true;
                    if crash { f.sync_fs(true).unwrap(); } else { assert!(crate::unmount("/m", port)); }
                    std::fs::write(&o, disk.image()).unwrap();
                }));
                std::fs::write(&out, b"").unwrap();
                assert_eq!(ssafix::run(port).is_none(), !crash);
                0
            }), 0);
            let part = std::fs::read(&out).unwrap();
            assert_eq!((place(&part), marked(&part)), (2, [false, false]), "{opts} {crash}");
            // What it has behind it is right on the disk, too; what is in front of it is not.
            let same = then(&part, opts, &|port| assert_eq!(lock_vol(port).unwrap().ssa_at, 2));
            assert_eq!(place(&same), 2, "{opts} {crash}: a mount without a walk lost the place");
            let (ok, used) = nodes(&same, 0, 2 * PER);
            assert!(ok == used && used > 800, "{opts} {crash}: {ok} of {used}");
            let (ok, used) = nodes(&same, 2 * PER, 4 * PER);
            assert!(ok < used / 2 && used > 600, "{opts} {crash}: {ok} of {used} in front of it");
            let done = then(&same, opts, &|port| {
                let r = ssafix::run(port).unwrap();
                assert!(r.unread + r.left == 0 && r.fixed > 600 && (r.fixed as usize) < all - 800, "{opts} {crash}: {r:?} of {all}");
                let mut g = lock_vol(port).unwrap();
                assert!(g.ssa_ok && g.ssa_at == 0);
                g.ssa_ok = false;
                drop(g);
                assert_eq!(ssafix::run(port), Some(ssafix::Report::default()), "{opts} {crash}: the two parts passed something over");
            });
            assert_eq!(place(&done), 0);
            tmp.fsck(&done, "after a repair in two parts");
            if crash { continue; }
            // A mount without the option drops the place; Linux carries it on, but not that of a checkpoint in its own form.
            assert_eq!(place(&then(&same, "", &|_| ())), 0);
            let after = |f: &dyn Fn(&mut [u8; B])| {
                let mut img = same.clone();
                let new = newest(&img).0;
                let mut c = block(&img, new as u32);
                f(&mut c);
                durable::cp_seal(&mut c);
                for b in [new, new + r32(&c, CP_PACK_TOTAL) as usize - 1] { img[b * B..][..B].copy_from_slice(&c); }
                in_child(|| lock_vol(mount_opts(img.clone(), opts).2).unwrap().ssa_at as i32)
            };
            let next = |c: &mut [u8; B]| { let v = r64(c, CP_VER); w64(c, CP_VER, v + 1); };
            assert_eq!(after(&next), if opts == "ssafix" { 2 } else { 0 }, "{opts}: after Linux");
            assert_eq!(after(&|c| { next(c); c[2048..3072].fill(0); }), 0, "{opts}: after resize.f2fs");
            if opts != "ssafix" { continue; }
            assert_eq!(after(&|_| ()), 2);
            assert_eq!(after(&|c| c[ssafix::CP_SSA_AT] += 1), 0, "another place");
            let c = block(&same, newest(&same).0 as u32);
            assert_eq!((ssafix::place_in(&c, true, false), ssafix::place_in(&c, true, true)), (2, 0), "version bitmaps in its place");
        }
    }
    // A node that cannot be read holds the place back; when it can be read again, the walk begins there. A place behind the end is none.
    let lost = node(&many, PER + 9) as usize;
    let (r, held) = walk(&many, "ssafix", lost);
    assert!(r.contains("unread: 1, left: 0") && place(&held) == 1 && marked(&held) == [false, false], "{r}, place {}", place(&held));
    let (r, got) = walk(&held, "ssafix", none);
    assert!(r.contains("unread: 0, left: 0") && marked(&got)[(newest(&got).0 != p0) as usize] && place(&got) == 0, "{r}");
    tmp.fsck(&got, "after a block that could not be read for a while");
    then(&many, "ssafix", &|port| {
        lock_vol(port).unwrap().ssa_at = u32::MAX;
        assert_eq!(ssafix::run(port).unwrap().fixed as usize, all);
    });

    // A volume in pieces, with hardly any memory for the cache: files of single blocks of which every other one is gone again.
    for opts in ["ssafix", "lxcp,ssafix"] {
        assert_eq!(in_child(|| {
            let (disk, f, port) = mount_image(tmp.mkfs());
            let ids: Vec<(Ino, _)> = (0..12).map(|k| { let i = mk(&f, f.root(), &format!("p{k}"), false); (i, f.open(i, 2, &cx()).unwrap().0) }).collect();
            for b in 0..400u64 {
                for &(i, h) in &ids { assert_eq!(f.write_file(i, h, b * 4096, data.as_ptr(), 4096, &cx()).unwrap(), 4096); }
                if b % 20 == 0 { f.sync_fs(true).unwrap(); }
            }
            for &(i, h) in &ids { f.release(i, h); }
            f.sync_fs(true).unwrap();
            for k in (0..12).step_by(2) { f.unlink(f.root(), format!("p{k}").as_bytes(), false, &cx()).unwrap(); }
            f.sync_fs(true).unwrap();
            assert!(crate::unmount("/m", port));
            std::fs::write(&out, disk.image()).unwrap();
            0
        }), 0);
        let mut img = std::fs::read(&out).unwrap();
        let n = clear(&mut img);
        assert!(n > 2400);
        assert_eq!(in_child(|| {
            let (disk, f, port) = mount_opts(img.clone(), opts);
            let slots = { let mut g = lock_vol(port).unwrap(); g.cache.drop_clean(); g.cache.growfail = true; g.cache.cap = 0; g.cache.meta.len() };
            let r = ssafix::run(port).unwrap();
            assert!(r.unread + r.left == 0 && r.fixed as usize >= n - 100, "{opts}: {r:?} of {n}");
            assert_eq!(lock_vol(port).unwrap().cache.meta.len(), slots, "the cache grew");
            lock_vol(port).unwrap().ssa_ok = false;
            assert_eq!(ssafix::run(port), Some(ssafix::Report::default()), "{opts}");
            for k in (1..12).step_by(2) {
                let v = read_all(&f, lk(&f, f.root(), &format!("p{k}")).unwrap());
                assert!(v.len() == 400 * 4096 && v.chunks(4096).all(|c| *c == data[..4096]), "{opts}");
            }
            assert!(crate::unmount("/m", port));
            std::fs::write(&out, disk.image()).unwrap();
            0
        }), 0);
        tmp.fsck(&std::fs::read(&out).unwrap(), opts);
    }

    // A volume with such entries that a real Linux and an older kernel left.
    let Ok(p) = std::env::var("F2FS_WRONG_OWNERS") else { return };
    let img = std::fs::read(&p).unwrap();
    assert_eq!(in_child(|| {
        let (disk, _, port) = mount_opts(img.clone(), "ssafix");
        println!("{p}: {:?}", ssafix::run(port));
        assert!(crate::unmount("/m", port));
        std::fs::write(format!("{p}.out"), disk.image()).unwrap();
        0
    }), 0);
}

/// Work on one volume goes on while another one's lock is held (this process cannot sleep: waiting for it would hang here).
fn volumes_do_not_wait() {
    let tmp = Tmp::new();
    let ((_, a, pa), (disk, b, pb)) = (mount_image(tmp.mkfs()), mount_image(tmp.mkfs()));
    {
        let held = lock_vol(pa).unwrap();
        mk(&b, b.root(), "other", false);
        b.sync_fs(true).unwrap();
        // A third one is mounted meanwhile, and closes for the held one wait in a queue of its own.
        let (_, c, pc) = mount_image(disk.image());
        assert!(lk(&c, c.root(), "other").is_some() && pc != pb);
        assert!(vol::try_lock_vol(pa).is_err() && vol::try_lock_vol(pb).is_ok_and(|g| g.is_some()));
        assert_eq!(held.port, pa);
    }
    mk(&a, a.root(), "own", false);
    assert!(lk(&b, b.root(), "own").is_none());
    assert!(lock_vol(u32::MAX).is_none() && lock_dev(usize::MAX - 1).is_none());
}

/// Every byte that is read is the one of its place, whatever the size of the reads, the readahead, pages dropped before, during
/// and after a fill, and a second reader; for a file in one piece and for one in many. Every eight bytes hold their own position
/// (plus one), so data from another place shows. A command that the device answers with data 2048 bytes off, on the other hand,
/// goes through to every reader until the pages are dropped: nothing above the driver can tell.
fn reads_keep_their_place() {
    use fscore::{filemap::{self, PageStore}, memstore::MemStore};
    use std::sync::{atomic::{AtomicU64, Ordering::Relaxed}, Arc};
    const SIZE: usize = 1239160;
    let tmp = Tmp::new();
    let stamped = |file: u64| -> Vec<u8> { (0..SIZE as u64 / 8).flat_map(|i| (file << 32 | (i * 8 + 1)).to_le_bytes()).collect() };
    let want = [stamped(0), stamped(1), stamped(2)];
    let img = {
        let (disk, f, _) = mount_image(tmp.mkfs());
        let write = |i: Ino, d: &[u8], at: usize, n: usize| {
            let end = (at + n).min(SIZE);
            assert_eq!(f.write_through(i, at as u64, &d[at..end]), Ok(end - at));
        };
        let i = mk(&f, f.root(), "whole", false);
        for at in (0..SIZE).step_by(1 << 16) { write(i, &want[0], at, 1 << 16); }
        // Block by block in turn: runs of one block, and some of three.
        let (a, b) = (mk(&f, f.root(), "one", false), mk(&f, f.root(), "two", false));
        for at in (0..SIZE).step_by(4 * 4096) {
            write(a, &want[1], at, 4096);
            write(b, &want[2], at, 4 * 4096);
            if at + 4096 < SIZE { write(a, &want[1], at + 4096, 3 * 4096); }
        }
        f.sync_fs(true).unwrap();
        disk.image()
    };
    let (_, f, _) = mount_image(img);
    let st = Arc::new(MemStore::new(2048));
    let maps = filemap::Mappings::new();
    let fm = filemap::Fm { store: &*st, aops: &f, maps: &maps, sb: SbId(3), policy: WritePolicy::Through };
    // A whole file in reads of `n` bytes.
    let whole = |i: Ino, n: usize| -> Vec<u8> {
        let mut v = vec![0xEEu8; SIZE];
        let mut at = 0;
        while at < SIZE {
            let r = filemap::read(&fm, i, SIZE as u64, at as u64, v[at..].as_mut_ptr(), n.min(SIZE - at));
            assert!(r > 0, "read at {at}: {r}");
            at += r as usize;
        }
        v
    };
    let differ = |a: &[u8], b: &[u8]| -> Vec<usize> { (0..SIZE).step_by(8).filter(|&i| a[i..i + 8] != b[i..i + 8]).collect() };
    let calls = Arc::new(AtomicU64::new(0));
    for (k, name) in ["whole", "one", "two"].into_iter().enumerate() {
        let i = lk(&f, f.root(), name).unwrap();
        let key = fm.key(i).unwrap();
        for hook in [false, true] {
            if hook {
                calls.store(0, Relaxed);
                // drop_caches in the middle of a fill, of all pages and of some. (Not in every fill: a reader would never get on.)
                let (st, calls) = (st.clone(), calls.clone());
                *IN_READ.lock().unwrap() = Some(Box::new(move || {
                    let n = calls.fetch_add(1, Relaxed);
                    if n % 211 == 0 { st.invalidate_clean_range(key, n * 7 % 200, if n % 422 == 0 { u64::MAX } else { n * 7 % 200 + 9 }); }
                }));
            }
            for n in [512, 2048, 4096, 6000, 10240, 32768, 65536, 100_001, 131072, SIZE] {
                st.invalidate_clean_range(key, 0, u64::MAX);
                for pass in 0..2 { assert_eq!(differ(&whole(i, n), &want[k]), Vec::<usize>::new(), "{name}: reads of {n}, pass {pass}, dropped meanwhile: {hook}"); }
            }
            *IN_READ.lock().unwrap() = None;
        }
        // Any place and length, with pages dropped between the reads.
        let mut x = 88172645463325252u64;
        let mut rnd = |n: usize| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; (x % n as u64) as usize };
        for _ in 0..3000 {
            let (at, n) = (rnd(SIZE), 1 + rnd(150_000));
            if rnd(4) == 0 { let p = rnd(303) as u64; st.invalidate_clean_range(key, p, p + rnd(80) as u64); }
            let mut v = vec![0xEEu8; n + 8];
            let r = filemap::read(&fm, i, SIZE as u64, at as u64, v.as_mut_ptr(), n) as usize;
            assert_eq!(r, n.min(SIZE - at));
            assert!(v[..r] == want[k][at..at + r] && v[r..].iter().all(|&b| b == 0xEE), "{name}: {n} bytes at {at}");
        }
    }
    assert!(calls.load(Relaxed) > 422);

    // The device's fault, in a command that starts at 0xE0000 (as the kernel's readahead makes one for reads of 32 KiB).
    let i = lk(&f, f.root(), "whole").unwrap();
    let key = fm.key(i).unwrap();
    assert!(whole(i, 32768) == want[0]);
    st.invalidate_clean_range(key, 0xE0, u64::MAX);
    SHIFTED.store(0xE0000 + 1, Relaxed);
    let bad = whole(i, 32768);
    assert_eq!(SHIFTED.load(Relaxed), 0, "a command starts there");
    assert_eq!(differ(&bad, &want[0]), (0xE0800..0xE1800).step_by(8).collect::<Vec<_>>());
    assert_eq!(bad[0xE0800..0xE1800], want[0][0xE1000..0xE2000]);
    assert!(whole(i, 4096) == bad, "a second reader gets the same");
    st.invalidate_clean_range(key, 0, u64::MAX);
    assert!(whole(i, 32768) == want[0], "right again after a drop");
}

fn rename_exchange() {
    let tmp = Tmp::new();
    let (disk, f, port) = mount_image(tmp.mkfs());
    let f = &f;
    let r = f.root();
    let (p, q) = (mk(f, r, "p", true), mk(f, r, "q", true));
    let pd = mk(f, p, "d", true);
    let k = mk(f, pd, "k", true);
    let qf = mk(f, q, "f", false);
    assert_eq!((links(f, p), links(f, q), links(f, pd)), (3, 2, 3));

    // A directory for a file in another directory: `..` and the link counts follow. And back.
    xchg(f, p, "d", q, "f").unwrap();
    assert_eq!((lk(f, p, "d"), lk(f, q, "f"), lk(f, pd, "..")), (Some(qf), Some(pd), Some(q)));
    assert_eq!((links(f, p), links(f, q), links(f, pd)), (2, 3, 3));
    f.sync_fs(true).unwrap();
    tmp.fsck(&disk.image(), "directory for file");
    xchg(f, p, "d", q, "f").unwrap();
    assert_eq!((links(f, p), links(f, q), lk(f, pd, "..")), (3, 2, Some(p)));
    // In one directory.
    let pf = mk(f, p, "g", false);
    xchg(f, p, "g", p, "d").unwrap();
    assert_eq!((lk(f, p, "g"), lk(f, p, "d"), links(f, p)), (Some(pd), Some(pf), 3));
    // Two directories with different parents.
    let qd = mk(f, q, "e", true);
    xchg(f, p, "g", q, "e").unwrap();
    assert_eq!((lk(f, qd, ".."), lk(f, pd, ".."), links(f, p), links(f, q)), (Some(p), Some(q), 3, 3));

    // Refused: a missing name, a directory into itself from either side, other flags. Two names of one file: nothing to do.
    assert_eq!((xchg(f, p, "no", q, "e"), xchg(f, q, "e", p, "no")), (Err(ENOENT), Err(ENOENT)));
    assert_eq!((xchg(f, r, "q", pd, "k"), xchg(f, pd, "k", r, "q")), (Err(EINVAL), Err(EINVAL)));
    for fl in [RenameFlags::WHITEOUT, RenameFlags::EXCHANGE | RenameFlags::NOREPLACE, 8] {
        assert_eq!(f.rename(p, b"g", q, b"e", RenameFlags(fl), &cx()), Err(EINVAL));
    }
    f.link(qf, p, b"hl", &cx()).unwrap();
    xchg(f, p, "hl", q, "f").unwrap();
    assert_eq!((lk(f, p, "hl"), lk(f, q, "f"), links(f, qf)), (Some(qf), Some(qf), 2));

    // Entries on every level of a large directory.
    let big = mk(f, r, "big", true);
    let name = |i: usize| format!("name-{i:05}");
    let inos: Vec<Ino> = (0..900).map(|i| mk(f, big, &name(i), false)).collect();
    for i in 0..450 { xchg(f, big, &name(i), big, &name(899 - i)).unwrap(); }
    for i in 0..900 { assert_eq!(lk(f, big, &name(i)), Some(inos[899 - i])); }
    f.sync_fs(true).unwrap();
    tmp.fsck(&disk.image(), "large directory");

    // Power cut after every block of the checkpoint that commits one exchange (directory `k` and file `pf`, different parents):
    // the names are as before up to some block and changed from there on, and the volume is sound each time.
    let mut img = disk.image();
    *disk.log.lock().unwrap() = Some(Vec::new());
    xchg(f, pd, "k", p, "d").unwrap();
    f.sync_fs(true).unwrap();
    let log = disk.log.lock().unwrap().take().unwrap();
    let state = |g: &F2fsFs| match (lk(g, pd, "k"), lk(g, p, "d"), lk(g, k, ".."), links(g, pd), links(g, p)) {
        s if s == (Some(k), Some(pf), Some(pd), 3, 3) => 0,
        s if s == (Some(pf), Some(k), Some(p), 2, 4) => 1,
        _ => 2,
    };
    let mut seen = vec![after_crash(&img, state)];
    for (o, b) in &log {
        img[*o..*o + b.len()].copy_from_slice(b);
        seen.push(after_crash(&img, state));
        tmp.fsck(&img, "cut");
    }
    let first = seen.iter().position(|s| *s == 1).expect("never committed");
    assert!(first > 0 && seen[..first].iter().all(|s| *s == 0) && seen[first..].iter().all(|s| *s == 1), "{seen:?}");

    // fsync of a file that was exchanged makes the exchange durable.
    let (fh, _) = f.open(pf, 2, &cx()).unwrap();
    xchg(f, pd, "k", p, "d").unwrap();
    f.fsync(pf, fh, false).unwrap();
    assert_eq!(after_crash(&disk.image(), state), 0);

    // It takes no block: a full volume can do it.
    let mut n = 0;
    while f.create(r, format!("fill{n}").as_bytes(), NewNode::Reg, 0o644, &cx()).is_ok() {
        n += 1;
        if n % 500 == 0 { f.sync_fs(true).unwrap(); }
    }
    xchg(f, pd, "k", p, "d").unwrap();
    f.sync_fs(true).unwrap();
    assert_eq!(state(f), 1);
    tmp.fsck(&disk.image(), "full volume");

    // A directory whose entries are in its inode, as Linux makes them: they stay there. (Built by hand, so the last thing done.)
    with_mount(port, |ms| {
        let a = nat_lookup(ms, qd.0 as u32);
        let b = ms.cache.get_mut(ms.dev, a as u64);
        b[INO_INLINE] |= F2FS_INLINE_DENTRY;
        let (st, en) = inline_dir_area(false, b);
        let (_, _, eo, no) = inline_dentry_layout(en - st);
        b[st..en].fill(0);
        for (slot, (n, i, ft)) in [(&b"."[..], qd, 2u8), (b"..", p, 2), (b"x", qf, 1)].into_iter().enumerate() {
            b[st] |= 1 << slot;
            let e = st + eo + slot * 11;
            w32(b, e + 4, i.0 as u32);
            w16(b, e + 8, n.len() as u16);
            b[e + 10] = ft;
            b[st + no + slot * 8..][..n.len()].copy_from_slice(n);
        }
    }).unwrap();
    xchg(f, qd, "x", pd, "k").unwrap();
    assert_eq!((lk(f, qd, "x"), lk(f, pd, "k"), lk(f, qd, ".")), (Some(pf), Some(qf), Some(qd)));
    xchg(f, p, "g", r, "q").map(|_| ()).unwrap(); // `qd` moves up to the root, `q` below `p`
    assert_eq!((lk(f, qd, ".."), lk(f, q, "..")), (Some(r), Some(p)));
    assert!(with_mount(port, |ms| { let a = nat_lookup(ms, qd.0 as u32); lx_inline_dir(ms.cache.read(ms.dev, a as u64)) }).unwrap());
}

/// The platform's functions the server's crates call: one CPU, a clock that ticks when it is read, no console.
mod stubs {
    #[unsafe(no_mangle)] extern "C" fn arch_active_cpu_count() -> u64 { 1 }
    #[unsafe(no_mangle)] extern "C" fn arch_core_of() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_cpu_id() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_cpuidle_kick() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_free_user_page_tables() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_get_current_root() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_get_kernel_root() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_interrupt_restore() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_interrupt_save() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_irqs_enabled() -> u64 { 1 }
    #[unsafe(no_mangle)] extern "C" fn arch_map_block() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_map_page() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_map_run() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_monotonic_ns() -> u64 { use core::sync::atomic::*; static N: AtomicU64 = AtomicU64::new(1_000_000_000); N.fetch_add(1000, Ordering::Relaxed) }
    #[unsafe(no_mangle)] extern "C" fn arch_send_resched_ipi() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_serial_putc() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_serial_write() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_steal_ns() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_timer_arm_deadline() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_timer_check_alive() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_tlb_flush_local_page() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_tlb_flush_poll() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_tlb_flush_range() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_tlb_flush_range_start() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_tlb_flush_wait() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_tlb_service_pending() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_tlb_shootdown_kernel_start() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_unmap_page() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_unmap_range() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_count_user_tables() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_leaf_pte() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn arch_wedge_putc() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn iretq_to_user() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn restore_user_gs() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn serial_print() -> u64 { 0 }
    #[unsafe(no_mangle)] extern "C" fn serial_write_byte_direct() -> u64 { 0 }
}
