//! What a volume may say about itself. Everything read from the medium is only a claim until it was compared with something
//! else: the superblock with the size of the device, a node block with the place it was reached through (its footer names its
//! number, its owner and its position in the owner's tree), a directory's size with what a block tree can map. The checks
//! have no device access and no state, so the host tests in `servers/f2fs-tests` include this file verbatim.
//!
//! The position in the footer is also what bounds every walk: a node block fits one place of one file, so no walk visits a
//! block twice, whatever the numbers in the nodes above it are.

use alloc::vec::Vec;

const BLOCK: usize = 4096;
const FOOTER: usize = 4072;
/// Addresses per direct node, node numbers per indirect node.
pub const N: usize = 1018;
/// Node offsets of the footers (Linux `get_node_path`).
const OFS_IND1: u32 = 3;
const OFS_IND2: u32 = 4 + N as u32;
const OFS_DIND: u32 = 5 + 2 * N as u32;
const OFS_XATTR: u32 = 0x1FFF_FFFF;
/// Byte offsets in an inode.
const I_XATTR_NID: usize = 76;
const I_ADDR: usize = 360;
const I_NID: usize = 4052;

fn r32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }
fn r64(b: &[u8], o: usize) -> u64 { r32(b, o) as u64 | (r32(b, o + 4) as u64) << 32 }

// ── The superblock ───────────────────────────────────────────────────────────

/// Checkpoint segments: Linux always makes 2 (one per pack).
const MAX_CKPT_SEGS: u64 = 16;
/// Bytes for the version bitmaps in a commit block.
const BITMAP_ROOM: u64 = 4092 - 192;
/// The features of the volume, and the one of `mkfs.f2fs -O ro`: it is never written, so it has no segment summaries.
const FEATURE: usize = 2180;
const FEAT_RO: u64 = 0x4000;

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Fit {
    Whole,
    /// The main area ends behind the end of the device (a copy that was cut off): good enough to read what is there.
    Cut,
}

/// Do the areas the superblock `sb` (its 1024 bytes offset already taken off) describes lie in the volume one after the
/// other, is each as large as the others need it, and is the volume on the device (`dev_blocks`, 0 = not known)? Linux
/// `sanity_check_raw_super`, for the fields used here. Every loop over segments, tables and bitmaps ends at these counts.
/// Only for 4 KiB blocks and 512-block segments, which the caller has checked.
pub fn check_super(sb: &[u8], dev_blocks: u64) -> Result<Fit, &'static str> {
    let seg = 512u64;
    let f = |o: usize| r32(sb, o) as u64;
    let blocks = r64(sb, 36);
    let (ckpt, sit, nat, ssa, main) = (f(52), f(56), f(60), f(64), f(68));
    let (cp_at, sit_at, nat_at, ssa_at, main_at, root) = (f(76), f(80), f(84), f(88), f(92), f(96));
    if !(2..=MAX_CKPT_SEGS).contains(&ckpt) || sit == 0 || nat < 2 || (ssa == 0 && f(FEATURE) & FEAT_RO == 0) || main == 0 { return Err("segment counts"); }
    if cp_at < 2 || cp_at + ckpt * seg > sit_at || sit_at + sit * seg > nat_at
        || nat_at + nat * seg > ssa_at || ssa_at + ssa * seg > main_at {
        return Err("areas overlap");
    }
    let end = main_at + main * seg;
    // (block addresses have 32 bits, and the last one means "reserved")
    if end > blocks || end > u32::MAX as u64 { return Err("main area larger than the volume"); }
    // (a volume with one SIT segment has one copy of the table)
    if if sit >= 2 { sit / 2 } else { sit } * seg * 55 < main { return Err("SIT too small"); }
    if nat / 2 * (seg / 8) > BITMAP_ROOM { return Err("NAT too large"); }
    if root == 0 || root >= nat / 2 * seg * 455 { return Err("root inode number"); }
    // The payload, both commit blocks and the six summaries share a pack of one segment.
    if f(1664) >= seg - 2 - 6 { return Err("checkpoint payload"); }
    if dev_blocks == 0 || end <= dev_blocks { return Ok(Fit::Whole); }
    if main_at >= dev_blocks { return Err("tables behind the end of the device"); }
    Ok(Fit::Cut)
}

/// May block address `a`, found in a node, be read or written as a file's data? Only in the main area (Linux
/// `f2fs_is_valid_blkaddr`): everything before it is the volume's own tables.
#[inline]
pub fn in_main(a: u32, main_at: u32, segs: u32, seg_blocks: u32) -> bool {
    a >= main_at && ((a - main_at) as u64) < segs as u64 * seg_blocks as u64
}

// ── Directories ──────────────────────────────────────────────────────────────

/// Most blocks an inode can map.
pub const MAX_FILE_BLOCKS: u64 = ((I_NID - I_ADDR) / 4 + 2 * N + 2 * N * N + N * N * N) as u64;

/// Number of blocks of a directory of `size` bytes; None: no directory has that size.
pub fn dir_blocks(size: u64) -> Option<u64> {
    let n = size.div_ceil(BLOCK as u64);
    if n <= MAX_FILE_BLOCKS { Some(n) } else { None }
}

/// The largest name (Linux `F2FS_NAME_LEN`).
pub const NAME_LEN: usize = 255;

// ── Node trees ───────────────────────────────────────────────────────────────

/// Is `b` node `nid`, at position `ofs` of its file's tree?
#[inline]
pub fn node_at(b: &[u8], nid: u32, ofs: u32) -> bool { r32(b, FOOTER) == nid && r32(b, FOOTER + 8) >> 3 == ofs }

/// [`node_at`], of file `ino`. For whoever changes something: data under a wrong owner can still be read, but its blocks must
/// not be freed or written for a file they may not belong to.
#[inline]
pub fn node_is(b: &[u8], nid: u32, ino: u32, ofs: u32) -> bool { node_at(b, nid, ofs) && r32(b, FOOTER + 4) == ino }

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Bad {
    /// Not what it is reached as, or more than the volume holds.
    Wrong,
    Io,
    NoMem,
}

/// Where the nodes come from.
pub trait Nodes {
    /// The address of node `nid`, 0: none.
    fn nat(&mut self, nid: u32) -> u32;
    /// Copy the block at `addr`; false: it cannot be read.
    fn read(&mut self, addr: u32, b: &mut [u8; BLOCK]) -> bool;
    /// Offset and number of the block addresses in inode `b`.
    fn direct(&self, b: &[u8; BLOCK]) -> (usize, usize);
}

/// What a walk finds: a node (number, address), or a used slot (address, owner node, slot: the SSA entry's `ofs_in_node`).
pub enum Item { Node(u32, u32), Data(u32, u32, u16) }

/// Node `nid` of file `ino` at position `ofs` into `b`: its address, None when there is no such node.
fn get<V: Nodes>(v: &mut V, nid: u32, ino: u32, ofs: u32, b: &mut [u8; BLOCK]) -> Result<Option<u32>, Bad> {
    if nid == 0 { return Ok(None); }
    let a = v.nat(nid);
    if a == 0 { return Ok(None); }
    if !v.read(a, b) { return Err(Bad::Io); }
    if !node_is(b, nid, ino, ofs) { return Err(Bad::Wrong); }
    Ok(Some(a))
}

fn slots<F: FnMut(Item) -> Result<(), Bad>>(b: &[u8], nid: u32, f: &mut F) -> Result<(), Bad> {
    for (i, s) in b.chunks_exact(4).enumerate() {
        let a = r32(s, 0);
        if a != 0 { f(Item::Data(a, nid, i as u16))?; }
    }
    Ok(())
}

fn dnode<V: Nodes, F: FnMut(Item) -> Result<(), Bad>>(v: &mut V, nid: u32, ino: u32, ofs: u32, f: &mut F) -> Result<(), Bad> {
    let mut b = [0u8; BLOCK];
    let Some(a) = get(v, nid, ino, ofs, &mut b)? else { return Ok(()) };
    f(Item::Node(nid, a))?;
    slots(&b[..FOOTER], nid, f)
}

fn indirect<V: Nodes, F: FnMut(Item) -> Result<(), Bad>>(v: &mut V, nid: u32, ino: u32, ofs: u32, f: &mut F) -> Result<(), Bad> {
    let mut b = [0u8; BLOCK];
    let Some(a) = get(v, nid, ino, ofs, &mut b)? else { return Ok(()) };
    f(Item::Node(nid, a))?;
    for i in 0..N { dnode(v, r32(&b, i * 4), ino, ofs + 1 + i as u32, f)?; }
    Ok(())
}

/// Every node and every used slot of inode `ino`. Each node block is read once and checked before what it says is used.
pub fn walk<V: Nodes, F: FnMut(Item) -> Result<(), Bad>>(v: &mut V, ino: u32, f: &mut F) -> Result<(), Bad> {
    let mut b = [0u8; BLOCK];
    let Some(a) = get(v, ino, ino, 0, &mut b)? else { return Ok(()) };
    f(Item::Node(ino, a))?;
    let (base, n) = v.direct(&b);
    slots(&b[base..base + n * 4], ino, f)?;
    let nid = |i: usize| r32(&b, I_NID + i * 4);
    let (x, d0, d1, i0, i1, dd) = (r32(&b, I_XATTR_NID), nid(0), nid(1), nid(2), nid(3), nid(4));
    if let Some(a) = get(v, x, ino, OFS_XATTR, &mut b)? { f(Item::Node(x, a))?; }
    dnode(v, d0, ino, 1, f)?;
    dnode(v, d1, ino, 2, f)?;
    indirect(v, i0, ino, OFS_IND1, f)?;
    indirect(v, i1, ino, OFS_IND2, f)?;
    if let Some(a) = get(v, dd, ino, OFS_DIND, &mut b)? {
        f(Item::Node(dd, a))?;
        for j in 0..N { indirect(v, r32(&b, j * 4), ino, OFS_DIND + 1 + j as u32 * (N as u32 + 1), f)?; }
    }
    Ok(())
}

/// The block tree of an inode.
#[derive(Default)]
pub struct Tree {
    pub nodes: Vec<(u32, u32)>,
    pub data: Vec<(u32, u32, u16)>,
}

fn push<T>(v: &mut Vec<T>, x: T) -> Result<(), Bad> {
    v.try_reserve(1).map_err(|_| Bad::NoMem)?;
    v.push(x);
    Ok(())
}

/// [`walk`] into lists; a file cannot have more blocks than the `max` of the volume.
pub fn tree<V: Nodes>(v: &mut V, ino: u32, max: u64) -> Result<Tree, Bad> {
    let mut t = Tree::default();
    walk(v, ino, &mut |x| {
        if (t.nodes.len() + t.data.len()) as u64 >= max { return Err(Bad::Wrong); }
        match x { Item::Node(n, a) => push(&mut t.nodes, (n, a)), Item::Data(a, n, i) => push(&mut t.data, (a, n, i)) }
    })?;
    Ok(t)
}

/// Collect `it` sorted, each value once.
pub fn sorted(it: impl Iterator<Item = u32>) -> Result<Vec<u32>, Bad> {
    let mut v = Vec::new();
    for x in it { push(&mut v, x)?; }
    v.sort_unstable();
    v.dedup();
    Ok(v)
}

/// Add to `out` what is in `a` and not in `b` (both [`sorted`]).
pub fn minus(a: &[u32], b: &[u32], out: &mut Vec<u32>) -> Result<(), Bad> {
    for &x in a { if b.binary_search(&x).is_err() { push(out, x)?; } }
    Ok(())
}
