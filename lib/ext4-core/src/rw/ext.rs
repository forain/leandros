//! Extent trees: change one leaf, split or drop the nodes that this fills or empties. Block maps (ext2/3) can be cut, not extended.
use super::inodew::Raw;
use super::*;
use crate::inode::*;
use crate::map::{EXT_MAGIC, MAX_DEPTH};

/// Longest written and unwritten extent.
const MAX_LEN: u32 = 32768;
const MAX_UNWRITTEN: u32 = 32767;
/// The largest file block number plus one.
pub(super) const LBLK_END: u64 = u32::MAX as u64;
const BAD: Error = Error::Corrupt("extent tree");

/// An entry of a leaf (`p`: first block) or of an index node (`p`: child, `len` 0).
#[derive(Clone, Copy, Debug)]
pub(super) struct Ent {
    pub l: u32,
    pub len: u32,
    pub p: u64,
    pub un: bool,
}
impl Ent {
    fn end(&self) -> u64 { self.l as u64 + self.len as u64 }
    /// Does `n` continue this extent?
    fn joins(&self, n: &Ent) -> bool {
        self.un == n.un && self.end() == n.l as u64 && self.p + self.len as u64 == n.p && self.len + n.len <= if self.un { MAX_UNWRITTEN } else { MAX_LEN }
    }
}

struct Node {
    /// None: the root in the inode.
    blk: Option<u64>,
    depth: u16,
    e: Vec<Ent>,
    /// The entry the path goes through.
    at: usize,
}

fn parse(b: &[u8], root: bool) -> Result<(u16, Vec<Ent>)> {
    let (n, depth) = (le16(b, 2)? as usize, le16(b, 6)?);
    if le16(b, 0)? != EXT_MAGIC || depth > MAX_DEPTH || n > if root { 4 } else { (b.len() - 12) / 12 } || (!root && n == 0) {
        return Err(BAD);
    }
    let mut v = Vec::new();
    v.try_reserve_exact(n + 3).map_err(|_| Error::NoMem)?;
    let mut min = 0u64;
    for i in 0..n {
        let o = 12 + i * 12;
        let l = le32(b, o)?;
        let e = if depth == 0 {
            let len = le16(b, o + 4)? as u32;
            let (len, un) = if len > MAX_LEN { (len - MAX_LEN, true) } else { (len, false) };
            Ent { l, len, p: le32(b, o + 8)? as u64 | (le16(b, o + 6)? as u64) << 32, un }
        } else {
            Ent { l, len: 0, p: le32(b, o + 4)? as u64 | (le16(b, o + 8)? as u64) << 32, un: false }
        };
        if (l as u64) < min || (depth == 0 && e.len == 0) || e.end() > 1 << 32 {
            return Err(BAD);
        }
        min = if depth == 0 { e.end() } else { l as u64 + 1 };
        v.push(e);
    }
    Ok((depth, v))
}

fn format(b: &mut [u8], depth: u16, e: &[Ent], max: usize) -> Result<()> {
    put16(b, 0, EXT_MAGIC)?;
    put16(b, 2, e.len() as u16)?;
    put16(b, 4, max as u16)?;
    put16(b, 6, depth)?;
    for (i, x) in e.iter().enumerate() {
        let o = 12 + i * 12;
        put32(b, o, x.l)?;
        if depth == 0 {
            put16(b, o + 4, (x.len + if x.un { MAX_LEN } else { 0 }) as u16)?;
            put16(b, o + 6, (x.p >> 32) as u16)?;
            put32(b, o + 8, x.p as u32)?;
        } else {
            put32(b, o + 4, x.p as u32)?;
            put16(b, o + 8, (x.p >> 32) as u16)?;
            put16(b, o + 10, 0)?;
        }
    }
    Ok(())
}

/// The root of an empty tree.
pub(super) fn empty_root(b: &mut [u8]) -> Result<()> {
    wr(b, 0x28, 60)?.fill(0);
    format(wr(b, 0x28, 60)?, 0, &[], 4)
}

impl<D: BlockDevMut> RwFs<D> {
    fn node_max(&self) -> usize { (self.bs() - 12 - 4) / 12 }

    /// The nodes from the root to the leaf that covers file block `l`.
    fn path(&self, r: &Raw, l: u64) -> Result<Vec<Node>> {
        let seed = r.seed(&self.fs.sb)?;
        let (mut depth, e) = parse(sub(&r.b, 0x28, 60)?, true)?;
        if depth > 0 && e.is_empty() {
            return Err(BAD);
        }
        let mut v = Vec::new();
        push(&mut v, Node { blk: None, depth, e, at: 0 })?;
        while depth > 0 {
            let n = v.last_mut().ok_or(BAD)?;
            n.at = n.e.partition_point(|x| x.l as u64 <= l).saturating_sub(1);
            let blk = n.e.get(n.at).ok_or(BAD)?.p;
            depth -= 1;
            let e = self.read_node(seed, blk, depth)?;
            push(&mut v, Node { blk: Some(blk), depth, e, at: 0 })?;
        }
        Ok(v)
    }
    /// The entries of the node in block `blk`, which must have this depth.
    fn read_node(&self, seed: u32, blk: u64, depth: u16) -> Result<Vec<Ent>> {
        self.zone_check(blk)?;
        let b = self.fs.block(blk)?;
        if self.csum() {
            let t = 12 + le16(&b, 4)? as usize * 12;
            if crc32c(seed, sub(&b, 0, t)?) != le32(&b, t)? {
                return Err(Error::BadCrc("extent block"));
            }
        }
        let (d, e) = parse(&b, false)?;
        if d == depth { Ok(e) } else { Err(BAD) }
    }
    fn zone_check(&self, blk: u64) -> Result<()> {
        let i = self.zones.partition_point(|z| z.1 <= blk);
        if self.zones.get(i).is_some_and(|z| z.0 <= blk) { Err(BAD) } else { Ok(()) }
    }

    fn write_node(&mut self, seed: u32, blk: u64, depth: u16, e: &[Ent]) -> Result<()> {
        let max = self.node_max();
        let mut b = zeroed(self.bs())?;
        format(&mut b, depth, e, max)?;
        if self.csum() {
            let t = 12 + max * 12;
            let c = crc32c(seed, sub(&b, 0, t)?);
            put32(&mut b, t, c)?;
        }
        self.put(blk, b)
    }

    /// A new block for a node of the tree, near its parent's data.
    fn node_block(&mut self, r: &mut Raw, near: u64) -> Result<u64> {
        let (b, _) = self.alloc_blocks(near, 1)?;
        r.add_blocks(&self.fs.sb, 1)?;
        Ok(b)
    }

    /// Store a path whose leaf was changed. The caller stores the inode.
    fn store(&mut self, r: &mut Raw, mut path: Vec<Node>) -> Result<()> {
        let seed = r.seed(&self.fs.sb)?;
        let max = self.node_max();
        while path.len() > 1 {
            let mut n = path.pop().ok_or(BAD)?;
            let blk = n.blk.ok_or(BAD)?;
            let up = path.last_mut().ok_or(BAD)?;
            let Some(first) = n.e.first().copied() else {
                up.e.remove(up.at);
                self.free_blocks(blk, 1, true)?;
                r.add_blocks(&self.fs.sb, -1)?;
                continue;
            };
            let mut dirty = false;
            let slot = up.e.get_mut(up.at).ok_or(BAD)?;
            if slot.l != first.l {
                slot.l = first.l;
                dirty = true;
            }
            if n.e.len() > max {
                // a file that grows at its end leaves full nodes behind
                let keep = if up.at + 1 == up.e.len() { max } else { n.e.len() / 2 };
                let right = n.e.split_off(keep);
                let l = right.first().ok_or(BAD)?.l;
                let nb = self.node_block(r, blk + 1)?;
                self.write_node(seed, nb, n.depth, &right)?;
                let up = path.last_mut().ok_or(BAD)?;
                up.e.try_reserve(1).map_err(|_| Error::NoMem)?;
                up.e.insert(up.at + 1, Ent { l, len: 0, p: nb, un: false });
                dirty = true;
            }
            self.write_node(seed, blk, n.depth, &n.e)?;
            if !dirty {
                return Ok(());
            }
        }
        let mut root = path.pop().ok_or(BAD)?;
        if root.e.is_empty() {
            root.depth = 0;
        }
        if root.e.len() > 4 {
            if root.depth >= MAX_DEPTH {
                return Err(Error::NoSpace);
            }
            let first = *root.e.first().ok_or(BAD)?;
            let nb = self.node_block(r, first.p)?;
            self.write_node(seed, nb, root.depth, &root.e)?;
            root.e.clear();
            root.e.push(Ent { l: first.l, len: 0, p: nb, un: false });
            root.depth += 1;
        }
        // a tree that shrank to one small node fits the inode again
        while root.depth > 0 && root.e.len() == 1 {
            let blk = root.e.first().ok_or(BAD)?.p;
            let depth = root.depth - 1;
            let e = self.read_node(seed, blk, depth)?;
            if e.len() > 4 {
                break;
            }
            self.free_blocks(blk, 1, true)?;
            r.add_blocks(&self.fs.sb, -1)?;
            (root.depth, root.e) = (depth, e);
        }
        let b = wr(&mut r.b, 0x28, 60)?;
        b.fill(0);
        format(b, root.depth, &root.e, 4)
    }

    /// Where file block `l` should go: behind the extent before it, else in the group of the inode.
    pub(super) fn goal(&self, r: &Raw, l: u64) -> Result<u64> {
        let p = self.path(r, l)?;
        let leaf = p.last().ok_or(BAD)?;
        let i = leaf.e.partition_point(|x| x.l as u64 <= l);
        Ok(match i.checked_sub(1).and_then(|i| leaf.e.get(i)) {
            Some(e) => e.p + (l - e.l as u64),
            None => self.fs.sb.group_first_block((r.ino - 1) / self.fs.sb.inodes_per_group),
        })
    }

    /// Map `[n.l, n.l + n.len)`, a hole, to new blocks.
    pub(super) fn ext_insert(&mut self, r: &mut Raw, n: Ent) -> Result<()> {
        let mut path = self.path(r, n.l as u64)?;
        let e = &mut path.last_mut().ok_or(BAD)?.e;
        let i = e.partition_point(|x| x.l < n.l);
        if e.get(i).is_some_and(|x| (x.l as u64) < n.end()) || i.checked_sub(1).and_then(|i| e.get(i)).is_some_and(|x| x.end() > n.l as u64) {
            return Err(BAD);
        }
        e.insert(i, n);
        merge(e, i.saturating_sub(1), i + 1);
        self.store(r, path)
    }

    /// `[l, end)` was written: its unwritten extents are data now. One leaf at a time; returns where to go on.
    pub(super) fn ext_written(&mut self, r: &mut Raw, l: u64, end: u64) -> Result<u64> {
        let mut path = self.path(r, l)?;
        let mut next = end;
        for n in &path {
            if n.depth > 0 {
                if let Some(x) = n.e.get(n.at + 1) {
                    next = next.min(x.l as u64);
                }
            }
        }
        let e = &mut path.last_mut().ok_or(BAD)?.e;
        let mut i = e.partition_point(|x| x.end() <= l);
        let from = i;
        let mut hit = false;
        while let Some(x) = e.get(i).copied().filter(|x| (x.l as u64) < next) {
            if !x.un {
                i += 1;
                continue;
            }
            hit = true;
            let (a, b) = ((x.l as u64).max(l), x.end().min(next));
            e.remove(i);
            e.try_reserve(3).map_err(|_| Error::NoMem)?;
            for (a, b, un) in [(x.l as u64, a, true), (a, b, false), (b, x.end(), true)] {
                if a < b {
                    e.insert(i, Ent { l: a as u32, len: (b - a) as u32, p: x.p + (a - x.l as u64), un });
                    i += 1;
                }
            }
        }
        if hit {
            merge(e, from.saturating_sub(1), i + 1);
            self.store(r, path)?;
        }
        Ok(next)
    }

    /// Free blocks from the end of the file down to file block `from`, as many as fit this operation. True: nothing is left there.
    pub(super) fn cut_blocks(&mut self, r: &mut Raw, from: u64) -> Result<bool> {
        let kind = r.mode()? & S_IFMT;
        if !matches!(kind, S_IFREG | S_IFDIR | S_IFLNK) || (kind == S_IFLNK && r.flags()? & FL_EXTENTS == 0 && r.size()? < 60) {
            return Ok(true); // no blocks: a device, a pipe, a short link
        }
        if r.flags()? & FL_EXTENTS == 0 {
            return self.cut_map(r, from);
        }
        while self.roomy() {
            let mut path = self.path(r, u64::MAX)?;
            let leaf = &mut path.last_mut().ok_or(BAD)?.e;
            let mut done = leaf.is_empty();
            let mut n = 0;
            while let Some(x) = leaf.last_mut().filter(|x| x.end() > from) {
                if n >= 8 {
                    break;
                }
                n += 1;
                let keep = from.saturating_sub(x.l as u64) as u32;
                let (p, len) = (x.p + keep as u64, (x.len - keep) as u64);
                if keep == 0 { leaf.pop(); } else { x.len = keep; }
                self.free_blocks(p, len, kind != S_IFREG)?;
                r.add_blocks(&self.fs.sb, -(len as i64))?;
            }
            done |= leaf.last().is_some_and(|x| x.end() <= from);
            if n > 0 {
                self.store(r, path)?;
            }
            if done {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `cut_blocks` for a block map.
    fn cut_map(&mut self, r: &mut Raw, from: u64) -> Result<bool> {
        let per = (self.bs() / 4) as u64;
        let meta = r.mode()? & S_IFMT != S_IFREG;
        for (slot, level) in [(14usize, 3u32), (13, 2), (12, 1)] {
            let base = 12 + (1..level).map(|i| per.pow(i)).sum::<u64>();
            let at = 0x28 + slot * 4;
            let p = le32(&r.b, at)?;
            if p != 0 && base + per.pow(level) > from {
                if !self.cut_table(r, p as u64, level, from.saturating_sub(base), meta)? {
                    return Ok(false);
                }
                if from <= base {
                    put32(&mut r.b, at, 0)?;
                }
            }
        }
        for i in (from.min(12) as usize..12).rev() {
            let p = le32(&r.b, 0x28 + i * 4)?;
            if p != 0 {
                put32(&mut r.b, 0x28 + i * 4, 0)?;
                self.free_blocks(p as u64, 1, meta)?;
                r.add_blocks(&self.fs.sb, -1)?;
            }
        }
        Ok(true)
    }
    /// Cut the table `blk`, which covers per^level blocks, to its first `from`; with `from` 0 the table goes too.
    fn cut_table(&mut self, r: &mut Raw, blk: u64, level: u32, from: u64, meta: bool) -> Result<bool> {
        self.zone_check(blk)?;
        let mut t = self.fs.block(blk)?;
        let unit = ((self.bs() / 4) as u64).pow(level - 1);
        let mut i = t.len() / 4;
        let mut done = true;
        while i as u64 * unit > from && i > 0 {
            i -= 1;
            let p = le32(&t, i * 4)? as u64;
            if p == 0 {
                continue;
            }
            if !self.roomy() {
                done = false;
                break;
            }
            let rel = from.saturating_sub(i as u64 * unit);
            if level > 1 {
                if !self.cut_table(r, p, level - 1, rel, meta)? {
                    done = false;
                    break;
                }
            } else {
                self.free_blocks(p, 1, meta)?;
                r.add_blocks(&self.fs.sb, -1)?;
            }
            if rel == 0 {
                put32(&mut t, i * 4, 0)?;
            }
        }
        if done && from == 0 {
            self.free_blocks(blk, 1, true)?;
            r.add_blocks(&self.fs.sb, -1)?;
        } else {
            self.put(blk, t)?;
        }
        Ok(done)
    }
}

/// Join neighbours among the entries `from..=to`.
fn merge(e: &mut Vec<Ent>, from: usize, to: usize) {
    let mut i = to.min(e.len().saturating_sub(1));
    while i > from {
        if let (Some(a), Some(b)) = (e.get(i - 1).copied(), e.get(i).copied()) {
            if a.joins(&b) {
                if let Some(x) = e.get_mut(i - 1) {
                    x.len += b.len;
                }
                e.remove(i);
            }
        }
        i -= 1;
    }
}
