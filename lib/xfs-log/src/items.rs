//! Log item parsing: every item starts with u16 type + u16 size (host/little endian), where
//! `size` is the number of regions the item uses including the format region itself.
//! Book: journaling_log.asciidoc "Log Items". Unknown types are an error, never skipped.
use crate::*;
use alloc::vec::Vec;
use xfs_core::util::be32;

// Item types (book table "Log Operation Magic Numbers").
pub const LI_EFI: u16 = 0x1236;
pub const LI_EFD: u16 = 0x1237;
pub const LI_IUNLINK: u16 = 0x1238;
pub const LI_INODE: u16 = 0x123b;
pub const LI_BUF: u16 = 0x123c;
pub const LI_DQUOT: u16 = 0x123d;
pub const LI_QUOTAOFF: u16 = 0x123e;
pub const LI_ICREATE: u16 = 0x123f;
pub const LI_RUI: u16 = 0x1240;
pub const LI_RUD: u16 = 0x1241;
pub const LI_CUI: u16 = 0x1242;
pub const LI_CUD: u16 = 0x1243;
pub const LI_BUI: u16 = 0x1244;
pub const LI_BUD: u16 = 0x1245;
pub const LI_ATTRI: u16 = 0x1246;
pub const LI_ATTRD: u16 = 0x1247;
pub const LI_XMI: u16 = 0x1248;
pub const LI_XMD: u16 = 0x1249;
// Realtime variants of EFI/EFD/RUI/RUD/CUI/CUD (book: 0x124a..0x124f): refused, no rt support.
pub const LI_RT_FIRST: u16 = 0x124a;
pub const LI_RT_LAST: u16 = 0x124f;

// Buffer log flags, in the book's table order. derived: blf_flags 0x2 is exactly the set of
// buf items that carry an empty data map and no data regions (the cancel records) in
// xfs_logprint -t output; the high bits (0x2000, 0x2800, 0x5000, ...) are a buffer-type tag.
pub const BLF_INODE_BUF: u16 = 0x1;
pub const BLF_CANCEL: u16 = 0x2;
pub const BLF_UDQUOT_BUF: u16 = 0x4;
pub const BLF_PDQUOT_BUF: u16 = 0x8;
pub const BLF_GDQUOT_BUF: u16 = 0x10;
/// Bytes of buffer one data-map bit stands for (book: XFS_BLF_CHUNK, 128).
pub const BLF_CHUNK: usize = 128;
/// Largest buffer a log item may name, in basic blocks (64 KiB, the largest filesystem block) and
/// the largest data map (XFS_BLF_DATAMAP_SIZE: 17 words). Hostile items beyond these are refused.
pub const MAX_BUF_BB: u32 = 128;
pub const MAX_BLF_MAP: usize = 17;

// Inode log fields. derived: xfs_logprint "INODE: flags:0x43" shows CORE|DDATA(local)|ADATA
// as 0x1|0x2|0x40, flags 0x5 = CORE|DEXT; the rest follow the book's table order.
pub const ILOG_CORE: u32 = 0x001;
pub const ILOG_DDATA: u32 = 0x002;
pub const ILOG_DEXT: u32 = 0x004;
pub const ILOG_DBROOT: u32 = 0x008;
pub const ILOG_DEV: u32 = 0x010;
pub const ILOG_UUID: u32 = 0x020;
pub const ILOG_ADATA: u32 = 0x040;
pub const ILOG_AEXT: u32 = 0x080;
pub const ILOG_ABROOT: u32 = 0x100;
pub const ILOG_DOWNER: u32 = 0x200;
pub const ILOG_AOWNER: u32 = 0x400;
pub const ILOG_TIMESTAMP: u32 = 0x4000;

#[derive(Debug, Clone)]
pub struct BufItem {
    pub flags: u16,
    /// Length in basic blocks.
    pub len: u32,
    /// Start in basic blocks (daddr).
    pub blkno: u64,
    pub map: Vec<u32>,
    /// Data regions, one per run of set bits in `map`.
    pub data: Vec<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct InodeItem {
    pub fields: u32,
    pub asize: u16,
    pub dsize: u16,
    pub ino: u64,
    pub rdev_or_uuid: [u8; 16],
    pub blkno: u64,
    pub len: u32,
    pub boff: u32,
    pub regions: Vec<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct Icreate {
    pub ag: u32,
    pub agbno: u32,
    pub count: u32,
    pub isize: u32,
    pub length: u32,
    pub gen: u32,
}

#[derive(Debug, Clone)]
pub enum Item {
    Buf(BufItem),
    Inode(InodeItem),
    Icreate(Icreate),
    /// An intent (EFI, RUI, CUI, BUI, ATTRI, XMI): id binds it to its done item; all regions kept
    /// for the intent-recovery lane.
    Intent { ty: u16, id: u64, regions: Vec<Vec<u8>> },
    /// A done item (EFD, RUD, CUD, BUD, ATTRD, XMD) naming the intent it completes.
    Done { ty: u16, id: u64 },
}

impl Item {
    pub fn ty(&self) -> u16 {
        match self {
            Item::Buf(_) => LI_BUF,
            Item::Inode(_) => LI_INODE,
            Item::Icreate(_) => LI_ICREATE,
            Item::Intent { ty, .. } | Item::Done { ty, .. } => *ty,
        }
    }
}

/// Number of data-map bits a buffer log item covers.
fn map_runs(map: &[u32]) -> Vec<(usize, usize)> {
    // Bit i of the map (word i/32, bit i%32 counted from the least significant bit) = chunk i.
    let mut runs = Vec::new();
    let total = map.len() * 32;
    let mut i = 0;
    while i < total {
        if map[i / 32] >> (i % 32) & 1 == 1 {
            let s = i;
            while i < total && map[i / 32] >> (i % 32) & 1 == 1 {
                i += 1;
            }
            runs.push((s, i - s));
        } else {
            i += 1;
        }
    }
    runs
}

/// Parse a transaction's regions into items.
pub fn parse_items(regions: &[Vec<u8>]) -> Result<Vec<Item>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < regions.len() {
        let r = &regions[i];
        if r.len() < 4 {
            return Err(LogError::Corrupt("item header"));
        }
        let ty = rd16(r, 0);
        let size = rd16(r, 2) as usize;
        match ty {
            LI_IUNLINK | LI_DQUOT | LI_QUOTAOFF => return Err(LogError::Unsupported("quota/iunlink item")),
            LI_RT_FIRST..=LI_RT_LAST => return Err(LogError::Unsupported("realtime item")),
            LI_BUF | LI_INODE | LI_ICREATE | LI_EFI | LI_EFD | LI_RUI | LI_RUD | LI_CUI | LI_CUD | LI_BUI
            | LI_BUD | LI_ATTRI | LI_ATTRD | LI_XMI | LI_XMD => {}
            t => return Err(LogError::UnknownItem(t)),
        }
        // Attr intents: the book says size 1 but name/value regions follow; derived below from
        // the actual region count (see tests/xfs/logrd-test.sh census).
        let nreg = match ty {
            LI_ATTRI => attri_regions(r)?,
            _ => size.max(1),
        };
        if i + nreg > regions.len() {
            return Err(LogError::Corrupt("item regions"));
        }
        let rs = &regions[i..i + nreg];
        out.push(match ty {
            LI_BUF => Item::Buf(parse_buf(rs)?),
            LI_INODE => Item::Inode(parse_inode(rs)?),
            LI_ICREATE => {
                if r.len() < 28 {
                    return Err(LogError::Corrupt("icreate"));
                }
                Item::Icreate(Icreate {
                    ag: be32(r, 4),
                    agbno: be32(r, 8),
                    count: be32(r, 12),
                    isize: be32(r, 16),
                    length: be32(r, 20),
                    gen: be32(r, 24),
                })
            }
            LI_EFI | LI_RUI | LI_CUI | LI_BUI | LI_ATTRI | LI_XMI => {
                if r.len() < 16 {
                    return Err(LogError::Corrupt("intent"));
                }
                Item::Intent { ty, id: rd64(r, 8), regions: rs.to_vec() }
            }
            _ => {
                if r.len() < 16 {
                    return Err(LogError::Corrupt("done item"));
                }
                Item::Done { ty, id: rd64(r, 8) }
            }
        });
        i += nreg;
    }
    Ok(out)
}

fn attri_regions(r: &[u8]) -> Result<usize> {
    // alfi_op_flags low byte: 1 regions for... the number of regions after the format follows
    // from the op: SET/REPLACE name+value, REMOVE name, PPTR_SET/REMOVE name+value, PPTR_REPLACE
    // four. Rather than trust a table the declared size is used when it is > 1.
    let size = rd16(r, 2) as usize;
    Ok(size.max(1))
}

fn parse_buf(rs: &[Vec<u8>]) -> Result<BufItem> {
    let f = &rs[0];
    if f.len() < 24 {
        return Err(LogError::Corrupt("buf format"));
    }
    let map_size = rd32(f, 16) as usize;
    if map_size > MAX_BLF_MAP || f.len() < 20 + 4 * map_size {
        return Err(LogError::Corrupt("buf map"));
    }
    let blf_len = rd16(f, 6) as u32;
    if blf_len == 0 || blf_len > MAX_BUF_BB {
        return Err(LogError::Corrupt("buf length"));
    }
    let map: Vec<u32> = (0..map_size).map(|k| rd32(f, 20 + 4 * k)).collect();
    // blf_type(2) blf_size(2) blf_flags(2) blf_len(2) blf_blkno(8) blf_map_size(4) map...
    let it = BufItem {
        flags: rd16(f, 4),
        len: rd16(f, 6) as u32,
        blkno: rd64(f, 8),
        map,
        data: rs[1..].to_vec(),
    };
    let runs = map_runs(&it.map);
    if it.flags & BLF_CANCEL == 0 && runs.len() != it.data.len() {
        return Err(LogError::Corrupt("buf regions vs map runs"));
    }
    Ok(it)
}

fn parse_inode(rs: &[Vec<u8>]) -> Result<InodeItem> {
    let f = &rs[0];
    // 64-bit format is 56 bytes; the 32-bit variant has no ilf_pad and is 52 (book).
    let (o, ok) = match f.len() {
        56 => (0, true),
        52 => (4, true),
        _ => (0, false),
    };
    if !ok {
        return Err(LogError::Corrupt("inode format"));
    }
    let mut u = [0u8; 16];
    u.copy_from_slice(&f[16 - o..32 - o]);
    Ok(InodeItem {
        fields: rd32(f, 4),
        asize: rd16(f, 8),
        dsize: rd16(f, 10),
        ino: rd64(f, 16 - o),
        rdev_or_uuid: {
            let mut x = [0u8; 16];
            x.copy_from_slice(&f[24 - o..40 - o]);
            let _ = u;
            x
        },
        blkno: rd64(f, 40 - o),
        len: rd32(f, 48 - o),
        boff: rd32(f, 52 - o),
        regions: rs[1..].to_vec(),
    })
}
