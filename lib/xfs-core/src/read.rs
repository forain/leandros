//! Read path: inode lookup (with sparse inode chunk awareness), extent maps (extents and btree
//! forms, 16 or 48 bit counts), file data, the four directory forms, symlinks, the extended
//! attribute forms (shortform, leaf, da-btree node, with the extent map itself in extents or
//! btree format) and parent pointers.
//!
//! Written from the public format book and from behaviour observed on images; no Linux or
//! xfsprogs source was consulted. Nothing here ever writes: the device trait has no write.
//!
//! Limits (refused with `Error::Unsupported`, never guessed): directories with
//! `dirblklog > 0` (multi-block directory blocks) outside shortform; attr/dir blocks that are
//! not exactly one filesystem block.

use alloc::vec;
use alloc::vec::Vec;

use crate::ag::Agi;
use crate::attr::*;
use crate::btree::*;
use crate::dir::*;
use crate::error::{Error, Result};
use crate::feature::Features;
use crate::inode::*;
use crate::sb::Superblock;
use crate::util::*;

/// Read-only block device. `daddr` is in 512 byte units, `buf.len()` a multiple of 512.
pub trait BlockDev {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()>;
    /// As `read`, for the content of a regular file: whoever asks keeps it, so a device with a block cache need not.
    fn read_data(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        self.read(daddr, buf)
    }
    /// A device with its own block cache returns the verify memo here, so that evicting a block can `forget` it
    /// (a reused daddr never inherits a stale "verified" mark). `None`: the `Fs` keeps its own memo.
    fn vmemo(&self) -> Option<&VMemo> {
        None
    }
}

/// Directory-block verify memo (by daddr + 1), direct-mapped; see [`Fs::forget_verified`].
pub struct VMemo {
    slots: [core::sync::atomic::AtomicU64; VMEMO],
}

impl Default for VMemo {
    fn default() -> Self {
        Self::new()
    }
}

impl VMemo {
    pub fn new() -> VMemo {
        VMemo { slots: core::array::from_fn(|_| core::sync::atomic::AtomicU64::new(0)) }
    }
    fn vslot(daddr: u64) -> usize {
        (daddr.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40) as usize % VMEMO
    }
    pub fn trust(&self, daddr: u64) -> bool {
        self.slots[Self::vslot(daddr)].load(core::sync::atomic::Ordering::Relaxed) == daddr + 1
    }
    /// Store only when not already set: avoids cache-line bouncing between threads on the hot path.
    pub fn mark(&self, daddr: u64) {
        let a = &self.slots[Self::vslot(daddr)];
        if a.load(core::sync::atomic::Ordering::Relaxed) != daddr + 1 {
            a.store(daddr + 1, core::sync::atomic::Ordering::Relaxed);
        }
    }
    /// Clear the mark of `daddr` (its cached block was evicted).
    pub fn forget(&self, daddr: u64) {
        let a = &self.slots[Self::vslot(daddr)];
        if a.load(core::sync::atomic::Ordering::Relaxed) == daddr + 1 {
            a.store(0, core::sync::atomic::Ordering::Relaxed);
        }
    }
    pub fn clear(&self) {
        for a in &self.slots {
            a.store(0, core::sync::atomic::Ordering::Relaxed);
        }
    }
}

impl<T: BlockDev + ?Sized> BlockDev for &T {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        (**self).read(daddr, buf)
    }
    fn read_data(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        (**self).read_data(daddr, buf)
    }
    fn vmemo(&self) -> Option<&VMemo> {
        (**self).vmemo()
    }
}

/// A verified inode: decoded core plus the raw inode bytes (the forks live in them).
#[derive(Debug, Clone)]
pub struct Inode {
    pub ino: u64,
    pub d: Dinode,
    raw: Vec<u8>,
}

impl Inode {
    /// An inode from the write side's in-core copy (`XLog::inode_view`: disk form, checksum not refreshed until it is
    /// written): the checksum is recomputed on the copy first, then the usual verification runs.
    pub fn from_view(sb: &Superblock, ino: u64, mut raw: Vec<u8>) -> Result<Inode> {
        if raw.len() >= crate::inode::DINODE_CRC_OFF + 4 && raw.len() >= sb.inodesize as usize {
            crate::crc::update_cksum(&mut raw[..sb.inodesize as usize], crate::inode::DINODE_CRC_OFF);
        }
        let d = Dinode::parse(sb, ino, &raw)?;
        Ok(Inode { ino, d, raw })
    }
    pub fn data_fork(&self, sb: &Superblock) -> &[u8] {
        self.d.data_fork(sb, &self.raw)
    }
    pub fn attr_fork(&self, sb: &Superblock) -> &[u8] {
        self.d.attr_fork(sb, &self.raw)
    }
    /// Device number (major, minor) of a character/block special file.
    pub fn rdev(&self, sb: &Superblock) -> (u32, u32) {
        self.d.dev(self.data_fork(sb))
    }
}

/// Mapped extents of one inode fork, sorted by logical block, non overlapping.
#[derive(Debug, Clone, Default)]
pub struct ExtentMap {
    pub recs: Vec<BmbtRec>,
    /// Blocks used by the bmbt itself (btree format only), for di_nblocks accounting.
    pub bmbt_blocks: u64,
}

impl ExtentMap {
    /// The extent containing logical block `lblk`.
    pub fn find(&self, lblk: u64) -> Option<&BmbtRec> {
        let i = self.recs.partition_point(|r| r.startoff + r.blockcount as u64 <= lblk);
        self.recs.get(i).filter(|r| r.startoff <= lblk)
    }
    /// Blocks mapped by the extents (data blocks only).
    pub fn mapped_blocks(&self) -> u64 {
        self.recs.iter().map(|r| r.blockcount as u64).sum()
    }
}

/// An owned directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEnt {
    pub name: Vec<u8>,
    pub ino: u64,
    pub ftype: u8,
}

/// An owned extended attribute (remote values resolved).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttrEnt {
    pub name: Vec<u8>,
    pub value: Vec<u8>,
    pub flags: u8,
}

/// A parent pointer: the directory entry `name` in directory `parent` (generation `gen`) names
/// this inode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParentPtr {
    pub parent: u64,
    pub gen: u32,
    pub name: Vec<u8>,
}

const NS_MASK: u8 = ATTR_ROOT | ATTR_SECURE | ATTR_PARENT;
const MAX_SYMLINK: u64 = 1024;
/// Longest value of an extended attribute.
const MAX_ATTR_VALUE: u32 = 65536;
/// Most levels an inode btree can have (with any block size less than this).
const MAX_INOBT_LEVEL: u32 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirForm {
    Shortform,
    Block,
    Leaf,
    Node,
}

pub struct Fs<D: BlockDev> {
    dev: D,
    pub sb: Superblock,
    pub feat: Features,
    /// Directory blocks (by daddr + 1) whose CRC already verified: a read-only volume's block does not change under
    /// us, so the lookup path does not checksum the same 4 KiB block again. Direct-mapped; `forget_verified` clears it.
    vmemo: VMemo,
}
const VMEMO: usize = 512;

fn corrupt(what: &'static str) -> Error {
    Error::BadField(what)
}

fn zeroed(n: usize) -> Result<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| Error::NoMemory)?;
    v.resize(n, 0);
    Ok(v)
}

fn bytes(b: &[u8]) -> Result<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(b.len()).map_err(|_| Error::NoMemory)?;
    v.extend_from_slice(b);
    Ok(v)
}

fn push<T>(v: &mut Vec<T>, x: T) -> Result<()> {
    v.try_reserve(1).map_err(|_| Error::NoMemory)?;
    v.push(x);
    Ok(())
}

/// A walk from leaf to leaf along the forward links of a hash tree. Every block has to name the one before it, so no block can
/// come twice except the first one, and that one is refused: the walk ends, whatever the links say.
struct Chain {
    start: u64,
    at: u64,
    prev: Option<u64>,
}

impl Chain {
    fn new(at: u64) -> Chain {
        Chain { start: at, at, prev: None }
    }
    /// The block at `at` was read.
    fn check(&self, info: &Da3Info) -> Result<()> {
        if self.prev.is_some_and(|p| p != info.back as u64) {
            return Err(corrupt("leaf sibling link"));
        }
        Ok(())
    }
    /// Go on to the block after it (not 0, the end).
    fn step(&mut self, info: &Da3Info) -> Result<()> {
        let next = info.forw as u64;
        if next == self.start || next == self.at {
            return Err(corrupt("leaf chain is a loop"));
        }
        self.prev = Some(self.at);
        self.at = next;
        Ok(())
    }
}

impl<D: BlockDev> Fs<D> {
    /// Read and gate the superblock. Any filesystem the feature gate refuses is refused here.
    pub fn open(dev: D) -> Result<Fs<D>> {
        let mut b = zeroed(4096)?;
        dev.read(0, &mut b)?;
        let (sb, feat) = Superblock::open(&b)?;
        Ok(Fs { dev, sb, feat, vmemo: VMemo::new() })
    }

    fn memo(&self) -> &VMemo {
        self.dev.vmemo().unwrap_or(&self.vmemo)
    }
    fn vtrust(&self, daddr: u64) -> bool {
        self.memo().trust(daddr)
    }
    fn vmark(&self, daddr: u64) {
        self.memo().mark(daddr)
    }
    /// Forget which blocks verified (after the caller dropped its block cache: the next read checksums again).
    pub fn forget_verified(&self) {
        self.vmemo.clear();
        if let Some(m) = self.dev.vmemo() {
            m.clear();
        }
    }
    pub fn dev(&self) -> &D {
        &self.dev
    }

    // ---------------- raw access ----------------

    /// Read `out.len()` bytes at byte offset `byte` (any alignment).
    pub fn read_bytes(&self, byte: u64, out: &mut [u8]) -> Result<()> {
        self.bytes(byte, out, |d, b| self.dev.read(d, b))
    }

    fn bytes(&self, byte: u64, out: &mut [u8], read: impl Fn(u64, &mut [u8]) -> Result<()>) -> Result<()> {
        let start = byte & !511;
        let end = (byte + out.len() as u64 + 511) & !511;
        if start == byte && end - start == out.len() as u64 {
            return read(start >> 9, out);
        }
        let mut tmp = zeroed((end - start) as usize)?;
        read(start >> 9, &mut tmp)?;
        let o = (byte - start) as usize;
        out.copy_from_slice(&tmp[o..o + out.len()]);
        Ok(())
    }

    fn check_fsb(&self, fsb: u64, nblk: u64) -> Result<()> {
        // (all bits of the AG number: `fsb_agno` keeps 32)
        let ag = self.sb.fsb_agno(fsb);
        let bno = self.sb.fsb_agbno(fsb) as u64;
        if fsb >> self.sb.agblklog >= self.sb.agcount as u64 || bno + nblk > self.sb.ag_blocks(ag) as u64 {
            return Err(corrupt("block number out of range"));
        }
        Ok(())
    }

    /// Read `nblk` filesystem blocks starting at `fsb`; returns (daddr, bytes).
    pub fn read_fsb(&self, fsb: u64, nblk: u32) -> Result<(u64, Vec<u8>)> {
        self.check_fsb(fsb, nblk as u64)?;
        let daddr = self.sb.fsb_daddr(fsb);
        let mut buf = zeroed(nblk as usize * self.sb.blocksize as usize)?;
        self.dev.read(daddr, &mut buf)?;
        Ok((daddr, buf))
    }

    fn read_ag_block(&self, agno: u32, agbno: u32) -> Result<(u64, Vec<u8>)> {
        if agno >= self.sb.agcount || agbno >= self.sb.ag_blocks(agno) {
            return Err(corrupt("ag block out of range"));
        }
        let daddr = self.sb.agb_daddr(agno, agbno);
        let mut buf = zeroed(self.sb.blocksize as usize)?;
        self.dev.read(daddr, &mut buf)?;
        Ok((daddr, buf))
    }

    pub fn read_agi(&self, agno: u32) -> Result<Agi> {
        if agno >= self.sb.agcount {
            return Err(corrupt("agno"));
        }
        let mut b = zeroed(self.sb.sectsize as usize)?;
        self.dev.read(self.sb.ag_sector_byte(agno, 2) >> 9, &mut b)?;
        Agi::parse(&self.sb, agno, &b)
    }

    // ---------------- inodes ----------------

    /// The inobt record covering `ino`, if any (works with sparse chunks: a record's holemask
    /// says which slots exist).
    fn inobt_find(&self, ino: u64) -> Result<Option<InobtRec>> {
        let agno = self.sb.ino_agno(ino);
        let agino = self.sb.ino_agino(ino);
        let agi = self.read_agi(agno)?;
        if agi.level == 0 || agi.root == 0 {
            return Ok(None);
        }
        if agi.level > MAX_INOBT_LEVEL {
            return Err(corrupt("agi_level"));
        }
        let mut bno = agi.root;
        let mut level = agi.level;
        loop {
            let (_, buf) = self.read_ag_block(agno, bno)?;
            let b = SBlock::parse(&self.sb, BtKind::Ino, agno, bno, &buf)?;
            if b.hdr.level as u32 != level - 1 {
                return Err(corrupt("inobt level"));
            }
            let n = b.numrecs();
            if b.is_leaf() {
                // last record with startino <= agino
                let (mut lo, mut hi) = (0usize, n);
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    if b.inobt_rec(mid).startino <= agino {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                if lo == 0 {
                    return Ok(None);
                }
                let r = b.inobt_rec(lo - 1);
                return Ok((agino < r.startino + 64).then_some(r));
            }
            let (mut lo, mut hi) = (0usize, n);
            while lo < hi {
                let mid = (lo + hi) / 2;
                if be32(b.node_key(mid), 0) <= agino {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            if lo == 0 {
                return Ok(None);
            }
            bno = b.node_ptr(lo - 1);
            level -= 1;
        }
    }

    /// True when `ino` is an allocated inode: inside its chunk, not a hole of a sparse chunk,
    /// not on the chunk's free list.
    pub fn inode_allocated(&self, ino: u64) -> Result<bool> {
        let agno = self.sb.ino_agno(ino);
        if agno >= self.sb.agcount || self.sb.ino_agbno(ino) >= self.sb.ag_blocks(agno) {
            return Ok(false);
        }
        match self.inobt_find(ino)? {
            None => Ok(false),
            Some(r) => {
                let slot = self.sb.ino_agino(ino) - r.startino;
                Ok(r.slot_present(slot) && !r.slot_free(slot))
            }
        }
    }

    /// The inode-btree chunk record covering `ino` (None: no such chunk or number out of range). A caller that
    /// caches it (a chunk covers 64 inodes) checks allocation with `InobtRec::slot_present` / `slot_free` on
    /// `sb.ino_agino(ino) - rec.startino`, then reads with `iget_unchecked`.
    pub fn inode_chunk(&self, ino: u64) -> Result<Option<InobtRec>> {
        let agno = self.sb.ino_agno(ino);
        if agno >= self.sb.agcount || self.sb.ino_agbno(ino) >= self.sb.ag_blocks(agno) {
            return Ok(None);
        }
        self.inobt_find(ino)
    }

    /// Read and verify an allocated inode. `Error::BadField("inode not allocated")` for holes
    /// of sparse chunks, free slots and numbers outside the filesystem.
    pub fn iget(&self, ino: u64) -> Result<Inode> {
        if !self.inode_allocated(ino)? {
            return Err(corrupt("inode not allocated"));
        }
        self.iget_unchecked(ino)
    }

    /// Read and verify an inode without consulting the inode btree (for tools).
    pub fn iget_unchecked(&self, ino: u64) -> Result<Inode> {
        let (ag, bno, off) = inode_location(&self.sb, ino);
        if ag >= self.sb.agcount || bno >= self.sb.ag_blocks(ag) {
            return Err(corrupt("inode number out of range"));
        }
        let mut raw = zeroed(self.sb.inodesize as usize)?;
        self.read_bytes(self.sb.agb_byte(ag, bno) + off as u64, &mut raw)?;
        let d = Dinode::parse(&self.sb, ino, &raw)?;
        Ok(Inode { ino, d, raw })
    }

    /// Every allocated inode number of AG `agno` in ascending order, from the inode btree.
    pub fn allocated_inodes(&self, agno: u32) -> Result<Vec<u64>> {
        let agi = self.read_agi(agno)?;
        let mut out = vec![];
        if agi.level == 0 || agi.root == 0 {
            return Ok(out);
        }
        if agi.level > MAX_INOBT_LEVEL {
            return Err(corrupt("agi_level"));
        }
        self.inobt_collect(agno, agi.root, agi.level, &mut out)?;
        Ok(out)
    }

    fn inobt_collect(&self, agno: u32, bno: u32, level: u32, out: &mut Vec<u64>) -> Result<()> {
        let (_, buf) = self.read_ag_block(agno, bno)?;
        let b = SBlock::parse(&self.sb, BtKind::Ino, agno, bno, &buf)?;
        if b.hdr.level as u32 != level - 1 {
            return Err(corrupt("inobt level"));
        }
        if b.is_leaf() {
            for i in 0..b.numrecs() {
                let r = b.inobt_rec(i);
                for s in 0..64 {
                    if r.slot_present(s) && !r.slot_free(s) {
                        let ino = self.sb.make_ino(agno, r.startino.wrapping_add(s));
                        if out.last().is_some_and(|&l| l >= ino) {
                            return Err(corrupt("inobt order"));
                        }
                        push(out, ino)?;
                    }
                }
            }
        } else {
            for i in 0..b.numrecs() {
                self.inobt_collect(agno, b.node_ptr(i), level - 1, out)?;
            }
        }
        Ok(())
    }

    // ---------------- extent maps ----------------

    /// Extent map of the data (`attr` false) or attribute fork. Local-format forks have no
    /// extents (empty map); device/uuid formats are an error.
    pub fn fork_map(&self, ip: &Inode, attr: bool) -> Result<ExtentMap> {
        let (fmt, n, fork) = if attr {
            (ip.d.aformat, ip.d.anextents as u64, ip.attr_fork(&self.sb))
        } else {
            (ip.d.format, ip.d.nextents, ip.data_fork(&self.sb))
        };
        let mut m = ExtentMap::default();
        match fmt {
            FMT_LOCAL => return Ok(m),
            FMT_EXTENTS => {
                if n > (fork.len() / BMBT_REC_SIZE) as u64 {
                    return Err(corrupt("extent count exceeds fork"));
                }
                for r in extent_list(fork, n as usize) {
                    self.add_extent(&mut m, r)?;
                }
            }
            FMT_BTREE => {
                let root = BmdrRoot::parse(fork)?;
                if root.level > bmbt_max_level(self.sb.blocksize) {
                    return Err(corrupt("bmbt depth"));
                }
                for i in 0..root.numrecs as usize {
                    self.walk_bmbt(ip.ino, root.ptr(i), root.level - 1, n, &mut m)?;
                }
                if m.recs.len() as u64 != n {
                    return Err(corrupt("bmbt extent count"));
                }
            }
            _ => return Err(corrupt("fork format")),
        }
        Ok(m)
    }

    /// Append the next extent: not empty, behind the one before, inside the file offset space and inside one AG.
    fn add_extent(&self, m: &mut ExtentMap, r: BmbtRec) -> Result<()> {
        let next = m.recs.last().map_or(0, |l| l.startoff + l.blockcount as u64);
        if r.blockcount == 0 || r.startoff < next {
            return Err(corrupt("extent order"));
        }
        if r.startoff + r.blockcount as u64 > MAX_FILE_BLOCKS {
            return Err(corrupt("extent beyond the largest file"));
        }
        self.check_fsb(r.startblock, r.blockcount as u64)?;
        push(&mut m.recs, r)
    }

    /// The extents below block `fsb`, `n` in the whole tree at most. The depth is limited by the root's check and every block
    /// has to add extents in rising order, so a block that is reached twice ends the walk.
    fn walk_bmbt(&self, owner: u64, fsb: u64, level: u16, n: u64, m: &mut ExtentMap) -> Result<()> {
        let (daddr, buf) = self.read_fsb(fsb, 1)?;
        let b = BmbtBlock::parse(&self.sb, daddr, owner, &buf)?;
        if b.hdr.level != level {
            return Err(corrupt("bmbt level"));
        }
        if b.numrecs() == 0 {
            return Err(corrupt("empty bmbt block"));
        }
        m.bmbt_blocks += 1;
        if b.is_leaf() {
            if m.recs.len() as u64 + b.numrecs() as u64 > n {
                return Err(corrupt("bmbt extent count"));
            }
            for i in 0..b.numrecs() {
                self.add_extent(m, b.rec(i))?;
            }
        } else {
            for i in 0..b.numrecs() {
                self.walk_bmbt(owner, b.node_ptr(i), level - 1, n, m)?;
            }
        }
        Ok(())
    }

    /// One filesystem block of a fork at logical block `lblk`; `None` for a hole.
    fn fork_block(&self, owner: u64, m: &ExtentMap, lblk: u64) -> Result<Option<(u64, Vec<u8>)>> {
        match m.find(lblk) {
            None => Ok(None),
            Some(e) => self.read_fsb(e.startblock + (lblk - e.startoff), 1).map(Some),
        }
        .map(|o| {
            let _ = owner;
            o
        })
    }

    // ---------------- file data ----------------

    /// Read file data at `off` into `buf`; returns the bytes read (short at end of file).
    /// Holes and unwritten extents read as zeros.
    pub fn read_file(&self, ip: &Inode, off: u64, buf: &mut [u8]) -> Result<usize> {
        if ip.d.is_dir() {
            return Err(Error::Unsupported("read of a directory"));
        }
        let size = ip.d.size;
        if off >= size {
            return Ok(0);
        }
        let want = core::cmp::min(buf.len() as u64, size - off) as usize;
        let buf = &mut buf[..want];
        if ip.d.format == FMT_LOCAL {
            let f = ip.data_fork(&self.sb);
            if size as usize > f.len() {
                return Err(corrupt("local file size"));
            }
            buf.copy_from_slice(&f[off as usize..off as usize + want]);
            return Ok(want);
        }
        let m = self.fork_map(ip, false)?;
        self.read_mapped(&m, off, buf)?;
        Ok(want)
    }

    /// Read `buf.len()` bytes of the mapped data at byte offset `off` using `m`.
    pub fn read_mapped(&self, m: &ExtentMap, off: u64, buf: &mut [u8]) -> Result<()> {
        let bs = self.sb.blocksize as u64;
        let mut done = 0usize;
        while done < buf.len() {
            let pos = off + done as u64;
            let lblk = pos / bs;
            let in_blk = pos % bs;
            match m.find(lblk) {
                None => {
                    // hole: zeros up to the next extent (or the end)
                    // (counted from here: a file block times the block size can be more than 64 bits hold)
                    let i = m.recs.partition_point(|r| r.startoff <= lblk);
                    let left = m.recs.get(i).map_or(u64::MAX, |r| (r.startoff - lblk).saturating_mul(bs) - in_blk);
                    let n = core::cmp::min((buf.len() - done) as u64, left) as usize;
                    buf[done..done + n].fill(0);
                    done += n;
                }
                Some(e) => {
                    let left = (e.startoff + e.blockcount as u64 - lblk) * bs - in_blk;
                    let n = core::cmp::min((buf.len() - done) as u64, left) as usize;
                    if e.unwritten {
                        buf[done..done + n].fill(0);
                    } else {
                        let fsb = e.startblock + (lblk - e.startoff);
                        let byte = (self.sb.fsb_daddr(fsb) << 9) + in_blk;
                        self.bytes(byte, &mut buf[done..done + n], |d, b| self.dev.read_data(d, b))?;
                    }
                    done += n;
                }
            }
        }
        Ok(())
    }

    // ---------------- symlinks ----------------

    pub fn readlink(&self, ip: &Inode) -> Result<Vec<u8>> {
        if !ip.d.is_symlink() {
            return Err(Error::Unsupported("not a symlink"));
        }
        let size = ip.d.size;
        if size == 0 || size > MAX_SYMLINK {
            return Err(corrupt("symlink size"));
        }
        if ip.d.format == FMT_LOCAL {
            let f = ip.data_fork(&self.sb);
            if size as usize > f.len() {
                return Err(corrupt("local symlink size"));
            }
            return Ok(f[..size as usize].to_vec());
        }
        let m = self.fork_map(ip, false)?;
        let mut out: Vec<u8> = vec![];
        for e in &m.recs {
            for l in e.startoff..e.startoff + e.blockcount as u64 {
                let (daddr, buf) = self.read_fsb(e.startblock + (l - e.startoff), 1)?;
                let h = RmtHdr::parse(&self.sb, SYMLINK_RMT_MAGIC, daddr, ip.ino, &buf)?;
                let part = h.payload(&buf);
                if h.offset as usize != out.len() || part.is_empty() || out.len() + part.len() > size as usize {
                    return Err(corrupt("symlink block offset"));
                }
                out.try_reserve(part.len()).map_err(|_| Error::NoMemory)?;
                out.extend_from_slice(part);
            }
        }
        if out.len() as u64 != size {
            return Err(corrupt("symlink length"));
        }
        Ok(out)
    }

    // ---------------- directories ----------------

    fn dir_geometry(&self) -> Result<(u64, u64)> {
        if self.sb.dirblklog != 0 {
            return Err(Error::Unsupported("directory block larger than a filesystem block"));
        }
        let bs = self.sb.blocksize as u64;
        Ok((DIR2_LEAF_OFFSET / bs, DIR2_FREE_OFFSET / bs))
    }

    /// Which of the four forms a directory is in.
    pub fn dir_form(&self, dp: &Inode) -> Result<DirForm> {
        if !dp.d.is_dir() {
            return Err(Error::Unsupported("not a directory"));
        }
        if dp.d.format == FMT_LOCAL {
            return Ok(DirForm::Shortform);
        }
        let (leaf_start, _) = self.dir_geometry()?;
        let m = self.fork_map(dp, false)?;
        if m.recs.last().is_none_or(|r| r.startoff < leaf_start && r.startoff + r.blockcount as u64 <= leaf_start) {
            // no leaf area: a single data+leaf block
            return if m.recs.len() == 1 && m.recs[0].startoff == 0 && m.recs[0].blockcount == 1 {
                Ok(DirForm::Block)
            } else if m.recs.is_empty() {
                Err(corrupt("empty directory"))
            } else {
                Err(corrupt("directory without leaf blocks"))
            };
        }
        let (daddr, buf) = self.fork_block(dp.ino, &m, leaf_start)?.ok_or(corrupt("missing dir leaf"))?;
        let t = self.vtrust(daddr);
        let info = Da3Info::parse_t(&self.sb, daddr, dp.ino, &buf, t)?;
        self.vmark(daddr);
        match info.magic {
            DIR3_LEAF1_MAGIC => Ok(DirForm::Leaf),
            DA3_NODE_MAGIC | DIR3_LEAFN_MAGIC => Ok(DirForm::Node),
            _ => Err(corrupt("dir leaf magic")),
        }
    }

    fn own(e: &DirEntry) -> DirEnt {
        DirEnt { name: e.name.to_vec(), ino: e.ino, ftype: e.ftype }
    }

    /// All entries of a directory, "." and ".." included, in directory (offset) order.
    pub fn readdir(&self, dp: &Inode) -> Result<Vec<DirEnt>> {
        let m = self.dir_map(dp)?;
        let mut out = vec![];
        let mut full = Ok(());
        self.readdir_from(dp, &m, 0, |e, _| {
            full = bytes(e.name).and_then(|name| push(&mut out, DirEnt { name, ino: e.ino, ftype: e.ftype }));
            full.is_ok()
        })?;
        full?;
        Ok(out)
    }

    /// The extent map `readdir_from` wants (empty for the shortform). No two of its extents may share a block: a directory
    /// never does, and one block named many times would make a listing as long as the volume's author likes.
    pub fn dir_map(&self, dp: &Inode) -> Result<ExtentMap> {
        if !dp.d.is_dir() {
            return Err(Error::Unsupported("not a directory"));
        }
        if dp.d.format == FMT_LOCAL {
            return Ok(ExtentMap::default());
        }
        self.dir_geometry()?;
        let m = self.fork_map(dp, false)?;
        let mut used: Vec<(u64, u32)> = Vec::new();
        used.try_reserve_exact(m.recs.len()).map_err(|_| Error::NoMemory)?;
        used.extend(m.recs.iter().map(|r| (r.startblock, r.blockcount)));
        used.sort_unstable();
        if used.windows(2).any(|w| w[0].0 + w[0].1 as u64 > w[1].0) {
            return Err(corrupt("directory block mapped twice"));
        }
        Ok(m)
    }

    /// Call `f` for the entries of a directory from the place `from` on (0: from the start), "." and ".." included, in directory
    /// order, with the place behind each; it returns false to stop. A place is never 0 and stays right as long as the
    /// directory does not change. `m` is the directory's `dir_map`. Only one block is held at a time.
    pub fn readdir_from(&self, dp: &Inode, m: &ExtentMap, from: u64, mut f: impl FnMut(&DirEntry, u64) -> bool) -> Result<()> {
        if !dp.d.is_dir() {
            return Err(Error::Unsupported("not a directory"));
        }
        if dp.d.format == FMT_LOCAL {
            // the place is the number of entries before it
            let sf = SfDir::parse(dp.data_fork(&self.sb), dp.d.size, self.feat.ftype)?;
            let dot = |name, ino| Ok(DirEntry { ino, name, ftype: FT_DIR, offset: 0 });
            let dots = [dot(&b"."[..], dp.ino), dot(&b".."[..], sf.parent)];
            for (i, e) in dots.into_iter().chain(sf.iter()).enumerate() {
                let e = e?;
                if i as u64 >= from && !f(&e, i as u64 + 1) {
                    break;
                }
            }
            return Ok(());
        }
        // the place is the offset in the directory / 8
        let (leaf_start, _) = self.dir_geometry()?;
        let per = self.sb.blocksize as u64 / 8;
        let first = from / per;
        let i = m.recs.partition_point(|r| r.startoff + r.blockcount as u64 <= first);
        for e in m.recs.iter().skip(i).take_while(|e| e.startoff < leaf_start) {
            for l in e.startoff.max(first)..(e.startoff + e.blockcount as u64).min(leaf_start) {
                let (daddr, buf) = self.read_fsb(e.startblock + (l - e.startoff), 1)?;
                let t = self.vtrust(daddr);
                let db = DataBlock::parse_t(&self.sb, self.feat.ftype, daddr, dp.ino, &buf, t)?;
                self.vmark(daddr);
                for it in db.items() {
                    let DataItem::Entry(en) = it? else { continue };
                    let at = l * per + en.offset as u64 / 8;
                    if at >= from && !f(&en, at + data_entsize(en.name.len(), self.feat.ftype) as u64 / 8) {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    /// Entry at directory byte address `addr` (the leaf's 8-byte-unit address times 8).
    fn dir_entry_at(&self, dp: &Inode, m: &ExtentMap, addr: u64) -> Result<DirEnt> {
        let bs = self.sb.blocksize as u64;
        let (daddr, buf) = self.fork_block(dp.ino, m, addr / bs)?.ok_or(corrupt("dir leaf points into a hole"))?;
        let t = self.vtrust(daddr);
        let db = DataBlock::parse_t(&self.sb, self.feat.ftype, daddr, dp.ino, &buf, t)?;
        self.vmark(daddr);
        let want = (addr % bs) as u16;
        for it in db.items() {
            if let DataItem::Entry(e) = it? {
                if e.offset == want {
                    return Ok(Self::own(&e));
                }
            }
        }
        Err(corrupt("dir leaf address is not an entry"))
    }

    /// Look `name` up in a directory by hash (shortform: linear scan).
    pub fn lookup(&self, dp: &Inode, name: &[u8]) -> Result<Option<DirEnt>> {
        if !dp.d.is_dir() {
            return Err(Error::Unsupported("not a directory"));
        }
        if name.is_empty() || name.len() > 255 {
            return Ok(None);
        }
        if dp.d.format == FMT_LOCAL {
            let sf = SfDir::parse(dp.data_fork(&self.sb), dp.d.size, self.feat.ftype)?;
            if name == b"." {
                return Ok(Some(DirEnt { name: name.to_vec(), ino: dp.ino, ftype: FT_DIR }));
            }
            if name == b".." {
                return Ok(Some(DirEnt { name: name.to_vec(), ino: sf.parent, ftype: FT_DIR }));
            }
            for e in sf.iter() {
                let e = e?;
                if e.name == name {
                    return Ok(Some(Self::own(&e)));
                }
            }
            return Ok(None);
        }
        let (leaf_start, _) = self.dir_geometry()?;
        let m = self.fork_map(dp, false)?;
        let h = hashname(name);
        let has_leaf_area = m.recs.last().is_some_and(|r| r.startoff + r.blockcount as u64 > leaf_start);
        if !has_leaf_area {
            // block form: leaf table at the end of the single block
            let (daddr, buf) = self.fork_block(dp.ino, &m, 0)?.ok_or(corrupt("missing dir block"))?;
            let db = DataBlock::parse(&self.sb, self.feat.ftype, daddr, dp.ino, &buf)?;
            if !db.is_block_dir() {
                return Err(corrupt("single-block dir magic"));
            }
            let n = db.leaf_count as usize;
            let (mut lo, mut hi) = (0usize, n);
            while lo < hi {
                let mid = (lo + hi) / 2;
                if db.leaf_entry(mid).0 < h {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            let mut i = lo;
            while i < n && db.leaf_entry(i).0 == h {
                let a = db.leaf_entry(i).1;
                if a != 0 {
                    let off = a as u64 * 8;
                    for it in db.items() {
                        if let DataItem::Entry(e) = it? {
                            if e.offset as u64 == off && e.name == name {
                                return Ok(Some(Self::own(&e)));
                            }
                        }
                    }
                }
                i += 1;
            }
            return Ok(None);
        }
        // leaf / node: find the leaf block for the hash, then scan it and its right siblings
        let mut lblk = leaf_start;
        let mut steps = 0u32;
        loop {
            steps += 1;
            if steps > 64 {
                return Err(corrupt("dir da-btree depth"));
            }
            let (daddr, buf) = self.fork_block(dp.ino, &m, lblk)?.ok_or(corrupt("dir da-btree hole"))?;
            let t = self.vtrust(daddr);
            let info = Da3Info::parse_t(&self.sb, daddr, dp.ino, &buf, t)?;
            self.vmark(daddr);
            if info.magic == DA3_NODE_MAGIC {
                let n = DaNode::parse_t(&self.sb, daddr, dp.ino, &buf, true)?;
                let cnt = n.count as usize;
                let (mut lo, mut hi) = (0usize, cnt);
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    if n.entry(mid).0 < h {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                if lo == cnt {
                    return Ok(None);
                }
                lblk = n.entry(lo).1 as u64;
                continue;
            }
            break;
        }
        let mut chain = Chain::new(lblk);
        loop {
            let (daddr, buf) = self.fork_block(dp.ino, &m, chain.at)?.ok_or(corrupt("dir leaf hole"))?;
            let lf = DirLeaf::parse(&self.sb, daddr, dp.ino, &buf)?;
            chain.check(&lf.info)?;
            let n = lf.count as usize;
            let (mut lo, mut hi) = (0usize, n);
            while lo < hi {
                let mid = (lo + hi) / 2;
                if lf.entry(mid).0 < h {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            let mut i = lo;
            while i < n && lf.entry(i).0 == h {
                let a = lf.entry(i).1;
                if a != 0 {
                    let e = self.dir_entry_at(dp, &m, a as u64 * 8)?;
                    if e.name == name {
                        return Ok(Some(e));
                    }
                }
                i += 1;
            }
            // matches may continue in the next leaf only if this one ended on the same hash
            if i < n || lf.info.forw == 0 || lf.info.magic == DIR3_LEAF1_MAGIC {
                return Ok(None);
            }
            chain.step(&lf.info)?;
        }
    }

    // ---------------- extended attributes ----------------

    fn attr_value(&self, ip: &Inode, m: &ExtentMap, valueblk: u32, len: u32) -> Result<Vec<u8>> {
        if len > MAX_ATTR_VALUE {
            return Err(corrupt("remote attr length"));
        }
        let mut val: Vec<u8> = Vec::new();
        val.try_reserve_exact(len as usize).map_err(|_| Error::NoMemory)?;
        let mut l = valueblk as u64;
        while (val.len() as u64) < len as u64 {
            let (daddr, buf) = self.fork_block(ip.ino, m, l)?.ok_or(corrupt("remote attr hole"))?;
            let h = RmtHdr::parse(&self.sb, ATTR_RMT_MAGIC, daddr, ip.ino, &buf)?;
            // (every block adds something, so the length also limits the blocks)
            if h.offset as usize != val.len() || h.bytes == 0 || val.len() as u64 + h.bytes as u64 > len as u64 {
                return Err(corrupt("remote attr block"));
            }
            val.extend_from_slice(h.payload(&buf));
            l += 1;
        }
        Ok(val)
    }

    /// Leftmost (`hash` None) or hash-directed descent of the attribute da-btree down to the
    /// leaf block; returns its logical block number.
    fn attr_find_leaf(&self, ip: &Inode, m: &ExtentMap, hash: Option<u32>) -> Result<u64> {
        let mut lblk = 0u64;
        for _ in 0..64 {
            let (daddr, buf) = self.fork_block(ip.ino, m, lblk)?.ok_or(corrupt("attr block hole"))?;
            match be16(&buf, 8) {
                ATTR3_LEAF_MAGIC => return Ok(lblk),
                DA3_NODE_MAGIC => {
                    let n = DaNode::parse(&self.sb, daddr, ip.ino, &buf)?;
                    let cnt = n.count as usize;
                    if cnt == 0 {
                        return Err(corrupt("empty attr node"));
                    }
                    let idx = match hash {
                        None => 0,
                        Some(h) => {
                            let (mut lo, mut hi) = (0usize, cnt);
                            while lo < hi {
                                let mid = (lo + hi) / 2;
                                if n.entry(mid).0 < h {
                                    lo = mid + 1;
                                } else {
                                    hi = mid;
                                }
                            }
                            if lo == cnt {
                                return Ok(u64::MAX); // hash beyond every key: not present
                            }
                            lo
                        }
                    };
                    lblk = n.entry(idx).1 as u64;
                }
                _ => return Err(Error::BadMagic),
            }
        }
        Err(corrupt("attr da-btree depth"))
    }

    /// All extended attributes in on-disk order (shortform: stored order, leaf forms: hash
    /// order) with their values, parent pointers included; entries flagged incomplete are skipped.
    pub fn attr_list(&self, ip: &Inode) -> Result<Vec<AttrEnt>> {
        let mut out = vec![];
        self.attr_walk(ip, |m, a| {
            let value = match a.remote {
                Some((vb, vl)) => self.attr_value(ip, m, vb, vl)?,
                None => bytes(a.value)?,
            };
            push(&mut out, AttrEnt { name: bytes(a.name)?, value, flags: a.flags })
        })?;
        Ok(out)
    }

    /// Call `f` with the name and flags of every extended attribute, in the order of `attr_list`. No value outside the attribute
    /// blocks is read. An error of `f` ends the walk.
    pub fn attr_names(&self, ip: &Inode, mut f: impl FnMut(&[u8], u8) -> Result<()>) -> Result<()> {
        self.attr_walk(ip, |_, a| f(a.name, a.flags))
    }

    fn attr_walk(&self, ip: &Inode, mut f: impl FnMut(&ExtentMap, &Attr) -> Result<()>) -> Result<()> {
        if !ip.d.has_attr_fork() {
            return Ok(());
        }
        if ip.d.aformat == FMT_LOCAL {
            let none = ExtentMap::default();
            for a in SfAttrs::parse(ip.attr_fork(&self.sb))?.iter() {
                let a = a?;
                if !a.is_incomplete() {
                    f(&none, &a)?;
                }
            }
            return Ok(());
        }
        let m = self.fork_map(ip, true)?;
        if m.recs.is_empty() {
            // an attribute fork Linux left behind with no extents (its last attribute was removed)
            return Ok(());
        }
        let mut chain = Chain::new(self.attr_find_leaf(ip, &m, None)?);
        loop {
            let (daddr, buf) = self.fork_block(ip.ino, &m, chain.at)?.ok_or(corrupt("attr leaf hole"))?;
            let lf = AttrLeaf::parse(&self.sb, daddr, ip.ino, &buf)?;
            chain.check(&lf.info)?;
            for i in 0..lf.count as usize {
                let (_, a) = lf.entry(i)?;
                if a.is_incomplete() {
                    continue;
                }
                f(&m, &a)?;
            }
            if lf.info.forw == 0 {
                return Ok(());
            }
            chain.step(&lf.info)?;
        }
    }

    /// Look up one attribute by name and namespace flags (`ATTR_ROOT`, `ATTR_SECURE`, 0 for
    /// user). Uses the hash index in the leaf forms. Parent pointers are not looked up here
    /// (their hash covers the parent inode): use [`Fs::parent_pointers`].
    pub fn attr_get(&self, ip: &Inode, ns: u8, name: &[u8]) -> Result<Option<Vec<u8>>> {
        let ns = ns & (ATTR_ROOT | ATTR_SECURE);
        if !ip.d.has_attr_fork() || name.is_empty() || name.len() > 255 {
            return Ok(None);
        }
        if ip.d.aformat == FMT_LOCAL {
            for a in SfAttrs::parse(ip.attr_fork(&self.sb))?.iter() {
                let a = a?;
                if a.name == name && a.flags & NS_MASK == ns && !a.is_incomplete() {
                    return Ok(Some(bytes(a.value)?));
                }
            }
            return Ok(None);
        }
        let m = self.fork_map(ip, true)?;
        if m.recs.is_empty() {
            return Ok(None);
        }
        let h = hashname(name);
        let lblk = self.attr_find_leaf(ip, &m, Some(h))?;
        if lblk == u64::MAX {
            return Ok(None);
        }
        let mut chain = Chain::new(lblk);
        loop {
            let (daddr, buf) = self.fork_block(ip.ino, &m, chain.at)?.ok_or(corrupt("attr leaf hole"))?;
            let lf = AttrLeaf::parse(&self.sb, daddr, ip.ino, &buf)?;
            chain.check(&lf.info)?;
            let n = lf.count as usize;
            let (mut lo, mut hi) = (0usize, n);
            while lo < hi {
                let mid = (lo + hi) / 2;
                if lf.entry(mid)?.0 < h {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            let mut i = lo;
            while i < n {
                let (eh, a) = lf.entry(i)?;
                if eh != h {
                    break;
                }
                if a.name == name && a.flags & NS_MASK == ns && !a.is_incomplete() {
                    return Ok(Some(match a.remote {
                        Some((vb, vl)) => self.attr_value(ip, &m, vb, vl)?,
                        None => bytes(a.value)?,
                    }));
                }
                i += 1;
            }
            if i < n || lf.info.forw == 0 {
                return Ok(None);
            }
            chain.step(&lf.info)?;
        }
    }

    /// The parent pointers of an inode (one per hard link). Empty when the filesystem has no
    /// parent pointer feature.
    pub fn parent_pointers(&self, ip: &Inode) -> Result<Vec<ParentPtr>> {
        let mut out = vec![];
        if !self.feat.parent {
            return Ok(out);
        }
        for a in self.attr_list(ip)? {
            if a.flags & ATTR_PARENT != 0 {
                let r = ParentRec::parse(&a.value)?;
                out.push(ParentPtr { parent: r.ino, gen: r.gen, name: a.name });
            }
        }
        Ok(out)
    }
}
