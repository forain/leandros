//! Extended attributes (book: "Extended Attributes", "Directory Parent Pointers"): shortform
//! (in the inode attribute fork), leaf blocks, remote value blocks, and the parent pointer
//! xattr (name = dirent name, value = parent inode + generation, namespace PARENT).
//! Node/btree attribute forks use the shared `DaNode` blocks of `dir.rs` over an extent map.

use crate::crc::verify_cksum;
use crate::dir::{hashname, Da3Info, ATTR3_LEAF_MAGIC};
use crate::error::{Error, Result};
use crate::sb::Superblock;
use crate::util::*;

// attribute flags (book: "Attribute Flags"; values confirmed against xfs_db on test images)
pub const ATTR_LOCAL: u8 = 0x01;
pub const ATTR_ROOT: u8 = 0x02;
pub const ATTR_SECURE: u8 = 0x04;
pub const ATTR_PARENT: u8 = 0x08;
pub const ATTR_INCOMPLETE: u8 = 0x80;

pub const ATTR3_LEAF_HDR_SIZE: usize = 80;
pub const RMT_HDR_SIZE: usize = 56;
pub const RMT_CRC_OFF: usize = 12;
pub const ATTR_RMT_MAGIC: u32 = u32::from_be_bytes(*b"XARM");
pub const SYMLINK_RMT_MAGIC: u32 = u32::from_be_bytes(*b"XSLM");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attr<'a> {
    pub name: &'a [u8],
    /// Inline value; empty for remote values (see `remote`).
    pub value: &'a [u8],
    pub flags: u8,
    /// Remote value: (first logical block in the attribute fork, value length).
    pub remote: Option<(u32, u32)>,
}

impl Attr<'_> {
    pub fn is_parent(&self) -> bool {
        self.flags & ATTR_PARENT != 0
    }
    pub fn is_incomplete(&self) -> bool {
        self.flags & ATTR_INCOMPLETE != 0
    }
    /// Namespace prefix as Linux shows it.
    pub fn namespace(&self) -> &'static str {
        if self.flags & ATTR_PARENT != 0 {
            "parent"
        } else if self.flags & ATTR_SECURE != 0 {
            "security"
        } else if self.flags & ATTR_ROOT != 0 {
            "trusted"
        } else {
            "user"
        }
    }
}

/// Parent pointer value (book: "Directory Parent Pointers", xfs_parent_rec).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParentRec {
    pub ino: u64,
    pub gen: u32,
}

impl ParentRec {
    pub fn parse(value: &[u8]) -> Result<ParentRec> {
        if value.len() != 12 {
            return Err(Error::BadField("parent pointer value"));
        }
        Ok(ParentRec { ino: be64(value, 0), gen: be32(value, 8) })
    }
}

/// Hash of a parent pointer attribute: dirent name hash XOR the high and low halves of the
/// parent inode number.
pub fn parent_hash(name: &[u8], parent_ino: u64) -> u32 {
    hashname(name) ^ (parent_ino >> 32) as u32 ^ parent_ino as u32
}

// ---------------- shortform ----------------

#[derive(Debug, Clone, Copy)]
pub struct SfAttrs<'a> {
    pub totsize: u16,
    pub count: u8,
    body: &'a [u8],
}

impl<'a> SfAttrs<'a> {
    /// `fork` is the attribute fork bytes of the inode.
    pub fn parse(fork: &'a [u8]) -> Result<SfAttrs<'a>> {
        // header: totsize (2), count (1), one pad byte; totsize includes the header
        if fork.len() < 4 {
            return Err(Error::Short);
        }
        let totsize = be16(fork, 0);
        if totsize as usize > fork.len() || totsize < 4 {
            return Err(Error::BadField("sf attr totsize"));
        }
        let a = SfAttrs { totsize, count: u8at(fork, 2), body: &fork[4..totsize as usize] };
        let mut n = 0;
        for e in a.iter() {
            e?;
            n += 1;
        }
        if n != a.count as usize {
            return Err(Error::BadField("sf attr count"));
        }
        Ok(a)
    }
    pub fn iter(&self) -> SfAttrIter<'a> {
        SfAttrIter { rest: self.body, left: self.count as usize }
    }
}

pub struct SfAttrIter<'a> {
    rest: &'a [u8],
    left: usize,
}

impl<'a> Iterator for SfAttrIter<'a> {
    type Item = Result<Attr<'a>>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.left == 0 {
            return None;
        }
        self.left -= 1;
        let r = self.rest;
        let (nl, vl, flags) = (u8at(r, 0) as usize, u8at(r, 1) as usize, u8at(r, 2));
        if nl == 0 || 3 + nl + vl > r.len() {
            self.left = 0;
            return Some(Err(Error::BadField("sf attr entry")));
        }
        let a = Attr { name: &r[3..3 + nl], value: &r[3 + nl..3 + nl + vl], flags, remote: None };
        self.rest = &r[3 + nl + vl..];
        Some(Ok(a))
    }
}

// ---------------- leaf block ----------------

#[derive(Debug, Clone, Copy)]
pub struct AttrLeaf<'a> {
    pub info: Da3Info,
    pub count: u16,
    pub usedbytes: u16,
    pub firstused: u16,
    pub holes: u8,
    pub freemap: [(u16, u16); 3],
    buf: &'a [u8],
}

impl<'a> AttrLeaf<'a> {
    pub fn parse(sb: &Superblock, daddr: u64, owner: u64, buf: &'a [u8]) -> Result<AttrLeaf<'a>> {
        let info = Da3Info::parse(sb, daddr, owner, buf)?;
        if info.magic != ATTR3_LEAF_MAGIC {
            return Err(Error::BadMagic);
        }
        let buf = &buf[..sb.blocksize as usize];
        let mut freemap = [(0u16, 0u16); 3];
        for (i, f) in freemap.iter_mut().enumerate() {
            *f = (be16(buf, 64 + i * 4), be16(buf, 66 + i * 4));
        }
        let l = AttrLeaf {
            info,
            count: be16(buf, 56),
            usedbytes: be16(buf, 58),
            firstused: be16(buf, 60),
            holes: u8at(buf, 62),
            freemap,
            buf,
        };
        if ATTR3_LEAF_HDR_SIZE + l.count as usize * 8 > buf.len() || l.firstused as usize > buf.len() {
            return Err(Error::BadField("attr leaf count"));
        }
        // Validate every entry now so iteration cannot step outside the block.
        for i in 0..l.count as usize {
            l.entry(i)?;
        }
        Ok(l)
    }

    /// Entry `i` in hash order, decoded from the name area.
    pub fn entry(&self, i: usize) -> Result<(u32, Attr<'a>)> {
        let b = self.buf;
        let e = ATTR3_LEAF_HDR_SIZE + i * 8;
        let hash = be32(b, e);
        let idx = be16(b, e + 4) as usize;
        let flags = u8at(b, e + 6);
        let bad = Error::BadField("attr leaf name");
        if flags & ATTR_LOCAL != 0 {
            let vl = be16(b, idx) as usize;
            let nl = u8at(b, idx + 2) as usize;
            if idx < ATTR3_LEAF_HDR_SIZE || idx + 3 + nl + vl > b.len() || nl == 0 {
                return Err(bad);
            }
            Ok((hash, Attr { name: &b[idx + 3..idx + 3 + nl], value: &b[idx + 3 + nl..idx + 3 + nl + vl], flags, remote: None }))
        } else {
            let nl = u8at(b, idx + 8) as usize;
            if idx < ATTR3_LEAF_HDR_SIZE || idx + 9 + nl > b.len() || nl == 0 {
                return Err(bad);
            }
            Ok((hash, Attr { name: &b[idx + 9..idx + 9 + nl], value: &[], flags, remote: Some((be32(b, idx), be32(b, idx + 4))) }))
        }
    }
}

// ---------------- remote value / remote symlink blocks ----------------

/// Header of a remote attribute value block (XARM) or remote symlink block (XSLM); both carry
/// the same 56 byte header. The payload follows it; `bytes` of the block are in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RmtHdr {
    pub magic: u32,
    pub offset: u32,
    pub bytes: u32,
    pub crc: u32,
    pub uuid: [u8; 16],
    pub owner: u64,
    pub blkno: u64,
    pub lsn: u64,
}

impl RmtHdr {
    /// `magic` selects XARM vs XSLM; `buf` is one filesystem block read at `daddr`.
    pub fn parse(sb: &Superblock, magic: u32, daddr: u64, owner: u64, buf: &[u8]) -> Result<RmtHdr> {
        let bs = sb.blocksize as usize;
        if buf.len() < bs {
            return Err(Error::Short);
        }
        if be32(buf, 0) != magic {
            return Err(Error::BadMagic);
        }
        if !verify_cksum(&buf[..bs], RMT_CRC_OFF) {
            return Err(Error::BadCrc);
        }
        let h = RmtHdr {
            magic,
            offset: be32(buf, 4),
            bytes: be32(buf, 8),
            crc: le32(buf, RMT_CRC_OFF),
            uuid: uuid(buf, 16),
            owner: be64(buf, 32),
            blkno: be64(buf, 40),
            lsn: be64(buf, 48),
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
        if h.bytes as usize > bs - RMT_HDR_SIZE {
            return Err(Error::BadField("rmt bytes"));
        }
        Ok(h)
    }
    /// Payload bytes of a block already verified with [`RmtHdr::parse`].
    pub fn payload<'a>(&self, buf: &'a [u8]) -> &'a [u8] {
        sub(buf, RMT_HDR_SIZE, self.bytes as usize)
    }
}
