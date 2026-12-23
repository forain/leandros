//! Directories: linear blocks, hashed trees, inline.
use alloc::vec::Vec;

use crate::crc::crc32c;
use crate::error::{Error, Result};
use crate::fastcommit::COOKIES;
use crate::fs::Fs;
use crate::hash::{name_hash, UNSIGNED};
use crate::inode::*;
use crate::map::Kind;
use crate::sb::{INCOMPAT_FILETYPE, INCOMPAT_LARGEDIR};
use crate::util::*;
use crate::BlockDev;

/// Directory entry types as stored.
pub mod ftype {
    pub const UNKNOWN: u8 = 0;
    pub const DIR: u8 = 2;
}

const BAD: Error = Error::Corrupt("directory entry");
pub(crate) const BAD_TREE: Error = Error::Corrupt("directory hash tree");
/// Virtual positions of an inline directory: "." and ".." take 12 bytes each, then the stored entries follow.
const INLINE_BASE: u64 = 24;

/// (end position of the entry, inode, type, name)
pub(crate) type Ent<'a> = (usize, u32, u8, &'a [u8]);

/// Iterates the entries of one directory block (or inline region), unused ones included.
pub(crate) struct Ents<'a> {
    b: &'a [u8],
    pub(crate) pos: usize,
    has_type: bool,
    max_ino: u32,
}

impl<'a> Iterator for Ents<'a> {
    type Item = Result<Ent<'a>>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.b.len() {
            return None;
        }
        let r = self.entry();
        match &r {
            Ok(e) => self.pos = e.0,
            Err(_) => self.pos = self.b.len(),
        }
        Some(r)
    }
}

impl<'a> Ents<'a> {
    fn entry(&self) -> Result<Ent<'a>> {
        let o = self.pos;
        let ino = le32(self.b, o)?;
        let len = rec_len(self.b, o)?;
        // One byte, as Linux reads it: the byte after it is the type or, without `filetype`, unused. It is not always 0
        // there: the entry that holds the block checksum is marked in it on every volume.
        let name_len = u8_at(self.b, o + 6)? as usize;
        let ft = if self.has_type { u8_at(self.b, o + 7)? } else { 0 };
        let end = o + len;
        if len < 12 || len % 4 != 0 || end > self.b.len() || 8 + name_len > len || ino > self.max_ino {
            return Err(BAD);
        }
        let name = sub(self.b, o + 8, name_len)?;
        if ino != 0 && (name.is_empty() || name.contains(&0) || name.contains(&b'/')) {
            return Err(BAD);
        }
        Ok((end, ino, ft, name))
    }
}

/// A record length; blocks of 64 KiB cannot store their own size in 16 bits.
fn rec_len(b: &[u8], o: usize) -> Result<usize> {
    let l = le16(b, o + 4)? as usize;
    Ok(if b.len() < 65536 {
        l
    } else if l == 65535 || l == 0 {
        65536
    } else {
        (l & 65532) | (l & 3) << 16
    })
}

/// One index block on the way down.
struct Frame {
    b: Vec<u8>,
    off: usize,
    n: usize,
    at: usize,
}
impl Frame {
    fn new(b: Vec<u8>, off: usize, tail: usize) -> Result<Frame> {
        let (limit, n) = (le16(&b, off)? as usize, le16(&b, off + 2)? as usize);
        if n == 0 || n > limit || off + limit * 8 + tail > b.len() {
            return Err(BAD_TREE);
        }
        Ok(Frame { b, off, n, at: 0 })
    }
    /// Entry 0 has no hash (its place holds the counters): everything below entry 1.
    fn hash(&self, i: usize) -> Result<u32> { if i == 0 { Ok(0) } else { le32(&self.b, self.off + i * 8) } }
    fn child(&self) -> Result<u64> { Ok((le32(&self.b, self.off + self.at * 8 + 4)? & 0x0fff_ffff) as u64) }
    fn seek(&mut self, h: u32) -> Result<()> {
        let (mut a, mut b) = (1, self.n);
        while a < b {
            let m = (a + b) / 2;
            if self.hash(m)? <= h { a = m + 1 } else { b = m }
        }
        self.at = a - 1;
        Ok(())
    }
}

impl<D: BlockDev> Fs<D> {
    pub(crate) fn dir_ok(&self, dir: &Inode) -> Result<()> {
        if !dir.is_dir() {
            return Err(Error::NotDir);
        }
        // Names are ciphertext: without the key neither a lookup nor a listing can be right.
        if dir.has(FL_ENCRYPT) {
            return Err(Error::NoKey);
        }
        if !dir.has(FL_INLINE_DATA) && (dir.size % self.sb.block_size() as u64 != 0 || dir.size >> self.sb.block_bits > self.sb.blocks_count) {
            return Err(Error::Corrupt("directory size"));
        }
        Ok(())
    }

    /// Directory block `lblk`, checksum verified. The flag says whether it is an index block of a hashed tree.
    pub(crate) fn dir_block(&self, dir: &Inode, lblk: u64) -> Result<(Vec<u8>, bool)> {
        if lblk >= dir.size >> self.sb.block_bits {
            return Err(Error::Corrupt("directory block past the end"));
        }
        let Kind::Data(p) = self.map(dir, lblk, 1)?.kind else { return Err(Error::Corrupt("hole in a directory")) };
        let b = self.block(p)?;
        let bs = b.len();
        let index = dir.has(FL_INDEX) && (lblk == 0 || (le32(&b, 0)? == 0 && rec_len(&b, 0)? == bs));
        if self.sb.metadata_csum() {
            if index {
                self.check_index(dir, &b, lblk == 0)?;
            } else {
                let t = bs - 12;
                if le32(&b, t)? != 0 || le16(&b, t + 4)? != 12 || le16(&b, t + 6)? != 0xDE00 || crc32c(dir.csum_seed, sub(&b, 0, t)?) != le32(&b, t + 8)? {
                    return Err(Error::BadCrc("directory block"));
                }
            }
        }
        Ok((b, index))
    }

    fn check_index(&self, dir: &Inode, b: &[u8], root: bool) -> Result<()> {
        let off = if root { index_root(b)?.0 } else { 8 };
        let (limit, n) = (le16(b, off)? as usize, le16(b, off + 2)? as usize);
        let t = off + limit * 8;
        if n > limit || t + 8 > b.len() {
            return Err(BAD_TREE);
        }
        let c = crc32c(crc32c(crc32c(dir.csum_seed, sub(b, 0, off + n * 8)?), sub(b, t, 4)?), &[0; 4]);
        if c != le32(b, t + 4)? { Err(Error::BadCrc("directory index")) } else { Ok(()) }
    }

    pub(crate) fn ents<'a>(&self, b: &'a [u8]) -> Ents<'a> {
        Ents { b, pos: 0, has_type: self.sb.has_incompat(INCOMPAT_FILETYPE), max_ino: self.sb.inodes_count }
    }

    /// (parent, first region, second region) of an inline directory.
    fn inline_dir<'a>(&self, dir: &'a Inode) -> Result<(u32, &'a [u8], Vec<u8>)> {
        let mut rest = self.inline_rest(dir)?;
        rest.truncate(usize::try_from(dir.size.saturating_sub(60)).unwrap_or(usize::MAX));
        Ok((le32(&dir.block, 0)?, sub(&dir.block, 4, 56)?, rest))
    }

    /// List `dir` from position `cookie` (0 = start). `f` gets (name, inode, stored type, position after the entry) and returns
    /// false to stop; the entry it refused is not consumed.
    pub fn readdir(&self, dir: &Inode, cookie: u64, f: &mut dyn FnMut(&[u8], u32, u8, u64) -> bool) -> Result<()> {
        let fast = &self.replay.fast;
        let made = fast.fresh(dir.ino);
        if made.is_none() && !fast.changes(dir.ino) {
            return self.readdir_stored(dir, cookie, f);
        }
        self.dir_ok(dir)?;
        let mut on = true;
        if let Some(parent) = made {
            on = (cookie >= 12 || f(b".", dir.ino, ftype::DIR, 12)) && (cookie >= INLINE_BASE || f(b"..", parent, ftype::DIR, INLINE_BASE));
        } else if cookie < COOKIES {
            self.readdir_stored(dir, cookie, &mut |name, ino, ft, next| {
                on = fast.name(dir.ino, name).is_some() || f(name, ino, ft, next);
                on
            })?;
        }
        if on {
            for (name, ino, ft, next) in fast.added(dir.ino, cookie) {
                if !f(name, ino, ft, next) {
                    break;
                }
            }
        }
        Ok(())
    }

    /// `readdir` of the blocks on the volume.
    fn readdir_stored(&self, dir: &Inode, cookie: u64, f: &mut dyn FnMut(&[u8], u32, u8, u64) -> bool) -> Result<()> {
        self.dir_ok(dir)?;
        if dir.has(FL_INLINE_DATA) {
            let (parent, a, b) = self.inline_dir(dir)?;
            if cookie < 12 && !f(b".", dir.ino, ftype::DIR, 12) {
                return Ok(());
            }
            if cookie < INLINE_BASE && !f(b"..", parent, ftype::DIR, INLINE_BASE) {
                return Ok(());
            }
            if self.list(a, INLINE_BASE, cookie, f)? {
                self.list(&b, INLINE_BASE + a.len() as u64, cookie, f)?;
            }
            return Ok(());
        }
        let bits = self.sb.block_bits;
        for l in cookie >> bits..dir.size >> bits {
            let (b, index) = self.dir_block(dir, l)?;
            // an index block is one unused entry, except for the root, which starts with "." and ".."
            if index && l != 0 {
                continue;
            }
            if !self.list(&b, l << bits, cookie, f)? {
                break;
            }
        }
        Ok(())
    }

    /// Entries of `b` (at position `base`) from `cookie` on; false: `f` stopped.
    fn list(&self, b: &[u8], base: u64, cookie: u64, f: &mut dyn FnMut(&[u8], u32, u8, u64) -> bool) -> Result<bool> {
        let mut at = base;
        for e in self.ents(b) {
            let (end, ino, ft, name) = e?;
            let next = base + end as u64;
            if ino != 0 && at >= cookie && !f(name, ino, ft, next) {
                return Ok(false);
            }
            at = next;
        }
        Ok(true)
    }

    fn find(&self, b: &[u8], name: &[u8]) -> Result<Option<u32>> {
        for e in self.ents(b) {
            let (_, ino, _, n) = e?;
            if ino != 0 && n == name {
                return Ok(Some(ino));
            }
        }
        Ok(None)
    }

    /// The inode number `name` has in `dir`.
    pub fn lookup(&self, dir: &Inode, name: &[u8]) -> Result<u32> {
        let fast = &self.replay.fast;
        if !fast.is_empty() {
            self.dir_ok(dir)?;
            match (fast.name(dir.ino, name), fast.fresh(dir.ino)) {
                (Some(0), _) => return Err(Error::NotFound),
                (Some(i), _) => return Ok(i),
                (None, Some(parent)) => return match name {
                    b"." => Ok(dir.ino),
                    b".." => Ok(parent),
                    _ => Err(Error::NotFound),
                },
                (None, None) => {}
            }
        }
        self.locate(dir, name).map(|r| r.0)
    }

    /// The inode number `name` has in `dir` on the volume, and the directory block with the entry (no meaning for "." and inline directories).
    pub(crate) fn locate(&self, dir: &Inode, name: &[u8]) -> Result<(u32, u64)> {
        self.dir_ok(dir)?;
        if name.is_empty() || name.len() > 255 {
            return Err(Error::NotFound);
        }
        if name == b"." {
            return Ok((dir.ino, 0));
        }
        if dir.has(FL_INLINE_DATA) {
            let (parent, a, b) = self.inline_dir(dir)?;
            if name == b".." {
                return Ok((parent, 0));
            }
            return match self.find(a, name)? {
                Some(i) => Ok((i, 0)),
                None => self.find(&b, name)?.map(|i| (i, 0)).ok_or(Error::NotFound),
            };
        }
        // ".." is in the first block and in no hash bucket
        if dir.has(FL_INDEX) && name != b".." {
            match self.lookup_hashed(dir, name) {
                // a tree that cannot be used (unknown hash, bad index): every entry is still in the linear blocks
                Err(e) if e == BAD_TREE => {}
                r => return r?.ok_or(Error::NotFound),
            }
        }
        for l in 0..dir.size >> self.sb.block_bits {
            let (b, index) = self.dir_block(dir, l)?;
            if index && l != 0 {
                continue;
            }
            if let Some(i) = self.find(&b, name)? {
                return Ok((i, l));
            }
        }
        Err(Error::NotFound)
    }

    fn lookup_hashed(&self, dir: &Inode, name: &[u8]) -> Result<Option<(u32, u64)>> {
        let tail = if self.sb.metadata_csum() { 8 } else { 0 };
        let (b, _) = self.dir_block(dir, 0)?;
        let (off, mut version, levels) = index_root(&b)?;
        if levels >= if self.sb.has_incompat(INCOMPAT_LARGEDIR) { 3 } else { 2 } {
            return Err(BAD_TREE);
        }
        if version < UNSIGNED && self.sb.hash_unsigned {
            version += UNSIGNED;
        }
        let h = name_hash(name, version, &self.sb.hash_seed).ok_or(BAD_TREE)?;
        let mut path: Vec<Frame> = Vec::new();
        push(&mut path, Frame::new(b, off, tail)?)?;
        path[0].seek(h)?;
        // every round reads one leaf, and a sound tree has fewer leaves than the directory has blocks
        for _ in 0..dir.size >> self.sb.block_bits {
            while path.len() <= levels as usize {
                let blk = path.last().ok_or(BAD_TREE)?.child()?;
                let (b, index) = self.dir_block(dir, blk)?;
                if !index || blk == 0 {
                    return Err(BAD_TREE);
                }
                let mut f = Frame::new(b, 8, tail)?;
                f.seek(h)?;
                push(&mut path, f)?;
            }
            let blk = path.last().ok_or(BAD_TREE)?.child()?;
            let (b, index) = self.dir_block(dir, blk)?;
            // without checksums a leaf that lost all its names looks like an index block
            if index && self.sb.metadata_csum() {
                return Err(BAD_TREE);
            }
            if let Some(i) = self.find(&b, name)? {
                return Ok(Some((i, blk)));
            }
            // Names of one hash value can go on in the next leaf; its lowest hash then equals ours (bit 0 marks it).
            loop {
                let Some(f) = path.last_mut() else { return Ok(None) };
                if f.at + 1 < f.n {
                    f.at += 1;
                    if f.hash(f.at)? & !1 != h {
                        return Ok(None);
                    }
                    break;
                }
                path.pop();
            }
        }
        Err(BAD_TREE)
    }
}

/// (offset of the index entries, hash version, levels below the root) of the first block of a hashed directory.
pub(crate) fn index_root(b: &[u8]) -> Result<(usize, u8, u8)> {
    // "." (12 bytes) and ".." (the rest of the block) hide the header behind them
    let info = 24;
    let len = u8_at(b, info + 5)? as usize;
    if le16(b, 4)? != 12 || le32(b, info)? != 0 || len < 8 || len % 4 != 0 || u8_at(b, info + 7)? & 1 != 0 {
        return Err(BAD_TREE);
    }
    Ok((info + len, u8_at(b, info + 4)?, u8_at(b, info + 6)?))
}
