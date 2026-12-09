//! ACL wire codecs. The generic layer works on the Linux `system.posix_acl_*` form
//! (`u32 LE version 2`, then `{u16 tag, u16 perm, u32 id}` per entry); a filesystem converts
//! its on-disk form with the codec named by `InodeOps::acl_codec`.
//!
//! * **SGI** (XFS `SGI_ACL_FILE` / `SGI_ACL_DEFAULT`, stored in the root attribute namespace):
//!   big-endian `u32 count`, then `{be32 tag, be32 id, be16 perm, be16 pad}` (12 bytes) per
//!   entry, at most 25 entries on a v4 superblock and (65536-4)/12 = 5461 on v5/CRC (the attr
//!   value limit), chosen per superblock.
use alloc::vec::Vec;

use crate::errno::*;

pub const POSIX_VERSION: u32 = 2;
pub const UNDEFINED_ID: u32 = 0xFFFF_FFFF;
const TAG_USER: u32 = 0x02;
const TAG_GROUP: u32 = 0x08;
/// v4 limit.
pub const SGI_MAX: usize = 25;
/// v5/CRC limit (`XFS_ACL_MAX_ENTRIES`).
pub const SGI_MAX_V5: usize = (65536 - 4) / 12;
const SGI_ENT: usize = 12;

/// XFS on-disk ACL -> Linux xattr wire form. EINVAL on a malformed value.
pub fn sgi_to_posix(raw: &[u8]) -> R<Vec<u8>> { sgi_to_posix_max(raw, SGI_MAX) }

/// As [`sgi_to_posix`] with the superblock's entry limit.
pub fn sgi_to_posix_max(raw: &[u8], max: usize) -> R<Vec<u8>> {
    if raw.len() < 4 { return Err(EINVAL); }
    let n = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
    if n > max || raw.len() < 4 + n * SGI_ENT { return Err(EINVAL); }
    let mut out = Vec::with_capacity(4 + n * 8);
    out.extend_from_slice(&POSIX_VERSION.to_le_bytes());
    for i in 0..n {
        let e = &raw[4 + i * SGI_ENT..4 + (i + 1) * SGI_ENT];
        let tag = u32::from_be_bytes([e[0], e[1], e[2], e[3]]);
        let id = u32::from_be_bytes([e[4], e[5], e[6], e[7]]);
        let perm = u16::from_be_bytes([e[8], e[9]]);
        if !matches!(tag, 1 | 2 | 4 | 8 | 0x10 | 0x20) || perm & !7 != 0 { return Err(EINVAL); }
        out.extend_from_slice(&(tag as u16).to_le_bytes());
        out.extend_from_slice(&perm.to_le_bytes());
        let id = if tag == TAG_USER || tag == TAG_GROUP { id } else { UNDEFINED_ID };
        out.extend_from_slice(&id.to_le_bytes());
    }
    Ok(out)
}

/// Linux xattr wire form -> XFS on-disk ACL. EINVAL on a malformed value, ENOSPC above 25 entries.
pub fn posix_to_sgi(v: &[u8]) -> R<Vec<u8>> { posix_to_sgi_max(v, SGI_MAX) }

/// As [`posix_to_sgi`] with the superblock's entry limit.
pub fn posix_to_sgi_max(v: &[u8], max: usize) -> R<Vec<u8>> {
    if v.len() < 4 || (v.len() - 4) % 8 != 0 { return Err(EINVAL); }
    if u32::from_le_bytes([v[0], v[1], v[2], v[3]]) != POSIX_VERSION { return Err(EINVAL); }
    let n = (v.len() - 4) / 8;
    if n > max { return Err(ENOSPC); }
    let mut out = Vec::with_capacity(4 + n * SGI_ENT);
    out.extend_from_slice(&(n as u32).to_be_bytes());
    for e in v[4..].chunks_exact(8) {
        let tag = u16::from_le_bytes([e[0], e[1]]) as u32;
        let perm = u16::from_le_bytes([e[2], e[3]]);
        let id = u32::from_le_bytes([e[4], e[5], e[6], e[7]]);
        if !matches!(tag, 1 | 2 | 4 | 8 | 0x10 | 0x20) || perm & !7 != 0 { return Err(EINVAL); }
        let id = if tag == TAG_USER || tag == TAG_GROUP { id } else { UNDEFINED_ID };
        out.extend_from_slice(&tag.to_be_bytes());
        out.extend_from_slice(&id.to_be_bytes());
        out.extend_from_slice(&perm.to_be_bytes());
        out.extend_from_slice(&[0, 0]);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sgi_roundtrip() {
        let mut p = alloc::vec![2, 0, 0, 0];
        for (t, perm, id) in [(1u16, 6u16, UNDEFINED_ID), (2, 5, 1000), (4, 4, UNDEFINED_ID), (0x10, 5, UNDEFINED_ID), (0x20, 0, UNDEFINED_ID)] {
            p.extend_from_slice(&t.to_le_bytes()); p.extend_from_slice(&perm.to_le_bytes()); p.extend_from_slice(&id.to_le_bytes());
        }
        let s = posix_to_sgi(&p).unwrap();
        assert_eq!(s.len(), 4 + 5 * 12);
        assert_eq!(&s[..4], &[0, 0, 0, 5]);
        assert_eq!(sgi_to_posix(&s).unwrap(), p);
    }
    #[test]
    fn sgi_v5_many_entries() {
        let mut p = alloc::vec![2, 0, 0, 0];
        for i in 0..100u32 {
            p.extend_from_slice(&2u16.to_le_bytes()); p.extend_from_slice(&5u16.to_le_bytes()); p.extend_from_slice(&(1000 + i).to_le_bytes());
        }
        assert_eq!(posix_to_sgi(&p), Err(ENOSPC));
        let s = posix_to_sgi_max(&p, SGI_MAX_V5).unwrap();
        assert_eq!(sgi_to_posix(&s), Err(EINVAL));
        assert_eq!(sgi_to_posix_max(&s, SGI_MAX_V5).unwrap(), p);
        assert_eq!(SGI_MAX_V5, 5461);
    }
    #[test]
    fn sgi_rejects() {
        assert_eq!(sgi_to_posix(&[0, 0, 0, 26]), Err(EINVAL));
        assert_eq!(posix_to_sgi(&[1, 0, 0, 0]), Err(EINVAL));
        assert_eq!(sgi_to_posix(&[0, 0]), Err(EINVAL));
    }
}
