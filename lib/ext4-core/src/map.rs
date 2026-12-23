//! File block to volume block: extent trees and the ext2/3 block map.
use crate::crc::crc32c;
use crate::error::{Error, Result};
use crate::fs::Fs;
use crate::inode::{Inode, FL_EXTENTS};
use crate::util::*;
use crate::BlockDev;

pub(crate) const EXT_MAGIC: u16 = 0xF30A;
pub(crate) const MAX_DEPTH: u16 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Hole,
    /// Allocated but never written: reads as zeros.
    Unwritten,
    /// Starts at this volume block.
    Data(u64),
}

/// `len` file blocks from the block asked for on, all of one kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    pub len: u64,
    pub kind: Kind,
}

struct Node<'a> {
    b: &'a [u8],
    n: usize,
    depth: u16,
}

impl<'a> Node<'a> {
    /// Check the header and that the keys rise inside `[lo, hi)`. `depth`: what the parent says it must be.
    fn new(b: &'a [u8], depth: Option<u16>, lo: u64, hi: u64) -> Result<Node<'a>> {
        const BAD: Error = Error::Corrupt("extent tree node");
        let (n, max, d) = (le16(b, 2)? as usize, le16(b, 4)? as usize, le16(b, 6)?);
        if le16(b, 0)? != EXT_MAGIC || d > MAX_DEPTH || depth.is_some_and(|x| x != d) || n > max || 12 + max * 12 > b.len() || (d > 0 && n == 0) {
            return Err(BAD);
        }
        let node = Node { b, n, depth: d };
        let mut min = lo;
        for i in 0..n {
            let k = node.key(i)?;
            if k < min || k >= hi {
                return Err(BAD);
            }
            min = k + if d == 0 { node.extent(i)?.0.max(1) } else { 1 };
        }
        if min > hi {
            return Err(BAD);
        }
        Ok(node)
    }
    fn key(&self, i: usize) -> Result<u64> { Ok(le32(self.b, 12 + i * 12)? as u64) }
    /// (length, start, unwritten) of a leaf entry.
    fn extent(&self, i: usize) -> Result<(u64, u64, bool)> {
        let o = 12 + i * 12;
        let len = le16(self.b, o + 4)? as u64;
        let start = le32(self.b, o + 8)? as u64 | (le16(self.b, o + 6)? as u64) << 32;
        Ok(if len > 32768 { (len - 32768, start, true) } else { (len, start, false) })
    }
    fn child(&self, i: usize) -> Result<u64> {
        let o = 12 + i * 12;
        Ok(le32(self.b, o + 4)? as u64 | (le16(self.b, o + 8)? as u64) << 32)
    }
    /// Index of the last entry whose key is <= `k`.
    fn find(&self, k: u64) -> Result<Option<usize>> {
        let (mut a, mut b) = (0, self.n);
        while a < b {
            let m = (a + b) / 2;
            if self.key(m)? <= k { a = m + 1 } else { b = m }
        }
        Ok(a.checked_sub(1))
    }
}

impl<D: BlockDev> Fs<D> {
    /// What backs file block `lblk`; at most `want` (>= 1) blocks are looked at.
    pub fn map(&self, ip: &Inode, lblk: u64, want: u64) -> Result<Run> {
        let mut want = want;
        if !self.replay.fast.is_empty() {
            match self.replay.fast.range(ip.ino, lblk) {
                Ok(r) => return Ok(Run { len: r.len.min(want).max(1), kind: r.kind }), // checked when the log was read
                Err(n) => want = want.min(n),
            }
        }
        let r = if ip.has(FL_EXTENTS) { self.map_extent(ip, lblk)? } else { self.map_blocks(ip, lblk, want)? };
        if let Kind::Data(p) = r.kind {
            if !self.sb.block_ok(p, r.len) {
                return Err(Error::Corrupt("file block outside the volume"));
            }
        }
        Ok(Run { len: r.len.min(want).max(1), kind: r.kind })
    }

    fn map_extent(&self, ip: &Inode, lblk: u64) -> Result<Run> {
        let (mut lo, mut hi) = (0u64, 1u64 << 32);
        if lblk >= hi {
            return Ok(Run { len: u64::MAX - lblk, kind: Kind::Hole });
        }
        let mut buf;
        let mut node = Node::new(&ip.block, None, lo, hi)?;
        loop {
            let at = node.find(lblk)?;
            let next = at.map_or(0, |i| i + 1);
            let end = if next < node.n { node.key(next)? } else { hi };
            let Some(i) = at else { return Ok(Run { len: end - lblk, kind: Kind::Hole }) };
            if node.depth == 0 {
                let (len, start, unwritten) = node.extent(i)?;
                let into = lblk - node.key(i)?;
                if into >= len {
                    return Ok(Run { len: end - lblk, kind: Kind::Hole });
                }
                return Ok(Run { len: len - into, kind: if unwritten { Kind::Unwritten } else { Kind::Data(start.checked_add(into).ok_or(Error::Corrupt("extent"))?) } });
            }
            lo = node.key(i)?;
            hi = end;
            let depth = node.depth - 1;
            buf = self.block(node.child(i)?)?;
            if self.sb.metadata_csum() {
                let tail = 12 + le16(&buf, 4)? as usize * 12;
                if crc32c(ip.csum_seed, sub(&buf, 0, tail)?) != le32(&buf, tail)? {
                    return Err(Error::BadCrc("extent block"));
                }
            }
            node = Node::new(&buf, Some(depth), lo, hi)?;
        }
    }

    fn map_blocks(&self, ip: &Inode, lblk: u64, want: u64) -> Result<Run> {
        let pb = self.sb.block_bits - 2; // log2 of the pointers in a block
        let per = 1u64 << pb;
        if lblk < 12 {
            return scan(&ip.block[..48], lblk as usize, want);
        }
        let mut rel = lblk - 12;
        let mut level = 1u32;
        while level <= 3 && rel >= per << (pb * (level - 1)) {
            rel -= per << (pb * (level - 1));
            level += 1;
        }
        if level > 3 {
            return Ok(Run { len: u64::MAX - lblk, kind: Kind::Hole });
        }
        let mut ptr = le32(&ip.block, 48 + (level as usize - 1) * 4)?;
        loop {
            // `ptr` names a table that covers per^level blocks, `rel` is relative to it
            if ptr == 0 {
                return Ok(Run { len: (per << (pb * (level - 1))) - rel, kind: Kind::Hole });
            }
            let t = self.block(ptr as u64)?;
            level -= 1;
            let idx = (rel >> (pb * level)) as usize;
            if level == 0 {
                return scan(&t, idx, want);
            }
            ptr = le32(&t, idx * 4)?;
            rel &= (1u64 << (pb * level)) - 1;
        }
    }
}

/// The run that starts at entry `i` of a pointer table.
fn scan(t: &[u8], i: usize, want: u64) -> Result<Run> {
    let first = le32(t, i * 4)?;
    let max = ((t.len() / 4 - i) as u64).min(want.max(1));
    let mut n = 1u64;
    while n < max {
        let p = le32(t, (i + n as usize) * 4)?;
        if if first == 0 { p != 0 } else { p as u64 != first as u64 + n } {
            break;
        }
        n += 1;
    }
    Ok(Run { len: n, kind: if first == 0 { Kind::Hole } else { Kind::Data(first as u64) } })
}
