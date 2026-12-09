//! Read-only XFS filesystem server (lane xfsrosrv, design: orch/designs/xfs.md lane 4).
//!
//! One IPC port per mounted volume, like the f2fs and FUSE servers: the VFS sends path requests
//! (`VFS_OPEN`, `VFS_STAT`, `VFS_READ`, ...) to the port's kernel handler. The on-disk parsing is
//! `xfs-core` (read-only `Fs<D: BlockDev>`); this crate adds the VFS protocol, a block cache for
//! metadata, the kernel page cache for file data and the mount table.
//!
//! WRITE FENCE. The server cannot write the device:
//!   * `xfs-core`'s `BlockDev` trait has a `read` and nothing else, and [`RoBlk`] (the only
//!     implementation here) calls `drivers::blkdev::raw_read` and no other block function; no
//!     write, flush or discard symbol of the block layer is named anywhere in this crate
//!     (`tests/xfs/fence-test.sh` greps for them);
//!   * every mutating VFS request answers EROFS before it is looked at;
//!   * while the volume is mounted the block layer itself refuses all writes to the device and to
//!     the bytes of its partition (`drivers::blkdev::fence_ro`): f2fs, klog and raw `/dev/vdX`
//!     writes included (EBUSY through the node, a failed write below it).
#![no_std]

extern crate alloc;
extern crate mm;

mod fsimpl;

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use drivers::blkdev;
use ipc::{port, Message};
use spin::Mutex;
use vfs_server::*;
use xfs_core::attr::{ATTR_INCOMPLETE, ATTR_PARENT, ATTR_ROOT, ATTR_SECURE};
use xfs_core::read::{BlockDev, Fs, Inode};
use xfs_core::{Error, Result};

const MAX_MOUNTS: usize = 8;
const BLOCK: usize = 4096;
const PAGE: u64 = 4096;

const ENOENT: i32 = -2;
const EIO: i32 = -5;
const ENXIO: i32 = -6;
const EBADF: i32 = -9;
const ENOMEM: i32 = -12;
const EACCES: i32 = -13;
const EFAULT: i32 = -14;
const EBUSY: i32 = -16;
const ENOTDIR: i32 = -20;
const EISDIR: i32 = -21;
const EINVAL: i32 = -22;
const EMFILE: i32 = -24;
const ENAMETOOLONG: i32 = -36;
const ELOOP: i32 = -40;
const EROFS: i32 = -30;
const ERANGE: i32 = -34;
const ENODATA: i32 = -61;
const EUCLEAN: i32 = -117;

const O_ACCMODE: u64 = 3;
const O_CREAT: u64 = 0o100;
const O_TRUNC: u64 = 0o1000;
const O_NOFOLLOW: u64 = 0o400000;
const O_DIRECTORY: u64 = 0o200000;
const XFS_SUPER_MAGIC: u64 = 0x5846_5342;

const S_IFMT: u16 = 0o170000;
const S_IFDIR: u16 = 0o040000;
const S_IFREG: u16 = 0o100000;
const S_IFLNK: u16 = 0o120000;

// ── Knobs (kernel command line, parsed by the kernel and passed to `mount_with`) ──────────────

/// Mount knobs. `xfs.mountro=1`: a mount without `-o ro` is downgraded to read-only instead of
/// refused with EROFS. `xfs.dirty=recover|refuse|norecovery`: a volume whose log is not clean is
/// recovered into an in-memory overlay (default `recover`: pre-scan, pass 1 and pass 2 of the log
/// replay; the device is never written), refused (`refuse`), or read as it lies on disk, stale and
/// possibly inconsistent (`norecovery`, also the mount option of that name). `xfs.cache_mb=N`: size of the
/// metadata block cache (default 8, 1..=256).
#[derive(Clone, Copy, Debug)]
pub struct Knobs {
    pub mountro: bool,
    pub norecovery: bool,
    pub refuse_dirty: bool,
    pub cache_mb: u32,
    /// `fscore.fs=` lists xfs (or is absent): requests go through `fscore::serve`.
    pub fscore: bool,
}

impl Knobs {
    pub const DEFAULT: Knobs = Knobs { mountro: false, norecovery: false, refuse_dirty: false, cache_mb: 8, fscore: true };

    /// Parse the `xfs.*` tokens of a kernel command line.
    pub fn from_cmdline(cmdline: &str) -> Knobs {
        let mut k = Knobs::DEFAULT;
        for t in cmdline.split_ascii_whitespace() {
            if let Some(v) = t.strip_prefix("xfs.mountro=") { k.mountro = v != "0"; }
            else if let Some(v) = t.strip_prefix("xfs.dirty=") { k.norecovery = v == "norecovery"; k.refuse_dirty = v == "refuse"; }
            else if let Some(v) = t.strip_prefix("fscore.fs=") { k.fscore = v.split(',').any(|x| x == "xfs" || x == "all"); }
            else if let Some(v) = t.strip_prefix("xfs.cache_mb=") {
                if let Ok(n) = v.parse::<u32>() { k.cache_mb = n.clamp(1, 256); }
            }
        }
        k
    }

    /// Fold in the mount(2) data string (`norecovery`).
    pub fn with_options(mut self, data: &str) -> Knobs {
        for o in data.split(',') {
            if o == "norecovery" { self.norecovery = true; }
            else if o == "fscore=0" { self.fscore = false; }
            else if o == "fscore=1" { self.fscore = true; }
        }
        self
    }
}

// ── Block device: reads only, through a metadata cache ──────────────────────────────────────

struct BlockCache {
    tags: Vec<u64>,
    data: Vec<u8>,
}

/// The only block device handle of the server. `BlockDev` has no write method, and this type calls
/// `blkdev::raw_read` only.
pub struct RoBlk {
    dev: usize,
    cache: Mutex<BlockCache>,
    /// Sectors changed by the in-memory log replay (empty on a clean volume). Read-only after
    /// construction; never flushed anywhere.
    overlay: BTreeMap<u64, Box<[u8; 512]>>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl RoBlk {
    fn new(dev: usize, cache_mb: u32, overlay: BTreeMap<u64, Box<[u8; 512]>>) -> RoBlk {
        let slots = (cache_mb as usize * (1 << 20) / BLOCK).max(16);
        RoBlk {
            dev,
            overlay,
            cache: Mutex::new(BlockCache { tags: alloc::vec![u64::MAX; slots], data: alloc::vec![0u8; slots * BLOCK] }),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    fn raw(&self, byte: u64, buf: &mut [u8]) -> Result<()> {
        if blkdev::raw_read(self.dev, byte, buf) { Ok(()) } else { Err(Error::Io) }
    }

    /// `raw` with the replayed sectors laid over the device bytes.
    fn raw_ov(&self, byte: u64, buf: &mut [u8]) -> Result<()> {
        self.raw(byte, buf)?;
        if !self.overlay.is_empty() {
            let first = byte / 512;
            for (i, c) in buf.chunks_mut(512).enumerate() {
                if let Some(s) = self.overlay.get(&(first + i as u64)) { c.copy_from_slice(&s[..c.len()]); }
            }
        }
        Ok(())
    }

    /// One 4 KiB block through the cache, copied to `out`.
    fn block(&self, blk: u64, in_off: usize, out: &mut [u8]) -> Result<()> {
        {
            let c = self.cache.lock();
            let slot = (blk.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 20) as usize % c.tags.len();
            if c.tags[slot] == blk {
                out.copy_from_slice(&c.data[slot * BLOCK + in_off..slot * BLOCK + in_off + out.len()]);
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
        }
        let mut tmp = alloc::vec![0u8; BLOCK];
        self.raw_ov(blk * BLOCK as u64, &mut tmp)?;
        self.misses.fetch_add(1, Ordering::Relaxed);
        out.copy_from_slice(&tmp[in_off..in_off + out.len()]);
        let mut c = self.cache.lock();
        let slot = (blk.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 20) as usize % c.tags.len();
        c.data[slot * BLOCK..(slot + 1) * BLOCK].copy_from_slice(&tmp);
        c.tags[slot] = blk;
        Ok(())
    }
}

impl BlockDev for RoBlk {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        let byte = daddr * 512;
        let in_off = (byte % BLOCK as u64) as usize;
        if buf.len() <= BLOCK && in_off + buf.len() <= BLOCK {
            return self.block(byte / BLOCK as u64, in_off, buf);
        }
        // Larger or block-crossing reads (file data, big dir blocks) go straight to the device.
        self.raw_ov(byte, buf)
    }
}

/// The log reader's own (equally read-only) device trait.
impl xfs_log::BlockDev for RoBlk {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> xfs_log::Result<()> {
        // Log records are read in 512-byte multiples straight from the device (no metadata cache).
        let byte = daddr.checked_mul(512).ok_or(xfs_log::LogError::Io)?;
        self.raw(byte, buf).map_err(|_| xfs_log::LogError::Io)
    }
}

// ── Mounts ────────────────────────────────────────────────────────────────────────────────────

struct OFile {
    ino: u64,
    dir: bool,
    pos: u64,
    path: Vec<u8>,
    dents: Option<Vec<xfs_core::read::DirEnt>>,
}

struct XMount {
    port: u32,
    dev: usize,
    prefix: &'static str,
    fs: Fs<RoBlk>,
    files: Mutex<Vec<Option<OFile>>>,
    keys: Mutex<BTreeSet<u64>>,
    /// `fscore::serve` handler (knob `fscore.fs=xfs`, default on); none = the legacy request path below.
    serve: spin::Once<Arc<fscore::serve::Serve>>,
}

static MOUNTS: Mutex<Vec<Arc<XMount>>> = Mutex::new(Vec::new());

fn mount_by_port(p: u32) -> Option<Arc<XMount>> {
    MOUNTS.lock().iter().find(|m| m.port == p).cloned()
}

/// True when this server owns the mount served on `port`.
pub fn owns_port(p: u32) -> bool { mount_by_port(p).is_some() }

/// True when an XFS volume is mounted on block-device entry `dev_idx`.
pub fn dev_mounted(dev_idx: usize) -> bool { MOUNTS.lock().iter().any(|m| m.dev == dev_idx) }

fn errno_of(e: Error) -> i32 {
    match e {
        Error::Io => EIO,
        Error::Short | Error::BadMagic | Error::BadCrc | Error::BadUuid | Error::BadLocation
        | Error::BadOwner | Error::BadField(_) => EUCLEAN,
        Error::UnknownIncompat(_) | Error::UnknownLogIncompat(_) | Error::Unsupported(_) => EINVAL,
    }
}

fn dbg(s: &str) { for b in s.bytes() { unsafe { arch_serial_putc(b); } } }
fn dbg_dec(mut v: u64) {
    let mut b = [0u8; 20];
    let mut i = b.len();
    if v == 0 { i -= 1; b[i] = b'0'; }
    while v > 0 { i -= 1; b[i] = b'0' + (v % 10) as u8; v /= 10; }
    for &c in &b[i..] { unsafe { arch_serial_putc(c); } }
}
extern "C" { fn arch_serial_putc(c: u8); }

/// Mount the XFS volume on block device `dev_idx` at `mount_point`, read-only. `read_only` is the
/// caller's `MS_RDONLY`: without it the mount is refused (EROFS) unless `knobs.mountro`.
/// Returns the IPC port, or a negative errno.
pub fn mount_with(dev_idx: usize, mount_point: &'static str, read_only: bool, knobs: Knobs) -> core::result::Result<u32, i32> {
    if !read_only && !knobs.mountro { return Err(EROFS); }
    let dev = blkdev::dev_path(dev_idx);
    vfs_server::pin_mounting(dev);
    let r = mount_pinned(dev_idx, mount_point, knobs);
    vfs_server::unpin_mounting(dev);
    r
}

fn mount_pinned(dev_idx: usize, mount_point: &'static str, knobs: Knobs) -> core::result::Result<u32, i32> {
    if MOUNTS.lock().iter().any(|m| m.dev == dev_idx) { return Err(EBUSY); }
    if MOUNTS.lock().len() >= MAX_MOUNTS { return Err(ENOMEM); }
    let fs = match Fs::open(RoBlk::new(dev_idx, knobs.cache_mb, BTreeMap::new())) {
        Ok(f) => f,
        Err(e) => { dbg("[XFS] mount refused: superblock/feature gate\n"); return Err(errno_of(e)); }
    };
    if fs.sb.blocksize as usize != BLOCK {
        dbg("[XFS] mount refused: block size is not 4096\n");
        return Err(EINVAL);
    }
    let dirty = match xfs_log::Log::new(fs.dev(), &fs.sb).and_then(|l| l.locate()) {
        Ok(loc) => !loc.is_clean(),
        Err(_) => { dbg("[XFS] mount refused: the log cannot be read\n"); return Err(EIO); }
    };
    let fs = if dirty && !knobs.norecovery {
        if knobs.refuse_dirty {
            dbg("[XFS] mount refused: the log is not clean (xfs.dirty=refuse)\n");
            return Err(EUCLEAN);
        }
        // Pre-scan, pass 1 and pass 2 into memory. Nothing is written: the log is read through the
        // read-only device and the result lives in the overlay of the final block device handle.
        let lim = xfs_log::Limits::for_free_memory(mm::buddy::free_pages().saturating_mul(4096));
        let rec = match xfs_log::recover_with(fs.dev(), &fs.sb, &lim) {
            Ok(r) => r,
            Err(_) => { dbg("[XFS] mount refused: the dirty log cannot be replayed (unknown item or damage)\n"); return Err(EUCLEAN); }
        };
        // Intents whose effect a tree walk would see (bmap, attr, exchange-range) are finished by
        // a writable mount only: refuse them rather than show a half-done operation.
        if rec.pending.iter().any(|p| matches!(p.ty, xfs_log::LI_BUI | xfs_log::LI_ATTRI | xfs_log::LI_XMI)) {
            dbg("[XFS] mount refused: the log holds unfinished bmap/attr/exchange intents (boot Linux to recover it)\n");
            return Err(EUCLEAN);
        }
        dbg("[XFS] dirty log replayed in memory: ");
        dbg_dec(rec.stats.transactions as u64);
        dbg(" transactions, ");
        dbg_dec(rec.sectors.len() as u64);
        dbg(" sectors in the overlay, ");
        dbg_dec(rec.pending.len() as u64);
        dbg(" metadata-only intents left, device untouched\n");
        // The superblock itself may be in the overlay: gate and read it again through it.
        match Fs::open(RoBlk::new(dev_idx, knobs.cache_mb, rec.sectors)) {
            Ok(f) => f,
            Err(e) => { dbg("[XFS] mount refused: superblock/feature gate after replay\n"); return Err(errno_of(e)); }
        }
    } else {
        if dirty { dbg("[XFS] dirty log: reading the on-disk state as it lies (norecovery)\n"); }
        fs
    };
    let p = port::create(0).ok_or(ENOMEM)?;
    let m = Arc::new(XMount {
        port: p, dev: dev_idx, prefix: mount_point, fs,
        files: Mutex::new(Vec::new()), keys: Mutex::new(BTreeSet::new()), serve: spin::Once::new(),
    });
    if knobs.fscore {
        let s = fscore::serve::Serve::new(Arc::new(fsimpl::XfsFs::new(&m)), mount_point);
        m.serve.call_once(|| s.clone());
        fscore::serve::register(p, s);
    }
    // The fence goes up before the port is reachable: from here on nobody can write the device.
    blkdev::fence_ro(dev_idx);
    MOUNTS.lock().push(m.clone());
    port::register_kernel_handler(p, xfs_dispatch);
    let device_str = blkdev::dev_path(dev_idx);
    vfs_server::register_mount(mount_point, p, device_str, "xfs");
    vfs_server::set_mount_rdonly_by_port(p, true);
    if let Some(sb) = vfs_server::mount_sb_by_port(p) { fscore::fast::attach(p, sb, &XFS_FAST); }
    dbg("[XFS] mounted read-only, ");
    dbg_dec(m.fs.sb.agcount as u64);
    dbg(" AGs, write fence up\n");
    Ok(p)
}

/// Unmount the XFS volume at `mount_point`; false when none is mounted there.
pub fn unmount(mount_point: &str) -> bool {
    let m = {
        let mut g = MOUNTS.lock();
        match g.iter().position(|m| m.prefix == mount_point) {
            Some(i) => g.remove(i),
            None => return false,
        }
    };
    if let Some(sv) = m.serve.get() { fscore::serve::unregister(m.port); sv.shutdown(); }
    let keys: Vec<u64> = m.keys.lock().iter().copied().collect();
    for k in keys { mm::pagecache::drop_file(k); }
    vfs_server::unregister_mount(mount_point);
    port::close(m.port);
    blkdev::unfence(m.dev);
    dbg("[XFS] unmounted, write fence down (block cache hits ");
    dbg_dec(m.fs.dev().hits.load(Ordering::Relaxed));
    dbg(" misses ");
    dbg_dec(m.fs.dev().misses.load(Ordering::Relaxed));
    dbg(")\n");
    true
}

// ── Helpers: messages, user memory, permissions ─────────────────────────────────────────────

fn arg(m: &Message, n: usize) -> u64 { u64::from_le_bytes(m.data[n * 8..n * 8 + 8].try_into().unwrap()) }
fn reply(v: i64) -> Message {
    let mut m = Message::empty();
    m.data[0..8].copy_from_slice(&(v as u64).to_le_bytes());
    m
}
fn e(r: i32) -> Message { reply(r as i64) }

fn cstr<'a>(p: u64) -> &'a [u8] {
    unsafe {
        let ptr = p as *const u8;
        let mut n = 0;
        while *ptr.add(n) != 0 { n += 1; }
        core::slice::from_raw_parts(ptr, n)
    }
}

fn put(dst: u64, src: &[u8]) -> bool {
    src.is_empty() || unsafe { sched::uaccess::copy_raw(dst as *mut u8, src.as_ptr(), src.len()) } == 0
}

fn rel<'a>(prefix: &str, path: &'a [u8]) -> &'a [u8] {
    let pb = prefix.as_bytes();
    if path.starts_with(pb) && (path.len() == pb.len() || path.get(pb.len()) == Some(&b'/') || pb == b"/") {
        &path[pb.len()..]
    } else { path }
}

/// POSIX permission check: `want` is 4 read, 2 write, 1 execute/search.
fn may(c: &xattr::Cred, ip: &Inode, want: u32) -> bool {
    let (mode, uid, gid) = (ip.d.mode as u32, ip.d.uid, ip.d.gid);
    let cls = if c.euid == uid { (mode >> 6) & 7 } else if c.in_group(gid) { (mode >> 3) & 7 } else { mode & 7 };
    if cls & want == want { return true; }
    if c.cap_inode(xattr::CAP_DAC_OVERRIDE, uid, gid) && (want & 1 == 0 || ip.d.is_dir() || mode & 0o111 != 0) { return true; }
    c.cap_inode(xattr::CAP_DAC_READ_SEARCH, uid, gid) && want & 2 == 0
}

fn dt_of(ftype: u8) -> u8 {
    match ftype { 1 => 8, 2 => 4, 3 => 2, 4 => 6, 5 => 1, 6 => 12, 7 => 10, _ => 0 }
}

// ── Path walk ───────────────────────────────────────────────────────────────────────────────

impl XMount {
    fn iget(&self, ino: u64) -> core::result::Result<Inode, i32> { self.fs.iget(ino).map_err(errno_of) }

    fn root(&self) -> core::result::Result<Inode, i32> { self.iget(self.fs.sb.rootino) }

    /// Resolve `path` (volume-relative). Symlinks are followed inside the volume (a final one only
    /// when `follow`); an absolute target is not followed (ENOENT). `search` permission of every
    /// directory crossed is checked against `c`.
    fn walk(&self, path: &[u8], follow: bool, c: &xattr::Cred) -> core::result::Result<Inode, i32> {
        let mut stack: Vec<Inode> = alloc::vec![self.root()?];
        let mut comps: VecDeque<Vec<u8>> = path.split(|&b| b == b'/').map(|s| s.to_vec()).collect();
        let mut links = 0;
        while let Some(cp) = comps.pop_front() {
            if cp.is_empty() || cp == b"." { continue; }
            if cp == b".." { if stack.len() > 1 { stack.pop(); } continue; }
            if cp.len() > 255 { return Err(ENAMETOOLONG); }
            let last = comps.iter().all(|x| x.is_empty() || x == b".");
            let dir = stack.last().unwrap();
            if !dir.d.is_dir() { return Err(ENOTDIR); }
            if !may(c, dir, 1) { return Err(EACCES); }
            let ent = self.fs.lookup(dir, &cp).map_err(errno_of)?.ok_or(ENOENT)?;
            let ip = self.iget(ent.ino)?;
            if ip.d.is_symlink() && (!last || follow) {
                links += 1;
                if links > 40 { return Err(ELOOP); }
                let t = self.fs.readlink(&ip).map_err(errno_of)?;
                if t.first() == Some(&b'/') { return Err(ENOENT); }
                for s in t.split(|&b| b == b'/').rev() { comps.push_front(s.to_vec()); }
                continue;
            }
            if last { return Ok(ip); }
            if !ip.d.is_dir() { return Err(ENOTDIR); }
            stack.push(ip);
        }
        Ok(stack.pop().unwrap())
    }

    fn file_ino(&self, slot: u64) -> core::result::Result<(u64, bool), i32> {
        let g = self.files.lock();
        match g.get(slot as usize).and_then(|f| f.as_ref()) {
            Some(f) => Ok((f.ino, f.dir)),
            None => Err(EBADF),
        }
    }

    /// Shared (superblock, inode) page-cache key; None (inode or superblock id too large, or the
    /// mount not bound yet): the read bypasses the cache.
    fn key(&self, ino: u64) -> Option<u64> { fscore::fast::key_of_port(self.port, ino) }
}

fn fill_stat(m: &XMount, ip: &Inode, stat_ptr: u64) {
    let d = &ip.d;
    let rdev = if matches!(d.mode & S_IFMT, 0o020000 | 0o060000) {
        let (ma, mi) = ip.rdev(&m.fs.sb);
        vfs_server::makedev(ma, mi)
    } else { 0 };
    write_stat_full_rdev(stat_ptr as usize, d.mode as u32, d.nlink as u64, d.size, ip.ino, d.uid, d.gid, rdev);
    let blocks = d.nblocks * (m.fs.sb.blocksize as u64 / 512);
    unsafe { sched::uaccess::copy_raw((stat_ptr as *mut u8).add(64), &blocks as *const u64 as *const u8, 8); }
    write_stat_times(stat_ptr as usize, (d.atime.sec, d.atime.nsec as i64), (d.mtime.sec, d.mtime.nsec as i64),
                     (d.ctime.sec, d.ctime.nsec as i64));
}

// ── Page cache read path (same scheme as f2fs `pc_read`) ───────────────────────────────────

const PC_BATCH: usize = 16;
const PC_RA_MAX: usize = 256;

fn pc_wait() {
    if sched::irqctx::can_sleep() && sched::current_pid() != 0 { sched::kthread::msleep(1); }
    else { let t = sched::monotonic_ns() + 50_000; while sched::monotonic_ns() < t { core::hint::spin_loop(); } }
}

/// Read straight from the filesystem into `dst` (user or kernel memory), no cache.
fn read_uncached(m: &XMount, ip: &Inode, pos: u64, dst: *mut u8, len: usize) -> isize {
    let mut done = 0usize;
    let mut tmp = alloc::vec![0u8; len.min(1 << 18)];
    while done < len {
        let n = (len - done).min(tmp.len());
        let got = match m.fs.read_file(ip, pos + done as u64, &mut tmp[..n]) {
            Ok(g) => g,
            Err(er) => return if done > 0 { done as isize } else { errno_of(er) as isize },
        };
        if got == 0 { break; }
        if unsafe { sched::uaccess::copy_raw(dst.add(done), tmp.as_ptr(), got) } != 0 {
            return if done > 0 { done as isize } else { EFAULT as isize };
        }
        done += got;
        if got < n { break; }
    }
    done as isize
}

enum FillErr { NoRoom, Retry, Io(isize) }

fn pc_alloc_run(n: usize) -> (usize, usize) {
    let mut order = 0usize;
    while (1usize << order) < n { order += 1; }
    loop {
        let got = if order == 0 { mm::buddy::alloc(0) } else { mm::buddy::try_alloc(order) };
        if let Some(base) = got {
            let pages = n.min(1usize << order);
            for i in pages..(1usize << order) { mm::buddy::free(base + i * BLOCK, 0); }
            return (base, pages);
        }
        if order == 0 { return (0, 0); }
        order -= 1;
    }
}

fn pc_fill(m: &XMount, ip: &Inode, key: u64, pg: u64, req: usize) -> core::result::Result<usize, FillErr> {
    let want = mm::pagecache::ra_window(key, pg, req.min(PC_RA_MAX), PC_RA_MAX);
    if !mm::pagecache::make_room(want, false) { return Err(FillErr::NoRoom); }
    let (token, n) = match mm::pagecache::begin_fill(key, pg, want) { Some(t) => t, None => return Err(FillErr::Retry) };
    let (base, got_pages) = pc_alloc_run(n);
    if got_pages == 0 { mm::pagecache::abort_fill(key, token, pg, n); return Err(FillErr::NoRoom); }
    if got_pages < n { mm::pagecache::abort_fill(key, token, pg + got_pages as u64, n - got_pages); }
    let n = got_pages;
    sched::ksync::must_finish_begin();
    let virt = mm::phys_to_virt(base);
    let buf = unsafe { core::slice::from_raw_parts_mut(virt as *mut u8, n * BLOCK) };
    let got = m.fs.read_file(ip, pg * PAGE, buf);
    let got = match got {
        Ok(g) => g,
        Err(er) => {
            mm::pagecache::abort_fill(key, token, pg, n);
            sched::ksync::must_finish_end();
            for i in 0..n { mm::buddy::free(base + i * BLOCK, 0); }
            return Err(FillErr::Io(errno_of(er) as isize));
        }
    };
    unsafe { core::ptr::write_bytes((virt + got) as *mut u8, 0, n * BLOCK - got); }
    mm::pagecache::clean_dcache(virt, n * BLOCK);
    let frames: Vec<usize> = (0..n).map(|i| base + i * BLOCK).collect();
    mm::pagecache::end_fill(key, token, pg, &frames, got);
    sched::ksync::must_finish_end();
    if got == 0 { return Err(FillErr::Io(0)); }
    Ok(n)
}

/// Read `len` bytes at `pos` of regular file `ip` into `dst` through the kernel page cache.
fn pc_read(m: &XMount, ip: &Inode, pos: u64, dst: *mut u8, len: usize) -> isize {
    if len == 0 || pos >= ip.d.size { return 0; }
    if !mm::pagecache::read_cache_enabled() || !ip.d.is_reg() { return read_uncached(m, ip, pos, dst, len); }
    let Some(key) = m.key(ip.ino) else { return read_uncached(m, ip, pos, dst, len); };
    if mm::pagecache::file_size(key).is_none() {
        mm::pagecache::set_size(key, ip.d.size);
        m.keys.lock().insert(key);
    }
    let end = pos.saturating_add(len as u64).min(ip.d.size);
    let mut cur = pos;
    let mut frames = [0usize; PC_BATCH];
    let mut retries = 0u32;
    while cur < end {
        let pg = cur / PAGE;
        match mm::pagecache::pin_run(key, pg, &mut frames) {
            mm::pagecache::Run::Hit(n) => {
                retries = 0;
                let mut short = false;
                for (i, &phys) in frames[..n].iter().enumerate() {
                    let pstart = (pg + i as u64) * PAGE;
                    if pstart >= end { break; }
                    let lo = cur.max(pstart);
                    let hi = end.min(pstart + PAGE);
                    let src = (mm::phys_to_virt(phys) + (lo - pstart) as usize) as *const u8;
                    let left = unsafe { sched::uaccess::copy_raw(dst.add((lo - pos) as usize), src, (hi - lo) as usize) };
                    if left != 0 { cur = hi - left as u64; short = true; break; }
                    cur = hi;
                }
                mm::pagecache::unpin(&frames[..n]);
                if short { return if cur > pos { (cur - pos) as isize } else { EFAULT as isize }; }
            }
            mm::pagecache::Run::Busy => pc_wait(),
            mm::pagecache::Run::Miss => {
                let req = ((end - pg * PAGE + PAGE - 1) / PAGE) as usize;
                match pc_fill(m, ip, key, pg, req) {
                    Ok(_) => {}
                    Err(FillErr::Retry) => {
                        retries += 1;
                        if retries > 64 {
                            let r = read_uncached(m, ip, cur, unsafe { dst.add((cur - pos) as usize) }, (end - cur) as usize);
                            return if r < 0 { if cur > pos { (cur - pos) as isize } else { r } } else { (cur - pos) as isize + r };
                        }
                        pc_wait();
                    }
                    Err(FillErr::NoRoom) => {
                        let r = read_uncached(m, ip, cur, unsafe { dst.add((cur - pos) as usize) }, (end - cur) as usize);
                        return if r < 0 { if cur > pos { (cur - pos) as isize } else { r } } else { (cur - pos) as isize + r };
                    }
                    Err(FillErr::Io(0)) => break,
                    Err(FillErr::Io(er)) => return if cur > pos { (cur - pos) as isize } else { er },
                }
            }
        }
    }
    (cur - pos) as isize
}

/// Positional read on open-file slot `file_id` of the mount on `port` (the kernel's pread64 path):
/// the file offset is untouched. Negative errno on failure.
pub fn pread_fd(port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64) -> isize {
    let Some(m) = mount_by_port(port) else { return EBADF as isize };
    if let Some(sv) = m.serve.get() {
        return match sv.file(file_id) { Some((_, true)) => EISDIR as isize, Some((ino, false)) => sv.read_at(ino, pos, dst, len), None => EBADF as isize };
    }
    let (ino, dir) = match m.file_ino(file_id) { Ok(x) => x, Err(er) => return er as isize };
    if dir { return EISDIR as isize; }
    match m.iget(ino) { Ok(ip) => pc_read(&m, &ip, pos, dst, len), Err(er) => er as isize }
}

/// `fscore::fast` backend. Read-only: pwrite keeps the trait's EBADF; mmap and exec work off the same
/// page cache `pc_read` fills (key = the mount's key base + inode).
struct XfsFast;
static XFS_FAST: XfsFast = XfsFast;

impl XfsFast {
    fn by_ino(port: u32, ino: u64, dst: *mut u8, len: usize, pos: u64) -> isize {
        let Some(m) = mount_by_port(port) else { return EBADF as isize };
        match m.iget(ino) { Ok(ip) => pc_read(&m, &ip, pos, dst, len), Err(er) => er as isize }
    }
}

impl fscore::fast::FastFs for XfsFast {
    fn pread(&self, port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64, _pid: u32) -> Option<isize> {
        Some(pread_fd(port, file_id, dst, len, pos))
    }
    fn ino_of(&self, port: u32, file_id: u64) -> Option<u64> {
        let m = mount_by_port(port)?;
        if let Some(sv) = m.serve.get() { return match sv.file(file_id) { Some((ino, false)) => Some(ino), _ => None }; }
        match m.file_ino(file_id) { Ok((ino, false)) => Some(ino), _ => None }
    }
    fn fault_page(&self, port: u32, ino: u64, dst: *mut u8, len: usize, pos: u64) -> isize {
        Self::by_ino(port, ino, dst, len, pos)
    }
    fn exec_read(&self, port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64) -> isize {
        pread_fd(port, file_id, dst, len, pos)
    }
    fn close(&self, port: u32, file_id: u64) {
        if let Some(m) = mount_by_port(port) {
            if let Some(sv) = m.serve.get() { sv.close(file_id); return; }
            if let Some(f) = m.files.lock().get_mut(file_id as usize) { *f = None; }
        }
    }
}

// ── VFS protocol ────────────────────────────────────────────────────────────────────────────

fn is_mutating(tag: u64) -> bool {
    matches!(tag,
        VFS_WRITE | VFS_MKDIR | VFS_MKNOD | VFS_UNLINK | VFS_RMDIR | VFS_RENAME | VFS_FTRUNCATE
        | VFS_FALLOCATE | VFS_SYMLINK | VFS_LINK | VFS_CHMOD | VFS_LCHMOD | VFS_FCHMOD
        | VFS_CHOWN | VFS_LCHOWN | VFS_FCHOWN | VFS_SETXATTR | VFS_LSETXATTR
        | VFS_FSETXATTR | VFS_REMOVEXATTR | VFS_LREMOVEXATTR | VFS_FREMOVEXATTR
        | VFS_UTIMENS | VFS_LUTIMENS | VFS_FUTIMENS)
}

fn xfs_dispatch(msg: &Message, caller: u32, port: u32) -> Message {
    let Some(m) = mount_by_port(port) else { return e(EIO) };
    if let Some(sv) = m.serve.get() { return sv.handle(&vfs_server::FSCORE_HOST, msg, caller); }
    // The fence is in front of everything: no mutating request is even decoded.
    if is_mutating(msg.tag) { return e(EROFS); }
    let cred = vfs_server::cred_of(caller);
    match run(&m, msg, &cred) { Ok(r) | Err(r) => r }
}

fn rc<T>(r: core::result::Result<T, i32>) -> core::result::Result<T, Message> { r.map_err(e) }

fn run(m: &Arc<XMount>, msg: &Message, c: &xattr::Cred) -> core::result::Result<Message, Message> {
    let a = |n| arg(msg, n);
    let prefix = m.prefix;
    match msg.tag {
        VFS_STAT | VFS_LSTAT => {
            let ip = rc(m.walk(rel(prefix, cstr(a(0))), msg.tag == VFS_STAT, c))?;
            fill_stat(m, &ip, a(1));
            Ok(reply(0))
        }
        VFS_FSTAT => {
            let (ino, _) = rc(m.file_ino(a(0)))?;
            let ip = rc(m.iget(ino))?;
            fill_stat(m, &ip, a(1));
            Ok(reply(0))
        }
        VFS_OPEN => open(m, rel(prefix, cstr(a(0))), cstr(a(0)), a(1), c),
        VFS_CLOSE => {
            let mut g = m.files.lock();
            match g.get_mut(a(0) as usize) {
                Some(f @ Some(_)) => { *f = None; Ok(reply(0)) }
                _ => Err(e(EBADF)),
            }
        }
        VFS_READ => {
            let (slot, buf, count) = (a(0) as usize, a(1), (a(2) as usize).min(1 << 24));
            let (ino, dir, pos) = {
                let g = m.files.lock();
                match g.get(slot).and_then(|f| f.as_ref()) { Some(f) => (f.ino, f.dir, f.pos), None => return Err(e(EBADF)) }
            };
            if dir { return Err(e(EISDIR)); }
            let ip = rc(m.iget(ino))?;
            let r = pc_read(m, &ip, pos, buf as *mut u8, count);
            if r < 0 { return Err(e(r as i32)); }
            if let Some(Some(f)) = m.files.lock().get_mut(slot) { f.pos = pos + r as u64; }
            Ok(reply(r as i64))
        }
        VFS_LSEEK => {
            let slot = a(0) as usize;
            let (ino, dir, pos) = {
                let g = m.files.lock();
                match g.get(slot).and_then(|f| f.as_ref()) { Some(f) => (f.ino, f.dir, f.pos), None => return Err(e(EBADF)) }
            };
            let off = a(1);
            let np = match a(2) {
                0 => off,
                1 => pos.wrapping_add(off),
                2 if !dir => rc(m.iget(ino))?.d.size.wrapping_add(off),
                _ => return Err(e(EINVAL)),
            };
            if let Some(Some(f)) = m.files.lock().get_mut(slot) { f.pos = np; }
            Ok(reply(np as i64))
        }
        VFS_GETDENTS64 => getdents(m, a(0) as usize, a(1), a(2) as usize),
        VFS_FSYNC => Ok(reply(0)),
        VFS_READLINK => {
            let ip = rc(m.walk(rel(prefix, cstr(a(0))), false, c))?;
            if !ip.d.is_symlink() { return Err(e(EINVAL)); }
            let t = rc(m.fs.readlink(&ip).map_err(errno_of))?;
            let n = t.len().min(a(2) as usize);
            if !put(a(1), &t[..n]) { return Err(e(EFAULT)); }
            Ok(reply(n as i64))
        }
        VFS_STATFS => {
            let sb = &m.fs.sb;
            let bs = sb.blocksize as u64;
            let v = StatfsVals {
                f_type: XFS_SUPER_MAGIC, bsize: bs, blocks: sb.dblocks.max(1), bfree: sb.fdblocks.min(sb.dblocks),
                bavail: sb.fdblocks.min(sb.dblocks), files: sb.icount + sb.ifree, ffree: sb.ifree, fsid: 0, namelen: 255,
            };
            write_statfs(a(1) as usize, &v);
            Ok(reply(0))
        }
        VFS_ACCESS => {
            let ip = rc(m.walk(rel(prefix, cstr(a(0))), true, c))?;
            let want = a(1) as u32 & 7;
            if want & 2 != 0 && matches!(ip.d.mode & S_IFMT, S_IFREG | S_IFDIR | S_IFLNK) { return Err(e(EROFS)); }
            if want != 0 && !may(c, &ip, want) { return Err(e(EACCES)); }
            Ok(reply(0))
        }
        VFS_FD_PATH => {
            let path = {
                let g = m.files.lock();
                match g.get(a(0) as usize).and_then(|f| f.as_ref()) { Some(f) => f.path.clone(), None => return Err(e(EBADF)) }
            };
            let n = path.len().min(a(2) as usize);
            if !put(a(1), &path[..n]) { return Err(e(EFAULT)); }
            Ok(reply(n as i64))
        }
        VFS_GETXATTR | VFS_LGETXATTR | VFS_FGETXATTR | VFS_LISTXATTR | VFS_LLISTXATTR | VFS_FLISTXATTR =>
            xattr_read(m, msg, c),
        _ => Err(e(EINVAL)),
    }
}

fn open(m: &Arc<XMount>, rp: &[u8], full: &[u8], flags: u64, c: &xattr::Cred) -> core::result::Result<Message, Message> {
    if flags & O_ACCMODE != 0 || flags & (O_CREAT | O_TRUNC) != 0 { return Err(e(EROFS)); }
    let ip = rc(m.walk(rp, flags & O_NOFOLLOW == 0, c))?;
    let dir = ip.d.is_dir();
    match ip.d.mode & S_IFMT {
        S_IFREG | S_IFDIR => {}
        S_IFLNK => return Err(e(ELOOP)),
        _ => return Err(e(ENXIO)),
    }
    if !dir && flags & O_DIRECTORY != 0 { return Err(e(ENOTDIR)); }
    if !may(c, &ip, 4) { return Err(e(EACCES)); }
    let f = OFile { ino: ip.ino, dir, pos: 0, path: full.to_vec(), dents: None };
    let mut g = m.files.lock();
    let slot = match g.iter().position(|x| x.is_none()) {
        Some(i) => { g[i] = Some(f); i }
        None => { if g.len() >= 1 << 16 { return Err(e(EMFILE)); } g.push(Some(f)); g.len() - 1 }
    };
    Ok(reply(slot as i64))
}

fn getdents(m: &Arc<XMount>, slot: usize, buf: u64, count: usize) -> core::result::Result<Message, Message> {
    let (ino, dir, pos, cached) = {
        let mut g = m.files.lock();
        match g.get_mut(slot).and_then(|f| f.as_mut()) {
            Some(f) => (f.ino, f.dir, f.pos, f.dents.take()),
            None => return Err(e(EBADF)),
        }
    };
    if !dir { return Err(e(ENOTDIR)); }
    let ents = match cached {
        Some(v) => v,
        None => {
            let ip = rc(m.iget(ino))?;
            rc(m.fs.readdir(&ip).map_err(errno_of))?
        }
    };
    let mut out: Vec<u8> = Vec::new();
    let mut idx = pos as usize;
    while idx < ents.len() {
        let en = &ents[idx];
        let reclen = (19 + en.name.len() + 1 + 7) & !7;
        if out.len() + reclen > count { break; }
        let start = out.len();
        out.resize(start + reclen, 0);
        out[start..start + 8].copy_from_slice(&en.ino.to_le_bytes());
        out[start + 8..start + 16].copy_from_slice(&((idx + 1) as u64).to_le_bytes());
        out[start + 16..start + 18].copy_from_slice(&(reclen as u16).to_le_bytes());
        out[start + 18] = dt_of(en.ftype);
        out[start + 19..start + 19 + en.name.len()].copy_from_slice(&en.name);
        idx += 1;
    }
    if idx == pos as usize && idx < ents.len() { return Err(e(EINVAL)); }
    if !put(buf, &out) { return Err(e(EFAULT)); }
    if let Some(Some(f)) = m.files.lock().get_mut(slot) { f.pos = idx as u64; f.dents = Some(ents); }
    Ok(reply(out.len() as i64))
}

// ── Extended attributes (read only) ───────────────────────────────────────────────────────────

fn xattr_full_name(flags: u8, name: &[u8]) -> Option<Vec<u8>> {
    if flags & (ATTR_PARENT | ATTR_INCOMPLETE) != 0 { return None; }
    let pre: &[u8] = if flags & ATTR_ROOT != 0 { b"trusted." } else if flags & ATTR_SECURE != 0 { b"security." } else { b"user." };
    let mut v = pre.to_vec();
    v.extend_from_slice(name);
    Some(v)
}

fn xattr_read(m: &Arc<XMount>, msg: &Message, c: &xattr::Cred) -> core::result::Result<Message, Message> {
    let a = |n| arg(msg, n);
    let fform = matches!(msg.tag, VFS_FGETXATTR | VFS_FLISTXATTR);
    let follow = matches!(msg.tag, VFS_GETXATTR | VFS_LISTXATTR);
    let ip = if fform {
        let (ino, _) = rc(m.file_ino(a(0)))?;
        rc(m.iget(ino))?
    } else {
        rc(m.walk(rel(m.prefix, cstr(a(0))), follow, c))?
    };
    let attrs = rc(m.fs.attr_list(&ip).map_err(errno_of))?;
    match msg.tag {
        VFS_GETXATTR | VFS_LGETXATTR | VFS_FGETXATTR => {
            let want = cstr(a(1));
            let size = a(3) as usize;
            for at in &attrs {
                let Some(full) = xattr_full_name(at.flags, &at.name) else { continue };
                if full != want { continue; }
                if full.starts_with(b"trusted.") && !c.host_sysadmin() { return Err(e(ENODATA)); }
                if size == 0 { return Ok(reply(at.value.len() as i64)); }
                if at.value.len() > size { return Err(e(ERANGE)); }
                if !put(a(2), &at.value) { return Err(e(EFAULT)); }
                return Ok(reply(at.value.len() as i64));
            }
            Err(e(ENODATA))
        }
        _ => {
            let size = a(2) as usize;
            let mut list: Vec<u8> = Vec::new();
            for at in &attrs {
                let Some(full) = xattr_full_name(at.flags, &at.name) else { continue };
                if full.starts_with(b"trusted.") && !c.host_sysadmin() { continue; }
                list.extend_from_slice(&full);
                list.push(0);
            }
            if size == 0 { return Ok(reply(list.len() as i64)); }
            if list.len() > size { return Err(e(ERANGE)); }
            if !put(a(1), &list) { return Err(e(EFAULT)); }
            Ok(reply(list.len() as i64))
        }
    }
}
