//! AG header sectors (book: "Allocation Groups"): AGF, AGI, AGFL. Each is one sector at a fixed
//! position (sector 1, 2, 3 of the AG), so there is no blkno/owner field; the AG number is the
//! check ("agf_seqno", "agi_seqno", "agfl_seqno").

use crate::crc::verify_cksum;
use crate::error::{Error, Result};
use crate::sb::Superblock;
use crate::util::*;

pub const AGF_MAGIC: u32 = u32::from_be_bytes(*b"XAGF");
pub const AGI_MAGIC: u32 = u32::from_be_bytes(*b"XAGI");
pub const AGFL_MAGIC: u32 = u32::from_be_bytes(*b"XAFL");
pub const AGF_CRC_OFF: usize = 216;
pub const AGI_CRC_OFF: usize = 312;
pub const AGFL_CRC_OFF: usize = 32;
/// Size of the V5 AGFL header (magic, seqno, uuid, lsn, crc); the block array follows.
pub const AGFL_HDR_SIZE: usize = 36;
pub const AGI_UNLINKED_BUCKETS: usize = 64;

/// Indices into `agf_roots` / `agf_levels`.
pub const BTNUM_BNO: usize = 0;
pub const BTNUM_CNT: usize = 1;
pub const BTNUM_RMAP: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agf {
    pub seqno: u32,
    pub length: u32,
    pub roots: [u32; 3],
    pub levels: [u32; 3],
    pub flfirst: u32,
    pub fllast: u32,
    pub flcount: u32,
    pub freeblks: u32,
    pub longest: u32,
    pub btreeblks: u32,
    pub uuid: [u8; 16],
    pub rmap_blocks: u32,
    pub refcount_blocks: u32,
    pub refcount_root: u32,
    pub refcount_level: u32,
    pub lsn: u64,
    pub crc: u32,
}

impl Agf {
    pub fn parse(sb: &Superblock, agno: u32, b: &[u8]) -> Result<Agf> {
        let n = sb.sectsize as usize;
        if b.len() < n || n < 224 {
            return Err(Error::Short);
        }
        let b = &b[..n];
        if be32(b, 0) != AGF_MAGIC {
            return Err(Error::BadMagic);
        }
        if !verify_cksum(b, AGF_CRC_OFF) {
            return Err(Error::BadCrc);
        }
        if be32(b, 4) != 1 {
            return Err(Error::BadField("agf_versionnum"));
        }
        let a = Agf {
            seqno: be32(b, 8),
            length: be32(b, 12),
            roots: [be32(b, 16), be32(b, 20), be32(b, 24)],
            levels: [be32(b, 28), be32(b, 32), be32(b, 36)],
            flfirst: be32(b, 40),
            fllast: be32(b, 44),
            flcount: be32(b, 48),
            freeblks: be32(b, 52),
            longest: be32(b, 56),
            btreeblks: be32(b, 60),
            uuid: uuid(b, 64),
            rmap_blocks: be32(b, 80),
            refcount_blocks: be32(b, 84),
            refcount_root: be32(b, 88),
            refcount_level: be32(b, 92),
            lsn: be64(b, 208),
            crc: le32(b, AGF_CRC_OFF),
        };
        if a.uuid != sb.block_uuid() {
            return Err(Error::BadUuid);
        }
        if a.seqno != agno {
            return Err(Error::BadLocation);
        }
        if a.length != sb.ag_blocks(agno) {
            return Err(Error::BadField("agf_length"));
        }
        if a.flfirst >= agfl_size(sb) as u32 || a.fllast >= agfl_size(sb) as u32 {
            return Err(Error::BadField("agf fl index"));
        }
        Ok(a)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agi {
    pub seqno: u32,
    pub length: u32,
    pub count: u32,
    pub root: u32,
    pub level: u32,
    pub freecount: u32,
    pub newino: u32,
    pub dirino: u32,
    pub unlinked: [u32; AGI_UNLINKED_BUCKETS],
    pub uuid: [u8; 16],
    pub crc: u32,
    pub lsn: u64,
    pub free_root: u32,
    pub free_level: u32,
    pub iblocks: u32,
    pub fblocks: u32,
}

impl Agi {
    pub fn parse(sb: &Superblock, agno: u32, b: &[u8]) -> Result<Agi> {
        let n = sb.sectsize as usize;
        if b.len() < n || n < 344 {
            return Err(Error::Short);
        }
        let b = &b[..n];
        if be32(b, 0) != AGI_MAGIC {
            return Err(Error::BadMagic);
        }
        if !verify_cksum(b, AGI_CRC_OFF) {
            return Err(Error::BadCrc);
        }
        if be32(b, 4) != 1 {
            return Err(Error::BadField("agi_versionnum"));
        }
        let mut unlinked = [0u32; AGI_UNLINKED_BUCKETS];
        for (i, u) in unlinked.iter_mut().enumerate() {
            *u = be32(b, 40 + i * 4);
        }
        let a = Agi {
            seqno: be32(b, 8),
            length: be32(b, 12),
            count: be32(b, 16),
            root: be32(b, 20),
            level: be32(b, 24),
            freecount: be32(b, 28),
            newino: be32(b, 32),
            dirino: be32(b, 36),
            unlinked,
            uuid: uuid(b, 296),
            crc: le32(b, AGI_CRC_OFF),
            lsn: be64(b, 320),
            free_root: be32(b, 328),
            free_level: be32(b, 332),
            iblocks: be32(b, 336),
            fblocks: be32(b, 340),
        };
        if a.uuid != sb.block_uuid() {
            return Err(Error::BadUuid);
        }
        if a.seqno != agno {
            return Err(Error::BadLocation);
        }
        if a.length != sb.ag_blocks(agno) {
            return Err(Error::BadField("agi_length"));
        }
        if a.freecount > a.count {
            return Err(Error::BadField("agi_freecount"));
        }
        Ok(a)
    }
}

/// Number of block pointers an AGFL sector holds.
pub fn agfl_size(sb: &Superblock) -> usize {
    (sb.sectsize as usize - AGFL_HDR_SIZE) / 4
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agfl<'a> {
    pub seqno: u32,
    pub uuid: [u8; 16],
    pub lsn: u64,
    pub crc: u32,
    entries: &'a [u8],
}

impl<'a> Agfl<'a> {
    pub fn parse(sb: &Superblock, agno: u32, b: &'a [u8]) -> Result<Agfl<'a>> {
        let n = sb.sectsize as usize;
        if b.len() < n {
            return Err(Error::Short);
        }
        let b = &b[..n];
        if be32(b, 0) != AGFL_MAGIC {
            return Err(Error::BadMagic);
        }
        if !verify_cksum(b, AGFL_CRC_OFF) {
            return Err(Error::BadCrc);
        }
        let a = Agfl {
            seqno: be32(b, 4),
            uuid: uuid(b, 8),
            lsn: be64(b, 24),
            crc: le32(b, AGFL_CRC_OFF),
            entries: &b[AGFL_HDR_SIZE..],
        };
        if a.uuid != sb.block_uuid() {
            return Err(Error::BadUuid);
        }
        if a.seqno != agno {
            return Err(Error::BadLocation);
        }
        Ok(a)
    }
    /// AG block number stored in slot `i` of the circular list.
    pub fn block(&self, i: usize) -> u32 {
        be32(self.entries, i * 4)
    }
    /// Active free list blocks in order, given the AGF's flfirst/flcount (circular).
    pub fn active(&self, agf: &Agf) -> impl Iterator<Item = u32> + '_ {
        let n = self.entries.len() / 4;
        let first = agf.flfirst as usize;
        (0..agf.flcount as usize).map(move |k| self.block((first + k) % n.max(1)))
    }
}
