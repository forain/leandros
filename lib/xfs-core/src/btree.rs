//! B+tree blocks (book: "Fixed Length Record B+trees", "AG Free Space B+trees", "Inode
//! B+trees", "Sparse Inodes", "Reverse-Mapping B+tree", "Reference Count B+tree", "B+tree Extent
//! List"). Short format blocks (32-bit sibling pointers, per-AG trees) and long format blocks
//! (64-bit, inode rooted bmbt) share the same shape: header, then records (leaf) or keys followed
//! by pointers (node).

use crate::crc::verify_cksum;
use crate::error::{Error, Result};
use crate::sb::{Superblock, NULLAGBLOCK};
use crate::util::*;

pub const SBLOCK_HDR_SIZE: usize = 56;
pub const LBLOCK_HDR_SIZE: usize = 72;
pub const SBLOCK_CRC_OFF: usize = 52;
pub const LBLOCK_CRC_OFF: usize = 64;
pub const NULLFSBLOCK: u64 = u64::MAX;

pub const MAGIC_BNOBT: u32 = u32::from_be_bytes(*b"AB3B");
pub const MAGIC_CNTBT: u32 = u32::from_be_bytes(*b"AB3C");
pub const MAGIC_INOBT: u32 = u32::from_be_bytes(*b"IAB3");
pub const MAGIC_FINOBT: u32 = u32::from_be_bytes(*b"FIB3");
pub const MAGIC_RMAPBT: u32 = u32::from_be_bytes(*b"RMB3");
pub const MAGIC_REFCBT: u32 = u32::from_be_bytes(*b"R3FC");
pub const MAGIC_BMBT: u32 = u32::from_be_bytes(*b"BMA3");

/// Which per-AG tree a short block belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BtKind {
    Bno,
    Cnt,
    Ino,
    Fino,
    Rmap,
    Refc,
}

impl BtKind {
    pub fn magic(self) -> u32 {
        match self {
            BtKind::Bno => MAGIC_BNOBT,
            BtKind::Cnt => MAGIC_CNTBT,
            BtKind::Ino => MAGIC_INOBT,
            BtKind::Fino => MAGIC_FINOBT,
            BtKind::Rmap => MAGIC_RMAPBT,
            BtKind::Refc => MAGIC_REFCBT,
        }
    }
    /// Record size in leaves.
    pub fn rec_size(self) -> usize {
        match self {
            BtKind::Bno | BtKind::Cnt => 8,
            BtKind::Ino | BtKind::Fino => 16,
            BtKind::Rmap => 24,
            BtKind::Refc => 12,
        }
    }
    /// Key size in node blocks (rmap keys are low+high, 2 x 20 bytes).
    pub fn key_size(self) -> usize {
        match self {
            BtKind::Bno | BtKind::Cnt => 8,
            BtKind::Ino | BtKind::Fino | BtKind::Refc => 4,
            BtKind::Rmap => 40,
        }
    }
    /// Tree identified by a block magic number.
    fn from_magic(m: u32) -> Option<BtKind> {
        Some(match m {
            MAGIC_BNOBT => BtKind::Bno,
            MAGIC_CNTBT => BtKind::Cnt,
            MAGIC_INOBT => BtKind::Ino,
            MAGIC_FINOBT => BtKind::Fino,
            MAGIC_RMAPBT => BtKind::Rmap,
            MAGIC_REFCBT => BtKind::Refc,
            _ => return None,
        })
    }
}

/// Header of a short format block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SHeader {
    pub magic: u32,
    pub level: u16,
    pub numrecs: u16,
    pub leftsib: u32,
    pub rightsib: u32,
    pub blkno: u64,
    pub lsn: u64,
    pub uuid: [u8; 16],
    pub owner: u32,
    pub crc: u32,
}

/// A verified per-AG btree block.
#[derive(Debug, Clone, Copy)]
pub struct SBlock<'a> {
    pub kind: BtKind,
    pub hdr: SHeader,
    buf: &'a [u8],
    /// Whether inobt/finobt leaves use the sparse-inode record layout.
    pub sparse: bool,
}

impl<'a> SBlock<'a> {
    /// Parse and verify one block of tree `kind` read from AG `agno` at AG block `agbno`:
    /// magic, CRC, UUID, bb_blkno, bb_owner, level/numrecs bounds.
    pub fn parse(sb: &Superblock, kind: BtKind, agno: u32, agbno: u32, buf: &'a [u8]) -> Result<SBlock<'a>> {
        let bs = sb.blocksize as usize;
        if buf.len() < bs {
            return Err(Error::Short);
        }
        let buf = &buf[..bs];
        let magic = be32(buf, 0);
        if magic != kind.magic() {
            return Err(Error::BadMagic);
        }
        if !verify_cksum(buf, SBLOCK_CRC_OFF) {
            return Err(Error::BadCrc);
        }
        let hdr = SHeader {
            magic,
            level: be16(buf, 4),
            numrecs: be16(buf, 6),
            leftsib: be32(buf, 8),
            rightsib: be32(buf, 12),
            blkno: be64(buf, 16),
            lsn: be64(buf, 24),
            uuid: uuid(buf, 32),
            owner: be32(buf, 48),
            crc: le32(buf, SBLOCK_CRC_OFF),
        };
        if hdr.uuid != sb.block_uuid() {
            return Err(Error::BadUuid);
        }
        if hdr.blkno != sb.agb_daddr(agno, agbno) {
            return Err(Error::BadLocation);
        }
        if hdr.owner != agno {
            return Err(Error::BadOwner);
        }
        let b = SBlock { kind, hdr, buf, sparse: sb.features_incompat & crate::feature::INCOMPAT_SPINODES != 0 };
        let max = if hdr.level == 0 { b.max_leaf_recs() } else { b.max_node_recs() };
        if hdr.numrecs as usize > max {
            return Err(Error::BadField("bb_numrecs"));
        }
        for s in [hdr.leftsib, hdr.rightsib] {
            if s != NULLAGBLOCK && s >= sb.ag_blocks(agno) {
                return Err(Error::BadField("sibling"));
            }
        }
        Ok(b)
    }

    /// Identify which tree a block belongs to from its magic number.
    pub fn kind_of(buf: &[u8]) -> Option<BtKind> {
        BtKind::from_magic(be32(buf, 0))
    }

    pub fn is_leaf(&self) -> bool {
        self.hdr.level == 0
    }
    pub fn numrecs(&self) -> usize {
        self.hdr.numrecs as usize
    }
    pub fn max_leaf_recs(&self) -> usize {
        (self.buf.len() - SBLOCK_HDR_SIZE) / self.kind.rec_size()
    }
    pub fn max_node_recs(&self) -> usize {
        (self.buf.len() - SBLOCK_HDR_SIZE) / (self.kind.key_size() + 4)
    }
    fn rec(&self, i: usize) -> &'a [u8] {
        sub(self.buf, SBLOCK_HDR_SIZE + i * self.kind.rec_size(), self.kind.rec_size())
    }
    /// Raw bytes of node key `i` (low key, then high key for rmapbt).
    pub fn node_key(&self, i: usize) -> &'a [u8] {
        sub(self.buf, SBLOCK_HDR_SIZE + i * self.kind.key_size(), self.kind.key_size())
    }
    /// Node child pointer `i` (AG block number); pointers start after `max_node_recs` keys.
    pub fn node_ptr(&self, i: usize) -> u32 {
        be32(self.buf, SBLOCK_HDR_SIZE + self.max_node_recs() * self.kind.key_size() + i * 4)
    }
    pub fn alloc_rec(&self, i: usize) -> AllocRec {
        let r = self.rec(i);
        AllocRec { startblock: be32(r, 0), blockcount: be32(r, 4) }
    }
    pub fn inobt_rec(&self, i: usize) -> InobtRec {
        InobtRec::parse(self.rec(i), self.sparse)
    }
    pub fn rmap_rec(&self, i: usize) -> RmapRec {
        RmapRec::parse(self.rec(i))
    }
    pub fn refc_rec(&self, i: usize) -> RefcRec {
        let r = self.rec(i);
        let sb = be32(r, 0);
        RefcRec { startblock: sb & 0x7fff_ffff, cow: sb & 0x8000_0000 != 0, blockcount: be32(r, 4), refcount: be32(r, 8) }
    }
}

/// Free space record (bnobt sorted by start, cntbt by length then start).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllocRec {
    pub startblock: u32,
    pub blockcount: u32,
}

/// Inode chunk record. Without sparse inodes `holemask`=0, `count`=64.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InobtRec {
    pub startino: u32,
    pub holemask: u16,
    pub count: u8,
    pub freecount: u8,
    pub free: u64,
}

impl InobtRec {
    pub fn parse(r: &[u8], sparse: bool) -> InobtRec {
        if sparse {
            InobtRec {
                startino: be32(r, 0),
                holemask: be16(r, 4),
                count: u8at(r, 6),
                freecount: u8at(r, 7),
                free: be64(r, 8),
            }
        } else {
            InobtRec { startino: be32(r, 0), holemask: 0, count: 64, freecount: be32(r, 4) as u8, free: be64(r, 8) }
        }
    }
    /// True when inode slot `i` (0..64) of the chunk is backed by disk space (not a hole);
    /// each holemask bit covers four inodes.
    pub fn slot_present(&self, i: u32) -> bool {
        self.holemask & (1 << (i / 4)) == 0
    }
    /// True when slot `i` is free.
    pub fn slot_free(&self, i: u32) -> bool {
        self.free & (1u64 << i) != 0
    }
}

/// Special rm_owner values (book: "Reverse-Mapping B+tree"); the book lists them in this order
/// counting down from -1; the numeric values were confirmed against `xfs_db` output.
pub mod rmap_own {
    pub const NULL: u64 = (-1i64) as u64;
    pub const UNKNOWN: u64 = (-2i64) as u64;
    pub const FS: u64 = (-3i64) as u64;
    pub const LOG: u64 = (-4i64) as u64;
    pub const AG: u64 = (-5i64) as u64;
    pub const INOBT: u64 = (-6i64) as u64;
    pub const INODES: u64 = (-7i64) as u64;
    pub const REFC: u64 = (-8i64) as u64;
    pub const COW: u64 = (-9i64) as u64;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RmapRec {
    pub startblock: u32,
    pub blockcount: u32,
    pub owner: u64,
    /// Attribute fork mapping.
    pub attr_fork: bool,
    /// Block map btree block (offset meaningless).
    pub bmbt: bool,
    pub unwritten: bool,
    pub offset: u64,
}

impl RmapRec {
    pub fn parse(r: &[u8]) -> RmapRec {
        let o = be64(r, 16);
        RmapRec {
            startblock: be32(r, 0),
            blockcount: be32(r, 4),
            owner: be64(r, 8),
            attr_fork: o >> 63 & 1 != 0,
            bmbt: o >> 62 & 1 != 0,
            unwritten: o >> 61 & 1 != 0,
            offset: o & ((1u64 << 54) - 1),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefcRec {
    pub startblock: u32,
    /// Copy-on-write staging record (high bit of rc_startblock).
    pub cow: bool,
    pub blockcount: u32,
    pub refcount: u32,
}

// ---------------- long format (bmbt) ----------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LHeader {
    pub magic: u32,
    pub level: u16,
    pub numrecs: u16,
    pub leftsib: u64,
    pub rightsib: u64,
    pub blkno: u64,
    pub lsn: u64,
    pub uuid: [u8; 16],
    pub owner: u64,
    pub crc: u32,
}

/// A verified bmbt block (extent btree of an inode fork).
#[derive(Debug, Clone, Copy)]
pub struct BmbtBlock<'a> {
    pub hdr: LHeader,
    buf: &'a [u8],
}

impl<'a> BmbtBlock<'a> {
    /// `daddr` is the 512-byte address the block was read from, `owner` the inode number.
    pub fn parse(sb: &Superblock, daddr: u64, owner: u64, buf: &'a [u8]) -> Result<BmbtBlock<'a>> {
        let bs = sb.blocksize as usize;
        if buf.len() < bs {
            return Err(Error::Short);
        }
        let buf = &buf[..bs];
        if be32(buf, 0) != MAGIC_BMBT {
            return Err(Error::BadMagic);
        }
        if !verify_cksum(buf, LBLOCK_CRC_OFF) {
            return Err(Error::BadCrc);
        }
        let hdr = LHeader {
            magic: MAGIC_BMBT,
            level: be16(buf, 4),
            numrecs: be16(buf, 6),
            leftsib: be64(buf, 8),
            rightsib: be64(buf, 16),
            blkno: be64(buf, 24),
            lsn: be64(buf, 32),
            uuid: uuid(buf, 40),
            owner: be64(buf, 56),
            crc: le32(buf, LBLOCK_CRC_OFF),
        };
        if hdr.uuid != sb.block_uuid() {
            return Err(Error::BadUuid);
        }
        if hdr.blkno != daddr {
            return Err(Error::BadLocation);
        }
        if hdr.owner != owner {
            return Err(Error::BadOwner);
        }
        let b = BmbtBlock { hdr, buf };
        let max = if hdr.level == 0 { b.max_leaf_recs() } else { b.max_node_recs() };
        if hdr.numrecs as usize > max {
            return Err(Error::BadField("bb_numrecs"));
        }
        Ok(b)
    }
    pub fn is_leaf(&self) -> bool {
        self.hdr.level == 0
    }
    pub fn numrecs(&self) -> usize {
        self.hdr.numrecs as usize
    }
    pub fn max_leaf_recs(&self) -> usize {
        (self.buf.len() - LBLOCK_HDR_SIZE) / 16
    }
    pub fn max_node_recs(&self) -> usize {
        (self.buf.len() - LBLOCK_HDR_SIZE) / 16
    }
    pub fn rec(&self, i: usize) -> BmbtRec {
        BmbtRec::parse(sub(self.buf, LBLOCK_HDR_SIZE + i * 16, 16))
    }
    /// Key `i`: starting file offset (node blocks).
    pub fn node_key(&self, i: usize) -> u64 {
        be64(self.buf, LBLOCK_HDR_SIZE + i * 8)
    }
    /// Child pointer `i` (filesystem block number); pointers start after `max_node_recs` keys.
    pub fn node_ptr(&self, i: usize) -> u64 {
        be64(self.buf, LBLOCK_HDR_SIZE + self.max_node_recs() * 8 + i * 8)
    }
}

/// Unpacked extent record (book: "Data Extents", 128-bit packed layout: flag bit 127, file
/// offset bits 73-126, start block bits 21-72, block count bits 0-20).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BmbtRec {
    pub startoff: u64,
    pub startblock: u64,
    pub blockcount: u32,
    pub unwritten: bool,
}

pub const BMBT_REC_SIZE: usize = 16;

impl BmbtRec {
    pub fn parse(r: &[u8]) -> BmbtRec {
        let hi = be64(r, 0);
        let lo = be64(r, 8);
        BmbtRec {
            unwritten: hi >> 63 != 0,
            startoff: (hi & 0x7fff_ffff_ffff_ffff) >> 9,
            startblock: ((hi & 0x1ff) << 43) | (lo >> 21),
            blockcount: (lo & 0x1f_ffff) as u32,
        }
    }
    /// Pack back to the on-disk form (used by tests and the future write path).
    pub fn pack(&self) -> [u8; 16] {
        let hi = ((self.unwritten as u64) << 63) | (self.startoff << 9) | (self.startblock >> 43);
        let lo = (self.startblock << 21) | self.blockcount as u64;
        let mut o = [0u8; 16];
        o[..8].copy_from_slice(&hi.to_be_bytes());
        o[8..].copy_from_slice(&lo.to_be_bytes());
        o
    }
}

/// File blocks an extent can map: the offset field has 54 bits.
pub const MAX_FILE_BLOCKS: u64 = 1 << 54;

/// Highest level the root of an extent btree can have on a volume with this block size: blocks are at least half full, and
/// a fork has at most 2^48 extents.
pub fn bmbt_max_level(blocksize: u32) -> u16 {
    let min = ((blocksize as u64).saturating_sub(LBLOCK_HDR_SIZE as u64) / 16 / 2).max(2);
    let (mut n, mut l) = ((1u64 << 48).div_ceil(min), 0);
    while n > 1 {
        n = n.div_ceil(min);
        l += 1;
    }
    l + 1
}

/// Root of an extent btree inside an inode fork (book: "B+tree Extent List",
/// xfs_bmdr_block: level, numrecs, then keys, then pointers, sized by the fork length).
#[derive(Debug, Clone, Copy)]
pub struct BmdrRoot<'a> {
    pub level: u16,
    pub numrecs: u16,
    fork: &'a [u8],
}

impl<'a> BmdrRoot<'a> {
    pub fn parse(fork: &'a [u8]) -> Result<BmdrRoot<'a>> {
        if fork.len() < 4 {
            return Err(Error::Short);
        }
        let r = BmdrRoot { level: be16(fork, 0), numrecs: be16(fork, 2), fork };
        if r.level == 0 || r.numrecs as usize > r.maxrecs() {
            return Err(Error::BadField("bmdr root"));
        }
        Ok(r)
    }
    /// Key/pointer pairs that fit in the fork.
    pub fn maxrecs(&self) -> usize {
        (self.fork.len() - 4) / 16
    }
    pub fn key(&self, i: usize) -> u64 {
        be64(self.fork, 4 + i * 8)
    }
    pub fn ptr(&self, i: usize) -> u64 {
        be64(self.fork, 4 + self.maxrecs() * 8 + i * 8)
    }
}

/// Extent records of a fork in EXTENTS format.
pub fn extent_list(fork: &[u8], nextents: usize) -> impl Iterator<Item = BmbtRec> + '_ {
    (0..nextents).map(move |i| BmbtRec::parse(sub(fork, i * BMBT_REC_SIZE, BMBT_REC_SIZE)))
}
