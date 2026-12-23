//! On-disk inode, version 3 only (book: "On-disk Inode", "Timestamps"). Layout: 176 byte core,
//! then the literal area holding the data fork [0, forkoff*8) and the attribute fork
//! [forkoff*8, end).

use crate::crc::verify_cksum;
use crate::error::{Error, Result};
use crate::feature::*;
use crate::sb::Superblock;
use crate::util::*;

pub const DINODE_MAGIC: u16 = 0x494e; // "IN"
pub const DINODE_CORE_SIZE: usize = 176;
pub const DINODE_CRC_OFF: usize = 100;

// di_format values
pub const FMT_DEV: u8 = 0;
pub const FMT_LOCAL: u8 = 1;
pub const FMT_EXTENTS: u8 = 2;
pub const FMT_BTREE: u8 = 3;
pub const FMT_UUID: u8 = 4;

// di_mode type bits
pub const S_IFMT: u16 = 0o170000;
pub const S_IFSOCK: u16 = 0o140000;
pub const S_IFLNK: u16 = 0o120000;
pub const S_IFREG: u16 = 0o100000;
pub const S_IFBLK: u16 = 0o060000;
pub const S_IFDIR: u16 = 0o040000;
pub const S_IFCHR: u16 = 0o020000;
pub const S_IFIFO: u16 = 0o010000;

// di_flags2 (bit positions confirmed with xfs_db: bigtime+nrext64 images read 0x18)
pub const DIFLAG2_DAX: u64 = 1 << 0;
pub const DIFLAG2_REFLINK: u64 = 1 << 1;
pub const DIFLAG2_COWEXTSIZE: u64 = 1 << 2;
pub const DIFLAG2_BIGTIME: u64 = 1 << 3;
pub const DIFLAG2_NREXT64: u64 = 1 << 4;

/// Seconds between the bigtime epoch (1901-12-13 20:45:52 UTC) and the Unix epoch.
const BIGTIME_EPOCH_OFFSET: i64 = 1 << 31;
/// Last second Linux stores with bigtime (2486-07-02 20:20:24 UTC).
const BIGTIME_MAX_SEC: i64 = 16_299_260_424;

/// Decoded timestamp: seconds since the Unix epoch and nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timestamp {
    pub sec: i64,
    pub nsec: u32,
}

impl Timestamp {
    /// Decode the raw big-endian 64-bit field. With bigtime it is a flat nanosecond counter from
    /// 1901-12-13 20:45:52 UTC; otherwise two signed/unsigned 32-bit halves (sec, nsec).
    pub fn decode(raw: u64, bigtime: bool) -> Timestamp {
        if bigtime {
            Timestamp {
                sec: (raw / 1_000_000_000) as i64 - BIGTIME_EPOCH_OFFSET,
                nsec: (raw % 1_000_000_000) as u32,
            }
        } else {
            Timestamp { sec: (raw >> 32) as u32 as i32 as i64, nsec: raw as u32 }
        }
    }
    /// A time outside the range of the format becomes its first or last second, as Linux clamps it
    /// (measured: 1901-12-13 20:45:52 to 2486-07-02 20:20:24 with bigtime, else the signed 32-bit range).
    pub fn encode(&self, bigtime: bool) -> u64 {
        let (min, max) = if bigtime { (-BIGTIME_EPOCH_OFFSET, BIGTIME_MAX_SEC) } else { (i32::MIN as i64, i32::MAX as i64) };
        let (sec, nsec) = if self.sec < min {
            (min, 0)
        } else if self.sec > max {
            (max, 0)
        } else {
            (self.sec, self.nsec as u64)
        };
        if bigtime {
            ((sec + BIGTIME_EPOCH_OFFSET) as u64) * 1_000_000_000 + nsec
        } else {
            ((sec as i32 as u32 as u64) << 32) | nsec
        }
    }
}

/// Most extents of a data fork (the 48-bit counter of NREXT64).
pub const MAX_EXTENTS: u64 = (1 << 48) - 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dinode {
    pub mode: u16,
    pub version: u8,
    pub format: u8,
    /// di_metatype when METADIR (unsupported), else the unused di_onlink.
    pub onlink: u16,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub projid: u32,
    pub flushiter: u16,
    pub atime: Timestamp,
    pub mtime: Timestamp,
    pub ctime: Timestamp,
    pub crtime: Timestamp,
    pub size: u64,
    pub nblocks: u64,
    pub extsize: u32,
    /// Data fork extent count (48 bit with NREXT64).
    pub nextents: u64,
    /// Attribute fork extent count (32 bit with NREXT64, else 16 bit).
    pub anextents: u32,
    pub forkoff: u8,
    pub aformat: u8,
    pub dmevmask: u32,
    pub dmstate: u16,
    pub flags: u16,
    pub gen: u32,
    pub next_unlinked: u32,
    pub crc: u32,
    pub changecount: u64,
    pub lsn: u64,
    pub flags2: u64,
    pub cowextsize: u32,
    pub ino: u64,
    pub uuid: [u8; 16],
}

impl Dinode {
    /// Parse and verify one inode slot (`buf.len()` >= sb.inodesize): magic, version 3, CRC,
    /// UUID, di_ino == `ino`, fork layout, extent count and flag consistency.
    pub fn parse(sb: &Superblock, ino: u64, buf: &[u8]) -> Result<Dinode> {
        let isz = sb.inodesize as usize;
        if buf.len() < isz || isz < DINODE_CORE_SIZE {
            return Err(Error::Short);
        }
        let b = &buf[..isz];
        if be16(b, 0) != DINODE_MAGIC {
            return Err(Error::BadMagic);
        }
        if u8at(b, 4) != 3 {
            return Err(Error::BadField("di_version"));
        }
        if !verify_cksum(b, DINODE_CRC_OFF) {
            return Err(Error::BadCrc);
        }
        let flags2 = be64(b, 120);
        let nr64 = flags2 & DIFLAG2_NREXT64 != 0;
        let big = flags2 & DIFLAG2_BIGTIME != 0;
        let d = Dinode {
            mode: be16(b, 2),
            version: 3,
            format: u8at(b, 5),
            onlink: be16(b, 6),
            uid: be32(b, 8),
            gid: be32(b, 12),
            nlink: be32(b, 16),
            projid: (be16(b, 22) as u32) << 16 | be16(b, 20) as u32,
            flushiter: if nr64 { 0 } else { be16(b, 30) },
            atime: Timestamp::decode(be64(b, 32), big),
            mtime: Timestamp::decode(be64(b, 40), big),
            ctime: Timestamp::decode(be64(b, 48), big),
            crtime: Timestamp::decode(be64(b, 144), big),
            size: be64(b, 56),
            nblocks: be64(b, 64),
            extsize: be32(b, 72),
            nextents: if nr64 { be64(b, 24) } else { be32(b, 76) as u64 },
            anextents: if nr64 { be32(b, 76) } else { be16(b, 80) as u32 },
            forkoff: u8at(b, 82),
            aformat: u8at(b, 83),
            dmevmask: be32(b, 84),
            dmstate: be16(b, 88),
            flags: be16(b, 90),
            gen: be32(b, 92),
            next_unlinked: be32(b, 96),
            crc: le32(b, DINODE_CRC_OFF),
            changecount: be64(b, 104),
            lsn: be64(b, 112),
            flags2,
            cowextsize: be32(b, 128),
            ino: be64(b, 152),
            uuid: uuid(b, 160),
        };
        if d.uuid != sb.block_uuid() {
            return Err(Error::BadUuid);
        }
        if d.ino != ino {
            return Err(Error::BadLocation);
        }
        // The per-inode flags must agree with the superblock features.
        if nr64 && sb.features_incompat & INCOMPAT_NREXT64 == 0 {
            return Err(Error::BadField("NREXT64 flag without feature"));
        }
        if big && sb.features_incompat & INCOMPAT_BIGTIME == 0 {
            return Err(Error::BadField("BIGTIME flag without feature"));
        }
        if d.forkoff as usize * 8 > isz - DINODE_CORE_SIZE {
            return Err(Error::BadField("di_forkoff"));
        }
        if d.mode != 0 {
            d.verify_forks(sb)?;
        }
        Ok(d)
    }

    fn verify_forks(&self, sb: &Superblock) -> Result<()> {
        let dsz = self.data_fork_size(sb);
        let asz = self.attr_fork_size(sb);
        if self.size > i64::MAX as u64 {
            return Err(Error::BadField("di_size"));
        }
        if self.nextents > MAX_EXTENTS {
            return Err(Error::BadField("di_nextents"));
        }
        match self.format {
            FMT_DEV => {
                if !matches!(self.mode & S_IFMT, S_IFCHR | S_IFBLK | S_IFSOCK | S_IFIFO) {
                    return Err(Error::BadField("di_format dev"));
                }
            }
            FMT_LOCAL => {
                if self.size as usize > dsz || !matches!(self.mode & S_IFMT, S_IFDIR | S_IFLNK) {
                    return Err(Error::BadField("di_format local"));
                }
            }
            FMT_EXTENTS => {
                if self.nextents > dsz as u64 / 16 {
                    return Err(Error::BadField("di_nextents"));
                }
            }
            FMT_BTREE => {
                if dsz < 4 + 16 {
                    return Err(Error::BadField("di_format btree"));
                }
            }
            _ => return Err(Error::BadField("di_format")),
        }
        if self.forkoff != 0 {
            match self.aformat {
                FMT_LOCAL => {}
                FMT_EXTENTS => {
                    if self.anextents as usize > asz / 16 {
                        return Err(Error::BadField("di_anextents"));
                    }
                }
                FMT_BTREE => {}
                _ => return Err(Error::BadField("di_aformat")),
            }
        }
        Ok(())
    }

    pub fn file_type(&self) -> u16 {
        self.mode & S_IFMT
    }
    pub fn is_dir(&self) -> bool {
        self.file_type() == S_IFDIR
    }
    pub fn is_reg(&self) -> bool {
        self.file_type() == S_IFREG
    }
    pub fn is_symlink(&self) -> bool {
        self.file_type() == S_IFLNK
    }
    pub fn has_attr_fork(&self) -> bool {
        self.forkoff != 0
    }
    /// Bytes available to the data fork.
    pub fn data_fork_size(&self, sb: &Superblock) -> usize {
        if self.forkoff != 0 {
            self.forkoff as usize * 8
        } else {
            sb.inodesize as usize - DINODE_CORE_SIZE
        }
    }
    pub fn attr_fork_size(&self, sb: &Superblock) -> usize {
        if self.forkoff != 0 {
            sb.inodesize as usize - DINODE_CORE_SIZE - self.forkoff as usize * 8
        } else {
            0
        }
    }
    /// Data fork bytes of the raw inode buffer.
    pub fn data_fork<'a>(&self, sb: &Superblock, buf: &'a [u8]) -> &'a [u8] {
        sub(buf, DINODE_CORE_SIZE, self.data_fork_size(sb))
    }
    /// Attribute fork bytes (empty without one).
    pub fn attr_fork<'a>(&self, sb: &Superblock, buf: &'a [u8]) -> &'a [u8] {
        if self.forkoff == 0 {
            return &[];
        }
        sub(buf, DINODE_CORE_SIZE + self.forkoff as usize * 8, self.attr_fork_size(sb))
    }
    /// Device number of a DEV-format inode (major, minor) from the data fork.
    pub fn dev(&self, fork: &[u8]) -> (u32, u32) {
        let d = be32(fork, 0);
        (d >> 18, d & 0x3ffff)
    }
}

/// Where inode `ino` lives: (AG number, AG block, byte offset in that block).
pub fn inode_location(sb: &Superblock, ino: u64) -> (u32, u32, usize) {
    (sb.ino_agno(ino), sb.ino_agbno(ino), sb.ino_slot(ino) as usize * sb.inodesize as usize)
}
