//! On-disk inodes.
use alloc::vec::Vec;

use crate::crc::crc32c;
use crate::error::{Error, Result};
use crate::sb::{Super, INCOMPAT_LARGEDIR, RO_HUGE_FILE};
use crate::util::*;

pub const FL_COMPR: u32 = 0x4;
pub const FL_IMMUTABLE: u32 = 0x10;
pub const FL_APPEND: u32 = 0x20;
pub const FL_NODUMP: u32 = 0x40;
pub const FL_ENCRYPT: u32 = 0x800;
pub const FL_INDEX: u32 = 0x1000;
pub const FL_HUGE_FILE: u32 = 0x4_0000;
pub const FL_EXTENTS: u32 = 0x8_0000;
pub const FL_VERITY: u32 = 0x10_0000;
pub const FL_EA_INODE: u32 = 0x20_0000;
pub const FL_INLINE_DATA: u32 = 0x1000_0000;

pub const S_IFMT: u16 = 0o170000;
pub const S_IFDIR: u16 = 0o040000;
pub const S_IFREG: u16 = 0o100000;
pub const S_IFLNK: u16 = 0o120000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Time {
    pub sec: i64,
    pub nsec: u32,
}

#[derive(Clone, Debug)]
pub struct Inode {
    pub ino: u32,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u16,
    pub size: u64,
    /// In 512-byte units.
    pub blocks: u64,
    pub flags: u32,
    pub generation: u32,
    /// Block of the external attributes, 0 = none.
    pub file_acl: u64,
    pub atime: Time,
    pub mtime: Time,
    pub ctime: Time,
    pub crtime: Time,
    /// The 60 bytes that hold the block map, the extent root, a short link target or inline data.
    pub block: [u8; 60],
    /// The attribute area after the fixed fields (empty when there is none).
    pub body: Vec<u8>,
    /// Seed of the checksums of this inode's blocks.
    pub csum_seed: u32,
}

impl Inode {
    /// Parse the `inode_size` bytes `b` of inode `ino`.
    pub fn parse(sb: &Super, ino: u32, b: &[u8]) -> Result<Inode> {
        let ip = Inode::parse_any(sb, ino, b)?;
        if ip.nlink == 0 { Err(Error::Stale) } else { Ok(ip) }
    }

    /// `parse` that also takes an inode without links (an unlinked file that is still open).
    pub(crate) fn parse_any(sb: &Super, ino: u32, b: &[u8]) -> Result<Inode> { Inode::parse_as(sb, ino, b, sb.metadata_csum()) }

    /// `parse_any` for bytes that something else than the inode's own checksum vouches for.
    pub(crate) fn parse_unsealed(sb: &Super, ino: u32, b: &[u8]) -> Result<Inode> { Inode::parse_as(sb, ino, b, false) }

    fn parse_as(sb: &Super, ino: u32, b: &[u8], sealed: bool) -> Result<Inode> {
        let large = b.len() > 128;
        let extra = if large { le16(b, 0x80)? as usize } else { 0 };
        let mode = le16(b, 0)?;
        let nlink = le16(b, 0x1A)?;
        if b.iter().all(|x| *x == 0) {
            return Err(Error::Stale); // never used; it has no checksum either
        }
        if large && (extra % 4 != 0 || 128 + extra > b.len()) {
            return Err(Error::Corrupt("inode: extra size"));
        }
        let generation = le32(b, 0x64)?;
        let seed = crc32c(crc32c(sb.csum_seed, &ino.to_le_bytes()), &generation.to_le_bytes());
        // the fields from byte 128 on exist only as far as `extra` says
        let has = |end: usize| large && end <= 128 + extra;
        if sealed {
            let wide = has(0x84);
            let c = crc32c(crc32c(crc32c(seed, sub(b, 0, 0x7C)?), &[0, 0]), sub(b, 0x7E, 2)?);
            let c = if !large {
                c
            } else if wide {
                crc32c(crc32c(crc32c(c, sub(b, 0x80, 2)?), &[0, 0]), b.get(0x84..).unwrap_or(&[]))
            } else {
                crc32c(c, b.get(0x80..).unwrap_or(&[]))
            };
            let lo = le16(b, 0x7C)? as u32;
            let ok = if wide { c == lo | (le16(b, 0x82)? as u32) << 16 } else { c & 0xffff == lo };
            if !ok {
                return Err(Error::BadCrc("inode"));
            }
        }
        if mode == 0 {
            return Err(Error::Stale);
        }
        let flags = le32(b, 0x20)?;
        let kind = mode & S_IFMT;
        let size_hi = if kind == S_IFREG || (kind == S_IFDIR && sb.has_incompat(INCOMPAT_LARGEDIR)) { le32(b, 0x6C)? } else { 0 };
        let size = le32(b, 4)? as u64 | (size_hi as u64) << 32;
        if size > i64::MAX as u64 {
            return Err(Error::Corrupt("inode: size"));
        }
        let mut blocks = le32(b, 0x1C)? as u64;
        if sb.has_ro(RO_HUGE_FILE) {
            blocks |= (le16(b, 0x74)? as u64) << 32;
            if flags & FL_HUGE_FILE != 0 {
                blocks <<= sb.block_bits - 9;
            }
        }
        let time = |lo: usize, ext: usize| -> Result<Time> {
            let sec = le32(b, lo)? as i32 as i64;
            if !has(ext + 4) {
                return Ok(Time { sec, nsec: 0 });
            }
            let e = le32(b, ext)?;
            Ok(Time { sec: sec + (((e & 3) as i64) << 32), nsec: (e >> 2).min(999_999_999) })
        };
        let file_acl = le32(b, 0x68)? as u64 | (le16(b, 0x76)? as u64) << 32;
        if file_acl != 0 && !sb.block_ok(file_acl, 1) {
            return Err(Error::Corrupt("inode: attribute block"));
        }
        Ok(Inode {
            ino,
            mode,
            uid: le16(b, 2)? as u32 | (le16(b, 0x78)? as u32) << 16,
            gid: le16(b, 0x18)? as u32 | (le16(b, 0x7A)? as u32) << 16,
            nlink,
            size,
            blocks,
            flags,
            generation,
            file_acl,
            atime: time(0x08, 0x8C)?,
            mtime: time(0x10, 0x88)?,
            ctime: time(0x0C, 0x84)?,
            crtime: if has(0x94) { time(0x90, 0x94)? } else { Time::default() },
            block: bytes(b, 0x28)?,
            body: if large { copied(b.get(128 + extra..).unwrap_or(&[]))? } else { Vec::new() },
            csum_seed: seed,
        })
    }

    pub fn kind(&self) -> u16 { self.mode & S_IFMT }
    pub fn is_dir(&self) -> bool { self.kind() == S_IFDIR }
    pub fn is_reg(&self) -> bool { self.kind() == S_IFREG }
    pub fn is_symlink(&self) -> bool { self.kind() == S_IFLNK }
    pub fn has(&self, f: u32) -> bool { self.flags & f != 0 }

    /// (major, minor) of a device node.
    pub fn rdev(&self) -> (u32, u32) {
        let w = |o| le32(&self.block, o).unwrap_or(0);
        let old = w(0);
        if old != 0 {
            return ((old >> 8) & 0xff, old & 0xff);
        }
        let v = w(4);
        ((v >> 8) & 0xfff, (v & 0xff) | ((v >> 12) & 0xf_ff00))
    }
}
