//! Superblock, feature gate, geometry, group descriptors.
use crate::crc::{crc16, crc32c};
use crate::error::{Error, Result};
use crate::util::*;

pub const MAGIC: u16 = 0xEF53;
pub const SB_OFFSET: u64 = 1024;
pub const SB_SIZE: usize = 1024;

pub const COMPAT_HAS_JOURNAL: u32 = 0x4;
pub const COMPAT_SPARSE_SUPER2: u32 = 0x200;

pub const INCOMPAT_FILETYPE: u32 = 0x2;
pub const INCOMPAT_RECOVER: u32 = 0x4;
pub const INCOMPAT_JOURNAL_DEV: u32 = 0x8;
pub const INCOMPAT_META_BG: u32 = 0x10;
pub const INCOMPAT_EXTENTS: u32 = 0x40;
pub const INCOMPAT_64BIT: u32 = 0x80;
pub const INCOMPAT_MMP: u32 = 0x100;
pub const INCOMPAT_FLEX_BG: u32 = 0x200;
pub const INCOMPAT_EA_INODE: u32 = 0x400;
pub const INCOMPAT_CSUM_SEED: u32 = 0x2000;
pub const INCOMPAT_LARGEDIR: u32 = 0x4000;
pub const INCOMPAT_INLINE_DATA: u32 = 0x8000;
pub const INCOMPAT_ENCRYPT: u32 = 0x1_0000;
pub const INCOMPAT_CASEFOLD: u32 = 0x2_0000;
/// Everything this reader understands. Encrypted objects answer `NoKey`; case-insensitive volumes are refused (their
/// lookups need the Unicode tables).
pub const INCOMPAT_OK: u32 = INCOMPAT_FILETYPE | INCOMPAT_RECOVER | INCOMPAT_META_BG | INCOMPAT_EXTENTS | INCOMPAT_64BIT
    | INCOMPAT_MMP | INCOMPAT_FLEX_BG | INCOMPAT_EA_INODE | INCOMPAT_CSUM_SEED | INCOMPAT_LARGEDIR | INCOMPAT_INLINE_DATA
    | INCOMPAT_ENCRYPT;

pub const RO_SPARSE_SUPER: u32 = 0x1;
pub const RO_HUGE_FILE: u32 = 0x8;
pub const RO_GDT_CSUM: u32 = 0x10;
pub const RO_BIGALLOC: u32 = 0x200;
pub const RO_METADATA_CSUM: u32 = 0x400;
/// Read-only-compatible bits with a known meaning. By the definition of the format an unknown one does not change how a
/// volume is read; the caller may log it, a writer must refuse it.
pub const RO_KNOWN: u32 = 0x1_FFFF;

const EXT2_INCOMPAT: u32 = INCOMPAT_FILETYPE | INCOMPAT_META_BG;
const EXT3_INCOMPAT: u32 = EXT2_INCOMPAT | INCOMPAT_RECOVER;

/// The type name a mount asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Ext2,
    Ext3,
    Ext4,
}

#[derive(Clone, Debug)]
pub struct Super {
    pub inodes_count: u32,
    pub blocks_count: u64,
    pub r_blocks_count: u64,
    pub first_data_block: u32,
    pub block_bits: u32,
    pub cluster_bits: u32,
    pub blocks_per_group: u32,
    pub inodes_per_group: u32,
    pub first_ino: u32,
    pub inode_size: u32,
    pub desc_size: u32,
    pub compat: u32,
    pub incompat: u32,
    pub ro_compat: u32,
    pub uuid: [u8; 16],
    pub journal_inum: u32,
    pub hash_seed: [u32; 4],
    pub hash_unsigned: bool,
    pub first_meta_bg: u32,
    pub reserved_gdt: u32,
    pub backup_bgs: [u32; 2],
    pub overhead_clusters: u32,
    pub groups: u32,
    /// Seed of every metadata checksum.
    pub csum_seed: u32,
}

/// One group descriptor, the fields a reader uses.
#[derive(Clone, Copy, Debug)]
pub struct Group {
    pub inode_table: u64,
    pub free_clusters: u32,
    pub free_inodes: u32,
    pub flags: u16,
    pub itable_unused: u32,
}
pub const BG_INODE_UNINIT: u16 = 1;

const BAD: Error = Error::Corrupt("superblock geometry");

impl Super {
    /// Parse and check the 1024 bytes at offset 1024 of a volume on a device of `dev_bytes` bytes.
    pub fn parse(b: &[u8], dev_bytes: u64) -> Result<Super> {
        if b.len() < SB_SIZE || le16(b, 0x38)? != MAGIC {
            return Err(Error::NotExt);
        }
        let rev = le32(b, 0x4C)?;
        // revision 0 volumes have no feature words and fixed sizes
        let (compat, incompat, ro_compat) = if rev == 0 { (0, 0, 0) } else { (le32(b, 0x5C)?, le32(b, 0x60)?, le32(b, 0x64)?) };
        // Feature words first: an unknown bit may change the meaning of everything below, the checksum included.
        if incompat & INCOMPAT_JOURNAL_DEV != 0 {
            return Err(Error::Unsupported("this device is an external journal"));
        }
        if incompat & INCOMPAT_CASEFOLD != 0 {
            return Err(Error::Unsupported("case-insensitive directories (casefold)"));
        }
        if incompat & !INCOMPAT_OK != 0 {
            return Err(Error::Incompat(incompat & !INCOMPAT_OK));
        }
        if ro_compat & RO_METADATA_CSUM != 0 {
            if u8_at(b, 0x175)? != 1 {
                return Err(Error::Unsupported("metadata checksum type"));
            }
            if crc32c(!0, sub(b, 0, 0x3FC)?) != le32(b, 0x3FC)? {
                return Err(Error::BadCrc("superblock"));
            }
        }
        let log_block = le32(b, 0x18)?;
        if log_block > 6 {
            return Err(BAD);
        }
        let block_bits = 10 + log_block;
        let bigalloc = ro_compat & RO_BIGALLOC != 0;
        let log_cluster = if bigalloc { le32(b, 0x1C)? } else { log_block };
        if log_cluster < log_block || log_cluster > 20 {
            return Err(BAD);
        }
        let is64 = incompat & INCOMPAT_64BIT != 0;
        let hi = |o: usize| -> Result<u64> { if is64 { Ok((le32(b, o)? as u64) << 32) } else { Ok(0) } };
        let (inode_size, first_ino) = if rev == 0 { (128, 11) } else { (le16(b, 0x58)? as u32, le32(b, 0x54)?) };
        let desc_size = if is64 { le16(b, 0xFE)? as u32 } else { 32 };
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(sub(b, 0x68, 16)?);
        let s = Super {
            inodes_count: le32(b, 0)?,
            blocks_count: le32(b, 4)? as u64 | hi(0x150)?,
            r_blocks_count: le32(b, 8)? as u64 | hi(0x154)?,
            first_data_block: le32(b, 0x14)?,
            block_bits,
            cluster_bits: log_cluster - log_block,
            blocks_per_group: le32(b, 0x20)?,
            inodes_per_group: le32(b, 0x28)?,
            first_ino,
            inode_size,
            desc_size,
            compat,
            incompat,
            ro_compat,
            uuid,
            journal_inum: le32(b, 0xE0)?,
            hash_seed: [le32(b, 0xEC)?, le32(b, 0xF0)?, le32(b, 0xF4)?, le32(b, 0xF8)?],
            hash_unsigned: le32(b, 0x160)? & 2 != 0,
            first_meta_bg: le32(b, 0x104)?,
            reserved_gdt: le16(b, 0xCE)? as u32,
            backup_bgs: [le32(b, 0x24C)?, le32(b, 0x250)?],
            overhead_clusters: le32(b, 0x248)?,
            groups: 0,
            csum_seed: if incompat & INCOMPAT_CSUM_SEED != 0 { le32(b, 0x270)? } else { crc32c(!0, &uuid) },
        };
        s.check(dev_bytes)
    }

    fn check(mut self, dev_bytes: u64) -> Result<Super> {
        let bs = self.block_size() as u32;
        if !self.inode_size.is_power_of_two() || self.inode_size < 128 || self.inode_size > bs {
            return Err(BAD);
        }
        if !self.desc_size.is_power_of_two() || self.desc_size > 1024 || self.desc_size > bs
            || self.desc_size < if self.has_incompat(INCOMPAT_64BIT) { 64 } else { 32 }
        {
            return Err(BAD);
        }
        let bits = bs as u64 * 8;
        let clusters = self.blocks_per_group >> self.cluster_bits;
        if clusters == 0 || clusters as u64 > bits || clusters << self.cluster_bits != self.blocks_per_group {
            return Err(BAD);
        }
        if self.inodes_per_group == 0 || self.inodes_per_group as u64 > bits || self.inodes_per_group < bs / self.inode_size {
            return Err(BAD);
        }
        // block 0 of a volume with 1 KiB blocks is the boot block (bigalloc counts it as part of the first cluster)
        let first_ok = match self.first_data_block {
            0 => self.block_bits != 10 || self.has_ro(RO_BIGALLOC),
            1 => self.block_bits == 10,
            _ => false,
        };
        if !first_ok || self.blocks_count <= self.first_data_block as u64 || self.first_ino < 11 {
            return Err(BAD);
        }
        if self.blocks_count > dev_bytes >> self.block_bits {
            return Err(Error::Corrupt("the file system is larger than the device"));
        }
        let groups = (self.blocks_count - self.first_data_block as u64).div_ceil(self.blocks_per_group as u64);
        self.groups = u32::try_from(groups).map_err(|_| BAD)?;
        if self.groups as u64 * self.inodes_per_group as u64 != self.inodes_count as u64 {
            return Err(BAD);
        }
        Ok(self)
    }

    pub fn block_size(&self) -> usize { 1usize << self.block_bits }
    pub fn has_incompat(&self, f: u32) -> bool { self.incompat & f != 0 }
    pub fn has_ro(&self, f: u32) -> bool { self.ro_compat & f != 0 }
    pub fn metadata_csum(&self) -> bool { self.has_ro(RO_METADATA_CSUM) }
    /// Read-only-compatible feature bits without a known meaning.
    pub fn unknown_ro(&self) -> u32 { self.ro_compat & !RO_KNOWN }
    /// Are `n` blocks from `blk` on inside the volume (and not the boot block)?
    pub fn block_ok(&self, blk: u64, n: u64) -> bool {
        blk != 0 && blk >= self.first_data_block as u64 && blk.checked_add(n).is_some_and(|e| e <= self.blocks_count)
    }

    /// Can a read-only mount of type `k` show this volume? `ext2` and `ext3` refuse the incompatible features those formats do
    /// not have (read-only-compatible ones do not matter for reading, as on Linux).
    pub fn check_kind(&self, k: Kind) -> Result<()> {
        let (inc, name) = match k {
            Kind::Ext4 => return Ok(()),
            Kind::Ext3 if self.compat & COMPAT_HAS_JOURNAL == 0 => return Err(Error::Unsupported("ext3 without a journal")),
            Kind::Ext3 => (EXT3_INCOMPAT, "features ext3 does not have"),
            Kind::Ext2 => (EXT2_INCOMPAT, "features ext2 does not have"),
        };
        if self.incompat & !inc != 0 { Err(Error::Unsupported(name)) } else { Ok(()) }
    }

    pub(crate) fn descs_per_block(&self) -> u32 { self.block_size() as u32 / self.desc_size }
    pub fn group_first_block(&self, g: u32) -> u64 { self.first_data_block as u64 + g as u64 * self.blocks_per_group as u64 }

    /// Does group `g` hold a copy of the superblock?
    pub fn has_super(&self, g: u32) -> bool {
        if g == 0 {
            return true;
        }
        if self.compat & COMPAT_SPARSE_SUPER2 != 0 {
            return self.backup_bgs.contains(&g);
        }
        if g == 1 || !self.has_ro(RO_SPARSE_SUPER) {
            return true;
        }
        [3u32, 5, 7].iter().any(|b| {
            let mut n = g;
            while n % b == 0 {
                n /= b;
            }
            n == 1
        })
    }

    /// (block, offset in it) of the descriptor of group `g`.
    pub fn desc_pos(&self, g: u32) -> (u64, usize) {
        let dpb = self.descs_per_block();
        let nr = g / dpb;
        let off = (g % dpb * self.desc_size) as usize;
        if !self.has_incompat(INCOMPAT_META_BG) || nr < self.first_meta_bg {
            // after the superblock, which is in block 1 of a volume with 1 KiB blocks and in block 0 otherwise
            return ((self.block_bits == 10) as u64 + nr as u64 + 1, off);
        }
        let bg = nr * dpb;
        let mut skip = self.has_super(bg) as u64;
        if self.block_bits == 10 && nr == 0 && self.first_data_block == 0 {
            skip += 1;
        }
        (self.group_first_block(bg) + skip, off)
    }

    /// Parse and check the descriptor `d` (`desc_size` bytes) of group `g`.
    pub fn parse_desc(&self, g: u32, d: &[u8]) -> Result<Group> {
        let stored = le16(d, 0x1E)?;
        if self.metadata_csum() {
            let c = crc32c(self.csum_seed, &g.to_le_bytes());
            let c = crc32c(c, sub(d, 0, 0x1E)?);
            let c = crc32c(c, &[0, 0]);
            let c = crc32c(c, d.get(0x20..).unwrap_or(&[]));
            if c as u16 != stored {
                return Err(Error::BadCrc("group descriptor"));
            }
        } else if self.has_ro(RO_GDT_CSUM) {
            let c = crc16(crc16(!0, &self.uuid), &g.to_le_bytes());
            let c = crc16(crc16(c, sub(d, 0, 0x1E)?), d.get(0x20..).unwrap_or(&[]));
            if c != stored {
                return Err(Error::BadCrc("group descriptor"));
            }
        }
        let wide = self.has_incompat(INCOMPAT_64BIT) && d.len() >= 64;
        let hi16 = |o: usize| -> Result<u32> { if wide { Ok((le16(d, o)? as u32) << 16) } else { Ok(0) } };
        let csum = self.has_ro(RO_GDT_CSUM | RO_METADATA_CSUM);
        let gd = Group {
            inode_table: le32(d, 8)? as u64 | if wide { (le32(d, 0x28)? as u64) << 32 } else { 0 },
            free_clusters: le16(d, 0xC)? as u32 | hi16(0x2C)?,
            free_inodes: le16(d, 0xE)? as u32 | hi16(0x2E)?,
            // without descriptor checksums these two fields have no meaning
            flags: if csum { le16(d, 0x12)? } else { 0 },
            itable_unused: if csum { le16(d, 0x1C)? as u32 | hi16(0x32)? } else { 0 },
        };
        let itb = (self.inodes_per_group as u64 * self.inode_size as u64).div_ceil(self.block_size() as u64);
        if !self.block_ok(gd.inode_table, itb) {
            return Err(Error::Corrupt("group descriptor: inode table outside the volume"));
        }
        Ok(gd)
    }

    /// Blocks holding file system structures, which `statfs` does not count (`journal_blocks`: length of an internal journal).
    pub fn overhead(&self, journal_blocks: u64) -> u64 {
        if self.overhead_clusters != 0 {
            let o = (self.overhead_clusters as u64) << self.cluster_bits;
            if o < self.blocks_count {
                return o;
            }
        }
        let gdb = self.groups.div_ceil(self.descs_per_block()) as u64;
        let itb = (self.inodes_per_group as u64 * self.inode_size as u64).div_ceil(self.block_size() as u64);
        let meta_bg = self.has_incompat(INCOMPAT_META_BG);
        let dpb = self.descs_per_block();
        let mut sum = self.first_data_block as u64 + journal_blocks;
        for g in 0..self.groups {
            sum += 2 + itb;
            let sup = self.has_super(g);
            if sup {
                sum += 1 + self.reserved_gdt as u64;
            }
            let nr = g / dpb;
            if meta_bg && nr >= self.first_meta_bg {
                // the first, second and last group of a meta group hold its one descriptor block
                sum += matches!(g % dpb, 0 | 1) as u64 + (g % dpb == dpb - 1 && dpb > 2) as u64;
            } else if sup {
                sum += if meta_bg { self.first_meta_bg as u64 } else { gdb };
            }
        }
        sum.min(self.blocks_count)
    }
}
