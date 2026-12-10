//! Read-only XFS filesystem server (lane xfsrosrv, design: orch/designs/xfs.md lane 4).
//!
//! One IPC port per mounted volume (made by the kernel's generic serve-mount, `kernel/src/fstype.rs`): the VFS sends path requests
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

const BLOCK: usize = 4096;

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
    /// `vfs_server::XFS_DROP_GEN` value this cache has applied (drop_caches bit 2).
    drop_seen: AtomicU64,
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
            drop_seen: AtomicU64::new(vfs_server::XFS_DROP_GEN.load(Ordering::Relaxed)),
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
            let mut c = self.cache.lock();
            let gen = vfs_server::XFS_DROP_GEN.load(Ordering::Relaxed);
            if self.drop_seen.swap(gen, Ordering::Relaxed) != gen { for t in c.tags.iter_mut() { *t = u64::MAX; } }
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

/// One mounted volume: the parsed superblock/log state plus the page-cache context. Owned by the
/// `XfsFs` the generic serve-mount (kernel `fstype::serve_mount`) holds; dropped with it.
pub(crate) struct XMount {
    port: u32,
    dev: usize,
    fs: Fs<RoBlk>,
    /// Superblock id, cached once bound (the filemap key needs it on every read).
    sb: spin::Once<fscore::SbId>,
    /// Read-only: no `Mapping` ever records an error, but the filemap context wants one.
    maps: fscore::filemap::Mappings,
}

impl XMount {
    fn iget(&self, ino: u64) -> core::result::Result<Inode, i32> { self.fs.iget(ino).map_err(errno_of) }

    /// Shared (superblock, inode) page-cache key; None (inode or superblock id too large, or the
    /// mount not bound yet): the read bypasses the cache.
    fn key(&self, ino: u64) -> Option<u64> { fscore::fast::key_of_port(self.port, ino) }
}

impl Drop for XMount {
    fn drop(&mut self) {
        dbg("[XFS] unmounted, write fence down (block cache hits ");
        dbg_dec(self.fs.dev().hits.load(Ordering::Relaxed));
        dbg(" misses ");
        dbg_dec(self.fs.dev().misses.load(Ordering::Relaxed));
        dbg(")\n");
    }
}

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

/// Does block device `dev_idx` hold an XFS volume (superblock magic)?
pub fn probe(dev_idx: usize) -> bool { blkdev::has_xfs(dev_idx) }

/// The `xfs` file-system type: open the read-only volume on block device `dev_idx` and return it
/// as an `fscore` filesystem; the generic serve-mount (kernel `fstype`) does the port, the
/// `Serve`, the write fence, the mount-table entry and the fast path. `port` is the mount's port
/// (the page-cache key needs it). `read_only` is the caller's `MS_RDONLY`: without it the mount
/// is refused (EROFS) unless `knobs.mountro`. Err = negative errno.
pub fn get_tree(dev_idx: usize, port: u32, read_only: bool, knobs: Knobs) -> core::result::Result<Arc<dyn fscore::Fs>, i32> {
    if !read_only && !knobs.mountro { return Err(EROFS); }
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
    let m = Arc::new(XMount { port, dev: dev_idx, fs, sb: spin::Once::new(), maps: fscore::filemap::Mappings::new() });
    dbg("[XFS] mounted read-only, ");
    dbg_dec(m.fs.sb.agcount as u64);
    dbg(" AGs, write fence up\n");
    Ok(Arc::new(fsimpl::XfsFs::new(&m)))
}

// ── Page cache read path: fscore::filemap over the kernel page cache ───────────────────────────

/// The filemap's view of one inode of a mount: fills come straight from the extent reader.
struct XfsAs<'a> { m: &'a XMount, ip: &'a Inode }

impl fscore::AddressSpaceOps for XfsAs<'_> {
    fn read_run(&self, _ino: fscore::Ino, off: u64, buf: &mut [u8]) -> fscore::R<usize> {
        self.m.fs.read_file(self.ip, off, buf).map_err(|e| fscore::Errno(-errno_of(e)))
    }
}

/// Read `len` bytes at `pos` of regular file `ip` into `dst` (user or kernel memory) through
/// `fscore::filemap` (hit path, readahead window, uncached fallback, short-read semantics).
fn pc_read(m: &XMount, ip: &Inode, pos: u64, dst: *mut u8, len: usize) -> isize { pc_read_ex(m, ip, pos, dst, len, false) }

/// [`pc_read`]; `direct` (O_DIRECT, lane odirect): alignment EINVAL as Linux, no page-cache fill. The
/// filesystem is read-only so there is no dirty cache to flush and nothing to invalidate; holes read
/// as zeros and the read stops at EOF.
fn pc_read_ex(m: &XMount, ip: &Inode, pos: u64, dst: *mut u8, len: usize, direct: bool) -> isize {
    if direct && (dst as usize) < 0xffff_8000_0000_0000 { if let Err(er) = fscore::dio::check_align(pos, len as u64, dst as u64) { return -(er.0 as isize); } }
    if len == 0 || pos >= ip.d.size { return 0; }
    let ino = fscore::Ino(ip.ino);
    let aops = XfsAs { m, ip };
    // An unbound mount id makes the key unrepresentable: the read goes uncached.
    let sb = m.sb.get().copied().or_else(|| { let s = fscore::fast::sb_bound(m.port)?; m.sb.call_once(|| s); Some(s) })
        .unwrap_or(fscore::SbId(u32::MAX));
    let fm = fscore::filemap::Fm { store: &fscore::kstore::KSTORE, aops: &aops, maps: &m.maps, sb,
                                   policy: fscore::WritePolicy::Through };
    if direct || !ip.d.is_reg() {
        return fscore::filemap::read_uncached_pub(&fm, ino, ip.d.size, pos, dst, len);
    }
    fscore::filemap::read(&fm, ino, ip.d.size, pos, dst, len)
}

fn xattr_full_name(flags: u8, name: &[u8]) -> Option<Vec<u8>> {
    if flags & (ATTR_PARENT | ATTR_INCOMPLETE) != 0 { return None; }
    let pre: &[u8] = if flags & ATTR_ROOT != 0 { b"trusted." } else if flags & ATTR_SECURE != 0 { b"security." } else { b"user." };
    let mut v = pre.to_vec();
    v.extend_from_slice(name);
    Some(v)
}
