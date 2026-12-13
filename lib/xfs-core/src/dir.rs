//! Directories and the shared dir/attr "da" block header (book: "Directories", "Variable Length
//! Record B+trees"). Four forms: shortform (in the inode), block (one dir block holding data,
//! leaf and tail), leaf (data blocks plus one LEAF1 block with the bests array), node/btree
//! (data blocks, LEAFN blocks, da node blocks, free-index blocks).

use crate::crc::verify_cksum;
use crate::error::{Error, Result};
use crate::sb::Superblock;
use crate::util::*;

pub const DIR3_BLOCK_MAGIC: u32 = u32::from_be_bytes(*b"XDB3");
pub const DIR3_DATA_MAGIC: u32 = u32::from_be_bytes(*b"XDD3");
pub const DIR3_FREE_MAGIC: u32 = u32::from_be_bytes(*b"XDF3");
pub const DA3_NODE_MAGIC: u16 = 0x3ebe;
pub const DIR3_LEAF1_MAGIC: u16 = 0x3df1;
pub const DIR3_LEAFN_MAGIC: u16 = 0x3dff;
pub const ATTR3_LEAF_MAGIC: u16 = 0x3bee;

pub const DIR3_BLK_HDR_SIZE: usize = 48;
pub const DIR3_DATA_HDR_SIZE: usize = 64;
pub const DIR3_FREE_HDR_SIZE: usize = 64;
pub const DA3_BLKINFO_SIZE: usize = 56;
pub const DA3_CRC_OFF: usize = 12;
pub const DIR3_CRC_OFF: usize = 4;
/// Logical offsets (bytes) of the leaf and free-index areas in a dir fork: 32 GiB, 64 GiB.
pub const DIR2_LEAF_OFFSET: u64 = 1 << 35;
pub const DIR2_FREE_OFFSET: u64 = 1 << 36;
pub const DATA_ALIGN: usize = 8;

pub const FT_UNKNOWN: u8 = 0;
pub const FT_REG_FILE: u8 = 1;
pub const FT_DIR: u8 = 2;
pub const FT_CHRDEV: u8 = 3;
pub const FT_BLKDEV: u8 = 4;
pub const FT_FIFO: u8 = 5;
pub const FT_SOCK: u8 = 6;
pub const FT_SYMLINK: u8 = 7;
pub const FT_WHT: u8 = 8;

/// Name hash used by dir2 leaves, dabtrees and attribute leaves (book: "Variable Length Record
/// B+trees", xfs_da_hashname).
pub fn hashname(name: &[u8]) -> u32 {
    let mut hash: u32 = 0;
    let mut n = name;
    while n.len() >= 4 {
        hash = ((n[0] as u32) << 21) ^ ((n[1] as u32) << 14) ^ ((n[2] as u32) << 7) ^ (n[3] as u32)
            ^ hash.rotate_left(28);
        n = &n[4..];
    }
    match n.len() {
        3 => ((n[0] as u32) << 14) ^ ((n[1] as u32) << 7) ^ (n[2] as u32) ^ hash.rotate_left(21),
        2 => ((n[0] as u32) << 7) ^ (n[1] as u32) ^ hash.rotate_left(14),
        1 => (n[0] as u32) ^ hash.rotate_left(7),
        _ => hash,
    }
}

/// Size of a data-block entry: inumber(8) namelen(1) name [ftype(1)] tag(2), padded to 8.
pub fn data_entsize(namelen: usize, ftype: bool) -> usize {
    (8 + 1 + namelen + ftype as usize + 2 + (DATA_ALIGN - 1)) & !(DATA_ALIGN - 1)
}

// ---------------- shortform ----------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirEntry<'a> {
    pub ino: u64,
    pub name: &'a [u8],
    pub ftype: u8,
    /// Shortform: the offset tag; data blocks: byte offset of the entry in the block.
    pub offset: u16,
}

#[derive(Debug, Clone, Copy)]
pub struct SfDir<'a> {
    pub count: u8,
    pub i8count: u8,
    pub parent: u64,
    ftype: bool,
    entries: &'a [u8],
}

impl<'a> SfDir<'a> {
    /// `fork` is the data fork, `size` the inode's di_size (the used length of the fork).
    pub fn parse(fork: &'a [u8], size: u64, ftype: bool) -> Result<SfDir<'a>> {
        let size = size as usize;
        if size < 6 || size > fork.len() {
            return Err(Error::BadField("sf dir size"));
        }
        let f = &fork[..size];
        let (count, i8count) = (u8at(f, 0), u8at(f, 1));
        let isz = if i8count != 0 { 8 } else { 4 };
        if 2 + isz > size {
            return Err(Error::Short);
        }
        let parent = if isz == 8 { be64(f, 2) } else { be32(f, 2) as u64 };
        let d = SfDir { count, i8count, parent, ftype, entries: &f[2 + isz..] };
        // Walk once so malformed entries are rejected up front.
        let mut n = 0;
        for e in d.iter() {
            e?;
            n += 1;
        }
        if n != count as usize {
            return Err(Error::BadField("sf dir count"));
        }
        Ok(d)
    }
    pub fn iter(&self) -> SfIter<'a> {
        SfIter { rest: self.entries, left: self.count as usize, ino8: self.i8count != 0, ftype: self.ftype }
    }
}

pub struct SfIter<'a> {
    rest: &'a [u8],
    left: usize,
    ino8: bool,
    ftype: bool,
}

impl<'a> Iterator for SfIter<'a> {
    type Item = Result<DirEntry<'a>>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.left == 0 {
            return None;
        }
        self.left -= 1;
        let r = self.rest;
        let nl = u8at(r, 0) as usize;
        let isz = if self.ino8 { 8 } else { 4 };
        let total = 1 + 2 + nl + self.ftype as usize + isz;
        if nl == 0 || total > r.len() {
            self.left = 0;
            return Some(Err(Error::BadField("sf dir entry")));
        }
        let ftype = if self.ftype { u8at(r, 3 + nl) } else { FT_UNKNOWN };
        let io = 3 + nl + self.ftype as usize;
        let ino = if self.ino8 { be64(r, io) } else { be32(r, io) as u64 };
        let e = DirEntry { ino, name: &r[3..3 + nl], ftype, offset: be16(r, 1) };
        self.rest = &r[total..];
        Some(Ok(e))
    }
}

// ---------------- common da / dir3 block verification ----------------

/// Verified da3 block header (leaf1/leafn/node dir blocks and attr leaf/node blocks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Da3Info {
    pub forw: u32,
    pub back: u32,
    pub magic: u16,
    pub crc: u32,
    pub blkno: u64,
    pub lsn: u64,
    pub uuid: [u8; 16],
    pub owner: u64,
}

impl Da3Info {
    pub fn parse(sb: &Superblock, daddr: u64, owner: u64, buf: &[u8]) -> Result<Da3Info> {
        Self::parse_t(sb, daddr, owner, buf, false)
    }
    /// `trust`: the caller verified this exact block before (the CRC is not computed again).
    pub fn parse_t(sb: &Superblock, daddr: u64, owner: u64, buf: &[u8], trust: bool) -> Result<Da3Info> {
        if buf.len() < sb.blocksize as usize {
            return Err(Error::Short);
        }
        let magic = be16(buf, 8);
        if !matches!(magic, DA3_NODE_MAGIC | DIR3_LEAF1_MAGIC | DIR3_LEAFN_MAGIC | ATTR3_LEAF_MAGIC) {
            return Err(Error::BadMagic);
        }
        if !trust && !verify_cksum(&buf[..sb.blocksize as usize], DA3_CRC_OFF) {
            return Err(Error::BadCrc);
        }
        let i = Da3Info {
            forw: be32(buf, 0),
            back: be32(buf, 4),
            magic,
            crc: le32(buf, DA3_CRC_OFF),
            blkno: be64(buf, 16),
            lsn: be64(buf, 24),
            uuid: uuid(buf, 32),
            owner: be64(buf, 48),
        };
        if i.uuid != sb.block_uuid() {
            return Err(Error::BadUuid);
        }
        if i.blkno != daddr {
            return Err(Error::BadLocation);
        }
        if i.owner != owner {
            return Err(Error::BadOwner);
        }
        Ok(i)
    }
}

/// Verified XD*3 header (data, block and free-index blocks): magic, crc, blkno, lsn, uuid, owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dir3Hdr {
    pub magic: u32,
    pub crc: u32,
    pub blkno: u64,
    pub lsn: u64,
    pub uuid: [u8; 16],
    pub owner: u64,
}

impl Dir3Hdr {
    /// `len` is the directory block size in bytes (the CRC covers all of it).
    pub fn parse(sb: &Superblock, daddr: u64, owner: u64, buf: &[u8]) -> Result<Dir3Hdr> {
        Self::parse_t(sb, daddr, owner, buf, false)
    }
    pub fn parse_t(sb: &Superblock, daddr: u64, owner: u64, buf: &[u8], trust: bool) -> Result<Dir3Hdr> {
        let len = sb.dirblksize() as usize;
        if buf.len() < len || len < DIR3_DATA_HDR_SIZE {
            return Err(Error::Short);
        }
        let magic = be32(buf, 0);
        if !matches!(magic, DIR3_BLOCK_MAGIC | DIR3_DATA_MAGIC | DIR3_FREE_MAGIC) {
            return Err(Error::BadMagic);
        }
        if !trust && !verify_cksum(&buf[..len], DIR3_CRC_OFF) {
            return Err(Error::BadCrc);
        }
        let h = Dir3Hdr {
            magic,
            crc: le32(buf, DIR3_CRC_OFF),
            blkno: be64(buf, 8),
            lsn: be64(buf, 16),
            uuid: uuid(buf, 24),
            owner: be64(buf, 40),
        };
        if h.uuid != sb.block_uuid() {
            return Err(Error::BadUuid);
        }
        if h.blkno != daddr {
            return Err(Error::BadLocation);
        }
        if h.owner != owner {
            return Err(Error::BadOwner);
        }
        Ok(h)
    }
}

// ---------------- data / block directory ----------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BestFree {
    pub offset: u16,
    pub length: u16,
}

/// Item in a data block: a live entry or an unused (free) region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataItem<'a> {
    Entry(DirEntry<'a>),
    Unused { offset: u16, length: u16 },
}

/// A verified data block (magic XDD3) or single-block directory (XDB3).
#[derive(Debug, Clone, Copy)]
pub struct DataBlock<'a> {
    pub hdr: Dir3Hdr,
    pub bestfree: [BestFree; 3],
    buf: &'a [u8],
    ftype: bool,
    /// End of the entry area (start of the leaf array for block directories).
    end: usize,
    /// Leaf entry count / stale count for block directories.
    pub leaf_count: u32,
    pub leaf_stale: u32,
}

impl<'a> DataBlock<'a> {
    pub fn parse(sb: &Superblock, ftype: bool, daddr: u64, owner: u64, buf: &'a [u8]) -> Result<DataBlock<'a>> {
        Self::parse_t(sb, ftype, daddr, owner, buf, false)
    }
    pub fn parse_t(sb: &Superblock, ftype: bool, daddr: u64, owner: u64, buf: &'a [u8], trust: bool) -> Result<DataBlock<'a>> {
        let hdr = Dir3Hdr::parse_t(sb, daddr, owner, buf, trust)?;
        if hdr.magic == DIR3_FREE_MAGIC {
            return Err(Error::BadMagic);
        }
        let len = sb.dirblksize() as usize;
        let buf = &buf[..len];
        let mut bestfree = [BestFree { offset: 0, length: 0 }; 3];
        for (i, b) in bestfree.iter_mut().enumerate() {
            *b = BestFree { offset: be16(buf, 48 + i * 4), length: be16(buf, 50 + i * 4) };
        }
        let (mut end, mut leaf_count, mut leaf_stale) = (len, 0, 0);
        if hdr.magic == DIR3_BLOCK_MAGIC {
            leaf_count = be32(buf, len - 8);
            leaf_stale = be32(buf, len - 4);
            let leaf_bytes = leaf_count as usize * 8 + 8;
            if leaf_bytes > len - DIR3_DATA_HDR_SIZE {
                return Err(Error::BadField("block dir leaf count"));
            }
            end = len - leaf_bytes;
        }
        Ok(DataBlock { hdr, bestfree, buf, ftype, end, leaf_count, leaf_stale })
    }

    pub fn is_block_dir(&self) -> bool {
        self.hdr.magic == DIR3_BLOCK_MAGIC
    }

    /// Entries and free regions in address order; malformed lengths yield an error item.
    pub fn items(&self) -> DataIter<'a> {
        DataIter { buf: &self.buf[..self.end], pos: DIR3_DATA_HDR_SIZE, ftype: self.ftype, done: false }
    }

    /// Block directory leaf entry `i`: (hashval, address in 8-byte units).
    pub fn leaf_entry(&self, i: usize) -> (u32, u32) {
        let o = self.end + i * 8;
        (be32(self.buf, o), be32(self.buf, o + 4))
    }
}

pub struct DataIter<'a> {
    buf: &'a [u8],
    pos: usize,
    ftype: bool,
    done: bool,
}

impl<'a> Iterator for DataIter<'a> {
    type Item = Result<DataItem<'a>>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.done || self.pos >= self.buf.len() {
            return None;
        }
        let p = self.pos;
        let b = self.buf;
        let fail = |s: &mut Self| {
            s.done = true;
            Some(Err(Error::BadField("dir data entry")))
        };
        if be16(b, p) == 0xffff {
            let length = be16(b, p + 2) as usize;
            if length < 8 || !length.is_multiple_of(8) || p + length > b.len() || be16(b, p + length - 2) as usize != p {
                return fail(self);
            }
            self.pos = p + length;
            return Some(Ok(DataItem::Unused { offset: p as u16, length: length as u16 }));
        }
        let nl = u8at(b, p + 8) as usize;
        let sz = data_entsize(nl, self.ftype);
        if nl == 0 || p + sz > b.len() || be16(b, p + sz - 2) as usize != p {
            return fail(self);
        }
        let ftype = if self.ftype { u8at(b, p + 9 + nl) } else { FT_UNKNOWN };
        self.pos = p + sz;
        Some(Ok(DataItem::Entry(DirEntry { ino: be64(b, p), name: &b[p + 9..p + 9 + nl], ftype, offset: p as u16 })))
    }
}

// ---------------- leaf / node blocks ----------------

/// LEAF1 (combined leaf + bests) or LEAFN (leaf only) directory block.
#[derive(Debug, Clone, Copy)]
pub struct DirLeaf<'a> {
    pub info: Da3Info,
    pub count: u16,
    pub stale: u16,
    buf: &'a [u8],
}

impl<'a> DirLeaf<'a> {
    pub fn parse(sb: &Superblock, daddr: u64, owner: u64, buf: &'a [u8]) -> Result<DirLeaf<'a>> {
        Self::parse_t(sb, daddr, owner, buf, false)
    }
    pub fn parse_t(sb: &Superblock, daddr: u64, owner: u64, buf: &'a [u8], trust: bool) -> Result<DirLeaf<'a>> {
        let info = Da3Info::parse_t(sb, daddr, owner, buf, trust)?;
        if info.magic != DIR3_LEAF1_MAGIC && info.magic != DIR3_LEAFN_MAGIC {
            return Err(Error::BadMagic);
        }
        let buf = &buf[..sb.blocksize as usize];
        let l = DirLeaf { info, count: be16(buf, 56), stale: be16(buf, 58), buf };
        if 64 + l.count as usize * 8 > buf.len() {
            return Err(Error::BadField("dir leaf count"));
        }
        if info.magic == DIR3_LEAF1_MAGIC && 64 + l.count as usize * 8 + l.bestcount() as usize * 2 + 4 > buf.len() {
            return Err(Error::BadField("dir leaf bestcount"));
        }
        Ok(l)
    }
    /// Leaf entry `i`: (hashval, address in 8-byte units).
    pub fn entry(&self, i: usize) -> (u32, u32) {
        (be32(self.buf, 64 + i * 8), be32(self.buf, 68 + i * 8))
    }
    /// LEAF1 only: number of data blocks tracked in the bests array.
    pub fn bestcount(&self) -> u32 {
        be32(self.buf, self.buf.len() - 4)
    }
    /// LEAF1 only: best free length of data block `i` (0xffff = unused block).
    pub fn best(&self, i: usize) -> u16 {
        let base = self.buf.len() - 4 - self.bestcount() as usize * 2;
        be16(self.buf, base + i * 2)
    }
}

/// da node block (dir or attr dabtree interior).
#[derive(Debug, Clone, Copy)]
pub struct DaNode<'a> {
    pub info: Da3Info,
    pub count: u16,
    pub level: u16,
    buf: &'a [u8],
}

impl<'a> DaNode<'a> {
    pub fn parse(sb: &Superblock, daddr: u64, owner: u64, buf: &'a [u8]) -> Result<DaNode<'a>> {
        Self::parse_t(sb, daddr, owner, buf, false)
    }
    pub fn parse_t(sb: &Superblock, daddr: u64, owner: u64, buf: &'a [u8], trust: bool) -> Result<DaNode<'a>> {
        let info = Da3Info::parse_t(sb, daddr, owner, buf, trust)?;
        if info.magic != DA3_NODE_MAGIC {
            return Err(Error::BadMagic);
        }
        let buf = &buf[..sb.blocksize as usize];
        let n = DaNode { info, count: be16(buf, 56), level: be16(buf, 58), buf };
        if 64 + n.count as usize * 8 > buf.len() || n.level == 0 {
            return Err(Error::BadField("da node"));
        }
        Ok(n)
    }
    /// Entry `i`: (hashval, logical block in the fork).
    pub fn entry(&self, i: usize) -> (u32, u32) {
        (be32(self.buf, 64 + i * 8), be32(self.buf, 68 + i * 8))
    }
}

/// Free-index block (XDF3) of a node/btree directory.
#[derive(Debug, Clone, Copy)]
pub struct FreeBlock<'a> {
    pub hdr: Dir3Hdr,
    pub firstdb: i32,
    pub nvalid: i32,
    pub nused: i32,
    buf: &'a [u8],
}

impl<'a> FreeBlock<'a> {
    pub fn parse(sb: &Superblock, daddr: u64, owner: u64, buf: &'a [u8]) -> Result<FreeBlock<'a>> {
        let hdr = Dir3Hdr::parse(sb, daddr, owner, buf)?;
        if hdr.magic != DIR3_FREE_MAGIC {
            return Err(Error::BadMagic);
        }
        let buf = &buf[..sb.dirblksize() as usize];
        let f = FreeBlock {
            hdr,
            firstdb: be32(buf, 48) as i32,
            nvalid: be32(buf, 52) as i32,
            nused: be32(buf, 56) as i32,
            buf,
        };
        if f.nvalid < 0 || f.nused < 0 || f.nused > f.nvalid || DIR3_FREE_HDR_SIZE + f.nvalid as usize * 2 > buf.len() {
            return Err(Error::BadField("dir free block"));
        }
        Ok(f)
    }
    pub fn best(&self, i: usize) -> u16 {
        be16(self.buf, DIR3_FREE_HDR_SIZE + i * 2)
    }
}
