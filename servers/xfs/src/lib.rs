//! XFS filesystem server, read-only by default (lane xfsrosrv, design: orch/designs/xfs.md lane 4).
//!
//! One IPC port per mounted volume (made by the kernel's generic serve-mount, `kernel/src/fstype.rs`): the VFS sends path requests
//! (`VFS_OPEN`, `VFS_STAT`, `VFS_READ`, ...) to the port's kernel handler. The on-disk parsing is
//! `xfs-core` (read-only `Fs<D: BlockDev>`); this crate adds the VFS protocol, a block cache for
//! metadata, the kernel page cache for file data and the mount table.
//!
//! WRITE FENCE. By default the server cannot write the device (`xfs.rw=0`):
//!   * `xfs-core`'s `BlockDev` trait has a `read` and nothing else, and [`RoBlk`] reads through `drivers::blkdev::raw_read`;
//!     no write, flush or discard symbol of the block layer is named anywhere in this crate except `kenv.rs`
//!     (`tests/xfs/fence-test.sh` greps for them);
//!   * every mutating VFS request answers EROFS before it is looked at;
//!   * while the volume is mounted the block layer itself refuses all writes to the device and to
//!     the bytes of its partition (`drivers::blkdev::fence_ro`): f2fs, klog and raw `/dev/vdX`
//!     writes included (EBUSY through the node, a failed write below it).
//!
//! READ-WRITE MOUNT (`xfs.rw=1`, lane xfsw7a, `rw.rs`). Only when the caller asks for read-write, `xfs.mountro` is off, the
//! device is writable, the volume's UUID is listed in `xfs.rw_uuid=` and `xfs_log::rwgate::rw_gate` passes. The mount then
//! OWNS the write fence (`fence_owned`, taken before the gate reads anything): the block layer admits writes from the log
//! writer's token only, every other writer (a second mount, a raw `/dev/vdX` write) stays refused until umount. A refusal
//! logs its rule and gives what the volume got before: EROFS to the caller that asked for read-write. Operations: setattr
//! (mode, owner, times), names, extended attributes and ACLs (`names.rs`); `fsync`, `syncfs` and `sync(2)` force the log.
//! File data (`data.rs`) can be written with `xfs.rw_data=1` in addition; without it, opening a file for writing, O_TMPFILE,
//! truncate and fallocate answer EROFS. `xfs.rw_parent=1` also admits volumes with parent pointers; without it the gate refuses them.
//! `xfs.rw_reflink=1` does the same for volumes whose files share blocks, and lets files share them (FICLONE).
#![no_std]

extern crate alloc;
#[cfg(feature = "host")]
extern crate std;

mod data;
mod fsimpl;
mod kenv;
#[cfg(feature = "host")]
pub use kenv::host;
mod names;
mod rw;
/// Deliberate faults of the data path, for the negative controls of tests/data.rs.
#[cfg(feature = "host")]
pub use data::{holes_met, set_data_break, DATA_BREAK_CONVERT_FIRST, DATA_BREAK_NO_TAIL_ZERO, DATA_BREAK_SIZE_PAST_DIRTY, DATA_BREAK_NO_UNSHARE};

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use spin::Mutex;
use xfs_log::{LogError, XLog};
use xfs_core::attr::{ATTR_INCOMPLETE, ATTR_PARENT, ATTR_ROOT, ATTR_SECURE};
use xfs_core::read::{BlockDev, ExtentMap, Fs, Inode};
use xfs_core::{Error, Result};

const BLOCK: usize = 4096;
/// Blocks read at once for an inode that is not cached: 16 KiB, 32 inodes of 512 bytes.
const CLUSTER: usize = 4;

const EIO: i32 = -5;
const EAGAIN: i32 = -11;
const ENOMEM: i32 = -12;
const EINVAL: i32 = -22;
const EROFS: i32 = -30;
const EUCLEAN: i32 = -117;

const O_ACCMODE: u64 = 3;
const XFS_SUPER_MAGIC: u64 = 0x5846_5342;

const S_IFMT: u16 = 0o170000;

// ── Knobs (kernel command line, parsed by the kernel and passed to `mount_with`) ──────────────

/// Mount knobs. `xfs.mountro=1`: a mount without `-o ro` is downgraded to read-only instead of
/// refused with EROFS. `xfs.dirty=recover|refuse|norecovery`: a volume whose log is not clean is
/// recovered into an in-memory overlay (default `recover`: pre-scan, pass 1 and pass 2 of the log
/// replay; the device is never written), refused (`refuse`), or read as it lies on disk, stale and
/// possibly inconsistent (`norecovery`, also the mount option of that name). `xfs.cache_mb=N`: size of the
/// metadata block cache (default 8, 1..=256).
///
/// `xfs.rw=1` (default 0) allows read-write mounts of the volumes named by `xfs.rw_uuid=<uuid>[,<uuid>...]` (up to 4) that
/// pass the gate; with 0 nothing changes: every mount is read-only exactly as before. `xfs.rw_data=1` (default 0) lets such a
/// mount write file data too. `xfs.rw_recover=1` (default 0) lets it recover a dirty log to the disk first; without it such a
/// volume is refused for writing. `xfs.rw_parent=1` (default 0) lets a volume with parent pointers pass the gate.
/// `xfs.rw_reflink=1` (default 0, needs `xfs.rw_data=1`) lets a volume whose files share blocks pass it, and lets files share
/// blocks (FICLONE, FICLONERANGE, copy_file_range). One way: once files share blocks, the volume is refused without it.
#[derive(Clone, Copy, Debug)]
pub struct Knobs {
    pub mountro: bool,
    pub norecovery: bool,
    pub refuse_dirty: bool,
    pub cache_mb: u32,
    /// On unless `fscore.fs=` says `none` or `-xfs` (other names, e.g. `f2fs`, do not affect xfs).
    pub fscore: bool,
    /// `xfs.rw=1`: read-write mounts allowed (for the volumes in `rw_uuid`).
    pub rw: bool,
    pub rw_uuid: [[u8; 16]; 4],
    pub n_rw_uuid: u8,
    /// `xfs.rw_data=1`: a read-write mount writes file data.
    pub rw_data: bool,
    /// `xfs.rw_recover=1`: a read-write mount recovers a dirty log.
    pub rw_recover: bool,
    /// `xfs.rw_parent=1`: a volume with parent pointers can be mounted read-write.
    pub rw_parent: bool,
    /// `xfs.rw_reflink=1`: files share blocks (see [`Knobs::reflink`]).
    pub rw_reflink: bool,
}

impl Knobs {
    pub const DEFAULT: Knobs = Knobs { mountro: false, norecovery: false, refuse_dirty: false, cache_mb: 8, fscore: true, rw: false, rw_uuid: [[0; 16]; 4], n_rw_uuid: 0, rw_data: false, rw_recover: false, rw_parent: false, rw_reflink: false };

    /// Shared blocks are allowed: without file data nothing could separate them.
    pub fn reflink(&self) -> bool { self.rw && self.rw_data && self.rw_reflink }

    /// Parse the `xfs.*` tokens of a kernel command line.
    pub fn from_cmdline(cmdline: &str) -> Knobs {
        let mut k = Knobs::DEFAULT;
        for t in cmdline.split_ascii_whitespace() {
            if let Some(v) = t.strip_prefix("xfs.mountro=") { k.mountro = v != "0"; }
            else if let Some(v) = t.strip_prefix("xfs.dirty=") { k.norecovery = v == "norecovery"; k.refuse_dirty = v == "refuse"; }
            else if let Some(v) = t.strip_prefix("xfs.rw_uuid=") {
                for u in v.split(',') {
                    if let Some(b) = parse_uuid(u) { if (k.n_rw_uuid as usize) < k.rw_uuid.len() { k.rw_uuid[k.n_rw_uuid as usize] = b; k.n_rw_uuid += 1; } }
                }
            }
            else if let Some(v) = t.strip_prefix("xfs.rw_recover=") { k.rw_recover = v == "1"; }
            else if let Some(v) = t.strip_prefix("xfs.rw_parent=") { k.rw_parent = v == "1"; }
            else if let Some(v) = t.strip_prefix("xfs.rw_reflink=") { k.rw_reflink = v == "1"; }
            else if let Some(v) = t.strip_prefix("xfs.rw_data=") { k.rw_data = v == "1"; }
            else if let Some(v) = t.strip_prefix("xfs.rw=") { k.rw = v == "1"; }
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

/// `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` (dashes optional) to its 16 bytes.
fn parse_uuid(s: &str) -> Option<[u8; 16]> {
    let mut out = [0u8; 16];
    let mut n = 0;
    for c in s.bytes().filter(|&c| c != b'-') {
        let d = (c as char).to_digit(16)? as u8;
        if n >= 32 { return None; }
        out[n / 2] |= if n % 2 == 0 { d << 4 } else { d };
        n += 1;
    }
    (n == 32).then_some(out)
}

// ── Block device: reads only, through a metadata cache ──────────────────────────────────────

struct BlockCache {
    tags: Vec<u64>,
    data: Vec<u8>,
    /// Bumped by every `invalidate`: a fill that read the device before a write must not enter the cache after it.
    gen: u64,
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
            cache: Mutex::new(BlockCache { tags: alloc::vec![u64::MAX; slots], data: alloc::vec![0u8; slots * BLOCK], gen: 0 }),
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

    /// Drop the cached copy of every 4 KiB block that bytes `[byte, byte + len)` touch (after a write to them).
    fn invalidate(&self, byte: u64, len: usize) {
        if len == 0 { return; }
        let (first, last) = (byte / BLOCK as u64, (byte + len as u64 - 1) / BLOCK as u64);
        let mut c = self.cache.lock();
        c.gen = c.gen.wrapping_add(1);
        let n = c.tags.len();
        for blk in first..=last {
            let slot = (blk.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 20) as usize % n;
            if c.tags[slot] == blk { c.tags[slot] = u64::MAX; }
            for d in 0..(BLOCK as u64 / 512) { self.vmemo.forget(blk * (BLOCK as u64 / 512) + d); }
        }
    }

    /// Forget every cached metadata block (drop_caches).
    fn drop_cache(&self) -> usize { let mut n = 0; for t in self.cache.lock().tags.iter_mut() { if *t != u64::MAX { n += 1; } *t = u64::MAX; } n }

    /// One 4 KiB block through the cache, copied to `out`.
    fn block(&self, blk: u64, in_off: usize, out: &mut [u8]) -> Result<()> {
        let gen = {
            let c = self.cache.lock();
            let slot = (blk.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 20) as usize % c.tags.len();
            if c.tags[slot] == blk {
                out.copy_from_slice(&c.data[slot * BLOCK + in_off..slot * BLOCK + in_off + out.len()]);
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            c.gen
        };
        // A read of less than a block is an inode (or an AG header): the blocks around it hold the inodes that were made with it,
        // and whoever reads one mostly reads the others next (ls -l, find). Linux reads its inodes in clusters of this size too.
        // One request brings all of them.
        if out.len() < BLOCK && self.cluster(blk, in_off, out, gen) { return Ok(()); }
        let mut tmp = alloc::vec![0u8; BLOCK];
        self.raw_ov(blk * BLOCK as u64, &mut tmp)?;
        self.misses.fetch_add(1, Ordering::Relaxed);
        out.copy_from_slice(&tmp[in_off..in_off + out.len()]);
        self.keep(blk, &tmp, gen);
        Ok(())
    }

    /// Read the aligned [`CLUSTER`] around `blk` with one request, answer `out` from it and keep its blocks. False: not possible
    /// (no memory, the end of the device, a bad sector next door), the caller reads the one block.
    fn cluster(&self, blk: u64, in_off: usize, out: &mut [u8], gen: u64) -> bool {
        let first = blk - blk % CLUSTER as u64;
        let mut tmp: Vec<u8> = Vec::new();
        if tmp.try_reserve_exact(CLUSTER * BLOCK).is_err() { return false; }
        tmp.resize(CLUSTER * BLOCK, 0);
        if self.raw_ov(first * BLOCK as u64, &mut tmp).is_err() { return false; }
        self.misses.fetch_add(1, Ordering::Relaxed);
        let at = (blk - first) as usize * BLOCK + in_off;
        out.copy_from_slice(&tmp[at..at + out.len()]);
        for (i, b) in tmp.chunks_exact(BLOCK).enumerate() { self.keep(first + i as u64, b, gen); }
        true
    }

    /// Put a block that was read while the cache was at `gen` into it.
    fn keep(&self, blk: u64, data: &[u8], gen: u64) {
        let mut c = self.cache.lock();
        // the device was written meanwhile: these bytes may be the old ones, so they are not kept
        if c.gen != gen { return; }
        let slot = (blk.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 20) as usize % c.tags.len();
        if c.tags[slot] == blk { return; }
        c.data[slot * BLOCK..(slot + 1) * BLOCK].copy_from_slice(data);
        let old = core::mem::replace(&mut c.tags[slot], blk);
        drop(c);
        if old != u64::MAX {
            // The evicted block's daddrs (8 sectors) must not stay "verified": a reused daddr could inherit the mark.
            for d in 0..(BLOCK as u64 / 512) { self.vmemo.forget(old * (BLOCK as u64 / 512) + d); }
        }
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
        // Larger or block-crossing reads (big dir blocks) go straight to the device.
        self.raw_ov(byte, buf)
    }
    // (the page cache keeps it)
    fn read_data(&self, daddr: u64, buf: &mut [u8]) -> Result<()> { self.raw_ov(daddr * 512, buf) }
}

/// The block device handle the reader and (on a read-write mount) the log writer share.
#[derive(Clone)]
pub struct SharedBlk(Arc<RoBlk>);

impl SharedBlk {
    fn new(dev: usize, cache_mb: u32, overlay: BTreeMap<u64, Box<[u8; 512]>>) -> SharedBlk { SharedBlk(Arc::new(RoBlk::new(dev, cache_mb, overlay))) }
}
impl core::ops::Deref for SharedBlk {
    type Target = RoBlk;
    fn deref(&self) -> &RoBlk { &self.0 }
}
impl BlockDev for SharedBlk {
    fn vmemo(&self) -> Option<&xfs_core::read::VMemo> { BlockDev::vmemo(&*self.0) }
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()> { BlockDev::read(&*self.0, daddr, buf) }
    fn read_data(&self, daddr: u64, buf: &mut [u8]) -> Result<()> { BlockDev::read_data(&*self.0, daddr, buf) }
}
impl xfs_log::BlockDev for SharedBlk {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> xfs_log::Result<()> { xfs_log::BlockDev::read(&*self.0, daddr, buf) }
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
    fs: Fs<SharedBlk>,
    /// The read-write state (`xfs.rw=1` and the gate passed); `None`: a read-only mount.
    rw: Option<rw::Rw>,
    /// Verified inodes (read-only volume: an inode never changes under us). Bounded; dropped by `drop_caches`.
    icache: Mutex<BTreeMap<u64, Arc<Inode>>>,
    /// Inode-btree chunk records by `ino >> 6` (a read-only mount only: a read-write one asks the log writer).
    chunks: Mutex<BTreeMap<u64, xfs_core::btree::InobtRec>>,
}

/// Inodes (and inode-chunk records) kept per mount, about 1 KiB per inode. When a map reaches this size it is
/// emptied as a whole (no LRU); the old map is dropped after the lock is released.
const ICACHE_MAX: usize = 8192;

impl XMount {
    fn iget(&self, ino: u64) -> core::result::Result<Arc<Inode>, i32> {
        if let Some(ip) = self.icache.lock().get(&ino) { return Ok(ip.clone()); }
        if let Some(rw) = &self.rw {
            // Read-write mount: the home copy of an inode (and of the inode btree) can be older than the log's, so a miss reads the
            // inode as the log writer sees it, and inserts the snapshot BEFORE it lets the mutex go: a change drops or replaces the
            // snapshot under the same mutex, so a stale copy can never land after it. The number came from a directory; one from
            // outside (a file handle) is checked against the inode btree first (`SuperOps::iget`).
            if self.fs.sb.agcount == 0 { return Err(EUCLEAN); }
            return rw.read(|xl| names::view(self, xl, ino));
        }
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
        self.cache_put(ino, ip.clone());
        Ok(ip)
    }
    /// Insert a snapshot (the cache is emptied as a whole when it is full; the old map is dropped after the lock).
    fn cache_put(&self, ino: u64, ip: Arc<Inode>) {
        let mut g = self.icache.lock();
        let old = if g.len() >= ICACHE_MAX { core::mem::take(&mut *g) } else { BTreeMap::new() };
        g.insert(ino, ip);
        drop(g);
        drop(old);
    }
    /// Drop the snapshot of one inode: the next reader takes it from the log writer.
    pub(crate) fn cache_forget(&self, ino: u64) {
        let old = self.icache.lock().remove(&ino);
        drop(old);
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
        if let Some(rw) = &self.rw { rw::end(rw); }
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
        Error::NoMemory => ENOMEM,
        Error::Short | Error::BadMagic | Error::BadCrc | Error::BadUuid | Error::BadLocation
        | Error::BadOwner | Error::BadField(_) => EUCLEAN,
        Error::UnknownIncompat(_) | Error::UnknownLogIncompat(_) | Error::Unsupported(_) => EINVAL,
    }
}

/// Does block device `dev_idx` hold an XFS volume (superblock magic)?
pub fn probe(dev_idx: usize) -> bool { kenv::blk_has_xfs(dev_idx) }

/// A mounted volume and what the generic serve-mount must do for it.
pub struct Mounted {
    pub fs: Arc<dyn fscore::Fs>,
    /// The mount is read-only (the caller's `MS_RDONLY`, or `xfs.mountro`).
    pub ro: bool,
    /// The filesystem owns the device's write fence (a read-write mount): the serve-mount must not raise or lift one.
    pub owns_fence: bool,
}

/// The `xfs` file-system type, read-only form (the loadable module and old callers): see [`get_tree_ex`].
pub fn get_tree(dev_idx: usize, read_only: bool, knobs: Knobs) -> core::result::Result<Arc<dyn fscore::Fs>, i32> {
    get_tree_ex(dev_idx, read_only, knobs).map(|m| m.fs)
}

/// The `xfs` file-system type: open the volume on block device `dev_idx` and return it
/// as an `fscore` filesystem; the generic serve-mount (kernel `fstype`) does the port, the
/// `Serve`, the write fence (unless the mount owns it), the mount-table entry and the fast path (and the page cache: `FsFeatures::PCREAD`).
/// `read_only` is the caller's `MS_RDONLY`: without it the mount
/// is refused (EROFS) unless `knobs.mountro`, or unless `xfs.rw=1` and the volume passes the read-write gate. Err = negative errno.
pub fn get_tree_ex(dev_idx: usize, read_only: bool, knobs: Knobs) -> core::result::Result<Mounted, i32> {
    if !read_only && knobs.rw && !knobs.mountro && !knobs.norecovery {
        return get_tree_rw(dev_idx, knobs);
    }
    if !read_only && !knobs.mountro { return Err(EROFS); }
    let fs = match Fs::open(SharedBlk::new(dev_idx, knobs.cache_mb, BTreeMap::new())) {
        Ok(f) => f,
        Err(e) => { kenv::log("[XFS] mount refused: superblock/feature gate\n"); return Err(errno_of(e)); }
    };
    ro_tree(fs, dev_idx, knobs).map(|fs| Mounted { fs, ro: true, owns_fence: false })
}

/// Read-write mount: fence first, then the gate, then the log writer. A refusal never writes a byte and answers EROFS
/// (the caller asked for read-write and `xfs.mountro` is off: what it got before this feature).
fn get_tree_rw(dev_idx: usize, knobs: Knobs) -> core::result::Result<Mounted, i32> {
    if !kenv::blk_writable(dev_idx) {
        kenv::log("[XFS] read-write mount refused: the device is read-only (driver or blk.rw= policy)\n");
        return Err(EROFS);
    }
    // The owned fence goes up before the gate reads anything: from here on nobody else can change the volume. It is
    // lifted by `Drop` of the log writer (or of this token) on every path below that does not end in a mount.
    // The reserve for the allocations made under the transaction mutex (design orch/designs/xfslog-mem.md): no memory, no mount.
    let Some(pool) = kenv::nopool_new(rw::POOL_BLOCKS) else {
        kenv::log("[XFS] read-write mount refused: no memory for the transaction reserve\n");
        return Err(ENOMEM);
    };
    let Some(names) = names::Names::new() else {
        kenv::log("[XFS] read-write mount refused: no memory for the directory cache\n");
        return Err(ENOMEM);
    };
    let owner = Arc::new(kenv::fence_owned(dev_idx));
    let blk = SharedBlk::new(dev_idx, knobs.cache_mb, BTreeMap::new());
    // A dirty log is only looked at here. It is recovered when nothing speaks against the mount any more.
    let allow = xfs_log::rwgate::Allow { parent: knobs.rw_parent, reflink: knobs.reflink() };
    let gate = if knobs.rw_recover {
        match xfs_log::recover::plan_with(&blk, &xfs_log::Limits::for_free_memory(kenv::free_bytes()), allow) {
            Ok(Some(p)) => Ok((p.sb.clone(), Some(p))),
            Ok(None) => xfs_log::rwgate::rw_gate_with(&blk, allow).map(|sb| (sb, None)),
            Err(r) => Err(r),
        }
    } else { xfs_log::rwgate::rw_gate_with(&blk, allow).map(|sb| (sb, None)) };
    let (sb, plan) = match gate {
        Ok(g) => g,
        Err(r) => { kenv::log(&r.message()); kenv::log("\n"); kenv::fence_release(&owner); return Err(EROFS); }
    };
    if !knobs.rw_uuid[..knobs.n_rw_uuid as usize].iter().any(|u| *u == sb.uuid) {
        kenv::log("[XFS] read-write mount refused: the volume UUID is not listed in xfs.rw_uuid=\n");
        kenv::fence_release(&owner);
        return Err(EROFS);
    }
    // on error the log writer is dropped with the fence
    let kdev = rw::KDev::new(blk.clone(), dev_idx, owner);
    let mut xl = match plan {
        None => match XLog::open(kdev, sb) {
            Ok(x) => x,
            Err(_) => { kenv::log("[XFS] read-write mount refused: the log cannot be opened for writing\n"); return Err(EROFS); }
        },
        Some(p) => {
            // (a task killed half way would leave the rest to the next mount, which is allowed but not what was asked for)
            let _whole = kenv::Finish::new();
            match p.run(kdev) {
                Ok((x, d)) => {
                    kenv::log("[XFS] dirty log recovered: ");
                    kenv::log_dec(d.transactions as u64);
                    kenv::log(" transactions, ");
                    kenv::log_dec(d.sectors as u64);
                    kenv::log(" sectors, ");
                    kenv::log_dec(d.intents as u64);
                    kenv::log(" unfinished operations, ");
                    kenv::log_dec(d.unlinked as u64);
                    kenv::log(" unlinked inodes\n");
                    x
                }
                Err(_) => { kenv::log("[XFS] read-write mount refused: the recovery of the log failed, the volume is as recoverable as before\n"); return Err(EROFS); }
            }
        }
    };
    xl.parent = knobs.rw_parent;
    let fs = match Fs::open(blk) {
        Ok(f) => f,
        Err(e) => { kenv::log("[XFS] read-write mount refused: superblock/feature gate\n"); return Err(errno_of(e)); }
    };
    // Files that were open (O_TMPFILE, unlinked) when the machine stopped: free them before any file is open. The gate
    // refuses a clean volume with a used unlinked bucket and a recovery has freed them, so this finds nothing.
    if xfs_log::ops_ns::reclaim_unlinked(&mut xl).is_err() || xl.is_shutdown() {
        kenv::log("[XFS] read-write mount refused: the unlinked lists cannot be processed\n");
        return Err(EROFS);
    }
    // Blocks that a stopped mount had set aside for copies. Also with a clean log: a recovery that was cut late leaves them.
    if knobs.reflink() {
        match xfs_log::reflink::free_staging(&mut xl) {
            Ok(n) if !xl.is_shutdown() => if n > 0 { kenv::log("[XFS] "); kenv::log_dec(n as u64); kenv::log(" extents set aside for copies given back\n"); },
            _ => { kenv::log("[XFS] read-write mount refused: the blocks set aside for copies cannot be given back\n"); return Err(EROFS); }
        }
    }
    let data = if knobs.rw_data {
        let Some(d) = data::Data::new(&xl, knobs.reflink()) else {
            kenv::log("[XFS] read-write mount refused: no memory for the write-back buffer\n");
            return Err(ENOMEM);
        };
        Some(d)
    } else { None };
    let m = Arc::new(XMount { fs, rw: Some(rw::Rw::new(xl, pool, names, data)), icache: Mutex::new(BTreeMap::new()), chunks: Mutex::new(BTreeMap::new()) });
    kenv::log("[XFS] mounted READ-WRITE (xfs.rw=1), ");
    kenv::log_dec(m.fs.sb.agcount as u64);
    kenv::log(if knobs.rw_data { " AGs, owned write fence up, file data writable (xfs.rw_data=1)\n" } else { " AGs, owned write fence up\n" });
    if knobs.reflink() { kenv::log("[XFS] files may share blocks (xfs.rw_reflink=1)\n"); }
    else if knobs.rw_reflink { kenv::log("[XFS] xfs.rw_reflink=1 has no effect without xfs.rw_data=1\n"); }
    Ok(Mounted { fs: Arc::new(fsimpl::XfsFs::new(&m)), ro: false, owns_fence: true })
}

/// The read-only tail of a mount (log state, in-memory replay).
fn ro_tree(fs: Fs<SharedBlk>, dev_idx: usize, knobs: Knobs) -> core::result::Result<Arc<dyn fscore::Fs>, i32> {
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
        match Fs::open(SharedBlk::new(dev_idx, knobs.cache_mb, rec.sectors)) {
            Ok(f) => f,
            Err(e) => { kenv::log("[XFS] mount refused: superblock/feature gate after replay\n"); return Err(errno_of(e)); }
        }
    } else {
        if dirty { kenv::log("[XFS] dirty log: reading the on-disk state as it lies (norecovery)\n"); }
        fs
    };
    let m = Arc::new(XMount { fs, rw: None, icache: Mutex::new(BTreeMap::new()), chunks: Mutex::new(BTreeMap::new()) });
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
