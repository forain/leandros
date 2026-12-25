//! Write-side layout helpers for the per-AG btrees (book: "AG Free Space B+trees", "Reverse-Mapping
//! B+tree", "Allocation Groups"): block headers, record/key arrays, key ordering, the rmapbt
//! owner and offset encoding, AGFL slots. Pure functions over byte slices; the engine that
//! drives them inside transactions lives in xfs-log.
//!
//! Written from the public book and from `xfs_db` dumps of images made by the Linux tools (the
//! constants marked "derived" were read off such dumps). No Linux or xfsprogs source was read.

use crate::ag::{agfl_size, AGFL_HDR_SIZE};
use crate::btree::{BtKind, SBLOCK_HDR_SIZE};
use crate::sb::{Superblock, NULLAGBLOCK};
use crate::util::*;
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

// Special rmap owners. derived: `xfs_db` prints owner -3 for the superblock/AG header sectors,
// -5 for AG metadata (btree roots, AGFL), -6 inobt blocks, -7 inode chunks, -8 refcount btree.
// Inode numbers are below 2^56, so every special owner has the top bit set.
pub const OWN_NULL: u64 = !0;
pub const OWN_UNKNOWN: u64 = !1;
pub const OWN_FS: u64 = !2;
pub const OWN_LOG: u64 = !3;
pub const OWN_AG: u64 = !4;
pub const OWN_INOBT: u64 = !5;
pub const OWN_INODES: u64 = !6;
pub const OWN_REFC: u64 = !7;
pub const OWN_COW: u64 = !8;

/// Flag bits of the packed rmap offset (book: rm_offset), then the 54 bit file offset.
pub const RMAP_ATTR_FORK: u64 = 1 << 63;
pub const RMAP_BMBT_BLOCK: u64 = 1 << 62;
pub const RMAP_UNWRITTEN: u64 = 1 << 61;
pub const RMAP_FLAGS: u64 = RMAP_ATTR_FORK | RMAP_BMBT_BLOCK | RMAP_UNWRITTEN;
pub const RMAP_OFF_MASK: u64 = (1 << 54) - 1;
/// The bits of a packed offset that node keys keep (all but the unwritten bit).
pub const KEY_OFF_MASK: u64 = RMAP_OFF_MASK | RMAP_ATTR_FORK | RMAP_BMBT_BLOCK;

pub fn special_owner(owner: u64) -> bool {
    owner >> 63 != 0
}

/// The three per-AG btrees the allocator edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tree {
    /// Free space by start block.
    Bno,
    /// Free space by length, then start block.
    Cnt,
    /// Reverse mappings, overlapped-interval keys.
    Rmap,
    /// Inode chunk records by start inode (root in the AGI).
    Ino,
    /// Chunks with free inodes only (root in the AGI).
    Fino,
    /// Blocks that more than one mapping shares, by start block.
    Refc,
}

/// Block header offsets of a short format block (book: "Short Format Btree Block").
pub const H_LEVEL: usize = 4;
pub const H_NUMRECS: usize = 6;
pub const H_LEFT: usize = 8;
pub const H_RIGHT: usize = 12;
pub const H_BLKNO: usize = 16;
pub const H_UUID: usize = 32;
pub const H_OWNER: usize = 48;

/// One rmap record in its on-disk form: start(4) len(4) owner(8) packed offset(8).
pub const RMAP_REC: usize = 24;

impl Tree {
    pub fn kind(self) -> BtKind {
        match self {
            Tree::Bno => BtKind::Bno,
            Tree::Cnt => BtKind::Cnt,
            Tree::Rmap => BtKind::Rmap,
            Tree::Ino => BtKind::Ino,
            Tree::Fino => BtKind::Fino,
            Tree::Refc => BtKind::Refc,
        }
    }
    /// Index into the AGF root and level arrays.
    pub fn idx(self) -> usize {
        match self {
            Tree::Bno => 0,
            Tree::Cnt => 1,
            Tree::Rmap => 2,
            // not in the AGF: the AGI holds these roots
            Tree::Ino => 3,
            Tree::Fino => 4,
            // in the AGF, but not in its arrays: `AGF_REFC_ROOT`
            Tree::Refc => 5,
        }
    }
    pub fn magic(self) -> u32 {
        self.kind().magic()
    }
    pub fn rec_size(self) -> usize {
        self.kind().rec_size()
    }
    /// Bytes of one node key (rmapbt: low key then high key).
    pub fn key_size(self) -> usize {
        self.kind().key_size()
    }
    pub fn max_leaf(self, bs: usize) -> usize {
        (bs - SBLOCK_HDR_SIZE) / self.rec_size()
    }
    pub fn max_node(self, bs: usize) -> usize {
        (bs - SBLOCK_HDR_SIZE) / (self.key_size() + 4)
    }
    pub fn min_leaf(self, bs: usize) -> usize {
        self.max_leaf(bs) / 2
    }
    pub fn min_node(self, bs: usize) -> usize {
        self.max_node(bs) / 2
    }

    /// Low key of a record (the bytes a parent stores to find it).
    /// `lowkey` without an allocation: the key in the first bytes of a zero padded array (comparable with `cmp_low`).
    pub fn lowkey_arr(self, rec: &[u8]) -> [u8; 20] {
        let mut k = [0u8; 20];
        match self {
            Tree::Bno | Tree::Cnt => k[..8].copy_from_slice(&rec[..8]),
            Tree::Ino | Tree::Fino | Tree::Refc => k[..4].copy_from_slice(&rec[..4]),
            Tree::Rmap => {
                k[0..4].copy_from_slice(&rec[0..4]);
                k[4..12].copy_from_slice(&rec[8..16]);
                k[12..20].copy_from_slice(&(be64(rec, 16) & KEY_OFF_MASK).to_be_bytes());
            }
        }
        k
    }

    pub fn lowkey(self, rec: &[u8]) -> Vec<u8> {
        match self {
            Tree::Bno | Tree::Cnt => rec[..8].to_vec(),
            Tree::Ino | Tree::Fino | Tree::Refc => rec[..4].to_vec(),
            Tree::Rmap => {
                let mut k = Vec::with_capacity(20);
                k.extend_from_slice(&rec[0..4]);
                k.extend_from_slice(&rec[8..16]);
                // derived: xfs_db dumps of rmapbt nodes of Linux-made images (xattr leaf and bmbt
                // block mappings among them): the node keys keep the attr-fork and bmbt-block
                // bits and drop only the unwritten bit, in the low and the high key
                k.extend_from_slice(&(be64(rec, 16) & KEY_OFF_MASK).to_be_bytes());
                k
            }
        }
    }
    /// High key of a record: last block it covers, with the offset advanced for file mappings.
    pub fn highkey(self, rec: &[u8]) -> Vec<u8> {
        match self {
            Tree::Bno | Tree::Cnt => rec[..8].to_vec(),
            Tree::Ino | Tree::Fino | Tree::Refc => rec[..4].to_vec(),
            Tree::Rmap => {
                let start = be32(rec, 0);
                let len = be32(rec, 4);
                let owner = be64(rec, 8);
                let off = be64(rec, 16);
                let hoff = if special_owner(owner) || off & RMAP_BMBT_BLOCK != 0 {
                    off & RMAP_OFF_MASK
                } else {
                    (off & RMAP_OFF_MASK) + len.saturating_sub(1) as u64
                };
                let mut k = Vec::with_capacity(20);
                k.extend_from_slice(&start.wrapping_add(len.saturating_sub(1)).to_be_bytes());
                k.extend_from_slice(&owner.to_be_bytes());
                k.extend_from_slice(&(hoff | (off & (RMAP_ATTR_FORK | RMAP_BMBT_BLOCK))).to_be_bytes());
                k
            }
        }
    }
    /// Order of two low keys (also of two records, through `lowkey`).
    pub fn cmp_low(self, a: &[u8], b: &[u8]) -> Ordering {
        match self {
            Tree::Bno | Tree::Ino | Tree::Fino | Tree::Refc => a[0..4].cmp(&b[0..4]),
            Tree::Cnt => a[4..8].cmp(&b[4..8]).then_with(|| a[0..4].cmp(&b[0..4])),
            Tree::Rmap => a[..20].cmp(&b[..20]),
        }
    }
    pub fn cmp_rec(self, a: &[u8], b: &[u8]) -> Ordering {
        self.cmp_low(&self.lowkey(a), &self.lowkey(b))
    }
}

pub fn alloc_rec(start: u32, len: u32) -> [u8; 8] {
    let mut r = [0u8; 8];
    r[0..4].copy_from_slice(&start.to_be_bytes());
    r[4..8].copy_from_slice(&len.to_be_bytes());
    r
}

/// Start blocks with this bit are staging extents of a copy-on-write (book: refcount record).
pub const REFC_COW: u32 = 1 << 31;
/// Highest count this writer gives a block (the field has 32 bits; the book sets no lower limit).
pub const REFC_MAX: u32 = 1 << 21;

/// One refcount record: start(4) len(4) mappings(4).
pub fn refc_rec(start: u32, len: u32, refs: u32) -> [u8; 12] {
    let mut r = [0u8; 12];
    r[0..4].copy_from_slice(&start.to_be_bytes());
    r[4..8].copy_from_slice(&len.to_be_bytes());
    r[8..12].copy_from_slice(&refs.to_be_bytes());
    r
}

/// Packed rmap offset from a file offset and flag bits.
pub fn rmap_pack(off: u64, flags: u64) -> u64 {
    (off & RMAP_OFF_MASK) | (flags & RMAP_FLAGS)
}

pub fn rmap_rec(start: u32, len: u32, owner: u64, packed_off: u64) -> [u8; RMAP_REC] {
    let mut r = [0u8; RMAP_REC];
    r[0..4].copy_from_slice(&start.to_be_bytes());
    r[4..8].copy_from_slice(&len.to_be_bytes());
    r[8..16].copy_from_slice(&owner.to_be_bytes());
    r[16..24].copy_from_slice(&packed_off.to_be_bytes());
    r
}

// ---- block arrays ----

pub fn level(b: &[u8]) -> u16 {
    be16(b, H_LEVEL)
}
pub fn numrecs(b: &[u8]) -> usize {
    be16(b, H_NUMRECS) as usize
}
pub fn set_numrecs(b: &mut [u8], n: usize) {
    b[H_NUMRECS..H_NUMRECS + 2].copy_from_slice(&(n as u16).to_be_bytes());
}
pub fn leftsib(b: &[u8]) -> u32 {
    be32(b, H_LEFT)
}
pub fn rightsib(b: &[u8]) -> u32 {
    be32(b, H_RIGHT)
}
pub fn set_leftsib(b: &mut [u8], v: u32) {
    b[H_LEFT..H_LEFT + 4].copy_from_slice(&v.to_be_bytes());
}
pub fn set_rightsib(b: &mut [u8], v: u32) {
    b[H_RIGHT..H_RIGHT + 4].copy_from_slice(&v.to_be_bytes());
}

/// A fresh empty block of `t` at level `lvl`: header only (magic, level, no siblings, location,
/// uuid, owner). CRC and LSN are stamped when the block goes home.
pub fn init_block(sb: &Superblock, t: Tree, agno: u32, agbno: u32, lvl: u16) -> Vec<u8> {
    let mut b = vec![0u8; sb.blocksize as usize];
    b[0..4].copy_from_slice(&t.magic().to_be_bytes());
    b[H_LEVEL..H_LEVEL + 2].copy_from_slice(&lvl.to_be_bytes());
    set_leftsib(&mut b, NULLAGBLOCK);
    set_rightsib(&mut b, NULLAGBLOCK);
    b[H_BLKNO..H_BLKNO + 8].copy_from_slice(&sb.agb_daddr(agno, agbno).to_be_bytes());
    b[H_UUID..H_UUID + 16].copy_from_slice(&sb.block_uuid());
    b[H_OWNER..H_OWNER + 4].copy_from_slice(&agno.to_be_bytes());
    b
}

pub fn rec_at(t: Tree, b: &[u8], i: usize) -> &[u8] {
    let rs = t.rec_size();
    &b[SBLOCK_HDR_SIZE + i * rs..SBLOCK_HDR_SIZE + (i + 1) * rs]
}
pub fn key_at(t: Tree, b: &[u8], i: usize) -> &[u8] {
    let ks = t.key_size();
    &b[SBLOCK_HDR_SIZE + i * ks..SBLOCK_HDR_SIZE + (i + 1) * ks]
}
fn ptr_off(t: Tree, b: &[u8], i: usize) -> usize {
    SBLOCK_HDR_SIZE + t.max_node(b.len()) * t.key_size() + i * 4
}
pub fn ptr_at(t: Tree, b: &[u8], i: usize) -> u32 {
    be32(b, ptr_off(t, b, i))
}

/// One entry of a block in a form that moves between blocks: a leaf record, or a node key and
/// its child pointer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub data: Vec<u8>,
    pub ptr: u32,
}

pub fn entry_get(t: Tree, b: &[u8], i: usize) -> Entry {
    if level(b) == 0 {
        Entry { data: rec_at(t, b, i).to_vec(), ptr: 0 }
    } else {
        Entry { data: key_at(t, b, i).to_vec(), ptr: ptr_at(t, b, i) }
    }
}

pub fn entry_set(t: Tree, b: &mut [u8], i: usize, e: &Entry) {
    if level(b) == 0 {
        let rs = t.rec_size();
        let o = SBLOCK_HDR_SIZE + i * rs;
        b[o..o + rs].copy_from_slice(&e.data);
    } else {
        let ks = t.key_size();
        let o = SBLOCK_HDR_SIZE + i * ks;
        b[o..o + ks].copy_from_slice(&e.data);
        let po = ptr_off(t, b, i);
        b[po..po + 4].copy_from_slice(&e.ptr.to_be_bytes());
    }
}

/// All entries of a block.
pub fn entries(t: Tree, b: &[u8]) -> Vec<Entry> {
    (0..numrecs(b)).map(|i| entry_get(t, b, i)).collect()
}

/// Rewrite the entry arrays and numrecs from `es` (at most the block's capacity).
pub fn set_entries(t: Tree, b: &mut [u8], es: &[Entry]) {
    set_numrecs(b, es.len());
    for (i, e) in es.iter().enumerate() {
        entry_set(t, b, i, e);
    }
}

pub fn max_entries(t: Tree, b: &[u8]) -> usize {
    if level(b) == 0 {
        t.max_leaf(b.len())
    } else {
        t.max_node(b.len())
    }
}

pub fn min_entries(t: Tree, b: &[u8]) -> usize {
    max_entries(t, b) / 2
}

/// Parent entry describing child block `b`: the first record/key, and for the rmapbt the high key
/// (maximum of the children's high keys).
pub fn node_entry_for(t: Tree, b: &[u8]) -> Vec<u8> {
    let n = numrecs(b);
    match t {
        Tree::Bno | Tree::Cnt => {
            if level(b) == 0 {
                rec_at(t, b, 0).to_vec()
            } else {
                key_at(t, b, 0).to_vec()
            }
        }
        Tree::Ino | Tree::Fino | Tree::Refc => {
            if level(b) == 0 {
                rec_at(t, b, 0)[..4].to_vec()
            } else {
                key_at(t, b, 0).to_vec()
            }
        }
        Tree::Rmap => {
            let mut out = Vec::with_capacity(40);
            let mut hi: Vec<u8> = Vec::new();
            if level(b) == 0 {
                out.extend_from_slice(&t.lowkey(rec_at(t, b, 0)));
                for i in 0..n {
                    let h = t.highkey(rec_at(t, b, i));
                    if hi.is_empty() || h > hi {
                        hi = h;
                    }
                }
            } else {
                out.extend_from_slice(&key_at(t, b, 0)[..20]);
                for i in 0..n {
                    let h = key_at(t, b, i)[20..40].to_vec();
                    if hi.is_empty() || h > hi {
                        hi = h;
                    }
                }
            }
            out.extend_from_slice(&hi);
            out
        }
    }
}

// ---- AGFL ----

/// Byte offset of AGFL slot `i` in the AGFL sector.
pub fn agfl_slot_off(i: usize) -> usize {
    AGFL_HDR_SIZE + 4 * i
}

/// Free list blocks the AGFL should hold for an allocation or free in an AG whose trees have the
/// given levels: every tree may split at every level plus grow a root, twice over (a free of one
/// extent merges and re-inserts), and two spare. Generous against the minimum Linux keeps, so a
/// refill that itself splits a tree never runs dry. Capped by the AGFL size.
pub fn agfl_min_free(sb: &Superblock, levels: [u32; 3]) -> usize {
    let n = 2 * levels.iter().map(|l| *l as usize + 1).sum::<usize>() + 2;
    n.min(agfl_size(sb) - 8)
}
