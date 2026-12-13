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

mod fsimpl;
mod kenv;

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;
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
    /// On unless `fscore.fs=` says `none` or `-xfs` (other names, e.g. `f2fs`, do not affect xfs).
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
            else if let Some(v) = t.strip_prefix("fscore.fs=") { k.fscore = !v.split(',').any(|x| x == "none" || x == "-xfs"); }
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
    /// Dir-block verify memo, cleared per block when the block cache evicts it.
    vmemo: xfs_core::read::VMemo,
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
            vmemo: xfs_core::read::VMemo::new(),
        }
    }

    fn raw(&self, byte: u64, buf: &mut [u8]) -> Result<()> {
        if kenv::blk_read(self.dev, byte, buf) { Ok(()) } else { Err(Error::Io) }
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

    /// Forget every cached metadata block (drop_caches).
    fn drop_cache(&self) -> usize { let mut n = 0; for t in self.cache.lock().tags.iter_mut() { if *t != u64::MAX { n += 1; } *t = u64::MAX; } n }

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
        let old = core::mem::replace(&mut c.tags[slot], blk);
        drop(c);
        if old != u64::MAX && old != blk {
            // The evicted block's daddrs (8 sectors) must not stay "verified": a reused daddr could inherit the mark.
            for d in 0..(BLOCK as u64 / 512) { self.vmemo.forget(old * (BLOCK as u64 / 512) + d); }
        }
        Ok(())
    }
}

impl BlockDev for RoBlk {
    fn vmemo(&self) -> Option<&xfs_core::read::VMemo> { Some(&self.vmemo) }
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
    fs: Fs<RoBlk>,
    /// Verified inodes (read-only volume: an inode never changes under us). Bounded; dropped by `drop_caches`.
    icache: Mutex<BTreeMap<u64, Arc<Inode>>>,
    /// Inode-btree chunk records by `ino >> 6`.
    chunks: Mutex<BTreeMap<u64, xfs_core::btree::InobtRec>>,
}

/// Inodes (and inode-chunk records) kept per mount, about 1 KiB per inode. When a map reaches this size it is
/// emptied as a whole (no LRU); the old map is dropped after the lock is released.
const ICACHE_MAX: usize = 8192;

impl XMount {
    fn iget(&self, ino: u64) -> core::result::Result<Arc<Inode>, i32> {
        if let Some(ip) = self.icache.lock().get(&ino) { return Ok(ip.clone()); }
        // The inode btree is walked once per 64-inode chunk, not once per inode.
        let key = ino >> 6;
        let cached = self.chunks.lock().get(&key).copied();
        let rec = match cached {
            Some(r) => r,
            None => {
                let r = self.fs.inode_chunk(ino).map_err(errno_of)?;
                let Some(r) = r else { return Err(EUCLEAN) };
                let mut g = self.chunks.lock();
                let old = if g.len() >= ICACHE_MAX { core::mem::take(&mut *g) } else { BTreeMap::new() };
                g.insert(key, r);
                drop(g);
                drop(old);
                r
            }
        };
        let slot = self.fs.sb.ino_agino(ino).wrapping_sub(rec.startino);
        if slot >= 64 || !rec.slot_present(slot) || rec.slot_free(slot) { return Err(EUCLEAN); }
        let ip = Arc::new(self.fs.iget_unchecked(ino).map_err(errno_of)?);
        let mut g = self.icache.lock();
        let old = if g.len() >= ICACHE_MAX { core::mem::take(&mut *g) } else { BTreeMap::new() };
        g.insert(ino, ip.clone());
        drop(g);
        drop(old);
        Ok(ip)
    }
    pub(crate) fn drop_icache(&self) -> usize {
        let old = core::mem::take(&mut *self.icache.lock());
        let oldc = core::mem::take(&mut *self.chunks.lock());
        let n = old.len();
        drop(old);
        drop(oldc);
        n
    }
}

impl Drop for XMount {
    fn drop(&mut self) {
        kenv::log("[XFS] unmounted, write fence down (block cache hits ");
        kenv::log_dec(self.fs.dev().hits.load(Ordering::Relaxed));
        kenv::log(" misses ");
        kenv::log_dec(self.fs.dev().misses.load(Ordering::Relaxed));
        kenv::log(")\n");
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

/// Does block device `dev_idx` hold an XFS volume (superblock magic)?
pub fn probe(dev_idx: usize) -> bool { kenv::blk_has_xfs(dev_idx) }

/// The `xfs` file-system type: open the read-only volume on block device `dev_idx` and return it
/// as an `fscore` filesystem; the generic serve-mount (kernel `fstype`) does the port, the
/// `Serve`, the write fence, the mount-table entry and the fast path (and the page cache: `FsFeatures::PCREAD`).
/// `read_only` is the caller's `MS_RDONLY`: without it the mount
/// is refused (EROFS) unless `knobs.mountro`. Err = negative errno.
pub fn get_tree(dev_idx: usize, read_only: bool, knobs: Knobs) -> core::result::Result<Arc<dyn fscore::Fs>, i32> {
    if !read_only && !knobs.mountro { return Err(EROFS); }
    let fs = match Fs::open(RoBlk::new(dev_idx, knobs.cache_mb, BTreeMap::new())) {
        Ok(f) => f,
        Err(e) => { kenv::log("[XFS] mount refused: superblock/feature gate\n"); return Err(errno_of(e)); }
    };
    if fs.sb.blocksize as usize != BLOCK {
        kenv::log("[XFS] mount refused: block size is not 4096\n");
        return Err(EINVAL);
    }
    let dirty = match xfs_log::Log::new(fs.dev(), &fs.sb).and_then(|l| l.locate()) {
        Ok(loc) => !loc.is_clean(),
        Err(_) => { kenv::log("[XFS] mount refused: the log cannot be read\n"); return Err(EIO); }
    };
    let fs = if dirty && !knobs.norecovery {
        if knobs.refuse_dirty {
            kenv::log("[XFS] mount refused: the log is not clean (xfs.dirty=refuse)\n");
            return Err(EUCLEAN);
        }
        // Pre-scan, pass 1 and pass 2 into memory. Nothing is written: the log is read through the
        // read-only device and the result lives in the overlay of the final block device handle.
        let lim = xfs_log::Limits::for_free_memory(kenv::free_bytes());
        let rec = match xfs_log::recover_with(fs.dev(), &fs.sb, &lim) {
            Ok(r) => r,
            Err(_) => { kenv::log("[XFS] mount refused: the dirty log cannot be replayed (unknown item or damage)\n"); return Err(EUCLEAN); }
        };
        // Intents whose effect a tree walk would see (bmap, attr, exchange-range) are finished by
        // a writable mount only: refuse them rather than show a half-done operation.
        if rec.pending.iter().any(|p| matches!(p.ty, xfs_log::LI_BUI | xfs_log::LI_ATTRI | xfs_log::LI_XMI)) {
            kenv::log("[XFS] mount refused: the log holds unfinished bmap/attr/exchange intents (boot Linux to recover it)\n");
            return Err(EUCLEAN);
        }
        kenv::log("[XFS] dirty log replayed in memory: ");
        kenv::log_dec(rec.stats.transactions as u64);
        kenv::log(" transactions, ");
        kenv::log_dec(rec.sectors.len() as u64);
        kenv::log(" sectors in the overlay, ");
        kenv::log_dec(rec.pending.len() as u64);
        kenv::log(" metadata-only intents left, device untouched\n");
        // The superblock itself may be in the overlay: gate and read it again through it.
        match Fs::open(RoBlk::new(dev_idx, knobs.cache_mb, rec.sectors)) {
            Ok(f) => f,
            Err(e) => { kenv::log("[XFS] mount refused: superblock/feature gate after replay\n"); return Err(errno_of(e)); }
        }
    } else {
        if dirty { kenv::log("[XFS] dirty log: reading the on-disk state as it lies (norecovery)\n"); }
        fs
    };
    let m = Arc::new(XMount { fs, icache: Mutex::new(BTreeMap::new()), chunks: Mutex::new(BTreeMap::new()) });
    kenv::log("[XFS] mounted read-only, ");
    kenv::log_dec(m.fs.sb.agcount as u64);
    kenv::log(" AGs, write fence up\n");
    Ok(Arc::new(fsimpl::XfsFs::new(&m)))
}

fn xattr_full_name(flags: u8, name: &[u8]) -> Option<Vec<u8>> {
    if flags & (ATTR_PARENT | ATTR_INCOMPLETE) != 0 { return None; }
    let pre: &[u8] = if flags & ATTR_ROOT != 0 { b"trusted." } else if flags & ATTR_SECURE != 0 { b"security." } else { b"user." };
    let mut v = pre.to_vec();
    v.extend_from_slice(name);
    Some(v)
}
