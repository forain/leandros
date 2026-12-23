//! Extended attributes: in the inode body, in the external block, values in inodes of their own; ACLs in their stored form.
use alloc::vec::Vec;

use crate::crc::crc32c;
use crate::error::{Error, Result};
use crate::fs::Fs;
use crate::inode::*;
use crate::sb::INCOMPAT_EA_INODE;
use crate::util::*;
use crate::BlockDev;

pub(crate) const MAGIC: u32 = 0xEA02_0000;
const BAD: Error = Error::Corrupt("extended attributes");
/// Linux never returns a longer value.
const VALUE_MAX: u32 = 65536;

pub const USER: u8 = 1;
pub const ACL_ACCESS: u8 = 2;
pub const ACL_DEFAULT: u8 = 3;
pub const TRUSTED: u8 = 4;
pub const SECURITY: u8 = 6;
pub const SYSTEM: u8 = 7;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Place {
    /// Byte offset in `Inode::body` / in the attribute block.
    Body(usize),
    Block(usize),
    Inode(u32),
}

/// One attribute: name space index, name without the prefix, value length.
#[derive(Clone, Debug)]
pub struct Xattr {
    pub index: u8,
    pub name: Vec<u8>,
    pub len: u32,
    pub(crate) place: Place,
}

/// Parse the entry list at `at` of `b`; value offsets count from `base`.
fn list(b: &[u8], at: usize, base: usize, block: bool, out: &mut Vec<Xattr>) -> Result<()> {
    let mut o = at;
    while o + 4 <= b.len() && le32(b, o)? != 0 {
        let nl = u8_at(b, o)? as usize;
        let (voff, inum, len) = (le16(b, o + 2)? as usize, le32(b, o + 4)?, le32(b, o + 8)?);
        let name = copied(sub(b, o + 16, nl)?)?;
        let place = if inum != 0 {
            Place::Inode(inum)
        } else {
            let v = base + voff;
            sub(b, v, usize::try_from(len).map_err(|_| BAD)?).map_err(|_| BAD)?;
            if block { Place::Block(v) } else { Place::Body(v) }
        };
        push(out, Xattr { index: u8_at(b, o + 1)?, name, len, place })?;
        o += 16 + nl.div_ceil(4) * 4;
    }
    Ok(())
}

impl<D: BlockDev> Fs<D> {
    pub(crate) fn acl_block(&self, ip: &Inode) -> Result<Vec<u8>> {
        let b = self.block(ip.file_acl)?;
        if le32(&b, 0)? != MAGIC || le32(&b, 8)? != 1 {
            return Err(BAD);
        }
        if self.sb.metadata_csum() {
            let c = crc32c(self.sb.csum_seed, &ip.file_acl.to_le_bytes());
            let c = crc32c(crc32c(crc32c(c, sub(&b, 0, 16)?), &[0; 4]), b.get(20..).unwrap_or(&[]));
            if c != le32(&b, 16)? {
                return Err(Error::BadCrc("attribute block"));
            }
        }
        Ok(b)
    }

    fn body_attrs(&self, ip: &Inode, out: &mut Vec<Xattr>) -> Result<()> {
        if ip.body.len() >= 8 && le32(&ip.body, 0)? == MAGIC { list(&ip.body, 4, 4, false, out) } else { Ok(()) }
    }

    /// All attributes of `ip`, the internal ones (inline data, encryption context) included.
    pub fn xattrs(&self, ip: &Inode) -> Result<Vec<Xattr>> {
        let mut v = Vec::new();
        self.body_attrs(ip, &mut v)?;
        if ip.file_acl != 0 {
            list(&self.acl_block(ip)?, 32, 0, true, &mut v)?;
        }
        Ok(v)
    }

    /// Does `ip` surely have no attribute at all?
    pub fn no_xattrs(&self, ip: &Inode) -> bool {
        ip.file_acl == 0 && (ip.body.len() < 8 || le32(&ip.body, 0) != Ok(MAGIC) || le32(&ip.body, 4) == Ok(0))
    }

    pub fn xattr_value(&self, ip: &Inode, x: &Xattr) -> Result<Vec<u8>> {
        let len = x.len as usize;
        match x.place {
            Place::Body(o) => copied(sub(&ip.body, o, len)?),
            Place::Block(o) => copied(sub(&self.acl_block(ip)?, o, len)?),
            Place::Inode(n) => {
                if !self.sb.has_incompat(INCOMPAT_EA_INODE) || x.len > VALUE_MAX {
                    return Err(BAD);
                }
                let vi = self.inode_any(n)?;
                if !vi.has(FL_EA_INODE) || !vi.is_reg() || vi.size != x.len as u64 || vi.has(FL_INLINE_DATA) {
                    return Err(BAD);
                }
                let mut v = zeroed(len)?;
                self.read(&vi, 0, &mut v)?;
                Ok(v)
            }
        }
    }

    /// The part of an inline inode's content that did not fit its block field (`system.data`; empty when there is none).
    pub(crate) fn inline_value(&self, ip: &Inode) -> Result<Vec<u8>> {
        let mut v = Vec::new();
        self.body_attrs(ip, &mut v)?;
        match v.iter().find(|x| x.index == SYSTEM && x.name == b"data" && matches!(x.place, Place::Body(_))) {
            Some(x) => self.xattr_value(ip, x),
            None => Ok(Vec::new()),
        }
    }
}

/// A stored ACL as the value `system.posix_acl_*` has on Linux (version 2, every entry with an id).
pub fn acl_to_posix(v: &[u8]) -> Result<Vec<u8>> {
    const BAD_ACL: Error = Error::Corrupt("ACL");
    if le32(v, 0).map_err(|_| BAD_ACL)? != 1 {
        return Err(BAD_ACL);
    }
    let mut out = Vec::new();
    out.try_reserve_exact(4 + v.len() * 2).map_err(|_| Error::NoMem)?;
    out.extend_from_slice(&2u32.to_le_bytes());
    let mut o = 4;
    while o < v.len() {
        let (tag, perm) = (le16(v, o).map_err(|_| BAD_ACL)?, le16(v, o + 2).map_err(|_| BAD_ACL)?);
        o += 4;
        let id = match tag {
            2 | 8 => {
                o += 4;
                le32(v, o - 4).map_err(|_| BAD_ACL)?
            }
            1 | 4 | 0x10 | 0x20 => u32::MAX,
            _ => return Err(BAD_ACL),
        };
        if perm & !7 != 0 {
            return Err(BAD_ACL);
        }
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&perm.to_le_bytes());
        out.extend_from_slice(&id.to_le_bytes());
    }
    Ok(out)
}
