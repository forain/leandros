//! The da btree in core: the hash tree above the leaves of a node-form directory (`dirnode.rs`) and of a node-form
//! attribute fork (`attrnode.rs`), and the block store the edits work on.
//!
//! Written from the book ("Variable Length Record B+trees", "Directory Structure"); no Linux/xfsprogs source.
//!
//! Facts of the format: every block starts with the 56-byte da3 header (forward and backward sibling, magic,
//! checksum, own address, LSN, uuid, owner), a node block then has its entry count, its level (1 = the nodes above the
//! leaves) and 8-byte entries (last hash of the child, file block of the child) in hash order. The root always stays at the
//! first file block of its area: a root that splits moves its contents to a new block and becomes a node with one
//! child, a root node with one child takes the child's contents. Blocks of one level are linked both ways.
//!
//! The model is the one of `dir.rs`: an edit works on copies (`Blocks`), reads what it needs through the log's
//! cache, and nothing of the volume changes before the caller stores the difference in its transaction. A refusal or
//! a failed allocation leaves the volume alone.
use crate::*;
use alloc::borrow::Cow;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::marker::PhantomData;
use xfs_core::crc::verify_cksum;
use xfs_core::dir::*;
use xfs_core::util::*;

/// Bytes before the entries of a node block and of a directory leaf block.
pub(crate) const DA_HDR: usize = 64;
const COUNT: usize = 56;
const LEVEL: usize = 58;
/// Most levels of nodes above the leaves.
const MAX_LEVEL: usize = 5;

/// Where blocks are read from: the log's cache, or nothing at all (tests).
pub trait Src {
    /// Read filesystem block `fsb`; returns its address on the device.
    fn read_fsb(&self, fsb: u64, b: &mut [u8]) -> Result<u64>;
}
impl<D: LogDev> Src for XLog<D> {
    fn read_fsb(&self, fsb: u64, b: &mut [u8]) -> Result<u64> {
        let daddr = self.sb.fsb_daddr(fsb);
        self.read_cached(daddr, b)?;
        Ok(daddr)
    }
}

/// One file block in core.
#[derive(Clone, Debug)]
pub(crate) struct Blk {
    pub b: Vec<u8>,
    pub st: St,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum St {
    /// Part of the file; may differ from the volume.
    Live,
    /// Not part of the file any more.
    Gone,
}

/// The metadata blocks of one inode by file block: read on demand, changed in core only.
#[derive(Clone, Debug)]
pub(crate) struct Blocks {
    pub owner: u64,
    pub bs: usize,
    /// The mapping of the volume.
    map: Vec<Ext>,
    pub cur: BTreeMap<u64, Blk>,
    /// `cur` is the whole file (it was built in core): what the volume maps besides goes away.
    pub whole: bool,
}

impl Blocks {
    pub fn new(owner: u64, bs: usize, map: Vec<Ext>) -> Blocks {
        Blocks { owner, bs, map, cur: BTreeMap::new(), whole: false }
    }
    /// An empty file whose blocks are all made in core.
    pub fn whole(owner: u64, bs: usize) -> Blocks {
        Blocks { owner, bs, map: Vec::new(), cur: BTreeMap::new(), whole: true }
    }
    pub fn try_clone(&self) -> Result<Blocks> {
        let mut map = try_with_cap(self.map.len())?;
        map.extend_from_slice(&self.map);
        let mut cur = BTreeMap::new();
        for (k, v) in &self.cur {
            cur.insert(*k, Blk { b: try_bytes(&v.b)?, st: v.st });
        }
        Ok(Blocks { owner: self.owner, bs: self.bs, map, cur, whole: self.whole })
    }

    fn ext(&self, off: u64) -> Option<&Ext> {
        if self.whole {
            return None;
        }
        self.map.get(self.map.partition_point(|e| e.end() <= off)).filter(|e| e.off <= off)
    }
    /// Is `off` a block of the file?
    pub fn mapped(&self, off: u64) -> bool {
        match self.cur.get(&off) {
            Some(b) => b.st != St::Gone,
            None => self.ext(off).is_some(),
        }
    }
    /// The first block of [lo, hi) that is not mapped.
    pub fn first_hole(&self, lo: u64, hi: u64) -> Option<u64> {
        (lo..hi).find(|&o| !self.mapped(o))
    }
    /// The last mapped block below `lim`.
    pub fn last_below(&self, lim: u64) -> Option<u64> {
        let a = self.cur.range(..lim).rev().find(|(_, b)| b.st != St::Gone).map(|(k, _)| *k);
        let exts = if self.whole { &[][..] } else { &self.map[..self.map.partition_point(|e| e.off < lim)] };
        let b = exts.iter().rev().find_map(|e| (e.off..e.end().min(lim)).rev().find(|&o| self.mapped(o)));
        a.max(b)
    }

    /// Read a block of the volume and check what every directory block says about itself.
    fn read<S: Src>(&self, xl: &S, off: u64) -> Result<Vec<u8>> {
        let e = self.ext(off).ok_or(LogError::Corrupt("da: block not mapped"))?;
        let mut b = try_zeroed(self.bs)?;
        let daddr = xl.read_fsb(e.fsb + (off - e.off), &mut b)?;
        let h = hdr(&b).ok_or(LogError::Corrupt("da: unknown block magic"))?;
        if !verify_cksum(&b, h.crc) || be64(&b, h.blkno) != daddr || be64(&b, h.owner) != self.owner {
            return Err(LogError::Corrupt("da: bad block header"));
        }
        Ok(b)
    }
    /// The contents of block `off` as the edits left it.
    pub fn peek<S: Src>(&self, xl: &S, off: u64) -> Result<Cow<'_, [u8]>> {
        match self.cur.get(&off) {
            Some(b) if b.st == St::Gone => Err(LogError::Corrupt("da: use of a freed block")),
            Some(b) => Ok(Cow::Borrowed(&b.b)),
            None => Ok(Cow::Owned(self.read(xl, off)?)),
        }
    }
    /// Block `off` for a change.
    pub fn edit<S: Src>(&mut self, xl: &S, off: u64) -> Result<&mut [u8]> {
        if !self.cur.contains_key(&off) {
            let b = self.read(xl, off)?;
            self.cur.insert(off, Blk { b, st: St::Live });
        }
        match self.cur.get_mut(&off) {
            Some(k) if k.st != St::Gone => Ok(&mut k.b),
            _ => Err(LogError::Corrupt("da: use of a freed block")),
        }
    }
    /// Make `off` a block of the file with contents `b` (header addresses are filled in when it is stored).
    pub fn create(&mut self, off: u64, b: Vec<u8>) -> Result<()> {
        if self.mapped(off) {
            return Err(LogError::Corrupt("da: new block over an old one"));
        }
        self.cur.insert(off, Blk { b, st: St::Live });
        Ok(())
    }
    /// Take `off` out of the file.
    pub fn drop_blk(&mut self, off: u64) {
        self.cur.insert(off, Blk { b: Vec::new(), st: St::Gone });
    }
    /// Two different blocks for a change.
    fn edit2<S: Src, R>(&mut self, xl: &S, l: u64, r: u64, f: impl FnOnce(&mut [u8], &mut [u8]) -> R) -> Result<R> {
        if l == r {
            return Err(LogError::Corrupt("da: a block is its own sibling"));
        }
        self.edit(xl, l)?;
        self.edit(xl, r)?;
        // taken out for the time of the call: two borrows of one map
        let mut a = core::mem::take(&mut self.cur.get_mut(&l).ok_or(LogError::Corrupt("da: block"))?.b);
        let res = match self.cur.get_mut(&r) {
            Some(b) => Ok(f(&mut a, &mut b.b)),
            None => Err(LogError::Corrupt("da: block")),
        };
        if let Some(x) = self.cur.get_mut(&l) {
            x.b = a;
        }
        res
    }
}

/// Offsets of the self-describing fields of a directory or da block.
#[derive(Clone, Copy)]
pub(crate) struct Hdr {
    pub crc: usize,
    pub blkno: usize,
    pub uuid: usize,
    pub owner: usize,
    /// The parts of the first `DA_HDR` bytes that are contents, not identity.
    pub body: [(usize, usize); 2],
}

pub(crate) fn hdr(b: &[u8]) -> Option<Hdr> {
    if b.len() < DA_HDR {
        return None;
    }
    if matches!(be32(b, 0), DIR3_BLOCK_MAGIC | DIR3_DATA_MAGIC | DIR3_FREE_MAGIC) {
        return Some(Hdr { crc: DIR3_CRC_OFF, blkno: 8, uuid: 24, owner: 40, body: [(0, 4), (48, 64)] });
    }
    if matches!(be16(b, 8), DA3_NODE_MAGIC | DIR3_LEAF1_MAGIC | DIR3_LEAFN_MAGIC | ATTR3_LEAF_MAGIC) {
        return Some(Hdr { crc: DA3_CRC_OFF, blkno: 16, uuid: 32, owner: 48, body: [(0, 12), (56, 64)] });
    }
    None
}

// ---- 8-byte entries after the 64-byte header (node blocks; directory leaves have the same geometry) ----

pub(crate) fn cnt(b: &[u8]) -> usize {
    be16(b, COUNT) as usize
}
pub(crate) fn set_cnt(b: &mut [u8], n: usize) {
    b[COUNT..COUNT + 2].copy_from_slice(&(n as u16).to_be_bytes());
}
pub(crate) fn max_ents(bs: usize) -> usize {
    (bs - DA_HDR) / 8
}
pub(crate) fn ent(b: &[u8], i: usize) -> (u32, u32) {
    (be32(b, DA_HDR + 8 * i), be32(b, DA_HDR + 8 * i + 4))
}
pub(crate) fn set_ent(b: &mut [u8], i: usize, e: (u32, u32)) {
    let o = DA_HDR + 8 * i;
    b[o..o + 4].copy_from_slice(&e.0.to_be_bytes());
    b[o + 4..o + 8].copy_from_slice(&e.1.to_be_bytes());
}
/// Insert before entry `i`; the caller made sure of the room.
pub(crate) fn ins_ent(b: &mut [u8], i: usize, e: (u32, u32)) {
    let n = cnt(b);
    b.copy_within(DA_HDR + 8 * i..DA_HDR + 8 * n, DA_HDR + 8 * i + 8);
    set_ent(b, i, e);
    set_cnt(b, n + 1);
}
pub(crate) fn del_ent(b: &mut [u8], i: usize) {
    let n = cnt(b);
    b.copy_within(DA_HDR + 8 * (i + 1)..DA_HDR + 8 * n, DA_HDR + 8 * i);
    set_ent(b, n - 1, (0, 0));
    set_cnt(b, n - 1);
}
/// Move the entries from `at` on to the empty block `r`.
pub(crate) fn split_ents(l: &mut [u8], r: &mut [u8], at: usize) {
    let n = cnt(l);
    r[DA_HDR..DA_HDR + 8 * (n - at)].copy_from_slice(&l[DA_HDR + 8 * at..DA_HDR + 8 * n]);
    l[DA_HDR + 8 * at..DA_HDR + 8 * n].fill(0);
    set_cnt(r, n - at);
    set_cnt(l, at);
}
/// Append the entries of `r` to `l`.
pub(crate) fn join_ents(l: &mut [u8], r: &[u8]) {
    let (n, m) = (cnt(l), cnt(r));
    l[DA_HDR + 8 * n..DA_HDR + 8 * (n + m)].copy_from_slice(&r[DA_HDR..DA_HDR + 8 * m]);
    set_cnt(l, n + m);
}
/// The first entry whose hash is not below `h`.
pub(crate) fn lower(b: &[u8], h: u32) -> usize {
    let (mut lo, mut hi) = (0, cnt(b));
    while lo < hi {
        let m = (lo + hi) / 2;
        if ent(b, m).0 < h { lo = m + 1 } else { hi = m }
    }
    lo
}

fn forw(b: &[u8]) -> u64 {
    be32(b, 0) as u64
}
fn back(b: &[u8]) -> u64 {
    be32(b, 4) as u64
}
fn set_forw(b: &mut [u8], v: u64) {
    b[0..4].copy_from_slice(&(v as u32).to_be_bytes());
}
fn set_back(b: &mut [u8], v: u64) {
    b[4..8].copy_from_slice(&(v as u32).to_be_bytes());
}
fn is_node(b: &[u8]) -> bool {
    be16(b, 8) == DA3_NODE_MAGIC
}

/// What the tree must know about the leaves below it.
pub(crate) trait DaLeaf {
    const MAGIC: u16;
    /// Is the block's own structure usable (counts inside the block)?
    fn check(b: &[u8]) -> bool;
    fn last_hash(b: &[u8]) -> u32;
    fn is_empty(b: &[u8]) -> bool;
    /// No room for one more entry.
    fn is_full(b: &[u8]) -> bool;
    /// So few entries that a merge with a neighbour is worth a look.
    fn is_small(b: &[u8]) -> bool;
    /// Drop what a removal left behind; true when there was something (the last hash may have changed).
    fn tidy(b: &mut [u8]) -> bool;
    /// Move the upper half to the empty leaf `r` (header done, body zero).
    fn split(l: &mut [u8], r: &mut [u8]);
    /// Append `r` to `l` when both fit one block with room to spare; false: nothing changed.
    fn join(l: &mut [u8], r: &mut [u8]) -> bool;
}

/// The way from the root to a leaf: (node block, index of the child taken), root first.
#[derive(Debug)]
pub(crate) struct Path {
    pub nodes: Vec<(u64, usize)>,
    pub leaf: u64,
    /// The leaf the path was made for: `next` does not come back to it.
    first: u64,
}

/// A da btree: its root is file block `root`, all its blocks lie in [root, end).
pub(crate) struct Da<T> {
    pub root: u64,
    pub end: u64,
    /// Tests: `dir_break` of the log (see `XLog::dir_break`).
    pub brk: u32,
    pub t: PhantomData<T>,
}

impl<T: DaLeaf> Da<T> {
    fn last(b: &[u8]) -> u32 {
        if !is_node(b) {
            T::last_hash(b)
        } else {
            cnt(b).checked_sub(1).map_or(0, |i| ent(b, i).0)
        }
    }

    /// Go down from `at` (a block of level `lvl`, None: the root, any level): towards the first leaf that can hold
    /// `h`, or the leftmost one. Returns the leaf and the leaf it names as the one before it.
    fn walk<S: Src>(&self, xl: &S, bl: &Blocks, mut at: u64, mut lvl: Option<usize>, h: Option<u32>, p: &mut Vec<(u64, usize)>) -> Result<(u64, u64)> {
        loop {
            let b = bl.peek(xl, at)?;
            if !is_node(&b) {
                if be16(&b, 8) != T::MAGIC || lvl.is_some_and(|l| l != 0) || !T::check(&b) {
                    return Err(LogError::Corrupt("da: bad leaf block"));
                }
                return Ok((at, back(&b)));
            }
            let (n, l) = (cnt(&b), be16(&b, LEVEL) as usize);
            if n == 0 || n > max_ents(bl.bs) || l == 0 || l > MAX_LEVEL || lvl.is_some_and(|x| x != l) {
                return Err(LogError::Corrupt("da: bad node block"));
            }
            let i = h.map_or(0, |h| lower(&b, h).min(n - 1));
            let next = ent(&b, i).1 as u64;
            if next <= self.root || next >= self.end {
                return Err(LogError::Corrupt("da: child outside the tree's area"));
            }
            try_push(p, (at, i))?;
            at = next;
            lvl = Some(l - 1);
        }
    }

    /// The path to the first leaf that can hold hash `h` (the last leaf when every hash is smaller).
    pub fn descend<S: Src>(&self, xl: &S, bl: &Blocks, h: u32) -> Result<Path> {
        let mut nodes = Vec::new();
        let leaf = self.walk(xl, bl, self.root, None, Some(h), &mut nodes)?.0;
        Ok(Path { nodes, leaf, first: leaf })
    }
    /// The path to the first leaf.
    pub fn first<S: Src>(&self, xl: &S, bl: &Blocks) -> Result<Path> {
        let mut nodes = Vec::new();
        let leaf = self.walk(xl, bl, self.root, None, None, &mut nodes)?.0;
        Ok(Path { nodes, leaf, first: leaf })
    }
    /// Move `p` to the next leaf; false at the last one. The leaf has to name the one before it, so no leaf comes twice, however
    /// often the nodes name it.
    pub fn next<S: Src>(&self, xl: &S, bl: &Blocks, p: &mut Path) -> Result<bool> {
        // up to the first node that has a child further right (looked for before `p` changes)
        let mut k = p.nodes.len();
        let (blk, i, l) = loop {
            if k == 0 {
                return Ok(false);
            }
            let (blk, i) = p.nodes[k - 1];
            let b = bl.peek(xl, blk)?;
            if i + 1 < cnt(&b) {
                break (blk, i + 1, be16(&b, LEVEL) as usize);
            }
            k -= 1;
        };
        p.nodes.truncate(k);
        p.nodes[k - 1].1 = i;
        let c = ent(&bl.peek(xl, blk)?, i).1 as u64;
        if c <= self.root || c >= self.end || l == 0 {
            return Err(LogError::Corrupt("da: child outside the tree's area"));
        }
        let (leaf, before) = self.walk(xl, bl, c, Some(l - 1), None, &mut p.nodes)?;
        if before != p.leaf || leaf == p.first {
            return Err(LogError::Corrupt("da: leaf sibling link"));
        }
        p.leaf = leaf;
        Ok(true)
    }

    /// The last hash of the child at the end of `nodes` is now `h`: correct the parents.
    pub fn fix_up<S: Src>(&self, xl: &S, bl: &mut Blocks, nodes: &[(u64, usize)], h: u32) -> Result<()> {
        if self.brk == 7 {
            return Ok(());
        }
        for &(blk, i) in nodes.iter().rev() {
            let (old, n) = {
                let b = bl.peek(xl, blk)?;
                (ent(&b, i), cnt(&b))
            };
            if old.0 == h {
                return Ok(());
            }
            set_ent(bl.edit(xl, blk)?, i, (h, old.1));
            if i + 1 != n {
                return Ok(());
            }
        }
        Ok(())
    }

    fn new_off(&self, bl: &Blocks) -> Result<u64> {
        bl.first_hole(self.root + 1, self.end).ok_or(LogError::NoSpace)
    }

    /// Move the root's contents to a new block; the root becomes a node with that one child.
    fn grow_root<S: Src>(&self, xl: &S, bl: &mut Blocks) -> Result<()> {
        let off = self.new_off(bl)?;
        let copy = try_bytes(&bl.peek(xl, self.root)?)?;
        let lvl = if is_node(&copy) { be16(&copy, LEVEL) as usize + 1 } else { 1 };
        if lvl > MAX_LEVEL {
            return Err(LogError::Unsupported("da: tree too deep"));
        }
        let h = Self::last(&copy);
        let r = bl.edit(xl, self.root)?;
        r[0..8].fill(0);
        r[8..10].copy_from_slice(&DA3_NODE_MAGIC.to_be_bytes());
        r[COUNT..].fill(0);
        r[LEVEL..LEVEL + 2].copy_from_slice(&(lvl as u16).to_be_bytes());
        set_cnt(r, 1);
        set_ent(r, 0, (h, off as u32));
        bl.create(off, copy)
    }

    /// Split child `i` of node `p` (which has room for one more entry).
    fn split_child<S: Src>(&self, xl: &S, bl: &mut Blocks, p: u64, i: usize) -> Result<()> {
        let c = ent(&bl.peek(xl, p)?, i).1 as u64;
        let off = self.new_off(bl)?;
        let mut r = try_zeroed(bl.bs)?;
        let (lh, rh, next) = {
            let l = bl.edit(xl, c)?;
            r[8..10].copy_from_slice(&l[8..10]);
            if is_node(l) {
                r[LEVEL..LEVEL + 2].copy_from_slice(&l[LEVEL..LEVEL + 2]);
                let half = cnt(l).div_ceil(2);
                split_ents(l, &mut r, half);
            } else {
                T::split(l, &mut r);
            }
            let next = forw(l);
            if self.brk != 9 {
                set_forw(l, off);
            }
            (Self::last(l), Self::last(&r), next)
        };
        set_forw(&mut r, next);
        set_back(&mut r, c);
        bl.create(off, r)?;
        if next != 0 {
            set_back(bl.edit(xl, next)?, off);
        }
        let pb = bl.edit(xl, p)?;
        set_ent(pb, i, (lh, c as u32));
        ins_ent(pb, i + 1, (rh, off as u32));
        Ok(())
    }

    /// The path to the leaf that takes an entry with hash `h`, with room for one: full blocks on the way are
    /// split, from the root down, so a parent always has room for the new sibling.
    pub fn room<S: Src>(&self, xl: &S, bl: &mut Blocks, h: u32) -> Result<Path> {
        // one split halves the leaf, so the second round finds room
        for _ in 0..4 {
            let p = self.descend(xl, bl, h)?;
            if T::tidy(bl.edit(xl, p.leaf)?) {
                let last = T::last_hash(&bl.peek(xl, p.leaf)?);
                self.fix_up(xl, bl, &p.nodes, last)?;
            }
            if !T::is_full(&bl.peek(xl, p.leaf)?) {
                return Ok(p);
            }
            let max = max_ents(bl.bs);
            let grow = {
                let r = bl.peek(xl, self.root)?;
                !is_node(&r) || cnt(&r) >= max
            };
            if grow {
                self.grow_root(xl, bl)?;
            }
            let mut at = self.root;
            for _ in 0..=MAX_LEVEL {
                let (i, c) = self.child_for(xl, bl, at, h)?;
                let (node, full) = {
                    let b = bl.peek(xl, c)?;
                    (is_node(&b), if is_node(&b) { cnt(&b) >= max } else { T::is_full(&b) })
                };
                if full {
                    self.split_child(xl, bl, at, i)?;
                }
                if !node {
                    break;
                }
                at = self.child_for(xl, bl, at, h)?.1;
            }
        }
        Err(LogError::Corrupt("da: no room after splitting"))
    }
    fn child_for<S: Src>(&self, xl: &S, bl: &Blocks, at: u64, h: u32) -> Result<(usize, u64)> {
        let b = bl.peek(xl, at)?;
        let i = lower(&b, h).min(cnt(&b).saturating_sub(1));
        Ok((i, ent(&b, i).1 as u64))
    }

    /// Take `c` out of the chain of its level and out of the file.
    fn unlink<S: Src>(&self, xl: &S, bl: &mut Blocks, c: u64) -> Result<()> {
        let (f, b) = {
            let x = bl.peek(xl, c)?;
            (forw(&x), back(&x))
        };
        if f != 0 {
            set_back(bl.edit(xl, f)?, b);
        }
        if b != 0 {
            set_forw(bl.edit(xl, b)?, f);
        }
        bl.drop_blk(c);
        Ok(())
    }

    /// Merge the children `i` and `i + 1` of node `p` when they fit one block with room to spare.
    /// `up`: the path to `p`.
    fn join_pair<S: Src>(&self, xl: &S, bl: &mut Blocks, up: &[(u64, usize)], p: u64, i: usize) -> Result<bool> {
        let (l, r) = {
            let b = bl.peek(xl, p)?;
            (ent(&b, i).1 as u64, ent(&b, i + 1).1 as u64)
        };
        let max = max_ents(bl.bs);
        let node = {
            let (a, b) = (bl.peek(xl, l)?, bl.peek(xl, r)?);
            if is_node(&a) != is_node(&b) {
                return Err(LogError::Corrupt("da: siblings of different kinds"));
            }
            if is_node(&a) && cnt(&a) + cnt(&b) > max * 3 / 4 {
                return Ok(false);
            }
            is_node(&a)
        };
        let done = bl.edit2(xl, l, r, |a, b| {
            if node {
                join_ents(a, b);
                true
            } else {
                T::join(a, b)
            }
        })?;
        if !done {
            return Ok(false);
        }
        self.unlink(xl, bl, r)?;
        let h = Self::last(&bl.peek(xl, l)?);
        let b = bl.edit(xl, p)?;
        set_ent(b, i, (h, l as u32));
        del_ent(b, i + 1);
        if i + 1 == cnt(b) {
            self.fix_up(xl, bl, up, h)?;
        }
        Ok(true)
    }

    /// Entries left the leaf at the end of `p`: correct the hashes above it, free it when it is empty, merge it (and
    /// the nodes above) with a neighbour when it got small, and drop a level when the root has one child left.
    pub fn shrunk<S: Src>(&self, xl: &S, bl: &mut Blocks, p: &Path) -> Result<()> {
        let max = max_ents(bl.bs);
        let lh = {
            let b = bl.peek(xl, p.leaf)?;
            (!T::is_empty(&b)).then(|| T::last_hash(&b))
        };
        if let Some(h) = lh {
            self.fix_up(xl, bl, &p.nodes, h)?;
        }
        let mut k = p.nodes.len();
        while k > 0 {
            let child = p.nodes.get(k).map_or(p.leaf, |n| n.0);
            let (par, i) = p.nodes[k - 1];
            let (empty, small) = {
                let b = bl.peek(xl, child)?;
                if is_node(&b) { (cnt(&b) == 0, cnt(&b) < max * 3 / 8) } else { (T::is_empty(&b), T::is_small(&b)) }
            };
            let n = cnt(&bl.peek(xl, par)?);
            if empty {
                self.unlink(xl, bl, child)?;
                let b = bl.edit(xl, par)?;
                del_ent(b, i);
                if n > 1 && i + 1 == n {
                    let h = ent(b, n - 2).0;
                    self.fix_up(xl, bl, &p.nodes[..k - 1], h)?;
                }
            } else if !(small && ((i + 1 < n && self.join_pair(xl, bl, &p.nodes[..k - 1], par, i)?) || (i > 0 && self.join_pair(xl, bl, &p.nodes[..k - 1], par, i - 1)?))) {
                break;
            }
            k -= 1;
        }
        self.collapse(xl, bl)
    }

    /// A root node with one child takes the child's contents.
    pub fn collapse<S: Src>(&self, xl: &S, bl: &mut Blocks) -> Result<()> {
        if self.brk == 10 {
            return Ok(());
        }
        for _ in 0..=MAX_LEVEL {
            let c = {
                let r = bl.peek(xl, self.root)?;
                if !is_node(&r) || cnt(&r) > 1 {
                    return Ok(());
                }
                if cnt(&r) == 0 {
                    return Err(LogError::Corrupt("da: the tree lost its last leaf"));
                }
                ent(&r, 0).1 as u64
            };
            bl.edit2(xl, self.root, c, |r, c| {
                r[0..8].fill(0);
                r[8..10].copy_from_slice(&c[8..10]);
                r[COUNT..].copy_from_slice(&c[COUNT..]);
            })?;
            bl.drop_blk(c);
        }
        Ok(())
    }
}

/// Directory leaf blocks (LEAFN): 8-byte entries (hash, address / 8) in hash order. An address of 0 is a stale entry, which
/// Linux leaves behind on a removal; ours are removed at once, and a block is freed of old ones when it changes.
pub(crate) struct LeafN;

pub(crate) const STALE: usize = 58;

pub(crate) fn live(b: &[u8]) -> usize {
    (0..cnt(b)).filter(|&i| ent(b, i).1 != 0).count()
}
/// Drop the stale entries.
pub(crate) fn compact(b: &mut [u8]) {
    if be16(b, STALE) == 0 {
        return;
    }
    let (n, mut w) = (cnt(b), 0);
    for i in 0..n {
        let e = ent(b, i);
        if e.1 != 0 {
            set_ent(b, w, e);
            w += 1;
        }
    }
    b[DA_HDR + 8 * w..DA_HDR + 8 * n].fill(0);
    set_cnt(b, w);
    b[STALE..STALE + 2].fill(0);
}

impl DaLeaf for LeafN {
    const MAGIC: u16 = DIR3_LEAFN_MAGIC;
    fn check(b: &[u8]) -> bool {
        cnt(b) <= max_ents(b.len()) && be16(b, STALE) as usize == cnt(b) - live(b)
    }
    fn last_hash(b: &[u8]) -> u32 {
        cnt(b).checked_sub(1).map_or(0, |i| ent(b, i).0)
    }
    fn is_empty(b: &[u8]) -> bool {
        live(b) == 0
    }
    fn is_full(b: &[u8]) -> bool {
        live(b) >= max_ents(b.len())
    }
    fn is_small(b: &[u8]) -> bool {
        live(b) < max_ents(b.len()) * 3 / 8
    }
    fn tidy(b: &mut [u8]) -> bool {
        let any = be16(b, STALE) != 0;
        compact(b);
        any
    }
    fn split(l: &mut [u8], r: &mut [u8]) {
        compact(l);
        let half = cnt(l).div_ceil(2);
        split_ents(l, r, half);
    }
    fn join(l: &mut [u8], r: &mut [u8]) -> bool {
        if live(l) + live(r) > max_ents(l.len()) * 3 / 4 {
            return false;
        }
        compact(l);
        compact(r);
        join_ents(l, r);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoSrc;
    impl Src for NoSrc {
        fn read_fsb(&self, _fsb: u64, _b: &mut [u8]) -> Result<u64> {
            Err(LogError::Io)
        }
    }

    const BS: usize = 64 + 8 * 8; // eight entries a block: a tree of a few hundred entries is deep

    fn tree(brk: u32) -> (Da<LeafN>, Blocks) {
        let mut bl = Blocks::whole(1, BS);
        let mut b = alloc::vec![0u8; BS];
        b[8..10].copy_from_slice(&DIR3_LEAFN_MAGIC.to_be_bytes());
        bl.create(100, b).unwrap();
        (Da { root: 100, end: 100_000, brk, t: PhantomData }, bl)
    }

    fn add(t: &Da<LeafN>, bl: &mut Blocks, e: (u32, u32)) {
        let p = t.room(&NoSrc, bl, e.0).unwrap();
        let b = bl.edit(&NoSrc, p.leaf).unwrap();
        compact(b);
        let mut i = lower(b, e.0);
        while i < cnt(b) && ent(b, i) < e {
            i += 1;
        }
        ins_ent(b, i, e);
        let h = LeafN::last_hash(b);
        t.fix_up(&NoSrc, bl, &p.nodes, h).unwrap();
    }

    fn del(t: &Da<LeafN>, bl: &mut Blocks, e: (u32, u32)) {
        let mut p = t.descend(&NoSrc, bl, e.0).unwrap();
        loop {
            let at = {
                let b = bl.peek(&NoSrc, p.leaf).unwrap();
                (0..cnt(&b)).find(|&i| ent(&b, i) == e)
            };
            if let Some(i) = at {
                del_ent(bl.edit(&NoSrc, p.leaf).unwrap(), i);
                t.shrunk(&NoSrc, bl, &p).unwrap();
                return;
            }
            assert!(t.next(&NoSrc, bl, &mut p).unwrap(), "entry {e:?} not found by its hash");
        }
    }

    /// Every rule of the format: levels, hash order, the parent's hash is the child's last one, the sibling chain of every
    /// level, no block outside the tree. Returns the entries and the height.
    fn check(t: &Da<LeafN>, bl: &Blocks) -> core::result::Result<(Vec<(u32, u32)>, usize), &'static str> {
        let mut level = alloc::vec![t.root];
        let (mut seen, mut height, mut want) = (0usize, 0usize, None::<usize>);
        loop {
            let (mut next, mut out, mut leaves) = (Vec::new(), Vec::new(), false);
            for (i, &x) in level.iter().enumerate() {
                let b = bl.peek(&NoSrc, x).map_err(|_| "a child is missing")?;
                seen += 1;
                let (l, r) = (if i > 0 { level[i - 1] } else { 0 }, level.get(i + 1).copied().unwrap_or(0));
                if (back(&b), forw(&b)) != (l, r) {
                    return Err("sibling chain");
                }
                if x != t.root && cnt(&b) == 0 {
                    return Err("empty block");
                }
                if is_node(&b) {
                    let lv = be16(&b, LEVEL) as usize;
                    if want.is_some_and(|w| w != lv) {
                        return Err("level");
                    }
                    for k in 0..cnt(&b) {
                        let (h, c) = ent(&b, k);
                        let cb = bl.peek(&NoSrc, c as u64).map_err(|_| "a child is missing")?;
                        if Da::<LeafN>::last(&cb) != h {
                            return Err("parent's hash is not the child's last one");
                        }
                        next.push(c as u64);
                    }
                } else {
                    leaves = true;
                    out.extend((0..cnt(&b)).map(|k| ent(&b, k)));
                }
            }
            if leaves {
                if want.is_some_and(|w| w != 0) || !next.is_empty() {
                    return Err("leaves at different levels");
                }
                if !out.windows(2).all(|w| w[0].0 <= w[1].0) {
                    return Err("hash order");
                }
                if seen != bl.cur.values().filter(|b| b.st != St::Gone).count() {
                    return Err("a block outside the tree");
                }
                return Ok((out, height));
            }
            want = Some(be16(&bl.peek(&NoSrc, level[0]).map_err(|_| "?")?, LEVEL) as usize - 1);
            height += 1;
            level = next;
        }
    }

    fn run(brk: u32, seed: u64, hashes: u32) -> core::result::Result<usize, &'static str> {
        let (t, mut bl) = tree(brk);
        let mut model: Vec<(u32, u32)> = Vec::new();
        let mut x = seed | 1;
        let mut rnd = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 11) % n
        };
        let (mut a, mut top) = (0u32, 0usize);
        for phase in 0..4u64 {
            // grow, mix, shrink, grow
            for _ in 0..[900, 600, 1400, 200][phase as usize] {
                if model.is_empty() || rnd(100) < [100, 50, 5, 100][phase as usize] {
                    a += 1;
                    let e = (rnd(hashes as u64) as u32, a);
                    add(&t, &mut bl, e);
                    model.push(e);
                } else {
                    // one entry stays, as "." and ".." do in a directory
                    if model.len() == 1 {
                        continue;
                    }
                    let i = rnd(model.len() as u64) as usize;
                    del(&t, &mut bl, model.swap_remove(i));
                }
                let (mut got, h) = check(&t, &bl)?;
                top = top.max(h);
                got.sort();
                let mut w = model.clone();
                w.sort();
                if got != w {
                    return Err("entries differ from the model");
                }
            }
        }
        Ok(top)
    }

    #[test]
    fn tree_against_a_model() {
        for seed in 1..6 {
            assert!(run(0, seed * 77, u32::MAX).unwrap() >= 3, "the tree never got deep");
        }
    }

    /// Few different hashes: runs of equal ones span leaves, and every entry is still found.
    #[test]
    fn equal_hashes_across_leaves() {
        for seed in 1..4 {
            run(0, seed * 991, 12).unwrap();
        }
    }

    /// Leaves that name each other in a ring, and nodes that name one leaf many times: the walk ends.
    #[test]
    fn leaves_do_not_come_twice() {
        // children of the root, then the links (before, after) of leaves 101 and 102
        let walk = |kids: &[u32], l1: (u64, u64), l2: (u64, u64)| {
            let mut bl = Blocks::whole(1, BS);
            let mut r = alloc::vec![0u8; BS];
            r[8..10].copy_from_slice(&DA3_NODE_MAGIC.to_be_bytes());
            r[LEVEL + 1] = 1;
            for (i, k) in kids.iter().enumerate() {
                set_ent(&mut r, i, (5, *k));
            }
            set_cnt(&mut r, kids.len());
            bl.create(100, r).unwrap();
            for (at, l) in [(101, l1), (102, l2)] {
                let mut b = alloc::vec![0u8; BS];
                b[8..10].copy_from_slice(&DIR3_LEAFN_MAGIC.to_be_bytes());
                set_back(&mut b, l.0);
                set_forw(&mut b, l.1);
                bl.create(at, b).unwrap();
            }
            let t: Da<LeafN> = Da { root: 100, end: 100_000, brk: 0, t: PhantomData };
            let mut p = t.first(&NoSrc, &bl).unwrap();
            let mut n = 1;
            while t.next(&NoSrc, &bl, &mut p)? {
                n += 1;
            }
            Ok::<_, LogError>(n)
        };
        assert_eq!(walk(&[101, 102], (0, 102), (101, 0)), Ok(2));
        assert!(walk(&[101; 8], (0, 101), (0, 0)).is_err());
        assert!(walk(&[101; 8], (101, 101), (0, 0)).is_err());
        assert!(walk(&[101, 102, 101, 102, 101, 102], (102, 102), (101, 101)).is_err());
        assert!(walk(&[101, 102, 101, 102], (0, 102), (101, 101)).is_err());
        assert!(walk(&[101, 102, 102, 102], (0, 102), (101, 102)).is_err());
    }

    /// The checker sees a tree whose parents' hashes or sibling chains are not kept.
    #[test]
    fn broken_variants_are_caught() {
        assert!(run(7, 5, u32::MAX).is_err());
        assert!(run(9, 5, u32::MAX).is_err());
    }
}
