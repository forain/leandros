//! Superblock (book: "Superblocks"), V5 only, plus the filesystem geometry arithmetic derived
//! from it (inode numbers, AG relative block numbers, 512-byte disk addresses).

use crate::crc::verify_cksum;
use crate::error::{Error, Result};
use crate::feature::*;
use crate::util::*;

pub const SB_MAGIC: u32 = u32::from_be_bytes(*b"XFSB");
/// Byte offset of sb_crc.
pub const SB_CRC_OFF: usize = 224;
/// Bytes the parser needs (V5 superblock ends at 304 with the metadir/zoned fields).
pub const SB_MIN_SIZE: usize = 304;
/// "null" inode / block number on disk.
pub const NULLFSINO: u64 = u64::MAX;
pub const NULLAGBLOCK: u32 = u32::MAX;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Superblock {
    pub blocksize: u32,
    pub dblocks: u64,
    pub rblocks: u64,
    pub rextents: u64,
    pub uuid: [u8; 16],
    pub logstart: u64,
    pub rootino: u64,
    pub rbmino: u64,
    pub rsumino: u64,
    pub rextsize: u32,
    pub agblocks: u32,
    pub agcount: u32,
    pub rbmblocks: u32,
    pub logblocks: u32,
    pub versionnum: u16,
    pub sectsize: u16,
    pub inodesize: u16,
    pub inopblock: u16,
    pub fname: [u8; 12],
    pub blocklog: u8,
    pub sectlog: u8,
    pub inodelog: u8,
    pub inopblog: u8,
    pub agblklog: u8,
    pub rextslog: u8,
    pub inprogress: u8,
    pub imax_pct: u8,
    pub icount: u64,
    pub ifree: u64,
    pub fdblocks: u64,
    pub frextents: u64,
    pub uquotino: u64,
    pub gquotino: u64,
    pub qflags: u16,
    pub flags: u8,
    pub shared_vn: u8,
    pub inoalignmt: u32,
    pub unit: u32,
    pub width: u32,
    pub dirblklog: u8,
    pub logsectlog: u8,
    pub logsectsize: u16,
    pub logsunit: u32,
    pub features2: u32,
    pub bad_features2: u32,
    pub features_compat: u32,
    pub features_ro_compat: u32,
    pub features_incompat: u32,
    pub features_log_incompat: u32,
    pub crc: u32,
    pub spino_align: u32,
    pub pquotino: u64,
    pub lsn: u64,
    pub meta_uuid: [u8; 16],
    pub metadirino: u64,
    pub rgcount: u32,
    pub rgextents: u32,
    pub rgblklog: u8,
    pub rtstart: u64,
    pub rtreserved: u64,
}

fn ceil_log2(v: u32) -> u8 {
    let mut l = 0u8;
    while l < 32 && (1u64 << l) < v as u64 {
        l += 1;
    }
    l
}

impl Superblock {
    /// Structural parse of sector 0 of AG `n`: magic, V5 version, CRC, geometry sanity. Does
    /// not look at feature bits beyond what the structure needs; call [`Superblock::gate`].
    pub fn parse(b: &[u8]) -> Result<Superblock> {
        if b.len() < SB_MIN_SIZE {
            return Err(Error::Short);
        }
        if be32(b, 0) != SB_MAGIC {
            return Err(Error::BadMagic);
        }
        let versionnum = be16(b, 100);
        if versionnum & VERSION_NUMBITS != 5 {
            return Err(Error::Unsupported("not a V5 filesystem"));
        }
        let sectsize = be16(b, 102);
        if sectsize < 512 || !sectsize.is_power_of_two() || b.len() < sectsize as usize {
            return Err(Error::BadField("sectsize"));
        }
        if !verify_cksum(&b[..sectsize as usize], SB_CRC_OFF) {
            return Err(Error::BadCrc);
        }
        let mut fname = [0u8; 12];
        fname.copy_from_slice(sub(b, 108, 12));
        let sb = Superblock {
            blocksize: be32(b, 4),
            dblocks: be64(b, 8),
            rblocks: be64(b, 16),
            rextents: be64(b, 24),
            uuid: uuid(b, 32),
            logstart: be64(b, 48),
            rootino: be64(b, 56),
            rbmino: be64(b, 64),
            rsumino: be64(b, 72),
            rextsize: be32(b, 80),
            agblocks: be32(b, 84),
            agcount: be32(b, 88),
            rbmblocks: be32(b, 92),
            logblocks: be32(b, 96),
            versionnum,
            sectsize,
            inodesize: be16(b, 104),
            inopblock: be16(b, 106),
            fname,
            blocklog: u8at(b, 120),
            sectlog: u8at(b, 121),
            inodelog: u8at(b, 122),
            inopblog: u8at(b, 123),
            agblklog: u8at(b, 124),
            rextslog: u8at(b, 125),
            inprogress: u8at(b, 126),
            imax_pct: u8at(b, 127),
            icount: be64(b, 128),
            ifree: be64(b, 136),
            fdblocks: be64(b, 144),
            frextents: be64(b, 152),
            uquotino: be64(b, 160),
            gquotino: be64(b, 168),
            qflags: be16(b, 176),
            flags: u8at(b, 178),
            shared_vn: u8at(b, 179),
            inoalignmt: be32(b, 180),
            unit: be32(b, 184),
            width: be32(b, 188),
            dirblklog: u8at(b, 192),
            logsectlog: u8at(b, 193),
            logsectsize: be16(b, 194),
            logsunit: be32(b, 196),
            features2: be32(b, 200),
            bad_features2: be32(b, 204),
            features_compat: be32(b, 208),
            features_ro_compat: be32(b, 212),
            features_incompat: be32(b, 216),
            features_log_incompat: be32(b, 220),
            crc: le32(b, SB_CRC_OFF),
            spino_align: be32(b, 228),
            pquotino: be64(b, 232),
            lsn: be64(b, 240),
            meta_uuid: uuid(b, 248),
            metadirino: be64(b, 264),
            rgcount: be32(b, 272),
            rgextents: be32(b, 276),
            rgblklog: u8at(b, 280),
            rtstart: be64(b, 288),
            rtreserved: be64(b, 296),
        };
        sb.validate_geometry()?;
        Ok(sb)
    }

    fn validate_geometry(&self) -> Result<()> {
        let bad = Error::BadField;
        if self.features2 & VERSION2_CRCBIT == 0 {
            return Err(bad("features2 CRC bit"));
        }
        if !(9..=16).contains(&self.blocklog) || self.blocksize != 1u32 << self.blocklog {
            return Err(bad("blocksize"));
        }
        if self.sectlog < 9
            || self.sectlog > self.blocklog.min(15)
            || self.sectsize != 1u16 << self.sectlog
        {
            return Err(bad("sectsize"));
        }
        if !(9..=11).contains(&self.inodelog) || self.inodesize != 1u16 << self.inodelog {
            return Err(bad("inodesize"));
        }
        if self.inodelog > self.blocklog
            || self.inopblog != self.blocklog - self.inodelog
            || self.inopblock != 1u16 << self.inopblog
        {
            return Err(bad("inopblock"));
        }
        if self.agblocks == 0 || self.agcount == 0 {
            return Err(bad("agblocks/agcount"));
        }
        if self.agblklog != ceil_log2(self.agblocks) {
            return Err(bad("agblklog"));
        }
        let full = self.agblocks as u64 * (self.agcount as u64 - 1);
        if self.dblocks <= full || self.dblocks > full + self.agblocks as u64 {
            return Err(bad("dblocks"));
        }
        if self.dirblklog as u32 + self.blocklog as u32 > 16 {
            return Err(bad("dirblklog"));
        }
        if self.shared_vn != 0 {
            return Err(bad("shared_vn"));
        }
        if self.agblklog as u32 + self.inopblog as u32 > 56 {
            return Err(bad("inode number width"));
        }
        Ok(())
    }

    /// Feature gate. Unknown incompat or log-incompat bits are refused outright; documented but
    /// unsupported features (NEEDSREPAIR, METADIR, ZONED, realtime, external log) are refused;
    /// unknown ro_compat bits downgrade to read-only; unknown compat bits are ignored.
    pub fn gate(&self) -> Result<Features> {
        // Secondary superblocks carry the mkfs "in progress" marker and null root inodes (seen
        // on test images); the primary (the only one gated) must have neither.
        if self.inprogress != 0 {
            return Err(Error::BadField("inprogress"));
        }
        if self.rootino == 0 || self.rootino == NULLFSINO {
            return Err(Error::BadField("rootino"));
        }
        let inc = self.features_incompat;
        let unknown = inc & !(INCOMPAT_SUPPORTED | INCOMPAT_KNOWN_UNSUPPORTED);
        if unknown != 0 {
            return Err(Error::UnknownIncompat(unknown));
        }
        if inc & INCOMPAT_NEEDSREPAIR != 0 {
            return Err(Error::Unsupported("needsrepair set"));
        }
        if inc & INCOMPAT_KNOWN_UNSUPPORTED != 0 {
            return Err(Error::Unsupported("metadir/zoned feature"));
        }
        let lunk = self.features_log_incompat & !LOG_INCOMPAT_KNOWN;
        if lunk != 0 {
            return Err(Error::UnknownLogIncompat(lunk));
        }
        if self.rblocks != 0 || self.rextents != 0 {
            return Err(Error::Unsupported("realtime device"));
        }
        if self.logstart == 0 {
            return Err(Error::Unsupported("external log"));
        }
        let ro = self.features_ro_compat;
        let access = if ro & !RO_COMPAT_KNOWN != 0 {
            Access::ReadOnly
        } else {
            Access::ReadWrite
        };
        Ok(Features {
            access,
            ftype: inc & INCOMPAT_FTYPE != 0,
            sparse_inodes: inc & INCOMPAT_SPINODES != 0,
            meta_uuid: inc & INCOMPAT_META_UUID != 0,
            bigtime: inc & INCOMPAT_BIGTIME != 0,
            nrext64: inc & INCOMPAT_NREXT64 != 0,
            exchrange: inc & INCOMPAT_EXCHRANGE != 0,
            parent: inc & INCOMPAT_PARENT != 0,
            finobt: ro & RO_COMPAT_FINOBT != 0,
            rmapbt: ro & RO_COMPAT_RMAPBT != 0,
            reflink: ro & RO_COMPAT_REFLINK != 0,
            inobtcnt: ro & RO_COMPAT_INOBTCNT != 0,
            log_xattrs: self.features_log_incompat & LOG_INCOMPAT_XATTRS != 0,
            attr2: self.features2 & VERSION2_ATTR2BIT != 0,
            projid32: self.features2 & VERSION2_PROJID32BIT != 0,
            lazysbcount: self.features2 & VERSION2_LAZYSBCOUNTBIT != 0,
        })
    }

    /// Parse and gate in one step.
    pub fn open(b: &[u8]) -> Result<(Superblock, Features)> {
        let sb = Superblock::parse(b)?;
        let f = sb.gate()?;
        Ok((sb, f))
    }

    /// UUID stamped into every metadata block (sb_meta_uuid with META_UUID, else sb_uuid).
    pub fn block_uuid(&self) -> [u8; 16] {
        if self.features_incompat & INCOMPAT_META_UUID != 0 {
            self.meta_uuid
        } else {
            self.uuid
        }
    }

    pub fn dirblksize(&self) -> u32 {
        self.blocksize << self.dirblklog
    }
    /// Size of AG `agno` in blocks (the last AG may be short).
    pub fn ag_blocks(&self, agno: u32) -> u32 {
        if agno + 1 == self.agcount {
            (self.dblocks - self.agblocks as u64 * (self.agcount as u64 - 1)) as u32
        } else {
            self.agblocks
        }
    }

    // --- inode numbers: agno | agbno | slot (book: "Inode Numbers") ---
    fn agino_bits(&self) -> u32 {
        self.agblklog as u32 + self.inopblog as u32
    }
    pub fn ino_agno(&self, ino: u64) -> u32 {
        (ino >> self.agino_bits()) as u32
    }
    pub fn ino_agino(&self, ino: u64) -> u32 {
        (ino & ((1u64 << self.agino_bits()) - 1)) as u32
    }
    pub fn ino_agbno(&self, ino: u64) -> u32 {
        self.ino_agino(ino) >> self.inopblog
    }
    pub fn ino_slot(&self, ino: u64) -> u32 {
        self.ino_agino(ino) & ((1u32 << self.inopblog) - 1)
    }
    pub fn make_ino(&self, agno: u32, agino: u32) -> u64 {
        ((agno as u64) << self.agino_bits()) | agino as u64
    }

    // --- block addressing ---
    pub fn fsb_agno(&self, fsb: u64) -> u32 {
        (fsb >> self.agblklog) as u32
    }
    pub fn fsb_agbno(&self, fsb: u64) -> u32 {
        (fsb & ((1u64 << self.agblklog) - 1)) as u32
    }
    /// 512-byte disk address of an AG relative block.
    pub fn agb_daddr(&self, agno: u32, agbno: u32) -> u64 {
        (agno as u64 * self.agblocks as u64 + agbno as u64) << (self.blocklog - 9)
    }
    /// 512-byte disk address of a filesystem block number (agno/agbno packed form).
    pub fn fsb_daddr(&self, fsb: u64) -> u64 {
        self.agb_daddr(self.fsb_agno(fsb), self.fsb_agbno(fsb))
    }
    /// Byte offset of an AG relative block on the device.
    pub fn agb_byte(&self, agno: u32, agbno: u32) -> u64 {
        self.agb_daddr(agno, agbno) << 9
    }
    /// Byte offset of the AG header sectors: 0 superblock, 1 AGF, 2 AGI, 3 AGFL.
    pub fn ag_sector_byte(&self, agno: u32, sector: u32) -> u64 {
        self.agb_byte(agno, 0) + sector as u64 * self.sectsize as u64
    }
}
